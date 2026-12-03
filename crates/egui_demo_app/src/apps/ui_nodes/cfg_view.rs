//! Control-flow graph view.
//!
//! Ported from <https://github.com/teabound/egui-cfg> (MIT) and adapted to this
//! repo's egui 0.35 and to plain [`CfgData`] instead of petgraph input. What is
//! kept from the original: the layered `rust-sugiyama` layout, basic-block boxes
//! (header + monospace code), input ports on top / output ports on the bottom,
//! and A* routing of edges over a cost field. What changed: components are laid
//! out side by side (the original drew only the first), cycles are broken before
//! layering and self-loops are drawn as a small loop instead of being dropped,
//! edges are coloured by kind, the entry block is marked, text uses the theme's
//! colours, the view is a fixed-size region (inside a `ScrollArea` when wider
//! than the space available) instead of a pannable `Scene`, and routes are cached.
//!
//! MIT License
//!
//! Copyright (c) the egui-cfg authors (teabound)
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//!
//! (The upstream repository declares `license = "MIT"` in its `Cargo.toml` and
//! ships no separate LICENSE file; the text above is the standard MIT text.)

use super::graphs::{CfgData, CfgEdgeKind};
use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind,
    TextFormat, Ui, Vec2, WidgetInfo, WidgetType, pos2, text::LayoutJob, vec2,
};
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

/// Offset from a block's edge to its ports.
const PORT_OFFSET: f32 = 4.0;
/// Space around the whole drawing, also room for self-loops on the right.
const MARGIN: f32 = 28.0;
/// Routing grid cell size.
const CELL: f32 = 6.0;
const COMPONENT_GAP: f32 = 40.0;

