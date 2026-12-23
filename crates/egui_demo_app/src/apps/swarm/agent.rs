//! The autonomous half of a swarm member: decide whether to take a task, decide
//! whether to answer it or split it, and track the tasks this peer originated.
//!
//! Inference is injected through [`Inference`] rather than called directly, so
//! the decision logic here is exercised on the host with a scripted model. The
//! browser implementation lives in `swarm_demo`.

#[cfg(feature = "swarm-leases")]
use super::context::{self, Fragment};
use super::proto::{
    Cap, CloseReason, DEFAULT_DEADLINE_MS, DEFAULT_MAX_FANOUT, DEFAULT_MAX_HOPS, Decision, Decline,
    Envelope, HELLO_INTERVAL_MS, Kind, LocalState, Payload, PeerId, PeerTable, RootTracker, TaskId, claim_delay_ms, derive_subtask, parse_decision, should_execute,
};
#[cfg(feature = "swarm-leases")]
use super::proto::RejectReason;
use super::stream::{StreamAccumulator, StreamLinks, TokenChunk};

// Paid Priority lane wiring (mock credits): `impl Agent` hooks, in their own file.
#[cfg(feature = "swarm-paid")]
#[path = "agent_paid.rs"]
mod paid_impl;
#[cfg(all(test, feature = "swarm-paid"))]
#[path = "agent_paid_tests.rs"]
mod paid_tests;

/// What the local model is being asked to do for a given task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Job {
    /// "answer this, or tell me how to split it"
    Route,
    /// "just answer this"
    Answer,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Completed {
    Text(String),
    #[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
    Failed(String),
}

/// One inference step: either a token delta or the final outcome. Token
/// deltas are optional; implementations that cannot stream still return Done.
#[derive(Clone, Debug, PartialEq)]
pub enum InferenceEvent {
    #[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
    Token { delta: String },
    Done(Completed),
}

/// Local text generation. One outstanding job per task id.
pub trait Inference {
    fn start(&mut self, task_id: &str, job: Job, prompt: &str);

    /// Non-blocking; returns whatever finished since the last call.
    fn poll(&mut self) -> Vec<(TaskId, Completed)>;

    /// Non-blocking; returns token deltas and completions since the last call.
    /// The default adapts the final-only `poll` API; streaming implementations
    /// override this to expose partial output.
    fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
        self.poll()
            .into_iter()
            .map(|(task_id, done)| (task_id, InferenceEvent::Done(done)))
            .collect()
    }

    /// 0.0 idle .. 1.0 saturated. Drives both gossip and the accept threshold.
    fn load(&self) -> f32;

    fn is_ready(&self) -> bool;

    fn tok_per_s(&self) -> f32;

    /// Stop generating for `task_id` (a paid channel halted, or a preemption).
    /// Best effort: the agent drops any event that still arrives for it.
    #[cfg_attr(not(feature = "swarm-paid"), allow(dead_code))]
    fn cancel(&mut self, _task_id: &str) {}
}

/// Prompt that constrains the model to a routing decision. Kept next to
/// [`parse_decision`]'s contract so the two cannot drift.
pub fn route_prompt(task: &str, hops_remaining: u8) -> String {
    format!(
        "You may answer this yourself, or split it into at most {DEFAULT_MAX_FANOUT} smaller \
         independent subtasks for other agents. You have {hops_remaining} delegation(s) left.\n\
         Reply with ONLY JSON, one of:\n\
         {{\"action\":\"answer\"}}\n\
         {{\"action\":\"split\",\"subtasks\":[\"...\"]}}\n\n\
         TASK: {task}"
    )
}

/// Human-readable text of whatever a task is asking for.
pub fn task_text(payload: &Payload) -> Option<String> {
    match payload {
        Payload::Opine { topic } => Some(topic.clone()),
        Payload::Chunk { chunk, instruction } => Some(format!("{instruction}\n\n{chunk}")),
        Payload::Call { cap, args } => Some(format!("{cap:?}: {args}")),
        Payload::Raw { .. } => None,
        Payload::Hello { .. }
        | Payload::Result { .. }
        | Payload::Close { .. }
        | Payload::Offer { .. }
        | Payload::Bid { .. }
        | Payload::Assign { .. }
        | Payload::Ack { .. }
        | Payload::Renew { .. }
        | Payload::RenewAck { .. }
        | Payload::Reject { .. }
        | Payload::Sealed { .. }
        | Payload::WidgetOp { .. }
        | Payload::Receipt { .. }
        | Payload::PayStop { .. }
        | Payload::Token { .. } => None,
    }
}

/// Renew a lease this early in its final window so a delayed ack cannot
/// expire the assignment before the worker finishes.
#[cfg(feature = "swarm-leases")]
const RENEW_MARGIN_MS: u64 = 5_000;

/// A lease this peer holds (or the root granted it). `None` on the legacy
/// claim path, which has no leases.
#[derive(Clone, Debug)]
pub struct Lease {
    pub attempt: u32,
    #[expect(dead_code)]
    pub peer: PeerId,
    #[cfg_attr(not(feature = "swarm-leases"), expect(dead_code))]
    pub expires_ms: u64,
}

/// One peer's lease on a task, as the root tracks it.
#[cfg(feature = "swarm-leases")]
#[derive(Clone, Debug)]
struct Holder {
    peer: PeerId,
    /// Key of this holder's assignment in `lease_plan` (the task id for the
    /// first holder, `task#attempt` or `task#n` for the others).
    key: String,
    attempt: u32,
    /// Its Result arrived (a vote cast): the lease no longer needs renewing
    /// and must not be treated as lapsed.
    answered: bool,
}

/// Outcome of the planner election for a plan-first root.
#[cfg(feature = "swarm-leases")]
enum PlanChoice {
    Myself,
    Delegate(PeerId),
    Nobody,
}

/// Stage 1 root-side: offers outstanding for one task, the bids received, and
/// which peer (if any) currently holds the lease.
#[cfg(feature = "swarm-leases")]
#[derive(Clone)]
struct PendingOffer {
    task_id: TaskId,
    root_id: TaskId,
    attempt: u32,
    deadline: u64,
    text: String,
    offered: Vec<PeerId>,
    bids: std::collections::HashMap<PeerId, Payload>,
    /// Peers currently holding a lease on this task (up to `holder_target`).
    /// Each has its own lease in `lease_plan` (under `Holder::key`), its own
    /// renewals and expiry; the first one is the one whose tokens are shown.
    holders: Vec<Holder>,
    /// Holders wanted at most: peers eligible when the task was offered.
    pool: usize,
    /// True for a whole-task answer that may be leased to several peers so
    /// their results are real votes; false for planner hand-offs.
    votable: bool,
    /// Slots whose holder lapsed and still need a replacement.
    vacancies: usize,
    /// Holders whose lease lapsed on this task; never offered or assigned again.
    expired_holders: Vec<PeerId>,
    /// When each expired holder's lease lapsed. A Hello seen after that moment
    /// proves the peer is alive again (the failover exception).
    expired_at: std::collections::HashMap<PeerId, u64>,
}

/// A task this peer accepted and is working.
#[derive(Clone, Debug)]
pub struct InFlight {
    pub env: Envelope,
    pub job: Job,
    pub lease: Option<Lease>,
}

/// Something the agent wants the host to do. The agent never touches a transport
/// itself, which keeps it testable and keeps send-ordering in one place.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Publish(Envelope),
    /// A result the local UI should display, whoever produced it.
    Show {
        root_id: TaskId,
        task_id: TaskId,
        by: PeerId,
        text: String,
    },
    /// Incremental output for one task; `text` is the cumulative answer so
    /// the UI can replace its partial line instead of appending every delta.
    Partial {
        root_id: TaskId,
        task_id: TaskId,
        by: PeerId,
        text: String,
    },
    /// A root finished; the UI can stop showing it as pending.
    Closed {
        root_id: TaskId,
        reason: CloseReason,
    },
    /// The root's vote result: the medoid `reply`, how many voters agreed
    /// (`agreement`, e.g. "2/3 agree") and how many valid voters there were.
    /// Replaces the old `(vote: ...)` + reply `Show` pair.
    Merged {
        root_id: TaskId,
        reply: String,
        agreement: String,
        voters: usize,
    },
}

/// Recently seen message ids, for idempotency.
///
/// Bounded on purpose. Every hello now carries a unique id -- it has to, or a
/// peer's second hello is deduplicated away and the peer expires -- so an
/// insert-only set grows by one entry per peer every HELLO_INTERVAL_MS and
/// never shrinks. In a page meant to stay open that is a slow leak.
///
/// Duplicates arrive close together in time, so a recent window is all
/// idempotency needs; the oldest id is dropped once the window is full.
#[derive(Default)]
struct SeenMsgs {
    order: std::collections::VecDeque<String>,
    set: std::collections::HashSet<String>,
}

impl SeenMsgs {
    /// Covers several minutes of gossip from a realistic number of peers.
    const CAPACITY: usize = 1024;

    /// Returns true if this id had not been seen before.
    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > Self::CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.set.len()
    }
}

pub struct Agent {
    pub peer_id: PeerId,
    pub nickname: String,
    pub model_id: String,
    pub caps: Vec<Cap>,
    pub peers: PeerTable,
    roots: Vec<RootTracker>,
    in_flight: Vec<InFlight>,
    /// Tasks accepted but waiting out their claim backoff.
    deferred: Vec<(u64, Envelope)>,
    seen_msgs: SeenMsgs,
    closed_roots: std::collections::HashSet<TaskId>,
    /// Who started each root, from the first Task or Offer seen for it. Only
    /// that peer may close the root: anyone else in a shared room could
    /// otherwise end tasks that are not theirs.
    root_owners: std::collections::HashMap<TaskId, PeerId>,
    /// A Close that arrived before any Task for its root (transports reorder):
    /// held until the owner is known, then applied only if it came from them.
    early_closes: std::collections::HashMap<TaskId, PeerId>,
    foreign_closes_dropped: u64,
    /// `None` until the first gossip: a peer must announce itself immediately,
    /// not one full interval after it starts.
    last_hello_ms: Option<u64>,
    counter: u64,
    /// Lease length granted by this root. Test/demo runs use a longer window so
    /// background tabs can still answer inside the lease.
    lease_ms: u64,
    pub declines: Vec<(TaskId, Decline)>,
    /// Stage 1: offer/assign/lease state. Empty and inert unless the feature is on.
    #[cfg(feature = "swarm-leases")]
    lease_plan: super::leases::Plan,
    #[cfg(feature = "swarm-leases")]
    pending: std::collections::HashMap<TaskId, PendingOffer>,
    /// Offers this peer has received and may be assigned.
    #[cfg(feature = "swarm-leases")]
    my_offers: std::collections::HashMap<TaskId, Envelope>,
    /// Worker-side fan-out: a delegated root that splits into children and
    /// aggregates their results before reporting one final Result upward.
    #[cfg(feature = "swarm-leases")]
    fanouts: std::collections::HashMap<TaskId, Fanout>,
    #[cfg(feature = "swarm-leases")]
    root_fanouts: std::collections::HashMap<TaskId, RootFanout>,
    /// Route locally before delegating (test mode / root-side planning).
    plan_first: bool,
    /// This peer's own Hello stats as of the last tick/envelope, for roles.
    #[cfg(feature = "swarm-leases")]
    self_stats: Option<super::leases::Candidate>,
    last_root_id: Option<TaskId>,
    /// Latest vote outcome per root this peer owns (for the UI).
    merges: std::collections::HashMap<TaskId, super::merge::Merged>,
    /// Context chars this peer can accept; advertised in Hello/bids.
    max_ctx: u32,
    /// Team-room capability advertised in Hello. `None` outside a team room (public
    /// swarm: this peer answers anyone, as before). Inside one, `lending` gates bids.
    room_caps: Option<super::proto::RoomCaps>,
    /// Live per-(task, attempt) token streams. Final results remove them.
    streams: std::collections::HashMap<(TaskId, u32), StreamAccumulator>,
    /// Token ack/resend/attempt-scoping state for `streams` (see `stream.rs`).
    links: StreamLinks,
    /// Debug/tests: count of partial actions published by this agent.
    partials_seen: usize,
    /// This peer's private shared files (never gossiped; see `swarm/files.rs`).
    files: super::files::SharedLibrary,
    /// File-grounded tasks running here. Their tokens are never streamed: the
    /// raw model output could still hold long verbatim quotes.
    grounded_runs: std::collections::HashMap<TaskId, super::files::GroundedRun>,
    /// Completions produced without the model ("nothing relevant"), drained by `tick`.
    canned: Vec<(TaskId, Completed)>,
    /// Answers this peer generated from its private files (debug/snapshot).
    grounded_answers: usize,
    /// Longest verbatim run (words) a file-grounded answer may copy.
    quote_cap_words: usize,
    /// Documents questions from peers: the gate and the queue to the browser (`swarm/docs_remote.rs`).
    docs: super::docs_remote::Owner,
    /// Documents tasks in flight here; the flag says whether the reply is a real answer.
    docs_runs: std::collections::HashMap<TaskId, bool>,
    /// Paid Priority lane (mock credits): inert until `enable_paid`.
    #[cfg(feature = "swarm-paid")]
    paid: super::paid::PaidState,
}

/// Worker-side fan-out state: children of a delegated root and their results.
/// Root-side fan-out: children spawned by the root and their results.
#[cfg(feature = "swarm-leases")]
struct RootFanout {
    #[expect(dead_code)]
    root_id: TaskId,
    children: Vec<TaskId>,
    results: Vec<(TaskId, String)>,
}

#[cfg(feature = "swarm-leases")]
impl RootFanout {
    /// Completed child answers, for the partial-completion path when the root
    /// expires before every child reports.
    fn partial(&self) -> Option<String> {
        if self.results.is_empty() {
            None
        } else {
            Some(
                self.results
                    .iter()
                    .map(|(_task_id, text): &(TaskId, String)| text.clone())
                    .collect::<Vec<_>>()
                    .join(" | "),
            )
        }
    }
}

#[cfg(feature = "swarm-leases")]
struct Fanout {
    #[expect(dead_code)]
    root_id: TaskId,
    parent_task: TaskId,
    origin: PeerId,
    children: Vec<TaskId>,
    results: Vec<(TaskId, String)>,
    attempt: u32,
}

impl Agent {
    pub fn new(peer_id: PeerId, nickname: String, model_id: String) -> Self {
        Self {
            peer_id,
            nickname,
            model_id,
            caps: vec![Cap::Answer, Cap::Summarize, Cap::Extract],
            peers: PeerTable::default(),
            roots: Vec::new(),
            in_flight: Vec::new(),
            deferred: Vec::new(),
            seen_msgs: SeenMsgs::default(),
            closed_roots: std::collections::HashSet::new(),
            root_owners: std::collections::HashMap::new(),
            early_closes: std::collections::HashMap::new(),
            foreign_closes_dropped: 0,
            last_hello_ms: None,
            counter: 0,
            declines: Vec::new(),
            lease_ms: 20_000,
            #[cfg(feature = "swarm-leases")]
            lease_plan: super::leases::Plan::new(Vec::new()),
            #[cfg(feature = "swarm-leases")]
            pending: std::collections::HashMap::new(),
            #[cfg(feature = "swarm-leases")]
            my_offers: std::collections::HashMap::new(),
            #[cfg(feature = "swarm-leases")]
            fanouts: std::collections::HashMap::new(),
            #[cfg(feature = "swarm-leases")]
            root_fanouts: std::collections::HashMap::new(),
            plan_first: false,
            #[cfg(feature = "swarm-leases")]
            self_stats: None,
            last_root_id: None,
            merges: std::collections::HashMap::new(),
            max_ctx: 8192,
            room_caps: None,
            streams: std::collections::HashMap::new(),
            links: StreamLinks::default(),
            partials_seen: 0,
            files: Default::default(),
            grounded_runs: std::collections::HashMap::new(),
            canned: Vec::new(),
            grounded_answers: 0,
            quote_cap_words: super::files::DEFAULT_QUOTE_CAP_WORDS,
            docs: super::docs_remote::Owner::default(),
            docs_runs: std::collections::HashMap::new(),
            #[cfg(feature = "swarm-paid")]
            paid: Default::default(),
        }
    }

    /// Use the tab's shared library (the UI edits the same one).
    pub fn set_library(&mut self, lib: super::files::SharedLibrary) {
        self.files = lib;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn library(&self) -> &super::files::SharedLibrary {
        &self.files
    }

    #[allow(dead_code)]
    pub fn set_quote_cap_words(&mut self, n: usize) {
        self.quote_cap_words = n.max(1);
    }

    #[cfg(test)]
    fn root_for_test(&mut self, root_id: &str) -> &mut RootTracker {
        self.roots.iter_mut().find(|r| r.root_id == root_id).expect("root")
    }

    /// Answers generated from private files so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn grounded_answers(&self) -> usize {
        self.grounded_answers
    }

    /// Ids are `peer-counter`: unique without pulling in a uuid dependency or a
    /// random source, and readable in logs and the task tree.
    fn next_id(&mut self, tag: &str) -> String {
        self.counter += 1;
        format!(
            "{}-{tag}{}",
            super::proto::short(&self.peer_id),
            self.counter
        )
    }

    #[allow(dead_code)]
    pub fn root(&self, root_id: &str) -> Option<&RootTracker> {
        self.roots.iter().find(|r| r.root_id == root_id)
    }

