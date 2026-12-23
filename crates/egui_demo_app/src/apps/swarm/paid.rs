//! Paid Priority lane, agent side (mock credits only): the state the live agent
//! keeps per channel, and the wallet seam.
//!
//! Rust never touches money. The agent queues [`WalletCall`]s in an outbox the
//! host drains (`Agent::take_wallet_calls`), runs them against a [`Wallet`], and
//! feeds the [`WalletResult`]s back (`Agent::on_wallet_result`). The browser host
//! binds the same six calls to `window.pocagiBilling` (pocagi
//! `src/billing_bridge.js`); [`MockWallet`] is the host and test implementation.
//! Amounts are integer millicredits (1 credit = 1000 mc).
//!
//! Token unit: the billing unit is `ceil(chars / 4)` of the streamed text
//! ([`tokens_for_chars`]). Both sides count the same in-order text, so the buyer
//! can never sign more than the provider emitted. A rail that needs the model
//! tokenizer's count would replace this one function.

use super::agent::{lanes::LaneQueues, Completed};
use super::billing::{ChannelState, Channels, Role, TokenBuckets, RECEIPT_EVERY_DEFAULT};
use super::identity::Identity;
use super::leases::SessionLease;
use super::proto::{Envelope, PayStopReason, PeerId, TaskId};
use std::collections::{HashMap, VecDeque};

/// Characters per billed token.
pub const CHARS_PER_TOKEN: usize = 4;

/// Billed tokens for `chars` characters of streamed text.
pub fn tokens_for_chars(chars: usize) -> u32 {
    u32::try_from(chars.div_ceil(CHARS_PER_TOKEN)).unwrap_or(u32::MAX)
}

/// Millicredits as the credits the UI shows (`1234` -> `1.234`). Never a currency.
pub fn credits(mc: u64) -> String {
    format!("{}.{:03}", mc / 1000, mc % 1000)
}

/// The mock rail's name in vouchers, bids and `accepted_rails`.
pub const MOCK_RAIL: &str = "mock";

// ------------------------------------------------------------------- wallet

/// What the agent asks of a wallet. Keyed by `channel_id`; millicredits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalletCall {
    Balance,
    /// Hold `amount_mc` for a channel the buyer just opened.
    Reserve { channel_id: String, amount_mc: u64 },
    /// Buyer: debit the highest-seq receipt (`None`: nothing was signed) and
    /// release the rest of the hold. The rail adapter reads the receipt opaquely.
    Settle { channel_id: String, final_receipt_json: Option<String> },
    /// Drop a hold without settling.
    #[allow(dead_code)] // part of the wallet API; a halted channel settles instead of releasing
    Release { hold_id: String },
    /// Provider: credit what the highest verified receipt covers. Idempotent per
    /// `(channel, seq)`: a `seq` at or below one already credited is ignored, a
    /// higher one credits only the difference. `cap_mc` is the most the voucher's
    /// terms allow (`amount_for(max_tokens, price)`); the wallet never credits
    /// beyond it.
    Earn { channel_id: String, seq: u64, amount_mc: u64, cap_mc: u64 },
    /// Privacy meter: `bytes` of the user's files left the device (a spot check
    /// re-sent a document-derived prompt). Moves no money.
    MeterFiles { bytes: u64 },
    #[allow(dead_code)] // part of the wallet API; only the mock rail exists in this stage
    Rails,
}

/// A wallet's answer. Every variant that changes the balance carries the new one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalletResult {
    Balance(u64),
    /// `hold_id` is `None` when the balance could not cover the hold.
    Reserved { channel_id: String, hold_id: Option<String>, balance_mc: u64 },
    Settled { channel_id: String, debited_mc: u64, balance_mc: u64 },
    Released { balance_mc: u64 },
    Earned { channel_id: String, credited_mc: u64, balance_mc: u64 },
    Metered,
    Rails(Vec<String>),
}

/// Synchronous wallet seam (the mock is in-process). A real rail's adapter is
/// asynchronous in JS; its host shim would deliver results later through
/// `Agent::on_wallet_result`, which the agent does not care about.
pub trait Wallet {
    fn call(&mut self, c: WalletCall) -> WalletResult;
}

