//! Stage 1 foundation: offers, assignments and leases.
//!
//! Pure and host-testable: no transport, no clock injection beyond `now_ms`.
//! The live routing path still uses the current `should_execute`/claim logic
//! until this is wired into `agent`; the feature keeps old behaviour intact.

use super::proto::Lane;
use std::collections::HashMap;

/// A session lease lasts this long (the 20 s per-task lease nests inside it).
#[allow(dead_code)] // session wiring is lane B1b
pub const SESSION_LEASE_MS: u64 = 300_000;
/// Cumulative token cap of one session channel.
#[allow(dead_code)] // session wiring is lane B1b
pub const SESSION_MAX_TOKENS: u32 = 100_000;

/// A paid session: one channel kept across many tasks so the provider can keep
/// the model warm. Ends at `expires_ms` or when the tokens run out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLease {
    pub channel_id: String,
    pub expires_ms: u64,
    pub tokens_left: u32,
}

#[allow(dead_code)] // session wiring is lane B1b
impl SessionLease {
    pub fn open(channel_id: String, now_ms: u64) -> Self {
        Self {
            channel_id,
            expires_ms: now_ms.saturating_add(SESSION_LEASE_MS),
            tokens_left: SESSION_MAX_TOKENS,
        }
    }

    pub fn is_live(&self, now_ms: u64) -> bool {
        now_ms < self.expires_ms && self.tokens_left > 0
    }

    /// Account for tokens served (saturating at zero).
    pub fn consume(&mut self, tokens: u32) {
        self.tokens_left = self.tokens_left.saturating_sub(tokens);
    }

    /// Cumulative tokens used so far on this session channel.
    pub fn used(&self) -> u32 {
        SESSION_MAX_TOKENS - self.tokens_left
    }

