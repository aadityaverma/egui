use egui_demo_lib::{DemoWindows, is_mobile};

#[cfg(feature = "glow")]
use eframe::glow;

#[cfg(target_arch = "wasm32")]
use core::any::Any;

use crate::DemoApp;

#[cfg(feature = "easymark")]
#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
struct EasyMarkApp {
    editor: egui_demo_lib::easy_mark::EasyMarkEditor,
}

#[cfg(feature = "easymark")]
impl DemoApp for EasyMarkApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.editor.panels(ui);
    }
}

// ----------------------------------------------------------------------------

impl DemoApp for DemoWindows {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.ui(ui);
    }

    fn logic(&mut self, ctx: &egui::Context) {
        self.logic(ctx);
    }
}

// ----------------------------------------------------------------------------

#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct FractalClockApp {
    fractal_clock: crate::apps::FractalClock,
    pub mock_time: Option<f64>,
}

impl DemoApp for FractalClockApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Frame::dark_canvas(ui.style())
            .stroke(egui::Stroke::NONE)
            .corner_radius(0)
            .show(ui, |ui| {
                self.fractal_clock.ui(
                    ui,
                    self.mock_time
                        .or_else(|| Some(crate::seconds_since_midnight())),
                );
            });
    }
}

// ----------------------------------------------------------------------------

#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct ColorTestApp {
    color_test: egui_demo_lib::ColorTest,
}

impl DemoApp for ColorTestApp {
    fn demo_ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            if frame.is_web() {
                ui.label(
                        "NOTE: Some old browsers stuck on WebGL1 without sRGB support will not pass the color test.",
                    );
                ui.separator();
            }
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                self.color_test.ui(ui);
            });
        });
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub enum Anchor {
    /// pocagi.com's first screen: drop a spreadsheet, try a sample.
    #[default]
    Home,

    Demo,

    EasyMarkEditor,

    #[cfg(feature = "http")]
    Http,

    #[cfg(feature = "image_viewer")]
    ImageViewer,

    Clock,

    #[cfg(any(feature = "glow", feature = "wgpu"))]
    Custom3d,

    P2pChat,

    /// The LLM chat with its Documents panel (the Home tab hands files to it).
    LlmChat,

    /// Cross-browser swarm: several chat sessions plus the peers and task tree.
    Swarm,

    /// Aditya's CV; adityav.dev lands here (see `apps::cv_app::host_lands_on_cv`).
    Cv,

    Flows,

    /// Rendering test
    Rendering,
}

impl Anchor {
    fn all() -> Vec<Self> {
        vec![
            Self::Home,
            Self::Demo,
            Self::EasyMarkEditor,
            #[cfg(feature = "http")]
            Self::Http,
            Self::Clock,
            #[cfg(any(feature = "glow", feature = "wgpu"))]
            Self::Custom3d,
            Self::LlmChat,
            Self::P2pChat,
            Self::Swarm,
            Self::Cv,
            Self::Flows,
            Self::Rendering,
        ]
    }

    /// Tabs always visible in the top bar; every other tab sits under "Demos".
    fn is_primary(self) -> bool {
        matches!(self, Self::Home | Self::LlmChat | Self::Swarm)
    }

    #[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
    fn from_str_case_insensitive(anchor: &str) -> Option<Self> {
        let anchor = anchor.to_lowercase();
        Self::all().into_iter().find(|x| x.to_string() == anchor)
    }
}

impl std::fmt::Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut name = format!("{self:?}");
        name.make_ascii_lowercase();
        f.write_str(&name)
    }
}

/// Minimal global access without `eval`: reads/writes `window.<name>` through
/// `js_sys::Reflect`, which works where eval may be restricted.
#[cfg(target_arch = "wasm32")]
fn js_target() -> wasm_bindgen::JsValue {
    web_sys::window()
        .map(|win| wasm_bindgen::JsValue::from(win))
        .unwrap_or_else(|| wasm_bindgen::JsValue::from(js_sys::global()))
}

