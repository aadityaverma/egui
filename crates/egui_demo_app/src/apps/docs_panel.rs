//! The Documents panel: files added for "chat with your spreadsheets and
//! documents", their parse progress, per-file switches, and a read-only
//! preview that citations open.
//!
//! All state transitions and parsing live in plain functions (tested on the
//! host); only `execute` talks to `globalThis.pocagiDocs` and it is wasm-only.
//! Bridge calls run strictly one at a time through a queue.

// Wasm-only paths (the bridge executor, drops) look unused on the host; lane J
// confirmed the panel itself is used by the chat, only those parts need this.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use super::docs_bridge::{AuditReport, FileStatus, Finding, Flags, PeerLogEntry, Source};
use super::docs_chat::{clean_block, clean_line};

/// Poll period while any file is still being processed.
const POLL_BUSY_SECS: f64 = 0.5;
/// Poll period when everything is ready (or failed).
const POLL_IDLE_SECS: f64 = 4.0;
/// Extensions the documents feature takes (plain `.txt`/`.md` stay with chat).
const DOC_EXTS: &[&str] = &["xlsx", "xlsm", "xls", "csv", "docx", "pdf", "png", "jpg", "jpeg"];

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// True if the documents feature handles this file name.
pub fn handles_name(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => DOC_EXTS.contains(&ext.to_ascii_lowercase().as_str()),
        _ => false,
    }
}

pub fn is_ready(f: &FileStatus) -> bool {
    f.stage == "ready"
}

fn is_settled(f: &FileStatus) -> bool {
    f.stage == "ready" || f.stage == "error"
}

/// Seconds until the next `list()` poll.
pub fn poll_interval(files: &[FileStatus]) -> f64 {
    if files.iter().any(|f| !is_settled(f)) {
        POLL_BUSY_SECS
    } else {
        POLL_IDLE_SECS
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

pub fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "xlsx" | "csv" => "📊",
        "docx" => "📝",
        "pdf" => "📕",
        "image" => "🖼",
        _ => "📄",
    }
}

pub fn stage_label(stage: &str) -> &'static str {
    match stage {
        "queued" => "queued",
        "parsing" => "parsing",
        "ocr" => "reading scanned pages (OCR)",
        "indexing" => "indexing",
        "embedding" => "building semantic index",
        "ready" => "ready",
        "error" => "failed",
        _ => "working",
    }
}

/// "OCR page 3 of 12" style text for a row, or the stage name.
pub fn stage_text(f: &FileStatus) -> String {
    match f.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(d) if !is_settled(f) => format!("{}: {d}", stage_label(&f.stage)),
        _ => stage_label(&f.stage).to_owned(),
    }
}

/// Formula match rate as a percentage string, and whether it deserves a warning.
pub fn match_rate_text(rate: Option<f64>) -> Option<(String, bool)> {
    rate.map(|r| (format!("{:.1}%", r * 100.0), r < 0.95))
}

/// One-line facts for a workbook or document row.
pub fn info_line(f: &FileStatus) -> Option<String> {
    if let Some(w) = &f.workbook {
        let mut s = format!("{} sheets · {} tables · {} formulas", w.sheets, w.tables, w.formulas);
        if let Some((m, _)) = match_rate_text(w.match_rate) {
            s.push_str(&format!(" · {m} formulas match Excel"));
        }
        return Some(s);
    }
    f.document.as_ref().map(|d| {
        let mut parts = Vec::new();
        if let Some(p) = d.pages {
            parts.push(format!("{p} pages"));
        }
        parts.push(format!("{} blocks", d.blocks));
        if let Some(o) = d.ocr_pages.filter(|o| *o > 0) {
            parts.push(format!("{o} OCR pages"));
        }
        parts.join(" · ")
    })
}

/// "3 files ready · 1 parsing" (or "No documents").
pub fn summary_text(files: &[FileStatus]) -> String {
    if files.is_empty() {
        return "No documents".to_owned();
    }
    let ready = files.iter().filter(|f| is_ready(f)).count();
    let failed = files.iter().filter(|f| f.stage == "error").count();
    let working = files.len() - ready - failed;
    let mut parts = vec![format!("{ready} {} ready", if ready == 1 { "file" } else { "files" })];
    if working > 0 {
        parts.push(format!("{working} parsing"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    parts.join(" · ")
}

pub fn ready_ids_of(files: &[FileStatus]) -> Vec<String> {
    files.iter().filter(|f| is_ready(f) && f.flags.enabled).map(|f| f.id.clone()).collect()
}

/// Zero-based (col, row) of an A1 cell like `B2` or `$B$2`.
pub fn parse_cell(s: &str) -> Option<(u32, u32)> {
    let s = s.trim().replace('$', "");
    let split = s.find(|c: char| c.is_ascii_digit())?;
    let (letters, digits) = s.split_at(split);
    if letters.is_empty() || !letters.chars().all(|c| c.is_ascii_alphabetic()) || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut col: u32 = 0;
    for c in letters.chars() {
        col = col.checked_mul(26)?.checked_add(c.to_ascii_uppercase() as u32 - 'A' as u32 + 1)?;
    }
    let row: u32 = digits.parse().ok()?;
    if row == 0 || col == 0 {
        return None;
    }
    Some((col - 1, row - 1))
}

pub fn col_letters(mut col: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.iter().rev().collect()
}

/// Inclusive cell rectangle, zero-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellRange {
    pub c0: u32,
    pub r0: u32,
    pub c1: u32,
    pub r1: u32,
}

impl CellRange {
    pub fn contains(&self, col: u32, row: u32) -> bool {
        col >= self.c0 && col <= self.c1 && row >= self.r0 && row <= self.r1
    }
}

/// A parsed `ref` of a citation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedRef {
    /// `Sales!B2:B40`, `'Q1 Sales'!B2`, or a bare `B2:B40` (no sheet).
    Cells { sheet: Option<String>, range: CellRange },
    /// A defined name such as `TaxRate`.
    Name(String),
    /// A whole sheet (`Sales!` or `'Sales'`), nothing to highlight.
    Sheet(String),
}

fn parse_range(s: &str) -> Option<CellRange> {
    let (a, b) = match s.split_once(':') {
        Some((a, b)) => (a, b),
        None => (s, s),
    };
    let (c0, r0) = parse_cell(a)?;
    let (c1, r1) = parse_cell(b)?;
    Some(CellRange { c0: c0.min(c1), r0: r0.min(r1), c1: c0.max(c1), r1: r0.max(r1) })
}

pub fn parse_ref(r: &str) -> Option<ParsedRef> {
    let r = r.trim();
    if r.is_empty() {
        return None;
    }
    // Split sheet from range at the last `!` outside quotes.
    let (sheet, rest) = if let Some(stripped) = r.strip_prefix('\'') {
        // Quoted sheet: '' is an escaped quote.
        let mut name = String::new();
        let mut chars = stripped.char_indices().peekable();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            if c == '\'' {
                if matches!(chars.peek(), Some((_, '\''))) {
                    name.push('\'');
                    chars.next();
                } else {
                    end = Some(i + 1);
                    break;
                }
            } else {
                name.push(c);
            }
        }
        let end = end?;
        let after = &stripped[end..];
        match after.strip_prefix('!') {
            Some(rest) => (Some(name), rest),
            None if after.is_empty() => (Some(name), ""),
            None => return None,
        }
    } else if let Some((s, rest)) = r.rsplit_once('!') {
        (Some(s.to_owned()), rest)
    } else {
        (None, r)
    };
    if rest.is_empty() {
        return sheet.map(ParsedRef::Sheet);
    }
    match parse_range(rest) {
        Some(range) => Some(ParsedRef::Cells { sheet, range }),
        None if sheet.is_none() => Some(ParsedRef::Name(rest.to_owned())),
        None => None,
    }
}