    /// Terms for a renewal voucher: `(expires_ms, cumulative max_tokens)`.
    /// The voucher never outlives the session; the cap stays cumulative so
    /// receipts keep counting across tasks. `None` once the session is over.
    pub fn renewal_terms(&self, now_ms: u64, task_lease_ms: u64) -> Option<(u64, u32)> {
        if !self.is_live(now_ms) {
            return None;
        }
        Some((now_ms.saturating_add(task_lease_ms).min(self.expires_ms), SESSION_MAX_TOKENS))
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_LEASE_MS: u64 = 20_000;
pub const MAX_ATTEMPTS: u32 = 3;
/// Load above which a peer declines new work (matches `LOAD_ACCEPT_THRESHOLD`).
pub const MAX_LOAD: f32 = 0.75;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Offer {
    pub peer: String,
    pub model: String,
    /// Advertised current load, 0..1.
    pub load: f32,
    pub tok_per_s: f32,
    /// Prompt tokens the peer's context can hold.
    pub max_ctx: u32,
    /// Lanes sold (`Priority` = both). Absent on older peers: `Free`.
    pub lane: Lane,
    pub models: Vec<String>,
    /// Millicredits per 1000 tokens (Priority lane).
    pub price_per_1k: Option<u32>,
    /// Empty means "mock only" (the pre-paid default).
    pub accepted_rails: Vec<String>,
}

impl Offer {
    /// May a buyer send a `lane` request to this peer at no more than
    /// `max_price_per_1k` on `rail`? Free is always fine; Priority needs the
    /// peer to have advertised it, a price within budget, and the rail.
    #[allow(dead_code)] // consumed by the agent wiring (lane B1b)
    pub fn serves(&self, lane: Lane, max_price_per_1k: Option<u32>, rail: &str) -> bool {
        if lane == Lane::Free {
            return true;
        }
        let rails_ok = if self.accepted_rails.is_empty() {
            rail == "mock"
        } else {
            self.accepted_rails.iter().any(|r| r == rail)
        };
        self.lane == Lane::Priority
            && rails_ok
            && match (self.price_per_1k, max_price_per_1k) {
                (Some(p), Some(max)) => p <= max,
                (Some(_), None) => false,
                (None, _) => false,
            }
    }

    pub fn can_take(&self, prompt_tokens: u32) -> bool {
        self.max_ctx >= prompt_tokens && self.load <= MAX_LOAD
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: String,
    pub prompt_tokens: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    pub task_id: String,
    pub attempt: u32,
    pub peer: String,
    pub expires_ms: u64,
    /// Window the root granted; renewal extends by this much, not by the
    /// default, so a 60 s test lease is not shortened to 20 s.
    pub lease_ms: u64,
    /// Paid session this assignment belongs to; `None` for ordinary tasks.
    pub session: Option<SessionLease>,
}

impl Assignment {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_ms
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    NoOffer,
    Busy,
    Overloaded,
    NoContext,
}

/// A root's view of the offer set plus the leases it has granted. One lease per
/// live task; a new attempt replaces the old assignment (supersede, never both).
pub struct Plan {
    offers: Vec<Offer>,
    live: HashMap<String, Assignment>,
}

impl Plan {
    pub fn new(offers: Vec<Offer>) -> Self {
        Self {
            offers,
            live: HashMap::new(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn offers(&self) -> &[Offer] {
        &self.offers
    }

    /// Add a peer's advertised capabilities, replacing any earlier offer from
    /// the same peer (a newer Hello/bid should win).
    pub fn add_offer(&mut self, offer: Offer) {
        if let Some(existing) = self.offers.iter_mut().find(|o| o.peer == offer.peer) {
            *existing = offer;
        } else {
            self.offers.push(offer);
        }
    }

    /// Forget every advertised offer. A root calls this when a new attempt
    /// starts so earlier attempts' bids cannot win the next choice.
    pub fn clear_offers(&mut self) {
        self.offers.clear();
    }

    pub fn live(&self, task_id: &str) -> Option<&Assignment> {
        self.live.get(task_id)
    }

    /// Grant with an explicit lease length (the Assign message's `lease_ms`).
    /// If the task already has a live lease for the same attempt, return it so
    /// a duplicate Assign is idempotent; a different attempt supersedes.
    pub fn grant_with_lease(
        &mut self,
        task: &Task,
        attempt: u32,
        lease_ms: u64,
        now_ms: u64,
    ) -> Result<Assignment, Reject> {
        if let Some(existing) = self.live.get(&task.id) {
            if existing.attempt == attempt && !existing.is_expired(now_ms) {
                return Ok((*existing).clone());
            }
            if !existing.is_expired(now_ms) {
                // A live lease from another attempt is still owned: don't steal it.
                return Err(Reject::Busy);
            }
            // Expired: supersede before choosing.
            self.live.remove(&task.id);
        }
        let peer = self.choose(task, now_ms)?.peer.clone();
        let assignment = Assignment {
            task_id: task.id.clone(),
            attempt,
            peer,
            expires_ms: now_ms + lease_ms,
            lease_ms,
            session: None,
        };
        // Superseding is explicit: the previous attempt is no longer live.
        self.live.insert(task.id.clone(), assignment.clone());
        Ok(assignment)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn grant(&mut self, task: &Task, attempt: u32, now_ms: u64) -> Result<Assignment, Reject> {
        self.grant_with_lease(task, attempt, DEFAULT_LEASE_MS, now_ms)
    }

    pub fn renew(&mut self, task_id: &str, attempt: u32, now_ms: u64) -> bool {
        match self.live.get_mut(task_id) {
            Some(a) if a.attempt == attempt && !a.is_expired(now_ms) => {
                a.expires_ms = now_ms + a.lease_ms;
                true
            }
            _ => false,
        }
    }

    pub fn release(&mut self, task_id: &str) {
        self.live.remove(task_id);
    }

    /// Leases that should have expired; callers reassign these (new attempt).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn expired(&self, now_ms: u64) -> Vec<Assignment> {
        self.live
            .values()
            .filter(|a| a.is_expired(now_ms))
            .cloned()
            .collect()
    }

    fn choose(&self, task: &Task, now_ms: u64) -> Result<&Offer, Reject> {
        if self.offers.is_empty() {
            return Err(Reject::NoOffer);
        }
        let live = self.live.get(&task.id);
        if let Some(a) = live {
            if !a.is_expired(now_ms) {
                return Err(Reject::Busy);
            }
        }

        let capable: Vec<&Offer> = self
            .offers
            .iter()
            .filter(|o| o.can_take(task.prompt_tokens))
            .collect();
        if capable.is_empty() {
            // Distinguish "too small" from "too loaded" for the UI and logs.
            return Err(
                if self.offers.iter().any(|o| o.max_ctx < task.prompt_tokens) {
                    Reject::NoContext
                } else {
                    Reject::Overloaded
                },
            );
        }

        // Fastest first, then deterministic by peer id so replays agree.
        let best = capable
            .iter()
            .min_by(|a, b| {
                b.tok_per_s
                    .partial_cmp(&a.tok_per_s)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.peer.cmp(&b.peer))
            })
            .ok_or(Reject::NoOffer)?;
        Ok(*best)
    }
}

// ---- roles by device strength (backlog 2.8) --------------------------------

/// What a peer advertised in Hello, reduced to what strength needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub peer: String,
    pub model_id: String,
    pub model_ready: bool,
    pub load: f32,
    pub tok_per_s: f32,
    /// Advertised context; 0 = unknown.
    pub max_ctx: u32,
}

/// Role a peer plays in a swarm, from strongest to weakest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The single strongest ready, non-weak peer: splits work into subtasks.
    Planner,
    /// Ready and not weak: answers whole tasks and subtasks, never plans.
    Worker,
    /// Weak device (e.g. a phone): answers leaf subtasks only; never plans,
    /// never fans out.
    Leaf,
    /// Model not ready: no role until it is.
    Unavailable,
}

/// A measured speed below this (tokens/s) marks a weak device.
pub const WEAK_TOK_PER_S: f32 = 4.0;
/// An advertised context below this marks a weak device.
pub const WEAK_MAX_CTX: u32 = 2048;
/// Speed assumed when a peer has not measured one yet (`tok_per_s <= 0`).
pub const UNKNOWN_TOK_PER_S: f32 = 8.0;
/// Context at which the context factor saturates at 1.0.
pub const FULL_CTX: u32 = 8192;

/// Parameters (billions) parsed from a model id such as `qwen2.5-0.5b-instruct`
/// or `Llama-3.2-3B`; `1.0` when none is found.
pub fn model_size_b(model_id: &str) -> f32 {
    let lower = model_id.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<f32> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            // A size is a number followed by `b` that does not start a word
            // ("0.5b", not "2b4" version noise or "8bit").
            if bytes.get(i) == Some(&b'b')
                && bytes.get(i + 1).is_none_or(|c| !c.is_ascii_alphabetic())
            {
                if let Ok(v) = lower[start..i].parse::<f32>() {
                    if v > 0.0 && best.is_none_or(|b| v > b) {
                        best = Some(v);
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    best.unwrap_or(1.0)
}

/// Strength score (higher = stronger):
///
/// `tok_per_s x sqrt(size_b) x ctx_factor x (1 - 0.5 x load)`
///
/// * `tok_per_s`: measured speed, `UNKNOWN_TOK_PER_S` while unmeasured.
/// * `size_b`: parameters in billions parsed from the model id (1.0 if absent),
///   clamped to 0.1..=70; the square root keeps a 7B model ahead of a 0.5B one
///   without letting size drown out speed.
/// * `ctx_factor`: `min(max_ctx, 8192) / 8192`, 1.0 when unknown.
/// * load (0..1) halves the score at most; it is transient, so it only discounts.
pub fn strength(c: &Candidate) -> f32 {
    let tps = if c.tok_per_s > 0.0 {
        c.tok_per_s
    } else {
        UNKNOWN_TOK_PER_S
    };
    let size = model_size_b(&c.model_id).clamp(0.1, 70.0).sqrt();
    let ctx = if c.max_ctx == 0 {
        1.0
    } else {
        (c.max_ctx.min(FULL_CTX) as f32) / FULL_CTX as f32
    };
    let load = 1.0 - 0.5 * c.load.clamp(0.0, 1.0);
    tps * size * ctx * load
}

/// Weak devices answer leaf subtasks only. Unknown speed/context is not weak.
pub fn is_weak(c: &Candidate) -> bool {
    (c.tok_per_s > 0.0 && c.tok_per_s < WEAK_TOK_PER_S)
        || (c.max_ctx > 0 && c.max_ctx < WEAK_MAX_CTX)
}

/// Roles for every candidate, strongest first (ties broken by lowest peer id so
/// every peer computes the same table from the same Hellos). Exactly one ready,
/// non-weak peer is the planner; if none qualifies there is no planner and the
/// swarm answers without fan-out.
pub fn assign_roles(candidates: &[Candidate]) -> Vec<(String, Role)> {
    let mut ranked: Vec<&Candidate> = candidates.iter().collect();
    ranked.sort_by(|a, b| {
        strength(b)
            .partial_cmp(&strength(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.peer.cmp(&b.peer))
    });
    let mut planner_taken = false;
    ranked
        .into_iter()
        .map(|c| {
            let role = if !c.model_ready {
                Role::Unavailable
            } else if is_weak(c) {
                Role::Leaf
            } else if !planner_taken {
                planner_taken = true;
                Role::Planner
            } else {
                Role::Worker
            };
            (c.peer.clone(), role)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(peer: &str, tok_per_s: f32, load: f32, max_ctx: u32) -> Offer {
        Offer {
            peer: peer.to_owned(),
            model: "test".to_owned(),
            load,
            tok_per_s,
            max_ctx,
            ..Default::default()
        }
    }

    fn task(tokens: u32) -> Task {
        Task {
            id: "t1".to_owned(),
            prompt_tokens: tokens,
        }
    }

    #[test]
    fn picks_fastest_capable_free_peer() {
        let mut plan = Plan::new(vec![
            offer("slow", 10.0, 0.2, 1000),
            offer("busy", 50.0, 0.9, 1000), // too loaded
            offer("mid", 20.0, 0.3, 1000),
        ]);
        let a = plan.grant(&task(100), 1, 0).expect("should assign");
        assert_eq!(a.peer, "mid");
        assert_eq!(a.attempt, 1);
        assert_eq!(a.expires_ms, DEFAULT_LEASE_MS);
    }

    #[test]
    fn ties_break_by_peer_id() {
        let mut plan = Plan::new(vec![
            offer("zeta", 30.0, 0.2, 1000),
            offer("alpha", 30.0, 0.2, 1000),
        ]);
        let a = plan.grant(&task(10), 1, 0).unwrap();
        assert_eq!(a.peer, "alpha");
    }

    #[test]
    fn same_task_is_busy_until_the_lease_expires() {
        let mut plan = Plan::new(vec![
            offer("a", 40.0, 0.1, 1000),
            offer("b", 20.0, 0.1, 1000),
        ]);
        plan.grant(&task(10), 1, 0).unwrap();
        assert_eq!(plan.grant(&task(10), 2, 1000), Err(Reject::Busy));

        // After expiry the same task can be reassigned with a new attempt.
        let a = plan.grant(&task(10), 2, DEFAULT_LEASE_MS).unwrap();
        assert_eq!(a.peer, "a");
        assert_eq!(a.attempt, 2);
    }

    #[test]
    fn expired_lease_allows_reassignment() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.1, 1000)]);
        plan.grant(&task(10), 1, 0).unwrap();
        assert_eq!(plan.expired(DEFAULT_LEASE_MS - 1).len(), 0);
        let a = plan.grant(&task(10), 2, DEFAULT_LEASE_MS).unwrap();
        assert_eq!(a.peer, "a");
        assert_eq!(a.attempt, 2);
        assert_eq!(plan.expired(DEFAULT_LEASE_MS + 1).len(), 0);
    }

    #[test]
    fn rejects_when_nothing_can_fit_the_context() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.1, 50)]);
        assert_eq!(plan.grant(&task(100), 1, 0), Err(Reject::NoContext));
    }

    #[test]
    fn rejects_when_everything_is_overloaded() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.9, 1000)]);
        assert_eq!(plan.grant(&task(10), 1, 0), Err(Reject::Overloaded));
    }

    #[test]
    fn rejects_with_no_offers() {
        let mut plan = Plan::new(vec![]);
        assert_eq!(plan.grant(&task(10), 1, 0), Err(Reject::NoOffer));
    }

    #[test]
    fn renew_extends_only_the_current_attempt() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.1, 1000)]);
        plan.grant(&task(10), 1, 0).unwrap();
        assert!(plan.renew("t1", 1, 1000));
        assert!(!plan.renew("t1", 2, 2000)); // stale attempt
        assert!(!plan.renew("t1", 1, 1000 + DEFAULT_LEASE_MS + 1)); // expired
        let a = plan.live("t1").unwrap();
        assert_eq!(a.expires_ms, 1000 + DEFAULT_LEASE_MS);
    }

    #[test]
    fn renew_uses_the_granted_lease_window_not_the_default() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.1, 1000)]);
        let granted = plan.grant_with_lease(&task(10), 1, 60_000, 0).unwrap();
        assert_eq!(granted.lease_ms, 60_000);
        assert!(plan.renew("t1", 1, 1000));
        assert_eq!(plan.live("t1").unwrap().expires_ms, 61_000);
    }

    #[test]
    fn release_frees_the_peer_for_the_next_root() {
        let mut plan = Plan::new(vec![offer("a", 40.0, 0.1, 1000)]);
        plan.grant(&task(10), 1, 0).unwrap();
        plan.release("t1");
        assert!(plan.live("t1").is_none());
        assert_eq!(plan.grant(&task(10), 2, 100).unwrap().peer, "a");
    }

    #[test]
    fn add_offer_replaces_a_peer_and_duplicate_assign_is_idempotent() {
        let mut plan = Plan::new(vec![
            offer("a", 10.0, 0.1, 1000),
            offer("b", 20.0, 0.1, 1000),
        ]);
        // A newer bid from "a" makes it the fastest; add_offer replaces it.
        plan.add_offer(offer("a", 99.0, 0.1, 1000));
        let t = task(10);

        let first = plan.grant_with_lease(&t, 1, 5_000, 0).unwrap();
        assert_eq!(first.peer, "a");
        assert_eq!(first.expires_ms, 5_000);

        // Re-sending the same Assign must not extend the lease or re-pick.
        let again = plan.grant_with_lease(&t, 1, 5_000, 1_000).unwrap();
        assert_eq!(again.expires_ms, 5_000);

        // A new attempt after the old lease expired supersedes it.
        let next = plan.grant_with_lease(&t, 2, 5_000, 6_000).unwrap();
        assert_eq!(next.attempt, 2);
        assert_eq!(next.expires_ms, 11_000);
    }

    fn cand(peer: &str, model: &str, tps: f32, load: f32, ctx: u32) -> Candidate {
        Candidate {
            peer: peer.to_owned(),
            model_id: model.to_owned(),
            model_ready: true,
            load,
            tok_per_s: tps,
            max_ctx: ctx,
        }
    }

    fn role_of(roles: &[(String, Role)], peer: &str) -> Role {
        roles.iter().find(|(p, _)| p == peer).unwrap().1
    }

    #[test]
    fn model_size_is_parsed_from_the_id() {
        assert_eq!(model_size_b("qwen2.5-0.5b-instruct"), 0.5);
        assert_eq!(model_size_b("Llama-3.2-3B"), 3.0);
        assert_eq!(model_size_b("qwen-7b-q4"), 7.0);
        assert_eq!(model_size_b("mystery"), 1.0);
        assert_eq!(model_size_b("model-8bit"), 1.0);
    }

    #[test]
    fn strength_orders_by_speed_size_context_and_load() {
        let base = cand("a", "m-1b", 20.0, 0.0, 8192);
        assert!(strength(&cand("a", "m-1b", 40.0, 0.0, 8192)) > strength(&base));
        assert!(strength(&cand("a", "m-7b", 20.0, 0.0, 8192)) > strength(&base));
        assert!(strength(&cand("a", "m-1b", 20.0, 0.0, 2048)) < strength(&base));
        assert!(strength(&cand("a", "m-1b", 20.0, 0.8, 8192)) < strength(&base));
        // Load only discounts: a loaded fast peer still beats an idle slow one.
        assert!(strength(&cand("a", "m-1b", 40.0, 1.0, 8192)) >= strength(&base));
    }

    #[test]
    fn planner_is_the_strongest_ready_peer() {
        let roles = assign_roles(&[
            cand("a", "m-1b", 10.0, 0.0, 8192),
            cand("b", "m-7b", 30.0, 0.0, 8192),
            cand("c", "m-1b", 20.0, 0.0, 8192),
        ]);
        assert_eq!(role_of(&roles, "b"), Role::Planner);
        assert_eq!(role_of(&roles, "c"), Role::Worker);
        assert_eq!(role_of(&roles, "a"), Role::Worker);
        assert_eq!(roles[0].0, "b", "strongest first");
    }

    #[test]
    fn weak_peer_never_plans_even_alone_or_strongest_by_size() {
        let phone = cand("phone", "m-70b", 2.0, 0.0, 8192);
        assert!(is_weak(&phone));
        let roles = assign_roles(&[phone.clone(), cand("pc", "m-1b", 10.0, 0.0, 8192)]);
        assert_eq!(role_of(&roles, "phone"), Role::Leaf);
        assert_eq!(role_of(&roles, "pc"), Role::Planner);
        let alone = assign_roles(&[phone]);
        assert_eq!(role_of(&alone, "phone"), Role::Leaf);
        let small_ctx = cand("tiny", "m-1b", 50.0, 0.0, 1024);
        assert!(is_weak(&small_ctx));
    }

    #[test]
    fn unready_peer_is_unavailable_and_never_plans() {
        let mut slow = cand("a", "m-1b", 99.0, 0.0, 8192);
        slow.model_ready = false;
        let roles = assign_roles(&[slow, cand("b", "m-1b", 10.0, 0.0, 8192)]);
        assert_eq!(role_of(&roles, "a"), Role::Unavailable);
        assert_eq!(role_of(&roles, "b"), Role::Planner);
    }

    #[test]
    fn ties_break_by_peer_id_and_planner_is_re_elected_when_it_leaves() {
        let all = [
            cand("p2", "m-1b", 10.0, 0.0, 8192),
            cand("p1", "m-1b", 10.0, 0.0, 8192),
            cand("p3", "m-1b", 10.0, 0.0, 8192),
        ];
        let roles = assign_roles(&all);
        assert_eq!(role_of(&roles, "p1"), Role::Planner);
        // Input order does not matter.
        let mut rev = all.clone();
        rev.reverse();
        assert_eq!(assign_roles(&rev), roles);
        // The planner leaves: the next strongest takes over.
        let left = assign_roles(&all[..1].iter().chain(&all[2..]).cloned().collect::<Vec<_>>());
        assert_eq!(role_of(&left, "p2"), Role::Planner);
        assert_eq!(role_of(&left, "p3"), Role::Worker);
    }
}
