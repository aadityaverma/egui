use crate::apps::ui_nodes::{
    self, Interaction, Issue, NodeInstance, changes, parse_and_validate, request, show_nodes,
};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

#[derive(Debug)]
enum LlmEvent {
    Progress { text: String, fraction: f32 },
    Ready,
    Token(String),
    Finished,
    Error(String),
}

type EventQueue = Rc<RefCell<VecDeque<LlmEvent>>>;

/// The model actually loaded by the worker. Kept in one place so the heading
/// cannot drift away from what is downloaded.
const MODEL_LABEL: &str = "SmolLM2-360M-Instruct";

/// Room kept under the transcript for the pending-changes chip and the composer.
const COMPOSER_HEIGHT: f32 = 120.0;

fn yes() -> bool {
    true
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
    "Click 'Initialize Model' to download and load the model".into()
}

/// One exchange of the conversation: what the user sent and what came back.
#[derive(Clone, Debug)]
pub struct Turn {
    /// What the user typed, as shown in their bubble (or `Pressed "X".`).
    pub typed: String,
    /// The UI-change lines that went with it.
    pub changes: Vec<String>,
    /// Exactly what the model received as this user turn.
    pub sent: String,
    pub reply: Reply,
}

/// The assistant's side of a [`Turn`].
#[derive(Clone, Debug)]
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
        if self.ui {
            let nodes: Vec<_> = self.nodes.iter().map(|n| n.node.clone()).collect();
            request::assistant_ui_content(&nodes)
        } else {
            self.raw.clone()
        }
    }
}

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
    /// Shown after the profile changes, until the next generation starts.
    #[serde(skip)]
    profile_changed: bool,
    /// The conversation, oldest first. In memory only.
    #[serde(skip)]
    transcript: Vec<Turn>,
    #[serde(skip)]
    ui_prompt: Option<String>,
    /// Built on first open of the gallery header; needs no model.
    #[serde(skip)]
    gallery: Option<ui_nodes::gallery::Gallery>,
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
            transcript: Vec::new(),
            ui_prompt: None,
            gallery: None,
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

    pub fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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
                LlmEvent::Ready => {
                    self.ready = true;
                    self.status = "Ready".into();
                }
                LlmEvent::Token(token) => {
                    if let Some(turn) = self.transcript.last_mut() {
                        turn.reply.raw.push_str(&token);
                    }
                }
                LlmEvent::Finished => {
                    self.generating = false;
                    if let Some(turn) = self.transcript.last_mut() {
                        if !turn.reply.done {
                            turn.reply.finish();
                        }
                    }
                }
                LlmEvent::Error(error) => {
                    self.generating = false;
                    match self.transcript.last_mut() {
                        // A failed generation belongs to its turn; sending re-enables.
                        Some(turn) if !turn.reply.done => {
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

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!(
                "🤖 Local in-browser LLM ({MODEL_LABEL}, runs on your device)"
            ));
            ui.separator();

            if self.ready {
                ui.label("Status: Ready (Running in Web Worker)");
            } else {
                ui.horizontal(|ui| {
                    if ui.button("Initialize Model").clicked() {
                        self.initialize_model(ui.ctx().clone());
                    }
                });
                ui.add_space(8.0);
                ui.label(&self.status);
                if self.load_progress > 0.0 {
                    ui.add(egui::ProgressBar::new(self.load_progress).show_percentage());
                }
            }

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

            ui.separator();
            self.composer(ui);
        });
    }

    /// Toggles, New chat and Stop.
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
                if ui.button("New chat").clicked() {
                    self.transcript.clear();
                }
            });

            #[cfg(target_arch = "wasm32")]
            if ui
                .add_enabled(self.generating, egui::Button::new("Stop"))
                .clicked()
            {
                crate::apps::browser_llm::interrupt_generation();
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
        for (i, turn) in self.transcript.iter_mut().enumerate() {
            // Every widget, plot and graph id is unique per turn.
            ui.push_id(("turn", i), |ui| {
                user_bubble(ui, turn);
                ui.add_space(4.0);
                if let Some(label) = assistant_reply(ui, &mut turn.reply) {
                    pressed = Some(label);
                }
            });
            ui.add_space(10.0);
        }
        pressed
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

        let id = egui::Id::new("chat_composer");
        // Enter sends; Shift+Enter is left to the text box as a newline.
        let enter = ui.memory(|m| m.has_focus(id))
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));

        ui.horizontal(|ui| {
            let send_width = 70.0;
            ui.add(
                egui::TextEdit::multiline(&mut self.prompt)
                    .id(id)
                    .desired_rows(2)
                    .desired_width(ui.available_width() - send_width)
                    .hint_text("Reply, or change the widgets above and press Send"),
            );
            let can = self.can_send() && (!self.prompt.trim().is_empty() || !pending.is_empty());
            let clicked = ui.add_enabled(can, egui::Button::new("Send")).clicked();
            if (clicked || (enter && can)) && self.send(ui.ctx(), &self.prompt.clone()) {
                self.prompt.clear();
            }
        });
    }

    fn can_send(&self) -> bool {
        self.ready && !self.generating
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

    /// Completed exchanges, in the form they go back into the model's history.
    fn exchanges(&self) -> Vec<(String, String)> {
        self.transcript
            .iter()
            .filter(|t| t.reply.done && t.reply.error.is_none())
            .map(|t| (t.sent.clone(), t.reply.history_content()))
            .collect()
    }

    /// Start a new turn. Returns false when there is nothing to send.
    fn send(&mut self, ctx: &egui::Context, typed: &str) -> bool {
        let changes = self.pending_changes();
        let content = request::user_turn(typed, &changes);
        if content.is_empty() {
            return false;
        }
        let mut messages = request::conversation(&self.exchanges(), &content);
        if !self.ui_mode {
            // In UI mode the harness adds its own system prompt.
            messages.insert(
                0,
                request::Msg {
                    role: "system",
                    content: "You are a helpful assistant.".into(),
                },
            );
        }
        self.commit_baselines();
        let shown = if typed.trim().is_empty() {
            request::CHOICES_ONLY.to_owned()
        } else {
            typed.trim().to_owned()
        };
        let ui_mode = self.ui_mode;
        self.transcript.push(Turn {
            typed: shown,
            changes,
            sent: content,
            reply: Reply::pending(ui_mode),
        });
        self.start_generation(ctx.clone(), request::messages_json(&messages), ui_mode);
        true
    }

    #[cfg(target_arch = "wasm32")]
    fn initialize_model(&mut self, ctx: egui::Context) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        let events = self.ensure_events();
        self.status = "Initializing...".into();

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

            let promise = crate::apps::browser_llm::init_model(
                &crate::apps::llm::ModelConfig::default().to_json(),
                progress.as_ref().unchecked_ref(),
            );

            match promise {
                Ok(p) => match JsFuture::from(p).await {
                    Ok(_) => {
                        events.borrow_mut().push_back(LlmEvent::Ready);
                    }
                    Err(error) => {
                        events
                            .borrow_mut()
                            .push_back(LlmEvent::Error(format!("{error:?}")));
                    }
                },
                Err(error) => {
                    events
                        .borrow_mut()
                        .push_back(LlmEvent::Error(format!("{error:?}")));
                }
            }

            ctx.request_repaint();
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn initialize_model(&mut self, _ctx: egui::Context) {
        self.status = "WebLLM only runs on WebAssembly/WebGPU".into();
    }

    #[cfg(target_arch = "wasm32")]
    fn start_generation(&mut self, ctx: egui::Context, request: String, ui_mode: bool) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        self.generating = true;
        let ui_options = ui_mode.then(|| {
            request::options_json(self.constrain, request::normalise_profile(&self.profile))
        });
        self.profile_changed = false;
        let events = self.ensure_events();

        wasm_bindgen_futures::spawn_local(async move {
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

            match promise {
                Ok(p) => match JsFuture::from(p).await {
                    Ok(_) => {
                        events.borrow_mut().push_back(LlmEvent::Finished);
                    }
                    Err(error) => {
                        events
                            .borrow_mut()
                            .push_back(LlmEvent::Error(format!("{error:?}")));
                    }
                },
                Err(error) => {
                    events
                        .borrow_mut()
                        .push_back(LlmEvent::Error(format!("{error:?}")));
                }
            }

            ctx.request_repaint();
        });
    }

    /// Off the web there is no model: the turn ends at once with an explanation.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_generation(&mut self, _ctx: egui::Context, _request: String, _ui_mode: bool) {
        self.profile_changed = false;
        if let Some(turn) = self.transcript.last_mut() {
            turn.reply.error = Some("Generation requires the WASM/WebGPU build.".into());
            turn.reply.done = true;
        }
    }
}

/// The user's message, right-aligned in a tinted bubble.
fn user_bubble(ui: &mut egui::Ui, turn: &Turn) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let max = (ui.available_width() * 0.75).max(160.0);
        egui::Frame::new()
            .fill(ui.visuals().selection.bg_fill.gamma_multiply(0.25))
            .corner_radius(8)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_max_width(max);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.add(egui::Label::new(turn.typed.as_str()).wrap());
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
    });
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
            ui.weak(if reply.ui {
                "building UI…"
            } else {
                "thinking…"
            });
        });
        return None;
    }

    if let Some(error) = &reply.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }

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
            changes: Vec::new(),
            sent: typed.to_owned(),
            reply,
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
        let ex = app.exchanges();
        assert_eq!(ex.len(), 2);
        assert_eq!(ex[0].0, "plan a trip");
        assert!(ex[0].1.starts_with(r#"[{"type":"text","md":"Your trip"}"#));
        assert!(!ex[0].1.contains('\n'), "minified");
    }

    #[test]
    fn a_failed_turn_is_left_out_of_the_history() {
        let mut app = two_turn_app();
        app.transcript[1].reply.error = Some("boom".into());
        assert_eq!(app.exchanges().len(), 1);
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
}