#[cfg(target_arch = "wasm32")]
#[expect(dead_code)]
pub(crate) fn js_get(name: &str) -> wasm_bindgen::JsValue {
    js_sys::Reflect::get(&js_target(), &wasm_bindgen::JsValue::from_str(name))
        .unwrap_or_else(|_| wasm_bindgen::JsValue::NULL)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn js_set(name: &str, value: wasm_bindgen::JsValue) {
    let _ = js_sys::Reflect::set(&js_target(), &wasm_bindgen::JsValue::from_str(name), &value);
}

/// `?anchor=swarm` (or `#swarm`) selects a demo without clicking the top bar.
/// Read from `location` directly so it works on the first frame and after hash
/// changes; eframe's cached web info can lag.
#[cfg(target_arch = "wasm32")]
fn anchor_from_url() -> Option<Anchor> {
    let win = web_sys::window()?;
    let hash = win.location().hash().ok()?;
    if let Some(name) = hash.strip_prefix('#')
        && let Some(anchor) = Anchor::from_str_case_insensitive(name)
    {
        return Some(anchor);
    }
    let search = win.location().search().ok()?;
    let query = search.strip_prefix('?').unwrap_or(&search);
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("anchor="))
        .and_then(Anchor::from_str_case_insensitive)
}

/// `#share=<kind>.<id>.<key>`: a shared analysis (spec A2 section 5). Checked BEFORE `anchor_from_url`, which does not
/// know it. The fragment is removed from the address bar by `pocagiShare.open` as soon as the viewer asks it to open
/// the link, so the key never stays in the history and this returns `None` on the frames after.
#[cfg(target_arch = "wasm32")]
fn share_from_url() -> Option<crate::apps::share_ui::ShareRef> {
    let hash = web_sys::window()?.location().hash().ok()?;
    crate::apps::share_ui::ShareRef::from_hash(&hash)
}

impl From<Anchor> for egui::WidgetText {
    fn from(value: Anchor) -> Self {
        Self::from(value.to_string())
    }
}

// ----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
#[must_use]
enum Command {
    Nothing,
    ResetEverything,
}

// ----------------------------------------------------------------------------

/// The state that we persist (serialize).
#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct State {
    demo: DemoWindows,

    #[cfg(feature = "easymark")]
    easy_mark_editor: EasyMarkApp,

    #[cfg(feature = "http")]
    http: crate::apps::HttpApp,

    #[cfg(feature = "image_viewer")]
    image_viewer: crate::apps::ImageViewer,

    pub clock: FractalClockApp,

    /// The landing screen holds no state worth saving.
    #[cfg_attr(feature = "serde", serde(skip))]
    home: crate::apps::LandingApp,

    chat: crate::apps::ChatApp,

    /// Generative-UI sessions, drawn over the Demos tab.
    /// Skipped for persistence: the transcript holds widget state that is not
    /// serde-serializable yet.
    pocagi_sessions: crate::apps::pocagi_sessions::app::SessionsApp,

    #[cfg_attr(feature = "serde", serde(skip))]
    flows: crate::apps::llm::flow::FlowView,

    swarm: crate::apps::SwarmDemo,

    cv: crate::apps::CvApp,

    p2p_chat: crate::apps::P2pChatApp,
    rendering_test: ColorTestApp,

    selected_anchor: Anchor,
    backend_panel: super::backend_panel::BackendPanel,
}

/// Wraps many demo/test apps into one.
pub struct WrapApp {
    pub state: State,

    #[cfg(any(feature = "glow", feature = "wgpu"))]
    custom3d: Option<crate::apps::Custom3d>,

    dropped_files: Vec<egui::DroppedFile>,

    /// The read-only page of an opened `#share=` link; it takes the central panel while it is there.
    share_viewer: Option<crate::apps::share_ui::ShareViewer>,
}

impl WrapApp {
    /// Open a share link the address bar holds (a new page load or a pasted link) in the viewer, on the docs view.
    #[cfg(target_arch = "wasm32")]
    fn open_share_from_url(&mut self, ctx: &egui::Context) {
        if let Some(link) = share_from_url() {
            self.state.selected_anchor = Anchor::LlmChat;
            self.share_viewer = Some(crate::apps::share_ui::ShareViewer::open(ctx, link));
        }
    }

    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // This gives us image support:
        egui_extras::install_image_loaders(&cc.egui_ctx);

