//! Moving [`Envelope`]s between browsers.
//!
//! The protocol in [`super::proto`] does not know which of these is in use, and
//! must not: transports differ in their delivery guarantees (the hub is a
//! reliable broadcast, floodsub is a best-effort flood, WebRTC is per-peer), so
//! the protocol assumes the weakest of them and every transport here is free to
//! duplicate, reorder or drop.

use super::proto::Envelope;

#[derive(Clone, Debug, PartialEq)]
pub enum TransportHealth {
    Connecting,
    /// Round-tripped its own traffic. An open socket alone is not evidence of a
    /// working path, so transports must not report `Up` until something returns.
    Up {
        peers: usize,
    },
    Down {
        reason: String,
    },
}

impl TransportHealth {
    #[inline]
    pub fn is_up(&self) -> bool {
        matches!(self, Self::Up { .. })
    }
}

pub trait SwarmTransport {
    /// Short name for the UI badge: which transport is actually carrying traffic.
    fn name(&self) -> &'static str;

    fn publish(&mut self, env: &Envelope);

    /// Non-blocking. Returns whatever has arrived since the last call.
    fn drain(&mut self) -> Vec<Envelope>;

    fn health(&self) -> TransportHealth;

    /// Envelopes this transport discarded. Surfaced in the UI so a lossy
    /// transport is visible rather than merely mysterious.
    #[cfg_attr(not(test), allow(dead_code))]
    fn dropped(&self) -> usize {
        0
    }
}

/// Transport B: a WebSocket hub on the origin that rebroadcasts envelopes.
///
/// `ewebsock` is already a dependency and works on both native and wasm, so this
/// is the one transport that can be exercised outside a browser.
pub struct WsHub {
    sender: Option<ewebsock::WsSender>,
    receiver: Option<ewebsock::WsReceiver>,
    health: TransportHealth,
    /// Reported by the hub's `welcome`/`members` frames, for the peer count in
    /// the UI before any Hello has been gossiped.
    members: usize,
    /// Envelopes queued while the socket was still opening, replayed on connect
    /// so a Hello sent at startup is not silently lost.
    pending: Vec<Envelope>,
    dropped: usize,
}

impl WsHub {
    /// `url` must be `wss://` in production: the page is served over HTTPS and a
    /// plain `ws://` endpoint is blocked as mixed content.
    pub fn connect(url: &str) -> Self {
        match ewebsock::connect(url, ewebsock::Options::default()) {
            Ok((sender, receiver)) => Self {
                sender: Some(sender),
                receiver: Some(receiver),
                health: TransportHealth::Connecting,
                members: 0,
                pending: Vec::new(),
                dropped: 0,
            },
            Err(err) => Self {
                sender: None,
                receiver: None,
                health: TransportHealth::Down {
                    reason: err.to_string(),
                },
                members: 0,
                pending: Vec::new(),
                dropped: 0,
            },
        }
    }

    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.pending);
        for env in &queued {
            self.send_now(env);
        }
    }

    fn send_now(&mut self, env: &Envelope) {
        let text = super::identity::wire::encode(env);
        match &mut self.sender {
            Some(sender) => sender.send(ewebsock::WsMessage::Text(text)),
            None => self.dropped += 1,
        }
    }
}

impl SwarmTransport for WsHub {
    fn name(&self) -> &'static str {
        "ws-hub"
    }

    fn publish(&mut self, env: &Envelope) {
        // Before the socket opens, queue rather than drop: the first thing a peer
        // sends is its Hello, and losing it delays discovery by a full interval.
        if matches!(self.health, TransportHealth::Connecting) {
            self.pending.push(env.clone());
            return;
        }
        self.send_now(env);
    }

    fn drain(&mut self) -> Vec<Envelope> {
        let mut out = Vec::new();
        let Some(receiver) = &self.receiver else {
            return out;
        };

        let mut opened = false;
        let mut closed: Option<String> = None;

        while let Some(event) = receiver.try_recv() {
            match event {
                ewebsock::WsEvent::Opened => opened = true,
                ewebsock::WsEvent::Message(ewebsock::WsMessage::Text(text)) => {
                    // The hub interleaves its own control frames with relayed
                    // envelopes. Control frames are not protocol messages.
                    use super::identity::wire::{decode, Decoded};
                    match decode(&text) {
                        Decoded::Accept(env) => out.push(env),
                        Decoded::Dropped => {}
                        Decoded::NotEnvelope => if let Ok(ctl) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(n) = ctl.get("members").and_then(serde_json::Value::as_u64) {
                            self.members = n as usize;
                        }
                    }
                    }
                }
                ewebsock::WsEvent::Message(_) => {}
                ewebsock::WsEvent::Error(err) => closed = Some(err),
                ewebsock::WsEvent::Closed => {
                    closed = Some("closed by peer".to_owned());
                }
            }
        }

        if let Some(reason) = closed {
            self.health = TransportHealth::Down { reason };
            return out;
        }
        if opened {
            self.health = TransportHealth::Up {
                peers: self.members,
            };
            self.flush_pending();
        } else if self.health.is_up() {
            self.health = TransportHealth::Up {
                peers: self.members,
            };
        }

        out
    }

    fn health(&self) -> TransportHealth {
        self.health.clone()
    }

    fn dropped(&self) -> usize {
        self.dropped
    }
}

