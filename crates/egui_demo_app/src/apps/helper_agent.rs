//! On-screen helper (B5): a host-testable state machine for the voice guide.
//!
//! Flow: Idle -> Listening -> Thinking -> MovingToTarget -> Highlighting | ConfirmingClick,
//! and Speaking for answers without a target. Events come in from voice, the LLM and the
//! user's buttons; `HelperCommand`s go out for the chat app and the voice worker to run.
//!
//! Safety rules (B-lanes design notes, fixes 1 and 2):
//! - Nothing is ever clicked automatically. A Click step always stops in `ConfirmingClick`
//!   and needs `ApproveClick`, the user pressing "Click it". There is no auto-click switch.
//! - Lip-sync amplitude (`rms`) is tracked apart from the state, so it also moves while the
//!   helper talks during guidance (MovingToTarget, Highlighting, ConfirmingClick).
//! - A target that is not (or no longer) registered is never triggered.

use std::collections::HashMap;

use egui::{Pos2, Rect, Vec2};

/// How long a highlight stays up, in seconds.
pub const HIGHLIGHT_SECS: f32 = 3.0;
/// How long the helper waits for a target to be registered before giving up, in seconds.
pub const TARGET_WAIT_SECS: f32 = 2.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuideOp {
    Highlight,
    Click,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuideStep {
    pub target: String,
    pub op: GuideOp,
    pub say: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HelperState {
    Idle,
    Listening,
    Thinking,
    MovingToTarget { step: GuideStep, waited: f32 },
    Highlighting { step: GuideStep, elapsed: f32 },
    ConfirmingClick { step: GuideStep },
    Speaking { text: String },
}

#[derive(Clone, Debug)]
pub enum HelperEvent {
    PushToTalkPressed,
    TranscriptReady(String),
    LlmStarted,
    GuideReceived(GuideStep),
    LlmFinishedWithoutGuide { say: Option<String> },
    /// The user pressed "Click it" while the helper was confirming a click.
    ApproveClick,
    Cancel,
    TtsAmplitude(f32),
    TtsFinished,
}

/// Side effects for the chat app and the voice worker to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperCommand {
    StartStt,
    SubmitUserPrompt(String),
    TriggerTarget(String),
    Speak(String),
    StopTts,
}

pub struct HelperAgent {
    pub state: HelperState,
    pub pos: Pos2,
    pub home_pos: Pos2,
    /// Smoothed speech amplitude in 0..=1, whatever the state (fix 2).
    pub rms: f32,
    /// Whether speech is playing (from `Speak` until `TtsFinished` / `StopTts`).
    pub speaking: bool,
    pub targets: HashMap<String, Rect>,
}

impl HelperAgent {
    pub fn new(home_pos: Pos2) -> Self {
        Self {
            state: HelperState::Idle,
            pos: home_pos,
            home_pos,
            rms: 0.0,
            speaking: false,
            targets: HashMap::new(),
        }
    }

    /// Call each frame from widgets/windows to register clickable bounds.
    pub fn register_target(&mut self, id: impl Into<String>, rect: Rect) {
        self.targets.insert(id.into(), rect);
    }

    /// Forget a target (a window closed); a pending click on it can no longer fire.
    pub fn unregister_target(&mut self, id: &str) {
        self.targets.remove(id);
    }

    fn speak(&mut self, text: String, cmds: &mut Vec<HelperCommand>) {
        self.speaking = true;
        cmds.push(HelperCommand::Speak(text));
    }

    fn stop_speech(&mut self, cmds: &mut Vec<HelperCommand>) {
        self.speaking = false;
        self.rms = 0.0;
        cmds.push(HelperCommand::StopTts);
    }

    /// Handle discrete events from voice, LLM, or user buttons.
    pub fn on_event(&mut self, ev: HelperEvent) -> Vec<HelperCommand> {
        let mut cmds = Vec::new();
        match ev {
            HelperEvent::Cancel => {
                self.state = HelperState::Idle;
                self.stop_speech(&mut cmds);
            }
            HelperEvent::PushToTalkPressed => {
                // Barge-in: stop talking, start listening.
                self.state = HelperState::Listening;
                self.stop_speech(&mut cmds);
                cmds.push(HelperCommand::StartStt);
            }
            HelperEvent::TranscriptReady(text) => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    self.state = HelperState::Idle;
                } else {
                    self.state = HelperState::Thinking;
                    cmds.push(HelperCommand::SubmitUserPrompt(text));
                }
            }
            HelperEvent::LlmStarted => {
                self.state = HelperState::Thinking;
            }
            HelperEvent::GuideReceived(step) => {
                if let Some(say) = step.say.clone() {
                    self.speak(say, &mut cmds);
                }
                self.state = HelperState::MovingToTarget { step, waited: 0.0 };
            }
            HelperEvent::LlmFinishedWithoutGuide { say } => {
                if let Some(text) = say.filter(|t| !t.trim().is_empty()) {
                    self.speak(text.clone(), &mut cmds);
                    self.state = HelperState::Speaking { text };
                } else {
                    self.state = HelperState::Idle;
                }
            }
            HelperEvent::ApproveClick => {
                if let HelperState::ConfirmingClick { step } = &self.state {
                    // Only a target that is still on screen can be clicked.
                    if self.targets.contains_key(&step.target) {
                        cmds.push(HelperCommand::TriggerTarget(step.target.clone()));
                    }
                    self.state = HelperState::Idle;
                }
            }
            HelperEvent::TtsAmplitude(rms) => {
                // Fix 2: amplitude is kept in every state, not only in Speaking.
                if self.speaking && rms.is_finite() {
                    self.rms = rms.clamp(0.0, 1.0);
                }
            }
            HelperEvent::TtsFinished => {
                self.speaking = false;
                self.rms = 0.0;
                if matches!(self.state, HelperState::Speaking { .. }) {
                    self.state = HelperState::Idle;
                }
            }
        }
        cmds
    }

    /// Call once per frame with `dt` seconds to animate and advance timed states.
    /// It never returns `TriggerTarget`: clicks come only from `ApproveClick`.
    pub fn tick(&mut self, dt: f32) -> Vec<HelperCommand> {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let goal = self.goal_pos();
        let alpha = (dt * 8.0).clamp(0.0, 1.0);
        self.pos = self.pos.lerp(goal, alpha);

        match self.state.clone() {
            HelperState::MovingToTarget { step, waited } => {
                if !self.targets.contains_key(&step.target) {
                    // The target is not on screen (yet): wait a little, then give up.
                    if waited + dt >= TARGET_WAIT_SECS {
                        self.state = HelperState::Idle;
                    } else {
                        self.state = HelperState::MovingToTarget { step, waited: waited + dt };
                    }
                } else if self.pos.distance(goal) < 12.0 {
                    self.state = match step.op {
                        GuideOp::Highlight => HelperState::Highlighting { step, elapsed: 0.0 },
                        // Fix 1: always confirm; nothing is clicked automatically.
                        GuideOp::Click => HelperState::ConfirmingClick { step },
                    };
                }
            }
            HelperState::Highlighting { step, elapsed } => {
                if elapsed + dt >= HIGHLIGHT_SECS || !self.targets.contains_key(&step.target) {
                    self.state = HelperState::Idle;
                } else {
                    self.state = HelperState::Highlighting { step, elapsed: elapsed + dt };
                }
            }
            HelperState::ConfirmingClick { step } => {
                if !self.targets.contains_key(&step.target) {
                    self.state = HelperState::Idle;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// The rect to spotlight on `Order::Foreground`, if any.
    pub fn active_highlight(&self) -> Option<Rect> {
        let target = match &self.state {
            HelperState::MovingToTarget { step, .. }
            | HelperState::Highlighting { step, .. }
            | HelperState::ConfirmingClick { step } => &step.target,
            _ => return None,
        };
        self.targets.get(target).copied()
    }

    fn goal_pos(&self) -> Pos2 {
        if let Some(rect) = self.active_highlight() {
            // Park beside the top-right corner of the target widget.
            rect.right_top() + Vec2::new(24.0, -16.0)
        } else {
            self.home_pos
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_with(id: &str) -> HelperAgent {
        let mut a = HelperAgent::new(Pos2::new(0.0, 0.0));
        a.register_target(id, Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(40.0, 20.0)));
        a
    }

    fn step(target: &str, op: GuideOp, say: Option<&str>) -> GuideStep {
        GuideStep { target: target.into(), op, say: say.map(Into::into) }
    }

    fn arrive(a: &mut HelperAgent) -> Vec<HelperCommand> {
        let mut all = Vec::new();
        for _ in 0..200 {
            all.extend(a.tick(0.05));
        }
        all
    }

    #[test]
    fn a_click_step_always_waits_for_approval_and_never_clicks_from_tick() {
        let mut a = agent_with("send");
        a.on_event(HelperEvent::GuideReceived(step("send", GuideOp::Click, None)));
        let from_tick = arrive(&mut a);
        assert!(from_tick.is_empty(), "tick never triggers a click");
        assert!(matches!(a.state, HelperState::ConfirmingClick { .. }));
        let cmds = a.on_event(HelperEvent::ApproveClick);
        assert_eq!(cmds, vec![HelperCommand::TriggerTarget("send".into())]);
        assert_eq!(a.state, HelperState::Idle);
    }

    #[test]
    fn approve_outside_confirming_does_nothing() {
        let mut a = agent_with("send");
        assert!(a.on_event(HelperEvent::ApproveClick).is_empty());
        a.on_event(HelperEvent::GuideReceived(step("send", GuideOp::Click, None)));
        // still moving: approval before arrival must not click
        assert!(a.on_event(HelperEvent::ApproveClick).is_empty());
    }

    #[test]
    fn a_target_that_disappears_is_never_clicked() {
        let mut a = agent_with("send");
        a.on_event(HelperEvent::GuideReceived(step("send", GuideOp::Click, None)));
        arrive(&mut a);
        a.unregister_target("send");
        assert!(a.on_event(HelperEvent::ApproveClick).is_empty());
        assert_eq!(a.state, HelperState::Idle);
    }

    #[test]
    fn an_unknown_target_gives_up_after_the_wait() {
        let mut a = HelperAgent::new(Pos2::ZERO);
        a.on_event(HelperEvent::GuideReceived(step("nowhere", GuideOp::Highlight, None)));
        a.tick(TARGET_WAIT_SECS / 2.0);
        assert!(matches!(a.state, HelperState::MovingToTarget { .. }));
        a.tick(TARGET_WAIT_SECS);
        assert_eq!(a.state, HelperState::Idle);
        assert!(a.active_highlight().is_none());
    }

    #[test]
    fn rms_moves_while_guiding_not_only_in_speaking() {
        let mut a = agent_with("menu");
        let cmds = a.on_event(HelperEvent::GuideReceived(step("menu", GuideOp::Highlight, Some("Here is the menu"))));
        assert_eq!(cmds, vec![HelperCommand::Speak("Here is the menu".into())]);
        assert!(matches!(a.state, HelperState::MovingToTarget { .. }));
        a.on_event(HelperEvent::TtsAmplitude(0.6));
        assert!((a.rms - 0.6).abs() < 1e-6, "lip-sync follows speech during guidance");
        a.on_event(HelperEvent::TtsFinished);
        assert_eq!(a.rms, 0.0);
        assert!(matches!(a.state, HelperState::MovingToTarget { .. }), "speech ending doesn't end guidance");
    }

    #[test]
    fn rms_is_clamped_ignores_nan_and_is_zero_when_silent() {
        let mut a = HelperAgent::new(Pos2::ZERO);
        a.on_event(HelperEvent::TtsAmplitude(0.9));
        assert_eq!(a.rms, 0.0, "no speech, no mouth movement");
        a.on_event(HelperEvent::LlmFinishedWithoutGuide { say: Some("hi".into()) });
        a.on_event(HelperEvent::TtsAmplitude(7.0));
        assert_eq!(a.rms, 1.0);
        a.on_event(HelperEvent::TtsAmplitude(f32::NAN));
        assert_eq!(a.rms, 1.0);
        a.on_event(HelperEvent::TtsAmplitude(-1.0));
        assert_eq!(a.rms, 0.0);
    }

    #[test]
    fn push_to_talk_barges_in() {
        let mut a = HelperAgent::new(Pos2::ZERO);
        a.on_event(HelperEvent::LlmFinishedWithoutGuide { say: Some("long answer".into()) });
        a.on_event(HelperEvent::TtsAmplitude(0.5));
        let cmds = a.on_event(HelperEvent::PushToTalkPressed);
        assert_eq!(cmds, vec![HelperCommand::StopTts, HelperCommand::StartStt]);
        assert_eq!(a.state, HelperState::Listening);
        assert_eq!(a.rms, 0.0);
        assert!(!a.speaking);
    }

    #[test]
    fn empty_transcript_and_empty_answer_go_idle() {
        let mut a = HelperAgent::new(Pos2::ZERO);
        a.on_event(HelperEvent::PushToTalkPressed);
        assert!(a.on_event(HelperEvent::TranscriptReady("   ".into())).is_empty());
        assert_eq!(a.state, HelperState::Idle);
        assert!(a.on_event(HelperEvent::LlmFinishedWithoutGuide { say: Some(" ".into()) }).is_empty());
        assert_eq!(a.state, HelperState::Idle);
    }

    #[test]
    fn highlight_ends_after_its_time_and_the_helper_goes_home() {
        let mut a = agent_with("menu");
        a.on_event(HelperEvent::GuideReceived(step("menu", GuideOp::Highlight, None)));
        for _ in 0..40 {
            a.tick(0.05);
        }
        assert!(matches!(a.state, HelperState::Highlighting { .. }));
        assert!(a.active_highlight().is_some());
        a.tick(HIGHLIGHT_SECS);
        assert_eq!(a.state, HelperState::Idle);
        for _ in 0..200 {
            a.tick(0.05);
        }
        assert!(a.pos.distance(a.home_pos) < 1.0);
    }

    #[test]
    fn bad_dt_does_not_poison_position() {
        let mut a = agent_with("menu");
        a.tick(f32::NAN);
        a.tick(-5.0);
        assert!(a.pos.x.is_finite() && a.pos.y.is_finite());
    }

    #[test]
    fn cancel_stops_everything() {
        let mut a = agent_with("send");
        a.on_event(HelperEvent::GuideReceived(step("send", GuideOp::Click, Some("I'll point at it"))));
        arrive(&mut a);
        let cmds = a.on_event(HelperEvent::Cancel);
        assert_eq!(cmds, vec![HelperCommand::StopTts]);
        assert_eq!(a.state, HelperState::Idle);
        assert!(a.on_event(HelperEvent::ApproveClick).is_empty());
    }
}