        #[cfg(feature = "accessibility_inspector")]
        cc.egui_ctx
            .add_plugin(crate::accessibility_inspector::AccessibilityInspectorPlugin::default());

        #[allow(clippy::allow_attributes, unused_mut)]
        let mut slf = Self {
            state: State::default(),

            #[cfg(any(feature = "glow", feature = "wgpu"))]
            custom3d: crate::apps::Custom3d::new(cc),

            dropped_files: Default::default(),

            share_viewer: None,
        };

        #[cfg(feature = "persistence")]
        if let Some(storage) = cc.storage
            && let Some(state) = eframe::get_value(storage, eframe::APP_KEY)
        {
            slf.state = state;
        }

        // adityav.dev opens on the CV. An explicit `#anchor` in the URL still wins:
        // `ui()` applies the hash on every frame, after this.
        // The landing is the first screen: a saved tab does not override it.
        slf.state.selected_anchor = Anchor::Home;

        #[cfg(target_arch = "wasm32")]
        {
            let location = &cc.integration_info.web_info.location;
            if location.hash.trim_start_matches('#').is_empty()
                && crate::apps::cv_app::host_lands_on_cv(&location.hostname)
            {
                slf.state.selected_anchor = Anchor::Cv;
            }
        }

        #[cfg(target_arch = "wasm32")]
        slf.open_share_from_url(&cc.egui_ctx);

        slf
    }

    pub fn apps_iter_mut(
        &mut self,
    ) -> impl Iterator<Item = (&'static str, Anchor, &mut dyn DemoApp)> {
        let mut vec = vec![
            (
                "🏠 Home",
                Anchor::Home,
                &mut self.state.home as &mut dyn DemoApp,
            ),
            (
                "✨ Pocagi Demos",
                Anchor::Demo,
                &mut self.state.demo as &mut dyn DemoApp,
            ),
            #[cfg(feature = "easymark")]
            (
                "🖹 EasyMark editor",
                Anchor::EasyMarkEditor,
                &mut self.state.easy_mark_editor as &mut dyn DemoApp,
            ),
            #[cfg(feature = "http")]
            (
                "⬇ HTTP",
                Anchor::Http,
                &mut self.state.http as &mut dyn DemoApp,
            ),
            (
                "🕑 Fractal Clock",
                Anchor::Clock,
                &mut self.state.clock as &mut dyn DemoApp,
            ),
            (
                "💬 P2P Chat",
                Anchor::P2pChat,
                &mut self.state.p2p_chat as &mut dyn DemoApp,
            ),
            #[cfg(feature = "image_viewer")]
            (
                "🖼 Image Viewer",
                Anchor::ImageViewer,
                &mut self.state.image_viewer as &mut dyn DemoApp,
            ),
            (
                "🤖 LLM Chat",
                Anchor::LlmChat,
                &mut self.state.chat as &mut dyn DemoApp,
            ),
            (
                "🕸 Swarm",
                Anchor::Swarm,
                &mut self.state.swarm as &mut dyn DemoApp,
            ),
            ("📄 CV", Anchor::Cv, &mut self.state.cv as &mut dyn DemoApp),
        ];

        #[cfg(any(feature = "glow", feature = "wgpu"))]
        if let Some(custom3d) = &mut self.custom3d {
            vec.push((
                "🔺 3D painting",
                Anchor::Custom3d,
                custom3d as &mut dyn DemoApp,
            ));
        }

        vec.push((
            "🕸 Flows",
            Anchor::Flows,
            &mut self.state.flows as &mut dyn DemoApp,
        ));

        vec.push((
            "🎨 Rendering test",
            Anchor::Rendering,
            &mut self.state.rendering_test as &mut dyn DemoApp,
        ));

        vec.into_iter()
    }
}

