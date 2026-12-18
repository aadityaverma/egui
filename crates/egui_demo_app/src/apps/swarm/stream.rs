//! Stage 4: reliable token streaming.
//!
//! Pure and host-testable (no clock: callers pass `now_ms`). Two halves:
//!
//! * Receiver: [`StreamAccumulator`] orders chunks by `seq`, drops duplicates,
//!   buffers a bounded window of early chunks, and only ever exposes the
//!   contiguous prefix, so a gap is never shown. [`StreamLinks::on_token`]
//!   adds per-task policy: attempt scoping (tokens of a stale attempt never
//!   mix into the current one), tombstones (late tokens after the final
//!   `Result` are ignored) and a cumulative ack for the sender.
//! * Sender: [`TokenSender`] keeps a bounded buffer of unacked batches and
//!   resends them on timeout, or immediately when a duplicate ack reveals a
//!   gap at the receiver.
//!
//! The final `Result` is always authoritative; this layer only makes the
//! live partial view complete and ordered.

use std::collections::{BTreeMap, HashMap, VecDeque};

/// Early chunks the receiver buffers beyond the contiguous prefix.
pub const MAX_PENDING: u64 = 256;
/// Unacked batches a sender retains before dropping the oldest.
pub const MAX_UNACKED: usize = 256;
/// Resend an unacked batch after this long without an ack.
pub const RESEND_MS: u64 = 1_500;
/// Minimum spacing for a gap-triggered (duplicate ack) resend.
pub const FAST_RESEND_MS: u64 = 200;
/// A batch is given up on after this many transmissions (Result covers it).
pub const MAX_SENDS: u32 = 8;
/// Remote (received) streams kept at once.
pub const MAX_REMOTE_STREAMS: usize = 128;
/// A remote stream idle this long is discarded.
pub const STREAM_IDLE_MS: u64 = 300_000;
/// Finished task ids remembered so late tokens are ignored.
pub const MAX_TOMBSTONES: usize = 512;
/// `Ack.upto` meaning "stop sending: closed or stale".
pub const ACK_ALL: u64 = u64::MAX;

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

    #[cfg_attr(not(any(test, feature = "swarm-leases")), allow(dead_code))]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Next sequence number: also the cumulative ack value (everything below
    /// it has been received in order).
    pub fn seq(&self) -> u64 {
        self.next_seq
    }

    /// Append a delta from a live local stream. Returns `(cumulative_text, seq)`
    /// so the caller can echo the same sequence number back over the wire.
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
        let was_done = self.done;
        self.ingest(chunk);
        (self.done && !was_done).then(|| self.text.clone())
    }

    /// Like [`push`](Self::push) but reports whether the contiguous text grew.
    pub fn ingest(&mut self, chunk: TokenChunk) -> bool {
        if self.done || chunk.seq < self.next_seq {
            return false;
        }
        if chunk.seq > self.next_seq {
            // Bounded window: anything further ahead is dropped and will be
            // resent once the gap closes.
            if chunk.seq - self.next_seq <= MAX_PENDING {
                self.pending.entry(chunk.seq).or_insert(chunk);
            }
            return false;
        }
        self.apply(&chunk);
        while !self.done {
            match self.pending.remove(&self.next_seq) {
                Some(next) => self.apply(&next),
                None => break,
            }
        }
        if self.done {
            self.pending.clear();
        }
        true
    }

    fn apply(&mut self, chunk: &TokenChunk) {
        self.text.push_str(&chunk.text);
        self.next_seq += 1;
        if chunk.is_final {
            self.done = true;
        }
    }
}

/// One batch to (re)transmit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resend {
    pub seq: u64,
    pub text: String,
    pub is_final: bool,
}

struct Batch {
    text: String,
    is_final: bool,
    sent_ms: u64,
    sends: u32,
}

/// Holder-side retransmission buffer for one `(task, attempt)` stream.
pub struct TokenSender {
    target: String,
    unacked: BTreeMap<u64, Batch>,
    acked_upto: u64,
}

