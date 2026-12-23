//! "Make an app from this sheet" (lane A4): the builder dialog opened from a spreadsheet card in the Documents panel.
//!
//! The user picks inputs (constants that feed formulas) and outputs (formulas to watch), then chooses how the app runs:
//! **Live** embeds the small formula engine and the slice of the sheet it needs (recalculates anything inside the slice;
//! the typed-in values and formulas it carries are listed here and each must be approved), or **Snapshot** embeds a
//! precomputed grid (tiny file; only the chosen ranges work; its size is shown before building).
//!
//! Everything that reads the workbook happens in JS: `globalThis.pocagiShare.appSuggest / appBuild` (pocagi
//! `src/share_bridge.js`, `src/share/app_export.js`). This module keeps the dialog's state and the request / reply
//! shapes (plain Rust, tested on the host); only the bridge calls are wasm-only. Export and publishing reuse the share
//! bridge's `exportHtml` / `publish`, so what you built is exactly what is saved or sent.
//! Spec: `specs/A2-share-format-v1.md` section 7.

// The dialog is only driven from the web build (the bridge calls, the test hooks).
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use crate::apps::landing::format_bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::{BTreeSet, VecDeque}, rc::Rc};

pub const LIVE_NOTE: &str = "Live: the file carries a small formula engine and the part of your sheet these outputs depend on. Change an input and everything inside that part recalculates.";
pub const SNAPSHOT_CONSTANTS_WARNING: &str = "The precomputed results are calculated from these typed-in cells of your sheet, and a grid can reveal one of them (for example when an output is this value times an input). Approve each one you are happy to show.";
pub const SNAPSHOT_NOTE: &str = "Snapshot: the file carries precomputed results for the ranges you choose. Tiny, but only those combinations work; other values snap to the nearest precomputed one.";
pub const LIVE_WARNING: &str = "Everything listed below is written into the file in plain text. Anyone who gets the file can read it.";
pub const FILE_WARNING: &str = "Anyone who gets this file can read it.";

