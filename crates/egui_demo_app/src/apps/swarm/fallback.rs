//! Walks the B -> A -> C transport chain, escalating when one goes `Down`.
//!
//! The chain is the reason the protocol is transport-agnostic, so the escalation
//! itself is kept here -- separate from any individual transport -- and is
//! testable against fakes without a socket, a relay or a browser.

use super::proto::Envelope;
use super::transport::{SwarmTransport, TransportHealth, TransportKind};

/// Builds a transport for a given rung of the chain. Injected so tests can walk
/// the chain without opening anything.
pub trait TransportFactory {
    fn build(&mut self, kind: TransportKind) -> Box<dyn SwarmTransport>;
}

/// A transport that is a known part of the chain but is not built yet.
///
/// This exists so the chain terminates honestly: escalating into a rung that
/// silently does nothing is indistinguishable from a working-but-quiet swarm.
pub struct Unimplemented {
    kind: TransportKind,
}

impl Unimplemented {
    pub fn new(kind: TransportKind) -> Self {
        Self { kind }
    }
}

impl SwarmTransport for Unimplemented {
    fn name(&self) -> &'static str {
        match self.kind {
            TransportKind::WsHub => "ws-hub(unbuilt)",
            TransportKind::Libp2pRelay => "libp2p(unbuilt)",
            TransportKind::WebRtcMesh => "webrtc(unbuilt)",
        }
    }

    fn publish(&mut self, _env: &Envelope) {}

    fn drain(&mut self) -> Vec<Envelope> {
        Vec::new()
    }

    fn health(&self) -> TransportHealth {
        TransportHealth::Down {
            reason: format!("{} is not implemented yet", self.kind.label()),
        }
    }
}

/// Holds the active transport and moves down the chain as rungs fail.
pub struct Chain {
    kind: TransportKind,
    active: Box<dyn SwarmTransport>,
    /// Rungs already tried and failed, so the UI can explain how it got here.
    exhausted: Vec<(TransportKind, String)>,
}

impl Chain {
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn start(factory: &mut dyn TransportFactory) -> Self {
        Self::start_at(TransportKind::WsHub, factory)
    }

    /// Begin partway down the chain. Escalation from here still follows the
    /// normal order, so pinning a rung cannot strand you on a dead one.
    pub fn start_at(kind: TransportKind, factory: &mut dyn TransportFactory) -> Self {
        Self {
            kind,
            active: factory.build(kind),
            exhausted: Vec::new(),
        }
    }

    #[inline]
    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    #[inline]
    pub fn active(&mut self) -> &mut dyn SwarmTransport {
        self.active.as_mut()
    }

    #[inline]
    pub fn exhausted(&self) -> &[(TransportKind, String)] {
        &self.exhausted
    }

    /// True once every rung has failed and there is nowhere left to go.
    pub fn is_dead_end(&self) -> bool {
        !self.active.health().is_up() && self.kind.next().is_none() && !self.exhausted.is_empty()
    }

    /// Escalate if the active transport is down. Returns the new rung, if moved.
    pub fn maybe_escalate(&mut self, factory: &mut dyn TransportFactory) -> Option<TransportKind> {
        let TransportHealth::Down { reason } = self.active.health() else {
            return None;
        };
        let next = self.kind.next()?;
        self.exhausted.push((self.kind, reason));
        self.kind = next;
        self.active = factory.build(next);
        Some(next)
    }
}

/// Signalling-spec resolution and link-proof helpers for transport C
/// ([`super::webrtc_mesh`], wasm only). They live here, next to the chain, so the
/// logic is host-testable even though the transport itself is not.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))] // consumed by the wasm-only transport
pub mod signal_spec {
    /// Which signalling stack transport C uses.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum SignalMode {
        /// Dev fallback: the Mac `signal/server.ts` WebSocket.
        Legacy(String),
        /// Decentralised: these backends, in preference order, via
        /// `pocagi/src/signal_trystero.js`.
        Backends(Vec<&'static str>),
    }

    /// What `auto` selects. `helia` is opt-in (it loads a ~1.2 MB IPFS bundle); the
    /// page appends it itself when `share_model=1`.
    pub const BACKEND_ORDER: [&str; 4] = ["nostr", "torrent", "mqtt", "relay"];
    /// Every backend a `signal=` list may name.
    pub const ALL_BACKENDS: [&str; 5] = ["nostr", "torrent", "mqtt", "relay", "helia"];

