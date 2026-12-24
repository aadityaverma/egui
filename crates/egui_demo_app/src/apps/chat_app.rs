use crate::apps::llm_errors::{self, BridgeError};
use crate::apps::model_picker::{self, Catalog, PickerState, Selection};
use crate::apps::providers::{self, ProviderSettings};
use crate::apps::web_search::{self, WebSources};
use crate::apps::ui_nodes::request::{Attachment, ContextPlan, LastContext, Msg};
use crate::apps::ui_nodes::{
    self, Interaction, Issue, NodeInstance, changes, parse_and_validate, request, show_nodes,
};
use crate::apps::chat_swarm::ChatSwarm;
use crate::apps::docs_bridge::Source;
use crate::apps::docs_chat::{self, DocsIo, DocsRun, Events, Limits, Outcome, Step};
use crate::apps::docs_panel::DocsPanel;
use crate::apps::agent_turn;
use crate::apps::helper_ui::{HelperAction, HelperUi};
use crate::apps::share_ui::SharePanel;
use crate::apps::shared_widgets::{self, SharedBoard, Spec};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

#[derive(Debug)]
#[cfg_attr(not(target_arch = "wasm32"), expect(dead_code))]
enum LlmEvent {
    Progress {
        text: String,
        fraction: f32,
    },
    /// Carries `webllm.loadedModel()`: what actually loaded (may be a fallback).
    Ready(String),
    /// The picker's catalogue JSON from `webllm.listModels()`.
    Catalog(String),
    /// A model switch in progress: the staged text ("Downloading weights (42%)").
    SwitchProgress {
        text: String,
        fraction: f32,
    },
    /// The switch failed; the previous model is still (or again) loaded.
    SwitchFailed(String),
    /// A first load (or server connection) failed.
    LoadFailed(BridgeError),
    /// The web search for the turn in flight ended.
    Searched(WebSources),
    /// The agent turn in flight is using a tool (the status line), or "" when it's done.
    AgentStatus(String),
    Token(String),
    Finished {
        /// `webllm.lastContextInfo()` for the request that just finished.
        context: String,
        /// `webllm.lastProviderInfo()`, "" when unknown.
        provider: String,
    },
    Error(BridgeError),
}

type EventQueue = Rc<RefCell<VecDeque<LlmEvent>>>;

/// Shown in the heading until the picker's catalogue or a load says otherwise.
const MODEL_LABEL: &str = "SmolLM2-360M-Instruct";

/// Room kept under the transcript for the chips, the composer and the context line.
const COMPOSER_HEIGHT: f32 = 150.0;

/// Turns kept in browser storage across a reload (localStorage holds ~5 MB).
const PERSIST_TURNS: usize = 60;

/// A turn that was still generating when the page went away.
const INTERRUPTED: &str = "Interrupted: the page was reloaded before this reply finished.";

/// How long the "only text files" notice stays up (seconds).
const NOTICE_SECS: f64 = 6.0;

const PIN_HOVER: &str = "Pinned messages always stay in the model's context";

fn yes() -> bool {
    true
}

#[cfg(target_arch = "wasm32")]
fn default_docs_io() -> Rc<dyn DocsIo> {
    Rc::new(docs_chat::WasmDocsIo)
}

#[cfg(not(target_arch = "wasm32"))]
fn default_docs_io() -> Rc<dyn DocsIo> {
    Rc::new(docs_chat::NoDocsIo)
}

fn default_profile() -> String {
    "full".into()
}

/// The harness's system prompt. Only the browser bridge knows it.
#[cfg(target_arch = "wasm32")]
fn fetch_ui_prompt(profile: &str) -> String {
    crate::apps::browser_llm::ui_system_prompt(profile)
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_ui_prompt(_profile: &str) -> String {
    "(the system prompt is supplied by the in-browser harness)".to_owned()
}

fn default_status() -> String {
    "Pick a model, then click 'Load model' to download it and run it on your device".into()
}

/// `webllm.loadedModel()` JSON (`{engine, model}`) as a [`Selection`].
/// The message of a rejected JS promise (an `Error`, or whatever was thrown).
#[cfg(target_arch = "wasm32")]
fn js_error_text(error: &wasm_bindgen::JsValue) -> String {
    use wasm_bindgen::JsCast;
    match error.dyn_ref::<js_sys::Error>() {
        Some(e) => String::from(e.message()),
        None => error.as_string().unwrap_or_else(|| format!("{error:?}")),
    }
}

fn parse_loaded(json: &str) -> Option<Selection> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(Selection {
        id: v.get("model")?.as_str()?.to_owned(),
        engine: v.get("engine")?.as_str()?.to_owned(),
    })
}

/// One exchange of the conversation: what the user sent and what came back.
/// Persisted with the app state, so a reload keeps the conversation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Turn {
    /// What the user typed, as shown in their bubble (or `Pressed "X".`).
    pub typed: String,
    /// The UI-change lines that went with it.
    pub changes: Vec<String>,
    /// The user turn as the model receives it, minus the attachments (those are
    /// prepended from `attachments`, see [`request::user_content`]).
    pub sent: String,
    /// Text files attached to this message.
    pub attachments: Vec<Attachment>,
    /// Keep this message in the model's context however long the chat gets.
    pub user_pinned: bool,
    pub reply: Reply,
}

impl Turn {
    /// What the model receives as this user turn.
    fn user_content(&self) -> String {
        request::user_content(&self.attachments, &self.sent)
    }

    /// This exchange carries content from the user's documents or attached files (a document answer,
    /// or file text in the user turn), so it must not go to a lender unless the user opts in.
    fn document_derived(&self) -> bool {
        self.reply.plain.is_some() || !self.attachments.is_empty()
    }

    /// The copy kept in browser storage: large attachment content is dropped.
    fn persisted(&self) -> Self {
        let mut t = self.clone();
        t.attachments = t.attachments.iter().map(Attachment::persisted).collect();
        t
    }
}

/// Serialise only the most recent [`PERSIST_TURNS`] turns, without large files.
fn persist_turns<S: serde::Serializer>(turns: &[Turn], s: S) -> Result<S::Ok, S::Error> {
    let start = turns.len().saturating_sub(PERSIST_TURNS);
    let kept: Vec<Turn> = turns[start..].iter().map(Turn::persisted).collect();
    kept.serialize(s)
}

/// The assistant's side of a [`Turn`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Reply {
    /// Requested in Generative-UI mode, so `raw` is a node list.
    pub ui: bool,
    /// The streamed text, as it arrived.
    pub raw: String,
    /// Live widgets; earlier replies stay interactive.
    pub nodes: Vec<NodeInstance>,
    /// The nodes as last sent to the model (or as produced). Anything that
    /// differs from this is a pending change.
    pub baseline: Vec<NodeInstance>,
    pub issues: Vec<Issue>,
    pub error: Option<String>,
    /// The generation has ended (successfully or not).
    pub done: bool,
    /// Keep this reply in the model's context however long the chat gets.
    pub pinned: bool,
    /// Where the text came from when not the local model, e.g. `swarm · from peer abcd`.
    pub source: Option<String>,
    /// What a documents turn is doing now (shown next to the spinner).
    pub status: String,
    /// Citation chips of a documents answer; clicking one opens the source.
    pub citations: Vec<Source>,
    /// A documents answer as plain text, for the conversation history.
    pub plain: Option<String>,
    /// The query a data answer came from: what the "Share" action sends through the redaction gate.
    pub share_query: Option<serde_json::Value>,
    /// Web search sources and problems for this answer.
    pub web: Option<WebSources>,
    /// "switched to <host>" when the fallback list took over.
    pub switched: Option<String>,
}

impl Reply {
    fn pending(ui: bool) -> Self {
        Self {
            ui,
            raw: String::new(),
            nodes: Vec::new(),
            baseline: Vec::new(),
            issues: Vec::new(),
            error: None,
            done: false,
            pinned: false,
            source: None,
            status: String::new(),
            citations: Vec::new(),
            plain: None,
            share_query: None,
            web: None,
            switched: None,
        }
    }

    /// The generation finished: parse and validate the whole reply.
    fn finish(&mut self) {
        if self.ui {
            let validated = parse_and_validate(&self.raw);
            self.nodes = NodeInstance::from_nodes(validated.nodes);
            self.baseline = self.nodes.clone();
            self.issues = validated.issues;
        }
        self.done = true;
    }

    /// How this reply goes back into the model's history: the validated nodes
    /// as minified JSON for a UI reply, the text otherwise.
    fn history_content(&self) -> String {
        if let Some(plain) = &self.plain {
            // Only document answers set `plain`: they quote file text, so they go
            // back into the history fenced as data (security review M-08).
            docs_chat::history_form(plain)
        } else if self.ui {
            let nodes: Vec<_> = self.nodes.iter().map(|n| n.node.clone()).collect();
            request::assistant_ui_content(&nodes)
        } else {
            self.raw.clone()
        }
    }
}

/// Shown when the borrowed turn ran locally because the lender is no longer in the room.
const BORROW_LENDER_GONE: &str =
    "The peer lending its GPU is gone. Answering on this browser's model instead (nothing was sent to the room).";

/// `State` is restored with serde, so `ChatApp::default()` -- not `new()` -- is
/// what the running app gets. Runtime fields are skipped and rebuilt on load;
/// the unsent composer text and the toggles are carried across sessions.
#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct ChatApp {
    /// The composer's text.
    prompt: String,
    #[serde(skip, default = "default_status")]
    status: String,
    #[serde(skip)]
    load_progress: f32,
    #[serde(skip)]
    generating: bool,
    #[serde(skip)]
    ready: bool,
    #[serde(skip)]
    events: Option<EventQueue>,

    /// Ask for a JSON node list and render it as widgets. Off is a plain chat.
    #[serde(default = "yes")]
    ui_mode: bool,
    /// Constrain decoding with the schema/grammar. Off is the A/B baseline.
    #[serde(default = "yes")]
    constrain: bool,
    /// Which node types the model may use: `core`, `full`, `viz` or `all`. See
    /// `request::PROFILES`. State saved before this field (or with the older
    /// `full_profile` flag, which is ignored) loads as `full`.
    #[serde(default = "default_profile")]
    profile: String,
    /// Send turns to the P2P swarm instead of the local model. Off by default.
    ask_swarm: bool,
    /// With `ask_swarm`: ask for answers grounded in peers' private files.
    ask_swarm_files: bool,
    /// With `ask_swarm`: ask peers about their documents and spreadsheets. They answer under their own
    /// per-file policy (totals and citations; the files never leave). Needs the signed + sealed swarm.
    ask_swarm_docs: bool,
    /// Per borrowed turn: also send document-derived context (document answers, attached file text)
    /// to the lender. Off by default and reset after every send (security review H2).
    #[serde(skip)]
    borrow_include_docs: bool,
    #[serde(skip)]
    swarm: ChatSwarm,
    /// Polls and checklists shared with peers; persists with the conversation.
    shared: SharedBoard,
    /// The local request to run if the swarm turn in flight falls back.
    #[serde(skip)]
    swarm_fallback: Option<(String, bool)>,
    /// Last swarm status line, shown under the composer.
    #[serde(skip)]
    swarm_status: String,
    /// Shown after the profile changes, until the next generation starts.
    #[serde(skip)]
    profile_changed: bool,
    /// The conversation, oldest first. Persisted (the last [`PERSIST_TURNS`]
    /// turns, large attachments dropped); state saved before this field loads empty.
    #[serde(serialize_with = "persist_turns")]
    transcript: Vec<Turn>,
    /// Files dropped but not yet sent, shown as chips above the composer.
    #[serde(skip)]
    pending_files: Vec<Attachment>,
    /// A transient notice (text, shown until this time in seconds).
    #[serde(skip)]
    notice: Option<(String, f64)>,
    /// The worker's context plan for the loaded model, and the device's RAM.
    #[serde(skip)]
    plan: Option<ContextPlan>,
    #[serde(skip)]
    device_memory_gb: Option<f64>,
    /// What the last request actually sent.
    #[serde(skip)]
    last_context: Option<LastContext>,
    #[serde(skip)]
    ui_prompt: Option<String>,
    /// Built on first open of the gallery header; needs no model.
    #[serde(skip)]
    gallery: Option<ui_nodes::gallery::Gallery>,

    /// The model chosen in the picker. Persisted; checked against the catalogue
    /// when it arrives (an id no longer offered, or not runnable here, is replaced).
    model: Option<Selection>,
    /// What actually loaded: `id` is the model the worker reports, which can be a
    /// CPU fallback for the selection.
    #[serde(skip)]
    loaded: Option<Selection>,
    /// The selection the current (or last) load was started for.
    #[serde(skip)]
    loaded_for: Option<Selection>,
    #[serde(skip)]
    catalog: Option<Catalog>,
    #[serde(skip)]
    catalog_requested: bool,
    #[serde(skip)]
    picker: PickerState,
    /// The model being switched to while the current one stays usable.
    #[serde(skip)]
    switching: Option<Selection>,
    /// The header's "Upgrade to ..." chip was dismissed for this session.
    #[serde(skip)]
    upgrade_dismissed: bool,

    /// The Documents side panel is open.
    docs_open: bool,
    /// Questions go to the documents (see `use_docs`). Switched on once, when
    /// the first file becomes ready; the user can turn it off.
    ask_docs: bool,
    /// The automatic switch-on above has happened.
    docs_auto_done: bool,
    #[serde(skip)]
    docs_panel: DocsPanel,
    #[serde(skip)]
    docs_run: Option<(u64, DocsRun)>,
    #[serde(skip)]
    docs_seq: u64,
    #[serde(skip)]
    docs_events: Events,
    #[serde(skip, default = "default_docs_io")]
    docs_io: Rc<dyn DocsIo>,
    /// Where the model runs. API keys in it persist only with "remember".
    providers: ProviderSettings,
    /// Search the web before answering. Off by default.
    web_search: bool,
    /// Answer with the agent loop (tools: web search when on, widgets, the helper's pointing
    /// and "Click it" clicks). Off by default; needs a server model that can call tools.
    #[serde(default)]
    agent_mode: bool,
    /// The server settings the worker was last given (holds keys: memory only).
    #[serde(skip)]
    applied: Option<String>,
    /// Stop was pressed (checked after a web search, before generating).
    #[serde(skip)]
    stop: Rc<std::cell::Cell<bool>>,
    /// The on-screen voice helper (B5): push-to-talk, spoken replies, pointing at widgets.
    #[serde(skip)]
    helper: HelperUi,
    /// The "Share this analysis" dialog (see `share_ui`).
    #[serde(skip)]
    share: SharePanel,
    #[cfg(test)]
    #[serde(skip)]
    docs_test_ready: Option<Vec<String>>,
}

impl Default for ChatApp {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            status: default_status(),
            load_progress: 0.0,
            generating: false,
            ready: false,
            events: Some(Rc::new(RefCell::new(VecDeque::new()))),
            ui_mode: true,
            constrain: true,
            profile: default_profile(),
            profile_changed: false,
            ask_swarm: false,
            ask_swarm_files: false,
            ask_swarm_docs: false,
            borrow_include_docs: false,
            swarm: ChatSwarm::default(),
            shared: SharedBoard::default(),
            swarm_fallback: None,
            swarm_status: String::new(),
            transcript: Vec::new(),
            pending_files: Vec::new(),
            notice: None,
            plan: None,
            device_memory_gb: None,
            last_context: None,
            ui_prompt: None,
            gallery: None,
            model: None,
            loaded: None,
            loaded_for: None,
            catalog: None,
            catalog_requested: false,
            picker: PickerState::default(),
            switching: None,
            upgrade_dismissed: false,
            docs_open: true,
            ask_docs: false,
            docs_auto_done: false,
            docs_panel: DocsPanel::new(),
            docs_run: None,
            docs_seq: 0,
            docs_events: Events::default(),
            docs_io: default_docs_io(),
            share: SharePanel::default(),
            providers: ProviderSettings::default(),
            web_search: false,
            agent_mode: false,
            applied: None,
            stop: Rc::default(),
            helper: HelperUi::default(),
            #[cfg(test)]
            docs_test_ready: None,
        }
    }
}

impl ChatApp {
    fn ensure_events(&mut self) -> EventQueue {
        if self.events.is_none() {
            self.events = Some(Rc::new(RefCell::new(VecDeque::new())));
        }
        self.events.as_ref().unwrap().clone()
    }

    /// Free GL resources the helper's mascot made (called on exit).
    #[cfg(feature = "glow")]
    pub fn release_gl(&mut self, gl: &eframe::glow::Context) {
        self.helper.release_gl(gl);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        #[cfg(feature = "glow")]
        self.helper.set_gl(_frame.gl());
        self.ui_inner(ui);
    }