/// Preview request JSON for a workbook view starting near `highlight`.
pub fn grid_request(id: &str, sheet: Option<&str>, highlight: Option<CellRange>) -> String {
    let mut v = serde_json::json!({ "id": id });
    if let Some(s) = sheet {
        v["sheet"] = s.into();
    }
    if let Some(h) = highlight {
        let r0 = h.r0.saturating_sub(3);
        let c1 = (h.c1 + 2).max(11).min(29);
        v["range"] = format!("A{}:{}{}", r0 + 1, col_letters(c1), r0 + 100).into();
    }
    v.to_string()
}

pub fn text_request(id: &str, page: Option<u32>) -> String {
    text_request_at(id, page, None)
}

/// Text preview; with no page, `block` asks the worker for the page holding that block.
pub fn text_request_at(id: &str, page: Option<u32>, block: Option<&str>) -> String {
    let mut v = serde_json::json!({ "id": id });
    if let Some(p) = page {
        v["page"] = p.into();
    } else if let Some(b) = block {
        v["block"] = b.into();
    }
    v.to_string()
}

/// Grid preview of a defined name: the worker resolves it and returns `highlight`.
pub fn name_request(id: &str, name: &str) -> String {
    serde_json::json!({ "id": id, "name": name }).to_string()
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

/// The checks the audit runs (pocagi `formula/audit.js` `CHECKS`), with plain-English names.
pub const AUDIT_CHECKS: &[(&str, &str)] = &[
    ("circular", "circular references"),
    ("external-link", "links to other files"),
    ("ref-error", "broken references (#REF!, #DIV/0!)"),
    ("hard-coded", "numbers typed over formulas"),
    ("pattern-break", "formulas that differ from their neighbours"),
    ("total-range", "totals that miss rows"),
    ("hidden", "hidden sheets, rows and columns"),
];

/// "No problems found" text: names the checks that ran.
pub fn checks_ran_text() -> String {
    let names: Vec<&str> = AUDIT_CHECKS.iter().map(|(_, n)| *n).collect();
    format!("Checked for {}.", names.join(", "))
}

pub fn parse_audit(json: &str) -> Result<Vec<Finding>, String> {
    serde_json::from_str::<AuditReport>(json).map(|r| r.findings).map_err(|e| format!("bad audit result: {e}"))
}

fn severity_rank(s: &str) -> usize {
    match s {
        "error" => 0,
        "warning" => 1,
        _ => 2,
    }
}

pub fn severity_label(s: &str) -> &'static str {
    match s {
        "error" => "Errors",
        "warning" => "Warnings",
        _ => "Notes",
    }
}

/// Findings grouped by severity, errors first; order inside a group is kept (the worker already sorts by check).
/// Unknown severities count as notes. Empty groups are left out.
pub fn group_findings(findings: &[Finding]) -> Vec<(&'static str, Vec<&Finding>)> {
    let mut groups: Vec<(&'static str, Vec<&Finding>)> = vec![("error", vec![]), ("warning", vec![]), ("info", vec![])];
    for f in findings {
        groups[severity_rank(&f.severity)].1.push(f);
    }
    groups.retain(|(_, v)| !v.is_empty());
    groups
}

/// "2 errors · 1 warning · 3 notes" (non-zero parts only), or "no problems".
pub fn audit_counts_text(findings: &[Finding]) -> String {
    let n = |rank: usize| findings.iter().filter(|f| severity_rank(&f.severity) == rank).count();
    let plural = |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
    let mut parts = vec![];
    if n(0) > 0 {
        parts.push(plural(n(0), "error", "errors"));
    }
    if n(1) > 0 {
        parts.push(plural(n(1), "warning", "warnings"));
    }
    if n(2) > 0 {
        parts.push(plural(n(2), "note", "notes"));
    }
    if parts.is_empty() {
        "no problems".into()
    } else {
        parts.join(" · ")
    }
}

/// Where a finding lives: `Sheet!A1, A2, A3 (+N more)`; the first cells only.
pub fn finding_where(f: &Finding) -> String {
    let no_sheet = f.sheet.is_empty() || f.sheet == "(workbook)";
    if f.cells.is_empty() {
        return if no_sheet { String::new() } else { f.sheet.clone() };
    }
    let shown: Vec<&str> = f.cells.iter().take(3).map(String::as_str).collect();
    let total = f.evidence.get("totalCells").and_then(|v| v.as_u64()).unwrap_or(f.cells.len() as u64) as usize;
    let more = total.saturating_sub(shown.len());
    let list = shown.join(", ");
    let mut s = if no_sheet { list } else { format!("{}!{}", f.sheet, list) };
    if more > 0 {
        s.push_str(&format!(" (+{more} more)"));
    }
    s
}

/// A sheet name as written in a reference (quoted unless it is letters, digits and `_`).
fn quote_sheet(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_') {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// The citation-style source for a finding: opens the workbook at its first cell (or just its sheet).
pub fn finding_source(file: &str, name: &str, f: &Finding) -> Source {
    let r#ref = if f.sheet.is_empty() || f.sheet == "(workbook)" {
        f.cells.first().cloned()
    } else {
        match f.cells.first() {
            Some(c) => Some(format!("{}!{}", quote_sheet(&f.sheet), c)),
            None => Some(format!("{}!", quote_sheet(&f.sheet))),
        }
    };
    Source { file: file.to_owned(), name: name.to_owned(), r#ref, ..Default::default() }
}

/// Per-file audit state: running, then the findings or an error.
#[derive(Clone, Debug, Default)]
pub struct AuditState {
    pub running: bool,
    pub result: Option<Result<Vec<Finding>, String>>,
}

// ---------------------------------------------------------------------------
// Preview data (`Preview` in api.js)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct PCell {
    #[serde(default)]
    pub a: String,
    #[serde(default)]
    pub v: serde_json::Value,
    #[serde(default)]
    pub w: Option<String>,
    #[serde(default)]
    pub f: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct PBlock {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct PreviewData {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
    #[serde(default)]
    pub grid: Vec<Vec<PCell>>,
    #[serde(default)]
    pub sheets: Vec<String>,
    /// The cells to highlight when the request named a defined name, e.g. "B2" or "B2:B9".
    #[serde(default)]
    pub highlight: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub pages: Option<u32>,
    #[serde(default)]
    pub blocks: Vec<PBlock>,
}

pub fn cell_text(c: &PCell) -> String {
    if let Some(w) = &c.w {
        return clean_line(w, PREVIEW_CELL_CHARS);
    }
    match &c.v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => clean_line(s, PREVIEW_CELL_CHARS),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => clean_line(&other.to_string(), PREVIEW_CELL_CHARS),
    }
}

/// Longest cell text drawn in the preview grid, and longest block text drawn in the document preview.
const PREVIEW_CELL_CHARS: usize = 300;
const PREVIEW_BLOCK_CHARS: usize = 20_000;

/// "(OCR 87%)" tag for a block read by OCR.
pub fn block_tag(b: &PBlock) -> Option<String> {
    let ocr = b.kind.eq_ignore_ascii_case("ocr") || b.source.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("ocr"));
    if ocr || b.confidence.is_some() {
        Some(match b.confidence {
            Some(c) => format!("OCR {:.0}%", if c <= 1.0 { c * 100.0 } else { c }),
            None => "OCR".to_owned(),
        })
    } else {
        None
    }
}

#[derive(Default)]
struct PreviewState {
    open: bool,
    file: String,
    name: String,
    is_grid: bool,
    sheet: Option<String>,
    page: Option<u32>,
    highlight: Option<CellRange>,
    highlight_block: Option<String>,
    highlight_section: Option<String>,
    /// A defined-name citation still to be resolved by the worker.
    name_ref: Option<String>,
    data: Option<PreviewData>,
    loading: bool,
    error: Option<String>,
    seq: u64,
    scrolled: bool,
}

// ---------------------------------------------------------------------------
// Call queue and shared state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum Call {
    List,
    Add(String, Vec<u8>),
    Pick,
    Remove(String),
    SetFlags(String, Flags),
    Preview { seq: u64, json: String },
    /// The requests peers made to this browser (`peerLog()`).
    PeerLog,
    /// Audit a spreadsheet (`audit(id)`).
    Audit(String),
}

