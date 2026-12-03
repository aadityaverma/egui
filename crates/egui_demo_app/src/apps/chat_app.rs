use crate::apps::ui_nodes::{
    self, Interaction, Issue, NodeInstance, parse_and_validate, request, show_nodes, state_summary,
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

fn default_prompt() -> String {
    "Tell me a joke about WebAssembly.".into()
}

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

/// `State` is restored with serde, so `ChatApp::default()` -- not `new()` -- is
/// what the running app gets. Runtime fields are skipped and rebuilt on load;
/// only the prompt is worth carrying across sessions.
#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct ChatApp {
    #[serde(default = "default_prompt")]
    prompt: String,
    #[serde(skip)]
    answer: String,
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

    /// Ask for a JSON node list and render it as widgets. Off keeps the plain
    /// text chat exactly as it was.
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
    /// Whether the reply now being shown was requested in UI mode, so flipping
    /// the toggle mid-flight cannot change how it is read.
    #[serde(skip)]
    request_ui: bool,
    #[serde(skip)]
    nodes: Vec<NodeInstance>,
    #[serde(skip)]
    issues: Vec<Issue>,
    #[serde(skip)]
    history: Vec<request::Msg>,
    /// The user turn of the generation in flight, recorded once it finishes.
    #[serde(skip)]
    pending_user_turn: String,
    #[serde(skip)]
    ui_prompt: Option<String>,
    /// Built on first open of the gallery header; needs no model.
    #[serde(skip)]
    gallery: Option<ui_nodes::gallery::Gallery>,
}

