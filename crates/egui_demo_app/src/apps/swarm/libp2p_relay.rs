//! Transport A's browser half: libp2p floodsub over a WebSocket relay.
//!
//! Browsers cannot dial one another over libp2p WebSockets, so every peer dials
//! the relay (`pocagi/relay`) and floodsub forwards between them. Unlike the
//! hub, nothing here is a plain broadcast: floodsub is best-effort and may
//! duplicate, which is exactly why [`super::proto`] is idempotent.
//!
//! wasm only -- `libp2p` is a wasm-target dependency of this crate.

use std::cell::RefCell;
use std::rc::Rc;

use futures::StreamExt as _;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::closure::Closure;
use futures::channel::mpsc;
use libp2p::{
    Multiaddr, PeerId, Swarm,
    core::{Transport as _, upgrade::Version},
    floodsub::{Floodsub, FloodsubEvent, Topic},
    identity, noise,
    swarm::SwarmEvent,
    yamux,
};

use super::proto::Envelope;
use super::transport::{SwarmTransport, TransportHealth};

/// Must match `TOPIC` in the relay binary or nothing is forwarded.
const TOPIC: &str = "pocagi-swarm";

/// How long the first dial may take before the rung reports `Down`.
const DIAL_TIMEOUT_MS: i32 = 8_000;

/// libp2p's own wasm executor is behind the same broken `wasm-bindgen` feature,
/// so the swarm gets this one instead. wasm is single-threaded, so handing the
/// future to `spawn_local` is all an executor has to do here.
struct WasmExecutor;

impl libp2p::swarm::Executor for WasmExecutor {
    fn exec(&self, future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>) {
        wasm_bindgen_futures::spawn_local(future);
    }
}

pub struct Libp2pRelay {
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    inbox: Rc<RefCell<Vec<Envelope>>>,
    health: Rc<RefCell<TransportHealth>>,
    dropped: Rc<RefCell<usize>>,
}

impl Libp2pRelay {
    /// `relay_addr` is a libp2p multiaddr, e.g.
    /// `/dns4/<vps>.<tailnet>.ts.net/tcp/443/wss/`.
    ///
    /// It must be `wss` in production: the page is HTTPS and a `ws` dial is
    /// blocked as mixed content, which surfaces only as a dial failure.
    pub fn connect(relay_addr: &str) -> Self {
        Self::connect_with_raw(relay_addr, None)
    }

    /// Like [`Self::connect`], but also hands every floodsub message that carries
    /// the signalling discriminator (`"pocagi_sig"`) to `on_raw` instead of the
    /// envelope decoder. The relay forwards a single topic, so transport C's
    /// signalling (backend `relay`, see `pocagi/src/signal_trystero.js`) rides
    /// the same topic as swarm traffic and is told apart by that field. Such
    /// messages are never treated as envelopes, with or without `on_raw`.
    pub fn connect_with_raw(relay_addr: &str, on_raw: Option<js_sys::Function>) -> Self {
        let inbox: Rc<RefCell<Vec<Envelope>>> = Rc::new(RefCell::new(Vec::new()));
        let health = Rc::new(RefCell::new(TransportHealth::Connecting));
        let dropped = Rc::new(RefCell::new(0usize));
        let (outbound, mut rx) = mpsc::unbounded::<Vec<u8>>();

        let addr: Multiaddr = match relay_addr.parse() {
            Ok(addr) => addr,
            Err(err) => {
                *health.borrow_mut() = TransportHealth::Down {
                    reason: format!("bad relay multiaddr: {err}"),
                };
                return Self {
                    outbound,
                    inbox,
                    health,
                    dropped,
                };
            }
        };

        // A refused or unreachable WebSocket dial can leave libp2p "dialling"
        // forever without ever reporting `OutgoingConnectionError`, which would
        // strand the fallback chain on this rung. Bound the wait.
        {
            let health = Rc::clone(&health);
            let give_up = Closure::once_into_js(move || {
                let mut h = health.borrow_mut();
                if matches!(*h, TransportHealth::Connecting) {
                    *h = TransportHealth::Down {
                        reason: format!("relay dial timed out after {}s", DIAL_TIMEOUT_MS / 1000),
                    };
                }
            });
            if let Some(win) = web_sys::window() {
                let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
                    give_up.unchecked_ref(),
                    DIAL_TIMEOUT_MS,
                );
            }
        }

        let task_inbox = inbox.clone();
        let task_health = health.clone();