    /// Mirror of `parseSignalParam` in the JS module: `auto`, empty or unknown
    /// means every backend; otherwise the named ones in the caller's order.
    pub fn parse_backends(spec: &str) -> Vec<&'static str> {
        let raw = spec.trim().to_ascii_lowercase();
        let mut picked: Vec<&'static str> = Vec::new();
        if !raw.is_empty() && raw != "auto" {
            for tok in raw.split(|c: char| c == ',' || c == '+' || c.is_whitespace()) {
                if let Some(b) = ALL_BACKENDS.iter().find(|b| **b == tok)
                    && !picked.contains(b)
                {
                    picked.push(b);
                }
            }
        }
        if picked.is_empty() {
            BACKEND_ORDER.to_vec()
        } else {
            picked
        }
    }

    /// `query` is the `signal=` URL parameter (wins when present); `field` is the
    /// persisted `signal_url` setting. A real `ws(s)://` URL selects the legacy
    /// Mac server; the old `wss://<mac>...` placeholder and everything else
    /// select the decentralised backends.
    pub fn resolve(field: &str, query: Option<&str>) -> SignalMode {
        let chosen = query.filter(|q| !q.trim().is_empty()).unwrap_or(field).trim();
        let is_url = chosen.starts_with("ws://") || chosen.starts_with("wss://");
        if is_url && !chosen.contains('<') {
            SignalMode::Legacy(chosen.to_owned())
        } else {
            SignalMode::Backends(parse_backends(chosen))
        }
    }

    /// libp2p multiaddr of the relay used for signalling (backend `relay`).
    /// `param` is the `relay=` URL parameter. On a local development host the
    /// relay is the local one from `cd relay && cargo run`.
    pub fn relay_addr(host: &str, param: Option<&str>) -> String {
        if let Some(p) = param.filter(|p| p.starts_with('/')) {
            return p.to_owned();
        }
        let local = host.is_empty()
            || host == "localhost"
            || host.ends_with(".localhost")
            || host == "127.0.0.1";
        if local {
            "/ip4/127.0.0.1/tcp/9090/ws".to_owned()
        } else {
            public_relay_addr(host)
        }
    }

    /// The relay for a page served from `host` (not local). On the tailnet the VPS
    /// serves the relay itself on :8443 (`tailscale serve`); on a public host it is
    /// `relay.<host>` on 443 through a Cloudflare Tunnel (`www.` dropped).
    pub fn public_relay_addr(host: &str) -> String {
        if host.ends_with(".ts.net") {
            return format!("/dns4/{host}/tcp/8443/wss");
        }
        let apex = host.strip_prefix("www.").unwrap_or(host);
        format!("/dns4/relay.{apex}/tcp/443/wss")
    }

    /// A relay address saved before the public relay existed was the old
    /// default (`<host>:8443`), which public visitors can't reach. Replace that
    /// one value with today's default; anything the user typed stays.
    pub fn upgrade_stored_relay(stored: &str, host: &str) -> Option<String> {
        let old = format!("/dns4/{host}/tcp/8443/wss");
        (stored == old && !host.ends_with(".ts.net")).then(|| public_relay_addr(host))
    }
}

