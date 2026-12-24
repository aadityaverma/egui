//! On-screen helper wiring (B5): connects [`HelperAgent`] to the page's `pocagiHelper` bridge
//! (pocagi `src/helper_bridge.js`), the chat app and a 2D overlay on `Order::Foreground`.
//!
//! Each frame: [`HelperUi::begin_frame`] polls the bridge (speech level, finished speech, the
//! transcript, guide steps), advances the agent and returns what the chat app must do
//! ([`HelperAction`]). Widgets then call [`HelperUi::target`] to register what the helper may
//! point at, and [`HelperUi::end_frame`] paints the overlay and the "Click it" confirmation.
//!
//! Rules kept here: nothing is clicked unless the user pressed "Click it" (the agent's
//! `ApproveClick`); a target that left the screen is never clicked; the microphone is used only
//! for one utterance after the user pressed Talk, and only with voice input switched on; replies
//! are spoken only for turns the user spoke.

use egui::{Align2, Color32, Id, LayerId, Order, Pos2, Rect, Stroke, StrokeKind, Vec2};
use serde::Deserialize;

use super::helper_agent::{
    GuideOp, GuideStep, HelperAgent, HelperCommand, HelperEvent, HelperState,
};

/// Longest spoken reply, in characters (about 20 seconds of speech).
const MAX_SPOKEN: usize = 320;

/// The page side, `globalThis.pocagiHelper`. A trait so the logic runs in host tests.
pub trait VoiceIo {
    fn speak(&mut self, text: &str);
    fn stop(&mut self);
    /// Start listening for one utterance; false when the page refused (an error event follows).
    fn listen(&mut self) -> bool;
    fn stop_listening(&mut self);
    /// `{rms, speaking, listening, events}` as JSON, draining the events; "" without a bridge.
    fn poll(&mut self) -> String;
    fn click_result(&mut self, id: u32, outcome: &str);
    fn set_targets(&mut self, json: &str);
    fn stt_supported(&self) -> bool;
    fn stt_consent(&self) -> bool;
    fn set_stt_consent(&mut self, on: bool) -> bool;
}

/// No bridge (native builds): the helper still points, never talks.
#[cfg_attr(target_arch = "wasm32", expect(dead_code))]
#[derive(Default)]
pub struct NoVoice;

impl VoiceIo for NoVoice {
    fn speak(&mut self, _: &str) {}
    fn stop(&mut self) {}
    fn listen(&mut self) -> bool {
        false
    }
    fn stop_listening(&mut self) {}
    fn poll(&mut self) -> String {
        String::new()
    }
    fn click_result(&mut self, _: u32, _: &str) {}
    fn set_targets(&mut self, _: &str) {}
    fn stt_supported(&self) -> bool {
        false
    }
    fn stt_consent(&self) -> bool {
        false
    }
    fn set_stt_consent(&mut self, _: bool) -> bool {
        false
    }
}

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = pocagiHelper, catch)]
        pub fn speak(text: &str) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch)]
        pub fn stop() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch)]
        pub fn listen() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = stopListening)]
        pub fn stop_listening() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch)]
        pub fn poll() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = clickResult)]
        pub fn click_result(id: u32, outcome: &str) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = setTargets)]
        pub fn set_targets(json: &str) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = sttSupported)]
        pub fn stt_supported() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = sttConsent)]
        pub fn stt_consent() -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiHelper, catch, js_name = setSttConsent)]
        pub fn set_stt_consent(on: bool) -> Result<JsValue, JsValue>;
    }
}

/// The real bridge. Every call is caught: an older page without `pocagiHelper` just stays silent.
#[cfg(target_arch = "wasm32")]
#[derive(Default)]
pub struct PageVoice;

