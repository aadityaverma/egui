//! "Ask the swarm" for the main chat: a thin client over the public swarm APIs.
//!
//! The chat is a consumer of the tab's ONE swarm session (`swarm_demo::swarm_session`:
//! one agent, identity, transport connection and ticker, shared with the demo
//! window), created lazily on first use by whichever needs it first. If the demo
//! window has not joined, the session is requester-only: its model is never
//! ready, so it asks but never answers peers' tasks. (The chat's own local model
//! is a different engine and is not shared into the session.)
//!
//! Split in two so the interesting part is host-testable:
//! - [`ChatSwarmState`] -- a pure reducer from agent [`Action`]s and inbound
//!   envelopes to a [`View`] (text so far, status line, finished / fall back).
//! - [`ChatSwarm`] -- the plumbing: a consumer queue on the shared session.

use super::swarm::{
    agent::Action,
    proto::{Envelope, Payload, TaskId, short},
    transport::default_hub_url,
};
#[cfg(test)]
use super::swarm::proto::Kind;
use std::{cell::RefCell, rc::Rc};

/// No assignment, partial or result for this long: give up and answer locally.
pub const FIRST_PROGRESS_TIMEOUT_MS: u64 = 15_000;
/// Once something has happened, how long silence is tolerated before giving up.
pub const STALL_TIMEOUT_MS: u64 = 60_000;

// ---------------------------------------------------------------- the reducer

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Waiting,
    Streaming,
    Done,
    Failed,
}

/// What the chat should show for the current swarm turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// The answer so far (partials), or the final answer.
    pub text: String,
    /// One-line status: peers, attempt, "from peer abcd", or the error.
    pub status: String,
    /// The final answer has arrived.
    pub finished: bool,
    /// The swarm cannot answer: run the turn on the local model instead.
    pub fallback: bool,
    /// Why, when `fallback` is set.
    pub error: Option<String>,
    /// Short id of the peer that produced the text, once known.
    pub by: Option<String>,
    /// The vote outcome ("2/3 agree"), once the root closed through a merge.
    pub agreement: Option<String>,
    /// Valid voters behind `agreement`.
    pub voters: usize,
}

/// How an agent `Show` text is to be read. The agent still wraps routing notes
/// and fan-out aggregates in parentheses; the vote result is the typed
/// `Action::Merged`, not text.
#[derive(Debug, PartialEq)]
enum ShowKind {
    /// "(delegated ...)" / "(fan-out ...)": routing chatter, not an answer.
    Note,
    /// An answer, with any `(aggregated: ...)` / `(partial: ...)` wrapper removed.
    Answer(String),
}

/// Shown to the user (via the local-model fallback) when every peer replied
/// that its shared files had nothing relevant.
pub const NOTHING_RELEVANT_WHY: &str =
    "no peer found anything relevant in its shared files";

/// The sentinel a peer sends when it has no relevant private file. It is a
/// wire value for the vote, not an answer a person should read.
fn is_no_relevant(text: &str) -> bool {
    text.trim() == super::swarm::files::NO_RELEVANT
}

fn classify_show(text: &str) -> ShowKind {
    let t = text.trim();
    if t.starts_with("(delegated") || t.starts_with("(fan-out") {
        return ShowKind::Note;
    }
    for wrapper in ["(aggregated: ", "(partial: "] {
        if let Some(inner) = t.strip_prefix(wrapper).and_then(|r| r.strip_suffix(')')) {
            return ShowKind::Answer(inner.to_owned());
        }
    }
    ShowKind::Answer(text.to_owned())
}

/// Pure state of one swarm turn.
#[derive(Debug, Default)]
pub struct ChatSwarmState {
    phase: Phase,
    root_id: Option<TaskId>,
    text: String,
    by: Option<String>,
    attempt: u32,
    assignee: Option<String>,
    peers: Option<usize>,
    last_progress_ms: u64,
    error: Option<String>,
    fallback: bool,
    agreement: Option<String>,
    voters: usize,
}