impl TokenSender {
    pub fn new(target: String) -> Self {
        Self {
            target,
            unacked: BTreeMap::new(),
            acked_upto: 0,
        }
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn unacked_len(&self) -> usize {
        self.unacked.len()
    }

    /// Remember a batch that was just transmitted.
    pub fn record(&mut self, seq: u64, text: String, is_final: bool, now_ms: u64) {
        if seq < self.acked_upto {
            return;
        }
        self.unacked.insert(
            seq,
            Batch {
                text,
                is_final,
                sent_ms: now_ms,
                sends: 1,
            },
        );
        while self.unacked.len() > MAX_UNACKED {
            self.unacked.pop_first();
        }
    }

    /// Process a cumulative ack. A duplicate ack while batches are
    /// outstanding means the receiver sees a gap: resend the oldest unacked
    /// batch now (rate limited).
    pub fn on_ack(&mut self, upto: u64, now_ms: u64) -> Vec<Resend> {
        if upto == ACK_ALL {
            self.unacked.clear();
            self.acked_upto = ACK_ALL;
            return Vec::new();
        }
        let progressed = upto > self.acked_upto;
        if progressed {
            self.acked_upto = upto;
            self.unacked = self.unacked.split_off(&upto);
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some((&seq, b)) = self.unacked.iter_mut().next()
            && seq == upto
            && b.sends < MAX_SENDS
            && now_ms.saturating_sub(b.sent_ms) >= FAST_RESEND_MS
        {
            b.sent_ms = now_ms;
            b.sends += 1;
            out.push(Resend {
                seq,
                text: b.text.clone(),
                is_final: b.is_final,
            });
        }
        out
    }

    /// Batches whose ack timed out. Exhausted batches are dropped.
    pub fn due(&mut self, now_ms: u64) -> Vec<Resend> {
        let mut out = Vec::new();
        self.unacked.retain(|&seq, b| {
            if now_ms.saturating_sub(b.sent_ms) < RESEND_MS {
                return true;
            }
            if b.sends >= MAX_SENDS {
                return false;
            }
            b.sent_ms = now_ms;
            b.sends += 1;
            out.push(Resend {
                seq,
                text: b.text.clone(),
                is_final: b.is_final,
            });
            true
        });
        out
    }
}

pub type StreamKey = (String, u32);
pub type StreamMap = HashMap<StreamKey, StreamAccumulator>;

/// What the receiver decided about one incoming token.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TokenVerdict {
    /// New cumulative text to display, if the contiguous prefix grew.
    pub partial: Option<String>,
    /// Cumulative ack to send back (`None` = send nothing).
    pub ack: Option<u64>,
}

/// Per-agent streaming policy state that sits next to the [`StreamMap`].
#[derive(Default)]
pub struct StreamLinks {
    senders: HashMap<StreamKey, TokenSender>,
    /// Last-touched time of each stream received from a remote holder.
    remote: HashMap<StreamKey, u64>,
    /// Highest attempt seen per task (remote streams).
    latest: HashMap<String, u32>,
    closed: VecDeque<String>,
}

impl StreamLinks {
    pub fn is_closed(&self, task_id: &str) -> bool {
        self.closed.iter().any(|t| t == task_id)
    }

    /// Receiver side. `expected_attempt` is the attempt the root currently
    /// holds a lease for, when it knows one.
    pub fn on_token(
        &mut self,
        streams: &mut StreamMap,
        chunk: TokenChunk,
        expected_attempt: Option<u32>,
        now_ms: u64,
    ) -> TokenVerdict {
        let stop = TokenVerdict {
            partial: None,
            ack: Some(ACK_ALL),
        };
        if self.is_closed(&chunk.task_id) {
            return stop;
        }
        let latest = self.latest.get(&chunk.task_id).copied().unwrap_or(0);
        if expected_attempt.is_some_and(|e| e != chunk.attempt) || chunk.attempt < latest {
            return stop;
        }
        if chunk.attempt > latest {
            // Failover: the older attempt's partial text must never mix in.
            let task = chunk.task_id.clone();
            let attempt = chunk.attempt;
            streams.retain(|(t, a), _| *t != task || *a >= attempt);
            self.remote.retain(|(t, a), _| *t != task || *a >= attempt);
            self.latest.insert(task, attempt);
        }
        let key = (chunk.task_id.clone(), chunk.attempt);
        if !self.remote.contains_key(&key) && self.remote.len() >= MAX_REMOTE_STREAMS {
            return TokenVerdict::default();
        }
        self.remote.insert(key.clone(), now_ms);
        let acc = streams.entry(key).or_default();
        let before = acc.text().len();
        let advanced = acc.ingest(chunk);
        TokenVerdict {
            partial: (advanced && acc.text().len() != before).then(|| acc.text().to_owned()),
            ack: Some(acc.seq()),
        }
    }

