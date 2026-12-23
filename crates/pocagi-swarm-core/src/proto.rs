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
    /// Buyer-signed payment receipt ([`Payload::Receipt`]), paid lane only.
    /// Older peers drop an envelope of an unknown kind.
    Receipt,
    /// Either side ends a paid channel ([`Payload::PayStop`]).
    PayStop,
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
        /// Lanes this peer sells: `Priority` means "both" (Priority peers also
        /// serve Free). Absent on the wire (and for older peers) is `Free`.
        #[serde(default, skip_serializing_if = "is_free")]
        lane: Lane,
        /// Model ids this peer can serve (`model_id` stays the loaded one).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<String>,
        /// Millicredits per 1000 tokens for the Priority lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        price_per_1k: Option<u32>,
        /// Payment rails this peer accepts; absent means mock only.
        #[serde(default = "mock_rails", skip_serializing_if = "is_mock_only")]
        accepted_rails: Vec<String>,
        /// Device capability advertised inside a team room (see `apps/team_rooms.rs`).
        /// Absent in the public swarm and for older peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room_caps: Option<RoomCaps>,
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
        /// Buyer terms (paid lane). All absent for a Free offer.
        #[serde(default, skip_serializing_if = "is_free")]
        lane: Lane,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_price_per_1k: Option<u32>,
        /// `None` = lane default (Free 256, Priority 2048).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rail: Option<String>,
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
        /// Lane the bidder will serve this at; absent (old peers) is `Free`.
        #[serde(default, skip_serializing_if = "is_free")]
        lane: Lane,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        price_per_1k: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rail: Option<String>,
    },
    /// Root assignment: peer runs this attempt for `lease_ms`.
    Assign {
        attempt: u32,
        lease_ms: u64,
        /// Buyer-signed spending authorisation; Priority only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voucher: Option<Voucher>,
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
        /// Session renewals carry a freshly signed voucher (later expiry).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voucher: Option<Voucher>,
    },
    /// Buyer's signed receipt for tokens received so far (paid lane).
    Receipt {
        attempt: u32,
        receipt: Receipt,
    },
    /// Either side ends a paid channel.
    PayStop {
        attempt: u32,
        channel_id: String,
        reason: PayStopReason,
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

/// Which queue a request is served from. `Free` is the default and is never
/// written to the wire, so a Free message is byte-identical to a pre-paid one.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    #[default]
    Free,
    Priority,
}

/// What a team-room member tells the room about its device.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomCaps {
    /// This browser has a usable WebGPU adapter.
    #[serde(default)]
    pub webgpu: bool,
    /// The member offers its GPU to answer room members' chat turns.
    #[serde(default)]
    pub lending: bool,
    /// Model tier label ("Instant", "Balanced", "Smart") when known; empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tier: String,
}

fn is_free(l: &Lane) -> bool {
    *l == Lane::Free
}

fn mock_rails() -> Vec<String> {
    vec!["mock".into()]
}

fn is_mock_only(v: &[String]) -> bool {
    v.len() == 1 && v[0] == "mock"
}

/// Buyer-signed authorisation for one channel to spend up to a cap on one
/// provider. Signed bytes: see `swarm/billing.rs` (`voucher_bytes`). Amounts
/// are integer millicredits (1 credit = 1000 mc); there are no floats.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Voucher {
    pub v: u8,
    pub channel_id: String,
    pub task_id: TaskId,
    pub attempt: u32,
    pub buyer: PeerId,
    pub provider: PeerId,
    pub model_id: String,
    pub max_tokens: u32,
    pub price_per_1k: u32,
    pub rail: String,
    pub expires_ms: u64,
    pub session: bool,
    pub buyer_pk: String,
    pub sig: String,
}

/// Buyer's signed running total for a channel. `seq` is strictly increasing.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Receipt {
    pub channel_id: String,
    pub seq: u64,
    pub cumulative_tokens: u32,
    /// Millicredits: ceil(cumulative_tokens * price_per_1k / 1000).
    pub cumulative_amount: u64,
    pub buyer_sig: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PayStopReason {
    LateReceipt,
    Invalid,
    Stalled,
    BudgetSpent,
    Cancelled,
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
    /// Lanes sold (`Priority` = both); `Free` for older peers.
    pub lane: Lane,
    pub models: Vec<String>,
    pub price_per_1k: Option<u32>,
    pub accepted_rails: Vec<String>,
    pub last_seen_ms: u64,
}