impl ChatSwarmState {
    /// A turn is outstanding: the swarm is being waited on.
    pub fn is_pending(&self) -> bool {
        matches!(self.phase, Phase::Waiting | Phase::Streaming)
    }

    pub fn root_id(&self) -> Option<&str> {
        self.root_id.as_deref()
    }

    /// Begin a turn for the root task `root_id`.
    pub fn start(&mut self, root_id: TaskId, now_ms: u64) {
        *self = Self {
            phase: Phase::Waiting,
            root_id: Some(root_id),
            last_progress_ms: now_ms,
            ..Self::default()
        };
    }

    fn ours(&self, root_id: &str) -> bool {
        self.is_pending() && self.root_id.as_deref() == Some(root_id)
    }

    fn fail(&mut self, why: String) {
        self.phase = Phase::Failed;
        self.fallback = true;
        self.error = Some(why);
    }

    /// This state's root, in any phase but failed: a vote can land in the same
    /// batch as the answer that already finished the turn.
    fn mine(&self, root_id: &str) -> bool {
        self.root_id.as_deref() == Some(root_id) && self.phase != Phase::Failed
    }

    /// Fold one agent action in. Actions for other roots are ignored.
    pub fn apply(&mut self, action: &Action, now_ms: u64) -> View {
        match action {
            Action::Partial {
                root_id, by, text, ..
            } if self.ours(root_id) => {
                // `text` is cumulative: replace, never append. A "nothing
                // relevant" sentinel is not shown, even briefly.
                if !is_no_relevant(text) {
                    self.text.clone_from(text);
                    self.by = Some(short(by));
                    self.phase = Phase::Streaming;
                }
                self.last_progress_ms = now_ms;
            }
            Action::Show {
                root_id,
                task_id,
                by,
                text,
            } if self.ours(root_id) => match classify_show(text) {
                ShowKind::Note => self.last_progress_ms = now_ms,
                ShowKind::Answer(answer) if self.root_id.as_deref() == Some(task_id) => {
                    self.finish(answer, Some(short(by)), now_ms);
                }
                // A sub-task's result: shown as progress, the root's own
                // result (or the close) finishes the turn.
                ShowKind::Answer(answer) if is_no_relevant(&answer) => {
                    self.last_progress_ms = now_ms;
                }
                ShowKind::Answer(answer) => {
                    self.text = answer;
                    self.by = Some(short(by));
                    self.phase = Phase::Streaming;
                    self.last_progress_ms = now_ms;
                }
            },
            Action::Merged {
                root_id,
                reply,
                agreement,
                voters,
            } if self.mine(root_id) => {
                // The voted reply is authoritative: it replaces the first answer.
                self.agreement = Some(agreement.clone());
                self.voters = *voters;
                self.finish(reply.clone(), None, now_ms);
            }
            Action::Closed { root_id, reason } if self.ours(root_id) => {
                if !self.text.is_empty() && !matches!(reason, super::swarm::proto::CloseReason::Cancelled)
                {
                    // Results arrived but no explicit root answer did.
                    let (text, by) = (self.text.clone(), self.by.clone());
                    self.finish(text, by, now_ms);
                } else {
                    self.fail(format!("the swarm closed the task ({reason:?})"));
                }
            }
            Action::Publish(_)
            | Action::Partial { .. }
            | Action::Show { .. }
            | Action::Merged { .. }
            | Action::Closed { .. } => {}
        }
        self.view()
    }

    fn finish(&mut self, text: String, by: Option<String>, now_ms: u64) {
        if is_no_relevant(&text) {
            // Every peer said it has nothing relevant: that is not an answer.
            // Fall back to the local model (or, with none ready, a plain
            // human explanation) instead of showing the sentinel.
            self.text.clear();
            self.fail(NOTHING_RELEVANT_WHY.to_owned());
            return;
        }
        // A peer's documents answer: its citations are the peer's, shown as plain text.
        self.text = if super::swarm::docs_remote::is_docs_reply(&text) {
            super::swarm::docs_remote::render_reply(&text)
        } else {
            text
        };
        if by.is_some() {
            self.by = by;
        }
        self.phase = Phase::Done;
        self.last_progress_ms = now_ms;
    }

