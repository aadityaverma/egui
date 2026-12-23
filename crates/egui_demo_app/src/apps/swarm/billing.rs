//! Paid Priority lane, Stage 1 (mock credits): vouchers, receipts, buckets.
//!
//! Pure and host-testable: no I/O and no clock (callers pass `now_ms`). Wire
//! types live in `proto.rs` (always compiled); this module is the behaviour and
//! is gated by the `swarm-paid` feature. Amounts are integer millicredits
//! (1 credit = 1000 mc); there are no floats in signed bytes. Nothing here
//! touches money: a wallet adapter consumes the highest verified receipt.
//!
//! Signed bytes use their own domains, distinct from the envelope's
//! (`pocagi.swarm.envelope.v1\0`), so a signed envelope can never be replayed as
//! a voucher or receipt, or the reverse.

// Some helpers are only used by tests or by a host that enables a feature.
#![allow(dead_code)]

use super::identity::{hex_decode, peer_id_from_public_key, verify_hex, write_canonical, Identity};
use super::proto::{Lane, PayStopReason, PeerId, Receipt, Voucher};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};

pub const VOUCHER_DOMAIN: &[u8] = b"pocagi.swarm.voucher.v1\0";
pub const RECEIPT_DOMAIN: &[u8] = b"pocagi.swarm.receipt.v1\0";

pub const FREE_MAX_TOKENS: u32 = 256;
pub const PRIORITY_MAX_TOKENS: u32 = 2048;
pub const SESSION_MAX_TOKENS: u32 = 100_000;

/// Receipt cadence: the buyer signs every this many in-order tokens.
pub const RECEIPT_EVERY_DEFAULT: u32 = 64;
pub const RECEIPT_EVERY_MIN: u32 = 64;
pub const RECEIPT_EVERY_MAX: u32 = 128;
/// Tokens in one chunk that may be in flight beyond the receipt window.
pub const CHUNK_TOKENS: u32 = 16;
/// A provider with an exhausted window halts after this long without a receipt.
pub const RECEIPT_TIMEOUT_MS: u64 = 4_000;
/// A buyer stops signing after this long without a new in-order token.
pub const STALL_MS: u64 = 5_000;
/// Invalid receipts tolerated before the provider halts.
pub const MAX_INVALID_RECEIPTS: u32 = 3;

pub const MAX_CHANNELS: usize = 64;
pub const MAX_TOMBSTONES: usize = 128;
pub const MAX_BUCKETS: usize = 256;
/// A voucher or receipt JSON must fit in this many bytes.
pub const MAX_WIRE_BYTES: usize = 2048;
const MAX_MODEL_ID: usize = 128;
const MAX_RAIL: usize = 32;
const MAX_ID: usize = 128;

pub const BUCKET_CAPACITY: u32 = 512;
pub const BUCKET_REFILL_PER_S: u32 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BillErr {
    BadSig,
    Expired,
    WrongChannel,
    WrongProvider,
    Backwards,
    OverCap,
    AmountMismatch,
    /// `buyer_pk` does not hash to `buyer`, or the sender is not the buyer.
    Unbound,
    /// Task or attempt differs from the Assign envelope.
    Mismatch,
    /// Wrong version, oversized or malformed fields.
    Malformed,
    /// Voucher price is above the price the provider bid.
    PriceTooHigh,
    ZeroCap,
    TooManyChannels,
    /// The channel was closed (tombstoned).
    Closed,
    /// Renewal changes terms it may not change.
    BadRenewal,
}

fn cap_for(session: bool) -> u32 {
    if session {
        SESSION_MAX_TOKENS
    } else {
        PRIORITY_MAX_TOKENS
    }
}

/// `ceil(tokens * price_per_1k / 1000)` millicredits, saturating.
pub fn amount_for(tokens: u32, price_per_1k: u32) -> u64 {
    let n = u128::from(tokens) * u128::from(price_per_1k);
    u64::try_from(n.div_ceil(1000)).unwrap_or(u64::MAX)
}

pub fn clamp_receipt_every(n: u32) -> u32 {
    n.clamp(RECEIPT_EVERY_MIN, RECEIPT_EVERY_MAX)
}

/// The lane a buyer actually gets: a bid without lane fields comes from an old
/// peer that serves Free, so the buyer falls back to Free and is never charged.
pub fn resolve_bid_lane(requested: Lane, bid_lane: Lane) -> Lane {
    match (requested, bid_lane) {
        (Lane::Priority, Lane::Priority) => Lane::Priority,
        _ => Lane::Free,
    }
}

// ------------------------------------------------------------------ vouchers

/// Signed bytes: `VOUCHER_DOMAIN || canonical_json(voucher minus sig)`.
pub fn voucher_bytes(v: &Voucher) -> Vec<u8> {
    let mut val = serde_json::to_value(v).expect("voucher serialises");
    if let Some(m) = val.as_object_mut() {
        m.remove("sig");
    }
    let mut out = VOUCHER_DOMAIN.to_vec();
    write_canonical(&val, &mut out);
    out
}

/// Hex SHA-256 of the voucher's signed bytes; receipts bind to it.
pub fn voucher_hash(v: &Voucher) -> String {
    super::identity::hex_encode(&Sha256::digest(voucher_bytes(v)))
}

/// What the buyer decides; the rest of a [`Voucher`] is derived.
#[derive(Clone, Debug)]
pub struct VoucherTerms {
    pub provider: PeerId,
    pub task_id: String,
    pub attempt: u32,
    pub model_id: String,
    /// Clamped to the lane cap (task 2048, session 100 000).
    pub max_tokens: u32,
    pub price_per_1k: u32,
    pub rail: String,
    pub session: bool,
    /// Distinguishes channels with otherwise equal terms.
    pub nonce: u64,
    /// Lifetime from `now_ms`.
    pub ttl_ms: u64,
}

fn channel_id_for(buyer: &str, provider: &str, task_id: &str, attempt: u32, nonce: u64) -> String {
    let mut h = Sha256::new();
    for part in [buyer.as_bytes(), provider.as_bytes(), task_id.as_bytes()] {
        h.update((part.len() as u32).to_be_bytes());
        h.update(part);
    }
    h.update(attempt.to_be_bytes());
    h.update(nonce.to_be_bytes());
    super::identity::hex_encode(&h.finalize()[..8])
}

fn sign_voucher_with_channel(id: &Identity, terms: &VoucherTerms, channel_id: String, expires_ms: u64, max_tokens: u32) -> Voucher {
    let mut v = Voucher {
        v: 1,
        channel_id,
        task_id: terms.task_id.clone(),
        attempt: terms.attempt,
        buyer: id.peer_id(),
        provider: terms.provider.clone(),
        model_id: terms.model_id.clone(),
        max_tokens,
        price_per_1k: terms.price_per_1k,
        rail: terms.rail.clone(),
        expires_ms,
        session: terms.session,
        buyer_pk: super::identity::hex_encode(&id.public_key_bytes()),
        sig: String::new(),
    };
    v.sig = id.sign_hex(&voucher_bytes(&v));
    v
}

