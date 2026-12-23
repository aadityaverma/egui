//! Agent-level tests of the paid Priority lane: three-peer end to end, late
//! receipt, dropped stream, preemption, the Free bucket, old peers, sessions.
//! (The pure halves live in `billing.rs` and `agent::lanes`.)

use super::*;
use crate::apps::swarm::billing::{self, amount_for, ChannelState, Role, VerifyCtx, RECEIPT_TIMEOUT_MS, STALL_MS};
use crate::apps::swarm::identity::Identity;
use crate::apps::swarm::paid::{pump_wallet, tokens_for_chars, BuyTerms, MockWallet};
use crate::apps::swarm::proto::{Lane, PayStopReason};
use std::collections::VecDeque;

const PRICE: u32 = 40; // millicredits per 1000 tokens
const START_MC: u64 = 1_000_000;

/// A model that streams a scripted answer in 8-character chunks, `per_poll`
/// chunks per `poll_events` call (so a test controls the pace).
struct Gen {
    answers: VecDeque<String>,
    active: Vec<(TaskId, VecDeque<String>, String)>,
    per_poll: usize,
    cancelled: Vec<TaskId>,
    started: Vec<(TaskId, Job)>,
    /// Scripted Route replies (default: `answer`).
    routes: VecDeque<String>,
}

impl Gen {
    fn new(answers: Vec<String>) -> Self {
        Self { answers: answers.into(), active: Vec::new(), per_poll: usize::MAX, cancelled: Vec::new(), started: Vec::new(), routes: VecDeque::new() }
    }
}

impl Inference for Gen {
    fn start(&mut self, task_id: &str, job: Job, _prompt: &str) {
        self.started.push((task_id.to_owned(), job));
        let text = match job {
            Job::Route => self.routes.pop_front().unwrap_or_else(|| r#"{"action":"answer"}"#.to_owned()),
            Job::Answer => self.answers.pop_front().unwrap_or_else(|| "ok".to_owned()),
        };
        let chunks: VecDeque<String> = if job == Job::Route {
            VecDeque::new()
        } else {
            text.chars().collect::<Vec<_>>().chunks(8).map(|c| c.iter().collect()).collect()
        };
        self.active.push((task_id.to_owned(), chunks, text));
    }

    fn poll(&mut self) -> Vec<(TaskId, Completed)> {
        Vec::new()
    }

    fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
        let mut out = Vec::new();
        let mut budget = self.per_poll;
        for (task, chunks, text) in &mut self.active {
            while budget > 0 {
                match chunks.pop_front() {
                    Some(c) => {
                        out.push((task.clone(), InferenceEvent::Token { delta: c }));
                        budget = budget.saturating_sub(1);
                    }
                    None => break,
                }
            }
            if chunks.is_empty() {
                out.push((task.clone(), InferenceEvent::Done(Completed::Text(text.clone()))));
            }
        }
        self.active.retain(|(_, c, _)| !c.is_empty());
        out
    }

    fn load(&self) -> f32 {
        0.0
    }
    fn is_ready(&self) -> bool {
        true
    }
    fn tok_per_s(&self) -> f32 {
        50.0
    }
    fn cancel(&mut self, task_id: &str) {
        self.cancelled.push(task_id.to_owned());
        self.active.retain(|(t, _, _)| t != task_id);
    }
}

struct Node {
    agent: Agent,
    mdl: Gen,
    wallet: MockWallet,
}

impl Node {
    fn new(name: &str, answers: Vec<String>, paid: bool) -> Self {
        let id = Identity::generate();
        let mut agent = Agent::new(id.peer_id(), name.to_owned(), "qwen".into());
        if paid {
            agent.enable_paid(id);
            agent.paid.spot_rate_bp = 0; // deterministic tests; the spot-check tests turn it on
        }
        set_lease_ms(&mut agent, 20_000);
        Self { agent, mdl: Gen::new(answers), wallet: MockWallet::new(START_MC) }
    }
    fn id(&self) -> String {
        self.agent.peer_id.clone()
    }
}

type Filter = Box<dyn FnMut(&Envelope) -> Option<Envelope>>;

struct Net {
    nodes: Vec<Node>,
    now: u64,
    /// Every envelope published, in order.
    log: Vec<Envelope>,
    /// May drop (`None`) or rewrite an envelope in transit.
    filter: Filter,
}

impl Net {
    fn new(nodes: Vec<Node>) -> Self {
        Self { nodes, now: 0, log: Vec::new(), filter: Box::new(|e| Some(e.clone())) }
    }

    fn deliver(&mut self, actions: Vec<Action>) {
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(a) = queue.pop_front() {
            let Action::Publish(env) = a else { continue };
            self.log.push(env.clone());
            let Some(env) = (self.filter)(&env) else { continue };
            for i in 0..self.nodes.len() {
                if self.nodes[i].agent.peer_id == env.origin {
                    continue;
                }
                if env.target.as_ref().is_some_and(|t| t != &self.nodes[i].agent.peer_id) {
                    continue;
                }
                let now = self.now;
                let n = &mut self.nodes[i];
                let mut out = n.agent.on_envelope(env.clone(), &mut n.mdl, now, 0.0);
                out.extend(pump_wallet(&mut n.agent, &mut n.wallet));
                queue.extend(out);
            }
        }
    }

    fn tick_all(&mut self) {
        let mut all = Vec::new();
        for n in &mut self.nodes {
            let now = self.now;
            let mut out = n.agent.tick(&mut n.mdl, now);
            out.extend(pump_wallet(&mut n.agent, &mut n.wallet));
            all.extend(out);
        }
        self.deliver(all);
    }

    /// Advance `ms` of simulated time in `step` increments, ticking everyone.
    fn run(&mut self, ms: u64, step: u64) {
        let end = self.now + ms;
        while self.now < end {
            self.now += step;
            self.tick_all();
        }
    }

    fn hellos(&mut self) {
        self.tick_all();
        self.now += 10;
        self.tick_all();
    }