    /// Note an inbound envelope: assignments tell us who works on it and which attempt.
    pub fn observe(&mut self, env: &Envelope, now_ms: u64) {
        if !self.ours(&env.root_id) {
            return;
        }
        if let Payload::Assign { attempt, .. } = &env.payload {
            self.attempt = *attempt;
            let who = env.target.clone().unwrap_or_else(|| env.origin.clone());
            self.assignee = Some(short(&who));
            self.last_progress_ms = now_ms;
        }
    }

    /// Time passes. `peers` is the transport's member count when it is up;
    /// `down` the reason when it is not.
    pub fn tick(&mut self, now_ms: u64, peers: Option<usize>, down: Option<&str>) -> View {
        self.peers = peers;
        if self.is_pending() {
            let quiet = now_ms.saturating_sub(self.last_progress_ms);
            let started = self.phase == Phase::Streaming || self.assignee.is_some();
            if let Some(reason) = down {
                self.fail(format!("swarm unreachable ({reason}) — answered locally"));
            } else if !started && quiet >= FIRST_PROGRESS_TIMEOUT_MS {
                self.fail(if peers.is_some_and(|p| p <= 1) {
                    "no peers online — answered locally".to_owned()
                } else {
                    "no peer took the task — answered locally".to_owned()
                });
            } else if started && quiet >= STALL_TIMEOUT_MS {
                self.fail("the peer stopped responding — answered locally".to_owned());
            }
        }
        self.view()
    }

    pub fn view(&self) -> View {
        let mut parts = Vec::new();
        if let Some(p) = self.peers {
            parts.push(format!("{p} peer{}", if p == 1 { "" } else { "s" }));
        }
        if self.attempt > 0 {
            parts.push(format!("attempt {}", self.attempt));
        }
        if let Some(by) = &self.by {
            parts.push(format!("from peer {by}"));
        } else if let Some(who) = &self.assignee {
            parts.push(format!("assigned to {who}"));
        }
        if let Some(a) = &self.agreement {
            parts.push(format!("🗳 {a}"));
        }
        let status = match (&self.error, self.phase) {
            (Some(e), _) => e.clone(),
            (None, Phase::Waiting) if parts.is_empty() => "asking the swarm…".to_owned(),
            (None, Phase::Waiting) => format!("asking the swarm · {}", parts.join(" · ")),
            _ => format!("swarm · {}", parts.join(" · ")),
        };
        View {
            text: self.text.clone(),
            status,
            finished: self.phase == Phase::Done,
            fallback: self.fallback,
            error: self.error.clone(),
            by: self.by.clone(),
            agreement: self.agreement.clone(),
            voters: self.voters,
        }
    }
}

// -------------------------------------------------------------------- session

use super::swarm_demo::{Core, SessionEvent, session_peer_id, swarm_session};

/// The chat's handle on the swarm. Cheap until first used.
///
/// There is no chat-private session: this is a *consumer* of the tab's one
/// shared session ([`swarm_session`]) -- the same agent, identity, transport and
/// ticker the demo window uses. Root tasks go through that agent; its actions
/// come back through this consumer's event queue, routed by root id.
pub struct ChatSwarm {
    /// This tab's peer id (the session agent's, and the identity behind a vote).
    me: String,
    state: ChatSwarmState,
    /// Shared-widget messages received, with the sender (the envelope origin).
    widget_in: Vec<(String, super::shared_widgets::Wire)>,
    widget_seq: u64,
    announced: bool,
    session: Option<Rc<RefCell<Core>>>,
    /// Our event queue in the session, once attached.
    consumer: Option<u64>,
    cancelled: bool,
}

impl Default for ChatSwarm {
    fn default() -> Self {
        Self {
            me: session_peer_id(),
            state: ChatSwarmState::default(),
            widget_in: Vec::new(),
            widget_seq: 0,
            announced: false,
            session: None,
            consumer: None,
            cancelled: false,
        }
    }
}

impl Drop for ChatSwarm {
    fn drop(&mut self) {
        if let (Some(core), Some(id)) = (&self.session, self.consumer)
            && let Ok(mut core) = core.try_borrow_mut()
        {
            core.detach(id);
        }
    }
}

