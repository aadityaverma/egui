//! Model picker for the LLM Chat tab, after chat.webllm.ai's "Model Selection".
//!
//! The catalogue comes from the JS bridge (`webllm.listModels()`): every chat
//! model either engine can run, already judged against this device. This module
//! only filters, groups and renders it, so all of it except [`picker_window`] is
//! plain Rust and testable on the host.

use serde::{Deserialize, Serialize};

/// What the device can do, as probed by the worker.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Device {
    pub webgpu: bool,
    pub f16: bool,
    pub max_buffer_size: Option<f64>,
    pub max_storage_buffers_per_shader_stage: Option<f64>,
    pub recommended_engine: String,
    pub recommended_model: String,
}

/// One model the picker can offer.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogModel {
    pub id: String,
    /// `"webllm"` (WebGPU) or `"transformers"` (CPU).
    pub engine: String,
    pub family: String,
    pub label: String,
    pub params: String,
    pub quant: String,
    /// The bridge sends `sizeMB`, which camelCase would spell `sizeMb`.
    #[serde(rename = "sizeMB")]
    pub size_mb: f64,
    pub low_resource: bool,
    pub ctx: u32,
    pub slow: bool,
    pub compatible: bool,
    pub why: String,
    pub ui_capable: bool,
}

impl CatalogModel {
    pub fn is_cpu(&self) -> bool {
        self.engine == "transformers"
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Catalog {
    pub device: Device,
    pub models: Vec<CatalogModel>,
}

impl Catalog {
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    pub fn find(&self, id: &str) -> Option<&CatalogModel> {
        self.models.iter().find(|m| m.id == id)
    }
}

/// The user's choice. Persisted, so a reload keeps the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub id: String,
    pub engine: String,
}

impl Selection {
    pub fn of(m: &CatalogModel) -> Self {
        Self {
            id: m.id.clone(),
            engine: m.engine.clone(),
        }
    }
}

/// The persisted selection if it is still offered and runs here; otherwise the
/// device's recommended model. `None` only for an empty catalogue.
pub fn default_selection(catalog: &Catalog, persisted: Option<&Selection>) -> Option<Selection> {
    if let Some(p) = persisted {
        if let Some(m) = catalog.find(&p.id) {
            if m.compatible {
                return Some(Selection::of(m));
            }
        }
    }
    if let Some(m) = catalog.find(&catalog.device.recommended_model) {
        return Some(Selection::of(m));
    }
    catalog
        .models
        .iter()
        .find(|m| m.compatible)
        .map(Selection::of)
}

/// Window state; not persisted except through the chat app's serde skip.
#[derive(Clone, Debug)]
pub struct PickerState {
    pub open: bool,
    pub search: String,
    pub compatible_only: bool,
    pub small_only: bool,
}

impl Default for PickerState {
    fn default() -> Self {
        Self {
            open: false,
            search: String::new(),
            compatible_only: true,
            small_only: false,
        }
    }
}

fn matches(m: &CatalogModel, state: &PickerState) -> bool {
    if state.compatible_only && !m.compatible {
        return false;
    }
    if state.small_only && !m.low_resource {
        return false;
    }
    let q = state.search.trim().to_lowercase();
    q.is_empty()
        || m.id.to_lowercase().contains(&q)
        || m.label.to_lowercase().contains(&q)
        || m.family.to_lowercase().contains(&q)
}

/// Models that pass the filters, grouped by family (families sorted by name,
/// models in catalogue order).
pub fn grouped<'a>(
    catalog: &'a Catalog,
    state: &PickerState,
) -> Vec<(String, Vec<&'a CatalogModel>)> {
    let mut groups: Vec<(String, Vec<&CatalogModel>)> = Vec::new();
    for m in catalog.models.iter().filter(|m| matches(m, state)) {
        match groups.iter_mut().find(|(f, _)| *f == m.family) {
            Some((_, list)) => list.push(m),
            None => groups.push((m.family.clone(), vec![m])),
        }
    }
    groups.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    groups
}