/// One line of the "Requests answered" list. The question is peer-supplied text: shown flat and clipped.
pub fn peer_log_line(e: &PeerLogEntry) -> String {
    let secs = (e.at / 1000.0) as i64;
    let (h, m) = ((secs / 3600).rem_euclid(24), (secs / 60).rem_euclid(60));
    // A peer wrote `q` (and could pick its id): flatten it like file text, bidi overrides included.
    let from: String = clean_line(&e.from, usize::MAX).chars().take(8).collect();
    let q = clean_line(&e.q, 80);
    let files = if e.files.is_empty() {
        String::new()
    } else {
        format!(" · {}", clean_line(&e.files.join(", "), 120))
    };
    format!("{h:02}:{m:02} UTC · peer {from} · \"{q}\" · {}{files}", clean_line(&e.outcome, 120))
}

/// Toggle `name` in the allowlist. Returns whether anything changed.
pub fn toggle_column(columns: &mut Vec<String>, name: &str, on: bool) -> bool {
    let has = columns.iter().any(|c| c == name);
    match (on, has) {
        (true, false) => columns.push(name.to_owned()),
        (false, true) => columns.retain(|c| c != name),
        _ => return false,
    }
    true
}

/// The column picker for a workbook: nothing ticked means peers may use every column.
fn column_picker(ui: &mut egui::Ui, id: &str, all: &[String], columns: &mut Vec<String>) -> bool {
    let mut changed = false;
    let title = if columns.is_empty() { "Columns peers may use: all".to_owned() } else { format!("Columns peers may use: {} of {}", columns.len(), all.len()) };
    egui::CollapsingHeader::new(title).id_salt(("docs_columns", id)).show(ui, |ui| {
        ui.weak("Tick the columns peers may see, filter or group by. None ticked allows all (min, max and median need a ticked column).");
        for name in all {
            let mut on = columns.iter().any(|c| c == name);
            if ui.checkbox(&mut on, clean_line(name, 60)).changed() {
                changed |= toggle_column(columns, name, on);
            }
        }
    });
    changed
}

/// How often the "Requests answered" list refreshes while some file answers peers.
const PEER_LOG_SECS: f64 = 5.0;
/// Newest peer requests shown in the panel.
const PEER_LOG_SHOWN: usize = 50;

#[derive(Default)]
struct State {
    files: Vec<FileStatus>,
    queue: VecDeque<Call>,
    busy: bool,
    list_due_at: f64,
    list_requested: bool,
    error: Option<String>,
    preview: PreviewState,
    peer_log: Vec<PeerLogEntry>,
    log_due_at: f64,
    audits: std::collections::HashMap<String, AuditState>,
}

impl State {
    /// The next bridge call to start, if none is in flight.
    fn next_call(&mut self, now: f64) -> Option<Call> {
        if self.busy {
            return None;
        }
        let call = if let Some(c) = self.queue.pop_front() {
            c
        } else if now >= self.list_due_at {
            Call::List
        } else if now >= self.log_due_at && self.files.iter().any(|f| f.flags.share_answers) {
            self.log_due_at = now + PEER_LOG_SECS;
            Call::PeerLog
        } else {
            return None;
        };
        self.busy = true;
        if matches!(call, Call::List) {
            self.list_requested = false;
        }
        Some(call)
    }

    fn enqueue(&mut self, call: Call) {
        if let Call::Preview { .. } = call {
            self.queue.retain(|c| !matches!(c, Call::Preview { .. }));
        }
        self.queue.push_back(call);
    }

    /// Start an audit; a re-run replaces the earlier result once it finishes.
    fn start_audit(&mut self, id: &str) {
        let a = self.audits.entry(id.to_owned()).or_default();
        if a.running {
            return;
        }
        a.running = true;
        self.enqueue(Call::Audit(id.to_owned()));
    }

    fn pending_mutation(&self) -> bool {
        self.queue.iter().any(|c| matches!(c, Call::SetFlags(..) | Call::Remove(_)))
    }

    /// Apply a bridge result and schedule the next poll.
    fn finish(&mut self, call: &Call, result: Result<String, String>, now: f64) {
        self.busy = false;
        match (call, result) {
            (Call::List, Ok(json)) => {
                if self.pending_mutation() {
                    // A queued change would be overwritten by this stale list.
                } else if let Ok(files) = serde_json::from_str::<Vec<FileStatus>>(&json) {
                    self.files = files;
                    self.error = None;
                }
            }
            (Call::Preview { seq, .. }, res) => {
                if *seq == self.preview.seq {
                    self.preview.loading = false;
                    match res.map(|j| serde_json::from_str::<PreviewData>(&j)) {
                        Ok(Ok(d)) => {
                            self.preview.error = None;
                            let p = &mut self.preview;
                            if p.highlight.is_none() {
                                if let Some(h) = d.highlight.as_deref().and_then(parse_range) {
                                    p.highlight = Some(h);
                                    p.sheet = d.sheet.clone();
                                    p.scrolled = false;
                                }
                            }
                            if p.page.is_none() {
                                p.page = d.page;
                            }
                            p.data = Some(d);
                        }
                        Ok(Err(e)) => self.preview.error = Some(format!("bad preview: {e}")),
                        Err(e) => self.preview.error = Some(e),
                    }
                }
            }
            (Call::PeerLog, Ok(json)) => {
                if let Ok(mut log) = serde_json::from_str::<Vec<PeerLogEntry>>(&json) {
                    log.truncate(PEER_LOG_SHOWN);
                    self.peer_log = log;
                }
            }
            (Call::PeerLog, Err(_)) => {}
            (Call::Audit(id), res) => {
                let a = self.audits.entry(id.clone()).or_default();
                a.running = false;
                a.result = Some(res.and_then(|j| parse_audit(&j)));
                // The findings also became issues on the file: refresh the list soon.
                self.list_due_at = 0.0;
            }
            (_, Err(e)) => self.error = Some(e),
            (_, Ok(_)) => {
                self.error = None;
                // The file set or its flags changed: refresh soon.
                self.list_due_at = 0.0;
            }
        }
        if matches!(call, Call::PeerLog) {
            return;
        }
        if matches!(call, Call::List) || self.list_due_at != 0.0 {
            self.list_due_at = now + poll_interval(&self.files);
        }
    }

    fn request_preview(&mut self) {
        let p = &mut self.preview;
        p.seq += 1;
        p.loading = true;
        p.scrolled = false;
        let json = if p.is_grid {
            match (&p.name_ref, p.highlight) {
                (Some(n), None) => name_request(&p.file, n),
                _ => grid_request(&p.file, p.sheet.as_deref(), p.highlight),
            }
        } else {
            text_request_at(&p.file, p.page, p.highlight_block.as_deref())
        };
        let seq = p.seq;
        self.enqueue(Call::Preview { seq, json });
    }

