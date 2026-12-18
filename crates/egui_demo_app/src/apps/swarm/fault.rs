//! Stage 4: fault-injection harness for the token path.
//!
//! Drives the *real* sender ([`TokenSender`]) and receiver
//! ([`StreamLinks::on_token`]) across a deterministic hostile link with a
//! virtual clock. Frames can be dropped on first transmission, duplicated,
//! reordered ahead of their predecessor, or held back; acks flow back over the
//! same logic the agent uses, so resends are triggered by real timeouts and
//! duplicate acks rather than by a scripted retry loop.

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;

use super::stream::{StreamLinks, StreamMap, TokenChunk, TokenSender};

#[derive(Clone, Debug, Default)]
pub struct FaultProfile {
    /// Sequence numbers not delivered on the first transmission.
    pub drop_first_attempt: Vec<u64>,
    /// Sequence numbers delivered twice on every transmission.
    pub duplicate: Vec<u64>,
    /// Deliver this sequence before its predecessor, forcing a buffered gap.
    pub reorder_before: Option<u64>,
    /// Hold the final chunk's first transmission for a while.
    pub delay_final: bool,
    /// Lose the first N acks on the way back.
    pub drop_acks: usize,
}

#[derive(Debug, Default)]
pub struct TransferReport {
    pub text: String,
    pub done: bool,
    /// Transmissions per sequence (1 = never retried).
    pub attempts: HashMap<u64, u32>,
    pub dropped: usize,
    pub duplicates: usize,
    /// `(seq, transmission#)` in delivery order, for assertions and logs.
    pub log: Vec<(u64, u32)>,
    /// Every partial the receiver would have displayed, in order.
    pub partials: Vec<String>,
    /// Virtual time at which the stream finalized.
    pub finished_ms: u64,
}

const DELAY_FINAL_MS: u64 = 1_000;
const STEP_MS: u64 = 50;
const LIMIT_MS: u64 = 60_000;

struct Link<'a> {
    profile: &'a FaultProfile,
    rx_streams: StreamMap,
    rx: StreamLinks,
    tx: TokenSender,
    sends: HashMap<u64, u32>,
    acks_dropped: usize,
    report: TransferReport,
    held: Vec<(u64, TokenChunk)>,
}

impl Link<'_> {
    /// One transmission of `chunk` at `now`.
    fn transmit(&mut self, chunk: &TokenChunk, now: u64) {
        let n = self.sends.entry(chunk.seq).or_insert(0);
        *n += 1;
        let nth = *n;
        self.report.attempts.insert(chunk.seq, nth);
        if nth == 1 && self.profile.drop_first_attempt.contains(&chunk.seq) {
            self.report.dropped += 1;
            return;
        }
        if nth == 1 && self.profile.delay_final && chunk.is_final {
            self.held.push((now + DELAY_FINAL_MS, chunk.clone()));
            return;
        }
        self.deliver(chunk, nth, now);
    }

    fn deliver(&mut self, chunk: &TokenChunk, nth: u32, now: u64) {
        let copies = if self.profile.duplicate.contains(&chunk.seq) {
            self.report.duplicates += 1;
            2
        } else {
            1
        };
        for _ in 0..copies {
            self.report.log.push((chunk.seq, nth));
            let v = self
                .rx
                .on_token(&mut self.rx_streams, chunk.clone(), None, now);
            if let Some(p) = v.partial {
                self.report.partials.push(p);
            }
            if let Some(upto) = v.ack {
                if self.acks_dropped < self.profile.drop_acks {
                    self.acks_dropped += 1;
                    continue;
                }
                let resend = self.tx.on_ack(upto, now);
                for r in resend {
                    let c = Self::chunk_for(r.seq, r.text, r.is_final, chunk);
                    self.transmit(&c, now);
                }
            }
        }
    }

    fn chunk_for(seq: u64, text: String, is_final: bool, like: &TokenChunk) -> TokenChunk {
        TokenChunk {
            task_id: like.task_id.clone(),
            attempt: like.attempt,
            seq,
            text,
            is_final,
        }
    }
}