/// Why a row can't be chosen right now, if it can't.
pub fn disabled_reason(m: &CatalogModel, ui_mode: bool) -> Option<String> {
    if !m.compatible {
        return Some(if m.why.is_empty() {
            "not supported on this device".to_owned()
        } else {
            m.why.clone()
        });
    }
    if ui_mode && !m.ui_capable {
        return Some("context too short for generative UI (needs ≥2048 tokens)".to_owned());
    }
    None
}

/// "376 MB", "1.1 GB".
pub fn format_size(mb: f64) -> String {
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else {
        format!("{} MB", mb.round() as u64)
    }
}

/// "4k ctx", "32k ctx", "1k ctx", "512 ctx".
pub fn format_ctx(ctx: u32) -> String {
    if ctx >= 1024 {
        format!("{}k ctx", ctx / 1024)
    } else {
        format!("{ctx} ctx")
    }
}

/// "SmolLM2-360M-Instruct-q4f16_1 · 376 MB" for the picker button.
pub fn button_text(m: &CatalogModel) -> String {
    format!("{} · {}", m.label, format_size(m.size_mb))
}

/// One line describing the device, from what the worker probed.
pub fn device_line(d: &Device) -> String {
    if !d.webgpu || d.recommended_engine == "transformers" {
        return "No usable WebGPU — CPU models only".to_owned();
    }
    let f16 = if d.f16 { "✓" } else { "✗" };
    format!("WebGPU ✓ · shader-f16 {f16}")
}

/// Short engine description for status lines.
pub fn engine_label(engine: &str) -> &'static str {
    if engine == "transformers" {
        "CPU (transformers.js)"
    } else {
        "WebGPU (WebLLM)"
    }
}

/// The floating "Choose a model" window. Returns true when the selection changed.
pub fn picker_window(
    ctx: &egui::Context,
    catalog: &Catalog,
    state: &mut PickerState,
    selection: &mut Option<Selection>,
    ui_mode: bool,
) -> bool {
    if !state.open {
        return false;
    }
    let mut open = true;
    let mut changed = false;
    egui::Window::new("Choose a model")
        .id(egui::Id::new("model_picker_window"))
        .open(&mut open)
        .default_width(520.0)
        .default_height(520.0)
        .show(ctx, |ui| {
            changed = picker_body(ui, catalog, state, selection, ui_mode);
        });
    if changed || !open {
        state.open = false;
    }
    changed
}

/// The window's contents; separate so tests can render it in a plain `Ui`.
pub fn picker_body(
    ui: &mut egui::Ui,
    catalog: &Catalog,
    state: &mut PickerState,
    selection: &mut Option<Selection>,
    ui_mode: bool,
) -> bool {
    let mut changed = false;
    ui.add(
        egui::TextEdit::singleline(&mut state.search)
            .hint_text("search models (e.g. llama, qwen, 1B)")
            .desired_width(f32::INFINITY),
    );
    ui.horizontal(|ui| {
        ui.checkbox(&mut state.compatible_only, "Compatible with this device");
        ui.checkbox(&mut state.small_only, "Small (low-resource) only");
    });
    ui.weak(device_line(&catalog.device));
    ui.separator();

    let selected_family = selection
        .as_ref()
        .and_then(|s| catalog.find(&s.id))
        .map(|m| m.family.clone());
    let groups = grouped(catalog, state);
    if groups.is_empty() {
        ui.weak("No model matches these filters.");
    }
    egui::ScrollArea::vertical()
        .id_salt("model_picker_scroll")
        .max_height(420.0)
        .show(ui, |ui| {
            for (family, models) in &groups {
                egui::CollapsingHeader::new(format!("{family} ({})", models.len()))
                    .id_salt(("model_family", family.as_str()))
                    .default_open(selected_family.as_deref() == Some(family.as_str()))
                    .show(ui, |ui| {
                        for m in models {
                            if model_row(ui, m, selection, ui_mode) {
                                changed = true;
                            }
                        }
                    });
            }
        });
    changed
}