    fn pump_events(&mut self) {
        let events = self.ensure_events();
        while let Some(event) = events.borrow_mut().pop_front() {
            match event {
                LlmEvent::Progress { text, fraction } => {
                    self.status = text;
                    self.load_progress = fraction;
                }
                LlmEvent::SwitchProgress { text, fraction } => {
                    self.status = text;
                    self.load_progress = fraction;
                }
                LlmEvent::SwitchFailed(error) => {
                    self.switching = None;
                    self.load_progress = 0.0;
                    self.status = format!(
                        "Could not switch to {}: {error}",
                        self.model
                            .as_ref()
                            .map_or_else(|| "the new model".to_owned(), |m| self.label_for(&m.id))
                    );
                }
                // `Ready` also ends a switch: the bridge's promise resolves with the new model.
                LlmEvent::Ready(loaded) => {
                    providers::set_server_engine(self.applied.is_some());
                    self.switching = None;
                    self.ready = true;
                    (self.plan, self.device_memory_gb) = request::parse_plan(&loaded);
                    self.last_context = None;
                    self.loaded = parse_loaded(&loaded).or_else(|| self.model.clone());
                    if let (Some(l), Some(c)) = (&self.loaded, &self.catalog) {
                        // Team rooms show this device's tier next to its name.
                        crate::apps::team_rooms::set_tier(model_picker::tier_of(c, &l.id).map_or("", |t| t.name()));
                    }
                    self.status = match &self.loaded {
                        Some(l) if l.engine == "openai" => providers::connected_status(
                            &l.id,
                            providers::host_of(self.providers.url(self.providers.kind)).as_deref(),
                        ),
                        Some(l) => format!(
                            "Running {} on {}",
                            self.label_for(&l.id),
                            model_picker::engine_label(&l.engine)
                        ),
                        None => "Ready".into(),
                    };
                }
                LlmEvent::Catalog(json) => match Catalog::from_json(&json) {
                    Ok(catalog) => {
                        crate::apps::team_rooms::set_catalog_gpu(catalog.device.webgpu);
                        self.model = model_picker::default_selection(&catalog, self.model.as_ref());
                        self.catalog = Some(catalog);
                    }
                    Err(e) => log::warn!("model catalogue did not parse: {e}"),
                },
                LlmEvent::LoadFailed(error) => {
                    self.applied = None;
                    providers::set_server_engine(false);
                    self.load_progress = 0.0;
                    self.status = llm_errors::describe(&error, &self.providers.secrets());
                }
                LlmEvent::AgentStatus(status) => {
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.reply.status = status;
                    }
                }
                LlmEvent::Searched(web) => {
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.reply.status.clear();
                        turn.reply.web = Some(web);
                    }
                }
                LlmEvent::Token(token) => {
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.reply.raw.push_str(&token);
                    }
                }
                LlmEvent::Finished { context, provider } => {
                    self.generating = false;
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.reply.switched = providers::switched_note(&provider);
                    }
                    if let Some(c) = request::parse_last_context(&context) {
                        self.last_context = Some(c);
                    }
                    if let Some(turn) = self.transcript.last_mut() {
                        if !turn.reply.done {
                            turn.reply.finish();
                        }
                    }
                }
                LlmEvent::Error(error) => {
                    let error = llm_errors::describe(&error, &self.providers.secrets());
                    self.generating = false;
                    match self.transcript.last_mut() {
                        // A failed generation belongs to its turn; sending re-enables.
                        Some(turn) if !turn.reply.done => {
                            turn.reply.status.clear();
                            turn.reply.error = Some(error);
                            turn.reply.done = true;
                        }
                        _ => self.status = error,
                    }
                }
            }
        }
    }

    fn ui_inner(&mut self, ui: &mut egui::Ui) {
        self.pump_events();
        self.drop_stale_server();
        self.pump_swarm(ui.ctx());
        self.pump_helper(ui.ctx());
        self.pump_docs(ui.ctx());
        self.poll_share_hook(ui.ctx());
        self.share.ui(ui.ctx());
        self.settle_interrupted();
        // Documents first; what is left (.txt, .md ...) are text attachments.
        let consumed = self.docs_panel.take_drops(ui.ctx());
        self.take_dropped_files(ui.ctx(), &consumed);
        file_drop_overlay(ui.ctx());
        let ready = self.ready_files();
        if !ready.is_empty() && !self.docs_auto_done {
            self.docs_auto_done = true;
            self.ask_docs = true;
        }

        let panel = &mut self.docs_panel;
        let shown = egui::Panel::right("docs_side_panel")
            .default_size(300.0)
            .show_collapsible(ui, &mut self.docs_open, |ui| panel.ui(ui));
        if shown.is_none() {
            // Collapsed: the panel still has to poll the bridge for progress.
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_size(ui.max_rect().min, egui::Vec2::ZERO))
                    .invisible(),
                |ui| panel.ui(ui),
            );
        }

        egui::CentralPanel::default().show(ui, |ui| {
            self.request_catalog(ui.ctx().clone());
            ui.heading(self.heading());
            ui.separator();

            self.model_row(ui);

            self.toolbar(ui);

            if self.ui_mode {
                ui.collapsing("Node gallery (no model needed)", |ui| {
                    let gallery = self
                        .gallery
                        .get_or_insert_with(ui_nodes::gallery::Gallery::load);
                    egui::ScrollArea::vertical()
                        .id_salt("ui_gallery_scroll")
                        .max_height(520.0)
                        .show(ui, |ui| gallery.ui(ui));
                });
                ui.collapsing("System prompt (read-only)", |ui| {
                    let profile = request::normalise_profile(&self.profile);
                    let prompt = self
                        .ui_prompt
                        .get_or_insert_with(|| fetch_ui_prompt(profile));
                    ui.add(
                        egui::Label::new(egui::RichText::new(prompt.as_str()).monospace().small())
                            .wrap(),
                    );
                });
            }

            ui.separator();

            let height = (ui.available_height() - COMPOSER_HEIGHT).max(160.0);
            let pressed = egui::ScrollArea::vertical()
                .id_salt("chat_transcript")
                .max_height(height)
                .auto_shrink([false, true])
                .stick_to_bottom(true)
                .show(ui, |ui| self.show_transcript(ui))
                .inner;

            // A generated button is a turn of its own.
            if let Some(label) = pressed {
                if self.can_send() {
                    self.send(ui.ctx(), &format!("Pressed \"{label}\"."));
                }
            }

            self.shared_board_ui(ui);

            ui.separator();
            self.composer(ui);
        });
        self.helper.end_frame(ui.ctx());
    }

    /// Advance the voice helper and run what it asks for: a spoken message, or a click the
    /// user approved with "Click it". A voice turn's reply is handed back to be spoken.
    fn pump_helper(&mut self, ctx: &egui::Context) {
        if self.helper.waiting_reply() {
            if let Some(turn) = self.transcript.last() {
                if turn.reply.done {
                    if turn.reply.error.is_some() {
                        self.helper.llm_failed();
                    } else {
                        let raw = turn.reply.raw.clone();
                        self.helper.llm_finished(&raw);
                    }
                }
            }
        }
        let (dt, now) = ctx.input(|i| (i.stable_dt, i.time));
        for action in self.helper.begin_frame(dt, now) {
            match action {
                HelperAction::Submit(text) => {
                    if self.can_send() && self.send(ctx, &text) {
                        self.helper.llm_started();
                    } else {
                        self.helper.llm_failed();
                    }
                }
                HelperAction::Trigger(target) => self.trigger_target(ctx, &target),
            }
        }
    }

    /// Run a widget's action after the user approved the helper's click on it.
    fn trigger_target(&mut self, ctx: &egui::Context, target: &str) {
        match target {
            "send" => {
                let prompt = self.prompt.clone();
                if self.can_send() && self.send(ctx, &prompt) {
                    self.prompt.clear();
                }
            }
            "composer" => ctx.memory_mut(|m| m.request_focus(egui::Id::new("chat_composer"))),
            "talk" => self.helper.talk(),
            "model_picker" => self.picker.open = true,
            "ask_swarm" => self.ask_swarm = !self.ask_swarm,
            "web_search" => self.web_search = !self.web_search,
            _ => {}
        }
    }

    /// Push-to-talk: one utterance per press; pressing again while listening ends it.
    fn talk_button(&mut self, ui: &mut egui::Ui) {
        let listening = self.helper.listening();
        let usable = self.helper.stt_supported() && self.helper.stt_consent();
        let text = if listening { "⏹ Done" } else { "🎤 Talk" };
        let talk = ui
            .add_enabled(
                usable && (listening || self.helper.speaking() || self.can_send()),
                egui::Button::new(text).selected(listening),
            )
            .on_hover_text("Press, say your question, then wait or press Done. Pressing Talk also stops the helper speaking.")
            .on_disabled_hover_text(if self.helper.stt_supported() {
                "Switch on voice input below first."
            } else {
                "This browser has no speech recognition."
            });
        self.helper.target("talk", "Talk", talk.rect);
        self.helper.set_home(talk.rect.right_center() + egui::vec2(26.0, 0.0));
        if talk.clicked() {
            self.helper.talk();
        }
    }

    /// The voice input switch (off by default) and the helper's last note.
    fn voice_row(&mut self, ui: &mut egui::Ui, now: f64) {
        if !self.helper.stt_supported() {
            return;
        }
        ui.horizontal(|ui| {
            let mut on = self.helper.stt_consent();
            if ui
                .checkbox(&mut on, "🎤 Voice input")
                .on_hover_text(
                    "Off by default. Your browser turns your speech into text; Chrome sends the audio \
                     to its speech service to do that. The microphone is used only after you press Talk, \
                     for one question. Answers are spoken with a voice on this device when there is one.",
                )
                .changed()
            {
                self.helper.set_stt_consent(on);
            }
            if let Some((text, at)) = &self.helper.notice {
                if now - at < NOTICE_SECS {
                    ui.weak(text.as_str());
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(NOTICE_SECS - (now - at)));
                }
            }
        });
    }

    /// Toggles, New chat and Stop.
    /// Picker button, Load/Switch button, status and progress.
    fn model_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match self.picker_button_text() {
                Some(text) => {
                    let picker = ui
                        .add_enabled(
                        !self.generating && self.switching.is_none(),
                        egui::Button::new(format!("🧠 {text}")),
                    )
                        .on_hover_text("Choose which model to run");
                    self.helper.target("model_picker", "Choose a model", picker.rect);
                    if picker.clicked() {
                        self.picker.open = true;
                    }
                }
                None => {
                    // The server choices need no catalogue.
                    let picker = ui.button("🧠 Choose a model");
                    self.helper.target("model_picker", "Choose a model", picker.rect);
                    if picker.clicked() {
                        self.picker.open = true;
                    }
                }
            }
            if let Some(text) = self.load_button_text() {
                if ui
                    .add_enabled(
                        !self.generating
                            && self.switching.is_none()
                            && self.providers.problem().is_none(),
                        egui::Button::new(text),
                    )
                    .clicked()
                {
                    self.load_or_switch(ui.ctx().clone());
                }
            }
            self.upgrade_chip(ui);
        });
        ui.label(&self.status);
        self.provider_row(ui);
        if self.picker.borrowing {
            ui.weak("Chat runs on the chosen room peer's GPU (end-to-end encrypted, sent to that peer only). Your documents and attached files stay on this device.");
            ui.checkbox(&mut self.borrow_include_docs, "Include document context with this borrowed turn")
                .on_hover_text("Off by default. Document answers and attached file text from earlier in this chat are normally left out of what the lender receives.");
            if self.borrow_include_docs {
                ui.colored_label(ui.visuals().warn_fg_color, "The lender will be able to read earlier document answers and attached file text. Counted in your privacy meter.");
            }
        }
        model_picker::fallback_banner(ui, self.picker.notice.as_deref());
        if let Some(note) = self.fallback_note() {
            ui.weak(note);
        }
        if (!self.ready || self.switching.is_some()) && self.load_progress > 0.0 {
            ui.add(egui::ProgressBar::new(self.load_progress).show_percentage());
        }

        if model_picker::picker_window(
            ui.ctx(),
            self.catalog.as_ref(),
            &mut self.picker,
            &mut self.model,
            self.ui_mode,
            &mut self.providers,
            other_sent_bytes(),
        ) {
            // A new choice takes effect on the next Load.
            self.load_progress = 0.0;
        }
    }

    /// Under the status line: the cloud consent and what the server choice means.
    fn provider_row(&mut self, ui: &mut egui::Ui) {
        if !self.providers.is_server() && !self.providers.allow_cloud {
            return;
        }
        providers::consent_ui(ui, &mut self.providers, other_sent_bytes());
        if let Some(problem) = self.providers.problem() {
            ui.colored_label(ui.visuals().warn_fg_color, problem);
        }
        if self.providers.is_server() {
            if !self.providers.stays_on_computer() {
                ui.weak("Attached files are sent with your message. Answers from the Documents panel are not.");
            }
            if !self.providers.usable_fallback().is_empty() && !fallback_supported() {
                ui.weak("This build does not use the fallback list yet; only the chosen provider is used.");
            }
        }
    }

    fn heading(&self) -> String {
        match providers::host_of(self.providers.url(self.providers.kind)) {
            Some(host) if self.providers.is_server() => format!(
                "🤖 LLM chat ({}, chats go to {host})",
                self.providers.kind.label()
            ),
            _ => format!(
                "🤖 Local in-browser LLM ({}, runs on your device)",
                self.heading_model()
            ),
        }
    }

    /// The server settings as they stand, to compare with what the worker has.
    fn server_fingerprint(&self) -> Option<String> {
        self.providers.config_json("")
    }

    /// The worker has a server engine that no longer matches the settings.
    fn server_stale(&self) -> bool {
        self.applied.is_some() && self.applied != self.server_fingerprint()
    }

    /// Settings changed after connecting (consent, key, provider ...): unload, so
    /// nothing more is sent under the old ones.
    fn drop_stale_server(&mut self) {
        if !self.ready || self.switching.is_some() || !self.server_stale() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if let Err(e) = crate::apps::browser_llm::unload_model() {
            log::warn!("unloadModel failed: {}", crate::apps::browser_llm::bridge_error(&e).message);
        }
        self.applied = None;
        providers::set_server_engine(false);
        self.ready = false;
        self.loaded = None;
        self.load_progress = 0.0;
        self.status = if self.providers.is_server() {
            "Provider settings changed. Press Connect.".to_owned()
        } else {
            default_status()
        };
    }

    /// Text from the user's documents may go to the model in use.
    fn model_may_see_documents(&self) -> bool {
        self.applied.is_none() || self.providers.stays_on_computer()
    }

    /// The chat-header offer to move up a tier; one click starts the switch.
    fn upgrade_chip(&mut self, ui: &mut egui::Ui) {
        let Some((tier, info)) = self.upgrade_offer() else {
            return;
        };
        let Some(next) = info.selection() else {
            return;
        };
        let text = model_picker::upgrade_chip_text(tier);
        if ui
            .button(format!("⬆ {text}"))
            .on_hover_text(format!(
                "{} ({}). The current model keeps working while it downloads.",
                self.label_for(&next.id),
                model_picker::format_size(info.size_mb)
            ))
            .clicked()
        {
            self.model = Some(next);
            self.load_progress = 0.0;
            self.load_or_switch(ui.ctx().clone());
        }
        if ui.small_button("✕").on_hover_text("Dismiss").clicked() {
            self.upgrade_dismissed = true;
        }
    }

    /// The upgrade to show, if any: a smaller tier runs, a bigger one fits, nothing
    /// is loading or generating, and the user has not dismissed it.
    fn upgrade_offer(&self) -> Option<(model_picker::Tier, model_picker::TierInfo)> {
        if self.providers.is_server() || self.upgrade_dismissed || !self.ready || self.switching.is_some() || self.generating {
            return None;
        }
        let loaded = self.loaded.as_ref()?;
        model_picker::upgrade_target(self.catalog.as_ref()?, &loaded.id)
    }

    /// The first load goes through `initialize_model`; once a model is running, a
    /// change goes through the bridge's switch so the running one keeps answering.
    fn load_or_switch(&mut self, ctx: egui::Context) {
        // A server is never "switched" to: a fresh load drops queued requests, so
        // none of them (a peer's, say) ends up at the server.
        if !self.providers.is_server()
            && self.ready
            && self.loaded.is_some()
            && self.model.is_some()
        {
            self.switch_model(ctx);
        } else {
            self.initialize_model(ctx);
        }
    }

    /// Bookkeeping before a switch; unlike `begin_load` the current model stays
    /// `ready`. Returns the config and the size hints for the bridge.
    fn begin_switch(&mut self) -> (String, String) {
        // Only between device models (see `load_or_switch`).
        self.applied = None;
        self.switching = self.model.clone();
        self.loaded_for = self.model.clone();
        self.load_progress = 0.0;
        self.status = "Downloading weights (0%)".to_owned();
        let hints = match (&self.catalog, &self.loaded, &self.model) {
            (Some(c), Some(l), Some(m)) => model_picker::switch_hints(c, &l.id, &m.id),
            _ => "{}".to_owned(),
        };
        (self.model_config().to_json(), hints)
    }

    /// The catalogue label for an id, or the id itself.
    fn label_for(&self, id: &str) -> String {
        self.catalog
            .as_ref()
            .and_then(|c| c.find(id))
            .map(|m| m.label.clone())
            .unwrap_or_else(|| {
                id.rsplit('/')
                    .next()
                    .unwrap_or(id)
                    .trim_end_matches("-MLC")
                    .to_owned()
            })
    }

    fn heading_model(&self) -> String {
        match (&self.loaded, &self.model) {
            (Some(l), _) => self.label_for(&l.id),
            (None, Some(m)) => self.label_for(&m.id),
            (None, None) => MODEL_LABEL.to_owned(),
        }
    }

    /// `None` until the catalogue has arrived.
    fn picker_button_text(&self) -> Option<String> {
        if self.providers.is_server() {
            return Some(self.providers.kind.label().to_owned());
        }
        let catalog = self.catalog.as_ref()?;
        Some(
            self.model
                .as_ref()
                .and_then(|s| catalog.find(&s.id))
                .map(model_picker::button_text)
                .unwrap_or_else(|| "Choose a model".to_owned()),
        )
    }

    /// "Load model" before anything is loaded, "Switch to …" when the selection
    /// differs from what runs, nothing when the selection is already running.
    fn load_button_text(&self) -> Option<String> {
        if self.providers.is_server() {
            let connected = self.ready && self.applied.is_some() && !self.server_stale();
            return (!connected).then(|| "Connect".to_owned());
        }
        match (&self.loaded, &self.model) {
            (None, _) => Some("Load model".to_owned()),
            (Some(l), Some(m)) if l.id != m.id && !self.fell_back_from(m) => {
                Some(format!("Switch to {}", self.label_for(&m.id)))
            }
            _ => None,
        }
    }

    /// The worker ran a CPU model in place of this WebLLM selection.
    fn fell_back_from(&self, selected: &Selection) -> bool {
        self.loaded.as_ref().is_some_and(|l| {
            l.id != selected.id && l.engine == "transformers" && selected.engine == "webllm"
        }) && self.ready
            && self.loaded_for.as_ref() == Some(selected)
    }

    fn fallback_note(&self) -> Option<String> {
        let m = self.model.as_ref()?;
        if !self.providers.is_server() && self.fell_back_from(m) {
            Some(format!(
                "{} can't run on this GPU, so the CPU engine is running {} instead.",
                self.label_for(&m.id),
                self.label_for(&self.loaded.as_ref()?.id)
            ))
        } else {
            None
        }
    }

    /// The config for the current selection (the default model before the
    /// catalogue arrives).
    fn model_config(&self) -> crate::apps::llm::ModelConfig {
        match &self.model {
            Some(m) => crate::apps::llm::ModelConfig::for_model(&m.id, &m.engine),
            None => crate::apps::llm::ModelConfig::default(),
        }
    }

    /// Fetch the picker's catalogue once.
    #[cfg(target_arch = "wasm32")]
    fn request_catalog(&mut self, ctx: egui::Context) {
        use wasm_bindgen_futures::JsFuture;
        if self.catalog_requested {
            return;
        }
        self.catalog_requested = true;
        let events = self.ensure_events();
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(p) = crate::apps::browser_llm::list_models() {
                match JsFuture::from(p).await {
                    Ok(v) => {
                        if let Some(json) = v.as_string() {
                            events.borrow_mut().push_back(LlmEvent::Catalog(json));
                        }
                    }
                    Err(e) => log::warn!("listModels failed: {e:?}"),
                }
            }
            ctx.request_repaint();
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn request_catalog(&mut self, _ctx: egui::Context) {
        self.catalog_requested = true;
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!self.generating, |ui| {
                ui.checkbox(&mut self.ui_mode, "Generative UI")
                    .on_hover_text("Ask for structured output and render it as widgets");
                ui.add_enabled(
                    self.ui_mode,
                    egui::Checkbox::new(&mut self.constrain, "Constrain output"),
                )
                .on_hover_text("Constrain decoding with the node schema (off = A/B baseline)");
                ui.add_enabled_ui(self.ui_mode, |ui| {
                    let before = self.profile.clone();
                    egui::ComboBox::from_label("Elements")
                        .selected_text(request::profile_label(&self.profile))
                        .show_ui(ui, |ui| {
                            for (value, label, hover) in request::PROFILES {
                                ui.selectable_value(&mut self.profile, value.to_owned(), label)
                                    .on_hover_text(hover);
                            }
                        });
                    if before != self.profile {
                        // The displayed prompt and the compiled grammar both depend on it.
                        self.ui_prompt = None;
                        self.profile_changed = true;
                    }
                });
                ui.checkbox(&mut self.docs_open, "📄 Documents")
                    .on_hover_text("Show the panel to add and manage your spreadsheets and documents");
                if ui.button("New chat").clicked() {
                    self.cancel_docs();
                    // Clearing the field also clears what is persisted at the next save.
                    self.transcript.clear();
                    self.pending_files.clear();
                    self.last_context = None;
                }
            });

            #[cfg(target_arch = "wasm32")]
            if ui
                .add_enabled(self.generating, egui::Button::new("Stop"))
                .clicked()
            {
                self.stop.set(true);
                crate::apps::browser_llm::interrupt_generation();
                crate::apps::browser_llm::agent_stop();
                // A "Click it" still on screen belongs to the stopped turn: it goes too.
                self.helper.cancel();
                self.cancel_docs();
            }
        });

        if self.profile_changed && self.ui_mode {
            ui.weak("changing elements recompiles the output grammar (~10 s on the next message)");
        }
    }

    /// Every turn, oldest first. Returns the label of a generated button pressed
    /// this frame, if any.
    fn show_transcript(&mut self, ui: &mut egui::Ui) -> Option<String> {
        if self.transcript.is_empty() {
            ui.weak(
                "Ask for something — e.g. \"plan a 3-day trip to Goa\". Replies arrive as live \
                 widgets; change them and your changes go with your next message.",
            );
            return None;
        }
        let mut pressed = None;
        let me = self.swarm.me().to_owned();
        let mut shares = Vec::new();
        let mut cited: Option<Source> = None;
        let mut share: Option<(String, serde_json::Value)> = None;
        for (i, turn) in self.transcript.iter_mut().enumerate() {
            // Every widget, plot and graph id is unique per turn.
            ui.push_id(("turn", i), |ui| {
                user_bubble(ui, turn);
                ui.add_space(4.0);
                if let Some(label) = assistant_reply(ui, &mut turn.reply) {
                    pressed = Some(label);
                }
                if let Some(note) = &turn.reply.switched {
                    ui.weak(note.as_str());
                }
                if turn.reply.done && let Some(web) = &turn.reply.web {
                    web_search::sources_ui(ui, web);
                }
                if let Some(s) = citation_chips(ui, &turn.reply.citations) {
                    cited = Some(s);
                }
                if turn.reply.done
                    && let Some(query) = &turn.reply.share_query
                    && ui
                        .small_button("Share…")
                        .on_hover_text("Preview and share this answer as an encrypted link, a peer link or a file")
                        .clicked()
                {
                    share = Some((turn.user_content(), query.clone()));
                }
                if turn.reply.done && turn.reply.error.is_none() {
                    share_buttons(ui, &turn.reply.nodes, &me, i, &self.shared, &mut shares);
                }
            });
            ui.add_space(10.0);
        }
        for (wid, spec) in shares {
            self.shared.create(wid, &me, spec);
        }
        if let Some(source) = cited {
            self.docs_panel.open_source(&source);
        }
        if let Some((question, query)) = share {
            self.share.start(ui.ctx(), &question, query);
        }
        pressed
    }

    /// Test hook: `window.__shareCmd = "open"` acts as clicking "Share…" on the newest shareable answer.
    #[cfg(target_arch = "wasm32")]
    fn poll_share_hook(&mut self, ctx: &egui::Context) {
        let g = js_sys::global();
        if js_sys::Reflect::get(&g, &"__shareCmd".into()).ok().and_then(|v| v.as_string()).as_deref() != Some("open") {
            return;
        }
        let _ = js_sys::Reflect::set(&g, &"__shareCmd".into(), &wasm_bindgen::JsValue::NULL);
        if let Some(t) = self.transcript.iter().rev().find(|t| t.reply.done && t.reply.share_query.is_some()) {
            let (q, query) = (t.user_content(), t.reply.share_query.clone().unwrap_or_default());
            self.share.start(ctx, &q, query);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_share_hook(&mut self, _ctx: &egui::Context) {}

    /// Free swarm / Priority and the mock balance. Experimental: shown only when the
    /// page URL has `paid=1` (the session's agent has the paid lane on). Credits, not money.
    #[cfg(feature = "swarm-paid")]
    fn paid_toggle(ui: &mut egui::Ui) {
        let session = crate::apps::swarm_demo::swarm_session();
        let Some(v) = session.borrow().paid_view() else {
            return;
        };
        let mut priority = v.buying_priority;
        ui.separator();
        ui.selectable_value(&mut priority, false, "Free swarm")
            .on_hover_text("Peers answer for free, in the shared queue.");
        ui.selectable_value(&mut priority, true, "Priority")
            .on_hover_text("Peers that sell their idle GPU answer first, for mock credits.");
        ui.weak(format!("{} credits", crate::apps::swarm::paid::credits(v.balance_mc)));
        if priority != v.buying_priority {
            session.borrow_mut().set_priority(priority);
        }
    }

    /// Polls and checklists shared with the swarm, live for every peer.
    fn shared_board_ui(&mut self, ui: &mut egui::Ui) {
        if self.shared.is_empty() {
            return;
        }
        let me = self.swarm.me().to_owned();
        let mut votes = Vec::new();
        let mut checks = Vec::new();
        egui::CollapsingHeader::new(format!("🐝 Shared widgets ({})", self.shared.widgets.len()))
            .default_open(true)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("shared_widgets")
                    .max_height(200.0)
                    .show(ui, |ui| {
                        for w in &self.shared.widgets {
                            ui.push_id(&w.wid, |ui| {
                                shared_widget_ui(ui, w, &me, &mut votes, &mut checks);
                            });
                            ui.separator();
                        }
                    });
            });
        for (wid, option) in votes {
            self.shared.vote(&wid, &me, option);
        }
        for (wid, item, checked) in checks {
            self.shared.check(&wid, &me, item, checked);
        }
    }

    /// Pending-changes chip, the text box and Send.
    fn composer(&mut self, ui: &mut egui::Ui) {
        let pending = self.pending_changes();
        if !pending.is_empty() {
            ui.horizontal(|ui| {
                let n = pending.len();
                ui.label(
                    egui::RichText::new(format!(
                        "🖊 {n} change{} will be sent with your next message",
                        if n == 1 { "" } else { "s" }
                    ))
                    .weak(),
                )
                .on_hover_text(pending.join("\n"));
                if ui
                    .small_button("discard")
                    .on_hover_text("Keep the widgets as they are but don't tell the model")
                    .clicked()
                {
                    self.commit_baselines();
                }
            });
        }

        if !self.pending_files.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let mut remove = None;
                for (i, f) in self.pending_files.iter().enumerate() {
                    ui.label(format!("📎 {} · {}", f.name, request::human_size(f.size)));
                    if ui
                        .small_button("✕")
                        .on_hover_text("Don't attach this file")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                }
                if let Some(i) = remove {
                    self.pending_files.remove(i);
                }
            });
        }

        let now = ui.input(|i| i.time);
        if let Some((text, until)) = &self.notice {
            if now < *until {
                ui.weak(text.as_str());
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f64(until - now));
            }
        }

        let id = egui::Id::new("chat_composer");
        // Enter sends; Shift+Enter is left to the text box as a newline.
        let enter = ui.memory(|m| m.has_focus(id))
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));

        ui.horizontal(|ui| {
            let send_width = 120.0;
            let composer = ui.add(
                egui::TextEdit::multiline(&mut self.prompt)
                    .id(id)
                    .desired_rows(2)
                    .desired_width(ui.available_width() - send_width)
                    .hint_text("Reply, or change the widgets above and press Send"),
            );
            self.helper.target("composer", "Message box", composer.rect);
            let can = self.can_send()
                && (!self.prompt.trim().is_empty()
                    || !pending.is_empty()
                    || !self.pending_files.is_empty());
            let send = ui.add_enabled(can, egui::Button::new("Send"));
            self.helper.target("send", "Send", send.rect);
            if (send.clicked() || (enter && can)) && self.send(ui.ctx(), &self.prompt.clone()) {
                self.prompt.clear();
            }
            self.talk_button(ui);
        });
        self.voice_row(ui, now);

        ui.horizontal(|ui| {
            let swarm = ui
                .checkbox(&mut self.ask_swarm, "🐝 Ask the swarm")
                .on_hover_text(
                    "Send the next message to peers on the P2P swarm instead of the local model. \
                     Falls back to the local model if no peer answers.",
                );
            self.helper.target("ask_swarm", "Ask the swarm", swarm.rect);
            if self.ask_swarm {
                ui.checkbox(&mut self.ask_swarm_files, "📁 use peers' files")
                    .on_hover_text(
                        "Ask for answers grounded in files peers shared privately. Their files \
                         never leave their browsers; you get an answer, not the file.",
                    );
            }
            if self.ask_swarm {
                let ready = crate::apps::swarm::identity::wire::secure_ready();
                ui.add_enabled_ui(ready, |ui| {
                    ui.checkbox(&mut self.ask_swarm_docs, "📄 use peers' documents")
                        .on_hover_text(
                            "Ask peers about the spreadsheets and documents they chose to share. Each peer \
                             answers on its own device under its own rules (totals, not rows); the files \
                             never leave. Questions and answers are signed and sealed.",
                        )
                        .on_disabled_hover_text("Needs the signed and sealed swarm, which this build does not have.");
                });
            }
            #[cfg(feature = "swarm-paid")]
            if self.ask_swarm {
                Self::paid_toggle(ui);
            }
            if !self.swarm_status.is_empty() {
                ui.weak(self.swarm_status.as_str());
            }
        });
        ui.horizontal_wrapped(|ui| {
            let local_turn = !self.ask_swarm && !self.picker.borrowing;
            ui.add_enabled_ui(local_turn && !self.generating, |ui| {
                ui.checkbox(&mut self.web_search, "🔎 Web search")
                    .on_hover_text(web_search::WHAT_IS_SENT)
                    .on_disabled_hover_text("Not used for swarm or borrowed turns, or while answering.");
            });
            if self.web_search && local_turn {
                ui.weak(web_search::WHAT_IS_SENT);
            }
            let agent_ok = agent_available();
            // Agent turns are plain text: with Generative UI on, the turn would quietly take the widget path.
            let ui_mode = self.ui_mode;
            ui.add_enabled_ui(local_turn && !self.generating && agent_ok && !ui_mode, |ui| {
                ui.checkbox(&mut self.agent_mode, "🛠 Agent")
                    .on_hover_text(
                        "The model may use tools: web search (only with Web search on) and pointing \
                         at parts of this app. A click always waits for you to press \"Click it\".",
                    )
                    .on_disabled_hover_text(if ui_mode {
                        "Turn off Generative UI to use the agent: agent replies are text."
                    } else {
                        "Needs a server model that can call tools, and a local turn."
                    });
            });
        });
        crate::apps::swarm_files::show(ui, &self.pending_files);

        let docs_summary = self.docs_panel.summary();
        if !docs_summary.is_empty() || self.ask_docs {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!self.generating, |ui| {
                    ui.checkbox(&mut self.ask_docs, "📄 Ask my documents").on_hover_text(
                        "Answer from the files in the Documents panel, with citations. \
                         Off is an ordinary chat. A message with attached text files is always an ordinary chat.",
                    );
                });
                ui.weak(docs_summary);
            });
        }

        if let Some(line) = request::context_line(
            self.plan.as_ref(),
            self.device_memory_gb,
            self.last_context.as_ref(),
        ) {
            ui.weak(line);
        }
    }

    /// A turn restored from storage, or one whose generation was lost, cannot
    /// still be generating: mark it interrupted so sending re-enables.
    fn settle_interrupted(&mut self) {
        if self.generating {
            return;
        }
        for turn in &mut self.transcript {
            if !turn.reply.done {
                turn.reply.done = true;
                turn.reply.error = Some(INTERRUPTED.to_owned());
            }
        }
    }

    /// Files dropped on the window this frame become attachment chips.
    fn take_dropped_files(&mut self, ctx: &egui::Context, consumed: &[String]) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        let now = ctx.input(|i| i.time);
        for file in dropped {
            if consumed.contains(&file.name) {
                continue;
            }
            let name = if file.name.is_empty() {
                file.path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".to_owned())
            } else {
                file.name.clone()
            };
            let bytes: Option<Vec<u8>> = match (&file.bytes, &file.path) {
                (Some(b), _) => Some(b.to_vec()),
                #[cfg(not(target_arch = "wasm32"))]
                (None, Some(path)) => std::fs::read(path).ok(),
                _ => None,
            };
            self.accept_file(&name, bytes.as_deref(), now);
        }
    }

    /// Add a dropped file as an attachment, or explain why not.
    fn accept_file(&mut self, name: &str, bytes: Option<&[u8]>, now: f64) {
        match bytes.map(|b| request::text_attachment(name, b)) {
            Some(Ok(a)) => self.pending_files.push(a),
            Some(Err("not a text file")) | None => {
                self.notice = Some((
                    format!("Only text files can be attached — this model reads text ({name})."),
                    now + NOTICE_SECS,
                ));
            }
            Some(Err(why)) => {
                self.notice = Some((format!("{name}: {why}."), now + NOTICE_SECS));
            }
        }
    }

    /// Files the documents flow may use (ready and switched on).
    fn ready_files(&self) -> Vec<String> {
        #[cfg(test)]
        if let Some(ids) = &self.docs_test_ready {
            return ids.clone();
        }
        self.docs_panel.ready_ids()
    }

    /// A typed question goes to the documents when "Ask my documents" is on and
    /// a file is ready. Messages with attached text files, widget changes or
    /// the swarm toggle stay an ordinary chat turn.
    fn use_docs(&self, typed: &str, changes: &[String], attachments: &[Attachment]) -> bool {
        self.ask_docs
            && !self.ask_swarm
            && changes.is_empty()
            && attachments.is_empty()
            && !typed.trim().is_empty()
            && !self.ready_files().is_empty()
    }

    fn start_docs_turn(&mut self, ctx: &egui::Context, q: &str) {
        self.generating = true;
        self.docs_seq += 1;
        let id = self.docs_seq;
        let budget = self.plan.as_ref().map(|p| p.budget);
        let limits = budget.map_or(Limits::default(), |b| Limits { budget_tokens: b });
        let run = DocsRun::new(q, self.ready_files(), limits);
        let step = run.start();
        self.docs_run = Some((id, run));
        self.docs_step(ctx, id, step);
    }

    fn docs_step(&mut self, ctx: &egui::Context, id: u64, step: Step) {
        match step {
            Step::Do(action) => {
                let status = self.docs_run.as_ref().map_or("", |(_, r)| r.status());
                if let Some(turn) = self.transcript.last_mut() {
                    turn.reply.status = status.to_owned();
                }
                if (!self.ready || !self.model_may_see_documents())
                    && matches!(action, docs_chat::Action::Model { .. })
                {
                    // No model: answer the step at once so the flow takes its
                    // fallback (candidates[0], the code summary, the best passage).
                    self.docs_events.borrow_mut().push_back((
                        id,
                        docs_chat::Input::Text(Err("No model may read the documents.".to_owned())),
                    ));
                    ctx.request_repaint();
                    return;
                }
                self.docs_io.perform(id, action, self.docs_events.clone(), ctx);
            }
            Step::Done(answer) => {
                self.docs_run = None;
                self.generating = false;
                if let Some(turn) = self.transcript.last_mut() {
                    let r = &mut turn.reply;
                    r.status.clear();
                    match answer.outcome {
                        Outcome::Failed(why) => r.error = Some(why),
                        _ => {
                            r.nodes = NodeInstance::from_nodes(answer.nodes);
                            r.baseline = r.nodes.clone();
                            r.citations = answer.citations;
                            r.plain = Some(answer.plain);
                            r.share_query = answer.query;
                        }
                    }
                    r.done = true;
                }
            }
        }
    }

    /// Fold finished bridge and model calls into the documents turn in flight.
    fn pump_docs(&mut self, ctx: &egui::Context) {
        loop {
            let event = self.docs_events.borrow_mut().pop_front();
            let Some((id, input)) = event else { break };
            let step = match self.docs_run.as_mut() {
                Some((cur, run)) if *cur == id => run.feed(input),
                _ => continue, // a call from a stopped turn
            };
            self.docs_step(ctx, id, step);
        }
    }

    /// Stop ends the documents turn; its late replies are ignored.
    fn cancel_docs(&mut self) {
        if self.docs_run.take().is_some() {
            self.generating = false;
            if let Some(turn) = self.transcript.last_mut() {
                turn.reply.status.clear();
                turn.reply.error = Some("Stopped.".to_owned());
                turn.reply.done = true;
            }
        }
    }

    fn can_send(&self) -> bool {
        // The swarm needs no local model (a fallback without one reports an error),
        // and neither do document questions: code answers the ones it can decide,
        // and the rest fall back to the code summary or the best passage.
        (self.ready || self.ask_swarm || self.picker.borrowing || self.docs_without_model())
            && !(self.ready && self.server_stale())
            && !self.generating
    }

    /// "Ask my documents" is on and a file is ready, so a typed question can go
    /// to the documents even before a model is loaded.
    fn docs_without_model(&self) -> bool {
        self.ask_docs && !self.ask_swarm && !self.ready_files().is_empty()
    }

    /// Everything the user changed since the last send, across all replies.
    fn pending_changes(&self) -> Vec<String> {
        changes::pending_changes(
            self.transcript
                .iter()
                .filter(|t| t.reply.ui && t.reply.done)
                .map(|t| (t.reply.baseline.as_slice(), t.reply.nodes.as_slice())),
        )
    }

    /// Mark every reply's current values as known to the model.
    fn commit_baselines(&mut self) {
        for turn in &mut self.transcript {
            turn.reply.baseline = turn.reply.nodes.clone();
        }
    }

    /// Completed exchanges, as the messages that go back into the model's
    /// history, with their pin flags (the worker never trims pinned ones).
    fn history_messages(&self) -> Vec<Msg> {
        let mut out = Vec::new();
        for t in self
            .transcript
            .iter()
            .filter(|t| t.reply.done && t.reply.error.is_none())
            .filter(|t| t.reply.plain.is_none() || self.model_may_see_documents())
        {
            out.push(Msg::new("user", t.user_content()).pinned(t.user_pinned));
            out.push(Msg::new("assistant", t.reply.history_content()).pinned(t.reply.pinned));
        }
        out
    }

    /// The request a lender receives (security review H2): the system prompt and the conversation's
    /// chat text only. Exchanges built from the user's documents or attached files are left out, and
    /// so are this message's attachment bodies, unless `include_docs`. Returns the messages JSON and
    /// the number of document-derived bytes it includes (for the privacy meter).
    fn borrowed_request(&self, sent: &str, current_full: &str, user_pinned: bool, include_docs: bool) -> (String, usize) {
        let kept = crate::apps::swarm::borrow::select_history(&self.transcript, Turn::document_derived, include_docs);
        let mut history = Vec::new();
        let mut doc_bytes = 0usize;
        for t in kept.into_iter().filter(|t| t.reply.done && t.reply.error.is_none()) {
            let (user, assistant) = (t.user_content(), t.reply.history_content());
            if t.document_derived() {
                doc_bytes += user.len() + assistant.len();
            }
            history.push(Msg::new("user", user).pinned(t.user_pinned));
            history.push(Msg::new("assistant", assistant).pinned(t.reply.pinned));
        }
        let current = if include_docs {
            doc_bytes += current_full.len().saturating_sub(sent.len());
            current_full.to_owned()
        } else {
            sent.to_owned()
        };
        let mut messages = request::conversation(&history, Msg::new("user", current).pinned(user_pinned));
        if !self.ui_mode {
            messages.insert(0, Msg::new("system", "You are a helpful assistant."));
        }
        (request::messages_json(&messages), doc_bytes)
    }

    /// Start a new turn. Returns false when there is nothing to send.
    fn send(&mut self, ctx: &egui::Context, typed: &str) -> bool {
        let changes = self.pending_changes();
        let mut sent = request::user_turn(typed, &changes);
        if sent.is_empty() {
            if self.pending_files.is_empty() {
                return false;
            }
            sent = request::ATTACHMENT_ONLY.to_owned();
        }
        let attachments = std::mem::take(&mut self.pending_files);
        let to_docs = self.use_docs(typed, &changes, &attachments);
        // A message that carries files stays in context by default.
        let user_pinned = !attachments.is_empty();
        let content = request::user_content(&attachments, &sent);

        let mut messages = request::conversation(
            &self.history_messages(),
            Msg::new("user", content.clone()).pinned(user_pinned),
        );
        if !self.ui_mode {
            // In UI mode the harness adds its own system prompt.
            messages.insert(0, Msg::new("system", "You are a helpful assistant."));
        }
        // What a lender would get, built before this turn joins the transcript.
        let include_docs = std::mem::take(&mut self.borrow_include_docs);
        let borrow_req = (self.picker.borrowing && !self.ask_swarm)
            .then(|| self.borrowed_request(&sent, &content, user_pinned, include_docs));
        self.commit_baselines();
        let shown = if !typed.trim().is_empty() {
            typed.trim().to_owned()
        } else if !changes.is_empty() {
            request::CHOICES_ONLY.to_owned()
        } else {
            request::ATTACHMENT_ONLY.to_owned()
        };
        let ui_mode = self.ui_mode;
        self.transcript.push(Turn {
            typed: shown,
            changes,
            sent,
            attachments,
            user_pinned,
            reply: Reply::pending(ui_mode),
        });
        if to_docs {
            self.start_docs_turn(ctx, typed.trim());
            return true;
        }
        let request_json = request::messages_json(&messages);
        self.stop.set(false);
        if let Some((borrow_json, doc_bytes)) = borrow_req {
            self.start_borrowed(ctx, request_json, borrow_json, doc_bytes, ui_mode);
        } else if self.ask_swarm {
            self.start_swarm(ctx, content, request_json, ui_mode);
        } else {
            let search = self.search_query(typed);
            if !self.model_may_see_documents() {
                // Attached file text leaves this computer: count it on the privacy meter.
                let files = self
                    .transcript
                    .iter()
                    .filter(|t| t.reply.plain.is_none())
                    .map(|t| t.user_content().len().saturating_sub(t.sent.len()))
                    .sum();
                crate::apps::landing::mark_files_sent(files);
            }
            let agent_msgs = (self.agent_mode && !ui_mode && agent_available())
                .then(|| agent_turn::messages_json(&request_json))
                .flatten();
            match agent_msgs {
                Some(msgs) => self.start_agent(ctx.clone(), msgs, search.is_some()),
                None => self.start_generation(ctx.clone(), request_json, ui_mode, search),
            }
        }
        true
    }

    /// What to search the web for: only what the person typed, and only with the
    /// toggle on. A widget button press is not a question.
    fn search_query(&self, typed: &str) -> Option<String> {
        let q = typed.trim();
        (self.web_search && !q.is_empty() && !q.starts_with("Pressed \""))
            .then(|| q.to_owned())
    }

    /// Submit the turn to the swarm; on any failure to even start, answer locally.
    fn start_swarm(&mut self, ctx: &egui::Context, text: String, local: String, ui_mode: bool) {
        self.generating = true;
        if let Some(turn) = self.transcript.last_mut() {
            // Swarm answers are plain text, whatever the local UI mode.
            turn.reply.ui = false;
        }
        let text = if self.ask_swarm_docs && crate::apps::swarm::identity::wire::secure_ready() {
            crate::apps::swarm::docs_remote::mark(&text)
        } else if self.ask_swarm_files {
            crate::apps::swarm::files::mark(&text)
        } else {
            text
        };
        match self.swarm.begin(text) {
            Ok(()) => {
                self.swarm_fallback = Some((local, ui_mode));
                self.swarm_status = "asking the swarm…".to_owned();
                ctx.request_repaint();
            }
            Err(why) => self.fall_back_to_local(ctx, &local, ui_mode, &why),
        }
    }

    /// Run the turn on the chosen team-room peer's GPU: `borrow_json` (the filtered request, see
    /// [`Self::borrowed_request`]) and the decoding options travel as a direct task sealed to that one
    /// lender, never an offer to the room. `local` is the full request, for the local fallback only.
    /// If the lender is gone, answer locally with a notice; a borrowed turn is never broadcast.
    fn start_borrowed(&mut self, ctx: &egui::Context, local: String, borrow_json: String, doc_bytes: usize, ui_mode: bool) {
        self.generating = true;
        let Some(lender) = self.lender_peer() else {
            self.fall_back_to_local(ctx, &local, ui_mode, BORROW_LENDER_GONE);
            return;
        };
        let options = ui_mode.then(|| request::options_json(self.constrain, request::normalise_profile(&self.profile)));
        let text = crate::apps::swarm::borrow::mark(&borrow_json, options.as_deref());
        match self.swarm.begin_to(text, Some(lender)) {
            Ok(()) => {
                // Document-derived bytes only leave the device when the user opted in.
                crate::apps::landing::mark_files_sent(doc_bytes);
                self.swarm_fallback = Some((local, ui_mode));
                self.swarm_status = "borrowing a peer's GPU…".to_owned();
                ctx.request_repaint();
            }
            Err(why) => self.fall_back_to_local(ctx, &local, ui_mode, &why),
        }
    }

    /// The peer id of the lender picked in the model picker, while it is still offered.
    fn lender_peer(&self) -> Option<String> {
        match &self.picker.borrow {
            Some(crate::apps::team_rooms::BorrowOffer::Available { peer_id, .. }) => Some(peer_id.clone()),
            _ => None,
        }
    }

    /// The swarm cannot answer this turn: run it on the local model.
    fn fall_back_to_local(&mut self, ctx: &egui::Context, local: &str, ui_mode: bool, why: &str) {
        self.swarm_status = why.to_owned();
        if let Some(turn) = self.transcript.last_mut() {
            turn.reply.ui = ui_mode;
            turn.reply.raw.clear();
            turn.reply.source = None;
        }
        if self.ready {
            self.start_generation(ctx.clone(), local.to_owned(), ui_mode, None);
        } else {
            self.generating = false;
            if let Some(turn) = self.transcript.last_mut() {
                turn.reply.error = Some(format!("{why} (and the local model is not loaded)"));
                turn.reply.done = true;
            }
        }
    }

    /// Fold swarm progress into the turn in flight (once per frame).
    fn pump_swarm(&mut self, ctx: &egui::Context) {
        crate::apps::swarm_files::ensure_loaded(ctx);
        self.pump_borrow();
        if self.ask_swarm || self.picker.borrowing {
            // Shared widgets only update while the session is open.
            self.swarm.ensure_connected();
        }
        let view = self.swarm.poll();
        for (origin, wire) in self.swarm.take_widget_msgs() {
            self.shared.on_wire_from(&origin, wire);
        }
        if self.swarm.take_just_connected() {
            self.shared.announce();
        }
        if self.swarm.is_connected() {
            for wire in self.shared.take_outbox() {
                self.swarm.send_widget(&wire);
            }
            // Frames drive the board, so keep them coming for remote votes.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        } else {
            // Nothing to send to; `announce` covers these ops on connect.
            self.shared.discard_outbox();
        }
        let Some(view) = view else {
            return;
        };
        if view.fallback {
            let (local, ui_mode) = self.swarm_fallback.take().unwrap_or_default();
            let why = view.error.unwrap_or(view.status);
            self.fall_back_to_local(ctx, &local, ui_mode, &why);
            return;
        }
        self.swarm_status = view.status.clone();
        if let Some(turn) = self.transcript.last_mut() {
            turn.reply.raw = view.text;
            if view.finished {
                turn.reply.source = Some(view.status);
                turn.reply.finish();
            }
        }
        if view.finished {
            self.generating = false;
            self.swarm_fallback = None;
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    /// Team room: refresh what the picker may offer ("Borrow a peer's GPU") and take the person's
    /// choice. If the lender leaves while borrowing, fall back to this browser's model with a notice.
    fn pump_borrow(&mut self) {
        let members = crate::apps::swarm_demo::room_members();
        self.apply_borrow(&members);
    }

    fn apply_borrow(&mut self, members: &[crate::apps::team_rooms::Member]) {
        use crate::apps::team_rooms::{self as rooms, Borrowing};
        if rooms::active_team().is_none() {
            self.picker.borrow = None;
            self.picker.borrowing = false;
            return;
        }
        let gpu_ok = rooms::gpu_ok();
        self.picker.borrow = Some(rooms::borrow_offer(gpu_ok, members));
        if let Some(on) = self.picker.borrow_choice.take() {
            self.picker.borrowing = on;
        }
        if self.picker.borrowing {
            if let Borrowing::LenderLeft(notice) = rooms::borrow_check(gpu_ok, members) {
                self.picker.borrowing = false;
                self.swarm_status = notice.clone();
                self.picker.notice = Some(notice);
            }
        }
    }

    /// Bookkeeping shared by both targets before a (re)load.
    fn begin_load(&mut self) -> String {
        self.ready = false;
        self.loaded = None;
        self.loaded_for = self.model.clone();
        self.load_progress = 0.0;
        self.applied = self.server_fingerprint();
        providers::set_server_engine(self.applied.is_some());
        let profile = request::normalise_profile(&self.profile);
        if let Some(config) = self.providers.config_json(profile) {
            self.status = "Connecting…".to_owned();
            config
        } else {
            self.status = format!("Loading {}…", self.heading_model());
            self.model_config().to_json()
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn initialize_model(&mut self, ctx: egui::Context) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        let config = self.begin_load();
        let events = self.ensure_events();

        wasm_bindgen_futures::spawn_local(async move {
            let callback_events = events.clone();
            let callback_ctx = ctx.clone();

            let progress = Closure::<dyn FnMut(String, f64)>::new(move |text, fraction| {
                callback_events.borrow_mut().push_back(LlmEvent::Progress {
                    text,
                    fraction: fraction as f32,
                });
                callback_ctx.request_repaint();
            });

            let promise =
                crate::apps::browser_llm::init_model(&config, progress.as_ref().unchecked_ref());

            match promise {
                Ok(p) => match JsFuture::from(p).await {
                    Ok(_) => {
                        let loaded = crate::apps::browser_llm::loaded_model();
                        events.borrow_mut().push_back(LlmEvent::Ready(loaded));
                    }
                    Err(error) => {
                        let error = crate::apps::browser_llm::bridge_error(&error);
                        events.borrow_mut().push_back(LlmEvent::LoadFailed(error));
                    }
                },
                Err(error) => {
                    let error = crate::apps::browser_llm::bridge_error(&error);
                    events.borrow_mut().push_back(LlmEvent::LoadFailed(error));
                }
            }

            ctx.request_repaint();
        });
    }

    #[cfg(target_arch = "wasm32")]
    fn switch_model(&mut self, ctx: egui::Context) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        let (config, hints) = self.begin_switch();
        let events = self.ensure_events();

        wasm_bindgen_futures::spawn_local(async move {
            let callback_events = events.clone();
            let callback_ctx = ctx.clone();
            let progress = Closure::<dyn FnMut(String, f64)>::new(move |text, fraction| {
                callback_events
                    .borrow_mut()
                    .push_back(LlmEvent::SwitchProgress {
                        text,
                        fraction: fraction as f32,
                    });
                callback_ctx.request_repaint();
            });

            let promise = crate::apps::browser_llm::switch_model(
                &config,
                progress.as_ref().unchecked_ref(),
                &hints,
            );
            let outcome = match promise {
                Ok(p) => JsFuture::from(p).await,
                Err(error) => Err(error),
            };
            let event = match outcome {
                Ok(_) => LlmEvent::Ready(crate::apps::browser_llm::loaded_model()),
                Err(error) => LlmEvent::SwitchFailed(js_error_text(&error)),
            };
            events.borrow_mut().push_back(event);
            ctx.request_repaint();
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn switch_model(&mut self, _ctx: egui::Context) {
        let _ = self.begin_switch();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn initialize_model(&mut self, _ctx: egui::Context) {
        let _ = self.begin_load();
        self.status = "WebLLM only runs on WebAssembly/WebGPU".into();
    }

    #[cfg(target_arch = "wasm32")]
    fn start_generation(
        &mut self,
        ctx: egui::Context,
        request: String,
        ui_mode: bool,
        search: Option<String>,
    ) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        self.generating = true;
        let ui_options = ui_mode.then(|| {
            request::options_json(self.constrain, request::normalise_profile(&self.profile))
        });
        self.profile_changed = false;
        let events = self.ensure_events();
        let stop = self.stop.clone();
        let search = search.map(|q| {
            let p = &self.providers;
            (q, web_search::options_json(p.mask_pii, p.mask_mode, &p.mask_salt))
        });
        if search.is_some() {
            if let Some(turn) = self.transcript.last_mut() {
                turn.reply.status = "searching the web…".to_owned();
            }
        }

        wasm_bindgen_futures::spawn_local(async move {
            let mut request = request;
            if let Some((query, options)) = search {
                let (block, web) = run_search(&query, &options).await;
                request = web_search::append_block(&request, &block);
                events.borrow_mut().push_back(LlmEvent::Searched(web));
                ctx.request_repaint();
                if stop.get() {
                    events.borrow_mut().push_back(LlmEvent::Error(BridgeError {
                        message: "Stopped.".to_owned(),
                        ..BridgeError::default()
                    }));
                    return;
                }
            }

            let token_events = events.clone();
            let token_ctx = ctx.clone();

            let on_token = Closure::<dyn FnMut(String)>::new(move |token| {
                token_events.borrow_mut().push_back(LlmEvent::Token(token));
                token_ctx.request_repaint();
            });

            let promise = match &ui_options {
                Some(options) => crate::apps::browser_llm::generate_with(
                    &request,
                    on_token.as_ref().unchecked_ref(),
                    options,
                ),
                None => {
                    crate::apps::browser_llm::generate(&request, on_token.as_ref().unchecked_ref())
                }
            };
            let outcome = match promise {
                Ok(p) => JsFuture::from(p).await,
                Err(error) => Err(error),
            };
            events.borrow_mut().push_back(match outcome {
                Ok(_) => LlmEvent::Finished {
                    context: crate::apps::browser_llm::last_context_info(),
                    provider: crate::apps::browser_llm::last_provider_info(),
                },
                Err(error) => LlmEvent::Error(crate::apps::browser_llm::bridge_error(&error)),
            });

            ctx.request_repaint();
        });
    }

    /// Run the turn through the page's agent loop. Text streams in as tokens; tool use shows
    /// on the status line. Web search is a tool here, used only when `search` (the switch) is on.
    #[cfg(target_arch = "wasm32")]
    fn start_agent(&mut self, ctx: egui::Context, messages: String, search: bool) {
        use wasm_bindgen::{JsCast as _, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        self.generating = true;
        self.profile_changed = false;
        if let Some(turn) = self.transcript.last_mut() {
            turn.reply.ui = false;
        }
        let events = self.ensure_events();
        let settings = search.then(|| {
            let p = &self.providers;
            web_search::options_json(p.mask_pii, p.mask_mode, &p.mask_salt)
        });
        let options = agent_turn::options_json(settings.as_deref(), &self.helper.target_ids());

        wasm_bindgen_futures::spawn_local(async move {
            let ev = Rc::clone(&events);
            let ev_ctx = ctx.clone();
            let on_event = Closure::<dyn FnMut(String)>::new(move |json: String| {
                let push = match agent_turn::parse_event(&json) {
                    Some(agent_turn::AgentEvent::Text(t)) => Some(LlmEvent::Token(t)),
                    Some(agent_turn::AgentEvent::ToolStart(name)) => {
                        Some(LlmEvent::AgentStatus(agent_turn::tool_status(&name)))
                    }
                    Some(agent_turn::AgentEvent::ToolEnd { .. }) => {
                        Some(LlmEvent::AgentStatus(String::new()))
                    }
                    None => None,
                };
                if let Some(e) = push {
                    ev.borrow_mut().push_back(e);
                    ev_ctx.request_repaint();
                }
            });
            let outcome = match crate::apps::browser_llm::agent_run(
                &messages,
                &options,
                on_event.as_ref().unchecked_ref(),
            ) {
                Ok(p) => JsFuture::from(p).await,
                Err(e) => Err(e),
            };
            let finished = || LlmEvent::Finished {
                context: String::new(),
                provider: crate::apps::browser_llm::last_provider_info(),
            };
            events.borrow_mut().push_back(match outcome {
                Ok(v) => match agent_turn::parse_result(&v.as_string().unwrap_or_default()) {
                    agent_turn::AgentOutcome::Done => finished(),
                    agent_turn::AgentOutcome::Stopped => LlmEvent::Error(BridgeError {
                        message: "Stopped.".to_owned(),
                        ..BridgeError::default()
                    }),
                    agent_turn::AgentOutcome::Failed(e) => LlmEvent::Error(e),
                },
                Err(e) => LlmEvent::Error(crate::apps::browser_llm::bridge_error(&e)),
            });
            ctx.request_repaint();
            drop(on_event);
        });
    }

    /// Off the web there is no agent: the turn takes the ordinary path, which explains.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_agent(&mut self, ctx: egui::Context, _messages: String, _search: bool) {
        self.start_generation(ctx, String::new(), false, None);
    }

    /// Off the web there is no model: the turn ends at once with an explanation.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_generation(
        &mut self,
        _ctx: egui::Context,
        _request: String,
        _ui_mode: bool,
        _search: Option<String>,
    ) {
        self.profile_changed = false;
        if let Some(turn) = self.transcript.last_mut() {
            turn.reply.error = Some("Generation requires the WASM/WebGPU build.".into());
            turn.reply.done = true;
        }
    }
}

/// Run the web search: the prompt block and what to show under the answer.
#[cfg(target_arch = "wasm32")]
async fn run_search(query: &str, options: &str) -> (String, WebSources) {
    let failed = |why: String| {
        let web = WebSources {
            problems: vec![why],
            ..WebSources::default()
        };
        (String::new(), web)
    };
    let Ok(promise) = crate::apps::browser_llm::web_search(query, options) else {
        return failed("Web search is not available in this build.".to_owned());
    };
    match wasm_bindgen_futures::JsFuture::from(promise).await {
        Ok(v) => match serde_json::from_str::<web_search::Outcome>(&v.as_string().unwrap_or_default()) {
            Ok(outcome) => (outcome.block.clone(), outcome.sources()),
            Err(_) => failed("Search sent an unreadable reply.".to_owned()),
        },
        Err(e) => {
            let e = crate::apps::browser_llm::bridge_error(&e);
            failed(format!("Search failed. {}", llm_errors::describe(&e, &[])))
        }
    }
}

/// Whether the page's agent loop can run a turn (a server model that calls tools).
#[cfg(target_arch = "wasm32")]
fn agent_available() -> bool {
    crate::apps::browser_llm::agent_available()
}

#[cfg(not(target_arch = "wasm32"))]
fn agent_available() -> bool {
    false
}

/// Bytes the privacy meter counted to other servers.
fn other_sent_bytes() -> Option<u64> {
    providers::other_sent_from_snapshot(&crate::apps::landing::meter_snapshot()?)
}

/// The bridge reports fallback switches, so it has the fallback list too.
fn fallback_supported() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        crate::apps::browser_llm::fallback_supported()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        true
    }
}

/// Offer to share each poll (`radio`) and checklist in a finished reply.
fn share_buttons(
    ui: &mut egui::Ui,
    nodes: &[NodeInstance],
    me: &str,
    turn: usize,
    board: &SharedBoard,
    out: &mut Vec<(String, Spec)>,
) {
    fn walk(
        ui: &mut egui::Ui,
        nodes: &[NodeInstance],
        prefix: &str,
        me: &str,
        turn: usize,
        board: &SharedBoard,
        out: &mut Vec<(String, Spec)>,
    ) {
        for (i, n) in nodes.iter().enumerate() {
            let path = if prefix.is_empty() {
                i.to_string()
            } else {
                format!("{prefix}.{i}")
            };
            let (what, spec) = match &n.node {
                ui_nodes::model::Node::Radio { label, options, .. } if options.len() >= 2 => (
                    format!("poll “{label}”"),
                    Spec::Poll {
                        title: label.clone(),
                        options: options.clone(),
                    },
                ),
                ui_nodes::model::Node::Checklist { items } if !items.is_empty() => (
                    "checklist".to_owned(),
                    Spec::Checklist {
                        title: "Checklist".to_owned(),
                        items: items.iter().map(|i| i.label.clone()).collect(),
                    },
                ),
                _ => {
                    walk(ui, &n.children, &path, me, turn, board, out);
                    continue;
                }
            };
            let wid = shared_widgets::widget_id(me, turn, &path);
            if board.get(&wid).is_some() || out.iter().any(|(w, _)| *w == wid) {
                ui.weak(format!("🐝 {what} is shared"));
            } else if ui
                .small_button(format!("🐝 Share {what}"))
                .on_hover_text("Everyone on the swarm gets a live copy; votes and ticks sync")
                .clicked()
            {
                out.push((wid, spec));
            }
        }
    }
    walk(ui, nodes, "", me, turn, board, out);
}

/// One shared widget: a poll with live tallies, or a checklist.
fn shared_widget_ui(
    ui: &mut egui::Ui,
    w: &shared_widgets::Widget,
    me: &str,
    votes: &mut Vec<(String, usize)>,
    checks: &mut Vec<(String, usize, bool)>,
) {
    match &w.spec {
        Spec::Poll { title, options } => {
            ui.strong(format!("{title}  ·  poll by {}", w.by.chars().take(4).collect::<String>()));
            let tally = w.tally();
            let total: usize = tally.iter().sum();
            let mine = w.my_vote(me);
            for (i, opt) in options.iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.selectable_label(mine == Some(i), opt).clicked() {
                        votes.push((w.wid.clone(), i));
                    }
                    let n = tally.get(i).copied().unwrap_or(0);
                    ui.add(
                        egui::ProgressBar::new(if total == 0 { 0.0 } else { n as f32 / total as f32 })
                            .desired_width(120.0)
                            .text(format!("{n}")),
                    );
                });
            }
            ui.weak(format!("{total} vote{}", if total == 1 { "" } else { "s" }));
        }
        Spec::Checklist { title, items } => {
            ui.strong(format!("{title}  ·  by {}", w.by.chars().take(4).collect::<String>()));
            for (i, item) in items.iter().enumerate() {
                let mut on = w.checked(i);
                if ui.checkbox(&mut on, item).changed() {
                    checks.push((w.wid.clone(), i, on));
                }
            }
        }
    }
    if let Some(note) = &w.last_remote {
        ui.weak(format!("latest: {note}"));
    }
}

