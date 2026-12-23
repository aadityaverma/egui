//! Paid Priority lane wiring for [`Agent`] (mock credits). A child module of
//! `agent`, so it reaches the agent's private state; every entry point is a hook
//! the agent calls behind `#[cfg(feature = "swarm-paid")]`.
//!
//! Roles. The buyer is the root that assigns the task: it picks Priority only
//! for peers that advertised it (and falls back to Free otherwise, never paying
//! for Free), signs a voucher on the `Assign`, and signs a receipt each time the
//! in-order stream crosses `receipt_every` tokens and on the last chunk. The
//! provider verifies the voucher, queues the job in its Priority or Free lane,
//! holds back stream chunks while receipts lag, halts on a late receipt, and
//! credits the highest verified receipt when the channel ends.
//!
//! Money only ever moves through [`WalletCall`]s the host runs.

use super::*;
use crate::apps::swarm::billing::{
    self, amount_for, ChannelState, Emit, Role, VerifyCtx, PRIORITY_MAX_TOKENS, RECEIPT_EVERY_MIN, RECEIPT_TIMEOUT_MS,
};
use crate::apps::swarm::identity::Identity;
use crate::apps::swarm::leases::{SessionLease, SESSION_MAX_TOKENS};
use crate::apps::swarm::paid::{tokens_for_chars, BuyTerms, Link, SpotCheck, PaidView, Queued, WalletCall, WalletResult, MOCK_RAIL};
use crate::apps::swarm::proto::{Lane, PayStopReason, Receipt, Voucher};
use crate::apps::swarm::reputation::{self, answer_ok, answers_agree, plain_text_ok, spot_sampled};
use crate::apps::swarm::stream::ACK_ALL;

/// How the provider reacts to an `Assign`.
pub(super) enum Admit {
    /// The paid lane is off: the legacy path.
    Legacy,
    /// Already admitted: ignore the repeat.
    Duplicate,
    Reject(RejectReason),
    Go(Lane),
}

/// What a provider answers to an `Offer`.
pub(super) struct BidTerms {
    pub lane: Lane,
    pub price_per_1k: Option<u32>,
    pub rail: Option<String>,
    pub decline: Option<RejectReason>,
}

/// How long past its voucher's expiry an unclosed buyer channel keeps its hold.
const HOLD_GRACE_MS: u64 = 30_000;

/// Wallet balance is re-read this often (another tab may share the wallet).
const BALANCE_POLL_MS: u64 = 10_000;
/// The reputation book is saved at most this often.
const REP_SAVE_MS: u64 = 5_000;
/// Per-map bound for task-keyed bookkeeping.
const MAX_TASK_MAP: usize = 1024;

impl Agent {
    // ------------------------------------------------------------ configuration

    /// Turn the paid lane on for this peer. `id` must be the identity whose peer
    /// id this agent uses (it signs vouchers and receipts). Until this is
    /// called the agent behaves exactly like a build without `swarm-paid`.
    pub fn enable_paid(&mut self, id: Identity) {
        self.paid.identity = Some(id);
        self.paid.enabled = true;
        self.paid.wallet_out.push(WalletCall::Balance);
        if let Some(json) = reputation_storage::load() {
            self.paid.rep.merge_json(&json);
            self.paid.rep.take_dirty();
        }
        // Test hook (`test=1&garbage=1` in the page URL): this provider garbles its stream.
        self.paid.garbage = reputation_storage::url_flag("garbage");
    }

    /// Share of Priority turns that also get a spot check (basis points,
    /// clamped to 0..=10%; the default is 7%).
    #[allow(dead_code)]
    pub fn set_spot_rate_bp(&mut self, bp: u32) {
        self.paid.spot_rate_bp = bp.min(reputation::SPOT_RATE_BP_MAX);
    }

    /// Test hook: this provider streams garbage instead of its answer.
    #[allow(dead_code)]
    pub fn set_test_garbage(&mut self, on: bool) {
        self.paid.garbage = on;
    }

    /// The reputation book as JSON, when it changed since the last call (the
    /// host may persist it; the agent also saves it itself on the web build).
    #[allow(dead_code)]
    pub fn take_reputation_json(&mut self) -> Option<String> {
        self.paid.rep.take_dirty().then(|| self.paid.rep.to_json())
    }

    /// Load a saved reputation book (merged; the more recent entry wins).
    #[allow(dead_code)]
    pub fn load_reputation_json(&mut self, json: &str) {
        self.paid.rep.merge_json(json);
    }

    #[allow(dead_code)]
    pub fn paid_enabled(&self) -> bool {
        self.paid_active()
    }

    pub(super) fn paid_active(&self) -> bool {
        self.paid.enabled && self.paid.identity.is_some()
    }

    /// Sell the Priority lane at `price_per_1k` millicredits per 1000 tokens
    /// (`None` stops selling; Free is always served).
    pub fn set_sell(&mut self, price_per_1k: Option<u32>) {
        self.paid.sell = price_per_1k;
    }

    /// Ask for the Priority lane on the tasks this peer starts (`None`: Free).
    pub fn set_buy(&mut self, terms: Option<BuyTerms>) {
        self.paid.buy = terms;
    }

    /// The requests expect UI JSON: the buyer stops signing when the stream
    /// stops being a plausible prefix of it.
    #[allow(dead_code)]
    pub fn set_expect_ui_json(&mut self, on: bool) {
        self.paid.expect_ui_json = on;
    }

    /// Receipt cadence, clamped to 64..=128 tokens.
    #[allow(dead_code)]
    pub fn set_receipt_every(&mut self, n: u32) {
        self.paid.receipt_every = billing::clamp_receipt_every(n);
    }

    /// Concurrent jobs the provider runs (the browser GPU has one).
    #[allow(dead_code)]
    pub fn set_lane_slots(&mut self, slots: usize) {
        self.paid.lanes = super::lanes::LaneQueues::new(slots);
    }

    /// Wallet calls queued since the last drain; the host runs them.
    pub fn take_wallet_calls(&mut self) -> Vec<WalletCall> {
        std::mem::take(&mut self.paid.wallet_out)
    }

    /// A wallet's answer to a call from [`take_wallet_calls`](Self::take_wallet_calls).
    pub fn on_wallet_result(&mut self, r: WalletResult) -> Vec<Action> {
        let now = self.paid.now_hint;
        match r {
            WalletResult::Balance(b) => self.paid.balance_mc = b,
            WalletResult::Reserved { channel_id, hold_id, balance_mc } => {
                self.paid.balance_mc = balance_mc;
                if hold_id.is_none() && self.paid.links.contains_key(&channel_id) {
                    // The wallet could not cover the hold (another tab spent it):
                    // stop before any token is signed.
                    return self.paid_buyer_stop(&channel_id, PayStopReason::Cancelled, now);
                }
            }
            WalletResult::Settled { debited_mc, balance_mc, .. } => {
                self.paid.balance_mc = balance_mc;
                self.paid.spent_mc = self.paid.spent_mc.saturating_add(debited_mc);
            }
            WalletResult::Released { balance_mc } => self.paid.balance_mc = balance_mc,
            WalletResult::Earned { credited_mc, balance_mc, .. } => {
                self.paid.balance_mc = balance_mc;
                self.paid.earned_mc = self.paid.earned_mc.saturating_add(credited_mc);
            }
            WalletResult::Metered | WalletResult::Rails(_) => {}
        }
        Vec::new()
    }