// ------------------------------------------------------------------------------------------------ shapes

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Candidate {
    pub cell: String,
    pub label: String,
    pub value: f64,
    pub uses: u32,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SuggestReply {
    pub ok: bool,
    pub error: String,
    pub inputs: Vec<Candidate>,
    pub outputs: Vec<Candidate>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Constant {
    pub cell: String,
    pub label: String,
    pub value: Value,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FormulaInfo {
    pub cell: String,
    pub f: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SliceInfo {
    pub cells: u32,
    pub functions: Vec<String>,
    pub constants: Vec<Constant>,
    pub formulas: Vec<FormulaInfo>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct SnapshotEstimate {
    pub combos: u64,
    pub bytes: u64,
    pub ok: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Estimate {
    #[serde(rename = "htmlBytes")]
    pub html_bytes: u64,
    pub snapshot: SnapshotEstimate,
}

/// `pocagiShare.appBuild` reply (a dry run answers the same shape without `htmlBytes`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BuildReply {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(rename = "needsApproval")]
    pub needs_approval: Vec<String>,
    pub slice: SliceInfo,
    pub estimate: Estimate,
    #[serde(rename = "htmlBytes")]
    pub html_bytes: u64,
    #[serde(rename = "matchRate")]
    pub match_rate: Option<f64>,
}

/// `exportHtml` / `publish` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SendReply {
    pub ok: bool,
    pub error: String,
    pub filename: String,
    pub link: String,
    pub bytes: u64,
}

fn parse<T: serde::de::DeserializeOwned>(reply: Result<String, String>) -> Result<T, String> {
    serde_json::from_str(&reply?).map_err(|e| format!("unexpected reply from the app builder: {e}"))
}

// ------------------------------------------------------------------------------------------------ pure helpers

/// A readable step for a slider over `min..max`: about 100 steps, on the 1-2-5 series.
pub fn nice_step(min: f64, max: f64) -> f64 {
    let span = (max - min).abs();
    if !span.is_finite() || span <= 0.0 {
        return 1.0;
    }
    let raw = span / 100.0;
    let pow = 10f64.powf(raw.log10().floor());
    let m = raw / pow;
    let nice = if m <= 1.0 {
        1.0
    } else if m <= 2.0 {
        2.0
    } else if m <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * pow
}

/// Starting range for an input whose sheet value is `v`: half to one and a half times it, on whole steps.
pub fn default_range(v: f64) -> (f64, f64, f64) {
    let (lo, hi) = if v == 0.0 { (-1.0, 1.0) } else { ((v * 0.5).min(v * 1.5), (v * 0.5).max(v * 1.5)) };
    let step = nice_step(lo, hi);
    let r = |x: f64| (x * 1e9).round() / 1e9;
    (r((lo / step).floor() * step), r((hi / step).ceil() * step), r(step))
}

/// Points on one axis (mirror of `axisPoints` in app_export.js).
pub fn axis_points(from: f64, to: f64, step: f64) -> u64 {
    ((to - from) / step + 1e-9).floor() as u64 + 1
}

/// Mirror of `estimateSnapshot` in app_export.js, so the size shows while typing. The worker's answer is the one that counts.
pub fn estimate_snapshot(axes: &[(f64, f64, f64)], outputs: usize) -> SnapshotEstimate {
    const MAX_AXES: usize = 3;
    const MAX_COMBOS: u64 = 20_000;
    const MAX_BYTES: u64 = 512 * 1024;
    let bad = axes.iter().any(|&(f, t, s)| !(f.is_finite() && t.is_finite() && s.is_finite()) || s <= 0.0 || t < f);
    let combos = if bad { 0 } else { axes.iter().fold(1u64, |a, &(f, t, s)| a.saturating_mul(axis_points(f, t, s))) };
    let bytes = combos.saturating_mul(outputs.max(1) as u64).saturating_mul(8);
    let reason = if axes.is_empty() {
        Some("Add at least one input range.".to_owned())
    } else if axes.len() > MAX_AXES {
        Some(format!("At most {MAX_AXES} inputs in a Snapshot."))
    } else if bad {
        Some("Each range needs from <= to and a step above 0.".to_owned())
    } else if combos > MAX_COMBOS {
        Some(format!("{combos} combinations is over the limit of {MAX_COMBOS}."))
    } else if bytes > MAX_BYTES {
        Some(format!("{} KB is over the limit of {} KB.", bytes / 1024, MAX_BYTES / 1024))
    } else {
        None
    };
    SnapshotEstimate { combos, bytes, ok: reason.is_none(), reason }
}

fn num_text(v: f64) -> String {
    let s = format!("{v:.9}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A value as shown in the candidate lists: at most four decimals.
fn shown_text(v: f64) -> String {
    let s = format!("{v:.4}");
    let t = s.trim_end_matches('0').trim_end_matches('.');
    if t.is_empty() || t == "-" || t == "-0" { "0".to_owned() } else { t.to_owned() }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Number(n) => n.as_f64().map(num_text).unwrap_or_else(|| n.to_string()),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

// ------------------------------------------------------------------------------------------------ dialog state

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Live,
    Snapshot,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Snapshot => "snapshot",
        }
    }
}

/// One candidate (or a cell the user typed) with its dialog fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub cell: String,
    pub label: String,
    pub value: f64,
    pub selected: bool,
    pub min: String,
    pub max: String,
    pub step: String,
}

impl Row {
    fn input(c: &Candidate) -> Self {
        let (min, max, step) = default_range(c.value);
        Self { cell: c.cell.clone(), label: c.label.clone(), value: c.value, selected: false, min: num_text(min), max: num_text(max), step: num_text(step) }
    }
    fn output(c: &Candidate) -> Self {
        Self { cell: c.cell.clone(), label: c.label.clone(), value: c.value, ..Self::default() }
    }
    fn range(&self) -> Option<(f64, f64, f64)> {
        Some((self.min.trim().parse().ok()?, self.max.trim().parse().ok()?, self.step.trim().parse().ok()?))
    }
    fn range_error(&self) -> Option<String> {
        match self.range() {
            None => Some("numbers only".to_owned()),
            Some((lo, hi, st)) if !(lo.is_finite() && hi.is_finite() && st.is_finite()) || hi <= lo || st <= 0.0 => Some("min below max, step above 0".to_owned()),
            Some((lo, hi, _)) if self.value < lo || self.value > hi => Some(format!("the sheet's value {} is outside the range", num_text(self.value))),
            Some((lo, hi, st)) if (hi - lo) / st > 2000.0 => Some("too many steps".to_owned()),
            _ => None,
        }
    }
}

const TAG_SUGGEST: u64 = 1 << 40;
const TAG_PREVIEW: u64 = 2 << 40; // + seq
const TAG_BUILD: u64 = 3 << 40;
const TAG_EXPORT: u64 = 4 << 40;
const TAG_PUBLISH: u64 = 5 << 40;
const DEBOUNCE_SECS: f64 = 0.45;

#[derive(Debug)]
enum Op {
    Suggest(String),
    Build(String),
    Export,
    Publish,
}

/// What a test-hook command wants done after it changed the state.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Build,
    Export,
    Publish,
}

type Events = Rc<RefCell<VecDeque<(u64, Result<String, String>)>>>;

#[derive(Default)]
pub struct AppExportPanel {
    open: bool,
    file: String,
    file_name: String,
    title: String,
    mode: Mode,
    share_name: bool,
    inputs: Vec<Row>,
    outputs: Vec<Row>,
    custom_in: String,
    custom_out: String,
    approved: BTreeSet<String>,
    confirmed: bool,
    suggesting: bool,
    error: Option<String>,
    /// The request of the preview in flight or shown, and when the fields last changed.
    previewed: Option<String>,
    edited_at: f64,
    seq: u64,
    previewing: bool,
    preview: Option<BuildReply>,
    /// Set after a full build of exactly this request.
    built_for: Option<String>,
    building: bool,
    built: Option<BuildReply>,
    sending: bool,
    exported: Option<String>,
    link: Option<String>,
    events: Events,
}

impl AppExportPanel {
    /// Open the dialog for a ready spreadsheet and ask for its what-if candidates.
    pub fn start(&mut self, ctx: &egui::Context, file: &str, name: &str) {
        let events = self.events.clone();
        let seq = self.seq;
        *self = Self { open: true, file: file.to_owned(), file_name: name.to_owned(), title: "Calculator".to_owned(), suggesting: true, events, seq, ..Self::default() };
        dispatch(Op::Suggest(json!({ "file": file }).to_string()), TAG_SUGGEST, self.events.clone(), ctx);
    }

    fn selected(rows: &[Row]) -> impl Iterator<Item = &Row> {
        rows.iter().filter(|r| r.selected)
    }

    /// The JSON `pocagiShare.appBuild` gets.
    pub fn request(&self, dry_run: bool) -> Value {
        let ins: Vec<&Row> = Self::selected(&self.inputs).collect();
        let num = |s: &str| s.trim().parse::<f64>().unwrap_or(f64::NAN);
        let finite = |x: f64| if x.is_finite() { json!(x) } else { Value::Null };
        let mut req = json!({
            "file": self.file,
            "mode": self.mode.as_str(),
            "title": self.title.trim(),
            "shareName": self.share_name,
            "approved": self.approved.iter().collect::<Vec<_>>(),
            "inputs": ins.iter().map(|r| json!({"cell": r.cell, "label": r.label.trim(), "min": finite(num(&r.min)), "max": finite(num(&r.max)), "step": finite(num(&r.step))})).collect::<Vec<_>>(),
            "outputs": Self::selected(&self.outputs).map(|r| json!({"cell": r.cell, "label": r.label.trim()})).collect::<Vec<_>>(),
            "dryRun": dry_run,
        });
        if self.mode == Mode::Snapshot {
            req["axes"] = Value::Array(ins.iter().map(|r| json!({"cell": r.cell, "from": finite(num(&r.min)), "to": finite(num(&r.max)), "step": finite(num(&r.step))})).collect());
        }
        req
    }

    fn has_picks(&self) -> bool {
        Self::selected(&self.inputs).next().is_some() && Self::selected(&self.outputs).next().is_some()
    }

    /// The first thing wrong with the fields (typed ranges), before the worker looks at them.
    pub fn field_problem(&self) -> Option<String> {
        for r in Self::selected(&self.inputs) {
            if let Some(e) = r.range_error() {
                return Some(format!("{}: {e}", if r.label.trim().is_empty() { &r.cell } else { r.label.trim() }));
            }
        }
        None
    }

    /// Local size estimate of a Snapshot (the worker's reply replaces it once it arrives).
    pub fn snapshot_estimate(&self) -> SnapshotEstimate {
        let axes: Vec<(f64, f64, f64)> = Self::selected(&self.inputs).filter_map(Row::range).collect();
        estimate_snapshot(&axes, Self::selected(&self.outputs).count())
    }

    fn constants_list(&mut self, ui: &mut egui::Ui, constants: Vec<Constant>, changed: &mut bool) {
        for c in &constants {
            let mut on = self.approved.contains(&c.cell);
            let text = format!("{} = {}  ({})", c.cell, value_text(&c.value), if c.label.is_empty() { "no label" } else { &c.label });
            if ui.checkbox(&mut on, text).changed() {
                if on {
                    self.approved.insert(c.cell.clone());
                } else {
                    self.approved.remove(&c.cell);
                }
                *changed = true;
            }
        }
    }

    fn constants_unapproved(&self) -> Vec<&Constant> {
        match &self.preview {
            Some(p) => p.slice.constants.iter().filter(|c| !self.approved.contains(&c.cell)).collect(),
            _ => Vec::new(),
        }
    }

    /// The Build button: a clean preview, every typed-in value the file embeds (Live) or its grid is computed from
    /// (Snapshot, where a grid can reveal one, e.g. `=B7*B1`) approved, and the list confirmed.
    pub fn can_build(&self) -> bool {
        let Some(p) = &self.preview else { return false };
        self.open
            && !self.previewing
            && !self.building
            && self.has_picks()
            && self.field_problem().is_none()
            && p.errors.is_empty()
            && self.previewed.as_deref() == Some(&self.request(true).to_string())
            && (self.mode == Mode::Live || self.snapshot_estimate().ok)
            && self.constants_unapproved().is_empty()
            && (self.confirmed || self.mode == Mode::Snapshot && p.slice.constants.is_empty())
    }

    /// True while the built app is exactly what the fields describe.
    pub fn is_built(&self) -> bool {
        self.built.is_some() && self.built_for.as_deref() == Some(&self.request(false).to_string())
    }

    fn can_send(&self) -> bool {
        self.is_built() && !self.sending
    }

    /// Any field changed: forget what was built, and (after a pause) ask for a new preview.
    fn touch(&mut self, now: f64) {
        self.edited_at = now;
        self.exported = None;
        self.link = None;
        self.error = None;
    }

    fn pick_input(&mut self, cell: &str, label: Option<&str>, range: Option<(&str, &str, &str)>) {
        if !self.inputs.iter().any(|r| r.cell.eq_ignore_ascii_case(cell)) {
            self.inputs.push(Row { cell: cell.to_owned(), ..Row::default() });
            let r = self.inputs.last_mut().unwrap();
            r.min = "0".into();
            r.max = "1".into();
            r.step = "0.01".into();
        }
        let r = self.inputs.iter_mut().find(|r| r.cell.eq_ignore_ascii_case(cell)).unwrap();
        r.selected = true;
        if let Some(l) = label.filter(|l| !l.is_empty()) {
            r.label = l.to_owned();
        }
        if let Some((a, b, c)) = range {
            (r.min, r.max, r.step) = (a.to_owned(), b.to_owned(), c.to_owned());
        }
    }

    fn pick_output(&mut self, cell: &str, label: Option<&str>) {
        if !self.outputs.iter().any(|r| r.cell.eq_ignore_ascii_case(cell)) {
            self.outputs.push(Row { cell: cell.to_owned(), ..Row::default() });
        }
        let r = self.outputs.iter_mut().find(|r| r.cell.eq_ignore_ascii_case(cell)).unwrap();
        r.selected = true;
        if let Some(l) = label.filter(|l| !l.is_empty()) {
            r.label = l.to_owned();
        }
    }

    /// Test hook / script commands (`window.__appCmd`):
    /// `input:<cell>|<label>|<min>|<max>|<step>`, `output:<cell>|<label>`, `mode:live|snapshot`, `approve:all`, `confirm`,
    /// `names:on`, `build`, `export`, `publish`, `close`.
    pub fn apply_command(&mut self, cmd: &str, now: f64) -> Action {
        let (head, rest) = cmd.split_once(':').unwrap_or((cmd, ""));
        let parts: Vec<&str> = rest.split('|').collect();
        match head {
            "input" if !parts[0].is_empty() => {
                let range = (parts.len() >= 5).then(|| (parts[2], parts[3], parts[4]));
                self.pick_input(parts[0], parts.get(1).copied(), range);
                self.touch(now);
            }
            "output" if !parts[0].is_empty() => {
                self.pick_output(parts[0], parts.get(1).copied());
                self.touch(now);
            }
            "mode" => {
                self.mode = if rest == "snapshot" { Mode::Snapshot } else { Mode::Live };
                self.touch(now);
            }
            "approve" if rest == "all" => {
                if let Some(p) = &self.preview {
                    self.approved.extend(p.slice.constants.iter().map(|c| c.cell.clone()));
                }
                self.touch(now);
            }
            "confirm" => self.confirmed = true,
            "names" => {
                self.share_name = rest != "off";
                self.touch(now);
            }
            "build" => return Action::Build,
            "export" => return Action::Export,
            "publish" => return Action::Publish,
            "close" => self.open = false,
            _ => {}
        }
        Action::None
    }

    fn run_preview(&mut self, ctx: &egui::Context) {
        if !self.has_picks() || self.field_problem().is_some() {
            self.previewed = None;
            self.preview = None;
            return;
        }
        let req = self.request(true).to_string();
        if self.previewed.as_deref() == Some(&req) {
            return;
        }
        self.seq += 1;
        self.previewing = true;
        self.previewed = Some(req.clone());
        dispatch(Op::Build(req), TAG_PREVIEW + self.seq, self.events.clone(), ctx);
    }

    fn build(&mut self, ctx: &egui::Context) {
        if !self.can_build() {
            return;
        }
        self.building = true;
        self.built = None;
        self.error = None;
        self.exported = None;
        self.link = None;
        dispatch(Op::Build(self.request(false).to_string()), TAG_BUILD, self.events.clone(), ctx);
    }

    fn pump(&mut self) {
        loop {
            let ev = self.events.borrow_mut().pop_front();
            let Some((tag, reply)) = ev else { break };
            match tag {
                t if t == TAG_SUGGEST => {
                    self.suggesting = false;
                    match parse::<SuggestReply>(reply) {
                        Ok(r) if r.ok => {
                            self.inputs = r.inputs.iter().map(Row::input).collect();
                            self.outputs = r.outputs.iter().map(Row::output).collect();
                        }
                        Ok(r) => self.error = Some(if r.error.is_empty() { "Could not read this sheet.".to_owned() } else { r.error }),
                        Err(e) => self.error = Some(e),
                    }
                }
                t if t == TAG_BUILD => {
                    self.building = false;
                    match parse::<BuildReply>(reply) {
                        Ok(r) if r.ok => {
                            self.built_for = Some(self.request(false).to_string());
                            self.built = Some(r);
                        }
                        Ok(r) => self.error = Some(r.errors.join(" ")),
                        Err(e) => self.error = Some(e),
                    }
                }
                t if t == TAG_EXPORT || t == TAG_PUBLISH => {
                    self.sending = false;
                    match parse::<SendReply>(reply) {
                        Ok(r) if r.ok && t == TAG_EXPORT => self.exported = Some(r.filename),
                        Ok(r) if r.ok => self.link = Some(r.link),
                        Ok(r) => self.error = Some(r.error),
                        Err(e) => self.error = Some(e),
                    }
                }
                t if t == TAG_PREVIEW + self.seq => {
                    self.previewing = false;
                    match parse::<BuildReply>(reply) {
                        Ok(r) => {
                            // the dialog drops what the user approved of values the app no longer carries
                            let carried: BTreeSet<&String> = r.slice.constants.iter().map(|c| &c.cell).collect();
                            self.approved.retain(|c| carried.contains(c));
                            // a different list of values to read is a different thing to confirm
                            if self.preview.as_ref().is_none_or(|old| old.slice.constants.iter().map(|c| &c.cell).collect::<BTreeSet<_>>() != carried) {
                                self.confirmed = false;
                            }
                            self.preview = Some(r);
                        }
                        Err(e) => {
                            self.preview = None;
                            self.error = Some(e);
                        }
                    }
                }
                _ => {} // a reply to a preview that has since been replaced
            }
        }
    }

    fn send(&mut self, ctx: &egui::Context, publish: bool) {
        if !self.can_send() {
            return;
        }
        self.sending = true;
        self.error = None;
        if publish {
            self.link = None;
            dispatch(Op::Publish, TAG_PUBLISH, self.events.clone(), ctx);
        } else {
            self.exported = None;
            dispatch(Op::Export, TAG_EXPORT, self.events.clone(), ctx);
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn poll_hook(&mut self, ctx: &egui::Context, first_sheet: Option<(String, String)>) {
        let now = ctx.input(|i| i.time);
        if let Some(cmd) = take_hook("__appCmd") {
            if cmd == "open" {
                if let Some((id, name)) = &first_sheet {
                    self.start(ctx, id, name);
                }
            } else {
                match self.apply_command(&cmd, now) {
                    Action::Build => {
                        self.run_preview(ctx);
                        self.build(ctx);
                    }
                    Action::Export => self.send(ctx, false),
                    Action::Publish => self.send(ctx, true),
                    Action::None => {}
                }
            }
        }
        let p = self.preview.as_ref();
        publish_state(
            "__app",
            &json!({
                "open": self.open, "suggesting": self.suggesting, "previewing": self.previewing, "building": self.building,
                "error": self.error, "mode": self.mode.as_str(), "canBuild": self.can_build(), "built": self.is_built(),
                "exported": self.exported, "link": self.link, "confirmed": self.confirmed,
                "inputs": self.inputs.iter().map(|r| json!({"cell": r.cell, "label": r.label, "selected": r.selected})).collect::<Vec<_>>(),
                "outputs": self.outputs.iter().map(|r| json!({"cell": r.cell, "label": r.label, "selected": r.selected})).collect::<Vec<_>>(),
                "previewErrors": p.map(|p| p.errors.clone()), "warnings": p.map(|p| p.warnings.clone()),
                "constants": p.map(|p| p.slice.constants.iter().map(|c| c.cell.clone()).collect::<Vec<_>>()),
                "needsApproval": self.constants_unapproved().iter().map(|c| c.cell.clone()).collect::<Vec<_>>(),
                "htmlBytes": self.built.as_ref().map(|b| b.html_bytes), "estimateBytes": p.map(|p| p.estimate.html_bytes),
                "snapshot": self.snapshot_estimate().bytes,
            }),
        );
    }

    /// Draw the dialog (a floating window) when it is open. `first_sheet` is the first ready spreadsheet (test hook "open").
    pub fn ui(&mut self, ctx: &egui::Context, first_sheet: Option<(String, String)>) {
        self.pump();
        #[cfg(target_arch = "wasm32")]
        self.poll_hook(ctx, first_sheet);
        #[cfg(not(target_arch = "wasm32"))]
        let _ = first_sheet;
        if !self.open {
            return;
        }
        let now = ctx.input(|i| i.time);
        if self.previewed.as_deref() != Some(&self.request(true).to_string()) {
            if now - self.edited_at >= DEBOUNCE_SECS {
                self.run_preview(ctx);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(DEBOUNCE_SECS));
            }
        }
        let mut open = true;
        let tall = (ctx.content_rect().height() - 90.0).clamp(300.0, 760.0);
        egui::Window::new("Make an app from this sheet").open(&mut open).default_width(580.0).default_height(tall).collapsible(false).show(ctx, |ui| {
            egui::ScrollArea::vertical().id_salt("app_export_scroll").max_height(tall - 40.0).auto_shrink([false, true]).show(ui, |ui| self.contents(ui, ctx, now));
        });
        if !open {
            self.open = false;
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: f64) {
        ui.weak(format!("From {}. The app is a single HTML file that works offline, with no server.", crate::apps::docs_chat::clean_line(&self.file_name, 60)));
        if self.suggesting {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the sheet…");
            });
        }
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, crate::apps::docs_chat::clean_line(e, 400));
        }
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("Title");
            changed |= ui.add(egui::TextEdit::singleline(&mut self.title).desired_width(260.0)).changed();
        });
        ui.separator();
        ui.label(egui::RichText::new("1. What can people change? (inputs)").strong());
        if self.inputs.is_empty() && !self.suggesting {
            ui.weak("No typed-in numbers feeding formulas were found. Type a cell below, such as Inputs!B2.");
        }
        for (i, r) in self.inputs.iter_mut().enumerate() {
            ui.push_id(("in", i), |ui| {
                changed |= ui.checkbox(&mut r.selected, format!("{} ({} = {})", if r.label.is_empty() { "unlabelled" } else { &r.label }, r.cell, shown_text(r.value))).changed();
                if r.selected {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.label("Name");
                        changed |= ui.add(egui::TextEdit::singleline(&mut r.label).desired_width(120.0)).changed();
                        for (name, field) in [("from", &mut r.min), ("to", &mut r.max), ("step", &mut r.step)] {
                            ui.label(name);
                            changed |= ui.add(egui::TextEdit::singleline(field).desired_width(56.0)).changed();
                        }
                    });
                    if let Some(e) = r.range_error() {
                        ui.horizontal(|ui| {
                            ui.add_space(22.0);
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        });
                    }
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label("Another cell");
            ui.add(egui::TextEdit::singleline(&mut self.custom_in).desired_width(120.0).hint_text("Sheet!B2"));
            if ui.small_button("Add input").clicked() && !self.custom_in.trim().is_empty() {
                let c = std::mem::take(&mut self.custom_in);
                self.pick_input(c.trim(), None, None);
                changed = true;
            }
        });
        ui.separator();
        ui.label(egui::RichText::new("2. What should it show? (outputs)").strong());
        for (i, r) in self.outputs.iter_mut().enumerate() {
            ui.push_id(("out", i), |ui| {
                changed |= ui.checkbox(&mut r.selected, format!("{} ({} = {})", if r.label.is_empty() { "unlabelled" } else { &r.label }, r.cell, shown_text(r.value))).changed();
                if r.selected {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.label("Name");
                        changed |= ui.add(egui::TextEdit::singleline(&mut r.label).desired_width(160.0)).changed();
                    });
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label("Another cell");
            ui.add(egui::TextEdit::singleline(&mut self.custom_out).desired_width(120.0).hint_text("Sheet!B6"));
            if ui.small_button("Add output").clicked() && !self.custom_out.trim().is_empty() {
                let c = std::mem::take(&mut self.custom_out);
                self.pick_output(c.trim(), None);
                changed = true;
            }
        });
        ui.separator();
        ui.label(egui::RichText::new("3. How should it run?").strong());
        changed |= ui.radio_value(&mut self.mode, Mode::Live, "Live").changed();
        ui.weak(LIVE_NOTE);
        changed |= ui.radio_value(&mut self.mode, Mode::Snapshot, "Snapshot").changed();
        ui.weak(SNAPSHOT_NOTE);
        changed |= ui.checkbox(&mut self.share_name, "Show sheet names in the file").changed();
        if changed {
            self.touch(now);
        }

        ui.separator();
        self.preview_section(ui, &mut changed, now);
        if changed {
            self.touch(now);
        }

        ui.separator();
        ui.horizontal(|ui| {
            let can = self.can_build();
            if ui.add_enabled(can, egui::Button::new("Build app")).clicked() {
                self.build(ctx);
            }
            if self.previewing || self.building || self.sending {
                ui.spinner();
            }
        });
        if self.is_built() {
            if let Some(b) = &self.built {
                ui.label(format!("Built. File size: {}.", format_bytes(b.html_bytes)));
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(self.can_send(), egui::Button::new("Download HTML")).on_hover_text(FILE_WARNING).clicked() {
                    self.send(ctx, false);
                }
                if ui.add_enabled(self.can_send(), egui::Button::new("Publish link")).on_hover_text("An encrypted copy on pocagi.com; the key stays in the link").clicked() {
                    self.send(ctx, true);
                }
            });
            ui.weak(FILE_WARNING);
        }
        if let Some(f) = &self.exported {
            ui.label(format!("Saved {f}. {FILE_WARNING}"));
        }
        if let Some(link) = self.link.clone() {
            let mut l = link.clone();
            ui.add(egui::TextEdit::singleline(&mut l).desired_width(f32::INFINITY));
            if ui.button("Copy link").clicked() {
                ctx.copy_text(link);
            }
            ui.weak("Anyone who has the whole link can open this app.");
        }
    }

    fn preview_section(&mut self, ui: &mut egui::Ui, changed: &mut bool, now: f64) {
        let _ = now;
        if !self.has_picks() {
            ui.weak("Pick at least one input and one output.");
            return;
        }
        if let Some(p) = self.field_problem() {
            ui.colored_label(ui.visuals().error_fg_color, p);
            return;
        }
        if self.mode == Mode::Snapshot {
            let local = self.snapshot_estimate();
            let est = self.preview.as_ref().map(|p| p.estimate.snapshot.clone()).filter(|e| e.combos > 0).unwrap_or(local);
            let outs = Self::selected(&self.outputs).count();
            ui.label(format!("Snapshot grid: {} combinations x {} output{} = {} of data.", est.combos, outs, if outs == 1 { "" } else { "s" }, format_bytes(est.bytes)));
            if let Some(p) = &self.preview {
                if p.estimate.html_bytes > 0 && est.ok {
                    ui.label(egui::RichText::new(format!("The file will be about {}.", format_bytes(p.estimate.html_bytes))).strong());
                }
            }
            if let Some(r) = &est.reason {
                ui.colored_label(ui.visuals().error_fg_color, r);
            }
        }
        if self.previewing && self.preview.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking what the app needs…");
            });
        }
        let Some(p) = self.preview.clone() else { return };
        for e in &p.errors {
            ui.colored_label(ui.visuals().error_fg_color, crate::apps::docs_chat::clean_line(e, 400));
        }
        for w in &p.warnings {
            ui.colored_label(ui.visuals().warn_fg_color, crate::apps::docs_chat::clean_line(w, 400));
        }
        if self.mode == Mode::Snapshot && !p.slice.constants.is_empty() {
            ui.label(egui::RichText::new("Typed-in values behind the results").strong());
            ui.colored_label(ui.visuals().warn_fg_color, SNAPSHOT_CONSTANTS_WARNING);
            self.constants_list(ui, p.slice.constants.clone(), changed);
            ui.checkbox(&mut self.confirmed, "I have read this list. I understand the precomputed results may reveal these values to anyone with the file.");
        }
        if self.mode == Mode::Live && p.slice.cells > 0 {
            ui.label(egui::RichText::new(format!("What goes into the file ({} cells, {})", p.slice.cells, p.slice.functions.join(", "))).strong());
            ui.colored_label(ui.visuals().warn_fg_color, LIVE_WARNING);
            if p.estimate.html_bytes > 0 {
                ui.label(format!("The file will be about {}.", format_bytes(p.estimate.html_bytes)));
            }
            if !p.slice.constants.is_empty() {
                ui.label("Typed-in values from your sheet (approve each one):");
                self.constants_list(ui, p.slice.constants.clone(), changed);
            }
            if !p.slice.formulas.is_empty() {
                egui::CollapsingHeader::new(format!("Formulas ({})", p.slice.formulas.len())).default_open(p.slice.formulas.len() <= 6).show(ui, |ui| {
                    for f in p.slice.formulas.iter().take(40) {
                        ui.label(egui::RichText::new(format!("{} =  {}", f.cell, crate::apps::docs_chat::clean_line(&f.f, 120))).monospace().small());
                    }
                    if p.slice.formulas.len() > 40 {
                        ui.weak(format!("… and {} more", p.slice.formulas.len() - 40));
                    }
                });
            }
            ui.checkbox(&mut self.confirmed, "I have read this list. I understand these values and formulas are in the file for anyone to read.");
        }
    }
}

