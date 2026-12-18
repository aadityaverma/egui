//! Majority vote over redundant replies to one task. Pure: no clock, no I/O.
//!
//! Port of `pocagi/src/ui/vote.js` so the offline eval and the live swarm agree.
//!
//! Widget replies (a JSON array of UI nodes, each with a `type`):
//! 1. pattern = sorted multiset of node `type`s over the whole tree;
//! 2. the pattern with the most valid replies wins, ties go to the pattern whose
//!    reply was seen first (`ties` lists every pattern tied at the top);
//! 3. among the winners the medoid is chosen by
//!    `0.5 * typeJaccard + 0.5 * textJaccard` (mean similarity to the others;
//!    with at most two members, the first). Unparseable replies do not vote.
//!
//! Plain-text replies: greedy clustering by token Jaccard >= [`TEXT_CLUSTER_MIN`],
//! biggest cluster wins (ties: first seen), medoid inside it.
//!
//! A reply that parses as a widget makes the vote a widget vote; text replies
//! then do not vote (they are the "invalid" ones). With no widget reply, the
//! vote is a text vote.

use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Replies at least this similar (token Jaccard) are the same plain-text answer.
pub const TEXT_CLUSTER_MIN: f32 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Widget,
    Text,
    /// No reply was usable.
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Merged {
    /// The medoid reply, verbatim. Empty when nobody voted.
    pub reply: String,
    /// Index into the input of the winning reply.
    pub winner_index: Option<usize>,
    /// Share of valid voters in the winning group (0 when nobody voted).
    pub agreement: f32,
    /// Size of the winning group.
    pub agree: usize,
    /// Valid replies that voted.
    pub voters: usize,
    /// Replies offered (valid or not).
    pub total: usize,
    /// Groups tied for most votes (length 1 means no tie); pattern or cluster seed.
    pub ties: Vec<String>,
    pub mode: Mode,
    /// Voters whose answer came from their private files, when the vote was
    /// restricted to those (see [`merge_grounded`]); 0 otherwise.
    pub grounded_voters: usize,
}

impl Merged {
    pub fn is_tie(&self) -> bool {
        self.ties.len() > 1
    }

    /// e.g. "3/3 agree", "2/3 agree", "1/2 agree (tie)".
    pub fn label(&self) -> String {
        let tie = if self.is_tie() { " (tie)" } else { "" };
        let g = if self.grounded_voters > 0 { " from files" } else { "" };
        format!("{}/{} agree{tie}{g}", self.agree, self.voters)
    }
}

// ---- widget trees ---------------------------------------------------------

fn is_node(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|o| o.get("type").is_some_and(Value::is_string))
}

fn walk(v: &Value, visit: &mut dyn FnMut(&Value)) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| walk(x, visit)),
        Value::Object(o) => {
            if is_node(v) {
                visit(v);
            }
            for x in o.values() {
                if x.is_array() || x.is_object() {
                    walk(x, visit);
                }
            }
        }
        _ => {}
    }
}

pub fn type_counts(nodes: &Value) -> BTreeMap<String, usize> {
    let mut c = BTreeMap::new();
    walk(nodes, &mut |n| {
        if let Some(t) = n.get("type").and_then(Value::as_str) {
            *c.entry(t.to_owned()).or_insert(0) += 1;
        }
    });
    c
}

pub fn pattern_of(nodes: &Value) -> String {
    let mut out = Vec::new();
    for (t, k) in type_counts(nodes) {
        for _ in 0..k {
            out.push(t.clone());
        }
    }
    out.sort();
    out.join(",")
}

fn tokens_of_str(s: &str, into: &mut HashSet<String>) {
    let lower = s.to_lowercase();
    let mut cur = String::new();
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            into.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        into.insert(cur);
    }
}