impl eframe::App for WrapApp {
    #[cfg(feature = "persistence")]
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.state);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        // Give the area behind the floating windows a different color, because it looks better:
        let color = egui::lerp(
            egui::Rgba::from(visuals.panel_fill)..=egui::Rgba::from(visuals.extreme_bg_color),
            0.5,
        );
        let color = egui::Color32::from(color);
        color.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Read the anchor straight from location: eframe's cached web info can
        // lag a hash/query change, and the demo URL is the simplest way to pin
        // an anchor (used by the smoke test: ?anchor=swarm).
        #[cfg(target_arch = "wasm32")]
        self.open_share_from_url(ctx);
        #[cfg(target_arch = "wasm32")]
        if let Some(anchor) = anchor_from_url() {
            self.state.selected_anchor = anchor;
        }
        // Run background logic for every app, even the ones not currently shown,
        // so they keep working while the app is hidden (e.g. a backgrounded tab).
        for (_name, _anchor, app) in self.apps_iter_mut() {
            app.logic(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        #[cfg(target_arch = "wasm32")]
        {
            js_set(
                "__wrapUi",
                wasm_bindgen::JsValue::from_f64(ui.input(|i| i.time)),
            );
            js_set(
                "__anchorFound",
                wasm_bindgen::JsValue::from(anchor_from_url().is_some()),
            );
            if let Some(window) = web_sys::window()
                && let Some(document) = window.document()
            {
                document.set_title("WRAP_UI_OK");
            }
            if let Some(anchor) = anchor_from_url() {
                self.state.selected_anchor = anchor;
            }
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(anchor) = anchor_from_url() {
            self.state.selected_anchor = anchor;
        }

        #[cfg(target_arch = "wasm32")]
        if let Some(anchor) = frame
            .info()
            .web_info
            .location
            .hash
            .strip_prefix('#')
            .and_then(Anchor::from_str_case_insensitive)
        {
            self.state.selected_anchor = anchor;
        }

        #[cfg(target_arch = "wasm32")]
        if let Some(rest) = frame
            .info()
            .web_info
            .location
            .query_map
            .get("anchor")
            .and_then(|values| values.first())
            && let Some(anchor) = Anchor::from_str_case_insensitive(rest)
        {
            self.state.selected_anchor = anchor;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F11)) {
            let fullscreen = ui.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ui.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }

        let mut cmd = Command::Nothing;
        egui::Panel::top("wrap_app_top_bar")
            .frame(egui::Frame::new().inner_margin(4))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.visuals_mut().button_frame = false;
                    self.bar_contents(ui, frame, &mut cmd);
                });
            });

        self.state.backend_panel.update(ui.ctx(), frame);

        egui::CentralPanel::no_frame().show(ui, |ui| {
            if !is_mobile(ui.ctx()) {
                cmd = self.backend_panel(ui, frame);
            }

            self.show_selected_app(ui, frame);
        });

        if self.state.home.take_open_chat() {
            self.state.selected_anchor = Anchor::LlmChat;
            if frame.is_web() {
                ui.open_url(egui::OpenUrl::same_tab(format!("#{}", Anchor::LlmChat)));
            }
        }

        #[cfg(target_arch = "wasm32")]
        js_set(
            "__anchor",
            wasm_bindgen::JsValue::from_str(&self.state.selected_anchor.to_string()),
        );

        self.state.backend_panel.end_of_frame(ui.ctx());

        self.ui_file_drag_and_drop(ui.ctx());

        self.run_cmd(ui.ctx(), cmd);
    }

    #[cfg(feature = "glow")]
    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        if let Some(custom3d) = &mut self.custom3d {
            custom3d.on_exit(gl);
        }
        if let Some(gl) = gl {
            self.state.chat.release_gl(gl);
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(&mut *self)
    }
}