/// A small 📌 toggle. Returns true when it was clicked.
/// Source chips under a documents answer; returns the one clicked.
fn citation_chips(ui: &mut egui::Ui, citations: &[Source]) -> Option<Source> {
    let mut clicked = None;
    if !citations.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for s in citations {
                let label = docs_chat::chip_label(s);
                if ui
                    .small_button(label)
                    .on_hover_text("Open this source in the Documents panel")
                    .clicked()
                {
                    clicked = Some(s.clone());
                }
            }
        });
    }
    clicked
}

fn pin_toggle(ui: &mut egui::Ui, pinned: &mut bool) -> bool {
    let text = egui::RichText::new("📌").small();
    let response = ui
        .add(egui::Button::selectable(*pinned, text))
        .on_hover_text(PIN_HOVER);
    if response.clicked() {
        *pinned = !*pinned;
        true
    } else {
        false
    }
}

/// A pinned item's subtle accent border.
fn pin_stroke(ui: &egui::Ui, pinned: bool) -> egui::Stroke {
    if pinned {
        egui::Stroke::new(1.0, ui.visuals().selection.stroke.color)
    } else {
        egui::Stroke::NONE
    }
}

/// An attached file inside a bubble: name and size, with a short preview.
fn attachment_card(ui: &mut egui::Ui, index: usize, file: &Attachment) {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(4)
        .inner_margin(4)
        .show(ui, |ui| {
            ui.label(format!(
                "📎 {} · {}",
                file.name,
                request::human_size(file.size)
            ));
            if file.content_dropped {
                ui.weak("content not kept after reload");
            } else {
                egui::CollapsingHeader::new(egui::RichText::new("preview").weak().small())
                    .id_salt(("attachment_preview", index))
                    .show(ui, |ui| {
                        let preview: Vec<&str> = file.content.lines().take(20).collect();
                        let mut text = preview.join("\n");
                        if file.content.lines().count() > 20 {
                            text.push_str("\n…");
                        }
                        ui.add(
                            egui::Label::new(egui::RichText::new(text).monospace().small()).wrap(),
                        );
                    });
            }
        });
}