#[cfg(test)]
thread_local! {
    /// How many times the (logging) sugiyama layout ran on this thread.
    pub static LAYOUT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ----------------------------------------------------------------------------
// Layout (pure: takes block sizes, so it runs without egui)

/// Block rectangles (absolute, origin top-left) and the total drawing size.
#[derive(Clone, Debug, PartialEq)]
pub struct CfgLayout {
    pub rects: Vec<Rect>,
    pub size: Vec2,
}

fn block_index(data: &CfgData) -> HashMap<&str, usize> {
    let mut m = HashMap::new();
    for (i, (id, _)) in data.blocks.iter().enumerate() {
        m.entry(id.as_str()).or_insert(i);
    }
    m
}

/// Edges as block-index pairs, without unknown ids, self-loops or duplicates.
fn layer_edges(data: &CfgData) -> Vec<(usize, usize)> {
    let idx = block_index(data);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (from, to, _) in &data.edges {
        if let (Some(&a), Some(&b)) = (idx.get(from.as_str()), idx.get(to.as_str())) {
            if a != b && seen.insert((a, b)) {
                out.push((a, b));
            }
        }
    }
    out
}

/// Reverse the edges that close a cycle (found by DFS from the entry block, then
/// from the remaining blocks), so the layering graph is a DAG. The original lets
/// the layout library deal with cycles; this keeps a malformed graph from ever
/// reaching it.
fn break_cycles(n: usize, edges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut adj = vec![Vec::new(); n];
    for &(a, b) in edges {
        adj[a].push(b);
    }
    // 0 = unvisited, 1 = on the stack, 2 = done.
    let mut state = vec![0u8; n];
    let mut back = HashSet::new();
    for root in 0..n {
        if state[root] != 0 {
            continue;
        }
        // Iterative DFS: (node, next child position).
        let mut stack = vec![(root, 0usize)];
        state[root] = 1;
        while let Some(&mut (u, ref mut pos)) = stack.last_mut() {
            if *pos < adj[u].len() {
                let v = adj[u][*pos];
                *pos += 1;
                match state[v] {
                    0 => {
                        state[v] = 1;
                        stack.push((v, 0));
                    }
                    1 => {
                        back.insert((u, v));
                    }
                    _ => {}
                }
            } else {
                state[u] = 2;
                stack.pop();
            }
        }
    }
    edges
        .iter()
        .map(|&(a, b)| {
            if back.contains(&(a, b)) {
                (b, a)
            } else {
                (a, b)
            }
        })
        .collect()
}

/// Lay the blocks out in layers. `sizes[i]` is block `i`'s (width, height).
///
/// Disconnected components sit side by side; if the layout library ever omits a
/// block, the missing ones are stacked below so nothing is lost or overlapping.
pub fn compute_layout(data: &CfgData, sizes: &[Vec2]) -> CfgLayout {
    #[cfg(test)]
    LAYOUT_CALLS.with(|c| c.set(c.get() + 1));
    let n = data.blocks.len();
    if n == 0 {
        return CfgLayout {
            rects: Vec::new(),
            size: vec2(2.0 * MARGIN, 2.0 * MARGIN),
        };
    }
    debug_assert_eq!(sizes.len(), n);

    let dag = break_cycles(n, &layer_edges(data));
    let mut g: StableDiGraph<usize, ()> = StableDiGraph::new();
    let nodes: Vec<NodeIndex> = (0..n).map(|i| g.add_node(i)).collect();
    for &(a, b) in &dag {
        g.add_edge(nodes[a], nodes[b], ());
    }

    let config = rust_sugiyama::configure::Config {
        vertex_spacing: 30.0,
        ..Default::default()
    };
    let size_of = |_: NodeIndex, &i: &usize| (f64::from(sizes[i].x), f64::from(sizes[i].y));
    let components = rust_sugiyama::from_graph(&g, &size_of, &config);

    let mut centres: Vec<Option<Pos2>> = vec![None; n];
    let mut cursor_x = 0.0_f32;
    for (coords, _w, _h) in components {
        // Bounds of this component from its own blocks' rects (the reported width
        // and height exclude the half-block overhang at the edges).
        let mut bounds = Rect::NOTHING;
        for (node, (x, y)) in &coords {
            let i = node.index();
            if i >= n || !(x.is_finite() && y.is_finite()) {
                continue;
            }
            bounds = bounds.union(Rect::from_center_size(pos2(*x as f32, *y as f32), sizes[i]));
        }
        if !bounds.is_positive() {
            continue;
        }
        let shift = vec2(cursor_x - bounds.min.x, -bounds.min.y);
        for (node, (x, y)) in &coords {
            let i = node.index();
            if i < n && x.is_finite() && y.is_finite() && centres[i].is_none() {
                centres[i] = Some(pos2(*x as f32, *y as f32) + shift);
            }
        }
        cursor_x += bounds.width() + COMPONENT_GAP;
    }

    // Anything the library left out goes in a column under the rest.
    let mut next_y = centres
        .iter()
        .zip(sizes)
        .filter_map(|(c, s)| c.map(|c| c.y + s.y / 2.0))
        .fold(0.0_f32, f32::max);
    for i in 0..n {
        if centres[i].is_none() {
            next_y += if next_y > 0.0 { COMPONENT_GAP } else { 0.0 };
            centres[i] = Some(pos2(sizes[i].x / 2.0, next_y + sizes[i].y / 2.0));
            next_y += sizes[i].y;
        }
    }

    let mut rects: Vec<Rect> = centres
        .iter()
        .zip(sizes)
        .map(|(c, s)| Rect::from_center_size(c.unwrap_or(Pos2::ZERO), *s))
        .collect();
    let all = rects.iter().fold(Rect::NOTHING, |a, r| a.union(*r));
    let shift = vec2(MARGIN, MARGIN) - all.min.to_vec2();
    for r in &mut rects {
        *r = r.translate(shift);
    }
    CfgLayout {
        rects,
        size: all.size() + vec2(2.0 * MARGIN, 2.0 * MARGIN),
    }
}

// ----------------------------------------------------------------------------
// Routing

/// One routed edge in drawing coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub from: usize,
    pub to: usize,
    pub kind: CfgEdgeKind,
    pub points: Vec<Pos2>,
}

fn ports(rect: Rect, count: usize, top: bool) -> Vec<Pos2> {
    let (l, r) = if top {
        (rect.left_top(), rect.right_top())
    } else {
        (rect.left_bottom(), rect.right_bottom())
    };
    (0..count)
        .map(|i| {
            let t = (i as f32 + 1.0) / (count as f32 + 1.0);
            let p = l.lerp(r, t);
            pos2(p.x, p.y + if top { -PORT_OFFSET } else { PORT_OFFSET })
        })
        .collect()
}

