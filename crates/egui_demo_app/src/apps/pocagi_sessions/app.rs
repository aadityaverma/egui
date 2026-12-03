//! The multi-session container: several chat windows on one screen.

use super::prompt::SYSTEM_PROMPT;
use super::session::{ChatSession, Role};
use super::widgets;
use crate::apps::llm::SessionId;

/// Holds every open generative-UI session and draws them as floating windows.
///
/// This is not registered in `WrapApp::apps_iter_mut`, because that iterator
/// also builds the tab bar: a second entry on `Anchor::Demo` would add a
/// duplicate tab button pointing at the same anchor. `show_selected_app`
/// renders it explicitly instead.
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct SessionsApp {
    pub sessions: Vec<ChatSession>,
    next_id: SessionId,
}

impl Default for SessionsApp {
    fn default() -> Self {
        Self {
            sessions: vec![ChatSession::new(1)],
            next_id: 2,
        }
    }
}

impl SessionsApp {
    /// Ids are never reused, so a closed and reopened session cannot inherit a
    /// stale window position or egui id.
    pub fn new_session(&mut self) -> SessionId {
        let id = self.next_id;
        self.next_id += 1;
        self.sessions.push(ChatSession::new(id));
        id
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("➕ New session").clicked() {
                self.new_session();
            }
            ui.label(format!("{} open", self.sessions.len()));
        });
        ui.separator();
        ui.label("Ask for a control — the reply renders as live widgets beside the tags that produced them.");

        let ctx = ui.ctx().clone();
        for session in &mut self.sessions {
            render_session(&ctx, session);
        }

        // A closed window ends its session; the transcript goes with it.
        self.sessions.retain(|s| s.window.open);
    }
}

/// Draws one session: the prompt that produced it, the transcript, and the
/// live widgets beside their source.
///
/// Rendering lives here rather than in `session.rs` so that module stays pure
/// state and logic, testable without egui.
fn render_session(ctx: &egui::Context, session: &mut ChatSession) {
    let mut window = session.window.clone();
    window.show(ctx, |ui| {
        // The other half of the pair: the instructions in, the tags out.
        // Read-only -- editing it is a separate feature.
        ui.collapsing("System prompt", |ui| {
            ui.add(egui::Label::new(egui::RichText::new(SYSTEM_PROMPT).monospace().small()).wrap());
        });

        egui::ScrollArea::vertical()
            .id_salt(("pocagi_transcript", session.id()))
            .max_height(320.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for msg in &mut session.messages {
                    let who = match msg.role {
                        Role::User => "you",
                        Role::Assistant => "model",
                        Role::System => "system",
                    };
                    if !msg.content.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.strong(who);
                            ui.label(&msg.content);
                        });
                    }
                    // Raw tag text never appears; only a waiting indicator.
                    if msg.pending {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("building UI…");
                        });
                    }
                    widgets::show_generated(ui, &mut msg.widgets);
                    ui.separator();
                }
            });

        ui.add(
            egui::TextEdit::multiline(&mut session.draft)
                .desired_rows(2)
                .hint_text("ask for a control"),
        );
        if !session.status.is_empty() {
            ui.weak(&session.status);
        }
    });
    session.window.open = window.open;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_with_one_session() {
        let app = SessionsApp::default();
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].id(), 1);
    }

    #[test]
    fn ids_are_never_reused_even_after_a_session_closes() {
        let mut app = SessionsApp::default();
        app.new_session();
        app.sessions.retain(|s| s.id() != 1);
        let fresh = app.new_session();
        assert_ne!(fresh, 1, "a closed id must not come back");
        let ids: Vec<_> = app.sessions.iter().map(|s| s.id()).collect();
        let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len(), "ids must stay distinct");
    }

    /// Runtime flags must not come back claiming work is in progress after a
    /// reload, and the transcript must actually survive.
    #[cfg(feature = "serde")]
    #[test]
    fn a_transcript_survives_a_round_trip() {
        use crate::apps::pocagi_sessions::dsl;
        use crate::apps::pocagi_sessions::widgets::WidgetInstance;

        let mut app = SessionsApp::default();
        let parsed =
            dsl::parse("Here you go.\n[slider label=\"Temperature\" min=0 max=1 value=0.7]");
        let (accepted, _) = dsl::validate_all(&parsed.tags);
        let mut msg = crate::apps::pocagi_sessions::session::ChatMessage::assistant_empty();
        msg.content = "Here you go.".to_owned();
        msg.widgets = accepted
            .into_iter()
            .map(WidgetInstance::from_accepted)
            .collect();
        app.sessions[0].messages.push(msg);
        app.sessions[0].draft = "unsent draft".to_owned();

        let json = serde_json::to_string(&app).expect("serializes");
        let back: SessionsApp = serde_json::from_str(&json).expect("deserializes");

        assert_eq!(back.sessions.len(), 1);
        assert_eq!(back.sessions[0].draft, "unsent draft");
        assert_eq!(back.sessions[0].messages.len(), 1);
        assert_eq!(back.sessions[0].messages[0].widgets.len(), 1);
        assert_eq!(
            back.sessions[0].messages[0].widgets[0].id, "temperature",
            "the generated widget and its value come back"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn a_reload_never_claims_a_generation_is_still_running() {
        let mut app = SessionsApp::default();
        app.sessions[0].streaming = Some("half a repl".to_owned());
        let json = serde_json::to_string(&app).unwrap();
        let back: SessionsApp = serde_json::from_str(&json).unwrap();
        assert!(
            back.sessions[0].streaming.is_none(),
            "an interrupted stream must not resume as if still in flight"
        );
    }

    #[test]
    fn renders_its_session_windows() {
        let mut app = SessionsApp::default();
        let mut harness = egui_kittest::Harness::new_ui(move |ui| {
            app.ui(ui);
        });
        harness.run();

        use egui_kittest::kittest::Queryable as _;
        harness.get_by_label("Session 1");
        harness.get_by_label("➕ New session");
    }
}