pub fn sign_voucher(id: &Identity, terms: &VoucherTerms, now_ms: u64) -> Voucher {
    let channel = channel_id_for(&id.peer_id(), &terms.provider, &terms.task_id, terms.attempt, terms.nonce);
    let cap = terms.max_tokens.min(cap_for(terms.session));
    sign_voucher_with_channel(id, terms, channel, now_ms.saturating_add(terms.ttl_ms), cap)
}

/// Session renewal: the same channel with a later expiry and cumulative cap
/// (see `leases::SessionLease::renewal_terms`).
pub fn renew_voucher(id: &Identity, old: &Voucher, expires_ms: u64, max_tokens: u32) -> Voucher {
    let terms = VoucherTerms {
        provider: old.provider.clone(),
        task_id: old.task_id.clone(),
        attempt: old.attempt,
        model_id: old.model_id.clone(),
        max_tokens: 0,
        price_per_1k: old.price_per_1k,
        rail: old.rail.clone(),
        session: old.session,
        nonce: 0,
        ttl_ms: 0,
    };
    sign_voucher_with_channel(id, &terms, old.channel_id.clone(), expires_ms, max_tokens.min(cap_for(old.session)))
}

/// What the provider knows when a voucher arrives on an `Assign`.
pub struct VerifyCtx<'a> {
    pub me: &'a str,
    /// The envelope's origin: must be the buyer.
    pub sender: &'a str,
    pub task_id: &'a str,
    pub attempt: u32,
    /// The price I bid; the voucher may not exceed it.
    pub my_price: u32,
    pub now_ms: u64,
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn verify_voucher(v: &Voucher, ctx: &VerifyCtx<'_>) -> Result<(), BillErr> {
    let wire_len = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
    if v.v != 1
        || wire_len > MAX_WIRE_BYTES
        || !is_hex(&v.channel_id, 16)
        || !is_hex(&v.buyer_pk, 64)
        || !is_hex(&v.sig, 128)
        || v.model_id.len() > MAX_MODEL_ID
        || v.rail.len() > MAX_RAIL
        || v.task_id.len() > MAX_ID
        || v.buyer.len() > MAX_ID
        || v.provider.len() > MAX_ID
    {
        return Err(BillErr::Malformed);
    }
    let pk: [u8; 32] = hex_decode(&v.buyer_pk).and_then(|b| b.try_into().ok()).ok_or(BillErr::Malformed)?;
    if peer_id_from_public_key(&pk) != v.buyer || v.buyer != ctx.sender {
        return Err(BillErr::Unbound);
    }
    if v.provider != ctx.me {
        return Err(BillErr::WrongProvider);
    }
    if v.task_id != ctx.task_id || v.attempt != ctx.attempt {
        return Err(BillErr::Mismatch);
    }
    if v.max_tokens == 0 {
        return Err(BillErr::ZeroCap);
    }
    if v.max_tokens > cap_for(v.session) {
        return Err(BillErr::OverCap);
    }
    if v.price_per_1k > ctx.my_price {
        return Err(BillErr::PriceTooHigh);
    }
    if ctx.now_ms >= v.expires_ms {
        return Err(BillErr::Expired);
    }
    if !verify_hex(&v.buyer_pk, &v.sig, &voucher_bytes(v)) {
        return Err(BillErr::BadSig);
    }
    Ok(())
}

// ------------------------------------------------------------------ receipts

/// Signed bytes: `RECEIPT_DOMAIN || canonical_json({channel_id, seq,
/// cumulative_tokens, cumulative_amount, voucher_hash})`.
pub fn receipt_bytes(r: &Receipt, voucher_hash: &str) -> Vec<u8> {
    let val = serde_json::json!({
        "channel_id": r.channel_id,
        "seq": r.seq,
        "cumulative_tokens": r.cumulative_tokens,
        "cumulative_amount": r.cumulative_amount,
        "voucher_hash": voucher_hash,
    });
    let mut out = RECEIPT_DOMAIN.to_vec();
    write_canonical(&val, &mut out);
    out
}

pub fn sign_receipt(id: &Identity, voucher: &Voucher, seq: u64, cumulative_tokens: u32) -> Receipt {
    let mut r = Receipt {
        channel_id: voucher.channel_id.clone(),
        seq,
        cumulative_tokens,
        cumulative_amount: amount_for(cumulative_tokens, voucher.price_per_1k),
        buyer_sig: String::new(),
    };
    r.buyer_sig = id.sign_hex(&receipt_bytes(&r, &voucher_hash(voucher)));
    r
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Buyer,
    Provider,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Accepted {
    New,
    /// Replay or older seq: ignored, no halt, no double credit.
    Duplicate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Emit {
    Go,
    Wait,
    Halt(PayStopReason),
}

#[derive(Clone, Debug)]
pub struct ChannelState {
    pub voucher: Voucher,
    pub role: Role,
    pub receipt_every: u32,
    pub last_seq: u64,
    /// Provider: tokens emitted. Buyer: tokens received in order.
    pub tokens_sent: u32,
    pub last_receipt: Option<Receipt>,
    /// Provider: when the receipt window was first exhausted.
    pub wait_since_ms: Option<u64>,
    /// Buyer: when the last new in-order token arrived.
    pub last_progress_ms: u64,
    pub invalid_count: u32,
    hash: String,
    prev_hash: Option<String>,
}

impl ChannelState {
    pub fn new(voucher: Voucher, role: Role, receipt_every: u32, now_ms: u64) -> Self {
        let hash = voucher_hash(&voucher);
        Self {
            voucher,
            role,
            receipt_every: clamp_receipt_every(receipt_every),
            last_seq: 0,
            tokens_sent: 0,
            last_receipt: None,
            wait_since_ms: None,
            last_progress_ms: now_ms,
            invalid_count: 0,
            hash,
            prev_hash: None,
        }
    }

    pub fn receipted_tokens(&self) -> u32 {
        self.last_receipt.as_ref().map_or(0, |r| r.cumulative_tokens)
    }

    /// Tokens emitted but not yet covered by a receipt.
    pub fn unpaid(&self) -> u32 {
        self.tokens_sent.saturating_sub(self.receipted_tokens())
    }

    /// Provider: record `n` tokens emitted.
    pub fn note_sent(&mut self, n: u32, now_ms: u64) {
        self.tokens_sent = self.tokens_sent.saturating_add(n);
        if self.unpaid() > self.receipt_every && self.wait_since_ms.is_none() {
            self.wait_since_ms = Some(now_ms);
        }
    }

    /// Buyer: record `n` new in-order tokens.
    pub fn note_received(&mut self, n: u32, now_ms: u64) {
        if n > 0 {
            self.tokens_sent = self.tokens_sent.saturating_add(n);
            self.last_progress_ms = now_ms;
        }
    }

    /// Buyer: remember a receipt it signed (it is already on the wire).
    pub fn note_signed(&mut self, r: &Receipt) {
        if r.seq > self.last_seq {
            self.last_seq = r.seq;
            self.last_receipt = Some(r.clone());
        }
    }

    pub fn next_seq(&self) -> u64 {
        self.last_seq + 1
    }

    pub fn stalled_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_progress_ms)
    }

    /// Provider side of a session renewal: take a fresher voucher for the same
    /// channel. Receipts signed against the previous voucher stay acceptable
    /// until the first one bound to the new voucher arrives.
    pub fn adopt_renewal(&mut self, new: Voucher, ctx: &VerifyCtx<'_>) -> Result<(), BillErr> {
        let old = &self.voucher;
        if new.channel_id != old.channel_id
            || new.buyer != old.buyer
            || new.buyer_pk != old.buyer_pk
            || new.provider != old.provider
            || new.price_per_1k != old.price_per_1k
            || new.rail != old.rail
            || !new.session
            || !old.session
            || new.expires_ms <= old.expires_ms
            || new.max_tokens != old.max_tokens // a renewal extends time, never the spendable cap
        {
            return Err(BillErr::BadRenewal);
        }
        verify_voucher(&new, ctx)?;
        self.prev_hash = Some(std::mem::replace(&mut self.hash, voucher_hash(&new)));
        self.voucher = new;
        Ok(())
    }

    /// Buyer side of a session renewal: sign future receipts against the
    /// renewed voucher (the provider accepts either hash until it adopts it).
    pub fn replace_voucher(&mut self, new: Voucher) {
        self.prev_hash = Some(std::mem::replace(&mut self.hash, voucher_hash(&new)));
        self.voucher = new;
    }

    /// Value to settle: the highest-seq verified receipt, nothing after it.
    pub fn settlement_amount(&self) -> u64 {
        self.last_receipt.as_ref().map_or(0, |r| r.cumulative_amount)
    }
}

