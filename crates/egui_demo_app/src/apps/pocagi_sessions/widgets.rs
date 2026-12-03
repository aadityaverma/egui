//! Rendering generated widgets beside the source that produced them.
//!
//! The left column is exactly what the model emitted; the right column is that
//! spec executing. Nothing here is a mock-up -- the widget is live, and its
//! value feeds back into the next turn. With the model only ~60 % reliable,
//! seeing the source next to the result is the fastest way to understand why a
//! widget came out wrong.

use super::dsl::{Accepted, WidgetSpec};

/// Live value of one generated widget. Owned by the message, so scrolling back
/// shows earlier UI with the values you left in it.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum WidgetState {
    Num(f32),
    Bool(bool),
    Text(String),
    Color([u8; 3]),
    Choice(String),
    /// Buttons carry no value; the flag is consumed by the caller each frame.
    Pressed(bool),
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct WidgetInstance {
    pub id: String,
    pub spec: WidgetSpec,
    pub state: WidgetState,
    /// User-controlled. The model never sets this: at 8-30 s per reply a
    /// model-marked "live" widget would stall the session on every drag.
    pub live: bool,
    pub source: String,
}

impl WidgetInstance {
    pub fn from_accepted(accepted: Accepted) -> Self {
        let state = match &accepted.spec {
            WidgetSpec::Slider { value, .. } | WidgetSpec::Progress { value, .. } => {
                WidgetState::Num(*value)
            }
            WidgetSpec::Checkbox { value, .. } => WidgetState::Bool(*value),
            WidgetSpec::Button { .. } => WidgetState::Pressed(false),
            WidgetSpec::Text { value, .. } => WidgetState::Text(value.clone()),
            WidgetSpec::Color { rgb, .. } => WidgetState::Color(*rgb),
            WidgetSpec::Combo { value, .. } => WidgetState::Choice(value.clone()),
        };
        Self {
            id: accepted.id,
            spec: accepted.spec,
            state,
            live: false,
            source: accepted.source,
        }
    }

    /// How this widget reads in the state block sent back to the model.
    pub fn state_line(&self) -> String {
        let value = match &self.state {
            WidgetState::Num(v) => format!("{v:.2}"),
            WidgetState::Bool(v) => v.to_string(),
            WidgetState::Text(v) => v.clone(),
            WidgetState::Color([r, g, b]) => format!("#{r:02X}{g:02X}{b:02X}"),
            WidgetState::Choice(v) => v.clone(),
            WidgetState::Pressed(_) => return format!("- {} (button)", self.id),
        };
        format!("- {} ({}) = {value}", self.id, self.spec.type_name())
    }
}

/// Colour carries the widget type rather than decorating it, reusing the
/// flow-graph convention (`docs/flows/COLOR-SEMANTICS.md`). The DSL is not Rust,
/// so Rust syntax highlighting would actively mislabel it.
fn type_color(spec: &WidgetSpec) -> egui::Color32 {
    match spec {
        WidgetSpec::Slider { .. } => egui::Color32::from_rgb(0x3B, 0x82, 0xF6),
        WidgetSpec::Checkbox { .. } => egui::Color32::from_rgb(0x2E, 0xA0, 0x43),
        WidgetSpec::Button { .. } => egui::Color32::from_rgb(0xB5, 0x4D, 0x00),
        WidgetSpec::Text { .. } => egui::Color32::from_rgb(0x8B, 0x5C, 0xF6),
        WidgetSpec::Color { .. } => egui::Color32::from_rgb(0xDB, 0x27, 0x77),
        WidgetSpec::Combo { .. } => egui::Color32::from_rgb(0x0E, 0x94, 0x88),
        WidgetSpec::Progress { .. } => egui::Color32::from_rgb(0x6B, 0x72, 0x80),
    }
}

/// The emitted tag, monospaced and tinted by widget type.
fn show_source(ui: &mut egui::Ui, w: &WidgetInstance) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.label(
            egui::RichText::new(&w.source)
                .monospace()
                .size(11.0)
                .color(type_color(&w.spec)),
        );
    });
}

/// What the user did to a widget this frame. `Pressed` and `Changed` are
/// distinct because a button press always re-prompts, while a value change only
/// re-prompts when the user pinned it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interaction {
    None,
    Changed,
    Pressed,
}