impl WrapApp {
    fn backend_panel(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) -> Command {
        // The backend-panel can be toggled on/off.
        // We show a little animation when the user switches it.
        let mut is_open =
            self.state.backend_panel.open || ui.memory(|mem| mem.everything_is_visible());

        let mut cmd = Command::Nothing;

        egui::Panel::left("backend_panel")
            .resizable(false)
            .show_collapsible(ui, &mut is_open, |ui| {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.heading("💻 Backend");
                });

                ui.separator();
                self.backend_panel_contents(ui, frame, &mut cmd);
            });

        // Allow drag-to-close to close the backend panel:
        self.state.backend_panel.open = is_open;

        cmd
    }

    fn run_cmd(&mut self, ctx: &egui::Context, cmd: Command) {
        match cmd {
            Command::Nothing => {}
            Command::ResetEverything => {
                self.state = Default::default();
                ctx.memory_mut(|mem| *mem = Default::default());
            }
        }
    }

    fn backend_panel_contents(
        &mut self,
        ui: &mut egui::Ui,
        frame: &mut eframe::Frame,
        cmd: &mut Command,
    ) {
        self.state.backend_panel.ui(ui, frame);

        ui.separator();

        ui.horizontal(|ui| {
            if ui
                .button("Reset egui")
                .on_hover_text("Forget scroll, positions, sizes etc")
                .clicked()
            {
                ui.memory_mut(|mem| *mem = Default::default());
                ui.close();
            }

            if ui.button("Reset everything").clicked() {
                *cmd = Command::ResetEverything;
                ui.close();
            }
        });
    }

    fn show_selected_app(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(viewer) = &mut self.share_viewer {
            if viewer.ui(ui) == crate::apps::share_ui::ViewerAction::Close {
                self.share_viewer = None;
            }
            return;
        }
        let selected_anchor = self.state.selected_anchor;
        for (_name, anchor, app) in self.apps_iter_mut() {
            if anchor == selected_anchor || ui.memory(|mem| mem.everything_is_visible()) {
                app.demo_ui(ui, frame);
            }
        }

        // Drawn explicitly rather than registered in `apps_iter_mut`: that
        // iterator also builds the tab bar, so a second entry on Anchor::Demo
        // would add a duplicate tab button pointing at the same anchor.
        if selected_anchor == Anchor::Demo {
            self.state.pocagi_sessions.ui(ui);
        }
    }

    fn bar_contents(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame, cmd: &mut Command) {
        ui.add_space(8.0);

        egui::widgets::global_theme_preference_switch(ui);

        ui.separator();

        if is_mobile(ui.ctx()) {
            ui.menu_button("💻 Backend", |ui| {
                ui.set_style(ui.global_style()); // ignore the "menu" style set by `menu_button`.
                self.backend_panel_contents(ui, frame, cmd);
            });
        } else {
            ui.toggle_value(&mut self.state.backend_panel.open, "💻 Backend");
        }

        ui.separator();

        let mut selected_anchor = self.state.selected_anchor;
        let mut demos: Vec<(&'static str, Anchor)> = Vec::new();
        for (name, anchor, _app) in self.apps_iter_mut() {
            if !anchor.is_primary() {
                demos.push((name, anchor));
                continue;
            }
            if ui
                .selectable_label(selected_anchor == anchor, name)
                .clicked()
            {
                selected_anchor = anchor;
                if frame.is_web() {
                    ui.open_url(egui::OpenUrl::same_tab(format!("#{anchor}")));
                }
            }
        }
        ui.menu_button("Demos", |ui| {
            for (name, anchor) in &demos {
                if ui
                    .selectable_label(selected_anchor == *anchor, *name)
                    .clicked()
                {
                    selected_anchor = *anchor;
                    if frame.is_web() {
                        ui.open_url(egui::OpenUrl::same_tab(format!("#{anchor}")));
                    }
                    ui.close();
                }
            }
        });
        self.state.selected_anchor = selected_anchor;

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if false {
                // TODO(emilk): fix the overlap on small screens
                if clock_button(ui, crate::seconds_since_midnight()).clicked() {
                    self.state.selected_anchor = Anchor::Clock;
                    if frame.is_web() {
                        ui.open_url(egui::OpenUrl::same_tab("#clock"));
                    }
                }
            }

            egui::warn_if_debug_build(ui);
            crate::apps::landing::meter_chip(ui);
            crate::apps::hosting_ui::hosting_menu(ui);
        });
    }

    fn ui_file_drag_and_drop(&mut self, ctx: &egui::Context) {
        use egui::{Align2, Color32, Id, LayerId, Order, TextStyle};
        use std::fmt::Write as _;

        // Preview hovering files:
        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let text = ctx.input(|i| {
                let mut text = "Dropping files:\n".to_owned();
                for file in &i.raw.hovered_files {
                    if let Some(path) = &file.path {
                        write!(text, "\n{}", path.display()).ok();
                    } else if file.mime.is_empty() {
                        text += "\n???";
                    } else {
                        write!(text, "\n{}", file.mime).ok();
                    }
                }
                text
            });

            let painter =
                ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("file_drop_target")));

            let content_rect = ctx.content_rect();
            painter.rect_filled(content_rect, 0.0, Color32::from_black_alpha(192));
            painter.text(
                content_rect.center(),
                Align2::CENTER_CENTER,
                text,
                TextStyle::Heading.resolve(&ctx.global_style()),
                Color32::WHITE,
            );
        }

        // Collect dropped files (the LLM chat takes its own drops: documents or attachments):
        let chat_takes_drops = matches!(self.state.selected_anchor, Anchor::LlmChat | Anchor::Home);
        ctx.input(|i| {
            if !chat_takes_drops && !i.raw.dropped_files.is_empty() {
                self.dropped_files.clone_from(&i.raw.dropped_files);
            }
        });

        // Show dropped files (if any):
        if !self.dropped_files.is_empty() {
            let mut open = true;
            egui::Window::new("Dropped files")
                .open(&mut open)
                .show(ctx, |ui| {
                    for file in &self.dropped_files {
                        let mut info = if let Some(path) = &file.path {
                            path.display().to_string()
                        } else if file.name.is_empty() {
                            "???".to_owned()
                        } else {
                            file.name.clone()
                        };

                        let mut additional_info = vec![];
                        if !file.mime.is_empty() {
                            additional_info.push(format!("type: {}", file.mime));
                        }
                        if let Some(bytes) = &file.bytes {
                            additional_info.push(format!("{} bytes", bytes.len()));
                        }
                        if !additional_info.is_empty() {
                            use std::fmt::Write as _;
                            write!(info, " ({})", additional_info.join(", ")).ok();
                        }

                        ui.label(info);
                    }
                });
            if !open {
                self.dropped_files.clear();
            }
        }
    }
}