    fn open_source(&mut self, src: &Source) {
        let file = self.files.iter().find(|f| f.id == src.file);
        let is_grid = match file {
            Some(f) => f.workbook.is_some() || f.kind == "xlsx" || f.kind == "csv",
            None => src.r#ref.is_some(),
        };
        let name = file.map(|f| f.name.clone()).unwrap_or_else(|| src.name.clone());
        let mut p = PreviewState { open: true, file: src.file.clone(), name, is_grid, ..Default::default() };
        if is_grid {
            match src.r#ref.as_deref().and_then(parse_ref) {
                Some(ParsedRef::Cells { sheet, range }) => {
                    p.sheet = sheet;
                    p.highlight = Some(range);
                }
                Some(ParsedRef::Sheet(s)) => p.sheet = Some(s),
                // A defined name: the worker resolves it and returns `highlight`.
                Some(ParsedRef::Name(n)) => p.name_ref = Some(n),
                None => {}
            }
        } else {
            p.page = src.page;
            p.highlight_block = src.block.clone();
            p.highlight_section = src.section.clone();
        }
        let seq = self.preview.seq;
        self.preview = p;
        self.preview.seq = seq;
        self.request_preview();
    }
}

// ---------------------------------------------------------------------------
// The panel
// ---------------------------------------------------------------------------

pub struct DocsPanel {
    state: Rc<RefCell<State>>,
    confirm_remove: Option<String>,
    app_export: super::app_export_ui::AppExportPanel,
    circles: super::circles_ui::CirclesUi,
}

impl Default for DocsPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl DocsPanel {
    pub fn new() -> Self {
        Self {
            state: Rc::new(RefCell::new(State::default())),
            confirm_remove: None,
            app_export: Default::default(),
            circles: Default::default(),
        }
    }

    /// "3 files ready · 1 parsing", for the chat's status line.
    pub fn summary(&self) -> String {
        summary_text(&self.state.borrow().files)
    }

    /// Ids of files that are enabled and ready.
    pub fn ready_ids(&self) -> Vec<String> {
        ready_ids_of(&self.state.borrow().files)
    }

    /// Open the preview at a citation (cells, page, section or block).
    pub fn open_source(&mut self, src: &Source) {
        self.state.borrow_mut().open_source(src);
    }

    /// Take dropped files the documents feature handles and start adding them.
    /// Returns their names so the chat can ignore them. Call it before the
    /// chat's own drop handling. Does nothing off the web.
    pub fn take_drops(&mut self, ctx: &egui::Context) -> Vec<String> {
        #[cfg(target_arch = "wasm32")]
        {
            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            let mut taken = Vec::new();
            let mut st = self.state.borrow_mut();
            for f in dropped {
                if !handles_name(&f.name) {
                    continue;
                }
                if let Some(b) = &f.bytes {
                    st.enqueue(Call::Add(f.name.clone(), b.to_vec()));
                    taken.push(f.name.clone());
                }
            }
            if !taken.is_empty() {
                drop(st);
                ctx.request_repaint();
            }
            taken
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = ctx;
            Vec::new()
        }
    }

    /// Drive the bridge: start the next queued call or a due poll.
    fn pump(&self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let call = self.state.borrow_mut().next_call(now);
        if let Some(call) = call {
            #[cfg(target_arch = "wasm32")]
            {
                let state = self.state.clone();
                let ctx2 = ctx.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let res = execute(&call).await;
                    let now = ctx2.input(|i| i.time);
                    state.borrow_mut().finish(&call, res, now);
                    ctx2.request_repaint();
                });
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                // No bridge off the web: complete immediately so state stays sane.
                self.state.borrow_mut().finish(&call, Err("documents need the web build".to_owned()), now);
            }
        }
        let st = self.state.borrow();
        let wait = (st.list_due_at - now).clamp(0.05, POLL_IDLE_SECS);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.pump(&ctx);

        ui.horizontal(|ui| {
            ui.strong("Documents");
            ui.weak(self.summary());
        });
        ui.horizontal(|ui| {
            if ui.button("Add files…").on_hover_text("Excel, CSV, Word, PDF or images (scans are read with OCR)").clicked() {
                self.state.borrow_mut().enqueue(Call::Pick);
            }
            ui.weak("or drop them on the window");
        });
        if let Some(e) = self.state.borrow().error.clone() {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        ui.separator();

        let files = self.state.borrow().files.clone();
        if files.is_empty() {
            ui.weak("Nothing here yet. Files are read on this device and never uploaded.");
        }
        egui::ScrollArea::vertical().id_salt("docs_panel_list").show(ui, |ui| {
            for f in &files {
                self.row(ui, f);
                ui.separator();
            }
        });
        self.peer_requests(ui);
        self.circles.ui(ui);
        self.preview_window(&ctx);
        let first_sheet = files.iter().find(|f| is_ready(f) && f.workbook.is_some()).map(|f| (f.id.clone(), f.name.clone()));
        self.app_export.ui(&ctx, first_sheet);
    }

    /// "Requests answered": what peers asked this browser, newest first.
    fn peer_requests(&self, ui: &mut egui::Ui) {
        let st = self.state.borrow();
        if st.peer_log.is_empty() && !st.files.iter().any(|f| f.flags.share_answers) {
            return;
        }
        ui.separator();
        egui::CollapsingHeader::new(format!("Requests answered ({})", st.peer_log.len()))
            .id_salt("docs_peer_requests")
            .show(ui, |ui| {
                if st.peer_log.is_empty() {
                    ui.weak("No peer has asked about your files yet.");
                }
                for e in &st.peer_log {
                    ui.label(peer_log_line(e)).on_hover_text(clean_block(&e.q, 2000));
                }
            });
    }

    fn row(&mut self, ui: &mut egui::Ui, f: &FileStatus) {
        let mut open_preview = false;
        ui.horizontal(|ui| {
            ui.label(kind_icon(&f.kind));
            ui.strong(clean_line(&f.name, 80));
            ui.weak(format_size(f.size));
        });
        let warn = ui.visuals().warn_fg_color;
        let err = ui.visuals().error_fg_color;
        // Stage, progress, detail.
        if is_ready(f) {
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::from_rgb(80, 170, 100), "ready");
                if f.semantic {
                    ui.weak("· semantic search ready")
                        .on_hover_text("Questions phrased differently from the text can still find it");
                }
            });
        } else if f.stage == "error" {
            ui.colored_label(err, stage_text(f));
        } else {
            ui.add(egui::ProgressBar::new(f.progress.clamp(0.0, 1.0)).text(stage_text(f)).desired_width(ui.available_width().min(260.0)));
        }
        if let Some(line) = info_line(f) {
            let low = f.workbook.as_ref().and_then(|w| match_rate_text(w.match_rate)).is_some_and(|(_, w)| w);
            if low {
                ui.colored_label(warn, line).on_hover_text("Some formulas do not recalculate to Excel's saved values; what-if answers may be off");
            } else {
                ui.weak(line);
            }
        }
        // Issues.
        let n = &f.issues;
        if n.info + n.warning + n.error > 0 {
            egui::CollapsingHeader::new(format!("{} errors · {} warnings · {} notes", n.error, n.warning, n.info))
                .id_salt(("docs_issues", &f.id))
                .show(ui, |ui| {
                    for i in &f.issue_list {
                        let c = match i.level.as_str() {
                            "error" => err,
                            "warning" => warn,
                            _ => ui.visuals().weak_text_color(),
                        };
                        let text = match &i.r#where {
                            Some(w) => format!("{w}: {}", i.message),
                            None => i.message.clone(),
                        };
                        ui.colored_label(c, clean_line(&text, 300));
                    }
                });
        }
        let mut open_finding: Option<Source> = None;
        if is_ready(f) && f.workbook.is_some() {
            open_finding = self.audit_section(ui, f);
        }
        // Switches.
        let mut flags = f.flags.clone();
        let mut changed = false;
        changed |= ui.checkbox(&mut flags.enabled, "Use in chat").changed();
        changed |= ui.checkbox(&mut flags.share_answers, "Answer peers from this file").changed();
        ui.indent(("docs_share_note", &f.id), |ui| {
            ui.weak("Peers get totals and summaries, never the file. Groups of fewer than 3 rows are left out.");
            if flags.share_answers {
                changed |= ui.checkbox(&mut flags.allow_rows, "Allow rows (up to 20)").changed();
                changed |= ui.checkbox(&mut flags.allow_what_if, "Allow what-if from peers").changed();
                if let Some(wb) = f.workbook.as_ref().filter(|w| !w.columns.is_empty()) {
                    changed |= column_picker(ui, &f.id, &wb.columns, &mut flags.columns);
                }
            }
        });
        changed |= ui.checkbox(&mut flags.share_name, "Share file name").changed();
        if changed {
            let mut st = self.state.borrow_mut();
            if let Some(row) = st.files.iter_mut().find(|x| x.id == f.id) {
                row.flags = flags.clone();
            }
            st.enqueue(Call::SetFlags(f.id.clone(), flags));
        }
        ui.horizontal(|ui| {
            if is_ready(f) && ui.small_button("Preview").clicked() {
                open_preview = true;
            }
            if self.confirm_remove.as_deref() == Some(f.id.as_str()) {
                ui.colored_label(warn, "Remove this file?");
                if ui.small_button("Yes, remove").clicked() {
                    self.state.borrow_mut().enqueue(Call::Remove(f.id.clone()));
                    self.confirm_remove = None;
                }
                if ui.small_button("Cancel").clicked() {
                    self.confirm_remove = None;
                }
            } else if ui.small_button("Remove").clicked() {
                self.confirm_remove = Some(f.id.clone());
            }
        });
        if open_preview {
            self.open_source(&Source { file: f.id.clone(), name: f.name.clone(), ..Default::default() });
        }
        if let Some(src) = open_finding {
            self.open_source(&src);
        }
    }

    /// The "Audit" button and its findings; returns the finding the user clicked, to open in the preview.
    fn audit_section(&mut self, ui: &mut egui::Ui, f: &FileStatus) -> Option<Source> {
        let st = self.state.borrow().audits.get(&f.id).cloned().unwrap_or_default();
        let mut clicked = None;
        ui.horizontal(|ui| {
            let label = if st.result.is_some() { "Audit again" } else { "Audit" };
            let b = ui.add_enabled(!st.running, egui::Button::new(label).small());
            if b.on_hover_text("Look for broken totals, typed-over formulas, circular references and more").clicked() {
                self.state.borrow_mut().start_audit(&f.id);
            }
            if st.running {
                ui.spinner();
                ui.weak("auditing…");
            }
            // on the Audit row, so the card keeps its height
            if ui.add(egui::Button::new("Make an app from this sheet").small()).on_hover_text("A small calculator file built from the cells you pick").clicked() {
                self.app_export.start(ui.ctx(), &f.id, &f.name);
            }
        });
        let (warn, err) = (ui.visuals().warn_fg_color, ui.visuals().error_fg_color);
        match &st.result {
            Some(Err(e)) => {
                ui.colored_label(err, clean_line(e, 200));
            }
            Some(Ok(findings)) if findings.is_empty() => {
                ui.colored_label(egui::Color32::from_rgb(80, 170, 100), "No problems found");
                ui.weak(checks_ran_text());
            }
            Some(Ok(findings)) => {
                ui.strong(format!("Audit: {}", audit_counts_text(findings)));
                for (sev, group) in group_findings(findings) {
                    let color = match sev {
                        "error" => err,
                        "warning" => warn,
                        _ => ui.visuals().weak_text_color(),
                    };
                    egui::CollapsingHeader::new(egui::RichText::new(format!("{} ({})", severity_label(sev), group.len())).color(color))
                        .id_salt(("docs_audit", &f.id, sev))
                        .default_open(sev != "info")
                        .show(ui, |ui| {
                            for (i, fd) in group.iter().enumerate() {
                                ui.push_id(i, |ui| {
                                    let r = ui.add(egui::Label::new(clean_line(&fd.message, 300)).sense(egui::Sense::click()));
                                    let at = finding_where(fd);
                                    if !at.is_empty() {
                                        ui.weak(clean_line(&at, 120));
                                    }
                                    if r.on_hover_text("Open the sheet at this cell").clicked() {
                                        clicked = Some(finding_source(&f.id, &f.name, fd));
                                    }
                                });
                            }
                        });
                }
            }
            None => {}
        }
        clicked
    }

    fn preview_window(&mut self, ctx: &egui::Context) {
        let (mut open, title) = {
            let st = self.state.borrow();
            if !st.preview.open {
                return;
            }
            (true, format!("Preview: {}", st.preview.name))
        };
        let state = self.state.clone();
        egui::Window::new(title).id(egui::Id::new("docs_preview_window")).open(&mut open).default_size([520.0, 380.0]).show(ctx, |ui| {
            let mut st = state.borrow_mut();
            preview_body(ui, &mut st);
        });
        if !open {
            self.state.borrow_mut().preview.open = false;
        }
    }
}

