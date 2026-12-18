//! "Ask the swarm" for the main chat: a thin client over the public swarm APIs.
//!
//! The chat owns its own requester-only session (transport chain + [`Agent`] +
//! a frame-independent ticker on the web), connected lazily on first use. It
//! never answers peers' tasks: its model is [`NullModel`], which is never ready.
//!
//! Split in two so the interesting part is host-testable:
//! - [`ChatSwarmState`] -- a pure reducer from agent [`Action`]s and inbound
//!   envelopes to a [`View`] (text so far, status line, finished / fall back).
//! - [`Session`] / [`ChatSwarm`] -- the impure plumbing around it.

use super::swarm::{
    agent::{Action, Agent, Completed, Inference, Job},
    fallback::{Chain, TransportFactory, Unimplemented},
    proto::{Envelope, Kind, Payload, TaskId, short},
    transport::{SwarmTransport, TransportHealth, TransportKind, WsHub, default_hub_url},
};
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
}

/// How an agent `Show` text is to be read. The agent wraps routing notes and
/// aggregates in parentheses; lane G's merge result will replace this with a
/// typed `Action::Merged`.
#[derive(Debug, PartialEq)]
enum ShowKind {
    /// "(delegated ...)" / "(fan-out ...)": routing chatter, not an answer.
    Note,
    /// An answer, with any `(aggregated: ...)` / `(partial: ...)` wrapper removed.
    Answer(String),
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

    /// Fold one agent action in. Actions for other roots are ignored.
    ///
    /// Adding lane G's merge result is one more arm here, e.g.
    /// `Action::Merged { root_id, reply, agreement, voters } if self.ours(root_id) =>
    /// self.finish(reply, None, now)`.
    pub fn apply(&mut self, action: &Action, now_ms: u64) -> View {
        match action {
            Action::Partial {
                root_id, by, text, ..
            } if self.ours(root_id) => {
                // `text` is cumulative: replace, never append.
                self.text.clone_from(text);
                self.by = Some(short(by));
                self.phase = Phase::Streaming;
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
                ShowKind::Answer(answer) => {
                    self.text = answer;
                    self.by = Some(short(by));
                    self.phase = Phase::Streaming;
                    self.last_progress_ms = now_ms;
                }
            },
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
            | Action::Closed { .. } => {}
        }
        self.view()
    }

    fn finish(&mut self, text: String, by: Option<String>, now_ms: u64) {
        self.text = text;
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
        }
    }
}

// -------------------------------------------------------------------- session

/// A model that is never ready: this client only asks, it never answers.
struct NullModel;

impl Inference for NullModel {
    fn start(&mut self, _task_id: &str, _job: Job, _prompt: &str) {}
    fn poll(&mut self) -> Vec<(TaskId, Completed)> {
        Vec::new()
    }
    fn load(&self) -> f32 {
        1.0
    }
    fn is_ready(&self) -> bool {
        false
    }
    fn tok_per_s(&self) -> f32 {
        0.0
    }
}

/// What a pump produced for the reducer.
pub enum SessionEvent {
    Action(Action),
    Inbound(Envelope),
}

/// Transport chain + agent, driven by [`Session::pump`].
pub struct Session {
    agent: Agent,
    chain: Chain,
    factory: Box<dyn TransportFactory>,
    events: Vec<SessionEvent>,
}

impl Session {
    pub fn new(agent: Agent, mut factory: Box<dyn TransportFactory>, start: TransportKind) -> Self {
        let chain = Chain::start_at(start, factory.as_mut());
        Self {
            agent,
            chain,
            factory,
            events: Vec::new(),
        }
    }