/// Route every edge. Self-loops become a small loop on the block's right side;
/// all others are routed with A* around the blocks, with a plain fallback path if
/// A* finds none.
pub fn route_edges(data: &CfgData, layout: &CfgLayout) -> Vec<Route> {
    let idx = block_index(data);
    let rects = &layout.rects;

    // Resolve once; unknown ids are skipped (the validator removes them anyway).
    let mut edges: Vec<(usize, usize, CfgEdgeKind)> = Vec::new();
    let mut seen = HashSet::new();
    for (from, to, kind) in &data.edges {
        if let (Some(&a), Some(&b)) = (idx.get(from.as_str()), idx.get(to.as_str())) {
            if seen.insert((a, b, *kind as u8)) {
                edges.push((a, b, *kind));
            }
        }
    }

    // Port slots: outgoing edges ordered by target x, incoming by source x, so
    // lines leaving or entering one block do not cross needlessly.
    let cx = |i: usize| rects[i].center().x;
    let mut out_of: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut into: HashMap<usize, Vec<usize>> = HashMap::new();
    for (e, &(a, b, _)) in edges.iter().enumerate() {
        if a != b {
            out_of.entry(a).or_default().push(e);
            into.entry(b).or_default().push(e);
        }
    }
    for v in out_of.values_mut() {
        v.sort_by(|&x, &y| cx(edges[x].1).total_cmp(&cx(edges[y].1)));
    }
    for v in into.values_mut() {
        v.sort_by(|&x, &y| cx(edges[x].0).total_cmp(&cx(edges[y].0)));
    }
    let slot = |map: &HashMap<usize, Vec<usize>>, block: usize, e: usize, top: bool| {
        let list = &map[&block];
        let pos = list.iter().position(|&x| x == e).unwrap_or(0);
        ports(rects[block], list.len(), top)[pos]
    };

    let scene = Rect::from_min_size(Pos2::ZERO, layout.size);
    let field = CostField::new(scene, rects);

    edges
        .iter()
        .enumerate()
        .map(|(e, &(a, b, kind))| {
            let points = if a == b {
                self_loop(rects[a])
            } else {
                let from = slot(&out_of, a, e, false);
                let to = slot(&into, b, e, true);
                match find_path(&field, from, to) {
                    Some(path) => orthogonal(from, &path, to),
                    None => fallback_path(from, to, rects[a], rects[b]),
                }
            };
            Route {
                from: a,
                to: b,
                kind,
                points,
            }
        })
        .collect()
}

fn self_loop(r: Rect) -> Vec<Pos2> {
    let (y1, y2) = (r.top() + r.height() * 0.3, r.top() + r.height() * 0.7);
    let x = r.right() + 16.0;
    vec![
        pos2(r.right(), y1),
        pos2(x, y1),
        pos2(x, y2),
        pos2(r.right(), y2),
    ]
}

/// Out of the bottom of `a`, into the top of `b`, around the sides if needed.
fn fallback_path(from: Pos2, to: Pos2, a: Rect, b: Rect) -> Vec<Pos2> {
    let down = from.y + 12.0;
    if to.y > from.y + 24.0 {
        let mid = (from.y + to.y) / 2.0;
        simplify(vec![from, pos2(from.x, mid), pos2(to.x, mid), to])
    } else {
        let x = a.right().max(b.right()) + 20.0;
        let up = to.y - 12.0;
        simplify(vec![
            from,
            pos2(from.x, down),
            pos2(x, down),
            pos2(x, up),
            pos2(to.x, up),
            to,
        ])
    }
}

/// Drop points that lie on a straight line between their neighbours.
fn simplify(points: Vec<Pos2>) -> Vec<Pos2> {
    let mut out: Vec<Pos2> = Vec::with_capacity(points.len());
    for p in points {
        if out
            .last()
            .is_some_and(|l| (l.x - p.x).abs() < 0.01 && (l.y - p.y).abs() < 0.01)
        {
            continue;
        }
        while out.len() >= 2 {
            let (a, b) = (out[out.len() - 2], out[out.len() - 1]);
            let same_x = (a.x - b.x).abs() < 0.01 && (b.x - p.x).abs() < 0.01;
            let same_y = (a.y - b.y).abs() < 0.01 && (b.y - p.y).abs() < 0.01;
            if same_x || same_y {
                out.pop();
            } else {
                break;
            }
        }
        out.push(p);
    }
    out
}

/// Snap an A* path (cell centres) onto the exact ports with right-angle corners.
fn orthogonal(from: Pos2, path: &[Pos2], to: Pos2) -> Vec<Pos2> {
    let mut pts = vec![from];
    // The first and last cell centres are the cells the ports fall in; skip them
    // so the line leaves the port straight.
    if path.len() > 2 {
        pts.extend_from_slice(&path[1..path.len() - 1]);
    }
    pts.push(to);
    let mut out = vec![pts[0]];
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a.x - b.x).abs() > 0.01 && (a.y - b.y).abs() > 0.01 {
            out.push(pos2(a.x, b.y));
        }
        out.push(b);
    }
    simplify(out)
}

// A* over a grid, after egui-cfg's `route.rs` (same idea: blocks are walls, their
// surroundings cost extra, turns cost extra so lines stay straight).

type Cell = (usize, usize);

struct CostField {
    origin: Pos2,
    cols: usize,
    rows: usize,
    cost: Vec<f32>,
}

impl CostField {
    fn new(scene: Rect, blocks: &[Rect]) -> Self {
        let cols = ((scene.width() / CELL).ceil() as usize).max(1);
        let rows = ((scene.height() / CELL).ceil() as usize).max(1);
        let mut f = Self {
            origin: scene.min,
            cols,
            rows,
            cost: vec![1.0; cols * rows],
        };
        for r in blocks {
            f.add_block(*r, 5.0);
        }
        f
    }

