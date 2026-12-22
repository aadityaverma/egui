//! Validated nodes -> live egui widgets, modelled on the Misc Demos window and
//! the widget gallery: labels and `RichText` (Label), checkboxes (Checkboxes),
//! tinted frames (Colors, Frame demo), `CollapsingHeader` (Custom Collapsing
//! Header), plus `egui_extras` tables, the date picker and syntax highlighting.

use super::charts;
use super::formula;
use super::graphs::{
    self, CfgData, CfgEdgeKind, CfgViewState, GraphData, GraphLayoutKind, GraphViewState,
};
use super::markdown::to_layout_job;
use super::model::{
    BadgeColor, CalloutKind, CfgKind, CodeLang, GraphLayout, InputKind, Node, Trend,
};
use egui::{Color32, RichText, TextStyle, Ui};

/// Live value of one node. Owned by the caller, so scrolling back shows earlier
/// UI with the values the user left in it. Serialisable so a conversation
/// survives a reload (graph/cfg views persist only their selection).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NodeState {
    Static,
    Bool(bool),
    /// One flag per checklist item.
    Bools(Vec<bool>),
    Num(f64),
    Choice(String),
    /// An `input`'s text.
    Text(String),
    Rgb([u8; 3]),
    Date(#[serde(with = "persist::date")] jiff::civil::Date),
    Rating(u8),
    /// A `sortable`'s current order.
    Order(Vec<String>),
    /// A `tabs` node's selected tab.
    Index(usize),
    /// A `graph`'s selection (the layout state lives in `graphs`).
    Graph(#[serde(with = "persist::graph")] GraphViewState),
    /// A `cfg`'s selected block.
    Cfg(#[serde(with = "persist::cfg")] CfgViewState),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NodeInstance {
    pub node: Node,
    pub state: NodeState,
    /// Only a `Section` has children.
    pub children: Vec<NodeInstance>,
}

impl NodeInstance {
    pub fn from_node(node: Node) -> Self {
        let state = match &node {
            Node::Checkbox { checked, .. } | Node::Switch { checked, .. } => {
                NodeState::Bool(*checked)
            }
            Node::Checklist { items } => {
                NodeState::Bools(items.iter().map(|i| i.checked).collect())
            }
            Node::Slider { value, .. } | Node::Number { value, .. } => NodeState::Num(*value),
            Node::Combo { selected, .. } | Node::Radio { selected, .. } => {
                NodeState::Choice(selected.clone())
            }
            Node::Input { value, .. } => NodeState::Text(value.clone()),
            Node::Color { value, .. } => NodeState::Rgb(parse_hex(value).unwrap_or([0, 0, 0])),
            Node::Date { value, .. } => NodeState::Date(parse_date(value)),
            Node::Rating { value, .. } => NodeState::Rating(*value),
            Node::Sortable { items, .. } => NodeState::Order(items.clone()),
            Node::Tabs { .. } => NodeState::Index(0),
            Node::Graph { .. } => NodeState::Graph(GraphViewState::default()),
            Node::Cfg { .. } => NodeState::Cfg(CfgViewState::default()),
            _ => NodeState::Static,
        };
        let children = match &node {
            Node::Section { children, .. } => {
                children.iter().cloned().map(Self::from_node).collect()
            }
            _ => Vec::new(),
        };
        Self {
            node,
            state,
            children,
        }
    }

    pub fn from_nodes(nodes: Vec<Node>) -> Vec<Self> {
        nodes.into_iter().map(Self::from_node).collect()
    }
}

/// `#rrggbb` -> bytes. The validator guarantees the shape; `None` only for
/// hand-built nodes.
pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

fn parse_date(s: &str) -> jiff::civil::Date {
    let mut parts = s.split('-').map(|p| p.parse::<i32>().ok());
    let (y, m, d) = (
        parts.next().flatten(),
        parts.next().flatten(),
        parts.next().flatten(),
    );
    match (y, m, d) {
        (Some(y), Some(m), Some(d)) => {
            jiff::civil::Date::new(y as i16, m as i8, d as i8).unwrap_or_default()
        }
        _ => jiff::civil::Date::default(),
    }
}

/// Something the user did this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Interaction {
    Pressed { label: String },
    Changed { label: String, value: String },
}

pub fn show_nodes(ui: &mut Ui, nodes: &mut [NodeInstance]) -> Vec<Interaction> {
    let mut out = Vec::new();
    // Live slider / number values, by formula name, for `stat` formulas.
    let env = formula_env(nodes);
    for (i, n) in nodes.iter_mut().enumerate() {
        ui.push_id(i, |ui| show_one(ui, n, &mut out, &env));
    }
    out
}

/// Current value of every slider and number, keyed by formula name.
fn formula_env(nodes: &[NodeInstance]) -> std::collections::HashMap<String, f64> {
    fn walk<'a>(nodes: &'a [NodeInstance], out: &mut Vec<(&'a str, f64)>) {
        for n in nodes {
            match (&n.node, &n.state) {
                (Node::Slider { label, .. } | Node::Number { label, .. }, NodeState::Num(v)) => {
                    out.push((label.as_str(), *v));
                }
                (Node::Section { .. }, _) => walk(&n.children, out),
                _ => {}
            }
        }
    }
    let mut inputs = Vec::new();
    walk(nodes, &mut inputs);
    let names = formula::unique_names(inputs.iter().map(|(l, _)| *l));
    names
        .into_iter()
        .zip(inputs)
        .filter_map(|(name, (_, v))| name.map(|n| (n, v)))
        .collect()
}

/// Result of one stat formula for display.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Value(f64),
    Error(formula::FormulaError),
    /// Does not pass the viewer's checks: show the stored value instead.
    Rejected,
}

/// Remembers formula results so nothing is re-evaluated until a formula or one
/// of its inputs changes (the viewer redraws every frame).
#[derive(Clone, Default)]
pub(crate) struct FormulaMemo {
    map: std::collections::HashMap<u64, Outcome>,
    /// How many times a formula was actually compiled and run (tests).
    pub evals: usize,
}

impl FormulaMemo {
    pub(crate) fn lookup(
        &mut self,
        text: &str,
        vars: &std::collections::HashMap<String, f64>,
    ) -> Outcome {
        use std::hash::{Hash, Hasher};
        let mut sorted: Vec<(&String, u64)> = vars.iter().map(|(k, v)| (k, v.to_bits())).collect();
        sorted.sort();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        sorted.hash(&mut h);
        let key = h.finish();
        if let Some(o) = self.map.get(&key) {
            return o.clone();
        }
        if self.map.len() >= 512 {
            self.map.clear();
        }
        self.evals += 1;
        let o = match formula::compile(text, &|n| vars.contains_key(n)) {
            Err(_) => Outcome::Rejected,
            Ok(c) => match c.eval(vars) {
                Ok(v) => Outcome::Value(v),
                Err(e) => Outcome::Error(e),
            },
        };
        self.map.insert(key, o.clone());
        o
    }
}

