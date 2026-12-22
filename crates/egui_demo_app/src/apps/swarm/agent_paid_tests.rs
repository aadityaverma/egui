//! Agent-level tests of the paid Priority lane: three-peer end to end, late
//! receipt, dropped stream, preemption, the Free bucket, old peers, sessions.
//! (The pure halves live in `billing.rs` and `agent::lanes`.)

use super::*;
use crate::apps::swarm::billing::{amount_for, RECEIPT_TIMEOUT_MS, STALL_MS};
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
}

impl Gen {
    fn new(answers: Vec<String>) -> Self {
        Self { answers: answers.into(), active: Vec::new(), per_poll: usize::MAX, cancelled: Vec::new(), started: Vec::new() }
    }
}

impl Inference for Gen {
    fn start(&mut self, task_id: &str, job: Job, _prompt: &str) {
        self.started.push((task_id.to_owned(), job));
        let text = match job {
            Job::Route => r#"{"action":"answer"}"#.to_owned(),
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
