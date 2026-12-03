use egui::Context;
use std::sync::{Arc, Mutex};

#[cfg(target_arch = "wasm32")]
use futures::StreamExt;
#[cfg(target_arch = "wasm32")]
use libp2p::{
    Multiaddr, PeerId, Swarm,
    core::{Transport as _, upgrade::Version},
    floodsub::{Floodsub, FloodsubEvent, Topic},
    identity, noise,
    swarm::SwarmEvent,
    yamux,
};

/// libp2p's own wasm executor sits behind its `wasm-bindgen` feature, whose
/// futures-timer dependency wants a gloo-timers version that was never
/// published. wasm is single-threaded, so handing the future to `spawn_local`
/// is all an executor has to do here.
#[cfg(target_arch = "wasm32")]
struct WasmExecutor;

#[cfg(target_arch = "wasm32")]
impl libp2p::swarm::Executor for WasmExecutor {
    fn exec(&self, future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>) {
        wasm_bindgen_futures::spawn_local(future);
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct P2pChatApp {
    username: String,
    input: String,
    relay_url: String,

    #[serde(skip)]
    messages: Arc<Mutex<Vec<String>>>,

    #[cfg(target_arch = "wasm32")]
    #[serde(skip)]
    tx: Option<futures::channel::mpsc::UnboundedSender<String>>,

    #[cfg(target_arch = "wasm32")]
    #[serde(skip)]
    initialized: bool,
}

impl Default for P2pChatApp {
    fn default() -> Self {
        Self {
            // Deliberately not derived from the clock. A time-based default
            // changes on every run, which makes this tab impossible to snapshot
            // and gives the same person a different name each reload. Peers are
            // already distinguished by their peer id, and this field is editable.
            username: "User".to_owned(),
            input: String::new(),
            relay_url: "/ip4/127.0.0.1/tcp/9090/ws".to_string(), // Typical libp2p WebSocket relay
            messages: Arc::new(Mutex::new(Vec::new())),
            #[cfg(target_arch = "wasm32")]
            tx: None,
            #[cfg(target_arch = "wasm32")]
            initialized: false,
        }
    }
}

impl P2pChatApp {
    #[cfg(target_arch = "wasm32")]
    fn start_libp2p(&mut self, ctx: Context) {
        if self.initialized {
            return;
        }
        self.initialized = true;

        let local_key = identity::Keypair::generate_ed25519();
        let local_peer_id = PeerId::from(local_key.public());

        if let Ok(mut msgs) = self.messages.lock() {
            msgs.push(format!("🔑 Local Peer ID: {}", local_peer_id));
        }

        let (msg_tx, mut msg_rx) = futures::channel::mpsc::unbounded::<String>();
        self.tx = Some(msg_tx.clone());

        let relay_url: Multiaddr = self
            .relay_url
            .parse()
            .unwrap_or_else(|_| "/ip4/127.0.0.1/tcp/9090/ws".parse().unwrap());
        let messages = self.messages.clone();

        wasm_bindgen_futures::spawn_local(async move {
            // SwarmBuilder's `with_wasm_bindgen()` is gated behind libp2p's
            // `wasm-bindgen` feature, which does not build here, so the swarm is
            // assembled directly instead.
            let noise_config = match noise::Config::new(&local_key) {
                Ok(cfg) => cfg,
                Err(err) => {
                    if let Ok(mut msgs) = messages.lock() {
                        msgs.push(format!("❌ noise config failed: {err}"));
                    }
                    return;
                }
            };

            let transport = libp2p::websocket_websys::Transport::default()
                .upgrade(Version::V1)
                .authenticate(noise_config)
                .multiplex(yamux::Config::default())
                .boxed();

            let mut behaviour = Floodsub::new(local_peer_id);
            behaviour.subscribe(Topic::new("chat"));

            // The default idle timeout is ~10 s and floodsub holds no long-lived
            // substream, so without this the browser hangs up on the relay a few
            // seconds after connecting and the chat silently stops working.
            let mut swarm = Swarm::new(
                transport,
                behaviour,
                local_peer_id,
                libp2p::swarm::Config::with_executor(WasmExecutor)
                    .with_idle_connection_timeout(std::time::Duration::from_secs(600)),
            );

            // Connect to relay
            if let Err(e) = swarm.dial(relay_url) {
                if let Ok(mut msgs) = messages.lock() {
                    msgs.push(format!("❌ Dial error: {:?}", e));
                }
            }

            loop {
                futures::select! {
                    event = swarm.select_next_some() => {
                        match event {
                            SwarmEvent::NewListenAddr { address, .. } => {
                                if let Ok(mut msgs) = messages.lock() { msgs.push(format!("🎧 Listening on {}", address)); }
                            }
                            SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                                if let Ok(mut msgs) = messages.lock() { msgs.push(format!("✅ Connected to {:?}", peer_id)); }
                                swarm.behaviour_mut().add_node_to_partial_view(peer_id);
                            }
                            SwarmEvent::Behaviour(FloodsubEvent::Message(message)) => {
                                if let Ok(mut msgs) = messages.lock() {
                                    msgs.push(String::from_utf8_lossy(&message.data).into_owned());
                                }
                                ctx.request_repaint();
                            }
                            _ => {}
                        }
                    }
                    msg_to_send = msg_rx.next() => {
                        if let Some(msg) = msg_to_send {
                            swarm.behaviour_mut().publish(Topic::new("chat"), msg.into_bytes());
                        }
                    }
                }
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_libp2p(&mut self, _ctx: Context) {}

    fn send_message(&mut self) {
        if self.input.trim().is_empty() {
            return;
        }
        let formatted = format!("{}: {}", self.username, self.input.trim());

        #[cfg(target_arch = "wasm32")]
        {
            if let Some(tx) = &self.tx {
                let _ = tx.unbounded_send(formatted.clone());
            }
        }

        if let Ok(mut msgs) = self.messages.lock() {
            msgs.push(formatted);
        }
        self.input.clear();
    }
}

impl crate::DemoApp for P2pChatApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.start_libp2p(ui.ctx().clone());

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("🌐 LibP2P Chat");
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("Username:");
                ui.text_edit_singleline(&mut self.username);
            });

            ui.horizontal(|ui| {
                ui.label("Relay Multiaddr:");
                ui.text_edit_singleline(&mut self.relay_url);
            });

            ui.separator();

            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .max_height(ui.available_height() - 40.0)
                .show(ui, |ui| {
                    if let Ok(msgs) = self.messages.lock() {
                        for msg in msgs.iter() {
                            ui.label(msg);
                        }
                    }
                });

            ui.separator();

            ui.horizontal(|ui| {
                let response = ui.text_edit_singleline(&mut self.input);
                if (ui.button("Send").clicked()
                    || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))))
                    && !self.input.is_empty()
                {
                    self.send_message();
                    response.request_focus();
                }
            });
        });
    }
}