// ------------------------------------------------------------------------------------------------ bridge

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = appSuggest)]
        pub fn app_suggest(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = appBuild)]
        pub fn app_build(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = exportHtml)]
        pub fn export_html() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch)]
        pub fn publish(json: &str) -> Result<js_sys::Promise, JsValue>;
    }

    pub async fn text(p: Result<js_sys::Promise, JsValue>) -> Result<String, String> {
        let p = p.map_err(|_| "The share bridge is not loaded.".to_owned())?;
        let v = wasm_bindgen_futures::JsFuture::from(p).await.map_err(|e| e.as_string().unwrap_or_else(|| "The app builder failed.".to_owned()))?;
        Ok(v.as_string().unwrap_or_default())
    }
}

/// Run one bridge call and push `(tag, reply text)`. Off the web there is no bridge.
fn dispatch(op: Op, tag: u64, out: Events, ctx: &egui::Context) {
    #[cfg(target_arch = "wasm32")]
    {
        let ctx = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let p = match &op {
                Op::Suggest(j) => js::app_suggest(j),
                Op::Build(j) => js::app_build(j),
                Op::Export => js::export_html(),
                Op::Publish => js::publish(&json!({"target": "server"}).to_string()),
            };
            let r = js::text(p).await;
            out.borrow_mut().push_back((tag, r));
            ctx.request_repaint();
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = op;
        out.borrow_mut().push_back((tag, Err("Making an app needs the browser build.".to_owned())));
        ctx.request_repaint();
    }
}

