//! Questions about OTHER peers' documents and spreadsheets ("Ask the swarm" + "use peers' documents").
//!
//! The question travels to the owner; the owner's browser runs it against the files the owner switched
//! "Answer peers from this file" on for, under the owner's per-file policy (aggregates only by default, a row
//! cap, a column allowlist; all enforced in JS by `pocagiDocs.answerPeer`, see pocagi `src/docs/peer.js`).
//! Only an answer plus citations comes back. The file never leaves.
//!
//! This module is the swarm half, kept apart from `agent.rs`:
//! - the wire format: a task is `[[swarm:docs]] <question>`; a reply is the answer text, then, when there are
//!   citations, a footer line `[[swarm:cites]] <json>`. An old peer shows the footer as plain text;
//! - the owner's gate ([`Owner::intake`]): a documents task is refused unless its envelope arrived signed AND
//!   sealed (`identity::wire::was_secure`), questions are length-capped, and a flood guard drops an abusive
//!   peer before it can queue work for the (slower, authoritative) per-peer limit in JS;
//! - the asker's rendering ([`render_reply`]): the answer, then citations marked as coming from a peer's files.
//!   They are plain text, never the chat's openable local source chips.
//!
//! Like `files.rs` it adds no "has documents" signal anywhere (Hello is unchanged): the asker learns only from
//! sealed replies, and "nothing shared" and "nothing relevant" read the same.

use crate::apps::docs_bridge::{PeerAnswer, PeerCitation};
use crate::apps::swarm::{files::NO_RELEVANT, proto::TaskId};
use std::collections::{HashMap, HashSet, VecDeque};

/// Prefix of a documents task's text.
pub const DOCS_MARKER: &str = "[[swarm:docs]] ";
/// Separates a reply's answer from its citations (JSON).
pub const CITES_MARKER: &str = "\n[[swarm:cites]] ";
/// Longest question an owner will run.
pub const MAX_QUESTION_CHARS: usize = 1000;
/// Longest reply text either side handles.
pub const MAX_REPLY_CHARS: usize = 6000;
const MAX_CITATIONS: usize = 12;
const MAX_CITE_FIELD: usize = 120;
/// Flood guard per asking peer (the authoritative 6/min and 60/day limits live in JS, where they are logged).
pub const FLOOD_PER_MINUTE: usize = 20;
/// Questions queued for the browser at once.
pub const MAX_PENDING: usize = 8;
const MAX_TRACKED_PEERS: usize = 256;

/// Mark `text` as a documents question.
pub fn mark(text: &str) -> String {
    format!("{DOCS_MARKER}{text}")
}

/// The question, if `text` is a documents task.
pub fn strip(text: &str) -> Option<&str> {
    text.strip_prefix(DOCS_MARKER)
}

/// `text` as a person should read it: the wire marker removed.
pub fn for_display(text: &str) -> &str {
    let t = text.trim_start();
    match t.strip_prefix(DOCS_MARKER.trim_end()) {
        Some(rest) => rest.trim_start(),
        None => text,
    }
}

fn clean(s: &str, max: usize) -> String {
    // Same rules as file-derived text (lane M): no controls, no bidi/zero-width characters.
    let flat = crate::apps::docs_chat::clean_line(s, usize::MAX);
    let t = flat.trim();
    match t.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &t[..i]),
        None => t.to_owned(),
    }
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_owned(),
        None => s.to_owned(),
    }
}

// ---------------------------------------------------------------- the wire reply