    /// Close envelopes ignored because they did not come from the root's owner.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn foreign_closes_dropped(&self) -> u64 {
        self.foreign_closes_dropped
    }

    /// The peer allowed to close `root_id`, if known: ourselves for our own
    /// roots, else whoever the first Task or Offer for it named as its start.
    fn root_owner(&self, root_id: &str) -> Option<&PeerId> {
        if self.roots.iter().any(|r| r.root_id == root_id) {
            return Some(&self.peer_id);
        }
        self.root_owners.get(root_id)
    }

    fn learn_root_owner(&mut self, env: &Envelope) {
        if !matches!(env.kind, Kind::Task | Kind::Offer)
            || self.root_owners.contains_key(&env.root_id)
        {
            return;
        }
        let owner = env.path.first().unwrap_or(&env.origin).clone();
        if self.root_owners.len() >= 4096 {
            self.root_owners.clear();
        }
        if let Some(closer) = self.early_closes.remove(&env.root_id) {
            if closer == owner {
                self.closed_roots.insert(env.root_id.clone());
            } else {
                self.foreign_closes_dropped += 1;
            }
        }
        self.root_owners.insert(env.root_id.clone(), owner);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn in_flight(&self) -> &[InFlight] {
        &self.in_flight
    }

    /// Debug/tests: number of live token streams (partials seen but not final).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Debug/tests: count of partial actions published by this agent.
    #[allow(dead_code)]
    pub fn partials_seen(&self) -> usize {
        self.partials_seen
    }

    /// Takes `&mut self` because each Hello needs a *fresh* `msg_id`.
    ///
    /// Inbound envelopes are de-duplicated on `msg_id`, so a constant one meant
    /// only the first Hello from a peer was ever processed and every refresh
    /// after it was silently dropped as a duplicate. `last_seen_ms` then never
    /// advanced, and every peer went stale at 15 s and was forgotten at 180 s no
    /// matter how healthy it was.
    /// Latest vote outcome for a root this peer owns.
    #[allow(dead_code)] // read by the UI once swarm_demo.rs surfaces the vote
    pub fn merged(&self, root_id: &str) -> Option<&super::merge::Merged> {
        self.merges.get(root_id)
    }

    /// Vote over every result recorded for `task_id` on `root_id` and tell the
    /// UI: one `Action::Merged` carrying the medoid reply (verbatim, so widget
    /// JSON stays parseable) and the agreement label. Nothing when no result arrived.
    fn merged_actions(&mut self, root_id: &str, task_id: &str) -> Vec<Action> {
        let (texts, grounded): (Vec<String>, Vec<bool>) =
            match self.roots.iter().find(|r| r.root_id == root_id) {
                Some(r) => r
                    .results_for(task_id)
                    .iter()
                    .map(|(p, t)| (t.clone(), r.is_grounded(task_id, p)))
                    .unzip(),
                None => return Vec::new(),
            };
        if texts.is_empty() {
            return Vec::new();
        }
        let mut m = super::merge::merge_grounded(&texts, &grounded);
        if m.reply.is_empty() {
            // Nobody voted validly; still surface the first raw answer.
            m.reply = texts[0].clone();
        }
        let actions = vec![Action::Merged {
            root_id: root_id.to_owned(),
            reply: m.reply.clone(),
            agreement: m.label(),
            voters: m.voters,
        }];
        self.merges.insert(root_id.to_owned(), m);
        actions
    }

    fn hello(&mut self, inf: &dyn Inference) -> Envelope {
        #[cfg(feature = "swarm-leases")]
        self.refresh_self(inf);
        let msg_id = self.next_id("hello");
        #[cfg(feature = "swarm-paid")]
        let (lane, price_per_1k) = self.paid_hello();
        #[cfg(not(feature = "swarm-paid"))]
        let (lane, price_per_1k) = (super::proto::Lane::Free, None::<u32>);
        Envelope {
            msg_id,
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: self.peer_id.clone(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: Vec::new(),
            payload: Payload::Hello {
                nickname: self.nickname.clone(),
                model_id: self.model_id.clone(),
                model_ready: inf.is_ready(),
                caps: self.caps.clone(),
                load: inf.load(),
                tok_per_s: inf.tok_per_s(),
                max_ctx: self.max_ctx,
                lane,
                models: vec![],
                price_per_1k,
                accepted_rails: vec!["mock".into()],
                room_caps: self.room_caps.clone(),
            },
        }
    }

    /// Set (or clear) the team-room capability gossiped in Hello.
    pub fn set_room_caps(&mut self, caps: Option<super::proto::RoomCaps>) {
        self.room_caps = caps;
    }

    /// Does this peer answer other peers' tasks? Always, outside a team room.
    pub fn is_lending(&self) -> bool {
        self.room_caps.as_ref().is_none_or(|c| c.lending)
    }

    // ---- roles by device strength (see `leases::strength`) -------------------

    #[cfg(feature = "swarm-leases")]
    fn refresh_self(&mut self, inf: &dyn Inference) {
        self.self_stats = Some(super::leases::Candidate {
            peer: self.peer_id.clone(),
            model_id: self.model_id.clone(),
            model_ready: inf.is_ready(),
            load: inf.load(),
            tok_per_s: inf.tok_per_s(),
            max_ctx: self.max_ctx,
        });
    }

    /// Every fresh peer (and this one, once it has stats) with its role,
    /// strongest first. Pure view for the UI; recomputed from the live peer
    /// table, so roles update as peers come, go and go stale.
    #[cfg(feature = "swarm-leases")]
    pub fn roles(&self, now_ms: u64) -> Vec<(PeerId, super::leases::Role)> {
        let mut all: Vec<super::leases::Candidate> = self
            .peers
            .sorted()
            .iter()
            .filter(|p| !p.is_stale(now_ms) && p.peer_id != self.peer_id)
            .map(|p| super::leases::Candidate {
                peer: p.peer_id.clone(),
                model_id: p.model_id.clone(),
                model_ready: p.model_ready,
                load: p.load,
                tok_per_s: p.tok_per_s,
                max_ctx: p.max_ctx,
            })
            .collect();
        all.extend(self.self_stats.clone());
        super::leases::assign_roles(&all)
    }

    /// The role of one peer (`None` if unknown or stale).
    #[cfg(feature = "swarm-leases")]
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn role_of(&self, peer: &str, now_ms: u64) -> Option<super::leases::Role> {
        self.roles(now_ms)
            .into_iter()
            .find(|(p, _)| p == peer)
            .map(|(_, r)| r)
    }

    /// The elected planner, if any peer qualifies.
    #[cfg(feature = "swarm-leases")]
    pub fn planner(&self, now_ms: u64) -> Option<PeerId> {
        self.roles(now_ms)
            .into_iter()
            .find(|(_, r)| *r == super::leases::Role::Planner)
            .map(|(p, _)| p)
    }

    /// Who plans a plan-first root: this peer, another peer (hand-off), or
    /// nobody (everyone is weak or unready: answer without fan-out).
    #[cfg(feature = "swarm-leases")]
    fn plan_choice(&self, now_ms: u64) -> PlanChoice {
        if self.self_stats.is_none() {
            // No stats yet (before the first tick): plan locally as before.
            return PlanChoice::Myself;
        }
        match self.planner(now_ms) {
            Some(p) if p == self.peer_id => PlanChoice::Myself,
            Some(p) => PlanChoice::Delegate(p),
            None => PlanChoice::Nobody,
        }
    }

    /// A weak device never fans out.
    #[cfg(feature = "swarm-leases")]
    fn self_is_leaf(&self) -> bool {
        self.self_stats.as_ref().is_some_and(super::leases::is_weak)
    }

    /// Start a task from this peer. `target` is the resolved `@mention`, if any.
    pub fn set_plan_first(&mut self, enabled: bool) {
        self.plan_first = enabled;
    }

    pub fn last_root_id(&self) -> Option<&str> {
        self.last_root_id.as_deref()
    }

    pub fn submit(&mut self, text: String, target: Option<PeerId>, now_ms: u64) -> Vec<Action> {
        let root_id = self.next_id("r");
        let task_id = root_id.clone();
        let mut tracker = RootTracker::new(root_id.clone());
        tracker.try_spawn(1);
        tracker.deadline_hint = now_ms + DEFAULT_DEADLINE_MS;
        if target.is_some() {
            tracker.set_expected(1);
        } else {
            // Unaddressed legacy broadcast: every ready peer may answer. Zero
            // known peers leaves it unknown (quorum or the deadline closes).
            let ready = self
                .peers
                .sorted()
                .iter()
                .filter(|p| p.model_ready && !p.is_stale(now_ms))
                .count()
                .min(DEFAULT_MAX_FANOUT);
            if ready > 0 {
                tracker.set_expected(ready);
            }
        }
        self.roots.push(tracker);

        let plan_first = self.plan_first && target.is_none() && !self.peers.sorted().is_empty();
        #[cfg(feature = "swarm-leases")]
        let mut plan_first = plan_first;

        #[cfg(feature = "swarm-leases")]
        if plan_first {
            match self.plan_choice(now_ms) {
                PlanChoice::Myself => {}
                PlanChoice::Delegate(planner) => {
                    // A stronger peer plans: lease the task to it alone (it may
                    // fan out as a worker or just answer). If it vanishes, the
                    // normal lease failover re-offers to fresh peers.
                    if let Some(actions) =
                        self.offer_to(&root_id, &root_id, &text, vec![planner], false, now_ms)
                    {
                        self.last_root_id = Some(root_id.clone());
                        return actions;
                    }
                }
                // Nobody may plan: answer the whole task, no fan-out.
                PlanChoice::Nobody => plan_first = false,
            }
        }

        if plan_first {
            // The root routes locally before delegating: a split root owns
            // its children and aggregates them, while an answer-only root
            // falls back to offering the whole task.
            let env = Envelope {
                msg_id: self.next_id("m"),
                task_id: root_id.clone(),
                root_id: root_id.clone(),
                kind: Kind::Task,
                origin: self.peer_id.clone(),
                target: None,
                hops: 0,
                max_hops: DEFAULT_MAX_HOPS,
                deadline: now_ms + DEFAULT_DEADLINE_MS,
                path: vec![self.peer_id.clone()],
                payload: Payload::Opine { topic: text },
            };
            // Defer the route until the tick loop starts it with the model.
            self.last_root_id = Some(root_id.clone());
            self.deferred.push((now_ms, env));
            return Vec::new();
        }

        #[cfg(feature = "swarm-leases")]
        if target.is_none() {
            if let Some(actions) = self.offer_work(&root_id, &root_id, &text, now_ms) {
                return actions;
            }
        }

        let env = Envelope {
            msg_id: self.next_id("m"),
            task_id,
            root_id,
            kind: Kind::Task,
            origin: self.peer_id.clone(),
            target,
            hops: 0,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: now_ms + DEFAULT_DEADLINE_MS,
            path: vec![self.peer_id.clone()],
            payload: Payload::Opine { topic: text },
        };
        vec![Action::Publish(env)]
    }

    /// Stage 1 root side: publish offers, accept bids, grant leases, and reassign
    /// expired attempts. Inert unless the `swarm-leases` feature is enabled.
    #[cfg(feature = "swarm-leases")]
    fn offer_candidates(&self, now_ms: u64) -> Vec<PeerId> {
        self.peers
            .sorted()
            .iter()
            .filter(|p| p.model_ready && !p.is_stale(now_ms) && p.load < super::leases::MAX_LOAD)
            .map(|p| p.peer_id.clone())
            .collect()
    }

    #[cfg(feature = "swarm-leases")]
    fn send_offers(
        &mut self,
        task_id: &str,
        root_id: &str,
        attempt: u32,
        deadline: u64,
        peers: &[PeerId],
        text: &str,
        now_ms: u64,
    ) -> Vec<Action> {
        let _ = now_ms;
        #[cfg(feature = "swarm-paid")]
        let (lane, max_price_per_1k, max_tokens, rail) = self.paid_offer_terms(task_id);
        #[cfg(not(feature = "swarm-paid"))]
        let (lane, max_price_per_1k, max_tokens, rail) =
            (super::proto::Lane::Free, None::<u32>, None::<u32>, None::<String>);
        let mut out = Vec::with_capacity(peers.len());
        for peer in peers {
            out.push(Action::Publish(Envelope {
                msg_id: self.next_id("o"),
                task_id: task_id.to_owned(),
                root_id: root_id.to_owned(),
                kind: Kind::Offer,
                origin: self.peer_id.clone(),
                target: Some(peer.clone()),
                hops: 0,
                max_hops: DEFAULT_MAX_HOPS,
                deadline,
                path: vec![self.peer_id.clone()],
                payload: Payload::Offer {
                    text: text.to_owned(),
                    caps: self.caps.clone(),
                    max_ctx: 0,
                    deadline,
                    attempt,
                    lane,
                    max_price_per_1k,
                    max_tokens,
                    rail: rail.clone(),
                },
            }));
        }
        out
    }

    /// Offer a whole-root answer task. Votable: it may be leased to several
    /// peers at once (see `holder_target`).
    #[cfg(feature = "swarm-leases")]
    fn offer_work(
        &mut self,
        task_id: &str,
        root_id: &str,
        text: &str,
        now_ms: u64,
    ) -> Option<Vec<Action>> {
        let mut peers = self.offer_candidates(now_ms);
        peers.truncate(DEFAULT_MAX_FANOUT);
        self.offer_to(task_id, root_id, text, peers, true, now_ms)
    }

    #[cfg(feature = "swarm-leases")]
    fn offer_to(
        &mut self,
        task_id: &str,
        root_id: &str,
        text: &str,
        peers: Vec<PeerId>,
        votable: bool,
        now_ms: u64,
    ) -> Option<Vec<Action>> {
        if peers.is_empty() {
            // No known peer: keep the legacy direct-task path.
            return None;
        }
        // Paid lane: a Priority offer goes only to peers that advertised it and
        // is never a vote (one holder is paid); otherwise it stays a Free offer.
        #[cfg(feature = "swarm-paid")]
        let (peers, votable) = {
            let (lane, peers) = self.paid_plan_offer(task_id, peers);
            (peers, votable && lane == super::proto::Lane::Free)
        };
        let deadline = now_ms + DEFAULT_DEADLINE_MS;
        let pool = peers.len();
        // Voters expected: the holders this task will have (one when it is not
        // votable). The root's quorum is read again when bids arrive, so a test
        // that lowers it right after `submit` still gets a single holder.
        let want = if votable {
            self.roots
                .iter()
                .find(|r| r.root_id == root_id)
                .map_or(1, |r| r.quorum.min(pool))
        } else {
            1
        };
        if let Some(r) = self.roots.iter_mut().find(|r| r.root_id == root_id) {
            r.set_expected(want.max(1));
        }
        let actions = self.send_offers(task_id, root_id, 1, deadline, &peers, text, now_ms);
        self.pending.insert(
            task_id.to_owned(),
            PendingOffer {
                task_id: task_id.to_owned(),
                root_id: root_id.to_owned(),
                attempt: 1,
                deadline,
                text: text.to_owned(),
                offered: peers,
                bids: std::collections::HashMap::new(),
                holders: Vec::new(),
                pool,
                votable,
                vacancies: 0,
                expired_holders: Vec::new(),
                expired_at: std::collections::HashMap::new(),
            },
        );
        Some(actions)
    }

    /// How many peers should hold this task now: the root's quorum capped by
    /// the peers that were eligible, for a votable answer; otherwise one.
    #[cfg(feature = "swarm-leases")]
    fn holder_target(&self, task_id: &str) -> usize {
        let Some(p) = self.pending.get(task_id) else {
            return 1;
        };
        if !p.votable {
            return 1;
        }
        self.roots
            .iter()
            .find(|r| r.root_id == p.root_id)
            .map_or(1, |r| r.quorum.min(p.pool).max(1))
    }

    /// The assignment key and attempt of `peer`'s lease on `task_id`.
    #[cfg(feature = "swarm-leases")]
    fn holder_of(&self, task_id: &str, peer: &str) -> Option<&Holder> {
        self.pending
            .get(task_id)?
            .holders
            .iter()
            .find(|h| h.peer == peer)
    }

    #[cfg(feature = "swarm-leases")]
    fn self_offer(&self, inf: &dyn Inference) -> super::leases::Offer {
        super::leases::Offer {
            peer: self.peer_id.clone(),
            model: self.model_id.clone(),
            load: inf.load(),
            tok_per_s: inf.tok_per_s(),
            max_ctx: self.max_ctx,
            ..Default::default()
        }
    }

    /// A peer that received an offer answers with a bid and remembers the offer
    /// so an Assign can reconstruct the work envelope.
    #[cfg(feature = "swarm-leases")]
    fn on_offer(&mut self, env: Envelope, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        if self.closed_roots.contains(&env.root_id) || env.path.contains(&self.peer_id) {
            return Vec::new();
        }
        let Payload::Offer {
            deadline, attempt, ..
        } = &env.payload
        else {
            return Vec::new();
        };
        if now_ms >= *deadline {
            return Vec::new();
        }
        // In a team room a peer only answers others while "lend my GPU" is on.
        let accept = inf.is_ready() && inf.load() < super::leases::MAX_LOAD && self.is_lending();
        #[cfg(feature = "swarm-paid")]
        let (accept, reason, bid_lane, bid_price, bid_rail) = {
            let t = self.paid_bid_terms(&env);
            match t.decline {
                Some(why) if accept => (false, Some(why), t.lane, t.price_per_1k, t.rail),
                _ => (accept, (!accept).then_some(RejectReason::Busy), t.lane, t.price_per_1k, t.rail),
            }
        };
        #[cfg(not(feature = "swarm-paid"))]
        let (reason, bid_lane, bid_price, bid_rail) = (
            (!accept).then_some(RejectReason::Busy),
            super::proto::Lane::Free,
            None::<u32>,
            None::<String>,
        );
        let bid = Envelope {
            msg_id: self.next_id("b"),
            task_id: env.task_id.clone(),
            root_id: env.root_id.clone(),
            kind: Kind::Bid,
            origin: self.peer_id.clone(),
            target: Some(env.origin.clone()),
            hops: env.hops,
            max_hops: env.max_hops,
            deadline: *deadline,
            path: env.path.clone(),
            payload: Payload::Bid {
                peer: self.peer_id.clone(),
                model_id: self.model_id.clone(),
                tok_per_s: inf.tok_per_s(),
                load: inf.load(),
                max_ctx: self.max_ctx,
                accept,
                reason,
                attempt: *attempt,
                lane: bid_lane,
                price_per_1k: bid_price,
                rail: bid_rail,
            },
        };
        #[cfg(feature = "swarm-paid")]
        self.paid_note_bid(&env.task_id, bid_lane);
        self.my_offers.insert(env.task_id.clone(), env);
        vec![Action::Publish(bid)]
    }

    /// Root side: record a bid and, while the task has fewer holders than it
    /// wants, grant that bidder a lease of its own through the pure policy and
    /// send the assignment.
    #[cfg(feature = "swarm-leases")]
    fn on_bid(&mut self, env: Envelope, now_ms: u64) -> Vec<Action> {
        let Payload::Bid {
            peer,
            accept,
            attempt,
            ..
        } = &env.payload
        else {
            return Vec::new();
        };
        let (task_id, root_id, pending_attempt, deadline) = match self.pending.get(&env.task_id) {
            // Only bids for the current attempt from peers offered in it count.
            Some(p)
                if p.attempt == *attempt
                    && p.offered.contains(peer)
                    && !p.expired_holders.contains(peer)
                    && !p.holders.iter().any(|h| &h.peer == peer) =>
            {
                (p.task_id.clone(), p.root_id.clone(), p.attempt, p.deadline)
            }
            _ => return Vec::new(),
        };
        if !*accept {
            if let Some(p) = self.pending.get_mut(&task_id) {
                p.bids.remove(peer);
            }
            return Vec::new();
        }
        #[cfg(feature = "swarm-paid")]
        if !self.paid_bid_ok(&task_id, &env.payload) {
            return Vec::new();
        }
        let target_holders = self.holder_target(&task_id);
        if let Some(p) = self.pending.get_mut(&task_id) {
            if p.holders.len() >= target_holders {
                return Vec::new();
            }
            p.bids.insert(peer.clone(), env.payload.clone());
        }

        let bids: Vec<Payload> = self
            .pending
            .get(&task_id)
            .map(|p| p.bids.values().cloned().collect())
            .unwrap_or_default();
        let held: Vec<PeerId> = self
            .pending
            .get(&task_id)
            .map(|p| p.holders.iter().map(|h| h.peer.clone()).collect())
            .unwrap_or_default();
        // The plan is scoped to this attempt's bids: earlier attempts' offers
        // (e.g. a dead holder's old, faster bid) must not compete, and a peer
        // that already holds a slot cannot take a second one.
        self.lease_plan.clear_offers();
        for bid in &bids {
            if let Payload::Bid {
                peer,
                model_id,
                tok_per_s,
                load,
                max_ctx,
                accept: true,
                ..
            } = bid
            {
                if held.contains(peer) {
                    continue;
                }
                self.lease_plan.add_offer(super::leases::Offer {
                    peer: peer.clone(),
                    model: model_id.clone(),
                    load: *load,
                    tok_per_s: *tok_per_s,
                    max_ctx: *max_ctx,
                    ..Default::default()
                });
            }
        }

        // Each holder has its own lease slot: the task id for the first, a
        // suffixed key for the others.
        let key = if self.lease_plan.live(&task_id).is_none() {
            task_id.clone()
        } else {
            format!("{task_id}#{pending_attempt}.{}", held.len())
        };
        let task = super::leases::Task {
            id: key.clone(),
            // Prompt length isn't known here; 0 means "don't gate on context".
            // The peer still applies its own budget before executing.
            prompt_tokens: 0,
        };
        let assignment =
            match self
                .lease_plan
                .grant_with_lease(&task, pending_attempt, self.lease_ms, now_ms)
            {
                Ok(a) => a,
                Err(_) => return Vec::new(),
            };
        #[cfg(feature = "swarm-paid")]
        let voucher = {
            let winner_bid = bids.iter().find(|b| matches!(b, Payload::Bid { peer, .. } if *peer == assignment.peer));
            match self.paid_make_voucher(&task_id, &root_id, &assignment.peer, pending_attempt, winner_bid, deadline, now_ms) {
                Ok(v) => v,
                Err(()) => {
                    self.lease_plan.release(&key);
                    if let Some(p) = self.pending.get_mut(&task_id) {
                        p.bids.remove(&assignment.peer);
                    }
                    return Vec::new();
                }
            }
        };
        #[cfg(not(feature = "swarm-paid"))]
        let voucher = None;
        if let Some(p) = self.pending.get_mut(&task_id) {
            p.bids.remove(&assignment.peer);
            p.holders.push(Holder {
                peer: assignment.peer.clone(),
                key,
                attempt: pending_attempt,
                answered: false,
            });
            p.vacancies = p.vacancies.saturating_sub(1);
        }
        if let Some(r) = self.roots.iter_mut().find(|r| r.root_id == root_id) {
            r.set_expected(target_holders);
        }
        let target = assignment.peer.clone();
        vec![Action::Publish(Envelope {
            msg_id: self.next_id("a"),
            task_id,
            root_id,
            kind: Kind::Assign,
            origin: self.peer_id.clone(),
            target: Some(target.clone()),
            hops: 0,
            max_hops: 0,
            deadline,
            path: vec![self.peer_id.clone(), target.clone()],
            payload: Payload::Assign {
                attempt: pending_attempt,
                lease_ms: self.lease_ms,
                voucher,
            },
        })]
    }

    /// Peer side: an Assign is a lease. Reconstruct the task from the offer,
    /// grant the local lease through the policy, and start generation.
    #[cfg(feature = "swarm-leases")]
    fn on_assign(&mut self, env: Envelope, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let Payload::Assign { attempt, lease_ms, .. } = &env.payload else {
            return Vec::new();
        };
        if env.is_expired(now_ms) {
            return Vec::new();
        }
        #[cfg(feature = "swarm-paid")]
        let mut pre_actions: Vec<Action> = Vec::new();
        let Some(offer) = self.my_offers.get(&env.task_id).cloned() else {
            return Vec::new();
        };
        let Payload::Offer {
            text,
            attempt: offer_attempt,
            ..
        } = &offer.payload
        else {
            return Vec::new();
        };
        // The offer's path includes the assignee (it was sent to them), so it
        // must not be used here to reject the Assign. Reject only a self-offer
        // and an Assign addressed somewhere else.
        if *offer_attempt != *attempt || offer.origin == self.peer_id {
            return Vec::new();
        }
        if let Some(target) = &env.target
            && target != &self.peer_id
        {
            return Vec::new();
        }

        // Paid lane: admit the Assign (voucher or token bucket) before leasing it.
        #[cfg(feature = "swarm-paid")]
        let admitted = match self.paid_admit(&env, &offer, now_ms) {
            paid_impl::Admit::Legacy => None,
            paid_impl::Admit::Duplicate => return Vec::new(),
            paid_impl::Admit::Reject(reason) => return vec![self.paid_reject(&env, *attempt, reason, &offer)],
            paid_impl::Admit::Go(lane) => Some(lane),
        };
        let text = text.clone();
        let mut task = offer;
        task.kind = Kind::Task;
        task.target = Some(self.peer_id.clone());
        task.hops = task.hops.saturating_add(1);
        let mut path = task.path.clone();
        path.push(self.peer_id.clone());
        task.path = path;
        task.payload = Payload::Opine {
            topic: text.clone(),
        };

        self.lease_plan.add_offer(self.self_offer(inf));
        let meta = super::leases::Task {
            id: env.task_id.clone(),
            prompt_tokens: 0,
        };
        let assignment = match self
            .lease_plan
            .grant_with_lease(&meta, *attempt, *lease_ms, now_ms)
        {
            Ok(a) => a,
            Err(_) => return Vec::new(),
        };
        let lease = Lease {
            attempt: *attempt,
            peer: self.peer_id.clone(),
            expires_ms: assignment.expires_ms,
        };
        let ack = Envelope {
            msg_id: self.next_id("a"),
            task_id: env.task_id.clone(),
            root_id: env.root_id.clone(),
            kind: Kind::Ack,
            origin: self.peer_id.clone(),
            target: Some(env.origin.clone()),
            hops: env.hops,
            max_hops: env.max_hops,
            deadline: env.deadline,
            path: env.path.clone(),
            payload: Payload::Ack {
                attempt: *attempt,
                upto: None,
            },
        };
        #[cfg(feature = "swarm-paid")]
        if admitted.is_some() {
            pre_actions.push(Action::Publish(ack));
            pre_actions.extend(self.paid_enqueue(task, lease, inf, now_ms));
            return pre_actions;
        }
        self.begin(task, inf, Some(lease));
        vec![Action::Publish(ack)]
    }

    /// Root side: expire dead leases and unanswered offers, then re-offer with
    /// the next attempt (bounded by `MAX_ATTEMPTS`). With several holders only
    /// the lapsed one is dropped and replaced; the others keep working.
    #[cfg(feature = "swarm-leases")]
    fn tick_leases(&mut self, now_ms: u64) -> Vec<Action> {
        let mut actions = Vec::new();
        let stale: Vec<TaskId> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                let lapsed = p.holders.iter().filter(|h| !h.answered).any(|h| {
                    self.lease_plan
                        .live(&h.key)
                        .is_none_or(|l| l.expires_ms <= now_ms)
                });
                // Unanswered offers close at the deadline; a task waiting for
                // any eligible peer is retried every tick.
                let waiting = (p.holders.is_empty() || p.vacancies > 0)
                    && (p.deadline <= now_ms || p.offered.is_empty());
                lapsed || waiting
            })
            .map(|(t, _)| t.clone())
            .collect();

        for task_id in stale {
            let (root_id, attempt, deadline, text) = match self.pending.get(&task_id) {
                Some(p) => (p.root_id.clone(), p.attempt, p.deadline, p.text.clone()),
                None => continue,
            };
            // Drop only the holders whose own lease lapsed.
            let lapsed: Vec<Holder> = self
                .pending
                .get(&task_id)
                .map(|p| {
                    p.holders
                        .iter()
                        .filter(|h| !h.answered)
                        .filter(|h| {
                            self.lease_plan
                                .live(&h.key)
                                .is_none_or(|l| l.expires_ms <= now_ms)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for h in &lapsed {
                let lapsed_at = self
                    .lease_plan
                    .live(&h.key)
                    .map_or(now_ms, |l| l.expires_ms.min(now_ms));
                self.lease_plan.release(&h.key);
                if let Some(p) = self.pending.get_mut(&task_id) {
                    p.holders.retain(|x| x.peer != h.peer);
                    p.vacancies += 1;
                    if !p.expired_holders.contains(&h.peer) {
                        p.expired_holders.push(h.peer.clone());
                    }
                    p.expired_at.insert(h.peer.clone(), lapsed_at);
                }
            }
            if attempt >= super::leases::MAX_ATTEMPTS || deadline <= now_ms {
                self.pending.remove(&task_id);
                self.closed_roots.insert(task_id.clone());
                // Whatever holders did answer still get a vote.
                actions.extend(self.merged_actions(&root_id, &task_id));
                actions.push(Action::Publish(
                    self.close_envelope(&root_id, CloseReason::Expired),
                ));
                actions.push(Action::Closed {
                    root_id,
                    reason: CloseReason::Expired,
                });
                continue;
            }
            // Re-offer to the peers that are fresh and not overloaded *now*
            // (including ones that joined after attempt 1), never to a holder
            // whose lease already lapsed on this task nor one still holding it.
            let (excluded, current): (Vec<PeerId>, Vec<PeerId>) = self
                .pending
                .get(&task_id)
                .map(|p| {
                    (
                        p.expired_holders.clone(),
                        p.holders.iter().map(|h| h.peer.clone()).collect(),
                    )
                })
                .unwrap_or_default();
            let mut candidates: Vec<PeerId> = self
                .offer_candidates(now_ms)
                .into_iter()
                .filter(|p| !excluded.contains(p) && !current.contains(p))
                .take(DEFAULT_MAX_FANOUT)
                .collect();
            #[cfg(feature = "swarm-paid")]
            self.paid_retain_eligible(&task_id, &mut candidates);
            if candidates.is_empty() {
                // Failover exception: the only eligible peers are holders whose
                // lease lapsed. One that has said Hello since the lapse is
                // demonstrably alive again, so it may take the task back.
                let back: Vec<PeerId> = self
                    .offer_candidates(now_ms)
                    .into_iter()
                    .filter(|peer| !current.contains(peer))
                    .filter(|peer| {
                        let lapsed = self
                            .pending
                            .get(&task_id)
                            .and_then(|p| p.expired_at.get(peer).copied());
                        lapsed.is_some_and(|at| {
                            self.peers
                                .get(peer)
                                .is_some_and(|info| info.last_seen_ms > at)
                        })
                    })
                    .collect();
                #[cfg(feature = "swarm-paid")]
                let back = {
                    let mut back = back;
                    self.paid_retain_eligible(&task_id, &mut back);
                    back
                };
                if !back.is_empty() {
                    if let Some(p) = self.pending.get_mut(&task_id) {
                        p.expired_holders.retain(|h| !back.contains(h));
                        for h in &back {
                            p.expired_at.remove(h);
                        }
                    }
                    candidates = back;
                }
            }
            if candidates.is_empty() {
                // Nobody eligible yet: stay pending without burning an attempt
                // and retry on later ticks until a peer appears or the task
                // deadline closes it as Expired.
                if let Some(p) = self.pending.get_mut(&task_id) {
                    p.offered.clear();
                    p.bids.clear();
                }
                continue;
            }
            let attempt = attempt + 1;
            if let Some(p) = self.pending.get_mut(&task_id) {
                p.attempt = attempt;
                p.bids.clear();
                p.offered = candidates.clone();
            }
            self.lease_plan.clear_offers();
            actions.extend(self.send_offers(
                &task_id,
                &root_id,
                attempt,
                deadline,
                &candidates,
                &text,
                now_ms,
            ));
        }
        actions
    }

    /// Worker side: ask the root to extend this attempt's lease before it
    /// expires. Only assigned answer tasks hold a lease.
    #[cfg(feature = "swarm-leases")]
    fn tick_renewals(&mut self, now_ms: u64) -> Vec<Action> {
        let due: Vec<(TaskId, u32, PeerId)> = self
            .in_flight
            .iter()
            .filter_map(|f| {
                let lease = f.lease.as_ref()?;
                if f.job != Job::Answer || now_ms >= lease.expires_ms {
                    return None;
                }
                if now_ms.saturating_add(RENEW_MARGIN_MS) < lease.expires_ms {
                    return None;
                }
                Some((f.env.task_id.clone(), lease.attempt, f.env.origin.clone()))
            })
            .collect();
        due.into_iter()
            .map(|(task_id, attempt, target)| {
                Action::Publish(self.renew_envelope(&task_id, attempt, &target))
            })
            .collect()
    }

    #[cfg(feature = "swarm-leases")]
    fn renew_envelope(&mut self, task_id: &str, attempt: u32, target: &str) -> Envelope {
        Envelope {
            msg_id: self.next_id("rn"),
            task_id: task_id.to_owned(),
            root_id: task_id.to_owned(),
            kind: Kind::Ack,
            origin: self.peer_id.clone(),
            target: Some(target.to_owned()),
            hops: 1,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: u64::MAX,
            path: vec![self.peer_id.clone()],
            payload: Payload::Renew {
                task_id: task_id.to_owned(),
                attempt,
            },
        }
    }

    #[cfg(feature = "swarm-leases")]
    fn renew_ack_envelope(&mut self, env: &Envelope, attempt: u32, expires_ms: u64, now_ms: u64) -> Envelope {
        #[cfg(feature = "swarm-paid")]
        let voucher = self.paid_renewal_voucher(&env.task_id, &env.origin, attempt, now_ms);
        #[cfg(not(feature = "swarm-paid"))]
        let _ = now_ms;
        #[cfg(not(feature = "swarm-paid"))]
        let voucher = None;
        Envelope {
            msg_id: self.next_id("ra"),
            task_id: env.task_id.clone(),
            root_id: env.root_id.clone(),
            kind: Kind::Ack,
            origin: self.peer_id.clone(),
            target: Some(env.origin.clone()),
            hops: env.hops,
            max_hops: env.max_hops,
            deadline: env.deadline,
            path: env.path.clone(),
            payload: Payload::RenewAck {
                task_id: env.task_id.clone(),
                attempt,
                expires_ms,
                voucher,
            },
        }
    }

    pub fn cancel(&mut self, root_id: &str) -> Vec<Action> {
        let Some(root) = self.roots.iter_mut().find(|r| r.root_id == root_id) else {
            return Vec::new();
        };
        root.cancel();
        self.closed_roots.insert(root_id.to_owned());
        vec![
            Action::Publish(self.close_envelope(root_id, CloseReason::Cancelled)),
            Action::Closed {
                root_id: root_id.to_owned(),
                reason: CloseReason::Cancelled,
            },
        ]
    }

    fn close_envelope(&self, root_id: &str, reason: CloseReason) -> Envelope {
        Envelope {
            msg_id: format!("{}-close-{root_id}", super::proto::short(&self.peer_id)),
            task_id: root_id.to_owned(),
            root_id: root_id.to_owned(),
            kind: Kind::Close,
            origin: self.peer_id.clone(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: Vec::new(),
            payload: Payload::Close { reason },
        }
    }

    /// Handle one inbound envelope.
    pub fn on_envelope(
        &mut self,
        env: Envelope,
        inf: &mut dyn Inference,
        now_ms: u64,
        jitter: f32,
    ) -> Vec<Action> {
        #[cfg(feature = "swarm-paid")]
        if self.paid.enabled {
            return self.paid_on_envelope(env, inf, now_ms, jitter);
        }
        self.on_envelope_core(env, inf, now_ms, jitter)
    }

    fn on_envelope_core(
        &mut self,
        env: Envelope,
        inf: &mut dyn Inference,
        now_ms: u64,
        jitter: f32,
    ) -> Vec<Action> {
        #[cfg(feature = "swarm-leases")]
        self.refresh_self(inf);
        // Idempotency first: every transport is allowed to duplicate.
        if !self.seen_msgs.insert(env.msg_id.clone()) {
            return Vec::new();
        }

        // A targeted envelope for another peer must not be executed or
        // recorded here. A worker's fan-out is the exception: it needs the
        // child Results addressed back to it even though the root does not.
        let targeted_elsewhere = env.target.as_ref().is_some_and(|t| t != &self.peer_id);
        #[cfg(feature = "swarm-leases")]
        let fanout_child = self
            .fanouts
            .get(&env.root_id)
            .is_some_and(|f| f.children.contains(&env.task_id));
        #[cfg(not(feature = "swarm-leases"))]
        let fanout_child = false;
        if targeted_elsewhere && !fanout_child {
            return Vec::new();
        }

        self.learn_root_owner(&env);

        match env.kind {
            Kind::Hello => {
                self.peers.observe(&env, now_ms);
                Vec::new()
            }

            Kind::Close => {
                match self.root_owner(&env.root_id) {
                    Some(owner) if owner == &env.origin => {}
                    Some(_) => {
                        self.foreign_closes_dropped += 1;
                        return Vec::new();
                    }
                    None => {
                        if self.early_closes.len() >= 1024 {
                            self.early_closes.clear();
                        }
                        self.early_closes.insert(env.root_id.clone(), env.origin.clone());
                        return Vec::new();
                    }
                }
                let mut actions = Vec::new();
                // If this peer was aggregating children, send what it has
                // before dropping the fan-out; the root can show a partial.
                #[cfg(feature = "swarm-leases")]
                let partials: Vec<(TaskId, u32, String)> = self
                    .fanouts
                    .iter()
                    .filter(|(root_id, fanout)| {
                        root_id.as_str() == env.root_id && !fanout.results.is_empty()
                    })
                    .map(|(root_id, fanout)| {
                        let partial = fanout
                            .results
                            .iter()
                            .map(|(_, text): &(TaskId, String)| text.clone())
                            .collect::<Vec<_>>()
                            .join(" | ");
                        (root_id.clone(), fanout.attempt, partial)
                    })
                    .collect();
                #[cfg(feature = "swarm-leases")]
                for (_root_id, attempt, partial) in partials {
                    actions.push(Action::Publish(self.result_envelope(
                        &env,
                        format!("(partial: {partial})"),
                        attempt,
                    )));
                }
                #[cfg(feature = "swarm-leases")]
                self.fanouts.retain(|root_id, _| root_id != &env.root_id);

                self.closed_roots.insert(env.root_id.clone());
                #[cfg(feature = "swarm-paid")]
                actions.extend(self.paid_on_close(&env.root_id, inf, now_ms));
                // Abandon anything still queued or running for this root.
                self.deferred.retain(|(_, e)| e.root_id != env.root_id);
                for f in self.in_flight.iter().filter(|f| f.env.root_id == env.root_id) {
                    self.docs.forget(&f.env.task_id);
                    self.docs_runs.remove(&f.env.task_id);
                }
                self.in_flight.retain(|f| f.env.root_id != env.root_id);
                #[cfg(feature = "swarm-leases")]
                {
                    for f in self
                        .in_flight
                        .iter()
                        .filter(|f| f.env.root_id == env.root_id)
                    {
                        self.lease_plan.release(&f.env.task_id);
                    }
                    self.my_offers.retain(|_, e| e.root_id != env.root_id);
                }
                let reason = match env.payload {
                    Payload::Close { reason } => reason,
                    _ => CloseReason::Cancelled,
                };
                actions.push(Action::Closed {
                    root_id: env.root_id,
                    reason,
                });
                actions
            }

            Kind::Token => {
                let Payload::Token {
                    attempt,
                    seq,
                    text,
                    is_final,
                } = &env.payload
                else {
                    return Vec::new();
                };
                #[cfg(feature = "swarm-leases")]
                let expected = match self.pending.get(&env.task_id) {
                    Some(p) if !p.holders.is_empty() => {
                        // Several holders can stream at once. Only the first
                        // holder's tokens are rendered; the others are acked (so
                        // they stop resending) and otherwise dropped. Their
                        // authoritative Results still count as votes.
                        let Some(pos) = p.holders.iter().position(|h| h.peer == env.origin)
                        else {
                            return Vec::new();
                        };
                        if pos != 0 {
                            return vec![Action::Publish(self.token_ack_envelope(
                                &env,
                                *attempt,
                                seq.saturating_add(1),
                            ))];
                        }
                        Some(p.holders[0].attempt)
                    }
                    _ => self.lease_plan.live(&env.task_id).map(|l| l.attempt),
                };
                #[cfg(not(feature = "swarm-leases"))]
                let expected = None;
                let verdict = self.links.on_token(
                    &mut self.streams,
                    TokenChunk {
                        task_id: env.task_id.clone(),
                        attempt: *attempt,
                        seq: *seq,
                        text: text.clone(),
                        is_final: *is_final,
                    },
                    expected,
                    now_ms,
                );
                let mut actions = Vec::new();
                if let Some(text) = verdict.partial {
                    self.partials_seen = self.partials_seen.saturating_add(1);
                    actions.push(Action::Partial {
                        root_id: env.root_id.clone(),
                        task_id: env.task_id.clone(),
                        by: env.origin.clone(),
                        text,
                    });
                }
                if let Some(upto) = verdict.ack {
                    actions.push(Action::Publish(self.token_ack_envelope(&env, *attempt, upto)));
                }
                actions
            }

            Kind::Ack if matches!(env.payload, Payload::Ack { upto: Some(_), .. }) => {
                self.on_token_ack(&env, now_ms)
            }

            Kind::Result => {
                #[cfg_attr(not(feature = "swarm-leases"), expect(unused_variables))]
                let Payload::Result {
                    text, by, attempt, grounded, ..
                } = env.payload.clone()
                else {
                    return Vec::new();
                };
                // The Result is authoritative: drop partial state, ignore late tokens.
                self.links.close_task(&mut self.streams, &env.task_id);
                #[cfg(feature = "swarm-leases")]
                if let Some(rf) = self.root_fanouts.get_mut(&env.root_id) {
                    if rf.children.iter().any(|c| c == &env.task_id) {
                        if let Payload::Result { text, attempt, .. } = &env.payload {
                            self.streams.remove(&(env.task_id.clone(), *attempt));
                            if !rf.results.iter().any(|(tid, _)| tid == &env.task_id) {
                                rf.results.push((env.task_id.clone(), text.clone()));
                            }
                        }
                        if rf.results.len() < rf.children.len() {
                            return Vec::new();
                        }
                        let text = rf
                            .children
                            .iter()
                            .filter_map(|c| {
                                rf.results
                                    .iter()
                                    .find(|(tid, _)| tid == c)
                                    .map(|(_, t)| t.clone())
                            })
                            .collect::<Vec<_>>()
                            .join(" | ");
                        let root_id = env.root_id.clone();
                        self.root_fanouts.remove(&root_id);
                        return vec![
                            Action::Show {
                                root_id: root_id.clone(),
                                task_id: root_id.clone(),
                                by: self.peer_id.clone(),
                                text: format!("(aggregated: {text})"),
                            },
                            Action::Publish(self.close_envelope(&root_id, CloseReason::Quorum)),
                            Action::Closed {
                                root_id: root_id.clone(),
                                reason: CloseReason::Quorum,
                            },
                        ];
                    }
                }

                #[cfg(feature = "swarm-leases")]
                if let Some(fanout) = self.fanouts.get_mut(&env.root_id) {
                    if fanout.children.iter().any(|c| c == &env.task_id) {
                        if let Payload::Result { text, attempt, .. } = &env.payload {
                            self.streams.remove(&(env.task_id.clone(), *attempt));
                            if !fanout.results.iter().any(|(tid, _)| tid == &env.task_id) {
                                fanout.results.push((env.task_id.clone(), text.clone()));
                            }
                        }
                        if fanout.results.len() < fanout.children.len() {
                            return Vec::new();
                        }
                        let text = fanout
                            .children
                            .iter()
                            .filter_map(|c| {
                                fanout
                                    .results
                                    .iter()
                                    .find(|(tid, _)| tid == c)
                                    .map(|(_, t)| t.clone())
                            })
                            .collect::<Vec<_>>()
                            .join(" | ");
                        let attempt = fanout.attempt;
                        let origin = fanout.origin.clone();
                        let parent = fanout.parent_task.clone();
                        let root_id = env.root_id.clone();
                        self.fanouts.remove(&env.root_id);
                        self.lease_plan.release(&root_id);
                        let final_env = Envelope {
                            msg_id: self.next_id("m"),
                            task_id: parent.clone(),
                            root_id: root_id.clone(),
                            kind: Kind::Result,
                            origin: self.peer_id.clone(),
                            target: Some(origin.clone()),
                            hops: env.hops.saturating_add(1),
                            max_hops: env.max_hops,
                            deadline: env.deadline,
                            path: vec![origin.clone(), self.peer_id.clone()],
                            payload: Payload::Result { grounded: false,
                                text: text.clone(),
                                by: self.peer_id.clone(),
                                partial: false,
                                attempt,
                            },
                        };
                        let show = Action::Show {
                            root_id,
                            task_id: parent,
                            by: self.peer_id.clone(),
                            text: format!("(aggregated: {text})"),
                        };
                        // On a paid channel the assembled answer is streamed (and paid for) first.
                        #[cfg(feature = "swarm-paid")]
                        let final_env = match self.paid_fanout_result(final_env.clone(), now_ms) {
                            Some(mut acts) => {
                                acts.push(show);
                                return acts;
                            }
                            None => final_env,
                        };
                        return vec![Action::Publish(final_env), show];
                    }
                }

                let mut actions = vec![Action::Show {
                    root_id: env.root_id.clone(),
                    task_id: env.task_id.clone(),
                    by: by.clone(),
                    text,
                }];

                // Only the peer that owns the root decides when it is finished.
                let owned = self.roots.iter().any(|r| r.root_id == env.root_id);
                if owned {
                    let Payload::Result { text, .. } = env.payload else {
                        return actions;
                    };
                    #[cfg(feature = "swarm-leases")]
                    {
                        // A result from a superseded attempt (or one whose lease
                        // already expired) must not count toward quorum.
                        let stale = match self.pending.get(&env.task_id) {
                            // Each holder's result counts only against its own
                            // lease and attempt.
                            Some(p) => match p.holders.iter().find(|h| h.peer == env.origin) {
                                Some(h) => {
                                    h.attempt != attempt
                                        || self
                                            .lease_plan
                                            .live(&h.key)
                                            .is_none_or(|l| l.expires_ms <= now_ms)
                                }
                                None => true,
                            },
                            None => match self.lease_plan.live(&env.task_id) {
                                Some(lease) => {
                                    lease.attempt != attempt || lease.expires_ms <= now_ms
                                }
                                None => false,
                            },
                        };
                        if stale {
                            return actions;
                        }
                    }
                    #[cfg(feature = "swarm-leases")]
                    if let Some(p) = self.pending.get_mut(&env.task_id) {
                        if let Some(h) = p.holders.iter_mut().find(|h| h.peer == env.origin) {
                            h.answered = true;
                        }
                    }
                    if let Some(root) = self.roots.iter_mut().find(|r| r.root_id == env.root_id) {
                        if grounded {
                            root.mark_grounded(&env.task_id, &by);
                        }
                        if let Some(reason) = root.record_result(&env.task_id, by, text) {
                            self.closed_roots.insert(env.root_id.clone());
                            #[cfg(feature = "swarm-leases")]
                            {
                                self.lease_plan.release(&env.task_id);
                                if let Some(p) = self.pending.remove(&env.task_id) {
                                    for h in &p.holders {
                                        self.lease_plan.release(&h.key);
                                    }
                                }
                            }
                            actions.extend(self.merged_actions(&env.root_id, &env.task_id));
                            actions
                                .push(Action::Publish(self.close_envelope(&env.root_id, reason)));
                            actions.push(Action::Closed {
                                root_id: env.root_id,
                                reason,
                            });
                        }
                    }
                }
                actions
            }

            Kind::Task => {
                if self.closed_roots.contains(&env.root_id) {
                    return Vec::new();
                }
                if env.origin != self.peer_id && !self.is_lending() {
                    return Vec::new();
                }
                let me = LocalState {
                    peer_id: &self.peer_id,
                    caps: &self.caps,
                    load: inf.load(),
                    model_ready: inf.is_ready(),
                };
                if let Err(why) = should_execute(&env, &me, now_ms) {
                    self.declines.push((env.task_id.clone(), why));
                    return Vec::new();
                }

                if env.target.is_some() {
                    // Addressed work is mine alone; no one else will race me.
                    self.begin(env, inf, None);
                } else {
                    // Unaddressed: wait out a load-weighted backoff so idle peers
                    // do not all start the same task at once.
                    self.deferred
                        .push((now_ms + claim_delay_ms(inf.load(), jitter), env));
                }
                Vec::new()
            }

            // Claim carried widget ops before `Kind::Widget` existed; both are
            // for the shared-widgets board, never for the agent.
            // Receipts and pay-stops belong to the paid lane (wired in a later lane).
            Kind::Claim | Kind::Widget | Kind::Receipt | Kind::PayStop => Vec::new(),

            #[cfg(feature = "swarm-leases")]
            Kind::Offer => self.on_offer(env, inf, now_ms),
            #[cfg(feature = "swarm-leases")]
            Kind::Bid => self.on_bid(env, now_ms),
            #[cfg(feature = "swarm-leases")]
            Kind::Assign => self.on_assign(env, inf, now_ms),
            #[cfg(feature = "swarm-leases")]
            Kind::Ack | Kind::Reject => match &env.payload {
                Payload::Renew { task_id, attempt } => {
                    // A holder renews its own lease; a task with no pending
                    // offer (direct grant) keeps the single task-keyed lease.
                    let key = match self.pending.get(task_id) {
                        Some(_) => match self.holder_of(task_id, &env.origin) {
                            Some(h) => h.key.clone(),
                            None => return Vec::new(),
                        },
                        None => task_id.clone(),
                    };
                    let Some(lease) = self.lease_plan.live(&key) else {
                        return Vec::new();
                    };
                    if lease.attempt != *attempt {
                        return Vec::new();
                    }
                    if !self.lease_plan.renew(&key, *attempt, now_ms) {
                        return Vec::new();
                    }
                    let expires_ms = self
                        .lease_plan
                        .live(&key)
                        .map(|a| a.expires_ms)
                        .unwrap_or(0);
                    vec![Action::Publish(
                        self.renew_ack_envelope(&env, *attempt, expires_ms, now_ms),
                    )]
                }
                Payload::RenewAck {
                    task_id,
                    attempt,
                    expires_ms, ..
                } => {
                    if let Some(flight) = self.in_flight.iter_mut().find(|f| {
                        f.env.task_id == *task_id
                            && f.lease.as_ref().is_some_and(|l| l.attempt == *attempt)
                    }) {
                        if let Some(lease) = &mut flight.lease {
                            lease.expires_ms = *expires_ms;
                        }
                    }
                    Vec::new()
                }
                // A holder declined or was preempted: its lease is over, so the
                // root re-offers at once instead of waiting for the lease to lapse.
                #[cfg(feature = "swarm-paid")]
                Payload::Reject { attempt, reason } => {
                    self.paid_on_reject(&env, *attempt, *reason, now_ms);
                    Vec::new()
                }
                _ => Vec::new(),
            },

            #[cfg(not(feature = "swarm-leases"))]
            // Lease messages don't exist in the default build; ignore them.
            _ => Vec::new(),
        }
    }

    fn begin(&mut self, env: Envelope, inf: &mut dyn Inference, lease: Option<Lease>) {
        let Some(text) = task_text(&env.payload) else {
            return;
        };
        // No hops left means no decision to make: answer or decline.
        #[cfg(feature = "swarm-leases")]
        let leaf = self.self_is_leaf();
        #[cfg(not(feature = "swarm-leases"))]
        let leaf = false;
        // A documents question runs in this browser, under its owner's policy (docs_remote.rs).
        if let Some(question) = super::docs_remote::strip(&text) {
            self.start_docs(env, lease, question.to_owned());
            return;
        }
        // A file question is answered whole by whoever holds the task.
        let wants_files = super::files::strip(&text).0;
        let borrowed = super::borrow::is_borrowed(&text);
        let job = if env.hops_remaining() == 0 || leaf || wants_files || borrowed {
            Job::Answer
        } else {
            Job::Route
        };
        let prompt = match job {
            Job::Answer => text,
            Job::Route => route_prompt(&text, env.hops_remaining()),
        };
        if job == Job::Answer {
            self.start_answer(env, inf, lease);
        } else {
            inf.start(&env.task_id, job, &prompt);
            self.in_flight.push(InFlight { env, job, lease });
        }
    }

    /// A peer's documents question. It is refused unless its envelope came signed and sealed; otherwise it
    /// is queued for the browser, and `tick` publishes the reply when `pocagiDocs.answerPeer` returns.
    fn start_docs(&mut self, env: Envelope, lease: Option<Lease>, question: String) {
        // Work in flight is keyed by task id, which the sender chose. A second envelope reusing a running
        // task's id (another peer's, or a replay) must not queue, refuse or finish anything under that id: any
        // of those would land on the first asker's task. Drop it silently (security review M2).
        if self.in_flight.iter().any(|f| f.env.task_id == env.task_id) || self.docs_runs.contains_key(&env.task_id) {
            return;
        }
        let attempt = lease.as_ref().map(|l| l.attempt).unwrap_or(0);
        let secure = super::identity::wire::was_secure(&env.msg_id);
        let task_id = env.task_id.clone();
        if let super::docs_remote::Intake::Refused(text) = self.docs.intake(&task_id, &env.origin, secure, &question) {
            self.canned.push((task_id.clone(), Completed::Text(text)));
        }
        self.docs_runs.insert(task_id.clone(), false);
        self.streams.insert((task_id, attempt), StreamAccumulator::new());
        self.in_flight.push(InFlight { env, job: Job::Answer, lease });
    }

    fn start_answer(&mut self, env: Envelope, inf: &mut dyn Inference, lease: Option<Lease>) {
        let attempt = lease.as_ref().map(|l| l.attempt).unwrap_or(0);
        let raw = task_text(&env.payload).unwrap_or_default();
        let (required, question) = super::files::strip(&raw);
        let (prompt, run) = {
            let lib = self.files.borrow();
            let ground = if lib.is_empty() { None } else { lib.ground(question) };
            let all_names = lib.files().iter().map(|f| (f.name.clone(), f.share_name)).collect();
            match ground {
                Some(g) => {
                    let prompt = super::files::grounded_prompt(&g, question);
                    let run = super::files::GroundedRun {
                        passages: g.passages,
                        sources: g.sources,
                        all_names,
                        nothing: false,
                        cap_words: self.quote_cap_words,
                    };
                    (prompt, Some(run))
                }
                None if required => {
                    let run = super::files::GroundedRun {
                        passages: Vec::new(),
                        sources: Vec::new(),
                        all_names,
                        nothing: true,
                        cap_words: self.quote_cap_words,
                    };
                    (String::new(), Some(run))
                }
                None => (question.to_owned(), None),
            }
        };
        self.streams
            .insert((env.task_id.clone(), attempt), StreamAccumulator::new());
        match run {
            Some(run) if run.nothing => {
                self.canned.push((env.task_id.clone(), Completed::Text(String::new())));
                self.grounded_runs.insert(env.task_id.clone(), run);
            }
            Some(run) => {
                self.grounded_runs.insert(env.task_id.clone(), run);
                inf.start(&env.task_id, Job::Answer, &prompt);
            }
            None => inf.start(&env.task_id, Job::Answer, &prompt),
        }
        self.in_flight.push(InFlight {
            env,
            job: Job::Answer,
            lease,
        });
    }

    /// Local token delta: append to the per-task accumulator, expose a
    /// cumulative partial, and forward the delta to the root when this peer is
    /// not the root (so the root can render the worker's progress live).
    fn partial_action(&mut self, task_id: &str, delta: &str, now_ms: u64) -> Vec<Action> {
        if self.grounded_runs.contains_key(task_id) {
            return Vec::new();
        }
        let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == task_id) else {
            return Vec::new();
        };
        let (root_id, origin, attempt, env_for_token, aggregator) = {
            let flight = &self.in_flight[idx];
            if flight.job != Job::Answer {
                return Vec::new();
            }
            // For worker fan-outs the aggregator is the root that delegated
            // this worker, not the immediate parent task origin.
            #[cfg(feature = "swarm-leases")]
            let fanout_origin = self
                .fanouts
                .get(&flight.env.root_id)
                .map(|f| f.origin.clone());
            #[cfg(not(feature = "swarm-leases"))]
            let fanout_origin: Option<PeerId> = None;
            let aggregator = fanout_origin.unwrap_or_else(|| flight.env.origin.clone());
            (
                flight.env.root_id.clone(),
                flight.env.origin.clone(),
                flight.lease.as_ref().map(|l| l.attempt).unwrap_or(0),
                flight.env.clone(),
                aggregator,
            )
        };
        let key = (task_id.to_owned(), attempt);
        let (cumulative, seq) = self.streams.entry(key).or_default().append(delta);
        let mut actions = vec![Action::Partial {
            root_id: root_id.clone(),
            task_id: task_id.to_owned(),
            by: origin.clone(),
            text: cumulative,
        }];
        if aggregator != self.peer_id {
            // A paid channel meters its stream: a chunk goes out only while the
            // buyer's receipts keep up (see `paid_hold`).
            #[cfg(feature = "swarm-paid")]
            if self.paid_hold(task_id, seq, delta, now_ms, &mut actions) {
                return actions;
            }
            self.links.record_sent(
                &(task_id.to_owned(), attempt),
                &aggregator,
                seq,
                delta.to_owned(),
                false,
                now_ms,
            );
            actions.push(Action::Publish(self.token_envelope(
                &env_for_token,
                &aggregator,
                attempt,
                seq,
                delta.to_owned(),
                false,
            )));
        }
        actions
    }

    /// When a generation finishes, emit one final token for non-root workers
    /// so the aggregator's stream reaches the final text. The authoritative
    /// Result still follows.
    fn final_token_action(&mut self, task_id: &str, now_ms: u64) -> Vec<Action> {
        let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == task_id) else {
            return Vec::new();
        };
        let (aggregator, attempt, env_for_token, seq) = {
            let flight = &self.in_flight[idx];
            if flight.job != Job::Answer {
                return Vec::new();
            }
            #[cfg(feature = "swarm-leases")]
            let fanout_origin = self
                .fanouts
                .get(&flight.env.root_id)
                .map(|f| f.origin.clone());
            #[cfg(not(feature = "swarm-leases"))]
            let fanout_origin: Option<PeerId> = None;
            let aggregator = fanout_origin.unwrap_or_else(|| flight.env.origin.clone());
            let attempt = flight.lease.as_ref().map(|l| l.attempt).unwrap_or(0);
            let stream = self.streams.get(&(task_id.to_owned(), attempt));
            let seq = match stream {
                Some(stream) if !stream.text().is_empty() => stream.seq(),
                _ => return Vec::new(),
            };
            (aggregator, attempt, flight.env.clone(), seq)
        };
        if aggregator == self.peer_id {
            return Vec::new();
        }
        self.links.record_sent(
            &(task_id.to_owned(), attempt),
            &aggregator,
            seq,
            String::new(),
            true,
            now_ms,
        );
        vec![Action::Publish(self.token_envelope(
            &env_for_token,
            &aggregator,
            attempt,
            seq,
            // Empty final delta: the accumulated text is already in the
            // root's stream; this only advances it to the final state.
            String::new(),
            true,
        ))]
    }

    fn token_ack_envelope(&mut self, token: &Envelope, attempt: u32, upto: u64) -> Envelope {
        Envelope {
            msg_id: self.next_id("tack"),
            task_id: token.task_id.clone(),
            root_id: token.root_id.clone(),
            kind: Kind::Ack,
            origin: self.peer_id.clone(),
            target: Some(token.origin.clone()),
            hops: 0,
            max_hops: token.max_hops,
            deadline: token.deadline,
            path: token.path.clone(),
            payload: Payload::Ack {
                attempt,
                upto: Some(upto),
            },
        }
    }

    /// Cumulative token ack from the root: free acked batches, and resend the
    /// oldest one at once when a repeated ack reveals a gap.
    fn on_token_ack(&mut self, env: &Envelope, now_ms: u64) -> Vec<Action> {
        let Payload::Ack {
            attempt,
            upto: Some(upto),
        } = &env.payload
        else {
            return Vec::new();
        };
        let key = (env.task_id.clone(), *attempt);
        match self.links.on_ack(&key, *upto, now_ms) {
            Some((target, items)) => self.resend_actions(&key, &target, items),
            None => Vec::new(),
        }
    }

    /// Resend token batches whose ack timed out; also discard receiver state
    /// that went silent.
    fn tick_token_resends(&mut self, now_ms: u64) -> Vec<Action> {
        self.links.gc(&mut self.streams, now_ms);
        let mut actions = Vec::new();
        for (key, target, items) in self.links.due(now_ms) {
            actions.extend(self.resend_actions(&key, &target, items));
        }
        actions
    }

    fn resend_actions(
        &mut self,
        key: &(TaskId, u32),
        target: &str,
        items: Vec<super::stream::Resend>,
    ) -> Vec<Action> {
        let Some(env) = self
            .in_flight
            .iter()
            .find(|f| f.env.task_id == key.0)
            .map(|f| f.env.clone())
        else {
            self.links.drop_sender(key);
            return Vec::new();
        };
        items
            .into_iter()
            .map(|r| {
                Action::Publish(self.token_envelope(&env, target, key.1, r.seq, r.text, r.is_final))
            })
            .collect()
    }

    fn token_envelope(
        &mut self,
        env: &Envelope,
        target: &str,
        attempt: u32,
        seq: u64,
        delta: String,
        is_final: bool,
    ) -> Envelope {
        Envelope {
            msg_id: self.next_id("tok"),
            task_id: env.task_id.clone(),
            root_id: env.root_id.clone(),
            kind: Kind::Token,
            origin: self.peer_id.clone(),
            target: Some(target.to_owned()),
            hops: 0,
            max_hops: env.max_hops,
            deadline: env.deadline,
            path: env.path.clone(),
            payload: Payload::Token {
                attempt,
                seq,
                text: delta,
                is_final,
            },
        }
    }

    /// Periodic work: gossip, expiry, deferred claims, finished generations.
    pub fn tick(&mut self, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let mut actions = Vec::new();

        #[cfg(feature = "swarm-leases")]
        actions.extend(self.tick_leases(now_ms));
        #[cfg(feature = "swarm-leases")]
        actions.extend(self.tick_renewals(now_ms));

        actions.extend(self.tick_token_resends(now_ms));
        #[cfg(feature = "swarm-paid")]
        actions.extend(self.tick_paid(inf, now_ms));

        let due = self
            .last_hello_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= HELLO_INTERVAL_MS);
        if due {
            self.last_hello_ms = Some(now_ms);
            actions.push(Action::Publish(self.hello(inf)));
        }
        self.peers.expire(now_ms);

        // Deferred claims whose backoff elapsed.
        let ready: Vec<Envelope> = {
            let (due, waiting) = std::mem::take(&mut self.deferred)
                .into_iter()
                .partition::<Vec<_>, _>(|(at, _)| *at <= now_ms);
            self.deferred = waiting;
            due.into_iter().map(|(_, e)| e).collect()
        };
        for env in ready {
            if self.closed_roots.contains(&env.root_id) || env.is_expired(now_ms) {
                continue;
            }
            self.begin(env, inf, None);
        }

        // Roots that ran out of time.
        let expired: Vec<(TaskId, CloseReason)> = self
            .roots
            .iter_mut()
            .filter(|r| !self.closed_roots.contains(&r.root_id))
            .filter_map(|r| {
                let deadline = r.deadline_hint;
                r.expire(deadline, now_ms)
                    .map(|reason| (r.root_id.clone(), reason))
            })
            .collect();
        for (root_id, reason) in expired {
            // If any children already answered, expose them before the
            // expiry close instead of throwing the completed work away.
            #[cfg(feature = "swarm-leases")]
            {
                if let Some(rf) = self.root_fanouts.get(&root_id) {
                    if let Some(partial) = rf.partial() {
                        actions.push(Action::Show {
                            root_id: root_id.clone(),
                            task_id: root_id.clone(),
                            by: self.peer_id.clone(),
                            text: format!("(partial: {partial})"),
                        });
                    }
                }
                self.root_fanouts.remove(&root_id);
            }
            // Whatever voters did answer still get a vote (1 or 2 results).
            actions.extend(self.merged_actions(&root_id, &root_id.clone()));
            self.closed_roots.insert(root_id.clone());
            actions.push(Action::Publish(self.close_envelope(&root_id, reason)));
            actions.push(Action::Closed { root_id, reason });
        }

        for (task_id, text, real) in self.docs.drive() {
            self.docs_runs.insert(task_id.clone(), real);
            self.canned.push((task_id, Completed::Text(text)));
        }
        let mut events: Vec<(TaskId, InferenceEvent)> = std::mem::take(&mut self.canned)
            .into_iter()
            .map(|(t, c)| (t, InferenceEvent::Done(c)))
            .collect();
        events.extend(inf.poll_events());
        for (task_id, event) in events {
            match event {
                InferenceEvent::Token { delta } => {
                    actions.extend(self.partial_action(&task_id, &delta, now_ms));
                }
                InferenceEvent::Done(outcome) => {
                    // A paid stream finishes only once its held chunks are out.
                    #[cfg(feature = "swarm-paid")]
                    let outcome = match self.paid_defer_done(&task_id, outcome) {
                        Ok(()) => continue,
                        Err(outcome) => outcome,
                    };
                    // Send a final token so a root that has been collecting
                    // deltas can finalize even if the Result is delayed.
                    actions.extend(self.final_token_action(&task_id, now_ms));
                    actions.extend(self.finish(&task_id, outcome, inf, now_ms));
                }
            }
        }
        actions
    }

    fn finish(
        &mut self,
        task_id: &str,
        outcome: Completed,
        inf: &mut dyn Inference,
        now_ms: u64,
    ) -> Vec<Action> {
        #[cfg(feature = "swarm-paid")]
        let used_chars = match &outcome {
            Completed::Text(t) => t.chars().count(),
            Completed::Failed(_) => 0,
        };
        #[cfg_attr(not(feature = "swarm-paid"), allow(unused_mut))]
        let mut out = self.finish_core(task_id, outcome, inf, now_ms);
        #[cfg(feature = "swarm-paid")]
        out.extend(self.paid_after_finish(task_id, used_chars, inf, now_ms));
        out
    }

    fn finish_core(
        &mut self,
        task_id: &str,
        outcome: Completed,
        inf: &mut dyn Inference,
        now_ms: u64,
    ) -> Vec<Action> {
        let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == task_id) else {
            return Vec::new();
        };
        let InFlight { env, job, lease } = self.in_flight.remove(idx);
        let attempt = lease.as_ref().map(|l| l.attempt).unwrap_or(0);
        self.streams.remove(&(env.task_id.clone(), attempt));
        // The Result that follows is authoritative; stop resending partials.
        self.links.drop_sender(&(env.task_id.clone(), attempt));
        let run = self.grounded_runs.remove(&env.task_id);
        let docs_real = self.docs_runs.remove(&env.task_id);

        if self.closed_roots.contains(&env.root_id) {
            self.docs.forget(&env.task_id);
            return Vec::new();
        }

        let text = match outcome {
            Completed::Text(text) => text,
            // A failed generation still has to produce something, or the
            // originator waits out the full deadline for no reason.
            Completed::Failed(err) => {
                return vec![Action::Publish(self.result_envelope(
                    &env,
                    format!("error: {err}"),
                    attempt,
                ))];
            }
        };

        if job == Job::Answer {
            if let Some(real) = docs_real {
                // A documents reply is already final (policy applied in the browser); only its flag is added.
                let mut result = self.result_envelope(&env, text, attempt);
                if let Payload::Result { grounded: g, .. } = &mut result.payload {
                    *g = real;
                }
                return vec![Action::Publish(result)];
            }
            let (text, grounded) = match &run {
                Some(run) => super::files::finish_answer(run, &text),
                None => (text, false),
            };
            if grounded {
                self.grounded_answers += 1;
            }
            let mut result = self.result_envelope(&env, text, attempt);
            if let Payload::Result { grounded: g, .. } = &mut result.payload {
                *g = grounded;
            }
            return vec![Action::Publish(result)];
        }

        let is_root = self.roots.iter().any(|r| r.root_id == env.root_id);
        if job == Job::Route && is_root {
            #[cfg(feature = "swarm-leases")]
            {
                let decision = parse_decision(&text, env.hops_remaining(), DEFAULT_MAX_FANOUT);
                if matches!(decision, Decision::Answer) {
                    // Answer-only root: fall back to offering the whole task.
                    let root_text = task_text(&env.payload).unwrap_or_default();
                    if let Some(actions) =
                        self.offer_work(&env.root_id, &env.root_id, &root_text, now_ms)
                    {
                        return actions;
                    }
                }
            }
            #[cfg(not(feature = "swarm-leases"))]
            {
                self.answer_locally(env, inf, lease.clone());
                return Vec::new();
            }
        }

        match parse_decision(&text, env.hops_remaining(), DEFAULT_MAX_FANOUT) {
            Decision::Answer => {
                // The routing reply is not an answer, so run the real generation
                // now. Nothing is published until that finishes.
                self.answer_locally(env, inf, lease.clone());
                Vec::new()
            }
            Decision::Split(subtasks) => {
                let is_root = self.roots.iter().any(|r| r.root_id == env.root_id);
                if !is_root {
                    #[cfg(feature = "swarm-leases")]
                    {
                        // A worker may fan out, but it must own the children
                        // and aggregate their results before replying upward.
                        // Pick a delegate that is neither the original root
                        // nor this worker; with no such peer, answer locally.
                        let delegate = self
                            .peers
                            .sorted()
                            .iter()
                            .map(|p| p.peer_id.clone())
                            .find(|p| *p != env.origin && *p != self.peer_id);
                        let Some(delegate) = delegate else {
                            self.answer_locally(env, inf, lease.clone());
                            return Vec::new();
                        };

                        let attempt = lease.as_ref().map(|l| l.attempt).unwrap_or(1);
                        let mut actions = Vec::new();
                        let mut children = Vec::new();
                        for instruction in &subtasks {
                            let msg_id = self.next_id("m");
                            let task_id = self.next_id("t");
                            let mut sub = derive_subtask(
                                &env,
                                &self.peer_id,
                                msg_id,
                                task_id.clone(),
                                instruction.clone(),
                            );
                            // Address the child at the delegate so the root
                            // does not also execute it and bounce it back.
                            sub.target = Some(delegate.clone());
                            children.push(task_id.clone());
                            actions.push(Action::Publish(sub));
                        }
                        self.fanouts.insert(
                            env.root_id.clone(),
                            Fanout {
                                root_id: env.root_id.clone(),
                                parent_task: env.task_id.clone(),
                                origin: env.origin.clone(),
                                children,
                                results: Vec::new(),
                                attempt,
                            },
                        );
                        actions.push(Action::Show {
                            root_id: env.root_id.clone(),
                            task_id: env.task_id.clone(),
                            by: self.peer_id.clone(),
                            text: format!("(delegated to {delegate} at t={now_ms})"),
                        });
                        return actions;
                    }
                    #[cfg(not(feature = "swarm-leases"))]
                    {
                        self.answer_locally(env, inf, lease.clone());
                        return Vec::new();
                    }
                }
                let budget_ok = self
                    .roots
                    .iter_mut()
                    .find(|r| r.root_id == env.root_id)
                    .is_none_or(|r| r.try_spawn(subtasks.len()));

                if !budget_ok {
                    // Out of budget: stop delegating and answer it here instead.
                    self.answer_locally(env, inf, lease.clone());
                    return Vec::new();
                }

                #[cfg(feature = "swarm-leases")]
                {
                    // Root-side fan-out: the root owns the children, targets
                    // each one at a worker, and aggregates all results before
                    // closing.
                    let delegates: Vec<PeerId> = self
                        .peers
                        .sorted()
                        .iter()
                        .map(|p| p.peer_id.clone())
                        .filter(|p| *p != self.peer_id)
                        .collect();
                    if delegates.is_empty() {
                        self.answer_locally(env, inf, lease.clone());
                        return Vec::new();
                    }
                    let mut out = Vec::with_capacity(subtasks.len() + 1);
                    let mut children = Vec::new();
                    let root_text = task_text(&env.payload).unwrap_or_default();
                    // Pack shared context once; each child references the same
                    // "root" fragment and adds only its own instruction.
                    let base_fragments = vec![Fragment::new("root", root_text.clone())];
                    for (i, instruction) in subtasks.iter().enumerate() {
                        let msg_id = self.next_id("m");
                        let task_id = self.next_id("t");
                        let target = delegates[i % delegates.len()].clone();
                        // Per-peer budget from Hello; fall back to the default
                        // when a peer did not advertise one (older build).
                        let budget = self
                            .peers
                            .get(&target)
                            .filter(|p| p.max_ctx > 0)
                            .map(|p| (p.max_ctx as usize).min(context::DEFAULT_BUDGET_CHARS))
                            .unwrap_or(context::DEFAULT_BUDGET_CHARS);
                        let mut fragments = base_fragments.clone();
                        fragments.push(Fragment::new("child", instruction.clone()));
                        let assembled = context::assemble(
                            "You are a worker in a swarm. Complete the task using the context.",
                            instruction,
                            &fragments,
                            budget,
                        );
                        let mut sub = derive_subtask(
                            &env,
                            &self.peer_id,
                            msg_id,
                            task_id.clone(),
                            assembled.prompt,
                        );
                        sub.target = Some(target.clone());
                        children.push(task_id.clone());
                        out.push(Action::Publish(sub));
                    }
                    self.root_fanouts.insert(
                        env.root_id.clone(),
                        RootFanout {
                            root_id: env.root_id.clone(),
                            children,
                            results: Vec::new(),
                        },
                    );
                    out.push(Action::Show {
                        root_id: env.root_id.clone(),
                        task_id: env.task_id.clone(),
                        by: self.peer_id.clone(),
                        text: format!("(fan-out to {} at t={now_ms})", delegates.join(", ")),
                    });
                    out
                }
                #[cfg(not(feature = "swarm-leases"))]
                {
                    let mut out = Vec::with_capacity(subtasks.len() + 1);
                    for instruction in &subtasks {
                        let msg_id = self.next_id("m");
                        let task_id = self.next_id("t");
                        out.push(Action::Publish(derive_subtask(
                            &env,
                            &self.peer_id,
                            msg_id,
                            task_id,
                            instruction.clone(),
                        )));
                    }
                    out.push(Action::Show {
                        root_id: env.root_id.clone(),
                        task_id: env.task_id.clone(),
                        by: self.peer_id.clone(),
                        text: format!("(delegated at t={now_ms})"),
                    });
                    out
                }
            }
        }
    }

    /// Start a plain answer generation for a task the router chose to keep.
    pub fn answer_locally(&mut self, env: Envelope, inf: &mut dyn Inference, lease: Option<Lease>) {
        let mut env = env;
        env.kind = Kind::Task;
        if task_text(&env.payload).is_some() {
            self.start_answer(env, inf, lease);
        }
    }

    fn result_envelope(&mut self, env: &Envelope, text: String, attempt: u32) -> Envelope {
        let msg_id = self.next_id("m");
        Envelope {
            msg_id,
            task_id: env.task_id.clone(),
            root_id: env.root_id.clone(),
            kind: Kind::Result,
            origin: self.peer_id.clone(),
            target: Some(env.origin.clone()),
            hops: env.hops,
            max_hops: env.max_hops,
            deadline: env.deadline,
            path: env.path.clone(),
            payload: Payload::Result {
                text,
                by: self.peer_id.clone(),
                partial: false,
                attempt,
                grounded: false,
            },
        }
    }
}