    /// The final `Result` arrived (or the task is otherwise over): drop every
    /// attempt's partial state and ignore any later token for the task.
    pub fn close_task(&mut self, streams: &mut StreamMap, task_id: &str) {
        streams.retain(|(t, _), _| t != task_id);
        self.senders.retain(|(t, _), _| t != task_id);
        self.remote.retain(|(t, _), _| t != task_id);
        self.latest.remove(task_id);
        if !self.is_closed(task_id) {
            self.closed.push_back(task_id.to_owned());
            while self.closed.len() > MAX_TOMBSTONES {
                self.closed.pop_front();
            }
        }
    }

    /// Discard remote streams that went silent (e.g. holder died, no Result).
    pub fn gc(&mut self, streams: &mut StreamMap, now_ms: u64) {
        let stale: Vec<StreamKey> = self
            .remote
            .iter()
            .filter(|&(_, &t)| now_ms.saturating_sub(t) > STREAM_IDLE_MS)
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            self.remote.remove(&k);
            streams.remove(&k);
        }
        let live: std::collections::HashSet<&String> = self.remote.keys().map(|(t, _)| t).collect();
        self.latest.retain(|t, _| live.contains(t));
    }

    #[cfg(test)]
    pub fn remote_len(&self) -> usize {
        self.remote.len()
    }

    // ---- holder side ----

    pub fn record_sent(
        &mut self,
        key: &StreamKey,
        target: &str,
        seq: u64,
        text: String,
        is_final: bool,
        now_ms: u64,
    ) {
        self.senders
            .entry(key.clone())
            .or_insert_with(|| TokenSender::new(target.to_owned()))
            .record(seq, text, is_final, now_ms);
    }

    pub fn on_ack(&mut self, key: &StreamKey, upto: u64, now_ms: u64) -> Option<(String, Vec<Resend>)> {
        let s = self.senders.get_mut(key)?;
        let out = s.on_ack(upto, now_ms);
        let target = s.target().to_owned();
        if upto == ACK_ALL {
            self.senders.remove(key);
        }
        Some((target, out))
    }

    /// Timed-out batches across all streams.
    pub fn due(&mut self, now_ms: u64) -> Vec<(StreamKey, String, Vec<Resend>)> {
        let mut out = Vec::new();
        #[expect(clippy::iter_over_hash_type, reason = "order of independent resends is irrelevant")]
        for (k, s) in &mut self.senders {
            let r = s.due(now_ms);
            if !r.is_empty() {
                out.push((k.clone(), s.target().to_owned(), r));
            }
        }
        self.senders.retain(|_, s| s.unacked_len() > 0);
        out
    }

    pub fn drop_sender(&mut self, key: &StreamKey) {
        self.senders.remove(key);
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
        assert_eq!(s.push(chunk(1, "b", true)), Some("ab".to_owned()));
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
        assert_eq!(s.push(chunk(0, "a", false)), Some("ab".to_owned()));
        assert!(s.is_done());
        assert_eq!(s.text(), "ab");
    }
}

#[cfg(test)]
mod agent_tests {
    //! The real worker/root agents over a hostile link.
    use super::super::agent::{
        Action, Agent, Completed, Inference, InferenceEvent, Job,
    };
    use super::super::proto::{DEFAULT_MAX_HOPS, Envelope, Kind, Payload};
    use super::*;

    #[derive(Default)]
    struct Model {
        queue: VecDeque<(String, InferenceEvent)>,
    }