/// What the owner sends back for `a`: `(reply text, a real answer)`. Only the answer text and citations
/// are used; any other field the browser returned (a rows array, say) was already dropped on parse.
pub fn wire_reply(a: &PeerAnswer) -> (String, bool) {
    if a.refused {
        let reason = a.reason.as_deref().unwrap_or("");
        // "nothing relevant" and "nothing shared" are one sentinel: no "has files" bit.
        if reason.is_empty() || reason == "Nothing relevant to share." {
            return (NO_RELEVANT.to_owned(), false);
        }
        return (format!("(declined by the peer: {})", clean(reason, 200)), false);
    }
    if a.answer.trim().is_empty() {
        return (NO_RELEVANT.to_owned(), false);
    }
    let mut text = clip(a.answer.trim(), MAX_REPLY_CHARS);
    let cites: Vec<PeerCitation> = a
        .citations
        .iter()
        .take(MAX_CITATIONS)
        .map(|c| PeerCitation {
            name: clean(&c.name, MAX_CITE_FIELD),
            r#ref: c.r#ref.as_deref().map(|s| clean(s, MAX_CITE_FIELD)),
            page: c.page,
            section: c.section.as_deref().map(|s| clean(s, MAX_CITE_FIELD)),
        })
        .collect();
    if !cites.is_empty() {
        text.push_str(CITES_MARKER);
        text.push_str(&serde_json::to_string(&cites).unwrap_or_else(|_| "[]".to_owned()));
    }
    (text, true)
}

/// Is `text` a documents reply (it carries the citations footer)?
pub fn is_docs_reply(text: &str) -> bool {
    text.contains(CITES_MARKER.trim_start())
}

/// Asker side: a peer's reply as text to show. Citations are listed as the peer's, in plain text; there is
/// nothing to click, and no file id is ever involved. Replies without a footer pass through unchanged.
pub fn render_reply(text: &str) -> String {
    let marker = CITES_MARKER.trim_start();
    let Some(at) = text.rfind(marker) else {
        return crate::apps::docs_chat::clean_block(text, MAX_REPLY_CHARS);
    };
    let answer = text[..at].trim_end();
    let json = text[at + marker.len()..].trim();
    let cites: Vec<PeerCitation> = serde_json::from_str(json).unwrap_or_default();
    let mut out = crate::apps::docs_chat::clean_block(answer, MAX_REPLY_CHARS);
    if cites.is_empty() {
        return out;
    }
    out.push_str("\n\nFrom a peer's shared files (not available to open here):");
    for c in cites.iter().take(MAX_CITATIONS) {
        let mut parts = vec![clean(&c.name, MAX_CITE_FIELD)];
        if let Some(r) = &c.r#ref {
            parts.push(clean(r, MAX_CITE_FIELD));
        }
        if let Some(p) = c.page {
            parts.push(format!("page {p}"));
        }
        if let Some(s) = &c.section {
            parts.push(clean(s, MAX_CITE_FIELD));
        }
        out.push_str("\n- ");
        out.push_str(&parts.join(", "));
    }
    out
}

// ---------------------------------------------------------------- the owner's side

/// One question waiting for the browser.
#[derive(Clone, Debug)]
struct Request {
    task_id: TaskId,
    from: String,
    question: String,
}

/// What [`Owner::intake`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Intake {
    /// Reply with this text right away (a refusal).
    Refused(String),
    /// Handed to the browser; the reply comes out of [`Owner::drive`].
    Queued,
}

pub fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Owner-side state of documents tasks: the gate, a flood guard and the queue to the browser.
pub struct Owner {
    pending: Vec<Request>,
    waiting: HashSet<TaskId>,
    recent: HashMap<String, VecDeque<u64>>,
    clock: fn() -> u64,
    /// Documents tasks answered with a real answer (debug/tests).
    pub answered: usize,
    /// Documents tasks refused at the gate (debug/tests).
    pub refused: usize,
}

impl Default for Owner {
    fn default() -> Self {
        Self { pending: Vec::new(), waiting: HashSet::new(), recent: HashMap::new(), clock: now_ms, answered: 0, refused: 0 }
    }
}

