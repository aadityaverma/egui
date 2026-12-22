//! The deterministic layer: raw model text in, validated nodes and issue codes out.
//!
//! Implements `pocagi/docs/ui-node-contract.md` rule for rule. The model is
//! unreliable by nature, so everything it can get wrong is absorbed here and
//! nothing downstream (renderer, state feedback) needs to defend itself.

use super::model::{
    BadgeColor, BarItem, BoxItem, Bubble, CalloutKind, CfgBlock, CfgEdge, CfgKind, ChartStyle,
    ChecklistItem, CodeLang, GraphEdge, GraphLayout, GraphNode, InputKind, Issue, KvItem, Node,
    Segment, Series, Tab, TimelineRow, TreeItem, Trend,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub const MAX_NODES: usize = 6;
pub const MAX_CHECKLIST_ITEMS: usize = 8;
pub const MAX_COMBO_OPTIONS: usize = 6;
pub const MAX_SECTION_CHILDREN: usize = 4;

const MAX_TEXT: usize = 200;
const MAX_HEADING: usize = 60;
const MAX_BADGE: usize = 24;
const MAX_BUTTON: usize = 40;
const MAX_LABEL: usize = 60;
const MAX_OPTION: usize = 30;
const MAX_URL: usize = 200;
const MAX_UNIT: usize = 8;
const MAX_INPUT_VALUE: usize = 120;
const MAX_INPUT_HINT: usize = 60;
const MAX_RATING: u8 = 5;
const MAX_SORTABLE_ITEMS: usize = 8;
const MAX_SORTABLE_ITEM: usize = 40;
const MAX_SPINNER: usize = 40;
const MAX_CALLOUT: usize = 160;
const MAX_STAT_LABEL: usize = 30;
const MAX_STAT_VALUE: usize = 16;
const MAX_STAT_DELTA: usize = 12;
const MAX_KV_ITEMS: usize = 8;
const MAX_KV_KEY: usize = 30;
const MAX_KV_VALUE: usize = 60;
const MAX_TABLE_COLS: usize = 4;
const MAX_TABLE_ROWS: usize = 6;
const MAX_TABLE_COL: usize = 20;
const MAX_TABLE_CELL: usize = 40;
const MAX_TABS: usize = 4;
const MAX_TAB_TITLE: usize = 24;
const MAX_TAB_MD: usize = 160;
const MAX_TREE_ITEMS: usize = 6;
const MAX_TREE_CHILDREN: usize = 6;
const MAX_TREE_TEXT: usize = 40;
const MAX_CODE: usize = 300;
// v3 visualisations (mirror LIMITS in pocagi/src/ui/catalog.js).
const MAX_VIZ_TITLE: usize = 40;
const MAX_AXIS_LABEL: usize = 24;
const MAX_CHART_SERIES: usize = 4;
const MAX_SERIES_NAME: usize = 24;
const MAX_CHART_POINTS: usize = 32;
const MAX_BAR_ITEMS: usize = 16;
const MAX_BAR_LABEL: usize = 20;
const MAX_BOX_ITEMS: usize = 8;
const MAX_BAND_POINTS: usize = 32;
const MAX_HEAT_SIZE: usize = 12;
const MAX_HEAT_LABEL: usize = 12;
const MAX_TIMELINE_ROWS: usize = 6;
const MAX_TIMELINE_SEGMENTS: usize = 8;
const MAX_TIMELINE_LABEL: usize = 20;
const MAX_TIMELINE_STATE: usize = 16;
const MAX_GRAPH_NODES: usize = 20;
const MAX_GRAPH_EDGES: usize = 40;
const MAX_GRAPH_ID: usize = 12;
const MAX_GRAPH_LABEL: usize = 20;
const MAX_GRAPH_EDGE_LABEL: usize = 12;
const MAX_CFG_BLOCKS: usize = 8;
const MAX_CFG_LINES: usize = 6;
const MAX_CFG_LINE: usize = 40;
const MAX_CFG_ID: usize = 10;
const MAX_CFG_EDGES: usize = 14;
const MAX_BUBBLE_ITEMS: usize = 16;
const MAX_BUBBLE_LABEL: usize = 16;
const MAX_BUBBLE_GROUP: usize = 12;

#[derive(Clone, Debug, PartialEq)]
pub struct Validated {
    pub nodes: Vec<Node>,
    /// Sorted by code, de-duplicated.
    pub issues: Vec<Issue>,
}

pub fn parse_and_validate(raw: &str) -> Validated {
    let trimmed = raw.trim();
    let mut ctx = Ctx {
        issues: BTreeSet::new(),
    };
    let mut nodes: Vec<Node> = match parse_items(trimmed, &mut ctx.issues) {
        Some(items) => items.iter().filter_map(|v| ctx.node(v, false)).collect(),
        None => Vec::new(),
    };

    if nodes.is_empty() {
        // Nothing usable: the reply still has to say something, so show it as
        // prose. A blank reply has nothing to show and is not a parse failure.
        if trimmed.is_empty() {
            return finish(Vec::new(), ctx.issues);
        }
        ctx.flag(Issue::ParseFailed);
        return finish(vec![Node::text(trimmed)], ctx.issues);
    }

    nodes = ctx.dedupe(nodes);

    if !matches!(nodes.first(), Some(Node::Text { .. })) {
        if let Some(i) = nodes.iter().position(|n| matches!(n, Node::Text { .. })) {
            let t = nodes.remove(i);
            nodes.insert(0, t);
            ctx.flag(Issue::ReorderedText);
        }
    }
    if nodes.len() > MAX_NODES {
        nodes.truncate(MAX_NODES);
        ctx.flag(Issue::TooManyNodes);
    }
    let names = super::formula::input_names(&nodes);
    for n in &mut nodes {
        check_formulas(n, &names, &mut ctx);
    }
    finish(nodes, ctx.issues)
}

/// A stat's `formula` survives only if it compiles against the reply's slider and
/// number names; otherwise it is removed (the stored `value` stays), `bad_formula`.
/// Inputs are never formulas, so a cycle cannot be written.
fn check_formulas(n: &mut Node, names: &std::collections::HashSet<String>, ctx: &mut Ctx) {
    match n {
        Node::Section { children, .. } => {
            for c in children {
                check_formulas(c, names, ctx);
            }
        }
        Node::Stat { formula, .. } if !formula.is_empty() => {
            if super::formula::compile(formula, &|name| names.contains(name)).is_err() {
                formula.clear();
                ctx.flag(Issue::BadFormula);
            }
        }
        _ => {}
    }
}

/// Text of a shared fixture file. `POCAGI_FIXTURES` (a directory) overrides the
/// default, the main checkout next to this repo, so a lane can test its own worktree.
#[cfg(test)]
pub(crate) fn fixture_text(name: &str) -> String {
    let dir = std::env::var("POCAGI_FIXTURES").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../../pocagi/test/fixtures").to_owned()
    });
    std::fs::read_to_string(format!("{dir}/{name}")).unwrap_or_else(|e| panic!("{dir}/{name}: {e}"))
}

/// Orders issues by their code string, the order the contract promises.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ByCode(Issue);
impl Ord for ByCode {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.code().cmp(other.0.code())
    }
}
impl PartialOrd for ByCode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn finish(nodes: Vec<Node>, issues: BTreeSet<ByCode>) -> Validated {
    Validated {
        nodes,
        issues: issues.into_iter().map(|b| b.0).collect(),
    }
}

// ---------------------------------------------------------------- parsing

/// Rule 1. `None` means nothing usable was found.
fn parse_items(raw: &str, issues: &mut BTreeSet<ByCode>) -> Option<Vec<Value>> {
    let text = strip_fence(raw);
    let start = text.find(['[', '{'])?;
    let body = &text[start..];

    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
    if let Some(Ok(value)) = stream.next() {
        return match value {
            Value::Array(items) => Some(items),
            Value::Object(mut obj) => {
                // `{"nodes":[...]}` is a wrapper, not a node.
                if !obj.contains_key("type") && matches!(obj.get("nodes"), Some(Value::Array(_))) {
                    match obj.remove("nodes") {
                        Some(Value::Array(items)) => Some(items),
                        _ => None,
                    }
                } else {
                    Some(vec![Value::Object(obj)])
                }
            }
            _ => None,
        };
    }

    // Truncated or otherwise broken: keep every complete leading object.
    let salvaged = salvage(body);
    if salvaged.is_empty() {
        None
    } else {
        issues.insert(ByCode(Issue::Salvaged));
        Some(salvaged)
    }
}

/// Content of the first code fence, or the text itself when there is none.
/// An unterminated fence runs to the end, which is what a cut-off reply looks like.
fn strip_fence(raw: &str) -> &str {
    let Some(open) = raw.find("```") else {
        return raw;
    };
    let after = &raw[open + 3..];
    // Info string (`json`), then any whitespace, up to the payload.
    let body = after
        .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        .trim_start();
    match body.find("```") {
        Some(close) => &body[..close],
        None => body,
    }
}