/// In-memory wallet: the host and test implementation of the mock rail.
#[derive(Debug)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser host uses the JS wallet
pub struct MockWallet {
    pub balance_mc: u64,
    /// Total ever credited by `Earn`.
    pub earned_mc: u64,
    /// Total ever debited by `Settle`.
    pub spent_mc: u64,
    holds: HashMap<String, u64>,
    /// Per channel: `(highest seq credited, amount credited)`.
    earned_by: HashMap<String, (u64, u64)>,
    /// Bytes reported to the privacy meter.
    pub metered_bytes: u64,
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl MockWallet {
    pub fn new(balance_mc: u64) -> Self {
        Self { balance_mc, earned_mc: 0, spent_mc: 0, holds: HashMap::new(), earned_by: HashMap::new(), metered_bytes: 0 }
    }

    fn held(&self) -> u64 {
        self.holds.values().sum()
    }

    /// Millicredits currently held for open channels (tests: zero once all channels closed).
    #[cfg(test)]
    pub fn held_mc(&self) -> u64 {
        self.held()
    }
}

impl Wallet for MockWallet {
    fn call(&mut self, c: WalletCall) -> WalletResult {
        match c {
            WalletCall::Balance => WalletResult::Balance(self.balance_mc.saturating_sub(self.held())),
            WalletCall::Reserve { channel_id, amount_mc } => {
                let free = self.balance_mc.saturating_sub(self.held());
                let ok = free >= amount_mc && !self.holds.contains_key(&channel_id);
                if ok {
                    self.holds.insert(channel_id.clone(), amount_mc);
                }
                WalletResult::Reserved {
                    hold_id: ok.then(|| channel_id.clone()),
                    channel_id,
                    balance_mc: self.balance_mc.saturating_sub(self.held()),
                }
            }
            WalletCall::Settle { channel_id, final_receipt_json } => {
                let hold = self.holds.remove(&channel_id).unwrap_or(0);
                let owed = final_receipt_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<super::proto::Receipt>(j).ok())
                    .map_or(0, |r| r.cumulative_amount);
                let debited = owed.min(hold).min(self.balance_mc);
                self.balance_mc -= debited;
                self.spent_mc += debited;
                WalletResult::Settled { channel_id, debited_mc: debited, balance_mc: self.balance_mc.saturating_sub(self.held()) }
            }
            WalletCall::Release { hold_id } => {
                self.holds.remove(&hold_id);
                WalletResult::Released { balance_mc: self.balance_mc.saturating_sub(self.held()) }
            }
            WalletCall::Earn { channel_id, seq, amount_mc, cap_mc } => {
                let (last_seq, credited) = self.earned_by.get(&channel_id).copied().unwrap_or((0, 0));
                let target = amount_mc.min(cap_mc);
                let delta = if seq > last_seq { target.saturating_sub(credited) } else { 0 };
                if seq > last_seq {
                    self.earned_by.insert(channel_id.clone(), (seq, credited.max(target)));
                }
                self.balance_mc = self.balance_mc.saturating_add(delta);
                self.earned_mc = self.earned_mc.saturating_add(delta);
                WalletResult::Earned { channel_id, credited_mc: delta, balance_mc: self.balance_mc.saturating_sub(self.held()) }
            }
            WalletCall::MeterFiles { bytes } => {
                self.metered_bytes = self.metered_bytes.saturating_add(bytes);
                WalletResult::Metered
            }
            WalletCall::Rails => WalletResult::Rails(vec![MOCK_RAIL.to_owned()]),
        }
    }
}

/// Run every queued wallet call of `agent` against `wallet`, feeding results back.
pub fn pump_wallet(agent: &mut super::agent::Agent, wallet: &mut dyn Wallet) -> Vec<super::agent::Action> {
    let mut out = Vec::new();
    for call in agent.take_wallet_calls() {
        let res = wallet.call(call);
        out.extend(agent.on_wallet_result(res));
    }
    out
}

// -------------------------------------------------------------------- state

/// What this peer wants when it buys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuyTerms {
    /// Highest price it will pay, millicredits per 1000 tokens.
    pub max_price_per_1k: u32,
    /// Ask for a session voucher (renewable, up to 100 000 tokens).
    pub session: bool,
}

