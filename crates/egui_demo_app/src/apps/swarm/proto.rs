//! Swarm protocol: envelopes, peer table, and the rules that bound autonomy.
//!
//! This module is deliberately free of I/O, of `wasm32`-only code, and of any
//! clock: every function that needs the time takes `now_ms`. That keeps the
//! interesting behaviour -- loop detection, hop exhaustion, fan-out caps, quorum
//! -- testable with plain `cargo test` on the host, where the transports and the
//! browser are not available.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Stable, persisted peer identity: 16 hex chars.
///
/// In signed mode (`swarm::identity`, enforced by the `swarm-signed` feature)
/// this is the first 8 bytes of SHA-256(ed25519 public key), so an envelope's
/// `origin` can be checked against the key that signed it. Without signing,
/// it is only a self-asserted label (currently a random value kept in
/// sessionStorage) and `origin`, `target` and `by` can be spoofed by anyone on
/// the hub.
pub type PeerId = String;

/// Ties every message to the work it belongs to.
pub type TaskId = String;

pub const HELLO_INTERVAL_MS: u64 = 5_000;

/// Three missed hellos and a peer is shown as stale.
pub const PEER_TTL_MS: u64 = 15_000;

/// How long a silent peer is kept before it is forgotten entirely.
///
/// Gossip is driven by the UI frame loop, and a browser downloading ~500 MB of
/// model stalls that loop for a minute or more. Dropping a peer at `PEER_TTL_MS`
/// therefore makes every peer disappear exactly when it is busiest, which reads
/// as "the swarm broke". Stale-but-remembered is the honest state.
pub const PEER_FORGET_MS: u64 = 180_000;

pub const DEFAULT_MAX_HOPS: u8 = 3;
pub const DEFAULT_MAX_FANOUT: usize = 3;
pub const DEFAULT_ROOT_BUDGET: usize = 12;
pub const DEFAULT_DEADLINE_MS: u64 = 60_000;
/// Three voters: with two, a vote can only agree or tie.
pub const DEFAULT_QUORUM: usize = 3;