fn salvage(body: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let bytes = body.as_bytes();
    let mut i = if body.starts_with('{') {
        // Step into a `{"nodes":[` wrapper.
        match wrapper_array_start(body) {
            Some(rest) => rest,
            None => return out,
        }
    } else if body.starts_with('[') {
        1
    } else {
        return out;
    };
    loop {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'{' {
            return out;
        }
        let Some(end) = object_end(bytes, i) else {
            return out;
        };
        match serde_json::from_str::<Value>(&body[i..=end]) {
            Ok(v) => out.push(v),
            Err(_) => return out,
        }
        i = end + 1;
    }
}

/// Byte offset just past the `[` of a leading `{ "nodes" : [`, if present.
fn wrapper_array_start(body: &str) -> Option<usize> {
    let rest = body.strip_prefix('{')?.trim_start();
    let rest = rest.strip_prefix("\"nodes\"")?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    rest.strip_prefix('[')?;
    Some(body.len() - rest.len() + 1)
}

/// Index of the `}` closing the object that opens at `start`, string-aware.
fn object_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

// ------------------------------------------------------------- validation

/// A table: its validated columns and rows.
type TableParts = (Vec<String>, Vec<Vec<String>>);

struct Ctx {
    issues: BTreeSet<ByCode>,
}

enum Text {
    Ok(String),
    Drop,
}

/// Options for [`Ctx::opt`].
#[derive(Clone, Copy)]
struct Opt {
    /// Cut without raising `truncated`.
    silent: bool,
    /// Blank a placeholder (raising `placeholder`) instead of dropping the node.
    blank_placeholder: bool,
}

impl Ctx {
    fn flag(&mut self, issue: Issue) {
        self.issues.insert(ByCode(issue));
    }

    /// A required text field: blank drops the node, a placeholder drops it,
    /// over-long text is cut to `max`.
    fn text(&mut self, v: Option<&Value>, max: usize) -> Text {
        let s = v.and_then(Value::as_str).unwrap_or("").trim();
        if s.is_empty() {
            self.flag(Issue::DroppedEmpty);
            return Text::Drop;
        }
        if is_placeholder(s) {
            self.flag(Issue::Placeholder);
            return Text::Drop;
        }
        Text::Ok(self.cut(s, max))
    }

    /// An optional string: non-strings are `""`, the node is never dropped.
    fn opt(&mut self, v: Option<&Value>, max: usize, o: Opt) -> String {
        let Some(s) = v.and_then(Value::as_str) else {
            return String::new();
        };
        let s = s.trim();
        let t = if s.chars().count() > max {
            if !o.silent {
                self.flag(Issue::Truncated);
            }
            s.chars().take(max).collect::<String>().trim().to_owned()
        } else {
            s.to_owned()
        };
        if o.blank_placeholder && !t.is_empty() && is_placeholder(&t) {
            self.flag(Issue::Placeholder);
            return String::new();
        }
        t
    }