/// One paid channel as this agent sees it, in either role.
pub(crate) struct Link {
    pub channel_id: String,
    pub role: Role,
    pub task_id: TaskId,
    pub root_id: TaskId,
    pub attempt: u32,
    /// The other party.
    pub peer: PeerId,
    /// Provider: chunks generated but not yet allowed out `(seq, delta)`.
    pub held: VecDeque<(u64, String)>,
    /// Provider: characters already sent.
    pub emitted_chars: usize,
    /// Provider: the model finished, waiting for `held` to drain.
    pub done: Option<Completed>,
    /// Provider: the answer was assembled from sub-tasks (a worker fan-out), so the
    /// model never streamed it. Its Result waits here while the text is metered out as
    /// tokens (queued in `held`), then goes out after the last chunk.
    pub fan_result: Option<Envelope>,
    /// Provider: sequence number of the final (empty) token of a fan-out answer.
    pub fan_seq: u64,
    /// Provider: a halt reason found while draining (acted on by the next tick).
    pub halt: Option<PayStopReason>,
    /// Provider: the Result went out; waiting for the last receipt.
    pub settling_since: Option<u64>,
    /// Buyer: stopped signing (PayStop sent or received).
    pub stopped: bool,
    /// Buyer: the final token chunk arrived.
    pub finished: bool,
    /// Buyer: when the latest receipt was last (re)sent.
    pub resent_at: u64,
    /// Buyer: session bookkeeping.
    pub session: Option<SessionLease>,
    /// Buyer: tokens already charged against `session`.
    pub session_charged: u32,
    /// Buyer: tokens covered by the wallet hold taken when the channel opened.
    /// A renewal never raises the voucher's cap above this (credits conserved).
    pub held_tokens: u32,
    /// Buyer: when the channel opened, and when its first token arrived.
    pub started_ms: u64,
    pub first_tok_ms: Option<u64>,
    /// Buyer: tokens/s the provider advertised (0 unknown).
    pub adv_tps: f32,
    /// Buyer: the prompt, kept for a spot check.
    pub prompt: Option<String>,
}

impl Link {
    pub fn new(channel_id: String, role: Role, task_id: TaskId, root_id: TaskId, attempt: u32, peer: PeerId) -> Self {
        Self {
            channel_id,
            role,
            task_id,
            root_id,
            attempt,
            peer,
            held: VecDeque::new(),
            emitted_chars: 0,
            done: None,
            fan_result: None,
            fan_seq: 0,
            halt: None,
            settling_since: None,
            stopped: false,
            finished: false,
            resent_at: 0,
            session: None,
            session_charged: 0,
            held_tokens: 0,
            started_ms: 0,
            first_tok_ms: None,
            adv_tps: 0.0,
            prompt: None,
        }
    }
}

/// A second opinion in flight: the same prompt sent (sealed, Free lane) to
/// another peer after a Priority turn was sampled.
pub(crate) struct SpotCheck {
    pub primary: PeerId,
    pub primary_text: String,
    pub second: PeerId,
    pub started_ms: u64,
}

/// A job admitted by the provider, waiting for a lane slot.
pub(crate) struct Queued {
    pub env: super::proto::Envelope,
    pub lease: super::agent::Lease,
}

/// Everything the paid lane adds to an [`super::agent::Agent`]. Inert until
/// [`super::agent::Agent::enable_paid`] is called (a peer without `paid=1`
/// behaves exactly like a build without the feature).
pub struct PaidState {
    pub(crate) enabled: bool,
    pub(crate) identity: Option<Identity>,
    /// `Some(price)`: sells Priority at that many millicredits per 1000 tokens.
    pub(crate) sell: Option<u32>,
    pub(crate) buy: Option<BuyTerms>,
    /// The request expects UI JSON: the buyer validates the stream prefix.
    pub(crate) expect_ui_json: bool,
    pub(crate) receipt_every: u32,
    pub(crate) channels: Channels,
    pub(crate) buckets: TokenBuckets,
    pub(crate) lanes: LaneQueues,
    /// Provider jobs waiting for a slot, by task id.
    pub(crate) queued: HashMap<TaskId, Queued>,
    /// Lane of every task this provider admitted.
    pub(crate) task_lane: HashMap<TaskId, super::proto::Lane>,
    /// Lane this buyer asked for per task it offered.
    pub(crate) buy_lane: HashMap<TaskId, super::proto::Lane>,
    pub(crate) links: HashMap<String, Link>,
    /// Free admissions: `(buyer, reserved tokens)` per task, refunded on Result.
    pub(crate) free_reserved: HashMap<TaskId, (PeerId, u32)>,
    pub(crate) wallet_out: Vec<WalletCall>,
    /// Local provider/buyer reputation (see `reputation.rs`).
    pub(crate) rep: super::reputation::ReputationBook,
    /// Share of Priority turns that get a spot check, basis points.
    pub(crate) spot_rate_bp: u32,
    pub(crate) spot_counter: u64,
    /// Shadow tasks of spot checks in flight, by shadow task id.
    pub(crate) spots: HashMap<TaskId, SpotCheck>,
    /// Test hook: this provider garbles the tokens it streams.
    pub(crate) garbage: bool,
    pub(crate) rep_saved_ms: u64,
    pub spot_started: u32,
    pub spot_agreed: u32,
    pub spot_mismatched: u32,
    /// Buyer view of the wallet, from results.
    pub(crate) balance_mc: u64,
    /// Last clock value the agent saw (for wallet results, which carry none).
    pub(crate) now_hint: u64,
    pub(crate) last_balance_poll: u64,
    nonce: u64,
    /// Totals for the panel and tests.
    pub earned_mc: u64,
    pub spent_mc: u64,
    pub served_priority: u32,
    pub served_free: u32,
    pub free_rate_limited: u32,
}