    fn submit(&mut self, who: usize, text: &str) -> TaskId {
        let now = self.now;
        let acts = self.nodes[who].agent.submit(text.to_owned(), None, now);
        set_root_quorum(&mut self.nodes[who].agent, 1);
        let root = self.nodes[who].agent.last_root_id().map(str::to_owned).unwrap_or_else(|| {
            acts.iter().find_map(|a| if let Action::Publish(e) = a { Some(e.root_id.clone()) } else { None }).expect("root")
        });
        self.deliver(acts);
        let mut w = Vec::new();
        {
            let n = &mut self.nodes[who];
            w.extend(pump_wallet(&mut n.agent, &mut n.wallet));
        }
        self.deliver(w);
        root
    }

    fn of_kind(&self, k: Kind) -> Vec<&Envelope> {
        self.log.iter().filter(|e| e.kind == k).collect()
    }

    fn closed(&self, who: usize, root: &str) -> bool {
        self.nodes[who].agent.closed_roots.contains(root)
    }
}

fn long_text(n: usize) -> String {
    "abcdefghij".repeat(n / 10 + 1).chars().take(n).collect()
}

fn buyer_terms(session: bool) -> Option<BuyTerms> {
    Some(BuyTerms { max_price_per_1k: 100, session })
}

/// buyer (0), Priority provider (1), plain Free peer (2, no paid lane).
fn three(answers: Vec<String>) -> Net {
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(buyer_terms(false));
    let mut prov = Node::new("prov", answers, true);
    prov.agent.set_sell(Some(PRICE));
    let free = Node::new("free", vec![], false);
    let mut net = Net::new(vec![buyer, prov, free]);
    net.hellos();
    // the buyer learns its wallet balance
    let n = &mut net.nodes[0];
    let _ = pump_wallet(&mut n.agent, &mut n.wallet);
    net
}