/// Test/demo hook: lower the root quorum so a single responder can close a
/// root. Production keeps the default quorum of two.
pub fn set_lease_ms(agent: &mut Agent, lease_ms: u64) {
    agent.lease_ms = lease_ms;
}

pub fn set_root_quorum(agent: &mut Agent, quorum: usize) {
    if let Some(root) = agent.roots.last_mut() {
        root.set_quorum(quorum);
    }
}

/// Two-queue scheduling core for the paid lane (pure, no I/O, no clock).
///
/// Rules: Priority is always dequeued first; with two or more slots one is
/// reserved for Priority (Free may hold at most `slots - 1`); with one slot an
/// arriving Priority job preempts a running Free job at the next token-batch
/// boundary, at most once per Free task (after that it cannot be starved);
/// Priority is never preempted. Wiring into the live agent is lane B1b.
#[cfg(feature = "swarm-paid")]
#[allow(dead_code)]
pub(crate) mod lanes {
    use super::super::billing::{TokenBuckets, FREE_MAX_TOKENS, PRIORITY_MAX_TOKENS};
    use super::super::proto::{Lane, RejectReason};
    use std::collections::{HashSet, VecDeque};

    pub const LANE_SLOTS_DEFAULT: usize = 1;
    pub const FREE_QUEUE_CAP: usize = 16;
    pub const PRIORITY_QUEUE_CAP: usize = 32;
    /// Preempted task ids remembered (so a re-submitted attempt is not preempted again).
    pub const MAX_PREEMPT_MEMORY: usize = 256;

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Running {
        pub id: String,
        pub lane: Lane,
        pub preemptible: bool,
    }