impl Default for PaidState {
    fn default() -> Self {
        Self {
            enabled: false,
            identity: None,
            sell: None,
            buy: None,
            expect_ui_json: false,
            receipt_every: RECEIPT_EVERY_DEFAULT,
            channels: Channels::default(),
            buckets: TokenBuckets::default(),
            lanes: LaneQueues::new(super::agent::lanes::LANE_SLOTS_DEFAULT),
            queued: HashMap::new(),
            task_lane: HashMap::new(),
            buy_lane: HashMap::new(),
            links: HashMap::new(),
            free_reserved: HashMap::new(),
            wallet_out: Vec::new(),
            rep: super::reputation::ReputationBook::default(),
            spot_rate_bp: super::reputation::SPOT_RATE_BP_DEFAULT,
            spot_counter: 0,
            spots: HashMap::new(),
            garbage: false,
            rep_saved_ms: 0,
            spot_started: 0,
            spot_agreed: 0,
            spot_mismatched: 0,
            balance_mc: 0,
            now_hint: 0,
            last_balance_poll: 0,
            nonce: 0,
            earned_mc: 0,
            spent_mc: 0,
            served_priority: 0,
            served_free: 0,
            free_rate_limited: 0,
        }
    }
}

impl PaidState {
    /// Millicredits the buyer may still commit (the wallet's spendable balance;
    /// opening a channel deducts its hold at once, results then correct it).
    pub(crate) fn available_mc(&self) -> u64 {
        self.balance_mc
    }

    pub(crate) fn next_nonce(&mut self) -> u64 {
        self.nonce += 1;
        self.nonce
    }

    pub(crate) fn open_channel(&mut self, st: ChannelState) -> bool {
        self.channels.open(st).is_ok()
    }

    pub(crate) fn link_for_task(&self, task_id: &str, role: Role) -> Option<&Link> {
        self.links.values().find(|l| l.task_id == task_id && l.role == role)
    }

    pub(crate) fn link_key_for_task(&self, task_id: &str, role: Role) -> Option<String> {
        self.link_for_task(task_id, role).map(|l| l.channel_id.clone())
    }
}

/// Why a channel ended, for logs and the panel.
#[allow(dead_code)]
pub(crate) fn stop_label(r: PayStopReason) -> &'static str {
    match r {
        PayStopReason::LateReceipt => "late receipt",
        PayStopReason::Invalid => "invalid",
        PayStopReason::Stalled => "stalled",
        PayStopReason::BudgetSpent => "budget spent",
        PayStopReason::Cancelled => "cancelled",
    }
}

/// Buyer-side result of this peer's paid activity, for the snapshot and panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaidView {
    pub enabled: bool,
    pub selling: bool,
    pub price_per_1k: u32,
    pub buying_priority: bool,
    pub balance_mc: u64,
    pub earned_mc: u64,
    pub spent_mc: u64,
    pub served_priority: u32,
    pub served_free: u32,
    pub open_channels: usize,
    /// One line per open channel, for the browser snapshot, then one `rep ...`
    /// line per peer with a reputation entry.
    pub links: Vec<String>,
    /// Reputation of every peer this one has observed (the Swarm tab can show it).
    pub reputation: Vec<super::reputation::RepRow>,
    pub spot_started: u32,
    pub spot_agreed: u32,
    pub spot_mismatched: u32,
}

impl PaidView {
    /// "new provider" for an unknown peer, else its score as a percentage.
    #[allow(dead_code)]
    pub fn reputation_label(&self, peer: &str) -> String {
        match self.reputation.iter().find(|r| r.peer == peer) {
            Some(r) if r.label != "new provider" => format!("score {}%{}", (r.score * 100.0).round() as u32, if r.below_floor { " (below floor)" } else { "" }),
            _ => "new provider".to_owned(),
        }
    }
}