    impl Inference for Model {
        fn start(&mut self, _: &str, _: Job, _: &str) {}
        fn poll(&mut self) -> Vec<(String, Completed)> {
            Vec::new()
        }
        fn poll_events(&mut self) -> Vec<(String, InferenceEvent)> {
            self.queue.drain(..).collect()
        }
        fn load(&self) -> f32 {
            0.0
        }
        fn is_ready(&self) -> bool {
            true
        }
        fn tok_per_s(&self) -> f32 {
            100.0
        }
    }

    fn task() -> Envelope {
        Envelope {
            msg_id: "m-task".into(),
            task_id: "t1".into(),
            root_id: "r1".into(),
            kind: Kind::Task,
            origin: "root".into(),
            target: Some("w".into()),
            hops: DEFAULT_MAX_HOPS,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: 1_000_000,
            path: vec!["root".into()],
            payload: Payload::Opine {
                topic: "q".into(),
            },
        }
    }

    fn token(id: &str, attempt: u32, seq: u64, text: &str, fin: bool) -> Envelope {
        Envelope {
            msg_id: id.into(),
            task_id: "t1".into(),
            root_id: "r1".into(),
            kind: Kind::Token,
            origin: "w".into(),
            target: Some("root".into()),
            hops: 0,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: 1_000_000,
            path: vec!["root".into()],
            payload: Payload::Token {
                attempt,
                seq,
                text: text.into(),
                is_final: fin,
            },
        }
    }

