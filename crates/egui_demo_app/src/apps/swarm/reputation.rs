//! Local provider reputation for the paid lane (mock credits), plus spot checks.
//!
//! Pure and host-testable: no I/O and no clock (callers pass `now_ms`). Each peer
//! id gets decayed counters from four sources:
//!
//! * **validator**: did the streamed paid answer pass (`stream_prefix_ok` while it
//!   streamed, `parse_and_validate` or a plain-text sanity check at the end)?
//! * **speed**: time to first token, and tokens/s against what the provider
//!   advertised in its Hello.
//! * **spot checks**: for a configurable share of Priority turns the buyer also
//!   asks a second peer the same prompt (sealed offer, Free lane) and compares
//!   the two answers with [`answers_agree`].
//! * **buyer behaviour** (provider side): receipts honoured vs. late or invalid.
//!
//! The score is `0.70 validator + 0.15 spot + 0.075 speed + 0.075 first token`,
//! each term a smoothed estimate in `0..=1` whose prior is the neutral value, so a
//! peer with no history scores [`NEW_SCORE`] and is shown as "new provider".
//! Counters halve every [`HALF_LIFE_MS`] (old behaviour fades), the book keeps at
//! most [`MAX_PEERS`] peers (least recently touched is evicted), and it persists
//! as a small JSON blob (`to_json` / `from_json`, sanitised on load).
//!
//! Signed mismatch proofs are out of scope: this is a local opinion only.

#![allow(dead_code)]

use super::proto::PeerId;
use crate::apps::ui_nodes::validate::parse_and_validate;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

pub const MAX_PEERS: usize = 256;
/// Counters lose half their weight every week.
pub const HALF_LIFE_MS: u64 = 7 * 24 * 3600 * 1000;
/// Observations (validated answers and spot checks) before the floor may refuse.
pub const MIN_OBS_FOR_FLOOR: u32 = 3;
/// A provider scoring below this after [`MIN_OBS_FOR_FLOOR`] observations gets no Priority work.
pub const FLOOR: f32 = 0.5;
/// Score of a peer with no history.
pub const NEW_SCORE: f32 = 0.575;
/// Scores closer than this are a tie for ranking (the offer goes to all of them).
pub const TIE_BAND: f32 = 0.05;
/// A buyer is refused Priority work after this many observations if its ratio is below [`BUYER_FLOOR`].
pub const MIN_BUYER_OBS: u32 = 3;
pub const BUYER_FLOOR: f32 = 0.4;
/// Default share of Priority turns that get a spot check, in basis points (7%).
pub const SPOT_RATE_BP_DEFAULT: u32 = 700;
/// Hard ceiling on the configured rate (10%).
pub const SPOT_RATE_BP_MAX: u32 = 1000;
/// Time to first token at or below this is full marks; at or above [`TTFT_BAD_MS`], half.
pub const TTFT_GOOD_MS: f64 = 2_000.0;
pub const TTFT_BAD_MS: f64 = 10_000.0;
/// Streams shorter than this say nothing about speed.
pub const MIN_SPEED_TOKENS: u32 = 8;
pub const MIN_SPEED_MS: u64 = 200;
pub const STORAGE_KEY: &str = "pocagi.swarm.reputation.v1";
const MAX_JSON_BYTES: usize = 128 * 1024;
const COUNT_CAP: f64 = 1.0e6;

/// Decayed counters for one peer (as provider and as buyer).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub pass: f64,
    pub fail: f64,
    pub spot_ok: f64,
    pub spot_bad: f64,
    pub speed_n: f64,
    pub speed_sum: f64,
    pub ttft_n: f64,
    pub ttft_ms_sum: f64,
    pub buyer_good: f64,
    pub buyer_bad: f64,
    /// Raw (undecayed) counts, for the floor rule and the panel.
    pub obs: u32,
    pub buyer_obs: u32,
    pub last_ms: u64,
}

impl Stats {
    fn decay_to(&mut self, now_ms: u64) {
        if now_ms <= self.last_ms {
            return;
        }
        let dt = (now_ms - self.last_ms) as f64;
        let f = 0.5f64.powf(dt / HALF_LIFE_MS as f64);
        for v in [
            &mut self.pass,
            &mut self.fail,
            &mut self.spot_ok,
            &mut self.spot_bad,
            &mut self.speed_n,
            &mut self.speed_sum,
            &mut self.ttft_n,
            &mut self.ttft_ms_sum,
            &mut self.buyer_good,
            &mut self.buyer_bad,
        ] {
            *v *= f;
        }
        self.last_ms = now_ms;
    }

    fn sanitize(&mut self) {
        for v in [
            &mut self.pass,
            &mut self.fail,
            &mut self.spot_ok,
            &mut self.spot_bad,
            &mut self.speed_n,
            &mut self.speed_sum,
            &mut self.ttft_n,
            &mut self.ttft_ms_sum,
            &mut self.buyer_good,
            &mut self.buyer_bad,
        ] {
            if !v.is_finite() || *v < 0.0 {
                *v = 0.0;
            }
            *v = v.min(COUNT_CAP);
        }
    }