fn model_row(
    ui: &mut egui::Ui,
    m: &CatalogModel,
    selection: &mut Option<Selection>,
    ui_mode: bool,
) -> bool {
    let reason = disabled_reason(m, ui_mode);
    let is_selected = selection.as_ref().is_some_and(|s| s.id == m.id);
    let mut changed = false;
    ui.horizontal(|ui| {
        let resp = ui.add_enabled(
            reason.is_none(),
            egui::Button::selectable(is_selected, m.label.as_str()),
        );
        let resp = match &reason {
            Some(why) => resp.on_disabled_hover_text(why),
            None => resp.on_hover_text(&m.id),
        };
        if resp.clicked() && !is_selected {
            *selection = Some(Selection::of(m));
            changed = true;
        }
        let mut meta = Vec::new();
        if !m.params.is_empty() {
            meta.push(m.params.clone());
        }
        if !m.quant.is_empty() {
            meta.push(m.quant.clone());
        }
        meta.push(format_size(m.size_mb));
        meta.push(format_ctx(m.ctx));
        ui.weak(meta.join(" · "));
        if m.is_cpu() {
            badge(ui, "CPU");
        }
        if m.slow {
            badge(ui, "slow");
        }
        if m.low_resource {
            badge(ui, "low-res");
        }
    });
    changed
}

