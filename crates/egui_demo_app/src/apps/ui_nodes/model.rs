//! Typed form of the node set. Field order here is the order the grammar emits.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BadgeColor {
    Gray,
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl BadgeColor {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "gray" => Self::Gray,
            "red" => Self::Red,
            "orange" => Self::Orange,
            "yellow" => Self::Yellow,
            "green" => Self::Green,
            "blue" => Self::Blue,
            "purple" => Self::Purple,
            _ => return None,
        })
    }
}

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? } default $default:ident) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($variant),+ }

        impl $name {
            /// Exact (case-sensitive) match, as the grammar would emit.
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($text => Some(Self::$variant),)+ _ => None }
            }
        }

        impl Default for $name {
            fn default() -> Self { Self::$default }
        }
    };
}

string_enum!(InputKind { Text => "text", Multiline => "multiline", Password => "password" } default Text);
string_enum!(CalloutKind { Info => "info", Success => "success", Warning => "warning", Error => "error" } default Info);
string_enum!(Trend { Up => "up", Down => "down", Flat => "flat" } default Flat);
string_enum!(ChartStyle { Line => "line", Step => "step", Area => "area", Scatter => "scatter" } default Line);
string_enum!(GraphLayout {
    Force => "force", Tree => "tree", Grid => "grid", Circle => "circle", Random => "random",
} default Force);
string_enum!(CfgKind { Next => "next", True => "true", False => "false" } default Next);
string_enum!(CodeLang {
    Rust => "rust", Python => "python", Javascript => "javascript", Json => "json",
    Bash => "bash", Html => "html", Sql => "sql", Text => "text",
} default Text);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvItem {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub title: String,
    pub md: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeItem {
    pub label: String,
    pub children: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub label: String,
    pub checked: bool,
}

/// One named series of a `chart`: `points` are `[x, y]` in the order given.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Series {
    pub name: String,
    pub style: ChartStyle,
    pub points: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BarItem {
    pub label: String,
    pub value: f64,
}

/// Five-number summary, sorted ascending by the validator.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoxItem {
    pub label: String,
    pub min: f64,
    pub q1: f64,
    pub median: f64,
    pub q3: f64,
    pub max: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimelineRow {
    pub label: String,
    pub segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CfgBlock {
    pub id: String,
    pub code: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CfgEdge {
    pub from: String,
    pub to: String,
    pub kind: CfgKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bubble {
    pub label: String,
    pub value: f64,
    pub group: String,
}

/// One UI node. A `Section`'s children are leaf nodes: the validator removes any
/// nested `Section`, so renderers may rely on that invariant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Node {
    Text {
        md: String,
    },
    Heading {
        md: String,
    },
    Badge {
        label: String,
        color: BadgeColor,
    },
    Checklist {
        items: Vec<ChecklistItem>,
    },
    Checkbox {
        label: String,
        checked: bool,
    },
    Slider {
        label: String,
        min: f64,
        max: f64,
        value: f64,
    },
    Combo {
        label: String,
        options: Vec<String>,
        selected: String,
    },
    Button {
        label: String,
    },
    Progress {
        label: String,
        value: f64,
    },
    Link {
        label: String,
        url: String,
    },
    Section {
        title: String,
        open: bool,
        /// Any node except another `Section`.
        children: Vec<Node>,
    },
    Switch {
        label: String,
        checked: bool,
    },
    Radio {
        label: String,
        options: Vec<String>,
        selected: String,
    },
    Number {
        label: String,
        value: f64,
        min: f64,
        max: f64,
        unit: String,
    },
    Input {
        label: String,
        value: String,
        hint: String,
        kind: InputKind,
    },
    Color {
        label: String,
        /// `#rrggbb`, lower-case.
        value: String,
    },
    Date {
        label: String,
        /// `YYYY-MM-DD`, a real date, year 1900..=2100.
        value: String,
    },
    Rating {
        label: String,
        value: u8,
    },
    Sortable {
        label: String,
        items: Vec<String>,
    },
    Divider,
    Spinner {
        label: String,
    },
    Callout {
        kind: CalloutKind,
        md: String,
    },
    Stat {
        label: String,
        value: String,
        delta: String,
        trend: Trend,
        /// Optional `=PMT(rate/12, years*12, -amount)` over slider / number labels
        /// (see `formula.rs`). Empty when absent; `value` stays as the last result.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        formula: String,
    },
    Kv {
        items: Vec<KvItem>,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Tabs {
        tabs: Vec<Tab>,
    },
    Tree {
        title: String,
        items: Vec<TreeItem>,
    },
    Code {
        lang: CodeLang,
        code: String,
    },
    Chart {
        title: String,
        x_label: String,
        y_label: String,
        series: Vec<Series>,
    },
    Bars {
        title: String,
        y_label: String,
        bars: Vec<BarItem>,
    },
    Boxplot {
        title: String,
        y_label: String,
        boxes: Vec<BoxItem>,
    },
    Band {
        title: String,
        x_label: String,
        y_label: String,
        name: String,
        /// `[x, mean, spread]`, spread >= 0.
        points: Vec<[f64; 3]>,
    },
    Heatmap {
        title: String,
        /// Exactly one per column (may be `""`).
        x_labels: Vec<String>,
        /// Exactly one per row (may be `""`).
        y_labels: Vec<String>,
        /// Rectangular, at most 12 x 12.
        values: Vec<Vec<f64>>,
    },
    Timeline {
        title: String,
        rows: Vec<TimelineRow>,
    },
    Graph {
        title: String,
        directed: bool,
        layout: GraphLayout,
        nodes: Vec<GraphNode>,
        edges: Vec<GraphEdge>,
    },
    Cfg {
        title: String,
        blocks: Vec<CfgBlock>,
        edges: Vec<CfgEdge>,
    },
    Bubbles {
        title: String,
        items: Vec<Bubble>,
    },
}

impl Node {
    /// The contract's `type` string.
    #[cfg(test)]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Heading { .. } => "heading",
            Self::Badge { .. } => "badge",
            Self::Checklist { .. } => "checklist",
            Self::Checkbox { .. } => "checkbox",
            Self::Slider { .. } => "slider",
            Self::Combo { .. } => "combo",
            Self::Button { .. } => "button",
            Self::Progress { .. } => "progress",
            Self::Link { .. } => "link",
            Self::Section { .. } => "section",
            Self::Switch { .. } => "switch",
            Self::Radio { .. } => "radio",
            Self::Number { .. } => "number",
            Self::Input { .. } => "input",
            Self::Color { .. } => "color",
            Self::Date { .. } => "date",
            Self::Rating { .. } => "rating",
            Self::Sortable { .. } => "sortable",
            Self::Divider => "divider",
            Self::Spinner { .. } => "spinner",
            Self::Callout { .. } => "callout",
            Self::Stat { .. } => "stat",
            Self::Kv { .. } => "kv",
            Self::Table { .. } => "table",
            Self::Tabs { .. } => "tabs",
            Self::Tree { .. } => "tree",
            Self::Code { .. } => "code",
            Self::Chart { .. } => "chart",
            Self::Bars { .. } => "bars",
            Self::Boxplot { .. } => "boxplot",
            Self::Band { .. } => "band",
            Self::Heatmap { .. } => "heatmap",
            Self::Timeline { .. } => "timeline",
            Self::Graph { .. } => "graph",
            Self::Cfg { .. } => "cfg",
            Self::Bubbles { .. } => "bubbles",
        }
    }

    pub fn text(md: impl Into<String>) -> Self {
        Self::Text { md: md.into() }
    }
}

/// What the deterministic layer repaired or removed. Sorted by [`Issue::code`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    Salvaged,
    ParseFailed,
    UnknownType,
    Placeholder,
    DroppedEmpty,
    Clamped,
    Truncated,
    SelectedFixed,
    NestedSection,
    BadUrl,
    ReorderedText,
    TooManyNodes,
    Duplicate,
    BadValue,
    BadFormula,
}

impl Issue {
    pub fn code(self) -> &'static str {
        match self {
            Self::Salvaged => "salvaged",
            Self::ParseFailed => "parse_failed",
            Self::UnknownType => "unknown_type",
            Self::Placeholder => "placeholder",
            Self::DroppedEmpty => "dropped_empty",
            Self::Clamped => "clamped",
            Self::Truncated => "truncated",
            Self::SelectedFixed => "selected_fixed",
            Self::NestedSection => "nested_section",
            Self::BadUrl => "bad_url",
            Self::ReorderedText => "reordered_text",
            Self::TooManyNodes => "too_many_nodes",
            Self::Duplicate => "duplicate",
            Self::BadValue => "bad_value",
            Self::BadFormula => "bad_formula",
        }
    }
}
