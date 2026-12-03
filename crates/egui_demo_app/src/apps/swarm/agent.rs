//! The autonomous half of a swarm member: decide whether to take a task, decide
//! whether to answer it or split it, and track the tasks this peer originated.
//!
//! Inference is injected through [`Inference`] rather than called directly, so
//! the decision logic here is exercised on the host with a scripted model. The
//! browser implementation lives in `swarm_demo`.

use super::proto::{
    Cap, CloseReason, DEFAULT_DEADLINE_MS, DEFAULT_MAX_FANOUT, DEFAULT_MAX_HOPS, Decision, Decline,
    Envelope, HELLO_INTERVAL_MS, Kind, LocalState, Payload, PeerId, PeerTable, RootTracker, TaskId,
    claim_delay_ms, derive_subtask, parse_decision, should_execute,
};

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
    Failed(String),
}

/// Local text generation. One outstanding job per task id.
pub trait Inference {
    fn start(&mut self, task_id: &str, job: Job, prompt: &str);

    /// Non-blocking; returns whatever finished since the last call.
    fn poll(&mut self) -> Vec<(TaskId, Completed)>;

    /// 0.0 idle .. 1.0 saturated. Drives both gossip and the accept threshold.
    fn load(&self) -> f32;

    fn is_ready(&self) -> bool;

    fn tok_per_s(&self) -> f32;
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
        Payload::Hello { .. } | Payload::Result { .. } | Payload::Close { .. } => None,
    }
}

/// A task this peer accepted and is working.
#[derive(Clone, Debug)]
pub struct InFlight {
    pub env: Envelope,
    pub job: Job,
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
    /// A root finished; the UI can stop showing it as pending.
    Closed {
        root_id: TaskId,
        reason: CloseReason,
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
    /// `None` until the first gossip: a peer must announce itself immediately,
    /// not one full interval after it starts.
    last_hello_ms: Option<u64>,
    counter: u64,
    pub declines: Vec<(TaskId, Decline)>,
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
            last_hello_ms: None,
            counter: 0,
            declines: Vec::new(),
        }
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

    pub fn root(&self, root_id: &str) -> Option<&RootTracker> {
        self.roots.iter().find(|r| r.root_id == root_id)
    }

    pub fn in_flight(&self) -> &[InFlight] {
        &self.in_flight
    }