/// Tokens of every string value except those under a `type` key.
pub fn text_tokens(nodes: &Value) -> HashSet<String> {
    fn take(v: &Value, key: Option<&str>, toks: &mut HashSet<String>) {
        match v {
            Value::String(s) => {
                if key != Some("type") {
                    tokens_of_str(s, toks);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| take(x, key, toks)),
            Value::Object(o) => o.iter().for_each(|(k, x)| take(x, Some(k), toks)),
            _ => {}
        }
    }
    let mut toks = HashSet::new();
    take(nodes, None, &mut toks);
    toks
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    let inter = a.iter().filter(|t| b.contains(*t)).count();
    let union = a.len() + b.len() - inter;
    if union == 0 {
        1.0
    } else {
        inter as f32 / union as f32
    }
}

/// `0.5 * typeJaccard(multiset) + 0.5 * textJaccard`.
pub fn similarity(a: &Value, b: &Value) -> f32 {
    let (ca, cb) = (type_counts(a), type_counts(b));
    let (mut inter, mut union) = (0usize, 0usize);
    let keys: HashSet<&String> = ca.keys().chain(cb.keys()).collect();
    for t in keys {
        let x = ca.get(t).copied().unwrap_or(0);
        let y = cb.get(t).copied().unwrap_or(0);
        inter += x.min(y);
        union += x.max(y);
    }
    let type_sim = if union == 0 {
        1.0
    } else {
        inter as f32 / union as f32
    };
    0.5 * type_sim + 0.5 * jaccard(&text_tokens(a), &text_tokens(b))
}

/// Parse a reply as a widget node list. Accepts a bare array, a `{nodes: [...]}`
/// record, or one node object; tolerates a ```json fence. `None` when it is not
/// widget JSON or holds no typed node.
pub fn parse_widget(reply: &str) -> Option<Value> {
    let mut s = reply.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        s = rest.trim().strip_suffix("```").unwrap_or(rest).trim();
    }
    if !(s.starts_with('[') || s.starts_with('{')) {
        return None;
    }
    let v: Value = serde_json::from_str(s).ok()?;
    let nodes = match &v {
        Value::Array(_) => v,
        Value::Object(o) => match o.get("nodes") {
            Some(n @ Value::Array(_)) => n.clone(),
            _ if is_node(&v) => Value::Array(vec![v]),
            _ => return None,
        },
        _ => return None,
    };
    (!type_counts(&nodes).is_empty()).then_some(nodes)
}

/// Pick the medoid index among `members` (mean similarity to the others;
/// ties: lowest index; with two or fewer members, the first).
fn medoid(members: &[usize], sim: &dyn Fn(usize, usize) -> f32) -> usize {
    let mut winner = members[0];
    if members.len() > 2 {
        let mut top = -1.0f32;
        for &i in members {
            let s = members
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| sim(i, j))
                .sum::<f32>()
                / (members.len() - 1) as f32;
            if s > top + 1e-9 {
                top = s;
                winner = i;
            }
        }
    }
    winner
}

fn finish(
    results: &[String],
    mode: Mode,
    groups: Vec<(String, Vec<usize>)>,
    sim: &dyn Fn(usize, usize) -> f32,
) -> Merged {
    let valid: usize = groups.iter().map(|(_, g)| g.len()).sum();
    let best = groups.iter().map(|(_, g)| g.len()).max().unwrap_or(0);
    // First-seen order: the first group at the top count wins a tie.
    let ties: Vec<String> = groups
        .iter()
        .filter(|(_, g)| g.len() == best)
        .map(|(p, _)| p.clone())
        .collect();
    let members = &groups[0..].iter().find(|(_, g)| g.len() == best).unwrap().1;
    let w = medoid(members, sim);
    Merged {
        reply: results[w].clone(),
        winner_index: Some(w),
        agreement: best as f32 / valid as f32,
        agree: best,
        voters: valid,
        total: results.len(),
        ties,
        mode,
        grounded_voters: 0,
    }
}

/// Vote that prefers answers generated from peers' private files.
///
/// A peer without relevant files replies [`NO_RELEVANT`](super::files::NO_RELEVANT)
/// or guesses; its reply should not outvote a peer that actually read a file.
/// So: "nothing relevant" replies never vote (unless nobody else replied), and
/// when at least one reply is grounded only grounded replies vote. `grounded[i]`
/// says whether `results[i]` is file-grounded (missing entries count as not).
pub fn merge_grounded(results: &[String], grounded: &[bool]) -> Merged {
    let is_g = |i: usize| grounded.get(i).copied().unwrap_or(false);
    let usable: Vec<usize> =
        (0..results.len()).filter(|&i| results[i] != super::files::NO_RELEVANT).collect();
    let g: Vec<usize> = usable.iter().copied().filter(|&i| is_g(i)).collect();
    let pool = if g.is_empty() { usable } else { g.clone() };
    if pool.is_empty() || pool.len() == results.len() {
        return merge(results);
    }
    let sub: Vec<String> = pool.iter().map(|&i| results[i].clone()).collect();
    let mut m = merge(&sub);
    m.winner_index = m.winner_index.map(|w| pool[w]);
    m.total = results.len();
    m.grounded_voters = g.len();
    m
}