    fn center(&self, (x, y): Cell) -> Pos2 {
        self.origin + vec2((x as f32 + 0.5) * CELL, (y as f32 + 0.5) * CELL)
    }

    fn cell_of(&self, p: Pos2) -> Cell {
        let rel = p - self.origin;
        let x = ((rel.x / CELL).floor() as isize).clamp(0, self.cols as isize - 1);
        let y = ((rel.y / CELL).floor() as isize).clamp(0, self.rows as isize - 1);
        (x as usize, y as usize)
    }

    fn idx(&self, (x, y): Cell) -> usize {
        y * self.cols + x
    }

    /// A wall inside the block, a falling-off penalty `radius` cells around it.
    fn add_block(&mut self, r: Rect, radius: f32) {
        for y in 0..self.rows {
            for x in 0..self.cols {
                let c = self.center((x, y));
                let i = self.idx((x, y));
                if r.contains(c) {
                    self.cost[i] = f32::MAX;
                    continue;
                }
                let falloff = (CELL * radius - r.distance_to_pos(c)).max(0.0) / (CELL * radius);
                if self.cost[i] != f32::MAX {
                    self.cost[i] += 3.0 * falloff;
                }
            }
        }
    }

    fn neighbours(&self, (x, y): Cell) -> impl Iterator<Item = Cell> {
        let mut v = Vec::with_capacity(4);
        if x + 1 < self.cols {
            v.push((x + 1, y));
        }
        if x > 0 {
            v.push((x - 1, y));
        }
        if y + 1 < self.rows {
            v.push((x, y + 1));
        }
        if y > 0 {
            v.push((x, y - 1));
        }
        v.into_iter()
    }
}

/// Order floats for the heap without `NaN` surprises.
fn key(f: f32) -> u32 {
    let b = f.to_bits();
    if b & 0x8000_0000 == 0 {
        b | 0x8000_0000
    } else {
        !b
    }
}

fn find_path(field: &CostField, begin: Pos2, finish: Pos2) -> Option<Vec<Pos2>> {
    let start = field.cell_of(begin);
    let end = field.cell_of(finish);
    if field.cost[field.idx(end)] == f32::MAX {
        return None;
    }
    let manhattan = |a: Cell, b: Cell| (a.0.abs_diff(b.0) + a.1.abs_diff(b.1)) as f32;

    let mut g_cost: HashMap<Cell, f32> = HashMap::new();
    let mut parent: HashMap<Cell, Cell> = HashMap::new();
    let mut done: HashSet<Cell> = HashSet::new();
    let mut heap: BinaryHeap<(std::cmp::Reverse<u32>, Cell)> = BinaryHeap::new();
    g_cost.insert(start, 0.0);
    heap.push((std::cmp::Reverse(key(manhattan(start, end))), start));

    // A hard cap on expansions: a degenerate field can never hang the UI.
    let mut budget = field.cols * field.rows * 4 + 1000;
    while let Some((_, cur)) = heap.pop() {
        if !done.insert(cur) {
            continue;
        }
        if cur == end {
            let mut path = vec![cur];
            let mut at = cur;
            while let Some(&p) = parent.get(&at) {
                path.push(p);
                at = p;
            }
            path.reverse();
            return Some(path.into_iter().map(|c| field.center(c)).collect());
        }
        budget = budget.checked_sub(1)?;
        let g_here = g_cost[&cur];
        for nb in field.neighbours(cur) {
            let c = field.cost[field.idx(nb)];
            if c == f32::MAX {
                continue;
            }
            let incoming = parent.get(&cur).map(|p| dir(*p, cur));
            let turn = if Some(dir(cur, nb)) != incoming {
                1.0
            } else {
                0.0
            };
            let cand = g_here + c + turn;
            if cand < g_cost.get(&nb).copied().unwrap_or(f32::INFINITY) {
                g_cost.insert(nb, cand);
                parent.insert(nb, cur);
                heap.push((std::cmp::Reverse(key(cand + manhattan(nb, end))), nb));
            }
        }
    }
    None
}

fn dir(a: Cell, b: Cell) -> (i8, i8) {
    (
        (b.0 as isize - a.0 as isize).signum() as i8,
        (b.1 as isize - a.1 as isize).signum() as i8,
    )
}

// ----------------------------------------------------------------------------
// Drawing

struct Style {
    pad: Vec2,
    header_h: f32,
    min_w: f32,
    mono: FontId,
    fill: Color32,
    header_fill: Color32,
    stroke: Stroke,
    select: Stroke,
    edge: Stroke,
    text: Color32,
    rounding: u8,
    accent: Color32,
}

