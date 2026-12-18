//! Retry policy for replies whose widgets did not validate.
//!
//! Scheduling lives in [`crate::apps::llm::GenQueue`]; this adds only the part
//! it does not have -- how many times a session may re-ask, and what to say
//! differently each time.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

use crate::apps::llm::SessionId;
use std::collections::HashMap;

/// Three attempts total. Each costs a full generation, so the worst case is
/// roughly 24-90 s. That is the price of never showing broken UI, and it is
/// stated here rather than discovered.
pub const MAX_ATTEMPTS: u8 = 3;

/// Corrective line appended on retry.
///
/// Decoding is greedy and therefore deterministic: re-sending the identical
/// prompt reproduces the identical reply. The correction is the only thing that
/// actually changes the result, so a retry without one is wasted latency.
pub fn corrective_line(reason: super::dsl::Reason) -> &'static str {
    use super::dsl::Reason;
    match reason {
        Reason::UnknownKind => {
            "Your last reply used a tag name that does not exist. Use only: \
             slider, checkbox, button, text, color, combo, progress."
        }
        Reason::MissingLabel | Reason::PlaceholderLabel => {
            "Every tag must have a real label, for example label=\"Volume\". \
             Never write label=TEXT or label=NAME."
        }
        Reason::MissingOptions => {
            "A combo tag must list its choices, for example \
             options=\"Small,Medium,Large\"."
        }
        Reason::ValueOutOfRange => "Use plain decimal numbers for values, for example value=0.4.",
        Reason::TooMany => "Emit at most a few widgets. Do not list every widget type.",
    }
}

/// How many attempts each session has spent on its current turn.
#[derive(Default)]
pub struct RetryBudget {
    attempts: HashMap<SessionId, u8>,
}

impl RetryBudget {
    /// Attempts already spent on this session's current turn.
    pub fn spent(&self, session: SessionId) -> u8 {
        self.attempts.get(&session).copied().unwrap_or(0)
    }

    /// Consume one attempt. Returns false once the budget is gone, at which
    /// point the caller degrades the reply to plain prose.
    pub fn consume(&mut self, session: SessionId) -> bool {
        let spent = self.attempts.entry(session).or_insert(0);
        *spent += 1;
        *spent < MAX_ATTEMPTS
    }

    /// Called when a turn ends, successfully or not.
    pub fn reset(&mut self, session: SessionId) {
        self.attempts.remove(&session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::pocagi_sessions::dsl::Reason;

    #[test]
    fn a_session_gets_three_attempts_then_gives_up() {
        let mut b = RetryBudget::default();
        assert!(b.consume(1), "first failure may retry");
        assert!(b.consume(1), "second failure may retry");
        assert!(!b.consume(1), "third exhausts the budget");
        assert_eq!(b.spent(1), MAX_ATTEMPTS);
    }

    #[test]
    fn budgets_are_per_session() {
        let mut b = RetryBudget::default();
        b.consume(1);
        b.consume(1);
        assert_eq!(b.spent(2), 0, "one session must not spend another's budget");
        assert!(b.consume(2));
    }

    #[test]
    fn a_finished_turn_restores_the_budget() {
        let mut b = RetryBudget::default();
        b.consume(1);
        b.reset(1);
        assert_eq!(b.spent(1), 0, "the next question starts fresh");
    }

    #[test]
    fn each_reason_says_something_different() {
        // A retry that repeats itself reproduces the same greedy output.
        let lines = [
            corrective_line(Reason::UnknownKind),
            corrective_line(Reason::MissingOptions),
            corrective_line(Reason::ValueOutOfRange),
            corrective_line(Reason::TooMany),
        ];
        let mut unique = lines.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), lines.len());
        assert!(lines.iter().all(|l| !l.is_empty()));
    }
}