/// The user's message, right-aligned in a tinted bubble, with its pin toggle.
fn user_bubble(ui: &mut egui::Ui, turn: &mut Turn) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let max = (ui.available_width() * 0.75).max(160.0);
        let stroke = pin_stroke(ui, turn.user_pinned);
        egui::Frame::new()
            .fill(ui.visuals().selection.bg_fill.gamma_multiply(0.25))
            .stroke(stroke)
            .corner_radius(8)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_max_width(max);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.add(egui::Label::new(turn.typed.as_str()).wrap());
                    for (i, file) in turn.attachments.iter().enumerate() {
                        attachment_card(ui, i, file);
                    }
                    if !turn.changes.is_empty() {
                        let n = turn.changes.len();
                        egui::CollapsingHeader::new(
                            egui::RichText::new(format!(
                                "sent {n} UI change{}",
                                if n == 1 { "" } else { "s" }
                            ))
                            .weak()
                            .small(),
                        )
                        .id_salt("sent_changes")
                        .show(ui, |ui| {
                            for line in &turn.changes {
                                ui.label(egui::RichText::new(line).weak().small());
                            }
                        });
                    }
                });
            });
        ui.push_id("user_pin", |ui| pin_toggle(ui, &mut turn.user_pinned));
    });
}

/// While files are dragged over the window, say what dropping them does.
fn file_drop_overlay(ctx: &egui::Context) {
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("chat_file_drop"),
    ));
    let rect = ctx.content_rect();
    painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(160));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "Drop text files to attach",
        egui::FontId::proportional(22.0),
        egui::Color32::WHITE,
    );
}

