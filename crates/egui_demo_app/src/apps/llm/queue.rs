// Built and unit-tested but not (fully) wired into the running app yet.
#![expect(dead_code)]

use std::collections::VecDeque;

pub type SessionId = u64;

/// Queue depth treated as full load. Chosen so a handful of waiting sessions
/// reads as busy to the swarm without pinning `load` at 1.0 constantly.
pub const GEN_QUEUE_CAP: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuePos {
    /// Will be served by the next `start_next`.
    Next,
    /// This many sessions are ahead.
    Behind(usize),
}

/// Serialises generations across sessions.
///
/// One worker holds one `generator`, so exactly one generation may run at a
/// time. `load` is therefore queue depth against a cap, not a count of
/// concurrent jobs.
#[derive(Default)]
pub struct GenQueue {
    waiting: VecDeque<SessionId>,
    running: Option<SessionId>,
    last_tok_per_s: Option<f32>,
}

impl GenQueue {
    pub fn enqueue(&mut self, session: SessionId) -> QueuePos {
        self.waiting.push_back(session);
        let ahead = self.waiting.len() - 1 + usize::from(self.running.is_some());
        if ahead == 0 {
            QueuePos::Next
        } else {
            QueuePos::Behind(ahead)
        }
    }

    pub fn start_next(&mut self) -> Option<SessionId> {
        if self.running.is_some() {
            return None;
        }
        self.running = self.waiting.pop_front();
        self.running
    }

    pub fn finish(&mut self, elapsed_ms: f64, tokens: u32) {
        self.running = None;
        if elapsed_ms > 0.0 && tokens > 0 {
            self.last_tok_per_s = Some((f64::from(tokens) / (elapsed_ms / 1000.0)) as f32);
        }
    }

    pub fn running(&self) -> Option<SessionId> {
        self.running
    }

    pub fn load(&self) -> f32 {
        let depth = self.waiting.len() + usize::from(self.running.is_some());
        (depth as f32 / GEN_QUEUE_CAP as f32).min(1.0)
    }

    pub fn tok_per_s(&self) -> Option<f32> {
        self.last_tok_per_s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_sessions_first_in_first_out() {
        let mut q = GenQueue::default();
        q.enqueue(1);
        q.enqueue(2);
        assert_eq!(q.start_next(), Some(1));
        q.finish(1000.0, 10);
        assert_eq!(q.start_next(), Some(2));
    }

    #[test]
    fn refuses_to_start_a_second_generation_while_one_runs() {
        let mut q = GenQueue::default();
        q.enqueue(1);
        q.enqueue(2);
        assert_eq!(q.start_next(), Some(1));
        assert_eq!(
            q.start_next(),
            None,
            "only one worker, so only one generation"
        );
    }

    #[test]
    fn load_is_queue_depth_against_the_cap() {
        let mut q = GenQueue::default();
        assert_eq!(q.load(), 0.0);
        for i in 0..GEN_QUEUE_CAP {
            q.enqueue(i as u64);
        }
        assert_eq!(q.load(), 1.0);
    }

    #[test]
    fn load_is_clamped_when_the_queue_exceeds_the_cap() {
        let mut q = GenQueue::default();
        for i in 0..(GEN_QUEUE_CAP * 3) {
            q.enqueue(i as u64);
        }
        assert_eq!(q.load(), 1.0, "load must never exceed 1.0");
    }

    #[test]
    fn tok_per_s_is_unknown_until_a_generation_completes() {
        let mut q = GenQueue::default();
        assert_eq!(q.tok_per_s(), None);
        q.enqueue(1);
        q.start_next();
        q.finish(2000.0, 40);
        assert_eq!(q.tok_per_s(), Some(20.0));
    }

    #[test]
    fn a_zero_length_generation_does_not_divide_by_zero() {
        let mut q = GenQueue::default();
        q.enqueue(1);
        q.start_next();
        q.finish(0.0, 5);
        assert_eq!(
            q.tok_per_s(),
            None,
            "cannot derive a rate from zero elapsed time"
        );
    }

    #[test]
    fn position_reports_where_a_session_sits() {
        let mut q = GenQueue::default();
        assert_eq!(q.enqueue(1), QueuePos::Next);
        assert_eq!(q.enqueue(2), QueuePos::Behind(1));
    }
}