    fn route(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Publish(env) => self.chain.active().publish(&env),
                other => self.events.push(SessionEvent::Action(other)),
            }
        }
    }

    /// Drain the inbox, tick the agent, flush its outbox.
    pub fn pump(&mut self, now_ms: u64) {
        if let Some(moved_to) = self.chain.maybe_escalate(self.factory.as_mut()) {
            log::warn!("chat swarm transport escalated to {}", moved_to.label());
        }
        let mut model = NullModel;
        let mut actions = Vec::new();
        for env in self.chain.active().drain() {
            self.events.push(SessionEvent::Inbound(env.clone()));
            actions.extend(self.agent.on_envelope(env, &mut model, now_ms, 0.0));
        }
        actions.extend(self.agent.tick(&mut model, now_ms));
        self.route(actions);
    }

    /// Start a root task; returns its id.
    pub fn submit(&mut self, text: String, now_ms: u64) -> Option<TaskId> {
        let actions = self.agent.submit(text, None, now_ms);
        let mut root_id = self.agent.last_root_id().map(str::to_owned);
        for action in &actions {
            if let Action::Publish(env) = action {
                root_id = Some(env.root_id.clone());
            }
        }
        self.route(actions);
        root_id
    }

    /// Stop waiting on a root (a timeout, or the user moved on).
    pub fn cancel(&mut self, root_id: &str) {
        let actions = self.agent.cancel(root_id);
        for action in actions {
            if let Action::Publish(env) = action {
                self.chain.active().publish(&env);
            }
        }
    }

    /// Publish a shared-widget message as an agent-ignored `Claim` envelope.
    pub fn publish_widget(&mut self, me: &str, msg_id: String, bytes: Vec<u8>, now_ms: u64) {
        let env = Envelope {
            task_id: msg_id.clone(),
            root_id: msg_id.clone(),
            msg_id,
            kind: Kind::Claim,
            origin: me.to_owned(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: now_ms + 3_600_000,
            path: vec![me.to_owned()],
            payload: Payload::Raw {
                bytes,
                model_hint: Some(super::shared_widgets::WIRE_HINT.to_owned()),
            },
        };
        self.chain.active().publish(&env);
    }

    pub fn take_events(&mut self) -> Vec<SessionEvent> {
        std::mem::take(&mut self.events)
    }

    /// (peers when up, reason when down).
    pub fn health(&mut self) -> (Option<usize>, Option<String>) {
        match self.chain.active().health() {
            TransportHealth::Up { peers } => (Some(peers), None),
            // A dead rung escalates on the next pump; only a dead end is final.
            TransportHealth::Down { reason } if self.chain.is_dead_end() => (None, Some(reason)),
            TransportHealth::Connecting | TransportHealth::Down { .. } => (None, None),
        }
    }
}

/// The widget message inside an envelope, if it is one and not our own echo.
fn widget_bytes(env: &Envelope, me: &str) -> Option<Vec<u8>> {
    if env.kind != Kind::Claim || env.origin == me {
        return None;
    }
    match &env.payload {
        Payload::Raw { bytes, model_hint }
            if model_hint.as_deref() == Some(super::shared_widgets::WIRE_HINT) =>
        {
            Some(bytes.clone())
        }
        _ => None,
    }
}

/// Builds the rungs this thin client can use: the same-origin hub.
struct HubOnly {
    url: String,
}