impl ChatSwarm {
    pub fn me(&self) -> &str {
        &self.me
    }

    /// Whether a session was ever opened (stays `false` while the toggle is off).
    pub fn is_connected(&self) -> bool {
        self.session.is_some()
    }

    /// Attach to the tab's session, starting it (requester-only, on the
    /// same-origin hub) if neither the demo window nor an earlier turn has.
    fn connect(&mut self) -> Result<(Rc<RefCell<Core>>, u64), String> {
        if let (Some(s), Some(id)) = (&self.session, self.consumer)
            && s.borrow().is_started()
        {
            return Ok((Rc::clone(s), id));
        }
        let core = swarm_session();
        if !core.borrow().is_started() {
            let url = default_hub_url().ok_or("no swarm hub on this platform")?;
            core.borrow_mut().start_requester_only(url);
        }
        let id = match self.consumer {
            Some(id) => id,
            None => core.borrow_mut().attach(),
        };
        self.consumer = Some(id);
        self.session = Some(Rc::clone(&core));
        Ok((core, id))
    }

    /// Open the session if it is not (shared widgets need it to receive ops).
    pub fn ensure_connected(&mut self) -> bool {
        self.connect().is_ok()
    }

    /// True once, right after the session first exists: the board should announce.
    pub fn take_just_connected(&mut self) -> bool {
        let first = self.session.is_some() && !self.announced;
        self.announced |= first;
        first
    }

    /// Publish a shared-widget message (a no-op without a session).
    pub fn send_widget(&mut self, wire: &super::shared_widgets::Wire) {
        let Some(session) = &self.session else {
            return;
        };
        self.widget_seq += 1;
        let now = now_ms();
        let id = format!("w-{}-{now}-{}", self.me, self.widget_seq);
        session.borrow_mut().publish_widget(
            &self.me,
            id,
            super::shared_widgets::widget_payload(wire),
            now,
        );
    }

    /// Shared-widget messages (sender, message) that arrived since the last call.
    pub fn take_widget_msgs(&mut self) -> Vec<(String, super::shared_widgets::Wire)> {
        std::mem::take(&mut self.widget_in)
    }

    /// Submit a turn as a swarm root task. `Err` means the swarm cannot be
    /// used at all: the caller should answer locally.
    pub fn begin(&mut self, text: String) -> Result<(), String> {
        self.begin_to(text, None)
    }

    /// Like [`Self::begin`], but with `Some(peer)` the task is a direct, sealed task for that one
    /// peer (never an offer to the room): only it can read or answer it.
    pub fn begin_to(&mut self, text: String, target: Option<String>) -> Result<(), String> {
        let (core, id) = self.connect()?;
        let now = now_ms();
        let root = core
            .borrow_mut()
            .submit_root(id, text, target, now)
            .ok_or("the swarm did not accept the task")?;
        self.state.start(root, now);
        self.cancelled = false;
        Ok(())
    }

    /// Advance and drain; returns the current view while a turn is outstanding
    /// (including the frame it ends on).
    pub fn poll(&mut self) -> Option<View> {
        let session = self.session.clone()?;
        let id = self.consumer?;
        let now = now_ms();
        let was_pending = self.state.is_pending();
        let (events, (peers, down)) = {
            let mut s = session.borrow_mut();
            s.pump(now);
            (s.take_events(id), s.health())
        };
        for event in events {
            match event {
                SessionEvent::Inbound(env) => {
                    if let Some(msg) = super::shared_widgets::wire_from_envelope(&env, &self.me) {
                        self.widget_in.push(msg);
                    }
                    self.state.observe(&env, now);
                }
                SessionEvent::Action(action) => {
                    self.state.apply(&action, now);
                }
            }
        }
        if !was_pending {
            return None;
        }
        // Still pending: check the clocks. Just finished: the last view.
        if !self.state.is_pending() {
            return Some(self.state.view());
        }
        let view = self.state.tick(now, peers, down.as_deref());
        if view.fallback && !self.cancelled {
            // Tell the swarm to stop working on a task we no longer wait for.
            self.cancelled = true;
            if let Some(root) = self.state.root_id().map(str::to_owned) {
                session.borrow_mut().cancel_root(&root, now);
            }
        }
        Some(view)
    }
}