/// Test hook: `window.<name>` is read once and cleared; returns the command.
#[cfg(target_arch = "wasm32")]
fn take_hook(name: &str) -> Option<String> {
    let g = js_sys::global();
    let v = js_sys::Reflect::get(&g, &name.into()).ok()?.as_string()?;
    let _ = js_sys::Reflect::set(&g, &name.into(), &wasm_bindgen::JsValue::NULL);
    Some(v)
}

/// Mirror state for the browser tests (`window.<name>` = JSON string).
#[cfg(target_arch = "wasm32")]
fn publish_state(name: &str, v: &Value) {
    let _ = js_sys::Reflect::set(&js_sys::global(), &name.into(), &wasm_bindgen::JsValue::from_str(&v.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> AppExportPanel {
        let mut p = AppExportPanel { open: true, file: "f1".into(), file_name: "loan.xlsx".into(), title: "Loan".into(), ..Default::default() };
        p.inputs = vec![Row::input(&Candidate { cell: "Inputs!B2".into(), label: "Rate".into(), value: 0.0925, uses: 61 }), Row::input(&Candidate { cell: "Inputs!B3".into(), label: "Months".into(), value: 60.0, uses: 2 })];
        p.outputs = vec![Row::output(&Candidate { cell: "Inputs!B4".into(), label: "EMI".into(), value: 52199.7, uses: 0 })];
        p
    }
    fn reply(constants: &[&str], errors: &[&str]) -> BuildReply {
        BuildReply {
            ok: errors.is_empty(),
            errors: errors.iter().map(|s| s.to_string()).collect(),
            slice: SliceInfo { cells: 4, functions: vec!["PMT".into()], constants: constants.iter().map(|c| Constant { cell: (*c).into(), label: "x".into(), value: json!(1) }).collect(), formulas: vec![] },
            ..Default::default()
        }
    }
    /// A panel past its preview: the request it shows is the current one.
    fn previewed(mut p: AppExportPanel, r: BuildReply) -> AppExportPanel {
        p.preview = Some(r);
        p.previewed = Some(p.request(true).to_string());
        p
    }

    #[test]
    fn candidate_values_are_shown_short() {
        assert_eq!(shown_text(52199.745736835), "52199.7457");
        assert_eq!(shown_text(60.0), "60");
        assert_eq!(shown_text(0.0925), "0.0925");
        assert_eq!(shown_text(0.00001), "0");
        assert_eq!(shown_text(-0.00001), "0");
        assert_eq!(shown_text(2_500_000.0), "2500000");
    }

    #[test]
    fn steps_are_one_two_five() {
        assert_eq!(nice_step(0.0, 100.0), 1.0);
        assert_eq!(nice_step(0.0, 1.0), 0.01);
        assert_eq!(nice_step(0.0, 150.0), 2.0);
        assert_eq!(nice_step(0.0, 400.0), 5.0);
        assert_eq!(nice_step(3.0, 3.0), 1.0);
        assert_eq!(nice_step(f64::NAN, 1.0), 1.0);
    }

    #[test]
    fn default_ranges_contain_the_value_on_whole_steps() {
        for v in [0.0925, 60.0, 2_500_000.0, 7.0, -40.0, 0.0, 1e-4] {
            let (lo, hi, st) = default_range(v);
            assert!(lo <= v && v <= hi, "{v}: {lo}..{hi}");
            assert!(st > 0.0 && ((lo / st).round() * st - lo).abs() < 1e-6 * st.max(1e-9) + 1e-9, "{v}: {lo} step {st}");
            assert!((hi - lo) / st <= 2000.0, "{v}");
        }
        assert_eq!(default_range(60.0), (30.0, 90.0, 1.0));
        let (lo, hi, st) = default_range(0.0925);
        assert!((lo - 0.046).abs() < 1e-9 && (hi - 0.139).abs() < 1e-9 && (st - 0.001).abs() < 1e-12, "{lo} {hi} {st}");
    }

    #[test]
    fn snapshot_size_matches_the_js_rules() {
        assert_eq!(estimate_snapshot(&[(0.06, 0.12, 0.005), (12.0, 60.0, 12.0)], 2), SnapshotEstimate { combos: 65, bytes: 65 * 2 * 8, ok: true, reason: None });
        assert_eq!(axis_points(0.0, 1.0, 0.1), 11);
        assert!(!estimate_snapshot(&[], 1).ok);
        assert!(!estimate_snapshot(&[(0.0, 1.0, 0.0)], 1).ok);
        assert!(!estimate_snapshot(&[(2.0, 1.0, 0.1)], 1).ok);
        assert!(!estimate_snapshot(&[(0.0, 1.0, 0.1); 4], 1).ok, "four axes");
        let over = estimate_snapshot(&[(0.0, 200.0, 1.0), (0.0, 200.0, 1.0)], 1);
        assert!(!over.ok && over.combos == 40_401 && over.reason.as_deref().unwrap().contains("over the limit"));
        let big = estimate_snapshot(&[(0.0, 120.0, 1.0), (0.0, 120.0, 1.0)], 5); // 14641 x 5 x 8 = 585 KB
        assert!(!big.ok && big.reason.unwrap().contains("KB"));
        assert!(estimate_snapshot(&[(0.0, 120.0, 1.0), (0.0, 120.0, 1.0)], 4).ok);
    }

    #[test]
    fn the_request_carries_only_what_is_picked() {
        let mut p = panel();
        assert!(!p.has_picks());
        assert_eq!(p.apply_command("input:Inputs!B2|Interest rate|0.01|0.2|0.0005", 1.0), Action::None);
        p.apply_command("output:Inputs!B4|Monthly EMI", 1.0);
        let r = p.request(true);
        assert_eq!(r["file"], "f1");
        assert_eq!(r["mode"], "live");
        assert_eq!(r["dryRun"], true);
        assert_eq!(r["inputs"], json!([{"cell": "Inputs!B2", "label": "Interest rate", "min": 0.01, "max": 0.2, "step": 0.0005}]));
        assert_eq!(r["outputs"], json!([{"cell": "Inputs!B4", "label": "Monthly EMI"}]));
        assert!(r.get("axes").is_none());
        p.apply_command("mode:snapshot", 2.0);
        let r = p.request(false);
        assert_eq!(r["dryRun"], false);
        assert_eq!(r["axes"], json!([{"cell": "Inputs!B2", "from": 0.01, "to": 0.2, "step": 0.0005}]));
        // a cell that was not a candidate becomes a row
        p.apply_command("input:Other!C9", 3.0);
        assert!(p.inputs.iter().any(|r| r.cell == "Other!C9" && r.selected));
        // garbage never panics and never changes the picks
        for c in ["", "input:", "output:", "nonsense", "mode", "approve:none"] {
            p.apply_command(c, 4.0);
        }
        assert_eq!(p.request(true)["inputs"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_bad_range_blocks_building_before_the_worker_is_asked() {
        let mut p = panel();
        p.apply_command("input:Inputs!B2|Rate|0.2|0.01|0.001", 0.0);
        p.apply_command("output:Inputs!B4|EMI", 0.0);
        assert!(p.field_problem().unwrap().contains("min below max"));
        p.apply_command("input:Inputs!B2|Rate|0.01|0.05|0.001", 0.0);
        assert!(p.field_problem().unwrap().contains("outside the range"), "the sheet's value 0.0925 is not in 0.01..0.05");
        p.apply_command("input:Inputs!B2|Rate|0.01|0.2|abc", 0.0);
        assert!(p.field_problem().unwrap().contains("numbers only"));
        p.apply_command("input:Inputs!B2|Rate|0.01|0.2|0.001", 0.0);
        assert_eq!(p.field_problem(), None);
    }

    #[test]
    fn live_needs_every_value_approved_and_the_warning_read() {
        let mut p = panel();
        p.apply_command("input:Inputs!B2|Rate|0.01|0.2|0.001", 0.0);
        p.apply_command("output:Inputs!B4|EMI", 0.0);
        assert!(!p.can_build(), "no preview yet");
        let mut p = previewed(p, reply(&["Inputs!B1", "Inputs!B3"], &[]));
        assert!(!p.can_build());
        assert_eq!(p.constants_unapproved().len(), 2);
        p.approved.insert("Inputs!B1".into());
        p.confirmed = true;
        assert!(!p.can_build(), "one value still unapproved");
        p.apply_command("approve:all", 1.0);
        p.previewed = Some(p.request(true).to_string()); // the preview answers the new request
        assert!(p.constants_unapproved().is_empty());
        p.confirmed = false;
        assert!(!p.can_build(), "warning not acknowledged");
        p.confirmed = true;
        assert!(p.can_build());
        // a refusal from the worker blocks it
        p.preview.as_mut().unwrap().errors.push("cannot run in an app".into());
        assert!(!p.can_build());
    }

    #[test]
    fn snapshot_needs_approved_constants_and_a_grid_that_fits() {
        let mut p = panel();
        p.apply_command("mode:snapshot", 0.0);
        p.apply_command("input:Inputs!B2|Rate|0.06|0.12|0.005", 0.0);
        p.apply_command("output:Inputs!B4|EMI", 0.0);
        let mut p = previewed(p, reply(&["Inputs!B1"], &[]));
        assert!(!p.can_build(), "a grid can reveal =B7*B1's B7: each typed-in value needs approval");
        assert_eq!(p.constants_unapproved().len(), 1);
        p.apply_command("approve:all", 1.0);
        p.previewed = Some(p.request(true).to_string());
        assert!(!p.can_build(), "list not confirmed");
        p.confirmed = true;
        assert!(p.can_build());
        p.apply_command("input:Inputs!B2|Rate|0.01|0.2|0.0000001", 0.0);
        p.previewed = Some(p.request(true).to_string());
        assert!(!p.can_build(), "too many points");
    }

    #[test]
    fn editing_after_a_build_invalidates_it_and_a_stale_preview_cannot_build() {
        let mut p = panel();
        p.apply_command("input:Inputs!B2|Rate|0.01|0.2|0.001", 0.0);
        p.apply_command("output:Inputs!B4|EMI", 0.0);
        p.apply_command("mode:snapshot", 0.0);
        let mut p = previewed(p, reply(&[], &[]));
        p.built_for = Some(p.request(false).to_string());
        p.built = Some(BuildReply { ok: true, html_bytes: 1234, ..Default::default() });
        assert!(p.is_built() && p.can_send());
        p.apply_command("output:Inputs!B4|Renamed", 5.0);
        assert!(!p.is_built() && !p.can_send(), "the label changed");
        assert!(!p.can_build(), "the preview is for the old request");
    }

    #[test]
    fn replies_parse_and_ignore_new_fields() {
        let b: BuildReply = serde_json::from_str(r#"{"ok":false,"errors":["x"],"needsApproval":["Inputs!B1"],"mode":"live","extra":1,"slice":{"cells":4,"functions":["PMT"],"constants":[{"cell":"Inputs!B1","label":"Loan amount","value":2500000}],"formulas":[{"cell":"Inputs!B4","f":"-PMT(B2/12,B3,B1)","label":"EMI"}]},"estimate":{"htmlBytes":30000,"snapshot":{"combos":13,"bytes":104,"ok":true,"reason":null}},"matchRate":1}"#).unwrap();
        assert_eq!(b.needs_approval, vec!["Inputs!B1"]);
        assert_eq!(b.slice.constants[0].label, "Loan amount");
        assert_eq!(value_text(&b.slice.constants[0].value), "2500000");
        assert_eq!(b.estimate.html_bytes, 30000);
        assert!(b.estimate.snapshot.ok);
        assert_eq!(b.match_rate, Some(1.0));
        assert!(parse::<BuildReply>(Err("boom".into())).is_err());
        assert!(parse::<BuildReply>(Ok("nope".into())).is_err());
        let s: SuggestReply = serde_json::from_str(r#"{"ok":true,"inputs":[{"cell":"A!B1","label":"Rate","value":0.09,"uses":3}],"outputs":[]}"#).unwrap();
        assert_eq!(s.inputs[0].uses, 3);
    }

    #[test]
    fn a_new_preview_drops_approvals_for_values_that_left_the_slice() {
        let mut p = panel();
        p.approved.extend(["Inputs!B1".to_owned(), "Gone!Z9".to_owned()]);
        p.seq = 3;
        p.events.borrow_mut().push_back((TAG_PREVIEW + 3, Ok(serde_json::to_string(&json!({"ok": true, "slice": {"constants": [{"cell": "Inputs!B1", "label": "", "value": 1}]}})).unwrap())));
        p.events.borrow_mut().push_back((TAG_PREVIEW + 2, Ok("{\"ok\":true}".into()))); // stale: ignored
        p.pump();
        assert_eq!(p.approved.iter().collect::<Vec<_>>(), vec!["Inputs!B1"]);
        assert!(p.preview.is_some() && !p.previewing);
    }
}
