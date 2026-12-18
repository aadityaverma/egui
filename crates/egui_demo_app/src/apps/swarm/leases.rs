//! Stage 1 foundation: offers, assignments and leases.
//!
//! Pure and host-testable: no transport, no clock injection beyond `now_ms`.
//! The live routing path still uses the current `should_execute`/claim logic
//! until this is wired into `agent`; the feature keeps old behaviour intact.

use std::collections::HashMap;

pub const DEFAULT_LEASE_MS: u64 = 20_000;
pub const MAX_ATTEMPTS: u32 = 3;
/// Load above which a peer declines new work (matches `LOAD_ACCEPT_THRESHOLD`).
pub const MAX_LOAD: f32 = 0.75;

#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub peer: String,
    pub model: String,
    /// Advertised current load, 0..1.
    pub load: f32,
    pub tok_per_s: f32,
    /// Prompt tokens the peer's context can hold.
    pub max_ctx: u32,
}

impl Offer {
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
        };
        // Superseding is explicit: the previous attempt is no longer live.
        self.live.insert(task.id.clone(), assignment.clone());
        Ok(assignment)
    }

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
}
