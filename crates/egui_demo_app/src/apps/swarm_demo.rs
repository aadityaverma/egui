//! The swarm demo screen: several chat sessions as draggable windows, a peer
//! panel, and a task tree showing where work actually went.
//!
//! This module owns everything impure -- the clock, the transport, the browser's
//! model -- so that [`super::swarm::agent`] and [`super::swarm::proto`] stay
//! testable on the host.

#[cfg(target_arch = "wasm32")]
use super::swarm::agent::InferenceEvent;
use super::swarm::{
    agent::{Action, Agent, Completed, Inference, Job},
    fallback::{Chain, TransportFactory, Unimplemented},
    proto::{CloseReason, Envelope, Kind, Payload, TaskId, short},
    transport::{SwarmTransport, TransportHealth, TransportKind, WsHub, default_hub_url},
};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, rc::Rc};

/// One chat window on the demo screen.
#[derive(Clone, Deserialize, Serialize)]
pub struct Session {
    id: usize,
    title: String,
    open: bool,
    input: String,
    #[serde(skip)]
    log: Vec<Line>,
    #[serde(skip)]
    root_id: Option<TaskId>,
}

#[derive(Clone)]
struct Line {
    who: String,
    text: String,
    local: bool,
    #[expect(dead_code)]
    task_id: Option<String>,
    #[expect(dead_code)]
    partial: bool,
}

/// A node in the task tree: what was asked, who took it, how it ended.
#[derive(Clone)]
struct TaskNode {
    root_id: TaskId,
    task_id: TaskId,
    parent: Option<TaskId>,
    label: String,
    by: Option<String>,
    /// Lease observability: who holds it, which attempt, and when it expires.
    assignee: Option<String>,
    attempt: u32,
    lease_expires_ms: Option<u64>,
    /// Length of one lease grant, so a renewal can be re-based on the local
    /// clock instead of trusting the root's clock.
    lease_len_ms: u64,
    event: String,
    state: NodeState,
}

#[derive(Clone, Copy, PartialEq)]
enum NodeState {
    Pending,
    Answered,
    Closed(CloseReason),
}

/// Browser-backed generation. On the host this is a stub so the screen can be
/// developed and driven with `cargo run` without a browser or a model.
pub(crate) struct LocalModel {
    /// Test mode: a canned, ready "model" so the real transport can be exercised
    /// in a browser without downloading a weight. Only enabled by the debug hook.
    test_mode: bool,
    running: usize,
    done: Vec<(TaskId, Completed)>,
    /// Shared with the async init so the UI learns the model finished loading.
    /// On the host there is nothing to load, so it starts ready.
    ready: std::rc::Rc<std::cell::Cell<bool>>,
    /// Progress text while the model downloads, shown in the toolbar.
    status: std::rc::Rc<std::cell::RefCell<String>>,
    #[cfg(target_arch = "wasm32")]
    inbox: std::rc::Rc<std::cell::RefCell<Vec<(TaskId, Completed)>>>,
    /// Token deltas waiting to be drained by the agent's event loop.
    #[cfg(target_arch = "wasm32")]
    tokens: std::rc::Rc<std::cell::RefCell<Vec<(TaskId, String)>>>,
    /// Measured tokens/second from the last finished generation, carried out of
    /// the async task. `GenQueue` owns the arithmetic so it is not duplicated.
    rate: std::rc::Rc<std::cell::RefCell<crate::apps::llm::GenQueue>>,
    /// Test-only hold: answers matching `failover me` stay pending until this
    /// many milliseconds pass, so a peer-death E2E can kill the assignee.
    #[cfg_attr(not(target_arch = "wasm32"), expect(dead_code))]
    hold_ms: u64,
    tok_per_s: f32,
    #[cfg(target_arch = "wasm32")]
    held: std::rc::Rc<std::cell::RefCell<Vec<(TaskId, Completed, u64)>>>,
    /// Test-only pacing: with `tok_per_s` set, stub token pieces are released
    /// one per `1000 / tok_per_s` ms (and the answer after the last), like a
    /// real model, instead of all in the same instant.
    #[cfg(target_arch = "wasm32")]
    paced: std::rc::Rc<std::cell::RefCell<Vec<(TaskId, String, u64)>>>,
}

impl LocalModel {
    fn new(test_mode: bool, hold_ms: u64, tok_per_s: f32) -> Self {
        Self {
            test_mode,
            hold_ms,
            tok_per_s,
            running: 0,
            rate: Default::default(),
            done: Vec::new(),
            #[cfg(target_arch = "wasm32")]
            held: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            #[cfg(target_arch = "wasm32")]
            paced: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            ready: std::rc::Rc::new(std::cell::Cell::new(
                test_mode || cfg!(not(target_arch = "wasm32")),
            )),
            #[cfg(target_arch = "wasm32")]
            tokens: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            status: std::rc::Rc::new(std::cell::RefCell::new(
                if cfg!(target_arch = "wasm32") {
                    "model not loaded"
                } else {
                    "host stub"
                }
                .to_owned(),
            )),
            #[cfg(target_arch = "wasm32")]
            inbox: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        }
    }

    fn status(&self) -> String {
        if self.test_mode {
            return "test model ready".to_owned();
        }
        self.status.borrow().clone()
    }