    /// A Free job was stopped at a batch boundary and a Priority job took its slot.
    /// The caller sends the victim `Reject { Busy }` plus `Result { partial: true }`;
    /// the root supersedes it as attempt + 1 (existing `grant_with_lease` behaviour).
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Preemption {
        pub victim: String,
        pub started: String,
    }

    pub struct LaneQueues {
        slots: usize,
        free: VecDeque<String>,
        priority: VecDeque<String>,
        running: Vec<Running>,
        preempted: VecDeque<String>,
        preempted_set: HashSet<String>,
    }

    /// Token cap for a request: the buyer's ask, bounded by the lane cap
    /// (`None` = lane default).
    pub fn max_tokens_for(lane: Lane, requested: Option<u32>) -> u32 {
        let cap = match lane {
            Lane::Free => FREE_MAX_TOKENS,
            Lane::Priority => PRIORITY_MAX_TOKENS,
        };
        requested.map_or(cap, |r| r.clamp(1, cap))
    }

    /// Free admission: reserve `min(max_tokens, FREE_MAX_TOKENS)` from the
    /// peer's bucket. `Err(RateLimited)` when it is empty. Returns the reservation.
    pub fn admit_free(buckets: &mut TokenBuckets, peer: &str, requested: Option<u32>, now_ms: u64) -> Result<u32, RejectReason> {
        let n = max_tokens_for(Lane::Free, requested);
        if buckets.take(peer, n, now_ms) {
            Ok(n)
        } else {
            Err(RejectReason::RateLimited)
        }
    }