fn changed(out: &mut Vec<Interaction>, label: &str, value: impl ToString) {
    out.push(Interaction::Changed {
        label: label.to_owned(),
        value: value.to_string(),
    });
}

fn show_one(
    ui: &mut Ui,
    n: &mut NodeInstance,
    out: &mut Vec<Interaction>,
    env: &std::collections::HashMap<String, f64>,
) {
    let NodeInstance {
        node,
        state,
        children,
    } = n;
    match (node, state) {
        (Node::Text { md }, _) => {
            ui.add(egui::Label::new(to_layout_job(md, ui, TextStyle::Body)).wrap());
        }
        (Node::Heading { md }, _) => {
            ui.add(egui::Label::new(to_layout_job(md, ui, TextStyle::Heading)).wrap());
        }
        (Node::Badge { label, color }, _) => {
            let (fill, text) = badge_colors(*color);
            egui::Frame::new()
                .fill(fill)
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(label.as_str()).color(text).small().strong());
                });
        }
        (Node::Checklist { items }, NodeState::Bools(flags)) => {
            for (item, flag) in items.iter().zip(flags.iter_mut()) {
                let text = if *flag {
                    RichText::new(&item.label).strikethrough().weak()
                } else {
                    RichText::new(&item.label)
                };
                if ui.checkbox(flag, text).changed() {
                    changed(out, &item.label, *flag);
                }
            }
        }
        (Node::Checkbox { label, .. }, NodeState::Bool(b)) => {
            if ui.checkbox(b, label.as_str()).changed() {
                changed(out, label, *b);
            }
        }
        (Node::Switch { label, .. }, NodeState::Bool(b)) => {
            ui.horizontal(|ui| {
                if toggle_switch(ui, b, label).changed() {
                    changed(out, label, *b);
                }
                ui.label(label.as_str());
            });
        }
        (
            Node::Slider {
                label, min, max, ..
            },
            NodeState::Num(v),
        ) => {
            if ui
                .add(egui::Slider::new(v, *min..=*max).text(label.as_str()))
                .changed()
            {
                changed(out, label, fmt_num(*v));
            }
        }
        (
            Node::Number {
                label,
                min,
                max,
                unit,
                ..
            },
            NodeState::Num(v),
        ) => {
            ui.horizontal(|ui| {
                let mut drag = egui::DragValue::new(v)
                    .range(*min..=*max)
                    .speed(((*max - *min) / 200.0).max(0.001));
                if !unit.is_empty() {
                    drag = drag.suffix(format!(" {unit}"));
                }
                if ui.add(drag).changed() {
                    changed(out, label, fmt_num(*v));
                }
                ui.label(label.as_str());
            });
        }
        (Node::Combo { label, options, .. }, NodeState::Choice(selected)) => {
            let before = selected.clone();
            egui::ComboBox::from_label(label.as_str())
                .selected_text(selected.as_str())
                .show_ui(ui, |ui| {
                    for o in options.iter() {
                        ui.selectable_value(selected, o.clone(), o);
                    }
                });
            if *selected != before {
                changed(out, label, selected.as_str());
            }
        }
        (Node::Radio { label, options, .. }, NodeState::Choice(selected)) => {
            ui.label(label.as_str());
            let before = selected.clone();
            ui.horizontal_wrapped(|ui| {
                for o in options.iter() {
                    ui.radio_value(selected, o.clone(), o);
                }
            });
            if *selected != before {
                changed(out, label, selected.as_str());
            }
        }
        (
            Node::Input {
                label, hint, kind, ..
            },
            NodeState::Text(text),
        ) => {
            let mut edit = match kind {
                InputKind::Multiline => egui::TextEdit::multiline(text).desired_rows(3),
                InputKind::Password => egui::TextEdit::singleline(text).password(true),
                InputKind::Text => egui::TextEdit::singleline(text),
            };
            if !hint.is_empty() {
                edit = edit.hint_text(hint.as_str());
            }
            let multiline = matches!(kind, InputKind::Multiline);
            let response = if multiline {
                ui.label(label.as_str());
                ui.add(edit.desired_width(f32::INFINITY))
            } else {
                ui.horizontal(|ui| {
                    ui.label(label.as_str());
                    ui.add(edit)
                })
                .inner
            };
            if response.changed() {
                changed(out, label, text.as_str());
            }
        }
        (Node::Color { label, .. }, NodeState::Rgb(rgb)) => {
            ui.horizontal(|ui| {
                if ui.color_edit_button_srgb(rgb).changed() {
                    changed(out, label, hex(*rgb));
                }
                ui.label(label.as_str());
            });
        }
        (Node::Date { label, .. }, NodeState::Date(date)) => {
            ui.horizontal(|ui| {
                if ui.add(egui_extras::DatePickerButton::new(date)).changed() {
                    changed(out, label, fmt_date(*date));
                }
                ui.label(label.as_str());
            });
        }
        (Node::Rating { label, .. }, NodeState::Rating(value)) => {
            ui.horizontal(|ui| {
                for star in 1..=5u8 {
                    let filled = star <= *value;
                    let glyph = if filled { "★" } else { "☆" };
                    if ui.selectable_label(filled, glyph).clicked() {
                        *value = star;
                        changed(out, label, star);
                    }
                }
                ui.label(label.as_str());
            });
        }
        (Node::Sortable { label, .. }, NodeState::Order(order)) => {
            if show_sortable(ui, label, order) {
                changed(out, label, order.join(" > "));
            }
        }
        (Node::Divider, _) => {
            ui.separator();
        }
        (Node::Spinner { label }, _) => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(label.as_str());
            });
        }
        (Node::Callout { kind, md }, _) => show_callout(ui, *kind, md),
        (
            Node::Stat {
                label,
                value,
                delta,
                trend,
                formula,
            },
            _,
        ) => {
            let outcome = (!formula.is_empty()).then(|| {
                let id = egui::Id::new("ui_nodes_formula_memo");
                ui.data_mut(|d| d.get_temp_mut_or_default::<FormulaMemo>(id).lookup(formula, env))
            });
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(label.as_str()).small().weak());
                    match &outcome {
                        Some(Outcome::Value(v)) => {
                            ui.label(RichText::new(formula::format_value(*v)).size(28.0).strong());
                        }
                        Some(Outcome::Error(e)) => {
                            ui.label(
                                RichText::new(e.code())
                                    .size(28.0)
                                    .strong()
                                    .color(ui.visuals().error_fg_color),
                            );
                            ui.label(RichText::new(e.reason()).small().weak());
                        }
                        Some(Outcome::Rejected) => {
                            ui.label(RichText::new(value.as_str()).size(28.0).strong());
                            ui.label(RichText::new("formula not allowed").small().weak());
                        }
                        None => {
                            ui.label(RichText::new(value.as_str()).size(28.0).strong());
                        }
                    }
                    if !delta.is_empty() {
                        let (arrow, color) = trend_style(*trend);
                        ui.label(
                            RichText::new(format!("{arrow} {delta}"))
                                .color(color)
                                .small(),
                        );
                    }
                });
            });
        }
        (Node::Kv { items }, _) => {
            egui::Grid::new(ui.id().with("kv"))
                .striped(true)
                .num_columns(2)
                .show(ui, |ui| {
                    for item in items.iter() {
                        ui.strong(item.key.as_str());
                        ui.label(item.value.as_str());
                        ui.end_row();
                    }
                });
        }
        (Node::Table { columns, rows }, _) => show_table(ui, columns, rows),
        (Node::Tabs { tabs }, NodeState::Index(selected)) => {
            let before = *selected;
            ui.horizontal(|ui| {
                for (i, tab) in tabs.iter().enumerate() {
                    ui.selectable_value(selected, i, tab.title.as_str());
                }
            });
            *selected = (*selected).min(tabs.len().saturating_sub(1));
            ui.separator();
            if let Some(tab) = tabs.get(*selected) {
                ui.add(egui::Label::new(to_layout_job(&tab.md, ui, TextStyle::Body)).wrap());
            }
            if *selected != before {
                changed(out, "tabs", tabs[*selected].title.as_str());
            }
        }
        (Node::Tree { title, items }, _) => {
            egui::CollapsingHeader::new(title.as_str())
                .id_salt("tree_root")
                .default_open(true)
                .show(ui, |ui| {
                    for (i, item) in items.iter().enumerate() {
                        if item.children.is_empty() {
                            ui.label(item.label.as_str());
                        } else {
                            egui::CollapsingHeader::new(item.label.as_str())
                                .id_salt(("tree_item", i))
                                .default_open(true)
                                .show(ui, |ui| {
                                    for child in &item.children {
                                        ui.label(child.as_str());
                                    }
                                });
                        }
                    }
                });
        }
        (Node::Code { lang, code }, _) => show_code(ui, *lang, code),
        (Node::Button { label }, _) => {
            if ui.button(label.as_str()).clicked() {
                out.push(Interaction::Pressed {
                    label: label.clone(),
                });
            }
        }
        (Node::Progress { label, value }, _) => {
            ui.add(egui::ProgressBar::new(*value as f32).text(label.as_str()));
        }
        (Node::Link { label, url }, _) => {
            ui.hyperlink_to(label.as_str(), url.as_str());
        }
        (Node::Section { title, open, .. }, _) => {
            egui::CollapsingHeader::new(title.as_str())
                .default_open(*open)
                .show(ui, |ui| {
                    for (i, child) in children.iter_mut().enumerate() {
                        ui.push_id(i, |ui| show_one(ui, child, out, env));
                    }
                });
        }
        (
            Node::Chart {
                title,
                x_label,
                y_label,
                series,
            },
            _,
        ) => charts::show_chart(ui, title, x_label, y_label, series),
        (
            Node::Bars {
                title,
                y_label,
                bars,
            },
            _,
        ) => charts::show_bars(ui, title, y_label, bars),
        (
            Node::Boxplot {
                title,
                y_label,
                boxes,
            },
            _,
        ) => charts::show_boxplot(ui, title, y_label, boxes),
        (
            Node::Band {
                title,
                x_label,
                y_label,
                name,
                points,
            },
            _,
        ) => charts::show_band(ui, title, x_label, y_label, name, points),
        (
            Node::Heatmap {
                title,
                x_labels,
                y_labels,
                values,
            },
            _,
        ) => charts::show_heatmap(ui, title, x_labels, y_labels, values),
        (Node::Timeline { title, rows }, _) => charts::show_timeline(ui, title, rows),
        (
            Node::Graph {
                title,
                directed,
                layout,
                nodes,
                edges,
            },
            NodeState::Graph(view),
        ) => {
            let data = GraphData {
                directed: *directed,
                layout: layout_kind(*layout),
                nodes: nodes
                    .iter()
                    .map(|n| (n.id.clone(), n.label.clone()))
                    .collect(),
                edges: edges
                    .iter()
                    .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
                    .collect(),
            };
            if graphs::show_graph(ui, title, &data, view) {
                changed(out, title, view.selected.as_deref().unwrap_or("none"));
            }
        }
        (
            Node::Cfg {
                title,
                blocks,
                edges,
            },
            NodeState::Cfg(view),
        ) => {
            let data = CfgData {
                blocks: blocks
                    .iter()
                    .map(|b| (b.id.clone(), b.code.clone()))
                    .collect(),
                edges: edges
                    .iter()
                    .map(|e| (e.from.clone(), e.to.clone(), cfg_edge_kind(e.kind)))
                    .collect(),
            };
            if graphs::show_cfg(ui, title, &data, view) {
                changed(out, title, view.selected.as_deref().unwrap_or("none"));
            }
        }
        (Node::Bubbles { title, items }, _) => {
            let items: Vec<(String, f64, String)> = items
                .iter()
                .map(|b| (b.label.clone(), b.value, b.group.clone()))
                .collect();
            graphs::show_bubbles(ui, title, &items);
        }
        // A state that does not match its node cannot come from `from_node`.
        _ => {}
    }
}