    /// Takes `&mut self` because each Hello needs a *fresh* `msg_id`.
    ///
    /// Inbound envelopes are de-duplicated on `msg_id`, so a constant one meant
    /// only the first Hello from a peer was ever processed and every refresh
    /// after it was silently dropped as a duplicate. `last_seen_ms` then never
    /// advanced, and every peer went stale at 15 s and was forgotten at 180 s no
    /// matter how healthy it was.
    fn hello(&mut self, inf: &dyn Inference) -> Envelope {
        let msg_id = self.next_id("hello");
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
            },
        }
    }

    /// Start a task from this peer. `target` is the resolved `@mention`, if any.
    pub fn submit(&mut self, text: String, target: Option<PeerId>, now_ms: u64) -> Vec<Action> {
        let root_id = self.next_id("r");
        let task_id = root_id.clone();
        let mut tracker = RootTracker::new(root_id.clone());
        tracker.try_spawn(1);
        self.roots.push(tracker);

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
        // Idempotency first: every transport is allowed to duplicate.
        if !self.seen_msgs.insert(env.msg_id.clone()) {
            return Vec::new();
        }

        match env.kind {
            Kind::Hello => {
                self.peers.observe(&env, now_ms);
                Vec::new()
            }

            Kind::Close => {
                self.closed_roots.insert(env.root_id.clone());
                // Abandon anything still queued or running for this root.
                self.deferred.retain(|(_, e)| e.root_id != env.root_id);
                self.in_flight.retain(|f| f.env.root_id != env.root_id);
                let reason = match env.payload {
                    Payload::Close { reason } => reason,
                    _ => CloseReason::Cancelled,
                };
                vec![Action::Closed {
                    root_id: env.root_id,
                    reason,
                }]
            }

            Kind::Result => {
                let Payload::Result { text, by, .. } = env.payload.clone() else {
                    return Vec::new();
                };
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
                    if let Some(root) = self.roots.iter_mut().find(|r| r.root_id == env.root_id) {
                        if let Some(reason) = root.record_result(&env.task_id, by, text) {
                            self.closed_roots.insert(env.root_id.clone());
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
                    self.begin(env, inf);
                } else {
                    // Unaddressed: wait out a load-weighted backoff so idle peers
                    // do not all start the same task at once.
                    self.deferred
                        .push((now_ms + claim_delay_ms(inf.load(), jitter), env));
                }
                Vec::new()
            }

            Kind::Claim => Vec::new(),
        }
    }

    fn begin(&mut self, env: Envelope, inf: &mut dyn Inference) {
        let Some(text) = task_text(&env.payload) else {
            return;
        };
        // No hops left means no decision to make: answer or decline.
        let job = if env.hops_remaining() == 0 {
            Job::Answer
        } else {
            Job::Route
        };
        let prompt = match job {
            Job::Answer => text,
            Job::Route => route_prompt(&text, env.hops_remaining()),
        };
        inf.start(&env.task_id, job, &prompt);
        self.in_flight.push(InFlight { env, job });
    }

    /// Periodic work: gossip, expiry, deferred claims, finished generations.
    pub fn tick(&mut self, inf: &mut dyn Inference, now_ms: u64) -> Vec<Action> {
        let mut actions = Vec::new();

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
            self.begin(env, inf);
        }

        // Roots that ran out of time.
        let expired: Vec<(TaskId, CloseReason)> = self
            .roots
            .iter_mut()
            .filter_map(|r| {
                let deadline = r.deadline_hint;
                r.expire(deadline, now_ms)
                    .map(|reason| (r.root_id.clone(), reason))
            })
            .collect();
        for (root_id, reason) in expired {
            self.closed_roots.insert(root_id.clone());
            actions.push(Action::Publish(self.close_envelope(&root_id, reason)));
            actions.push(Action::Closed { root_id, reason });
        }

        for (task_id, outcome) in inf.poll() {
            actions.extend(self.finish(&task_id, outcome, inf, now_ms));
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
        let Some(idx) = self.in_flight.iter().position(|f| f.env.task_id == task_id) else {
            return Vec::new();
        };
        let InFlight { env, job } = self.in_flight.remove(idx);

        if self.closed_roots.contains(&env.root_id) {
            return Vec::new();
        }

        let text = match outcome {
            Completed::Text(text) => text,
            // A failed generation still has to produce something, or the
            // originator waits out the full deadline for no reason.
            Completed::Failed(err) => {
                return vec![Action::Publish(
                    self.result_envelope(&env, format!("error: {err}")),
                )];
            }
        };

        if job == Job::Answer {
            return vec![Action::Publish(self.result_envelope(&env, text))];
        }

        match parse_decision(&text, env.hops_remaining(), DEFAULT_MAX_FANOUT) {
            Decision::Answer => {
                // The routing reply is not an answer, so run the real generation
                // now. Nothing is published until that finishes.
                self.answer_locally(env, inf);
                Vec::new()
            }
            Decision::Split(subtasks) => {
                let budget_ok = self
                    .roots
                    .iter_mut()
                    .find(|r| r.root_id == env.root_id)
                    .is_none_or(|r| r.try_spawn(subtasks.len()));

                if !budget_ok {
                    // Out of budget: stop delegating and answer it here instead.
                    self.answer_locally(env, inf);
                    return Vec::new();
                }

                let mut out = Vec::with_capacity(subtasks.len() + 1);
                for instruction in subtasks {
                    let msg_id = self.next_id("m");
                    let task_id = self.next_id("t");
                    out.push(Action::Publish(derive_subtask(
                        &env,
                        &self.peer_id,
                        msg_id,
                        task_id,
                        instruction,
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

    /// Start a plain answer generation for a task the router chose to keep.
    pub fn answer_locally(&mut self, env: Envelope, inf: &mut dyn Inference) {
        let mut env = env;
        env.kind = Kind::Task;
        let Some(text) = task_text(&env.payload) else {
            return;
        };
        inf.start(&env.task_id, Job::Answer, &text);
        self.in_flight.push(InFlight {
            env,
            job: Job::Answer,
        });
    }

    fn result_envelope(&mut self, env: &Envelope, text: String) -> Envelope {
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
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Model that returns scripted text, one entry per `start`.
    #[derive(Default)]
    struct ScriptedModel {
        script: Vec<String>,
        started: Vec<(TaskId, Job, String)>,
        finished: Vec<(TaskId, Completed)>,
        ready: bool,
        load: f32,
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
            10.0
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

    #[test]
    fn split_publishes_bounded_subtasks_that_extend_the_path() {
        let mut agent = Agent::new("me".into(), "mine".into(), "qwen".into());
        let mut model = ScriptedModel::ready(vec![
            r#"{"action":"split","subtasks":["a","b","c","d"]}"#.into(),
        ]);
        agent.on_envelope(incoming_task("them", Some("me"), 0), &mut model, 0, 0.0);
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
            assert_eq!(sub.root_id, "r-remote");
        }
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
            payload: Payload::Result {
                text: format!("answer {n}"),
                by: by.into(),
                partial: false,
            },
        };

        let first = agent.on_envelope(result("p1", 1), &mut model, 1, 0.0);
        assert!(!first.iter().any(|a| matches!(a, Action::Closed { .. })));

        let second = agent.on_envelope(result("p2", 2), &mut model, 2, 0.0);
        assert!(
            second.iter().any(|a| matches!(
                a,
                Action::Closed {
                    reason: CloseReason::Quorum,
                    ..
                }
            )),
            "second distinct peer reaches quorum"
        );
        assert!(
            second.iter().any(|a| matches!(
                a,
                Action::Publish(e) if e.kind == Kind::Close
            )),
            "and the close is gossiped so peers stop working"
        );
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
            payload: Payload::Result {
                text: "hi".into(),
                by: "p1".into(),
                partial: false,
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
}