/// A peer will not pick up unaddressed work while it is this busy.
pub const LOAD_ACCEPT_THRESHOLD: f32 = 0.75;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cap {
    Answer,
    Embed,
    Extract,
    Summarize,
    Translate,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Claim,
    Close,
    Hello,
    Result,
    /// Incremental tokens for a task, addressed to the aggregator/root so a
    /// UI or fan-out can render them live. Final chunks are still followed by
    /// a Result; the Result remains the authoritative completion.
    Token,
    Task,
    /// Root invitation: here is the work, bid if you can take it.
    Offer,
    /// Peer response to an `Offer`: accept with capabilities, or decline.
    Bid,
    /// Root assignment: this peer owns this attempt for `lease_ms`.
    Assign,
    /// Peer acknowledgement of an `Assign`.
    Ack,
    /// Peer decline with a reason (used by `Bid` and by `Assign` rejections).
    Reject,
    /// Shared-widget operation ([`Payload::WidgetOp`]). The agent ignores it;
    /// the chat's shared-widgets board consumes it. Older peers drop an
    /// envelope of an unknown kind, so it is invisible to them.
    Widget,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// Enough results arrived.
    Quorum,
    /// The root ran out of task budget.
    BudgetExhausted,
    /// Wall clock passed the deadline without quorum.
    Expired,
    /// A human pressed stop.
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Payload {
    Hello {
        nickname: String,
        model_id: String,
        model_ready: bool,
        caps: Vec<Cap>,
        load: f32,
        tok_per_s: f32,
        /// Context chars the peer can accept; older peers omit it (0).
        #[serde(default)]
        max_ctx: u32,
    },
    /// Free-form "what do you think about X".
    Opine {
        topic: String,
    },
    /// A slice of a larger context plus what to do with it.
    Chunk {
        chunk: String,
        instruction: String,
    },
    /// A named capability invocation.
    Call {
        cap: Cap,
        args: String,
    },
    /// Opaque bytes for a peer holding a particular model.
    Raw {
        #[serde(with = "serde_bytes_b64")]
        bytes: Vec<u8>,
        model_hint: Option<String>,
    },
    Result {
        text: String,
        by: PeerId,
        partial: bool,
        /// Attempt that produced this result; 0 for pre-lease peers.
        #[serde(default)]
        attempt: u32,
        /// The answer was generated from this peer's private files (see
        /// `swarm/files.rs`); the vote prefers such answers. Older peers omit it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        grounded: bool,
    },
    /// One streamed delta. `seq` is per `(task_id, attempt)`; `final` marks
    /// the last chunk but does not replace the authoritative Result.
    Token {
        attempt: u32,
        seq: u64,
        text: String,
        is_final: bool,
    },
    Close {
        reason: CloseReason,
    },
    /// Root invitation to bid on a task.
    Offer {
        text: String,
        caps: Vec<Cap>,
        max_ctx: u32,
        deadline: u64,
        attempt: u32,
    },
    /// Peer response: capabilities and an accept/decline decision.
    Bid {
        peer: PeerId,
        model_id: String,
        tok_per_s: f32,
        load: f32,
        max_ctx: u32,
        accept: bool,
        reason: Option<RejectReason>,
        /// Which offer attempt this bid answers; older peers omit it (0).
        #[serde(default)]
        attempt: u32,
    },
    /// Root assignment: peer runs this attempt for `lease_ms`.
    Assign {
        attempt: u32,
        lease_ms: u64,
    },
    /// Peer ack that it accepted the assignment. With `upto` set it is
    /// instead a cumulative token ack from a stream's receiver: every `Token`
    /// batch with `seq < upto` was received in order (`u64::MAX` = stop
    /// sending, the stream is closed or stale). Absent on old peers.
    Ack {
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upto: Option<u64>,
    },
    /// Lease heartbeat from the assignee to the root; the root extends its
    /// grant and replies with `RenewAck`.
    Renew {
        task_id: String,
        attempt: u32,
    },
    /// Root response to a lease heartbeat: the new expiry for this attempt.
    RenewAck {
        task_id: String,
        attempt: u32,
        expires_ms: u64,
    },
    /// Decline with a reason (also carries an attempt so stale rejects are ignored).
    Reject {
        attempt: u32,
        reason: RejectReason,
    },
    /// End-to-end sealed inner payload (see `swarm/crypto.rs`). Only ever on the
    /// wire; `identity::wire::decode` replaces it with the opened payload.
    Sealed {
        /// Format version.
        v: u8,
        /// Hex 12-byte AEAD nonce of `ct`.
        nonce: String,
        /// Hex ChaCha20-Poly1305 ciphertext of the JSON-encoded inner `Payload`.
        ct: String,
        /// One wrapped content key per recipient.
        #[serde(default)]
        keys: Vec<SealedKey>,
    },
    /// A shared-widget message: `body` is the JSON of `shared_widgets::Wire`.
    /// `v` versions this envelope form (the body carries its own version too).
    WidgetOp {
        #[serde(default = "widget_op_v1")]
        v: u8,
        body: String,
    },
}

fn widget_op_v1() -> u8 {
    1
}

/// The content key of a [`Payload::Sealed`], wrapped for one recipient.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SealedKey {
    pub to: PeerId,
    /// Hex AEAD(wrap key, content key).
    pub ct: String,
}

/// Base64 so `Raw` survives a JSON transport without ballooning.
mod serde_bytes_b64 {
    use serde::{Deserialize as _, Deserializer, Serializer};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    let idx = ((n >> (18 - 6 * i)) & 0x3F) as usize;
                    out.push(ALPHABET[idx] as char);
                } else {
                    out.push('=');
                }
            }
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        let mut out = Vec::with_capacity(text.len() / 4 * 3);
        let mut acc = 0u32;
        let mut bits = 0u32;
        for ch in text.bytes() {
            if ch == b'=' {
                break;
            }
            let Some(idx) = ALPHABET.iter().position(|&a| a == ch) else {
                continue;
            };
            acc = (acc << 6) | idx as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((acc >> bits) & 0xFF) as u8);
            }
        }
        Ok(out)
    }
}