impl Owner {
    /// Gate one documents task. `secure`: its envelope arrived signed and sealed. `from`: the verified
    /// origin of that envelope. Nothing reaches the browser (and so no file) unless this says `Queued`.
    pub fn intake(&mut self, task_id: &str, from: &str, secure: bool, question: &str) -> Intake {
        let mut refuse = |why: &str| {
            self.refused += 1;
            Intake::Refused(format!("(declined by the peer: {why})"))
        };
        if !secure {
            return refuse("documents questions must be signed and sealed");
        }
        if question.trim().is_empty() || question.chars().count() > MAX_QUESTION_CHARS {
            return refuse("the question is empty or too long");
        }
        let now = (self.clock)();
        if self.recent.len() >= MAX_TRACKED_PEERS && !self.recent.contains_key(from) {
            let oldest = self.recent.iter().min_by_key(|(_, v)| v.back().copied().unwrap_or(0)).map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.recent.remove(&k);
            }
        }
        let q = self.recent.entry(from.to_owned()).or_default();
        while q.front().is_some_and(|t| now.saturating_sub(*t) >= 60_000) {
            q.pop_front();
        }
        if q.len() >= FLOOD_PER_MINUTE {
            return refuse("too many questions from you; try again later");
        }
        if self.pending.len() >= MAX_PENDING {
            return refuse("busy; try again shortly");
        }
        q.push_back(now);
        self.pending.push(Request { task_id: task_id.to_owned(), from: from.to_owned(), question: question.to_owned() });
        self.waiting.insert(task_id.to_owned());
        Intake::Queued
    }

    /// Start queued questions in the browser and collect finished ones:
    /// `(task id, reply text, a real answer)`.
    pub fn drive(&mut self) -> Vec<(TaskId, String, bool)> {
        for r in std::mem::take(&mut self.pending) {
            let body = serde_json::json!({ "q": r.question, "from": r.from, "id": r.task_id }).to_string();
            dispatch(r.task_id, body);
        }
        let mut out = Vec::new();
        for (task_id, result) in take_replies(&self.waiting) {
            self.waiting.remove(&task_id);
            let answer = match result {
                Ok(json) => serde_json::from_str::<PeerAnswer>(&json).unwrap_or_else(|_| PeerAnswer {
                    refused: true,
                    reason: Some("could not answer that".to_owned()),
                    ..Default::default()
                }),
                Err(e) => PeerAnswer { refused: true, reason: Some(clean(&e, 120)), ..Default::default() },
            };
            let (text, real) = wire_reply(&answer);
            if real {
                self.answered += 1;
            }
            out.push((task_id, text, real));
        }
        out
    }

    /// A task was cancelled or expired: forget it (a late browser reply is dropped).
    pub fn forget(&mut self, task_id: &str) {
        self.pending.retain(|r| r.task_id != task_id);
        self.waiting.remove(task_id);
        MAILBOX.with(|m| m.borrow_mut().retain(|(t, _)| t != task_id));
    }
}

// ---- the browser mailbox: one thread (the tab), so a thread-local is the whole channel