#[cfg(target_arch = "wasm32")]
impl VoiceIo for PageVoice {
    fn speak(&mut self, text: &str) {
        let _ = js::speak(text);
    }
    fn stop(&mut self) {
        let _ = js::stop();
    }
    fn listen(&mut self) -> bool {
        js::listen().ok().and_then(|v| v.as_bool()).unwrap_or(false)
    }
    fn stop_listening(&mut self) {
        let _ = js::stop_listening();
    }
    fn poll(&mut self) -> String {
        js::poll()
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default()
    }
    fn click_result(&mut self, id: u32, outcome: &str) {
        let _ = js::click_result(id, outcome);
    }
    fn set_targets(&mut self, json: &str) {
        let _ = js::set_targets(json);
    }
    fn stt_supported(&self) -> bool {
        js::stt_supported()
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
    fn stt_consent(&self) -> bool {
        js::stt_consent()
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
    fn set_stt_consent(&mut self, on: bool) -> bool {
        js::set_stt_consent(on)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
}

fn default_voice() -> Box<dyn VoiceIo> {
    #[cfg(target_arch = "wasm32")]
    {
        Box::new(PageVoice)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Box::new(NoVoice)
    }
}

#[derive(Deserialize, Default)]
struct Poll {
    #[serde(default)]
    rms: f32,
    #[serde(default)]
    listening: bool,
    #[serde(default)]
    speaking: bool,
    #[serde(default)]
    events: Vec<BridgeEvent>,
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum BridgeEvent {
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "transcript")]
    Transcript {
        #[serde(default)]
        text: String,
    },
    #[serde(rename = "stt_error")]
    SttError {
        #[serde(default)]
        code: String,
    },
    #[serde(rename = "guide")]
    Guide {
        id: u32,
        target: String,
        op: String,
        #[serde(default)]
        say: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

/// What the chat app must do for the helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperAction {
    /// Send this as the user's message (it came from their voice).
    Submit(String),
    /// The user approved clicking this target: run the widget's action.
    Trigger(String),
}

/// A click step from the bridge, waiting for its outcome.
struct PendingClick {
    id: u32,
    target: String,
}

pub struct HelperUi {
    pub agent: HelperAgent,
    voice: Box<dyn VoiceIo>,
    pending_click: Option<PendingClick>,
    /// The turn in flight came from the user's voice: speak its reply.
    voice_turn: bool,
    listening: bool,
    /// The page is playing speech (whoever started it).
    page_speaking: bool,
    labels: Vec<(String, String)>,
    /// The target ids registered in the last full frame.
    last_ids: Vec<String>,
    sent_targets: String,
    /// A short note under the composer ("Didn't catch that"), with when it was set.
    pub notice: Option<(String, f64)>,
    actions: Vec<HelperAction>,
    /// The 3D mascot (B6), once a GL context is known; None draws the 2D face.
    #[cfg(feature = "glow")]
    mascot: Option<std::sync::Arc<egui::mutex::Mutex<super::mascot::MascotGl>>>,
    #[cfg(feature = "glow")]
    mascot_tried: bool,
}

impl Default for HelperUi {
    fn default() -> Self {
        Self::new(default_voice())
    }
}

impl HelperUi {
    pub fn new(voice: Box<dyn VoiceIo>) -> Self {
        Self {
            agent: HelperAgent::new(Pos2::new(40.0, 40.0)),
            voice,
            pending_click: None,
            voice_turn: false,
            listening: false,
            page_speaking: false,
            labels: Vec::new(),
            last_ids: Vec::new(),
            sent_targets: String::new(),
            notice: None,
            actions: Vec::new(),
            #[cfg(feature = "glow")]
            mascot: None,
            #[cfg(feature = "glow")]
            mascot_tried: false,
        }
    }

    /// A voice turn is waiting for its reply (to speak it).
    pub fn waiting_reply(&self) -> bool {
        self.voice_turn
    }

    pub fn listening(&self) -> bool {
        self.listening
    }

    /// Give the helper the GL context so it can draw the 3D mascot (once; a failure keeps the 2D face).
    #[cfg(feature = "glow")]
    pub fn set_gl(&mut self, gl: Option<&std::sync::Arc<eframe::glow::Context>>) {
        if self.mascot_tried {
            return;
        }
        if let Some(gl) = gl {
            self.mascot_tried = true;
            self.mascot = super::mascot::MascotGl::new(gl)
                .map(|m| std::sync::Arc::new(egui::mutex::Mutex::new(m)));
        }
    }

    /// Free the mascot's GL resources.
    #[cfg(feature = "glow")]
    pub fn release_gl(&mut self, gl: &eframe::glow::Context) {
        if let Some(m) = self.mascot.take() {
            m.lock().destroy(gl);
        }
    }

    fn mascot_mode(&self) -> super::mascot::Mode {
        use super::mascot::Mode;
        if self.listening {
            return Mode::Listening;
        }
        match self.agent.state {
            HelperState::Thinking => Mode::Thinking,
            HelperState::MovingToTarget { .. }
            | HelperState::Highlighting { .. }
            | HelperState::ConfirmingClick { .. } => Mode::Pointing,
            _ => Mode::Idle,
        }
    }

    /// The 3D mascot's pose this frame.
    pub fn mascot_pose(&self, time: f32, pointer: Option<Pos2>) -> super::mascot::Pose {
        super::mascot::pose(&super::mascot::Input {
            mode: self.mascot_mode(),
            rms: self.agent.rms,
            time,
            pos: self.agent.pos,
            look_at: pointer,
            target: self.agent.active_highlight().map(|r| r.center()),
        })
    }

    /// Speech is playing, so Talk can interrupt it.
    pub fn speaking(&self) -> bool {
        self.agent.speaking || self.page_speaking
    }

    pub fn stt_supported(&self) -> bool {
        self.voice.stt_supported()
    }

    pub fn stt_consent(&self) -> bool {
        self.voice.stt_consent()
    }

    pub fn set_stt_consent(&mut self, on: bool) -> bool {
        self.voice.set_stt_consent(on)
    }

    /// Whether the helper needs frames (moving, talking, listening or waiting on the user).
    pub fn busy(&self) -> bool {
        self.listening || self.speaking() || !matches!(self.agent.state, HelperState::Idle)
    }

    fn run(&mut self, cmds: Vec<HelperCommand>) {
        for cmd in cmds {
            match cmd {
                HelperCommand::StartStt => {
                    self.listening = self.voice.listen();
                }
                HelperCommand::SubmitUserPrompt(text) => {
                    self.voice_turn = true;
                    self.actions.push(HelperAction::Submit(text));
                }
                HelperCommand::TriggerTarget(target) => {
                    if let Some(p) = self.pending_click.take() {
                        let outcome = if p.target == target {
                            "clicked"
                        } else {
                            "cancelled"
                        };
                        self.voice.click_result(p.id, outcome);
                    }
                    self.actions.push(HelperAction::Trigger(target));
                }
                HelperCommand::Speak(text) => self.voice.speak(&text),
                HelperCommand::StopTts => self.voice.stop(),
            }
        }
    }

    fn event(&mut self, ev: HelperEvent) {
        let cmds = self.agent.on_event(ev);
        self.run(cmds);
    }

    /// A click step that is no longer on screen as the agent's step gets its outcome now.
    fn settle_pending(&mut self) {
        let Some(p) = &self.pending_click else { return };
        let still = match &self.agent.state {
            HelperState::MovingToTarget { step, .. } | HelperState::ConfirmingClick { step } => {
                step.target == p.target && step.op == GuideOp::Click
            }
            _ => false,
        };
        if !still {
            let outcome = if self.agent.targets.contains_key(&p.target) {
                "cancelled"
            } else {
                "gone"
            };
            self.voice.click_result(p.id, outcome);
            self.pending_click = None;
        }
    }

    fn on_bridge(&mut self, ev: BridgeEvent, now: f64) {
        match ev {
            BridgeEvent::Done => self.event(HelperEvent::TtsFinished),
            BridgeEvent::Transcript { text } => {
                self.listening = false;
                if text.trim().is_empty() {
                    self.notice =
                        Some(("Didn't catch that. Press Talk and try again.".into(), now));
                }
                self.event(HelperEvent::TranscriptReady(text));
            }
            BridgeEvent::SttError { code } => {
                self.listening = false;
                self.notice = Some((stt_error_text(&code).into(), now));
                self.event(HelperEvent::TranscriptReady(String::new()));
            }
            BridgeEvent::Guide {
                id,
                target,
                op,
                say,
            } => {
                let op = match op.as_str() {
                    "click" => GuideOp::Click,
                    _ => GuideOp::Highlight,
                };
                if let Some(old) = self.pending_click.take() {
                    self.voice.click_result(old.id, "cancelled");
                }
                if op == GuideOp::Click {
                    self.pending_click = Some(PendingClick {
                        id,
                        target: target.clone(),
                    });
                }
                self.event(HelperEvent::GuideReceived(GuideStep { target, op, say }));
            }
            BridgeEvent::Unknown => {}
        }
    }

    /// Poll the bridge and advance the agent. Call once at the start of the frame, before any
    /// [`Self::target`] call; returns what the chat app must do.
    pub fn begin_frame(&mut self, dt: f32, now: f64) -> Vec<HelperAction> {
        let raw = self.voice.poll();
        if !raw.is_empty() {
            if let Ok(p) = serde_json::from_str::<Poll>(&raw) {
                self.page_speaking = p.speaking;
                if p.speaking {
                    // Speech the page started (a PCM source) moves the mouth too.
                    self.agent.speaking = true;
                }
                self.event(HelperEvent::TtsAmplitude(p.rms));
                for ev in p.events {
                    self.on_bridge(ev, now);
                }
                if self.listening && !p.listening {
                    // The page stopped listening without a transcript event (should not happen).
                    self.listening = false;
                }
            }
        }
        let cmds = self.agent.tick(dt);
        self.run(cmds);
        self.settle_pending();
        // Widgets register again this frame: one that is gone can't be pointed at or clicked.
        self.agent.targets.clear();
        self.labels.clear();
        std::mem::take(&mut self.actions)
    }

    /// What the agent may point at: the widgets of the last full frame plus any registered so
    /// far this one (a turn starts mid-frame, before later widgets such as Talk register).
    pub fn target_ids(&self) -> Vec<String> {
        let mut ids = self.last_ids.clone();
        for (id, _) in &self.labels {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Register a widget the helper may point at and (after "Click it") trigger.
    pub fn target(&mut self, id: &str, label: &str, rect: Rect) {
        self.agent.register_target(id, rect);
        if !self.labels.iter().any(|(i, _)| i == id) {
            self.labels.push((id.to_owned(), label.to_owned()));
        }
    }

    /// Where the helper rests when it has nothing to point at.
    pub fn set_home(&mut self, pos: Pos2) {
        if self.agent.home_pos != pos {
            if matches!(self.agent.state, HelperState::Idle)
                && self.agent.pos == self.agent.home_pos
            {
                self.agent.pos = pos;
            }
            self.agent.home_pos = pos;
        }
    }

    /// Push-to-talk pressed: stop talking (barge-in) and listen; pressed while listening, stop.
    pub fn talk(&mut self) {
        if self.listening {
            self.voice.stop_listening();
        } else {
            self.event(HelperEvent::PushToTalkPressed);
        }
    }

    pub fn cancel(&mut self) {
        if self.listening {
            self.voice.stop_listening();
        }
        self.event(HelperEvent::Cancel);
        self.voice_turn = false;
        self.settle_pending();
    }

    pub fn approve_click(&mut self) {
        self.event(HelperEvent::ApproveClick);
        self.settle_pending();
    }

    /// The chat started generating a turn.
    pub fn llm_started(&mut self) {
        if self.voice_turn {
            self.event(HelperEvent::LlmStarted);
        }
    }

    /// The turn in flight finished with `reply` (its raw text); spoken only for a voice turn.
    pub fn llm_finished(&mut self, reply: &str) {
        if std::mem::take(&mut self.voice_turn) {
            self.event(HelperEvent::LlmFinishedWithoutGuide {
                say: speakable(reply),
            });
        }
    }

    /// The turn in flight failed.
    pub fn llm_failed(&mut self) {
        if std::mem::take(&mut self.voice_turn) {
            self.event(HelperEvent::LlmFinishedWithoutGuide {
                say: Some("Sorry, I couldn't answer that.".into()),
            });
        }
    }

    /// The label registered for a target this frame.
    pub fn label_of(&self, id: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, l)| l.as_str())
    }

    fn targets_json(&self) -> String {
        let mut list: Vec<_> = self.labels.iter().collect();
        list.sort();
        let rows: Vec<serde_json::Value> = list
            .into_iter()
            .map(|(id, label)| serde_json::json!({ "id": id, "label": label }))
            .collect();
        serde_json::Value::Array(rows).to_string()
    }

    /// Paint the overlay and the click confirmation. Call at the end of the frame.
    pub fn end_frame(&mut self, ctx: &egui::Context) {
        self.last_ids = self.labels.iter().map(|(id, _)| id.clone()).collect();
        let json = self.targets_json();
        if json != self.sent_targets {
            self.voice.set_targets(&json);
            self.sent_targets = json;
        }

        let time = ctx.input(|i| i.time);
        let painter = ctx.layer_painter(LayerId::new(
            Order::Foreground,
            Id::new("pocagi_helper_overlay"),
        ));
        let accent = ctx.global_style().visuals.selection.bg_fill;

        if let Some(rect) = self.agent.active_highlight() {
            let pulse = 0.5 + 0.5 * (time as f32 * 4.0).sin();
            let glow = rect.expand(6.0 + 3.0 * pulse);
            painter.rect_filled(glow, 8.0, accent.gamma_multiply(0.12));
            painter.rect_stroke(
                rect.expand(3.0),
                6.0,
                Stroke::new(3.0, accent),
                StrokeKind::Outside,
            );
        }

        if !self.paint_mascot(ctx, &painter, time as f32, accent) {
            paint_helper(&painter, &self.agent, self.listening, time as f32, accent);
        }

        if let HelperState::ConfirmingClick { step } = self.agent.state.clone() {
            let label = self
                .label_of(&step.target)
                .unwrap_or(&step.target)
                .to_owned();
            let anchor = self
                .agent
                .active_highlight()
                .map(|r| r.left_bottom() + Vec2::new(0.0, 10.0))
                .unwrap_or(self.agent.pos);
            let mut approve = false;
            let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            egui::Area::new(Id::new("pocagi_helper_confirm"))
                .order(Order::Foreground)
                .fixed_pos(anchor)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_max_width(280.0);
                        if let Some(say) = &step.say {
                            ui.label(say.as_str());
                        }
                        ui.label(format!("Click \u{201c}{label}\u{201d} for you?"));
                        ui.horizontal(|ui| {
                            approve = ui.button("Click it").clicked();
                            cancel |= ui.button("Cancel").clicked();
                        });
                    });
                });
            if approve {
                self.approve_click();
            } else if cancel {
                self.cancel();
            }
        }