    /// On Result: refund the unused part of the reservation.
    pub fn settle_free(buckets: &mut TokenBuckets, peer: &str, reserved: u32, used: u32, now_ms: u64) {
        buckets.refund(peer, reserved.saturating_sub(used), now_ms);
    }

    impl LaneQueues {
        pub fn new(slots: usize) -> Self {
            Self {
                slots: slots.max(1),
                free: VecDeque::new(),
                priority: VecDeque::new(),
                running: Vec::new(),
                preempted: VecDeque::new(),
                preempted_set: HashSet::new(),
            }
        }

        /// Most Free jobs that may run at once.
        pub fn free_cap(&self) -> usize {
            if self.slots >= 2 {
                self.slots - 1
            } else {
                1
            }
        }

        pub fn running(&self) -> &[Running] {
            &self.running
        }

        pub fn queued(&self, lane: Lane) -> usize {
            match lane {
                Lane::Free => self.free.len(),
                Lane::Priority => self.priority.len(),
            }
        }

        fn known(&self, id: &str) -> bool {
            self.running.iter().any(|r| r.id == id) || self.free.iter().any(|j| j == id) || self.priority.iter().any(|j| j == id)
        }

        /// Queue a job. Over-cap queues answer `PriorityFull` or `Busy`.
        /// A duplicate id is accepted without effect (idempotent).
        pub fn submit(&mut self, id: &str, lane: Lane) -> Result<(), RejectReason> {
            if self.known(id) {
                return Ok(());
            }
            match lane {
                Lane::Priority if self.priority.len() >= PRIORITY_QUEUE_CAP => Err(RejectReason::PriorityFull),
                Lane::Free if self.free.len() >= FREE_QUEUE_CAP => Err(RejectReason::Busy),
                Lane::Priority => {
                    self.priority.push_back(id.to_owned());
                    Ok(())
                }
                Lane::Free => {
                    self.free.push_back(id.to_owned());
                    Ok(())
                }
            }
        }

        fn was_preempted(&self, id: &str) -> bool {
            self.preempted_set.contains(id)
        }

        fn start(&mut self, id: String, lane: Lane) -> Running {
            let preemptible = lane == Lane::Free && !self.was_preempted(&id);
            let r = Running { id, lane, preemptible };
            self.running.push(r.clone());
            r
        }

        /// Fill free slots, Priority first. Returns the jobs started.
        pub fn schedule(&mut self) -> Vec<Running> {
            let mut started = Vec::new();
            while self.running.len() < self.slots {
                if let Some(id) = self.priority.pop_front() {
                    started.push(self.start(id, Lane::Priority));
                    continue;
                }
                let free_running = self.running.iter().filter(|r| r.lane == Lane::Free).count();
                if free_running < self.free_cap() {
                    if let Some(id) = self.free.pop_front() {
                        started.push(self.start(id, Lane::Free));
                        continue;
                    }
                }
                break;
            }
            started
        }

        /// Call at each token-batch boundary. When a Priority job waits with no
        /// slot free and a running Free job has not been preempted before,
        /// that Free job is stopped and the Priority job takes its slot.
        pub fn at_batch_boundary(&mut self) -> Option<Preemption> {
            if self.priority.is_empty() || self.running.len() < self.slots {
                return None;
            }
            let i = self.running.iter().position(|r| r.lane == Lane::Free && r.preemptible)?;
            let victim = self.running.remove(i).id;
            self.preempted_set.insert(victim.clone());
            self.preempted.push_back(victim.clone());
            while self.preempted.len() > MAX_PREEMPT_MEMORY {
                if let Some(old) = self.preempted.pop_front() {
                    self.preempted_set.remove(&old);
                }
            }
            let next = self.priority.pop_front()?;
            let started = self.start(next, Lane::Priority).id;
            Some(Preemption { victim, started })
        }

        /// A job ended (or was cancelled): free its slot / drop it from a queue.
        pub fn finish(&mut self, id: &str) {
            self.running.retain(|r| r.id != id);
            self.free.retain(|j| j != id);
            self.priority.retain(|j| j != id);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn ids(r: &[Running]) -> Vec<&str> {
            r.iter().map(|r| r.id.as_str()).collect()
        }

        #[test]
        fn priority_preempts_running_free_at_batch_boundary() {
            let mut q = LaneQueues::new(1);
            q.submit("f1", Lane::Free).unwrap();
            assert_eq!(ids(&q.schedule()), ["f1"]);
            q.submit("p1", Lane::Priority).unwrap();
            assert!(q.schedule().is_empty(), "no slot until the boundary");
            let p = q.at_batch_boundary().expect("preempts");
            assert_eq!(p, Preemption { victim: "f1".into(), started: "p1".into() });
            assert_eq!(ids(q.running()), ["p1"]);
        }

        #[test]
        fn preempted_free_task_not_preempted_twice() {
            let mut q = LaneQueues::new(1);
            q.submit("f1", Lane::Free).unwrap();
            q.schedule();
            q.submit("p1", Lane::Priority).unwrap();
            assert!(q.at_batch_boundary().is_some());
            q.finish("p1");
            // The root supersedes the victim: same task re-submitted.
            q.submit("f1", Lane::Free).unwrap();
            let s = q.schedule();
            assert_eq!(ids(&s), ["f1"]);
            assert!(!s[0].preemptible);
            q.submit("p2", Lane::Priority).unwrap();
            assert_eq!(q.at_batch_boundary(), None, "second preemption refused");
            assert_eq!(ids(q.running()), ["f1"]);
            q.finish("f1");
            assert_eq!(ids(&q.schedule()), ["p2"]);
        }

        #[test]
        fn priority_is_never_preempted_and_goes_first() {
            let mut q = LaneQueues::new(1);
            q.submit("p1", Lane::Priority).unwrap();
            q.submit("f1", Lane::Free).unwrap();
            assert_eq!(ids(&q.schedule()), ["p1"]);
            q.submit("p2", Lane::Priority).unwrap();
            assert_eq!(q.at_batch_boundary(), None);
            q.finish("p1");
            assert_eq!(ids(&q.schedule()), ["p2"], "Priority dequeued before older Free");
        }

        #[test]
        fn reserved_slot_blocks_free_when_two_slots() {
            let mut q = LaneQueues::new(2);
            q.submit("f1", Lane::Free).unwrap();
            q.submit("f2", Lane::Free).unwrap();
            assert_eq!(ids(&q.schedule()), ["f1"], "second slot is reserved");
            q.submit("p1", Lane::Priority).unwrap();
            assert_eq!(ids(&q.schedule()), ["p1"]);
            assert_eq!(q.at_batch_boundary(), None, "no preemption needed or possible");
        }

        #[test]
        fn queues_are_capped_with_the_right_reject_reason() {
            let mut q = LaneQueues::new(1);
            for i in 0..FREE_QUEUE_CAP {
                q.submit(&format!("f{i}"), Lane::Free).unwrap();
            }
            assert_eq!(q.submit("fx", Lane::Free), Err(RejectReason::Busy));
            for i in 0..PRIORITY_QUEUE_CAP {
                q.submit(&format!("p{i}"), Lane::Priority).unwrap();
            }
            assert_eq!(q.submit("px", Lane::Priority), Err(RejectReason::PriorityFull));
            assert_eq!(q.submit("p0", Lane::Priority), Ok(()), "duplicate is idempotent");
        }

        #[test]
        fn lane_token_caps() {
            assert_eq!(max_tokens_for(Lane::Free, None), 256);
            assert_eq!(max_tokens_for(Lane::Free, Some(10_000)), 256);
            assert_eq!(max_tokens_for(Lane::Priority, None), 2048);
            assert_eq!(max_tokens_for(Lane::Priority, Some(100)), 100);
        }

        #[test]
        fn free_admission_reserves_and_refunds() {
            let mut b = TokenBuckets::default();
            assert_eq!(admit_free(&mut b, "p", None, 0), Ok(256));
            assert_eq!(admit_free(&mut b, "p", None, 0), Ok(256));
            assert_eq!(admit_free(&mut b, "p", None, 0), Err(RejectReason::RateLimited));
            settle_free(&mut b, "p", 256, 100, 0);
            assert_eq!(admit_free(&mut b, "p", Some(156), 0), Ok(156));
            assert_eq!(admit_free(&mut b, "other", None, 0), Ok(256), "buckets are per peer");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::swarm::files;

    /// Model that returns scripted text, one entry per `start`.
    #[derive(Default)]
    struct ScriptedModel {
        script: Vec<String>,
        started: Vec<(TaskId, Job, String)>,
        finished: Vec<(TaskId, Completed)>,
        ready: bool,
        load: f32,
        /// Advertised speed; 0 means the default of 10 tok/s.
        speed: f32,
    }

    impl ScriptedModel {
        fn ready(script: Vec<&str>) -> Self {
            Self {
                script: script.into_iter().map(ToOwned::to_owned).collect(),
                ready: true,
                ..Default::default()
            }
        }
    }

    impl Inference for ScriptedModel {
        fn start(&mut self, task_id: &str, job: Job, prompt: &str) {
            self.started
                .push((task_id.to_owned(), job, prompt.to_owned()));
            let text = if self.script.is_empty() {
                "ok".to_owned()
            } else {
                self.script.remove(0)
            };
            self.finished
                .push((task_id.to_owned(), Completed::Text(text)));
        }

        fn poll(&mut self) -> Vec<(TaskId, Completed)> {
            std::mem::take(&mut self.finished)
        }

        fn load(&self) -> f32 {
            self.load
        }

        fn is_ready(&self) -> bool {
            self.ready
        }

        fn tok_per_s(&self) -> f32 {
            if self.speed > 0.0 { self.speed } else { 10.0 }
        }
    }

    fn incoming_task(origin: &str, target: Option<&str>, hops: u8) -> Envelope {
        Envelope {
            msg_id: format!("m-{origin}-{hops}"),
            task_id: "t-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Task,
            origin: origin.into(),
            target: target.map(ToOwned::to_owned),
            hops,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: 100_000,
            path: vec![origin.into()],
            payload: Payload::Opine {
                topic: "explain wasm".into(),
            },
        }
    }

    #[test]
    fn seen_ids_stay_bounded_under_sustained_gossip() {
        // Unique hello ids are required for peer liveness, so this set would
        // otherwise grow by one entry per peer every 5s, forever.
        let mut seen = SeenMsgs::default();
        for i in 0..(SeenMsgs::CAPACITY * 4) {
            seen.insert(format!("m-{i}"));
        }
        assert!(
            seen.len() <= SeenMsgs::CAPACITY,
            "seen ids must stay bounded, found {}",
            seen.len()
        );
    }

    #[test]
    fn a_recent_duplicate_is_still_suppressed() {
        let mut seen = SeenMsgs::default();
        assert!(seen.insert("a".into()), "first sighting is new");
        assert!(
            !seen.insert("a".into()),
            "an immediate repeat is a duplicate"
        );
    }

    #[test]
    fn eviction_drops_the_oldest_first() {
        let mut seen = SeenMsgs::default();
        seen.insert("oldest".into());
        for i in 0..SeenMsgs::CAPACITY {
            seen.insert(format!("m-{i}"));
        }
        assert!(
            seen.insert("oldest".into()),
            "the oldest id is evicted first, so it reads as new again"
        );
    }

    #[test]
    fn hello_is_gossiped_on_the_first_tick() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let actions = agent.tick(&mut model, 0);
        assert!(matches!(
            actions.first(),
            Some(Action::Publish(e)) if e.kind == Kind::Hello
        ));
    }

    #[test]
    fn every_hello_carries_a_fresh_msg_id() {
        // Inbound envelopes are de-duplicated on msg_id. A constant Hello id
        // means only the first one from a peer is ever processed, last_seen_ms
        // never advances, and healthy peers silently go stale then vanish.
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);

        let hello_id = |actions: &[Action]| {
            actions.iter().find_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Hello => Some(e.msg_id.clone()),
                _ => None,
            })
        };