fn layout_kind(l: GraphLayout) -> GraphLayoutKind {
    match l {
        GraphLayout::Force => GraphLayoutKind::Force,
        GraphLayout::Tree => GraphLayoutKind::Tree,
        GraphLayout::Grid => GraphLayoutKind::Grid,
        GraphLayout::Circle => GraphLayoutKind::Circle,
        GraphLayout::Random => GraphLayoutKind::Random,
    }
}

fn cfg_edge_kind(k: CfgKind) -> CfgEdgeKind {
    match k {
        CfgKind::Next => CfgEdgeKind::Next,
        CfgKind::True => CfgEdgeKind::True,
        CfgKind::False => CfgEdgeKind::False,
    }
}

/// An on/off switch, after egui_demo_lib's `toggle_switch.rs`. The label goes in
/// the accessibility info so tests and screen readers can find it.
fn toggle_switch(ui: &mut Ui, on: &mut bool, label: &str) -> egui::Response {
    let desired_size = ui.spacing().interact_size.y * egui::vec2(2.0, 1.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, label)
    });
    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
        let visuals = ui.style().interact_selectable(&response, *on);
        let rect = rect.expand(visuals.expansion);
        let radius = 0.5 * rect.height();
        ui.painter().rect(
            rect,
            radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let circle_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let center = egui::pos2(circle_x, rect.center().y);
        ui.painter()
            .circle(center, 0.75 * radius, visuals.bg_fill, visuals.fg_stroke);
    }
    response
}

