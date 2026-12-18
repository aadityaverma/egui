//! Shared widgets: polls and checklists that update for every peer.
//!
//! A reply's `radio` becomes a *poll* and its `checklist` a *checklist* when the
//! user shares it. Sharing publishes a [`Op::Create`]; every peer then holds the
//! widget on its board, and each vote / tick is an operation:
//!
//! - poll: one vote per peer, last-writer-wins by `(lamport, peer_id)`; the tally
//!   is derived from the winning votes.
//! - checklist: per-item last-writer-wins by the same stamp.
//!
//! Operations are idempotent and commutative, so duplicates, reordering and
//! peers that join late all converge. This module is pure (no I/O, no clock):
//! [`SharedBoard`] consumes and produces [`Wire`] messages, and `chat_swarm`
//! carries them.
//!
//! # Wire format
//! JSON, UTF-8, carried as the `body` of a `Payload::WidgetOp` inside an
//! `Envelope` of `Kind::Widget` (a kind the agent ignores). It goes through
//! `wire::encode`, so under `swarm-signed` the envelope is signed by the session
//! identity and a forged one is dropped by the transport.
//!
//! Compat: one version ago the same JSON rode as the bytes of a `Payload::Raw`
//! with `model_hint == Some(WIRE_HINT)` in a `Kind::Claim` envelope. That form
//! is still *accepted* ([`wire_from_envelope`]) but never sent.
//!
//! Authorship: [`SharedBoard::on_wire_from`] takes the envelope's `origin` and
//! rejects a vote (or tick) whose `peer` is not that origin, so a peer cannot
//! cast votes in someone else's name. Relayed state in a `sync` is held to the
//! same rule; a peer's votes reach a late joiner from that peer itself.
//!
//! ```json
//! {"v":1,"t":"op","op":{"op":"create","wid":"..","by":"peer","spec":{"kind":"poll","title":"?","options":["a","b"]}}}
//! {"v":1,"t":"op","op":{"op":"vote","wid":"..","peer":"p","option":1,"stamp":{"lamport":3,"peer":"p"}}}
//! {"v":1,"t":"op","op":{"op":"check","wid":"..","item":0,"checked":true,"stamp":{"lamport":4,"peer":"p"}}}
//! {"v":1,"t":"sync_req"}
//! {"v":1,"t":"sync","ops":[ ...ops... ]}
//! ```

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `Payload::Raw::model_hint` marking a widget message.
pub const WIRE_HINT: &str = "pocagi.widget.v1";

/// Pull the widget message and its sender out of an envelope: the current
/// `Kind::Widget` form, or the legacy `Claim`/`Raw` form. `None` for anything
/// else, for undecodable bodies, and for `me`'s own echo.
pub fn wire_from_envelope(
    env: &super::swarm::proto::Envelope,
    me: &str,
) -> Option<(String, Wire)> {
    use super::swarm::proto::{Kind, Payload};
    if env.origin == me {
        return None;
    }
    let wire = match (&env.kind, &env.payload) {
        (Kind::Widget, Payload::WidgetOp { body, .. }) => Wire::from_bytes(body.as_bytes())?,
        (Kind::Claim, Payload::Raw { bytes, model_hint })
            if model_hint.as_deref() == Some(WIRE_HINT) =>
        {
            Wire::from_bytes(bytes)?
        }
        _ => return None,
    };
    Some((env.origin.clone(), wire))
}

/// The envelope payload for `wire`.
pub fn widget_payload(wire: &Wire) -> super::swarm::proto::Payload {
    super::swarm::proto::Payload::WidgetOp {
        v: 1,
        body: String::from_utf8(wire.to_bytes()).unwrap_or_default(),
    }
}

pub const MAX_WIDGETS: usize = 50;
pub const MAX_OPTIONS: usize = 12;
pub const MAX_ITEMS: usize = 50;
pub const MAX_VOTERS: usize = 256;
const MAX_ORPHANS: usize = 200;
const MAX_TEXT: usize = 200;

pub type Wid = String;

/// Total order of writes: higher wins, ties broken by peer id.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Stamp {
    pub lamport: u64,
    pub peer: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Spec {
    Poll { title: String, options: Vec<String> },
    Checklist { title: String, items: Vec<String> },
}