/// Provider: judge a receipt. Mutates the state only on `Accepted::New`
/// (and counts invalid ones). Replays are idempotent.
pub fn verify_receipt(st: &mut ChannelState, r: &Receipt, now_ms: u64) -> Result<Accepted, BillErr> {
    let res = check_receipt(st, r, now_ms);
    match res {
        Ok(Accepted::New) => {
            st.last_seq = r.seq;
            st.last_receipt = Some(r.clone());
            st.wait_since_ms = (st.unpaid() > st.receipt_every).then_some(now_ms);
        }
        Ok(Accepted::Duplicate) | Err(BillErr::Expired) => {}
        Err(_) => st.invalid_count += 1,
    }
    res
}

fn check_receipt(st: &ChannelState, r: &Receipt, now_ms: u64) -> Result<Accepted, BillErr> {
    if r.channel_id != st.voucher.channel_id {
        return Err(BillErr::WrongChannel);
    }
    if r.seq <= st.last_seq {
        return Ok(Accepted::Duplicate);
    }
    if r.buyer_sig.len() > 128 || !is_hex(&r.buyer_sig, 128) {
        return Err(BillErr::BadSig);
    }
    let sig_ok = |hash: &str| verify_hex(&st.voucher.buyer_pk, &r.buyer_sig, &receipt_bytes(r, hash));
    if !sig_ok(&st.hash) && !st.prev_hash.as_deref().is_some_and(sig_ok) {
        return Err(BillErr::BadSig);
    }
    if now_ms >= st.voucher.expires_ms {
        return Err(BillErr::Expired);
    }
    if r.cumulative_tokens < st.receipted_tokens() {
        return Err(BillErr::Backwards);
    }
    if r.cumulative_tokens > st.tokens_sent || r.cumulative_tokens > st.voucher.max_tokens {
        return Err(BillErr::OverCap);
    }
    if r.cumulative_amount != amount_for(r.cumulative_tokens, st.voucher.price_per_1k) {
        return Err(BillErr::AmountMismatch);
    }
    Ok(Accepted::New)
}

/// Provider: may I emit the next chunk?
pub fn may_emit(st: &ChannelState, now_ms: u64) -> Emit {
    if st.invalid_count >= MAX_INVALID_RECEIPTS {
        return Emit::Halt(PayStopReason::Invalid);
    }
    if now_ms >= st.voucher.expires_ms {
        return Emit::Halt(PayStopReason::Cancelled);
    }
    if st.tokens_sent >= st.voucher.max_tokens {
        return Emit::Halt(PayStopReason::BudgetSpent);
    }
    // One chunk may be in flight beyond the window: sent - receipted <= every + CHUNK.
    if st.unpaid() <= st.receipt_every {
        return Emit::Go;
    }
    match st.wait_since_ms {
        Some(t) if now_ms.saturating_sub(t) >= RECEIPT_TIMEOUT_MS => Emit::Halt(PayStopReason::LateReceipt),
        _ => Emit::Wait,
    }
}

/// Buyer: should I sign a receipt now? Returns the cumulative token count to
/// sign when the in-order count crossed a multiple of `receipt_every` since the
/// last receipt, or on the final chunk when anything is unreceipted.
pub fn buyer_should_receipt(st: &ChannelState, in_order_tokens: u32, final_chunk: bool) -> Option<u32> {
    let n = in_order_tokens.min(st.voucher.max_tokens);
    let last = st.receipted_tokens();
    if n <= last {
        return None;
    }
    let every = st.receipt_every;
    (n / every > last / every || final_chunk).then_some(n)
}

/// Buyer: stop signing and send `PayStop`? `prefix_ok` is the verdict of
/// [`stream_prefix_ok`] (pass `true` when the request does not expect UI JSON).
pub fn buyer_should_stop(st: &ChannelState, now_ms: u64, prefix_ok: bool) -> Option<PayStopReason> {
    if !prefix_ok {
        return Some(PayStopReason::Invalid);
    }
    if st.stalled_ms(now_ms) >= STALL_MS {
        return Some(PayStopReason::Stalled);
    }
    if now_ms >= st.voucher.expires_ms {
        return Some(PayStopReason::Cancelled);
    }
    if st.tokens_sent >= st.voucher.max_tokens {
        return Some(PayStopReason::BudgetSpent);
    }
    None
}

/// Could `text` (the stream so far) still become valid UI JSON? A truncated
/// tail alone is fine; a prose or garbage start, a syntax error, or a complete
/// value that `parse_and_validate` cannot use is not. (`validate.rs` cannot
/// judge a prefix itself: a truncated reply and prose both come back as
/// `ParseFailed`, so this lives here.) Call only when the request expects UI JSON.
pub fn stream_prefix_ok(text: &str) -> bool {
    let t = text.trim_start();
    if t.is_empty() {
        return true;
    }
    let body = if let Some(rest) = t.strip_prefix("```") {
        // Optional info string (`json`), then the payload, up to a closing fence.
        let rest = rest
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            .trim_start();
        rest.find("```").map_or(rest, |i| &rest[..i])
    } else if "```".starts_with(t) {
        return true; // still typing the opening fence
    } else {
        t
    };
    let body = body.trim_start();
    if body.is_empty() {
        return true;
    }
    if !body.starts_with(['[', '{']) {
        return false;
    }
    match serde_json::Deserializer::from_str(body).into_iter::<serde_json::Value>().next() {
        None => true,
        Some(Err(e)) => e.is_eof(),
        Some(Ok(_)) => !crate::apps::ui_nodes::validate::parse_and_validate(text)
            .issues
            .contains(&crate::apps::ui_nodes::model::Issue::ParseFailed),
    }
}