        if self.busy() {
            ctx.request_repaint();
        }
    }
}

impl HelperUi {
    /// Draw the 3D mascot with a paint callback; false when there is none (draw the 2D face).
    #[cfg(feature = "glow")]
    fn paint_mascot(
        &self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        time: f32,
        accent: Color32,
    ) -> bool {
        let Some(mascot) = self.mascot.clone() else {
            return false;
        };
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let pose = self.mascot_pose(time, pointer);
        let color = [
            accent.r() as f32 / 255.0,
            accent.g() as f32 / 255.0,
            accent.b() as f32 / 255.0,
        ];
        let rect = Rect::from_center_size(self.agent.pos, Vec2::splat(64.0));
        let cb = eframe::egui_glow::CallbackFn::new(move |_info, p| {
            mascot.lock().paint(p.gl(), &pose, color)
        });
        painter.add(egui::PaintCallback {
            rect,
            callback: std::sync::Arc::new(cb),
        });
        let caption = state_caption(&self.agent, self.listening);
        if !caption.is_empty() {
            painter.text(
                rect.center_bottom(),
                Align2::CENTER_TOP,
                caption,
                egui::FontId::proportional(10.0),
                accent,
            );
        }
        true
    }

    #[cfg(not(feature = "glow"))]
    fn paint_mascot(&self, _: &egui::Context, _: &egui::Painter, _: f32, _: Color32) -> bool {
        false
    }
}