        wasm_bindgen_futures::spawn_local(async move {
            let keypair = identity::Keypair::generate_ed25519();
            let local_peer_id = PeerId::from(keypair.public());
            let topic = Topic::new(TOPIC);

            // SwarmBuilder's `with_wasm_bindgen()` is gated behind libp2p's
            // `wasm-bindgen` feature, whose futures-timer dependency requires a
            // gloo-timers version that was never published. Building the swarm
            // directly sidesteps that entirely.
            let noise_config = match noise::Config::new(&keypair) {
                Ok(cfg) => cfg,
                Err(err) => {
                    *task_health.borrow_mut() = TransportHealth::Down {
                        reason: format!("noise config failed: {err}"),
                    };
                    return;
                }
            };

            let transport = libp2p::websocket_websys::Transport::default()
                .upgrade(Version::V1)
                .authenticate(noise_config)
                .multiplex(yamux::Config::default())
                .boxed();

            let mut behaviour = Floodsub::new(local_peer_id);
            behaviour.subscribe(topic.clone());

            // The default idle timeout is ~10s and floodsub holds no long-lived
            // substream, so without this the browser hangs up on the relay a few
            // seconds after connecting and the swarm silently stops working.
            let mut swarm = Swarm::new(
                transport,
                behaviour,
                local_peer_id,
                libp2p::swarm::Config::with_executor(WasmExecutor)
                    .with_idle_connection_timeout(std::time::Duration::from_secs(600)),
            );

            if let Err(err) = swarm.dial(addr) {
                *task_health.borrow_mut() = TransportHealth::Down {
                    reason: format!("dial failed: {err}"),
                };
                return;
            }

            let mut peers = 0usize;

            loop {
                futures::select! {
                    event = swarm.select_next_some() => match event {
                        SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                            peers += 1;
                            // Floodsub forwards only to peers in its view.
                            swarm.behaviour_mut().add_node_to_partial_view(peer_id);
                            *task_health.borrow_mut() = TransportHealth::Up { peers };
                        }
                        SwarmEvent::ConnectionClosed { peer_id, .. } => {
                            peers = peers.saturating_sub(1);
                            swarm.behaviour_mut().remove_node_from_partial_view(&peer_id);
                            *task_health.borrow_mut() = if peers == 0 {
                                TransportHealth::Down {
                                    reason: "relay connection closed".to_owned(),
                                }
                            } else {
                                TransportHealth::Up { peers }
                            };
                        }
                        SwarmEvent::OutgoingConnectionError { error, .. } => {
                            *task_health.borrow_mut() = TransportHealth::Down {
                                reason: format!("relay unreachable: {error}"),
                            };
                        }
                        SwarmEvent::Behaviour(FloodsubEvent::Message(message)) => {
                            if let Ok(text) = std::str::from_utf8(&message.data) {
                                if is_signalling(text) {
                                    if let Some(f) = &on_raw {
                                        let _ = f.call1(
                                            &wasm_bindgen::JsValue::NULL,
                                            &wasm_bindgen::JsValue::from_str(text),
                                        );
                                    }
                                } else if let super::identity::wire::Decoded::Accept(env) =
                                    super::identity::wire::decode(text)
                                {
                                    task_inbox.borrow_mut().push(env);
                                }
                            }
                        }
                        _ => {}
                    },
                    outgoing = rx.next() => match outgoing {
                        Some(bytes) => {
                            swarm.behaviour_mut().publish(topic.clone(), bytes);
                        }
                        // Sender dropped: the transport was replaced or the user left.
                        None => return,
                    },
                }
            }
        });

        Self {
            outbound,
            inbox,
            health,
            dropped,
        }
    }
}

impl SwarmTransport for Libp2pRelay {
    fn name(&self) -> &'static str {
        "libp2p-relay"
    }

    fn publish(&mut self, env: &Envelope) {
        let bytes = super::identity::wire::encode(env).into_bytes();
        if self.outbound.unbounded_send(bytes).is_err() {
            *self.dropped.borrow_mut() += 1;
        }
    }

    fn drain(&mut self) -> Vec<Envelope> {
        std::mem::take(&mut *self.inbox.borrow_mut())
    }

    fn health(&self) -> TransportHealth {
        self.health.borrow().clone()
    }

    fn dropped(&self) -> usize {
        *self.dropped.borrow()
    }
}

impl Libp2pRelay {
    /// Publish pre-encoded text on the swarm topic (signalling messages).
    pub fn publish_raw(&self, text: &str) {
        if self.outbound.unbounded_send(text.as_bytes().to_vec()).is_err() {
            *self.dropped.borrow_mut() += 1;
        }
    }
}

/// True for the signalling frames multiplexed onto the swarm topic.
pub fn is_signalling(text: &str) -> bool {
    text.starts_with("{\"pocagi_sig\":")
}