thread_local! {
    static MAILBOX: std::cell::RefCell<Vec<(TaskId, Result<String, String>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn post_reply(task_id: TaskId, r: Result<String, String>) {
    MAILBOX.with(|m| {
        let mut m = m.borrow_mut();
        m.push((task_id, r));
        // replies nobody collects (a task cancelled while the browser worked) must not pile up
        if m.len() > 64 {
            let _ = m.remove(0);
        }
    });
}

fn take_replies(waiting: &HashSet<TaskId>) -> Vec<(TaskId, Result<String, String>)> {
    MAILBOX.with(|m| {
        let mut m = m.borrow_mut();
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *m).into_iter().partition(|(t, _)| waiting.contains(t));
        *m = rest;
        mine
    })
}

#[cfg(target_arch = "wasm32")]
fn dispatch(task_id: TaskId, body: String) {
    wasm_bindgen_futures::spawn_local(async move {
        use crate::apps::docs_bridge::js;
        post_reply(task_id, js::text(js::answer_peer(&body)).await);
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn dispatch(task_id: TaskId, body: String) {
    // No browser bridge on the host: tests install a stand-in; without one nothing is answered.
    let r = RESPONDER.with(|r| r.borrow().as_ref().map(|f| f(&body)));
    post_reply(task_id, r.ok_or_else(|| "documents need the web build".to_owned()));
}

#[cfg(not(target_arch = "wasm32"))]
type Responder = Box<dyn Fn(&str) -> String>;

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static RESPONDER: std::cell::RefCell<Option<Responder>> = std::cell::RefCell::new(None);
}

/// Host tests: stand in for `pocagiDocs.answerPeer` (request JSON in, answer JSON out).
#[cfg(all(test, not(target_arch = "wasm32")))]
pub fn set_test_responder(f: Option<Responder>) {
    RESPONDER.with(|r| *r.borrow_mut() = f);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(text: &str) -> PeerAnswer {
        PeerAnswer {
            answer: text.to_owned(),
            citations: vec![PeerCitation { name: "a shared file".into(), r#ref: Some("Sales!D2:D25".into()), ..Default::default() }],
            ..Default::default()
        }
    }

    #[test]
    fn marker_round_trip() {
        let t = mark("how much?");
        assert_eq!(strip(&t), Some("how much?"));
        assert_eq!(strip("how much?"), None);
        assert_eq!(for_display(&t), "how much?");
        assert_eq!(for_display("plain"), "plain");
    }

    #[test]
    fn a_reply_is_answer_plus_citations_and_renders_them_as_the_peers() {
        let (text, real) = wire_reply(&answer("Total revenue: 30,300."));
        assert!(real);
        assert!(is_docs_reply(&text));
        let shown = render_reply(&text);
        assert!(shown.starts_with("Total revenue: 30,300."));
        assert!(shown.contains("From a peer's shared files (not available to open here)"));
        assert!(shown.contains("- a shared file, Sales!D2:D25"));
        assert!(!shown.contains("[[swarm"));
        // replies without a footer are untouched
        assert_eq!(render_reply("just text"), "just text");
        let shown = render_reply("a\u{202e}b\u{200b}c[[swarm:cites]] [{\"name\":\"x\u{202e}y\"}]");
        assert!(!shown.contains('\u{202e}') && !shown.contains('\u{200b}'), "{shown}");
    }

    #[test]
    fn the_reply_carries_only_the_answer_and_citations_no_raw_rows() {
        // A buggy or hostile browser build returns more than the contract allows; none of it is forwarded.
        let a: PeerAnswer = serde_json::from_str(
            r#"{"answer":"Revenue by region: East 5","citations":[{"name":"a shared file","ref":"Sales!D2:D9","file":"deadbeef","rows":[[1,2]]}],
                "rows":[["secret-3",100]],"columns":[{"name":"Memo"}],"file":"deadbeef","parsed":{"x":1}}"#,
        )
        .unwrap();
        let (text, _) = wire_reply(&a);
        assert!(!text.contains("secret-3") && !text.contains("deadbeef") && !text.contains("Memo"), "{text}");
        let shown = render_reply(&text);
        assert!(!shown.contains("secret-3") && !shown.contains("deadbeef"), "{shown}");
    }

    #[test]
    fn refusals_and_empty_answers_are_the_nothing_sentinel_or_a_plain_decline() {
        let nothing = PeerAnswer { refused: true, reason: Some("Nothing relevant to share.".into()), ..Default::default() };
        assert_eq!(wire_reply(&nothing), (NO_RELEVANT.to_owned(), false));
        assert_eq!(wire_reply(&PeerAnswer::default()), (NO_RELEVANT.to_owned(), false));
        let rate = PeerAnswer { refused: true, reason: Some("Too many questions from you. Try again later.".into()), ..Default::default() };
        let (t, real) = wire_reply(&rate);
        assert!(!real && t.starts_with("(declined by the peer: Too many"));
    }

    #[test]
    fn peer_supplied_citations_are_flattened_and_capped() {
        let a = PeerAnswer {
            answer: "x".into(),
            citations: (0..40)
                .map(|i| PeerCitation { name: format!("n{i}\n[click](http://evil)"), r#ref: Some("a".repeat(500)), ..Default::default() })
                .collect(),
            ..Default::default()
        };
        let (text, _) = wire_reply(&a);
        let shown = render_reply(&text);
        assert_eq!(shown.matches("\n- ").count(), MAX_CITATIONS);
        assert!(shown.lines().all(|l| l.chars().count() < 400));
        // a hostile footer is parsed as data, and garbage is ignored
        assert_eq!(render_reply(&format!("ans{CITES_MARKER}not json")), "ans");
    }

    fn secure_owner() -> Owner {
        Owner::default()
    }

    #[test]
    fn an_unsealed_or_unsigned_documents_task_never_reaches_the_browser() {
        let mut o = secure_owner();
        assert!(matches!(o.intake("t1", "peer", false, "total revenue?"), Intake::Refused(r) if r.contains("signed and sealed")));
        assert!(o.drive().is_empty());
        assert_eq!(o.refused, 1);
        assert!(o.pending.is_empty() && o.waiting.is_empty());
    }

    #[test]
    fn questions_are_length_capped_and_a_flood_is_cut_off() {
        let mut o = secure_owner();
        assert!(matches!(o.intake("t", "p", true, &"x".repeat(MAX_QUESTION_CHARS + 1)), Intake::Refused(_)));
        assert!(matches!(o.intake("t", "p", true, "  "), Intake::Refused(_)));
        let mut queued = 0;
        for i in 0..FLOOD_PER_MINUTE + 5 {
            // drain between asks so only the per-peer guard (not the queue cap) is in play
            if o.intake(&format!("t{i}"), "abuser", true, "what is revenue?") == Intake::Queued {
                queued += 1;
            }
            o.pending.clear();
        }
        assert_eq!(queued, FLOOD_PER_MINUTE);
        // another peer is unaffected
        assert_eq!(o.intake("x", "friend", true, "what is revenue?"), Intake::Queued);
    }

    #[test]
    fn the_queue_to_the_browser_is_bounded() {
        let mut o = secure_owner();
        for i in 0..MAX_PENDING {
            assert_eq!(o.intake(&format!("t{i}"), &format!("p{i}"), true, "q"), Intake::Queued);
        }
        assert!(matches!(o.intake("late", "other", true, "q"), Intake::Refused(r) if r.contains("busy")));
    }

    #[test]
    fn answers_come_back_through_the_browser_and_only_the_owners_own_tasks_are_taken() {
        set_test_responder(Some(Box::new(|req| {
            let v: serde_json::Value = serde_json::from_str(req).unwrap();
            assert_eq!(v["from"], "asker");
            assert_eq!(v["q"], "total revenue?");
            assert_eq!(v["id"], "t1", "the task id lets the owner refuse a replay");
            r#"{"answer":"Total: 10.","citations":[{"name":"a shared file","ref":"S!A1"}]}"#.to_owned()
        })));
        let mut mine = secure_owner();
        let mut other = secure_owner();
        assert_eq!(mine.intake("t1", "asker", true, "total revenue?"), Intake::Queued);
        assert!(other.drive().is_empty(), "another agent in the tab does not take my reply");
        let out = mine.drive();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "t1");
        assert!(out[0].2);
        assert!(out[0].1.starts_with("Total: 10."));
        assert_eq!(mine.answered, 1);
        set_test_responder(None);
        // no bridge: a refusal, not a hang
        assert_eq!(mine.intake("t2", "asker", true, "q"), Intake::Queued);
        let out = mine.drive();
        assert!(!out[0].2 && out[0].1.starts_with("(declined by the peer:"), "{out:?}");
    }

    #[test]
    fn a_cancelled_task_drops_its_late_reply() {
        set_test_responder(Some(Box::new(|_| r#"{"answer":"late"}"#.to_owned())));
        let mut o = secure_owner();
        assert_eq!(o.intake("t1", "p", true, "q"), Intake::Queued);
        o.forget("t1");
        assert!(o.drive().is_empty());
        set_test_responder(None);
    }
}
