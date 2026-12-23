//! Benchmarking circles: the "Circles" section of the Documents panel (pocagi spec S1).
//!
//! The protocol lives in JS (`pocagi src/docs/circle.js`, bridge `globalThis.pocagiCircles`). This module is the view:
//! it reads the bridge's cached state (`call({"op":"state"})`, a JSON string that only changes when something happened)
//! and sends commands (`call({"op":"cmd", ...})`, the outcome appears in `state.last`). Everything that decides what the
//! screen says is a plain function, tested on the host; only [`bridge_call`] is wasm-only.
//!
//! What the person can do: create a circle (owner), invite members with a link, accept an invite, approve or remove
//! members, pick which of their own columns answers each catalogue question (and explicitly allow that column), start a
//! round, read the result or the reason it was abandoned. The collusion warning is always on screen.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{json, Value};

use super::docs_chat::clean_line;

/// Members a circle needs before a round can start (spec S1: five, never the bare three).
pub const MIN_MEMBERS: usize = 5;

/// What the person must be told in every circle: n-1 colluders can recover one value.
pub const COLLUSION_WARNING: &str =
    "If everyone else in this circle compares notes, they can work out your number. Only invite organisations you trust.";

// ---------------------------------------------------------------------------
// The bridge state (field names are the bridge's, camelCase)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Question {
    pub id: String,
    pub label: String,
    pub column: String,
    pub stat: String,
    pub lo: f64,
    pub hi: f64,
    pub step: f64,
    pub filter: Option<QFilter>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct QFilter {
    pub col: String,
    pub value: Value,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Member {
    pub key: String,
    pub label: String,
    pub me: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct RoundResult {
    pub value: f64,
    pub answered: u32,
    pub participants: u32,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct RoundView {
    pub id: String,
    pub q: String,
    pub status: String,
    pub reason: Option<String>,
    pub joined: u32,
    pub of: u32,
    pub seconds_left: u32,
    pub result: Option<RoundResult>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Published {
    pub q: String,
    pub label: String,
    pub stat: String,
    pub value: f64,
    pub answered: u32,
    pub participants: u32,    /// Another member reported different inputs for this round: treat the number with caution.
    pub disputed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Circle {
    pub id: String,
    pub name: String,
    pub role: String,
    pub status: String,
    pub label: String,
    pub epoch: u32,
    pub members: Vec<Member>,
    pub questions: Vec<Question>,
    pub pending: Vec<Member>,
    pub results: Vec<Published>,
    pub round: Option<RoundView>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FileView {
    pub id: String,
    pub name: String,
    pub columns: Vec<String>,
    pub shared: bool,
    pub allowed: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Last {
    pub ok: bool,
    pub message: String,
    pub invite: Option<String>,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct View {
    pub connected: bool,
    pub peers: u32,
    pub circles: Vec<Circle>,
    pub files: Vec<FileView>,
    pub mapping: HashMap<String, HashMap<String, String>>,
    pub presets: Vec<Question>,
    pub last: Option<Last>,
    pub pending_invite: Option<String>,
}

/// The bridge's state JSON; an empty or broken string is "no bridge on this page".
pub fn parse_view(json: &str) -> Option<View> {
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str(json).ok()
}

// ---------------------------------------------------------------------------
// What the screen says
// ---------------------------------------------------------------------------

/// A number the way the question's own step shows it (no more decimals than the rounding step has).
pub fn format_value(stat: &str, value: f64, step: f64) -> String {
    let decimals = if step > 0.0 && step < 1.0 { (-step.log10() - 1e-9).ceil().max(0.0) as usize } else { 0 };
    let n = format!("{value:.decimals$}");
    if stat == "count" {
        format!("{n} rows in total")
    } else {
        n
    }
}

/// "Gross margin (%): mean of your column Gross margin, range 0 to 100, published to 0.1".
pub fn question_line(q: &Question, column: &str) -> String {
    let what = match q.stat.as_str() {
        "mean" => format!("mean of your column {column}"),
        "sum" => format!("sum of your column {column}"),
        _ => "number of your rows".to_owned(),
    };
    let filt = q.filter.as_ref().map(|f| format!(" where {} = {}", f.col, f.value.to_string().trim_matches('"'))).unwrap_or_default();
    format!("{}: {what}{filt}; range {} to {}; published to the nearest {}", clean_line(&q.label, 60), q.lo, q.hi, q.step)
}

/// Why an abandoned round stopped. Nothing is published in any of these cases.
pub fn abort_text(reason: &str) -> String {
    let why = match reason {
        "timeout" => "someone did not answer in time",
        "declined" => "a member could not take part right now (for example the members changed too little since this was last asked)",
        "bad_contribution" | "duplicate" | "bad_join" => "a contribution was missing or invalid",
        "below_minimum" => "fewer than 5 members could answer from their own data",
        "stale_epoch" => "the member list changed",
        _ => "it could not finish",
    };
    format!("Round stopped: {why}. Nothing was published.")
}

/// One line for a round's state.
pub fn round_text(q: Option<&Question>, r: &RoundView) -> String {
    match r.status.as_str() {
        "joining" => format!("Waiting for members: {} of {} ready ({} s left)", r.joined, r.of, r.seconds_left),
        "contributed" => format!("Your masked answer was sent. Waiting for everyone's masked answers ({} s left)", r.seconds_left),
        "done" => match (&r.result, q) {
            (Some(res), Some(q)) => format!(
                "Result: {} (from {} of {} members)",
                format_value(&q.stat, res.value, q.step),
                res.answered,
                res.participants
            ),
            (Some(res), None) => format!("Result: {} (from {} of {} members)", res.value, res.answered, res.participants),
            _ => "Done.".to_owned(),
        },
        "aborted" => abort_text(r.reason.as_deref().unwrap_or("")),
        _ => String::new(),
    }
}

/// Why "Start round" is off, or `None` when it can start.
pub fn start_blocked(c: &Circle) -> Option<String> {
    if c.status != "active" {
        return Some("You are not an active member of this circle.".to_owned());
    }
    if c.members.len() < MIN_MEMBERS {
        return Some(format!("A circle needs at least {MIN_MEMBERS} members; this one has {}.", c.members.len()));
    }
    if c.round.as_ref().is_some_and(|r| r.status == "joining" || r.status == "contributed") {
        return Some("A round is already running.".to_owned());
    }
    None
}

/// The column of my own workbook that answers `q` in circle `circle`: my mapping, else the owner's column name.
pub fn column_for(view: &View, circle: &str, q: &Question) -> String {
    view.mapping.get(circle).and_then(|m| m.get(&q.id)).cloned().unwrap_or_else(|| q.column.clone())
}

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Is `column` on the allowlist of some file that answers peers (so a round can use it)?
pub fn column_usable(files: &[FileView], column: &str) -> bool {
    files.iter().any(|f| f.shared && f.allowed.iter().any(|a| same(a, column)))
}

/// A file that has `column` but has not allowed it yet: the target of "Allow this column".
pub fn allow_target<'a>(files: &'a [FileView], column: &str) -> Option<&'a FileView> {
    files.iter().find(|f| f.columns.iter().any(|c| same(c, column)) && !(f.shared && f.allowed.iter().any(|a| same(a, column))))
}

/// Every distinct column across my workbooks, for the picker.
pub fn all_columns(files: &[FileView]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for f in files {
        for c in &f.columns {
            if !v.iter().any(|x| same(x, c)) {
                v.push(c.clone());
            }
        }
    }
    v
}

// ---- commands

pub fn cmd(op: &str, fields: Value) -> String {
    let mut obj = fields.as_object().cloned().unwrap_or_default();
    obj.insert("op".into(), json!(op));
    json!({"op": "cmd", "cmd": Value::Object(obj)}).to_string()
}

/// The create command for the form, or what is missing.
pub fn create_cmd(name: &str, label: &str, presets: &[Question], picked: &[bool]) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("Give the circle a name.".into());
    }
    if label.trim().is_empty() {
        return Err("Say which organisation you are (the other members see this).".into());
    }
    let questions: Vec<Value> = presets
        .iter()
        .zip(picked)
        .filter(|(_, on)| **on)
        .map(|(q, _)| json!({"id": q.id, "label": q.label, "column": q.column, "stat": q.stat, "lo": q.lo, "hi": q.hi, "step": q.step}))
        .collect();
    if questions.is_empty() {
        return Err("Pick at least one question for the circle.".into());
    }
    Ok(cmd("create", json!({"name": name.trim(), "label": label.trim(), "questions": questions})))
}

// ---------------------------------------------------------------------------
// The bridge (wasm only)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = pocagiCircles, catch, js_name = call)]
        pub fn circles_call(json: &str) -> Result<String, JsValue>;
    }
}

/// `pocagiCircles.call(json)`; empty when the page has no circles bridge (an old index.html, native runs).
fn bridge_call(json: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        js::circles_call(json).unwrap_or_default()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = json;
        String::new()
    }
}

// ---------------------------------------------------------------------------
// The section
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct CirclesUi {
    raw: String,
    view: Option<View>,
    name: String,
    label: String,
    picked: Vec<bool>,
    join_code: String,
    join_label: String,
    form_error: Option<String>,
}

impl CirclesUi {
    fn send(&mut self, json: String) {
        bridge_call(&json);
    }

    fn poll(&mut self) {
        let raw = bridge_call(r#"{"op":"state"}"#);
        if raw != self.raw {
            self.view = parse_view(&raw);
            self.raw = raw;
            if let Some(v) = &self.view {
                if self.picked.len() != v.presets.len() {
                    self.picked = vec![false; v.presets.len()];
                }
            }
        }
    }

    /// The collapsible "Circles" section. Cheap while closed: one cached-string compare per frame.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.poll();
        let Some(view) = self.view.clone() else { return };
        let busy = view.circles.iter().any(|c| c.round.as_ref().is_some_and(|r| r.status == "joining" || r.status == "contributed"));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(if busy { 300 } else { 1000 }));
        ui.separator();
        let title = if view.circles.is_empty() { "Circles".to_owned() } else { format!("Circles ({})", view.circles.len()) };
        egui::CollapsingHeader::new(title).id_salt("circles_section").show(ui, |ui| {
            ui.weak("Compare a number with a few organisations you trust, without any of you seeing the others' numbers.");
            ui.colored_label(ui.visuals().warn_fg_color, COLLUSION_WARNING);
            if !view.connected || view.peers == 0 {
                ui.weak("Rounds need the others to be online in the same room (Swarm connected).");
            }
            self.invite_banner(ui, &view);
            for c in &view.circles {
                self.circle(ui, &view, c);
            }
            self.forms(ui, &view);
            if let Some(l) = &view.last {
                if !l.ok {
                    ui.colored_label(ui.visuals().error_fg_color, clean_line(&l.message, 300));
                }
            }
        });
    }

    fn invite_banner(&mut self, ui: &mut egui::Ui, view: &View) {
        let Some(code) = view.pending_invite.clone() else { return };
        ui.group(|ui| {
            ui.strong("You were invited to a circle");
            ui.horizontal(|ui| {
                ui.label("Your organisation:");
                ui.text_edit_singleline(&mut self.join_label);
            });
            ui.horizontal(|ui| {
                let ok = !self.join_label.trim().is_empty();
                if ui.add_enabled(ok, egui::Button::new("Accept")).on_hover_text("Asks the owner to add you. They approve each member.").clicked() {
                    self.send(cmd("join", json!({"invite": code, "label": self.join_label.trim()})));
                }
                if ui.button("Decline").clicked() {
                    self.send(cmd("dismiss_invite", json!({})));
                }
            });
        });
    }

    fn circle(&mut self, ui: &mut egui::Ui, view: &View, c: &Circle) {
        let head = format!("{} · {} member{}", clean_line(&c.name, 50), c.members.len(), if c.members.len() == 1 { "" } else { "s" });
        egui::CollapsingHeader::new(head).id_salt(("circle", &c.id)).default_open(true).show(ui, |ui| {
            if c.status == "invited" {
                ui.weak("Waiting for the owner to approve you (they must be online).");
                return;
            }
            if c.status != "active" {
                ui.weak(if c.status == "left" { "You left this circle." } else { "You are no longer in this circle." });
                return;
            }
            ui.weak(format!("{} · member list version {}", if c.role == "owner" { "You own this circle" } else { "You are a member" }, c.epoch));
            egui::CollapsingHeader::new("Members").id_salt(("circle_members", &c.id)).show(ui, |ui| {
                for m in &c.members {
                    ui.horizontal(|ui| {
                        ui.label(format!("{}{}", clean_line(&m.label, 40), if m.me { " (you)" } else { "" }));
                        if c.role == "owner" && !m.me && ui.small_button("Remove").clicked() {
                            self.send(cmd("remove", json!({"circle": c.id, "key": m.key})));
                        }
                    });
                }
            });
            if c.role == "owner" {
                for p in &c.pending {
                    ui.horizontal(|ui| {
                        // the label is free text anyone holding the invite can pick: show the key fingerprint next to it
                        ui.label(format!("{} asks to join (key {})", clean_line(&p.label, 40), p.key.chars().take(8).collect::<String>()));
                        if ui.small_button("Approve").clicked() {
                            self.send(cmd("approve", json!({"circle": c.id, "key": p.key})));
                        }
                        if ui.small_button("Decline").clicked() {
                            self.send(cmd("reject", json!({"circle": c.id, "key": p.key})));
                        }
                    });
                }
                if ui.button("Invite someone…").on_hover_text("Makes a link with this circle's id and your key. Send it to people you trust.").clicked() {
                    self.send(cmd("invite", json!({"circle": c.id})));
                }
                if let Some(link) = view.last.as_ref().and_then(|l| l.link.clone()) {
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(egui::RichText::new(clean_line(&link, 200)).small().monospace()).truncate());
                        if ui.small_button("Copy").clicked() {
                            ui.ctx().copy_text(link.clone());
                        }
                    });
                }
            }
            ui.separator();
            let blocked = start_blocked(c);
            for q in &c.questions {
                let col = column_for(view, &c.id, q);
                ui.label(question_line(q, &col));
                ui.horizontal(|ui| {
                    ui.label("Your column:");
                    let mut chosen = col.clone();
                    egui::ComboBox::from_id_salt(("circle_col", &c.id, &q.id)).selected_text(clean_line(&chosen, 30)).show_ui(ui, |ui| {
                        for name in all_columns(&view.files) {
                            ui.selectable_value(&mut chosen, name.clone(), clean_line(&name, 40));
                        }
                    });
                    if chosen != col {
                        self.send(cmd("map", json!({"circle": c.id, "q": q.id, "column": chosen})));
                    }
                    if column_usable(&view.files, &col) {
                        ui.weak("ready");
                    } else if let Some(f) = allow_target(&view.files, &col) {
                        if ui
                            .small_button("Allow this column")
                            .on_hover_text("Marks this file 'Answer peers' with only this column allowed. Circle answers are one number, never rows.")
                            .clicked()
                        {
                            self.send(cmd("allow_column", json!({"file": f.id, "column": col})));
                        }
                    } else {
                        ui.weak("no such column in your files; you will send an empty answer");
                    }
                });
                let can = blocked.is_none();
                let b = ui.add_enabled(can, egui::Button::new("Start round"));
                if let Some(why) = &blocked {
                    b.on_disabled_hover_text(why.clone());
                } else if b.clicked() {
                    self.send(cmd("start", json!({"circle": c.id, "q": q.id})));
                }
                ui.add_space(4.0);
            }
            if let Some(why) = &blocked {
                if c.members.len() < MIN_MEMBERS {
                    ui.weak(why.clone());
                }
            }
            if let Some(r) = &c.round {
                let q = c.questions.iter().find(|q| q.id == r.q);
                let text = round_text(q, r);
                if r.status == "aborted" {
                    ui.colored_label(ui.visuals().warn_fg_color, text);
                } else {
                    ui.label(text);
                }
            }
            if !c.results.is_empty() {
                egui::CollapsingHeader::new(format!("Published results ({})", c.results.len())).id_salt(("circle_results", &c.id)).show(ui, |ui| {
                    for r in &c.results {
                        let step = c.questions.iter().find(|q| q.id == r.q).map_or(0.0, |q| q.step);
                        ui.label(format!(
                            "{}: {} ({} of {} members){}",
                            clean_line(&r.label, 50),
                            format_value(&r.stat, r.value, step),
                            r.answered,
                            r.participants,
                            if r.disputed { " - a member reported different inputs, treat with caution" } else { "" }
                        ));
                    }
                });
            }
            if c.role == "member" && ui.small_button("Leave circle").clicked() {
                self.send(cmd("leave", json!({"circle": c.id})));
            }
        });
    }

    fn forms(&mut self, ui: &mut egui::Ui, view: &View) {
        egui::CollapsingHeader::new("Create a circle").id_salt("circle_create").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Circle name:");
                ui.text_edit_singleline(&mut self.name);
            });
            ui.horizontal(|ui| {
                ui.label("Your organisation:");
                ui.text_edit_singleline(&mut self.label);
            });
            ui.label("Questions (the circle can only ever ask these, as a count, sum or mean):");
            for (i, p) in view.presets.iter().enumerate() {
                if let Some(on) = self.picked.get_mut(i) {
                    ui.checkbox(on, clean_line(&p.label, 60));
                }
            }
            if ui.button("Create circle").clicked() {
                match create_cmd(&self.name, &self.label, &view.presets, &self.picked) {
                    Ok(c) => {
                        self.form_error = None;
                        self.send(c);
                    }
                    Err(e) => self.form_error = Some(e),
                }
            }
            if let Some(e) = &self.form_error {
                ui.colored_label(ui.visuals().error_fg_color, e.clone());
            }
        });
        egui::CollapsingHeader::new("Join with an invite code").id_salt("circle_join").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Invite code:");
                ui.text_edit_singleline(&mut self.join_code);
            });
            ui.horizontal(|ui| {
                ui.label("Your organisation:");
                ui.text_edit_singleline(&mut self.join_label);
            });
            let ok = !self.join_code.trim().is_empty() && !self.join_label.trim().is_empty();
            if ui.add_enabled(ok, egui::Button::new("Ask to join")).clicked() {
                self.send(cmd("join", json!({"invite": self.join_code.trim(), "label": self.join_label.trim()})));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circle(n: usize) -> Circle {
        Circle {
            id: "c1".into(),
            status: "active".into(),
            members: (0..n).map(|i| Member { key: format!("k{i}"), label: format!("Org {i}"), me: i == 0 }).collect(),
            ..Circle::default()
        }
    }

    #[test]
    fn view_parses_the_bridge_json_and_tolerates_nothing() {
        assert!(parse_view("").is_none());
        assert!(parse_view("not json").is_none());
        let v = parse_view(
            r#"{"connected":true,"peers":2,"pendingInvite":"pc1.x","circles":[{"id":"c1","name":"N","role":"owner","status":"active","epoch":3,
            "members":[{"key":"a","label":"A","me":true}],"questions":[{"id":"q","label":"Q","column":"Col","stat":"mean","lo":0,"hi":100,"step":0.1}],
            "round":{"id":"r","q":"q","status":"joining","joined":2,"of":5,"secondsLeft":40,"result":null}}],
            "files":[{"id":"f","name":"F","columns":["Margin"],"shared":false,"allowed":[]}],"mapping":{"c1":{"q":"Mine"}},"last":{"ok":false,"message":"no"}}"#,
        )
        .unwrap();
        assert!(v.connected && v.peers == 2);
        assert_eq!(v.pending_invite.as_deref(), Some("pc1.x"));
        assert_eq!(v.circles[0].round.as_ref().unwrap().seconds_left, 40);
        assert_eq!(column_for(&v, "c1", &v.circles[0].questions[0]), "Mine");
        assert_eq!(column_for(&v, "other", &v.circles[0].questions[0]), "Col");
    }

    #[test]
    fn start_needs_five_members_and_no_round_running() {
        assert!(start_blocked(&circle(4)).unwrap().contains("at least 5"));
        assert!(start_blocked(&circle(5)).is_none());
        let mut c = circle(6);
        c.round = Some(RoundView { status: "joining".into(), ..RoundView::default() });
        assert!(start_blocked(&c).unwrap().contains("already running"));
        c.round = Some(RoundView { status: "aborted".into(), ..RoundView::default() });
        assert!(start_blocked(&c).is_none(), "a finished round does not block the next");
        c.status = "left".into();
        assert!(start_blocked(&c).is_some());
    }

    #[test]
    fn round_text_says_what_happened_and_that_nothing_was_published_on_abort() {
        let q = Question { stat: "mean".into(), step: 0.1, ..Question::default() };
        let done = RoundView { status: "done".into(), result: Some(RoundResult { value: 42.3, answered: 5, participants: 6 }), ..RoundView::default() };
        assert_eq!(round_text(Some(&q), &done), "Result: 42.3 (from 5 of 6 members)");
        for reason in ["timeout", "declined", "bad_contribution", "below_minimum", "stale_epoch", "whatever"] {
            let t = round_text(None, &RoundView { status: "aborted".into(), reason: Some(reason.into()), ..RoundView::default() });
            assert!(t.starts_with("Round stopped") && t.ends_with("Nothing was published."), "{t}");
        }
        let j = RoundView { status: "joining".into(), joined: 3, of: 5, seconds_left: 20, ..RoundView::default() };
        assert!(round_text(None, &j).contains("3 of 5"));
    }

    #[test]
    fn values_show_with_the_questions_own_precision() {
        assert_eq!(format_value("mean", 42.0, 0.1), "42.0");
        assert_eq!(format_value("sum", 123000.0, 1000.0), "123000");
        assert_eq!(format_value("mean", 7.25, 0.05), "7.25");
        assert_eq!(format_value("count", 120.0, 10.0), "120 rows in total");
    }

    #[test]
    fn column_readiness_needs_a_shared_file_with_the_column_allowed() {
        let f = |shared: bool, allowed: &[&str]| FileView {
            id: "f".into(),
            name: "F".into(),
            columns: vec!["Margin".into(), "Memo".into()],
            shared,
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
        };
        assert!(!column_usable(&[f(false, &["margin"])], "Margin"), "not shared");
        assert!(!column_usable(&[f(true, &[])], "Margin"), "empty allowlist shares nothing with a circle");
        assert!(column_usable(&[f(true, &["margin"])], "MARGIN"));
        assert_eq!(allow_target(&[f(true, &[])], "margin").map(|x| x.id.as_str()), Some("f"));
        assert!(allow_target(&[f(true, &["Margin"])], "margin").is_none());
        assert!(allow_target(&[f(true, &[])], "Nope").is_none());
        assert_eq!(all_columns(&[f(true, &[]), f(false, &[])]), vec!["Margin".to_owned(), "Memo".to_owned()]);
    }

    #[test]
    fn create_form_needs_a_name_an_organisation_and_a_question() {
        let presets = vec![
            Question { id: "a".into(), label: "A".into(), column: "A".into(), stat: "mean".into(), lo: 0.0, hi: 1.0, step: 0.1, ..Question::default() },
            Question { id: "b".into(), label: "B".into(), column: "B".into(), stat: "sum".into(), lo: 0.0, hi: 9.0, step: 1.0, ..Question::default() },
        ];
        assert!(create_cmd("", "Org", &presets, &[true, true]).is_err());
        assert!(create_cmd("Circle", " ", &presets, &[true, true]).is_err());
        assert!(create_cmd("Circle", "Org", &presets, &[false, false]).is_err());
        let ok = create_cmd(" Circle ", "Org", &presets, &[false, true]).unwrap();
        let v: Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(v["op"], "cmd");
        assert_eq!(v["cmd"]["op"], "create");
        assert_eq!(v["cmd"]["name"], "Circle");
        assert_eq!(v["cmd"]["questions"].as_array().unwrap().len(), 1);
        assert_eq!(v["cmd"]["questions"][0]["id"], "b");
    }

    #[test]
    fn the_collusion_warning_is_the_spec_text() {
        assert!(COLLUSION_WARNING.contains("work out your number"));
        assert!(COLLUSION_WARNING.contains("Only invite organisations you trust"));
    }

    #[test]
    fn question_line_names_the_column_range_and_rounding() {
        let q = Question { label: "Gross margin (%)".into(), stat: "mean".into(), lo: 0.0, hi: 100.0, step: 0.1, ..Question::default() };
        let t = question_line(&q, "GM");
        assert!(t.contains("mean of your column GM") && t.contains("range 0 to 100") && t.contains("0.1"), "{t}");
        let f = Question { filter: Some(QFilter { col: "Region".into(), value: json!("East") }), ..q };
        assert!(question_line(&f, "GM").contains("where Region = East"));
    }
}