    /// Provider score in `0..=1` (decay is applied by the book before reading).
    pub fn score(&self) -> f32 {
        let validator = (self.pass + 1.0) / (self.pass + self.fail + 2.0);
        let spot = (self.spot_ok + 1.0) / (self.spot_ok + self.spot_bad + 2.0);
        // Speed prior: one imaginary sample at the advertised rate.
        let speed = ((self.speed_sum + 1.0) / (self.speed_n + 1.0)).clamp(0.0, 1.0);
        let ttft = if self.ttft_n > 0.0 {
            let mean = self.ttft_ms_sum / self.ttft_n;
            let t = ((mean - TTFT_GOOD_MS) / (TTFT_BAD_MS - TTFT_GOOD_MS)).clamp(0.0, 1.0);
            // One imaginary good sample keeps a single slow start from dominating.
            let w = self.ttft_n / (self.ttft_n + 1.0);
            1.0 - 0.5 * t * w
        } else {
            1.0
        };
        (0.70 * validator + 0.15 * spot + 0.075 * speed + 0.075 * ttft) as f32
    }

    /// Share of receipts this buyer honoured (smoothed).
    pub fn buyer_ratio(&self) -> f32 {
        ((self.buyer_good + 1.0) / (self.buyer_good + self.buyer_bad + 2.0)) as f32
    }
}

/// One line for the panel and the test snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct RepRow {
    pub peer: PeerId,
    pub score: f32,
    /// "new provider" until the first observation.
    pub label: &'static str,
    pub obs: u32,
    pub below_floor: bool,
    pub buyer_ratio: f32,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    v: u8,
    peers: Vec<(String, Stats)>,
}

/// Bounded, decaying, per-peer reputation. LRU by last touch.
#[derive(Clone, Debug, Default)]
pub struct ReputationBook {
    peers: HashMap<PeerId, (Stats, u64)>,
    touch: u64,
    dirty: bool,
}