    /// Totals for the panel, the chat header and the test snapshot.
    pub fn paid_view(&self) -> PaidView {
        let rows = self.paid.rep.rows(self.paid.now_hint);
        PaidView {
            enabled: self.paid_active(),
            selling: self.paid.sell.is_some(),
            price_per_1k: self.paid.sell.unwrap_or(0),
            buying_priority: self.paid.buy.is_some(),
            balance_mc: self.paid.balance_mc,
            earned_mc: self.paid.earned_mc,
            spent_mc: self.paid.spent_mc,
            served_priority: self.paid.served_priority,
            served_free: self.paid.served_free,
            open_channels: self.paid.links.len(),
            links: self
                .paid
                .links
                .iter()
                .map(|(ch, l)| {
                    let (sent, rcpt) = self.paid.channels.get(ch).map_or((0, 0), |c| (c.tokens_sent, c.last_receipt.as_ref().map_or(0, |r| r.cumulative_tokens)));
                    format!("{:?} held={} chars={} sent={} receipted={} halt={:?} finished={} stopped={}", l.role, l.held.len(), l.emitted_chars, sent, rcpt, l.halt, l.finished, l.stopped)
                })
                // The snapshot only carries `links`, so reputation rides along as `rep` lines.
                .chain(rows.iter().map(|r| format!("rep peer={} score={:.3} obs={} label={} below_floor={} buyer_ratio={:.2}", r.peer, r.score, r.obs, r.label.replace(' ', "_"), r.below_floor, r.buyer_ratio)))
                .collect(),
            reputation: rows,
            spot_started: self.paid.spot_started,
            spot_agreed: self.paid.spot_agreed,
            spot_mismatched: self.paid.spot_mismatched,
        }
    }

    // ------------------------------------------------------------ advertising

    pub(super) fn paid_hello(&self) -> (Lane, Option<u32>) {
        match self.paid.sell {
            Some(p) if self.paid_active() => (Lane::Priority, Some(p)),
            _ => (Lane::Free, None),
        }
    }

    // ----------------------------------------------------------- buyer: offers

    /// Most tokens the buyer can pay for at `price`, at most the lane cap.
    fn paid_affordable(&self, price: u32) -> u32 {
        if price == 0 {
            return PRIORITY_MAX_TOKENS;
        }
        let n = self.paid.available_mc().saturating_mul(1000) / u64::from(price);
        u32::try_from(n.min(u64::from(PRIORITY_MAX_TOKENS))).unwrap_or(PRIORITY_MAX_TOKENS)
    }

    /// May `peer` be offered Priority work on `buy`'s terms?
    fn paid_peer_eligible(&self, peer: &str, buy: &BuyTerms) -> bool {
        let Some(info) = self.peers.get(&peer.to_owned()) else {
            return false;
        };
        info.sells_priority()
            && !self.paid.rep.provider_refused(peer, self.paid.now_hint)
            && info.accepted_rails.iter().any(|r| r == MOCK_RAIL)
            && info.price_per_1k.is_some_and(|p| p <= buy.max_price_per_1k && self.paid_affordable(p) >= RECEIPT_EVERY_MIN)
    }

    /// Decide the lane of a new offer and the peers it goes to. A Priority
    /// offer goes only to peers that advertised it; with none, it stays Free.
    pub(super) fn paid_plan_offer(&mut self, task_id: &str, peers: Vec<PeerId>) -> (Lane, Vec<PeerId>) {
        let Some(buy) = self.paid.buy.clone().filter(|_| self.paid_active()) else {
            return (Lane::Free, peers);
        };
        // A spot check's second opinion is always a Free offer.
        if self.paid.spots.contains_key(task_id) {
            return (Lane::Free, peers);
        }
        let eligible: Vec<PeerId> = peers.iter().filter(|p| self.paid_peer_eligible(p, &buy)).cloned().collect();
        if eligible.is_empty() {
            return (Lane::Free, peers);
        }
        // The first bid wins, so the ranking happens here: the offer goes to the
        // best-scored provider (or to the whole tie band). A re-offer after a
        // failure goes to every eligible peer again (`paid_retain_eligible`).
        let eligible = self.paid.rep.top_group(&eligible, self.paid.now_hint);
        if self.paid.buy_lane.len() >= MAX_TASK_MAP {
            self.paid.buy_lane.clear();
        }
        self.paid.buy_lane.insert(task_id.to_owned(), Lane::Priority);
        (Lane::Priority, eligible)
    }

    /// A re-offer of a Priority task goes only to eligible peers too.
    pub(super) fn paid_retain_eligible(&self, task_id: &str, peers: &mut Vec<PeerId>) {
        if self.paid.buy_lane.get(task_id) != Some(&Lane::Priority) {
            return;
        }
        let Some(buy) = self.paid.buy.clone() else {
            return;
        };
        peers.retain(|p| self.paid_peer_eligible(p, &buy));
    }

    /// `(lane, max_price_per_1k, max_tokens, rail)` for the offers of `task_id`.
    pub(super) fn paid_offer_terms(&self, task_id: &str) -> (Lane, Option<u32>, Option<u32>, Option<String>) {
        match (self.paid.buy_lane.get(task_id), &self.paid.buy) {
            (Some(Lane::Priority), Some(b)) => (
                Lane::Priority,
                Some(b.max_price_per_1k),
                Some(self.paid_affordable(b.max_price_per_1k)),
                Some(MOCK_RAIL.to_owned()),
            ),
            _ => (Lane::Free, None, None, None),
        }
    }

    /// Does this bid match what was asked? A Free bid to a Priority offer is
    /// fine (the buyer falls back to Free and is never charged); a Priority bid
    /// must be within the buyer's price and on the mock rail.
    pub(super) fn paid_bid_ok(&self, task_id: &str, bid: &Payload) -> bool {
        let Payload::Bid { lane, price_per_1k, rail, .. } = bid else {
            return true;
        };
        if !self.paid_active() {
            return true;
        }
        let asked = self.paid.buy_lane.get(task_id).copied().unwrap_or(Lane::Free);
        match (asked, *lane) {
            (Lane::Priority, Lane::Priority) => {
                price_per_1k.is_some_and(|p| self.paid.buy.as_ref().is_some_and(|b| p <= b.max_price_per_1k))
                    && rail.as_deref().is_none_or(|r| r == MOCK_RAIL)
            }
            (Lane::Free, Lane::Priority) => false,
            _ => true,
        }
    }