/// Drag-and-drop reordering, after egui_demo_lib's `drag_and_drop.rs`.
/// Returns whether the order changed.
fn show_sortable(ui: &mut Ui, label: &str, order: &mut Vec<String>) -> bool {
    ui.label(label);
    let mut from = None;
    let mut to = None;
    let base = ui.id().with("sortable");

    let frame = egui::Frame::default().inner_margin(4.0);
    let (_, dropped) = ui.dnd_drop_zone::<usize, ()>(frame, |ui| {
        ui.set_min_width(140.0);
        for (i, item) in order.iter().enumerate() {
            let response = ui
                .dnd_drag_source(base.with(i), i, |ui| {
                    ui.horizontal(|ui| {
                        ui.weak("☰");
                        ui.label(item.as_str());
                    });
                })
                .response;

            if let (Some(pointer), Some(hovered)) = (
                ui.input(|i| i.pointer.interact_pos()),
                response.dnd_hover_payload::<usize>(),
            ) {
                let rect = response.rect;
                let stroke = egui::Stroke::new(1.0, ui.visuals().text_color());
                let insert = if *hovered == i {
                    ui.painter().hline(rect.x_range(), rect.center().y, stroke);
                    i
                } else if pointer.y < rect.center().y {
                    ui.painter().hline(rect.x_range(), rect.top(), stroke);
                    i
                } else {
                    ui.painter().hline(rect.x_range(), rect.bottom(), stroke);
                    i + 1
                };
                if let Some(dragged) = response.dnd_release_payload::<usize>() {
                    from = Some(*dragged);
                    to = Some(insert);
                }
            }
        }
    });
    if let Some(dragged) = dropped {
        // Dropped on the zone but not on an item: send it to the end.
        from = Some(*dragged);
        to = Some(order.len());
    }
    match (from, to) {
        (Some(f), Some(t)) => {
            let before = order.clone();
            move_item(order, f, t);
            *order != before
        }
        _ => false,
    }
}

/// Move `from` so it lands at insertion index `to` (an index into the list as
/// it was before the move).
pub fn move_item<T>(v: &mut Vec<T>, from: usize, to: usize) {
    if from >= v.len() {
        return;
    }
    let item = v.remove(from);
    let to = if to > from { to - 1 } else { to };
    v.insert(to.min(v.len()), item);
}

fn show_callout(ui: &mut Ui, kind: CalloutKind, md: &str) {
    let (accent, icon) = match kind {
        CalloutKind::Info => (Color32::from_rgb(60, 130, 220), "ℹ"),
        CalloutKind::Success => (Color32::from_rgb(60, 160, 90), "✔"),
        CalloutKind::Warning => (Color32::from_rgb(220, 160, 40), "⚠"),
        CalloutKind::Error => (Color32::from_rgb(210, 70, 70), "✖"),
    };
    egui::Frame::new()
        .fill(accent.gamma_multiply(0.15))
        .stroke(egui::Stroke::new(1.0, accent))
        .corner_radius(6)
        .inner_margin(8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(icon).color(accent).strong());
                ui.add(egui::Label::new(to_layout_job(md, ui, TextStyle::Body)).wrap());
            });
        });
}

fn show_table(ui: &mut Ui, columns: &[String], rows: &[Vec<String>]) {
    use egui_extras::{Column, TableBuilder};
    let mut table = TableBuilder::new(ui)
        .striped(true)
        .resizable(false)
        .vscroll(false);
    for i in 0..columns.len() {
        table = table.column(if i + 1 == columns.len() {
            Column::remainder().at_least(40.0)
        } else {
            Column::auto().at_least(40.0)
        });
    }
    table
        .header(22.0, |mut header| {
            for c in columns {
                header.col(|ui| {
                    ui.strong(c.as_str());
                });
            }
        })
        .body(|mut body| {
            for row in rows {
                body.row(20.0, |mut r| {
                    for cell in row {
                        r.col(|ui| {
                            ui.label(cell.as_str());
                        });
                    }
                });
            }
        });
}

/// What `egui_extras`' highlighter understands: its fallback covers C-like
/// languages, Python and Rust, and anything else renders plain. JavaScript and
/// Bash borrow the closest of those (comments, strings, common keywords).
fn highlighter_language(lang: CodeLang) -> &'static str {
    match lang {
        CodeLang::Rust => "rust",
        CodeLang::Python | CodeLang::Bash => "python",
        CodeLang::Javascript => "cpp",
        CodeLang::Json | CodeLang::Html | CodeLang::Sql | CodeLang::Text => "text",
    }
}

fn show_code(ui: &mut Ui, lang: CodeLang, code: &str) {
    let theme = egui_extras::syntax_highlighting::CodeTheme::from_style(ui.style());
    egui::Frame::new()
        .fill(ui.visuals().code_bg_color)
        .corner_radius(6)
        .inner_margin(8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Selectable, so the user can copy it.
            egui_extras::syntax_highlighting::code_view_ui(
                ui,
                &theme,
                code,
                highlighter_language(lang),
            );
        });
}

fn trend_style(t: Trend) -> (&'static str, Color32) {
    match t {
        Trend::Up => ("▲", Color32::from_rgb(60, 160, 90)),
        Trend::Down => ("▼", Color32::from_rgb(210, 70, 70)),
        Trend::Flat => ("–", Color32::GRAY),
    }
}

fn badge_colors(c: BadgeColor) -> (Color32, Color32) {
    let white = Color32::WHITE;
    match c {
        BadgeColor::Gray => (Color32::from_rgb(110, 118, 129), white),
        BadgeColor::Red => (Color32::from_rgb(200, 55, 55), white),
        BadgeColor::Orange => (Color32::from_rgb(214, 120, 30), white),
        BadgeColor::Yellow => (
            Color32::from_rgb(235, 200, 60),
            Color32::from_rgb(40, 35, 10),
        ),
        BadgeColor::Green => (Color32::from_rgb(45, 150, 80), white),
        BadgeColor::Blue => (Color32::from_rgb(50, 110, 205), white),
        BadgeColor::Purple => (Color32::from_rgb(130, 80, 200), white),
    }
}

fn hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