/// Render one live widget. Returns what the user did to it.
pub fn render_widget(ui: &mut egui::Ui, w: &mut WidgetInstance) -> Interaction {
    let mut interaction = Interaction::None;

    match (&w.spec, &mut w.state) {
        (WidgetSpec::Slider { min, max, .. }, WidgetState::Num(v)) => {
            if ui
                .add(egui::Slider::new(v, *min..=*max).text(w.spec.label()))
                .changed()
            {
                interaction = Interaction::Changed;
            }
        }
        (WidgetSpec::Checkbox { .. }, WidgetState::Bool(v)) => {
            if ui.checkbox(v, w.spec.label()).changed() {
                interaction = Interaction::Changed;
            }
        }
        (WidgetSpec::Button { .. }, WidgetState::Pressed(pressed)) => {
            if ui.button(w.spec.label()).clicked() {
                *pressed = true;
                interaction = Interaction::Pressed;
            }
        }
        (WidgetSpec::Text { .. }, WidgetState::Text(v)) => {
            ui.horizontal(|ui| {
                ui.label(w.spec.label());
                if ui.text_edit_singleline(v).changed() {
                    interaction = Interaction::Changed;
                }
            });
        }
        (WidgetSpec::Color { .. }, WidgetState::Color(rgb)) => {
            ui.horizontal(|ui| {
                ui.label(w.spec.label());
                if ui.color_edit_button_srgb(rgb).changed() {
                    interaction = Interaction::Changed;
                }
            });
        }
        (WidgetSpec::Combo { options, .. }, WidgetState::Choice(chosen)) => {
            ui.horizontal(|ui| {
                ui.label(w.spec.label());
                egui::ComboBox::from_id_salt(("pocagi_combo", &w.id))
                    .selected_text(chosen.as_str())
                    .show_ui(ui, |ui| {
                        for option in options {
                            if ui.selectable_label(chosen == option, option).clicked() {
                                *chosen = option.clone();
                                interaction = Interaction::Changed;
                            }
                        }
                    });
            });
        }
        (WidgetSpec::Progress { .. }, WidgetState::Num(v)) => {
            ui.add(egui::ProgressBar::new(*v).text(w.spec.label()));
        }
        // Spec and state are built together in `from_accepted`, so a mismatch is
        // a bug here rather than bad model output. Say so instead of rendering
        // nothing at all.
        (spec, state) => {
            ui.colored_label(
                egui::Color32::from_rgb(0xB5, 0x4D, 0x00),
                format!("internal: {} has {state:?}", spec.type_name()),
            );
        }
    }

    interaction
}

/// The two-column view: emitted source on the left, the live widget on the
/// right, striped, in the idiom the widget gallery already uses for code.
///
/// Returns the ids of widgets that should trigger a re-prompt: every pressed
/// button, and every *pinned* widget whose value changed.
pub fn show_generated(ui: &mut egui::Ui, widgets: &mut [WidgetInstance]) -> Vec<String> {
    let mut triggers = Vec::new();
    if widgets.is_empty() {
        return triggers;
    }

    egui::Grid::new(("pocagi_generated", widgets.as_ptr() as usize))
        .striped(true)
        .num_columns(3)
        .show(ui, |ui| {
            for w in widgets.iter_mut() {
                show_source(ui, w);

                let interaction = render_widget(ui, w);

                // Buttons are implicitly live; pinning does not apply to them.
                let pinnable = !matches!(w.spec, WidgetSpec::Button { .. });
                if pinnable {
                    let pin = ui
                        .selectable_label(w.live, "📌")
                        .on_hover_text("Pinned: changes re-prompt the model");
                    if pin.clicked() {
                        w.live = !w.live;
                    }
                } else {
                    ui.label("");
                }

                match interaction {
                    Interaction::Pressed => triggers.push(w.id.clone()),
                    Interaction::Changed if w.live => triggers.push(w.id.clone()),
                    _ => {}
                }

                ui.end_row();
            }
        });

    triggers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::pocagi_sessions::dsl;

    fn instance(src: &str) -> WidgetInstance {
        let tags = dsl::parse(src).tags;
        let (accepted, _) = dsl::validate_all(&tags);
        WidgetInstance::from_accepted(accepted.into_iter().next().expect("one widget"))
    }

    #[test]
    fn state_starts_from_the_generated_value() {
        let w = instance(r#"[slider label="Temperature" min=0 max=1 value=0.7]"#);
        assert_eq!(w.state, WidgetState::Num(0.7));
        assert!(!w.live, "the model must never pin a widget itself");
    }

    #[test]
    fn source_is_carried_through_for_the_left_column() {
        let src = r#"[checkbox label="Dark mode" value=true]"#;
        let w = instance(src);
        assert_eq!(w.source, src);
    }

    #[test]
    fn state_lines_read_back_to_the_model() {
        assert_eq!(
            instance(r#"[slider label="Temperature" min=0 max=1 value=0.72]"#).state_line(),
            "- temperature (slider) = 0.72"
        );
        assert_eq!(
            instance(r#"[checkbox label="Dark mode" value=true]"#).state_line(),
            "- dark_mode (checkbox) = true"
        );
        assert_eq!(
            instance(r#"[button label="Regenerate"]"#).state_line(),
            "- regenerate (button)",
            "a button has no value to report"
        );
    }

    #[test]
    fn colour_distinguishes_every_widget_type() {
        let srcs = [
            r#"[slider label="a" min=0 max=1]"#,
            r#"[checkbox label="b"]"#,
            r#"[button label="c"]"#,
            r#"[text label="d"]"#,
            r#"[color label="e"]"#,
            r#"[combo label="f" options="x,y"]"#,
            r#"[progress label="g" value=0.5]"#,
        ];
        let colors: Vec<egui::Color32> =
            srcs.iter().map(|s| type_color(&instance(s).spec)).collect();
        let mut unique = colors.clone();
        unique.sort_by_key(|c| c.to_array());
        unique.dedup();
        assert_eq!(
            unique.len(),
            srcs.len(),
            "colour carries the type, so two types must never share one"
        );
    }
}