    /// Download and load the model. Until this completes the peer gossips
    /// `model_ready: false` and declines unaddressed work, which is correct --
    /// a peer with no model must not claim tasks it cannot run.
    #[cfg(target_arch = "wasm32")]
    fn init(&mut self) {
        use wasm_bindgen::{JsCast as _, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        if super::providers::server_engine_active() {
            *self.status.borrow_mut() = "not lending: chat uses a server".to_owned();
            return;
        }
        if self.ready.get() || self.status.borrow().starts_with("loading") {
            return;
        }
        *self.status.borrow_mut() = "loading model...".to_owned();

        let ready = self.ready.clone();
        let status = self.status.clone();
        let progress_status = self.status.clone();

        let on_progress = Closure::<dyn FnMut(String, f64)>::new(move |text: String, _f: f64| {
            *progress_status.borrow_mut() = text;
        });

        wasm_bindgen_futures::spawn_local(async move {
            match super::browser_llm::init_model(
                &super::llm::ModelConfig::default().to_json(),
                on_progress.as_ref().unchecked_ref(),
            ) {
                Ok(promise) => match JsFuture::from(promise).await {
                    Ok(_) => {
                        ready.set(true);
                        *status.borrow_mut() = "model ready".to_owned();
                    }
                    Err(err) => *status.borrow_mut() = format!("model failed: {err:?}"),
                },
                Err(err) => *status.borrow_mut() = format!("model failed: {err:?}"),
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn init(&mut self) {}
}

impl Inference for LocalModel {
    #[cfg(target_arch = "wasm32")]
    fn start(&mut self, task_id: &str, job: Job, prompt: &str) {
        #[cfg(target_arch = "wasm32")]
        if self.test_mode {
            // Canned, synchronous completion: enough to exercise the offer/
            // assign/lease/result path without a model download.
            let text = match job {
                Job::Route => {
                    // Canned nested router. Root "nested test" splits into
                    // alpha/beta; alpha splits again; beta and the alpha
                    // leaves answer. Context fragments include the root text,
                    // so leaf checks come before the root split.
                    if prompt.contains("alpha 1") || prompt.contains("alpha 2") {
                        r#"{"action":"answer"}"#.to_string()
                    } else if prompt.contains("alpha")
                        && !prompt.contains("alpha 1")
                        && !prompt.contains("alpha 2")
                    {
                        r#"{"action":"split","subtasks":["alpha 1","alpha 2"]}"#.to_string()
                    } else if prompt.contains("beta") {
                        r#"{"action":"answer"}"#.to_string()
                    } else if prompt.contains("nested test") {
                        r#"{"action":"split","subtasks":["alpha","beta"]}"#.to_string()
                    } else if prompt.contains("part one") || prompt.contains("part two") {
                        r#"{"action":"answer"}"#.to_string()
                    } else if prompt.contains("split test") {
                        r#"{"action":"split","subtasks":["part one","part two"]}"#.to_string()
                    } else if prompt.contains("failover me") {
                        // Answer-only route for the peer-death E2E: the root
                        // must offer the whole task and reassign if the assignee dies.
                        r#"{"action":"answer"}"#.to_string()
                    } else {
                        r#"{"action":"split","subtasks":["part one","part two"]}"#.to_string()
                    }
                }
                Job::Answer => {
                    // A borrowed chat turn echoes its user message; otherwise echo the
                    // child instruction, not the assembled context.
                    match super::swarm::borrow::strip(prompt) {
                        Some((m, _)) => {
                            super::swarm::borrow::note_received(&m);
                            format!("[stub] {}", super::swarm::borrow::last_user_text(&m).unwrap_or_default())
                        }
                        None => {
                            let answer = prompt.rsplit("[child]\n").next().unwrap_or(prompt).trim();
                            format!("[stub] {answer}")
                        }
                    }
                }
            };
            if job == Job::Answer && self.hold_ms > 0 && prompt.contains("failover me") {
                // Hold this answer so the E2E can kill the assignee before it
                // finishes; the root should reassign instead of waiting.
                let ready = web_sys::window()
                    .and_then(|win| win.performance())
                    .map(|p| p.now() as u64 + self.hold_ms)
                    .unwrap_or(u64::MAX);
                self.held
                    .borrow_mut()
                    .push((task_id.to_owned(), Completed::Text(text), ready));
                return;
            }
            if self.test_mode && job == Job::Answer && self.tok_per_s > 0.0 {
                // Paced like a real model: one piece per interval, then the answer.
                let now = web_sys::window()
                    .and_then(|win| win.performance())
                    .map(|p| p.now() as u64)
                    .unwrap_or(0);
                let step = (1000.0 / self.tok_per_s).max(1.0) as u64;
                let chars: Vec<char> = text.chars().collect();
                let mut at = now;
                for chunk in chars.chunks(8) {
                    at += step;
                    self.paced
                        .borrow_mut()
                        .push((task_id.to_owned(), chunk.iter().collect(), at));
                }
                self.held
                    .borrow_mut()
                    .push((task_id.to_owned(), Completed::Text(text), at + step));
                return;
            }
            if self.test_mode && job == Job::Answer {
                // Emit the answer as token deltas so the UI/stream path is
                // exercised without a model download. Route jobs stay whole.
                let chars: Vec<char> = text.chars().collect();
                for chunk in chars.chunks(8) {
                    let piece: String = chunk.iter().collect();
                    self.tokens.borrow_mut().push((task_id.to_owned(), piece));
                }
            }
            self.inbox
                .borrow_mut()
                .push((task_id.to_owned(), Completed::Text(text)));
            return;
        }
        use wasm_bindgen::{JsCast as _, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        self.running += 1;
        let task_id = task_id.to_owned();
        let inbox = self.inbox.clone();
        let tokens = self.tokens.clone();

        // The chat connected the shared worker to a server: a peer's prompt must
        // not go there on this person's account.
        if super::providers::server_engine_active() {
            inbox.borrow_mut().push((
                task_id,
                Completed::Failed("this peer is not lending right now".to_owned()),
            ));
            return;
        }

        let messages = serde_json::json!([
            { "role": "system", "content": match job {
                Job::Route => "You route tasks. Reply with ONLY the requested JSON.",
                Job::Answer => "You are a helpful assistant.",
            }},
            { "role": "user", "content": prompt },
        ]);
        // A borrowed chat turn brings its own messages and decoding options (constrained UI).
        let (request, options) = match super::swarm::borrow::strip(prompt) {
            Some((m, o)) => {
                super::swarm::borrow::note_received(&m);
                (m, o)
            }
            None => (messages.to_string(), None),
        };

        let rate = self.rate.clone();

        wasm_bindgen_futures::spawn_local(async move {
            let collected = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let sink = collected.clone();
            let token_queue = tokens.clone();
            let token_task = task_id.clone();
            let on_token = Closure::<dyn FnMut(String)>::new(move |token: String| {
                token_queue
                    .borrow_mut()
                    .push((token_task.clone(), token.clone()));
                sink.borrow_mut().push_str(&token);
            });

            let started = match &options {
                Some(o) => super::browser_llm::generate_with(&request, on_token.as_ref().unchecked_ref(), o),
                None => super::browser_llm::generate(&request, on_token.as_ref().unchecked_ref()),
            };
            let outcome =
                match started {
                    Ok(promise) => match JsFuture::from(promise).await {
                        Ok(stats) => {
                            // The bridge resolves with { elapsedMs, tokens };
                            // without this the gossiped tok/s stays 0 forever
                            // and capability routing has nothing to route on.
                            let read = |key: &str| {
                                js_sys::Reflect::get(&stats, &wasm_bindgen::JsValue::from_str(key))
                                    .ok()
                                    .and_then(|v| v.as_f64())
                            };
                            if let (Some(ms), Some(tokens)) = (read("elapsedMs"), read("tokens")) {
                                let mut q = rate.borrow_mut();
                                q.enqueue(0);
                                q.start_next();
                                q.finish(ms, tokens as u32);
                            }
                            Completed::Text(collected.borrow().clone())
                        }
                        Err(err) => Completed::Failed(format!("{err:?}")),
                    },
                    Err(err) => Completed::Failed(format!("{err:?}")),
                };
            inbox.borrow_mut().push((task_id, outcome));
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start(&mut self, task_id: &str, job: Job, prompt: &str) {
        // Host stub: answer immediately so the screen is exercisable natively.
        self.running += 1;
        let text = match job {
            Job::Route => r#"{"action":"answer"}"#.to_owned(),
            Job::Answer => format!(
                "[host stub] {}",
                prompt.chars().take(80).collect::<String>()
            ),
        };
        self.done.push((task_id.to_owned(), Completed::Text(text)));
    }

    #[cfg(target_arch = "wasm32")]
    fn poll_events(&mut self) -> Vec<(TaskId, InferenceEvent)> {
        let mut out = Vec::new();
        #[cfg(target_arch = "wasm32")]
        {
            let now = web_sys::window()
                .and_then(|win| win.performance())
                .map(|p| p.now() as u64)
                .unwrap_or(u64::MAX);
            let due: Vec<_> = {
                let mut held = self.held.borrow_mut();
                let mut due = Vec::new();
                held.retain(|(task_id, done, ready)| {
                    if *ready <= now {
                        due.push((task_id.clone(), done.clone()));
                        false
                    } else {
                        true
                    }
                });
                due
            };
            for (task_id, done) in due {
                self.inbox.borrow_mut().push((task_id, done));
            }
            let mut paced = self.paced.borrow_mut();
            let mut tokens = self.tokens.borrow_mut();
            paced.retain(|(task_id, piece, ready)| {
                if *ready <= now {
                    tokens.push((task_id.clone(), piece.clone()));
                    false
                } else {
                    true
                }
            });
        }
        let tokens = std::mem::take(&mut *self.tokens.borrow_mut());
        out.extend(
            tokens
                .into_iter()
                .map(|(task_id, delta)| (task_id, InferenceEvent::Token { delta })),
        );
        let done = std::mem::take(&mut *self.inbox.borrow_mut());
        out.extend(
            done.into_iter()
                .map(|(task_id, done)| (task_id, InferenceEvent::Done(done))),
        );
        out
    }

    fn poll(&mut self) -> Vec<(TaskId, Completed)> {
        #[cfg(target_arch = "wasm32")]
        {
            let mut taken = std::mem::take(&mut *self.inbox.borrow_mut());
            self.done.append(&mut taken);
        }
        let out = std::mem::take(&mut self.done);
        self.running = self.running.saturating_sub(out.len());
        out
    }

    /// Drop whatever is queued for a task whose paid channel halted. A real
    /// generation already running in the bridge cannot be aborted (the bridge
    /// has no such call); its late events are ignored by the agent.
    fn cancel(&mut self, task_id: &str) {
        #[cfg(target_arch = "wasm32")]
        {
            self.tokens.borrow_mut().retain(|(t, _)| t != task_id);
            self.inbox.borrow_mut().retain(|(t, _)| t != task_id);
            self.held.borrow_mut().retain(|(t, _, _)| t != task_id);
            self.paced.borrow_mut().retain(|(t, _, _)| t != task_id);
        }
        self.done.retain(|(t, _)| t != task_id);
    }

    fn load(&self) -> f32 {
        if self.test_mode {
            return 0.0;
        }
        // The bridge owns the single admission queue, so every surface reports
        // the same load. On the host (no worker) fall back to the old heuristic.
        #[cfg(target_arch = "wasm32")]
        {
            crate::apps::browser_llm::queue_load()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Two concurrent generations is enough to saturate a browser tab.
            (self.running as f32 / 2.0).min(1.0)
        }
    }

    fn is_ready(&self) -> bool {
        self.test_mode || (self.ready.get() && !super::providers::server_engine_active())
    }

    fn tok_per_s(&self) -> f32 {
        if self.test_mode {
            return self.tok_per_s;
        }
        // Never advertise a speed that has not been measured.
        self.rate.borrow().tok_per_s().unwrap_or(0.0)
    }
}

/// Builds each rung of the transport chain. Rungs A and C are declared but not
/// built, and say so through [`Unimplemented`] rather than appearing to work.
struct Rungs {
    hub_url: String,
    #[cfg_attr(not(target_arch = "wasm32"), expect(dead_code))]
    relay_addr: String,
    #[cfg_attr(not(target_arch = "wasm32"), expect(dead_code))]
    signal_url: String,
    #[cfg_attr(not(target_arch = "wasm32"), expect(dead_code))]
    peer_id: String,
}

impl TransportFactory for Rungs {
    fn build(&mut self, kind: TransportKind) -> Box<dyn SwarmTransport> {
        match kind {
            TransportKind::WsHub => Box::new(WsHub::connect(&self.hub_url)),

            #[cfg(target_arch = "wasm32")]
            TransportKind::Libp2pRelay => Box::new(
                super::swarm::libp2p_relay::Libp2pRelay::connect(&self.relay_addr),
            ),

            #[cfg(target_arch = "wasm32")]
            TransportKind::WebRtcMesh => Box::new(super::swarm::webrtc_mesh::WebRtcMesh::connect(
                &self.signal_url,
                &self.peer_id,
            )),

            #[cfg_attr(target_arch = "wasm32", expect(unreachable_patterns))]
            other => Box::new(Unimplemented::new(other)),
        }
    }
}

/// libp2p multiaddr for the relay.
///
/// Must be `/wss`, not `/tls/ws`: `libp2p-websocket-websys` matches only
/// `Protocol::Ws` and `Protocol::Wss`, and silently fails to dial anything else.
/// It must also be the TLS form, because the page is HTTPS and a plain `/ws`
/// dial is blocked as mixed content -- which also surfaces only as a dial
/// failure.
fn default_relay_addr() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(host) = web_sys::window().and_then(|w| w.location().hostname().ok()) {
            if !host.is_empty() && host != "localhost" && host != "127.0.0.1" && !host.ends_with(".localhost") {
                return super::swarm::fallback::signal_spec::public_relay_addr(&host);
            }
        }
    }
    "/ip4/127.0.0.1/tcp/9090/ws".to_owned()
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct SwarmDemo {
    nickname: String,
    hub_url: String,
    relay_addr: String,
    /// Signalling for transport C. Deliberately a different host from the one
    /// serving this page -- see `webrtc_mesh`.
    signal_url: String,
    /// Which rung to begin on. Pinning A or C is how you demo a transport that
    /// the chain would otherwise never reach, because B works.
    start_kind: TransportKind,
    sessions: Vec<Session>,
    next_session_id: usize,

    #[serde(skip)]
    selected: Option<usize>,
    #[serde(skip)]
    core: Rc<RefCell<Core>>,
    #[serde(skip)]
    started_at_ms: f64,
    #[cfg(target_arch = "wasm32")]
    debug_last_time: f64,
    #[serde(skip)]
    last_cmd: String,
    /// Ask with the "use peers' files" flag (see `swarm/files.rs`).
    ask_files: bool,
    /// Team-room panel state and the member list it shows (refreshed every frame).
    #[serde(skip)]
    room_panel: super::team_rooms::PanelState,
}

impl Default for SwarmDemo {
    fn default() -> Self {
        Self {
            nickname: default_nickname(),
            hub_url: default_hub_url().unwrap_or_else(|| "ws://127.0.0.1:8787/swarm".to_owned()),
            relay_addr: default_relay_addr(),
            signal_url: "wss://<mac>.<tailnet>.ts.net:8443/signal".to_owned(),
            start_kind: TransportKind::WsHub,
            sessions: vec![Session {
                id: 1,
                title: "session 1".to_owned(),
                open: true,
                input: "What is WebAssembly?".to_owned(),
                log: Vec::new(),
                root_id: None,
            }],
            next_session_id: 2,
            selected: Some(0),
            // The tab's one session (shared with the chat), not a private one.
            core: swarm_session(),
            started_at_ms: 0.0,
            #[cfg(target_arch = "wasm32")]
            debug_last_time: 0.0,
            last_cmd: String::new(),
            ask_files: false,
            room_panel: Default::default(),
        }
    }
}

fn default_nickname() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(win) = web_sys::window() {
            if let Ok(Some(store)) = win.local_storage() {
                if let Ok(Some(name)) = store.get_item("pocagi.swarm.nickname") {
                    if !name.is_empty() {
                        return name;
                    }
                }
            }
        }
    }
    "peer".to_owned()
}

/// Per-tab keypair identity that survives a reload.
///
/// The secret seed lives in `sessionStorage` (key `pocagi.swarm.identity`), not
/// `localStorage`: localStorage is shared by every tab on an origin, so two tabs
/// would share one keypair, hence one `PeerId`, and each would treat the other's
/// traffic as its own (and the e2e tests drive several tabs as distinct peers).
/// sessionStorage is per-tab and survives refresh, so `@peer` stays meaningful.
/// Trade-off: a closed tab loses its identity; a stable cross-session identity
/// would need a user-visible "device key" in localStorage plus a per-tab
/// sub-identity, which is out of scope here.
///
/// The peer id (`identity.peer_id()`) is mirrored to `pocagi.swarm.peer_id` for
/// the e2e tests. Returns the identity; also installs it in the wire codec.
fn load_identity() -> super::swarm::identity::Identity {
    #[cfg(target_arch = "wasm32")]
    let id = {
        use super::swarm::identity::{load_or_create, Identity};
        let store = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
        match &store {
            Some(st) => load_or_create(
                || st.get_item("pocagi.swarm.identity").ok().flatten(),
                |hex| {
                    let _ = st.set_item("pocagi.swarm.identity", hex);
                },
            ),
            None => Identity::generate(),
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let id = super::swarm::identity::Identity::generate();
    #[cfg(target_arch = "wasm32")]
    if let Some(Ok(Some(st))) = web_sys::window().map(|w| w.session_storage()) {
        let _ = st.set_item("pocagi.swarm.peer_id", &id.peer_id());
    }
    id
}

/// Value of query parameter `key` in a `location.search`-style string, with or
/// without the leading `?`. Percent-escapes and `+` are decoded. The first
/// occurrence wins; a bare `key` with no `=` yields `Some("")`.
fn query_param(search: &str, key: &str) -> Option<String> {
    search
        .strip_prefix('?')
        .unwrap_or(search)
        .split('&')
        .find_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (k == key).then(|| percent_decode(v))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The timer skips a tick when the frame loop pumped this recently.
#[cfg(target_arch = "wasm32")]
const TIMER_MIN_GAP_MS: u64 = 200;

/// Cap on queued log lines / consumer events: bounded even when nobody drains.
const MAX_QUEUED: usize = 2_000;

/// What the session produced for a consumer (the chat): its own roots' agent
/// actions, and inbound envelopes it cares about (widget ops, assignments).
pub(crate) enum SessionEvent {
    Action(Action),
    Inbound(Envelope),
}

/// One consumer's event queue; actions are routed to it by root id.
struct Consumer {
    id: u64,
    roots: std::collections::HashSet<TaskId>,
    queue: Vec<SessionEvent>,
}

/// A finished vote, for the task tree badge and the test snapshot.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MergedInfo {
    pub root_id: TaskId,
    pub agreement: String,
    pub voters: usize,
}

/// A model that is never ready: a requester-only session asks, never answers.
/// (Until the demo window's real model is loaded into the same session.)
pub(crate) fn requester_only_model() -> LocalModel {
    let m = LocalModel::new(false, 0, 0.0);
    m.ready.set(false);
    m
}

/// Everything the swarm needs to make progress without the UI. ONE per tab,
/// shared (`Rc<RefCell>`, see [`swarm_session`]) between the demo window, the
/// chat, the egui frame and the web timer.
#[derive(Default)]
pub(crate) struct Core {
    pub(crate) agent: Option<Agent>,
    model: Option<LocalModel>,
    pub(crate) chain: Option<Chain>,
    factory: Option<Box<dyn TransportFactory>>,
    tree: Vec<TaskNode>,
    status: String,
    jitter: f32,
    last_now_ms: u64,
    last_tick_ms: u64,
    /// Log lines for session windows, drained by the UI (bounded).
    events: Vec<(TaskId, Line)>,
    merged: Vec<MergedInfo>,
    consumers: Vec<Consumer>,
    next_consumer: u64,
    /// The demo window has joined (it shows the connected toolbar).
    demo_joined: bool,
    /// The model is the never-ready stand-in: this peer only asks.
    requester_only: bool,
    /// Team-room members as of the last pump (empty outside a team room).
    members: Vec<super::team_rooms::Member>,
    /// Paid lane (mock credits): price this peer sells Priority at, millicredits
    /// per 1000 tokens (0 = the default), and the most it pays when it buys.
    #[cfg(feature = "swarm-paid")]
    sell_price_mc: u32,
    #[cfg(feature = "swarm-paid")]
    buy_max_price_mc: u32,
}

/// Default Priority price: 0.04 credits per 1000 tokens.
#[cfg(feature = "swarm-paid")]
pub(crate) const DEFAULT_SELL_PRICE_MC: u32 = 40;
/// Default most a buyer pays per 1000 tokens.
#[cfg(feature = "swarm-paid")]
pub(crate) const DEFAULT_BUY_MAX_PRICE_MC: u32 = 100;

thread_local! {
    static SESSION: Rc<RefCell<Core>> = Rc::new(RefCell::new(Core::idle()));
    #[cfg(target_arch = "wasm32")]
    static TICKER: RefCell<Option<super::swarm::ticker::Ticker>> = const { RefCell::new(None) };
    static PEER: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Secret seed of this tab's identity, kept so the paid lane can sign
    /// vouchers and receipts with the same key as the wire codec.
    #[cfg(feature = "swarm-paid")]
    static IDENTITY_SEED: std::cell::Cell<Option<[u8; 32]>> = const { std::cell::Cell::new(None) };
}

/// The tab's one swarm session, created lazily by whoever asks first (the demo
/// window or the chat). It starts idle; [`Core::start`] connects it. On the web
/// the first call also starts the single frame-independent ticker.
pub(crate) fn swarm_session() -> Rc<RefCell<Core>> {
    let core = SESSION.with(Rc::clone);
    #[cfg(target_arch = "wasm32")]
    TICKER.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            let core = Rc::clone(&core);
            *t = super::swarm::ticker::Ticker::start(250, move || {
                // The UI may be mid-frame (borrow held): then it is ticking
                // anyway. Skip if a frame ticked very recently too.
                let Ok(mut core) = core.try_borrow_mut() else {
                    return;
                };
                let now = js_sys::Date::now() as u64;
                if core.agent.is_some() && now.saturating_sub(core.last_tick_ms) >= TIMER_MIN_GAP_MS
                {
                    core.pump(now);
                }
            });
        }
    });
    core
}

/// The team room's members as of the last pump (empty outside a team room). For the chat's model picker.
pub(crate) fn room_members() -> Vec<super::team_rooms::Member> {
    swarm_session().borrow().members.clone()
}

/// This tab's one signed peer id (installed in the wire codec on first use).
pub(crate) fn session_peer_id() -> String {
    PEER.with(|p| {
        p.borrow_mut()
            .get_or_insert_with(|| {
                let id = load_identity();
                let peer = id.peer_id();
                // A team room's secret must be in the sealing layer before the first envelope.
                super::team_rooms::install();
                #[cfg(feature = "swarm-paid")]
                IDENTITY_SEED.with(|s| s.set(Some(id.to_bytes())));
                super::swarm::identity::wire::set_identity(id);
                peer
            })
            .clone()
    })
}

/// Builds the rungs a requester-only session can use: the same-origin hub.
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

impl Core {
    fn idle() -> Self {
        Self {
            status: "not connected".to_owned(),
            jitter: 0.37,
            ..Self::default()
        }
    }

    /// Connected: an agent and a transport chain exist.
    pub(crate) fn is_started(&self) -> bool {
        self.agent.is_some() && self.chain.is_some()
    }

    /// Connect the session. The agent, model and transport are the session's
    /// single ones from here on.
    pub(crate) fn start(
        &mut self,
        agent: Agent,
        model: LocalModel,
        mut factory: Box<dyn TransportFactory>,
        kind: TransportKind,
        requester_only: bool,
    ) {
        let mut agent = agent;
        agent.set_library(super::swarm::files::shared_library());
        #[cfg(feature = "swarm-paid")]
        self.setup_paid(&mut agent);
        self.chain = Some(Chain::start_at(kind, factory.as_mut()));
        self.factory = Some(factory);
        self.agent = Some(agent);
        self.model = Some(model);
        self.requester_only = requester_only;
        self.status = "connecting".to_owned();
    }

    /// Connect as a requester-only peer on the same-origin hub (the chat, when
    /// the demo window has not joined). Its model stays never-ready until the
    /// demo window loads one into this same session.
    pub(crate) fn start_requester_only(&mut self, hub_url: String) {
        let agent = Agent::new(
            session_peer_id(),
            "chat".to_owned(),
            super::llm::ModelConfig::default().model_id,
        );
        self.start(
            agent,
            requester_only_model(),
            Box::new(HubOnly { url: hub_url }),
            TransportKind::WsHub,
            true,
        );
    }

    /// The experimental paid lane: only with `paid=1` in the page URL. Test mode
    /// also reads `sell=<price>` (sell Priority) and `priority=1` (buy it).
    #[cfg(feature = "swarm-paid")]
    fn setup_paid(&mut self, agent: &mut Agent) {
        let search = SwarmDemo::swarm_search();
        if query_param(&search, "paid").as_deref() != Some("1") || agent.paid_enabled() {
            return;
        }
        let Some(seed) = IDENTITY_SEED.with(std::cell::Cell::get) else {
            return;
        };
        agent.enable_paid(super::swarm::identity::Identity::from_bytes(&seed));
        if query_param(&search, "test").as_deref() == Some("1") {
            if let Some(p) = query_param(&search, "sell") {
                self.sell_price_mc = p.parse().ok().filter(|p| *p > 0).unwrap_or(DEFAULT_SELL_PRICE_MC);
                agent.set_sell(Some(self.sell_price_mc));
            }
            if query_param(&search, "priority").as_deref() == Some("1") {
                self.buy_max_price_mc = query_param(&search, "max_price")
                    .and_then(|p| p.parse().ok())
                    .filter(|p| *p > 0)
                    .unwrap_or(DEFAULT_BUY_MAX_PRICE_MC);
                agent.set_buy(Some(super::swarm::paid::BuyTerms { max_price_per_1k: self.buy_max_price_mc, session: false }));
            }
        }
    }

    /// The paid lane's totals, when this peer has it on (`paid=1`).
    #[cfg(feature = "swarm-paid")]
    pub(crate) fn paid_view(&self) -> Option<super::swarm::paid::PaidView> {
        self.agent.as_ref().map(Agent::paid_view).filter(|v| v.enabled)
    }

    /// "Sell idle GPU": serve the Priority lane at `price_mc` per 1000 tokens.
    #[cfg(feature = "swarm-paid")]
    pub(crate) fn set_selling(&mut self, on: bool, price_mc: u32) {
        self.sell_price_mc = price_mc.max(1);
        if let Some(a) = self.agent.as_mut() {
            a.set_sell(on.then_some(self.sell_price_mc));
        }
    }

    /// Chat toggle: ask for the Priority lane (`true`) or the Free swarm.
    #[cfg(feature = "swarm-paid")]
    pub(crate) fn set_priority(&mut self, on: bool) {
        if self.buy_max_price_mc == 0 {
            self.buy_max_price_mc = DEFAULT_BUY_MAX_PRICE_MC;
        }
        let terms = on.then(|| super::swarm::paid::BuyTerms { max_price_per_1k: self.buy_max_price_mc, session: false });
        if let Some(a) = self.agent.as_mut() {
            a.set_buy(terms);
        }
    }

    /// Register a consumer; returns its id.
    pub(crate) fn attach(&mut self) -> u64 {
        self.next_consumer += 1;
        self.consumers.push(Consumer {
            id: self.next_consumer,
            roots: Default::default(),
            queue: Vec::new(),
        });
        self.next_consumer
    }

    pub(crate) fn detach(&mut self, consumer: u64) {
        self.consumers.retain(|c| c.id != consumer);
    }

    /// Everything routed to `consumer` since the last call.
    pub(crate) fn take_events(&mut self, consumer: u64) -> Vec<SessionEvent> {
        self.consumers
            .iter_mut()
            .find(|c| c.id == consumer)
            .map(|c| std::mem::take(&mut c.queue))
            .unwrap_or_default()
    }

    /// Submit a root task through the session's agent on behalf of `consumer`,
    /// which then receives that root's actions. `None` when not connected or
    /// the agent produced no root.
    pub(crate) fn submit_root(
        &mut self,
        consumer: u64,
        text: String,
        target: Option<String>,
        now: u64,
    ) -> Option<TaskId> {
        let agent = self.agent.as_mut()?;
        let actions = agent.submit(text, target, now);
        let mut root = agent.last_root_id().map(str::to_owned);
        for a in &actions {
            if let Action::Publish(env) = a {
                root = Some(env.root_id.clone());
            }
        }
        let root = root?;
        if let Some(c) = self.consumers.iter_mut().find(|c| c.id == consumer) {
            c.roots.insert(root.clone());
        }
        self.handle_actions(actions, now);
        Some(root)
    }

    /// Stop waiting on a root: tell the swarm, stop routing it.
    pub(crate) fn cancel_root(&mut self, root_id: &str, now: u64) {
        let actions = self
            .agent
            .as_mut()
            .map(|a| a.cancel(root_id))
            .unwrap_or_default();
        for c in &mut self.consumers {
            c.roots.remove(root_id);
        }
        // Publishes only: the cancelling consumer no longer wants the rest.
        let publishes = actions
            .into_iter()
            .filter(|a| matches!(a, Action::Publish(_)))
            .collect();
        self.handle_actions(publishes, now);
    }

    /// (peers when up, reason when down).
    pub(crate) fn health(&mut self) -> (Option<usize>, Option<String>) {
        let Some(chain) = self.chain.as_mut() else {
            return (None, Some("not connected".to_owned()));
        };
        match chain.active().health() {
            TransportHealth::Up { peers } => (Some(peers), None),
            // A dead rung escalates on the next pump; only a dead end is final.
            TransportHealth::Down { reason } if chain.is_dead_end() => (None, Some(reason)),
            TransportHealth::Connecting | TransportHealth::Down { .. } => (None, None),
        }
    }

    /// Publish a shared-widget message as a `Kind::Widget` envelope (signed by
    /// the session identity on the wire).
    pub(crate) fn publish_widget(&mut self, me: &str, msg_id: String, payload: Payload, now: u64) {
        let env = Envelope {
            task_id: msg_id.clone(),
            root_id: msg_id.clone(),
            msg_id,
            kind: Kind::Widget,
            origin: me.to_owned(),
            target: None,
            hops: 0,
            max_hops: 1,
            deadline: now + 3_600_000,
            path: vec![me.to_owned()],
            payload,
        };
        if let Some(chain) = self.chain.as_mut() {
            chain.active().publish(&env);
        }
    }

    /// The `merged` array of the test snapshot.
    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    fn merged_json(&self) -> Vec<serde_json::Value> {
        self.merged
            .iter()
            .map(|m| {
                serde_json::json!({
                    "root_id": m.root_id,
                    "agreement": m.agreement,
                    "voters": m.voters,
                })
            })
            .collect()
    }

    /// Hand `action` to the consumer that owns its root, and drop the root's
    /// claim once it closes.
    fn route_to_consumers(&mut self, action: &Action) {
        let root = match action {
            Action::Show { root_id, .. }
            | Action::Partial { root_id, .. }
            | Action::Closed { root_id, .. }
            | Action::Merged { root_id, .. } => root_id,
            Action::Publish(_) => return,
        };
        for c in &mut self.consumers {
            if c.roots.contains(root) {
                if c.queue.len() < MAX_QUEUED {
                    c.queue.push(SessionEvent::Action(action.clone()));
                }
                if matches!(action, Action::Closed { .. }) {
                    c.roots.remove(root);
                }
            }
        }
    }

    /// Publish, record in the tree and the demo log, and route to consumers.
    fn handle_actions(&mut self, actions: Vec<Action>, now: u64) {
        let me = self
            .agent
            .as_ref()
            .map(|a| a.peer_id.clone())
            .unwrap_or_default();
        for action in actions {
            if let Action::Publish(env) = action {
                SwarmDemo::note_publish(&mut self.tree, &env);
                SwarmDemo::note_offer(&mut self.tree, &env);
                SwarmDemo::note_assign(&mut self.tree, &env, now);
                SwarmDemo::note_renew(&mut self.tree, &env, now);
                if let Some(chain) = self.chain.as_mut() {
                    chain.active().publish(&env);
                }
                continue;
            }
            self.route_to_consumers(&action);
            match action {
                Action::Publish(_) => {}
                Action::Show {
                    root_id,
                    task_id,
                    by,
                    text,
                } => {
                    SwarmDemo::note_result(&mut self.tree, &task_id, &by);
                    let final_line = Line {
                        who: short(&by),
                        text,
                        local: by == me,
                        task_id: Some(task_id),
                        partial: false,
                    };
                    // Keep the partial lines visible: the final is a
                    // separate line, not a replacement for the stream.
                    self.events.push((root_id, final_line));
                }
                Action::Partial {
                    root_id,
                    task_id,
                    by,
                    text,
                } => {
                    // Append every partial instead of rewriting the last
                    // one, so the UI keeps the partial lines on screen.
                    self.events.push((
                        root_id,
                        Line {
                            who: short(&by),
                            text,
                            local: by == me,
                            task_id: Some(task_id),
                            partial: true,
                        },
                    ));
                }
                Action::Closed { root_id, reason } => {
                    for node in &mut self.tree {
                        if node.root_id == root_id {
                            node.state = NodeState::Closed(reason);
                            // A closed task has no live lease to count down.
                            node.lease_expires_ms = None;
                        }
                    }
                    self.events.push((
                        root_id,
                        Line {
                            who: "swarm".to_owned(),
                            text: format!("— closed: {reason:?}"),
                            local: false,
                            task_id: None,
                            partial: false,
                        },
                    ));
                }
                Action::Merged {
                    root_id,
                    reply,
                    agreement,
                    voters,
                } => {
                    SwarmDemo::note_result(&mut self.tree, &root_id, &me);
                    self.merged.retain(|m| m.root_id != root_id);
                    self.merged.push(MergedInfo {
                        root_id: root_id.clone(),
                        agreement: agreement.clone(),
                        voters,
                    });
                    if self.merged.len() > 200 {
                        self.merged.remove(0);
                    }
                    // The vote badge, then the medoid reply itself (verbatim).
                    self.events.push((
                        root_id.clone(),
                        Line {
                            who: "swarm".to_owned(),
                            text: format!("🗳 {agreement}"),
                            local: false,
                            task_id: None,
                            partial: false,
                        },
                    ));
                    self.events.push((
                        root_id.clone(),
                        Line {
                            who: short(&me),
                            text: reply,
                            local: true,
                            task_id: Some(root_id),
                            partial: false,
                        },
                    ));
                }
            }
        }
        if self.events.len() > MAX_QUEUED {
            let excess = self.events.len() - MAX_QUEUED;
            self.events.drain(..excess);
        }
    }

    /// Advance the swarm once. Called from the UI frame and, on the web, from
    /// a timer that keeps running while the tab is hidden.
    pub(crate) fn pump(&mut self, now: u64) {
        self.last_now_ms = now;
        self.last_tick_ms = now;
        // Team room: gossip this device's capability and refresh the member list.
        let caps = super::team_rooms::local_caps();
        let ready = self.model.as_ref().is_some_and(|m| m.is_ready());
        match self.agent.as_mut() {
            Some(agent) => {
                agent.set_room_caps(caps.clone());
                self.members = match &caps {
                    Some(_) => super::team_rooms::members(agent, caps.as_ref(), ready, now),
                    None => Vec::new(),
                };
            }
            None => self.members.clear(),
        }
        let want_inbound = !self.consumers.is_empty();
        let mut inbound = Vec::new();
        let actions = {
            let (Some(agent), Some(model), Some(chain), Some(factory)) = (
                self.agent.as_mut(),
                self.model.as_mut(),
                self.chain.as_mut(),
                self.factory.as_mut(),
            ) else {
                return;
            };

            // A dead rung escalates to the next one rather than sitting there.
            if let Some(moved_to) = chain.maybe_escalate(factory.as_mut()) {
                log::warn!("swarm transport escalated to {}", moved_to.label());
            }
            let transport = chain.active();

            let mut actions = Vec::new();
            for env in transport.drain() {
                // Record inbound tasks/offers too, not just ones we publish: otherwise a
                // peer doing all the work shows an empty task tree.
                SwarmDemo::note_publish(&mut self.tree, &env);
                SwarmDemo::note_offer(&mut self.tree, &env);
                SwarmDemo::note_assign(&mut self.tree, &env, now);
                SwarmDemo::note_renew(&mut self.tree, &env, now);
                if want_inbound && matches!(env.kind, Kind::Widget | Kind::Claim | Kind::Assign) {
                    inbound.push(env.clone());
                }
                actions.extend(agent.on_envelope(env, model, now, self.jitter));
            }
            actions.extend(agent.tick(model, now));
            // The paid lane's wallet calls run right here, so a hold exists
            // before the next envelope is handled.
            #[cfg(feature = "swarm-paid")]
            actions.extend(super::swarm::paid::pump_wallet(agent, &mut super::billing_bridge::HostWallet));
            actions
        };

        for env in inbound {
            for c in &mut self.consumers {
                if c.queue.len() < MAX_QUEUED {
                    c.queue.push(SessionEvent::Inbound(env.clone()));
                }
            }
        }
        self.handle_actions(actions, now);

        let (Some(chain), Some(_)) = (self.chain.as_mut(), self.agent.as_ref()) else {
            return;
        };
        let transport = chain.active();
        let live_name = transport.name();
        let health = transport.health();
        let kind = chain.kind();
        let tried = chain.exhausted().len();
        self.status = match health {
            TransportHealth::Connecting => format!("connecting via {live_name}"),
            TransportHealth::Up { peers } => {
                let via = if tried == 0 {
                    String::new()
                } else {
                    format!(" (after {tried} failed)")
                };
                format!("{} [{live_name}] · members {peers}{via}", kind.label())
            }
            TransportHealth::Down { reason } => {
                format!("{} down: {reason}", kind.label())
            }
        };
        // Without this, escalating past a rung discards the only explanation of
        // what actually went wrong.
        if !chain.exhausted().is_empty() {
            let trail = chain
                .exhausted()
                .iter()
                .map(|(k, why)| format!("{}: {why}", k.label()))
                .collect::<Vec<_>>()
                .join(" | ");
            self.status = format!("{} — tried {trail}", self.status);
        }
    }
}

impl SwarmDemo {
    fn now_ms(&self, ctx: &egui::Context) -> u64 {
        #[cfg(target_arch = "wasm32")]
        {
            // Wall clock: shared with the frame-independent timer, which has no
            // egui context to read a time from.
            let _ = ctx;
            return js_sys::Date::now() as u64;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // egui's monotonic time, offset so the value is a plausible clock.
            (self.started_at_ms + ctx.input(|i| i.time) * 1000.0) as u64
        }
    }

    fn connect(&mut self) {
        let peer_id = session_peer_id();
        // Test mode injects a ready canned model so the transport/lease path can
        // be driven in a browser without downloading weights.
        let test_mode = Self::swarm_test_mode();
        let search = Self::swarm_search();
        {
            use super::swarm::identity::wire::{set_forge, Forge};
            // Forgery hooks are inert outside test mode.
            set_forge(if test_mode {
                match query_param(&search, "forge").as_deref() {
                    Some("1") => Some(Forge::WrongKey),
                    Some("tamper") => Some(Forge::Tamper),
                    _ => None,
                }
            } else {
                None
            });
        }
        let mut core = self.core.borrow_mut();
        // Joining a session the chat already opened keeps its agent, identity
        // and transport (one connection per tab); only the model, nickname and
        // test knobs are upgraded.
        let existing = core.agent.is_some() && core.chain.is_some();
        let mut agent = match core.agent.take() {
            Some(a) if existing => a,
            _ => Agent::new(
                peer_id.clone(),
                self.nickname.clone(),
                // Must match what is actually loaded: peers route on this.
                super::llm::ModelConfig::default().model_id,
            ),
        };
        agent.nickname.clone_from(&self.nickname);
        agent.set_library(super::swarm::files::shared_library());
        if test_mode {
            if let Some(seed) = query_param(&search, "files").filter(|v| !v.trim().is_empty()) {
                let lib = super::swarm::files::shared_library();
                if lib.borrow().is_empty() {
                    *lib.borrow_mut() = super::swarm::files::seed_library(&seed);
                }
            }
            // Test/demo-only overrides: a short lease for failover E2E, and
            // plan_first=0 to exercise the offer/assign path instead of the
            // root planning locally.
            let lease_ms = query_param(&search, "lease_ms")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(60_000);
            super::swarm::agent::set_lease_ms(&mut agent, lease_ms);
            let plan_first = query_param(&search, "plan_first")
                .map(|v| v != "0")
                .unwrap_or(true);
            if plan_first {
                // Root-side planning: the root routes locally, then owns its
                // children (or falls back to offering an answer-only task).
                agent.set_plan_first(true);
            }
        }
        let hold_ms = query_param(&search, "hold_ms")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        // Test pacing: only in a build made with the `test-hooks` feature (never a release build).
        let tok_per_s = query_param(&search, "tok_per_s")
            .filter(|_| cfg!(feature = "test-hooks"))
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(120.0);
        let model = LocalModel::new(test_mode, hold_ms, tok_per_s);
        if existing {
            core.agent = Some(agent);
            // Swap the stand-in for the demo's model; the transport stays.
            if core.requester_only {
                core.model = Some(model);
                core.requester_only = false;
            }
        } else {
            #[cfg(target_arch = "wasm32")]
            if let Some(host) = web_sys::window().and_then(|w| w.location().hostname().ok()) {
                // A saved pre-tunnel default (`<host>:8443`) is unreachable for public visitors.
                if let Some(new) = super::swarm::fallback::signal_spec::upgrade_stored_relay(&self.relay_addr, &host) {
                    self.relay_addr = new;
                }
            }
            let rungs = Rungs {
                hub_url: self.hub_url.clone(),
                relay_addr: self.relay_addr.clone(),
                signal_url: self.signal_url.clone(),
                peer_id: peer_id.clone(),
            };
            // A team room signals only over transport C, in its own derived room: the hub and the
            // libp2p relay rungs are room-less broadcast media that would show members to outsiders.
            let kind = if super::team_rooms::active_team().is_some() { TransportKind::WebRtcMesh } else { self.start_kind };
            core.start(agent, model, Box::new(rungs), kind, false);
        }
        core.demo_joined = true;
    }

    fn pump(&mut self, ctx: &egui::Context) {
        let now = self.now_ms(ctx);
        self.core.borrow_mut().pump(now);
        self.drain_events();
        // Keep gossip and generation flowing without user input.
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    /// The room panel's choice: create, join or leave (each reloads the page into the new room).
    fn room_action(act: super::team_rooms::PanelAction) {
        use super::team_rooms::{self as rooms, PanelAction};
        match act {
            PanelAction::None => {}
            PanelAction::Create => rooms::join_and_reload(&rooms::generate()),
            PanelAction::Join(spec) => rooms::join_and_reload(&spec),
            PanelAction::Leave => rooms::leave_and_reload(),
        }
    }

    /// Move log lines produced by the (possibly timer-driven) core into the
    /// session windows.
    fn drain_events(&mut self) {
        let events = std::mem::take(&mut self.core.borrow_mut().events);
        for (root_id, line) in events {
            for session in &mut self.sessions {
                if session.root_id.as_deref() == Some(root_id.as_str()) {
                    session.log.push(line.clone());
                }
            }
        }
    }

    fn note_publish(tree: &mut Vec<TaskNode>, env: &Envelope) {
        if !matches!(env.kind, Kind::Task | Kind::Offer) {
            return;
        }
        if tree
            .iter()
            .any(|n| n.root_id == env.root_id && n.task_id == env.task_id)
        {
            return;
        }
        let label = match &env.payload {
            Payload::Offer { text, .. } => text.clone(),
            Payload::Opine { topic } => topic.clone(),
            Payload::Chunk { chunk, instruction } => format!("{instruction}\n\n{chunk}"),
            Payload::Call { cap, args } => format!("{cap:?}: {args}"),
            _ => String::new(),
        };
        // The wire text may carry the private-files marker; a person must not see it.
        let label = super::swarm::borrow::for_display(super::swarm::files::for_display(&label));
        tree.push(TaskNode {
            root_id: env.root_id.clone(),
            task_id: env.task_id.clone(),
            parent: env.path.last().cloned().filter(|_| env.hops > 0),
            label: label.chars().take(60).collect(),
            by: None,
            assignee: None,
            attempt: 0,
            lease_expires_ms: None,
            lease_len_ms: 0,
            event: String::new(),
            state: NodeState::Pending,
        });
    }

    fn task_node<'a>(
        tree: &'a mut Vec<TaskNode>,
        root_id: &str,
        task_id: &str,
    ) -> &'a mut TaskNode {
        let index = match tree
            .iter()
            .position(|n| n.root_id == root_id && n.task_id == task_id)
        {
            Some(i) => i,
            None => {
                tree.push(TaskNode {
                    root_id: root_id.to_owned(),
                    task_id: task_id.to_owned(),
                    parent: None,
                    label: String::new(),
                    by: None,
                    assignee: None,
                    attempt: 0,
                    lease_expires_ms: None,
                    lease_len_ms: 0,
                    event: String::new(),
                    state: NodeState::Pending,
                });
                tree.len() - 1
            }
        };
        &mut tree[index]
    }

    /// An Offer starts a node. A higher attempt means the previous lease
    /// expired and the root is reassigning, so clear the old lease/assignee.
    fn note_offer(tree: &mut Vec<TaskNode>, env: &Envelope) {
        let Payload::Offer { text, attempt, .. } = &env.payload else {
            return;
        };
        let node = Self::task_node(tree, &env.root_id, &env.task_id);
        if node.label.is_empty() {
            node.label = super::swarm::files::for_display(text).chars().take(60).collect();
        }
        if *attempt > node.attempt {
            node.event = if node.attempt > 0 {
                format!("lease expired → reassigned attempt {attempt}")
            } else {
                format!("offered attempt {attempt}")
            };
            node.attempt = *attempt;
            node.assignee = None;
            node.lease_expires_ms = None;
        }
    }

    fn note_assign(tree: &mut Vec<TaskNode>, env: &Envelope, now_ms: u64) {
        let Payload::Assign { attempt, lease_ms, .. } = &env.payload else {
            return;
        };
        let assignee = env.target.clone().unwrap_or_else(|| env.origin.clone());
        let node = Self::task_node(tree, &env.root_id, &env.task_id);
        node.assignee = Some(short(&assignee).to_owned());
        node.attempt = *attempt;
        node.lease_len_ms = *lease_ms;
        node.lease_expires_ms = Some(now_ms.saturating_add(*lease_ms));
        node.event = format!("assigned attempt {attempt} to {}", short(&assignee));
        if !matches!(node.state, NodeState::Closed(_)) {
            node.state = NodeState::Pending;
        }
    }

    /// A `RenewAck` extends the lease of the current attempt. The root's
    /// `expires_ms` is on the root's clock, so when the grant length is known
    /// the deadline is re-based on ours.
    fn note_renew(tree: &mut [TaskNode], env: &Envelope, now_ms: u64) {
        let Payload::RenewAck {
            task_id,
            attempt,
            expires_ms, ..
        } = &env.payload
        else {
            return;
        };
        let Some(node) = tree
            .iter_mut()
            .find(|n| n.root_id == env.root_id && n.task_id == *task_id)
        else {
            return;
        };
        if node.state != NodeState::Pending || node.attempt != *attempt {
            return;
        }
        node.lease_expires_ms = Some(if node.lease_len_ms > 0 {
            now_ms.saturating_add(node.lease_len_ms)
        } else {
            *expires_ms
        });
    }

    fn note_result(tree: &mut [TaskNode], task_id: &str, by: &str) {
        if let Some(node) = tree.iter_mut().find(|n| n.task_id == task_id) {
            node.by = Some(short(by));
            if node.state == NodeState::Pending {
                node.state = NodeState::Answered;
                node.lease_expires_ms = None;
            }
        }
    }

    /// Resolve a leading `@mention` in the input, returning the target peer and
    /// the remaining prompt text.
    fn split_mention(&self, input: &str) -> (Option<String>, String) {
        let trimmed = input.trim_start();
        if !trimmed.starts_with('@') {
            return (None, input.to_owned());
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let mention = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().to_owned();

        match self
            .core
            .borrow()
            .agent
            .as_ref()
            .and_then(|a| a.peers.resolve(mention))
        {
            Some(peer) => (Some(peer.peer_id.clone()), rest),
            // An unresolved mention is left in the text rather than silently
            // broadcast, so a typo is visible instead of quietly changing meaning.
            None => (None, input.to_owned()),
        }
    }

    fn swarm_search() -> String {
        #[cfg(target_arch = "wasm32")]
        {
            web_sys::window()
                .and_then(|win| win.location().search().ok())
                .unwrap_or_default()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            String::new()
        }
    }

    fn swarm_test_mode() -> bool {
        query_param(&Self::swarm_search(), "test").as_deref() == Some("1")
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn room_json(&self) -> serde_json::Value {
        let Some(spec) = super::team_rooms::active() else {
            return serde_json::Value::Null;
        };
        serde_json::json!({
            "name": spec.name,
            "team": spec.is_team(),
            "invite": spec.is_team().then(|| spec.invite(&super::team_rooms::page_base())),
            "transport_room": spec.transport_room(),
            "lending": super::team_rooms::lending(),
            "webgpu": super::team_rooms::gpu_ok(),
            "members": self.core.borrow().members.iter().map(|m| serde_json::json!({
                "id": m.peer_id, "short": m.short_id, "nickname": m.nickname, "me": m.me,
                "webgpu": m.webgpu, "lending": m.lending, "model_ready": m.model_ready, "tier": m.tier,
            })).collect::<Vec<_>>(),
        })
    }

    /// What the model picker would offer a browser like this one.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn borrow_json(&self) -> serde_json::Value {
        use super::team_rooms::{BorrowOffer, borrow_offer};
        match borrow_offer(super::team_rooms::gpu_ok(), &self.core.borrow().members) {
            BorrowOffer::NotNeeded => serde_json::json!({ "offer": "not_needed" }),
            BorrowOffer::NoLender => serde_json::json!({ "offer": "no_lender" }),
            BorrowOffer::Available { peer_id, label } => serde_json::json!({ "offer": "available", "peer": peer_id, "label": label }),
        }
    }

    /// Per-peer roles for the test snapshot (`[{id, role}]`, strongest first).
    #[cfg(target_arch = "wasm32")]
    fn roles_json(agent: Option<&super::swarm::agent::Agent>) -> serde_json::Value {
        #[cfg(feature = "swarm-leases")]
        if let Some(a) = agent {
            let now = js_sys::Date::now() as u64;
            return serde_json::Value::Array(
                a.roles(now)
                    .into_iter()
                    .map(|(id, r)| serde_json::json!({ "id": id, "role": format!("{r:?}") }))
                    .collect(),
            );
        }
        let _ = agent;
        serde_json::Value::Array(Vec::new())
    }

    /// The paid lane's totals for the snapshot (`null` unless `paid=1`).
    #[cfg(target_arch = "wasm32")]
    fn paid_json(core: &Core) -> serde_json::Value {
        #[cfg(feature = "swarm-paid")]
        if let Some(v) = core.paid_view() {
            return serde_json::json!({
                "selling": v.selling,
                "price_per_1k": v.price_per_1k,
                "buying_priority": v.buying_priority,
                "balance_mc": v.balance_mc,
                "earned_mc": v.earned_mc,
                "spent_mc": v.spent_mc,
                "served_priority": v.served_priority,
                "served_free": v.served_free,
                "open_channels": v.open_channels,
                "links": v.links,
            });
        }
        let _ = core;
        serde_json::Value::Null
    }

    /// JSON snapshot for the browser smoke test: peers, task tree, logs.
    #[cfg(target_arch = "wasm32")]
    fn debug_snapshot_json(&self, search: &str) -> String {
        let core = self.core.borrow();
        let peers = core
            .agent
            .as_ref()
            .map(|a| {
                a.peers
                    .sorted()
                    .iter()
                    .map(|p| {
                        serde_json::json!({
                            "id": p.peer_id,
                            "nickname": p.nickname,
                            "model_ready": p.model_ready,
                            "load": p.load,
                            "tok_per_s": p.tok_per_s,
                            "lane": format!("{:?}", p.lane).to_lowercase(),
                            "price_per_1k": p.price_per_1k,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let tree = core
            .tree
            .iter()
            .map(|n| {
                let state = if matches!(n.state, NodeState::Pending) {
                    "pending"
                } else if matches!(n.state, NodeState::Answered) {
                    "answered"
                } else {
                    "closed"
                };
                serde_json::json!({
                    "root_id": n.root_id,
                    "task_id": n.task_id,
                    "label": n.label,
                    "assignee": n.assignee,
                    "attempt": n.attempt,
                    "lease_expires_ms": n.lease_expires_ms,
                    "event": n.event,
                    "state": state,
                })
            })
            .collect::<Vec<_>>();
        let sessions = self
            .sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "root_id": s.root_id,
                    "log": s.log.iter().map(|l| serde_json::json!({
                        "who": l.who,
                        "text": l.text,
                        "local": l.local,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
        serde_json::to_string(&serde_json::json!({
            "status": core.status,
            "has_agent": core.agent.is_some(),
            "has_chain": core.chain.is_some(),
            "in_flight": core.agent.as_ref().map(|a| a.in_flight().len()).unwrap_or(0),
            "files_count": super::swarm::files::shared_library().borrow().len(),
            "grounded_answers": core.agent.as_ref().map(|a| a.grounded_answers()).unwrap_or(0),
            "streams": core.agent.as_ref().map(|a| a.stream_count()).unwrap_or(0),
            "partials": core.agent.as_ref().map(|a| a.partials_seen()).unwrap_or(0),
            "declines": core
                .agent
                .as_ref()
                .map(|a| {
                    a.declines
                        .iter()
                        .rev()
                        .take(5)
                        .map(|(t, r)| (t.clone(), format!("{r:?}")))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            "action": query_param(&search, "action"),
            "last_cmd": self.last_cmd.clone(),
            "paid": Self::paid_json(&core),
            "dropped_unsigned": super::swarm::identity::wire::stats().0,
            "dropped_forged": super::swarm::identity::wire::stats().1,
            "dropped_undecryptable": super::swarm::crypto::stats().dropped_undecryptable,
            "dropped_foreign_close": core.agent.as_ref().map_or(0, |a| a.foreign_closes_dropped()),
            "sealed": super::swarm::crypto::stats().sealed,
            "opened": super::swarm::crypto::stats().opened,
            "sealed_required": cfg!(feature = "swarm-sealed"),
            "roles": Self::roles_json(core.agent.as_ref()),
            "room": self.room_json(),
            "borrow": self.borrow_json(),
            "borrow_received": super::swarm::borrow::received(),
            "signed_required": cfg!(feature = "swarm-signed"),
            "search": search,
            "peers": peers,
            "tree": tree,
            "merged": core.merged_json(),
            "sessions": sessions,
        }))
        .unwrap_or_default()
    }

    /// Drives the debug hooks and refreshes the snapshot for browser tests.
    ///
    /// Commands and snapshots travel through location (query/hash) instead of
    /// JS globals: this works without eval/Reflect and is visible to the test
    /// harness with plain DOM reads. The app clears the action query after use.
    #[cfg(target_arch = "wasm32")]
    fn poll_test_ui(&mut self, ctx: &egui::Context) {
        let Some(win) = web_sys::window() else {
            return;
        };
        let search = win.location().search().ok().unwrap_or_default();
        let is_test = query_param(&search, "test").as_deref() == Some("1");
        let has_action = query_param(&search, "action").is_some();
        if !is_test && !has_action {
            return;
        }
        if is_test {
            // Room test hooks: a GPU or none (`nogpu=1`), and lending on (`lend=1`).
            super::team_rooms::set_gpu_override(Some(query_param(&search, "nogpu").as_deref() != Some("1")));
            if query_param(&search, "lend").as_deref() == Some("1") {
                super::team_rooms::set_lending(true);
            }
        }
        if let Some(hub) = query_param(&search, "hub") {
            self.hub_url = hub;
        }
        // Lets e2e point transport A at a locally run pocagi-relay.
        if let Some(relay) = query_param(&search, "relay") {
            self.relay_addr = relay;
        }
        if has_action && search != self.last_cmd {
            self.last_cmd = search.clone();
            if let Some(action) = query_param(&search, "action") {
                match action.as_str() {
                    "connect" => self.connect(),
                    "create_room" => {
                        // Test hook: make a team room (named by `room=` when given) without
                        // reloading, so the page can still connect into it afterwards.
                        if super::team_rooms::active_team().is_none() {
                            let mut spec = super::team_rooms::generate();
                            if let Some(name) = query_param(&search, "room").filter(|n| super::team_rooms::valid_name(n)) {
                                spec.name = name;
                            }
                            super::team_rooms::adopt(&spec);
                        }
                    }
                    "borrow_submit" => {
                        if let Some(text) = query_param(&search, "text").filter(|t| !t.trim().is_empty()) {
                            self.borrow_submit(ctx, &text, query_param(&search, "docs").as_deref() == Some("1"));
                        }
                    }
                    "submit" => {
                        if let Some(text) = query_param(&search, "text") {
                            if !text.trim().is_empty() {
                                if let Some(session) = self.sessions.get_mut(0) {
                                    session.input = text;
                                }
                                self.send(0, ctx);
                            }
                        }
                    }
                    _ => {}
                }
                // Keep the command in the URL: the app dedupes on last_cmd and
                // a clear here would force a navigation and drop the connection.
            }
        }

        let json = self.debug_snapshot_json(&search);
        let _ = win.location().set_hash(&format!("snap={json}"));
    }

    fn send(&mut self, index: usize, ctx: &egui::Context) {
        let Some(session) = self.sessions.get(index) else {
            return;
        };
        let raw = session.input.clone();
        if raw.trim().is_empty() {
            return;
        }
        let (target, text) = self.split_mention(&raw);
        if text.trim().is_empty() {
            return;
        }
        let wire_text = if self.ask_files { super::swarm::files::mark(&text) } else { text.clone() };
        self.send_wire(index, ctx, target, text, wire_text);
    }

    /// Test hook (`action=borrow_submit`): a borrowed turn built like the chat's (document exchanges
    /// left out unless `docs=1`) and sent directly to the room's chosen lender, never to the room.
    #[cfg(target_arch = "wasm32")]
    fn borrow_submit(&mut self, ctx: &egui::Context, text: &str, include_docs: bool) {
        use super::team_rooms::{BorrowOffer, borrow_offer, gpu_ok};
        let members = self.core.borrow().members.clone();
        let BorrowOffer::Available { peer_id, .. } = borrow_offer(gpu_ok(), &members) else {
            return;
        };
        // An earlier chat exchange, and an earlier answer taken from the user's documents.
        let exchanges = [
            ("earlier chat question", "earlier chat answer".to_owned(), false),
            (
                "what is Q3 payroll by department",
                super::docs_chat::history_form("DOCSECRET-PAYROLL: Engineering 412000"),
                true,
            ),
        ];
        let mut messages = vec![serde_json::json!({ "role": "system", "content": "You are a helpful assistant." })];
        for (u, a, _) in super::swarm::borrow::select_history(&exchanges, |e| e.2, include_docs) {
            messages.push(serde_json::json!({ "role": "user", "content": u }));
            messages.push(serde_json::json!({ "role": "assistant", "content": a }));
        }
        messages.push(serde_json::json!({ "role": "user", "content": text }));
        let wire = super::swarm::borrow::mark(&serde_json::Value::Array(messages).to_string(), None);
        self.send_wire(0, ctx, Some(peer_id), text.to_owned(), wire);
    }

    fn send_wire(&mut self, index: usize, ctx: &egui::Context, target: Option<String>, text: String, wire_text: String) {
        let now = self.now_ms(ctx);

        let mut core = self.core.borrow_mut();
        let core = &mut *core;
        let Some(agent) = core.agent.as_mut() else {
            return;
        };
        let actions = agent.submit(wire_text, target.clone(), now);
        if Self::swarm_test_mode() {
            // Test mode closes a root on one answer; `quorum=N` (e2e) keeps a real vote.
            let quorum = query_param(&Self::swarm_search(), "quorum")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|q| *q >= 1)
                .unwrap_or(1);
            super::swarm::agent::set_root_quorum(agent, quorum);
        }

        let mut root_id = agent.last_root_id().map(str::to_owned);
        for action in &actions {
            if let Action::Publish(env) = action {
                root_id = Some(env.root_id.clone());
                Self::note_publish(&mut core.tree, env);
                Self::note_offer(&mut core.tree, env);
                if let Some(chain) = core.chain.as_mut() {
                    chain.active().publish(env);
                }
            }
        }

        if let Some(session) = self.sessions.get_mut(index) {
            session.root_id = root_id;
            session.log.push(Line {
                who: "you".to_owned(),
                text: match &target {
                    Some(peer) => format!("@{} {text}", short(peer)),
                    None => text,
                },
                local: true,
                task_id: None,
                partial: false,
            });
            session.input.clear();
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        #[cfg(target_arch = "wasm32")]
        crate::wrap_app::js_set("__swarmUi", wasm_bindgen::JsValue::from("yes"));
        #[cfg(target_arch = "wasm32")]
        {
            self.poll_test_ui(&ctx);
            ctx.request_repaint();
        }
        if self.started_at_ms == 0.0 {
            // Any stable epoch-ish base; only differences matter.
            self.started_at_ms = 1_700_000_000_000.0;
        }
        self.pump(&ctx);

        egui::Panel::right("swarm_peers")
            .resizable(true)
            .default_size(240.0)
            .show(ui, |ui| {
                let act = super::team_rooms::panel(ui, &mut self.room_panel, &self.core.borrow().members.clone());
                Self::room_action(act);
                ui.separator();
                self.peer_panel(ui);
                ui.separator();
                super::swarm_files::show(ui, &[]);
            });
        super::swarm_files::ensure_loaded(&ctx);

        egui::Panel::top("swarm_bar").show(ui, |ui| self.toolbar(ui, &ctx));

        egui::CentralPanel::default().show(ui, |ui| {
            ui.label(
                egui::RichText::new(
                    "Chat windows are draggable and resizable. Click one to select it; \
                     type @peer to address a specific browser.",
                )
                .small()
                .weak(),
            );
            let style = ui.style().clone();
            self.session_windows(&ctx, &style);
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let core_rc = Rc::clone(&self.core);
        ui.horizontal_wrapped(|ui| {
            ui.heading("Swarm");
            ui.separator();

            let joined = {
                let c = core_rc.borrow();
                c.agent.is_some() && c.demo_joined
            };
            if !joined {
                ui.label("nickname:");
                ui.add(egui::TextEdit::singleline(&mut self.nickname).desired_width(110.0));
                ui.label("hub:");
                ui.add(egui::TextEdit::singleline(&mut self.hub_url).desired_width(200.0));
                egui::ComboBox::from_id_salt("swarm_start_kind")
                    .selected_text(self.start_kind.label())
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for kind in TransportKind::FALLBACK_ORDER {
                            ui.selectable_value(&mut self.start_kind, kind, kind.label());
                        }
                    });
                match self.start_kind {
                    TransportKind::Libp2pRelay => {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.relay_addr).desired_width(240.0),
                        );
                    }
                    TransportKind::WebRtcMesh => {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.signal_url).desired_width(300.0),
                        );
                    }
                    TransportKind::WsHub => {}
                }
                if ui.button("Join swarm").clicked() {
                    self.connect();
                }
            } else {
                let mut core = core_rc.borrow_mut();
                let live = core
                    .chain
                    .as_mut()
                    .is_some_and(|c| c.active().health().is_up());
                let colour = if live {
                    egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
                } else {
                    egui::Color32::from_rgb(0xb5, 0x4d, 0x00)
                };
                ui.colored_label(colour, if live { "●" } else { "○" });
                ui.label(&core.status);
                ui.separator();

                // A peer with no model gossips model_ready:false and declines
                // unaddressed work, so this is the gate on being useful.
                let model_ready = core.model.as_ref().is_some_and(|m| m.is_ready());
                let model_status = core
                    .model
                    .as_ref()
                    .map(LocalModel::status)
                    .unwrap_or_default();
                if model_ready {
                    ui.colored_label(egui::Color32::from_rgb(0x2e, 0xa0, 0x43), "model ready");
                } else {
                    if ui.button("Load model").clicked() {
                        if let Some(model) = core.model.as_mut() {
                            model.init();
                        }
                    }
                    ui.weak(model_status);
                }

                ui.separator();
                ui.checkbox(&mut self.ask_files, "use peers' files")
                    .on_hover_text("Ask for answers grounded in files peers shared privately");
                #[cfg(feature = "swarm-paid")]
                if let Some(v) = core.paid_view() {
                    // Experimental (page URL has `paid=1`): sell this GPU's idle time
                    // for mock credits. Free is always served; Priority is the paid lane.
                    ui.separator();
                    let mut sell = v.selling;
                    let mut price = f64::from(if v.price_per_1k > 0 {
                        v.price_per_1k
                    } else if core.sell_price_mc > 0 {
                        core.sell_price_mc
                    } else {
                        DEFAULT_SELL_PRICE_MC
                    }) / 1000.0;
                    let a = ui
                        .checkbox(&mut sell, "Sell idle GPU")
                        .on_hover_text("Serve the Priority lane for mock credits: not money, kept in this browser and reset per browser. Free requests are always served.");
                    let b = ui
                        .add_enabled(
                            !sell,
                            egui::DragValue::new(&mut price).range(0.001..=10.0).speed(0.001).fixed_decimals(3).suffix(" credits/1k"),
                        )
                        .on_hover_text("Price per 1000 tokens");
                    if a.changed() || b.changed() {
                        core.set_selling(sell, (price * 1000.0).round() as u32);
                    }
                    ui.label(format!(
                        "balance {} mock credits (reset per browser) · answered {} priority, {} free · earned {} mock credits",
                        super::swarm::paid::credits(v.balance_mc),
                        v.served_priority,
                        v.served_free,
                        super::swarm::paid::credits(v.earned_mc),
                    ));
                }
                if ui.button("+ session").clicked() {
                    let id = self.next_session_id;
                    self.next_session_id += 1;
                    self.sessions.push(Session {
                        id,
                        title: format!("session {id}"),
                        open: true,
                        input: String::new(),
                        log: Vec::new(),
                        root_id: None,
                    });
                }
                if ui.button("Leave").clicked() {
                    core.agent = None;
                    core.chain = None;
                    core.factory = None;
                    core.model = None;
                    core.demo_joined = false;
                    core.requester_only = false;
                    core.status = "not connected".to_owned();
                }
            }
            let _ = ctx;
        });
    }

    fn peer_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Peers");
        ui.separator();

        let core = self.core.borrow();
        let Some(agent) = core.agent.as_ref() else {
            ui.weak("join the swarm to discover peers");
            return;
        };

        ui.label(
            egui::RichText::new(format!("you: {}#{}", agent.nickname, short(&agent.peer_id)))
                .strong(),
        );
        ui.separator();

        let now = core.last_now_ms;
        let peers = agent.peers.sorted();
        if peers.is_empty() {
            ui.weak("no peers yet — open this page in another browser");
        }
        for peer in peers {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(peer.label()).strong());
                    if peer.model_ready {
                        ui.colored_label(egui::Color32::from_rgb(0x2e, 0xa0, 0x43), "ready");
                    } else {
                        ui.weak("loading");
                    }
                    // A peer saturated by a model download stops gossiping. Say
                    // "quiet", not nothing -- vanishing reads as a broken swarm.
                    if peer.is_stale(now) {
                        ui.colored_label(egui::Color32::from_rgb(0xb5, 0x4d, 0x00), "quiet");
                    }
                });
                ui.label(
                    egui::RichText::new(format!(
                        "load {:.0}% · {:.1} tok/s",
                        peer.load * 100.0,
                        peer.tok_per_s
                    ))
                    .small()
                    .weak(),
                );
            });
        }

        ui.separator();
        ui.heading("Tasks");
        egui::ScrollArea::vertical()
            .id_salt("swarm_tree")
            .max_height(260.0)
            .show(ui, |ui| {
                if core.tree.is_empty() {
                    ui.weak("no tasks yet");
                }
                for node in &core.tree {
                    let indent = if node.parent.is_some() { 16.0 } else { 0.0 };
                    ui.horizontal(|ui| {
                        ui.add_space(indent);
                        let (mark, colour) = match node.state {
                            NodeState::Pending => ("…", egui::Color32::GRAY),
                            NodeState::Answered => ("✓", egui::Color32::from_rgb(0x2e, 0xa0, 0x43)),
                            NodeState::Closed(_) => {
                                ("■", egui::Color32::from_rgb(0x6a, 0x6a, 0x6a))
                            }
                        };
                        ui.colored_label(colour, mark);
                        ui.label(egui::RichText::new(&node.label).small());
                        if let Some(by) = &node.by {
                            ui.weak(egui::RichText::new(format!("by {by}")).small());
                        }
                        if let Some(assignee) = &node.assignee {
                            ui.weak(
                                egui::RichText::new(format!(
                                    "→ {assignee} attempt {}",
                                    node.attempt
                                ))
                                .small(),
                            );
                        }
                        // Only a live (pending) task has a lease to count down.
                        if let (Some(expires), NodeState::Pending) =
                            (node.lease_expires_ms, &node.state)
                        {
                            let text = if expires <= core.last_now_ms {
                                "lease expired".to_owned()
                            } else {
                                format!("lease {}s", (expires - core.last_now_ms).div_ceil(1000))
                            };
                            ui.weak(egui::RichText::new(text).small());
                        }
                        if !node.event.is_empty() {
                            ui.weak(egui::RichText::new(&node.event).small());
                        }
                        if node.parent.is_none() {
                            if let Some(m) = core.merged.iter().find(|m| m.root_id == node.root_id)
                            {
                                ui.label(
                                    egui::RichText::new(format!("🗳 {}", m.agreement)).small(),
                                )
                                .on_hover_text(format!("{} voters", m.voters));
                            }
                        }
                    });
                }
            });
    }

    fn session_windows(&mut self, ctx: &egui::Context, style: &egui::Style) {
        let mut to_send: Option<usize> = None;
        let mut selected = self.selected;
        let core_rc = Rc::clone(&self.core);
        let mut core = core_rc.borrow_mut();
        let peer_labels: Vec<String> = core
            .agent
            .as_ref()
            .map(|a| a.peers.sorted().iter().map(|p| p.label()).collect())
            .unwrap_or_default();

        for index in 0..self.sessions.len() {
            let (id, title, mut open) = {
                let s = &self.sessions[index];
                (s.id, s.title.clone(), s.open)
            };
            let is_selected = selected == Some(index);

            // This egui does not parse the "##id" title suffix, so the id is
            // set explicitly and the title stays human-readable.
            egui::Window::new(title.clone())
                .id(egui::Id::new(("swarm-session", id)))
                .open(&mut open)
                .resizable(true)
                .collapsible(true)
                .default_width(330.0)
                .default_height(260.0)
                .default_pos(egui::pos2(
                    40.0 + 28.0 * index as f32,
                    90.0 + 26.0 * index as f32,
                ))
                .frame(egui::Frame::window(style).stroke(if is_selected {
                    egui::Stroke::new(2.0, egui::Color32::from_rgb(0x3b, 0x82, 0xf6))
                } else {
                    style.visuals.window_stroke
                }))
                .show(ctx, |ui| {
                    if ui.response().clicked() || ui.response().gained_focus() {
                        selected = Some(index);
                    }

                    egui::ScrollArea::vertical()
                        .id_salt(("swarm_log", id))
                        .max_height(150.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &self.sessions[index].log {
                                let who = egui::RichText::new(format!("{}: ", line.who))
                                    .strong()
                                    .color(if line.local {
                                        egui::Color32::from_rgb(0x3b, 0x82, 0xf6)
                                    } else {
                                        egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
                                    });
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(who);
                                    ui.label(&line.text);
                                });
                            }
                        });

                    ui.separator();

                    // `@` completion: show matching peers as you type a mention.
                    // Showing/hiding this row while the user types reflows the
                    // window under the caret and mangles the input, so the row is
                    // always present and merely empty when not completing.
                    let typing_mention = {
                        let input = &self.sessions[index].input;
                        input.trim_start().starts_with('@') && !input.contains(char::is_whitespace)
                    };
                    ui.horizontal(|ui| {
                        ui.set_min_height(18.0);
                        if !typing_mention || peer_labels.is_empty() {
                            ui.weak(egui::RichText::new("type @ to address a peer").small());
                        }
                    });
                    if typing_mention && !peer_labels.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            let needle = self.sessions[index]
                                .input
                                .trim_start()
                                .trim_start_matches('@')
                                .to_lowercase();
                            for label in peer_labels
                                .iter()
                                .filter(|l| l.to_lowercase().starts_with(&needle))
                            {
                                if ui.small_button(label).clicked() {
                                    self.sessions[index].input = format!("@{label} ");
                                }
                            }
                        });
                    }

                    let send_now = ui
                        .horizontal(|ui| {
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.sessions[index].input)
                                    .hint_text("ask, or @peer to address one browser")
                                    .desired_width(f32::INFINITY),
                            );
                            if edit.changed() || edit.has_focus() {
                                selected = Some(index);
                            }
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        })
                        .inner;

                    let clicked = ui
                        .horizontal(|ui| {
                            let go = ui
                                .add_enabled(core.agent.is_some(), egui::Button::new("Send"))
                                .clicked();
                            if let Some(root) = self.sessions[index].root_id.clone() {
                                if ui.button("Stop").clicked() {
                                    if let Some(agent) = core.agent.as_mut() {
                                        for action in agent.cancel(&root) {
                                            if let Action::Publish(env) = action {
                                                if let Some(c) = core.chain.as_mut() {
                                                    c.active().publish(&env);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            go
                        })
                        .inner;

                    if send_now || clicked {
                        to_send = Some(index);
                    }
                });

            self.sessions[index].open = open;
        }

        self.selected = selected;
        self.sessions.retain(|s| s.open);
        drop(core);

        if let Some(index) = to_send {
            self.send(index, ctx);
        }
    }
}

impl crate::DemoApp for SwarmDemo {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.ui(ui);
    }
}

#[cfg(test)]
mod lease_tree_tests {
    use super::*;
    use crate::apps::swarm::proto::{Envelope, Kind, Payload};

    fn env(kind: Kind, attempt: u32, target: Option<&str>, lease_ms: u64) -> Envelope {
        Envelope {
            msg_id: format!("{kind:?}-{attempt}"),
            task_id: "t1".into(),
            root_id: "root".into(),
            kind,
            origin: "root".into(),
            target: target.map(str::to_owned),
            hops: 0,
            max_hops: 4,
            deadline: u64::MAX,
            path: vec!["root".into()],
            payload: match kind {
                Kind::Offer => Payload::Offer {
                    text: "What is WebAssembly?".into(),
                    caps: vec![],
                    max_ctx: 0,
                    deadline: u64::MAX,
                    attempt, lane: crate::apps::swarm::proto::Lane::Free, max_price_per_1k: None, max_tokens: None, rail: None,
                },
                Kind::Assign => Payload::Assign { attempt, lease_ms, voucher: None  },
                _ => Payload::Opine { topic: "x".into() },
            },
        }
    }

    #[test]
    fn offer_assign_and_reassign_update_the_tree() {
        let mut tree = Vec::new();
        let offer1 = env(Kind::Offer, 1, Some("p1"), 0);
        SwarmDemo::note_publish(&mut tree, &offer1);
        SwarmDemo::note_offer(&mut tree, &offer1);
        assert_eq!(tree.len(), 1);
        assert!(tree[0].label.contains("WebAssembly"));
        assert_eq!(tree[0].attempt, 1);
        assert!(tree[0].assignee.is_none());
        assert!(tree[0].event.contains("offered attempt 1"));

        let assign1 = env(Kind::Assign, 1, Some("p1"), 10_000);
        SwarmDemo::note_assign(&mut tree, &assign1, 1_000);
        assert_eq!(tree[0].assignee.as_deref(), Some("p1"));
        assert_eq!(tree[0].lease_expires_ms, Some(11_000));
        assert!(tree[0].event.contains("assigned attempt 1 to p1"));

        // The lease expires; the root re-offers as attempt 2.
        let offer2 = env(Kind::Offer, 2, Some("p2"), 0);
        SwarmDemo::note_offer(&mut tree, &offer2);
        assert_eq!(tree[0].attempt, 2);
        assert!(tree[0].assignee.is_none());
        assert_eq!(tree[0].lease_expires_ms, None);
        assert!(tree[0].event.contains("reassigned attempt 2"));

        let assign2 = env(Kind::Assign, 2, Some("p2"), 5_000);
        SwarmDemo::note_assign(&mut tree, &assign2, 2_000);
        assert_eq!(tree[0].assignee.as_deref(), Some("p2"));
        assert_eq!(tree[0].lease_expires_ms, Some(7_000));
        assert!(tree[0].event.contains("assigned attempt 2 to p2"));
    }

    #[test]
    fn renew_ack_extends_the_displayed_lease_and_closed_tasks_ignore_it() {
        let mut tree = Vec::new();
        let offer = env(Kind::Offer, 1, Some("p1"), 0);
        SwarmDemo::note_publish(&mut tree, &offer);
        SwarmDemo::note_offer(&mut tree, &offer);
        SwarmDemo::note_assign(&mut tree, &env(Kind::Assign, 1, Some("p1"), 10_000), 1_000);
        assert_eq!(tree[0].lease_expires_ms, Some(11_000));

        let mut ack = env(Kind::Ack, 1, None, 0);
        ack.payload = Payload::RenewAck {
            task_id: tree[0].task_id.clone(),
            attempt: 1,
            // The root's clock is unrelated to ours; the grant length wins.
            expires_ms: 99, voucher: None,
        };
        SwarmDemo::note_renew(&mut tree, &ack, 8_000);
        assert_eq!(tree[0].lease_expires_ms, Some(18_000));

        // A stale attempt does not move the deadline.
        ack.payload = Payload::RenewAck {
            task_id: tree[0].task_id.clone(),
            attempt: 0,
            expires_ms: 99, voucher: None,
        };
        SwarmDemo::note_renew(&mut tree, &ack, 9_000);
        assert_eq!(tree[0].lease_expires_ms, Some(18_000));

        // Once answered or closed there is no lease to extend.
        let task_id = tree[0].task_id.clone();
        SwarmDemo::note_result(&mut tree, &task_id, "p1");
        assert_eq!(tree[0].lease_expires_ms, None);
        ack.payload = Payload::RenewAck {
            task_id: tree[0].task_id.clone(),
            attempt: 1,
            expires_ms: 99, voucher: None,
        };
        SwarmDemo::note_renew(&mut tree, &ack, 9_500);
        assert_eq!(tree[0].lease_expires_ms, None);
    }
}

#[cfg(test)]
mod query_param_tests {
    use super::query_param;

    #[test]
    fn first_param_with_leading_question_mark() {
        assert_eq!(
            query_param("?test=1&action=connect", "test").as_deref(),
            Some("1")
        );
        assert_eq!(
            query_param("?test=1&action=connect", "action").as_deref(),
            Some("connect")
        );
    }

    #[test]
    fn works_without_question_mark_and_in_any_position() {
        assert_eq!(query_param("test=1", "test").as_deref(), Some("1"));
        assert_eq!(query_param("?a=1&b=2&test=1", "test").as_deref(), Some("1"));
    }

    #[test]
    fn missing_and_prefix_keys_do_not_match() {
        assert_eq!(query_param("", "test"), None);
        assert_eq!(query_param("?", "test"), None);
        assert_eq!(query_param("?xtest=1&test2=1", "test"), None);
        assert_eq!(query_param("?test=10", "test").as_deref(), Some("10"));
    }

    #[test]
    fn decodes_values_and_keeps_first_occurrence() {
        assert_eq!(
            query_param("?text=hello+w%C3%B6rld%21", "text").as_deref(),
            Some("hello wörld!")
        );
        assert_eq!(
            query_param("?hub=ws%3A%2F%2Fh%3A1%2Fswarm", "hub").as_deref(),
            Some("ws://h:1/swarm")
        );
        assert_eq!(query_param("?a=1&a=2", "a").as_deref(), Some("1"));
        assert_eq!(query_param("?flag&x=1", "flag").as_deref(), Some(""));
        // Truncated or invalid escapes pass through instead of panicking.
        assert_eq!(query_param("?t=100%", "t").as_deref(), Some("100%"));
        assert_eq!(query_param("?t=%zz%4", "t").as_deref(), Some("%zz%4"));
    }
}

/// A fake transport and a started session over it, for host tests of anything
/// that talks to the shared session.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[derive(Default)]
    pub struct Wire {
        pub inbox: Vec<Envelope>,
        pub sent: Vec<Envelope>,
        pub builds: usize,
    }

    struct Fake(Rc<RefCell<Wire>>);

    impl SwarmTransport for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn publish(&mut self, env: &Envelope) {
            self.0.borrow_mut().sent.push(env.clone());
        }
        fn drain(&mut self) -> Vec<Envelope> {
            std::mem::take(&mut self.0.borrow_mut().inbox)
        }
        fn health(&self) -> TransportHealth {
            TransportHealth::Up { peers: 3 }
        }
    }

    struct FakeFactory(Rc<RefCell<Wire>>);

    impl TransportFactory for FakeFactory {
        fn build(&mut self, _kind: TransportKind) -> Box<dyn SwarmTransport> {
            self.0.borrow_mut().builds += 1;
            Box::new(Fake(Rc::clone(&self.0)))
        }
    }

    /// Start this thread's session on a fake transport (requester-only).
    pub fn start_fake_session() -> (Rc<RefCell<Core>>, Rc<RefCell<Wire>>) {
        let core = swarm_session();
        let wire = Rc::new(RefCell::new(Wire::default()));
        let agent = Agent::new(session_peer_id(), "t".into(), "qwen".into());
        core.borrow_mut().start(
            agent,
            requester_only_model(),
            Box::new(FakeFactory(Rc::clone(&wire))),
            TransportKind::WsHub,
            true,
        );
        (core, wire)
    }

    /// A finished (non-partial) result for `task` from `by`.
    pub fn result_env(root: &str, task: &str, by: &str, to: &str, text: &str) -> Envelope {
        Envelope {
            msg_id: format!("res-{by}-{task}"),
            task_id: task.into(),
            root_id: root.into(),
            kind: Kind::Result,
            origin: by.into(),
            target: Some(to.into()),
            hops: 1,
            max_hops: 3,
            deadline: u64::MAX,
            path: vec![],
            payload: Payload::Result { grounded: false,
                text: text.into(),
                by: by.into(),
                partial: false,
                attempt: 0,
            },
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn the_registry_returns_one_session_per_tab() {
        assert!(Rc::ptr_eq(&swarm_session(), &swarm_session()));
        // The demo window's core is that same session.
        assert!(Rc::ptr_eq(&SwarmDemo::default().core, &swarm_session()));
        assert_eq!(session_peer_id(), session_peer_id());
    }

    #[test]
    fn events_are_routed_to_the_consumer_that_owns_the_root_and_the_vote_is_recorded() {
        let (core, wire) = start_fake_session();
        let me = session_peer_id();
        let (a, b) = {
            let mut c = core.borrow_mut();
            (c.attach(), c.attach())
        };
        let root_a = core.borrow_mut().submit_root(a, "qa".into(), Some("p1".into()), 0).unwrap();
        let root_b = core.borrow_mut().submit_root(b, "qb".into(), Some("p2".into()), 0).unwrap();
        assert_ne!(root_a, root_b);
        let task_a = wire
            .borrow()
            .sent
            .iter()
            .find(|e| e.root_id == root_a)
            .map(|e| e.task_id.clone())
            .unwrap();
        wire.borrow_mut().inbox.push(result_env(&root_a, &task_a, "p1", &me, "answer a"));
        core.borrow_mut().pump(1);

        let mut c = core.borrow_mut();
        let ev_a = c.take_events(a);
        let ev_b = c.take_events(b);
        assert!(ev_b.iter().all(|e| !matches!(e, SessionEvent::Action(_))), "b owns another root");
        let merged = ev_a.iter().find_map(|e| match e {
            SessionEvent::Action(Action::Merged { root_id, reply, agreement, voters }) => {
                Some((root_id.clone(), reply.clone(), agreement.clone(), *voters))
            }
            _ => None,
        });
        assert_eq!(
            merged,
            Some((root_a.clone(), "answer a".to_owned(), "1/1 agree".to_owned(), 1))
        );
        assert!(ev_a.iter().any(|e| matches!(e, SessionEvent::Action(Action::Closed { .. }))));
        // The snapshot carries it, and the demo's log gets the badge line.
        let json = c.merged_json();
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["root_id"], root_a.as_str());
        assert_eq!(json[0]["agreement"], "1/1 agree");
        assert_eq!(json[0]["voters"], 1);
        assert!(c.events.iter().any(|(r, l)| *r == root_a && l.text == "🗳 1/1 agree"));
        // The closed root is released: nothing more is routed for it.
        assert!(c.consumers.iter().all(|k| !k.roots.contains(&root_a)));
    }

    #[test]
    fn an_idle_session_is_bounded_and_inert() {
        let core = swarm_session();
        core.borrow_mut().pump(5);
        assert!(!core.borrow().is_started());
        assert_eq!(core.borrow_mut().health().1.as_deref(), Some("not connected"));
    }
}

#[cfg(test)]
mod marker_label_tests {
    use super::*;
    use crate::apps::swarm::files;
    use crate::apps::swarm::proto::{Envelope, Kind, Payload};

    fn task(payload: Payload, kind: Kind) -> Envelope {
        Envelope {
            msg_id: "m1".into(),
            task_id: "t1".into(),
            root_id: "root".into(),
            kind,
            origin: "root".into(),
            target: None,
            hops: 0,
            max_hops: 4,
            deadline: u64::MAX,
            path: vec!["root".into()],
            payload,
        }
    }

    #[test]
    fn a_private_files_task_label_never_shows_the_marker() {
        let wire = files::mark("what was the zeppelin maintenance budget?");
        let env = task(Payload::Opine { topic: wire.clone() }, Kind::Task);
        let mut tree = Vec::new();
        SwarmDemo::note_publish(&mut tree, &env);
        assert_eq!(tree[0].label, "what was the zeppelin maintenance budget?");
        // The wire text is untouched.
        assert!(matches!(&env.payload, Payload::Opine { topic } if topic == &wire));
    }

    #[test]
    fn the_marker_does_not_eat_into_the_label_length() {
        let long = "x".repeat(100);
        let env = task(Payload::Opine { topic: files::mark(&long) }, Kind::Task);
        let mut tree = Vec::new();
        SwarmDemo::note_publish(&mut tree, &env);
        assert_eq!(tree[0].label, "x".repeat(60));
    }

    #[test]
    fn an_offer_label_never_shows_the_marker_either() {
        let env = task(
            Payload::Offer {
                text: files::mark("budget?"),
                caps: vec![],
                max_ctx: 0,
                deadline: u64::MAX,
                attempt: 1, lane: crate::apps::swarm::proto::Lane::Free, max_price_per_1k: None, max_tokens: None, rail: None,
            },
            Kind::Offer,
        );
        let mut tree = Vec::new();
        SwarmDemo::note_offer(&mut tree, &env);
        assert_eq!(tree[0].label, "budget?");
    }
}