impl ReputationBook {
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn entry(&mut self, peer: &str, now_ms: u64) -> &mut Stats {
        self.touch += 1;
        let touch = self.touch;
        if !self.peers.contains_key(peer) {
            if self.peers.len() >= MAX_PEERS {
                if let Some(oldest) = self.peers.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                    self.peers.remove(&oldest);
                }
            }
            self.peers.insert(peer.to_owned(), (Stats { last_ms: now_ms, ..Stats::default() }, touch));
        }
        self.dirty = true;
        let (s, t) = self.peers.get_mut(peer).expect("just inserted");
        *t = touch;
        s.decay_to(now_ms);
        s
    }

    /// A paid answer was judged by the validator. `weight` 1.0 for a full
    /// verdict, less for soft evidence (a stall).
    pub fn record_validation(&mut self, peer: &str, pass: bool, weight: f64, now_ms: u64) {
        let s = self.entry(peer, now_ms);
        if pass {
            s.pass += weight;
        } else {
            s.fail += weight;
        }
        s.obs = s.obs.saturating_add(1);
    }

    /// Speed of one stream. `advertised_tps` 0 skips the rate (unknown).
    pub fn record_stream(&mut self, peer: &str, ttft_ms: u64, tokens: u32, dur_ms: u64, advertised_tps: f32, now_ms: u64) {
        let s = self.entry(peer, now_ms);
        s.ttft_n += 1.0;
        s.ttft_ms_sum += ttft_ms as f64;
        if tokens >= MIN_SPEED_TOKENS && dur_ms >= MIN_SPEED_MS && advertised_tps > 0.0 {
            let observed = f64::from(tokens) / (dur_ms as f64 / 1000.0);
            s.speed_n += 1.0;
            s.speed_sum += (observed / f64::from(advertised_tps)).clamp(0.0, 1.0);
        }
    }

    /// The second peer agreed (or not) with this provider's answer.
    pub fn record_spot(&mut self, peer: &str, agree: bool, now_ms: u64) {
        let s = self.entry(peer, now_ms);
        if agree {
            s.spot_ok += 1.0;
        } else {
            s.spot_bad += 1.0;
        }
        s.obs = s.obs.saturating_add(1);
    }

    /// Provider side: did this buyer honour its receipts?
    pub fn record_buyer(&mut self, peer: &str, honoured: bool, now_ms: u64) {
        let s = self.entry(peer, now_ms);
        if honoured {
            s.buyer_good += 1.0;
        } else {
            s.buyer_bad += 1.0;
        }
        s.buyer_obs = s.buyer_obs.saturating_add(1);
    }

    /// Decayed counters of one peer.
    pub fn view(&self, peer: &str, now_ms: u64) -> Option<Stats> {
        self.peers.get(peer).map(|(s, _)| {
            let mut c = s.clone();
            c.decay_to(now_ms);
            c
        })
    }

    /// Score now; unknown peers score [`NEW_SCORE`].
    pub fn score(&self, peer: &str, now_ms: u64) -> f32 {
        self.view(peer, now_ms).map_or(NEW_SCORE, |s| s.score())
    }

    pub fn is_new(&self, peer: &str) -> bool {
        self.peers.get(peer).is_none_or(|(s, _)| s.obs == 0)
    }

    pub fn obs(&self, peer: &str) -> u32 {
        self.peers.get(peer).map_or(0, |(s, _)| s.obs)
    }

    /// Refuse a provider below the floor once it has enough observations.
    pub fn provider_refused(&self, peer: &str, now_ms: u64) -> bool {
        self.view(peer, now_ms).is_some_and(|s| s.obs >= MIN_OBS_FOR_FLOOR && s.score() < FLOOR)
    }

    /// Refuse Priority work from a buyer that keeps not honouring receipts.
    pub fn buyer_refused(&self, peer: &str, now_ms: u64) -> bool {
        self.view(peer, now_ms).is_some_and(|s| s.buyer_obs >= MIN_BUYER_OBS && s.buyer_ratio() < BUYER_FLOOR)
    }

    /// Best score first; ties by peer id so every peer orders the same way.
    pub fn rank(&self, peers: &[PeerId], now_ms: u64) -> Vec<PeerId> {
        let mut v: Vec<(f32, &PeerId)> = peers.iter().map(|p| (self.score(p, now_ms), p)).collect();
        v.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(b.1)));
        v.into_iter().map(|(_, p)| p.clone()).collect()
    }

    /// The peers within [`TIE_BAND`] of the best score (one peer when it clearly leads).
    pub fn top_group(&self, peers: &[PeerId], now_ms: u64) -> Vec<PeerId> {
        let ranked = self.rank(peers, now_ms);
        let Some(best) = ranked.first().map(|p| self.score(p, now_ms)) else {
            return ranked;
        };
        ranked.into_iter().filter(|p| best - self.score(p, now_ms) <= TIE_BAND).collect()
    }

    pub fn rows(&self, now_ms: u64) -> Vec<RepRow> {
        let mut rows: Vec<RepRow> = self
            .peers
            .keys()
            .filter_map(|p| {
                let s = self.view(p, now_ms)?;
                Some(RepRow {
                    peer: p.clone(),
                    score: s.score(),
                    label: if s.obs == 0 { "new provider" } else { "known" },
                    obs: s.obs,
                    below_floor: s.obs >= MIN_OBS_FOR_FLOOR && s.score() < FLOOR,
                    buyer_ratio: s.buyer_ratio(),
                })
            })
            .collect();
        rows.sort_by(|a, b| a.peer.cmp(&b.peer));
        rows
    }

    // ------------------------------------------------------------ persistence

    pub fn to_json(&self) -> String {
        let mut peers: Vec<(String, Stats)> = self.peers.iter().map(|(k, (s, _))| (k.clone(), s.clone())).collect();
        peers.sort_by(|a, b| a.0.cmp(&b.0));
        serde_json::to_string(&Saved { v: 1, peers }).unwrap_or_default()
    }

    /// Load a saved book, keeping at most [`MAX_PEERS`] (most recent first) and
    /// discarding anything malformed. Never panics on hostile input.
    pub fn from_json(json: &str) -> Self {
        let mut book = Self::default();
        book.merge_json(json);
        book.dirty = false;
        book
    }

    /// Merge saved entries; for a peer present in both, the more recently seen wins.
    pub fn merge_json(&mut self, json: &str) {
        if json.len() > MAX_JSON_BYTES {
            return;
        }
        let Ok(saved) = serde_json::from_str::<Saved>(json) else {
            return;
        };
        if saved.v != 1 {
            return;
        }
        let mut incoming = saved.peers;
        incoming.sort_by_key(|(_, s)| std::cmp::Reverse(s.last_ms));
        incoming.truncate(MAX_PEERS);
        for (peer, mut s) in incoming.into_iter().rev() {
            if peer.is_empty() || peer.len() > 128 {
                continue;
            }
            s.sanitize();
            if self.peers.get(&peer).is_some_and(|(mine, _)| mine.last_ms >= s.last_ms) {
                continue;
            }
            self.touch += 1;
            let touch = self.touch;
            if !self.peers.contains_key(&peer) && self.peers.len() >= MAX_PEERS {
                if let Some(oldest) = self.peers.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                    self.peers.remove(&oldest);
                }
            }
            self.peers.insert(peer, (s, touch));
        }
        self.dirty = true;
    }
}

// ------------------------------------------------------------------ spot-check sampling