fn fmt_date(d: jiff::civil::Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{}", v as i64)
    } else {
        format!("{v:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

/// One reportable value of an interactive node: shared by [`state_summary`]
/// (the full picture) and [`super::changes::changes_since`] (what moved).
#[derive(Clone, Debug, PartialEq)]
pub struct ValueEntry {
    /// What the value belongs to, e.g. `Dark mode (checkbox)`.
    pub subject: String,
    /// The value as the full summary shows it, e.g. `4/5`.
    pub summary: String,
    /// The value as a change line shows it, e.g. `4` or `checked`.
    pub change: String,
    /// Never echo the value itself back into the model's context.
    pub secret: bool,
    /// `false` for values that only matter once they change (an unselected graph).
    pub in_summary: bool,
}

impl ValueEntry {
    fn new(subject: String, summary: String, change: String) -> Self {
        Self {
            subject,
            summary,
            change,
            secret: false,
            in_summary: true,
        }
    }

    fn same(subject: String, value: String) -> Self {
        Self::new(subject, value.clone(), value)
    }
}

/// Every reportable value under `nodes`, in display order (section children inline).
/// Two calls over the same validated nodes always line up entry for entry.
pub fn value_entries(nodes: &[NodeInstance]) -> Vec<ValueEntry> {
    let mut out = Vec::new();
    collect(nodes, &mut out);
    out
}

/// The current values of every interactive node, for the model's next turn.
/// Empty when there is nothing interactive to report.
#[cfg_attr(not(test), expect(dead_code))]
pub fn state_summary(nodes: &[NodeInstance]) -> String {
    value_entries(nodes)
        .into_iter()
        .filter(|e| e.in_summary)
        .map(|e| format!("- {} = {}", e.subject, e.summary))
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect(nodes: &[NodeInstance], out: &mut Vec<ValueEntry>) {
    for n in nodes {
        match (&n.node, &n.state) {
            (Node::Checkbox { label, .. }, NodeState::Bool(b)) => {
                out.push(ValueEntry::same(
                    format!("{label} (checkbox)"),
                    b.to_string(),
                ));
            }
            (Node::Switch { label, .. }, NodeState::Bool(b)) => {
                out.push(ValueEntry::same(format!("{label} (switch)"), b.to_string()));
            }
            (Node::Checklist { items }, NodeState::Bools(flags)) => {
                for (item, flag) in items.iter().zip(flags) {
                    let word = if *flag { "checked" } else { "unchecked" };
                    out.push(ValueEntry::new(
                        format!("{} (checklist item)", item.label),
                        flag.to_string(),
                        word.to_owned(),
                    ));
                }
            }
            (Node::Slider { label, .. }, NodeState::Num(v)) => {
                out.push(ValueEntry::same(format!("{label} (slider)"), fmt_num(*v)));
            }
            (Node::Number { label, unit, .. }, NodeState::Num(v)) => {
                let unit = if unit.is_empty() {
                    String::new()
                } else {
                    format!(" {unit}")
                };
                out.push(ValueEntry::same(
                    format!("{label} (number)"),
                    format!("{}{unit}", fmt_num(*v)),
                ));
            }
            (Node::Combo { label, .. }, NodeState::Choice(c)) => {
                out.push(ValueEntry::same(format!("{label} (combo)"), c.clone()));
            }
            (Node::Radio { label, .. }, NodeState::Choice(c)) => {
                out.push(ValueEntry::same(format!("{label} (radio)"), c.clone()));
            }
            (Node::Input { label, kind, .. }, NodeState::Text(t)) => {
                // A password never goes back into the model's context.
                let password = matches!(kind, InputKind::Password);
                let quoted = format!("\"{}\"", t.replace('\n', " / "));
                let mut e = ValueEntry::new(
                    format!("{label} (input)"),
                    if password {
                        "(hidden)".to_owned()
                    } else {
                        quoted.clone()
                    },
                    quoted,
                );
                e.secret = password;
                out.push(e);
            }
            (Node::Color { label, .. }, NodeState::Rgb(rgb)) => {
                out.push(ValueEntry::same(format!("{label} (color)"), hex(*rgb)));
            }
            (Node::Date { label, .. }, NodeState::Date(d)) => {
                out.push(ValueEntry::same(format!("{label} (date)"), fmt_date(*d)));
            }
            (Node::Rating { label, .. }, NodeState::Rating(v)) => {
                out.push(ValueEntry::new(
                    format!("{label} (rating)"),
                    format!("{v}/5"),
                    v.to_string(),
                ));
            }
            (Node::Sortable { label, .. }, NodeState::Order(order)) => {
                out.push(ValueEntry::same(
                    format!("{label} (sortable)"),
                    order.join(" > "),
                ));
            }
            (Node::Tabs { tabs }, NodeState::Index(i)) => {
                if let Some(t) = tabs.get(*i) {
                    out.push(ValueEntry::same("tabs".to_owned(), t.title.clone()));
                }
            }
            (Node::Graph { title, .. }, NodeState::Graph(view)) => {
                out.push(selection(
                    format!("{title} (graph) selected"),
                    &view.selected,
                ));
            }
            (Node::Cfg { title, .. }, NodeState::Cfg(view)) => {
                out.push(selection(format!("{title} (cfg) selected"), &view.selected));
            }
            (Node::Section { .. }, _) => collect(&n.children, out),
            _ => {}
        }
    }
}

/// A graph or cfg selection: reported in the summary only once something is
/// selected, but always present so that selecting counts as a change.
fn selection(subject: String, selected: &Option<String>) -> ValueEntry {
    let value = selected.clone().unwrap_or_else(|| "none".to_owned());
    let mut e = ValueEntry::same(subject, value);
    e.in_summary = selected.is_some();
    e
}

/// Serde helpers for the [`NodeState`] payloads that are not plain data.
mod persist {
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    /// `jiff` is built without its serde feature: store the ISO date string.
    pub mod date {
        use super::*;

        pub fn serialize<S: Serializer>(d: &jiff::civil::Date, s: S) -> Result<S::Ok, S::Error> {
            s.serialize_str(&d.to_string())
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<jiff::civil::Date, D::Error> {
            let text = String::deserialize(d)?;
            text.parse().map_err(serde::de::Error::custom)
        }
    }

    /// A graph view keeps layout state that is rebuilt on draw; only the
    /// selection is the user's and worth keeping.
    pub mod graph {
        use super::*;
        use crate::apps::ui_nodes::graphs::GraphViewState;

        pub fn serialize<S: Serializer>(v: &GraphViewState, s: S) -> Result<S::Ok, S::Error> {
            v.selected.serialize(s)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<GraphViewState, D::Error> {
            Ok(GraphViewState {
                selected: Option::<String>::deserialize(d)?,
                ..Default::default()
            })
        }
    }

    pub mod cfg {
        use super::*;
        use crate::apps::ui_nodes::graphs::CfgViewState;

        pub fn serialize<S: Serializer>(v: &CfgViewState, s: S) -> Result<S::Ok, S::Error> {
            v.selected.serialize(s)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<CfgViewState, D::Error> {
            Ok(CfgViewState {
                selected: Option::<String>::deserialize(d)?,
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::ui_nodes::graphs::{CfgViewState, GraphViewState};
    use crate::apps::ui_nodes::parse_and_validate;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    fn nodes(json: &str) -> Vec<NodeInstance> {
        NodeInstance::from_nodes(parse_and_validate(json).nodes)
    }

    fn harness(json: &str) -> Harness<'static, (Vec<NodeInstance>, Vec<Interaction>)> {
        Harness::new_ui_state(
            |ui, (nodes, events)| events.extend(show_nodes(ui, nodes)),
            (nodes(json), Vec::new()),
        )
    }

    const EMI: &str = r#"[{"type":"text","md":"x"},{"type":"slider","label":"Rate","min":0,"max":0.2,"value":0.085},{"type":"slider","label":"Years","min":1,"max":40,"value":20},{"type":"slider","label":"Amount","min":0,"max":10000000,"value":5000000},{"type":"stat","label":"EMI","value":"43,391","delta":"","trend":"flat","formula":"=PMT(rate/12, years*12, -amount)"}]"#;

    #[test]
    fn a_stat_formula_follows_the_sliders_without_a_model_call() {
        let mut h = harness(EMI);
        h.run();
        h.get_by_label("43,391.16");
        // Move the Years slider (as a drag would) and redraw.
        h.state_mut().0[2].state = NodeState::Num(30.0);
        h.run();
        h.get_by_label("38,445.67");
        assert!(h.query_by_label("43,391.16").is_none());
    }

    #[test]
    fn formula_errors_show_inline_and_do_not_break_the_reply() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"slider","label":"Years","min":0,"max":9,"value":1},{"type":"stat","label":"Per year","value":"-","delta":"","trend":"flat","formula":"=10/years"},{"type":"badge","label":"Still here","color":"blue"}]"#,
        );
        h.run();
        h.get_by_label("10");
        h.state_mut().0[1].state = NodeState::Num(0.0);
        h.run();
        h.get_by_label("#DIV/0!");
        h.get_by_label("division by zero");
        h.get_by_label("Still here");
    }

    #[test]
    fn a_hand_built_bad_formula_shows_the_stored_value() {
        let mut inst = nodes(r#"[{"type":"text","md":"x"},{"type":"stat","label":"S","value":"7","delta":"","trend":"flat"}]"#);
        if let Node::Stat { formula, .. } = &mut inst[1].node {
            *formula = "=NOW()".into();
        }
        let mut h = Harness::new_ui_state(
            |ui, nodes: &mut Vec<NodeInstance>| {
                show_nodes(ui, nodes);
            },
            inst,
        );
        h.run();
        h.get_by_label("7");
        h.get_by_label("formula not allowed");
    }

    #[test]
    fn formulas_are_not_re_evaluated_until_an_input_changes() {
        let vars: std::collections::HashMap<String, f64> =
            [("rate".to_owned(), 2.0)].into_iter().collect();
        let mut memo = FormulaMemo::default();
        for _ in 0..100 {
            assert_eq!(memo.lookup("=rate*3", &vars), Outcome::Value(6.0));
        }
        assert_eq!(memo.evals, 1, "100 frames, one evaluation");
        let vars: std::collections::HashMap<String, f64> =
            [("rate".to_owned(), 3.0)].into_iter().collect();
        assert_eq!(memo.lookup("=rate*3", &vars), Outcome::Value(9.0));
        assert_eq!(memo.evals, 2);
    }

    #[test]
    fn text_and_heading_render_their_words_without_markers() {
        let mut h = harness(
            r#"[{"type":"heading","md":"Goa **trip**"},{"type":"text","md":"Pack ==light== 🏖️"}]"#,
        );
        h.run();
        h.get_by_label("Goa trip");
        h.get_by_label("Pack light 🏖️");
    }

    #[test]
    fn badge_progress_and_link_render() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"badge","label":"Beta","color":"purple"},{"type":"progress","label":"Budget","value":0.4},{"type":"link","label":"Docs","url":"https://example.com"}]"#,
        );
        h.run();
        h.get_by_label("Beta");
        h.get_by_label("Docs");
        h.get_by_label_contains("Budget");
    }

    #[test]
    fn a_checkbox_toggles_and_reports_it() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"checkbox","label":"Dark mode","checked":false}]"#,
        );
        h.run();
        h.get_by_label("Dark mode").click();
        h.run();
        let (nodes, events) = h.state();
        assert_eq!(nodes[1].state, NodeState::Bool(true));
        assert_eq!(
            events,
            &vec![Interaction::Changed {
                label: "Dark mode".into(),
                value: "true".into()
            }]
        );
    }

    #[test]
    fn checklist_items_toggle_independently() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"checklist","items":[{"label":"Book flights","checked":true},{"label":"Pack bag","checked":false}]}]"#,
        );
        h.run();
        h.get_by_label("Pack bag").click();
        h.run();
        assert_eq!(
            h.state().0[1].state,
            NodeState::Bools(vec![true, true]),
            "only the clicked item changes"
        );
    }

    #[test]
    fn a_button_press_is_reported_once() {
        let mut h = harness(r#"[{"type":"text","md":"x"},{"type":"button","label":"Regenerate"}]"#);
        h.run();
        h.get_by_label("Regenerate").click();
        h.run();
        let pressed = h
            .state()
            .1
            .iter()
            .filter(|e| matches!(e, Interaction::Pressed { label } if label == "Regenerate"))
            .count();
        assert_eq!(pressed, 1);
    }

    #[test]
    fn slider_and_combo_render_with_their_labels_and_values() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"slider","label":"Volume","min":0,"max":10,"value":4},{"type":"combo","label":"Size","options":["Small","Large"],"selected":"Large"}]"#,
        );
        h.run();
        // A slider exposes both a slider and a spin-button node.
        assert!(h.query_all_by_label("Volume").count() >= 1);
        h.get_by_label("Size");
        assert_eq!(h.state().0[1].state, NodeState::Num(4.0));
        assert_eq!(h.state().0[2].state, NodeState::Choice("Large".into()));
    }

    #[test]
    fn a_section_shows_children_only_when_open() {
        let closed = r#"[{"type":"text","md":"x"},{"type":"section","title":"Advanced","open":false,"children":[{"type":"checkbox","label":"Debug","checked":false}]}]"#;
        let mut h = harness(closed);
        h.run();
        h.get_by_label("Advanced");
        assert!(
            h.query_by_label("Debug").is_none(),
            "collapsed hides children"
        );

        let mut h = harness(&closed.replace("false,\"children\"", "true,\"children\""));
        h.run();
        h.get_by_label("Debug");
    }

    #[test]
    fn state_summary_lists_every_interactive_value_including_in_sections() {
        let n = nodes(
            r#"[{"type":"text","md":"x"},{"type":"slider","label":"Volume","min":0,"max":1,"value":0.72},{"type":"checkbox","label":"Dark mode","checked":true},{"type":"combo","label":"Size","options":["S","M"],"selected":"M"},{"type":"checklist","items":[{"label":"Pack","checked":false}]},{"type":"section","title":"More","open":true,"children":[{"type":"slider","label":"Retries","min":0,"max":5,"value":3}]}]"#,
        );
        assert_eq!(
            state_summary(&n),
            "- Volume (slider) = 0.72\n- Dark mode (checkbox) = true\n- Size (combo) = M\n- Pack (checklist item) = false\n- Retries (slider) = 3"
        );
    }

    #[test]
    fn state_summary_is_empty_without_interactive_nodes() {
        assert_eq!(
            state_summary(&nodes(r#"[{"type":"text","md":"just prose"}]"#)),
            ""
        );
    }

    fn first_checkbox_named<'a>(
        h: &'a Harness<'static, (Vec<NodeInstance>, Vec<Interaction>)>,
        label: &'a str,
    ) -> egui_kittest::Node<'a> {
        h.get_by_role_and_label(egui::accesskit::Role::CheckBox, label)
    }

    #[test]
    fn a_switch_toggles_and_reports_it() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"switch","label":"Notifications","checked":false}]"#,
        );
        h.run();
        first_checkbox_named(&h, "Notifications").click();
        h.run();
        assert_eq!(h.state().0[1].state, NodeState::Bool(true));
        assert!(h.state().1.iter().any(|e| matches!(e,
            Interaction::Changed { label, value } if label == "Notifications" && value == "true")));
    }

    #[test]
    fn choosing_a_radio_option_updates_state() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"radio","label":"Size","options":["Small","Large"],"selected":"Small"}]"#,
        );
        h.run();
        h.get_by_label("Large").click();
        h.run();
        assert_eq!(h.state().0[1].state, NodeState::Choice("Large".into()));
    }

    #[test]
    fn clicking_a_star_sets_the_rating() {
        let mut h =
            harness(r#"[{"type":"text","md":"x"},{"type":"rating","label":"Quality","value":1}]"#);
        h.run();
        // Stars 2..5 are empty; the second empty one is star 3.
        h.query_all_by_label("☆")
            .nth(1)
            .expect("an empty star")
            .click();
        h.run();
        assert_eq!(h.state().0[1].state, NodeState::Rating(3));
    }

    #[test]
    fn selecting_a_tab_shows_its_body() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"tabs","tabs":[{"title":"Save","md":"first body"},{"title":"Share","md":"second body"}]}]"#,
        );
        h.run();
        h.get_by_label_contains("first body");
        assert!(h.query_by_label_contains("second body").is_none());
        h.get_by_label("Share").click();
        h.run();
        assert_eq!(h.state().0[1].state, NodeState::Index(1));
        h.get_by_label_contains("second body");
        assert!(h.query_by_label_contains("first body").is_none());
    }

    #[test]
    fn a_table_renders_headers_and_cells() {
        let mut h = harness(
            r#"[{"type":"text","md":"x"},{"type":"table","columns":["Drink","Sold"],"rows":[["Latte","355"],["Mocha","190"]]}]"#,
        );
        h.run();
        for label in ["Drink", "Sold", "Latte", "355", "Mocha", "190"] {
            h.get_by_label(label);
        }
    }

    #[test]
    fn move_item_lands_at_the_insertion_index() {
        let mut v = vec!["a", "b", "c", "d"];
        move_item(&mut v, 0, 3); // before "d"
        assert_eq!(v, ["b", "c", "a", "d"]);
        move_item(&mut v, 3, 0); // to the front
        assert_eq!(v, ["d", "b", "c", "a"]);
        move_item(&mut v, 1, 4); // to the end
        assert_eq!(v, ["d", "c", "a", "b"]);
        move_item(&mut v, 2, 2); // onto itself: unchanged
        assert_eq!(v, ["d", "c", "a", "b"]);
        move_item(&mut v, 9, 0); // out of range: ignored
        assert_eq!(v, ["d", "c", "a", "b"]);
    }

    #[test]
    fn hex_colours_round_trip() {
        assert_eq!(parse_hex("#3366ff"), Some([0x33, 0x66, 0xff]));
        assert_eq!(hex([0x33, 0x66, 0xff]), "#3366ff");
        assert_eq!(parse_hex("3366ff"), None);
        assert_eq!(parse_hex("#33"), None);
    }

    #[test]
    fn a_date_node_starts_on_its_date() {
        let n = nodes(
            r#"[{"type":"text","md":"x"},{"type":"date","label":"Start","value":"2024-02-29"}]"#,
        );
        assert_eq!(
            n[1].state,
            NodeState::Date(jiff::civil::Date::new(2024, 2, 29).unwrap())
        );
    }

    #[test]
    fn state_summary_reports_every_v2_control() {
        let n = nodes(
            r#"[{"type":"text","md":"x"},
              {"type":"switch","label":"Notify","checked":true},
              {"type":"radio","label":"Size","options":["S","L"],"selected":"L"},
              {"type":"number","label":"Angle","value":45,"min":0,"max":360,"unit":"°"},
              {"type":"input","label":"Name","value":"Ada\nL","hint":"","kind":"multiline"},
              {"type":"input","label":"Pin","value":"1234","hint":"","kind":"password"}]"#,
        );
        let mut more = nodes(
            r##"[{"type":"text","md":"x"},
              {"type":"color","label":"Accent","value":"#3366FF"},
              {"type":"date","label":"Start","value":"2026-03-14"},
              {"type":"rating","label":"Quality","value":4},
              {"type":"sortable","label":"Steps","items":["A","B","C"]},
              {"type":"tabs","tabs":[{"title":"One","md":"a"},{"title":"Two","md":"b"}]}]"##,
        );
        if let NodeState::Order(order) = &mut more[4].state {
            move_item(order, 2, 0);
        }
        more[5].state = NodeState::Index(1);
        let mut all = n;
        all.extend(more.into_iter().skip(1));
        assert_eq!(
            state_summary(&all),
            "- Notify (switch) = true\n- Size (radio) = L\n- Angle (number) = 45 °\n\
             - Name (input) = \"Ada / L\"\n- Pin (input) = (hidden)\n\
             - Accent (color) = #3366ff\n- Start (date) = 2026-03-14\n- Quality (rating) = 4/5\n\
             - Steps (sortable) = C > A > B\n- tabs = Two"
        );
    }

    // ---------------------------------------------------- v3 visualisations

    /// A harness that also records how tall the rendered nodes were.
    fn sized(json: &str) -> Harness<'static, (Vec<NodeInstance>, f32)> {
        Harness::builder()
            .with_size(egui::vec2(700.0, 1400.0))
            .build_ui_state(
                |ui, (nodes, height)| {
                    show_nodes(ui, nodes);
                    *height = ui.min_rect().height();
                },
                (nodes(json), 0.0),
            )
    }

    fn lead(node: &str) -> String {
        format!(r#"[{{"type":"text","md":"x"}},{node}]"#)
    }

    #[test]
    fn each_plot_node_draws_its_title_and_a_plot_of_the_planned_height() {
        let cases = [
            (
                "Trig",
                r#"{"type":"chart","title":"Trig","x_label":"t","y_label":"v","series":[
                    {"name":"sin","style":"line","points":[[0,0],[1,0.8],[2,0.9]]},
                    {"name":"cos","style":"area","points":[[0,1],[1,0.5],[2,-0.4]]},
                    {"name":"pts","style":"scatter","points":[[0.5,0.2],[1.5,0.6]]},
                    {"name":"goal","style":"step","points":[[0,1],[1,2],[2,2]]}]}"#,
            ),
            (
                "Sales",
                r#"{"type":"bars","title":"Sales","y_label":"$","bars":[
                    {"label":"Jan","value":10},{"label":"Feb","value":-3}]}"#,
            ),
            (
                "Load",
                r#"{"type":"boxplot","title":"Load","y_label":"ms","boxes":[
                    {"label":"Home","min":1,"q1":2,"median":3,"q3":4,"max":5}]}"#,
            ),
            (
                "Temp",
                r#"{"type":"band","title":"Temp","x_label":"h","y_label":"C","name":"Mean",
                    "points":[[3,10,1],[1,8,2],[2,9,1.5]]}"#,
            ),
            (
                "Corr",
                r#"{"type":"heatmap","title":"Corr","x_labels":["a","b"],"y_labels":["r1","r2"],
                    "values":[[1,-0.5],[0.25,1]]}"#,
            ),
            (
                "States",
                r#"{"type":"timeline","title":"States","rows":[
                    {"label":"Fan","segments":[{"start":0,"end":6,"state":"off"},{"start":6,"end":9,"state":"on"}]},
                    {"label":"Pump","segments":[{"start":0,"end":9,"state":"idle"}]}]}"#,
            ),
        ];
        for (title, node) in cases {
            let mut h = sized(&lead(node));
            h.run();
            h.get_by_label(title);
            assert!(
                h.state().1 >= charts::PLOT_HEIGHT,
                "{title}: the page is only {} tall, so no plot was allocated",
                h.state().1
            );
        }
    }

    #[test]
    fn two_charts_with_the_same_title_each_render() {
        let one = r#"{"type":"bars","title":"Same","y_label":"","bars":[{"label":"a","value":1}]}"#;
        let two = r#"{"type":"bars","title":"Same","y_label":"","bars":[{"label":"a","value":2}]}"#;
        let mut h = sized(&format!(r#"[{{"type":"text","md":"x"}},{one},{two}]"#));
        h.run();
        assert_eq!(h.query_all_by_label("Same").count(), 2);
        assert!(
            h.state().1 >= 2.0 * charts::PLOT_HEIGHT,
            "two separate plots"
        );
    }

    #[test]
    fn a_plot_node_has_no_state_and_nothing_to_report() {
        let n = nodes(&lead(
            r#"{"type":"chart","title":"C","x_label":"","y_label":"","series":[
                {"name":"s","style":"line","points":[[0,0],[1,1]]}]}"#,
        ));
        assert_eq!(n[1].state, NodeState::Static);
        assert_eq!(state_summary(&n), "");
    }

    #[test]
    fn graph_and_cfg_report_their_selection_only_once_there_is_one() {
        let mut n = nodes(
            r#"[{"type":"text","md":"x"},
              {"type":"graph","title":"Net","directed":true,"layout":"tree",
               "nodes":[{"id":"a","label":"A"},{"id":"b","label":"B"}],"edges":[{"from":"a","to":"b","label":""}]},
              {"type":"cfg","title":"f()","blocks":[{"id":"entry","code":["x"]},{"id":"exit","code":["y"]}],
               "edges":[{"from":"entry","to":"exit","kind":"next"}]}]"#,
        );
        assert!(matches!(n[1].state, NodeState::Graph(_)));
        assert!(matches!(n[2].state, NodeState::Cfg(_)));
        assert_eq!(state_summary(&n), "", "nothing selected yet");
        // The view states carry private layout caches, so set the public field.
        let mut graph = GraphViewState::default();
        graph.selected = Some("b".into());
        n[1].state = NodeState::Graph(graph);
        let mut cfg = CfgViewState::default();
        cfg.selected = Some("exit".into());
        n[2].state = NodeState::Cfg(cfg);
        assert_eq!(
            state_summary(&n),
            "- Net (graph) selected = b\n- f() (cfg) selected = exit"
        );
    }

    #[test]
    fn every_gallery_node_state_clones_and_compares_equal() {
        let g = crate::apps::ui_nodes::gallery::Gallery::load();
        let mut count = 0;
        for page in &g.pages {
            for n in &page.nodes {
                let copy = n.clone();
                assert_eq!(&copy, n, "{}", n.node.type_name());
                assert_eq!(copy.state, n.state);
                count += 1;
            }
        }
        assert!(count > 30, "walked the whole gallery ({count} nodes)");
    }

    #[test]
    fn graphs_cfgs_and_bubbles_render_their_titles_through_the_graph_module() {
        let mut h = sized(
            r#"[{"type":"text","md":"x"},
              {"type":"graph","title":"Net","directed":false,"layout":"circle",
               "nodes":[{"id":"a","label":"A"},{"id":"b","label":"B"},{"id":"c","label":"C"}],
               "edges":[{"from":"a","to":"b","label":""},{"from":"b","to":"c","label":"x"}]},
              {"type":"cfg","title":"f()","blocks":[{"id":"entry","code":["x = 1"]},{"id":"exit","code":["return"]}],
               "edges":[{"from":"entry","to":"exit","kind":"next"}]},
              {"type":"bubbles","title":"Share","items":[{"label":"a","value":3,"group":""},{"label":"b","value":1,"group":""}]}]"#,
        );
        // A graph keeps animating its layout, so settle with a fixed number of frames.
        for _ in 0..6 {
            h.step();
        }
        h.get_by_label("Net");
        h.get_by_label("f()");
        h.get_by_label("Share");
    }
}
