use super::SessionId;

/// One chat session rendered as a floating window.
///
/// Sessions are created at runtime, so they cannot be `Box<dyn Demo>`:
/// `Demo::name()` returns `&'static str` and is used as a `BTreeSet<String>`
/// key. The window id is derived from the session id instead.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct SessionWindow {
    pub id: SessionId,
    pub title: String,
    pub open: bool,
}

impl SessionWindow {
    pub fn new(id: SessionId) -> Self {
        Self {
            id,
            title: format!("Session {id}"),
            open: true,
        }
    }

    pub fn egui_id(&self) -> egui::Id {
        egui::Id::new(("pocagi_session", self.id))
    }

    pub fn show(&mut self, ctx: &egui::Context, add_contents: impl FnOnce(&mut egui::Ui)) {
        let mut open = self.open;
        egui::Window::new(&self.title)
            .id(self.egui_id())
            .open(&mut open)
            .resizable(true)
            .collapsible(true)
            .default_width(360.0)
            .show(ctx, |ui| add_contents(ui));
        self.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_distinct_per_session() {
        let a = SessionWindow::new(1);
        let b = SessionWindow::new(2);
        assert_eq!(
            a.egui_id(),
            SessionWindow::new(1).egui_id(),
            "id must be stable across frames"
        );
        assert_ne!(
            a.egui_id(),
            b.egui_id(),
            "two sessions must not share a window id"
        );
    }

    #[test]
    fn sessions_are_titled_and_open_by_default() {
        let w = SessionWindow::new(3);
        assert_eq!(w.title, "Session 3");
        assert!(w.open);
    }

    #[test]
    fn two_session_windows_render_with_their_contents() {
        let mut a = SessionWindow::new(1);
        let mut b = SessionWindow::new(2);

        let mut harness = egui_kittest::Harness::new_ui(move |ui| {
            let ctx = ui.ctx().clone();
            a.show(&ctx, |ui| {
                ui.label("first body");
            });
            b.show(&ctx, |ui| {
                ui.label("second body");
            });
        });

        harness.run();

        use egui_kittest::kittest::Queryable as _;
        harness.get_by_label("Session 1");
        harness.get_by_label("Session 2");
        harness.get_by_label("first body");
        harness.get_by_label("second body");
    }
}