/// The single message type on the wire. Every transport carries exactly this.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Envelope {
    /// Idempotency key. Transports may duplicate; handling must not.
    pub msg_id: String,
    pub task_id: TaskId,
    /// Groups a task with everything it spawned, so one `Close` stops a subtree.
    pub root_id: TaskId,
    pub kind: Kind,
    pub origin: PeerId,
    /// `Some` is an `@` address that only that peer may execute.
    pub target: Option<PeerId>,
    pub hops: u8,
    pub max_hops: u8,
    /// Absolute ms since epoch. Expired envelopes are dropped everywhere.
    pub deadline: u64,
    /// Peers already visited, for cycle detection.
    pub path: Vec<PeerId>,
    pub payload: Payload,
}

impl Envelope {
    #[inline]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.deadline
    }

    /// Hops left before this branch must stop delegating.
    #[inline]
    pub fn hops_remaining(&self) -> u8 {
        self.max_hops.saturating_sub(self.hops)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PeerInfo {
    pub peer_id: PeerId,
    pub nickname: String,
    pub model_id: String,
    pub model_ready: bool,
    pub caps: Vec<Cap>,
    pub load: f32,
    pub tok_per_s: f32,
    /// Context chars advertised by the peer; 0 means "unknown".
    pub max_ctx: u32,
    pub last_seen_ms: u64,
}

impl PeerInfo {
    #[inline]
    pub fn is_stale(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_seen_ms) > PEER_TTL_MS
    }

    /// Display form used by the peer panel and `@` completion.
    pub fn label(&self) -> String {
        format!("{}#{}", self.nickname, short(&self.peer_id))
    }
}

pub fn short(peer_id: &str) -> String {
    peer_id.chars().take(4).collect()
}

/// Live view of who is out there, rebuilt from `Hello` gossip.
#[derive(Default)]
pub struct PeerTable {
    peers: HashMap<PeerId, PeerInfo>,
}

impl PeerTable {
    pub fn observe(&mut self, env: &Envelope, now_ms: u64) {
        let Payload::Hello {
            nickname,
            model_id,
            model_ready,
            caps,
            load,
            tok_per_s,
            max_ctx,
        } = &env.payload
        else {
            return;
        };

        self.peers.insert(
            env.origin.clone(),
            PeerInfo {
                peer_id: env.origin.clone(),
                nickname: nickname.clone(),
                model_id: model_id.clone(),
                model_ready: *model_ready,
                caps: caps.clone(),
                load: *load,
                tok_per_s: *tok_per_s,
                max_ctx: *max_ctx,
                last_seen_ms: now_ms,
            },
        );
    }

    /// Forget peers that have been silent long enough to be genuinely gone.
    /// Merely stale peers are kept; see [`PEER_FORGET_MS`].
    pub fn expire(&mut self, now_ms: u64) {
        self.peers
            .retain(|_, p| now_ms.saturating_sub(p.last_seen_ms) <= PEER_FORGET_MS);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn get(&self, peer_id: &str) -> Option<&PeerInfo> {
        self.peers.get(peer_id)
    }

    /// Sorted for a stable UI -- a peer list that reorders every frame is unusable.
    pub fn sorted(&self) -> Vec<&PeerInfo> {
        let mut out: Vec<_> = self.peers.values().collect();
        out.sort_by(|a, b| a.nickname.cmp(&b.nickname).then(a.peer_id.cmp(&b.peer_id)));
        out
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// Resolve an `@name` typed by a human. Exact nickname first, then
    /// `nickname#abcd`, then a unique prefix -- ambiguous prefixes resolve to
    /// nothing rather than to an arbitrary peer.
    pub fn resolve(&self, mention: &str) -> Option<&PeerInfo> {
        let needle = mention.trim_start_matches('@');

        if let Some(hit) = self.peers.values().find(|p| p.nickname == needle) {
            return Some(hit);
        }
        if let Some(hit) = self.peers.values().find(|p| p.label() == needle) {
            return Some(hit);
        }

        let mut matches = self
            .peers
            .values()
            .filter(|p| p.nickname.starts_with(needle));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
}

/// Why a peer declined to run a task. Surfaced in the UI so a swarm that quietly
/// does nothing is distinguishable from one that is still working.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decline {
    Addressed,
    Busy,
    Expired,
    Loop,
    MissingCap,
    NotReady,
}

/// Why a peer declined an explicit assignment. Wire-safe and distinct from
/// `Decline`, which also covers routing decisions that don't apply to an assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    Busy,
    Overloaded,
    NoContext,
    NoCap,
    NotReady,
    Failed,
}

/// Everything a peer knows about itself when deciding whether to take work.
pub struct LocalState<'a> {
    pub peer_id: &'a str,
    pub caps: &'a [Cap],
    pub load: f32,
    pub model_ready: bool,
}