/// Wall clock in ms (shared with the frame-independent ticker).
fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::swarm::proto::CloseReason;
    use crate::apps::ui_nodes::request::Attachment;

    fn partial(root: &str, by: &str, text: &str) -> Action {
        Action::Partial {
            root_id: root.into(),
            task_id: root.into(),
            by: by.into(),
            text: text.into(),
        }
    }

    fn show(root: &str, task: &str, by: &str, text: &str) -> Action {
        Action::Show {
            root_id: root.into(),
            task_id: task.into(),
            by: by.into(),
            text: text.into(),
        }
    }

    fn started() -> ChatSwarmState {
        let mut s = ChatSwarmState::default();
        s.start("r1".into(), 0);
        s
    }

    #[test]
    fn partials_replace_and_the_final_replaces_them() {
        let mut s = started();
        let v = s.apply(&partial("r1", "abcd1234", "Hel"), 10);
        assert_eq!(v.text, "Hel");
        assert!(!v.finished);
        let v = s.apply(&partial("r1", "abcd1234", "Hello wor"), 20);
        assert_eq!(v.text, "Hello wor", "cumulative text replaces");
        let v = s.apply(&show("r1", "r1", "abcd1234", "Hello world."), 30);
        assert_eq!(v.text, "Hello world.");
        assert!(v.finished && !v.fallback);
        assert!(v.status.contains("from peer abcd"), "{}", v.status);
        assert!(!s.is_pending());
    }

    #[test]
    fn routing_notes_are_not_answers_and_aggregates_are_unwrapped() {
        let mut s = started();
        let v = s.apply(&show("r1", "r1", "me", "(delegated to p2 at t=5)"), 5);
        assert!(!v.finished && v.text.is_empty());
        let v = s.apply(&show("r1", "r1", "me", "(aggregated: a | b)"), 9);
        assert!(v.finished);
        assert_eq!(v.text, "a | b");
    }

    #[test]
    fn a_subtask_result_is_progress_until_the_root_closes() {
        let mut s = started();
        let v = s.apply(&show("r1", "r1-t2", "peer9999", "part"), 5);
        assert!(!v.finished);
        let v = s.apply(
            &Action::Closed {
                root_id: "r1".into(),
                reason: CloseReason::Quorum,
            },
            6,
        );
        assert!(v.finished && v.text == "part");
    }

    #[test]
    fn other_roots_are_ignored() {
        let mut s = started();
        let v = s.apply(&partial("other", "p", "x"), 1);
        assert!(v.text.is_empty());
    }

    #[test]
    fn closing_with_nothing_falls_back() {
        let mut s = started();
        let v = s.apply(
            &Action::Closed {
                root_id: "r1".into(),
                reason: CloseReason::Expired,
            },
            3,
        );
        assert!(v.fallback && !v.finished);
        assert!(v.error.unwrap().contains("Expired"));
    }

    #[test]
    fn no_assignment_times_out_to_a_local_fallback() {
        let mut s = started();
        let v = s.tick(FIRST_PROGRESS_TIMEOUT_MS - 1, Some(1), None);
        assert!(!v.fallback);
        assert!(v.status.contains("1 peer"));
        let v = s.tick(FIRST_PROGRESS_TIMEOUT_MS, Some(0), None);
        assert!(v.fallback);
        assert_eq!(v.error.as_deref(), Some("no peers online — answered locally"));
    }

    #[test]
    fn an_assignment_extends_patience_and_shows_attempt_and_peer() {
        let mut s = started();
        let env = Envelope {
            msg_id: "m".into(),
            task_id: "r1".into(),
            root_id: "r1".into(),
            kind: Kind::Assign,
            origin: "r1-root".into(),
            target: Some("wxyz9999".into()),
            hops: 0,
            max_hops: 3,
            deadline: 1,
            path: vec![],
            payload: Payload::Assign {
                attempt: 2,
                lease_ms: 1000, voucher: None,
            },
        };
        s.observe(&env, 1_000);
        let v = s.tick(FIRST_PROGRESS_TIMEOUT_MS + 5_000, Some(3), None);
        assert!(!v.fallback, "assigned work is not abandoned at 15 s");
        assert!(v.status.contains("attempt 2") && v.status.contains("wxyz"), "{}", v.status);
        let v = s.tick(1_000 + STALL_TIMEOUT_MS, Some(3), None);
        assert!(v.fallback);
    }

    #[test]
    fn a_down_transport_falls_back_at_once() {
        let mut s = started();
        let v = s.tick(10, None, Some("refused"));
        assert!(v.fallback);
        assert!(v.error.unwrap().contains("refused"));
    }

    #[test]
    fn attachment_passages_are_part_of_the_submission() {
        let files = vec![Attachment {
            name: "notes.txt".into(),
            size: 5,
            content: "alpha beta".into(),
            content_dropped: false,
        }];
        let text = crate::apps::ui_nodes::request::user_content(&files, "what is alpha?");
        assert!(text.contains("notes.txt") && text.contains("alpha beta"));
        assert!(text.ends_with("what is alpha?"));
    }

    #[test]
    fn an_unused_handle_never_opens_a_session() {
        let mut swarm = ChatSwarm::default();
        assert!(swarm.poll().is_none());
        assert!(!swarm.is_connected() && !swarm.state.is_pending());
    }

    // ---- the shared session

    use crate::apps::swarm::identity::{Identity, wire as idwire};
    use crate::apps::swarm_demo::test_support::{result_env, start_fake_session};
    use crate::apps::shared_widgets::{Body, Op, Spec, Stamp, Wire};

    fn widget_env(origin: &str, kind: Kind, payload: Payload) -> Envelope {
        Envelope {
            msg_id: format!("w-{origin}"),
            task_id: "w".into(),
            root_id: "w".into(),
            kind,
            origin: origin.into(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: u64::MAX,
            path: vec![origin.into()],
            payload,
        }
    }

    fn create_wire() -> Wire {
        Wire::new(Body::Op {
            op: Op::Create {
                wid: "w1".into(),
                by: "peer".into(),
                spec: Spec::Poll { title: "t".into(), options: vec!["a".into(), "b".into()] },
            },
        })
    }

    #[test]
    fn chat_and_the_demo_window_share_one_agent_and_one_transport() {
        let (core, wire) = start_fake_session();
        let mut chat = ChatSwarm::default();
        let mut second = ChatSwarm::default();
        assert_eq!(chat.me(), core.borrow().agent.as_ref().unwrap().peer_id);
        chat.begin("hello".into()).unwrap();
        second.begin("again".into()).unwrap();
        assert!(Rc::ptr_eq(chat.session.as_ref().unwrap(), &swarm_session()));
        assert!(Rc::ptr_eq(second.session.as_ref().unwrap(), &swarm_session()));
        let w = wire.borrow();
        assert_eq!(w.builds, 1, "one transport connection for everyone");
        let mine: Vec<_> = w.sent.iter().filter(|e| e.origin == chat.me()).collect();
        assert!(mine.len() >= 2, "both turns went out through the shared agent");
        assert_ne!(chat.state.root_id(), second.state.root_id());
    }

    #[test]
    fn the_chat_turn_finishes_with_the_vote_and_shows_the_badge() {
        let (_core, wire) = start_fake_session();
        let mut chat = ChatSwarm::default();
        chat.begin("hello".into()).unwrap();
        let (root, task) = {
            let w = wire.borrow();
            let e = w.sent.iter().find(|e| e.origin == chat.me()).unwrap();
            (e.root_id.clone(), e.task_id.clone())
        };
        let me = chat.me().to_owned();
        for by in ["p1", "p2", "p3"] {
            wire.borrow_mut().inbox.push(result_env(&root, &task, by, &me, "Paris"));
        }
        let view = chat.poll().expect("the finishing frame returns a view");
        assert!(view.finished && !view.fallback, "{view:?}");
        assert_eq!(view.text, "Paris");
        assert_eq!(view.agreement.as_deref(), Some("3/3 agree"));
        assert_eq!(view.voters, 3);
        assert!(view.status.contains("🗳 3/3 agree"), "{}", view.status);
    }

    #[test]
    fn widget_ops_round_trip_as_their_own_kind() {
        let (_core, wire) = start_fake_session();
        let mut chat = ChatSwarm::default();
        assert!(chat.ensure_connected());
        // Out: a Kind::Widget envelope with a WidgetOp payload, not a Claim.
        chat.send_widget(&create_wire());
        let sent = wire.borrow().sent.iter().find(|e| e.kind == Kind::Widget).cloned().unwrap();
        assert_eq!(sent.origin, chat.me());
        let Payload::WidgetOp { v: 1, body } = &sent.payload else { panic!("{:?}", sent.payload) };
        assert_eq!(Wire::from_bytes(body.as_bytes()), Some(create_wire()));
        // In: from a peer, with its origin.
        let peer_env = widget_env("peer", Kind::Widget, crate::apps::shared_widgets::widget_payload(&create_wire()));
        wire.borrow_mut().inbox.push(peer_env);
        chat.poll();
        assert_eq!(chat.take_widget_msgs(), vec![("peer".to_owned(), create_wire())]);
    }

    #[test]
    fn the_old_claim_raw_form_is_still_accepted_but_never_sent() {
        let (_core, wire) = start_fake_session();
        let mut chat = ChatSwarm::default();
        assert!(chat.ensure_connected());
        let legacy = |origin: &str, hint: Option<&str>| {
            widget_env(
                origin,
                Kind::Claim,
                Payload::Raw {
                    bytes: create_wire().to_bytes(),
                    model_hint: hint.map(str::to_owned),
                },
            )
        };
        let hint = Some(crate::apps::shared_widgets::WIRE_HINT);
        wire.borrow_mut().inbox.push(legacy("old", hint));
        wire.borrow_mut().inbox.push(legacy("old2", None)); // not a widget
        wire.borrow_mut().inbox.push(legacy(chat.me(), hint)); // own echo
        chat.poll();
        assert_eq!(chat.take_widget_msgs(), vec![("old".to_owned(), create_wire())]);
        chat.send_widget(&create_wire());
        assert!(wire.borrow().sent.iter().all(|e| e.kind != Kind::Claim));
    }

    #[test]
    fn forged_widget_envelopes_are_dropped_when_signatures_are_required() {
        use crate::apps::swarm::identity::wire::Decoded;
        // Signature policy only: with swarm-sealed our own (sealed) echo is
        // dropped by design, which is covered in swarm/crypto.rs.
        crate::apps::swarm::crypto::set_enabled(Some(false));
        let id = Identity::generate();
        let me = id.peer_id();
        idwire::set_identity(id);
        idwire::reset_stats();
        let payload = crate::apps::shared_widgets::widget_payload(&create_wire());
        let genuine = widget_env(&me, Kind::Widget, payload.clone());
        let text = idwire::encode(&genuine);
        assert!(matches!(idwire::decode_with(&text, true), Decoded::Accept(e) if e.origin == me));
        // Claiming to be someone else, signed with our key.
        let forged = widget_env("someone-else", Kind::Widget, payload.clone());
        assert!(matches!(idwire::decode_with(&idwire::encode(&forged), true), Decoded::Dropped));
        // Tampered body.
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        v["deadline"] = 7.into();
        let tampered = v.to_string();
        assert!(matches!(idwire::decode_with(&tampered, true), Decoded::Dropped));
        // Unsigned.
        let unsigned = serde_json::to_string(&genuine).unwrap();
        assert!(matches!(idwire::decode_with(&unsigned, true), Decoded::Dropped));
        assert_eq!(idwire::stats().0, 1);
        assert!(idwire::stats().1 >= 2);
        crate::apps::swarm::crypto::set_enabled(None);
    }

    #[test]
    fn a_vote_cast_in_someone_elses_name_is_rejected() {
        use crate::apps::shared_widgets::SharedBoard;
        let mut board = SharedBoard::default();
        board.on_wire_from("creator", Wire::new(Body::Op { op: Op::Create {
            wid: "w1".into(), by: "creator".into(),
            spec: Spec::Poll { title: "t".into(), options: vec!["a".into(), "b".into()] },
        } }));
        let vote = |peer: &str| Wire::new(Body::Op { op: Op::Vote {
            wid: "w1".into(), peer: peer.into(), option: 1,
            stamp: Stamp { lamport: 1, peer: peer.into() },
        } });
        assert!(!board.on_wire_from("mallory", vote("alice")), "alice's vote from mallory");
        assert_eq!(board.get("w1").unwrap().tally(), vec![0, 0]);
        assert!(board.on_wire_from("alice", vote("alice")));
        assert_eq!(board.get("w1").unwrap().tally(), vec![0, 1]);
        // Relayed in a sync: only the sender's own votes count.
        let sync = Wire::new(Body::Sync { ops: vec![
            Op::Vote { wid: "w1".into(), peer: "bob".into(), option: 0, stamp: Stamp { lamport: 2, peer: "bob".into() } },
        ] });
        assert!(!board.on_wire_from("mallory", sync));
        assert_eq!(board.get("w1").unwrap().tally(), vec![0, 1]);
    }

    #[test]
    fn a_nothing_relevant_result_falls_back_instead_of_showing_the_sentinel() {
        use crate::apps::swarm::files::NO_RELEVANT;
        // Direct root result.
        let mut s = started();
        let v = s.apply(&show("r1", "r1", "abcd1234", NO_RELEVANT), 1);
        assert!(v.fallback && !v.finished);
        assert!(v.text.is_empty(), "{:?}", v.text);
        assert_eq!(v.error.as_deref(), Some(NOTHING_RELEVANT_WHY));
        // Wrapped by the aggregator.
        let mut s = started();
        let wrapped = format!("(aggregated: {NO_RELEVANT})");
        assert!(s.apply(&show("r1", "r1", "abcd1234", &wrapped), 1).fallback);
        // The merged vote of all-sentinel replies.
        let mut s = started();
        let merged = Action::Merged {
            root_id: "r1".into(),
            reply: NO_RELEVANT.into(),
            agreement: "1/1 agree".into(),
            voters: 1,
        };
        let v = s.apply(&merged, 1);
        assert!(v.fallback && !v.text.contains("nothing relevant"));
        // A sentinel partial or sub-task result is never shown as progress.
        let mut s = started();
        let v = s.apply(&partial("r1", "abcd1234", NO_RELEVANT), 1);
        assert!(v.text.is_empty() && !v.fallback);
        let v = s.apply(&show("r1", "sub", "abcd1234", NO_RELEVANT), 2);
        assert!(v.text.is_empty() && !v.fallback);
        // A real answer is untouched.
        let mut s = started();
        let v = s.apply(&show("r1", "r1", "abcd1234", "Fees are 0.26 percent."), 1);
        assert!(v.finished && !v.fallback && v.text == "Fees are 0.26 percent.");
    }

    #[test]
    fn the_reducer_finishes_on_merged_and_keeps_the_agreement() {
        let mut s = started();
        let merged = Action::Merged {
            root_id: "r1".into(),
            reply: "voted".into(),
            agreement: "2/3 agree".into(),
            voters: 3,
        };
        // A first answer finishes the turn; the vote in the same batch replaces it.
        s.apply(&show("r1", "r1", "abcd1234", "first"), 1);
        let v = s.apply(&merged, 2);
        assert!(v.finished && v.text == "voted");
        assert_eq!((v.agreement.as_deref(), v.voters), (Some("2/3 agree"), 3));
        assert!(v.status.contains("🗳 2/3 agree"), "{}", v.status);
        // Another root's vote is ignored.
        let mut o = started();
        let v = o.apply(&Action::Merged { root_id: "x".into(), reply: "n".into(), agreement: "1/1 agree".into(), voters: 1 }, 1);
        assert!(!v.finished && v.agreement.is_none());
    }
}