fn preview_body(ui: &mut egui::Ui, st: &mut State) {
    let mut refetch = false;
    if st.preview.is_grid {
        let sheets = st.preview.data.as_ref().map(|d| d.sheets.clone()).unwrap_or_default();
        let current = st.preview.data.as_ref().and_then(|d| d.sheet.clone()).or_else(|| st.preview.sheet.clone());
        if !sheets.is_empty() {
            egui::ComboBox::from_label("Sheet").selected_text(clean_line(&current.clone().unwrap_or_default(), 60)).show_ui(ui, |ui| {
                for s in &sheets {
                    if ui.selectable_label(current.as_deref() == Some(s), s).clicked() && current.as_deref() != Some(s) {
                        st.preview.sheet = Some(s.clone());
                        st.preview.highlight = None;
                        refetch = true;
                    }
                }
            });
        }
    } else if let Some(d) = &st.preview.data {
        let pages = d.pages.unwrap_or(0);
        if pages > 0 {
            let page = d.page.unwrap_or(1);
            ui.horizontal(|ui| {
                if ui.add_enabled(page > 1, egui::Button::new("‹")).clicked() {
                    st.preview.page = Some(page - 1);
                    st.preview.highlight_block = None;
                    st.preview.highlight_section = None;
                    refetch = true;
                }
                ui.label(format!("page {page} of {pages}"));
                if ui.add_enabled(page < pages, egui::Button::new("›")).clicked() {
                    st.preview.page = Some(page + 1);
                    st.preview.highlight_block = None;
                    st.preview.highlight_section = None;
                    refetch = true;
                }
            });
        }
    }
    if st.preview.loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak("loading");
        });
    }
    if let Some(e) = &st.preview.error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    if let Some(d) = st.preview.data.clone() {
        if d.kind == "grid" || !d.grid.is_empty() {
            grid_view(ui, &d, st.preview.highlight, &mut st.preview.scrolled);
        } else {
            blocks_view(ui, &d, &st.preview);
        }
    }
    if refetch {
        st.request_preview();
    }
}

fn grid_view(ui: &mut egui::Ui, d: &PreviewData, hl: Option<CellRange>, scrolled: &mut bool) {
    if let Some(r) = &d.range {
        ui.weak(format!("{}!{r} (read only; hover a cell to see its formula)", d.sheet.clone().unwrap_or_default()));
    }
    let hl_bg = egui::Color32::from_rgb(255, 224, 110);
    egui::ScrollArea::both().id_salt("docs_preview_grid").show(ui, |ui| {
        egui::Grid::new("docs_preview_cells").striped(true).min_col_width(28.0).show(ui, |ui| {
            if let Some(first) = d.grid.first() {
                ui.label("");
                for c in first {
                    let col = parse_cell(&c.a).map(|(c, _)| col_letters(c)).unwrap_or_default();
                    ui.weak(col);
                }
                ui.end_row();
            }
            for row in &d.grid {
                let rn = row.first().and_then(|c| parse_cell(&c.a)).map(|(_, r)| (r + 1).to_string()).unwrap_or_default();
                ui.weak(rn);
                for c in row {
                    let lit = hl.is_some_and(|h| parse_cell(&c.a).is_some_and(|(col, r)| h.contains(col, r)));
                    let text = cell_text(c);
                    let resp = if lit {
                        ui.label(egui::RichText::new(text).background_color(hl_bg).color(egui::Color32::BLACK))
                    } else {
                        ui.label(text)
                    };
                    if lit && !*scrolled && hl.is_some_and(|h| parse_cell(&c.a) == Some((h.c0, h.r0))) {
                        resp.scroll_to_me(Some(egui::Align::Center));
                        *scrolled = true;
                    }
                    match &c.f {
                        Some(f) => {
                            resp.on_hover_text(format!("{}: ={}", c.a, clean_line(f.trim_start_matches('='), 500)));
                        }
                        None if !c.a.is_empty() => {
                            resp.on_hover_text(&c.a);
                        }
                        None => {}
                    }
                }
                ui.end_row();
            }
        });
    });
}