/// Deterministic sampler: roughly `rate_bp / 10_000` of `(salt, task_id)` pairs
/// are picked. The salt (the buyer's peer id plus a counter) keeps the choice
/// unpredictable to a provider that only knows the task id.
pub fn spot_sampled(salt: &str, task_id: &str, rate_bp: u32) -> bool {
    use sha2::{Digest as _, Sha256};
    if rate_bp == 0 {
        return false;
    }
    let mut h = Sha256::new();
    h.update(b"pocagi.swarm.spot.v1\0");
    h.update(salt.as_bytes());
    h.update([0]);
    h.update(task_id.as_bytes());
    let d = h.finalize();
    let x = u32::from(u16::from_be_bytes([d[0], d[1]])) % 10_000;
    x < rate_bp
}

// ------------------------------------------------------------------ answer quality

/// Plain-text sanity for requests that do not expect UI JSON: not empty, not
/// control bytes, not mostly symbols, not one or two characters repeated.
/// `final_` true: an empty answer fails; a prefix may still be empty.
pub fn plain_text_ok(text: &str, final_: bool) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return !final_;
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.iter().any(|c| c.is_control() && !c.is_whitespace()) {
        return false;
    }
    if chars.len() < 16 {
        return true; // too short to judge
    }
    let good = chars.iter().filter(|c| c.is_alphanumeric() || c.is_whitespace()).count();
    if (good as f32) / (chars.len() as f32) < 0.30 {
        return false;
    }
    let distinct: BTreeSet<char> = chars.iter().copied().collect();
    distinct.len() >= 4 || chars.len() < 32
}

/// Verdict on a finished paid answer: UI JSON is checked by the validator,
/// anything else by [`plain_text_ok`].
pub fn answer_ok(text: &str, expect_ui_json: bool) -> bool {
    if expect_ui_json {
        let v = parse_and_validate(text);
        !v.nodes.is_empty() && !v.issues.contains(&crate::apps::ui_nodes::Issue::ParseFailed)
    } else {
        plain_text_ok(text, true)
    }
}

// ------------------------------------------------------------------ comparison

#[derive(Clone, Debug, PartialEq)]
pub struct Agreement {
    pub agree: bool,
    /// `0..=1`, the mean of the structure/word term and the numeric term.
    pub score: f32,
}

/// Minimum Jaccard similarity of node-type sets (UI replies).
pub const TYPE_JACCARD_MIN: f32 = 0.5;
/// Minimum Jaccard similarity of content words (prose replies).
pub const WORD_JACCARD_MIN: f32 = 0.2;
/// Minimum Jaccard similarity of numeric facts when both replies have numbers.
pub const NUM_JACCARD_MIN: f32 = 0.5;

fn jaccard<T: Ord>(a: &BTreeSet<T>, b: &BTreeSet<T>) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let inter = a.intersection(b).count() as f32;
    let union = a.union(b).count() as f32;
    inter / union
}

/// Numbers in `text`, normalised ("1,200", "1200" and "1200.0" are one fact).
fn numbers(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let b: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let mut j = i;
            let mut s = String::new();
            let mut dot = false;
            while j < b.len() {
                let c = b[j];
                if c.is_ascii_digit() {
                    s.push(c);
                } else if c == ',' && b.get(j + 1).is_some_and(char::is_ascii_digit) && b.get(j + 3).is_some_and(|x| !x.is_ascii_digit() || b.get(j + 4).is_none_or(|y| !y.is_ascii_digit())) {
                    // thousands separator
                } else if c == '.' && !dot && b.get(j + 1).is_some_and(char::is_ascii_digit) {
                    dot = true;
                    s.push('.');
                } else {
                    break;
                }
                j += 1;
            }
            if dot {
                s = s.trim_end_matches('0').trim_end_matches('.').to_owned();
            }
            let s = s.trim_start_matches('0');
            out.insert(if s.is_empty() { "0".to_owned() } else if s.starts_with('.') { format!("0{s}") } else { s.to_owned() });
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

const STOP: &[&str] = &[
    "the", "and", "for", "are", "but", "not", "you", "all", "any", "can", "was", "has", "had", "this", "that", "with", "from", "they", "will",
    "would", "there", "their", "what", "when", "your", "have", "been", "were", "which", "than", "then", "them", "these", "those", "into",
    "also", "its", "our", "out", "who", "how", "may", "more", "some", "such", "only", "very", "just", "about",
];

fn words(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| w.chars().count() >= 3 && !STOP.contains(w))
        .map(str::to_owned)
        .collect()
}

fn collect_ui(v: &serde_json::Value, types: &mut BTreeSet<String>, strings: &mut String, nums: &mut BTreeSet<String>) {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(serde_json::Value::String(t)) = m.get("type") {
                types.insert(t.clone());
            }
            for (k, x) in m {
                if k != "type" {
                    collect_ui(x, types, strings, nums);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_ui(x, types, strings, nums)),
        serde_json::Value::String(s) => {
            strings.push_str(s);
            strings.push(' ');
            nums.extend(numbers(s));
        }
        serde_json::Value::Number(n) => {
            nums.extend(numbers(&n.to_string()));
        }
        _ => {}
    }
}

fn num_term(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f32 {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => 1.0,
        // One side states figures the other leaves out: not evidence of a lie.
        (true, false) | (false, true) => 0.5,
        _ => jaccard(a, b),
    }
}