impl Default for ChatApp {
    fn default() -> Self {
        Self {
            prompt: default_prompt(),
            answer: String::new(),
            status: default_status(),
            load_progress: 0.0,
            generating: false,
            ready: false,
            events: Some(Rc::new(RefCell::new(VecDeque::new()))),
            ui_mode: true,
            constrain: true,
            profile: default_profile(),
            profile_changed: false,
            request_ui: false,
            nodes: Vec::new(),
            issues: Vec::new(),
            history: Vec::new(),
            pending_user_turn: String::new(),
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
                    self.answer.push_str(&token);
                }
                LlmEvent::Finished => {
                    self.generating = false;
                    if self.request_ui {
                        self.finish_ui_reply();
                    }
                }
                LlmEvent::Error(error) => {
                    self.generating = false;
                    self.status = error;
                }
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(format!(
                "🤖 Local in-browser LLM ({MODEL_LABEL}, runs on your device)"
            ));
            ui.separator();

            if !self.ready {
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
            } else {
                ui.label("Status: Ready (Running in Web Worker)");
            }

            ui.add_space(8.0);
            ui.label("Prompt:");
            ui.add(egui::TextEdit::multiline(&mut self.prompt).desired_rows(3));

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
                });
            });

            if self.profile_changed && self.ui_mode {
                ui.weak(
                    "changing elements recompiles the output grammar (~10 s on the next message)",
                );
            }

            ui.horizontal(|ui| {
                let send = ui.add_enabled(
                    self.ready && !self.generating,
                    egui::Button::new("Generate"),
                );

                if send.clicked() {
                    let state = state_summary(&self.nodes);
                    let turn = request::user_turn(&self.prompt, "", &state);
                    self.start_generation(ui.ctx().clone(), turn);
                }

                if self.ui_mode
                    && ui
                        .add_enabled(!self.generating, egui::Button::new("New chat"))
                        .clicked()
                {
                    self.history.clear();
                    self.nodes.clear();
                    self.issues.clear();
                    self.answer.clear();
                }

                #[cfg(target_arch = "wasm32")]
                if ui
                    .add_enabled(self.generating, egui::Button::new("Stop"))
                    .clicked()
                {
                    crate::apps::browser_llm::interrupt_generation();
                }
            });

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
            }

            ui.separator();
            ui.heading("Response:");
            if self.request_ui {
                self.show_ui_reply(ui);
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("llm_response_scroll")
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.answer)
                                .desired_rows(10)
                                .lock_focus(true),
                        );
                    });
            }
        });
    }

    /// The reply to a UI-mode request: prose while it streams, widgets once it
    /// has parsed.
    fn show_ui_reply(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("llm_ui_scroll")
            .max_height(420.0)
            .show(ui, |ui| {
                if self.generating {
                    let prose = ui_nodes::stream::partial_first_text(&self.answer);
                    if !prose.is_empty() {
                        let job =
                            ui_nodes::markdown::to_layout_job(&prose, ui, egui::TextStyle::Body);
                        ui.add(egui::Label::new(job).wrap());
                    }
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("building UI…");
                    });
                    return;
                }

                if self.nodes.is_empty() {
                    ui.weak("(empty reply)");
                }
                let events = show_nodes(ui, &mut self.nodes);
                // A pressed button is a turn of its own: say what was pressed,
                // plus the current widget values.
                let pressed = events.into_iter().find_map(|e| match e {
                    Interaction::Pressed { label } => Some(label),
                    Interaction::Changed { .. } => None,
                });
                if let Some(label) = pressed {
                    if self.ready {
                        let state = state_summary(&self.nodes);
                        let turn = request::user_turn(&format!("Pressed \"{label}\"."), "", &state);
                        self.start_generation(ui.ctx().clone(), turn);
                    }
                }

                ui.add_space(6.0);
                if !self.issues.is_empty() {
                    let codes: Vec<_> = self.issues.iter().map(|i| i.code()).collect();
                    ui.weak(format!("repaired: {}", codes.join(", ")));
                }
                ui.collapsing("Raw reply", |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&self.answer).monospace().small())
                            .wrap(),
                    );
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
            });
    }

    /// The generation finished: parse and validate the whole reply.
    fn finish_ui_reply(&mut self) {
        let validated = parse_and_validate(&self.answer);
        self.nodes = NodeInstance::from_nodes(validated.nodes);
        self.issues = validated.issues;
        let user = std::mem::take(&mut self.pending_user_turn);
        request::push_exchange(&mut self.history, user, self.answer.clone());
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
    fn start_generation(&mut self, ctx: egui::Context, user_turn: String) {
        use wasm_bindgen::{JsCast, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        self.answer.clear();
        self.generating = true;
        self.request_ui = self.ui_mode;
        self.nodes.clear();
        self.issues.clear();
        let ui_options = self.ui_mode.then(|| {
            request::options_json(self.constrain, request::normalise_profile(&self.profile))
        });
        self.profile_changed = false;

        #[derive(Serialize)]
        struct Message {
            role: &'static str,
            content: String,
        }

        let request = if self.ui_mode {
            // The harness adds its own system prompt; only the turns go across.
            self.pending_user_turn = user_turn.clone();
            request::messages_json(&self.history, &user_turn)
        } else {
            let messages = vec![
                Message {
                    role: "system",
                    content: "You are a helpful assistant.".into(),
                },
                Message {
                    role: "user",
                    content: self.prompt.clone(),
                },
            ];
            serde_json::to_string(&messages).unwrap()
        };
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

    #[cfg(not(target_arch = "wasm32"))]
    fn start_generation(&mut self, _ctx: egui::Context, _user_turn: String) {
        self.answer = "Generation requires WASM/WebGPU environment.".into();
    }
}

impl crate::DemoApp for ChatApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.ui(ui, frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::ui_nodes::request::HISTORY_LIMIT;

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
    }

    #[test]
    fn a_finished_ui_reply_becomes_nodes_and_one_history_exchange() {
        let mut app = ChatApp::default();
        app.request_ui = true;
        app.pending_user_turn = "plan a trip".into();
        app.answer =
            r#"[{"type":"text","md":"Hi"},{"type":"checkbox","label":"Pack","checked":false}]"#
                .into();
        app.finish_ui_reply();
        assert_eq!(app.nodes.len(), 2);
        assert!(app.issues.is_empty());
        assert_eq!(app.history.len(), 2);
        assert_eq!(app.history[0].content, "plan a trip");
        assert!(app.pending_user_turn.is_empty());
    }

    #[test]
    fn an_unparseable_reply_falls_back_to_one_text_node() {
        let mut app = ChatApp::default();
        app.answer = "Sorry, I can't.".into();
        app.finish_ui_reply();
        assert_eq!(app.nodes.len(), 1);
        assert_eq!(app.issues, vec![Issue::ParseFailed]);
    }

    #[test]
    fn history_stays_bounded_across_many_replies() {
        let mut app = ChatApp::default();
        for _ in 0..10 {
            app.answer = r#"[{"type":"text","md":"ok"}]"#.into();
            app.finish_ui_reply();
        }
        assert_eq!(app.history.len(), HISTORY_LIMIT);
    }
}