/// Vote over `results` (one reply per voter, in arrival order).
pub fn merge(results: &[String]) -> Merged {
    let none = Merged {
        reply: String::new(),
        winner_index: None,
        agreement: 0.0,
        agree: 0,
        voters: 0,
        total: results.len(),
        ties: Vec::new(),
        mode: Mode::None,
        grounded_voters: 0,
    };
    let widgets: Vec<Option<Value>> = results.iter().map(|r| parse_widget(r)).collect();
    if widgets.iter().any(Option::is_some) {
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, w) in widgets.iter().enumerate() {
            let Some(w) = w else { continue };
            let p = pattern_of(w);
            match groups.iter_mut().find(|(gp, _)| *gp == p) {
                Some((_, g)) => g.push(i),
                None => groups.push((p, vec![i])),
            }
        }
        let sim = |i: usize, j: usize| match (&widgets[i], &widgets[j]) {
            (Some(a), Some(b)) => similarity(a, b),
            _ => 0.0,
        };
        return finish(results, Mode::Widget, groups, &sim);
    }

    // Plain text.
    let toks: Vec<Option<HashSet<String>>> = results
        .iter()
        .map(|r| {
            let t = r.trim();
            (!t.is_empty()).then(|| {
                let mut s = HashSet::new();
                tokens_of_str(t, &mut s);
                s
            })
        })
        .collect();
    let mut clusters: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let Some(t) = t else { continue };
        let home = clusters.iter_mut().find(|(_, g)| {
            toks[g[0]]
                .as_ref()
                .is_some_and(|seed| jaccard(seed, t) >= TEXT_CLUSTER_MIN)
        });
        match home {
            Some((_, g)) => g.push(i),
            None => clusters.push((results[i].trim().to_owned(), vec![i])),
        }
    }
    if clusters.is_empty() {
        return none;
    }
    let sim = |i: usize, j: usize| match (&toks[i], &toks[j]) {
        (Some(a), Some(b)) => jaccard(a, b),
        _ => 0.0,
    };
    finish(results, Mode::Text, clusters, &sim)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(nodes: &str) -> String {
        nodes.to_owned()
    }
    const A: &str = r#"[{"type":"section","children":[{"type":"text","text":"Rust is fast"},{"type":"button","label":"Go"}]}]"#;
    const A2: &str = r#"[{"type":"section","children":[{"type":"text","text":"Rust is very fast"},{"type":"button","label":"Go"}]}]"#;
    const A3: &str = r#"[{"type":"section","children":[{"type":"text","text":"totally other"},{"type":"button","label":"Run"}]}]"#;
    const B: &str = r#"[{"type":"slider","label":"Speed"}]"#;
    const C: &str = r#"[{"type":"table","rows":[]}]"#;

    #[test]
    fn three_agree() {
        let m = merge(&[w(A), w(A2), w(A)]);
        assert_eq!((m.agree, m.voters, m.total), (3, 3, 3));
        assert_eq!(m.agreement, 1.0);
        assert!(!m.is_tie());
        assert_eq!(m.label(), "3/3 agree");
        assert_eq!(m.mode, Mode::Widget);
        // A appears twice; A2 is the odd one out -> medoid is an A.
        assert_eq!(m.reply, A);
    }

    #[test]
    fn medoid_is_the_most_central_member() {
        let m = merge(&[w(A3), w(A), w(A2)]);
        assert_eq!(m.agree, 3);
        assert_ne!(m.reply, A3, "the outlier is not the medoid");
    }

    #[test]
    fn two_vs_one() {
        let m = merge(&[w(B), w(A), w(A2)]);
        assert_eq!((m.agree, m.voters), (2, 3));
        assert!((m.agreement - 2.0 / 3.0).abs() < 1e-6);
        assert_eq!(m.reply, A, "two-member group: first seen");
        assert!(!m.is_tie());
        assert_eq!(m.label(), "2/3 agree");
    }

    #[test]
    fn all_different_is_a_tie_won_by_first_seen() {
        let m = merge(&[w(B), w(A), w(C)]);
        assert_eq!(m.reply, B);
        assert_eq!(m.agree, 1);
        assert_eq!(m.ties.len(), 3);
        assert!(m.is_tie());
        assert_eq!(m.label(), "1/3 agree (tie)");
    }

    #[test]
    fn invalid_replies_do_not_vote() {
        let m = merge(&[w("[{broken"), w("[]"), w(A), w(B), w(A2), w(r#"{"x":1}"#)]);
        assert_eq!((m.agree, m.voters, m.total), (2, 3, 6));
        assert_eq!(m.reply, A);
        // Plain text next to widgets is invalid for the widget vote.
        let m = merge(&[w("just words"), w(B)]);
        assert_eq!((m.voters, m.reply.as_str()), (1, B));
    }

    #[test]
    fn nothing_valid() {
        let m = merge(&[w("  "), w("")]);
        assert_eq!((m.voters, m.mode, m.reply.as_str()), (0, Mode::None, ""));
        assert_eq!(m.winner_index, None);
        let m = merge(&[]);
        assert_eq!(m.voters, 0);
    }

    #[test]
    fn single_result() {
        let m = merge(&[w("only answer")]);
        assert_eq!((m.agree, m.voters, m.reply.as_str()), (1, 1, "only answer"));
        assert_eq!(m.agreement, 1.0);
        let m = merge(&[w(A)]);
        assert_eq!((m.agree, m.voters, m.reply.as_str()), (1, 1, A));
    }

    #[test]
    fn text_clusters_by_token_overlap() {
        let m = merge(&[
            w("Paris is the capital of France."),
            w("The capital of France is Paris!"),
            w("Bananas are yellow and tasty fruit"),
        ]);
        assert_eq!(m.mode, Mode::Text);
        assert_eq!((m.agree, m.voters), (2, 3));
        assert_eq!(m.reply, "Paris is the capital of France.");
        let m = merge(&[w("alpha beta"), w("gamma delta"), w("alpha beta")]);
        assert_eq!((m.agree, m.voters), (2, 3));
        let m = merge(&[w("one two"), w("three four")]);
        assert!(m.is_tie());
        assert_eq!(m.reply, "one two");
    }

    #[test]
    fn fenced_and_record_forms_parse() {
        let fenced = format!("```json\n{A}\n```");
        assert!(parse_widget(&fenced).is_some());
        assert!(parse_widget(r#"{"nodes":[{"type":"text","text":"x"}],"issues":[]}"#).is_some());
        assert!(parse_widget(r#"{"type":"text","text":"x"}"#).is_some());
        assert!(parse_widget("plain").is_none());
    }

    #[test]
    fn similarity_matches_reference_formula() {
        let a = parse_widget(A).unwrap();
        assert_eq!(similarity(&a, &a), 1.0);
        let b = parse_widget(B).unwrap();
        // no shared types; tokens {rust,is,fast,go} vs {speed}: both jaccards 0.
        assert_eq!(similarity(&a, &b), 0.0);
        assert_eq!(pattern_of(&a), "button,section,text");
    }

    #[test]
    fn grounded_answers_win_the_vote_over_a_larger_ungrounded_group() {
        let r: Vec<String> = ["The budget is 4.2 million.", "I do not know the budget.", "No idea what budget you mean."]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let m = merge_grounded(&r, &[true, false, false]);
        assert_eq!(m.reply, r[0]);
        assert_eq!(m.winner_index, Some(0));
        assert_eq!((m.voters, m.grounded_voters, m.total), (1, 1, 3));
        assert!(m.label().ends_with("from files"));
        // Without any grounded reply it is the ordinary vote.
        assert_eq!(merge_grounded(&r, &[false; 3]), merge(&r));
    }

    #[test]
    fn nothing_relevant_replies_do_not_vote() {
        use crate::apps::swarm::files::NO_RELEVANT;
        let r = vec![NO_RELEVANT.to_owned(), "Fees are 0.26 percent.".to_owned(), NO_RELEVANT.to_owned()];
        let m = merge_grounded(&r, &[false, true, false]);
        assert_eq!(m.reply, r[1]);
        assert_eq!(m.winner_index, Some(1));
        let ungrounded = merge_grounded(&r, &[false, false, false]);
        assert_eq!(ungrounded.winner_index, Some(1), "an honest guess beats nothing");
        let none = merge_grounded(&[NO_RELEVANT.to_owned()], &[false]);
        assert_eq!(none.reply, NO_RELEVANT);
    }
}