/// Do two answers to the same prompt agree closely enough that neither peer
/// looks wrong? Tolerant of model nondeterminism on purpose:
///
/// * both valid UI JSON: the sets of node types overlap (Jaccard >= 0.5) and the
///   numeric facts (JSON numbers and figures in text) overlap (Jaccard >= 0.5
///   when both state figures);
/// * both prose: the content words overlap (Jaccard >= 0.2, stop words removed)
///   and the figures overlap as above;
/// * one UI JSON and one prose: no agreement.
///
/// Measured on the 69 fixture replies of `ui_nodes_cases.json` that yield nodes
/// (`fixtures_false_mismatch_and_false_agree_rates`): a re-sample of each reply
/// (nodes reversed, last node dropped, every 5th word removed) is judged different
/// 0% of the time (0/69); two different fixture replies are wrongly judged to agree
/// 17% of the time (387/2273 pairs; most fixtures share the `text` node type, so
/// this check is weak against a lying provider and strong against garbage). Real
/// model nondeterminism will be noisier than these synthetic re-samples, so a
/// mismatch only moves the score by a small weight.
pub fn answers_agree(a: &str, b: &str) -> Agreement {
    let va = parse_and_validate(a);
    let vb = parse_and_validate(b);
    let ui = |v: &crate::apps::ui_nodes::validate::Validated| !v.nodes.is_empty() && !v.issues.contains(&crate::apps::ui_nodes::Issue::ParseFailed);
    let (ua, ub) = (ui(&va), ui(&vb));
    if ua != ub {
        return Agreement { agree: false, score: 0.0 };
    }
    if ua {
        let (mut ta, mut tb) = (BTreeSet::new(), BTreeSet::new());
        let (mut sa, mut sb) = (String::new(), String::new());
        let (mut na, mut nb) = (BTreeSet::new(), BTreeSet::new());
        for n in &va.nodes {
            if let Ok(v) = serde_json::to_value(n) {
                collect_ui(&v, &mut ta, &mut sa, &mut na);
            }
        }
        for n in &vb.nodes {
            if let Ok(v) = serde_json::to_value(n) {
                collect_ui(&v, &mut tb, &mut sb, &mut nb);
            }
        }
        let tj = jaccard(&ta, &tb);
        let nj = num_term(&na, &nb);
        return Agreement { agree: tj >= TYPE_JACCARD_MIN && nj >= NUM_JACCARD_MIN, score: (tj + nj) / 2.0 };
    }
    let wj = jaccard(&words(a), &words(b));
    let nj = num_term(&numbers(a), &numbers(b));
    Agreement { agree: wj >= WORD_JACCARD_MIN && nj >= NUM_JACCARD_MIN, score: (wj + nj) / 2.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pid(n: usize) -> String {
        format!("peer{n:04}")
    }

    #[test]
    fn unknown_peer_is_new_and_neutral() {
        let b = ReputationBook::default();
        assert!(b.is_new("x"));
        assert!((b.score("x", 0) - NEW_SCORE).abs() < 1e-6);
        assert!(!b.provider_refused("x", 0));
        assert_eq!(b.rows(0).len(), 0);
    }

    #[test]
    fn empty_stats_score_equals_new_score() {
        assert!((Stats::default().score() - NEW_SCORE).abs() < 1e-6);
    }

    #[test]
    fn passes_raise_and_failures_lower_the_score() {
        let mut b = ReputationBook::default();
        for _ in 0..5 {
            b.record_validation("good", true, 1.0, 1000);
            b.record_validation("bad", false, 1.0, 1000);
        }
        assert!(b.score("good", 1000) > NEW_SCORE);
        assert!(b.score("bad", 1000) < NEW_SCORE);
        assert!(b.score("good", 1000) > b.score("bad", 1000) + 0.3);
        assert!(!b.is_new("good"));
        assert_eq!(b.rows(1000).iter().find(|r| r.peer == "bad").unwrap().label, "known");
    }

    #[test]
    fn floor_needs_enough_observations() {
        let mut b = ReputationBook::default();
        b.record_validation("p", false, 1.0, 0);
        b.record_validation("p", false, 1.0, 0);
        assert!(!b.provider_refused("p", 0), "two failures are below the observation minimum");
        b.record_validation("p", false, 1.0, 0);
        assert!(b.provider_refused("p", 0), "three failures put it under the floor");
        let row = b.rows(0).pop().unwrap();
        assert!(row.below_floor);
    }

    #[test]
    fn one_bad_answer_among_good_ones_is_not_refused() {
        let mut b = ReputationBook::default();
        for _ in 0..4 {
            b.record_validation("p", true, 1.0, 0);
        }
        b.record_validation("p", false, 1.0, 0);
        assert!(!b.provider_refused("p", 0));
    }

    #[test]
    fn decay_halves_counters_and_forgives_old_failures() {
        let mut b = ReputationBook::default();
        for _ in 0..6 {
            b.record_validation("p", false, 1.0, 0);
        }
        assert!(b.provider_refused("p", 0));
        let s0 = b.score("p", 0);
        let s1 = b.score("p", HALF_LIFE_MS);
        let s_far = b.score("p", 20 * HALF_LIFE_MS);
        assert!(s1 > s0, "{s1} > {s0}");
        assert!((s_far - NEW_SCORE).abs() < 0.01, "after many half-lives it is back near neutral: {s_far}");
        assert!(!b.provider_refused("p", 20 * HALF_LIFE_MS) || b.obs("p") >= MIN_OBS_FOR_FLOOR);
        // the stored counters really halve
        let v = b.view("p", HALF_LIFE_MS).unwrap();
        assert!((v.fail - 3.0).abs() < 1e-6, "{}", v.fail);
    }

    #[test]
    fn lru_is_bounded_and_evicts_the_least_recently_touched() {
        let mut b = ReputationBook::default();
        for i in 0..MAX_PEERS {
            b.record_validation(&pid(i), true, 1.0, i as u64);
        }
        assert_eq!(b.len(), MAX_PEERS);
        b.record_validation(&pid(0), true, 1.0, 1_000); // touch the oldest
        b.record_validation("newcomer", true, 1.0, 2_000);
        assert_eq!(b.len(), MAX_PEERS, "bounded");
        assert!(b.peers.contains_key(&pid(0)), "recently touched survives");
        assert!(!b.peers.contains_key(&pid(1)), "the least recently touched went");
        for i in 0..1000 {
            b.record_validation(&format!("flood{i}"), false, 1.0, 3_000 + i);
        }
        assert_eq!(b.len(), MAX_PEERS);
    }

    #[test]
    fn speed_and_first_token_move_the_score_a_little() {
        let mut fast = ReputationBook::default();
        let mut slow = ReputationBook::default();
        for _ in 0..4 {
            fast.record_validation("p", true, 1.0, 0);
            slow.record_validation("p", true, 1.0, 0);
            fast.record_stream("p", 500, 100, 10_000, 8.0, 0); // 10 tok/s vs 8 advertised
            slow.record_stream("p", 20_000, 100, 100_000, 8.0, 0); // 1 tok/s, 20 s to first token
        }
        let (f, s) = (fast.score("p", 0), slow.score("p", 0));
        assert!(f > s, "{f} > {s}");
        assert!(f - s < 0.15, "speed is a minor term: {}", f - s);
        assert!(!slow.provider_refused("p", 0), "slow but valid is not refused");
    }

    #[test]
    fn tiny_streams_do_not_count_for_speed() {
        let mut b = ReputationBook::default();
        b.record_stream("p", 100, 3, 50, 8.0, 0);
        assert_eq!(b.view("p", 0).unwrap().speed_n, 0.0);
    }

    #[test]
    fn spot_mismatches_lower_the_score() {
        let mut b = ReputationBook::default();
        for _ in 0..4 {
            b.record_validation("p", true, 1.0, 0);
        }
        let before = b.score("p", 0);
        for _ in 0..4 {
            b.record_spot("p", false, 0);
        }
        assert!(b.score("p", 0) < before);
        assert_eq!(b.obs("p"), 8);
    }

    #[test]
    fn bad_buyers_are_refused_after_enough_observations() {
        let mut b = ReputationBook::default();
        b.record_buyer("b", false, 0);
        b.record_buyer("b", false, 0);
        assert!(!b.buyer_refused("b", 0));
        b.record_buyer("b", false, 0);
        assert!(b.buyer_refused("b", 0));
        let mut ok = ReputationBook::default();
        for _ in 0..10 {
            ok.record_buyer("b", true, 0);
        }
        ok.record_buyer("b", false, 0);
        assert!(!ok.buyer_refused("b", 0));
    }

    #[test]
    fn rank_prefers_higher_scores_and_breaks_ties_by_id() {
        let mut b = ReputationBook::default();
        for _ in 0..4 {
            b.record_validation("honest", true, 1.0, 0);
            b.record_validation("garbage", false, 1.0, 0);
        }
        let peers = vec!["garbage".to_owned(), "unknown".to_owned(), "honest".to_owned(), "aaa".to_owned()];
        let r = b.rank(&peers, 0);
        assert_eq!(r, ["honest", "aaa", "unknown", "garbage"]);
        assert_eq!(b.top_group(&peers, 0), ["honest"], "a clear leader is alone in the top group");
        let fresh = ReputationBook::default();
        assert_eq!(fresh.top_group(&peers, 0).len(), 4, "all unknown: a tie, everyone is offered");
    }

    #[test]
    fn persistence_round_trips_and_survives_garbage() {
        let mut b = ReputationBook::default();
        b.record_validation("p", true, 1.0, 5);
        b.record_buyer("q", false, 5);
        let j = b.to_json();
        let c = ReputationBook::from_json(&j);
        assert_eq!(c.len(), 2);
        assert!((c.score("p", 5) - b.score("p", 5)).abs() < 1e-6);
        assert!(!c.clone().take_dirty(), "a freshly loaded book is clean");
        for junk in ["", "{", "null", "[]", r#"{"v":2,"peers":[]}"#, r#"{"v":1,"peers":[["x",{"pass":-5}]]}"#, &"x".repeat(MAX_JSON_BYTES + 1)] {
            let d = ReputationBook::from_json(junk);
            assert!(d.len() <= 1);
        }
        let nan = r#"{"v":1,"peers":[["x",{"pass":1e999,"fail":0,"spot_ok":0,"spot_bad":0,"speed_n":0,"speed_sum":0,"ttft_n":0,"ttft_ms_sum":0,"buyer_good":0,"buyer_bad":0,"obs":1,"buyer_obs":0,"last_ms":0}]]}"#;
        let d = ReputationBook::from_json(nan);
        assert!(d.score("x", 0).is_finite());
    }

    #[test]
    fn loading_a_huge_book_is_bounded_and_keeps_the_newest() {
        let peers: Vec<(String, Stats)> = (0..MAX_PEERS + 50).map(|i| (pid(i), Stats { last_ms: i as u64, ..Stats::default() })).collect();
        let j = serde_json::to_string(&Saved { v: 1, peers }).unwrap();
        let b = ReputationBook::from_json(&j);
        assert_eq!(b.len(), MAX_PEERS);
        assert!(b.peers.contains_key(&pid(MAX_PEERS + 49)));
        assert!(!b.peers.contains_key(&pid(0)));
    }

    #[test]
    fn merge_keeps_the_more_recent_entry() {
        let mut a = ReputationBook::default();
        a.record_validation("p", true, 1.0, 100);
        let mut other = ReputationBook::default();
        other.record_validation("p", false, 1.0, 50);
        other.record_validation("p", false, 1.0, 50);
        a.merge_json(&other.to_json());
        assert!(a.view("p", 100).unwrap().pass > 0.0, "newer local entry kept");
        let mut c = ReputationBook::default();
        c.record_validation("p", false, 1.0, 10);
        c.merge_json(&a.to_json());
        assert!(c.view("p", 100).unwrap().pass > 0.0, "newer saved entry wins");
    }

    #[test]
    fn spot_sampling_rate_is_close_to_configured() {
        for rate in [0u32, 300, 700, 1000] {
            let n = 20_000;
            let hits = (0..n).filter(|i| spot_sampled("buyer-salt", &format!("task-{i}"), rate)).count();
            let expect = f64::from(rate) / 10_000.0 * f64::from(n);
            let tol = (f64::from(n) * 0.006).max(expect * 0.15) + 1.0;
            assert!((hits as f64 - expect).abs() <= tol, "rate {rate}: {hits} hits, expected about {expect}");
        }
        assert!(!spot_sampled("s", "t", 0));
        assert!(spot_sampled("s", "t", 10_000));
        assert_eq!(spot_sampled("s", "t", 500), spot_sampled("s", "t", 500), "deterministic");
    }

    #[test]
    fn plain_text_sanity() {
        assert!(plain_text_ok("[stub] priority lorem ipsum dolor sit amet", true));
        assert!(plain_text_ok("", false));
        assert!(!plain_text_ok("   ", true));
        assert!(!plain_text_ok(&"#@%&*!~^".repeat(40), true));
        assert!(!plain_text_ok(&"a".repeat(80), true));
        assert!(!plain_text_ok("hello\u{0}\u{1}world", true));
        assert!(plain_text_ok("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |", true));
        assert!(plain_text_ok("fn main() { println!(\"{}\", 1 + 2); }", true));
        assert!(plain_text_ok("ok", true));
    }

    #[test]
    fn answer_ok_uses_the_validator_for_ui_json() {
        assert!(answer_ok(r#"[{"type":"text","md":"hi"}]"#, true));
        assert!(!answer_ok("just prose, no json at all", true));
        assert!(!answer_ok("", true));
        assert!(answer_ok("just prose, no json at all", false));
    }

    #[test]
    fn numbers_are_normalised() {
        assert_eq!(numbers("1,200 and 1200.0 and 03.50 and 7"), ["1200", "3.5", "7"].iter().map(|s| s.to_string()).collect());
        assert!(numbers("no figures here").is_empty());
    }

    #[test]
    fn prose_agreement_tolerates_rewording_but_not_different_facts() {
        let a = "The budget for the Goa trip is 42000 rupees, covering flights, a hotel for three nights and local transport.";
        let b = "Expect to spend about 42000 rupees on the Goa trip: flights, three nights at a hotel, plus local transport.";
        let c = "Photosynthesis converts sunlight, water and carbon dioxide into glucose and oxygen inside chloroplasts.";
        let d = "The budget for the Goa trip is 91000 rupees, covering flights, a hotel for three nights and local transport.";
        assert!(answers_agree(a, b).agree, "{:?}", answers_agree(a, b));
        assert!(!answers_agree(a, c).agree);
        assert!(!answers_agree(a, d).agree, "same words, different figure");
    }

    #[test]
    fn ui_agreement_compares_node_types_and_numbers() {
        let a = r#"[{"type":"text","md":"Plan"},{"type":"checklist","items":[{"label":"Book flights","checked":true}]},{"type":"progress","label":"Budget","value":0.4}]"#;
        let b = r#"[{"type":"text","md":"Here is the plan"},{"type":"checklist","items":[{"label":"Reserve flights","checked":true}]},{"type":"progress","label":"Budget used","value":0.4}]"#;
        let c = r#"[{"type":"text","md":"Plan"},{"type":"checklist","items":[{"label":"Book flights","checked":true}]},{"type":"progress","label":"Budget","value":0.9}]"#;
        let d = r#"[{"type":"badge","label":"x","color":"red"}]"#;
        assert!(answers_agree(a, b).agree, "{:?}", answers_agree(a, b));
        assert!(!answers_agree(a, c).agree, "different figure");
        assert!(!answers_agree(a, d).agree, "different structure");
        assert!(!answers_agree(a, "prose instead of json for the same prompt, quite long").agree);
    }

    #[test]
    fn identical_answers_always_agree() {
        for t in ["hello there friend", r#"[{"type":"text","md":"x"}]"#, "42"] {
            assert!(answers_agree(t, t).agree);
        }
    }

    // ---- fixtures: measured false-mismatch / false-agree rates -------------------

    /// Every fixture input that yields nodes, as raw model replies.
    fn clean_fixture_inputs() -> Vec<String> {
        let text = crate::apps::ui_nodes::validate::fixture_text("ui_nodes_cases.json");
        let cases: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        cases
            .iter()
            .filter(|c| c["nodes"].as_array().is_some_and(|n| !n.is_empty()))
            .filter_map(|c| c["input"].as_str().map(str::to_owned))
            .collect()
    }

    /// A different sample of "the same answer": drop every 5th word of each
    /// string, reverse the node order, and (for long replies) drop the last node.
    fn resample(raw: &str) -> String {
        fn thin(v: &mut serde_json::Value) {
            match v {
                serde_json::Value::String(s) => {
                    let w: Vec<&str> = s.split(' ').collect();
                    if w.len() >= 6 {
                        *s = w.iter().enumerate().filter(|(i, _)| i % 5 != 4).map(|(_, x)| *x).collect::<Vec<_>>().join(" ");
                    }
                }
                serde_json::Value::Array(a) => a.iter_mut().for_each(thin),
                serde_json::Value::Object(m) => m.iter_mut().filter(|(k, _)| k.as_str() != "type").for_each(|(_, x)| thin(x)),
                _ => {}
            }
        }
        let mut v: serde_json::Value = serde_json::from_str(raw.trim()).unwrap_or(serde_json::Value::Null);
        if let Some(a) = v.as_array_mut() {
            a.reverse();
            if a.len() >= 5 {
                a.pop();
            }
        }
        thin(&mut v);
        v.to_string()
    }

    #[test]
    fn fixtures_false_mismatch_and_false_agree_rates() {
        let inputs = clean_fixture_inputs();
        let json_inputs: Vec<&String> = inputs.iter().filter(|i| serde_json::from_str::<serde_json::Value>(i.trim()).is_ok_and(|v| v.is_array())).collect();
        assert!(json_inputs.len() >= 20, "fixtures missing: {}", json_inputs.len());
        let mut mismatches = 0;
        for i in &json_inputs {
            if !answers_agree(i, &resample(i)).agree {
                mismatches += 1;
            }
        }
        let fm = mismatches as f64 / json_inputs.len() as f64;
        let (mut agree, mut pairs) = (0, 0);
        for (x, a) in json_inputs.iter().enumerate() {
            for b in json_inputs.iter().skip(x + 1) {
                // Only pairs whose validated content truly differs (not duplicates of one reply).
                if parse_and_validate(a).nodes == parse_and_validate(b).nodes {
                    continue;
                }
                pairs += 1;
                if answers_agree(a, b).agree {
                    agree += 1;
                }
            }
        }
        let fa = f64::from(agree) / f64::from(pairs);
        eprintln!("spot-check comparison on {} clean fixtures: false-mismatch {:.1}% ({}/{}), false-agree between different replies {:.1}% ({}/{})", json_inputs.len(), fm * 100.0, mismatches, json_inputs.len(), fa * 100.0, agree, pairs);
        assert!(fm <= FIXTURE_FALSE_MISMATCH_MAX, "false-mismatch {fm}");
        assert!(fa <= FIXTURE_FALSE_AGREE_MAX, "false-agree {fa}");
    }

    const FIXTURE_FALSE_MISMATCH_MAX: f64 = 0.10;
    const FIXTURE_FALSE_AGREE_MAX: f64 = 0.50;
}