impl Style {
    fn new(ui: &Ui) -> Self {
        let v = ui.visuals();
        Self {
            pad: vec2(10.0, 8.0),
            header_h: ui.spacing().interact_size.y,
            min_w: 140.0,
            mono: FontId::monospace(12.0),
            fill: v.code_bg_color,
            header_fill: v.widgets.inactive.bg_fill,
            stroke: v.widgets.noninteractive.bg_stroke,
            select: v.selection.stroke,
            edge: Stroke::new(1.5, v.widgets.noninteractive.fg_stroke.color),
            text: v.text_color(),
            rounding: v.widgets.noninteractive.corner_radius.nw,
            accent: v.selection.bg_fill,
        }
    }
}

fn edge_color(kind: CfgEdgeKind, base: Color32) -> Color32 {
    match kind {
        CfgEdgeKind::Next => base,
        CfgEdgeKind::True => Color32::from_rgb(0x3c, 0xb0, 0x50),
        CfgEdgeKind::False => Color32::from_rgb(0xd0, 0x4a, 0x4a),
    }
}

fn data_hash(title: &str, data: &CfgData, extra: u32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    title.hash(&mut h);
    data.blocks.hash(&mut h);
    for (a, b, k) in &data.edges {
        a.hash(&mut h);
        b.hash(&mut h);
        (*k as u8).hash(&mut h);
    }
    extra.hash(&mut h);
    h.finish()
}

#[derive(Clone)]
struct Cache {
    layout: CfgLayout,
    routes: Vec<Route>,
}

fn arrow(painter: &egui::Painter, tip: Pos2, from: Pos2, color: Color32) {
    let d = (tip - from).normalized();
    let d = if d.is_finite() { d } else { vec2(0.0, 1.0) };
    let base = tip - d * 7.0;
    let perp = vec2(-d.y, d.x) * 3.5;
    painter.add(Shape::convex_polygon(
        vec![tip, base + perp, base - perp],
        color,
        Stroke::NONE,
    ));
}

/// Draw the graph and handle selection. Returns true when the selection changed.
pub fn show(ui: &mut Ui, title: &str, data: &CfgData, selected: &mut Option<String>) -> bool {
    if data.blocks.is_empty() {
        return false;
    }
    let style = Style::new(ui);

    // Lay each block's text out once per frame: sizes feed the layout, the
    // galleys are what is painted.
    let galleys: Vec<_> = data
        .blocks
        .iter()
        .map(|(id, code)| {
            let mut job = LayoutJob::default();
            job.append(
                &code.join("\n"),
                0.0,
                TextFormat {
                    font_id: style.mono.clone(),
                    color: style.text,
                    ..Default::default()
                },
            );
            let body = ui.fonts_mut(|f| f.layout_job(job));
            let head = ui
                .fonts_mut(|f| f.layout_no_wrap(format!("▶ {id}"), style.mono.clone(), style.text));
            (head, body)
        })
        .collect();
    let sizes: Vec<Vec2> = galleys
        .iter()
        .map(|(head, body)| {
            let w = (body.size().x + 2.0 * style.pad.x)
                .max(head.size().x + 2.0 * style.pad.x)
                .max(style.min_w);
            vec2(w, style.header_h + 2.0 * style.pad.y + body.size().y)
        })
        .collect();

    // Layout and routes depend only on the data and the block sizes.
    let size_sig = sizes.iter().fold(0u32, |a, s| {
        a.wrapping_mul(31)
            .wrapping_add(s.x.to_bits() ^ s.y.to_bits())
    });
    let cache_id = egui::Id::new(("ui_cfg_cache", data_hash(title, data, size_sig)));
    let cache: Arc<Cache> = match ui.data(|d| d.get_temp::<Arc<Cache>>(cache_id)) {
        Some(c) => c,
        None => {
            let layout = compute_layout(data, &sizes);
            let routes = route_edges(data, &layout);
            let c = Arc::new(Cache { layout, routes });
            ui.data_mut(|d| d.insert_temp(cache_id, c.clone()));
            c
        }
    };

    let view_id = ui.id().with(("ui_cfg", data_hash(title, data, 0)));
    let needs_scroll = cache.layout.size.x > ui.available_width();
    let mut changed = false;
    let mut paint = |ui: &mut Ui| {
        changed = paint_graph(ui, view_id, data, &cache, &galleys, &style, selected);
    };
    if needs_scroll {
        egui::ScrollArea::both()
            .id_salt(view_id.with("scroll"))
            .max_height(cache.layout.size.y.min(480.0))
            .show(ui, |ui| paint(ui));
    } else {
        paint(ui);
    }
    changed
}