/// Run a whole token stream across a simulated peer link with ack/resend.
///
/// `chunks` must be the complete stream in sequence order, ending in a final
/// chunk.
pub fn run_fault_transfer(chunks: &[TokenChunk], profile: &FaultProfile) -> TransferReport {
    let mut link = Link {
        profile,
        rx_streams: StreamMap::new(),
        rx: StreamLinks::default(),
        tx: TokenSender::new("root".into()),
        sends: HashMap::new(),
        acks_dropped: 0,
        report: TransferReport::default(),
        held: Vec::new(),
    };
    let like = chunks.first().cloned().expect("non-empty stream");
    let key = (like.task_id.clone(), like.attempt);

    let mut order: Vec<usize> = (0..chunks.len()).collect();
    if let Some(pos) = profile
        .reorder_before
        .and_then(|before| order.iter().position(|i| chunks[*i].seq == before))
    {
        let moved = order.remove(pos);
        order.insert(pos.saturating_sub(1), moved);
    }
    for c in chunks {
        link.tx.record(c.seq, c.text.clone(), c.is_final, 0);
    }
    for &i in &order {
        link.transmit(&chunks[i], 0);
    }

    let mut now = 0;
    while now < LIMIT_MS {
        if link.rx_streams.get(&key).is_some_and(|s| s.is_done()) {
            break;
        }
        now += STEP_MS;
        let (ready, rest): (Vec<_>, Vec<_>) = link.held.drain(..).partition(|(t, _)| *t <= now);
        link.held = rest;
        for (_, c) in ready {
            let nth = link.sends[&c.seq];
            link.deliver(&c, nth, now);
        }
        for r in link.tx.due(now) {
            let c = Link::chunk_for(r.seq, r.text, r.is_final, &like);
            link.transmit(&c, now);
        }
    }

    let mut report = std::mem::take(&mut link.report);
    if let Some(s) = link.rx_streams.get(&key) {
        report.text = s.text().to_owned();
        report.done = s.is_done();
    }
    report.finished_ms = now;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(seq: u64, text: &str, final_chunk: bool) -> TokenChunk {
        TokenChunk {
            task_id: "root-r1".into(),
            attempt: 1,
            seq,
            text: text.into(),
            is_final: final_chunk,
        }
    }

    fn hello() -> Vec<TokenChunk> {
        vec![
            chunk(0, "Hel", false),
            chunk(1, "lo", false),
            chunk(2, "!", true),
        ]
    }

    /// Partials only ever grow by extension and never expose a gap.
    fn assert_prefix_monotonic(partials: &[String], full: &str) {
        let mut prev = "";
        for p in partials {
            assert!(full.starts_with(p.as_str()), "partial {p:?} is not a prefix of {full:?}");
            assert!(p.len() > prev.len(), "partials must strictly grow: {partials:?}");
            prev = p;
        }
    }

    #[test]
    fn retries_a_dropped_chunk_across_the_peer_link() {
        let profile = FaultProfile {
            drop_first_attempt: vec![1],
            duplicate: vec![0],
            reorder_before: Some(2),
            delay_final: true,
            ..Default::default()
        };
        let report = run_fault_transfer(&hello(), &profile);

        assert!(report.done, "stream should finalize after retransmission");
        assert_eq!(report.text, "Hello!");
        assert_eq!(report.dropped, 1, "seq 1 must be dropped once");
        assert_eq!(report.duplicates, 1, "seq 0 must be duplicated once");
        assert!(report.attempts[&1] > 1, "seq 1 must be retransmitted: {:?}", report.attempts);
        assert!(report.log.iter().any(|(s, n)| *s == 1 && *n > 1));
        assert_eq!(report.attempts[&0], 1, "seq 0 needs no retry");
        assert_prefix_monotonic(&report.partials, "Hello!");
    }

    #[test]
    fn a_clean_link_delivers_without_retry() {
        let report = run_fault_transfer(
            &[chunk(0, "a", false), chunk(1, "b", true)],
            &FaultProfile::default(),
        );
        assert!(report.done);
        assert_eq!(report.text, "ab");
        assert_eq!(report.dropped, 0);
        assert_eq!(report.attempts[&1], 1);
        assert_eq!(report.partials, vec!["a", "ab"]);
    }

    #[test]
    fn dropped_batch_is_resent_and_shown_in_order() {
        let profile = FaultProfile {
            drop_first_attempt: vec![1],
            ..Default::default()
        };
        let report = run_fault_transfer(&hello(), &profile);
        assert!(report.done);
        // seq 2 arrives behind the gap; the dup ack is too early for a fast
        // resend, so the timeout recovers it.
        assert!(report.finished_ms <= super::super::stream::RESEND_MS + STEP_MS);
        // The buffered tail appears together with the resent batch: no gap.
        assert_eq!(report.partials, vec!["Hel", "Hello!"]);
    }

    #[test]
    fn reorder_is_displayed_in_order() {
        let profile = FaultProfile {
            reorder_before: Some(2),
            ..Default::default()
        };
        let report = run_fault_transfer(&hello(), &profile);
        assert!(report.done);
        assert_eq!(report.text, "Hello!");
        assert_prefix_monotonic(&report.partials, "Hello!");
    }

    #[test]
    fn duplicates_do_not_repeat_text_or_partials() {
        let profile = FaultProfile {
            duplicate: vec![0, 1, 2],
            ..Default::default()
        };
        let report = run_fault_transfer(&hello(), &profile);
        assert_eq!(report.text, "Hello!");
        assert_eq!(report.partials, vec!["Hel", "Hello", "Hello!"]);
    }

    #[test]
    fn lost_acks_cause_harmless_resends() {
        let profile = FaultProfile {
            drop_acks: 3,
            ..Default::default()
        };
        let report = run_fault_transfer(&hello(), &profile);
        assert!(report.done);
        assert_eq!(report.text, "Hello!");
        assert_eq!(report.partials, vec!["Hel", "Hello", "Hello!"]);
    }

    #[test]
    fn long_stream_with_many_losses_reassembles() {
        let mut chunks: Vec<TokenChunk> = (0..40).map(|i| chunk(i, &format!("{i},"), false)).collect();
        chunks.push(chunk(40, "end", true));
        let full: String = chunks.iter().map(|c| c.text.as_str()).collect();
        let profile = FaultProfile {
            drop_first_attempt: (0..41).step_by(3).collect(),
            duplicate: vec![5, 6],
            reorder_before: Some(20),
            delay_final: true,
            drop_acks: 4,
        };
        let report = run_fault_transfer(&chunks, &profile);
        assert!(report.done);
        assert_eq!(report.text, full);
        assert_prefix_monotonic(&report.partials, &full);
    }
}