    fn partials(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Partial { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn published(actions: Vec<Action>, kind: Kind) -> Vec<Envelope> {
        actions
            .into_iter()
            .filter_map(|a| match a {
                Action::Publish(e) if e.kind == kind => Some(e),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dropped_token_is_resent_via_ack_gap_and_root_shows_it_in_order() {
        let mut worker = Agent::new("w".into(), "worker".into(), "qwen".into());
        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut wm = Model::default();
        let mut rm = Model::default();
        worker.on_envelope(task(), &mut wm, 0, 0.0);
        for d in ["a", "b", "c"] {
            wm.queue
                .push_back(("t1".into(), InferenceEvent::Token { delta: d.into() }));
        }
        let toks = published(worker.tick(&mut wm, 1), Kind::Token);
        assert_eq!(toks.len(), 3);

        // Drop seq 1; the root acks 1, then 1 again (gap).
        let mut shown = Vec::new();
        let mut acks = Vec::new();
        for t in [&toks[0], &toks[2]] {
            let acts = root.on_envelope(t.clone(), &mut rm, 100, 0.0);
            shown.extend(partials(&acts));
            acks.extend(published(acts, Kind::Ack));
        }
        assert_eq!(shown, vec!["a"], "gap must not be displayed");
        assert_eq!(acks.len(), 2);

        // The duplicate ack makes the worker resend seq 1 immediately.
        let mut resent = Vec::new();
        for ack in acks {
            resent.extend(published(worker.on_envelope(ack, &mut wm, 400, 0.0), Kind::Token));
        }
        assert_eq!(resent.len(), 1);
        assert!(matches!(resent[0].payload, Payload::Token { seq: 1, .. }));
        let acts = root.on_envelope(resent.remove(0), &mut rm, 401, 0.0);
        assert_eq!(partials(&acts), vec!["abc"]);
    }

    #[test]
    fn unacked_token_is_resent_after_timeout_and_dedups() {
        let mut worker = Agent::new("w".into(), "worker".into(), "qwen".into());
        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut wm = Model::default();
        let mut rm = Model::default();
        worker.on_envelope(task(), &mut wm, 0, 0.0);
        wm.queue
            .push_back(("t1".into(), InferenceEvent::Token { delta: "x".into() }));
        let toks = published(worker.tick(&mut wm, 1), Kind::Token);
        assert_eq!(toks.len(), 1); // lost entirely
        assert!(published(worker.tick(&mut wm, 100), Kind::Token).is_empty());
        let again = published(worker.tick(&mut wm, 1 + RESEND_MS), Kind::Token);
        assert_eq!(again.len(), 1);
        let first = root.on_envelope(again[0].clone(), &mut rm, 2_000, 0.0);
        assert_eq!(partials(&first), vec!["x"]);
        // A second copy (new msg id) is a duplicate: no re-render.
        let mut dup = again[0].clone();
        dup.msg_id = "dup".into();
        assert!(partials(&root.on_envelope(dup, &mut rm, 2_001, 0.0)).is_empty());
        // Ack stops further resends.
        for a in published(first, Kind::Ack) {
            worker.on_envelope(a, &mut wm, 2_002, 0.0);
        }
        assert!(published(worker.tick(&mut wm, 10_000), Kind::Token).is_empty());
    }

    #[test]
    fn failover_attempt_never_mixes_with_the_dead_holders_text() {
        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut rm = Model::default();
        let mut shown = Vec::new();
        let mut go = |root: &mut Agent, e: Envelope, t: u64| {
            let acts = root.on_envelope(e, &mut rm, t, 0.0);
            let p = partials(&acts);
            let acks = published(acts, Kind::Ack);
            (p, acks)
        };
        shown.extend(go(&mut root, token("a0", 1, 0, "old-", false), 1).0);
        // Holder dies; the replacement (attempt 2) streams its own text.
        shown.extend(go(&mut root, token("b0", 2, 0, "new", false), 2).0);
        shown.extend(go(&mut root, token("b1", 2, 1, "!", false), 3).0);
        // A zombie attempt-1 token arrives late: ignored, sender told to stop.
        let (p, acks) = go(&mut root, token("a1", 1, 1, "zombie", false), 4);
        assert!(p.is_empty());
        assert!(matches!(
            acks[0].payload,
            Payload::Ack { upto: Some(ACK_ALL), .. }
        ));
        assert_eq!(shown, vec!["old-", "new", "new!"]);
        assert_eq!(root.stream_count(), 1, "attempt 1 state is discarded");
    }

    #[test]
    fn result_wins_and_late_tokens_are_ignored() {
        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut rm = Model::default();
        // seq 0 and 2 arrive; seq 1 is missing.
        let a = root.on_envelope(token("t0", 1, 0, "a", false), &mut rm, 1, 0.0);
        assert_eq!(partials(&a), vec!["a"]);
        let b = root.on_envelope(token("t2", 1, 2, "c", true), &mut rm, 2, 0.0);
        assert!(partials(&b).is_empty(), "no gap shown");
        let result = Envelope {
            msg_id: "res".into(),
            kind: Kind::Result,
            origin: "w".into(),
            payload: Payload::Result { grounded: false,
                text: "abc".into(),
                by: "w".into(),
                partial: false,
                attempt: 1,
            },
            ..token("x", 1, 0, "", false)
        };
        root.on_envelope(result, &mut rm, 3, 0.0);
        assert_eq!(root.stream_count(), 0, "partial state replaced by Result");
        let late = root.on_envelope(token("t1", 1, 1, "b", false), &mut rm, 4, 0.0);
        assert!(partials(&late).is_empty());
        assert_eq!(root.stream_count(), 0, "late token must not resurrect state");
    }

    #[test]
    fn memory_is_bounded_on_both_sides() {
        let mut tx = TokenSender::new("root".into());
        for i in 0..(MAX_UNACKED as u64 * 4) {
            tx.record(i, "x".into(), false, 0);
        }
        assert_eq!(tx.unacked_len(), MAX_UNACKED);

        let mut acc = StreamAccumulator::new();
        for seq in 1..5_000u64 {
            acc.ingest(TokenChunk {
                task_id: "t".into(),
                attempt: 1,
                seq,
                text: "x".into(),
                is_final: false,
            });
        }
        assert!(acc.pending.len() as u64 <= MAX_PENDING);

        let mut links = StreamLinks::default();
        let mut map = StreamMap::new();
        for i in 0..(MAX_REMOTE_STREAMS * 2) {
            links.on_token(
                &mut map,
                TokenChunk {
                    task_id: format!("t{i}"),
                    attempt: 1,
                    seq: 0,
                    text: "x".into(),
                    is_final: false,
                },
                None,
                0,
            );
        }
        assert!(links.remote_len() <= MAX_REMOTE_STREAMS);
        links.gc(&mut map, STREAM_IDLE_MS + 1);
        assert_eq!(links.remote_len(), 0);
        assert!(map.is_empty());
    }
}