/// The assistant's reply: streamed prose while it generates, live widgets after.
/// Returns the label of a generated button pressed this frame.
fn assistant_reply(ui: &mut egui::Ui, reply: &mut Reply) -> Option<String> {
    if !reply.done {
        if reply.ui {
            let prose = ui_nodes::stream::partial_first_text(&reply.raw);
            if !prose.is_empty() {
                let job = ui_nodes::markdown::to_layout_job(&prose, ui, egui::TextStyle::Body);
                ui.add(egui::Label::new(job).wrap());
            }
        } else if !reply.raw.is_empty() {
            ui.add(egui::Label::new(reply.raw.as_str()).wrap());
        }
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak(if !reply.status.is_empty() {
                reply.status.as_str()
            } else if reply.ui {
                "building UI…"
            } else {
                "thinking…"
            });
        });
        return None;
    }

    if let Some(error) = &reply.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
        return None;
    }

    let stroke = pin_stroke(ui, reply.pinned);
    egui::Frame::new()
        .stroke(stroke)
        .corner_radius(8)
        .inner_margin(if reply.pinned { 6 } else { 0 })
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                ui.push_id("reply_pin", |ui| pin_toggle(ui, &mut reply.pinned));
            });
            finished_reply(ui, reply)
        })
        .inner
}