    /// Sign the voucher for the winning bid (and hold its credits). `Ok(None)`:
    /// a Free assignment, no voucher. `Err`: the buyer cannot open the channel.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paid_make_voucher(
        &mut self,
        task_id: &str,
        _root_id: &str,
        provider: &str,
        attempt: u32,
        winner: Option<&Payload>,
        deadline: u64,
        now_ms: u64,
    ) -> Result<Option<Voucher>, ()> {
        if !self.paid_active() {
            return Ok(None);
        }
        let asked = self.paid.buy_lane.get(task_id).copied().unwrap_or(Lane::Free);
        let Some(Payload::Bid { lane: bid_lane, price_per_1k, model_id, .. }) = winner else {
            return Ok(None);
        };
        if billing::resolve_bid_lane(asked, *bid_lane) == Lane::Free {
            return Ok(None);
        }
        let price = price_per_1k.ok_or(())?;
        let buy = self.paid.buy.clone().ok_or(())?;
        let max_tokens = self.paid_affordable(price);
        if max_tokens == 0 {
            return Err(());
        }
        // An earlier attempt of this task is over: settle what it signed.
        self.paid_close_buyer_task(task_id, now_ms);
        let terms = billing::VoucherTerms {
            provider: provider.to_owned(),
            task_id: task_id.to_owned(),
            attempt,
            model_id: model_id.clone(),
            max_tokens,
            price_per_1k: price,
            rail: MOCK_RAIL.to_owned(),
            session: buy.session,
            nonce: self.paid.next_nonce(),
            // A session voucher is short-lived and renewed with each lease heartbeat.
            ttl_ms: if buy.session { self.lease_ms } else { deadline.saturating_sub(now_ms).saturating_add(self.lease_ms) },
        };
        let identity = self.paid.identity.as_ref().ok_or(())?;
        let v = billing::sign_voucher(identity, &terms, now_ms);
        let st = ChannelState::new(v.clone(), Role::Buyer, self.paid.receipt_every, now_ms);
        if !self.paid.open_channel(st) {
            return Err(());
        }
        let mut link = Link::new(v.channel_id.clone(), Role::Buyer, task_id.to_owned(), _root_id.to_owned(), attempt, provider.to_owned());
        link.started_ms = now_ms;
        link.adv_tps = self.peers.get(&provider.to_owned()).map_or(0.0, |i| i.tok_per_s);
        link.prompt = self.pending.get(task_id).map(|p| p.text.clone());
        if buy.session {
            link.session = Some(SessionLease::open(v.channel_id.clone(), now_ms));
        }
        self.paid.links.insert(v.channel_id.clone(), link);
        let hold = amount_for(v.max_tokens, v.price_per_1k);
        if let Some(l) = self.paid.links.get_mut(&v.channel_id) {
            l.held_tokens = v.max_tokens;
        }
        self.paid.balance_mc = self.paid.balance_mc.saturating_sub(hold);
        self.paid.wallet_out.push(WalletCall::Reserve { channel_id: v.channel_id.clone(), amount_mc: hold });
        Ok(Some(v))
    }

    // -------------------------------------------------------- provider: bidding

    pub(super) fn paid_bid_terms(&self, offer: &Envelope) -> BidTerms {
        let free = BidTerms { lane: Lane::Free, price_per_1k: None, rail: None, decline: None };
        let Payload::Offer { lane, max_price_per_1k, rail, .. } = &offer.payload else {
            return free;
        };
        if !self.paid_active() {
            return free;
        }
        match lane {
            Lane::Free => {
                let full = self.paid.lanes.queued(Lane::Free) >= super::lanes::FREE_QUEUE_CAP;
                BidTerms { decline: full.then_some(RejectReason::Busy), ..free }
            }
            Lane::Priority => match self.paid.sell {
                Some(mine)
                    if rail.as_deref().is_none_or(|r| r == MOCK_RAIL) && max_price_per_1k.is_some_and(|m| m >= mine) =>
                {
                    let full = self.paid.lanes.queued(Lane::Priority) >= super::lanes::PRIORITY_QUEUE_CAP;
                    BidTerms {
                        lane: Lane::Priority,
                        price_per_1k: Some(mine),
                        rail: Some(MOCK_RAIL.to_owned()),
                        decline: full.then_some(RejectReason::PriorityFull),
                    }
                }
                // Not selling, or over the buyer's price: serve it as Free.
                _ => free,
            },
        }
    }

    /// Remember the lane this peer bid, which decides how its `Assign` is read.
    pub(super) fn paid_note_bid(&mut self, task_id: &str, lane: Lane) {
        if !self.paid_active() {
            return;
        }
        if self.paid.task_lane.len() >= MAX_TASK_MAP {
            self.paid.task_lane.clear();
        }
        self.paid.task_lane.insert(task_id.to_owned(), lane);
    }

    // ---------------------------------------------------- provider: admission

    pub(super) fn paid_admit(&mut self, env: &Envelope, offer: &Envelope, now_ms: u64) -> Admit {
        if !self.paid_active() {
            return Admit::Legacy;
        }
        let Payload::Assign { attempt, voucher, .. } = &env.payload else {
            return Admit::Legacy;
        };
        let task = env.task_id.as_str();
        if self.paid.queued.contains_key(task) || self.in_flight.iter().any(|f| f.env.task_id == task) {
            return Admit::Duplicate;
        }
        let lane = self.paid.task_lane.get(task).copied().unwrap_or(Lane::Free);
        match lane {
            Lane::Priority => {
                if self.paid.rep.buyer_refused(&env.origin, now_ms) {
                    // A buyer that keeps leaving receipts unsigned gets no more Priority work.
                    return Admit::Reject(RejectReason::RateLimited);
                }
                let Some(v) = voucher else {
                    return Admit::Reject(RejectReason::NoVoucher);
                };
                let Some(my_price) = self.paid.sell else {
                    return Admit::Reject(RejectReason::Busy);
                };
                let ctx = VerifyCtx { me: &self.peer_id, sender: &env.origin, task_id: task, attempt: *attempt, my_price, now_ms };
                if billing::verify_voucher(v, &ctx).is_err() {
                    return Admit::Reject(RejectReason::BadVoucher);
                }
                let st = ChannelState::new(v.clone(), Role::Provider, self.paid.receipt_every, now_ms);
                if !self.paid.open_channel(st) {
                    return Admit::Reject(RejectReason::Busy);
                }
                if let Err(why) = self.paid.lanes.submit(task, Lane::Priority) {
                    self.paid.channels.close(&v.channel_id);
                    return Admit::Reject(why);
                }
                let link = Link::new(v.channel_id.clone(), Role::Provider, task.to_owned(), env.root_id.clone(), *attempt, env.origin.clone());
                self.paid.links.insert(v.channel_id.clone(), link);
                Admit::Go(Lane::Priority)
            }
            Lane::Free => {
                let requested = match &offer.payload {
                    Payload::Offer { max_tokens, .. } => *max_tokens,
                    _ => None,
                };
                let n = match super::lanes::admit_free(&mut self.paid.buckets, &env.origin, requested, now_ms) {
                    Ok(n) => n,
                    Err(why) => {
                        self.paid.free_rate_limited += 1;
                        return Admit::Reject(why);
                    }
                };
                if let Err(why) = self.paid.lanes.submit(task, Lane::Free) {
                    self.paid.buckets.refund(&env.origin, n, now_ms);
                    return Admit::Reject(why);
                }
                self.paid.free_reserved.insert(task.to_owned(), (env.origin.clone(), n));
                Admit::Go(Lane::Free)
            }
        }
    }

    /// The `Reject` for a refused `Assign`. The new reasons only go to a buyer
    /// that sent the new offer fields (an old peer cannot parse them).
    pub(super) fn paid_reject(&mut self, env: &Envelope, attempt: u32, reason: RejectReason, offer: &Envelope) -> Action {
        let new_peer = matches!(
            &offer.payload,
            Payload::Offer { lane, max_tokens, rail, max_price_per_1k, .. }
                if *lane != Lane::Free || max_tokens.is_some() || rail.is_some() || max_price_per_1k.is_some()
        );
        let wire = if new_peer
            || matches!(reason, RejectReason::Busy | RejectReason::Overloaded | RejectReason::NoContext | RejectReason::NoCap | RejectReason::NotReady | RejectReason::Failed)
        {
            reason
        } else {
            RejectReason::Busy
        };
        Action::Publish(self.paid_envelope(
            Kind::Reject,
            &env.task_id,
            &env.root_id,
            &env.origin,
            Payload::Reject { attempt, reason: wire },
        ))
    }

    /// Queue an admitted job in its lane and start whatever the lanes allow.
    pub(super) fn paid_enqueue(
        &mut self,
        task: Envelope,
        lease: Lease,
        inf: &mut dyn Inference,
        now_ms: u64,
    ) -> Vec<Action> {
        let id = task.task_id.clone();
        self.paid.queued.insert(id, Queued { env: task, lease });
        self.paid_pump_lanes(inf, now_ms)
    }

    /// Fill free slots (Priority first) and, with one slot, let a waiting
    /// Priority job preempt a running Free job at this batch boundary.
    pub(super) fn paid_pump_lanes(&mut self, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let mut out = Vec::new();
        for r in self.paid.lanes.schedule() {
            self.paid_start(&r.id, inf, now_ms);
        }
        if let Some(p) = self.paid.lanes.at_batch_boundary() {
            out.extend(self.paid_preempt(&p.victim, inf, now_ms));
            self.paid_start(&p.started, inf, now_ms);
        }
        out
    }

    fn paid_start(&mut self, id: &str, inf: &mut dyn Inference, now_ms: u64) {
        let Some(q) = self.paid.queued.remove(id) else {
            self.paid.lanes.finish(id);
            return;
        };
        self.begin(q.env, inf, Some(q.lease));
        if !self.in_flight.iter().any(|f| f.env.task_id == id) {
            // `begin` declined it (no text): do not hold the slot.
            self.paid.lanes.finish(id);
            self.paid_refund_free(id, 0, now_ms);
        }
    }

    /// A running Free job lost its slot to a Priority job: stop it and tell its
    /// root, which supersedes it as the next attempt.
    fn paid_preempt(&mut self, victim: &str, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        inf.cancel(victim);
        let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == victim) else {
            return Vec::new();
        };
        let flight = self.in_flight.remove(idx);
        let attempt = flight.lease.as_ref().map_or(0, |l| l.attempt);
        let key = (victim.to_owned(), attempt);
        let used = self.streams.get(&key).map_or(0, |s| s.text().chars().count());
        self.streams.remove(&key);
        self.links.drop_sender(&key);
        self.grounded_runs.remove(victim);
        self.docs_runs.remove(victim);
        self.docs.forget(victim);
        self.lease_plan.release(victim);
        self.my_offers.remove(victim);
        self.paid_refund_free(victim, used, now_ms);
        let act = Action::Publish(self.paid_envelope(
            Kind::Reject,
            victim,
            &flight.env.root_id,
            &flight.env.origin,
            Payload::Reject { attempt, reason: RejectReason::Busy },
        ));
        vec![act]
    }

    fn paid_refund_free(&mut self, task: &str, used_chars: usize, now_ms: u64) {
        if let Some((peer, n)) = self.paid.free_reserved.remove(task) {
            super::lanes::settle_free(&mut self.paid.buckets, &peer, n, tokens_for_chars(used_chars), now_ms);
        }
    }

    /// After `finish`: if the task is over here, free its slot, refund the Free
    /// reservation, start waiting channel settlement, and start the next job.
    pub(super) fn paid_after_finish(&mut self, task: &str, used_chars: usize, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        if !self.paid.enabled || self.in_flight.iter().any(|f| f.env.task_id == task) {
            return Vec::new();
        }
        self.paid.lanes.finish(task);
        if self.paid.free_reserved.contains_key(task) {
            self.paid.served_free = self.paid.served_free.saturating_add(1);
        }
        self.paid_refund_free(task, used_chars, now_ms);
        self.paid.task_lane.remove(task);
        // A worker that split the task into sub-tasks is not done: its channel stays open
        // until the assembled answer has been streamed and paid for (`paid_fanout_result`).
        let fanning = self.fanouts.values().any(|f| f.parent_task == task);
        if !fanning {
            if let Some(ch) = self.paid.link_key_for_task(task, Role::Provider) {
                if let Some(l) = self.paid.links.get_mut(&ch) {
                    l.settling_since = Some(now_ms);
                }
                self.paid_try_settle(&ch, now_ms);
            }
        }
        self.paid_pump_lanes(inf, now_ms)
    }

    /// The buyer closed the root: abandon its queued and running jobs here.
    pub(super) fn paid_on_close(&mut self, root_id: &str, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        if !self.paid.enabled {
            return Vec::new();
        }
        let queued: Vec<TaskId> = self.paid.queued.iter().filter(|(_, q)| q.env.root_id == root_id).map(|(t, _)| t.clone()).collect();
        for t in queued {
            self.paid.queued.remove(&t);
            self.paid.lanes.finish(&t);
            self.paid.task_lane.remove(&t);
            self.paid_refund_free(&t, 0, now_ms);
        }
        let running: Vec<(TaskId, usize)> = self
            .in_flight
            .iter()
            .filter(|f| f.env.root_id == root_id)
            .map(|f| {
                let attempt = f.lease.as_ref().map_or(0, |l| l.attempt);
                let used = self.streams.get(&(f.env.task_id.clone(), attempt)).map_or(0, |s| s.text().chars().count());
                (f.env.task_id.clone(), used)
            })
            .collect();
        for (t, used) in running {
            inf.cancel(&t);
            self.paid.lanes.finish(&t);
            self.paid.task_lane.remove(&t);
            self.paid_refund_free(&t, used, now_ms);
        }
        let provs: Vec<String> = self
            .paid
            .links
            .values()
            .filter(|l| l.role == Role::Provider && l.root_id == root_id)
            .map(|l| l.channel_id.clone())
            .collect();
        for ch in provs {
            self.paid_settle_provider(&ch);
        }
        // The slots just freed may start waiting jobs (of other roots).
        let _ = now_ms;
        Vec::new()
    }

    // ------------------------------------------------- provider: metered stream

    /// A paid provider channel meters its stream: queue the chunk and release
    /// what the receipts allow. `false`: not a paid channel, send it as usual.
    pub(super) fn paid_hold(&mut self, task_id: &str, seq: u64, delta: &str, now_ms: u64, actions: &mut Vec<Action>) -> bool {
        let Some(ch) = self.paid.link_key_for_task(task_id, Role::Provider) else {
            return false;
        };
        let delta = if self.paid.garbage { garble(delta) } else { delta.to_owned() };
        if let Some(l) = self.paid.links.get_mut(&ch) {
            l.held.push_back((seq, delta));
        }
        let (mut acts, halt) = self.paid_drain(&ch, now_ms);
        actions.append(&mut acts);
        if let (Some(r), Some(l)) = (halt, self.paid.links.get_mut(&ch)) {
            l.halt.get_or_insert(r);
        }
        true
    }

    /// Release held chunks while the receipt window allows it.
    fn paid_drain(&mut self, ch: &str, now_ms: u64) -> (Vec<Action>, Option<PayStopReason>) {
        let mut out = Vec::new();
        loop {
            let Some(link) = self.paid.links.get(ch) else {
                break;
            };
            if link.halt.is_some() {
                break;
            }
            let Some((seq, delta)) = link.held.front().cloned() else {
                break;
            };
            let (task_id, attempt, peer) = (link.task_id.clone(), link.attempt, link.peer.clone());
            let Some(st) = self.paid.channels.get(ch) else {
                break;
            };
            match billing::may_emit(st, now_ms) {
                Emit::Go => {}
                Emit::Wait => break,
                Emit::Halt(r) => return (out, Some(r)),
            }
            let fan_env = link.fan_result.clone();
            let Some(env) = self.in_flight.iter().find(|f| f.env.task_id == task_id).map(|f| f.env.clone()).or(fan_env) else {
                break;
            };
            let chars = delta.chars().count();
            if let Some(l) = self.paid.links.get_mut(ch) {
                l.held.pop_front();
                l.emitted_chars += chars;
            }
            let emitted = self.paid.links.get(ch).map_or(0, |l| l.emitted_chars);
            if let Some(st) = self.paid.channels.get_mut(ch) {
                let total = tokens_for_chars(emitted);
                st.note_sent(total.saturating_sub(st.tokens_sent), now_ms);
            }
            self.links.record_sent(&(task_id.clone(), attempt), &peer, seq, delta.clone(), false, now_ms);
            out.push(Action::Publish(self.token_envelope(&env, &peer, attempt, seq, delta, false)));
        }
        (out, None)
    }

    /// The model finished: if chunks are still held, wait for receipts first.
    pub(super) fn paid_defer_done(&mut self, task_id: &str, outcome: Completed) -> Result<(), Completed> {
        if let Some(ch) = self.paid.link_key_for_task(task_id, Role::Provider) {
            if let Some(l) = self.paid.links.get_mut(&ch) {
                if !l.held.is_empty() || l.halt.is_some() {
                    l.done = Some(outcome);
                    return Ok(());
                }
            }
        }
        Err(outcome)
    }

    /// A worker finished a fan-out: `result` is the answer assembled from its sub-tasks.
    /// On a paid channel the text is metered out as tokens first (the buyer is billed for
    /// exactly the tokens delivered, never for the sub-tasks), then the Result follows.
    /// `None`: not a paid channel, publish the Result as usual.
    pub(super) fn paid_fanout_result(&mut self, result: Envelope, now_ms: u64) -> Option<Vec<Action>> {
        let ch = self.paid.link_key_for_task(&result.task_id, Role::Provider)?;
        let Payload::Result { text, .. } = &result.payload else {
            return None;
        };
        let text = if self.paid.garbage { garble(text) } else { text.clone() };
        let chars: Vec<char> = text.chars().collect();
        let chunks: Vec<(u64, String)> = chars.chunks(8).enumerate().map(|(i, c)| (i as u64, c.iter().collect())).collect();
        let l = self.paid.links.get_mut(&ch)?;
        l.fan_seq = chunks.len() as u64;
        l.held.extend(chunks);
        l.fan_result = Some(result);
        let (mut out, halt) = self.paid_drain(&ch, now_ms);
        if let (Some(r), Some(l)) = (halt, self.paid.links.get_mut(&ch)) {
            l.halt.get_or_insert(r);
        }
        out.extend(self.paid_fanout_flush(&ch, now_ms));
        Some(out)
    }

    /// Once a fan-out answer is fully streamed: final token, the Result, then wait for the last receipt.
    fn paid_fanout_flush(&mut self, ch: &str, now_ms: u64) -> Vec<Action> {
        let Some(l) = self.paid.links.get_mut(ch) else {
            return Vec::new();
        };
        if !l.held.is_empty() || l.halt.is_some() || l.fan_result.is_none() {
            return Vec::new();
        }
        let (Some(env), n, attempt, peer, task) = (l.fan_result.take(), l.fan_seq, l.attempt, l.peer.clone(), l.task_id.clone()) else {
            return Vec::new();
        };
        l.settling_since = Some(now_ms);
        let mut out = Vec::new();
        if n > 0 {
            self.links.record_sent(&(task.clone(), attempt), &peer, n, String::new(), true, now_ms);
            out.push(Action::Publish(self.token_envelope(&env, &peer, attempt, n, String::new(), true)));
        }
        self.links.drop_sender(&(task, attempt));
        out.push(Action::Publish(env));
        self.paid_try_settle(ch, now_ms);
        out
    }

    /// End a paid channel from the provider side: stop the model, send the
    /// partial result, settle what the receipts cover.
    fn paid_halt(&mut self, ch: &str, reason: PayStopReason, send_stop: bool, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let Some(link) = self.paid.links.get(ch) else {
            return Vec::new();
        };
        let (task, root, attempt, peer, emitted) = (link.task_id.clone(), link.root_id.clone(), link.attempt, link.peer.clone(), link.emitted_chars);
        let mut out = Vec::new();
        if send_stop {
            out.push(Action::Publish(self.paid_envelope(
                Kind::PayStop,
                &task,
                &root,
                &peer,
                Payload::PayStop { attempt, channel_id: ch.to_owned(), reason },
            )));
        }
        inf.cancel(&task);
        let fan = self.paid.links.get_mut(ch).and_then(|l| l.fan_result.take());
        if let Some(mut result) = fan {
            // A fan-out answer cut short: send what the buyer's receipts let through.
            if let Payload::Result { text, partial, .. } = &mut result.payload {
                *text = text.chars().take(emitted).collect();
                *partial = true;
            }
            self.links.drop_sender(&(task.clone(), attempt));
            out.push(Action::Publish(result));
        }
        if let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == task) {
            let flight = self.in_flight.remove(idx);
            let key = (task.clone(), attempt);
            let text: String = self.streams.get(&key).map(|s| s.text().chars().take(emitted).collect()).unwrap_or_default();
            let mut result = self.result_envelope(&flight.env, text, attempt);
            if let Payload::Result { partial, .. } = &mut result.payload {
                *partial = true;
            }
            out.push(Action::Publish(result));
            self.streams.remove(&key);
            self.links.drop_sender(&key);
            self.grounded_runs.remove(&task);
            self.docs_runs.remove(&task);
            self.docs.forget(&task);
        }
        self.lease_plan.release(&task);
        self.my_offers.remove(&task);
        self.paid.lanes.finish(&task);
        self.paid.task_lane.remove(&task);
        self.paid_settle_provider(ch);
        out.extend(self.paid_pump_lanes(inf, now_ms));
        out
    }

    /// Close a provider channel and credit the highest verified receipt.
    fn paid_settle_provider(&mut self, ch: &str) {
        let link = self.paid.links.remove(ch);
        let Some(st) = self.paid.channels.close(ch) else {
            return;
        };
        // Receipts honoured? A halt for a late or invalid receipt is the buyer's fault;
        // an ordinary finish with everything within one window receipted is a good buyer.
        if let Some(l) = &link {
            let now = self.paid.now_hint;
            match l.halt {
                Some(PayStopReason::LateReceipt | PayStopReason::Invalid) => self.paid.rep.record_buyer(&l.peer, false, now),
                None if st.tokens_sent > 0 && st.receipted_tokens() + billing::RECEIPT_EVERY_MAX + billing::CHUNK_TOKENS >= st.tokens_sent => {
                    self.paid.rep.record_buyer(&l.peer, true, now);
                }
                _ => {}
            }
        }
        let amount = st.settlement_amount();
        if let (true, Some(r)) = (amount > 0, st.last_receipt.as_ref()) {
            // Never more than the voucher's terms allow (the buyer's hold covers that much).
            let cap_mc = amount_for(st.voucher.max_tokens, st.voucher.price_per_1k);
            self.paid.wallet_out.push(WalletCall::Earn { channel_id: ch.to_owned(), seq: r.seq, amount_mc: amount, cap_mc });
        }
        self.paid.served_priority = self.paid.served_priority.saturating_add(1);
    }

    /// Settle once the last receipt covers everything sent, or after the
    /// receipt timeout.
    fn paid_try_settle(&mut self, ch: &str, now_ms: u64) {
        let Some(since) = self.paid.links.get(ch).and_then(|l| l.settling_since) else {
            return;
        };
        let Some(st) = self.paid.channels.get(ch) else {
            return;
        };
        if st.receipted_tokens() >= st.tokens_sent || now_ms.saturating_sub(since) >= RECEIPT_TIMEOUT_MS {
            self.paid_settle_provider(ch);
        }
    }

    // ------------------------------------------------------------------- tick

    pub(super) fn tick_paid(&mut self, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        if !self.paid.enabled {
            return Vec::new();
        }
        self.paid.now_hint = now_ms;
        self.paid_expire_spots(now_ms);
        if now_ms.saturating_sub(self.paid.rep_saved_ms) >= REP_SAVE_MS {
            self.paid.rep_saved_ms = now_ms;
            if let Some(json) = self.take_reputation_json() {
                reputation_storage::save(&json);
            }
        }
        let mut out = Vec::new();
        if now_ms.saturating_sub(self.paid.last_balance_poll) >= BALANCE_POLL_MS {
            self.paid.last_balance_poll = now_ms;
            self.paid.wallet_out.push(WalletCall::Balance);
        }
        {
            let pending = &self.pending;
            self.paid.buy_lane.retain(|t, _| pending.contains_key(t));
        }
        // A slot whose job vanished (cancelled elsewhere) must not stay taken.
        let stuck: Vec<String> = self
            .paid
            .lanes
            .running()
            .iter()
            .filter(|r| !self.in_flight.iter().any(|f| f.env.task_id == r.id) && !self.paid.queued.contains_key(&r.id))
            .map(|r| r.id.clone())
            .collect();
        for id in stuck {
            self.paid.lanes.finish(&id);
        }

        // Provider channels.
        let provs: Vec<String> = self.paid.links.values().filter(|l| l.role == Role::Provider).map(|l| l.channel_id.clone()).collect();
        for ch in provs {
            let (acts, halt) = self.paid_drain(&ch, now_ms);
            out.extend(acts);
            if let (Some(r), Some(l)) = (halt, self.paid.links.get_mut(&ch)) {
                l.halt.get_or_insert(r);
            }
            let Some(l) = self.paid.links.get(&ch) else {
                continue;
            };
            if let Some(r) = l.halt {
                out.extend(self.paid_halt(&ch, r, true, inf, now_ms));
                continue;
            }
            if l.held.is_empty() && l.fan_result.is_some() {
                out.extend(self.paid_fanout_flush(&ch, now_ms));
                continue;
            }
            if l.held.is_empty() && l.done.is_some() {
                let task = l.task_id.clone();
                let outcome = self.paid.links.get_mut(&ch).and_then(|l| l.done.take());
                if let Some(outcome) = outcome {
                    out.extend(self.final_token_action(&task, now_ms));
                    out.extend(self.finish(&task, outcome, inf, now_ms));
                }
                continue;
            }
            self.paid_try_settle(&ch, now_ms);
        }

        // Buyer channels.
        let buyers: Vec<String> = self.paid.links.values().filter(|l| l.role == Role::Buyer).map(|l| l.channel_id.clone()).collect();
        for ch in buyers {
            let Some(l) = self.paid.links.get(&ch) else {
                continue;
            };
            let (root, stopped, finished, peer, task, attempt) = (l.root_id.clone(), l.stopped, l.finished, l.peer.clone(), l.task_id.clone(), l.attempt);
            if self.closed_roots.contains(&root) {
                if !stopped {
                    out.push(Action::Publish(self.paid_envelope(
                        Kind::PayStop,
                        &task,
                        &root,
                        &peer,
                        Payload::PayStop { attempt, channel_id: ch.clone(), reason: PayStopReason::Cancelled },
                    )));
                }
                self.paid_settle_buyer(&ch);
                continue;
            }
            // A channel nobody closed (the Assign never landed, the stream vanished): once the
            // voucher is long expired nothing more can be signed; release its hold.
            let expired = self.paid.channels.get(&ch).is_some_and(|st| now_ms >= st.voucher.expires_ms.saturating_add(HOLD_GRACE_MS));
            if expired {
                self.paid_settle_buyer(&ch);
                continue;
            }
            if stopped {
                continue;
            }
            // Receipts have no ack: while the stream is quiet, repeat the latest one
            // so a lost receipt cannot leave the provider unpaid (a repeat is idempotent).
            if let Some(st) = self.paid.channels.get(&ch) {
                let resent = self.paid.links.get(&ch).map_or(0, |l| l.resent_at);
                if let Some(r) = st.last_receipt.clone() {
                    if now_ms.saturating_sub(st.last_progress_ms.max(resent)) >= crate::apps::swarm::stream::RESEND_MS {
                        if let Some(l) = self.paid.links.get_mut(&ch) {
                            l.resent_at = now_ms;
                        }
                        out.push(Action::Publish(self.paid_envelope(Kind::Receipt, &task, &root, &peer, Payload::Receipt { attempt, receipt: r })));
                    }
                }
            }
            if finished {
                continue;
            }
            if let Some(st) = self.paid.channels.get(&ch) {
                if st.tokens_sent > 0 {
                    if let Some(r) = billing::buyer_should_stop(st, now_ms, true) {
                        out.extend(self.paid_buyer_stop(&ch, r, now_ms));
                    }
                }
            }
        }

        out.extend(self.paid_pump_lanes(inf, now_ms));
        out
    }

    // -------------------------------------------------------- inbound envelopes

    /// `on_envelope` when the paid lane is on: the paid kinds are handled here,
    /// the rest goes through the unchanged agent with hooks around it.
    pub(super) fn paid_on_envelope(&mut self, env: Envelope, inf: &mut dyn Inference, now_ms: u64, jitter: f32) -> Vec<Action> {
        self.paid.now_hint = now_ms;
        match env.kind {
            Kind::Receipt => return self.paid_on_receipt(&env, now_ms),
            Kind::PayStop => return self.paid_on_paystop(&env, inf, now_ms),
            _ => {}
        }
        if self.paid.spots.contains_key(&env.task_id) {
            return self.paid_on_spot_envelope(env, inf, now_ms, jitter);
        }
        let mut out = Vec::new();
        if env.kind == Kind::Result {
            out.extend(self.paid_on_result(&env, now_ms));
        }
        if matches!(env.payload, Payload::RenewAck { voucher: Some(_), .. }) {
            self.paid_on_renew_ack(&env, now_ms);
        }
        let token = match &env.payload {
            Payload::Token { attempt, is_final, .. } if env.kind == Kind::Token => {
                Some((env.task_id.clone(), env.root_id.clone(), env.origin.clone(), *attempt, *is_final))
            }
            _ => None,
        };
        out.extend(self.on_envelope_core(env, inf, now_ms, jitter));
        if let Some((task, root, origin, attempt, is_final)) = token {
            out.extend(self.paid_on_token(&task, &root, &origin, attempt, is_final, now_ms));
        }
        out
    }

    /// Envelopes of a spot check's shadow task: the protocol runs as usual, but
    /// nothing reaches the UI, and the Result feeds the comparison.
    fn paid_on_spot_envelope(&mut self, env: Envelope, inf: &mut dyn Inference, now_ms: u64, jitter: f32) -> Vec<Action> {
        let sid = env.task_id.clone();
        if env.kind == Kind::Result {
            if let Payload::Result { text, partial, .. } = &env.payload {
                let from_second = self.paid.spots.get(&sid).is_some_and(|s| s.second == env.origin);
                if from_second {
                    let (text, partial) = (text.clone(), *partial);
                    self.links.close_task(&mut self.streams, &sid);
                    self.paid_finish_spot(&sid, &text, partial, now_ms);
                }
            }
            return Vec::new();
        }
        let out = self.on_envelope_core(env, inf, now_ms, jitter);
        out.into_iter()
            .filter(|a| match a {
                Action::Publish(_) => true,
                Action::Show { root_id, .. } | Action::Partial { root_id, .. } | Action::Closed { root_id, .. } => root_id != &sid,
                Action::Merged { root_id, .. } => root_id != &sid,
            })
            .collect()
    }

    /// Provider: a buyer's receipt. Valid ones open the window for more tokens.
    fn paid_on_receipt(&mut self, env: &Envelope, now_ms: u64) -> Vec<Action> {
        let Payload::Receipt { receipt, .. } = &env.payload else {
            return Vec::new();
        };
        let ch = receipt.channel_id.as_str();
        match self.paid.channels.get(ch) {
            Some(st) if st.role == Role::Provider && st.voucher.buyer == env.origin => {}
            _ => return Vec::new(),
        }
        let _ = self.paid.channels.on_receipt(receipt, now_ms);
        let (acts, halt) = self.paid_drain(ch, now_ms);
        if let (Some(r), Some(l)) = (halt, self.paid.links.get_mut(ch)) {
            l.halt.get_or_insert(r);
        }
        self.paid_try_settle(ch, now_ms);
        acts
    }

    /// Either side ended a channel.
    fn paid_on_paystop(&mut self, env: &Envelope, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let Payload::PayStop { channel_id, reason, .. } = &env.payload else {
            return Vec::new();
        };
        let Some(link) = self.paid.links.get(channel_id) else {
            return Vec::new();
        };
        if link.peer != env.origin {
            return Vec::new();
        }
        match link.role {
            Role::Provider => self.paid_halt(channel_id, *reason, false, inf, now_ms),
            Role::Buyer => {
                if let Some(l) = self.paid.links.get_mut(channel_id) {
                    l.stopped = true;
                }
                self.paid_settle_buyer(channel_id);
                Vec::new()
            }
        }
    }

    /// Buyer: tokens arrived. Sign a receipt at each boundary; stop on trouble.
    fn paid_on_token(&mut self, task: &str, root: &str, origin: &str, attempt: u32, is_final: bool, now_ms: u64) -> Vec<Action> {
        let Some(ch) = self.paid.link_key_for_task(task, Role::Buyer) else {
            return Vec::new();
        };
        match self.paid.links.get(&ch) {
            Some(l) if l.attempt == attempt && l.peer == origin && !l.stopped => {}
            _ => return Vec::new(),
        }
        let Some(acc) = self.streams.get(&(task.to_owned(), attempt)) else {
            return Vec::new();
        };
        let chars = acc.text().chars().count();
        let finished = is_final || acc.is_done();
        let tokens = tokens_for_chars(chars);
        let Some(st) = self.paid.channels.get_mut(&ch) else {
            return Vec::new();
        };
        let before = st.tokens_sent;
        if tokens > 0 {
            if let Some(l) = self.paid.links.get_mut(&ch) {
                l.first_tok_ms.get_or_insert(now_ms);
            }
        }
        let Some(st) = self.paid.channels.get_mut(&ch) else {
            return Vec::new();
        };
        st.note_received(tokens.saturating_sub(before), now_ms);
        let grown = tokens.saturating_sub(before);
        let due = billing::buyer_should_receipt(st, tokens, finished);
        let over = billing::buyer_should_stop(st, now_ms, true);
        if let Some(l) = self.paid.links.get_mut(&ch) {
            if let Some(s) = &mut l.session {
                s.consume(grown);
            }
            l.finished |= finished;
        }
        let mut out = Vec::new();
        if let Some(n) = due {
            if self.paid.expect_ui_json {
                let text = self.streams.get(&(task.to_owned(), attempt)).map(|a| a.text().to_owned()).unwrap_or_default();
                if !billing::stream_prefix_ok(&text) {
                    return self.paid_buyer_stop(&ch, PayStopReason::Invalid, now_ms);
                }
            } else {
                // Not UI JSON: still refuse to pay for symbol soup or one repeated character.
                let text = self.streams.get(&(task.to_owned(), attempt)).map(|a| a.text().to_owned()).unwrap_or_default();
                if !plain_text_ok(&text, false) {
                    return self.paid_buyer_stop(&ch, PayStopReason::Invalid, now_ms);
                }
            }
            out.push(self.paid_sign_receipt(&ch, n, task, root, attempt));
        }
        if !finished {
            if let Some(r) = over {
                out.extend(self.paid_buyer_stop(&ch, r, now_ms));
            }
        }
        out
    }

    fn paid_sign_receipt(&mut self, ch: &str, tokens: u32, task: &str, root: &str, attempt: u32) -> Action {
        let peer = self.paid.links.get(ch).map(|l| l.peer.clone()).unwrap_or_default();
        let receipt: Receipt = {
            let Some(id) = self.paid.identity.as_ref() else {
                return Action::Publish(self.paid_envelope(Kind::PayStop, task, root, &peer, Payload::PayStop { attempt, channel_id: ch.to_owned(), reason: PayStopReason::Cancelled }));
            };
            let st = self.paid.channels.get_mut(ch).expect("channel is open");
            let r = billing::sign_receipt(id, &st.voucher, st.next_seq(), tokens);
            st.note_signed(&r);
            r
        };
        Action::Publish(self.paid_envelope(Kind::Receipt, task, root, &peer, Payload::Receipt { attempt, receipt }))
    }

    /// Buyer: stop signing, tell the provider, close its stream, settle.
    fn paid_buyer_stop(&mut self, ch: &str, reason: PayStopReason, _now_ms: u64) -> Vec<Action> {
        let Some(link) = self.paid.links.get_mut(ch) else {
            return Vec::new();
        };
        if link.stopped {
            return Vec::new();
        }
        link.stopped = true;
        let (task, root, attempt, peer) = (link.task_id.clone(), link.root_id.clone(), link.attempt, link.peer.clone());
        match reason {
            // The provider's output was unusable: a full validator failure. A stall is soft
            // evidence (it may be the network).
            PayStopReason::Invalid => self.paid.rep.record_validation(&peer, false, 1.0, _now_ms),
            PayStopReason::Stalled => self.paid.rep.record_validation(&peer, false, 0.5, _now_ms),
            _ => {}
        }
        let stop = Action::Publish(self.paid_envelope(
            Kind::PayStop,
            &task,
            &root,
            &peer,
            Payload::PayStop { attempt, channel_id: ch.to_owned(), reason },
        ));
        let ack = Action::Publish(self.paid_envelope(Kind::Ack, &task, &root, &peer, Payload::Ack { attempt, upto: Some(ACK_ALL) }));
        self.paid_settle_buyer(ch);
        vec![stop, ack]
    }

    /// Buyer: the channel is over; debit the highest receipt it signed.
    fn paid_settle_buyer(&mut self, ch: &str) {
        self.paid.links.remove(ch);
        let Some(st) = self.paid.channels.close(ch) else {
            return;
        };
        let json = st.last_receipt.as_ref().and_then(|r| serde_json::to_string(r).ok());
        self.paid.wallet_out.push(WalletCall::Settle { channel_id: ch.to_owned(), final_receipt_json: json });
    }

    /// Earlier attempts of a task: settle whatever they signed.
    fn paid_close_buyer_task(&mut self, task: &str, _now_ms: u64) {
        let old: Vec<String> = self.paid.links.values().filter(|l| l.role == Role::Buyer && l.task_id == task).map(|l| l.channel_id.clone()).collect();
        for ch in old {
            self.paid_settle_buyer(&ch);
        }
    }

    /// Buyer: the provider's authoritative Result. Sign what the stream
    /// delivered but no receipt covers yet, then settle.
    fn paid_on_result(&mut self, env: &Envelope, now_ms: u64) -> Vec<Action> {
        let Payload::Result { attempt, .. } = &env.payload else {
            return Vec::new();
        };
        let Some(ch) = self.paid.link_key_for_task(&env.task_id, Role::Buyer) else {
            return Vec::new();
        };
        match self.paid.links.get(&ch) {
            Some(l) if l.peer == env.origin && l.attempt == *attempt => {}
            _ => return Vec::new(),
        }
        let mut out = Vec::new();
        let stopped = self.paid.links.get(&ch).is_some_and(|l| l.stopped);
        if !stopped {
            out.extend(self.paid_observe_result(&ch, env, now_ms));
        }
        if !stopped {
            let tokens = self
                .streams
                .get(&(env.task_id.clone(), *attempt))
                .map_or(0, |a| tokens_for_chars(a.text().chars().count()));
            let due = self.paid.channels.get_mut(&ch).and_then(|st| {
                st.note_received(tokens.saturating_sub(st.tokens_sent), now_ms);
                billing::buyer_should_receipt(st, tokens, true)
            });
            if let Some(n) = due {
                out.push(self.paid_sign_receipt(&ch, n, &env.task_id, &env.root_id, *attempt));
            }
        }
        self.paid_settle_buyer(&ch);
        out
    }

    /// Buyer: judge a finished Priority answer (validator, speed) and, for a
    /// sampled share of turns, ask a second peer the same prompt.
    fn paid_observe_result(&mut self, ch: &str, env: &Envelope, now_ms: u64) -> Vec<Action> {
        let Payload::Result { text: result_text, partial, attempt, .. } = &env.payload else {
            return Vec::new();
        };
        if *partial {
            return Vec::new(); // cut short (for example by the provider's own halt): no verdict
        }
        let Some(l) = self.paid.links.get(ch) else {
            return Vec::new();
        };
        let (peer, started, first, adv, prompt) = (l.peer.clone(), l.started_ms, l.first_tok_ms, l.adv_tps, l.prompt.clone());
        let streamed = self.streams.get(&(env.task_id.clone(), *attempt)).map(|a| a.text().to_owned()).unwrap_or_default();
        let text = if streamed.is_empty() { result_text.clone() } else { streamed };
        let pass = answer_ok(&text, self.paid.expect_ui_json);
        self.paid.rep.record_validation(&peer, pass, 1.0, now_ms);
        if let Some(first) = first {
            let tokens = tokens_for_chars(text.chars().count());
            self.paid.rep.record_stream(&peer, first.saturating_sub(started), tokens, now_ms.saturating_sub(first), adv, now_ms);
        }
        if !pass {
            return Vec::new();
        }
        self.paid.spot_counter += 1;
        let salt = format!("{}#{}", self.peer_id, self.paid.spot_counter);
        if !spot_sampled(&salt, &env.task_id, self.paid.spot_rate_bp) {
            return Vec::new();
        }
        let Some(prompt) = prompt else {
            return Vec::new();
        };
        self.paid_start_spot(&env.task_id, &peer, text, &prompt, now_ms)
    }

    /// Offer `prompt` (Free lane, sealed like any offer) to one other peer.
    fn paid_start_spot(&mut self, task: &str, primary: &str, primary_text: String, prompt: &str, now_ms: u64) -> Vec<Action> {
        const MAX_SPOTS: usize = 8;
        if self.paid.spots.len() >= MAX_SPOTS {
            return Vec::new();
        }
        let me = self.peer_id.clone();
        let candidates: Vec<PeerId> = self
            .peers
            .sorted()
            .iter()
            .filter(|p| p.model_ready && !p.is_stale(now_ms) && p.peer_id != primary && p.peer_id != me && p.load < crate::apps::swarm::leases::MAX_LOAD)
            .map(|p| p.peer_id.clone())
            .collect();
        let Some(second) = self.paid.rep.rank(&candidates, now_ms).into_iter().next() else {
            return Vec::new(); // nobody else to ask
        };
        let sid = format!("{task}~spot{}", self.paid.spot_counter);
        self.paid.spots.insert(sid.clone(), SpotCheck { primary: primary.to_owned(), primary_text, second: second.clone(), started_ms: now_ms });
        match self.offer_to(&sid, &sid, prompt, vec![second], false, now_ms) {
            Some(actions) => {
                self.paid.spot_started += 1;
                // The spot check re-sends the buyer's prompt to a second peer. When that prompt is
                // derived from the user's documents, the privacy meter must count it.
                if prompt_is_file_derived(prompt) {
                    self.paid.wallet_out.push(WalletCall::MeterFiles { bytes: prompt.len() as u64 });
                }
                actions
            }
            None => {
                self.paid.spots.remove(&sid);
                Vec::new()
            }
        }
    }

    /// A second peer's answer arrived: compare, and update the primary's score.
    fn paid_finish_spot(&mut self, sid: &str, text: &str, partial: bool, now_ms: u64) {
        let Some(spot) = self.paid.spots.remove(sid) else {
            return;
        };
        self.pending.remove(sid);
        self.lease_plan.release(sid);
        if partial {
            return;
        }
        let ui = self.paid.expect_ui_json;
        if !answer_ok(text, ui) {
            // The second peer's own answer is unusable: it says nothing about the primary.
            self.paid.rep.record_validation(&spot.second, false, 1.0, now_ms);
            return;
        }
        self.paid.rep.record_validation(&spot.second, true, 1.0, now_ms);
        let agree = answers_agree(&spot.primary_text, text).agree;
        self.paid.rep.record_spot(&spot.primary, agree, now_ms);
        if agree {
            self.paid.spot_agreed += 1;
        } else {
            self.paid.spot_mismatched += 1;
        }
    }

    /// Spot checks that never got an answer are dropped.
    fn paid_expire_spots(&mut self, now_ms: u64) {
        const SPOT_TIMEOUT_MS: u64 = 30_000;
        let old: Vec<String> = self.paid.spots.iter().filter(|(_, s)| now_ms.saturating_sub(s.started_ms) > SPOT_TIMEOUT_MS).map(|(k, _)| k.clone()).collect();
        for sid in old {
            self.paid.spots.remove(&sid);
            self.pending.remove(&sid);
            self.lease_plan.release(&sid);
        }
    }

    /// Root: a holder declined or was preempted. Its lease is over (the next
    /// tick re-offers) and a channel opened for it is settled unused.
    pub(super) fn paid_on_reject(&mut self, env: &Envelope, attempt: u32, _reason: RejectReason, _now_ms: u64) {
        let key = self
            .pending
            .get(&env.task_id)
            .and_then(|p| p.holders.iter().find(|h| h.peer == env.origin && h.attempt == attempt))
            .map(|h| h.key.clone());
        if let Some(key) = key {
            self.lease_plan.release(&key);
        }
        if let Some(ch) = self.paid.link_key_for_task(&env.task_id, Role::Buyer) {
            if self.paid.links.get(&ch).is_some_and(|l| l.peer == env.origin && l.attempt == attempt) {
                self.paid_settle_buyer(&ch);
            }
        }
    }

    // --------------------------------------------------------------- sessions

    /// Root: a session provider heartbeat. A fresh voucher (same channel, later
    /// expiry) rides on the `RenewAck` while the session is live.
    pub(super) fn paid_renewal_voucher(&mut self, task: &str, origin: &str, attempt: u32, now_ms: u64) -> Option<Voucher> {
        if !self.paid_active() {
            return None;
        }
        let ch = self.paid.link_key_for_task(task, Role::Buyer)?;
        let (charged, live, held) = {
            let l = self.paid.links.get(&ch)?;
            if l.peer != origin || l.attempt != attempt || l.stopped {
                return None;
            }
            (l.session_charged, l.session.clone()?, l.held_tokens)
        };
        let st = self.paid.channels.get_mut(&ch)?;
        let mut session = live;
        session.consume(st.tokens_sent.saturating_sub(charged));
        let (expires, max_tokens) = session.renewal_terms(now_ms, self.lease_ms)?;
        if expires <= st.voucher.expires_ms {
            return None;
        }
        let id = self.paid.identity.as_ref()?;
        let new = billing::renew_voucher(id, &st.voucher, expires, max_tokens.min(SESSION_MAX_TOKENS).min(held));
        st.replace_voucher(new.clone());
        let sent = st.tokens_sent;
        if let Some(l) = self.paid.links.get_mut(&ch) {
            l.session = Some(session);
            l.session_charged = sent;
        }
        Some(new)
    }

    /// Provider: adopt the renewed voucher of a session channel.
    fn paid_on_renew_ack(&mut self, env: &Envelope, now_ms: u64) {
        let Payload::RenewAck { voucher: Some(v), .. } = &env.payload else {
            return;
        };
        let me = self.peer_id.clone();
        let Some(st) = self.paid.channels.get_mut(&v.channel_id) else {
            return;
        };
        if st.role != Role::Provider || st.voucher.buyer != env.origin {
            return;
        }
        let price = st.voucher.price_per_1k;
        let ctx = VerifyCtx { me: &me, sender: &env.origin, task_id: &v.task_id, attempt: v.attempt, my_price: price, now_ms };
        let _ = st.adopt_renewal(v.clone(), &ctx);
    }

    // ------------------------------------------------------------------ helpers

    fn paid_envelope(&mut self, kind: Kind, task: &str, root: &str, target: &str, payload: Payload) -> Envelope {
        Envelope {
            msg_id: self.next_id("pd"),
            task_id: task.to_owned(),
            root_id: root.to_owned(),
            kind,
            origin: self.peer_id.clone(),
            target: Some(target.to_owned()),
            hops: 0,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: u64::MAX,
            path: vec![self.peer_id.clone()],
            payload,
        }
    }
}