fn badge(ui: &mut egui::Ui, text: &str) {
    let color = ui.visuals().weak_text_color();
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, color))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).small().color(color));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPABLE: &str = include_str!("../../../../../pocagi/test/fixtures/catalog_capable.json");
    const LIMITED: &str = include_str!("../../../../../pocagi/test/fixtures/catalog_limited.json");

    fn capable() -> Catalog {
        Catalog::from_json(CAPABLE).expect("capable fixture parses")
    }

    fn limited() -> Catalog {
        Catalog::from_json(LIMITED).expect("limited fixture parses")
    }

    #[test]
    fn both_real_catalogues_parse() {
        let c = capable();
        assert_eq!(c.models.len(), 172);
        assert!(c.models.iter().all(|m| m.compatible));
        assert!(c.device.webgpu);
        assert_eq!(c.device.recommended_engine, "webllm");
        let l = limited();
        assert_eq!(l.models.iter().filter(|m| m.compatible).count(), 5);
        assert_eq!(l.device.recommended_engine, "transformers");
    }

    #[test]
    fn search_finds_the_llama_family() {
        let c = capable();
        let state = PickerState {
            search: "llama".into(),
            ..Default::default()
        };
        let groups = grouped(&c, &state);
        assert!(groups.iter().any(|(f, _)| f == "Llama"));
        for (_, models) in &groups {
            for m in models {
                let hay = format!("{} {} {}", m.id, m.label, m.family).to_lowercase();
                assert!(hay.contains("llama"), "{} does not match", m.id);
            }
        }
    }

    #[test]
    fn compatible_only_on_a_limited_gpu_leaves_exactly_the_cpu_models() {
        let l = limited();
        let groups = grouped(&l, &PickerState::default());
        let ids: Vec<&str> = groups
            .iter()
            .flat_map(|(_, ms)| ms.iter().map(|m| m.id.as_str()))
            .collect();
        assert_eq!(ids.len(), 5);
        assert!(groups.iter().all(|(_, ms)| ms.iter().all(|m| m.is_cpu())));
        let all = PickerState {
            compatible_only: false,
            ..Default::default()
        };
        assert_eq!(
            grouped(&l, &all)
                .iter()
                .map(|(_, m)| m.len())
                .sum::<usize>(),
            172
        );
    }

    #[test]
    fn low_resource_filter_keeps_only_small_models() {
        let c = capable();
        let state = PickerState {
            small_only: true,
            ..Default::default()
        };
        let n: usize = grouped(&c, &state).iter().map(|(_, m)| m.len()).sum();
        assert!(n > 0 && n < c.models.len());
        assert!(
            grouped(&c, &state)
                .iter()
                .all(|(_, ms)| ms.iter().all(|m| m.low_resource))
        );
    }

    #[test]
    fn families_are_sorted_and_counted() {
        let c = capable();
        let groups = grouped(&c, &PickerState::default());
        let names: Vec<String> = groups.iter().map(|(f, _)| f.to_lowercase()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(groups.iter().map(|(_, m)| m.len()).sum::<usize>(), 172);
    }

    #[test]
    fn default_pick_is_the_recommended_model() {
        let c = capable();
        assert_eq!(
            default_selection(&c, None).unwrap().id,
            "SmolLM2-360M-Instruct-q4f16_1-MLC"
        );
        let l = limited();
        let pick = default_selection(&l, None).unwrap();
        assert_eq!(pick.id, "HuggingFaceTB/SmolLM2-360M-Instruct");
        assert_eq!(pick.engine, "transformers");
    }

    #[test]
    fn a_persisted_but_incompatible_choice_falls_back_to_the_recommendation() {
        let l = limited();
        let stale = Selection {
            id: "Llama-3.2-1B-Instruct-q4f16_1-MLC".into(),
            engine: "webllm".into(),
        };
        assert_eq!(
            default_selection(&l, Some(&stale)).unwrap().id,
            l.device.recommended_model
        );
        let gone = Selection {
            id: "no-such-model".into(),
            engine: "webllm".into(),
        };
        assert_eq!(
            default_selection(&capable(), Some(&gone)).unwrap().id,
            "SmolLM2-360M-Instruct-q4f16_1-MLC"
        );
        let kept = Selection {
            id: "Llama-3.2-1B-Instruct-q4f16_1-MLC".into(),
            engine: "webllm".into(),
        };
        assert_eq!(default_selection(&capable(), Some(&kept)).unwrap(), kept);
    }

    #[test]
    fn short_context_models_are_disabled_only_in_generative_ui_mode() {
        let c = capable();
        let short = c
            .models
            .iter()
            .find(|m| !m.ui_capable)
            .expect("a short-context model exists");
        assert!(
            disabled_reason(short, true)
                .unwrap()
                .contains("context too short")
        );
        assert_eq!(disabled_reason(short, false), None);
        let l = limited();
        let gpu = l.models.iter().find(|m| !m.compatible).unwrap();
        assert!(disabled_reason(gpu, false).unwrap().contains("needs 10"));
    }

    #[test]
    fn sizes_and_contexts_format_for_humans() {
        assert_eq!(format_size(376.06), "376 MB");
        assert_eq!(format_size(1108.0), "1.1 GB");
        assert_eq!(format_size(3672.07), "3.7 GB");
        assert_eq!(format_ctx(4096), "4k ctx");
        assert_eq!(format_ctx(32768), "32k ctx");
        assert_eq!(format_ctx(1024), "1k ctx");
        assert_eq!(format_ctx(512), "512 ctx");
        let c = capable();
        let m = c.find("SmolLM2-360M-Instruct-q4f16_1-MLC").unwrap();
        assert_eq!(button_text(m), "SmolLM2-360M-Instruct-q4f16_1 · 376 MB");
    }

    #[test]
    fn device_line_says_what_the_gpu_can_do() {
        assert_eq!(device_line(&capable().device), "WebGPU ✓ · shader-f16 ✓");
        assert_eq!(
            device_line(&limited().device),
            "No usable WebGPU — CPU models only"
        );
        assert_eq!(engine_label("transformers"), "CPU (transformers.js)");
        assert_eq!(engine_label("webllm"), "WebGPU (WebLLM)");
    }

    #[test]
    fn the_picker_renders_families_and_badges() {
        use egui_kittest::kittest::Queryable as _;
        let catalog = capable();
        let mut state = PickerState {
            open: true,
            ..Default::default()
        };
        let mut selection = default_selection(&catalog, None);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(700.0, 3000.0))
            .build_ui(move |ui| {
                picker_body(ui, &catalog, &mut state, &mut selection, true);
            });
        harness.run();
        assert!(
            harness
                .query_all_by_label_contains("SmolLM (")
                .next()
                .is_some(),
            "SmolLM family header"
        );
        assert!(
            harness
                .query_all_by_label_contains("Llama (")
                .next()
                .is_some(),
            "Llama family header"
        );
        // The selected model's family is open, and it holds the CPU SmolLM entries.
        assert!(
            harness.query_all_by_label("CPU").next().is_some(),
            "CPU badge on a transformers.js model"
        );
        assert!(
            harness
                .query_all_by_label("SmolLM2-360M-Instruct-q4f16_1")
                .next()
                .is_some()
        );
    }
}