/// A finished reply's body: live widgets (UI mode) or a text bubble.
fn finished_reply(ui: &mut egui::Ui, reply: &mut Reply) -> Option<String> {
    let mut pressed = None;
    if reply.ui {
        if reply.nodes.is_empty() && reply.error.is_none() {
            ui.weak("(empty reply)");
        }
        let events = show_nodes(ui, &mut reply.nodes);
        pressed = events.into_iter().find_map(|e| match e {
            Interaction::Pressed { label } => Some(label),
            Interaction::Changed { .. } => None,
        });
        if !reply.issues.is_empty() {
            let codes: Vec<_> = reply.issues.iter().map(|i| i.code()).collect();
            ui.weak(format!("repaired: {}", codes.join(", ")));
        }
        if !reply.raw.is_empty() {
            ui.collapsing("Raw reply", |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&reply.raw).monospace().small()).wrap(),
                );
            });
        }
    } else if !reply.raw.is_empty() {
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .corner_radius(8)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.add(egui::Label::new(reply.raw.as_str()).wrap());
            });
    }
    if let Some(source) = &reply.source {
        ui.weak(source.as_str());
    }
    pressed
}

impl crate::DemoApp for ChatApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.ui(ui, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::ui_nodes::render::NodeState;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    /// A completed UI turn, built directly (no model).
    fn ui_turn(typed: &str, raw: &str) -> Turn {
        let mut reply = Reply::pending(true);
        reply.raw = raw.to_owned();
        reply.finish();
        Turn {
            typed: typed.to_owned(),
            sent: typed.to_owned(),
            reply,
            ..Default::default()
        }
    }

    fn two_turn_app() -> ChatApp {
        let mut app = ChatApp::default();
        app.transcript.push(ui_turn(
            "plan a trip",
            r#"[{"type":"text","md":"Your trip"},{"type":"checkbox","label":"Dark mode","checked":false}]"#,
        ));
        app.transcript.push(ui_turn(
            "budget?",
            r#"[{"type":"text","md":"Budget"},{"type":"slider","label":"Budget","min":0,"max":100,"value":40}]"#,
        ));
        app
    }

    #[test]
    fn the_swarm_toggle_is_off_by_default_persists_and_off_never_touches_the_swarm() {
        let mut app = ChatApp::default();
        assert!(!app.ask_swarm);
        app.ready = true;
        assert!(app.send(&egui::Context::default(), "hi"));
        assert!(!app.swarm.is_connected());

        let on: ChatApp = serde_json::from_str(r#"{"ask_swarm":true}"#).unwrap();
        assert!(on.ask_swarm);
        let back: ChatApp = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert!(back.ask_swarm);
    }

    #[test]
    fn an_unreachable_swarm_answers_locally_and_can_send_needs_no_model() {
        let mut app = ChatApp {
            ask_swarm: true,
            ..ChatApp::default()
        };
        assert!(app.can_send(), "the swarm needs no local model");
        // Host build: no hub, so the turn falls back at once (and there is no
        // local model either, which is reported on the turn).
        assert!(app.send(&egui::Context::default(), "hi"));
        let turn = app.transcript.last().unwrap();
        assert!(turn.reply.done);
        assert!(turn.reply.error.as_deref().unwrap().contains("no swarm hub"));
        assert!(!app.generating);
    }

    #[test]
    fn shared_widgets_persist_with_the_conversation_and_work_without_a_session() {
        let mut app = ChatApp::default();
        let me = app.swarm.me().to_owned();
        let wid = shared_widgets::widget_id(&me, 0, "0");
        app.shared.create(
            wid.clone(),
            &me,
            Spec::Poll {
                title: "Lunch?".into(),
                options: vec!["pizza".into(), "sushi".into()],
            },
        );
        app.shared.vote(&wid, &me, 1);
        let back: ChatApp = serde_json::from_str(&serde_json::to_string(&app).unwrap()).unwrap();
        assert_eq!(back.shared.get(&wid).unwrap().tally(), vec![0, 1]);
        assert!(!app.swarm.is_connected(), "local use never opens a session");
    }

    #[test]
    fn the_profile_persists_and_the_old_flag_is_harmless() {
        let app: ChatApp = serde_json::from_str(r#"{"profile":"viz"}"#).unwrap();
        assert_eq!(app.profile, "viz");
        let old: ChatApp = serde_json::from_str(r#"{"full_profile":false}"#).unwrap();
        assert_eq!(
            old.profile, "full",
            "an obsolete key must not break loading"
        );
        let back: ChatApp = serde_json::from_str(&serde_json::to_string(&app).unwrap()).unwrap();
        assert_eq!(back.profile, "viz");
        // A hand-edited or future value falls back at use, never reaching the bridge.
        let odd: ChatApp = serde_json::from_str(r#"{"profile":"zzz"}"#).unwrap();
        assert_eq!(request::normalise_profile(&odd.profile), "full");
    }

    #[test]
    fn state_saved_before_generative_ui_loads_with_it_on() {
        // What an old browser's persisted state looks like: just the prompt.
        let app: ChatApp = serde_json::from_str(r#"{"prompt":"hi"}"#).unwrap();
        assert!(app.ui_mode && app.constrain);
        assert_eq!(app.profile, "full");
        assert_eq!(app.prompt, "hi");
        assert!(app.transcript.is_empty());
    }

    #[test]
    fn a_finished_ui_reply_becomes_nodes_with_a_matching_baseline() {
        let t = ui_turn(
            "plan a trip",
            r#"[{"type":"text","md":"Hi"},{"type":"checkbox","label":"Pack","checked":false}]"#,
        );
        assert_eq!(t.reply.nodes.len(), 2);
        assert!(t.reply.issues.is_empty());
        assert_eq!(t.reply.baseline, t.reply.nodes);
        assert_eq!(
            t.reply.history_content(),
            r#"[{"type":"text","md":"Hi"},{"type":"checkbox","label":"Pack","checked":false}]"#
        );
    }

    #[test]
    fn an_unparseable_reply_falls_back_to_one_text_node() {
        let t = ui_turn("x", "Sorry, I can't.");
        assert_eq!(t.reply.nodes.len(), 1);
        assert_eq!(t.reply.issues, vec![Issue::ParseFailed]);
    }

    #[test]
    fn changes_in_any_reply_are_pending_and_sending_clears_them() {
        let mut app = two_turn_app();
        assert!(app.pending_changes().is_empty());
        app.transcript[0].reply.nodes[1].state = NodeState::Bool(true);
        app.transcript[1].reply.nodes[1].state = NodeState::Num(70.0);
        assert_eq!(
            app.pending_changes(),
            [
                "[earlier reply] - Dark mode (checkbox): false -> true",
                "- Budget (slider): 40 -> 70"
            ]
        );

        let ctx = egui::Context::default();
        app.ready = true;
        assert!(app.send(&ctx, "cheaper please"));
        let last = app.transcript.last().unwrap();
        assert_eq!(
            last.sent,
            "cheaper please\n\nMy changes to your UI:\n\
             [earlier reply] - Dark mode (checkbox): false -> true\n\
             - Budget (slider): 40 -> 70"
        );
        assert_eq!(last.changes.len(), 2);
        assert!(app.pending_changes().is_empty(), "baselines move on send");
    }

    #[test]
    fn changes_alone_can_be_sent_and_nothing_at_all_cannot() {
        let ctx = egui::Context::default();
        let mut app = two_turn_app();
        app.ready = true;
        assert!(!app.send(&ctx, "   "), "no text and no changes");
        app.transcript[1].reply.nodes[1].state = NodeState::Num(10.0);
        assert!(app.send(&ctx, ""));
        let last = app.transcript.last().unwrap();
        assert_eq!(last.typed, "Here are my choices.");
        assert_eq!(
            last.sent,
            "Here are my choices.\n\nMy changes to your UI:\n- Budget (slider): 40 -> 10"
        );
    }

    #[test]
    fn discarding_keeps_the_widgets_but_sends_nothing() {
        let mut app = two_turn_app();
        app.transcript[0].reply.nodes[1].state = NodeState::Bool(true);
        app.commit_baselines();
        assert!(app.pending_changes().is_empty());
        assert_eq!(
            app.transcript[0].reply.nodes[1].state,
            NodeState::Bool(true)
        );
    }

    #[test]
    fn history_carries_sent_turns_and_minified_ui_replies() {
        let app = two_turn_app();
        let h = app.history_messages();
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].content, "plan a trip");
        assert!(
            h[1].content
                .starts_with(r#"[{"type":"text","md":"Your trip"}"#)
        );
        assert!(!h[1].content.contains('\n'), "minified");
        assert!(h.iter().all(|m| !m.pinned));
    }

    /// Chat, a document answer, and a turn with an attached file, all done.
    fn app_with_document_history() -> ChatApp {
        let mut app = two_turn_app();
        let mut docs = ui_turn("what is Q3 payroll by department", "[]");
        docs.reply.plain = Some("DOCSECRET-PAYROLL: Engineering 412000".into());
        docs.reply.ui = false;
        app.transcript.push(docs);
        let mut file = ui_turn("summarise this", "[]");
        file.attachments.push(Attachment {
            name: "pay.csv".into(), size: 12, content: "FILESECRET-ROW".into(), content_dropped: false,
        });
        app.transcript.push(file);
        app
    }

    #[test]
    fn a_borrowed_request_leaves_out_document_answers_and_attached_file_text() {
        let app = app_with_document_history();
        let (json, doc_bytes) = app.borrowed_request("and now?", "File \"pay.csv\":\nFILESECRET-NOW\n\nand now?", false, false);
        assert!(json.contains("plan a trip") && json.contains("budget?") && json.contains("and now?"), "{json}");
        assert!(json.contains("You are a helpful assistant") || app.ui_mode, "system prompt kept: {json}");
        for secret in ["DOCSECRET", "FILESECRET", "Q3 payroll", "pay.csv", "DOCUMENT"] {
            assert!(!json.contains(secret), "{secret} must not reach a lender: {json}");
        }
        assert_eq!(doc_bytes, 0, "nothing document-derived was sent");
    }

    #[test]
    fn a_borrowed_request_includes_documents_only_on_opt_in_and_counts_them() {
        let app = app_with_document_history();
        let (json, doc_bytes) = app.borrowed_request("and now?", "File \"pay.csv\":\nFILESECRET-NOW\n\nand now?", false, true);
        assert!(json.contains("DOCSECRET-PAYROLL") && json.contains("FILESECRET-ROW") && json.contains("FILESECRET-NOW"));
        let expect_min = "DOCSECRET-PAYROLL: Engineering 412000".len() + "FILESECRET-ROW".len() + "FILESECRET-NOW".len();
        assert!(doc_bytes >= expect_min, "{doc_bytes} < {expect_min}");
    }

    #[test]
    fn the_opt_in_is_off_by_default_and_resets_after_each_send() {
        assert!(!ChatApp::default().borrow_include_docs);
        let mut app = ChatApp::default();
        app.ready = true;
        app.borrow_include_docs = true;
        assert!(app.send(&egui::Context::default(), "hi"));
        assert!(!app.borrow_include_docs, "per turn, not sticky");
    }

    #[test]
    fn a_borrowed_turn_goes_to_the_lender_only_and_falls_back_locally_when_it_is_gone() {
        use crate::apps::team_rooms::{self as rooms, RoomSpec};
        let mut app = with_catalog(LIMITED);
        rooms::set_active(Some(RoomSpec { name: "r1".into(), secret: Some("a".repeat(22)) }));
        rooms::set_gpu_override(Some(false));
        app.apply_borrow(&[lender()]);
        assert_eq!(app.lender_peer().as_deref(), Some("abcd1"), "the direct target is the chosen lender");
        // The lender leaves: no target, so no way to broadcast.
        app.apply_borrow(&[]);
        assert_eq!(app.lender_peer(), None);
        let ctx = egui::Context::default();
        app.transcript.push(ui_turn("hi", "[]"));
        app.start_borrowed(&ctx, "[]".into(), "[]".into(), 0, false);
        assert!(app.swarm_status.contains("lending its GPU is gone"), "{}", app.swarm_status);
        assert!(!app.swarm.is_connected(), "nothing was submitted to the swarm");
        rooms::set_gpu_override(None);
        rooms::set_active(None);
    }

    #[test]
    fn a_failed_turn_is_left_out_of_the_history() {
        let mut app = two_turn_app();
        app.transcript[1].reply.error = Some("boom".into());
        assert_eq!(app.history_messages().len(), 2);
    }

    // ------------------------------------------------ persistence, pins, files

    /// Every gallery node, with non-default state for the stateful ones.
    fn gallery_turn() -> Turn {
        let gallery = ui_nodes::gallery::Gallery::load();
        let mut nodes: Vec<NodeInstance> =
            gallery.pages.into_iter().flat_map(|p| p.nodes).collect();
        fn poke(n: &mut NodeInstance) {
            n.state = match &n.state {
                NodeState::Bool(b) => NodeState::Bool(!b),
                NodeState::Num(v) => NodeState::Num(v + 1.0),
                NodeState::Date(_) => NodeState::Date(jiff::civil::date(2027, 1, 31)),
                NodeState::Rating(_) => NodeState::Rating(5),
                NodeState::Graph(_) => NodeState::Graph(ui_nodes::graphs::GraphViewState {
                    selected: Some("web".into()),
                    ..Default::default()
                }),
                NodeState::Cfg(_) => NodeState::Cfg(ui_nodes::graphs::CfgViewState {
                    selected: Some("entry".into()),
                }),
                other => other.clone(),
            };
            for c in &mut n.children {
                poke(c);
            }
        }
        let baseline = nodes.clone();
        nodes.iter_mut().for_each(poke);
        Turn {
            typed: "show me everything".into(),
            sent: "show me everything".into(),
            user_pinned: true,
            attachments: vec![Attachment {
                name: "notes.md".into(),
                size: 5,
                content: "hello".into(),
                content_dropped: false,
            }],
            reply: Reply {
                ui: true,
                raw: "[]".into(),
                nodes,
                baseline,
                done: true,
                pinned: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    const KEY: &str = "sk-secret-0123456789";

    fn server_app() -> ChatApp {
        let mut app = ChatApp::default();
        app.providers.kind = providers::ProviderKind::Server;
        app.providers.server.base_url = "https://api.example.com".to_owned();
        app.providers.server.key.value = KEY.to_owned();
        app.providers.allow_cloud = true;
        app
    }

    #[test]
    fn persisted_state_has_no_key_unless_remember_is_ticked() {
        let mut app = server_app();
        app.begin_load();
        let off = serde_json::to_string(&app).unwrap();
        assert!(!off.contains(KEY), "{off}");
        app.providers.server.key.remember = true;
        assert!(serde_json::to_string(&app).unwrap().contains(KEY));
        providers::set_server_engine(false);
    }

    #[test]
    fn a_server_connection_is_dropped_when_the_settings_change() {
        let mut app = server_app();
        assert_eq!(app.load_button_text().as_deref(), Some("Connect"));
        app.begin_load();
        app.ensure_events()
            .borrow_mut()
            .push_back(LlmEvent::Ready(r#"{"engine":"openai","model":"m @ api.example.com"}"#.into()));
        app.pump_events();
        assert_eq!(app.status, "Connected to m @ api.example.com");
        assert!(app.can_send() && app.load_button_text().is_none());
        assert!(providers::server_engine_active());
        app.providers.allow_cloud = false;
        assert!(!app.can_send(), "consent withdrawn");
        app.drop_stale_server();
        assert!(!app.ready && app.applied.is_none());
        assert!(!providers::server_engine_active());
        assert!(app.status.contains("Connect"));
    }

    #[test]
    fn document_answers_stay_off_servers_away_from_this_computer() {
        let mut app = two_turn_app();
        app.transcript[0].reply.plain = Some("Revenue was 5".to_owned());
        let all = app.history_messages().len();
        app.applied = server_app().server_fingerprint();
        app.providers = server_app().providers;
        assert_eq!(app.history_messages().len(), all - 2);
        app.providers.kind = providers::ProviderKind::Lfm3;
        assert_eq!(app.history_messages().len(), all);
    }

    #[test]
    fn the_web_search_query_is_only_what_was_typed() {
        let mut app = ChatApp::default();
        assert_eq!(app.search_query("who won"), None, "off by default");
        app.web_search = true;
        assert_eq!(app.search_query(" who won ").as_deref(), Some("who won"));
        assert_eq!(app.search_query(""), None);
        assert_eq!(app.search_query("Pressed \"Go\"."), None);
    }

    #[test]
    fn a_typed_error_reaches_the_turn_in_plain_words_without_the_key() {
        let mut app = two_turn_app();
        app.providers = server_app().providers;
        app.transcript[1].reply.done = false;
        app.ensure_events().borrow_mut().push_back(LlmEvent::Error(BridgeError {
            code: Some("rate_limited".to_owned()),
            message: format!("quota for {KEY}"),
            retry_after_ms: Some(5000),
        }));
        app.pump_events();
        let shown = app.transcript[1].reply.error.clone().unwrap();
        assert!(shown.starts_with("Rate limited. Try again in 5 seconds."));
        assert!(!shown.contains(KEY));
    }

    #[test]
    fn a_transcript_with_every_node_type_survives_a_round_trip() {
        let mut app = ChatApp::default();
        app.transcript.push(gallery_turn());
        let json = serde_json::to_string(&app).unwrap();
        let back: ChatApp = serde_json::from_str(&json).unwrap();
        let (a, b) = (&app.transcript[0], &back.transcript[0]);
        assert_eq!(b.reply.nodes, a.reply.nodes, "live widget values come back");
        assert_eq!(b.reply.baseline, a.reply.baseline, "so do the baselines");
        assert!(b.user_pinned && b.reply.pinned);
        assert_eq!(b.attachments, a.attachments);
        assert!(
            back.pending_changes().len() >= 5,
            "the user's unsent edits are still pending after the reload"
        );
        let mut types = std::collections::BTreeSet::new();
        fn walk(n: &NodeInstance, out: &mut std::collections::BTreeSet<String>) {
            out.insert(format!("{:?}", std::mem::discriminant(&n.state)));
            n.children.iter().for_each(|c| walk(c, out));
        }
        b.reply.nodes.iter().for_each(|n| walk(n, &mut types));
        assert!(
            types.len() >= 10,
            "many state kinds exercised: {}",
            types.len()
        );
    }

    #[test]
    fn persistence_keeps_the_last_sixty_turns_and_drops_big_file_content() {
        let mut app = ChatApp::default();
        for i in 0..70 {
            app.transcript
                .push(ui_turn(&format!("t{i}"), r#"[{"type":"text","md":"x"}]"#));
        }
        app.transcript[69].attachments = vec![
            request::text_attachment("big.txt", &vec![b'a'; 100 * 1024]).unwrap(),
            request::text_attachment("small.txt", b"tiny").unwrap(),
        ];
        let back: ChatApp = serde_json::from_str(&serde_json::to_string(&app).unwrap()).unwrap();
        assert_eq!(back.transcript.len(), PERSIST_TURNS);
        assert_eq!(back.transcript[0].typed, "t10");
        let files = &back.transcript.last().unwrap().attachments;
        assert!(files[0].content_dropped && files[0].content.is_empty());
        assert_eq!(files[0].size, 100 * 1024);
        assert_eq!(files[1].content, "tiny");
        assert_eq!(app.transcript.len(), 70, "the live transcript is untouched");
        // A restored dropped file tells the model it is gone, not an empty file.
        assert!(
            back.transcript
                .last()
                .unwrap()
                .user_content()
                .contains("content not kept after reload")
        );
    }

    #[test]
    fn old_saved_state_loads_and_an_unfinished_turn_becomes_interrupted() {
        let old: ChatApp = serde_json::from_str(r#"{"prompt":"hi","profile":"core"}"#).unwrap();
        assert!(old.transcript.is_empty());
        let saved = r#"{"transcript":[{"typed":"plan","sent":"plan","reply":{"ui":true,"raw":"[{\"type\":\"te","done":false}}]}"#;
        let mut app: ChatApp = serde_json::from_str(saved).unwrap();
        assert!(!app.transcript[0].reply.done);
        app.settle_interrupted();
        assert!(app.transcript[0].reply.done);
        assert_eq!(app.transcript[0].reply.error.as_deref(), Some(INTERRUPTED));
        assert!(
            app.history_messages().is_empty(),
            "an interrupted turn is not history"
        );
    }

    #[test]
    fn pins_reach_the_messages_and_files_pin_their_turn() {
        let ctx = egui::Context::default();
        let mut app = two_turn_app();
        app.ready = true;
        app.transcript[0].reply.pinned = true;
        app.accept_file("notes.md", Some(b"# Notes\nbuy milk"), 0.0);
        assert_eq!(app.pending_files.len(), 1);
        assert!(app.send(&ctx, "what's in my notes?"));
        let last = app.transcript.last().unwrap();
        assert!(
            last.user_pinned,
            "a message with a file is pinned by default"
        );
        assert!(app.pending_files.is_empty());
        assert_eq!(last.typed, "what's in my notes?");
        assert_eq!(
            last.sent, "what's in my notes?",
            "the file is not duplicated in `sent`"
        );
        assert_eq!(
            last.user_content(),
            "File \"notes.md\":\n```\n# Notes\nbuy milk\n```\n\nwhat's in my notes?"
        );
        // The next request carries both pins.
        let h = app.history_messages();
        assert!(h[1].pinned, "turn 1's pinned reply");
        assert!(!h[2].pinned);
    }

    #[test]
    fn a_file_alone_can_be_sent_and_binary_files_are_refused() {
        let ctx = egui::Context::default();
        let mut app = two_turn_app();
        app.ready = true;
        app.accept_file("photo.png", Some(&[0x89, 0x50, 0xff, 0xfe, 0x00]), 1.0);
        assert!(app.pending_files.is_empty());
        let (notice, until) = app.notice.clone().unwrap();
        assert!(notice.starts_with("Only text files can be attached"));
        assert!(until > 1.0);
        app.accept_file(
            "huge.txt",
            Some(&vec![b'a'; request::ATTACHMENT_MAX_BYTES + 1]),
            1.0,
        );
        assert!(app.notice.as_ref().unwrap().0.contains("too large"));
        app.accept_file("data.csv", Some(b"a,b\n1,2"), 1.0);
        assert!(app.send(&ctx, ""), "a file is enough to send");
        assert_eq!(
            app.transcript.last().unwrap().typed,
            request::ATTACHMENT_ONLY
        );
    }

    #[test]
    fn the_context_readout_follows_the_loaded_plan_and_the_last_request() {
        let mut app = with_catalog(CAPABLE);
        let _ = app.begin_load();
        app.ensure_events().borrow_mut().push_back(LlmEvent::Ready(
            r#"{"engine":"webllm","model":"SmolLM2-360M-Instruct-q4f16_1-MLC","plan":{"loadCtx":4096,"budget":3632,"why":"model context 4096"},"deviceMemoryGB":8}"#.into(),
        ));
        app.pump_events();
        assert_eq!(
            request::context_line(
                app.plan.as_ref(),
                app.device_memory_gb,
                app.last_context.as_ref()
            )
            .unwrap(),
            "Context budget 3.6k tokens · model window 4096 (8 GB device)"
        );
        app.ensure_events()
            .borrow_mut()
            .push_back(LlmEvent::Finished {
                context: r#"{"used":1900,"budget":3632,"dropped":2,"shortened":false}"#.into(),
                provider: String::new(),
            });
        app.pump_events();
        assert!(
            request::context_line(
                app.plan.as_ref(),
                app.device_memory_gb,
                app.last_context.as_ref()
            )
            .unwrap()
            .ends_with("2 older messages left out — pin to keep")
        );
    }

    #[test]
    fn pinning_a_reply_and_removing_a_file_chip_in_the_ui() {
        let mut app = two_turn_app();
        app.ready = true;
        app.accept_file("notes.md", Some(b"hello"), 0.0);
        // The documents panel slides in over the first frames and moves the
        // pins; this test is about the transcript, so start it collapsed.
        app.docs_open = false;
        let mut h = Harness::builder()
            .with_size(egui::vec2(900.0, 900.0))
            .build_ui_state(|ui, app: &mut ChatApp| app.ui_inner(ui), app);
        h.run();
        // Pins, in order: turn 1 user, turn 1 reply, turn 2 user, turn 2 reply.
        let pins: Vec<_> = h.query_all_by_label("📌").collect();
        assert_eq!(pins.len(), 4);
        pins[1].click();
        h.run();
        assert!(
            h.state().transcript[0].reply.pinned,
            "turn 1's reply is pinned"
        );
        assert!(!h.state().transcript[0].user_pinned);
        assert!(
            h.query_all_by_label_contains("📎 notes.md")
                .next()
                .is_some(),
            "the attachment chip renders"
        );
        h.get_by_label("✕").click();
        h.run();
        assert!(
            h.state().pending_files.is_empty(),
            "the chip removes the file"
        );
        assert!(
            h.query_all_by_label_contains("📎 notes.md")
                .next()
                .is_none()
        );
    }

    #[test]
    fn toggling_a_checkbox_in_an_earlier_reply_shows_the_chip_and_send_uses_it() {
        let mut app = two_turn_app();
        app.ready = true;
        let mut h = Harness::builder()
            .with_size(egui::vec2(900.0, 900.0))
            .build_ui_state(|ui, app: &mut ChatApp| app.ui_inner(ui), app);
        h.run();
        h.get_by_label("Dark mode").click();
        h.run();
        assert!(
            h.query_all_by_label_contains("1 change will be sent")
                .next()
                .is_some(),
            "the pending-changes chip appears"
        );

        h.get_by_label("Send").click();
        h.run();
        let app = h.state();
        let last = app.transcript.last().unwrap();
        assert_eq!(
            last.sent,
            "Here are my choices.\n\nMy changes to your UI:\n\
             [earlier reply] - Dark mode (checkbox): false -> true"
        );
        assert!(app.pending_changes().is_empty());
        assert_eq!(app.transcript.len(), 3);
    }

    const CAPABLE: &str = include_str!("../../../../../pocagi/test/fixtures/catalog_capable.json");
    const LIMITED: &str = include_str!("../../../../../pocagi/test/fixtures/catalog_limited.json");

    fn with_catalog(json: &str) -> ChatApp {
        let mut app = ChatApp::default();
        app.ensure_events()
            .borrow_mut()
            .push_back(LlmEvent::Catalog(json.to_owned()));
        app.pump_events();
        app
    }

    fn lender() -> crate::apps::team_rooms::Member {
        crate::apps::team_rooms::Member {
            peer_id: "abcd1".into(), short_id: "abcd".into(), nickname: "kim".into(), me: false, webgpu: Some(true),
            lending: Some(true), model_id: "m".into(), model_ready: true, tier: String::new(), tok_per_s_x10: 100,
        }
    }

    #[test]
    fn borrowing_a_peers_gpu_is_chosen_in_the_picker_and_falls_back_when_the_lender_leaves() {
        use crate::apps::team_rooms::{self as rooms, BorrowOffer, RoomSpec};
        let mut app = with_catalog(LIMITED);
        // Outside a team room nothing is offered.
        rooms::set_active(None);
        app.apply_borrow(&[lender()]);
        assert_eq!(app.picker.borrow, None);

        rooms::set_active(Some(RoomSpec { name: "team-x".into(), secret: Some("aaaaaaaa11".into()) }));
        rooms::set_gpu_override(Some(false));
        app.apply_borrow(&[lender()]);
        assert!(matches!(app.picker.borrow, Some(BorrowOffer::Available { .. })));
        assert!(!app.picker.borrowing, "offered, not chosen");
        assert!(!app.can_send(), "no model and not borrowing");

        app.picker.borrow_choice = Some(true);
        app.apply_borrow(&[lender()]);
        assert!(app.picker.borrowing);
        assert!(app.can_send(), "borrowing needs no local model");

        // The lender leaves: back to the local model, with a notice.
        app.apply_borrow(&[]);
        assert!(!app.picker.borrowing);
        assert!(app.picker.notice.as_deref().is_some_and(|n| n.contains("left the room")));
        assert!(!app.can_send());

        // Choosing again clears the notice; a browser that has a GPU is never offered a borrow.
        app.apply_borrow(&[lender()]);
        app.picker.borrow_choice = Some(true);
        app.picker.notice = None;
        rooms::set_gpu_override(Some(true));
        app.apply_borrow(&[lender()]);
        assert_eq!(app.picker.borrow, Some(BorrowOffer::NotNeeded));
        rooms::set_gpu_override(None);
        rooms::set_active(None);
    }

    #[test]
    fn the_catalogue_sets_the_recommended_model_and_the_buttons() {
        let app = with_catalog(CAPABLE);
        assert_eq!(
            app.model.as_ref().unwrap().id,
            "SmolLM2-360M-Instruct-q4f16_1-MLC"
        );
        assert_eq!(
            app.picker_button_text().unwrap(),
            "SmolLM2-360M-Instruct-q4f16_1 · 376 MB"
        );
        assert_eq!(app.load_button_text().unwrap(), "Load model");
        assert_eq!(app.heading_model(), "SmolLM2-360M-Instruct-q4f16_1");
        let v: serde_json::Value = serde_json::from_str(&app.model_config().to_json()).unwrap();
        assert_eq!(v["modelId"], "SmolLM2-360M-Instruct-q4f16_1-MLC");
        assert_eq!(v["engine"], "webllm");
    }

    fn catalog_with_tiers() -> String {
        let mut v: serde_json::Value = serde_json::from_str(CAPABLE).unwrap();
        v["tiers"] = serde_json::json!({
            "instant": {"id":"SmolLM2-360M-Instruct-q4f16_1-MLC","engine":"webllm","label":"a","sizeMB":376,"why":"fast"},
            "balanced": {"id":"Llama-3.2-1B-Instruct-q4f16_1-MLC","engine":"webllm","label":"b","sizeMB":1129,"why":"better"},
            "smart": {"id":null,"reason":"too big"}
        });
        v.to_string()
    }

    fn running(app: &mut ChatApp, id: &str) {
        let events = app.ensure_events();
        events.borrow_mut().push_back(LlmEvent::Ready(format!(
            r#"{{"engine":"webllm","model":"{id}"}}"#
        )));
        app.pump_events();
    }

    #[test]
    fn the_upgrade_chip_shows_once_a_smaller_tier_runs_and_can_be_dismissed() {
        let mut app = with_catalog(&catalog_with_tiers());
        assert!(app.upgrade_offer().is_none(), "nothing loaded yet");
        running(&mut app, "SmolLM2-360M-Instruct-q4f16_1-MLC");
        let (tier, info) = app.upgrade_offer().unwrap();
        assert_eq!(model_picker::upgrade_chip_text(tier), "Upgrade to Balanced (fits your GPU)");
        assert_eq!(info.id.as_deref(), Some("Llama-3.2-1B-Instruct-q4f16_1-MLC"));
        app.upgrade_dismissed = true;
        assert!(app.upgrade_offer().is_none());
    }

    #[test]
    fn no_chip_at_the_top_available_tier() {
        let mut app = with_catalog(&catalog_with_tiers());
        running(&mut app, "Llama-3.2-1B-Instruct-q4f16_1-MLC");
        assert!(app.upgrade_offer().is_none(), "Smart does not fit, Balanced already runs");
    }

    #[test]
    fn a_switch_keeps_the_current_model_ready_and_reports_progress() {
        let mut app = with_catalog(&catalog_with_tiers());
        running(&mut app, "SmolLM2-360M-Instruct-q4f16_1-MLC");
        app.model = app.catalog.as_ref().unwrap().tiers.balanced.selection();
        app.load_or_switch(egui::Context::default());
        assert!(app.ready, "the old model stays usable");
        assert!(app.can_send());
        assert!(app.switching.is_some());
        assert!(app.upgrade_offer().is_none(), "no second offer mid-switch");
        let (_, hints) = app.begin_switch();
        assert!(hints.contains("\"currentMB\":376") && hints.contains("\"nextMB\":879"));

        let events = app.ensure_events();
        events.borrow_mut().push_back(LlmEvent::SwitchProgress {
            text: "Downloading weights (42%)".into(),
            fraction: 0.42,
        });
        app.pump_events();
        assert_eq!(app.status, "Downloading weights (42%)");
        assert!(app.ready && app.switching.is_some());

        events.borrow_mut().push_back(LlmEvent::Ready(
            r#"{"engine":"webllm","model":"Llama-3.2-1B-Instruct-q4f16_1-MLC"}"#.into(),
        ));
        app.pump_events();
        assert!(app.switching.is_none());
        assert_eq!(app.loaded.as_ref().unwrap().id, "Llama-3.2-1B-Instruct-q4f16_1-MLC");
    }

    #[test]
    fn a_failed_switch_keeps_the_old_model_and_says_why() {
        let mut app = with_catalog(&catalog_with_tiers());
        running(&mut app, "SmolLM2-360M-Instruct-q4f16_1-MLC");
        app.model = app.catalog.as_ref().unwrap().tiers.balanced.selection();
        app.load_or_switch(egui::Context::default());
        app.ensure_events()
            .borrow_mut()
            .push_back(LlmEvent::SwitchFailed("GPUOutOfMemory".into()));
        app.pump_events();
        assert!(app.switching.is_none() && app.ready);
        assert_eq!(app.loaded.as_ref().unwrap().id, "SmolLM2-360M-Instruct-q4f16_1-MLC");
        assert!(app.status.contains("GPUOutOfMemory") && app.status.contains("Could not switch"));
        // The user can retry from the same button.
        assert!(app.load_button_text().unwrap().starts_with("Switch to"));
    }

    #[test]
    fn before_the_catalogue_there_is_no_picker_and_load_uses_the_default() {
        let app = ChatApp::default();
        assert_eq!(app.picker_button_text(), None);
        assert_eq!(app.load_button_text().unwrap(), "Load model");
        let v: serde_json::Value = serde_json::from_str(&app.model_config().to_json()).unwrap();
        assert_eq!(v["modelId"], "HuggingFaceTB/SmolLM2-360M-Instruct");
        assert!(v.get("engine").is_none());
    }

    #[test]
    fn a_limited_gpu_recommends_the_cpu_model() {
        let app = with_catalog(LIMITED);
        let m = app.model.as_ref().unwrap();
        assert_eq!(m.id, "HuggingFaceTB/SmolLM2-360M-Instruct");
        assert_eq!(m.engine, "transformers");
    }

    #[test]
    fn a_persisted_choice_survives_a_reload_when_still_runnable() {
        let saved = r#"{"model":{"id":"Llama-3.2-1B-Instruct-q4f16_1-MLC","engine":"webllm"}}"#;
        let mut app: ChatApp = serde_json::from_str(saved).unwrap();
        app.ensure_events()
            .borrow_mut()
            .push_back(LlmEvent::Catalog(CAPABLE.to_owned()));
        app.pump_events();
        assert_eq!(
            app.model.as_ref().unwrap().id,
            "Llama-3.2-1B-Instruct-q4f16_1-MLC"
        );
    }

    #[test]
    fn ready_reports_the_running_model_and_engine_and_switching_is_offered() {
        let mut app = with_catalog(CAPABLE);
        let _ = app.begin_load();
        app.ensure_events().borrow_mut().push_back(LlmEvent::Ready(
            r#"{"engine":"webllm","model":"SmolLM2-360M-Instruct-q4f16_1-MLC"}"#.into(),
        ));
        app.pump_events();
        assert!(app.ready);
        assert_eq!(
            app.status,
            "Running SmolLM2-360M-Instruct-q4f16_1 on WebGPU (WebLLM)"
        );
        assert_eq!(
            app.load_button_text(),
            None,
            "the selection is already running"
        );
        app.model = Some(Selection {
            id: "Llama-3.2-1B-Instruct-q4f16_1-MLC".into(),
            engine: "webllm".into(),
        });
        assert_eq!(
            app.load_button_text().unwrap(),
            "Switch to Llama-3.2-1B-Instruct-q4f16_1"
        );
    }

    #[test]
    fn a_cpu_fallback_is_explained_and_does_not_offer_a_pointless_switch() {
        let mut app = with_catalog(CAPABLE);
        let _ = app.begin_load();
        app.ensure_events().borrow_mut().push_back(LlmEvent::Ready(
            r#"{"engine":"transformers","model":"HuggingFaceTB/SmolLM2-360M-Instruct"}"#.into(),
        ));
        app.pump_events();
        assert_eq!(
            app.status,
            "Running SmolLM2-360M-Instruct (CPU) on CPU (transformers.js)"
        );
        let note = app.fallback_note().expect("fallback explained");
        assert!(note.contains("can't run on this GPU"), "{note}");
        assert_eq!(app.load_button_text(), None);
        assert_eq!(app.heading_model(), "SmolLM2-360M-Instruct (CPU)");
    }

    #[test]
    fn nothing_relevant_without_a_local_model_gives_a_human_message() {
        let mut app = ChatApp::default();
        app.transcript.push(Turn {
            typed: "q".into(),
            changes: Vec::new(),
            sent: "q".into(),
            attachments: Vec::new(),
            user_pinned: false,
            reply: Reply::pending(false),
        });
        app.ready = false;
        app.generating = true;
        let ctx = egui::Context::default();
        app.fall_back_to_local(&ctx, "{}", false, crate::apps::chat_swarm::NOTHING_RELEVANT_WHY);
        let reply = &app.transcript[0].reply;
        let err = reply.error.as_deref().expect("a clear message, not the sentinel");
        assert!(err.contains("no peer found anything relevant"), "{err}");
        assert!(!err.contains(crate::apps::swarm::files::NO_RELEVANT), "{err}");
        assert!(reply.done && !app.generating);
    }

    #[test]
    fn loaded_model_json_parses() {
        assert_eq!(
            parse_loaded(r#"{"engine":"webllm","model":"X-MLC"}"#),
            Some(Selection {
                id: "X-MLC".into(),
                engine: "webllm".into()
            })
        );
        assert_eq!(parse_loaded(""), None);
        assert_eq!(parse_loaded("{}"), None);
    }

    // ---- documents turns

    /// Answers every action from a fixed script, synchronously.
    struct Scripted(std::cell::RefCell<Vec<String>>);

    impl DocsIo for Scripted {
        fn perform(&self, id: u64, action: docs_chat::Action, out: Events, ctx: &egui::Context) {
            use docs_chat::{Action, Input};
            use crate::apps::docs_bridge::{Candidate, Passage, Resolution, SearchResult};
            self.0.borrow_mut().push(format!("{action:?}").split(|c: char| !c.is_alphanumeric()).next().unwrap().to_owned());
            let input = match action {
                Action::Resolve { .. } => Input::Resolution(Ok(Resolution {
                    route: "doc".into(),
                    candidates: vec![Candidate { query: serde_json::json!({"kind":"search","q":"x"}), score: 1.0, why: "s".into() }],
                    decided: false,
                    ask: None,
                })),
                Action::Cards { .. } => Input::Cards(Ok(vec![])),
                Action::Model { kind: docs_chat::ModelKind::Choice, .. } => Input::Text(Ok(r#"{"choice":"none"}"#.into())),
                Action::Model { .. } => Input::Text(Ok("Refunds take 30 days.".into())),
                Action::Search { .. } => Input::Search(Ok(SearchResult {
                    passages: vec![Passage {
                        file: "f1".into(),
                        name: "policy.pdf".into(),
                        block: "b1".into(),
                        text: "Refunds within 30 days.".into(),
                        prov: serde_json::json!({"page": 2}),
                        score: 1.0,
                    }],
                    ..Default::default()
                })),
                // Reached only when the model can't choose: candidates[0] runs as is.
                Action::Run { .. } => Input::Result(Ok(crate::apps::docs_bridge::QueryResult {
                    kind: "search".into(),
                    sources: vec![crate::apps::docs_bridge::Source {
                        file: "f1".into(),
                        name: "policy.pdf".into(),
                        page: Some(2),
                        ..Default::default()
                    }],
                    passages: vec![Passage {
                        file: "f1".into(),
                        name: "policy.pdf".into(),
                        block: "b1".into(),
                        text: "Refunds within 30 days.".into(),
                        prov: serde_json::json!({"page": 2}),
                        score: 1.0,
                    }],
                    ..Default::default()
                })),
            };
            out.borrow_mut().push_back((id, input));
            ctx.request_repaint();
        }
    }

    #[test]
    fn document_questions_can_be_sent_before_a_model_is_loaded() {
        let mut app = ChatApp::default();
        app.ready = false;
        app.ask_docs = true;
        app.docs_test_ready = Some(vec![]);
        assert!(!app.can_send(), "no ready file: a model is still needed");
        app.docs_test_ready = Some(vec!["f1".into()]);
        assert!(app.can_send(), "a ready file is enough for a document question");
    }

    #[test]
    fn without_a_model_the_docs_flow_never_calls_it_and_falls_back_to_the_passage() {
        let ctx = egui::Context::default();
        let mut app = ChatApp::default();
        app.ready = false;
        app.ask_docs = true;
        app.docs_test_ready = Some(vec!["f1".into()]);
        let io = Rc::new(Scripted(Default::default()));
        app.docs_io = io.clone();
        assert!(app.send(&ctx, "what is the refund window?"));
        app.pump_docs(&ctx);
        assert!(!app.generating && app.docs_run.is_none());
        assert!(!io.0.borrow().iter().any(|a| a == "Model"), "model never called: {:?}", io.0.borrow());
        let reply = &app.transcript.last().unwrap().reply;
        assert!(reply.done && reply.error.is_none(), "{:?}", reply.error);
        assert_eq!(reply.citations[0].page, Some(2));
    }

    #[test]
    fn a_question_goes_to_the_documents_and_comes_back_cited_and_in_the_history() {
        let ctx = egui::Context::default();
        let mut app = ChatApp::default();
        app.ready = true;
        app.ask_docs = true;
        app.docs_test_ready = Some(vec!["f1".into()]);
        let io = Rc::new(Scripted(Default::default()));
        app.docs_io = io.clone();
        assert!(app.send(&ctx, "what is the refund window?"));
        assert!(app.generating, "in flight until the events are pumped");
        app.pump_docs(&ctx);
        assert!(!app.generating && app.docs_run.is_none());
        assert_eq!(io.0.borrow().as_slice(), ["Resolve", "Cards", "Model", "Search", "Model"]);
        let reply = &app.transcript.last().unwrap().reply;
        assert!(reply.done && reply.error.is_none());
        assert_eq!(reply.citations[0].page, Some(2));
        let h = app.history_messages().last().unwrap().content.clone();
        assert!(h.contains("<<<DOCUMENT\nRefunds take 30 days.\nDOCUMENT>>>"), "fenced as data: {h}");
    }

    #[test]
    fn documents_are_used_only_when_on_ready_and_not_an_attachment_or_swarm_turn() {
        let mut app = ChatApp::default();
        app.docs_test_ready = Some(vec!["f1".into()]);
        assert!(!app.use_docs("q", &[], &[]), "off by default");
        app.ask_docs = true;
        assert!(app.use_docs("q", &[], &[]));
        assert!(!app.use_docs("  ", &[], &[]));
        assert!(!app.use_docs("q", &["changed".into()], &[]));
        assert!(!app.use_docs("q", &[], &[Attachment::default()]));
        app.ask_swarm = true;
        assert!(!app.use_docs("q", &[], &[]));
        app.ask_swarm = false;
        app.docs_test_ready = Some(vec![]);
        assert!(!app.use_docs("q", &[], &[]), "no ready file: ordinary chat");
    }

    #[test]
    fn a_bridge_failure_is_the_turns_error_and_a_stopped_turn_ignores_late_replies() {
        let ctx = egui::Context::default();
        let mut app = ChatApp::default();
        app.ready = true;
        app.ask_docs = true;
        app.docs_test_ready = Some(vec!["f1".into()]);
        app.docs_io = Rc::new(docs_chat::NoDocsIo);
        assert!(app.send(&ctx, "q"));
        app.pump_docs(&ctx);
        assert!(app.transcript.last().unwrap().reply.error.as_deref().unwrap().contains("WASM"));
        assert!(!app.generating);

        let io = Rc::new(Scripted(Default::default()));
        app.docs_io = io;
        assert!(app.send(&ctx, "again"));
        app.cancel_docs();
        app.pump_docs(&ctx); // the stale replies are dropped
        let reply = &app.transcript.last().unwrap().reply;
        assert_eq!(reply.error.as_deref(), Some("Stopped."));
        assert!(reply.citations.is_empty() && !app.generating);
    }

    #[test]
    fn documents_taken_by_the_panel_are_not_attached_as_text() {
        let mut app = ChatApp::default();
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.dropped_files = vec![
            egui::DroppedFile { name: "notes.txt".into(), bytes: Some(b"hello".to_vec().into()), ..Default::default() },
            egui::DroppedFile { name: "sheet.xlsx".into(), bytes: Some(vec![1, 2].into()), ..Default::default() },
        ];
        let _ = ctx.run_ui(raw, |ui| app.take_dropped_files(ui.ctx(), &["sheet.xlsx".to_owned()]));
        assert_eq!(app.pending_files.len(), 1);
        assert_eq!(app.pending_files[0].name, "notes.txt");
    }

    #[test]
    fn citation_chips_name_the_cell_page_or_section() {
        let s = |r: Option<&str>, p, sec: Option<&str>| Source {
            file: "f".into(),
            name: "a.x".into(),
            r#ref: r.map(Into::into),
            page: p,
            section: sec.map(Into::into),
            block: None,
        };
        assert_eq!(docs_chat::chip_label(&s(Some("Sales!B2"), None, None)), "📊 a.x · Sales!B2");
        assert_eq!(docs_chat::chip_label(&s(None, Some(3), None)), "📄 a.x · p. 3");
        assert_eq!(docs_chat::chip_label(&s(None, None, Some("A > B"))), "📄 a.x · A > B");
        assert_eq!(docs_chat::chip_label(&s(None, None, None)), "📄 a.x");
    }
}