// ------------------------------------------------------------------ channels

/// Open channels plus tombstones of closed ones (replay rejection). Bounded.
#[derive(Default)]
pub struct Channels {
    open: HashMap<String, ChannelState>,
    tombstones: VecDeque<String>,
    tombset: HashSet<String>,
    /// Receipts dropped for an unknown or closed channel.
    pub dropped: u32,
}

impl Channels {
    pub fn open(&mut self, st: ChannelState) -> Result<(), BillErr> {
        let id = st.voucher.channel_id.clone();
        if self.tombset.contains(&id) {
            return Err(BillErr::Closed);
        }
        if !self.open.contains_key(&id) && self.open.len() >= MAX_CHANNELS {
            return Err(BillErr::TooManyChannels);
        }
        self.open.insert(id, st);
        Ok(())
    }

    pub fn get(&self, channel_id: &str) -> Option<&ChannelState> {
        self.open.get(channel_id)
    }

    pub fn get_mut(&mut self, channel_id: &str) -> Option<&mut ChannelState> {
        self.open.get_mut(channel_id)
    }

    pub fn len(&self) -> usize {
        self.open.len()
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Close a channel; the returned state holds what to settle.
    pub fn close(&mut self, channel_id: &str) -> Option<ChannelState> {
        let st = self.open.remove(channel_id)?;
        if self.tombset.insert(channel_id.to_owned()) {
            self.tombstones.push_back(channel_id.to_owned());
            while self.tombstones.len() > MAX_TOMBSTONES {
                if let Some(old) = self.tombstones.pop_front() {
                    self.tombset.remove(&old);
                }
            }
        }
        Some(st)
    }

    pub fn on_receipt(&mut self, r: &Receipt, now_ms: u64) -> Result<Accepted, BillErr> {
        match self.open.get_mut(&r.channel_id) {
            Some(st) => verify_receipt(st, r, now_ms),
            None => {
                self.dropped = self.dropped.saturating_add(1);
                Err(if self.tombset.contains(&r.channel_id) { BillErr::Closed } else { BillErr::WrongChannel })
            }
        }
    }
}

// ------------------------------------------------------------- token buckets

/// Free-lane per-peer limiter, in milli-tokens so refill needs no floats.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    milli: u64,
    last_ms: u64,
}

impl TokenBucket {
    pub fn full(now_ms: u64) -> Self {
        Self { milli: u64::from(BUCKET_CAPACITY) * 1000, last_ms: now_ms }
    }

    pub fn refill(&mut self, now_ms: u64) {
        let dt = now_ms.saturating_sub(self.last_ms);
        self.last_ms = self.last_ms.max(now_ms);
        let cap = u64::from(BUCKET_CAPACITY) * 1000;
        self.milli = self.milli.saturating_add(dt.saturating_mul(u64::from(BUCKET_REFILL_PER_S))).min(cap);
    }

    /// All-or-nothing.
    pub fn take(&mut self, n: u32, now_ms: u64) -> bool {
        self.refill(now_ms);
        let need = u64::from(n) * 1000;
        if self.milli >= need {
            self.milli -= need;
            true
        } else {
            false
        }
    }

    pub fn refund(&mut self, n: u32, now_ms: u64) {
        self.refill(now_ms);
        let cap = u64::from(BUCKET_CAPACITY) * 1000;
        self.milli = self.milli.saturating_add(u64::from(n) * 1000).min(cap);
    }

    pub fn tokens(&self) -> u32 {
        (self.milli / 1000) as u32
    }
}

/// Buckets keyed by requesting peer, capped at `MAX_BUCKETS` (LRU eviction).
#[derive(Default)]
pub struct TokenBuckets {
    map: HashMap<PeerId, (TokenBucket, u64)>,
    tick: u64,
}

impl TokenBuckets {
    fn touch(&mut self, peer: &str, now_ms: u64) -> &mut TokenBucket {
        self.tick += 1;
        let tick = self.tick;
        if !self.map.contains_key(peer) && self.map.len() >= MAX_BUCKETS {
            if let Some(oldest) = self.map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                self.map.remove(&oldest);
            }
        }
        let e = self.map.entry(peer.to_owned()).or_insert_with(|| (TokenBucket::full(now_ms), tick));
        e.1 = tick;
        &mut e.0
    }

    /// Reserve `n` tokens for `peer`; `false` means `RateLimited`.
    pub fn take(&mut self, peer: &str, n: u32, now_ms: u64) -> bool {
        self.touch(peer, now_ms).take(n, now_ms)
    }

    /// Give back the unused part of a reservation.
    pub fn refund(&mut self, peer: &str, n: u32, now_ms: u64) {
        self.touch(peer, now_ms).refund(n, now_ms);
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn contains(&self, peer: &str) -> bool {
        self.map.contains_key(peer)
    }
}

#[cfg(test)]
mod tests {
    use super::super::leases::{SessionLease, SESSION_LEASE_MS};
    use super::*;

    const PRICE: u32 = 40; // millicredits per 1000 tokens

    struct Pair {
        buyer: Identity,
        provider: Identity,
    }

    fn pair() -> Pair {
        Pair { buyer: Identity::generate(), provider: Identity::generate() }
    }

    fn terms(p: &Pair) -> VoucherTerms {
        VoucherTerms {
            provider: p.provider.peer_id(),
            task_id: "t1".into(),
            attempt: 1,
            model_id: "qwen".into(),
            max_tokens: 2048,
            price_per_1k: PRICE,
            rail: "mock".into(),
            session: false,
            nonce: 7,
            ttl_ms: 30_000,
        }
    }