/// Whether a block should be highlighted for the citation.
pub fn block_highlighted(b: &PBlock, block: Option<&str>, section: Option<&str>) -> bool {
    if block.is_some_and(|id| id == b.id) {
        return true;
    }
    match (section, b.source.as_deref()) {
        (Some(s), Some(src)) => !s.is_empty() && (src == s || src.starts_with(&format!("{s} > "))),
        _ => false,
    }
}

fn blocks_view(ui: &mut egui::Ui, d: &PreviewData, p: &PreviewState) {
    let hl_bg = egui::Color32::from_rgb(255, 224, 110);
    egui::ScrollArea::vertical().id_salt("docs_preview_blocks").show(ui, |ui| {
        for b in &d.blocks {
            let lit = block_highlighted(b, p.highlight_block.as_deref(), p.highlight_section.as_deref());
            if let Some(tag) = block_tag(b) {
                let low = b.confidence.is_some_and(|c| c < 0.7 || (c > 1.0 && c < 70.0));
                let c = if low { ui.visuals().warn_fg_color } else { ui.visuals().weak_text_color() };
                ui.colored_label(c, format!("[{tag}]"));
            }
            let t = if lit {
                egui::RichText::new(clean_block(&b.text, PREVIEW_BLOCK_CHARS)).background_color(hl_bg).color(egui::Color32::BLACK)
            } else {
                egui::RichText::new(clean_block(&b.text, PREVIEW_BLOCK_CHARS))
            };
            let r = ui.label(t);
            if lit {
                r.scroll_to_me(Some(egui::Align::Center));
            }
            ui.add_space(4.0);
        }
    });
}