#[test]
fn three_peer_paid_swarm_end_to_end() {
    let text = long_text(1000); // 250 billed tokens: receipts at 64, 128, 192 and the last chunk
    let mut net = three(vec![text.clone()]);
    net.nodes[1].mdl.per_poll = 4;
    let root = net.submit(0, "write something long");
    net.run(8_000, 50);

    assert!(net.closed(0, &root), "the root finished");
    let want = amount_for(250, PRICE);
    assert_eq!(want, 10);
    assert_eq!(net.nodes[0].wallet.spent_mc, want, "buyer debited the receipt total");
    assert_eq!(net.nodes[1].wallet.earned_mc, want, "provider credited the same");
    assert_eq!(net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
    assert_eq!(net.nodes[0].wallet.balance_mc, START_MC - want);
    assert_eq!(net.nodes[1].wallet.balance_mc, START_MC + want);
    // the whole hold came back: nothing is still reserved
    assert_eq!(net.nodes[0].agent.paid_view().balance_mc, START_MC - want);
    assert_eq!(net.of_kind(Kind::Receipt).len(), 4, "64, 128, 192 and the last chunk");
    assert!(net.nodes[0].agent.paid.links.is_empty() && net.nodes[1].agent.paid.links.is_empty());
    assert!(net.nodes[0].agent.paid.channels.is_empty() && net.nodes[1].agent.paid.channels.is_empty());
    // the Priority offer went only to the peer that sells it
    let offers: Vec<_> = net.of_kind(Kind::Offer);
    assert!(!offers.is_empty());
    assert!(offers.iter().all(|o| o.target.as_deref() == Some(net.nodes[1].id().as_str())), "the Free peer was not offered Priority");
    assert!(offers.iter().all(|o| matches!(&o.payload, Payload::Offer { lane: Lane::Priority, rail: Some(r), .. } if r == "mock")));
    let assigns = net.of_kind(Kind::Assign);
    assert!(matches!(&assigns[0].payload, Payload::Assign { voucher: Some(v), .. } if v.price_per_1k == PRICE && v.provider == net.nodes[1].id()));
}

#[test]
fn a_free_peer_without_the_paid_lane_still_asks_and_is_answered() {
    let mut net = three(vec![]);
    net.nodes[1].mdl = Gen::new(vec!["hello from the provider".into()]);
    // the plain peer (2) is a root: no paid fields, a Free offer, a Free answer
    let root = net.submit(2, "what is wasm?");
    net.run(3_000, 50);
    assert!(net.closed(2, &root));
    assert!(net.of_kind(Kind::Receipt).is_empty(), "nothing paid for Free");
    assert!(net.of_kind(Kind::Assign).iter().all(|a| matches!(&a.payload, Payload::Assign { voucher: None, .. })));
    assert_eq!(net.nodes[0].wallet.spent_mc + net.nodes[1].wallet.earned_mc, 0);
    // and the paid-enabled provider that served it counts a Free job
    assert_eq!(net.nodes[1].agent.paid_view().served_free + net.nodes[0].agent.paid_view().served_free, 1);
}

#[test]
fn buyer_toggle_off_sends_free_offers_even_to_a_seller() {
    let mut net = three(vec!["short answer".into()]);
    net.nodes[0].agent.set_buy(None);
    let root = net.submit(0, "free please");
    net.run(3_000, 50);
    assert!(net.closed(0, &root));
    assert!(net.of_kind(Kind::Offer).iter().all(|o| matches!(&o.payload, Payload::Offer { lane: Lane::Free, .. })));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
}

#[test]
fn late_receipt_halts_after_4s_with_partial_result() {
    let text = long_text(4000); // 1000 tokens, far more than the window
    let mut net = three(vec![text.clone()]);
    net.nodes[1].mdl.per_poll = 6;
    net.filter = Box::new(|e| if e.kind == Kind::Receipt { None } else { Some(e.clone()) });
    let root = net.submit(0, "never pay");
    // the window (64 tokens + a chunk) fills within a second at this pace
    net.run(2_000, 50);
    assert!(net.of_kind(Kind::PayStop).is_empty(), "within the timeout the provider only waits");
    let held = net.nodes[1].agent.paid.links.values().next().map_or(0, |l| l.held.len());
    assert!(held > 0, "tokens are being held back");
    // 4 s after the window was exhausted it halts
    net.run(RECEIPT_TIMEOUT_MS + 1_000, 50);
    let stops = net.of_kind(Kind::PayStop);
    assert!(
        stops.iter().any(|e| matches!(&e.payload, Payload::PayStop { reason: PayStopReason::LateReceipt, .. }) && e.origin == net.nodes[1].id()),
        "provider sent PayStop LateReceipt"
    );
    let partials: Vec<_> = net
        .of_kind(Kind::Result)
        .into_iter()
        .filter_map(|e| match &e.payload {
            Payload::Result { partial: true, text, .. } => Some(text.len()),
            _ => None,
        })
        .collect();
    assert_eq!(partials.len(), 1, "one partial Result");
    assert!(partials[0] < text.len() && partials[0] > 0, "only what was sent: {} of {}", partials[0], text.len());
    assert_eq!(net.nodes[1].mdl.cancelled.len(), 1, "generation stopped");
    // no receipt ever reached the provider: it earns nothing (the buyer's own debit is
    // only what it signed, and the hold is released)
    assert_eq!(net.nodes[1].wallet.earned_mc, 0);
    assert_eq!(net.nodes[0].wallet.balance_mc + net.nodes[0].wallet.spent_mc, START_MC, "the hold was released");
    assert!(net.nodes[0].wallet.spent_mc <= amount_for(64, PRICE), "at most the one receipt it signed");
    let _ = root;
}

#[test]
fn drop_mid_stream_settles_last_receipt_only() {
    let text = long_text(2000); // 500 tokens
    let mut net = three(vec![text]);
    net.nodes[1].mdl.per_poll = 4;
    let prov = net.nodes[1].id();
    let cut = std::rc::Rc::new(std::cell::Cell::new(false));
    let c2 = cut.clone();
    // once the buyer has signed its first receipt, everything from the provider is lost
    net.filter = Box::new(move |e| if c2.get() && e.origin == prov { None } else { Some(e.clone()) });
    let root = net.submit(0, "stream then die");
    for _ in 0..400 {
        net.run(50, 50);
        if !net.of_kind(Kind::Receipt).is_empty() {
            cut.set(true);
            break;
        }
    }
    assert!(cut.get(), "a receipt was signed");
    net.run(STALL_MS + 1_000, 50);
    let signed: Vec<_> = net
        .of_kind(Kind::Receipt)
        .into_iter()
        .filter_map(|e| match &e.payload {
            Payload::Receipt { receipt, .. } => Some(receipt.clone()),
            _ => None,
        })
        .collect();
    let last = signed.last().expect("receipt");
    assert_eq!(last.cumulative_tokens, 64, "only the first window was ever receipted");
    let owed = last.cumulative_amount;
    assert_eq!(owed, amount_for(64, PRICE));
    assert!(
        net.of_kind(Kind::PayStop).iter().any(|e| matches!(&e.payload, Payload::PayStop { reason: PayStopReason::Stalled, .. })),
        "the buyer stopped after 5 s without tokens"
    );
    assert_eq!(net.nodes[0].wallet.spent_mc, owed, "buyer pays the last receipt, not a token more");
    assert_eq!(net.nodes[1].wallet.earned_mc, owed, "provider is credited exactly that");
    assert_eq!(net.nodes[0].wallet.balance_mc, START_MC - owed);
    let _ = root;
}

#[test]
fn invalid_json_cutoff_stops_buyer_signing() {
    // prose where UI JSON was expected: the first boundary stops the buyer
    let text = format!("Sure! Here is your interface: {}", long_text(800));
    let mut net = three(vec![text]);
    net.nodes[0].agent.set_expect_ui_json(true);
    net.nodes[1].mdl.per_poll = 8;
    net.submit(0, "make a form");
    net.run(5_000, 50);
    assert!(net.of_kind(Kind::Receipt).is_empty(), "no receipt for prose where JSON was expected");
    let stops = net.of_kind(Kind::PayStop);
    assert!(stops.iter().any(|e| matches!(&e.payload, Payload::PayStop { reason: PayStopReason::Invalid, .. }) && e.origin == net.nodes[0].id()));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
    assert_eq!(net.nodes[1].wallet.earned_mc, 0);
    assert_eq!(net.nodes[1].mdl.cancelled.len(), 1, "the provider stopped generating");
}

#[test]
fn truncated_but_recoverable_json_keeps_signing() {
    let body = long_text(900);
    let text = format!(r#"[{{"type":"text","md":"{body}"}}]"#);
    let mut net = three(vec![text.clone()]);
    net.nodes[0].agent.set_expect_ui_json(true);
    net.nodes[1].mdl.per_poll = 8;
    let root = net.submit(0, "make a label");
    net.run(8_000, 50);
    assert!(net.closed(0, &root));
    assert!(net.of_kind(Kind::PayStop).is_empty(), "{:?}", net.of_kind(Kind::PayStop).iter().map(|e| (&e.origin, &e.payload)).collect::<Vec<_>>());
    let want = amount_for(tokens_for_chars(text.chars().count()), PRICE);
    assert_eq!(net.nodes[0].wallet.spent_mc, want);
    assert_eq!(net.nodes[1].wallet.earned_mc, want);
}

#[test]
fn old_provider_bid_without_lane_falls_back_to_free_not_charged() {
    // a pre-paid peer that (through a stale advert) looks like a Priority seller: it
    // bids with no lane fields and serves the Assign as a plain Free task
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(buyer_terms(false));
    let old = Node::new("old", vec!["an answer from an old peer".into()], false);
    let oldid = old.id();
    let mut net = Net::new(vec![buyer, old]);
    net.filter = Box::new(move |e| {
        let mut e = e.clone();
        if e.kind == Kind::Hello && e.origin == oldid {
            if let Payload::Hello { lane, price_per_1k, accepted_rails, .. } = &mut e.payload {
                *lane = Lane::Priority;
                *price_per_1k = Some(PRICE);
                *accepted_rails = vec!["mock".to_owned()];
            }
        }
        Some(e)
    });
    net.hellos();
    let root = net.submit(0, "ask the old peer");
    net.run(3_000, 50);
    assert!(net.closed(0, &root), "the task still finished");
    assert!(
        net.of_kind(Kind::Assign).iter().all(|a| matches!(&a.payload, Payload::Assign { voucher: None, .. })),
        "no voucher: the buyer never signed anything for a Free bid"
    );
    assert!(net.of_kind(Kind::Receipt).is_empty());
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
    assert_eq!(net.nodes[0].wallet.balance_mc, START_MC);
    assert_eq!(net.nodes[1].wallet.earned_mc, 0);
}

#[test]
fn priority_assign_without_or_with_a_forged_voucher_is_rejected() {
    for forge in [false, true] {
        let mut net = three(vec!["x".into()]);
        net.filter = Box::new(move |e| {
            let mut e = e.clone();
            if e.kind == Kind::Assign {
                if let Payload::Assign { voucher, .. } = &mut e.payload {
                    if forge {
                        if let Some(v) = voucher {
                            v.max_tokens += 1; // tamper after signing
                        }
                    } else {
                        *voucher = None;
                    }
                }
            }
            Some(e)
        });
        net.submit(0, "tamper");
        net.run(1_000, 50);
        let rejects: Vec<_> = net
            .of_kind(Kind::Reject)
            .into_iter()
            .filter_map(|e| match &e.payload {
                Payload::Reject { reason, .. } => Some(*reason),
                _ => None,
            })
            .collect();
        let want = if forge { RejectReason::BadVoucher } else { RejectReason::NoVoucher };
        assert!(rejects.contains(&want), "forge={forge}: {rejects:?}");
        assert!(net.nodes[1].mdl.started.is_empty(), "no work was started for a bad voucher");
        assert_eq!(net.nodes[1].wallet.earned_mc, 0);
    }
}

#[test]
fn free_bucket_rate_limits_in_the_agent_and_refunds_on_completion() {
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(None);
    let prov = Node::new("prov", vec![], true);
    let mut net = Net::new(vec![buyer, prov]);
    net.nodes[1].mdl.per_poll = 0; // jobs stay running
    net.hellos();
    // three Free roots at once: 3 x 256 reserved tokens > the 512 bucket
    for i in 0..3 {
        net.submit(0, &format!("job {i}"));
    }
    let limited = net.nodes[1].agent.paid_view();
    assert_eq!(net.nodes[1].agent.paid.free_rate_limited, 1, "the third is refused: {limited:?}");
    let rejects = net.of_kind(Kind::Reject).len();
    assert_eq!(rejects, 1);
    // let the first two finish: their unused reservation is refunded
    net.nodes[1].mdl.per_poll = usize::MAX;
    net.run(2_000, 50);
    let tokens = net.nodes[1].agent.paid.buckets.contains(&net.nodes[0].id());
    assert!(tokens);
    assert_eq!(net.nodes[1].agent.paid.free_reserved.len(), 0, "every reservation settled");
}

#[test]
fn priority_preempts_a_running_free_job_and_the_free_job_is_superseded() {
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(None);
    let mut prov = Node::new("prov", vec![long_text(400), "the priority answer".into()], true);
    prov.agent.set_sell(Some(PRICE));
    let mut net = Net::new(vec![buyer, prov]);
    net.hellos();
    // a Free job occupies the single slot and is mid-generation
    net.nodes[1].mdl.per_poll = 1;
    let free_root = net.submit(0, "a long free job");
    net.run(200, 50);
    assert_eq!(net.nodes[1].agent.in_flight().len(), 1);
    // the buyer now asks for Priority; that job arrives while the slot is taken
    net.nodes[0].agent.set_buy(buyer_terms(false));
    net.nodes[1].mdl.per_poll = usize::MAX;
    let _prio_root = net.submit(0, "urgent");
    net.run(3_000, 50);
    let victim_rejects: Vec<_> = net
        .of_kind(Kind::Reject)
        .into_iter()
        .filter(|e| e.task_id == free_root && matches!(&e.payload, Payload::Reject { reason: RejectReason::Busy, .. }))
        .collect();
    assert_eq!(victim_rejects.len(), 1, "the Free job got Reject Busy");
    assert_eq!(net.nodes[1].mdl.cancelled, vec![free_root.clone()], "and stopped at the boundary");
    assert_eq!(net.nodes[1].agent.paid_view().served_priority, 1, "the Priority job was served");
    assert!(net.nodes[0].wallet.spent_mc > 0);
    assert_eq!(net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
}

#[test]
fn session_renew_ack_carries_fresh_voucher_and_receipts_still_settle() {
    let text = long_text(1200); // 300 tokens
    let mut net = three(vec![text]);
    for n in &mut net.nodes {
        set_lease_ms(&mut n.agent, 8_000);
    }
    net.nodes[0].agent.set_buy(buyer_terms(true));
    net.nodes[1].mdl.per_poll = 1; // slow: about 20 s of generation
    let root = net.submit(0, "a session");
    net.run(12_000, 100);
    let acks: Vec<_> = net
        .of_kind(Kind::Ack)
        .into_iter()
        .filter_map(|e| match &e.payload {
            Payload::RenewAck { voucher: Some(v), expires_ms, .. } => Some((v.clone(), *expires_ms)),
            _ => None,
        })
        .collect();
    assert!(!acks.is_empty(), "a session RenewAck carries a voucher");
    let first = net.of_kind(Kind::Assign).into_iter().find_map(|a| match &a.payload {
        Payload::Assign { voucher: Some(v), .. } => Some(v.clone()),
        _ => None,
    });
    let first = first.expect("assign voucher");
    assert!(first.session);
    let (renewed, _) = &acks[0];
    assert_eq!(renewed.channel_id, first.channel_id, "same channel");
    assert!(renewed.expires_ms > first.expires_ms, "later expiry");
    assert_eq!(renewed.price_per_1k, first.price_per_1k);
    net.nodes[1].mdl.per_poll = usize::MAX;
    net.run(10_000, 100);
    assert!(net.closed(0, &root));
    let want = amount_for(300, PRICE);
    assert_eq!(net.nodes[0].wallet.spent_mc, want);
    assert_eq!(net.nodes[1].wallet.earned_mc, want);
}

#[test]
fn a_provider_without_the_paid_lane_serves_a_priority_buyer_as_free() {
    // a legacy peer never advertises Priority, so the buyer sends it a Free offer
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(buyer_terms(false));
    let legacy = Node::new("legacy", vec!["legacy answer".into()], false);
    let mut net = Net::new(vec![buyer, legacy]);
    net.hellos();
    let root = net.submit(0, "hello legacy");
    net.run(3_000, 50);
    assert!(net.closed(0, &root));
    assert!(net.of_kind(Kind::Offer).iter().all(|o| matches!(&o.payload, Payload::Offer { lane: Lane::Free, .. })));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
}

#[test]
fn closing_the_root_settles_both_sides_and_frees_the_slot() {
    let text = long_text(4000);
    let mut net = three(vec![text]);
    net.nodes[1].mdl.per_poll = 4;
    let root = net.submit(0, "cancel me");
    net.run(1_500, 50);
    let a = net.nodes[0].agent.cancel(&root);
    net.deliver(a);
    net.run(1_000, 50);
    assert!(net.nodes[1].agent.in_flight().is_empty());
    assert!(net.nodes[1].agent.paid.links.is_empty() && net.nodes[0].agent.paid.links.is_empty());
    assert!(net.nodes[1].agent.paid.lanes.running().is_empty(), "the slot is free");
    assert_eq!(net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
    assert_eq!(net.nodes[0].wallet.balance_mc + net.nodes[0].wallet.spent_mc, START_MC);
}

// ------------------------------------------------------------------ reputation and spot checks

use crate::apps::swarm::reputation::{self, NEW_SCORE};

/// buyer (0), Priority sellers (1: first, 2: second). Both sell at `PRICE`.
fn two_sellers(a: Vec<String>, b: Vec<String>) -> Net {
    let mut buyer = Node::new("buyer", vec![], true);
    buyer.agent.set_buy(buyer_terms(false));
    let mut pa = Node::new("sellerA", a, true);
    pa.agent.set_sell(Some(PRICE));
    let mut pb = Node::new("sellerB", b, true);
    pb.agent.set_sell(Some(PRICE));
    let mut net = Net::new(vec![buyer, pa, pb]);
    net.hellos();
    let n = &mut net.nodes[0];
    let _ = pump_wallet(&mut n.agent, &mut n.wallet);
    net
}

fn assigned_to(net: &Net, task_prefix: &str) -> Vec<String> {
    net.of_kind(Kind::Assign).iter().filter(|a| a.task_id.starts_with(task_prefix)).filter_map(|a| a.target.clone()).collect()
}

#[test]
fn an_honest_priority_answer_raises_the_providers_score_and_the_buyers_standing() {
    let mut net = three(vec![long_text(400)]);
    net.nodes[1].mdl.per_poll = 4;
    let prov = net.nodes[1].id();
    let buyer = net.nodes[0].id();
    assert!(net.nodes[0].agent.paid.rep.is_new(&prov));
    assert_eq!(net.nodes[0].agent.paid_view().reputation_label(&prov), "new provider");
    net.submit(0, "write something");
    net.run(6_000, 50);
    let rep = &net.nodes[0].agent.paid.rep;
    assert_eq!(rep.obs(&prov), 1);
    assert!(rep.score(&prov, net.now) > NEW_SCORE, "{}", rep.score(&prov, net.now));
    assert!(net.nodes[0].agent.paid_view().reputation_label(&prov).starts_with("score "));
    assert_eq!(net.nodes[0].agent.paid.spot_started, 0, "no spot check at rate 0 draw");
    // the provider saw the buyer honour its receipts
    let prep = &net.nodes[1].agent.paid.rep;
    assert!(prep.rows(net.now).iter().any(|r| r.peer == buyer && r.buyer_ratio > 0.5));
    // the snapshot carries it as `rep` lines
    assert!(net.nodes[0].agent.paid_view().links.iter().any(|l| l.starts_with("rep ") && l.contains(&prov)));
}

#[test]
fn a_provider_that_streams_garbage_is_stopped_unpaid_and_scored_down() {
    let mut net = three(vec![long_text(1000)]);
    net.nodes[1].agent.set_test_garbage(true);
    net.nodes[1].mdl.per_poll = 8;
    let prov = net.nodes[1].id();
    net.submit(0, "write something long");
    net.run(6_000, 50);
    assert!(net.of_kind(Kind::Receipt).is_empty(), "nothing is paid for symbol soup");
    assert!(net.of_kind(Kind::PayStop).iter().any(|e| matches!(&e.payload, Payload::PayStop { reason: PayStopReason::Invalid, .. }) && e.origin == net.nodes[0].id()));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
    let rep = &net.nodes[0].agent.paid.rep;
    assert_eq!(rep.obs(&prov), 1);
    assert!(rep.score(&prov, net.now) < NEW_SCORE, "{}", rep.score(&prov, net.now));
}

#[test]
fn after_a_bad_answer_the_next_priority_offer_goes_to_the_honest_provider() {
    // seller A streams garbage and is the only seller at first; B joins afterwards
    let mut net = two_sellers(vec![long_text(1000)], vec![long_text(400)]);
    net.nodes[2].agent.set_sell(None);
    net.run(6_000, 500); // B's Hello now says Free
    net.nodes[1].agent.set_test_garbage(true);
    net.nodes[1].mdl.per_poll = 8;
    let (a, b) = (net.nodes[1].id(), net.nodes[2].id());
    let r1 = net.submit(0, "first");
    net.run(6_000, 50);
    assert_eq!(assigned_to(&net, &r1), vec![a.clone()], "the only Priority seller took it");
    assert!(net.nodes[0].agent.paid.rep.score(&a, net.now) < NEW_SCORE);
    assert!(!net.nodes[0].agent.paid.rep.provider_refused(&a, net.now), "one bad answer is below the observation minimum");

    // B starts selling; A is still eligible (not yet below the floor) but ranks lower
    net.nodes[2].agent.set_sell(Some(PRICE));
    net.nodes[2].mdl.per_poll = 8;
    net.run(6_000, 500);
    let r2 = net.submit(0, "second");
    net.run(8_000, 50);
    let offers: Vec<_> = net.of_kind(Kind::Offer).into_iter().filter(|o| o.task_id == r2).collect();
    assert!(!offers.is_empty());
    assert!(offers.iter().all(|o| o.target.as_deref() == Some(b.as_str())), "ranked: only the better-scored seller is offered the task");
    assert_eq!(assigned_to(&net, &r2), vec![b.clone()]);
    assert!(net.nodes[2].wallet.earned_mc > 0, "the honest provider was paid");
    assert!(net.nodes[0].agent.paid.rep.score(&b, net.now) > net.nodes[0].agent.paid.rep.score(&a, net.now));
}

#[test]
fn known_good_provider_outranks_an_unknown_and_a_bad_one() {
    let mut net = two_sellers(vec!["ok from a".into()], vec!["ok from b".into()]);
    let (a, b) = (net.nodes[1].id(), net.nodes[2].id());
    for _ in 0..4 {
        net.nodes[0].agent.paid.rep.record_validation(&b, true, 1.0, 0);
    }
    net.nodes[0].agent.paid.rep.record_validation(&a, false, 1.0, 0);
    let r = net.submit(0, "who answers");
    net.run(3_000, 50);
    assert_eq!(assigned_to(&net, &r), vec![b.clone()]);
    assert!(net.closed(0, &r));
}

#[test]
fn providers_below_the_floor_are_not_offered_priority_and_the_buyer_falls_back_to_free() {
    let mut net = three(vec!["a free answer".into()]);
    let prov = net.nodes[1].id();
    for _ in 0..3 {
        net.nodes[0].agent.paid.rep.record_validation(&prov, false, 1.0, 0);
    }
    assert!(net.nodes[0].agent.paid.rep.provider_refused(&prov, 0));
    let root = net.submit(0, "anything");
    net.run(4_000, 50);
    assert!(net.of_kind(Kind::Offer).iter().all(|o| matches!(&o.payload, Payload::Offer { lane: Lane::Free, .. })), "no Priority offer to a refused provider");
    assert!(net.closed(0, &root));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0, "and nothing is charged");
}

#[test]
fn a_provider_refuses_priority_from_a_buyer_that_stiffed_it_repeatedly() {
    let mut net = three(vec!["fine".into()]);
    let buyer = net.nodes[0].id();
    for _ in 0..3 {
        net.nodes[1].agent.paid.rep.record_buyer(&buyer, false, 0);
    }
    net.submit(0, "please");
    net.run(2_000, 50);
    assert!(net.of_kind(Kind::Reject).iter().any(|e| e.origin == net.nodes[1].id() && matches!(&e.payload, Payload::Reject { reason: RejectReason::RateLimited, .. })));
    assert_eq!(net.nodes[0].wallet.spent_mc, 0);
    assert_eq!(net.nodes[1].wallet.earned_mc, 0);
}

#[test]
fn a_late_receipt_halt_counts_against_the_buyer() {
    let mut net = three(vec![long_text(1000)]);
    net.nodes[1].mdl.per_poll = 4;
    let buyer = net.nodes[0].id();
    // the buyer's receipts never arrive
    net.filter = Box::new(|e| if e.kind == Kind::Receipt { None } else { Some(e.clone()) });
    net.submit(0, "long");
    net.run(RECEIPT_TIMEOUT_MS + 3_000, 50);
    let row = net.nodes[1].agent.paid.rep.rows(net.now).into_iter().find(|r| r.peer == buyer).expect("buyer row");
    assert!(row.buyer_ratio < 0.5, "{}", row.buyer_ratio);
}

#[test]
fn spot_check_asks_a_second_peer_and_agreement_raises_the_score() {
    let said = "The budget for the Goa trip is 42000 rupees, covering flights, a hotel for three nights and local transport.";
    let mut net = three(vec![said.into()]);
    net.nodes[2].mdl = Gen::new(vec!["Expect about 42000 rupees for the Goa trip: flights, three hotel nights and local transport.".into()]);
    net.nodes[0].agent.paid.spot_rate_bp = 10_000; // every turn (the public setter caps at 10%)
    let (prov, free) = (net.nodes[1].id(), net.nodes[2].id());
    let root = net.submit(0, "plan the Goa trip budget");
    net.run(8_000, 50);
    assert!(net.closed(0, &root));
    assert_eq!(net.nodes[0].agent.paid.spot_started, 1);
    let shadow: Vec<_> = net.of_kind(Kind::Offer).into_iter().filter(|o| o.task_id.contains("~spot")).collect();
    assert!(!shadow.is_empty());
    assert!(shadow.iter().all(|o| o.target.as_deref() == Some(free.as_str()) && matches!(&o.payload, Payload::Offer { lane: Lane::Free, .. })), "a Free offer to the one other peer");
    assert!(net.of_kind(Kind::Assign).iter().filter(|a| a.task_id.contains("~spot")).all(|a| matches!(&a.payload, Payload::Assign { voucher: None, .. })));
    let paid = &net.nodes[0].agent.paid;
    assert_eq!((paid.spot_agreed, paid.spot_mismatched), (1, 0));
    assert!(paid.spots.is_empty(), "the shadow task is cleaned up");
    assert!(!net.nodes[0].agent.pending.contains_key(&format!("{root}~spot1")));
    // validator pass + spot agreement
    let v = net.nodes[0].agent.paid.rep.view(&prov, net.now).unwrap();
    assert_eq!((v.pass.round() as u32, v.spot_ok.round() as u32, v.spot_bad.round() as u32), (1, 1, 0));
}

#[test]
fn spot_check_mismatch_lowers_the_primarys_score_and_never_reaches_the_ui() {
    let mut net = three(vec!["The budget for the Goa trip is 42000 rupees, covering flights, a hotel and transport.".into()]);
    net.nodes[2].mdl = Gen::new(vec!["Photosynthesis converts sunlight, water and carbon dioxide into glucose and oxygen.".into()]);
    net.nodes[0].agent.paid.spot_rate_bp = 10_000;
    let prov = net.nodes[1].id();
    // run by hand so the UI actions can be inspected
    let now = net.now;
    let acts = net.nodes[0].agent.submit("plan the Goa trip budget".into(), None, now);
    set_root_quorum(&mut net.nodes[0].agent, 1);
    let mut shown = Vec::new();
    let mut all = acts;
    for _ in 0..200 {
        net.deliver(std::mem::take(&mut all));
        net.now += 50;
        let (n, now) = (&mut net.nodes[0], net.now);
        let a = n.agent.tick(&mut n.mdl, now);
        shown.extend(a.iter().filter_map(|x| match x {
            Action::Show { root_id, .. } | Action::Partial { root_id, .. } => Some(root_id.clone()),
            _ => None,
        }));
        all.extend(a);
        for i in 1..3 {
            let (n, now) = (&mut net.nodes[i], net.now);
            all.extend(n.agent.tick(&mut n.mdl, now));
        }
    }
    let paid = &net.nodes[0].agent.paid;
    assert_eq!((paid.spot_agreed, paid.spot_mismatched), (0, 1));
    assert!(paid.rep.view(&prov, net.now).unwrap().spot_bad > 0.9);
    assert!(shown.iter().all(|r| !r.contains("~spot")), "the shadow answer is never shown: {shown:?}");
}

#[test]
fn spot_checks_are_off_at_rate_zero_and_capped_at_ten_percent() {
    let mut net = three(vec!["one".into(), "two".into()]);
    net.nodes[0].agent.set_spot_rate_bp(0);
    net.submit(0, "a");
    net.run(3_000, 50);
    assert_eq!(net.nodes[0].agent.paid.spot_started, 0);
    net.nodes[0].agent.set_spot_rate_bp(5_000);
    assert_eq!(net.nodes[0].agent.paid.spot_rate_bp, reputation::SPOT_RATE_BP_MAX);
    assert_eq!(Agent::new("p".into(), "n".into(), "m".into()).paid.spot_rate_bp, reputation::SPOT_RATE_BP_DEFAULT);
}

#[test]
fn reputation_persists_through_json() {
    let mut net = three(vec![long_text(400)]);
    net.nodes[1].mdl.per_poll = 4;
    let prov = net.nodes[1].id();
    net.submit(0, "x");
    net.run(6_000, 50);
    let json = net.nodes[0].agent.paid.rep.to_json();
    let mut probe = Node::new("probe", vec![], true);
    assert!(probe.agent.take_reputation_json().is_none(), "nothing changed yet");
    probe.agent.load_reputation_json(&json);
    assert!(probe.agent.take_reputation_json().is_some(), "a load marks it for saving");
    let mut fresh = Node::new("fresh", vec![], true);
    fresh.agent.load_reputation_json(&json);
    assert_eq!(fresh.agent.paid.rep.obs(&prov), 1);
}

// ------------------------------------------------------------------ credit conservation (M6)

#[test]
fn a_session_renewal_never_raises_the_cap_above_the_hold() {
    let text = long_text(12_000); // 3000 tokens: more than the 2048-token hold
    let mut net = three(vec![text]);
    for n in &mut net.nodes {
        set_lease_ms(&mut n.agent, 8_000);
    }
    net.nodes[0].agent.set_buy(buyer_terms(true));
    net.nodes[1].mdl.per_poll = 2;
    let _root = net.submit(0, "a long session");
    net.run(25_000, 100); // several renewals while it streams
    net.nodes[1].mdl.per_poll = usize::MAX;
    net.run(30_000, 100);
    let first = net
        .of_kind(Kind::Assign)
        .into_iter()
        .find_map(|a| match &a.payload {
            Payload::Assign { voucher: Some(v), .. } => Some(v.clone()),
            _ => None,
        })
        .expect("assign voucher");
    let renewed: Vec<_> = net
        .of_kind(Kind::Ack)
        .into_iter()
        .filter_map(|e| match &e.payload {
            Payload::RenewAck { voucher: Some(v), .. } => Some(v.clone()),
            _ => None,
        })
        .collect();
    assert!(!renewed.is_empty(), "the session was renewed");
    assert!(renewed.iter().all(|v| v.max_tokens == first.max_tokens), "a renewal extends time, never the cap");
    let hold = amount_for(first.max_tokens, first.price_per_1k);
    assert!(net.nodes[0].wallet.spent_mc <= hold, "never charged beyond the hold");
    assert!(net.nodes[1].wallet.earned_mc <= net.nodes[0].wallet.spent_mc, "no credits from nothing");
    assert_eq!(net.nodes[0].wallet.held_mc(), 0, "hold released");
}

#[test]
fn a_provider_refuses_a_renewal_that_raises_the_cap() {
    let p = Identity::generate();
    let me = Identity::generate();
    let from = p.peer_id();
    let mut t = billing::VoucherTerms {
        provider: me.peer_id(),
        task_id: "t".into(),
        attempt: 1,
        model_id: "m".into(),
        max_tokens: 2048,
        price_per_1k: PRICE,
        rail: "mock".into(),
        session: true,
        nonce: 1,
        ttl_ms: 20_000,
    };
    t.session = true;
    let v0 = billing::sign_voucher(&p, &t, 0);
    let mut st = ChannelState::new(v0.clone(), Role::Provider, 64, 0);
    let big = billing::renew_voucher(&p, &v0, 40_000, 100_000);
    let me_id = me.peer_id();
    let ctx = VerifyCtx { me: &me_id, sender: &from, task_id: "t", attempt: 1, my_price: PRICE, now_ms: 15_000 };
    assert_eq!(st.adopt_renewal(big, &ctx), Err(billing::BillErr::BadRenewal));
}

#[test]
fn earn_is_idempotent_per_channel_seq_and_capped() {
    use crate::apps::swarm::paid::{Wallet, WalletCall, WalletResult};
    let mut w = MockWallet::new(0);
    let earn = |seq, amount_mc, cap_mc| WalletCall::Earn { channel_id: "c".into(), seq, amount_mc, cap_mc };
    let credited = |r: WalletResult| match r {
        WalletResult::Earned { credited_mc, .. } => credited_mc,
        other => panic!("{other:?}"),
    };
    assert_eq!(credited(w.call(earn(2, 10, 100))), 10);
    assert_eq!(credited(w.call(earn(2, 10, 100))), 0, "replay of the same seq");
    assert_eq!(credited(w.call(earn(1, 50, 100))), 0, "an older seq never pays");
    assert_eq!(credited(w.call(earn(3, 30, 100))), 20, "a newer seq pays the difference");
    assert_eq!(credited(w.call(earn(4, 500, 100))), 70, "capped at the voucher's terms");
    assert_eq!(w.earned_mc, 100);
}

/// Tiny deterministic PRNG for the property test.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn credits_are_conserved_over_randomized_sessions_with_drops_renewals_and_cancels() {
    let mut burned_total = 0u64;
    for seed in 1..=24u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let len = 200 + (xorshift(&mut rng) % 12_000) as usize;
        let session = xorshift(&mut rng) % 2 == 0;
        let per_poll = [1usize, 2, 4, usize::MAX][(xorshift(&mut rng) % 4) as usize];
        let drop_receipt_pct = [0u64, 0, 15, 40][(xorshift(&mut rng) % 4) as usize];
        let drop_token_pct = [0u64, 5][(xorshift(&mut rng) % 2) as usize];
        let cancel = xorshift(&mut rng) % 3 == 0;

        let mut net = three(vec![long_text(len)]);
        for n in &mut net.nodes {
            set_lease_ms(&mut n.agent, 8_000);
        }
        net.nodes[0].agent.set_buy(buyer_terms(session));
        net.nodes[1].mdl.per_poll = per_poll;
        let dropped_receipts = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let dr = dropped_receipts.clone();
        let mut frng = rng;
        net.filter = Box::new(move |e| {
            let pct = match e.kind {
                Kind::Receipt => drop_receipt_pct,
                Kind::Token => drop_token_pct,
                _ => 0,
            };
            if pct > 0 && xorshift(&mut frng) % 100 < pct {
                if e.kind == Kind::Receipt {
                    dr.set(dr.get() + 1);
                }
                return None;
            }
            Some(e.clone())
        });
        let root = net.submit(0, "randomized");
        net.run(if cancel { 2_000 } else { 12_000 }, 100);
        if cancel {
            let a = net.nodes[0].agent.cancel(&root);
            net.deliver(a);
        }
        net.run(100_000, 250); // past every receipt timeout and the unclosed-channel grace

        let (spent, earned) = (net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
        let hold = amount_for(2048, PRICE);
        assert!(earned <= spent, "seed {seed}: provider credited {earned} > buyer debited {spent}");
        assert!(spent <= hold, "seed {seed}: buyer debited {spent} beyond the hold {hold}");
        if dropped_receipts.get() == 0 {
            assert_eq!(earned, spent, "seed {seed}: with every receipt delivered the books match");
        }
        burned_total += spent - earned;
        assert_eq!(net.nodes[0].wallet.held_mc(), 0, "seed {seed}: no hold left behind");
        assert_eq!(net.nodes[0].wallet.balance_mc + spent, START_MC, "seed {seed}: buyer balance conserved");
        assert_eq!(net.nodes[1].wallet.balance_mc, START_MC + earned, "seed {seed}: provider balance conserved");
    }
    // Credits only ever disappear (a receipt lost on the wire), never appear.
    let _ = burned_total;
}

// ------------------------------------------------------------------ whole answer in one tick

#[test]
fn whole_answer_and_result_in_one_tick_is_paid_exactly() {
    let text = "[stub] short answer".to_owned();
    let mut net = three(vec![text]);
    // per_poll stays unbounded: every token piece and the Done arrive together.
    let root = net.submit(0, "quick one");
    net.run(8_000, 50);
    assert!(net.closed(0, &root), "the root finished");
    let (spent, earned) = (net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
    assert!(spent > 0, "buyer debited");
    assert_eq!(spent, earned, "provider credited the same");
    assert_eq!(net.nodes[0].wallet.balance_mc + spent, START_MC);
    assert!(net.nodes[0].agent.paid.links.is_empty() && net.nodes[1].agent.paid.links.is_empty());
    assert!(net.nodes[0].agent.paid.channels.is_empty() && net.nodes[1].agent.paid.channels.is_empty());
    assert_eq!(net.nodes[1].agent.paid_view().served_priority, 1);
}

#[test]
fn whole_long_answer_in_one_tick_is_paid_exactly() {
    let mut net = three(vec![long_text(1000)]);
    let root = net.submit(0, "long one");
    net.run(8_000, 50);
    assert!(net.closed(0, &root));
    let want = amount_for(250, PRICE);
    assert_eq!(net.nodes[0].wallet.spent_mc, want);
    assert_eq!(net.nodes[1].wallet.earned_mc, want);
}

/// The Priority provider splits the task and a third peer answers the sub-tasks, so the model
/// behind the paid channel never streams the answer: the assembled text is what gets billed.
fn split_at_provider(child_answers: Vec<String>) -> (Net, String) {
    let mut net = three(vec![]);
    net.nodes[1].mdl.routes.push_back(r#"{"action":"split","subtasks":["part one","part two"]}"#.into());
    net.nodes[2].mdl.answers = child_answers.into();
    let root = net.submit(0, "split me");
    net.run(8_000, 50);
    (net, root)
}

#[test]
fn a_provider_that_splits_the_task_is_paid_for_the_assembled_answer() {
    let (net, root) = split_at_provider(vec!["[stub] part one".into(), "[stub] part two".into()]);
    assert!(net.closed(0, &root), "the root finished");
    let assembled = "[stub] part one | [stub] part two";
    let want = amount_for(tokens_for_chars(assembled.chars().count()), PRICE);
    let (spent, earned) = (net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
    assert_eq!(spent, earned, "debit equals credit");
    assert_eq!(spent, want, "billed for exactly the tokens delivered");
    assert!(spent > 0 || want == 0);
    assert_eq!(net.nodes[0].wallet.balance_mc + spent, START_MC);
    assert!(net.nodes[0].agent.paid.links.is_empty() && net.nodes[1].agent.paid.links.is_empty());
    assert!(net.nodes[0].agent.paid.channels.is_empty() && net.nodes[1].agent.paid.channels.is_empty());
    assert_eq!(net.nodes[1].agent.paid_view().served_priority, 1);
    // the buyer got the assembled text as a metered stream on the Priority task, not only a bare Result
    assert!(net.of_kind(Kind::Token).iter().any(|t| t.task_id == root && t.origin == net.nodes[1].id()));
}

#[test]
fn a_long_split_answer_is_receipted_and_paid_in_full() {
    let (net, root) = split_at_provider(vec![long_text(600), long_text(600)]);
    assert!(net.closed(0, &root));
    let total = 600 + 600 + 3; // two parts and the " | " between them
    let want = amount_for(tokens_for_chars(total), PRICE);
    assert!(want > 0);
    assert_eq!(net.nodes[0].wallet.spent_mc, want);
    assert_eq!(net.nodes[1].wallet.earned_mc, want);
    assert!(net.of_kind(Kind::Receipt).len() >= 2);
    assert!(net.nodes[0].agent.paid.links.is_empty() && net.nodes[1].agent.paid.links.is_empty());
}

#[test]
fn e2e_sized_answer_in_one_tick_is_paid() {
    let text = format!("[stub] priority {}", "lorem ipsum dolor sit amet ".repeat(11));
    let mut net = three(vec![text]);
    let root = net.submit(0, "priority x");
    net.run(8_000, 50);
    assert!(net.closed(0, &root));
    assert!(net.nodes[0].wallet.spent_mc > 0);
    assert_eq!(net.nodes[0].wallet.spent_mc, net.nodes[1].wallet.earned_mc);
}