impl PeerInfo {
    /// A Priority offer may only be sent to a peer that advertised it; an old
    /// peer would ignore the fields and serve for free, or drop the envelope.
    #[allow(dead_code)] // consumed by the agent wiring (lane B1b)
    pub fn sells_priority(&self) -> bool {
        self.lane == Lane::Priority
    }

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
    /// Team-room capabilities from `Hello` (kept beside `PeerInfo` so that stays unchanged).
    room_caps: HashMap<PeerId, RoomCaps>,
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
            lane,
            models,
            price_per_1k,
            accepted_rails,
            room_caps,
        } = &env.payload
        else {
            return;
        };
        match room_caps {
            Some(c) => {
                self.room_caps.insert(env.origin.clone(), c.clone());
            }
            None => {
                self.room_caps.remove(&env.origin);
            }
        }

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
                lane: *lane,
                models: models.clone(),
                price_per_1k: *price_per_1k,
                accepted_rails: accepted_rails.clone(),
                last_seen_ms: now_ms,
            },
        );
    }

    /// Forget peers that have been silent long enough to be genuinely gone.
    /// Merely stale peers are kept; see [`PEER_FORGET_MS`].
    pub fn expire(&mut self, now_ms: u64) {
        self.peers
            .retain(|_, p| now_ms.saturating_sub(p.last_seen_ms) <= PEER_FORGET_MS);
        let peers = &self.peers;
        self.room_caps.retain(|id, _| peers.contains_key(id));
    }

    /// Team-room capabilities this peer last advertised, if any.
    pub fn room_caps(&self, peer_id: &str) -> Option<&RoomCaps> {
        self.room_caps.get(peer_id)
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
    /// Paid lane. A new provider sends these only to peers whose Bid/Offer
    /// carried the new fields (an old peer cannot parse them); else `Busy`.
    NoVoucher,
    BadVoucher,
    RateLimited,
    PriorityFull,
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
    #[test]
    fn room_caps_serialise_and_old_peers_interoperate() {
        // A Hello from an older peer has no room_caps: it parses, and is not a team member.
        let old = r#"{"t":"hello","nickname":"n","model_id":"m","model_ready":true,"caps":[],"load":0.0,"tok_per_s":1.0}"#;
        let p: super::Payload = serde_json::from_str(old).unwrap();
        assert!(matches!(&p, super::Payload::Hello { room_caps: None, .. }));
        // Without caps nothing new is written, so an older peer sees the exact old shape.
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("room_caps"));
        // With caps they round-trip, and a peer that ignores unknown fields still parses the rest.
        let caps = super::RoomCaps { webgpu: true, lending: true, tier: "Balanced".into() };
        let mut with = p.clone();
        if let super::Payload::Hello { room_caps, .. } = &mut with {
            *room_caps = Some(caps.clone());
        }
        let json = serde_json::to_string(&with).unwrap();
        assert!(json.contains("\"room_caps\""));
        assert_eq!(serde_json::from_str::<super::Payload>(&json).unwrap(), with);
        // Partial caps from a future peer default the missing bits to off.
        let partial: super::RoomCaps = serde_json::from_str(r#"{"webgpu":true}"#).unwrap();
        assert_eq!(partial, super::RoomCaps { webgpu: true, lending: false, tier: String::new() });
    }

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
                max_ctx: 8192, lane: Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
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
                        max_ctx: 8192, lane: Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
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
                        max_ctx: 8192, lane: Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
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

#[cfg(test)]
mod paid_wire_tests {
    use super::super::identity::{parse_and_verify, sign_envelope, Identity, VerifyError};
    use super::*;

    fn env(id: &Identity, payload: Payload) -> Envelope {
        Envelope {
            msg_id: "m1".into(),
            task_id: "t1".into(),
            root_id: "t1".into(),
            kind: Kind::Assign,
            origin: id.peer_id(),
            target: Some("peer-b".into()),
            hops: 0,
            max_hops: 3,
            deadline: 9_999,
            path: vec![],
            payload,
        }
    }

    fn free_hello() -> Payload {
        Payload::Hello {
            nickname: "alice".into(),
            model_id: "qwen".into(),
            model_ready: true,
            caps: vec![Cap::Answer],
            load: 0.25,
            tok_per_s: 12.5,
            max_ctx: 8192,
            lane: Lane::Free,
            models: vec![],
            price_per_1k: None,
            accepted_rails: vec!["mock".into()], room_caps: None,
        }
    }

    fn priority_hello() -> Payload {
        Payload::Hello {
            nickname: "alice".into(),
            model_id: "qwen".into(),
            model_ready: true,
            caps: vec![Cap::Answer],
            load: 0.25,
            tok_per_s: 12.5,
            max_ctx: 8192,
            lane: Lane::Priority,
            models: vec!["qwen".into(), "llama".into()],
            price_per_1k: Some(40),
            accepted_rails: vec!["mock".into(), "upi".into()], room_caps: None,
        }
    }

    fn voucher() -> Voucher {
        Voucher {
            v: 1,
            channel_id: "0011223344556677".into(),
            task_id: "t1".into(),
            attempt: 1,
            buyer: "peer-a".into(),
            provider: "peer-b".into(),
            model_id: "qwen".into(),
            max_tokens: 2048,
            price_per_1k: 40,
            rail: "mock".into(),
            expires_ms: 99_000,
            session: false,
            buyer_pk: "ab".repeat(32),
            sig: "cd".repeat(64),
        }
    }

    #[test]
    fn old_hello_without_lane_fields_deserialises_as_free() {
        let old = r#"{"t":"hello","nickname":"a","model_id":"m","model_ready":true,"caps":["answer"],"load":0.1,"tok_per_s":5.0,"max_ctx":100}"#;
        let p: Payload = serde_json::from_str(old).unwrap();
        let Payload::Hello { lane, models, price_per_1k, accepted_rails, .. } = p else {
            panic!("not a hello");
        };
        assert_eq!(lane, Lane::Free);
        assert!(models.is_empty());
        assert_eq!(price_per_1k, None);
        assert_eq!(accepted_rails, vec!["mock".to_owned()]);
        // Offer / Bid / Assign / RenewAck from an old peer parse as Free, no voucher.
        let offer: Payload = serde_json::from_str(r#"{"t":"offer","text":"x","caps":[],"max_ctx":0,"deadline":1,"attempt":1}"#).unwrap();
        assert!(matches!(offer, Payload::Offer { lane: Lane::Free, max_tokens: None, rail: None, .. }));
        let bid: Payload = serde_json::from_str(
            r#"{"t":"bid","peer":"p","model_id":"m","tok_per_s":1.0,"load":0.0,"max_ctx":1,"accept":true,"reason":null}"#,
        )
        .unwrap();
        assert!(matches!(bid, Payload::Bid { lane: Lane::Free, price_per_1k: None, .. }));
        let assign: Payload = serde_json::from_str(r#"{"t":"assign","attempt":1,"lease_ms":20000}"#).unwrap();
        assert!(matches!(assign, Payload::Assign { voucher: None, .. }));
        let ack: Payload = serde_json::from_str(r#"{"t":"renew_ack","task_id":"t","attempt":1,"expires_ms":5}"#).unwrap();
        assert!(matches!(ack, Payload::RenewAck { voucher: None, .. }));
    }

    #[test]
    fn free_hello_bytes_identical_to_pre_paid_golden() {
        // Captured from the wire format before the paid lane existed.
        let golden = r#"{"t":"hello","nickname":"alice","model_id":"qwen","model_ready":true,"caps":["answer"],"load":0.25,"tok_per_s":12.5,"max_ctx":8192}"#;
        assert_eq!(serde_json::to_string(&free_hello()).unwrap(), golden);
        let offer = Payload::Offer {
            text: "x".into(),
            caps: vec![],
            max_ctx: 0,
            deadline: 1,
            attempt: 1,
            lane: Lane::Free,
            max_price_per_1k: None,
            max_tokens: None,
            rail: None,
        };
        assert_eq!(
            serde_json::to_string(&offer).unwrap(),
            r#"{"t":"offer","text":"x","caps":[],"max_ctx":0,"deadline":1,"attempt":1}"#
        );
        let bid = Payload::Bid {
            peer: "p".into(),
            model_id: "m".into(),
            tok_per_s: 1.0,
            load: 0.0,
            max_ctx: 1,
            accept: true,
            reason: None,
            attempt: 1,
            lane: Lane::Free,
            price_per_1k: None,
            rail: None,
        };
        assert_eq!(
            serde_json::to_string(&bid).unwrap(),
            r#"{"t":"bid","peer":"p","model_id":"m","tok_per_s":1.0,"load":0.0,"max_ctx":1,"accept":true,"reason":null,"attempt":1}"#
        );
        assert_eq!(
            serde_json::to_string(&Payload::Assign { attempt: 1, lease_ms: 20_000, voucher: None }).unwrap(),
            r#"{"t":"assign","attempt":1,"lease_ms":20000}"#
        );
        assert_eq!(
            serde_json::to_string(&Payload::RenewAck { task_id: "t".into(), attempt: 1, expires_ms: 5, voucher: None }).unwrap(),
            r#"{"t":"renew_ack","task_id":"t","attempt":1,"expires_ms":5}"#
        );
    }

    #[test]
    fn priority_fields_roundtrip() {
        let p = priority_hello();
        let back: Payload = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        let a = Payload::Assign { attempt: 1, lease_ms: 1, voucher: Some(voucher()) };
        let back: Payload = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
        let r = Payload::Receipt {
            attempt: 1,
            receipt: Receipt { channel_id: "c".into(), seq: 1, cumulative_tokens: 64, cumulative_amount: 3, buyer_sig: "s".into() },
        };
        let back: Payload = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    /// What an old peer's typed code knows about `Assign` and `Hello`.
    #[derive(Deserialize, Serialize)]
    #[serde(tag = "t", rename_all = "snake_case")]
    enum OldPayload {
        Assign {
            attempt: u32,
            lease_ms: u64,
        },
        Hello {
            nickname: String,
            model_id: String,
            model_ready: bool,
            caps: Vec<Cap>,
            load: f32,
            tok_per_s: f32,
            #[serde(default)]
            max_ctx: u32,
        },
    }

    /// An old forwarder that re-serialises the payload through today's types
    /// (keeping `pk`/`sig`), the way a typed `Envelope` round trip would.
    fn reencode_like_old_peer(json: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
        let old: OldPayload = serde_json::from_value(v["payload"].clone()).unwrap();
        v["payload"] = serde_json::to_value(old).unwrap();
        v.to_string()
    }

    #[test]
    fn old_peer_ignores_voucher_and_receipt_kind() {
        let id = Identity::generate();
        // (1) A new Assign with a voucher parses on an old peer (unknown field
        // ignored) and its signature verifies over the received JSON.
        let json = sign_envelope(&id, env(&id, Payload::Assign { attempt: 1, lease_ms: 20_000, voucher: Some(voucher()) })).to_json();
        let (parsed, res) = parse_and_verify(&json).unwrap();
        assert_eq!(res, Ok(id.peer_id()));
        assert!(matches!(parsed.payload, Payload::Assign { voucher: Some(_), .. }));
        let old: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(serde_json::from_value::<OldPayload>(old["payload"].clone()).is_ok(), "old peer parses it");

        // (2) A receipt envelope has a kind an old peer does not know: it fails
        // to parse as an Envelope and is dropped, exactly like Kind::Widget.
        let mut rj: serde_json::Value = serde_json::from_str(&json).unwrap();
        rj["kind"] = "some_future_kind".into();
        assert!(serde_json::from_value::<Envelope>(rj).is_err());
        let rec = sign_envelope(
            &id,
            Envelope {
                kind: Kind::Receipt,
                payload: Payload::Receipt {
                    attempt: 1,
                    receipt: Receipt { channel_id: "c".into(), seq: 1, cumulative_tokens: 64, cumulative_amount: 3, buyer_sig: "s".into() },
                },
                ..env(&id, free_hello())
            },
        )
        .to_json();
        assert!(matches!(parse_and_verify(&rec), Some((_, Ok(_)))));
    }

    #[test]
    fn forwarded_by_old_peer_free_survives_priority_fields_do_not() {
        let id = Identity::generate();
        // Free traffic: nothing new on the wire, so a typed re-encode is lossless.
        let free = sign_envelope(&id, env(&id, free_hello())).to_json();
        let (_, res) = parse_and_verify(&reencode_like_old_peer(&free)).unwrap();
        assert_eq!(res, Ok(id.peer_id()), "Free message re-encoded by an old peer still verifies");
        let free_assign = sign_envelope(&id, env(&id, Payload::Assign { attempt: 1, lease_ms: 5, voucher: None })).to_json();
        assert_eq!(parse_and_verify(&reencode_like_old_peer(&free_assign)).unwrap().1, Ok(id.peer_id()));

        // Priority traffic: an old peer that re-serialises through its typed
        // payload drops the new fields and the original signature breaks.
        // That path does not exist in the live code (every envelope is built
        // by its origin and signed with the origin's key; transports and the
        // relay pass the received bytes through untouched), so the rule is:
        // new fields go only to peers that advertised them.
        let prio = sign_envelope(&id, env(&id, priority_hello())).to_json();
        assert_eq!(parse_and_verify(&prio).unwrap().1, Ok(id.peer_id()), "raw pass-through verifies");
        assert_eq!(
            parse_and_verify(&reencode_like_old_peer(&prio)).unwrap().1,
            Err(VerifyError::BadSignature),
            "typed re-encode by an old peer strips lane/price and breaks the signature"
        );
        let assign = sign_envelope(&id, env(&id, Payload::Assign { attempt: 1, lease_ms: 5, voucher: Some(voucher()) })).to_json();
        assert_eq!(parse_and_verify(&reencode_like_old_peer(&assign)).unwrap().1, Err(VerifyError::BadSignature));
    }

    #[test]
    fn peer_table_copies_lane_fields_and_gates_priority() {
        let id = Identity::generate();
        let mut table = PeerTable::default();
        table.observe(&env(&id, priority_hello()), 1);
        let p = table.get(&id.peer_id()).unwrap();
        assert_eq!((p.lane, p.price_per_1k), (Lane::Priority, Some(40)));
        assert_eq!(p.models, ["qwen", "llama"]);
        assert!(p.sells_priority());
        let old = Identity::generate();
        table.observe(&env(&old, free_hello()), 1);
        let p = table.get(&old.peer_id()).unwrap();
        assert!(!p.sells_priority());
        assert_eq!(p.accepted_rails, ["mock"]);
    }
}