/// Proof that a link (or a setup message) was signed by a swarm identity.
///
/// `identity.rs` only exposes envelope signing, so a proof is a signed
/// [`Envelope`] whose `msg_id` carries the binding string. It is inert as swarm
/// traffic (`deadline` 0 means expired everywhere, and the id is not a message
/// id) and cannot be confused with a real envelope: [`verify`] insists on the
/// binding prefix and an expired deadline.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub mod link_proof {
    use super::super::identity::{parse_and_verify, wire};
    use super::super::proto::{Envelope, Kind, Payload, PeerId};

    pub const LINK_PREFIX: &str = "pocagi.link.v1|";
    pub const SETUP_PREFIX: &str = "pocagi.sig.v1|";

    /// Sign `binding` as `me`. Unsigned output (no identity installed) is
    /// rejected by [`verify`], so a mis-wired caller fails closed.
    pub fn make(me: &str, binding: &str) -> String {
        wire::encode(&Envelope {
            msg_id: binding.to_owned(),
            task_id: String::new(),
            root_id: String::new(),
            kind: Kind::Close,
            origin: me.to_owned(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: 0,
            path: Vec::new(),
            payload: Payload::Opine { topic: String::new() },
        })
    }

    /// The peer id whose key signed `proof`, and the binding it signed.
    pub fn verify(proof: &str) -> Option<(PeerId, String)> {
        let (env, res) = parse_and_verify(proof)?;
        let pid = res.ok()?;
        let ok_prefix = env.msg_id.starts_with(LINK_PREFIX) || env.msg_id.starts_with(SETUP_PREFIX);
        (ok_prefix && env.deadline == 0 && env.hops == 0 && env.max_hops == 0).then_some((pid, env.msg_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Fake {
        health: TransportHealth,
    }

    impl SwarmTransport for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn publish(&mut self, _env: &Envelope) {}
        fn drain(&mut self) -> Vec<Envelope> {
            Vec::new()
        }
        fn health(&self) -> TransportHealth {
            self.health.clone()
        }
    }

    /// Builds transports whose health is scripted per kind.
    struct ScriptedFactory {
        health: Vec<(TransportKind, TransportHealth)>,
        built: Rc<RefCell<Vec<TransportKind>>>,
    }

    impl TransportFactory for ScriptedFactory {
        fn build(&mut self, kind: TransportKind) -> Box<dyn SwarmTransport> {
            self.built.borrow_mut().push(kind);
            let health = self
                .health
                .iter()
                .find(|(k, _)| *k == kind)
                .map(|(_, h)| h.clone())
                .unwrap_or(TransportHealth::Down {
                    reason: "no script".to_owned(),
                });
            Box::new(Fake { health })
        }
    }

    fn factory(
        script: Vec<(TransportKind, TransportHealth)>,
    ) -> (ScriptedFactory, Rc<RefCell<Vec<TransportKind>>>) {
        let built = Rc::new(RefCell::new(Vec::new()));
        (
            ScriptedFactory {
                health: script,
                built: built.clone(),
            },
            built,
        )
    }

    #[test]
    fn healthy_first_rung_never_escalates() {
        let (mut f, built) = factory(vec![(
            TransportKind::WsHub,
            TransportHealth::Up { peers: 1 },
        )]);
        let mut chain = Chain::start(&mut f);
        assert_eq!(chain.maybe_escalate(&mut f), None);
        assert_eq!(*built.borrow(), vec![TransportKind::WsHub]);
    }

    #[test]
    fn connecting_is_not_treated_as_failure() {
        let (mut f, _) = factory(vec![(TransportKind::WsHub, TransportHealth::Connecting)]);
        let mut chain = Chain::start(&mut f);
        assert_eq!(
            chain.maybe_escalate(&mut f),
            None,
            "a transport still connecting must be given time"
        );
    }

    #[test]
    fn walks_b_to_a_to_c_and_then_stops() {
        let down = |r: &str| TransportHealth::Down {
            reason: r.to_owned(),
        };
        let (mut f, built) = factory(vec![
            (TransportKind::WsHub, down("hub refused")),
            (TransportKind::Libp2pRelay, down("no relay")),
            (TransportKind::WebRtcMesh, down("no signalling")),
        ]);
        let mut chain = Chain::start(&mut f);

        assert_eq!(
            chain.maybe_escalate(&mut f),
            Some(TransportKind::Libp2pRelay)
        );
        assert_eq!(
            chain.maybe_escalate(&mut f),
            Some(TransportKind::WebRtcMesh)
        );
        assert_eq!(chain.maybe_escalate(&mut f), None, "chain is exhausted");

        assert_eq!(
            *built.borrow(),
            vec![
                TransportKind::WsHub,
                TransportKind::Libp2pRelay,
                TransportKind::WebRtcMesh
            ]
        );
        assert!(chain.is_dead_end());
        // Why each rung failed is retained, so the UI can explain the situation
        // rather than just saying "offline".
        assert_eq!(chain.exhausted().len(), 2);
        assert_eq!(chain.exhausted()[0].1, "hub refused");
    }

    #[test]
    fn escalation_stops_at_the_first_healthy_rung() {
        let (mut f, _) = factory(vec![
            (
                TransportKind::WsHub,
                TransportHealth::Down {
                    reason: "blocked".to_owned(),
                },
            ),
            (TransportKind::Libp2pRelay, TransportHealth::Up { peers: 2 }),
        ]);
        let mut chain = Chain::start(&mut f);
        assert_eq!(
            chain.maybe_escalate(&mut f),
            Some(TransportKind::Libp2pRelay)
        );
        assert_eq!(chain.maybe_escalate(&mut f), None);
        assert!(!chain.is_dead_end());
    }

    #[test]
    fn starting_partway_down_still_escalates_normally() {
        let (mut f, built) = factory(vec![
            (
                TransportKind::Libp2pRelay,
                TransportHealth::Down {
                    reason: "relay down".to_owned(),
                },
            ),
            (TransportKind::WebRtcMesh, TransportHealth::Up { peers: 1 }),
        ]);
        let mut chain = Chain::start_at(TransportKind::Libp2pRelay, &mut f);
        assert_eq!(
            chain.maybe_escalate(&mut f),
            Some(TransportKind::WebRtcMesh)
        );
        assert_eq!(
            *built.borrow(),
            vec![TransportKind::Libp2pRelay, TransportKind::WebRtcMesh],
            "pinning A must not re-try B"
        );
    }

    #[test]
    fn unimplemented_rung_reports_down_with_a_reason() {
        let t = Unimplemented::new(TransportKind::WebRtcMesh);
        let TransportHealth::Down { reason } = t.health() else {
            panic!("an unbuilt transport must never read as usable");
        };
        assert!(reason.contains("not implemented"));
    }

    #[test]
    fn signal_spec_resolution() {
        use super::signal_spec::{SignalMode, parse_backends, relay_addr, resolve, upgrade_stored_relay};
        let all = vec!["nostr", "torrent", "mqtt", "relay"];
        assert_eq!(parse_backends("auto"), all);
        assert_eq!(parse_backends(""), all);
        assert_eq!(parse_backends("junk"), all);
        assert_eq!(parse_backends("torrent"), vec!["torrent"]);
        assert_eq!(parse_backends("helia"), vec!["helia"]);
        assert_eq!(parse_backends("nostr,helia"), vec!["nostr", "helia"]);
        assert_eq!(parse_backends("MQTT, nostr,mqtt"), vec!["mqtt", "nostr"]);
        // the old placeholder default means "decentralised"
        assert_eq!(resolve("wss://<mac>.<tailnet>.ts.net:8443/signal", None), SignalMode::Backends(all.clone()));
        assert_eq!(resolve("auto", Some("nostr")), SignalMode::Backends(vec!["nostr"]));
        // the URL parameter beats the stored setting; ws(s) URL selects the Mac server
        assert_eq!(
            resolve("auto", Some("ws://127.0.0.1:8788/signal")),
            SignalMode::Legacy("ws://127.0.0.1:8788/signal".to_owned())
        );
        assert_eq!(resolve("wss://m.ts.net/signal", Some("")), SignalMode::Legacy("wss://m.ts.net/signal".to_owned()));
        assert_eq!(relay_addr("pocagi.example", None), "/dns4/relay.pocagi.example/tcp/443/wss");
        assert_eq!(relay_addr("www.pocagi.com", None), "/dns4/relay.pocagi.com/tcp/443/wss");
        assert_eq!(relay_addr("vps.tail0.ts.net", None), "/dns4/vps.tail0.ts.net/tcp/8443/wss");
        assert_eq!(upgrade_stored_relay("/dns4/pocagi.com/tcp/8443/wss", "pocagi.com").as_deref(), Some("/dns4/relay.pocagi.com/tcp/443/wss"));
        assert_eq!(upgrade_stored_relay("/ip4/1.2.3.4/tcp/1/ws", "pocagi.com"), None, "a typed address stays");
        assert_eq!(upgrade_stored_relay("/dns4/v.ts.net/tcp/8443/wss", "v.ts.net"), None);
        assert_eq!(relay_addr("p1.pocagi.com.localhost", None), "/ip4/127.0.0.1/tcp/9090/ws");
        assert_eq!(relay_addr("x", Some("/ip4/1.2.3.4/tcp/1/ws")), "/ip4/1.2.3.4/tcp/1/ws");
        assert_eq!(relay_addr("x", Some("nonsense")), "/dns4/relay.x/tcp/443/wss");
    }

    #[test]
    fn link_proof_round_trip_and_rejections() {
        use super::super::identity::{Identity, wire};
        use super::link_proof::{make, verify};
        let id = Identity::generate();
        let me = id.peer_id();
        wire::set_identity(id);
        let binding = "pocagi.link.v1|nostr|swarm|a|b|fp1|fp2";
        let proof = make(&me, binding);
        assert_eq!(verify(&proof), Some((me.clone(), binding.to_owned())));

        // changing the signed binding invalidates it
        let tampered = proof.replace("fp2", "fpX");
        assert_ne!(tampered, proof);
        assert_eq!(verify(&tampered), None);

        // claiming someone else's peer id fails (origin must be the key's hash)
        let forged = make("0123456789abcdef", binding);
        assert_eq!(verify(&forged), None);

        // not a link/setup binding: a real-looking envelope id is refused
        assert_eq!(verify(&make(&me, "some-message-id")), None);
        // garbage / unsigned
        assert_eq!(verify("not json"), None);
        wire::set_require_signed(None);
    }
}
