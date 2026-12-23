//! Model picker for the LLM Chat tab, after chat.webllm.ai's "Model Selection".
//!
//! The catalogue comes from the JS bridge (`webllm.listModels()`): every chat
//! model either engine can run, already judged against this device. This module
//! only filters, groups and renders it, so all of it except [`picker_window`] is
//! plain Rust and testable on the host.

use super::providers::{self, ProviderSettings};
use super::team_rooms::BorrowOffer;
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
    /// `navigator.deviceMemory` in GB (Chrome caps it at 8), when the browser reports it.
    #[serde(rename = "deviceMemoryGB")]
    pub device_memory_gb: Option<f64>,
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

/// One preset as the bridge's `tiers()` chose it: a model, or `id: None` with
/// the `reason` it can't be offered on this device.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct TierInfo {
    pub id: Option<String>,
    pub engine: String,
    pub label: String,
    #[serde(rename = "sizeMB")]
    pub size_mb: f64,
    /// One line on what the tier is good for.
    pub why: String,
    /// Why it is unavailable (only when `id` is `None`).
    pub reason: String,
}

impl TierInfo {
    pub fn available(&self) -> bool {
        self.id.is_some()
    }

    pub fn selection(&self) -> Option<Selection> {
        self.id.as_ref().map(|id| Selection {
            id: id.clone(),
            engine: self.engine.clone(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Instant,
    Balanced,
    Smart,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Instant, Tier::Balanced, Tier::Smart];

    pub fn name(self) -> &'static str {
        match self {
            Tier::Instant => "Instant",
            Tier::Balanced => "Balanced",
            Tier::Smart => "Smart",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Tiers {
    pub instant: TierInfo,
    pub balanced: TierInfo,
    pub smart: TierInfo,
}

impl Tiers {
    pub fn get(&self, tier: Tier) -> &TierInfo {
        match tier {
            Tier::Instant => &self.instant,
            Tier::Balanced => &self.balanced,
            Tier::Smart => &self.smart,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Catalog {
    pub device: Device,
    pub models: Vec<CatalogModel>,
    /// Absent from older bridges: the picker then shows no presets.
    pub tiers: Tiers,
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
            if m.compatible && m.engine != "openai" {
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

/// The tier whose model is `id`, if any.
pub fn tier_of(catalog: &Catalog, id: &str) -> Option<Tier> {
    Tier::ALL
        .into_iter()
        .find(|t| catalog.tiers.get(*t).id.as_deref() == Some(id))
}

/// How big a tier the loaded model is: the biggest available tier no larger than
/// it (a model chosen from "All models" ranks by its size). `None` when it is
/// smaller than every tier or unknown.
fn loaded_rank(catalog: &Catalog, loaded_id: &str) -> Option<Tier> {
    if let Some(t) = tier_of(catalog, loaded_id) {
        return Some(t);
    }
    let size = catalog.find(loaded_id)?.size_mb;
    Tier::ALL
        .into_iter()
        .filter(|t| {
            let info = catalog.tiers.get(*t);
            info.available() && info.size_mb <= size
        })
        .next_back()
}

/// The chat-header upgrade offer: the next bigger tier that runs on this device
/// (a WebGPU one), when a smaller one is loaded. `None` once the biggest
/// available tier runs, or when the loaded model is not comparable.
pub fn upgrade_target(catalog: &Catalog, loaded_id: &str) -> Option<(Tier, TierInfo)> {
    let rank = loaded_rank(catalog, loaded_id)?;
    Tier::ALL
        .into_iter()
        .filter(|t| *t > rank)
        .map(|t| (t, catalog.tiers.get(t)))
        .find(|(_, info)| info.available() && info.engine == "webllm")
        .map(|(t, info)| (t, info.clone()))
}

/// "Upgrade to Balanced (fits your GPU)".
pub fn upgrade_chip_text(tier: Tier) -> String {
    format!("Upgrade to {} (fits your GPU)", tier.name())
}

/// `{"currentMB":..,"nextMB":..}` for the bridge's coexist-or-swap decision.
pub fn switch_hints(catalog: &Catalog, current_id: &str, next_id: &str) -> String {
    let mb = |id: &str| catalog.find(id).map_or(0.0, |m| m.size_mb);
    serde_json::json!({ "currentMB": mb(current_id), "nextMB": mb(next_id) }).to_string()
}

/// Window state; not persisted except through the chat app's serde skip.
#[derive(Clone, Debug)]
pub struct PickerState {
    pub open: bool,
    pub search: String,
    pub compatible_only: bool,
    pub small_only: bool,
    /// What a team room offers a browser without WebGPU (`None`: not in a team room).
    pub borrow: Option<BorrowOffer>,
    /// Chat turns currently run on a peer's GPU.
    pub borrowing: bool,
    /// Set by the picker when the person chose (or dropped) borrowing; the chat takes it.
    pub borrow_choice: Option<bool>,
    /// Shown in the picker and the chat header after a fallback (e.g. the lender left).
    pub notice: Option<String>,
}

impl Default for PickerState {
    fn default() -> Self {
        Self {
            open: false,
            search: String::new(),
            compatible_only: true,
            small_only: false,
            borrow: None,
            borrowing: false,
            borrow_choice: None,
            notice: None,
        }
    }
}

fn matches(m: &CatalogModel, state: &PickerState) -> bool {
    // Server entries are offered by the provider picker, with their settings.
    if m.engine == "openai" {
        return false;
    }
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
    if engine == "openai" {
        "a server"
    } else if engine == "transformers" {
        "CPU (transformers.js)"
    } else {
        "WebGPU (WebLLM)"
    }
}

/// The floating "Choose a model" window. Returns true when the device model changed.
pub fn picker_window(
    ctx: &egui::Context,
    catalog: Option<&Catalog>,
    state: &mut PickerState,
    selection: &mut Option<Selection>,
    ui_mode: bool,
    provider: &mut ProviderSettings,
    sent: Option<u64>,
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
        .vscroll(true)
        .show(ctx, |ui| {
            providers::provider_ui(ui, provider);
            if provider.is_server() {
                ui.separator();
                providers::consent_ui(ui, provider, sent);
                return;
            }
            ui.separator();
            match catalog {
                Some(c) => changed = picker_body(ui, c, state, selection, ui_mode),
                None => {
                    ui.weak("Loading model list…");
                }
            }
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
    fallback_banner(ui, state.notice.as_deref());
    let mut changed = tier_selector(ui, catalog, selection, ui_mode);
    if borrow_section(ui, state) {
        changed = true;
    }
    ui.add_space(4.0);
    let in_tier = selection
        .as_ref()
        .is_some_and(|s| tier_of(catalog, &s.id).is_some());
    egui::CollapsingHeader::new("All models")
        .id_salt("model_picker_all")
        .default_open(!in_tier || catalog.tiers == Tiers::default())
        .show(ui, |ui| {
            if all_models(ui, catalog, state, selection, ui_mode) {
                changed = true;
            }
        });
    changed
}

/// A one-line notice after a fallback (the borrowed GPU left, ...); nothing when there is none.
pub fn fallback_banner(ui: &mut egui::Ui, notice: Option<&str>) {
    if let Some(n) = notice {
        ui.colored_label(ui.visuals().warn_fg_color, n);
    }
}

/// "Borrow a peer's GPU": shown above the CPU models when this browser has no usable WebGPU and
/// a team-room peer is lending one. Chat turns then run on that peer (constrained generative UI
/// keeps working); document questions still run here. Returns true when the choice changed.
pub fn borrow_section(ui: &mut egui::Ui, state: &mut PickerState) -> bool {
    let mut changed = false;
    match state.borrow.clone() {
        None | Some(BorrowOffer::NotNeeded) => {}
        Some(BorrowOffer::NoLender) => {
            ui.weak("No room member is lending a GPU right now; the CPU models below still work.");
        }
        Some(BorrowOffer::Available { label, .. }) => {
            ui.strong("Borrow a peer's GPU (end-to-end encrypted)");
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::selectable(state.borrowing, format!("Borrow {label}'s GPU")))
                    .on_hover_text("Chat turns are sealed to that peer and answered by its model. Your documents stay on this device.")
                    .clicked()
                {
                    state.borrowing = !state.borrowing;
                    state.borrow_choice = Some(state.borrowing);
                    state.notice = None;
                    changed = true;
                }
                ui.weak("keeps generative UI reliable without WebGPU");
            });
        }
    }
    changed
}

/// The three presets, each with its size and a one-line "why"; an unavailable
/// one is disabled and says why. Returns true when the selection changed.
pub fn tier_selector(
    ui: &mut egui::Ui,
    catalog: &Catalog,
    selection: &mut Option<Selection>,
    ui_mode: bool,
) -> bool {
    if catalog.tiers == Tiers::default() {
        return false;
    }
    let mut changed = false;
    ui.strong("Pick a preset");
    for tier in Tier::ALL {
        let info = catalog.tiers.get(tier);
        let blocked = tier_disabled_reason(catalog, tier, ui_mode);
        let is_selected = selection
            .as_ref()
            .is_some_and(|s| info.id.as_deref() == Some(s.id.as_str()));
        ui.horizontal(|ui| {
            let label = format!("{} · {}", tier.name(), format_size(info.size_mb));
            let text = if info.available() {
                label
            } else {
                tier.name().to_owned()
            };
            let resp = ui.add_enabled(
                blocked.is_none(),
                egui::Button::selectable(is_selected, text),
            );
            let resp = match &blocked {
                Some(why) => resp.on_disabled_hover_text(why),
                None => resp,
            };
            if resp.clicked() && !is_selected {
                if let Some(sel) = info.selection() {
                    *selection = Some(sel);
                    changed = true;
                }
            }
            match &blocked {
                Some(why) => ui.weak(why),
                None => ui.weak(&info.why),
            };
        });
    }
    changed
}

/// Why a preset can't be chosen right now, if it can't.
pub fn tier_disabled_reason(catalog: &Catalog, tier: Tier, ui_mode: bool) -> Option<String> {
    let info = catalog.tiers.get(tier);
    let Some(id) = &info.id else {
        return Some(if info.reason.is_empty() {
            "not available on this device".to_owned()
        } else {
            info.reason.clone()
        });
    };
    catalog.find(id).and_then(|m| disabled_reason(m, ui_mode))
}

fn all_models(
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

    /// The real fixture plus the `tiers` block the bridge now adds (big GPU).
    fn with_tiers(tiers: &str) -> Catalog {
        let mut v: serde_json::Value = serde_json::from_str(CAPABLE).unwrap();
        v["tiers"] = serde_json::from_str(tiers).unwrap();
        Catalog::from_json(&v.to_string()).unwrap()
    }

    const BIG: &str = r#"{
      "instant": {"id":"SmolLM2-360M-Instruct-q4f16_1-MLC","engine":"webllm","label":"x","sizeMB":376,"why":"Loads in seconds"},
      "balanced": {"id":"Qwen2.5-1.5B-Instruct-q4f16_1-MLC","engine":"webllm","label":"y","sizeMB":1630,"why":"Better answers"},
      "smart": {"id":"Llama-3.2-3B-Instruct-q4f16_1-MLC","engine":"webllm","label":"z","sizeMB":2264,"why":"Best quality"}}"#;
    const SMALL: &str = r#"{
      "instant": {"id":"SmolLM2-360M-Instruct-q4f16_1-MLC","engine":"webllm","label":"x","sizeMB":376,"why":"Loads in seconds"},
      "balanced": {"id":"Qwen2.5-1.5B-Instruct-q4f16_1-MLC","engine":"webllm","label":"y","sizeMB":1630,"why":"Better answers"},
      "smart": {"id":null,"reason":"needs about 2264 MB of GPU memory; this device has about 2000 MB to spare"}}"#;
    const CPU_ONLY: &str = r#"{
      "instant": {"id":"HuggingFaceTB/SmolLM2-360M-Instruct","engine":"transformers","label":"x","sizeMB":272,"why":"Loads in seconds"},
      "balanced": {"id":null,"reason":"no WebGPU in this browser"},
      "smart": {"id":null,"reason":"no WebGPU in this browser"}}"#;

    #[test]
    fn tiers_parse_and_an_old_bridge_without_them_still_loads() {
        let c = with_tiers(BIG);
        assert_eq!(c.tiers.get(Tier::Balanced).size_mb, 1630.0);
        assert!(c.tiers.get(Tier::Smart).available());
        let s = with_tiers(SMALL);
        assert!(!s.tiers.smart.available());
        assert!(s.tiers.smart.reason.contains("2000 MB"));
        assert_eq!(capable().tiers, Tiers::default());
    }

    #[test]
    fn the_upgrade_chip_offers_the_next_tier_that_fits() {
        let c = with_tiers(BIG);
        let (t, info) = upgrade_target(&c, "SmolLM2-360M-Instruct-q4f16_1-MLC").unwrap();
        assert_eq!(t, Tier::Balanced);
        assert_eq!(info.id.as_deref(), Some("Qwen2.5-1.5B-Instruct-q4f16_1-MLC"));
        assert_eq!(upgrade_chip_text(t), "Upgrade to Balanced (fits your GPU)");
        let (t, _) = upgrade_target(&c, "Qwen2.5-1.5B-Instruct-q4f16_1-MLC").unwrap();
        assert_eq!(t, Tier::Smart);
        assert!(upgrade_target(&c, "Llama-3.2-3B-Instruct-q4f16_1-MLC").is_none());
    }

    #[test]
    fn no_chip_when_the_bigger_tier_does_not_fit_or_there_is_no_gpu() {
        let s = with_tiers(SMALL);
        assert!(upgrade_target(&s, "SmolLM2-360M-Instruct-q4f16_1-MLC").is_some());
        assert!(upgrade_target(&s, "Qwen2.5-1.5B-Instruct-q4f16_1-MLC").is_none());
        let mut cpu = limited();
        cpu.tiers = with_tiers(CPU_ONLY).tiers;
        assert!(upgrade_target(&cpu, "HuggingFaceTB/SmolLM2-360M-Instruct").is_none());
        assert!(upgrade_target(&capable(), "SmolLM2-360M-Instruct-q4f16_1-MLC").is_none());
    }

    #[test]
    fn a_model_picked_from_all_models_ranks_by_size() {
        let c = with_tiers(BIG);
        // Llama-3.2-1B (879 MB) is between Instant and Balanced.
        let (t, _) = upgrade_target(&c, "Llama-3.2-1B-Instruct-q4f16_1-MLC").unwrap();
        assert_eq!(t, Tier::Balanced);
        assert_eq!(tier_of(&c, "Llama-3.2-3B-Instruct-q4f16_1-MLC"), Some(Tier::Smart));
        assert_eq!(tier_of(&c, "Llama-3.2-1B-Instruct-q4f16_1-MLC"), None);
        assert!(upgrade_target(&c, "not-in-catalogue").is_none());
    }

    #[test]
    fn unavailable_tiers_are_disabled_with_their_reason() {
        let s = with_tiers(SMALL);
        assert_eq!(tier_disabled_reason(&s, Tier::Balanced, false), None);
        let why = tier_disabled_reason(&s, Tier::Smart, false).unwrap();
        assert!(why.contains("GPU memory"));
        let cpu = with_tiers(CPU_ONLY);
        assert_eq!(
            tier_disabled_reason(&cpu, Tier::Smart, true).unwrap(),
            "no WebGPU in this browser"
        );
    }

    #[test]
    fn choosing_a_tier_selects_its_model_and_engine() {
        let c = with_tiers(BIG);
        let mut sel = None;
        let ctx = egui::Context::default();
        let mut changed = false;
        let _ = ctx.run_ui(Default::default(), |ui| {
            changed = tier_selector(ui, &c, &mut sel, false);
        });
        assert!(!changed && sel.is_none(), "rendering alone selects nothing");
        assert_eq!(
            c.tiers.balanced.selection(),
            Some(Selection {
                id: "Qwen2.5-1.5B-Instruct-q4f16_1-MLC".into(),
                engine: "webllm".into()
            })
        );
        assert_eq!(TierInfo::default().selection(), None);
    }

    #[test]
    fn the_picker_body_renders_with_and_without_tiers() {
        let ctx = egui::Context::default();
        for c in [with_tiers(BIG), with_tiers(SMALL), capable()] {
            let mut state = PickerState::default();
            let mut sel = None;
            let _ = ctx.run_ui(Default::default(), |ui| {
                picker_body(ui, &c, &mut state, &mut sel, true);
            });
        }
    }

    /// `(text, top y)` of every text shape the body painted.
    fn painted(c: &Catalog, state: &mut PickerState) -> Vec<(String, f32)> {
        let ctx = egui::Context::default();
        let mut sel = None;
        let out = ctx.run_ui(Default::default(), |ui| {
            picker_body(ui, c, state, &mut sel, true);
        });
        out.shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos.y)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn borrowing_is_offered_above_the_cpu_models_only_when_a_peer_lends() {
        let c = with_tiers(SMALL);
        let find = |v: &[(String, f32)], needle: &str| v.iter().find(|(t, _)| t.contains(needle)).map(|(_, y)| *y);

        let mut st = PickerState::default();
        assert_eq!(find(&painted(&c, &mut st), "Borrow a peer's GPU"), None, "not in a team room");

        st.borrow = Some(BorrowOffer::NotNeeded);
        assert_eq!(find(&painted(&c, &mut st), "Borrow a peer's GPU"), None, "this browser has a GPU");

        st.borrow = Some(BorrowOffer::NoLender);
        let v = painted(&c, &mut st);
        assert_eq!(find(&v, "Borrow a peer's GPU"), None);
        assert!(find(&v, "No room member is lending").is_some());

        st.borrow = Some(BorrowOffer::Available { peer_id: "abcd1".into(), label: "kim#abcd".into() });
        let v = painted(&c, &mut st);
        let heading = find(&v, "Borrow a peer's GPU (end-to-end encrypted)").expect("offered");
        assert!(find(&v, "Borrow kim#abcd's GPU").is_some());
        assert!(heading < find(&v, "All models").expect("the full list is still there"), "above the CPU models");

        st.notice = Some("The peer lending its GPU left the room.".into());
        assert!(find(&painted(&c, &mut st), "left the room").is_some(), "the fallback banner shows");
    }

    #[test]
    fn switch_hints_carry_both_sizes() {
        let c = capable();
        let v: serde_json::Value = serde_json::from_str(&switch_hints(
            &c,
            "SmolLM2-360M-Instruct-q4f16_1-MLC",
            "Llama-3.2-1B-Instruct-q4f16_1-MLC",
        ))
        .unwrap();
        assert_eq!(v["currentMB"], 376.0);
        assert_eq!(v["nextMB"], 879.0);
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