#[cfg(target_arch = "wasm32")]
async fn execute(call: &Call) -> Result<String, String> {
    use super::docs_bridge::js;
    match call {
        Call::List => js::text(js::list()).await,
        Call::Add(name, bytes) => js::text(js::add(name, bytes)).await,
        Call::Pick => js::text(js::pick_files()).await,
        Call::Remove(id) => js::text(js::remove(id)).await,
        Call::SetFlags(id, flags) => {
            let json = serde_json::to_string(flags).map_err(|e| e.to_string())?;
            js::text(js::set_flags(id, &json)).await
        }
        Call::Preview { json, .. } => js::text(js::preview(json)).await,
        Call::PeerLog => js::text(js::peer_log()).await,
        Call::Audit(id) => js::text(js::audit(id)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::docs_bridge::{DocumentInfo, IssueCounts, WorkbookInfo};

    fn file(id: &str, stage: &str) -> FileStatus {
        FileStatus { id: id.into(), name: format!("{id}.xlsx"), kind: "xlsx".into(), stage: stage.into(), flags: Flags { enabled: true, ..Default::default() }, ..Default::default() }
    }

    #[test]
    fn drop_filter() {
        for n in ["a.xlsx", "A.XLSM", "b.xls", "c.csv", "d.docx", "e.pdf", "f.PNG", "g.jpg", "h.jpeg"] {
            assert!(handles_name(n), "{n}");
        }
        for n in ["a.txt", "b.md", "noext", ".xlsx", "x.xlsx.txt", "x.json"] {
            assert!(!handles_name(n), "{n}");
        }
    }

    #[test]
    fn cells_and_letters() {
        assert_eq!(parse_cell("A1"), Some((0, 0)));
        assert_eq!(parse_cell("$B$2"), Some((1, 1)));
        assert_eq!(parse_cell("AA10"), Some((26, 9)));
        assert_eq!(parse_cell("A0"), None);
        assert_eq!(parse_cell("TaxRate"), None);
        assert_eq!(col_letters(0), "A");
        assert_eq!(col_letters(25), "Z");
        assert_eq!(col_letters(26), "AA");
        assert_eq!(col_letters(701), "ZZ");
        assert_eq!(col_letters(702), "AAA");
    }

    #[test]
    fn refs() {
        let r = CellRange { c0: 1, r0: 1, c1: 1, r1: 39 };
        assert_eq!(parse_ref("Sales!B2:B40"), Some(ParsedRef::Cells { sheet: Some("Sales".into()), range: r }));
        assert_eq!(
            parse_ref("'Q1 Sales'!B2"),
            Some(ParsedRef::Cells { sheet: Some("Q1 Sales".into()), range: CellRange { c0: 1, r0: 1, c1: 1, r1: 1 } })
        );
        assert_eq!(
            parse_ref("'Bob''s data'!A1:B2"),
            Some(ParsedRef::Cells { sheet: Some("Bob's data".into()), range: CellRange { c0: 0, r0: 0, c1: 1, r1: 1 } })
        );
        // Reversed corners normalise.
        assert_eq!(
            parse_ref("S!C3:A1"),
            Some(ParsedRef::Cells { sheet: Some("S".into()), range: CellRange { c0: 0, r0: 0, c1: 2, r1: 2 } })
        );
        assert_eq!(parse_ref("B2:C3"), Some(ParsedRef::Cells { sheet: None, range: CellRange { c0: 1, r0: 1, c1: 2, r1: 2 } }));
        assert_eq!(parse_ref("TaxRate"), Some(ParsedRef::Name("TaxRate".into())));
        assert_eq!(parse_ref("'Sales'"), Some(ParsedRef::Sheet("Sales".into())));
        assert_eq!(parse_ref("Sales!"), Some(ParsedRef::Sheet("Sales".into())));
        assert_eq!(parse_ref("Sales!notacell"), None);
        assert_eq!(parse_ref(""), None);
        assert_eq!(parse_ref("'unterminated!A1"), None);
    }

    #[test]
    fn requests() {
        let h = CellRange { c0: 1, r0: 1, c1: 1, r1: 39 };
        let v: serde_json::Value = serde_json::from_str(&grid_request("ab", Some("Sales"), Some(h))).unwrap();
        assert_eq!(v["id"], "ab");
        assert_eq!(v["sheet"], "Sales");
        assert_eq!(v["range"], "A1:L100");
        let v: serde_json::Value = serde_json::from_str(&grid_request("ab", None, None)).unwrap();
        assert!(v.get("range").is_none() && v.get("sheet").is_none());
        let v: serde_json::Value = serde_json::from_str(&name_request("ab", "TaxRate")).unwrap();
        assert_eq!(v["name"], "TaxRate");
        let v: serde_json::Value = serde_json::from_str(&text_request_at("ab", None, Some("b45"))).unwrap();
        assert_eq!(v["block"], "b45");
        let v: serde_json::Value = serde_json::from_str(&text_request_at("ab", Some(2), Some("b45"))).unwrap();
        assert!(v.get("block").is_none(), "an explicit page wins");
        let v: serde_json::Value = serde_json::from_str(&text_request("ab", Some(3))).unwrap();
        assert_eq!(v["page"], 3);
    }

    #[test]
    fn poll_schedule() {
        assert_eq!(poll_interval(&[]), POLL_IDLE_SECS);
        assert_eq!(poll_interval(&[file("a", "ready"), file("b", "error")]), POLL_IDLE_SECS);
        assert_eq!(poll_interval(&[file("a", "ready"), file("b", "ocr")]), POLL_BUSY_SECS);
    }

    #[test]
    fn one_call_at_a_time_and_polling() {
        let mut st = State::default();
        let c = st.next_call(0.0);
        assert!(matches!(c, Some(Call::List)));
        assert!(st.next_call(100.0).is_none(), "busy");
        let list = r#"[{"id":"a","name":"a.pdf","kind":"pdf","stage":"ocr","progress":0.3}]"#;
        st.finish(&Call::List, Ok(list.into()), 1.0);
        assert_eq!(st.files.len(), 1);
        assert!(st.next_call(1.2).is_none(), "not due yet");
        assert!(matches!(st.next_call(1.6), Some(Call::List)));
        st.finish(&Call::List, Err("boom".into()), 2.0);
        assert_eq!(st.error.as_deref(), Some("boom"));
    }

    #[test]
    fn the_peer_log_polls_only_while_a_file_answers_peers_and_never_starves_the_list() {
        let mut st = State::default();
        st.files = vec![file("a", "ready")];
        st.list_due_at = 100.0;
        assert!(st.next_call(1.0).is_none(), "nothing shared: no log polling");
        st.files[0].flags.share_answers = true;
        let c = st.next_call(1.0).unwrap();
        assert!(matches!(c, Call::PeerLog));
        let json = r#"[{"at":3600000,"from":"abcdefghij","q":"total?","files":["Sales.xlsx"],"outcome":"answered: aggregate"}]"#;
        st.finish(&c, Ok(json.into()), 1.0);
        assert_eq!(st.peer_log.len(), 1);
        assert_eq!(st.list_due_at, 100.0, "a log refresh leaves the list schedule alone");
        assert!(st.next_call(2.0).is_none(), "every 5 s");
        assert!(matches!(st.next_call(6.5), Some(Call::PeerLog)));
        st.finish(&Call::PeerLog, Err("x".into()), 6.5);
        assert!(st.error.is_none(), "a failed log poll is not an error banner");
        assert!(matches!(st.next_call(100.0), Some(Call::List)));
    }

    #[test]
    fn peer_log_lines_drop_bidi_overrides_from_the_peers_text() {
        let e = PeerLogEntry { at: 0.0, from: "p\u{202e}eer".into(), q: "total\u{202e}gnp.exe".into(), files: vec![], outcome: "answered".into() };
        let line = peer_log_line(&e);
        assert!(!line.contains('\u{202e}'), "{line}");
        assert!(line.contains("totalgnp.exe"));
    }

    #[test]
    fn peer_log_lines_flatten_the_peers_text() {
        let e = PeerLogEntry { at: 3_660_000.0, from: "abcdefghijkl".into(), q: "a\nb".repeat(60), files: vec!["S.xlsx".into()], outcome: "refused: rows not allowed".into() };
        let l = peer_log_line(&e);
        assert!(l.starts_with("01:01 UTC · peer abcdefgh · \"a"));
        assert!(!l.contains('\n') && l.ends_with("refused: rows not allowed · S.xlsx"));
    }

    #[test]
    fn column_toggles() {
        let mut c = vec![];
        assert!(toggle_column(&mut c, "Region", true));
        assert!(!toggle_column(&mut c, "Region", true));
        assert!(toggle_column(&mut c, "Revenue", true));
        assert!(toggle_column(&mut c, "Region", false));
        assert_eq!(c, vec!["Revenue".to_owned()]);
    }

    #[test]
    fn flags_carry_the_peer_policy_in_the_js_shape() {
        let f: Flags = serde_json::from_str(r#"{"enabled":true,"shareAnswers":true,"allowRows":true,"columns":["Region"]}"#).unwrap();
        assert!(f.allow_rows && !f.allow_what_if && f.columns == vec!["Region".to_owned()]);
        let j = serde_json::to_value(&f).unwrap();
        assert_eq!(j["allowRows"], true);
        assert_eq!(j["allowWhatIf"], false);
        assert_eq!(j["columns"][0], "Region");
        // an older worker's flags (no policy keys) read as off
        let old: Flags = serde_json::from_str(r#"{"enabled":true,"shareAnswers":true,"shareName":false}"#).unwrap();
        assert!(!old.allow_rows && old.columns.is_empty());
    }

    #[test]
    fn queued_calls_go_first_and_trigger_refresh() {
        let mut st = State::default();
        st.list_due_at = 50.0;
        st.enqueue(Call::Remove("a".into()));
        let c = st.next_call(1.0).unwrap();
        assert!(matches!(c, Call::Remove(_)));
        st.finish(&c, Ok(String::new()), 1.0);
        assert!(matches!(st.next_call(1.0), Some(Call::List)), "refresh right after a change");
    }

    #[test]
    fn stale_list_does_not_undo_a_pending_toggle() {
        let mut st = State::default();
        let _ = st.next_call(0.0);
        st.enqueue(Call::SetFlags("a".into(), Flags::default()));
        st.finish(&Call::List, Ok(r#"[{"id":"a","name":"n","kind":"csv","stage":"ready"}]"#.into()), 0.1);
        assert!(st.files.is_empty());
    }

    #[test]
    fn preview_requests_dedupe_and_stale_results_drop() {
        let mut st = State::default();
        st.files = vec![file("a", "ready")];
        st.open_source(&Source { file: "a".into(), name: "a.xlsx".into(), r#ref: Some("Sales!B2:B40".into()), ..Default::default() });
        assert_eq!(st.preview.highlight, Some(CellRange { c0: 1, r0: 1, c1: 1, r1: 39 }));
        assert_eq!(st.preview.sheet.as_deref(), Some("Sales"));
        st.open_source(&Source { file: "a".into(), name: "a.xlsx".into(), r#ref: Some("'Q 2'!A1".into()), ..Default::default() });
        assert_eq!(st.queue.iter().filter(|c| matches!(c, Call::Preview { .. })).count(), 1);
        let old = Call::Preview { seq: 1, json: String::new() };
        st.busy = true;
        st.finish(&old, Ok(r#"{"kind":"text"}"#.into()), 0.0);
        assert!(st.preview.data.is_none(), "stale");
        let cur = Call::Preview { seq: st.preview.seq, json: String::new() };
        st.busy = true;
        st.finish(&cur, Ok(r#"{"kind":"grid","sheets":["Q 2"],"grid":[[{"a":"A1","v":1.5,"f":"=1+0.5"}]]}"#.into()), 0.0);
        let d = st.preview.data.as_ref().unwrap();
        assert_eq!(cell_text(&d.grid[0][0]), "1.5");
        assert!(!st.preview.loading);
    }

    #[test]
    fn open_source_for_documents() {
        let mut st = State::default();
        let mut f = file("d", "ready");
        f.kind = "pdf".into();
        st.files = vec![f];
        st.open_source(&Source { file: "d".into(), name: "d.pdf".into(), page: Some(4), block: Some("b9".into()), ..Default::default() });
        assert!(!st.preview.is_grid);
        assert_eq!(st.preview.page, Some(4));
        assert_eq!(st.preview.highlight_block.as_deref(), Some("b9"));
        match st.queue.back() {
            Some(Call::Preview { json, .. }) => assert!(json.contains("\"page\":4")),
            _ => panic!("no preview call"),
        }
    }

    #[test]
    fn highlight_rules() {
        let b = PBlock { id: "b1".into(), source: Some("Terms > Fees".into()), ..Default::default() };
        assert!(block_highlighted(&b, Some("b1"), None));
        assert!(block_highlighted(&b, None, Some("Terms > Fees")));
        assert!(block_highlighted(&b, None, Some("Terms")));
        assert!(!block_highlighted(&b, None, Some("Term")));
        assert!(!block_highlighted(&b, Some("b2"), None));
    }

    #[test]
    fn ocr_tags_and_cells() {
        let b = PBlock { kind: "paragraph".into(), confidence: Some(0.874), ..Default::default() };
        assert_eq!(block_tag(&b).as_deref(), Some("OCR 87%"));
        assert_eq!(block_tag(&PBlock { kind: "ocr".into(), ..Default::default() }).as_deref(), Some("OCR"));
        assert_eq!(block_tag(&PBlock::default()), None);
        let c = PCell { a: "A1".into(), v: serde_json::json!(1234.5), w: Some("1,234.50".into()), f: None };
        assert_eq!(cell_text(&c), "1,234.50");
        assert_eq!(cell_text(&PCell { v: serde_json::Value::Null, ..Default::default() }), "");
        assert_eq!(cell_text(&PCell { v: serde_json::json!(true), ..Default::default() }), "true");
    }

    #[test]
    fn formatting_and_summary() {
        assert_eq!(format_size(900), "900 B");
        assert_eq!(format_size(2048), "2 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(summary_text(&[]), "No documents");
        let files = vec![file("a", "ready"), file("b", "ready"), file("c", "ready"), file("d", "parsing")];
        assert_eq!(summary_text(&files), "3 files ready · 1 parsing");
        assert_eq!(summary_text(&[file("a", "ready")]), "1 file ready");
        assert_eq!(summary_text(&[file("a", "error")]), "0 files ready · 1 failed");
        let mut off = file("e", "ready");
        off.flags.enabled = false;
        let mut v = files;
        v.push(off);
        assert_eq!(ready_ids_of(&v), vec!["a", "b", "c"]);
        assert_eq!(match_rate_text(Some(0.94)), Some(("94.0%".into(), true)));
        assert_eq!(match_rate_text(Some(0.95)), Some(("95.0%".into(), false)));
        assert_eq!(match_rate_text(None), None);
    }

    #[test]
    fn row_text() {
        let mut f = file("a", "ocr");
        f.detail = Some("OCR page 3 of 12".into());
        assert_eq!(stage_text(&f), "reading scanned pages (OCR): OCR page 3 of 12");
        f.stage = "ready".into();
        assert_eq!(stage_text(&f), "ready");
        f.workbook = Some(WorkbookInfo { sheets: 2, tables: 3, formulas: 9, match_rate: Some(0.98), columns: vec![] });
        assert_eq!(info_line(&f).unwrap(), "2 sheets · 3 tables · 9 formulas · 98.0% formulas match Excel");
        f.workbook = None;
        f.document = Some(DocumentInfo { pages: Some(12), blocks: 80, ocr_pages: Some(3) });
        assert_eq!(info_line(&f).unwrap(), "12 pages · 80 blocks · 3 OCR pages");
        f.issues = IssueCounts::default();
        assert_eq!(kind_icon("pdf"), "📕");
    }

    #[test]
    fn preview_cells_from_a_file_are_cleaned_and_capped() {
        let c = PCell { v: serde_json::json!(format!("\u{202e}evil\n{}", "q".repeat(10_000))), ..Default::default() };
        let t = cell_text(&c);
        assert!(!t.contains('\u{202e}') && !t.contains('\n'));
        assert!(t.chars().count() <= PREVIEW_CELL_CHARS);
        let w = PCell { w: Some("\u{200b}1,234\u{0}".into()), ..Default::default() };
        assert_eq!(cell_text(&w), "1,234 ");
    }

    fn finding(check: &str, sev: &str, sheet: &str, cells: &[&str]) -> Finding {
        Finding { check: check.into(), severity: sev.into(), sheet: sheet.into(), cells: cells.iter().map(|c| c.to_string()).collect(), message: format!("{check} problem"), evidence: serde_json::Value::Null }
    }

    #[test]
    fn audit_json_parses_and_ignores_new_fields() {
        let j = r#"{"findings":[{"check":"total-range","severity":"error","sheet":"Q 2","cells":["B10"],"message":"Total skips B9","evidence":{"totalCells":4},"extra":1}]}"#;
        let v = parse_audit(j).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].evidence["totalCells"], 4);
        assert!(parse_audit("{}").unwrap().is_empty());
        assert!(parse_audit("nope").is_err());
    }

    #[test]
    fn findings_group_errors_first_and_keep_order() {
        let v = vec![
            finding("hidden", "info", "S", &[]),
            finding("pattern-break", "warning", "S", &["C3"]),
            finding("circular", "error", "S", &["A1"]),
            finding("ref-error", "error", "S", &["A2"]),
            finding("x", "weird", "S", &[]),
        ];
        let g = group_findings(&v);
        assert_eq!(g.iter().map(|(s, l)| (*s, l.len())).collect::<Vec<_>>(), vec![("error", 2), ("warning", 1), ("info", 2)]);
        assert_eq!(g[0].1[0].check, "circular");
        assert_eq!(audit_counts_text(&v), "2 errors · 1 warning · 2 notes");
        assert_eq!(audit_counts_text(&[]), "no problems");
        assert!(group_findings(&[]).is_empty());
    }

    #[test]
    fn finding_locations_and_preview_requests() {
        let mut f = finding("total-range", "error", "Q 2", &["B10", "B11", "B12", "B13"]);
        f.evidence = serde_json::json!({"totalCells": 6});
        assert_eq!(finding_where(&f), "Q 2!B10, B11, B12 (+3 more)");
        assert_eq!(finding_where(&finding("hidden", "info", "Data", &[])), "Data");
        assert_eq!(finding_where(&finding("truncated", "info", "(workbook)", &[])), "");

        let src = finding_source("id1", "a.xlsx", &f);
        assert_eq!(src.r#ref.as_deref(), Some("'Q 2'!B10"));
        // the same machinery as a citation: highlight and sheet are set, a grid preview is queued
        let mut st = State::default();
        st.files.push(file("id1", "ready"));
        st.open_source(&src);
        assert_eq!(st.preview.sheet.as_deref(), Some("Q 2"));
        assert_eq!(st.preview.highlight, Some(CellRange { c0: 1, r0: 9, c1: 1, r1: 9 }));
        assert_eq!(finding_source("i", "n", &finding("hidden", "info", "Data", &[])).r#ref.as_deref(), Some("Data!"));
        assert_eq!(finding_source("i", "n", &finding("circular", "error", "It's", &["A1"])).r#ref.as_deref(), Some("'It''s'!A1"));
    }

    #[test]
    fn audit_runs_once_and_a_rerun_replaces_results() {
        let mut st = State::default();
        st.start_audit("a");
        st.start_audit("a"); // already running: not queued twice
        assert_eq!(st.queue.iter().filter(|c| matches!(c, Call::Audit(_))).count(), 1);
        let call = st.queue.pop_front().unwrap();
        st.finish(&call, Ok(r#"{"findings":[{"check":"circular","severity":"error","sheet":"S","cells":["A1"],"message":"m"}]}"#.into()), 0.0);
        assert!(!st.audits["a"].running);
        assert_eq!(st.audits["a"].result.as_ref().unwrap().as_ref().unwrap().len(), 1);
        assert_eq!(st.list_due_at, 0.0, "refresh the list so merged issues show");
        st.start_audit("a");
        let call = st.queue.pop_front().unwrap();
        st.finish(&call, Ok(r#"{"findings":[]}"#.into()), 0.0);
        assert!(st.audits["a"].result.as_ref().unwrap().as_ref().unwrap().is_empty());
        st.start_audit("a");
        let call = st.queue.pop_front().unwrap();
        st.finish(&call, Err("Only spreadsheets can be audited.".into()), 0.0);
        assert!(st.audits["a"].result.as_ref().unwrap().is_err());
        assert!(checks_ran_text().contains("circular references"));
    }
}