/// Paint the 2D helper: a round face whose mouth opens with the speech level.
fn paint_helper(
    painter: &egui::Painter,
    agent: &HelperAgent,
    listening: bool,
    t: f32,
    accent: Color32,
) {
    let p = agent.pos;
    let r = 13.0;
    let bob = if matches!(agent.state, HelperState::Idle) && !agent.speaking {
        (t * 2.0).sin() * 1.5
    } else {
        0.0
    };
    let c = p + Vec2::new(0.0, bob);
    if listening {
        let ring = r + 4.0 + 3.0 * (0.5 + 0.5 * (t * 6.0).sin());
        painter.circle_stroke(c, ring, Stroke::new(2.0, accent.gamma_multiply(0.7)));
    }
    painter.circle_filled(c, r, accent);
    let eye = Color32::WHITE;
    painter.circle_filled(c + Vec2::new(-4.5, -3.0), 2.0, eye);
    painter.circle_filled(c + Vec2::new(4.5, -3.0), 2.0, eye);
    let open = 1.0 + 6.0 * agent.rms.clamp(0.0, 1.0);
    let mouth = Rect::from_center_size(c + Vec2::new(0.0, 5.0), Vec2::new(8.0, open));
    painter.rect_filled(mouth, open / 2.0, eye);
    if matches!(agent.state, HelperState::Thinking) {
        for k in 0..3 {
            let a = t * 4.0 + k as f32 * std::f32::consts::TAU / 3.0;
            painter.circle_filled(c + Vec2::angled(a) * (r + 6.0), 2.0, accent);
        }
    }
    painter.text(
        c + Vec2::new(0.0, r + 4.0),
        Align2::CENTER_TOP,
        state_caption(agent, listening),
        egui::FontId::proportional(10.0),
        accent,
    );
}