/// Should this peer execute this task? Pure, so every branch is unit-tested.
pub fn should_execute(env: &Envelope, me: &LocalState<'_>, now_ms: u64) -> Result<(), Decline> {
    if env.is_expired(now_ms) {
        return Err(Decline::Expired);
    }
    if env.path.iter().any(|p| p == me.peer_id) {
        return Err(Decline::Loop);
    }
    match &env.target {
        // An @addressed task belongs to exactly one peer.
        Some(target) if target != me.peer_id => return Err(Decline::Addressed),
        Some(_) => return Ok(()),
        None => {}
    }
    if !me.model_ready {
        return Err(Decline::NotReady);
    }
    if me.load >= LOAD_ACCEPT_THRESHOLD {
        return Err(Decline::Busy);
    }
    if let Payload::Call { cap, .. } = &env.payload {
        if !me.caps.contains(cap) {
            return Err(Decline::MissingCap);
        }
    }
    Ok(())
}

/// Backoff before claiming unaddressed work. Busier peers wait longer, which is
/// what stops every idle peer starting the same task at once. `jitter` is a
/// caller-supplied 0..1 random so this stays pure.
pub fn claim_delay_ms(load: f32, jitter: f32) -> u64 {
    let base = 150.0 + 600.0 * load.clamp(0.0, 1.0);
    (base * (0.5 + jitter.clamp(0.0, 1.0))) as u64
}

/// Tracks one root task: how much it has spawned, what came back, when to stop.
pub struct RootTracker {
    pub root_id: TaskId,
    pub budget: usize,
    pub quorum: usize,
    /// Voters the root can actually expect (known peers, or one assignee). The
    /// root closes once this many have answered even if it is below `quorum`,
    /// so a swarm with fewer live peers than `quorum` does not wait for the
    /// deadline. `None` = unknown; only `quorum` or the deadline closes.
    pub expected: Option<usize>,
    /// Absolute deadline of the task that opened this root, so a tick can expire
    /// it without the caller having to remember when it started.
    pub deadline_hint: u64,
    spawned: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    seen_msgs: HashMap<String, ()>,
    results: HashMap<TaskId, Vec<(PeerId, String)>>,
    /// `(task, peer)` results that were generated from the peer's private files.
    grounded: std::collections::HashSet<(TaskId, PeerId)>,
    closed: Option<CloseReason>,
}

impl RootTracker {
    pub fn new(root_id: TaskId) -> Self {
        Self {
            root_id,
            budget: DEFAULT_ROOT_BUDGET,
            quorum: DEFAULT_QUORUM,
            expected: None,
            deadline_hint: u64::MAX,
            spawned: 0,
            seen_msgs: HashMap::new(),
            results: HashMap::new(),
            grounded: std::collections::HashSet::new(),
            closed: None,
        }
    }

    /// Test/ops hook: the root may decide a single result is enough for a
    /// smoke run; production keeps the default quorum of three.
    pub fn set_quorum(&mut self, quorum: usize) {
        self.quorum = quorum.max(1);
    }

    /// Record how many voters this root can expect (at least one).
    pub fn set_expected(&mut self, expected: usize) {
        self.expected = Some(expected.max(1));
    }