impl Spec {
    /// Bound and trim what came off the wire.
    fn sanitized(self) -> Option<Self> {
        let clean = |s: String| s.chars().take(MAX_TEXT).collect::<String>();
        match self {
            Self::Poll { title, options } if options.len() >= 2 => Some(Self::Poll {
                title: clean(title),
                options: options.into_iter().take(MAX_OPTIONS).map(clean).collect(),
            }),
            Self::Checklist { title, items } if !items.is_empty() => Some(Self::Checklist {
                title: clean(title),
                items: items.into_iter().take(MAX_ITEMS).map(clean).collect(),
            }),
            _ => None,
        }
    }

    fn slots(&self) -> usize {
        match self {
            Self::Poll { options, .. } => options.len(),
            Self::Checklist { items, .. } => items.len(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Create {
        wid: Wid,
        by: String,
        spec: Spec,
    },
    Vote {
        wid: Wid,
        peer: String,
        option: usize,
        stamp: Stamp,
    },
    Check {
        wid: Wid,
        item: usize,
        checked: bool,
        stamp: Stamp,
    },
}

impl Op {
    /// Whether `origin` may have sent this op as its own: a vote or tick is
    /// only valid from the peer whose stamp it carries. (`Create` is content,
    /// first writer wins, and is relayed in syncs.)
    fn authored_by(&self, origin: &str) -> bool {
        match self {
            Self::Create { .. } => true,
            Self::Vote { peer, stamp, .. } => peer == origin && stamp.peer == origin,
            Self::Check { stamp, .. } => stamp.peer == origin,
        }
    }

    fn wid(&self) -> &str {
        match self {
            Self::Create { wid, .. } | Self::Vote { wid, .. } | Self::Check { wid, .. } => wid,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Body {
    Op { op: Op },
    SyncReq,
    Sync { ops: Vec<Op> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wire {
    pub v: u8,
    #[serde(flatten)]
    pub body: Body,
}

impl Wire {
    pub fn new(body: Body) -> Self {
        Self { v: 1, body }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let w: Self = serde_json::from_slice(bytes).ok()?;
        (w.v == 1).then_some(w)
    }
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A widget id every peer agrees on, derived from where it came from (the
/// sharing peer, its turn and the node path) -- not from the model's JSON.
pub fn widget_id(peer: &str, turn: usize, path: &str) -> Wid {
    format!("w{:016x}", fnv1a(&format!("{peer}|{turn}|{path}")))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Widget {
    pub wid: Wid,
    pub by: String,
    pub spec: Spec,
    /// Poll: peer -> winning (stamp, option).
    #[serde(default)]
    pub votes: BTreeMap<String, (Stamp, usize)>,
    /// Checklist: item -> winning (stamp, checked).
    #[serde(default)]
    pub checks: BTreeMap<usize, (Stamp, bool)>,
    /// Newest remote change, for the UI ("abcd voted B"). Not persisted.
    #[serde(skip)]
    pub last_remote: Option<String>,
}

impl Widget {
    /// Votes per option (poll).
    pub fn tally(&self) -> Vec<usize> {
        let n = self.spec.slots();
        let mut t = vec![0; n];
        for (_, opt) in self.votes.values() {
            if let Some(c) = t.get_mut(*opt) {
                *c += 1;
            }
        }
        t
    }

    pub fn checked(&self, item: usize) -> bool {
        self.checks.get(&item).is_some_and(|(_, c)| *c)
    }

    pub fn my_vote(&self, me: &str) -> Option<usize> {
        self.votes.get(me).map(|(_, o)| *o)
    }

    /// The compacted state as ops: bounded by options x voters / items.
    fn compact(&self) -> Vec<Op> {
        let mut ops = vec![Op::Create {
            wid: self.wid.clone(),
            by: self.by.clone(),
            spec: self.spec.clone(),
        }];
        for (peer, (stamp, option)) in &self.votes {
            ops.push(Op::Vote {
                wid: self.wid.clone(),
                peer: peer.clone(),
                option: *option,
                stamp: stamp.clone(),
            });
        }
        for (item, (stamp, checked)) in &self.checks {
            ops.push(Op::Check {
                wid: self.wid.clone(),
                item: *item,
                checked: *checked,
                stamp: stamp.clone(),
            });
        }
        ops
    }

    fn label(&self, op: &Op) -> String {
        match (op, &self.spec) {
            (Op::Vote { peer, option, .. }, Spec::Poll { options, .. }) => format!(
                "{} voted {}",
                short(peer),
                options.get(*option).map_or("?", String::as_str)
            ),
            (
                Op::Check {
                    item,
                    checked,
                    stamp,
                    ..
                },
                Spec::Checklist { items, .. },
            ) => format!(
                "{} {} {}",
                short(&stamp.peer),
                if *checked { "ticked" } else { "unticked" },
                items.get(*item).map_or("?", String::as_str)
            ),
            _ => String::new(),
        }
    }
}

fn short(peer: &str) -> String {
    peer.chars().take(4).collect()
}

/// Every shared widget in the conversation, and the protocol state around it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedBoard {
    pub widgets: Vec<Widget>,
    lamport: u64,
    /// Ops that arrived before their `Create`.
    #[serde(skip)]
    orphans: Vec<Op>,
    #[serde(skip)]
    outbox: Vec<Wire>,
}

impl SharedBoard {
    pub fn is_empty(&self) -> bool {
        self.widgets.is_empty()
    }

    pub fn get(&self, wid: &str) -> Option<&Widget> {
        self.widgets.iter().find(|w| w.wid == wid)
    }

    fn get_mut(&mut self, wid: &str) -> Option<&mut Widget> {
        self.widgets.iter_mut().find(|w| w.wid == wid)
    }

    /// Messages to publish; empties the queue.
    pub fn take_outbox(&mut self) -> Vec<Wire> {
        std::mem::take(&mut self.outbox)
    }

    /// Drop queued messages (no session: `announce` covers them on connect).
    pub fn discard_outbox(&mut self) {
        self.outbox.clear();
    }

    fn queue_op(&mut self, op: Op) {
        if self.outbox.len() < 500 {
            self.outbox.push(Wire::new(Body::Op { op }));
        }
    }

    fn tick_clock(&mut self, seen: u64) {
        self.lamport = self.lamport.max(seen);
    }

    /// Merge one op. Returns whether state changed. `remote` marks it for the UI.
    pub fn apply(&mut self, op: Op, remote: bool) -> bool {
        match op {
            Op::Create { wid, by, spec } => {
                if self.get(&wid).is_some() {
                    return false;
                }
                let Some(spec) = spec.sanitized() else {
                    return false;
                };
                if self.widgets.len() >= MAX_WIDGETS {
                    self.widgets.remove(0);
                }
                self.widgets.push(Widget {
                    wid: wid.clone(),
                    by,
                    spec,
                    votes: BTreeMap::new(),
                    checks: BTreeMap::new(),
                    last_remote: None,
                });
                let waiting: Vec<Op> = {
                    let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.orphans)
                        .into_iter()
                        .partition(|o| o.wid() == wid);
                    self.orphans = rest;
                    mine
                };
                for o in waiting {
                    self.apply(o, remote);
                }
                true
            }
            op => {
                let seen = match &op {
                    Op::Vote { stamp, .. } | Op::Check { stamp, .. } => stamp.lamport,
                    Op::Create { .. } => 0,
                };
                self.tick_clock(seen);
                let wid = op.wid().to_owned();
                let Some(w) = self.get_mut(&wid) else {
                    if self.orphans.len() < MAX_ORPHANS {
                        self.orphans.push(op);
                    }
                    return false;
                };
                let note = if remote { w.label(&op) } else { String::new() };
                let changed = match op {
                    Op::Vote {
                        peer,
                        option,
                        stamp,
                        ..
                    } => {
                        if !matches!(w.spec, Spec::Poll { .. }) || option >= w.spec.slots() {
                            false
                        } else if let Some((old, _)) = w.votes.get(&peer) {
                            if stamp > *old {
                                w.votes.insert(peer, (stamp, option));
                                true
                            } else {
                                false
                            }
                        } else if w.votes.len() < MAX_VOTERS {
                            w.votes.insert(peer, (stamp, option));
                            true
                        } else {
                            false
                        }
                    }
                    Op::Check {
                        item,
                        checked,
                        stamp,
                        ..
                    } => {
                        let stale = w.checks.get(&item).is_some_and(|(old, _)| stamp <= *old);
                        if !matches!(w.spec, Spec::Checklist { .. })
                            || item >= w.spec.slots()
                            || stale
                        {
                            false
                        } else {
                            w.checks.insert(item, (stamp, checked));
                            true
                        }
                    }
                    Op::Create { .. } => false,
                };
                if changed && remote {
                    w.last_remote = Some(note);
                }
                changed
            }
        }
    }

    /// Share a widget: creates it locally and queues the announcement.
    pub fn create(&mut self, wid: Wid, me: &str, spec: Spec) -> bool {
        let op = Op::Create {
            wid,
            by: me.to_owned(),
            spec,
        };
        if self.apply(op.clone(), false) {
            self.queue_op(op);
            true
        } else {
            false
        }
    }

    fn next_stamp(&mut self, me: &str) -> Stamp {
        self.lamport += 1;
        Stamp {
            lamport: self.lamport,
            peer: me.to_owned(),
        }
    }

    /// Cast (or change) my vote.
    pub fn vote(&mut self, wid: &str, me: &str, option: usize) {
        let stamp = self.next_stamp(me);
        let op = Op::Vote {
            wid: wid.to_owned(),
            peer: me.to_owned(),
            option,
            stamp,
        };
        if self.apply(op.clone(), false) {
            self.queue_op(op);
        }
    }

    /// Tick or untick an item.
    pub fn check(&mut self, wid: &str, me: &str, item: usize, checked: bool) {
        let stamp = self.next_stamp(me);
        let op = Op::Check {
            wid: wid.to_owned(),
            item,
            checked,
            stamp,
        };
        if self.apply(op.clone(), false) {
            self.queue_op(op);
        }
    }

    /// The whole board as compacted ops.
    pub fn snapshot(&self) -> Vec<Op> {
        self.widgets.iter().flat_map(Widget::compact).collect()
    }

    /// On connecting: ask others for their state and tell them mine.
    pub fn announce(&mut self) {
        self.outbox.push(Wire::new(Body::SyncReq));
        let ops = self.snapshot();
        if !ops.is_empty() {
            self.outbox.push(Wire::new(Body::Sync { ops }));
        }
    }

    /// A message from `origin` (the envelope's sender). Votes and ticks must be
    /// cast by the sender itself; anything else is dropped. Returns whether the
    /// board changed.
    pub fn on_wire_from(&mut self, origin: &str, wire: Wire) -> bool {
        let wire = match wire.body {
            Body::Op { op } => {
                if !op.authored_by(origin) {
                    return false;
                }
                Wire::new(Body::Op { op })
            }
            Body::Sync { ops } => Wire::new(Body::Sync {
                ops: ops.into_iter().filter(|o| o.authored_by(origin)).collect(),
            }),
            Body::SyncReq => wire,
        };
        self.on_wire(wire)
    }

    /// Handle a message from a peer, trusting its contents (local replays and
    /// tests). Network input goes through [`Self::on_wire_from`].
    pub fn on_wire(&mut self, wire: Wire) -> bool {
        match wire.body {
            Body::Op { op } => self.apply(op, true),
            Body::SyncReq => {
                let ops = self.snapshot();
                if !ops.is_empty() {
                    self.outbox.push(Wire::new(Body::Sync { ops }));
                }
                false
            }
            Body::Sync { ops } => {
                let mut changed = false;
                // Creates first, so the rest need not wait as orphans.
                let (creates, rest): (Vec<_>, Vec<_>) = ops
                    .into_iter()
                    .take(MAX_WIDGETS * (MAX_VOTERS + MAX_ITEMS + 1))
                    .partition(|o| matches!(o, Op::Create { .. }));
                for op in creates.into_iter().chain(rest) {
                    changed |= self.apply(op, true);
                }
                changed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll() -> Spec {
        Spec::Poll {
            title: "Lunch?".into(),
            options: vec!["pizza".into(), "sushi".into()],
        }
    }

    fn list() -> Spec {
        Spec::Checklist {
            title: "todo".into(),
            items: vec!["a".into(), "b".into()],
        }
    }

    fn deliver(from: &mut SharedBoard, to: &mut SharedBoard) {
        for w in from.take_outbox() {
            to.on_wire(w);
        }
    }

    #[test]
    fn a_widget_works_with_no_swarm_session() {
        let mut b = SharedBoard::default();
        assert!(b.create("w1".into(), "me", poll()));
        b.vote("w1", "me", 1);
        assert_eq!(b.get("w1").unwrap().tally(), vec![0, 1]);
        b.discard_outbox();
        assert!(b.take_outbox().is_empty());
    }

    #[test]
    fn concurrent_votes_converge_in_any_order() {
        let mut a = SharedBoard::default();
        a.create("w".into(), "pa", poll());
        let mut ops = vec![
            Op::Vote { wid: "w".into(), peer: "pa".into(), option: 0, stamp: Stamp { lamport: 1, peer: "pa".into() } },
            Op::Vote { wid: "w".into(), peer: "pb".into(), option: 1, stamp: Stamp { lamport: 1, peer: "pb".into() } },
            Op::Vote { wid: "w".into(), peer: "pc".into(), option: 1, stamp: Stamp { lamport: 2, peer: "pc".into() } },
        ];
        let mut x = a.clone();
        for o in &ops {
            x.apply(o.clone(), true);
        }
        ops.reverse();
        let mut y = a.clone();
        for o in &ops {
            y.apply(o.clone(), true);
        }
        assert_eq!(x.snapshot(), y.snapshot(), "same state; last_remote is UI-only");
        assert_eq!(x.get("w").unwrap().tally(), vec![1, 2]);
    }

    #[test]
    fn a_revote_replaces_the_earlier_vote_and_a_stale_one_loses() {
        let mut b = SharedBoard::default();
        b.create("w".into(), "me", poll());
        b.vote("w", "me", 0);
        b.vote("w", "me", 1);
        assert_eq!(b.get("w").unwrap().tally(), vec![0, 1], "one vote per peer");
        let stale = Op::Vote { wid: "w".into(), peer: "me".into(), option: 0, stamp: Stamp { lamport: 1, peer: "me".into() } };
        assert!(!b.apply(stale, true));
        assert_eq!(b.get("w").unwrap().my_vote("me"), Some(1));
    }

    #[test]
    fn checklist_conflicts_resolve_last_writer_wins_by_lamport_then_peer() {
        let mut b = SharedBoard::default();
        b.create("w".into(), "me", list());
        let at = |l, p: &str| Stamp { lamport: l, peer: p.into() };
        let chk = |c, s| Op::Check { wid: "w".into(), item: 0, checked: c, stamp: s };
        b.apply(chk(true, at(5, "pa")), true);
        b.apply(chk(false, at(4, "pz")), true);
        assert!(b.get("w").unwrap().checked(0), "older write loses");
        b.apply(chk(false, at(5, "pb")), true);
        assert!(!b.get("w").unwrap().checked(0), "tie broken by peer id");
        assert!(!b.get("w").unwrap().checked(1), "untouched item stays unchecked");
    }

    #[test]
    fn duplicate_ops_are_idempotent() {
        let mut b = SharedBoard::default();
        b.create("w".into(), "me", poll());
        let v = Op::Vote { wid: "w".into(), peer: "pb".into(), option: 1, stamp: Stamp { lamport: 3, peer: "pb".into() } };
        assert!(b.apply(v.clone(), true));
        let before = b.widgets.clone();
        assert!(!b.apply(v, true));
        assert!(!b.apply(Op::Create { wid: "w".into(), by: "x".into(), spec: poll() }, true));
        assert_eq!(b.widgets, before);
    }

    #[test]
    fn a_late_joiner_syncs_and_ops_before_create_are_kept() {
        let mut old = SharedBoard::default();
        old.create("w".into(), "pa", poll());
        old.vote("w", "pa", 0);
        old.create("c".into(), "pa", list());
        old.check("c", "pa", 1, true);
        old.discard_outbox();

        let mut late = SharedBoard::default();
        late.announce();
        deliver(&mut late, &mut old); // sync_req reaches the old peer
        deliver(&mut old, &mut late); // its reply reaches the joiner
        assert_eq!(late.get("w").unwrap().tally(), vec![1, 0]);
        assert!(late.get("c").unwrap().checked(1));

        // Reordered: a vote arrives before its create.
        let mut r = SharedBoard::default();
        r.on_wire(Wire::new(Body::Op {
            op: Op::Vote { wid: "q".into(), peer: "pz".into(), option: 1, stamp: Stamp { lamport: 1, peer: "pz".into() } },
        }));
        r.on_wire(Wire::new(Body::Op { op: Op::Create { wid: "q".into(), by: "pz".into(), spec: poll() } }));
        assert_eq!(r.get("q").unwrap().tally(), vec![0, 1]);
    }

    #[test]
    fn peers_converge_through_the_wire_and_report_what_changed() {
        let mut a = SharedBoard::default();
        let mut b = SharedBoard::default();
        a.create("w".into(), "pa", poll());
        deliver(&mut a, &mut b);
        b.vote("w", "pb", 1);
        deliver(&mut b, &mut a);
        assert_eq!(a.get("w").unwrap().tally(), vec![0, 1]);
        assert_eq!(a.get("w").unwrap().last_remote.as_deref(), Some("pb voted sushi"));
        assert_eq!(a.snapshot(), b.snapshot());
    }

    #[test]
    fn wire_round_trips_and_garbage_is_rejected() {
        let w = Wire::new(Body::Op {
            op: Op::Create { wid: "w".into(), by: "p".into(), spec: poll() },
        });
        assert_eq!(Wire::from_bytes(&w.to_bytes()), Some(w));
        assert!(Wire::from_bytes(b"not json").is_none());
        assert!(Wire::from_bytes(br#"{"v":2,"t":"sync_req"}"#).is_none());
    }

    #[test]
    fn hostile_input_is_bounded_and_state_persists() {
        let mut b = SharedBoard::default();
        assert!(!b.apply(Op::Create { wid: "x".into(), by: "p".into(), spec: Spec::Poll { title: "t".into(), options: vec!["only".into()] } }, true));
        b.create("w".into(), "me", poll());
        let bad = Op::Vote { wid: "w".into(), peer: "p".into(), option: 9, stamp: Stamp { lamport: 1, peer: "p".into() } };
        assert!(!b.apply(bad, true));
        b.vote("w", "me", 0);
        let back: SharedBoard = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
        assert_eq!(back.get("w").unwrap().tally(), vec![1, 0]);
    }

    #[test]
    fn widget_ids_are_stable_and_distinct() {
        assert_eq!(widget_id("p", 1, "0"), widget_id("p", 1, "0"));
        assert_ne!(widget_id("p", 1, "0"), widget_id("p", 1, "1"));
        assert_ne!(widget_id("p", 1, "0"), widget_id("q", 1, "0"));
    }

    #[test]
    fn both_envelope_forms_decode_and_nothing_else_does() {
        use crate::apps::swarm::proto::{Envelope, Kind, Payload};
        let w = Wire::new(Body::SyncReq);
        let env = |kind, payload| Envelope {
            msg_id: "m".into(),
            task_id: "t".into(),
            root_id: "t".into(),
            kind,
            origin: "peer".into(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: 1,
            path: vec![],
            payload,
        };
        let new = env(Kind::Widget, widget_payload(&w));
        assert_eq!(wire_from_envelope(&new, "me"), Some(("peer".into(), w.clone())));
        assert!(wire_from_envelope(&new, "peer").is_none(), "own echo");
        let old = env(Kind::Claim, Payload::Raw { bytes: w.to_bytes(), model_hint: Some(WIRE_HINT.into()) });
        assert_eq!(wire_from_envelope(&old, "me"), Some(("peer".into(), w.clone())));
        let wrong_kind = env(Kind::Task, widget_payload(&w));
        assert!(wire_from_envelope(&wrong_kind, "me").is_none());
        let bad_body = env(Kind::Widget, Payload::WidgetOp { v: 1, body: "nope".into() });
        assert!(wire_from_envelope(&bad_body, "me").is_none());
    }
}