fn state_caption(agent: &HelperAgent, listening: bool) -> &'static str {
    if listening {
        return "listening";
    }
    match agent.state {
        HelperState::Thinking => "thinking",
        HelperState::ConfirmingClick { .. } => "your call",
        HelperState::MovingToTarget { .. } | HelperState::Highlighting { .. } => "here",
        _ if agent.speaking => "speaking",
        _ => "",
    }
}

fn stt_error_text(code: &str) -> &'static str {
    match code {
        "no-consent" => "Switch on voice input first.",
        "unsupported" => "This browser has no speech recognition; type instead.",
        "not-allowed" | "service-not-allowed" => "The microphone is blocked for this page.",
        "no-speech" => "Didn't hear anything. Press Talk and try again.",
        "network" => "The browser's speech service could not be reached.",
        "audio-capture" => "No microphone was found.",
        _ => "Voice input stopped. Press Talk to try again.",
    }
}

/// The part of a reply worth saying aloud: prose only (no code, JSON or markup), at most
/// [`MAX_SPOKEN`] characters, cut at a sentence end where possible. None when nothing is left.
pub fn speakable(reply: &str) -> Option<String> {
    let mut out = String::new();
    let mut in_code = false;
    for line in reply.lines() {
        let l = line.trim();
        if l.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code
            || l.is_empty()
            || l.starts_with('{')
            || l.starts_with('[')
            || l.starts_with('<')
            || l.starts_with('|')
        {
            continue;
        }
        let l = l
            .trim_start_matches(|c: char| c == '#' || c == '>' || c == '-' || c == '*' || c == ' ');
        let clean: String = l
            .chars()
            .filter(|c| !matches!(c, '*' | '`' | '_' | '#'))
            .collect();
        if clean.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(clean.trim());
        if out.chars().count() >= MAX_SPOKEN {
            break;
        }
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > MAX_SPOKEN {
        let cut: String = out.chars().take(MAX_SPOKEN).collect();
        let end = cut.rfind(['.', '!', '?']).filter(|&i| i > MAX_SPOKEN / 3);
        out = match end {
            Some(i) => cut[..=i].to_owned(),
            None => format!("{}…", cut.trim_end()),
        };
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Log {
        spoken: Vec<String>,
        stops: usize,
        listens: usize,
        stop_listening: usize,
        results: Vec<(u32, String)>,
        targets: Vec<String>,
        polls: Vec<String>,
        consent: bool,
    }

    struct FakeVoice(Rc<RefCell<Log>>);

    impl VoiceIo for FakeVoice {
        fn speak(&mut self, t: &str) {
            self.0.borrow_mut().spoken.push(t.into());
        }
        fn stop(&mut self) {
            self.0.borrow_mut().stops += 1;
        }
        fn listen(&mut self) -> bool {
            let mut l = self.0.borrow_mut();
            l.listens += 1;
            l.consent
        }
        fn stop_listening(&mut self) {
            self.0.borrow_mut().stop_listening += 1;
        }
        fn poll(&mut self) -> String {
            let mut l = self.0.borrow_mut();
            if l.polls.is_empty() {
                String::new()
            } else {
                l.polls.remove(0)
            }
        }
        fn click_result(&mut self, id: u32, o: &str) {
            self.0.borrow_mut().results.push((id, o.into()));
        }
        fn set_targets(&mut self, j: &str) {
            self.0.borrow_mut().targets.push(j.into());
        }
        fn stt_supported(&self) -> bool {
            true
        }
        fn stt_consent(&self) -> bool {
            self.0.borrow().consent
        }
        fn set_stt_consent(&mut self, on: bool) -> bool {
            self.0.borrow_mut().consent = on;
            on
        }
    }

    fn ui_with_log() -> (HelperUi, Rc<RefCell<Log>>) {
        let log = Rc::new(RefCell::new(Log {
            consent: true,
            ..Default::default()
        }));
        (HelperUi::new(Box::new(FakeVoice(log.clone()))), log)
    }

    fn send_rect() -> Rect {
        Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(60.0, 24.0))
    }

    /// Run frames with the send button on screen until the agent is confirming (or 300 frames).
    fn frames_with_send(h: &mut HelperUi, n: usize) -> Vec<HelperAction> {
        let mut all = Vec::new();
        for _ in 0..n {
            all.extend(h.begin_frame(1.0 / 60.0, 0.0));
            h.target("send", "Send", send_rect());
        }
        all
    }

    fn poll(log: &Rc<RefCell<Log>>, json: &str) {
        log.borrow_mut().polls.push(json.into());
    }

    #[test]
    fn a_voice_turn_submits_the_transcript_and_speaks_the_reply() {
        let (mut h, log) = ui_with_log();
        h.talk();
        assert_eq!(log.borrow().listens, 1);
        assert!(h.listening());
        poll(
            &log,
            r#"{"rms":0,"listening":false,"events":[{"t":"transcript","text":"what is pocagi"}]}"#,
        );
        let acts = h.begin_frame(0.016, 0.0);
        assert_eq!(acts, vec![HelperAction::Submit("what is pocagi".into())]);
        assert!(!h.listening());
        h.llm_started();
        assert!(matches!(h.agent.state, HelperState::Thinking));
        h.llm_finished("Pocagi runs **models** in your browser.\n```json\n{\"a\":1}\n```");
        assert_eq!(
            log.borrow().spoken,
            vec!["Pocagi runs models in your browser.".to_owned()]
        );
        assert!(h.agent.speaking);
        poll(&log, r#"{"rms":0.7,"events":[]}"#);
        h.begin_frame(0.016, 0.0);
        assert!((h.agent.rms - 0.7).abs() < 1e-6);
        poll(&log, r#"{"rms":0,"events":[{"t":"done"}]}"#);
        h.begin_frame(0.016, 0.0);
        assert!(!h.agent.speaking);
        assert!(matches!(h.agent.state, HelperState::Idle));
    }

    #[test]
    fn a_typed_turn_is_never_spoken() {
        let (mut h, log) = ui_with_log();
        h.llm_started();
        h.llm_finished("A typed answer.");
        assert!(log.borrow().spoken.is_empty());
        assert!(matches!(h.agent.state, HelperState::Idle));
    }

    #[test]
    fn talk_while_speaking_barges_in_and_talk_again_stops_listening() {
        let (mut h, log) = ui_with_log();
        h.agent.speaking = true;
        h.talk();
        assert_eq!(log.borrow().stops, 1, "speech stopped");
        assert!(h.listening());
        h.talk();
        assert_eq!(log.borrow().stop_listening, 1);
    }

    #[test]
    fn speech_the_page_started_can_be_interrupted_too() {
        let (mut h, log) = ui_with_log();
        poll(&log, r#"{"rms":0.5,"speaking":true,"events":[]}"#);
        h.begin_frame(0.016, 0.0);
        assert!(h.speaking());
        assert!(
            (h.agent.rms - 0.5).abs() < 1e-6,
            "the mouth follows page speech"
        );
        h.talk();
        assert_eq!(log.borrow().stops, 1);
        assert!(h.listening());
    }

    #[test]
    fn the_mascot_follows_the_helper_state() {
        use crate::apps::mascot::Mode;
        let (mut h, log) = ui_with_log();
        assert_eq!(h.mascot_mode(), Mode::Idle);
        h.talk();
        assert_eq!(h.mascot_mode(), Mode::Listening);
        poll(&log, r#"{"events":[{"t":"transcript","text":"hi"}]}"#);
        h.begin_frame(0.016, 0.0);
        h.llm_started();
        assert_eq!(h.mascot_mode(), Mode::Thinking);
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":1,"target":"send","op":"highlight"}]}"#,
        );
        frames_with_send(&mut h, 2);
        assert_eq!(h.mascot_mode(), Mode::Pointing);
        poll(&log, r#"{"rms":0.8,"speaking":true,"events":[]}"#);
        frames_with_send(&mut h, 1);
        let pose = h.mascot_pose(1.0, None);
        assert!(pose.mouth > 0.7, "speech opens the mouth while pointing");
        assert!(
            pose.yaw.abs() > 0.0 || pose.pitch.abs() > 0.0,
            "tilts toward the target"
        );
    }

    #[test]
    fn a_refused_microphone_leaves_a_notice_and_goes_idle() {
        let (mut h, log) = ui_with_log();
        log.borrow_mut().consent = false;
        h.talk();
        assert!(!h.listening());
        poll(
            &log,
            r#"{"events":[{"t":"stt_error","code":"no-consent"}]}"#,
        );
        assert!(h.begin_frame(0.016, 5.0).is_empty());
        assert_eq!(
            h.notice.as_ref().map(|n| n.0.as_str()),
            Some("Switch on voice input first.")
        );
        assert!(matches!(h.agent.state, HelperState::Idle));
    }

    #[test]
    fn a_click_step_needs_click_it_and_reports_clicked() {
        let (mut h, log) = ui_with_log();
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":7,"target":"send","op":"click","say":"Press send?"}]}"#,
        );
        let acts = frames_with_send(&mut h, 120);
        assert!(acts.is_empty(), "no trigger without approval: {acts:?}");
        assert!(matches!(h.agent.state, HelperState::ConfirmingClick { .. }));
        assert_eq!(log.borrow().spoken, vec!["Press send?".to_owned()]);
        assert!(log.borrow().results.is_empty());
        h.approve_click();
        assert_eq!(log.borrow().results, vec![(7, "clicked".to_owned())]);
        let acts = h.begin_frame(0.016, 0.0);
        assert_eq!(acts, vec![HelperAction::Trigger("send".into())]);
    }

    #[test]
    fn cancel_reports_cancelled_and_triggers_nothing() {
        let (mut h, log) = ui_with_log();
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":3,"target":"send","op":"click"}]}"#,
        );
        frames_with_send(&mut h, 120);
        h.cancel();
        assert_eq!(log.borrow().results, vec![(3, "cancelled".to_owned())]);
        assert!(h.begin_frame(0.016, 0.0).is_empty());
    }

    #[test]
    fn a_target_that_leaves_the_screen_reports_gone_and_is_never_clicked() {
        let (mut h, log) = ui_with_log();
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":4,"target":"send","op":"click"}]}"#,
        );
        frames_with_send(&mut h, 120);
        // next frame the send button is not registered
        h.begin_frame(0.016, 0.0);
        h.begin_frame(0.016, 0.0);
        h.approve_click();
        assert_eq!(log.borrow().results, vec![(4, "gone".to_owned())]);
        assert!(h.begin_frame(0.016, 0.0).is_empty());
    }

    #[test]
    fn a_new_step_cancels_the_click_still_waiting() {
        let (mut h, log) = ui_with_log();
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":1,"target":"send","op":"click"}]}"#,
        );
        frames_with_send(&mut h, 10);
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":2,"target":"send","op":"highlight"}]}"#,
        );
        frames_with_send(&mut h, 2);
        assert_eq!(log.borrow().results, vec![(1, "cancelled".to_owned())]);
        assert!(matches!(
            h.agent.state,
            HelperState::MovingToTarget { .. } | HelperState::Highlighting { .. }
        ));
    }

    #[test]
    fn rms_moves_while_pointing_not_only_while_answering() {
        let (mut h, log) = ui_with_log();
        poll(
            &log,
            r#"{"events":[{"t":"guide","id":1,"target":"send","op":"highlight","say":"Here it is"}]}"#,
        );
        frames_with_send(&mut h, 1);
        poll(&log, r#"{"rms":0.4,"events":[]}"#);
        frames_with_send(&mut h, 1);
        assert!((h.agent.rms - 0.4).abs() < 1e-6);
    }

    #[test]
    fn bad_or_unknown_bridge_input_is_ignored() {
        let (mut h, log) = ui_with_log();
        poll(&log, "not json");
        poll(&log, r#"{"events":[{"t":"future-thing","x":1}]}"#);
        assert!(h.begin_frame(0.016, 0.0).is_empty());
        assert!(h.begin_frame(0.016, 0.0).is_empty());
        assert!(matches!(h.agent.state, HelperState::Idle));
    }

    #[test]
    fn targets_are_published_only_when_they_change() {
        let (mut h, log) = ui_with_log();
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let _ = ctx.run_ui(Default::default(), |ui| {
                h.begin_frame(0.016, 0.0);
                h.target("talk", "Talk", send_rect());
                h.target("send", "Send", send_rect());
                h.end_frame(ui.ctx());
            });
        }
        assert_eq!(
            log.borrow().targets,
            vec![r#"[{"id":"send","label":"Send"},{"id":"talk","label":"Talk"}]"#.to_owned()]
        );
    }

    #[test]
    fn target_ids_include_widgets_from_the_last_full_frame() {
        let (mut h, _log) = ui_with_log();
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| {
            h.begin_frame(0.016, 0.0);
            h.target("send", "Send", send_rect());
            h.target("talk", "Talk", send_rect());
            h.end_frame(ui.ctx());
        });
        h.begin_frame(0.016, 0.0);
        h.target("send", "Send", send_rect());
        // A turn starting here, before Talk registers again, still knows about Talk.
        assert_eq!(h.target_ids(), vec!["send".to_owned(), "talk".to_owned()]);
    }

    #[test]
    fn speakable_keeps_prose_and_drops_code_json_and_markup() {
        assert_eq!(speakable("```\ncode\n```\n{\"a\":1}\n<div>x</div>"), None);
        assert_eq!(
            speakable("# Title\n- one *thing*\n- two"),
            Some("Title one thing two".into())
        );
        let long = "This is a sentence. ".repeat(40);
        let s = speakable(&long).unwrap();
        assert!(s.chars().count() <= MAX_SPOKEN && s.ends_with('.'), "{s}");
        let run_on = "word ".repeat(200);
        assert!(speakable(&run_on).unwrap().ends_with('…'));
    }
}