/// The prompt carries the user's file content: the swarm's private-files marker, or a
/// quoted document answer from an earlier docs turn.
fn prompt_is_file_derived(prompt: &str) -> bool {
    crate::apps::swarm::files::strip(prompt).0 || prompt.contains("<<<DOCUMENT")
}

/// Same length as `delta`, but symbols: what a broken or hostile provider streams.
/// (No `%`: the test snapshot rides in the URL hash and is percent-decoded.)
fn garble(delta: &str) -> String {
    "*!~^+=?|".chars().cycle().take(delta.chars().count()).collect()
}

/// Per-browser persistence of the reputation book (`localStorage`), and the URL
/// test flags. Inert off the web.
mod reputation_storage {
    #[cfg(target_arch = "wasm32")]
    pub(super) fn load() -> Option<String> {
        let store = web_sys::window()?.local_storage().ok().flatten()?;
        store.get_item(crate::apps::swarm::reputation::STORAGE_KEY).ok().flatten()
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn save(json: &str) {
        if let Some(Ok(Some(store))) = web_sys::window().map(|w| w.local_storage()) {
            // Another tab may have written meanwhile: merge, newer entries win.
            let mut book = crate::apps::swarm::reputation::ReputationBook::from_json(json);
            if let Ok(Some(other)) = store.get_item(crate::apps::swarm::reputation::STORAGE_KEY) {
                book.merge_json(&other);
                book.merge_json(json);
            }
            let _ = store.set_item(crate::apps::swarm::reputation::STORAGE_KEY, &book.to_json());
        }
    }

    /// `key=1` in the page URL, honoured only together with `test=1` AND only in a
    /// build made with the `test-hooks` cargo feature (never in a release build).
    #[cfg(target_arch = "wasm32")]
    pub(super) fn url_flag(key: &str) -> bool {
        if !cfg!(feature = "test-hooks") {
            return false;
        }
        let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
        let has = |k: &str| search.trim_start_matches('?').split('&').any(|p| p == format!("{k}=1"));
        has("test") && has(key)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn load() -> Option<String> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn save(_json: &str) {}

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn url_flag(_key: &str) -> bool {
        false
    }
}