    fn ctx<'a>(p: &'a Pair, me: &'a str, sender: &'a str, now_ms: u64) -> VerifyCtx<'a> {
        let _ = p;
        VerifyCtx { me, sender, task_id: "t1", attempt: 1, my_price: PRICE, now_ms }
    }

    /// Provider-side channel state for a fresh voucher.
    fn provider_state(p: &Pair, now: u64) -> ChannelState {
        let v = sign_voucher(&p.buyer, &terms(p), now);
        ChannelState::new(v, Role::Provider, 64, now)
    }

    #[test]
    fn amount_rounds_up_and_saturates() {
        assert_eq!(amount_for(0, 40), 0);
        assert_eq!(amount_for(1, 40), 1);
        assert_eq!(amount_for(1000, 40), 40);
        assert_eq!(amount_for(1001, 40), 41);
        assert_eq!(amount_for(64, 40), 3); // 2.56 -> 3
        assert_eq!(amount_for(u32::MAX, u32::MAX), 18_446_744_065_119_618);
        assert!(amount_for(u32::MAX, u32::MAX) < u64::MAX);
    }

    #[test]
    fn voucher_roundtrip_verifies() {
        let p = pair();
        let v = sign_voucher(&p.buyer, &terms(&p), 1_000);
        assert_eq!(v.buyer, p.buyer.peer_id());
        assert_eq!(v.expires_ms, 31_000);
        assert_eq!(v.channel_id.len(), 16);
        let me = p.provider.peer_id();
        let from = p.buyer.peer_id();
        assert_eq!(verify_voucher(&v, &ctx(&p, &me, &from, 2_000)), Ok(()));
        // Survives JSON like it does on the wire, and stays under 2 KiB.
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.len() < MAX_WIRE_BYTES);
        let back: Voucher = serde_json::from_str(&json).unwrap();
        assert_eq!(verify_voucher(&back, &ctx(&p, &me, &from, 2_000)), Ok(()));
        // Any tampered term breaks the signature.
        let mut bad = v.clone();
        bad.max_tokens = 1;
        assert_eq!(verify_voucher(&bad, &ctx(&p, &me, &from, 2_000)), Err(BillErr::BadSig));
        let mut bad = v;
        bad.price_per_1k = 1;
        assert_eq!(verify_voucher(&bad, &ctx(&p, &me, &from, 2_000)), Err(BillErr::BadSig));
    }

    #[test]
    fn voucher_wrong_provider_rejected() {
        let p = pair();
        let v = sign_voucher(&p.buyer, &terms(&p), 0);
        let other = Identity::generate().peer_id();
        let from = p.buyer.peer_id();
        assert_eq!(verify_voucher(&v, &ctx(&p, &other, &from, 1)), Err(BillErr::WrongProvider));
        // Someone else presenting the buyer's voucher is not the buyer.
        let me = p.provider.peer_id();
        assert_eq!(verify_voucher(&v, &ctx(&p, &me, &other, 1)), Err(BillErr::Unbound));
    }

    #[test]
    fn voucher_expired_rejected() {
        let p = pair();
        let v = sign_voucher(&p.buyer, &terms(&p), 0);
        let (me, from) = (p.provider.peer_id(), p.buyer.peer_id());
        assert_eq!(verify_voucher(&v, &ctx(&p, &me, &from, 29_999)), Ok(()));
        assert_eq!(verify_voucher(&v, &ctx(&p, &me, &from, 30_000)), Err(BillErr::Expired));
    }

    #[test]
    fn voucher_task_or_attempt_mismatch_rejected() {
        let p = pair();
        let v = sign_voucher(&p.buyer, &terms(&p), 0);
        let (me, from) = (p.provider.peer_id(), p.buyer.peer_id());
        let mut c = ctx(&p, &me, &from, 1);
        c.task_id = "other";
        assert_eq!(verify_voucher(&v, &c), Err(BillErr::Mismatch));
        let mut c = ctx(&p, &me, &from, 1);
        c.attempt = 2;
        assert_eq!(verify_voucher(&v, &c), Err(BillErr::Mismatch));
        let mut c = ctx(&p, &me, &from, 1);
        c.my_price = PRICE - 1;
        assert_eq!(verify_voucher(&v, &c), Err(BillErr::PriceTooHigh));
    }

    #[test]
    fn voucher_caps_are_enforced() {
        let p = pair();
        let (me, from) = (p.provider.peer_id(), p.buyer.peer_id());
        let mut t = terms(&p);
        t.max_tokens = 1_000_000;
        let v = sign_voucher(&p.buyer, &t, 0);
        assert_eq!(v.max_tokens, PRIORITY_MAX_TOKENS, "signer clamps to the lane cap");
        // A hand-built voucher over the cap is refused (re-signed so only the cap is wrong).
        let mut big = v;
        big.max_tokens = 100_000;
        big.sig = p.buyer.sign_hex(&voucher_bytes(&big));
        assert_eq!(verify_voucher(&big, &ctx(&p, &me, &from, 1)), Err(BillErr::OverCap));
        let mut zero = big;
        zero.max_tokens = 0;
        zero.sig = p.buyer.sign_hex(&voucher_bytes(&zero));
        assert_eq!(verify_voucher(&zero, &ctx(&p, &me, &from, 1)), Err(BillErr::ZeroCap));
    }

    #[test]
    fn voucher_domain_separated_from_envelope_signature() {
        let p = pair();
        let (me, from) = (p.provider.peer_id(), p.buyer.peer_id());
        let v = sign_voucher(&p.buyer, &terms(&p), 0);
        // A signature made over the same JSON with the ENVELOPE domain is no voucher signature.
        let mut val = serde_json::to_value(&v).unwrap();
        val.as_object_mut().unwrap().remove("sig");
        let env_style = super::super::identity::canonical_bytes_value(&val);
        let mut forged = v.clone();
        forged.sig = p.buyer.sign_hex(&env_style);
        assert_eq!(verify_voucher(&forged, &ctx(&p, &me, &from, 1)), Err(BillErr::BadSig));
        // And the voucher signature does not verify as an envelope-domain signature.
        assert!(!verify_hex(&v.buyer_pk, &v.sig, &env_style));
        assert!(verify_hex(&v.buyer_pk, &v.sig, &voucher_bytes(&v)));
        // Receipts use yet another domain.
        assert_ne!(VOUCHER_DOMAIN, RECEIPT_DOMAIN);
    }

    #[test]
    fn receipt_signature_binds_voucher_hash() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(64, 0);
        // A receipt signed against a different voucher (same channel id, other terms) fails.
        let mut other_v = st.voucher.clone();
        other_v.price_per_1k = 1;
        other_v.sig = p.buyer.sign_hex(&voucher_bytes(&other_v));
        let r = sign_receipt(&p.buyer, &other_v, 1, 64);
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::BadSig));
        let r = sign_receipt(&p.buyer, &st.voucher.clone(), 1, 64);
        assert_eq!(verify_receipt(&mut st, &r, 1), Ok(Accepted::New));
        assert!(serde_json::to_string(&r).unwrap().len() < MAX_WIRE_BYTES);
    }

    #[test]
    fn forged_receipt_signature_rejected() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(64, 0);
        let mallory = Identity::generate();
        let r = sign_receipt(&mallory, &st.voucher.clone(), 1, 64);
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::BadSig));
        assert_eq!(st.settlement_amount(), 0);
        let mut r = sign_receipt(&p.buyer, &st.voucher.clone(), 1, 64);
        r.cumulative_amount += 1;
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::BadSig));
        let mut wrong = sign_receipt(&p.buyer, &st.voucher.clone(), 1, 64);
        wrong.channel_id = "ffffffffffffffff".into();
        assert_eq!(verify_receipt(&mut st, &wrong, 1), Err(BillErr::WrongChannel));
    }

    #[test]
    fn replayed_receipt_is_idempotent_no_double_credit() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(64, 0);
        let r = sign_receipt(&p.buyer, &st.voucher.clone(), 1, 64);
        assert_eq!(verify_receipt(&mut st, &r, 1), Ok(Accepted::New));
        let amount = st.settlement_amount();
        assert_eq!(amount, amount_for(64, PRICE));
        for _ in 0..5 {
            assert_eq!(verify_receipt(&mut st, &r, 2), Ok(Accepted::Duplicate));
        }
        assert_eq!(st.settlement_amount(), amount);
        assert_eq!(st.invalid_count, 0, "a replay never counts against the buyer");
    }

    #[test]
    fn backwards_seq_ignored_gap_seq_accepted() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(200, 0);
        let v = st.voucher.clone();
        // Gap: seq 1 lost, seq 3 arrives and wins.
        let r3 = sign_receipt(&p.buyer, &v, 3, 192);
        assert_eq!(verify_receipt(&mut st, &r3, 1), Ok(Accepted::New));
        // The late older receipt is ignored and cannot lower the settlement.
        let r1 = sign_receipt(&p.buyer, &v, 1, 64);
        assert_eq!(verify_receipt(&mut st, &r1, 2), Ok(Accepted::Duplicate));
        assert_eq!(st.last_seq, 3);
        assert_eq!(st.settlement_amount(), amount_for(192, PRICE));
        // Higher seq with fewer cumulative tokens is backwards.
        let bad = sign_receipt(&p.buyer, &v, 4, 128);
        assert_eq!(verify_receipt(&mut st, &bad, 3), Err(BillErr::Backwards));
    }

    #[test]
    fn cumulative_over_sent_or_over_cap_rejected() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(64, 0);
        let v = st.voucher.clone();
        // More tokens than I sent.
        let r = sign_receipt(&p.buyer, &v, 1, 65);
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::OverCap));
        // Over the voucher cap, even if "sent".
        st.note_sent(5_000, 0);
        let r = sign_receipt(&p.buyer, &v, 2, 2049);
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::OverCap));
        // Amount must be exactly the ceiling formula.
        let mut r = sign_receipt(&p.buyer, &v, 3, 64);
        r.cumulative_amount = 1;
        r.buyer_sig = p.buyer.sign_hex(&receipt_bytes(&r, &voucher_hash(&v)));
        assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::AmountMismatch));
        // Receipts after expiry are not accepted (and not counted as invalid).
        let before = st.invalid_count;
        let r = sign_receipt(&p.buyer, &v, 4, 64);
        assert_eq!(verify_receipt(&mut st, &r, 31_000), Err(BillErr::Expired));
        assert_eq!(st.invalid_count, before);
    }

    #[test]
    fn three_invalid_receipts_halt_provider() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(10, 0);
        let mallory = Identity::generate();
        for i in 1..=3u64 {
            assert_eq!(may_emit(&st, 1), Emit::Go);
            let r = sign_receipt(&mallory, &st.voucher.clone(), i, 10);
            assert_eq!(verify_receipt(&mut st, &r, 1), Err(BillErr::BadSig));
        }
        assert_eq!(may_emit(&st, 1), Emit::Halt(PayStopReason::Invalid));
    }

    #[test]
    fn late_receipt_halts_after_4s_with_partial_result_pure() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        // Chunks of 16 until the 64-token window is exhausted.
        let mut now = 0;
        while may_emit(&st, now) == Emit::Go {
            st.note_sent(CHUNK_TOKENS, now);
            now += 100;
        }
        assert_eq!(st.tokens_sent, 64 + CHUNK_TOKENS, "window plus one chunk in flight");
        let stalled_at = st.wait_since_ms.unwrap();
        assert_eq!(may_emit(&st, stalled_at + 3_999), Emit::Wait);
        assert_eq!(may_emit(&st, stalled_at + 4_000), Emit::Halt(PayStopReason::LateReceipt));
        // A receipt inside the window reopens the stream.
        let r = sign_receipt(&p.buyer, &st.voucher.clone(), 1, 64);
        assert_eq!(verify_receipt(&mut st, &r, stalled_at + 3_000), Ok(Accepted::New));
        assert_eq!(may_emit(&st, stalled_at + 3_000), Emit::Go);
        assert_eq!(st.wait_since_ms, None);
        // The provider is owed exactly what was receipted, not the 16 in flight.
        assert_eq!(st.settlement_amount(), amount_for(64, PRICE));
    }

    #[test]
    fn provider_halts_at_budget_and_expiry() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        st.note_sent(2048, 0);
        assert_eq!(may_emit(&st, 1), Emit::Halt(PayStopReason::BudgetSpent));
        let st = provider_state(&p, 0);
        assert_eq!(may_emit(&st, 30_000), Emit::Halt(PayStopReason::Cancelled));
    }

    #[test]
    fn drop_mid_stream_settles_last_receipt_only_pure() {
        let p = pair();
        let mut st = provider_state(&p, 0);
        let v = st.voucher.clone();
        st.note_sent(64, 0);
        assert_eq!(verify_receipt(&mut st, &sign_receipt(&p.buyer, &v, 1, 64), 1), Ok(Accepted::New));
        st.note_sent(48, 1); // streamed on, then the buyer vanished
        let mut ch = Channels::default();
        ch.open(st).unwrap();
        let settled = ch.close(&v.channel_id).unwrap();
        assert_eq!(settled.settlement_amount(), amount_for(64, PRICE), "tokens after the last receipt are unpaid");
        assert!(settled.unpaid() == 48);
        // The channel is closed: a late receipt is dropped and counted.
        let late = sign_receipt(&p.buyer, &v, 2, 112);
        assert_eq!(ch.on_receipt(&late, 2), Err(BillErr::Closed));
        assert_eq!(ch.dropped, 1);
        assert_eq!(ch.open(ChannelState::new(v, Role::Provider, 64, 0)), Err(BillErr::Closed));
    }

    #[test]
    fn channels_are_bounded() {
        let p = pair();
        let mut ch = Channels::default();
        for i in 0..MAX_CHANNELS {
            let mut t = terms(&p);
            t.nonce = i as u64;
            ch.open(ChannelState::new(sign_voucher(&p.buyer, &t, 0), Role::Provider, 64, 0)).unwrap();
        }
        let mut t = terms(&p);
        t.nonce = 9_999;
        let extra = ChannelState::new(sign_voucher(&p.buyer, &t, 0), Role::Provider, 64, 0);
        assert_eq!(ch.open(extra), Err(BillErr::TooManyChannels));
        assert_eq!(ch.len(), MAX_CHANNELS);
        // Tombstones are capped too.
        let ids: Vec<String> = (0..MAX_CHANNELS).map(|i| format!("{i:016x}")).collect();
        let mut ch = Channels::default();
        for round in 0..3 {
            for id in &ids {
                let mut v = sign_voucher(&p.buyer, &terms(&p), 0);
                v.channel_id = format!("{round}{}", &id[1..]);
                if ch.open(ChannelState::new(v.clone(), Role::Provider, 64, 0)).is_ok() {
                    ch.close(&v.channel_id);
                }
            }
        }
        assert!(ch.tombstones.len() <= MAX_TOMBSTONES && ch.tombset.len() <= MAX_TOMBSTONES);
    }

    fn buyer_state(p: &Pair, now: u64) -> ChannelState {
        let v = sign_voucher(&p.buyer, &terms(p), now);
        ChannelState::new(v, Role::Buyer, 64, now)
    }

    #[test]
    fn buyer_signs_every_window_and_on_final() {
        let p = pair();
        let mut st = buyer_state(&p, 0);
        assert_eq!(buyer_should_receipt(&st, 63, false), None);
        assert_eq!(buyer_should_receipt(&st, 64, false), Some(64));
        let r = sign_receipt(&p.buyer, &st.voucher.clone(), st.next_seq(), 64);
        st.note_signed(&r);
        assert_eq!(st.next_seq(), 2);
        assert_eq!(buyer_should_receipt(&st, 100, false), None);
        assert_eq!(buyer_should_receipt(&st, 128, false), Some(128));
        assert_eq!(buyer_should_receipt(&st, 100, true), Some(100), "final chunk is receipted");
        assert_eq!(buyer_should_receipt(&st, 64, true), None, "nothing new, nothing to sign");
        // Never signs beyond the voucher cap.
        assert_eq!(buyer_should_receipt(&st, 5_000, true), Some(2048));
    }

    #[test]
    fn receipt_every_clamped_to_64_128() {
        assert_eq!(clamp_receipt_every(1), 64);
        assert_eq!(clamp_receipt_every(64), 64);
        assert_eq!(clamp_receipt_every(100), 100);
        assert_eq!(clamp_receipt_every(128), 128);
        assert_eq!(clamp_receipt_every(10_000), 128);
        let p = pair();
        let st = ChannelState::new(sign_voucher(&p.buyer, &terms(&p), 0), Role::Buyer, 8, 0);
        assert_eq!(st.receipt_every, 64);
    }

    #[test]
    fn stall_5s_stops_buyer_signing() {
        let p = pair();
        let mut st = buyer_state(&p, 0);
        st.note_received(10, 1_000);
        assert_eq!(buyer_should_stop(&st, 5_999, true), None);
        assert_eq!(buyer_should_stop(&st, 6_000, true), Some(PayStopReason::Stalled));
        st.note_received(1, 6_500); // progress resets the clock
        assert_eq!(buyer_should_stop(&st, 7_000, true), None);
        st.note_received(1, 999_999);
        assert_eq!(buyer_should_stop(&st, 1_000_000, true), Some(PayStopReason::Cancelled), "voucher expired");
    }

    #[test]
    fn invalid_json_cutoff_stops_buyer_signing() {
        let p = pair();
        let st = buyer_state(&p, 0);
        let prose = "Sure! Here is your answer in plain words.";
        assert!(!stream_prefix_ok(prose));
        assert_eq!(buyer_should_stop(&st, 1, stream_prefix_ok(prose)), Some(PayStopReason::Invalid));
        assert!(!stream_prefix_ok(r#"[{"type":"text" "text":"missing comma"}]"#));
        assert!(!stream_prefix_ok("```json\nthis is not json"));
        // A complete value the validator cannot use at all.
        assert!(!stream_prefix_ok("[1,2,3]"));
    }

    #[test]
    fn truncated_but_recoverable_prefix_keeps_signing() {
        let p = pair();
        let st = buyer_state(&p, 0);
        let full = r#"[{"type":"text","text":"Hello there"},{"type":"stat","label":"Total","value":"5"}]"#;
        for end in 0..full.len() {
            if full.is_char_boundary(end) {
                assert!(stream_prefix_ok(&full[..end]), "prefix of length {end} is recoverable: {:?}", &full[..end]);
            }
        }
        assert!(stream_prefix_ok(full));
        assert!(stream_prefix_ok(""));
        assert!(stream_prefix_ok("  \n"));
        assert!(stream_prefix_ok("`"));
        assert!(stream_prefix_ok("```js"));
        assert!(stream_prefix_ok("```json\n[{\"type\":\"te"));
        assert!(stream_prefix_ok("{\"nodes\":[{\"type\":\"text\",\"text\":\"a\"},"));
        assert_eq!(buyer_should_stop(&st, 1, stream_prefix_ok("[{\"type\":\"te")), None);
    }

    #[test]
    fn old_provider_bid_without_lane_falls_back_to_free_not_charged() {
        // An old peer's Bid has no lane field: it parses as Free.
        assert_eq!(resolve_bid_lane(Lane::Priority, Lane::Free), Lane::Free);
        assert_eq!(resolve_bid_lane(Lane::Priority, Lane::Priority), Lane::Priority);
        assert_eq!(resolve_bid_lane(Lane::Free, Lane::Priority), Lane::Free, "never pay for a Free request");
        assert_eq!(resolve_bid_lane(Lane::Free, Lane::Free), Lane::Free);
    }

    #[test]
    fn free_bucket_rate_limits_and_refunds() {
        let mut b = TokenBucket::full(0);
        assert_eq!(b.tokens(), 512);
        assert!(b.take(512, 0));
        assert!(!b.take(1, 0));
        // 16 tokens per second, fractional progress is kept.
        assert!(!b.take(16, 999));
        assert!(b.take(16, 1_000));
        assert!(b.take(8, 1_500));
        assert!(!b.take(1, 1_500));
        b.refund(100, 1_500);
        assert_eq!(b.tokens(), 100);
        // Refill and refund never exceed capacity.
        b.refund(10_000, 1_500);
        assert_eq!(b.tokens(), 512);
        b.refill(10_000_000);
        assert_eq!(b.tokens(), 512);
        // Time never runs backwards.
        assert!(b.take(512, 10_000_000));
        assert!(!b.take(1, 5));
    }

    #[test]
    fn bucket_map_bounded_lru() {
        let mut bs = TokenBuckets::default();
        for i in 0..MAX_BUCKETS {
            assert!(bs.take(&format!("p{i}"), 512, 0));
        }
        assert_eq!(bs.len(), MAX_BUCKETS);
        // Touch p0 so p1 is the least recently used.
        assert!(!bs.take("p0", 1, 0));
        assert!(bs.take("new", 1, 0));
        assert_eq!(bs.len(), MAX_BUCKETS);
        assert!(bs.contains("p0") && !bs.contains("p1") && bs.contains("new"));
        for i in 0..1_000 {
            bs.take(&format!("flood{i}"), 1, 0);
        }
        assert_eq!(bs.len(), MAX_BUCKETS);
    }

    #[test]
    fn session_lease_expires_at_5min_or_100k_tokens() {
        let mut s = SessionLease::open("c".into(), 1_000);
        assert_eq!(s.expires_ms, 1_000 + SESSION_LEASE_MS);
        assert!(s.is_live(1_000 + SESSION_LEASE_MS - 1));
        assert!(!s.is_live(1_000 + SESSION_LEASE_MS));
        s.consume(60_000);
        assert!(s.is_live(2_000));
        s.consume(40_000);
        assert!(!s.is_live(2_000), "100k tokens spent");
        assert_eq!(s.used(), 100_000);
        s.consume(5);
        assert_eq!(s.tokens_left, 0);
        assert_eq!(s.renewal_terms(2_000, 20_000), None);
    }

    #[test]
    fn session_renew_ack_carries_fresh_voucher() {
        let p = pair();
        let (me, from) = (p.provider.peer_id(), p.buyer.peer_id());
        let mut t = terms(&p);
        t.session = true;
        t.max_tokens = SESSION_MAX_TOKENS;
        t.ttl_ms = 20_000;
        let v0 = sign_voucher(&p.buyer, &t, 0);
        assert_eq!(v0.max_tokens, SESSION_MAX_TOKENS);
        let mut st = ChannelState::new(v0.clone(), Role::Provider, 64, 0);
        st.note_sent(64, 0);
        assert_eq!(verify_receipt(&mut st, &sign_receipt(&p.buyer, &v0, 1, 64), 1), Ok(Accepted::New));

        let mut lease = SessionLease::open(v0.channel_id.clone(), 0);
        lease.consume(64);
        let (exp, cap) = lease.renewal_terms(15_000, 20_000).unwrap();
        assert_eq!(exp, 35_000);
        assert_eq!(cap, SESSION_MAX_TOKENS, "cap stays cumulative so receipts keep counting");
        let v1 = renew_voucher(&p.buyer, &v0, exp, cap);
        assert_eq!(v1.channel_id, v0.channel_id, "same channel across the session");
        assert!(v1.expires_ms > v0.expires_ms);
        assert_eq!(st.adopt_renewal(v1.clone(), &ctx(&p, &me, &from, 15_000)), Ok(()));
        // Receipts continue: seq 2 against the new voucher, cumulative keeps growing.
        st.note_sent(64, 15_000);
        assert_eq!(verify_receipt(&mut st, &sign_receipt(&p.buyer, &v1, 2, 128), 15_001), Ok(Accepted::New));
        // A receipt still in flight against the old voucher is not lost.
        st.note_sent(64, 15_002);
        assert_eq!(verify_receipt(&mut st, &sign_receipt(&p.buyer, &v0, 3, 192), 15_003), Ok(Accepted::New));
        // The renewal may not change price, channel or shrink the cap.
        let mut cheap = renew_voucher(&p.buyer, &v0, 40_000, SESSION_MAX_TOKENS);
        cheap.price_per_1k = 1;
        cheap.sig = p.buyer.sign_hex(&voucher_bytes(&cheap));
        assert_eq!(st.adopt_renewal(cheap, &ctx(&p, &me, &from, 15_000)), Err(BillErr::BadRenewal));
        // The session never outlives its end: at the end there is nothing to renew.
        assert_eq!(lease.renewal_terms(SESSION_LEASE_MS, 20_000), None);
        assert_eq!(lease.renewal_terms(SESSION_LEASE_MS - 5_000, 20_000).unwrap().0, SESSION_LEASE_MS);
    }

    /// Mock wallet: balances in millicredits, the same shape the JS bridge has.
    #[derive(Default)]
    struct MockWallet {
        balance: HashMap<String, u64>,
        held: HashMap<String, (String, u64)>,
    }

    impl MockWallet {
        fn reserve(&mut self, buyer: &str, channel: &str, amount: u64) -> bool {
            let b = self.balance.entry(buyer.to_owned()).or_default();
            if *b < amount {
                return false;
            }
            *b -= amount;
            self.held.insert(channel.to_owned(), (buyer.to_owned(), amount));
            true
        }

        /// Debit the final receipt, release the rest, credit the provider.
        fn settle(&mut self, channel: &str, provider: &str, final_amount: u64) {
            let (buyer, held) = self.held.remove(channel).unwrap();
            let pay = final_amount.min(held);
            *self.balance.entry(buyer).or_default() += held - pay;
            *self.balance.entry(provider.to_owned()).or_default() += pay;
        }
    }

    #[test]
    fn paid_stream_buyer_debited_equals_provider_credited() {
        let p = pair();
        let (buyer, provider) = (p.buyer.peer_id(), p.provider.peer_id());
        let mut wallet = MockWallet::default();
        wallet.balance.insert(buyer.clone(), 1_000_000);
        let v = sign_voucher(&p.buyer, &terms(&p), 0);
        assert!(wallet.reserve(&buyer, &v.channel_id, amount_for(v.max_tokens, v.price_per_1k)));
        let mut prov = ChannelState::new(v.clone(), Role::Provider, 64, 0);
        let mut buy = ChannelState::new(v.clone(), Role::Buyer, 64, 0);
        let mut now = 0u64;
        let mut total = 0u32;
        // Stream 300 tokens in chunks of 16 with a receipt per window.
        while total < 300 {
            match may_emit(&prov, now) {
                Emit::Go => {
                    prov.note_sent(CHUNK_TOKENS, now);
                    buy.note_received(CHUNK_TOKENS, now);
                    total += CHUNK_TOKENS;
                }
                Emit::Wait => panic!("buyer receipts promptly in this test"),
                Emit::Halt(r) => panic!("halted: {r:?}"),
            }
            let fin = total >= 300;
            if let Some(n) = buyer_should_receipt(&buy, buy.tokens_sent, fin) {
                let r = sign_receipt(&p.buyer, &v, buy.next_seq(), n);
                buy.note_signed(&r);
                assert!(verify_receipt(&mut prov, &r, now).is_ok());
            }
            now += 50;
        }
        let paid = prov.settlement_amount();
        assert_eq!(paid, amount_for(total, PRICE));
        wallet.settle(&v.channel_id, &provider, paid);
        assert_eq!(wallet.balance[&provider], paid);
        assert_eq!(1_000_000 - wallet.balance[&buyer], paid, "buyer debit equals provider credit");
        assert_eq!(buy.settlement_amount(), prov.settlement_amount());
    }

    #[test]
    fn offer_serves_lane_gates_priority() {
        use super::super::leases::Offer;
        let old = Offer { peer: "old".into(), ..Default::default() };
        let prio = Offer {
            peer: "new".into(),
            lane: Lane::Priority,
            price_per_1k: Some(40),
            accepted_rails: vec!["mock".into(), "upi".into()],
            ..Default::default()
        };
        assert!(old.serves(Lane::Free, None, "mock"));
        assert!(!old.serves(Lane::Priority, Some(100), "mock"), "old peers never get Priority offers");
        assert!(prio.serves(Lane::Priority, Some(40), "mock"));
        assert!(!prio.serves(Lane::Priority, Some(39), "mock"), "over budget");
        assert!(!prio.serves(Lane::Priority, None, "mock"));
        assert!(!prio.serves(Lane::Priority, Some(40), "evm-usdc"), "rail not accepted");
    }
}