        let first = hello_id(&agent.tick(&mut model, 0)).expect("hello on first tick");
        let second =
            hello_id(&agent.tick(&mut model, HELLO_INTERVAL_MS)).expect("hello after interval");
        assert_ne!(first, second, "a repeated id is dropped as a duplicate");
    }

    #[test]
    fn a_later_hello_refreshes_a_peer_rather_than_being_deduplicated() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);

        let hello = |msg_id: &str| Envelope {
            msg_id: msg_id.into(),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: "them".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: "them".into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: 1.0,
                max_ctx: 8192, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        };

        agent.on_envelope(hello("them-hello1"), &mut model, 0, 0.0);
        agent.on_envelope(hello("them-hello2"), &mut model, 60_000, 0.0);

        let peer = agent.peers.get("them").expect("peer known");
        assert!(
            !peer.is_stale(60_000),
            "the second hello must refresh last_seen, not be discarded"
        );
    }

    #[test]
    fn duplicate_envelopes_are_ignored() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let env = incoming_task("them", Some("me"), 0);
        agent.on_envelope(env.clone(), &mut model, 0, 0.0);
        let before = agent.in_flight().len();
        agent.on_envelope(env, &mut model, 0, 0.0);
        assert_eq!(
            agent.in_flight().len(),
            before,
            "second copy must not re-run"
        );
    }

    #[test]
    fn addressed_task_starts_immediately() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![r#"{"action":"answer"}"#]);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 0, 0.0);
        assert_eq!(agent.in_flight().len(), 1, "no backoff for @addressed work");
    }

    #[test]
    fn unaddressed_task_waits_for_backoff() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![r#"{"action":"answer"}"#]);
        agent.on_envelope(incoming_task("them", None, 0), &mut model, 0, 0.0);
        assert_eq!(agent.in_flight().len(), 0, "deferred, not started");
        agent.tick(&mut model, 5_000);
        assert_eq!(agent.in_flight().len(), 1, "started once backoff elapsed");
    }

    #[test]
    fn close_abandons_queued_and_running_work_for_that_root() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![r#"{"action":"answer"}"#]);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 0, 0.0);
        assert_eq!(agent.in_flight().len(), 1);

        let close = Envelope {
            msg_id: "c1".into(),
            task_id: "r-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Close,
            origin: "them".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Close {
                reason: CloseReason::Quorum,
            },
        };
        agent.on_envelope(close, &mut model, 1, 0.0);
        assert!(agent.in_flight().is_empty(), "running work cancelled");
    }

    #[test]
    fn task_for_a_closed_root_is_never_started() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let close = Envelope {
            msg_id: "c1".into(),
            task_id: "r-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Close,
            origin: "them".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Close {
                reason: CloseReason::Quorum,
            },
        };
        agent.on_envelope(close, &mut model, 0, 0.0);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 1, 0.0);
        assert!(
            agent.in_flight().is_empty(),
            "late task for closed root ignored"
        );
    }

    fn close_from(origin: &str) -> Envelope {
        Envelope {
            msg_id: format!("c-{origin}"),
            task_id: "r-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Close,
            origin: origin.into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Close {
                reason: CloseReason::Cancelled,
            },
        }
    }

    #[test]
    fn close_from_a_peer_that_does_not_own_the_root_is_ignored() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![r#"{"action":"answer"}"#]);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 0, 0.0);
        assert_eq!(agent.in_flight().len(), 1);

        let out = agent.on_envelope(close_from("stranger"), &mut model, 1, 0.0);
        assert!(out.is_empty(), "no Closed action for a stranger's close");
        assert_eq!(agent.in_flight().len(), 1, "work keeps running");
        assert_eq!(agent.foreign_closes_dropped(), 1);

        agent.on_envelope(close_from("them"), &mut model, 2, 0.0);
        assert!(agent.in_flight().is_empty(), "the owner can still close it");
    }

    #[test]
    fn early_close_from_a_stranger_does_not_block_the_task() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![r#"{"action":"answer"}"#]);
        agent.on_envelope(close_from("stranger"), &mut model, 0, 0.0);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 1, 0.0);
        assert_eq!(agent.in_flight().len(), 1, "task still runs");
        assert_eq!(agent.foreign_closes_dropped(), 1);
    }

    #[test]
    fn nobody_else_can_close_my_own_root() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        agent.submit("q".into(), None, 0);
        let root_id = agent.roots.last().expect("root").root_id.clone();
        let mut model = ScriptedModel::ready(vec![]);
        let mut close = close_from("stranger");
        close.root_id = root_id.clone();
        close.task_id = root_id;
        let out = agent.on_envelope(close, &mut model, 1, 0.0);
        assert!(out.is_empty());
        assert_eq!(agent.foreign_closes_dropped(), 1);
    }

    #[test]
    fn answer_stream_emits_partial_then_a_single_final() {
        #[derive(Clone)]
        struct StreamingModel {
            queue: std::collections::VecDeque<(TaskId, InferenceEvent)>,
        }

        impl Inference for StreamingModel {
            fn start(&mut self, task_id: &str, _job: Job, _prompt: &str) {
                for delta in ["Hel", "lo", "!"] {
                    self.queue.push_back((
                        task_id.to_owned(),
                        InferenceEvent::Token {
                            delta: delta.to_owned(),
                        },
                    ));
                }
                self.queue.push_back((
                    task_id.to_owned(),
                    InferenceEvent::Done(Completed::Text("Hello!".to_owned())),
                ));
            }

            fn poll(&mut self) -> Vec<(TaskId, Completed)> {
                Vec::new()
            }

            fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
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

        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = StreamingModel {
            queue: Default::default(),
        };
        agent.on_envelope(
            incoming_task("them", Some("me"), DEFAULT_MAX_HOPS),
            &mut model,
            0,
            0.0,
        );

        let mut partials = Vec::new();
        let mut results = Vec::new();
        for tick in 0..10 {
            for action in agent.tick(&mut model, tick as u64 + 1) {
                match action {
                    Action::Partial { task_id, text, .. } => partials.push((task_id, text)),
                    Action::Publish(env) if env.kind == Kind::Result => {
                        if let Payload::Result { text, .. } = env.payload {
                            results.push(text);
                        }
                    }
                    _ => {}
                }
            }
        }

        assert_eq!(
            partials,
            vec![
                ("t-remote".into(), "Hel".into()),
                ("t-remote".into(), "Hello".into()),
                ("t-remote".into(), "Hello!".into()),
            ],
            "partials should be cumulative and in order"
        );
        assert_eq!(
            results,
            vec!["Hello!".to_owned()],
            "final result must arrive once"
        );
    }

    #[test]
    fn incoming_tokens_dedupe_reorder_and_emit_cumulative_partials() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let token = |seq: u64, text: &str, done: bool| Envelope {
            msg_id: format!("tok-{seq}"),
            task_id: "t-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Token,
            origin: "them".into(),
            target: Some("me".into()),
            hops: 1,
            max_hops: DEFAULT_MAX_HOPS,
            deadline: 100_000,
            path: vec!["them".into()],
            payload: Payload::Token {
                attempt: 1,
                seq,
                text: text.into(),
                is_final: done,
            },
        };

        let mut partials = Vec::new();
        for action in agent.on_envelope(token(2, "!", true), &mut model, 1, 0.0) {
            if let Action::Partial { text, .. } = action {
                partials.push(text);
            }
        }
        assert!(partials.is_empty(), "gap must buffer the final chunk");
        for action in agent.on_envelope(token(0, "Hel", false), &mut model, 2, 0.0) {
            if let Action::Partial { text, .. } = action {
                partials.push(text);
            }
        }
        for action in agent.on_envelope(token(1, "lo", false), &mut model, 3, 0.0) {
            if let Action::Partial { text, .. } = action {
                partials.push(text);
            }
        }
        let before = partials.len();
        for action in agent.on_envelope(token(0, "Hel", false), &mut model, 4, 0.0) {
            if let Action::Partial { text, .. } = action {
                partials.push(text);
            }
        }
        assert_eq!(partials.len(), before, "duplicate seq must not re-render");
        assert_eq!(
            partials,
            vec!["Hel".to_owned(), "Hello!".to_owned()],
            "the gap is never shown; the buffered tail appears once it fills"
        );
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_fanout_partial_returns_completed_children_only() {
        let rf = RootFanout {
            root_id: "r".into(),
            children: vec!["t1".into(), "t2".into(), "t3".into()],
            results: vec![("t1".into(), "one".into()), ("t3".into(), "three".into())],
        };
        assert_eq!(rf.partial(), Some("one | three".to_owned()));
        let empty = RootFanout {
            root_id: "r".into(),
            children: vec!["t1".into()],
            results: Vec::new(),
        };
        assert_eq!(empty.partial(), None);
    }

    #[test]
    fn non_root_streams_tokens_to_the_root_and_the_root_renders_them() {
        #[derive(Clone)]
        struct StreamingModel {
            queue: std::collections::VecDeque<(TaskId, InferenceEvent)>,
        }

        impl Inference for StreamingModel {
            fn start(&mut self, task_id: &str, _job: Job, _prompt: &str) {
                for delta in ["Hel", "lo", "!"] {
                    self.queue.push_back((
                        task_id.to_owned(),
                        InferenceEvent::Token {
                            delta: delta.to_owned(),
                        },
                    ));
                }
                self.queue.push_back((
                    task_id.to_owned(),
                    InferenceEvent::Done(Completed::Text("Hello!".to_owned())),
                ));
            }

            fn poll(&mut self) -> Vec<(TaskId, Completed)> {
                Vec::new()
            }

            fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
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

        let mut worker = Agent::new("w".into(), "worker".into(), "qwen".into());
        let mut model = StreamingModel {
            queue: Default::default(),
        };
        // Hops exhausted -> this peer answers directly.
        worker.on_envelope(incoming_task("root", Some("w"), 0), &mut model, 0, 0.0);
        let mut forwarded = Vec::new();
        for tick in 0..10 {
            for action in worker.tick(&mut model, tick as u64 + 1) {
                if let Action::Publish(env) = action {
                    if env.kind == Kind::Token {
                        forwarded.push(env);
                    }
                }
            }
        }
        assert!(!forwarded.is_empty(), "worker must forward tokens to root");
        assert!(
            forwarded
                .iter()
                .all(|t| t.target.as_deref() == Some("root"))
        );

        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut root_model = ScriptedModel::ready(vec![]);
        let mut partials = Vec::new();
        for token in forwarded {
            for action in root.on_envelope(token, &mut root_model, 10, 0.0) {
                if let Action::Partial { text, .. } = action {
                    partials.push(text);
                }
            }
        }
        assert_eq!(
            partials,
            vec!["Hel".to_owned(), "Hello".to_owned(), "Hello!".to_owned()]
        );
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_fanout_receives_stream_partials_from_workers() {
        #[derive(Clone)]
        struct StreamingModel {
            queue: std::collections::VecDeque<(TaskId, InferenceEvent)>,
        }

        impl Inference for StreamingModel {
            fn start(&mut self, task_id: &str, _job: Job, _prompt: &str) {
                for delta in ["a", "b"] {
                    self.queue.push_back((
                        task_id.to_owned(),
                        InferenceEvent::Token {
                            delta: delta.to_owned(),
                        },
                    ));
                }
                self.queue.push_back((
                    task_id.to_owned(),
                    InferenceEvent::Done(Completed::Text("ab".to_owned())),
                ));
            }

            fn poll(&mut self) -> Vec<(TaskId, Completed)> {
                Vec::new()
            }

            fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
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

        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        root.set_plan_first(true);
        let hello = |id: &str| Envelope {
            msg_id: format!("{id}-hello"),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: id.into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: id.into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: 1.0,
                max_ctx: 8192, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        };
        let mut root_model =
            ScriptedModel::ready(vec![r#"{"action":"split","subtasks":["a","b"]}"#.into()]);
        root.on_envelope(hello("w1"), &mut root_model, 0, 0.0);
        root.on_envelope(hello("w2"), &mut root_model, 0, 0.0);
        root.submit("root task".into(), None, 0);
        let mut children = Vec::new();
        for tick in 0..10 {
            for action in root.tick(&mut root_model, tick as u64 + 1) {
                if let Action::Publish(env) = action {
                    if env.kind == Kind::Task {
                        children.push(env);
                    }
                }
            }
            if children.len() == 2 {
                break;
            }
        }
        assert_eq!(children.len(), 2, "root published no children");

        let mut partials = Vec::new();
        for child in &children {
            let mut worker = Agent::new(
                child.target.clone().unwrap(),
                "worker".into(),
                "qwen".into(),
            );
            let mut model = StreamingModel {
                queue: Default::default(),
            };
            worker.on_envelope(child.clone(), &mut model, 0, 0.0);
            let mut tokens = Vec::new();
            for tick in 0..10 {
                for action in worker.tick(&mut model, tick as u64 + 1) {
                    if let Action::Publish(env) = action {
                        if env.kind == Kind::Token {
                            tokens.push(env);
                        }
                    }
                }
            }
            assert!(!tokens.is_empty(), "worker must forward tokens");
            for token in tokens {
                for action in root.on_envelope(token, &mut root_model, 20, 0.0) {
                    if let Action::Partial { text, .. } = action {
                        partials.push(text);
                    }
                }
            }
        }
        assert_eq!(partials.len(), 4, "each worker streams a, then ab");
        assert_eq!(partials.iter().filter(|p| *p == "ab").count(), 2);
    }

    #[test]
    fn exhausted_hops_skip_the_routing_step_entirely() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec!["the answer".into()]);
        // hops == max_hops, so nothing left to delegate.
        agent.on_envelope(
            incoming_task("them", Some("me"), DEFAULT_MAX_HOPS),
            &mut model,
            0,
            0.0,
        );
        assert_eq!(model.started[0].1, Job::Answer, "must not ask it to split");
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_split_publishes_bounded_subtasks_that_extend_the_path() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![
            r#"{"action":"split","subtasks":["a","b","c","d"]}"#.into(),
        ]);
        // Register a peer so the root has a delegate for its fan-out.
        let hello = Envelope {
            msg_id: "them-hello".into(),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: "them".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: "them".into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: 1.0,
                max_ctx: 8192, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        };
        agent.on_envelope(hello, &mut model, 0, 0.0);
        // Register the root so the agent is allowed to fan out.
        let submitted = agent.submit("root".into(), None, 0);
        let root_id = submitted
            .iter()
            .find_map(|a| match a {
                Action::Publish(e) => Some(e.root_id.clone()),
                _ => None,
            })
            .expect("root publish");
        let mut task = incoming_task("them", Some("me"), 0);
        task.root_id = root_id.clone();
        task.task_id = format!("{root_id}-child");
        task.path = vec!["them".into()];
        agent.on_envelope(task, &mut model, 0, 0.0);
        let actions = agent.tick(&mut model, 1);

        let subs: Vec<&Envelope> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Task => Some(e),
                _ => None,
            })
            .collect();

        assert_eq!(subs.len(), DEFAULT_MAX_FANOUT, "fan-out capped");
        for sub in subs {
            assert_eq!(sub.hops, 1, "one hop deeper");
            assert!(
                sub.path.contains(&"me".to_owned()),
                "path records this peer"
            );
            assert_eq!(sub.deadline, 100_000, "deadline not extended by delegation");
            assert_eq!(sub.root_id, root_id);
        }
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_plan_first_splits_and_aggregates() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        agent.set_plan_first(true);
        let mut model =
            ScriptedModel::ready(vec![r#"{"action":"split","subtasks":["a","b"]}"#.into()]);
        let hello = Envelope {
            msg_id: "them-hello".into(),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: "them".into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: "them".into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: 1.0,
                max_ctx: 8192, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        };
        agent.on_envelope(hello, &mut model, 0, 0.0);

        let submitted = agent.submit("split test".into(), None, 0);
        assert!(
            submitted.is_empty(),
            "root plans locally instead of offering"
        );
        let mut actions = Vec::new();
        let mut subs: Vec<Envelope> = Vec::new();
        for tick in 0..10 {
            actions.extend(agent.tick(&mut model, 1 + tick as u64));
            subs = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Publish(e) if e.kind == Kind::Task => Some(e.clone()),
                    _ => None,
                })
                .collect();
            if !subs.is_empty() {
                break;
            }
        }
        assert_eq!(subs.len(), 2, "root split into two children");
        assert!(subs.iter().all(|s| s.target.as_deref() == Some("them")));

        let mut all_out: Vec<Action> = Vec::new();
        for (i, sub) in subs.iter().enumerate() {
            let res = Envelope {
                msg_id: format!("res-{i}"),
                task_id: sub.task_id.clone(),
                root_id: sub.root_id.clone(),
                kind: Kind::Result,
                origin: "them".into(),
                target: Some("me".into()),
                hops: 1,
                max_hops: sub.max_hops,
                deadline: sub.deadline,
                path: vec!["them".into()],
                payload: Payload::Result { grounded: false,
                    text: format!("answer {i}"),
                    by: "them".into(),
                    partial: false,
                    attempt: 1,
                },
            };
            all_out.extend(agent.on_envelope(res, &mut model, 10u64 + i as u64, 0.0));
        }
        assert!(
            all_out.iter().any(|a| matches!(a, Action::Closed { .. })),
            "root closes after all children answer"
        );
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_fanout_uses_per_peer_budgets() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        agent.set_plan_first(true);
        let hello = |id: &str, max_ctx: u32| Envelope {
            msg_id: format!("{id}-hello").into(),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: id.into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: id.into(),
                model_id: "qwen".into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: 1.0,
                max_ctx, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        };
        let mut model =
            ScriptedModel::ready(vec![r#"{"action":"split","subtasks":["a","b"]}"#.into()]);
        agent.on_envelope(hello("low", 120), &mut model, 0, 0.0);
        agent.on_envelope(hello("high", 5000), &mut model, 0, 0.0);
        let submitted = agent.submit("root context".into(), None, 0);
        assert!(submitted.is_empty());
        let mut subs: Vec<Envelope> = Vec::new();
        for tick in 0..10 {
            let actions = agent.tick(&mut model, 1 + tick as u64);
            subs = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Publish(e) if e.kind == Kind::Task => Some(e.clone()),
                    _ => None,
                })
                .collect();
            if !subs.is_empty() {
                break;
            }
        }
        assert_eq!(subs.len(), 2);
        for sub in &subs {
            let budget = match sub.target.as_deref() {
                Some("low") => 120usize,
                Some("high") => 4096usize,
                _ => panic!("unexpected target"),
            };
            let text = match &sub.payload {
                Payload::Opine { topic } => topic.clone(),
                _ => String::new(),
            };
            assert!(
                text.chars().count() <= budget,
                "child {:?} exceeds its peer budget",
                sub.target
            );
            assert!(text.contains("Template: swarm-prompt/1"));
            if sub.target.as_deref() == Some("high") {
                assert!(text.contains("root context"));
            }
        }
    }

    #[test]
    fn non_root_worker_answers_instead_of_reopening_the_root() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![
            r#"{"action":"split","subtasks":["a","b"]}"#.into(),
            "the answer".into(),
        ]);
        // A worker that was delegated the root must not republish subtasks
        // under the same root (that loops back to the root/peers). Stage 1:
        // it answers locally until root-side aggregation exists.
        let routed = agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 0, 0.0);
        let ticked = agent.tick(&mut model, 1);
        let publishes = ticked
            .iter()
            .filter(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Task))
            .count();
        assert_eq!(
            publishes, 0,
            "splitting a delegated root publishes no subtasks"
        );
        assert_eq!(model.started.len(), 2, "route then answer");
        assert_eq!(model.started[1].1, Job::Answer);
        let _ = routed;
    }

    #[test]
    fn originator_closes_the_root_on_quorum() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let actions = agent.submit("hello".into(), None, 0);
        let Action::Publish(task) = &actions[0] else {
            panic!("expected a task");
        };
        let root_id = task.root_id.clone();
        let task_id = task.task_id.clone();

        let result = |by: &str, n: u8| Envelope {
            msg_id: format!("res-{n}"),
            task_id: task_id.clone(),
            root_id: root_id.clone(),
            kind: Kind::Result,
            origin: by.into(),
            target: Some("me".into()),
            hops: 1,
            max_hops: 3,
            deadline: 100_000,
            path: vec![],
            payload: Payload::Result { grounded: false,
                text: format!("answer {n}"),
                by: by.into(),
                partial: false,
                attempt: 0,
            },
        };

        let first = agent.on_envelope(result("p1", 1), &mut model, 1, 0.0);
        assert!(!first.iter().any(|a| matches!(a, Action::Closed { .. })));

        let second = agent.on_envelope(result("p2", 2), &mut model, 2, 0.0);
        assert!(
            !second.iter().any(|a| matches!(a, Action::Closed { .. })),
            "two voters are below the default quorum of three"
        );
        let second = agent.on_envelope(result("p3", 3), &mut model, 3, 0.0);
        assert!(
            second.iter().any(|a| matches!(
                a,
                Action::Closed {
                    reason: CloseReason::Quorum,
                    ..
                }
            )),
            "third distinct peer reaches quorum"
        );
        assert!(
            second.iter().any(|a| matches!(
                a,
                Action::Publish(e) if e.kind == Kind::Close
            )),
            "and the close is gossiped so peers stop working"
        );
    }

    // ---- voting -----------------------------------------------------------

    const W_A: &str = r#"[{"type":"section","children":[{"type":"text","text":"Rust is fast"},{"type":"button","label":"Go"}]}]"#;
    const W_A2: &str = r#"[{"type":"section","children":[{"type":"text","text":"Rust is very fast"},{"type":"button","label":"Go"}]}]"#;
    const W_B: &str = r#"[{"type":"slider","label":"Speed"}]"#;

    fn vote_result(root: &str, task: &str, by: &str, text: &str) -> Envelope {
        Envelope {
            msg_id: format!("res-{by}-{task}"),
            task_id: task.into(),
            root_id: root.into(),
            kind: Kind::Result,
            origin: by.into(),
            target: Some("me".into()),
            hops: 1,
            max_hops: 3,
            deadline: 1_000_000,
            path: vec![],
            payload: Payload::Result { grounded: false,
                text: text.into(),
                by: by.into(),
                partial: false,
                attempt: 0,
            },
        }
    }

    fn submitted_root(target: Option<&str>) -> (Agent, ScriptedModel, String, String) {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let model = ScriptedModel::ready(vec![]);
        let actions = agent.submit("hello".into(), target.map(ToOwned::to_owned), 0);
        let Action::Publish(task) = &actions[0] else {
            panic!("expected a task");
        };
        let (r, t) = (task.root_id.clone(), task.task_id.clone());
        (agent, model, r, t)
    }

    fn shown(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Show { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// (reply, agreement, voters) of the `Merged` action, if any.
    fn merged_of(actions: &[Action]) -> Option<(String, String, usize)> {
        actions.iter().find_map(|a| match a {
            Action::Merged {
                reply,
                agreement,
                voters,
                ..
            } => Some((reply.clone(), agreement.clone(), *voters)),
            _ => None,
        })
    }

    #[test]
    fn root_with_three_peers_closes_with_the_medoid_and_3_of_3() {
        let (mut agent, mut model, root, task) = submitted_root(None);
        for (i, (by, text)) in [("p1", W_A), ("p2", W_A2), ("p3", W_A)].iter().enumerate() {
            let out = agent.on_envelope(vote_result(&root, &task, by, text), &mut model, 1, 0.0);
            if i < 2 {
                assert!(!out.iter().any(|a| matches!(a, Action::Closed { .. })));
            } else {
                assert!(out.iter().any(|a| matches!(
                    a,
                    Action::Closed { reason: CloseReason::Quorum, .. }
                )));
                let (reply, agreement, voters) = merged_of(&out).expect("merged");
                assert_eq!((agreement.as_str(), voters), ("3/3 agree", 3));
                assert_eq!(reply, W_A, "medoid reply");
                assert!(!shown(&out).iter().any(|l| l.starts_with("(vote:")), "no vote line");
            }
        }
        let m = agent.merged(&root).expect("merge recorded");
        assert_eq!((m.agree, m.voters), (3, 3));
    }

    #[test]
    fn root_with_a_dissenter_reports_2_of_3() {
        let (mut agent, mut model, root, task) = submitted_root(None);
        agent.on_envelope(vote_result(&root, &task, "p1", W_B), &mut model, 1, 0.0);
        agent.on_envelope(vote_result(&root, &task, "p2", W_A), &mut model, 1, 0.0);
        let out = agent.on_envelope(vote_result(&root, &task, "p3", W_A2), &mut model, 1, 0.0);
        let (reply, agreement, voters) = merged_of(&out).expect("merged");
        assert_eq!((agreement.as_str(), voters), ("2/3 agree", 3));
        assert_eq!(reply, W_A);
        assert!(agent.merged(&root).is_some_and(|m| !m.is_tie()));
    }

    #[test]
    fn root_with_two_peers_still_closes_at_the_deadline() {
        let (mut agent, mut model, root, task) = submitted_root(None);
        agent.on_envelope(vote_result(&root, &task, "p1", "Paris is the capital"), &mut model, 1, 0.0);
        let out = agent.on_envelope(
            vote_result(&root, &task, "p2", "The capital is Paris"),
            &mut model,
            2,
            0.0,
        );
        assert!(!out.iter().any(|a| matches!(a, Action::Closed { .. })));
        assert!(agent.tick(&mut model, DEFAULT_DEADLINE_MS - 1).iter().all(
            |a| !matches!(a, Action::Closed { .. })
        ));
        let out = agent.tick(&mut model, DEFAULT_DEADLINE_MS);
        assert!(out.iter().any(|a| matches!(
            a,
            Action::Closed { reason: CloseReason::Expired, .. }
        )));
        assert_eq!(merged_of(&out).map(|m| m.1), Some("2/2 agree".to_owned()));
        assert_eq!(agent.merged(&root).map(|m| m.voters), Some(2));
        // No double close afterwards.
        assert!(!agent
            .tick(&mut model, DEFAULT_DEADLINE_MS + 10)
            .iter()
            .any(|a| matches!(a, Action::Closed { .. })));
    }

    #[test]
    fn addressed_root_closes_when_its_only_voter_answers() {
        let (mut agent, mut model, root, task) = submitted_root(Some("p1"));
        let out = agent.on_envelope(vote_result(&root, &task, "p1", "solo"), &mut model, 1, 0.0);
        assert!(out.iter().any(|a| matches!(
            a,
            Action::Closed { reason: CloseReason::Quorum, .. }
        )));
        let (reply, agreement, _) = merged_of(&out).expect("merged");
        assert_eq!((reply.as_str(), agreement.as_str()), ("solo", "1/1 agree"));
    }

    #[test]
    fn root_with_no_result_closes_empty_at_the_deadline() {
        let (mut agent, mut model, root, _task) = submitted_root(None);
        let out = agent.tick(&mut model, DEFAULT_DEADLINE_MS);
        assert!(out.iter().any(|a| matches!(a, Action::Closed { .. })));
        assert!(shown(&out).is_empty());
        assert!(agent.merged(&root).is_none());
    }

    #[test]
    fn results_from_other_peoples_roots_are_shown_but_not_tracked() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let foreign = Envelope {
            msg_id: "res-x".into(),
            task_id: "t-x".into(),
            root_id: "r-not-mine".into(),
            kind: Kind::Result,
            origin: "p1".into(),
            target: None,
            hops: 0,
            max_hops: 3,
            deadline: 100_000,
            path: vec![],
            payload: Payload::Result { grounded: false,
                text: "hi".into(),
                by: "p1".into(),
                partial: false,
                attempt: 0,
            },
        };
        let actions = agent.on_envelope(foreign, &mut model, 0, 0.0);
        assert!(actions.iter().any(|a| matches!(a, Action::Show { .. })));
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Closed { .. })),
            "only the root owner may close it"
        );
    }

    #[test]
    fn failed_generation_still_reports_back() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        agent.on_envelope(
            incoming_task("them", Some("me"), DEFAULT_MAX_HOPS),
            &mut model,
            0,
            0.0,
        );
        model.finished = vec![("t-remote".into(), Completed::Failed("oom".into()))];
        let actions = agent.tick(&mut model, 1);
        let published: Vec<&Envelope> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Result => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(published.len(), 1, "failure must not leave origin waiting");
    }

    #[test]
    fn busy_peer_declines_unaddressed_work_with_a_reason() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        model.load = 0.99;
        agent.on_envelope(incoming_task("them", None, 0), &mut model, 0, 0.0);
        assert_eq!(agent.declines.last().map(|d| d.1), Some(Decline::Busy));
    }

    #[cfg(feature = "swarm-leases")]
    struct LeaseNode {
        agent: Agent,
        model: ScriptedModel,
        /// A dead node neither ticks nor receives anything.
        dead: bool,
    }

    #[cfg(feature = "swarm-leases")]
    impl LeaseNode {
        fn new(id: &str, script: Vec<&str>) -> Self {
            Self {
                agent: Agent::new(id.to_owned(), id.to_owned(), "qwen".into()),
                model: ScriptedModel::ready(script),
                dead: false,
            }
        }
    }

    #[cfg(feature = "swarm-leases")]
    fn deliver_leases(
        nodes: &mut [LeaseNode],
        now: u64,
        actions: Vec<Action>,
        skip_assign_to: Option<&str>,
    ) {
        let mut queue: std::collections::VecDeque<Action> = actions.into();
        while let Some(action) = queue.pop_front() {
            let Action::Publish(env) = action else {
                continue;
            };
            if skip_assign_to
                .is_some_and(|peer| env.kind == Kind::Assign && env.target.as_deref() == Some(peer))
            {
                continue;
            }
            for node in nodes.iter_mut() {
                if node.dead || node.agent.peer_id == env.origin {
                    continue;
                }
                if let Some(target) = &env.target {
                    if target != &node.agent.peer_id {
                        continue;
                    }
                }
                let out = node
                    .agent
                    .on_envelope(env.clone(), &mut node.model, now, 0.0);
                queue.extend(out);
            }
        }
    }

    #[cfg(feature = "swarm-leases")]
    #[cfg(feature = "swarm-leases")]
    fn lease_swarm_with_lease(
        lease_ms: u64,
        skip_assign: Option<&str>,
    ) -> (Vec<LeaseNode>, String) {
        let mut nodes = vec![
            LeaseNode::new("root", vec![]),
            LeaseNode::new("p1", vec![r#"{"action":"answer"}"#, "p1 answer"]),
            LeaseNode::new("p2", vec![r#"{"action":"answer"}"#, "p2 answer"]),
        ];
        for node in &mut nodes {
            set_lease_ms(&mut node.agent, lease_ms);
        }

        let mut actions = Vec::new();
        for node in &mut nodes {
            actions.extend(node.agent.tick(&mut node.model, 0));
        }
        deliver_leases(&mut nodes, 0, actions, None);

        let actions = nodes[0].agent.submit("what is wasm?".into(), None, 100);
        let task_id = actions
            .iter()
            .find_map(|a| match a {
                Action::Publish(env) if env.kind == Kind::Offer => Some(env.task_id.clone()),
                _ => None,
            })
            .expect("offer");
        nodes[0]
            .agent
            .roots
            .last_mut()
            .expect("root tracker")
            .set_quorum(1);
        deliver_leases(&mut nodes, 100, actions, skip_assign);
        (nodes, task_id)
    }

    #[cfg(feature = "swarm-leases")]
    fn lease_swarm(skip_assign: Option<&str>) -> (Vec<LeaseNode>, String) {
        lease_swarm_with_lease(super::super::leases::DEFAULT_LEASE_MS, skip_assign)
    }

    #[cfg(feature = "swarm-leases")]
    fn settle_leases(nodes: &mut [LeaseNode], mut now: u64) {
        for _ in 0..20 {
            let mut actions = Vec::new();
            for node in nodes.iter_mut().filter(|n| !n.dead) {
                actions.extend(node.agent.tick(&mut node.model, now));
            }
            let was_empty = actions.is_empty();
            let in_flight: usize = nodes.iter().map(|n| n.agent.in_flight().len()).sum();
            deliver_leases(nodes, now, actions, None);
            let after: usize = nodes.iter().map(|n| n.agent.in_flight().len()).sum();
            if after == 0 && (was_empty || in_flight == 0) {
                return;
            }
            now += 1;
        }
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn root_extends_assignment_on_worker_heartbeat() {
        use super::super::leases::{Offer, Task};

        let mut root = Agent::new("root".into(), "root".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        root.lease_plan.add_offer(Offer {
            peer: "p1".into(),
            model: "qwen".into(),
            load: 0.0,
            tok_per_s: 10.0,
            max_ctx: 8192,
            ..Default::default()
        });
        let granted = root
            .lease_plan
            .grant_with_lease(
                &Task {
                    id: "t1".into(),
                    prompt_tokens: 10,
                },
                1,
                60_000,
                0,
            )
            .unwrap();
        assert_eq!(granted.expires_ms, 60_000);

        let renew = Envelope {
            msg_id: "rn1".into(),
            task_id: "t1".into(),
            root_id: "r1".into(),
            kind: Kind::Ack,
            origin: "p1".into(),
            target: Some("root".into()),
            hops: 1,
            max_hops: 1,
            deadline: u64::MAX,
            path: vec!["p1".into()],
            payload: Payload::Renew {
                task_id: "t1".into(),
                attempt: 1,
            },
        };
        let actions = root.on_envelope(renew, &mut model, 10_000, 0.0);
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::Publish(env)
                if matches!(&env.payload, Payload::RenewAck { expires_ms, .. } if *expires_ms == 70_000)
        )));
        assert_eq!(root.lease_plan.live("t1").unwrap().expires_ms, 70_000);

        // A stale attempt must not extend the live lease.
        let stale = Envelope {
            msg_id: "rn2".into(),
            task_id: "t1".into(),
            root_id: "r1".into(),
            kind: Kind::Ack,
            origin: "p1".into(),
            target: Some("root".into()),
            hops: 1,
            max_hops: 1,
            deadline: u64::MAX,
            path: vec!["p1".into()],
            payload: Payload::Renew {
                task_id: "t1".into(),
                attempt: 2,
            },
        };
        let actions = root.on_envelope(stale, &mut model, 11_000, 0.0);
        assert!(actions.is_empty(), "stale heartbeat must be ignored");
        assert_eq!(root.lease_plan.live("t1").unwrap().expires_ms, 70_000);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn worker_renews_lease_and_applies_the_new_expiry() {
        let mut worker = Agent::new("p1".into(), "p1".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let env = incoming_task("root", Some("p1"), 0);
        worker.in_flight.push(InFlight {
            env,
            job: Job::Answer,
            lease: Some(Lease {
                attempt: 2,
                peer: "p1".into(),
                expires_ms: 10_000,
            }),
        });

        let actions = worker.tick(&mut model, 9_000);
        let renews: Vec<Envelope> = actions
            .into_iter()
            .filter_map(|a| match a {
                Action::Publish(env) if matches!(env.payload, Payload::Renew { .. }) => Some(env),
                _ => None,
            })
            .collect();
        assert_eq!(renews.len(), 1, "one heartbeat due before expiry");
        assert_eq!(renews[0].task_id, "t-remote");
        assert_eq!(renews[0].target.as_deref(), Some("root"));
        assert!(matches!(
            renews[0].payload,
            Payload::Renew { attempt: 2, .. }
        ));

        let ack = Envelope {
            msg_id: "ra1".into(),
            task_id: "t-remote".into(),
            root_id: "r-remote".into(),
            kind: Kind::Ack,
            origin: "root".into(),
            target: Some("p1".into()),
            hops: 1,
            max_hops: 1,
            deadline: u64::MAX,
            path: vec!["root".into()],
            payload: Payload::RenewAck {
                task_id: "t-remote".into(),
                attempt: 2,
                expires_ms: 20_000, voucher: None,
            },
        };
        assert!(worker.on_envelope(ack, &mut model, 9_100, 0.0).is_empty());
        let actions = worker.tick(&mut model, 12_000);
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                Action::Publish(env) if matches!(env.payload, Payload::Renew { .. })
            )),
            "renewed lease must not heartbeat again early"
        );
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn a_team_room_peer_bids_only_while_lending() {
        use super::super::proto::RoomCaps;
        let offer = |id: &str| Envelope {
            msg_id: id.into(),
            task_id: format!("t-{id}"),
            root_id: format!("t-{id}"),
            kind: Kind::Offer,
            origin: "root".into(),
            target: None,
            hops: 0,
            max_hops: 2,
            deadline: 60_000,
            path: vec!["root".into()],
            payload: Payload::Offer {
                text: "hi".into(),
                caps: vec![Cap::Answer],
                max_ctx: 8192,
                deadline: 60_000,
                attempt: 1,
                lane: super::super::proto::Lane::Free,
                max_price_per_1k: None,
                max_tokens: None,
                rail: None,
            },
        };
        let accepts = |agent: &mut Agent, id: &str| {
            let mut model = ScriptedModel::ready(vec!["x"]);
            agent.on_envelope(offer(id), &mut model, 1_000, 0.0).iter().any(|a| {
                matches!(a, Action::Publish(e) if matches!(&e.payload, Payload::Bid { accept: true, .. }))
            })
        };
        let mut a = Agent::new("p1".into(), "p1".into(), "m".into());
        assert!(a.is_lending(), "outside a team room a peer answers anyone, as before");
        assert!(accepts(&mut a, "o1"));
        a.set_room_caps(Some(RoomCaps { webgpu: true, lending: false, tier: String::new() }));
        assert!(!a.is_lending());
        assert!(!accepts(&mut a, "o2"), "lending off: decline");
        a.set_room_caps(Some(RoomCaps { webgpu: true, lending: true, tier: "Instant".into() }));
        assert!(accepts(&mut a, "o3"), "lending on: bid");
        // The advertisement rides in Hello and is read back from the peer table.
        let mut model = ScriptedModel::ready(vec![]);
        let hello = a.hello(&model);
        let mut table = PeerTable::default();
        table.observe(&hello, 0);
        assert_eq!(table.room_caps("p1").map(|c| (c.webgpu, c.lending, c.tier.as_str())), Some((true, true, "Instant")));
        a.set_room_caps(None);
        table.observe(&a.hello(&model), 1);
        assert_eq!(table.room_caps("p1"), None);
        let _ = &mut model;
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn offer_bid_assign_runs_the_task_and_records_the_attempt() {
        let (mut nodes, task_id) = lease_swarm(None);
        assert!(!nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()));

        settle_leases(&mut nodes, 200);

        assert!(
            nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()),
            "root should close on the leased result"
        );
        assert!(
            nodes[1].agent.in_flight().is_empty(),
            "assigned peer should be idle after finishing"
        );
        assert_eq!(
            nodes[1].model.started.len(),
            2,
            "peer should route then answer, not just answer"
        );
        assert_eq!(
            nodes[2].model.started.len(),
            0,
            "a bidding peer that was not assigned should not run"
        );
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn expired_lease_reassigns_within_the_short_lease_window() {
        let (mut nodes, task_id) = lease_swarm_with_lease(3_000, None);
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 1);

        // p1 was assigned but never ran; its 3 s lease expires at 3 100 ms. The
        // root must re-offer attempt 2 without it, with no hand-tuning.
        let root_actions = tick_node(&mut nodes[0], 4_000);
        deliver_leases(&mut nodes, 4_000, root_actions, None);

        assert_eq!(
            nodes[0].agent.pending[&task_id].attempt, 2,
            "expired lease must reassign instead of waiting for the deadline"
        );
        assert!(
            nodes[2]
                .agent
                .in_flight()
                .iter()
                .any(|f| f.env.task_id == task_id),
            "p2 should run the reassigned attempt"
        );
        assert!(
            nodes[2]
                .agent
                .in_flight()
                .iter()
                .any(|f| f.env.task_id == task_id
                    && f.lease.as_ref().is_some_and(|l| l.attempt == 2)),
            "p2 should hold attempt 2"
        );
        assert!(
            nodes[1]
                .agent
                .in_flight()
                .iter()
                .all(|f| f.lease.as_ref().is_some_and(|l| l.attempt != 2)),
            "p1 must not hold the reassigned attempt"
        );
    }

    /// Root + peers `(id, tok_per_s)`; peers flagged late stay dead (unknown to
    /// the root) until the test revives them. Returns once the offer has been
    /// delivered at t=100.
    #[cfg(feature = "swarm-leases")]
    fn lease_swarm_speeds(
        lease_ms: u64,
        peers: &[(&str, f32, bool)],
    ) -> (Vec<LeaseNode>, String) {
        let mut nodes = vec![LeaseNode::new("root", vec![])];
        for (id, speed, late) in peers {
            let mut n = LeaseNode::new(
                id,
                vec![r#"{"action":"answer"}"#, "answer", r#"{"action":"answer"}"#, "answer"],
            );
            n.model.speed = *speed;
            n.dead = *late;
            nodes.push(n);
        }
        for node in &mut nodes {
            set_lease_ms(&mut node.agent, lease_ms);
        }
        let mut actions = Vec::new();
        for node in nodes.iter_mut().filter(|n| !n.dead) {
            actions.extend(node.agent.tick(&mut node.model, 0));
        }
        deliver_leases(&mut nodes, 0, actions, None);
        let actions = nodes[0].agent.submit("what is wasm?".into(), None, 100);
        let task_id = actions
            .iter()
            .find_map(|a| match a {
                Action::Publish(env) if env.kind == Kind::Offer => Some(env.task_id.clone()),
                _ => None,
            })
            .expect("offer");
        nodes[0]
            .agent
            .roots
            .last_mut()
            .expect("root tracker")
            .set_quorum(1);
        deliver_leases(&mut nodes, 100, actions, None);
        (nodes, task_id)
    }

    #[cfg(feature = "swarm-leases")]
    fn tick_node(n: &mut LeaseNode, now: u64) -> Vec<Action> {
        n.agent.tick(&mut n.model, now)
    }

    #[cfg(feature = "swarm-leases")]
    fn node<'a>(nodes: &'a [LeaseNode], id: &str) -> &'a LeaseNode {
        nodes.iter().find(|n| n.agent.peer_id == id).unwrap()
    }

    #[cfg(feature = "swarm-leases")]
    fn lone_holder_swarm() -> (Vec<LeaseNode>, String) {
        let (mut nodes, task_id) = lease_swarm_speeds(3_000, &[("p1", 10.0, false)]);
        assert_eq!(
            nodes[0].agent.lease_plan.live(&task_id).map(|a| a.peer.clone()),
            Some("p1".to_owned())
        );
        // p1 goes silent holding the lease (expires at t=3100).
        nodes[1].dead = true;
        let out = tick_node(&mut nodes[0], 4_000);
        deliver_leases(&mut nodes, 4_000, out.clone(), None);
        assert!(
            !out.iter().any(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Offer)),
            "the lone expired holder is not re-offered right away"
        );
        (nodes, task_id)
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn lone_expired_holder_that_says_hello_again_is_re_offered() {
        let (mut nodes, task_id) = lone_holder_swarm();
        nodes[1].dead = false;
        let hello = tick_node(&mut nodes[1], 5_000);
        assert!(hello.iter().any(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Hello)));
        deliver_leases(&mut nodes, 5_000, hello, None);
        let out = tick_node(&mut nodes[0], 5_500);
        assert!(
            out.iter().any(|a| matches!(
                a,
                Action::Publish(e) if e.kind == Kind::Offer && e.target.as_deref() == Some("p1")
            )),
            "fresh Hello after the lapse makes the lone holder eligible again"
        );
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 2);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn lone_expired_holder_without_a_fresh_hello_is_not_re_offered() {
        let (mut nodes, task_id) = lone_holder_swarm();
        for now in [5_000, 6_000, 9_000] {
            let out = tick_node(&mut nodes[0], now);
            assert!(!out.iter().any(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Offer)));
        }
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 1);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn expired_holder_with_a_live_alternative_stays_excluded_even_after_hello() {
        let (mut nodes, task_id) =
            lease_swarm_speeds(3_000, &[("p1", 50.0, false), ("p2", 10.0, false)]);
        nodes[1].dead = true;
        let out = tick_node(&mut nodes[0], 4_000);
        // p1 revives and says Hello; p2 already holds attempt 2.
        nodes[1].dead = false;
        let hello = tick_node(&mut nodes[1], 5_000);
        deliver_leases(&mut nodes, 5_000, hello, None);
        let _ = out;
        assert!(nodes[0].agent.pending[&task_id].expired_holders.contains(&"p1".to_owned()));
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn dead_fast_holder_is_never_reassigned_after_expiry() {
        let (mut nodes, task_id) =
            lease_swarm_speeds(3_000, &[("p1", 50.0, false), ("p2", 10.0, false)]);
        assert_eq!(
            nodes[0].agent.lease_plan.live(&task_id).map(|a| a.peer.clone()),
            Some("p1".to_owned()),
            "the fastest bidder takes attempt 1"
        );
        // p1 dies holding the lease; it never renews.
        nodes[1].dead = true;
        let actions = tick_node(&mut nodes[0], 4_000);
        deliver_leases(&mut nodes, 4_000, actions, None);
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 2);
        assert_eq!(
            nodes[0].agent.lease_plan.live(&task_id).map(|a| a.peer.clone()),
            Some("p2".to_owned()),
            "attempt 2 must go to the live peer, not the dead faster one"
        );
        settle_leases(&mut nodes, 4_001);
        assert!(nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()));
        assert_eq!(node(&nodes, "p2").model.started.len(), 2);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn peer_that_joined_after_the_first_offer_gets_the_reassignment() {
        let (mut nodes, task_id) =
            lease_swarm_speeds(3_000, &[("p1", 10.0, false), ("p2", 10.0, true)]);
        assert_eq!(
            nodes[0].agent.lease_plan.live(&task_id).map(|a| a.peer.clone()),
            Some("p1".to_owned())
        );
        assert_eq!(nodes[0].agent.pending[&task_id].offered, vec!["p1".to_owned()]);
        // p2 joins (Hello) after the first offer, then the holder dies.
        nodes[2].dead = false;
        let hello = tick_node(&mut nodes[2], 1_000);
        deliver_leases(&mut nodes, 1_000, hello, None);
        nodes[1].dead = true;
        let actions = tick_node(&mut nodes[0], 4_000);
        assert!(
            actions.iter().any(|a| matches!(
                a,
                Action::Publish(e) if e.kind == Kind::Offer && e.target.as_deref() == Some("p2")
            )),
            "attempt 2 must be offered to the late joiner"
        );
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                Action::Publish(e) if e.kind == Kind::Offer && e.target.as_deref() == Some("p1")
            )),
            "the expired holder must not be re-offered"
        );
        deliver_leases(&mut nodes, 4_000, actions, None);
        assert_eq!(
            nodes[0].agent.lease_plan.live(&task_id).map(|a| a.peer.clone()),
            Some("p2".to_owned())
        );
        settle_leases(&mut nodes, 4_001);
        assert!(nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()));
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn stale_attempt_one_bid_is_ignored_during_attempt_two() {
        let (mut nodes, task_id) =
            lease_swarm_speeds(3_000, &[("p1", 50.0, false), ("p2", 10.0, false)]);
        nodes[1].dead = true;
        // Start attempt 2 but drop the offers so no fresh bid arrives.
        let _ = tick_node(&mut nodes[0], 4_000);
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 2);
        let stale = Envelope {
            msg_id: "stale-bid".into(),
            task_id: task_id.clone(),
            root_id: task_id.clone(),
            kind: Kind::Bid,
            origin: "p2".into(),
            target: Some("root".into()),
            hops: 0,
            max_hops: 3,
            deadline: u64::MAX,
            path: vec!["p2".into()],
            payload: Payload::Bid {
                peer: "p2".into(),
                model_id: "qwen".into(),
                tok_per_s: 999.0,
                load: 0.0,
                max_ctx: 8192,
                accept: true,
                reason: None,
                attempt: 1, lane: crate::apps::swarm::proto::Lane::Free, price_per_1k: None, rail: None,
            },
        };
        let out = {
            let n = &mut nodes[0];
            n.agent.on_envelope(stale, &mut n.model, 4_010, 0.0)
        };
        assert!(out.is_empty(), "a bid for attempt 1 must not assign attempt 2");
        assert!(nodes[0].agent.pending[&task_id].bids.is_empty());
        assert!(nodes[0].agent.pending[&task_id].holders.is_empty());
        assert!(nodes[0].agent.lease_plan.offers().is_empty());
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn no_eligible_peer_waits_instead_of_reoffering_to_the_dead_holder() {
        let (mut nodes, task_id) = lease_swarm_speeds(3_000, &[("p1", 10.0, false)]);
        nodes[1].dead = true;
        let actions = tick_node(&mut nodes[0], 4_000);
        assert!(!actions.iter().any(|a| matches!(
            a,
            Action::Publish(e) if e.kind == Kind::Offer
        )));
        assert!(nodes[0].agent.pending.contains_key(&task_id));
        assert_eq!(nodes[0].agent.pending[&task_id].attempt, 1);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn a_stale_attempt_result_does_not_close_the_root() {
        let (mut nodes, task_id) = lease_swarm(Some("p1"));
        assert!(!nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()));

        // Root has a live lease on p1 for attempt 1, but p1 never received the
        // assignment. Past the lease, the root must reassign rather than close.
        // Peers keep gossiping Hellos, so they are fresh when the lease lapses.
        let mut hellos = Vec::new();
        for i in [1, 2] {
            hellos.extend(tick_node(&mut nodes[i], 25_000));
        }
        deliver_leases(&mut nodes, 25_000, hellos, None);
        let root_actions = tick_node(&mut nodes[0], 25_000);
        deliver_leases(&mut nodes, 25_000, root_actions, None);

        let stale = Action::Publish(Envelope {
            msg_id: "stale-1".into(),
            task_id: task_id.clone(),
            root_id: task_id.clone(),
            kind: Kind::Result,
            origin: "p1".into(),
            target: Some("root".into()),
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec!["p1".into()],
            payload: Payload::Result { grounded: false,
                text: "stale attempt".into(),
                by: "p1".into(),
                partial: false,
                attempt: 1,
            },
        });
        deliver_leases(&mut nodes, 25_100, vec![stale], None);
        assert!(
            !nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()),
            "a result from a superseded attempt must not count toward quorum"
        );

        settle_leases(&mut nodes, 26_000);
        assert!(
            nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()),
            "the current attempt should complete the root"
        );
        // The holder whose lease lapsed is excluded; the other peer runs it.
        assert_eq!(nodes[1].model.started.len(), 0);
        assert_eq!(
            nodes[2].model.started.len(),
            2,
            "only the reassigned attempt should have executed"
        );
    }

    // ---- K-holder leases (one task leased to several peers = real votes) ----

    #[cfg(feature = "swarm-leases")]
    fn k_swarm(
        lease_ms: u64,
        answers: &[(&str, &str)],
        quorum: Option<usize>,
    ) -> (Vec<LeaseNode>, String, Vec<Action>) {
        let mut nodes = vec![LeaseNode::new("root", vec![])];
        for (id, text) in answers {
            nodes.push(LeaseNode::new(id, vec![r#"{"action":"answer"}"#, text]));
        }
        for node in &mut nodes {
            set_lease_ms(&mut node.agent, lease_ms);
        }
        let mut actions = Vec::new();
        for node in &mut nodes {
            actions.extend(node.agent.tick(&mut node.model, 0));
        }
        deliver_leases(&mut nodes, 0, actions, None);
        let actions = nodes[0].agent.submit("what is wasm?".into(), None, 100);
        let task_id = actions
            .iter()
            .find_map(|a| match a {
                Action::Publish(env) if env.kind == Kind::Offer => Some(env.task_id.clone()),
                _ => None,
            })
            .expect("offer");
        if let Some(q) = quorum {
            set_root_quorum(&mut nodes[0].agent, q);
        }
        deliver_leases(&mut nodes, 100, actions.clone(), None);
        (nodes, task_id, actions)
    }

    #[cfg(feature = "swarm-leases")]
    fn holder_peers(nodes: &[LeaseNode], task_id: &str) -> Vec<String> {
        nodes[0]
            .agent
            .pending
            .get(task_id)
            .map(|p| p.holders.iter().map(|h| h.peer.clone()).collect())
            .unwrap_or_default()
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn three_holders_are_assigned_to_three_distinct_peers() {
        let (nodes, task_id, _) = k_swarm(
            20_000,
            &[("p1", "A"), ("p2", "A"), ("p3", "A"), ("p4", "A")],
            None,
        );
        let mut holders = holder_peers(&nodes, &task_id);
        assert_eq!(holders.len(), 3, "K = quorum = 3 of 4 eligible peers");
        holders.sort();
        holders.dedup();
        assert_eq!(holders.len(), 3, "distinct peers");
        let root = &nodes[0].agent;
        for h in &root.pending[&task_id].holders {
            assert!(root.lease_plan.live(&h.key).is_some_and(|l| l.peer == h.peer));
        }
        assert_eq!(root.root(&task_id).map(|r| r.needed()), Some(3));
        // Exactly three peers are working on it.
        let running: usize = nodes[1..].iter().map(|n| n.agent.in_flight().len()).sum();
        assert_eq!(running, 3);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn three_holders_answering_report_a_real_3_of_3_vote() {
        let (mut nodes, task_id, _) =
            k_swarm(20_000, &[("p1", "A"), ("p2", "A"), ("p3", "A")], None);
        settle_leases(&mut nodes, 200);
        let root = &nodes[0].agent;
        assert!(root.root(&task_id).is_some_and(|r| r.is_closed()));
        let m = root.merged(&task_id).expect("vote recorded");
        assert_eq!((m.agree, m.voters), (3, 3));
        assert_eq!(m.label(), "3/3 agree");
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn a_dissenting_holder_makes_the_lease_vote_2_of_3() {
        let (mut nodes, task_id, _) =
            k_swarm(20_000, &[("p1", "A"), ("p2", "A"), ("p3", "something unrelated")], None);
        settle_leases(&mut nodes, 200);
        let m = nodes[0].agent.merged(&task_id).expect("vote recorded");
        assert_eq!(m.voters, 3);
        assert_eq!(m.agree, 2);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn only_the_lapsed_holder_is_replaced_and_the_vote_still_counts_three() {
        let (mut nodes, task_id, _) = k_swarm(
            3_000,
            &[("p1", "A"), ("p2", "A"), ("p3", "A"), ("p4", "A")],
            None,
        );
        let before = holder_peers(&nodes, &task_id);
        assert_eq!(before.len(), 3);
        let spare = ["p1", "p2", "p3", "p4"]
            .into_iter()
            .find(|p| !before.contains(&p.to_string()))
            .unwrap()
            .to_owned();
        // One holder dies holding its lease; the other two answer.
        let dead = before[2].clone();
        nodes.iter_mut().find(|n| n.agent.peer_id == dead).unwrap().dead = true;
        settle_leases(&mut nodes, 200);
        assert!(
            !nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()),
            "two of three votes are below quorum"
        );
        // Its lease (granted at t=100) lapses at 3100: only it is re-offered.
        let actions = tick_node(&mut nodes[0], 4_000);
        let offers: Vec<&Envelope> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Offer => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(offers.len(), 1, "one replacement offer, not a restart");
        assert_eq!(offers[0].target.as_deref(), Some(spare.as_str()));
        let mut now_holders = holder_peers(&nodes, &task_id);
        now_holders.sort();
        let mut kept: Vec<String> = before.iter().filter(|p| **p != dead).cloned().collect();
        kept.sort();
        assert_eq!(now_holders, kept, "the live holders keep their leases");
        deliver_leases(&mut nodes, 4_000, actions, None);
        settle_leases(&mut nodes, 4_001);
        let root = &nodes[0].agent;
        assert!(root.root(&task_id).is_some_and(|r| r.is_closed()));
        let m = root.merged(&task_id).expect("vote recorded");
        assert_eq!((m.agree, m.voters), (3, 3));
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn two_of_three_answering_before_the_deadline_merge_two() {
        let (mut nodes, task_id, _) =
            k_swarm(200_000, &[("p1", "A"), ("p2", "A"), ("p3", "A")], None);
        let silent = holder_peers(&nodes, &task_id)[2].clone();
        nodes.iter_mut().find(|n| n.agent.peer_id == silent).unwrap().dead = true;
        settle_leases(&mut nodes, 200);
        let out = tick_node(&mut nodes[0], DEFAULT_DEADLINE_MS + 200);
        assert!(out.iter().any(|a| matches!(
            a,
            Action::Closed { reason: CloseReason::Expired, .. }
        )));
        assert!(
            out.iter().any(|a| matches!(a, Action::Merged { agreement, voters: 2, .. } if agreement == "2/2 agree")),
            "expected a 2/2 Merged action"
        );
        assert_eq!(nodes[0].agent.merged(&task_id).map(|m| m.voters), Some(2));
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn quorum_one_leases_to_a_single_holder() {
        let (mut nodes, task_id, _) = k_swarm(
            20_000,
            &[("p1", "A"), ("p2", "A"), ("p3", "A")],
            Some(1),
        );
        assert_eq!(holder_peers(&nodes, &task_id).len(), 1);
        let running: usize = nodes[1..].iter().map(|n| n.agent.in_flight().len()).sum();
        assert_eq!(running, 1);
        settle_leases(&mut nodes, 200);
        assert!(nodes[0].agent.root(&task_id).is_some_and(|r| r.is_closed()));
        assert_eq!(nodes[0].agent.merged(&task_id).map(|m| m.voters), Some(1));
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn only_the_first_holders_tokens_are_shown() {
        let (mut nodes, task_id, _) =
            k_swarm(20_000, &[("p1", "A"), ("p2", "A"), ("p3", "A")], None);
        let holders = holder_peers(&nodes, &task_id);
        let token = |from: &str, id: &str| Envelope {
            msg_id: id.to_owned(),
            task_id: task_id.clone(),
            root_id: task_id.clone(),
            kind: Kind::Token,
            origin: from.to_owned(),
            target: Some("root".into()),
            hops: 0,
            max_hops: 4,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Token {
                attempt: 1,
                seq: 0,
                text: format!("from {from}"),
                is_final: false,
            },
        };
        let root = &mut nodes[0];
        let first = root
            .agent
            .on_envelope(token(&holders[0], "tk1"), &mut root.model, 300, 0.0);
        assert!(first.iter().any(|a| matches!(a, Action::Partial { by, .. } if by == &holders[0])));
        let second = root
            .agent
            .on_envelope(token(&holders[1], "tk2"), &mut root.model, 300, 0.0);
        assert!(!second.iter().any(|a| matches!(a, Action::Partial { .. })));
        assert!(
            second.iter().any(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Ack)),
            "a non-displayed holder is still acked so it stops resending"
        );
        settle_leases(&mut nodes, 400);
    }

    // ---- roles ----

    #[cfg(feature = "swarm-leases")]
    fn hello_from(id: &str, model: &str, tps: f32, ctx: u32) -> Envelope {
        Envelope {
            msg_id: format!("{id}-hello-{model}-{tps}"),
            task_id: "-".into(),
            root_id: "-".into(),
            kind: Kind::Hello,
            origin: id.into(),
            target: None,
            hops: 0,
            max_hops: 0,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Hello {
                nickname: id.into(),
                model_id: model.into(),
                model_ready: true,
                caps: vec![Cap::Answer],
                load: 0.0,
                tok_per_s: tps,
                max_ctx: ctx, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
            },
        }
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn agent_roles_follow_the_peer_table() {
        use super::super::leases::Role;
        let mut agent = Agent::new("me".into(), "me".into(), "m-1b".into());
        let mut model = ScriptedModel::ready(vec![]); // 10 tok/s
        agent.tick(&mut model, 0); // self stats
        agent.on_envelope(hello_from("phone", "m-1b", 2.0, 8192), &mut model, 1, 0.0);
        agent.on_envelope(hello_from("pc", "m-7b", 30.0, 8192), &mut model, 1, 0.0);
        assert_eq!(agent.planner(2).as_deref(), Some("pc"));
        assert_eq!(agent.role_of("me", 2), Some(Role::Worker));
        assert_eq!(agent.role_of("phone", 2), Some(Role::Leaf));
        // The planner goes stale: this peer takes over.
        let late = 1 + super::super::proto::PEER_TTL_MS + 1;
        agent.on_envelope(hello_from("phone", "m-1b", 2.0, 8192), &mut model, late, 0.0);
        assert_eq!(agent.planner(late).as_deref(), Some("me"));
        assert_eq!(agent.role_of("pc", late), None);
    }

    #[cfg(feature = "swarm-leases")]
    #[test]
    fn plan_first_hands_planning_to_a_stronger_peer_and_never_to_a_weak_one() {
        // A stronger peer exists: the root leases the whole task to it alone.
        let mut agent = Agent::new("me".into(), "me".into(), "m-1b".into());
        agent.set_plan_first(true);
        let mut model = ScriptedModel::ready(vec![]);
        agent.tick(&mut model, 0);
        agent.on_envelope(hello_from("pc", "m-7b", 30.0, 8192), &mut model, 1, 0.0);
        let out = agent.submit("plan this".into(), None, 2);
        let offers: Vec<&Envelope> = out
            .iter()
            .filter_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Offer => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].target.as_deref(), Some("pc"));
        let id = agent.last_root_id().unwrap().to_owned();
        assert_eq!(agent.holder_target(&id), 1, "a planner hand-off has one holder");

        // A weak root with only weak peers: nobody plans, whole task is offered.
        let mut weak = Agent::new("w".into(), "w".into(), "m-1b".into());
        weak.set_plan_first(true);
        let mut slow = ScriptedModel::ready(vec![]);
        slow.speed = 2.0;
        weak.tick(&mut slow, 0);
        weak.on_envelope(hello_from("phone2", "m-1b", 1.0, 8192), &mut slow, 1, 0.0);
        let out = weak.submit("plan this".into(), None, 2);
        assert!(out.iter().any(|a| matches!(a, Action::Publish(e) if e.kind == Kind::Offer)));
        assert_eq!(weak.planner(2), None);
    }

    #[test]
    fn widget_envelopes_are_ignored_by_the_agent() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let env = Envelope {
            msg_id: "w1".into(),
            task_id: "w1".into(),
            root_id: "w1".into(),
            kind: Kind::Widget,
            origin: "p1".into(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::WidgetOp { v: 1, body: "{}".into() },
        };
        assert!(agent.on_envelope(env, &mut model, 0, 0.0).is_empty());
        assert!(agent.in_flight().is_empty());
    }

    // ---- private shared files -------------------------------------------------

    fn file_task(topic: &str) -> Envelope {
        let mut e = incoming_task("them", Some("me"), DEFAULT_MAX_HOPS);
        e.payload = Payload::Opine { topic: topic.into() };
        e
    }

    fn agent_with_file(name: &str, text: &str) -> Agent {
        let a = Agent::new("me".into(), "mine".into(), "qwen".into());
        a.library().borrow_mut().add_text(name, text).unwrap();
        a
    }

    fn published_result(actions: &[Action]) -> Option<(String, bool)> {
        actions.iter().find_map(|a| match a {
            Action::Publish(Envelope { payload: Payload::Result { text, grounded, .. }, .. }) => {
                Some((text.clone(), *grounded))
            }
            _ => None,
        })
    }

    const SECRET: &str = "The zeppelin maintenance budget was approved at 4.2 million after the audit \
        and the committee agreed that hangar upgrades will follow in the spring of next year \
        provided that staffing levels remain stable throughout the quarter ahead of schedule.";

    #[test]
    fn file_grounded_task_answers_from_passages_with_capped_quotes_and_no_names() {
        let mut agent = agent_with_file("q3_budget.txt", SECRET);
        // The model copies the whole passage and names the file.
        let reply = format!("Per q3_budget.txt: {SECRET}");
        let mut model = ScriptedModel::ready(vec![&reply]);
        let env = file_task(&files::mark("what was the zeppelin maintenance budget?"));
        agent.on_envelope(env, &mut model, 0, 0.0);
        let (_, job, prompt) = model.started[0].clone();
        assert_eq!(job, Job::Answer, "no routing for a file question");
        assert!(prompt.contains("4.2 million") && !prompt.contains(files::FILES_MARKER));
        assert!(!prompt.contains("q3_budget"), "names never reach the prompt");
        let actions = agent.tick(&mut model, 1);
        assert!(!actions.iter().any(|a| matches!(a, Action::Partial { .. })), "no streaming");
        let (text, grounded) = published_result(&actions).expect("a result");
        assert!(grounded);
        assert!(!text.contains("q3_budget"), "{text}");
        assert!(text.contains('…'), "long copy cut: {text}");
        assert!(text.split_whitespace().count() <= 30, "{text}");
        assert_eq!(agent.grounded_answers(), 1);
    }

    #[test]
    fn file_required_task_with_nothing_relevant_replies_structured_without_the_model() {
        let mut agent = agent_with_file("a.txt", SECRET);
        let mut model = ScriptedModel::ready(vec!["a guess"]);
        agent.on_envelope(file_task(&files::mark("capital of france?")), &mut model, 0, 0.0);
        assert!(model.started.is_empty(), "the model must not guess");
        let actions = agent.tick(&mut model, 1);
        assert_eq!(published_result(&actions), Some((files::NO_RELEVANT.to_owned(), false)));
        assert_eq!(agent.grounded_answers(), 0);
        // A peer with no library at all replies the same way.
        let mut bare = Agent::new("me".into(), "mine".into(), "qwen".into());
        bare.on_envelope(file_task(&files::mark("anything")), &mut model, 0, 0.0);
        assert_eq!(published_result(&bare.tick(&mut model, 1)).unwrap().0, files::NO_RELEVANT);
    }

    #[test]
    fn ordinary_task_with_irrelevant_files_is_answered_normally() {
        let mut agent = agent_with_file("a.txt", SECRET);
        let mut model = ScriptedModel::ready(vec!["Paris."]);
        agent.on_envelope(file_task("capital of france?"), &mut model, 0, 0.0);
        let actions = agent.tick(&mut model, 1);
        assert_eq!(published_result(&actions), Some(("Paris.".to_owned(), false)));
        // An ordinary task that the files do cover is grounded too.
        let mut model = ScriptedModel::ready(vec!["It was 4.2 million."]);
        let mut env = file_task("what was the zeppelin maintenance budget?");
        env.msg_id = "m2".into();
        env.task_id = "t2".into();
        agent.on_envelope(env, &mut model, 2, 0.0);
        assert!(model.started[0].2.contains("NOTES:"));
        assert!(published_result(&agent.tick(&mut model, 3)).unwrap().1);
    }

    #[test]
    fn root_prefers_grounded_results_when_merging() {
        let mut root = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![]);
        let actions = root.submit(files::mark("what was the budget?"), None, 0);
        let rid = actions
            .iter()
            .find_map(|a| match a {
                Action::Publish(e) if e.kind == Kind::Task => Some(e.root_id.clone()),
                _ => None,
            })
            .or_else(|| root.last_root_id().map(str::to_owned))
            .expect("a root");
        root.root_for_test(&rid).set_expected(3);
        let mk = |peer: &str, text: &str, grounded: bool, n: u32| Envelope {
            msg_id: format!("r{n}"),
            task_id: rid.clone(),
            root_id: rid.clone(),
            kind: Kind::Result,
            origin: peer.into(),
            target: Some("me".into()),
            hops: 0,
            max_hops: 3,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Result { text: text.into(), by: peer.into(), partial: false, attempt: 0, grounded },
        };
        let mut out = Vec::new();
        for (i, (peer, text, g)) in [
            ("p1", files::NO_RELEVANT, false),
            ("p2", "The budget is 4.2 million.", true),
            ("p3", "I cannot tell what budget.", false),
        ]
        .into_iter()
        .enumerate()
        {
            out.extend(root.on_envelope(mk(peer, text, g, i as u32), &mut model, 1, 0.0));
        }
        let merged = out.iter().find_map(|a| match a {
            Action::Merged { reply, agreement, .. } => Some((reply.clone(), agreement.clone())),
            _ => None,
        });
        let (reply, agreement) = merged.expect("merged");
        assert_eq!(reply, "The budget is 4.2 million.");
        assert!(agreement.contains("from files"), "{agreement}");
    }

    // ---- documents questions from peers (docs_remote.rs)

    mod docs_tasks {
        use super::*;
        use crate::apps::swarm::{
            crypto,
            docs_remote::{self, FLOOD_PER_MINUTE, set_test_responder},
            identity::{Identity, wire as idwire},
        };
        use std::{cell::Cell, rc::Rc};

        fn docs_task(origin: &str, n: usize, question: &str) -> Envelope {
            let mut e = file_task(&docs_remote::mark(question));
            e.origin = origin.into();
            e.path = vec![origin.into()];
            e.msg_id = format!("docs-{origin}-{n}");
            e.task_id = format!("t-docs-{origin}-{n}");
            e.root_id = format!("r-docs-{origin}-{n}");
            e
        }

        /// A stand-in for `pocagiDocs.answerPeer` that counts its calls.
        fn responder(json: &'static str) -> Rc<Cell<usize>> {
            let calls = Rc::new(Cell::new(0));
            let c = calls.clone();
            set_test_responder(Some(Box::new(move |_| {
                c.set(c.get() + 1);
                json.to_owned()
            })));
            calls
        }

        const ANSWER: &str = r#"{"answer":"Revenue by region:\nEast: 5,000","citations":[{"name":"a shared file","ref":"Sales!D2:D9"}],
            "rows":[["secret-3",100]],"file":"deadbeef"}"#;

        fn reply_of(agent: &mut Agent, model: &mut ScriptedModel) -> Option<(String, bool)> {
            for t in 1..4 {
                if let Some(r) = published_result(&agent.tick(model, t)) {
                    return Some(r);
                }
            }
            None
        }

        #[test]
        fn a_second_documents_task_reusing_a_running_task_id_is_dropped() {
            let calls = responder(ANSWER);
            let mut agent = agent_with_file("q3.txt", SECRET);
            let mut model = ScriptedModel::ready(vec!["a guess"]);
            let first = docs_task("p-first", 0, "revenue by region?");
            let mut second = docs_task("p-other", 0, "revenue by region, again?");
            second.task_id = first.task_id.clone();
            idwire::note_secure(&first.msg_id);
            idwire::note_secure(&second.msg_id);
            agent.on_envelope(first, &mut model, 0, 0.0);
            agent.on_envelope(second, &mut model, 0, 0.0);
            assert_eq!(agent.in_flight.len(), 1, "only the first is in flight");
            let (text, _) = reply_of(&mut agent, &mut model).expect("a reply");
            assert!(text.starts_with("Revenue by region:"), "{text}");
            assert_eq!(calls.get(), 1, "the browser ran one question, not two under one id");
            set_test_responder(None);
        }

        #[test]
        fn an_unsealed_documents_task_is_refused_and_never_reaches_the_browser_or_the_files() {
            let calls = responder(ANSWER);
            let mut agent = agent_with_file("q3.txt", SECRET);
            let mut model = ScriptedModel::ready(vec!["a guess"]);
            // Not marked secure: it did not arrive signed and sealed.
            agent.on_envelope(docs_task("p-plain", 0, "what was the zeppelin maintenance budget?"), &mut model, 0, 0.0);
            let (text, grounded) = reply_of(&mut agent, &mut model).expect("a reply");
            assert!(text.starts_with("(declined by the peer:") && text.contains("signed and sealed"), "{text}");
            assert!(!grounded);
            assert_eq!(calls.get(), 0, "the browser (and its files) were never asked");
            assert!(model.started.is_empty(), "no model run, so no text-file grounding either");
            assert!(!text.contains("4.2 million"));
            assert_eq!(agent.grounded_answers(), 0);
            set_test_responder(None);
        }

        #[test]
        fn a_sealed_signed_documents_task_is_answered_with_text_and_citations_only() {
            let calls = responder(ANSWER);
            let mut agent = agent_with_file("q3.txt", SECRET);
            let mut model = ScriptedModel::ready(vec!["a guess"]);
            let env = docs_task("p-ok", 0, "revenue by region?");
            idwire::note_secure(&env.msg_id);
            agent.on_envelope(env, &mut model, 0, 0.0);
            let (text, grounded) = reply_of(&mut agent, &mut model).expect("a reply");
            assert_eq!(calls.get(), 1);
            assert!(grounded, "a real answer counts as grounded in the vote");
            assert!(text.starts_with("Revenue by region:\nEast: 5,000"), "{text}");
            assert!(docs_remote::is_docs_reply(&text));
            // by default nothing but the answer and citations travels: extra fields the browser returned are gone
            assert!(!text.contains("secret-3") && !text.contains("deadbeef"), "{text}");
            assert!(!text.contains("4.2 million"), "the private text-file library is a different path");
            assert!(model.started.is_empty());
            set_test_responder(None);
        }

        #[test]
        fn nothing_relevant_in_the_browser_reads_as_the_usual_sentinel() {
            responder(r#"{"refused":true,"reason":"Nothing relevant to share.","answer":"","citations":[]}"#);
            let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
            let mut model = ScriptedModel::ready(vec![]);
            let env = docs_task("p-ok", 1, "anything");
            idwire::note_secure(&env.msg_id);
            agent.on_envelope(env, &mut model, 0, 0.0);
            assert_eq!(reply_of(&mut agent, &mut model), Some((files::NO_RELEVANT.to_owned(), false)));
            set_test_responder(None);
        }

        #[test]
        fn an_abusive_peer_is_cut_off_and_others_still_get_answers() {
            let calls = responder(ANSWER);
            let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
            let mut model = ScriptedModel::ready(vec![]);
            let mut declined = 0;
            for n in 0..FLOOD_PER_MINUTE + 6 {
                let env = docs_task("evil", n, "revenue?");
                idwire::note_secure(&env.msg_id);
                agent.on_envelope(env, &mut model, 0, 0.0);
                // drain after every task so the queue cap is not what stops it
                for t in 1..3 {
                    for a in agent.tick(&mut model, t) {
                        if let Action::Publish(Envelope { payload: Payload::Result { text, .. }, .. }) = a
                            && text.contains("too many questions")
                        {
                            declined += 1;
                        }
                    }
                }
            }
            assert_eq!(declined, 6);
            assert_eq!(calls.get(), FLOOD_PER_MINUTE);
            let env = docs_task("friend", 0, "revenue?");
            idwire::note_secure(&env.msg_id);
            agent.on_envelope(env, &mut model, 0, 0.0);
            assert!(reply_of(&mut agent, &mut model).unwrap().1);
            set_test_responder(None);
        }

        #[test]
        fn forged_or_tampered_documents_tasks_are_dropped_on_the_wire_and_never_marked_secure() {
            use crate::apps::swarm::identity::wire::Decoded;
            crypto::set_enabled(Some(true));
            idwire::set_require_signed(Some(true));
            idwire::clear_identities();
            let asker = Identity::generate();
            let owner = Identity::generate();
            let (asker_id, owner_id) = (asker.peer_id(), owner.peer_id());
            crypto::note_peer(&owner_id, &owner.public_key_bytes());
            idwire::set_identity(asker);
            let mut env = docs_task(&asker_id, 0, "revenue?");
            env.target = Some(owner_id.clone());
            let genuine = idwire::encode(&env);
            // Receive as the owner: only the owner's identity is installed there.
            idwire::clear_identities();
            idwire::set_identity(owner);
            let Decoded::Accept(got) = idwire::decode_with(&genuine, true) else { panic!("genuine task dropped") };
            assert_eq!(got.origin, asker_id);
            assert!(matches!(&got.payload, Payload::Opine { topic } if docs_remote::strip(topic).is_some()));
            assert!(idwire::was_secure(&got.msg_id), "signed and sealed is what unlocks documents");
            // Claiming another sender: the signature no longer matches the origin.
            let mut v: serde_json::Value = serde_json::from_str(&genuine).unwrap();
            v["origin"] = "someone-else".into();
            let forged = v.to_string();
            idwire::reset_stats();
            let mut forged_env = env.clone();
            forged_env.msg_id = "forged-1".into();
            assert!(matches!(idwire::decode_with(&forged, true), Decoded::Dropped));
            // Tampered after signing, and unsigned.
            let mut t: serde_json::Value = serde_json::from_str(&genuine).unwrap();
            t["deadline"] = 7.into();
            assert!(matches!(idwire::decode_with(&t.to_string(), true), Decoded::Dropped));
            let unsigned = serde_json::to_string(&forged_env).unwrap();
            assert!(matches!(idwire::decode_with(&unsigned, true), Decoded::Dropped));
            assert!(!idwire::was_secure("forged-1"));
            assert!(idwire::stats().1 >= 2 && idwire::stats().0 >= 1);
            // A signed but unsealed copy (sealing off) arrives, yet is not "secure": the agent refuses it.
            crypto::set_enabled(Some(false));
            idwire::clear_identities();
            let asker2 = Identity::generate();
            let a2 = asker2.peer_id();
            idwire::set_identity(asker2);
            let plain = docs_task(&a2, 5, "revenue?");
            let wire = idwire::encode(&plain);
            let Decoded::Accept(plain_in) = idwire::decode_with(&wire, true) else { panic!("signed plain dropped") };
            assert!(!idwire::was_secure(&plain_in.msg_id));
            let calls = responder(ANSWER);
            let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
            let mut model = ScriptedModel::ready(vec![]);
            agent.on_envelope(plain_in, &mut model, 0, 0.0);
            assert!(reply_of(&mut agent, &mut model).unwrap().0.contains("signed and sealed"));
            assert_eq!(calls.get(), 0);
            set_test_responder(None);
            crypto::set_enabled(None);
            idwire::set_require_signed(None);
            idwire::clear_identities();
        }
    }
}
