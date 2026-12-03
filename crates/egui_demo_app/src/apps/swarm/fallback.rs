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
}