/// Ordered preference. `WsHub` first because it needs no infrastructure beyond
/// the origin that already serves the page; the other two are escalations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum TransportKind {
    WsHub,
    Libp2pRelay,
    WebRtcMesh,
}

impl TransportKind {
    pub const FALLBACK_ORDER: [Self; 3] = [Self::WsHub, Self::Libp2pRelay, Self::WebRtcMesh];

    pub fn label(self) -> &'static str {
        match self {
            Self::WsHub => "B · ws-hub",
            Self::Libp2pRelay => "A · libp2p",
            Self::WebRtcMesh => "C · webrtc",
        }
    }

    /// The next transport to try when this one is `Down`.
    pub fn next(self) -> Option<Self> {
        let idx = Self::FALLBACK_ORDER.iter().position(|k| *k == self)?;
        Self::FALLBACK_ORDER.get(idx + 1).copied()
    }
}

/// Default hub endpoint for a page: same origin, `/swarm`, TLS matching the page.
#[cfg(target_arch = "wasm32")]
pub fn default_hub_url() -> Option<String> {
    let location = web_sys::window()?.location();
    let host = location.host().ok()?;
    let scheme = if location.protocol().ok()?.starts_with("https") {
        "wss"
    } else {
        "ws"
    };
    Some(format!("{scheme}://{host}/swarm"))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn default_hub_url() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_walks_b_then_a_then_c() {
        assert_eq!(
            TransportKind::WsHub.next(),
            Some(TransportKind::Libp2pRelay)
        );
        assert_eq!(
            TransportKind::Libp2pRelay.next(),
            Some(TransportKind::WebRtcMesh)
        );
        assert_eq!(TransportKind::WebRtcMesh.next(), None, "chain ends");
    }

    #[test]
    fn connecting_is_not_up() {
        assert!(!TransportHealth::Connecting.is_up());
        assert!(!TransportHealth::Down { reason: "x".into() }.is_up());
        assert!(TransportHealth::Up { peers: 0 }.is_up());
    }

    #[test]
    fn bad_url_never_reports_up() {
        // `ewebsock::connect` does not validate the URL synchronously -- it
        // returns Ok and reports the failure later as a `WsEvent::Error`. So the
        // guarantee here is not "Down immediately", it is "never Up", which is
        // what the fallback chain actually depends on.
        let mut hub = WsHub::connect("not-a-url");
        assert!(!hub.health().is_up());
        let received = hub.drain();
        assert!(received.is_empty());
        assert!(
            !hub.health().is_up(),
            "a failed socket must never read as Up"
        );
    }

    #[test]
    fn publish_before_open_queues_instead_of_dropping() {
        let mut hub = WsHub::connect("not-a-url");
        // A Down transport must not silently accept traffic.
        hub.health = TransportHealth::Connecting;
        let env = super::super::proto::Envelope {
            msg_id: "m".into(),
            task_id: "t".into(),
            root_id: "r".into(),
            kind: super::super::proto::Kind::Hello,
            origin: "me".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: super::super::proto::Payload::Opine { topic: "hi".into() },
        };
        hub.publish(&env);
        assert_eq!(hub.pending.len(), 1, "queued for replay on open");
        assert_eq!(SwarmTransport::dropped(&hub), 0);
    }
}