    /// A list of text fields: bad entries are dropped with the usual issue,
    /// duplicates are dropped silently. Non-arrays are an empty list.
    fn text_list(&mut self, v: Option<&Value>, max: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for item in v.and_then(Value::as_array).into_iter().flatten() {
            if let Text::Ok(s) = self.text(Some(item), max) {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        out
    }

    fn cut(&mut self, s: &str, max: usize) -> String {
        if s.chars().count() > max {
            self.flag(Issue::Truncated);
            s.chars().take(max).collect::<String>().trim().to_owned()
        } else {
            s.to_owned()
        }
    }

    /// A small model that loops repeats a node verbatim; keep the first.
    fn dedupe(&mut self, nodes: Vec<Node>) -> Vec<Node> {
        let mut kept: Vec<Node> = Vec::with_capacity(nodes.len());
        for n in nodes {
            if kept.contains(&n) {
                self.flag(Issue::Duplicate);
            } else {
                kept.push(n);
            }
        }
        kept
    }

    /// `combo` and `radio` share every rule.
    fn choice(&mut self, obj: &Map<String, Value>) -> Option<(String, Vec<String>, String)> {
        let label = match self.text(obj.get("label"), MAX_LABEL) {
            Text::Ok(s) => s,
            Text::Drop => return None,
        };
        let raw = obj
            .get("options")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        if raw.is_none() {
            self.flag(Issue::DroppedEmpty);
            return None;
        }
        let mut options = self.text_list(obj.get("options"), MAX_OPTION);
        if options.is_empty() {
            return None;
        }
        if options.len() > MAX_COMBO_OPTIONS {
            options.truncate(MAX_COMBO_OPTIONS);
            self.flag(Issue::Truncated);
        }
        let selected = obj
            .get("selected")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| options.iter().any(|o| o == s))
            .map(str::to_owned);
        let selected = selected.unwrap_or_else(|| {
            self.flag(Issue::SelectedFixed);
            options[0].clone()
        });
        Some((label, options, selected))
    }

    fn node(&mut self, v: &Value, in_section: bool) -> Option<Node> {
        let Some(obj) = v.as_object() else {
            self.flag(Issue::UnknownType);
            return None;
        };
        let get = |k: &str| obj.get(k);
        let ty = get("type").and_then(Value::as_str).unwrap_or("");

        macro_rules! req {
            ($key:expr, $max:expr) => {
                match self.text(get($key), $max) {
                    Text::Ok(s) => s,
                    Text::Drop => return None,
                }
            };
        }

        Some(match ty {
            "text" => Node::Text {
                md: req!("md", MAX_TEXT),
            },
            "heading" => Node::Heading {
                md: req!("md", MAX_HEADING),
            },
            "badge" => {
                let label = req!("label", MAX_BADGE);
                let color = match get("color")
                    .and_then(Value::as_str)
                    .and_then(BadgeColor::parse)
                {
                    Some(c) => c,
                    None => {
                        self.flag(Issue::Clamped);
                        BadgeColor::Gray
                    }
                };
                Node::Badge { label, color }
            }
            "checklist" => {
                let items = self.checklist_items(get("items"))?;
                if items.is_empty() {
                    return None;
                }
                Node::Checklist { items }
            }
            "checkbox" => Node::Checkbox {
                label: req!("label", MAX_LABEL),
                checked: get("checked").and_then(Value::as_bool).unwrap_or(false),
            },
            "slider" => {
                let label = req!("label", MAX_LABEL);
                let (min, max, value) = self.slider(get("min"), get("max"), get("value"));
                Node::Slider {
                    label,
                    min,
                    max,
                    value,
                }
            }
            "combo" => {
                let (label, options, selected) = self.choice(obj)?;
                Node::Combo {
                    label,
                    options,
                    selected,
                }
            }
            "button" => Node::Button {
                label: req!("label", MAX_BUTTON),
            },
            "progress" => {
                let label = req!("label", MAX_LABEL);
                let raw = number(get("value"));
                let value = raw.clamp(0.0, 1.0);
                if value != raw {
                    self.flag(Issue::Clamped);
                }
                Node::Progress { label, value }
            }
            "link" => {
                let label = req!("label", MAX_LABEL);
                let url = get("url").and_then(Value::as_str).unwrap_or("").trim();
                let lower = url.to_ascii_lowercase();
                if !(lower.starts_with("http://") || lower.starts_with("https://"))
                    || url.chars().count() > MAX_URL
                {
                    self.flag(Issue::BadUrl);
                    return None;
                }
                Node::Link {
                    label,
                    url: url.to_owned(),
                }
            }
            "section" => {
                if in_section {
                    self.flag(Issue::NestedSection);
                    return None;
                }
                let title = req!("title", MAX_LABEL);
                let open = get("open").and_then(Value::as_bool).unwrap_or(false);
                let Some(raw) = get("children")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                else {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                };
                let children: Vec<Node> = raw.iter().filter_map(|c| self.node(c, true)).collect();
                // Dedupe before the cap, so a loop cannot crowd out real children.
                let mut children = self.dedupe(children);
                if children.len() > MAX_SECTION_CHILDREN {
                    children.truncate(MAX_SECTION_CHILDREN);
                    self.flag(Issue::Truncated);
                }
                if children.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Section {
                    title,
                    open,
                    children,
                }
            }
            "switch" => Node::Switch {
                label: req!("label", MAX_LABEL),
                checked: get("checked").and_then(Value::as_bool).unwrap_or(false),
            },
            "radio" => {
                let (label, options, selected) = self.choice(obj)?;
                Node::Radio {
                    label,
                    options,
                    selected,
                }
            }
            "number" => {
                let label = req!("label", MAX_LABEL);
                let (min, max, value) = self.slider(get("min"), get("max"), get("value"));
                let unit = self.opt(
                    get("unit"),
                    MAX_UNIT,
                    Opt {
                        silent: true,
                        blank_placeholder: false,
                    },
                );
                Node::Number {
                    label,
                    value,
                    min,
                    max,
                    unit,
                }
            }
            "input" => {
                let label = req!("label", MAX_LABEL);
                let kind = match get("kind")
                    .and_then(Value::as_str)
                    .and_then(InputKind::parse)
                {
                    Some(k) => k,
                    None => {
                        self.flag(Issue::Clamped);
                        InputKind::Text
                    }
                };
                let loud = Opt {
                    silent: false,
                    blank_placeholder: true,
                };
                let value = self.opt(get("value"), MAX_INPUT_VALUE, loud);
                let hint = self.opt(get("hint"), MAX_INPUT_HINT, loud);
                Node::Input {
                    label,
                    value,
                    hint,
                    kind,
                }
            }
            "color" => {
                let label = req!("label", MAX_LABEL);
                let value = get("value").and_then(Value::as_str).unwrap_or("").trim();
                if !is_hex_colour(value) {
                    self.flag(Issue::BadValue);
                    return None;
                }
                Node::Color {
                    label,
                    value: value.to_ascii_lowercase(),
                }
            }
            "date" => {
                let label = req!("label", MAX_LABEL);
                let value = get("value").and_then(Value::as_str).unwrap_or("").trim();
                if !is_valid_date(value) {
                    self.flag(Issue::BadValue);
                    return None;
                }
                Node::Date {
                    label,
                    value: value.to_owned(),
                }
            }
            "rating" => {
                let label = req!("label", MAX_LABEL);
                let n = number(get("value"));
                // Half away from zero, then into 0..=5.
                let rounded = n.signum() * n.abs().round();
                let value = rounded.clamp(0.0, f64::from(MAX_RATING));
                if value != rounded {
                    self.flag(Issue::Clamped);
                }
                Node::Rating {
                    label,
                    value: value as u8,
                }
            }
            "sortable" => {
                let label = req!("label", MAX_LABEL);
                let mut items = self.text_list(get("items"), MAX_SORTABLE_ITEM);
                if items.is_empty() {
                    if get("items")
                        .and_then(Value::as_array)
                        .is_none_or(|a| a.is_empty())
                    {
                        self.flag(Issue::DroppedEmpty);
                    }
                    return None;
                }
                if items.len() > MAX_SORTABLE_ITEMS {
                    items.truncate(MAX_SORTABLE_ITEMS);
                    self.flag(Issue::Truncated);
                }
                Node::Sortable { label, items }
            }
            "divider" => Node::Divider,
            "spinner" => Node::Spinner {
                label: req!("label", MAX_SPINNER),
            },
            "callout" => {
                let md = req!("md", MAX_CALLOUT);
                let kind = match get("kind")
                    .and_then(Value::as_str)
                    .and_then(CalloutKind::parse)
                {
                    Some(k) => k,
                    None => {
                        self.flag(Issue::Clamped);
                        CalloutKind::Info
                    }
                };
                Node::Callout { kind, md }
            }
            "stat" => {
                let label = req!("label", MAX_STAT_LABEL);
                let value = req!("value", MAX_STAT_VALUE);
                let delta = self.opt(
                    get("delta"),
                    MAX_STAT_DELTA,
                    Opt {
                        silent: true,
                        blank_placeholder: false,
                    },
                );
                let trend = match get("trend").and_then(Value::as_str).and_then(Trend::parse) {
                    Some(t) => t,
                    None => {
                        self.flag(Issue::Clamped);
                        Trend::Flat
                    }
                };
                // Syntax is checked once the whole tree is known (`check_formulas`).
                let formula = get("formula")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                Node::Stat {
                    label,
                    value,
                    delta,
                    trend,
                    formula,
                }
            }
            "kv" => Node::Kv {
                items: self.kv_items(get("items"))?,
            },
            "table" => {
                let (columns, rows) = self.table(get("columns"), get("rows"))?;
                Node::Table { columns, rows }
            }
            "tabs" => Node::Tabs {
                tabs: self.tabs(get("tabs"))?,
            },
            "tree" => {
                let title = req!("title", MAX_TREE_TEXT);
                let items = self.tree_items(get("items"))?;
                Node::Tree { title, items }
            }
            "code" => {
                let lang = match get("lang")
                    .and_then(Value::as_str)
                    .and_then(CodeLang::parse)
                {
                    Some(l) => l,
                    None => {
                        self.flag(Issue::Clamped);
                        CodeLang::Text
                    }
                };
                // Only trailing whitespace goes: indentation is meaningful.
                let code = get("code").and_then(Value::as_str).unwrap_or("").trim_end();
                if code.trim().is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                // No placeholder test: braces and tags are legitimate in code.
                let code = if code.chars().count() > MAX_CODE {
                    self.flag(Issue::Truncated);
                    code.chars().take(MAX_CODE).collect()
                } else {
                    code.to_owned()
                };
                Node::Code { lang, code }
            }
            "chart" | "bars" | "boxplot" | "band" | "heatmap" | "timeline" | "graph" | "cfg"
            | "bubbles" => self.viz(ty, obj)?,
            _ => {
                self.flag(Issue::UnknownType);
                return None;
            }
        })
    }

    /// A finite JSON number (`isNum` in the JS reference).
    fn num(v: Option<&Value>) -> Option<f64> {
        v.and_then(Value::as_f64).filter(|n| n.is_finite())
    }

    /// An optional axis-style label: cut silently, placeholder blanked.
    fn axis(&mut self, v: Option<&Value>, max: usize) -> String {
        self.opt(
            v,
            max,
            Opt {
                silent: true,
                blank_placeholder: true,
            },
        )
    }

    /// Plain optional string (no placeholder test), cut silently.
    fn quiet(&mut self, v: Option<&Value>, max: usize) -> String {
        self.opt(
            v,
            max,
            Opt {
                silent: true,
                blank_placeholder: false,
            },
        )
    }

    fn cap<T>(&mut self, v: &mut Vec<T>, max: usize) {
        if v.len() > max {
            v.truncate(max);
            self.flag(Issue::Truncated);
        }
    }

    /// The nine v3 visualisations. Mirrors `validateViz` in `deterministic.js`.
    fn viz(&mut self, ty: &str, obj: &Map<String, Value>) -> Option<Node> {
        let get = |k: &str| obj.get(k);
        let Text::Ok(title) = self.text(get("title"), MAX_VIZ_TITLE) else {
            return None;
        };
        let arr = |v: Option<&Value>| -> Vec<Value> {
            v.and_then(Value::as_array).cloned().unwrap_or_default()
        };
        Some(match ty {
            "chart" => {
                let Some(raw_series) = get("series").and_then(Value::as_array) else {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                };
                let mut series = Vec::new();
                for sr in raw_series {
                    let Some(so) = sr.as_object() else {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    };
                    let Text::Ok(name) = self.text(so.get("name"), MAX_SERIES_NAME) else {
                        continue;
                    };
                    let style = match so
                        .get("style")
                        .and_then(Value::as_str)
                        .and_then(ChartStyle::parse)
                    {
                        Some(s) => s,
                        None => {
                            self.flag(Issue::Clamped);
                            ChartStyle::Line
                        }
                    };
                    let mut points: Vec<[f64; 2]> = Vec::new();
                    for pt in arr(so.get("points")) {
                        let p = pt.as_array();
                        match (
                            p.and_then(|p| Self::num(p.first())),
                            p.and_then(|p| Self::num(p.get(1))),
                        ) {
                            (Some(x), Some(y)) => points.push([x, y]),
                            _ => self.flag(Issue::DroppedEmpty),
                        }
                    }
                    self.cap(&mut points, MAX_CHART_POINTS);
                    let min = if style == ChartStyle::Scatter { 1 } else { 2 };
                    if points.len() < min {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    series.push(Series {
                        name,
                        style,
                        points,
                    });
                }
                self.cap(&mut series, MAX_CHART_SERIES);
                if series.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Chart {
                    title,
                    x_label: self.axis(get("x_label"), MAX_AXIS_LABEL),
                    y_label: self.axis(get("y_label"), MAX_AXIS_LABEL),
                    series,
                }
            }
            "bars" => {
                let mut bars = Vec::new();
                for b in arr(get("bars")) {
                    let label = match b.as_object() {
                        Some(bo) => match self.text(bo.get("label"), MAX_BAR_LABEL) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(label) = label else { continue };
                    let Some(value) = Self::num(b.get("value")) else {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    };
                    bars.push(BarItem { label, value });
                }
                self.cap(&mut bars, MAX_BAR_ITEMS);
                if bars.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Bars {
                    title,
                    y_label: self.axis(get("y_label"), MAX_AXIS_LABEL),
                    bars,
                }
            }
            "boxplot" => {
                let mut boxes = Vec::new();
                for b in arr(get("boxes")) {
                    let label = match b.as_object() {
                        Some(bo) => match self.text(bo.get("label"), MAX_BAR_LABEL) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(label) = label else { continue };
                    let five: Vec<Option<f64>> = ["min", "q1", "median", "q3", "max"]
                        .iter()
                        .map(|k| Self::num(b.get(*k)))
                        .collect();
                    if five.iter().any(Option::is_none) {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    let five: Vec<f64> = five.into_iter().flatten().collect();
                    let mut sorted = five.clone();
                    sorted.sort_by(f64::total_cmp);
                    if sorted != five {
                        self.flag(Issue::Clamped);
                    }
                    boxes.push(BoxItem {
                        label,
                        min: sorted[0],
                        q1: sorted[1],
                        median: sorted[2],
                        q3: sorted[3],
                        max: sorted[4],
                    });
                }
                self.cap(&mut boxes, MAX_BOX_ITEMS);
                if boxes.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Boxplot {
                    title,
                    y_label: self.axis(get("y_label"), MAX_AXIS_LABEL),
                    boxes,
                }
            }
            "band" => {
                let Text::Ok(name) = self.text(get("name"), MAX_SERIES_NAME) else {
                    return None;
                };
                let mut points: Vec<[f64; 3]> = Vec::new();
                for pt in arr(get("points")) {
                    let p = pt.as_array();
                    match (
                        p.and_then(|p| Self::num(p.first())),
                        p.and_then(|p| Self::num(p.get(1))),
                        p.and_then(|p| Self::num(p.get(2))),
                    ) {
                        (Some(x), Some(m), Some(sp)) => {
                            if sp < 0.0 {
                                self.flag(Issue::Clamped);
                            }
                            points.push([x, m, sp.abs()]);
                        }
                        _ => self.flag(Issue::DroppedEmpty),
                    }
                }
                self.cap(&mut points, MAX_BAND_POINTS);
                if points.len() < 2 {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Band {
                    title,
                    x_label: self.axis(get("x_label"), MAX_AXIS_LABEL),
                    y_label: self.axis(get("y_label"), MAX_AXIS_LABEL),
                    name,
                    points,
                }
            }
            "heatmap" => {
                let mut rows: Vec<Vec<f64>> = Vec::new();
                for r in arr(get("values")) {
                    match r.as_array() {
                        Some(cells) if !cells.is_empty() => rows.push(
                            cells
                                .iter()
                                .map(|c| Self::num(Some(c)).unwrap_or(0.0))
                                .collect(),
                        ),
                        _ => self.flag(Issue::DroppedEmpty),
                    }
                }
                self.cap(&mut rows, MAX_HEAT_SIZE);
                if rows.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                let mut width = rows.iter().map(Vec::len).max().unwrap_or(0);
                if width > MAX_HEAT_SIZE {
                    width = MAX_HEAT_SIZE;
                    self.flag(Issue::Truncated);
                }
                for row in &mut rows {
                    row.truncate(width);
                    row.resize(width, 0.0);
                }
                let height = rows.len();
                let x_labels = self.heat_labels(get("x_labels"), width);
                let y_labels = self.heat_labels(get("y_labels"), height);
                Node::Heatmap {
                    title,
                    x_labels,
                    y_labels,
                    values: rows,
                }
            }
            "timeline" => {
                let mut rows = Vec::new();
                for r in arr(get("rows")) {
                    let label = match r.as_object() {
                        Some(ro) => match self.text(ro.get("label"), MAX_TIMELINE_LABEL) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(label) = label else { continue };
                    let mut segments = Vec::new();
                    for sg in arr(r.get("segments")) {
                        let state = match sg.as_object() {
                            Some(so) => match self.text(so.get("state"), MAX_TIMELINE_STATE) {
                                Text::Ok(s) => Some(s),
                                Text::Drop => None,
                            },
                            None => None,
                        };
                        let Some(state) = state else { continue };
                        let (Some(mut start), Some(mut end)) =
                            (Self::num(sg.get("start")), Self::num(sg.get("end")))
                        else {
                            self.flag(Issue::DroppedEmpty);
                            continue;
                        };
                        if end < start {
                            std::mem::swap(&mut start, &mut end);
                            self.flag(Issue::Clamped);
                        }
                        if end == start {
                            self.flag(Issue::DroppedEmpty);
                            continue;
                        }
                        segments.push(Segment { start, end, state });
                    }
                    self.cap(&mut segments, MAX_TIMELINE_SEGMENTS);
                    if segments.is_empty() {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    rows.push(TimelineRow { label, segments });
                }
                self.cap(&mut rows, MAX_TIMELINE_ROWS);
                if rows.is_empty() {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Timeline { title, rows }
            }
            "graph" => {
                let layout = match get("layout")
                    .and_then(Value::as_str)
                    .and_then(GraphLayout::parse)
                {
                    Some(l) => l,
                    None => {
                        self.flag(Issue::Clamped);
                        GraphLayout::Force
                    }
                };
                let mut nodes: Vec<GraphNode> = Vec::new();
                for n in arr(get("nodes")) {
                    let id = match n.as_object() {
                        Some(no) => match self.text(no.get("id"), MAX_GRAPH_ID) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(id) = id else { continue };
                    if nodes.iter().any(|x| x.id == id) {
                        continue;
                    }
                    let label = self.quiet(n.get("label"), MAX_GRAPH_LABEL);
                    let label = if label.is_empty() { id.clone() } else { label };
                    nodes.push(GraphNode { id, label });
                }
                self.cap(&mut nodes, MAX_GRAPH_NODES);
                if nodes.len() < 2 {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                let mut edges: Vec<GraphEdge> = Vec::new();
                for e in arr(get("edges")) {
                    let (from, to) = endpoints(&e);
                    if !nodes.iter().any(|n| n.id == from) || !nodes.iter().any(|n| n.id == to) {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    if edges.iter().any(|x| x.from == from && x.to == to) {
                        continue;
                    }
                    let label = self.quiet(e.get("label"), MAX_GRAPH_EDGE_LABEL);
                    edges.push(GraphEdge { from, to, label });
                }
                self.cap(&mut edges, MAX_GRAPH_EDGES);
                Node::Graph {
                    title,
                    directed: get("directed").and_then(Value::as_bool) == Some(true),
                    layout,
                    nodes,
                    edges,
                }
            }
            "cfg" => {
                let mut blocks: Vec<CfgBlock> = Vec::new();
                for b in arr(get("blocks")) {
                    let id = match b.as_object() {
                        Some(bo) => match self.text(bo.get("id"), MAX_CFG_ID) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(id) = id else { continue };
                    if blocks.iter().any(|x| x.id == id) {
                        continue;
                    }
                    let mut code: Vec<String> = Vec::new();
                    for line in arr(b.get("code")) {
                        let Some(l) = line.as_str().filter(|l| !l.trim().is_empty()) else {
                            continue;
                        };
                        let l = l.trim_end();
                        if l.chars().count() > MAX_CFG_LINE {
                            self.flag(Issue::Truncated);
                            code.push(l.chars().take(MAX_CFG_LINE).collect());
                        } else {
                            code.push(l.to_owned());
                        }
                    }
                    self.cap(&mut code, MAX_CFG_LINES);
                    if code.is_empty() {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    blocks.push(CfgBlock { id, code });
                }
                self.cap(&mut blocks, MAX_CFG_BLOCKS);
                if blocks.len() < 2 {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                let mut edges: Vec<CfgEdge> = Vec::new();
                for e in arr(get("edges")) {
                    let (from, to) = endpoints(&e);
                    if !blocks.iter().any(|n| n.id == from) || !blocks.iter().any(|n| n.id == to) {
                        self.flag(Issue::DroppedEmpty);
                        continue;
                    }
                    let kind = match e
                        .get("kind")
                        .and_then(Value::as_str)
                        .and_then(CfgKind::parse)
                    {
                        Some(k) => k,
                        None => {
                            self.flag(Issue::Clamped);
                            CfgKind::Next
                        }
                    };
                    if edges
                        .iter()
                        .any(|x| x.from == from && x.to == to && x.kind == kind)
                    {
                        continue;
                    }
                    edges.push(CfgEdge { from, to, kind });
                }
                self.cap(&mut edges, MAX_CFG_EDGES);
                Node::Cfg {
                    title,
                    blocks,
                    edges,
                }
            }
            "bubbles" => {
                let mut items: Vec<Bubble> = Vec::new();
                for it in arr(get("items")) {
                    let label = match it.as_object() {
                        Some(io) => match self.text(io.get("label"), MAX_BUBBLE_LABEL) {
                            Text::Ok(s) => Some(s),
                            Text::Drop => None,
                        },
                        None => None,
                    };
                    let Some(label) = label else { continue };
                    let value = match Self::num(it.get("value")) {
                        Some(v) if v > 0.0 => v,
                        _ => {
                            self.flag(Issue::DroppedEmpty);
                            continue;
                        }
                    };
                    if items.iter().any(|x| x.label == label) {
                        continue;
                    }
                    let group = self.axis(it.get("group"), MAX_BUBBLE_GROUP);
                    items.push(Bubble {
                        label,
                        value,
                        group,
                    });
                }
                self.cap(&mut items, MAX_BUBBLE_ITEMS);
                if items.len() < 2 {
                    self.flag(Issue::DroppedEmpty);
                    return None;
                }
                Node::Bubbles { title, items }
            }
            _ => return None,
        })
    }

    /// Heatmap axis labels: cut to 12, then padded/cut to exactly `n`, silently.
    fn heat_labels(&mut self, v: Option<&Value>, n: usize) -> Vec<String> {
        let mut out: Vec<String> = v
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(n)
            .map(|l| self.quiet(Some(l), MAX_HEAT_LABEL))
            .collect();
        out.resize(n, String::new());
        out
    }

    fn kv_items(&mut self, v: Option<&Value>) -> Option<Vec<KvItem>> {
        let Some(raw) = v.and_then(Value::as_array).filter(|a| !a.is_empty()) else {
            self.flag(Issue::DroppedEmpty);
            return None;
        };
        let mut items = Vec::new();
        for it in raw {
            let Some(obj) = it.as_object() else {
                self.flag(Issue::DroppedEmpty);
                continue;
            };
            let Text::Ok(key) = self.text(obj.get("key"), MAX_KV_KEY) else {
                continue;
            };
            let Text::Ok(value) = self.text(obj.get("value"), MAX_KV_VALUE) else {
                continue;
            };
            items.push(KvItem { key, value });
        }
        if items.is_empty() {
            return None;
        }
        if items.len() > MAX_KV_ITEMS {
            items.truncate(MAX_KV_ITEMS);
            self.flag(Issue::Truncated);
        }
        Some(items)
    }

    fn table(&mut self, columns: Option<&Value>, rows: Option<&Value>) -> Option<TableParts> {
        let (Some(raw_cols), Some(raw_rows)) = (
            columns.and_then(Value::as_array),
            rows.and_then(Value::as_array),
        ) else {
            self.flag(Issue::DroppedEmpty);
            return None;
        };
        let mut cols = Vec::new();
        for c in raw_cols {
            match self.text(Some(c), MAX_TABLE_COL) {
                Text::Ok(s) => cols.push(s),
                // A bad header invalidates the whole table.
                Text::Drop => return None,
            }
        }
        if cols.len() > MAX_TABLE_COLS {
            cols.truncate(MAX_TABLE_COLS);
            self.flag(Issue::Truncated);
        }
        if cols.len() < 2 {
            self.flag(Issue::DroppedEmpty);
            return None;
        }
        let loud = Opt {
            silent: false,
            blank_placeholder: true,
        };
        let mut rows = Vec::new();
        for r in raw_rows {
            let Some(cells) = r.as_array() else {
                self.flag(Issue::DroppedEmpty);
                continue;
            };
            let mut cells: Vec<String> = cells
                .iter()
                .map(|c| self.opt(Some(c), MAX_TABLE_CELL, loud))
                .collect();
            if cells.len() > cols.len() {
                cells.truncate(cols.len());
                self.flag(Issue::Truncated);
            }
            while cells.len() < cols.len() {
                cells.push(String::new());
            }
            if cells.iter().all(String::is_empty) {
                self.flag(Issue::DroppedEmpty);
                continue;
            }
            rows.push(cells);
        }
        if rows.is_empty() {
            return None;
        }
        if rows.len() > MAX_TABLE_ROWS {
            rows.truncate(MAX_TABLE_ROWS);
            self.flag(Issue::Truncated);
        }
        Some((cols, rows))
    }

    fn tabs(&mut self, v: Option<&Value>) -> Option<Vec<Tab>> {
        let Some(raw) = v.and_then(Value::as_array).filter(|a| !a.is_empty()) else {
            self.flag(Issue::DroppedEmpty);
            return None;
        };
        let mut tabs: Vec<Tab> = Vec::new();
        for t in raw {
            let Some(obj) = t.as_object() else {
                self.flag(Issue::DroppedEmpty);
                continue;
            };
            let Text::Ok(title) = self.text(obj.get("title"), MAX_TAB_TITLE) else {
                continue;
            };
            let Text::Ok(md) = self.text(obj.get("md"), MAX_TAB_MD) else {
                continue;
            };
            if !tabs.iter().any(|x| x.title == title) {
                tabs.push(Tab { title, md });
            }
        }
        if tabs.is_empty() {
            return None;
        }
        if tabs.len() > MAX_TABS {
            tabs.truncate(MAX_TABS);
            self.flag(Issue::Truncated);
        }
        Some(tabs)
    }

    fn tree_items(&mut self, v: Option<&Value>) -> Option<Vec<TreeItem>> {
        let Some(raw) = v.and_then(Value::as_array).filter(|a| !a.is_empty()) else {
            self.flag(Issue::DroppedEmpty);
            return None;
        };
        let mut items = Vec::new();
        for it in raw {
            let Some(obj) = it.as_object() else {
                self.flag(Issue::DroppedEmpty);
                continue;
            };
            let Text::Ok(label) = self.text(obj.get("label"), MAX_TREE_TEXT) else {
                continue;
            };
            let mut children = self.text_list(obj.get("children"), MAX_TREE_TEXT);
            if children.len() > MAX_TREE_CHILDREN {
                children.truncate(MAX_TREE_CHILDREN);
                self.flag(Issue::Truncated);
            }
            items.push(TreeItem { label, children });
        }
        if items.is_empty() {
            return None;
        }
        if items.len() > MAX_TREE_ITEMS {
            items.truncate(MAX_TREE_ITEMS);
            self.flag(Issue::Truncated);
        }
        Some(items)
    }

    /// `None`: not an array, or empty (node dropped as empty). `Some(empty)`:
    /// every item was filtered, the reasons are already recorded.
    fn checklist_items(&mut self, v: Option<&Value>) -> Option<Vec<ChecklistItem>> {
        let raw = v.and_then(Value::as_array).filter(|a| !a.is_empty());
        let Some(raw) = raw else {
            self.flag(Issue::DroppedEmpty);
            return None;
        };
        let mut items = Vec::new();
        for item in raw {
            let label = match self.text(item.get("label"), MAX_LABEL) {
                Text::Ok(s) => s,
                Text::Drop => continue,
            };
            let checked = item
                .get("checked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            items.push(ChecklistItem { label, checked });
        }
        if items.len() > MAX_CHECKLIST_ITEMS {
            items.truncate(MAX_CHECKLIST_ITEMS);
            self.flag(Issue::Truncated);
        }
        Some(items)
    }

    fn slider(
        &mut self,
        min: Option<&Value>,
        max: Option<&Value>,
        value: Option<&Value>,
    ) -> (f64, f64, f64) {
        let (mut lo, mut hi) = (number(min), number(max));
        if lo > hi {
            std::mem::swap(&mut lo, &mut hi);
            self.flag(Issue::Clamped);
        } else if lo == hi {
            hi = lo + 1.0;
            self.flag(Issue::Clamped);
        }
        let raw = number(value);
        let v = raw.clamp(lo, hi);
        if v != raw {
            self.flag(Issue::Clamped);
        }
        (lo, hi, v)
    }
}

/// Trimmed `from` / `to` strings of an edge (empty when absent or not strings).
fn endpoints(e: &Value) -> (String, String) {
    let get = |k: &str| {
        e.get(k)
            .and_then(Value::as_str)
            .map_or_else(String::new, |s| s.trim().to_owned())
    };
    (get("from"), get("to"))
}

fn is_hex_colour(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// `YYYY-MM-DD`, a real calendar date (leap years honoured), year 1900..=2100.
pub fn is_valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (Some(y), Some(m), Some(d)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    if !(1900..=2100).contains(&y) || !(1..=12).contains(&m) || d < 1 {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    d <= days[(m - 1) as usize]
}

/// Non-numbers and non-finite numbers count as 0.
fn number(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}

/// The placeholder test from the contract.
///
/// Bare `name`, `title` and `value` are ordinary labels and column headers, so
/// they are *not* placeholders; only the numbered forms (`Item 3`) are.
pub fn is_placeholder(s: &str) -> bool {
    let s = s.trim().to_lowercase();
    const EXACT: &[&str] = &[
        "string",
        "label",
        "text",
        "item",
        "example",
        "placeholder",
        "todo",
        "...",
        "…",
        "xxx",
        "tbd",
        "n/a",
        "option",
        "lorem ipsum",
    ];
    if EXACT.contains(&s.as_str()) || s.contains("lorem ipsum") || leaks_markup(&s) {
        return true;
    }
    // ^(item|option|label|text|name|title|value)\s*\d+$  (the number is required)
    for word in ["item", "option", "label", "text", "name", "title", "value"] {
        if let Some(rest) = s.strip_prefix(word) {
            let digits = rest.trim_start();
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2 {
        let (first, last) = (chars[0], chars[chars.len() - 1]);
        if matches!((first, last), ('<', '>') | ('[', ']') | ('{', '}')) {
            return true;
        }
    }
    false
}

/// Template syntax or HTML a model leaks when it imitates web code:
/// `{{title}}`, `<h3>Study Plan</h3>`. A bare `<` as in `a < b` is not markup.
///
/// Equivalent to `\{\{|\}\}|</?[a-z][a-z0-9]*(\s[^>]*)?>` on lowercased text,
/// without pulling in a regex engine for one pattern.
fn leaks_markup(s: &str) -> bool {
    if s.contains("{{") || s.contains("}}") {
        return true;
    }
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        let after = after.strip_prefix('/').unwrap_or(after);
        let mut chars = after.char_indices();
        if matches!(chars.next(), Some((_, c)) if c.is_ascii_lowercase()) {
            let name_end = chars
                .find(|(_, c)| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
                .map_or(after.len(), |(i, _)| i);
            let tail = &after[name_end..];
            match tail.chars().next() {
                Some('>') => return true,
                Some(c) if c.is_whitespace() && tail.contains('>') => return true,
                _ => {}
            }
        }
        rest = &rest[lt + 1..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Integers and floats compare equal (`0` vs `0.0`), as they do in JS.
    fn canon(v: Value) -> Value {
        match v {
            Value::Number(n) => json!(n.as_f64().unwrap()),
            Value::Array(a) => Value::Array(a.into_iter().map(canon).collect()),
            Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, canon(v))).collect()),
            other => other,
        }
    }

    #[test]
    fn every_golden_fixture_matches_the_contract() {
        let fixtures = fixture_text("ui_nodes_cases.json");
        let cases: Vec<Value> = serde_json::from_str(&fixtures).expect("fixtures parse");
        // 60 cases before the formula lane, 74 with it; never fewer than the original 60.
        assert!(
            cases.len() >= 60,
            "the fixture file lost cases ({})",
            cases.len()
        );
        let mut failures = Vec::new();
        for case in &cases {
            let name = case["name"].as_str().unwrap();
            let got = parse_and_validate(case["input"].as_str().unwrap());
            let got_nodes = canon(serde_json::to_value(&got.nodes).unwrap());
            let got_issues: Vec<&str> = got.issues.iter().map(|i| i.code()).collect();
            let want_nodes = canon(case["nodes"].clone());
            let want_issues: Vec<&str> = case["issues"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            if got_nodes != want_nodes || got_issues != want_issues {
                failures.push(format!(
                    "{name}:\n  got  {got_nodes} {got_issues:?}\n  want {want_nodes} {want_issues:?}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn issues_are_sorted_and_unique() {
        let v = parse_and_validate(
            r#"[{"type":"text","md":"x"},{"type":"progress","label":"A","value":9},{"type":"progress","label":"B","value":9},{"type":"nope"}]"#,
        );
        let codes: Vec<_> = v.issues.iter().map(|i| i.code()).collect();
        assert_eq!(codes, ["clamped", "unknown_type"]);
    }

    #[test]
    fn placeholder_test_matches_the_contract() {
        for p in [
            "string",
            "Label",
            " ITEM ",
            "Name 2",
            "title3",
            "VALUE 10",
            "...",
            "…",
            "Item 3",
            "option2",
            "<name>",
            "[x]",
            "{y}",
            "Lorem ipsum dolor",
            "N/A",
            "TBD",
        ] {
            assert!(is_placeholder(p), "{p:?} should be a placeholder");
        }
        for ok in [
            "Textures",
            "Dark mode",
            "Items left",
            "Name your price",
            "Option A",
            "Buy milk",
            // Ordinary form labels and column headers, not template words.
            "Name",
            " TITLE ",
            "Value",
            "Name:",
        ] {
            assert!(!is_placeholder(ok), "{ok:?} should be accepted");
        }
    }

    #[test]
    fn template_syntax_and_html_are_placeholders_but_comparisons_are_not() {
        for leak in [
            "{{title}}",
            "Hello }} there",
            "<h3>Study Plan</h3>",
            "<b>Go</b>",
            "<br>",
            "<br/ >",
            "<a href=\"x\">link</a>",
            "<DIV class=a>",
            "text <b>bold",
            // Reads as a `<b ...>` tag, exactly as the reference regex does.
            "a<b and c>d",
        ] {
            assert!(is_placeholder(leak), "{leak:?} should be a leak");
        }
        for ok in ["Use a < b", "x <3 y", "5 < 6 > 4", "<3 you", "Dev <-> Prod"] {
            assert!(!is_placeholder(ok), "{ok:?} must not be flagged");
        }
    }

    #[test]
    fn an_unterminated_fence_is_still_read() {
        let v = parse_and_validate("```json\n[{\"type\":\"text\",\"md\":\"Hi\"}]");
        assert_eq!(v.nodes, vec![Node::text("Hi")]);
        assert!(v.issues.is_empty());
    }

    #[test]
    fn overlong_text_is_cut_and_flagged() {
        let long = "a".repeat(500);
        let v = parse_and_validate(&json!([{"type":"text","md":long}]).to_string());
        match &v.nodes[0] {
            Node::Text { md } => assert_eq!(md.chars().count(), 200),
            other => panic!("{other:?}"),
        }
        assert_eq!(v.issues, vec![Issue::Truncated]);
    }

    #[test]
    fn braces_inside_strings_do_not_confuse_salvage() {
        let v =
            parse_and_validate(r#"[{"type":"text","md":"a } b { c"},{"type":"button","label":"Go"#);
        assert_eq!(v.nodes, vec![Node::text("a } b { c")]);
        assert_eq!(v.issues, vec![Issue::Salvaged]);
    }

    #[test]
    fn duplicates_are_dropped_before_the_caps_make_room_for_real_nodes() {
        let rep: Vec<String> = (0..4)
            .map(|_| r#"{"type":"button","label":"A"}"#.to_owned())
            .collect();
        let raw = format!(
            r#"[{{"type":"text","md":"x"}},{},{{"type":"button","label":"B"}}]"#,
            rep.join(",")
        );
        let v = parse_and_validate(&raw);
        assert_eq!(v.nodes.len(), 3, "x, A, B: no too_many_nodes from the loop");
        assert_eq!(v.issues, vec![Issue::Duplicate]);

        let kids = r#"[{"type":"text","md":"x"},{"type":"section","title":"S","open":true,"children":[{"type":"button","label":"A"},{"type":"button","label":"A"},{"type":"button","label":"A"},{"type":"button","label":"A"},{"type":"button","label":"A"},{"type":"button","label":"B"}]}]"#;
        let v = parse_and_validate(kids);
        match &v.nodes[1] {
            Node::Section { children, .. } => assert_eq!(children.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            v.issues,
            vec![Issue::Duplicate],
            "deduped before the cap, so no truncated"
        );
    }

    #[test]
    fn a_blank_selected_becomes_the_first_option_and_is_flagged() {
        let v = parse_and_validate(
            r#"[{"type":"text","md":"x"},{"type":"combo","label":"Size","options":["S","M"],"selected":""}]"#,
        );
        assert_eq!(v.issues, vec![Issue::SelectedFixed]);
        assert!(matches!(&v.nodes[1], Node::Combo { selected, .. } if selected == "S"));
    }

    fn one(node: &str) -> Validated {
        parse_and_validate(&format!(r#"[{{"type":"text","md":"x"}},{node}]"#))
    }

    #[test]
    fn dates_must_be_real_and_in_range() {
        for ok in ["2024-02-29", "2000-02-29", "1900-01-01", "2100-12-31"] {
            assert!(is_valid_date(ok), "{ok}");
        }
        for bad in [
            "2023-02-29",
            "1900-02-29",
            "2024-13-01",
            "2024-00-10",
            "2024-04-31",
            "1899-12-31",
            "2101-01-01",
            "2024-1-05",
            "24-01-05",
            "2024/01/05",
            "2024-01-05T00",
            "abcd-ef-gh",
        ] {
            assert!(!is_valid_date(bad), "{bad}");
        }
        let v = one(r#"{"type":"date","label":"Due","value":"2023-02-29"}"#);
        assert_eq!(v.nodes.len(), 1);
        assert_eq!(v.issues, vec![Issue::BadValue]);
    }

    #[test]
    fn colours_are_lower_cased_or_the_node_is_dropped() {
        let v = one(r#"{"type":"color","label":"Accent","value":" #3366FF "}"#);
        assert_eq!(
            v.nodes[1],
            Node::Color {
                label: "Accent".into(),
                value: "#3366ff".into()
            }
        );
        assert!(v.issues.is_empty());
        for bad in ["#36f", "3366ff", "#3366fg", "red", "#3366ff00"] {
            let v = one(&format!(
                r#"{{"type":"color","label":"A","value":"{bad}"}}"#
            ));
            assert_eq!(v.nodes.len(), 1, "{bad}");
            assert_eq!(v.issues, vec![Issue::BadValue], "{bad}");
        }
    }

    #[test]
    fn ratings_round_half_away_from_zero_then_clamp() {
        let rating = |n: &str| {
            let v = one(&format!(r#"{{"type":"rating","label":"Q","value":{n}}}"#));
            match &v.nodes[1] {
                Node::Rating { value, .. } => (*value, v.issues),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(rating("2.5"), (3, vec![]));
        assert_eq!(rating("2.4"), (2, vec![]));
        assert_eq!(rating("5.4"), (5, vec![]), "rounds to 5 first, so no clamp");
        assert_eq!(rating("5.5"), (5, vec![Issue::Clamped]));
        assert_eq!(rating("-0.4"), (0, vec![]));
        assert_eq!(rating("-0.5"), (0, vec![Issue::Clamped]));
        assert_eq!(rating("\"high\""), (0, vec![]));
    }

    #[test]
    fn code_keeps_indentation_and_braces_but_loses_trailing_space() {
        let v = one(r#"{"type":"code","lang":"rust","code":"fn f() {\n    {{x}} <b>\n}\n\n  "}"#);
        assert_eq!(
            v.nodes[1],
            Node::Code {
                lang: CodeLang::Rust,
                code: "fn f() {\n    {{x}} <b>\n}".into()
            }
        );
        assert!(
            v.issues.is_empty(),
            "no placeholder test on code: {:?}",
            v.issues
        );
        let v = one(r#"{"type":"code","lang":"cobol","code":"x"}"#);
        assert_eq!(v.issues, vec![Issue::Clamped]);
        let v = one(r#"{"type":"code","lang":"rust","code":"  \n "}"#);
        assert_eq!(v.issues, vec![Issue::DroppedEmpty]);
    }

    #[test]
    fn a_table_pads_cuts_and_drops_rows_and_headers() {
        let v = one(
            r#"{"type":"table","columns":["Name","Qty"],"rows":[["Tea"],["Milk","2","extra"],["",""],"oops",["Item 1","5"]]}"#,
        );
        match &v.nodes[1] {
            Node::Table { columns, rows } => {
                assert_eq!(columns, &["Name", "Qty"]);
                assert_eq!(
                    rows,
                    &vec![
                        vec!["Tea".to_owned(), String::new()],
                        vec!["Milk".to_owned(), "2".to_owned()],
                        // A placeholder cell is blanked, the row survives.
                        vec![String::new(), "5".to_owned()],
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            v.issues,
            vec![Issue::DroppedEmpty, Issue::Placeholder, Issue::Truncated]
        );
        let v = one(r#"{"type":"table","columns":["Name","..."],"rows":[["a","b"]]}"#);
        assert_eq!(v.nodes.len(), 1, "a placeholder header drops the table");
        let v = one(r#"{"type":"table","columns":["Only"],"rows":[["a"]]}"#);
        assert_eq!(v.issues, vec![Issue::DroppedEmpty]);
    }

    #[test]
    fn inputs_blank_placeholder_values_but_stay() {
        let v = one(
            r#"{"type":"input","label":"Email","value":"Item 1","hint":"{{hint}}","kind":"area"}"#,
        );
        assert_eq!(
            v.nodes[1],
            Node::Input {
                label: "Email".into(),
                value: String::new(),
                hint: String::new(),
                kind: InputKind::Text
            }
        );
        assert_eq!(v.issues, vec![Issue::Clamped, Issue::Placeholder]);
    }

    #[test]
    fn tabs_kv_tree_and_sortable_follow_their_rules() {
        let v = one(
            r#"{"type":"tabs","tabs":[{"title":"A","md":"one"},{"title":"A","md":"dup"},{"title":"B","md":""},{"title":"C","md":"three"}]}"#,
        );
        match &v.nodes[1] {
            Node::Tabs { tabs } => {
                let titles: Vec<_> = tabs.iter().map(|t| t.title.as_str()).collect();
                assert_eq!(titles, ["A", "C"], "duplicate title and empty body dropped");
            }
            other => panic!("{other:?}"),
        }
        let v = one(r#"{"type":"kv","items":[{"key":"Host","value":"db"},{"key":"Port"},7]}"#);
        assert!(matches!(&v.nodes[1], Node::Kv { items } if items.len() == 1));
        let v = one(
            r#"{"type":"tree","title":"Repo","items":[{"label":"main","children":["a","a","b"]},{"label":"dev"}]}"#,
        );
        match &v.nodes[1] {
            Node::Tree { items, .. } => {
                assert_eq!(items[0].children, ["a", "b"], "children de-duplicated");
                assert!(items[1].children.is_empty());
            }
            other => panic!("{other:?}"),
        }
        let v = one(r#"{"type":"sortable","label":"Steps","items":["x","x","y"]}"#);
        assert!(matches!(&v.nodes[1], Node::Sortable { items, .. } if items == &["x", "y"]));
        let v = one(r#"{"type":"sortable","label":"Steps","items":["...","tbd"]}"#);
        assert_eq!(v.nodes.len(), 1);
        assert_eq!(
            v.issues,
            vec![Issue::Placeholder],
            "all filtered: no extra dropped_empty"
        );
    }

    #[test]
    fn stats_callouts_and_dividers() {
        let v = one(
            r#"{"type":"stat","label":"Users","value":"1.2k","delta":"+123456789012345","trend":"sideways"}"#,
        );
        assert_eq!(
            v.nodes[1],
            Node::Stat {
                label: "Users".into(),
                value: "1.2k".into(),
                delta: "+12345678901".into(),
                trend: Trend::Flat,
                formula: String::new(),
            }
        );
        assert_eq!(v.issues, vec![Issue::Clamped], "delta is cut silently");
        let v = one(r#"{"type":"callout","kind":"danger","md":"Careful"}"#);
        assert_eq!(
            v.nodes[1],
            Node::Callout {
                kind: CalloutKind::Info,
                md: "Careful".into()
            }
        );
        let v = one(r#"{"type":"divider","extra":1}"#);
        assert_eq!(v.nodes[1], Node::Divider);
        assert!(v.issues.is_empty());
    }

    #[test]
    fn a_section_may_hold_any_node_but_a_section() {
        let v = one(
            r#"{"type":"section","title":"More","open":true,"children":[{"type":"table","columns":["A","B"],"rows":[["1","2"]]},{"type":"switch","label":"On","checked":true}]}"#,
        );
        assert!(matches!(&v.nodes[1], Node::Section { children, .. } if children.len() == 2));
        assert!(v.issues.is_empty());
    }

    #[test]
    fn the_new_node_types_round_trip_through_serde_in_contract_key_order() {
        let raw = r#"[{"type":"input","label":"A","value":"v","hint":"h","kind":"password"}]"#;
        let v = parse_and_validate(&format!(
            r#"[{{"type":"text","md":"x"}},{}]"#,
            &raw[1..raw.len() - 1]
        ));
        let json = serde_json::to_string(&v.nodes[1]).unwrap();
        assert_eq!(
            json,
            r#"{"type":"input","label":"A","value":"v","hint":"h","kind":"password"}"#
        );
        assert_eq!(
            serde_json::to_string(&Node::Divider).unwrap(),
            r#"{"type":"divider"}"#
        );
    }

    #[test]
    fn a_nodes_wrapper_is_unwrapped_whole_and_while_salvaging() {
        let v = parse_and_validate(
            r#"{"nodes":[{"type":"text","md":"Hi"},{"type":"button","label":"Go"}]}"#,
        );
        assert_eq!(v.nodes.len(), 2);
        assert!(v.issues.is_empty());
        let cut =
            parse_and_validate(r#"{"nodes":[{"type":"text","md":"Hi"},{"type":"button","lab"#);
        assert_eq!(cut.nodes, vec![Node::text("Hi")]);
        assert_eq!(cut.issues, vec![Issue::Salvaged]);
    }

    #[test]
    fn a_very_long_url_is_bad() {
        let url = format!("https://example.com/{}", "a".repeat(200));
        let v = parse_and_validate(
            &json!([{"type":"text","md":"x"},{"type":"link","label":"L","url":url}]).to_string(),
        );
        assert_eq!(v.nodes, vec![Node::text("x")]);
        assert_eq!(v.issues, vec![Issue::BadUrl]);
    }

    #[test]
    fn nothing_surviving_keeps_the_raw_reply_alongside_other_issues() {
        let raw = r#"[{"type":"button","label":"string"}]"#;
        let v = parse_and_validate(raw);
        assert_eq!(v.nodes, vec![Node::text(raw)]);
        assert_eq!(v.issues, vec![Issue::ParseFailed, Issue::Placeholder]);
    }

    #[test]
    fn a_blank_reply_has_nothing_to_show_and_no_issue() {
        let v = parse_and_validate("  \n ");
        assert!(v.nodes.is_empty());
        assert!(v.issues.is_empty());
    }

    #[test]
    fn badge_colour_must_match_exactly() {
        let v = parse_and_validate(
            r#"[{"type":"text","md":"x"},{"type":"badge","label":"New","color":"Red"}]"#,
        );
        assert_eq!(v.issues, vec![Issue::Clamped]);
    }

    #[test]
    fn non_numbers_are_zero_without_a_clamp_flag() {
        let v = parse_and_validate(
            r#"[{"type":"text","md":"x"},{"type":"progress","label":"P","value":"high"}]"#,
        );
        assert_eq!(
            v.nodes[1],
            Node::Progress {
                label: "P".into(),
                value: 0.0
            }
        );
        assert!(v.issues.is_empty());
    }

    #[test]
    fn a_bad_badge_colour_falls_back_to_gray() {
        let v = parse_and_validate(
            r#"[{"type":"text","md":"x"},{"type":"badge","label":"New","color":"pink"}]"#,
        );
        assert_eq!(
            v.nodes[1],
            Node::Badge {
                label: "New".into(),
                color: BadgeColor::Gray
            }
        );
    }

    // ---------------------------------------------------- v3 visualisations

    /// Validate one node behind the mandatory leading text.
    fn viz(node: Value) -> Validated {
        parse_and_validate(&json!([{"type":"text","md":"x"}, node]).to_string())
    }

    fn only(v: &Validated) -> &Node {
        assert_eq!(v.nodes.len(), 2, "text + the node under test: {v:?}");
        &v.nodes[1]
    }

    #[test]
    fn a_well_formed_chart_is_kept_whole_and_keeps_point_order() {
        let v = viz(
            json!({"type":"chart","title":"Spiral","x_label":"x","y_label":"y","series":[
            {"name":"r","style":"line","points":[[3,1],[1,2],[2,3]]}]}),
        );
        assert!(v.issues.is_empty(), "{:?}", v.issues);
        let Node::Chart { series, .. } = only(&v) else {
            panic!("not a chart")
        };
        // Parametric curves are not sorted by x.
        assert_eq!(series[0].points, vec![[3.0, 1.0], [1.0, 2.0], [2.0, 3.0]]);
        assert_eq!(series[0].style, ChartStyle::Line);
    }

    #[test]
    fn a_scatter_series_needs_one_point_and_a_line_needs_two() {
        let v = viz(
            json!({"type":"chart","title":"T","x_label":"","y_label":"","series":[
            {"name":"dots","style":"scatter","points":[[1,1]]},
            {"name":"line","style":"line","points":[[1,1]]}]}),
        );
        let Node::Chart { series, .. } = only(&v) else {
            panic!()
        };
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].name, "dots");
        assert!(v.issues.contains(&Issue::DroppedEmpty));
    }

    #[test]
    fn a_chart_with_no_usable_series_is_dropped() {
        let v = viz(json!({"type":"chart","title":"T","x_label":"","y_label":"","series":[]}));
        assert_eq!(v.nodes, vec![Node::text("x")]);
        assert_eq!(v.issues, vec![Issue::DroppedEmpty]);
        let v = viz(json!({"type":"chart","title":"T","series":"nope"}));
        assert_eq!(v.nodes, vec![Node::text("x")]);
    }

    #[test]
    fn bars_keep_negative_values_and_drop_non_numeric_ones() {
        let v = viz(json!({"type":"bars","title":"B","y_label":"","bars":[
            {"label":"a","value":-2.5},{"label":"b","value":"x"},{"label":"c","value":null}]}));
        let Node::Bars { bars, .. } = only(&v) else {
            panic!()
        };
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].value, -2.5);
    }

    #[test]
    fn boxplot_numbers_are_sorted_and_flagged_only_when_moved() {
        let ok = viz(json!({"type":"boxplot","title":"B","y_label":"","boxes":[
            {"label":"a","min":1,"q1":2,"median":3,"q3":4,"max":5}]}));
        assert!(ok.issues.is_empty());
        let bad = viz(json!({"type":"boxplot","title":"B","y_label":"","boxes":[
            {"label":"a","min":9,"q1":2,"median":3,"q3":4,"max":1}]}));
        let Node::Boxplot { boxes, .. } = only(&bad) else {
            panic!()
        };
        assert_eq!(
            [
                boxes[0].min,
                boxes[0].q1,
                boxes[0].median,
                boxes[0].q3,
                boxes[0].max
            ],
            [1.0, 2.0, 3.0, 4.0, 9.0]
        );
        assert_eq!(bad.issues, vec![Issue::Clamped]);
    }

    #[test]
    fn a_band_takes_the_absolute_spread() {
        let v = viz(
            json!({"type":"band","title":"T","x_label":"","y_label":"","name":"Mean",
            "points":[[1,5,-2],[2,6,1]]}),
        );
        let Node::Band { points, .. } = only(&v) else {
            panic!()
        };
        assert_eq!(points, &vec![[1.0, 5.0, 2.0], [2.0, 6.0, 1.0]]);
        assert_eq!(v.issues, vec![Issue::Clamped]);
    }

    #[test]
    fn heatmaps_are_rectangular_and_labels_match_their_axes() {
        let v = viz(
            json!({"type":"heatmap","title":"H","x_labels":["a"],"y_labels":["r1","r2","r3"],
            "values":[[1,2,3],[4]]}),
        );
        let Node::Heatmap {
            values,
            x_labels,
            y_labels,
            ..
        } = only(&v)
        else {
            panic!()
        };
        assert_eq!(values, &vec![vec![1.0, 2.0, 3.0], vec![4.0, 0.0, 0.0]]);
        assert_eq!(x_labels, &vec!["a", "", ""]);
        assert_eq!(y_labels, &vec!["r1", "r2"]);
    }

    #[test]
    fn timeline_segments_are_ordered_and_zero_length_ones_vanish() {
        let v = viz(
            json!({"type":"timeline","title":"T","rows":[{"label":"Fan","segments":[
            {"start":5,"end":1,"state":"on"},{"start":2,"end":2,"state":"off"}]}]}),
        );
        let Node::Timeline { rows, .. } = only(&v) else {
            panic!()
        };
        assert_eq!(rows[0].segments.len(), 1);
        assert_eq!(
            (rows[0].segments[0].start, rows[0].segments[0].end),
            (1.0, 5.0)
        );
        assert!(v.issues.contains(&Issue::Clamped) && v.issues.contains(&Issue::DroppedEmpty));
    }

    #[test]
    fn a_graph_defaults_its_layout_names_its_nodes_and_keeps_self_loops() {
        let v = viz(
            json!({"type":"graph","title":"G","directed":"yes","layout":"spiral",
            "nodes":[{"id":"a","label":""},{"id":"b","label":"Bee"}],
            "edges":[{"from":"a","to":"a","label":"0.5"},{"from":"a","to":"b","label":""},
                     {"from":"a","to":"b","label":"dup"},{"from":"a","to":"nowhere","label":""}]}),
        );
        let Node::Graph {
            directed,
            layout,
            nodes,
            edges,
            ..
        } = only(&v)
        else {
            panic!()
        };
        assert!(!directed, "only a real `true` makes a graph directed");
        assert_eq!(*layout, GraphLayout::Force);
        assert_eq!(nodes[0].label, "a", "a blank label falls back to the id");
        assert_eq!(
            edges.len(),
            2,
            "self-loop kept, duplicate and dangling dropped"
        );
        assert_eq!(edges[0].from, edges[0].to);
    }

    #[test]
    fn a_cfg_drops_empty_blocks_and_unknown_edges_and_trims_code_lines() {
        let v = viz(json!({"type":"cfg","title":"f","blocks":[
            {"id":"a","code":["x = 1   ","  ","y = 2"]},{"id":"b","code":[]},{"id":"c","code":["ret"]}],
            "edges":[{"from":"a","to":"c","kind":"maybe"},{"from":"a","to":"b","kind":"true"}]}));
        let Node::Cfg { blocks, edges, .. } = only(&v) else {
            panic!()
        };
        assert_eq!(blocks[0].code, vec!["x = 1", "y = 2"]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, CfgKind::Next);
    }

    #[test]
    fn bubbles_need_two_positive_distinct_items() {
        let one = viz(json!({"type":"bubbles","title":"B","items":[
            {"label":"a","value":3,"group":""},{"label":"b","value":0,"group":""}]}));
        assert_eq!(
            one.nodes,
            vec![Node::text("x")],
            "one survivor is not enough"
        );
        let two = viz(json!({"type":"bubbles","title":"B","items":[
            {"label":"a","value":3,"group":"g"},{"label":"a","value":9,"group":""},
            {"label":"b","value":1,"group":""}]}));
        let Node::Bubbles { items, .. } = only(&two) else {
            panic!()
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value, 3.0, "the first of a duplicate label wins");
    }

    #[test]
    fn every_visualisation_needs_a_real_title() {
        for ty in [
            "chart", "bars", "boxplot", "band", "heatmap", "timeline", "graph", "cfg", "bubbles",
        ] {
            let v = viz(json!({"type": ty, "title": "  "}));
            assert_eq!(v.nodes, vec![Node::text("x")], "{ty}");
            assert!(v.issues.contains(&Issue::DroppedEmpty), "{ty}");
        }
    }

    #[test]
    fn visualisations_serialise_in_contract_key_order() {
        let v = viz(
            json!({"type":"band","title":"T","x_label":"x","y_label":"y","name":"M",
            "points":[[1,2,3],[2,3,4]]}),
        );
        assert_eq!(
            serde_json::to_string(only(&v)).unwrap(),
            r#"{"type":"band","title":"T","x_label":"x","y_label":"y","name":"M","points":[[1.0,2.0,3.0],[2.0,3.0,4.0]]}"#
        );
    }

    #[test]
    fn a_section_may_hold_a_visualisation() {
        let v = viz(json!({"type":"section","title":"S","open":true,"children":[
            {"type":"bars","title":"B","y_label":"","bars":[{"label":"a","value":1}]}]}));
        let Node::Section { children, .. } = only(&v) else {
            panic!()
        };
        assert!(matches!(children[0], Node::Bars { .. }));
    }
}
