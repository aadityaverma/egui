//! Stage 4: a small fault-injection harness for the token path.
//!
//! The stream accumulator is pure and tolerates duplicates, reordering and
//! gaps, but it does not transport anything. This module drives a sender/receiver
//! pair through a deliberately hostile link: frames can be dropped on their first
//! transmission, duplicated, reordered ahead of their predecessor, or held back
//! while the gap fills. The sender retransmits every unacknowledged frame with a
//! new attempt number until the receiver finalizes. The report records what the
//! link did, so a test can assert both the reconstructed text and the retries.

use std::collections::{HashMap, HashSet};

use super::stream::{StreamAccumulator, TokenChunk};

#[derive(Clone, Debug, Default)]
pub struct FaultProfile {
    /// Sequence numbers not delivered on the first attempt (retransmitted later).
    pub drop_first_attempt: Vec<u64>,
    /// Sequence numbers delivered twice on a given attempt.
    pub duplicate: Vec<u64>,
    /// Deliver this sequence before its predecessor, forcing a buffered gap.
    pub reorder_before: Option<u64>,
    /// Hold the final chunk on the first attempt until the gap fills.
    pub delay_final: bool,
}

#[derive(Debug, Default)]
pub struct TransferReport {
    pub text: String,
    pub done: bool,
    /// Highest attempt in which each sequence was delivered.
    pub attempts: HashMap<u64, u32>,
    pub dropped: usize,
    pub duplicates: usize,
    /// `(seq, attempt)` in delivery order, for assertions and logs.
    pub log: Vec<(u64, u32)>,
}

/// Run a whole token stream across a simulated peer link with retries.
///
/// `chunks` must be the complete stream in sequence order, ending in a final
/// chunk. The receiver is a [`StreamAccumulator`]; the sender re-offers every
/// unacknowledged chunk on each round with `attempt + 1`.
pub fn run_fault_transfer(chunks: Vec<TokenChunk>, profile: &FaultProfile) -> TransferReport {
    let mut rx = StreamAccumulator::new();
    let mut acked: HashSet<u64> = HashSet::new();
    let mut attempts: HashMap<u64, u32> = HashMap::new();
    let mut log: Vec<(u64, u32)> = Vec::new();
    let mut dropped = 0usize;
    let mut duplicates = 0usize;
    let mut attempt = 1u32;

    // Reorder one sequence ahead of its predecessor, if requested.
    let mut order: Vec<usize> = (0..chunks.len()).collect();
    if let Some(before) = profile.reorder_before {
        if let Some(pos) = order.iter().position(|i| chunks[*i].seq == before) {
            let first = order.remove(pos);
            order.insert(0, first);
        }
    }

    for _ in 0..32 {
        for &i in &order {
            let chunk = &chunks[i];
            if acked.contains(&chunk.seq) {
                continue;
            }
            if attempt == 1 && profile.drop_first_attempt.contains(&chunk.seq) {
                dropped += 1;
                continue;
            }
            if attempt == 1 && profile.delay_final && chunk.is_final {
                // Hold the final until the gap fills; the accumulator must
                // buffer it rather than emit partial text as final.
                continue;
            }
            if profile.duplicate.contains(&chunk.seq) {
                rx.push(chunk.clone());
                duplicates += 1;
                log.push((chunk.seq, attempt));
            }
            attempts.insert(chunk.seq, attempt);
            rx.push(chunk.clone());
            log.push((chunk.seq, attempt));
            // Every delivered frame is acked; only gaps are retransmitted.
            acked.insert(chunk.seq);
        }
        if rx.is_done() {
            break;
        }
        attempt += 1;
        // Retransmit every unacknowledged chunk; this is the peer-to-peer
        // retry that a real transport would trigger on a timeout/ack.
        for chunk in &chunks {
            if acked.contains(&chunk.seq) {
                continue;
            }
            attempts.insert(chunk.seq, attempt);
            rx.push(chunk.clone());
            log.push((chunk.seq, attempt));
            acked.insert(chunk.seq);
        }
    }

    TransferReport {
        text: rx.text().to_owned(),
        done: rx.is_done(),
        attempts,
        dropped,
        duplicates,
        log,
    }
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

    #[test]
    fn retries_a_dropped_chunk_across_the_peer_link() {
        // Root -> worker: seq 1 is lost on the first hop, seq 0 is duplicated,
        // seq 2 is reordered ahead of seq 1 and held until the gap fills.
        let chunks = vec![
            chunk(0, "Hel", false),
            chunk(1, "lo", false),
            chunk(2, "!", true),
        ];
        let profile = FaultProfile {
            drop_first_attempt: vec![1],
            duplicate: vec![0],
            reorder_before: Some(2),
            delay_final: true,
            ..Default::default()
        };

        let report = run_fault_transfer(chunks, &profile);

        assert!(report.done, "stream should finalize after retransmission");
        assert_eq!(report.text, "Hello!");
        assert_eq!(report.dropped, 1, "seq 1 must be dropped once");
        assert_eq!(report.duplicates, 1, "seq 0 must be duplicated once");
        assert!(
            report.attempts.get(&1).map_or(false, |a| *a > 1),
            "seq 1 must be retransmitted: {:?}",
            report.attempts
        );
        assert!(
            report
                .log
                .iter()
                .any(|(seq, attempt)| *seq == 1 && *attempt > 1),
            "delivery log must contain a seq 1 retry: {:?}",
            report.log
        );
        assert_eq!(report.attempts.get(&0), Some(&1), "seq 0 needs no retry");
    }

    #[test]
    fn a_clean_link_delivers_without_retry() {
        let chunks = vec![chunk(0, "a", false), chunk(1, "b", true)];
        let report = run_fault_transfer(chunks, &FaultProfile::default());

        assert!(report.done);
        assert_eq!(report.text, "ab");
        assert_eq!(report.dropped, 0);
        assert_eq!(report.duplicates, 0);
        assert_eq!(report.attempts.get(&1), Some(&1));
    }
}