fn clock_button(ui: &mut egui::Ui, seconds_since_midnight: f64) -> egui::Response {
    let time = seconds_since_midnight;
    let time = format!(
        "{:02}:{:02}:{:02}.{:02}",
        (time % (24.0 * 60.0 * 60.0) / 3600.0).floor(),
        (time % (60.0 * 60.0) / 60.0).floor(),
        (time % 60.0).floor(),
        (time % 1.0 * 100.0).floor()
    );

    ui.button(egui::RichText::new(time).monospace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_the_default_and_parses() {
        assert_eq!(Anchor::default(), Anchor::Home);
        assert_eq!(Anchor::from_str_case_insensitive("home"), Some(Anchor::Home));
        assert_eq!(Anchor::from_str_case_insensitive("HOME"), Some(Anchor::Home));
        assert_eq!(Anchor::Home.to_string(), "home");
    }

    #[test]
    fn every_existing_deep_link_still_parses() {
        for (name, anchor) in [
            ("llmchat", Anchor::LlmChat),
            ("LlmChat", Anchor::LlmChat),
            ("swarm", Anchor::Swarm),
            ("cv", Anchor::Cv),
            ("demo", Anchor::Demo),
            ("flows", Anchor::Flows),
            ("p2pchat", Anchor::P2pChat),
            ("clock", Anchor::Clock),
            ("rendering", Anchor::Rendering),
            ("easymarkeditor", Anchor::EasyMarkEditor),
        ] {
            assert_eq!(Anchor::from_str_case_insensitive(name), Some(anchor), "{name}");
        }
        assert_eq!(Anchor::from_str_case_insensitive("nope"), None);
    }

    #[test]
    fn only_home_chat_and_swarm_are_always_visible() {
        for a in Anchor::all() {
            assert_eq!(
                a.is_primary(),
                matches!(a, Anchor::Home | Anchor::LlmChat | Anchor::Swarm),
                "{a}"
            );
        }
    }
}
