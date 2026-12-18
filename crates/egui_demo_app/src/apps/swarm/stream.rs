//! Stage 4: keyed streaming chunks with duplicate/reorder tolerance.
//!
//! Pure and host-testable. A stream is ordered by `seq`; duplicates are
//! dropped, gaps are buffered, and the accumulated text is only returned when
//! the final chunk for that sequence arrives. This is the deduplication
//! primitive the transport/UI will use once `Kind::Token` lands.

use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenChunk {
    pub task_id: String,
    pub attempt: u32,
    pub seq: u64,
    pub text: String,
    pub is_final: bool,
}

#[derive(Default)]
pub struct StreamAccumulator {
    next_seq: u64,
    pending: BTreeMap<u64, TokenChunk>,
    seen: HashSet<u64>,
    text: String,
    done: bool,
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Next sequence number; used to attach a final token after the last delta.
    pub fn seq(&self) -> u64 {
        self.next_seq
    }

    /// Append a delta from a live stream. Returns `(cumulative_text, seq)` so
    /// the caller can echo the same sequence number back over the wire.
    pub fn append(&mut self, delta: &str) -> (String, u64) {
        let seq = self.next_seq;
        let chunk = TokenChunk {
            task_id: String::new(),
            attempt: 0,
            seq,
            text: delta.to_owned(),
            is_final: false,
        };
        let _ = self.push(chunk);
        (self.text().to_owned(), seq)
    }

    /// Accept one chunk. Returns the accumulated text when the stream finalizes,
    /// otherwise `None`. Duplicates and early/out-of-order chunks never
    /// corrupt the text; they are buffered until their turn.
    pub fn push(&mut self, chunk: TokenChunk) -> Option<String> {
        if self.done {
            return None;
        }
        if !self.seen.insert(chunk.seq) {
            return None;
        }
        if chunk.seq > self.next_seq {
            self.pending.insert(chunk.seq, chunk);
            return None;
        }

        self.text.push_str(&chunk.text);
        self.next_seq += 1;
        if chunk.is_final {
            self.done = true;
            return Some(self.text.clone());
        }
        self.drain_pending()
    }

    fn drain_pending(&mut self) -> Option<String> {
        while let Some(chunk) = self.pending.remove(&self.next_seq) {
            self.text.push_str(&chunk.text);
            self.next_seq += 1;
            if chunk.is_final {
                self.done = true;
                return Some(self.text.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(seq: u64, text: &str, is_final: bool) -> TokenChunk {
        TokenChunk {
            task_id: "t1".into(),
            attempt: 1,
            seq,
            text: text.into(),
            is_final,
        }
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut s = StreamAccumulator::new();
        assert_eq!(s.push(chunk(0, "a", false)), None);
        assert_eq!(s.push(chunk(0, "a", false)), None);
        assert_eq!(s.text(), "a");
    }

    #[test]
    fn out_of_order_chunks_wait_for_the_gap() {
        let mut s = StreamAccumulator::new();
        assert_eq!(s.push(chunk(2, "c", false)), None);
        assert_eq!(s.text(), "");
        assert_eq!(s.push(chunk(0, "a", false)), None);
        assert_eq!(s.text(), "a");
        assert_eq!(s.push(chunk(1, "b", false)), None);
        assert_eq!(s.text(), "abc");
    }

    #[test]
    fn final_chunk_completes_and_late_chunks_are_ignored() {
        let mut s = StreamAccumulator::new();
        assert_eq!(s.push(chunk(0, "a", false)), None);
        assert_eq!(s.push(chunk(1, "b", true)), Some("ab".to_string()));
        assert_eq!(s.push(chunk(2, "c", false)), None);
        assert!(s.is_done());
        assert_eq!(s.text(), "ab");
    }

    #[test]
    fn lossy_link_with_replay_reorder_and_delay_reassembles() {
        // A lossy link drops seq 1, reorders seq 2 ahead of seq 0, duplicates
        // seq 0, and delays the final chunk. The receiver must reassemble the
        // original stream once the retransmitted seq 1 and delayed final arrive.
        let frames = [
            chunk(2, "c", false),
            chunk(0, "a", false),
            chunk(0, "a", false),
            chunk(1, "b", false),
            chunk(3, "d", true),
        ];
        let mut s = StreamAccumulator::new();
        for frame in frames {
            if let Some(text) = s.push(frame) {
                assert_eq!(text, "abcd");
            }
        }
        assert!(s.is_done());
        assert_eq!(s.text(), "abcd");
    }

    #[test]
    fn reordered_final_buffered_until_gap_fills() {
        let mut s = StreamAccumulator::new();
        assert_eq!(s.push(chunk(1, "b", true)), None);
        assert!(!s.is_done());
        assert_eq!(s.push(chunk(0, "a", false)), Some("ab".to_string()));
        assert!(s.is_done());
        assert_eq!(s.text(), "ab");
    }
}