    /// Results needed to close: `quorum`, capped by the voters expected.
    pub fn needed(&self) -> usize {
        self.expected.map_or(self.quorum, |e| e.min(self.quorum))
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.closed
    }

    /// True the first time this `msg_id` is seen. Transports duplicate; this is
    /// the single place that is allowed to care.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn accept_once(&mut self, msg_id: &str) -> bool {
        self.seen_msgs.insert(msg_id.to_owned(), ()).is_none()
    }

    /// Can this root spawn `n` more tasks, or is it out of budget?
    pub fn try_spawn(&mut self, n: usize) -> bool {
        if self.is_closed() || self.spawned + n > self.budget {
            if !self.is_closed() && self.spawned + n > self.budget {
                self.closed = Some(CloseReason::BudgetExhausted);
            }
            return false;
        }
        self.spawned += n;
        true
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spawned(&self) -> usize {
        self.spawned
    }

    /// Record a result. Returns the reason to close if this one closed the root.
    pub fn record_result(
        &mut self,
        task_id: &str,
        by: PeerId,
        text: String,
    ) -> Option<CloseReason> {
        if self.is_closed() {
            return None;
        }
        let slot = self.results.entry(task_id.to_owned()).or_default();
        // One result per peer per task: a duplicate must not count toward quorum.
        if slot.iter().any(|(p, _)| p == &by) {
            return None;
        }
        slot.push((by, text));

        if slot.len() >= self.needed() {
            self.closed = Some(CloseReason::Quorum);
            return Some(CloseReason::Quorum);
        }
        None
    }

    /// Remember that `by`'s result for `task_id` is file-grounded.
    pub fn mark_grounded(&mut self, task_id: &str, by: &str) {
        self.grounded.insert((task_id.to_owned(), by.to_owned()));
    }

    pub fn is_grounded(&self, task_id: &str, by: &str) -> bool {
        self.grounded.contains(&(task_id.to_owned(), by.to_owned()))
    }

    pub fn results_for(&self, task_id: &str) -> &[(PeerId, String)] {
        self.results.get(task_id).map_or(&[], Vec::as_slice)
    }

    /// Called on a tick. Closes the root if the wall clock passed the deadline
    /// without quorum, so a dead peer cannot hang the task forever.
    pub fn expire(&mut self, deadline: u64, now_ms: u64) -> Option<CloseReason> {
        if self.is_closed() || now_ms < deadline {
            return None;
        }
        self.closed = Some(CloseReason::Expired);
        Some(CloseReason::Expired)
    }

    pub fn cancel(&mut self) {
        if !self.is_closed() {
            self.closed = Some(CloseReason::Cancelled);
        }
    }
}

/// What a worker decided to do with a task it accepted.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Answer,
    Split(Vec<String>),
}

/// Parse the local model's routing choice.
///
/// The model is asked for `{"action":"answer"}` or
/// `{"action":"split","subtasks":[...]}`. A 0.5B model will regularly produce
/// neither, so **anything unparseable means answer locally**: the failure mode
/// has to be "do the work", never "spin".
pub fn parse_decision(raw: &str, hops_remaining: u8, max_fanout: usize) -> Decision {
    if hops_remaining == 0 {
        return Decision::Answer;
    }

    let Some(start) = raw.find('{') else {
        return Decision::Answer;
    };
    let Some(end) = raw.rfind('}') else {
        return Decision::Answer;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw[start..=end]) else {
        return Decision::Answer;
    };
    if value.get("action").and_then(serde_json::Value::as_str) != Some("split") {
        return Decision::Answer;
    }

    let subtasks: Vec<String> = value
        .get("subtasks")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(max_fanout)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if subtasks.is_empty() {
        Decision::Answer
    } else {
        Decision::Split(subtasks)
    }
}