fn paint_graph(
    ui: &mut Ui,
    view_id: egui::Id,
    data: &CfgData,
    cache: &Cache,
    galleys: &[(Arc<egui::Galley>, Arc<egui::Galley>)],
    style: &Style,
    selected: &mut Option<String>,
) -> bool {
    let (area, _) = ui.allocate_exact_size(cache.layout.size, Sense::hover());
    let painter = ui.painter_at(area);
    let off = area.min.to_vec2();

    // Interaction first, so edges can highlight the selected block's outgoing lines.
    let mut new_sel = selected.clone();
    let mut any_hover = false;
    let mut hovered = vec![false; data.blocks.len()];
    for (i, (id, code)) in data.blocks.iter().enumerate() {
        let rect = cache.layout.rects[i].translate(off);
        let resp = ui.interact(rect, view_id.with(("block", i)), Sense::click());
        resp.widget_info(|| {
            WidgetInfo::labeled(
                WidgetType::Button,
                true,
                format!("{id}: {}", code.join(" / ")),
            )
        });
        hovered[i] = resp.hovered();
        any_hover |= resp.hovered();
        if resp.clicked() {
            new_sel = Some(id.clone());
        }
    }
    // A press that lands on no block clears the selection.
    if ui.input(|i| i.pointer.any_pressed()) && ui.rect_contains_pointer(area) && !any_hover {
        new_sel = None;
    }
    let changed = new_sel != *selected;
    *selected = new_sel;
    let selected_idx = selected
        .as_deref()
        .and_then(|s| data.blocks.iter().position(|(id, _)| id == s));

    // Edges under the blocks.
    for r in &cache.routes {
        let pts: Vec<Pos2> = r.points.iter().map(|p| *p + off).collect();
        if pts.len() < 2 {
            continue;
        }
        let color = edge_color(r.kind, style.edge.color);
        let hot = selected_idx == Some(r.from);
        let width = if hot { 2.5 } else { style.edge.width };
        painter.add(Shape::line(pts.clone(), Stroke::new(width, color)));
        arrow(&painter, pts[pts.len() - 1], pts[pts.len() - 2], color);
        if r.kind != CfgEdgeKind::Next {
            let label = if r.kind == CfgEdgeKind::True {
                "T"
            } else {
                "F"
            };
            painter.text(
                pts[0] + vec2(5.0, 4.0),
                Align2::LEFT_TOP,
                label,
                FontId::monospace(10.0),
                color,
            );
        }
    }

    // Blocks.
    for (i, (head, body)) in galleys.iter().enumerate() {
        let rect = cache.layout.rects[i].translate(off);
        let is_sel = selected_idx == Some(i);
        painter.rect(
            rect,
            CornerRadius::same(style.rounding),
            style.fill,
            Stroke {
                color: style.header_fill,
                ..style.stroke
            },
            StrokeKind::Inside,
        );
        let header = Rect::from_min_max(rect.min, pos2(rect.max.x, rect.min.y + style.header_h));
        painter.rect(
            header,
            CornerRadius {
                nw: style.rounding,
                ne: style.rounding,
                se: 0,
                sw: 0,
            },
            // The entry block (the first) gets the accent colour.
            if i == 0 {
                style.accent
            } else {
                style.header_fill
            },
            Stroke::NONE,
            StrokeKind::Inside,
        );
        painter.galley(
            header.left_center() + vec2(style.pad.x, -head.size().y / 2.0),
            head.clone(),
            style.text,
        );
        painter.galley(
            pos2(rect.min.x + style.pad.x, header.max.y + style.pad.y),
            body.clone(),
            style.text,
        );
        if is_sel || hovered[i] {
            painter.rect(
                rect,
                CornerRadius::same(style.rounding),
                Color32::TRANSPARENT,
                Stroke::new(
                    if is_sel { 3.0 } else { 1.5 },
                    style
                        .select
                        .color
                        .gamma_multiply(if is_sel { 0.9 } else { 0.5 }),
                ),
                StrokeKind::Outside,
            );
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(id: &str, lines: &[&str]) -> (String, Vec<String>) {
        (
            id.to_owned(),
            lines.iter().map(|s| (*s).to_owned()).collect(),
        )
    }

    fn edge(a: &str, b: &str, k: CfgEdgeKind) -> (String, String, CfgEdgeKind) {
        (a.to_owned(), b.to_owned(), k)
    }

    fn sizes(n: usize) -> Vec<Vec2> {
        vec![vec2(140.0, 60.0); n]
    }

    fn diamond() -> CfgData {
        CfgData {
            blocks: vec![
                block("entry", &["if x:"]),
                block("then", &["a()"]),
                block("else", &["b()"]),
                block("exit", &["return"]),
            ],
            edges: vec![
                edge("entry", "then", CfgEdgeKind::True),
                edge("entry", "else", CfgEdgeKind::False),
                edge("then", "exit", CfgEdgeKind::Next),
                edge("else", "exit", CfgEdgeKind::Next),
            ],
        }
    }

    fn assert_sane(layout: &CfgLayout, n: usize) {
        assert_eq!(layout.rects.len(), n);
        for (i, a) in layout.rects.iter().enumerate() {
            assert!(
                a.min.x >= 0.0 && a.min.y >= 0.0,
                "block {i} starts at {a:?}"
            );
            assert!(a.max.x <= layout.size.x && a.max.y <= layout.size.y);
            for b in &layout.rects[i + 1..] {
                assert!(!a.expand(-0.5).intersects(*b), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn diamond_flows_downwards() {
        let l = compute_layout(&diamond(), &sizes(4));
        assert_sane(&l, 4);
        let y = |i: usize| l.rects[i].center().y;
        assert!(y(0) < y(1) && y(0) < y(2), "entry above its branches");
        assert!(y(1) < y(3) && y(2) < y(3), "exit below them");
        assert!((y(1) - y(2)).abs() < 1.0, "the branches share a layer");
    }

    #[test]
    fn a_cycle_a_self_loop_and_a_back_edge_never_panic() {
        let d = CfgData {
            blocks: vec![
                block("entry", &["i = 0"]),
                block("loop", &["i += 1"]),
                block("done", &["return i"]),
            ],
            edges: vec![
                edge("entry", "loop", CfgEdgeKind::Next),
                edge("loop", "loop", CfgEdgeKind::True),
                edge("loop", "entry", CfgEdgeKind::False),
                edge("loop", "done", CfgEdgeKind::Next),
            ],
        };
        let l = compute_layout(&d, &sizes(3));
        assert_sane(&l, 3);
        let routes = route_edges(&d, &l);
        assert_eq!(routes.len(), 4, "every edge is routed, self-loop included");
        for r in &routes {
            assert!(r.points.len() >= 2, "{r:?}");
            assert!(r.points.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        }
        let lp = routes.iter().find(|r| r.from == r.to).expect("self-loop");
        let b = l.rects[1];
        assert!(
            lp.points.iter().all(|p| p.x >= b.right() - 0.01),
            "loop sits right of its block"
        );
    }

    #[test]
    fn a_two_node_cycle_is_laid_out() {
        let d = CfgData {
            blocks: vec![block("a", &["x"]), block("b", &["y"])],
            edges: vec![
                edge("a", "b", CfgEdgeKind::Next),
                edge("b", "a", CfgEdgeKind::Next),
            ],
        };
        let l = compute_layout(&d, &sizes(2));
        assert_sane(&l, 2);
        assert!(
            l.rects[0].center().y < l.rects[1].center().y,
            "the first edge decides the order"
        );
        assert_eq!(route_edges(&d, &l).len(), 2);
    }

    #[test]
    fn disconnected_blocks_sit_side_by_side_without_overlap() {
        let d = CfgData {
            blocks: vec![
                block("a", &["1"]),
                block("b", &["2"]),
                block("c", &["3"]),
                block("d", &["4"]),
            ],
            edges: vec![edge("a", "b", CfgEdgeKind::Next)],
        };
        let l = compute_layout(&d, &sizes(4));
        assert_sane(&l, 4);
        // c and d have no edges at all; every block is still placed.
        assert!(l.rects.iter().all(|r| r.is_positive()));
    }

    #[test]
    fn no_edges_and_single_block_work() {
        let d = CfgData {
            blocks: vec![block("a", &["x"]), block("b", &["y"])],
            edges: vec![],
        };
        assert_sane(&compute_layout(&d, &sizes(2)), 2);
        assert!(route_edges(&d, &compute_layout(&d, &sizes(2))).is_empty());
        let empty = CfgData {
            blocks: vec![],
            edges: vec![],
        };
        assert!(compute_layout(&empty, &[]).rects.is_empty());
    }

    #[test]
    fn unknown_and_duplicate_edges_are_ignored() {
        let mut d = diamond();
        d.edges.push(edge("entry", "ghost", CfgEdgeKind::Next));
        d.edges.push(edge("entry", "then", CfgEdgeKind::True));
        let l = compute_layout(&d, &sizes(4));
        assert_eq!(route_edges(&d, &l).len(), 4);
    }

    #[test]
    fn break_cycles_leaves_a_dag() {
        let e = break_cycles(3, &[(0, 1), (1, 2), (2, 0)]);
        // Kahn's algorithm: a DAG can be fully consumed.
        let mut indeg = [0usize; 3];
        for &(_, b) in &e {
            indeg[b] += 1;
        }
        let mut q: Vec<usize> = (0..3).filter(|&i| indeg[i] == 0).collect();
        let mut seen = 0;
        while let Some(u) = q.pop() {
            seen += 1;
            for &(a, b) in &e {
                if a == u {
                    indeg[b] -= 1;
                    if indeg[b] == 0 {
                        q.push(b);
                    }
                }
            }
        }
        assert_eq!(seen, 3, "{e:?} still has a cycle");
        assert_eq!(e.len(), 3, "no edge is lost, one is reversed");
    }

    #[test]
    fn routes_are_axis_aligned_and_avoid_blocks() {
        let d = diamond();
        let l = compute_layout(&d, &sizes(4));
        let routes = route_edges(&d, &l);
        assert_eq!(routes.len(), 4);
        for r in &routes {
            for w in r.points.windows(2) {
                assert!(
                    (w[0].x - w[1].x).abs() < 0.02 || (w[0].y - w[1].y).abs() < 0.02,
                    "diagonal segment in {r:?}"
                );
            }
            // No segment midpoint is inside a block.
            for w in r.points.windows(2) {
                let mid = w[0].lerp(w[1], 0.5);
                assert!(
                    l.rects.iter().all(|b| !b.shrink(1.0).contains(mid)),
                    "{r:?} crosses a block"
                );
            }
        }
        // Ports: leaves from a block's bottom, enters the next one's top.
        let first = &routes[0];
        assert!(first.points[0].y > l.rects[first.from].bottom());
        assert!(first.points.last().unwrap().y < l.rects[first.to].top());
    }

    #[test]
    fn a_back_edge_routes_around_instead_of_through() {
        let d = CfgData {
            blocks: vec![
                block("top", &["a"]),
                block("mid", &["b"]),
                block("bot", &["c"]),
            ],
            edges: vec![
                edge("top", "mid", CfgEdgeKind::Next),
                edge("mid", "bot", CfgEdgeKind::Next),
                edge("bot", "top", CfgEdgeKind::False),
            ],
        };
        let l = compute_layout(&d, &sizes(3));
        let back = route_edges(&d, &l)
            .into_iter()
            .find(|r| r.from == 2 && r.to == 0)
            .unwrap();
        for w in back.points.windows(2) {
            let mid = w[0].lerp(w[1], 0.5);
            assert!(
                l.rects.iter().all(|b| !b.shrink(1.0).contains(mid)),
                "{back:?}"
            );
        }
        assert!(
            back.points.len() >= 4,
            "it has to go out and around: {back:?}"
        );
    }

    #[test]
    fn astar_returns_none_for_a_walled_goal_and_never_hangs() {
        let scene = Rect::from_min_size(Pos2::ZERO, vec2(120.0, 120.0));
        let wall = Rect::from_min_size(pos2(40.0, 40.0), vec2(40.0, 40.0));
        let f = CostField::new(scene, &[wall]);
        assert!(find_path(&f, pos2(5.0, 5.0), wall.center()).is_none());
        let p = find_path(&f, pos2(5.0, 60.0), pos2(115.0, 60.0)).expect("goes around the wall");
        assert!(p.iter().all(|q| !wall.contains(*q)));
    }

    #[test]
    fn simplify_removes_collinear_points() {
        let s = simplify(vec![
            pos2(0.0, 0.0),
            pos2(0.0, 5.0),
            pos2(0.0, 9.0),
            pos2(4.0, 9.0),
        ]);
        assert_eq!(s, vec![pos2(0.0, 0.0), pos2(0.0, 9.0), pos2(4.0, 9.0)]);
    }

    #[test]
    fn edge_colours_follow_the_kind() {
        let grey = Color32::GRAY;
        assert_eq!(edge_color(CfgEdgeKind::Next, grey), grey);
        let (t, f) = (
            edge_color(CfgEdgeKind::True, grey),
            edge_color(CfgEdgeKind::False, grey),
        );
        assert!(
            t.g() > t.r() && f.r() > f.g(),
            "true is green, false is red"
        );
    }

    #[test]
    fn eight_blocks_fourteen_edges_stay_fast_and_sane() {
        let blocks: Vec<_> = (0..8)
            .map(|i| block(&format!("b{i}"), &["x", "y"]))
            .collect();
        let mut edges = Vec::new();
        for i in 0..7 {
            edges.push(edge(
                &format!("b{i}"),
                &format!("b{}", i + 1),
                CfgEdgeKind::Next,
            ));
        }
        for (a, b) in [(0, 3), (1, 5), (2, 6), (6, 1), (7, 0), (4, 4), (5, 2)] {
            edges.push(edge(&format!("b{a}"), &format!("b{b}"), CfgEdgeKind::True));
        }
        let d = CfgData { blocks, edges };
        let t = std::time::Instant::now();
        let l = compute_layout(&d, &sizes(8));
        assert_sane(&l, 8);
        let routes = route_edges(&d, &l);
        assert_eq!(routes.len(), 14);
        assert!(
            t.elapsed().as_secs() < 5,
            "layout + routing took {:?}",
            t.elapsed()
        );
    }
}