impl TransportFactory for HubOnly {
    fn build(&mut self, kind: TransportKind) -> Box<dyn SwarmTransport> {
        match kind {
            TransportKind::WsHub => Box::new(WsHub::connect(&self.url)),
            other => Box::new(Unimplemented::new(other)),
        }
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

/// The chat agent's own signed identity: a peer distinct from the demo window's,
/// installed for envelope signing so `swarm-signed` peers accept its messages.
fn chat_peer_id() -> String {
    use super::swarm::identity::wire;
    #[cfg(target_arch = "wasm32")]
    let id = {
        // sessionStorage: per tab and survives refresh, so a peer keeps its one
        // vote per poll across a reload (localStorage would be shared by tabs).
        const KEY: &str = "pocagi.chat.identity";
        let store = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
        super::swarm::identity::load_or_create(
            || store.as_ref().and_then(|st| st.get_item(KEY).ok().flatten()),
            |hex| {
                if let Some(st) = &store {
                    let _ = st.set_item(KEY, hex);
                }
            },
        )
    };
    #[cfg(not(target_arch = "wasm32"))]
    let id = super::swarm::identity::Identity::generate();
    let peer = id.peer_id();
    wire::set_identity(id);
    peer
}

/// The chat's handle on the swarm. Cheap until first used.
pub struct ChatSwarm {
    /// This chat's peer id (also the agent's, and the identity behind a vote).
    me: String,
    state: ChatSwarmState,
    /// Raw shared-widget messages received, for the board.
    widget_in: Vec<Vec<u8>>,
    widget_seq: u64,
    announced: bool,
    session: Option<Rc<RefCell<Session>>>,
    #[cfg(target_arch = "wasm32")]
    ticker: Option<super::swarm::ticker::Ticker>,
    cancelled: bool,
}

impl Default for ChatSwarm {
    fn default() -> Self {
        Self {
            me: chat_peer_id(),
            state: ChatSwarmState::default(),
            widget_in: Vec::new(),
            widget_seq: 0,
            announced: false,
            session: None,
            #[cfg(target_arch = "wasm32")]
            ticker: None,
            cancelled: false,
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

    fn connect(&mut self) -> Result<Rc<RefCell<Session>>, String> {
        if let Some(s) = &self.session {
            return Ok(Rc::clone(s));
        }
        let url = default_hub_url().ok_or("no swarm hub on this platform")?;
        let agent = Agent::new(
            self.me.clone(),
            "chat".to_owned(),
            super::llm::ModelConfig::default().model_id,
        );
        let session = Rc::new(RefCell::new(Session::new(
            agent,
            Box::new(HubOnly { url }),
            TransportKind::WsHub,
        )));
        #[cfg(target_arch = "wasm32")]
        {
            let s = Rc::clone(&session);
            self.ticker = super::swarm::ticker::Ticker::start(250, move || {
                if let Ok(mut s) = s.try_borrow_mut() {
                    s.pump(now_ms());
                }
            });
        }
        self.session = Some(Rc::clone(&session));
        Ok(session)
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
        let id = format!("w-{}-{}", self.me, self.widget_seq);
        session
            .borrow_mut()
            .publish_widget(&self.me, id, wire.to_bytes(), now_ms());
    }

    /// Shared-widget messages that arrived since the last call.
    pub fn take_widget_msgs(&mut self) -> Vec<super::shared_widgets::Wire> {
        std::mem::take(&mut self.widget_in)
            .iter()
            .filter_map(|b| super::shared_widgets::Wire::from_bytes(b))
            .collect()
    }

    /// Submit a turn as a swarm root task. `Err` means the swarm cannot be
    /// used at all: the caller should answer locally.
    pub fn begin(&mut self, text: String) -> Result<(), String> {
        let session = self.connect()?;
        let now = now_ms();
        let root = session
            .borrow_mut()
            .submit(text, now)
            .ok_or("the swarm did not accept the task")?;
        self.state.start(root, now);
        self.cancelled = false;
        Ok(())
    }

    /// Advance and drain; returns the current view while a turn is outstanding
    /// (including the frame it ends on).
    pub fn poll(&mut self) -> Option<View> {
        let session = self.session.clone()?;
        let now = now_ms();
        let (events, (peers, down)) = {
            let mut s = session.borrow_mut();
            s.pump(now);
            (s.take_events(), s.health())
        };
        for event in events {
            match event {
                SessionEvent::Inbound(env) => {
                    if let Some(bytes) = widget_bytes(&env, &self.me) {
                        self.widget_in.push(bytes);
                    }
                    self.state.observe(&env, now);
                }
                SessionEvent::Action(action) => {
                    self.state.apply(&action, now);
                }
            }
        }
        if !self.state.is_pending() {
            return None;
        }
        let view = self.state.tick(now, peers, down.as_deref());
        if view.fallback && !self.cancelled {
            // Tell the swarm to stop working on a task we no longer wait for.
            self.cancelled = true;
            if let Some(root) = self.state.root_id().map(str::to_owned) {
                session.borrow_mut().cancel(&root);
            }
        }
        Some(view)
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
                lease_ms: 1000,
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
    fn widget_messages_ride_ignored_claim_envelopes_and_echoes_are_dropped() {
        let env = |origin: &str, kind, hint: Option<&str>| Envelope {
            msg_id: "m".into(),
            task_id: "t".into(),
            root_id: "t".into(),
            kind,
            origin: origin.into(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: 1,
            path: vec![],
            payload: Payload::Raw {
                bytes: b"{}".to_vec(),
                model_hint: hint.map(str::to_owned),
            },
        };
        let hint = Some(crate::apps::shared_widgets::WIRE_HINT);
        assert!(widget_bytes(&env("peer", Kind::Claim, hint), "me").is_some());
        assert!(widget_bytes(&env("me", Kind::Claim, hint), "me").is_none(), "own echo");
        assert!(widget_bytes(&env("peer", Kind::Task, hint), "me").is_none());
        assert!(widget_bytes(&env("peer", Kind::Claim, None), "me").is_none());
    }

    #[test]
    fn an_unused_handle_never_opens_a_session() {
        let mut swarm = ChatSwarm::default();
        assert!(swarm.poll().is_none());
        assert!(!swarm.is_connected() && !swarm.state.is_pending());
    }
}