/// Build the envelope a worker sends when delegating a subtask onward.
pub fn derive_subtask(
    parent: &Envelope,
    me: &str,
    msg_id: String,
    task_id: TaskId,
    instruction: String,
) -> Envelope {
    let mut path = parent.path.clone();
    path.push(me.to_owned());

    Envelope {
        msg_id,
        task_id,
        root_id: parent.root_id.clone(),
        kind: Kind::Task,
        origin: me.to_owned(),
        target: None,
        hops: parent.hops.saturating_add(1),
        max_hops: parent.max_hops,
        // Subtasks inherit the parent's absolute deadline; delegation cannot
        // extend the life of a root task.
        deadline: parent.deadline,
        path,
        payload: Payload::Opine { topic: instruction },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(target: Option<&str>, path: &[&str], deadline: u64) -> Envelope {
        Envelope {
            msg_id: "m1".into(),
            task_id: "t1".into(),
            root_id: "r1".into(),
            kind: Kind::Task,
            origin: "origin".into(),
            target: target.map(ToOwned::to_owned),
            hops: 0,
            max_hops: DEFAULT_MAX_HOPS,
            deadline,
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            payload: Payload::Opine { topic: "hi".into() },
        }
    }

    fn me(load: f32) -> LocalState<'static> {
        LocalState {
            peer_id: "me",
            caps: &[Cap::Answer, Cap::Summarize],
            load,
            model_ready: true,
        }
    }

    #[test]
    fn executes_unaddressed_task_when_idle() {
        assert_eq!(should_execute(&task(None, &[], 1_000), &me(0.0), 0), Ok(()));
    }

    #[test]
    fn refuses_task_addressed_to_someone_else() {
        assert_eq!(
            should_execute(&task(Some("other"), &[], 1_000), &me(0.0), 0),
            Err(Decline::Addressed)
        );
    }

    #[test]
    fn addressed_task_runs_even_when_busy() {
        // An explicit @mention is a command; load only gates opportunistic work.
        assert_eq!(
            should_execute(&task(Some("me"), &[], 1_000), &me(0.99), 0),
            Ok(())
        );
    }

    #[test]
    fn refuses_when_already_in_path() {
        assert_eq!(
            should_execute(&task(None, &["a", "me"], 1_000), &me(0.0), 0),
            Err(Decline::Loop)
        );
    }

    #[test]
    fn loop_check_precedes_addressing() {
        // Even an @addressed task must not revisit a peer, or a cycle survives.
        assert_eq!(
            should_execute(&task(Some("me"), &["me"], 1_000), &me(0.0), 0),
            Err(Decline::Loop)
        );
    }

    #[test]
    fn refuses_expired_task() {
        assert_eq!(
            should_execute(&task(None, &[], 500), &me(0.0), 500),
            Err(Decline::Expired)
        );
    }

    #[test]
    fn refuses_when_busy() {
        assert_eq!(
            should_execute(&task(None, &[], 1_000), &me(0.9), 0),
            Err(Decline::Busy)
        );
    }

    #[test]
    fn refuses_capability_it_lacks() {
        let mut env = task(None, &[], 1_000);
        env.payload = Payload::Call {
            cap: Cap::Translate,
            args: "fr".into(),
        };
        assert_eq!(should_execute(&env, &me(0.0), 0), Err(Decline::MissingCap));
    }

    #[test]
    fn hops_remaining_saturates() {
        let mut env = task(None, &[], 1_000);
        env.hops = 9;
        env.max_hops = 3;
        assert_eq!(env.hops_remaining(), 0);
    }

    #[test]
    fn exhausted_hops_force_a_local_answer() {
        let raw = r#"{"action":"split","subtasks":["a","b"]}"#;
        assert_eq!(parse_decision(raw, 0, 3), Decision::Answer);
    }

    #[test]
    fn split_is_capped_by_fanout() {
        let raw = r#"{"action":"split","subtasks":["a","b","c","d","e"]}"#;
        let Decision::Split(subs) = parse_decision(raw, 2, 3) else {
            panic!("expected split");
        };
        assert_eq!(subs.len(), 3);
    }

    #[test]
    fn unparseable_decision_answers_locally() {
        for raw in ["", "I think we should split this up!", "{oh no", "null"] {
            assert_eq!(parse_decision(raw, 3, 3), Decision::Answer, "raw: {raw:?}");
        }
    }

    #[test]
    fn split_with_no_usable_subtasks_answers_locally() {
        let raw = r#"{"action":"split","subtasks":["", "   "]}"#;
        assert_eq!(parse_decision(raw, 3, 3), Decision::Answer);
    }

    #[test]
    fn decision_tolerates_prose_around_the_json() {
        let raw = r#"Sure! {"action":"split","subtasks":["a"]} hope that helps"#;
        assert_eq!(parse_decision(raw, 3, 3), Decision::Split(vec!["a".into()]));
    }

    #[test]
    fn quorum_closes_the_root() {
        let mut root = RootTracker::new("r1".into());
        assert_eq!(root.record_result("t1", "p1".into(), "a".into()), None);
        assert_eq!(root.record_result("t1", "p2".into(), "b".into()), None);
        assert_eq!(
            root.record_result("t1", "p3".into(), "c".into()),
            Some(CloseReason::Quorum)
        );
        assert!(root.is_closed());
        assert_eq!(root.results_for("t1").len(), 3);
    }

    #[test]
    fn expected_voters_cap_the_quorum() {
        let mut root = RootTracker::new("r1".into());
        root.set_expected(2);
        assert_eq!(root.needed(), 2);
        assert_eq!(root.record_result("t1", "p1".into(), "a".into()), None);
        assert_eq!(
            root.record_result("t1", "p2".into(), "b".into()),
            Some(CloseReason::Quorum),
            "all expected voters answered"
        );
        let mut root = RootTracker::new("r2".into());
        root.set_expected(9);
        assert_eq!(root.needed(), DEFAULT_QUORUM, "expected never raises quorum");
    }

    #[test]
    fn duplicate_peer_result_does_not_reach_quorum() {
        let mut root = RootTracker::new("r1".into());
        root.record_result("t1", "p1".into(), "a".into());
        assert_eq!(
            root.record_result("t1", "p1".into(), "a again".into()),
            None
        );
        assert!(!root.is_closed());
    }

    #[test]
    fn msg_ids_are_accepted_once() {
        let mut root = RootTracker::new("r1".into());
        assert!(root.accept_once("m1"));
        assert!(!root.accept_once("m1"));
    }

    #[test]
    fn budget_bounds_total_spawned_tasks() {
        let mut root = RootTracker::new("r1".into());
        root.budget = 4;
        assert!(root.try_spawn(3));
        assert!(!root.try_spawn(3));
        assert_eq!(root.close_reason(), Some(CloseReason::BudgetExhausted));
        assert_eq!(root.spawned(), 3);
    }

    #[test]
    fn deadline_closes_a_root_that_never_reached_quorum() {
        let mut root = RootTracker::new("r1".into());
        assert_eq!(root.expire(1_000, 999), None);
        assert_eq!(root.expire(1_000, 1_000), Some(CloseReason::Expired));
    }

    #[test]
    fn closed_root_ignores_further_results() {
        let mut root = RootTracker::new("r1".into());
        root.cancel();
        assert_eq!(root.record_result("t1", "p1".into(), "x".into()), None);
    }

    #[test]
    fn subtask_inherits_deadline_and_extends_path() {
        let parent = task(None, &["a"], 5_000);
        let sub = derive_subtask(&parent, "me", "m2".into(), "t2".into(), "do x".into());
        assert_eq!(
            sub.deadline, 5_000,
            "delegation must not extend the deadline"
        );
        assert_eq!(sub.path, vec!["a".to_owned(), "me".to_owned()]);
        assert_eq!(sub.hops, 1);
        assert_eq!(sub.root_id, "r1");
    }

    #[test]
    fn worst_case_fanout_stays_within_budget() {
        // min(fanout^hops, budget) is the bound the design claims.
        let unbounded = DEFAULT_MAX_FANOUT.pow(u32::from(DEFAULT_MAX_HOPS));
        assert!(unbounded > DEFAULT_ROOT_BUDGET);
        let mut root = RootTracker::new("r".into());
        let mut spawned = 0;
        while root.try_spawn(1) {
            spawned += 1;
            assert!(spawned <= DEFAULT_ROOT_BUDGET);
        }
        assert_eq!(spawned, DEFAULT_ROOT_BUDGET);
    }

    #[test]
    fn stale_peers_are_kept_until_forget_window() {
        let mut table = PeerTable::default();
        let hello = Envelope {
            msg_id: "h".into(),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: "peer-a".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: "alice".into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.1,
                tok_per_s: 12.0,
                max_ctx: 8192,
            },
        };
        table.observe(&hello, 0);
        assert_eq!(table.len(), 1);

        table.expire(PEER_TTL_MS + 1);
        assert_eq!(
            table.len(),
            1,
            "a peer busy loading its model is stale, not gone"
        );
        assert!(
            table
                .get("peer-a")
                .is_some_and(|p| p.is_stale(PEER_TTL_MS + 1))
        );

        table.expire(PEER_FORGET_MS + 1);
        assert!(table.is_empty(), "forgotten once genuinely silent");
    }

    #[test]
    fn mentions_resolve_by_name_label_and_unique_prefix() {
        let mut table = PeerTable::default();
        for (id, nick) in [("aaaa1", "alice"), ("bbbb2", "bob")] {
            table.observe(
                &Envelope {
                    msg_id: id.into(),
                    task_id: "-".into(),
                    root_id: "-".into(),
                    kind: Kind::Hello,
                    origin: id.into(),
                    target: None,
                    hops: 0,
                    max_hops: 0,
                    deadline: u64::MAX,
                    path: vec![],
                    payload: Payload::Hello {
                        nickname: nick.into(),
                        model_id: "qwen".into(),
                        model_ready: true,
                        caps: vec![Cap::Answer],
                        load: 0.0,
                        tok_per_s: 1.0,
                        max_ctx: 8192,
                    },
                },
                0,
            );
        }

        assert_eq!(
            table.resolve("@alice").map(|p| p.peer_id.clone()),
            Some("aaaa1".into())
        );
        assert_eq!(
            table.resolve("alice#aaaa").map(|p| p.peer_id.clone()),
            Some("aaaa1".into())
        );
        assert_eq!(
            table.resolve("bo").map(|p| p.peer_id.clone()),
            Some("bbbb2".into())
        );
        assert_eq!(table.resolve("nobody"), None);
    }

    #[test]
    fn ambiguous_prefix_resolves_to_nothing() {
        let mut table = PeerTable::default();
        for (id, nick) in [("a1", "alice"), ("a2", "alicia")] {
            table.observe(
                &Envelope {
                    msg_id: id.into(),
                    task_id: "-".into(),
                    root_id: "-".into(),
                    kind: Kind::Hello,
                    origin: id.into(),
                    target: None,
                    hops: 0,
                    max_hops: 0,
                    deadline: u64::MAX,
                    path: vec![],
                    payload: Payload::Hello {
                        nickname: nick.into(),
                        model_id: "q".into(),
                        model_ready: true,
                        caps: vec![],
                        load: 0.0,
                        tok_per_s: 0.0,
                        max_ctx: 8192,
                    },
                },
                0,
            );
        }
        assert_eq!(table.resolve("ali"), None, "must not pick arbitrarily");
    }

    #[test]
    fn busier_peers_back_off_longer() {
        assert!(claim_delay_ms(0.9, 0.5) > claim_delay_ms(0.0, 0.5));
    }

    #[test]
    fn envelope_round_trips_through_json() {
        let env = task(Some("x"), &["a"], 42);
        let text = serde_json::to_string(&env).expect("serialize");
        let back: Envelope = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(env, back);
    }

    #[test]
    fn raw_payload_round_trips_through_base64() {
        let mut env = task(None, &[], 1);
        env.payload = Payload::Raw {
            bytes: vec![0, 1, 2, 250, 251, 255],
            model_hint: Some("qwen".into()),
        };
        let text = serde_json::to_string(&env).expect("serialize");
        let back: Envelope = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(env, back);
    }
}
