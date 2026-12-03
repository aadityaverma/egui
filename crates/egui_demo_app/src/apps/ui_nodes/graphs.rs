//! Graph-like visualisations: node-link graphs (`egui_graphs`), control-flow
//! graphs (a port of `egui-cfg`, see [`super::cfg_view`]) and bubble packing
//! (see [`super::bubbles`]).
//!
//! **This file is the interface between `render.rs` and the graph renderers.**
//! Inputs are plain data (no `model::Node`) so this module has no dependency on
//! the validator or the renderer.

use super::{bubbles, cfg_view};
use egui::{Ui, pos2, vec2};
use egui_graphs::{
    FruchtermanReingold, FruchtermanReingoldState, Graph, GraphView, Layout, LayoutForceDirected,
    LayoutHierarchical, LayoutRandom, LayoutState, LayoutStateHierarchical, LayoutStateRandom,
    SettingsInteraction, SettingsNavigation, SettingsStyle,
};
use petgraph::{
    Directed, EdgeType, Undirected,
    stable_graph::{DefaultIx, NodeIndex, StableGraph},
};
use std::hash::{Hash, Hasher};

/// How a `graph` node is laid out. `Force`, `Tree` and `Random` come from
/// `egui_graphs`' layouts; `Grid` and `Circle` are fixed positions computed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphLayoutKind {
    Force,
    Tree,
    Grid,
    Circle,
    Random,
}

/// Kind of edge in a control-flow graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfgEdgeKind {
    Next,
    True,
    False,
}

/// A validated `graph` node's data: (id, label) nodes and (from, to, label) edges.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphData {
    pub directed: bool,
    pub layout: GraphLayoutKind,
    pub nodes: Vec<(String, String)>,
    pub edges: Vec<(String, String, String)>,
}

/// A validated `cfg` node's data: (id, code lines) blocks, first is the entry.
#[derive(Clone, Debug, PartialEq)]
pub struct CfgData {
    pub blocks: Vec<(String, Vec<String>)>,
    pub edges: Vec<(String, String, CfgEdgeKind)>,
}

// ------------------------------------------------------------------ fixed layouts

/// Deterministic node positions for `n` nodes, in graph units.
///
/// `Grid` is a square-ish grid; every other kind (including the force, tree and
/// random layouts, which then move the nodes themselves) starts from points on a
/// circle, so the first frame is already readable and identical every run.
pub fn fixed_positions(layout: GraphLayoutKind, n: usize) -> Vec<(f32, f32)> {
    const GRID_STEP: f32 = 80.0;
    match layout {
        GraphLayoutKind::Grid => {
            let cols = (n as f32).sqrt().ceil().max(1.0) as usize;
            (0..n)
                .map(|i| ((i % cols) as f32 * GRID_STEP, (i / cols) as f32 * GRID_STEP))
                .collect()
        }
        _ => {
            // Keep neighbours at least ~50 units apart however many nodes there are.
            let radius = (n as f32 * 50.0 / std::f32::consts::TAU).max(80.0);
            (0..n)
                .map(|i| {
                    let a = -std::f32::consts::FRAC_PI_2
                        + std::f32::consts::TAU * i as f32 / n.max(1) as f32;
                    (radius * a.cos(), radius * a.sin())
                })
                .collect()
        }
    }
}

/// A layout that never moves anything: `Grid` and `Circle` positions are set when
/// the graph is built and must stay put (the node can still be dragged by hand).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct FixedState;

impl LayoutState for FixedState {}

#[derive(Default)]
struct FixedLayout;

impl Layout<FixedState> for FixedLayout {
    fn from_state(_: FixedState) -> impl Layout<FixedState> {
        FixedLayout
    }

    fn next<N, E, Ty, Ix, Dn, De>(&mut self, _: &mut Graph<N, E, Ty, Ix, Dn, De>, _: &egui::Ui)
    where
        N: Clone,
        E: Clone,
        Ty: EdgeType,
        Ix: petgraph::stable_graph::IndexType,
        Dn: egui_graphs::DisplayNode<N, E, Ty, Ix>,
        De: egui_graphs::DisplayEdge<N, E, Ty, Ix, Dn>,
    {
    }

    fn state(&self) -> FixedState {
        FixedState
    }
}

// ------------------------------------------------------------------ graph view state

/// The `egui_graphs` graph, in whichever edge type the data asked for.
#[doc(hidden)]
pub enum Built {
    Directed(Graph<(), (), Directed>),
    Undirected(Graph<(), (), Undirected>),
}

/// Live state of a `graph`: built lazily on first draw, and what the user selected.
///
/// `NodeState` derives `Clone + Debug + PartialEq`, so those are implemented by
/// hand: cloning drops the internal graph (it is rebuilt on the next draw), and
/// equality compares only the selection.
#[derive(Default)]
pub struct GraphViewState {
    pub selected: Option<String>,
    // The fields below are internal bookkeeping. They are `pub` only so callers
    // can write `GraphViewState { selected, ..Default::default() }`, which needs
    // every field to be visible.
    /// The built graph (`None` until the first draw, and after a clone).
    #[doc(hidden)]
    pub built: Option<Built>,
    /// Hash of the data the graph was built from; a change forces a rebuild.
    #[doc(hidden)]
    pub key: u64,
    /// Node ids in graph-index order, to turn a selected index back into an id.
    #[doc(hidden)]
    pub ids: Vec<String>,
    /// Visible draws since the last (re)build or resize; only these count toward fitting.
    #[doc(hidden)]
    pub frames: u32,
    /// Width of the area at the last visible draw; a change re-arms fit-to-screen.
    #[doc(hidden)]
    pub width: f32,
    /// The id `egui_graphs` keeps this view's metadata under (empty until drawn).
    #[doc(hidden)]
    pub view_id: String,
    /// Screen rect reserved for the graph, and the clip rect it was judged against,
    /// at the last `show_graph` call (also recorded while off-screen).
    #[doc(hidden)]
    pub area: Option<egui::Rect>,
    #[doc(hidden)]
    pub clip: Option<egui::Rect>,
}

impl GraphViewState {
    /// How many nodes the built graph has (0 until the first draw).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn built_nodes(&self) -> usize {
        match &self.built {
            Some(Built::Directed(g)) => g.node_count(),
            Some(Built::Undirected(g)) => g.node_count(),
            None => 0,
        }
    }

    /// Positions of the built graph's nodes, in input order.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn built_positions(&self) -> Vec<(f32, f32)> {
        fn read<Ty: EdgeType>(g: &Graph<(), (), Ty>, n: usize) -> Vec<(f32, f32)> {
            (0..n)
                .filter_map(|i| g.node(NodeIndex::<DefaultIx>::new(i)))
                .map(|node| (node.location().x, node.location().y))
                .collect()
        }
        match &self.built {
            Some(Built::Directed(g)) => read(g, g.node_count()),
            Some(Built::Undirected(g)) => read(g, g.node_count()),
            None => Vec::new(),
        }
    }
}

impl Clone for GraphViewState {
    fn clone(&self) -> Self {
        Self {
            selected: self.selected.clone(),
            ..Default::default()
        }
    }
}

impl std::fmt::Debug for GraphViewState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphViewState")
            .field("selected", &self.selected)
            .finish()
    }
}

impl PartialEq for GraphViewState {
    fn eq(&self, other: &Self) -> bool {
        self.selected == other.selected
    }
}

/// Live state of a `cfg`: the selected block id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CfgViewState {
    pub selected: Option<String>,
}

// ------------------------------------------------------------------ show_graph

const GRAPH_HEIGHT: f32 = 300.0;
/// Frames during which the view keeps fitting the graph to the area. Long enough
/// for a force layout to settle, after which pan and zoom are the user's.
const FIT_FRAMES_SIMULATED: u32 = 90;
const FIT_FRAMES_STATIC: u32 = 6;

fn data_key(data: &GraphData) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.directed.hash(&mut h);
    (data.layout as u8).hash(&mut h);
    data.nodes.hash(&mut h);
    data.edges.hash(&mut h);
    h.finish()
}

fn build_graph<Ty: EdgeType>(data: &GraphData) -> Graph<(), (), Ty> {
    let mut g: Graph<(), (), Ty> = Graph::new(StableGraph::default());
    let pos = fixed_positions(data.layout, data.nodes.len());
    let mut index = std::collections::HashMap::new();
    for ((id, label), (x, y)) in data.nodes.iter().zip(pos) {
        let n = g.add_node_with_label_and_location((), label.clone(), pos2(x, y));
        index.insert(id.as_str(), n);
    }
    for (from, to, label) in &data.edges {
        if let (Some(&a), Some(&b)) = (index.get(from.as_str()), index.get(to.as_str())) {
            g.add_edge_with_label(a, b, (), label.clone());
        }
    }
    g
}

/// Draw one `egui_graphs` view with a concrete edge type and layout.
fn draw<Ty: EdgeType, S: LayoutState, L: Layout<S>>(
    ui: &mut Ui,
    g: &mut Graph<(), (), Ty>,
    id: &str,
    fit: bool,
    size: egui::Vec2,
) -> Option<usize> {
    let interaction = SettingsInteraction::new()
        .with_dragging_enabled(true)
        .with_node_clicking_enabled(true)
        .with_node_selection_enabled(true);
    let navigation = SettingsNavigation::new()
        .with_fit_to_screen_enabled(fit)
        .with_zoom_and_pan_enabled(true);
    let style = SettingsStyle::new().with_labels_always(true);

    ui.allocate_ui(size, |ui| {
        ui.set_min_size(size);
        ui.set_max_size(size);
        let mut view = GraphView::<(), (), Ty, DefaultIx, _, _, S, L>::new(g)
            .with_id(Some(id.to_owned()))
            .with_interactions(&interaction)
            .with_navigations(&navigation)
            .with_styles(&style);
        ui.add(&mut view);
    });
    g.selected_nodes().first().map(|n| n.index())
}

/// Reset the layout and metadata `egui_graphs` keeps in egui memory under `id`.
/// Its layout state is persisted, so after a reload the same id would otherwise
/// come back marked "already laid out" while the graph is a fresh one.
fn reset_view(ui: &mut Ui, layout: GraphLayoutKind, id: &str) {
    let id = Some(id.to_owned());
    match layout {
        GraphLayoutKind::Force => egui_graphs::reset::<FruchtermanReingoldState>(ui, id),
        GraphLayoutKind::Tree => egui_graphs::reset::<LayoutStateHierarchical>(ui, id),
        GraphLayoutKind::Random => egui_graphs::reset::<LayoutStateRandom>(ui, id),
        GraphLayoutKind::Grid | GraphLayoutKind::Circle => egui_graphs::reset::<FixedState>(ui, id),
    }
}

/// Turn the graph's selected index back into a node id and store it.
/// Returns true when the stored selection changed.
fn sync_selection(state: &mut GraphViewState, selected_index: Option<usize>) -> bool {
    let now = selected_index.and_then(|i| state.ids.get(i).cloned());
    if now == state.selected {
        return false;
    }
    state.selected = now;
    true
}

/// Share of `area` that lies inside `clip`, 0.0 to 1.0.
pub fn visible_fraction(area: egui::Rect, clip: egui::Rect) -> f32 {
    let total = area.width() * area.height();
    if total <= 0.0 || !area.intersects(clip) {
        return 0.0;
    }
    let i = area.intersect(clip);
    (i.width() * i.height() / total).clamp(0.0, 1.0)
}

/// Whether this frame counts toward the fit window.
///
/// Fitting against a partly clipped area (the graph straddling the edge of a
/// scroll area) wastes the window before the user sees the result, so frames count
/// only once the graph is nearly all in view. A graph bigger than the viewport can
/// never get there, so for it half is enough.
pub fn counts_toward_fit(fraction: f32, area: egui::Rect, clip: egui::Rect) -> bool {
    let can_be_whole = clip.width() >= area.width() * 0.9 && clip.height() >= area.height() * 0.9;
    fraction >= if can_be_whole { 0.9 } else { 0.5 }
}

/// Draw a node-link graph. Returns true when the user changed the selection.
pub fn show_graph(ui: &mut Ui, title: &str, data: &GraphData, state: &mut GraphViewState) -> bool {
    // Title row: the same strong label as ever, plus a button that re-arms the fit
    // for when the user has zoomed or panned away.
    let mut refit = false;
    ui.horizontal(|ui| {
        ui.strong(title);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Fit view")
                .on_hover_text("Re-fit the graph to its area")
                .clicked()
            {
                refit = true;
            }
        });
    });
    if refit {
        state.frames = 0;
    }

    let width = ui.available_width().clamp(120.0, 900.0);
    let size = vec2(width, GRAPH_HEIGHT);

    // A graph entirely clipped out of view (below the fold of a ScrollArea) is
    // neither built nor drawn. Space is still reserved so the page layout does not
    // change.
    let area = egui::Rect::from_min_size(ui.cursor().min, size);
    let clip = ui.clip_rect();
    state.area = Some(area);
    state.clip = Some(clip);
    let fraction = if ui.is_visible() {
        visible_fraction(area, clip)
    } else {
        0.0
    };
    if fraction <= 0.0 {
        ui.allocate_space(size);
        return false;
    }

    // One id per graph, stable across frames and reloads, distinct per position in
    // the UI so two identical graphs on a page keep separate pan, zoom and layout.
    let key = data_key(data);
    let view_id = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ui.id().value().hash(&mut h);
        title.hash(&mut h);
        key.hash(&mut h);
        format!("ui_graph_{:016x}", h.finish())
    };

    if state.built.is_none() || state.key != key {
        reset_view(ui, data.layout, &view_id);
        state.built = Some(if data.directed {
            Built::Directed(build_graph(data))
        } else {
            Built::Undirected(build_graph(data))
        });
        state.key = key;
        state.ids = data.nodes.iter().map(|(id, _)| id.clone()).collect();
        state.frames = 0;
    }
    state.view_id.clone_from(&view_id);
    // A different width (the window was resized) means a different fit.
    if (state.width - width).abs() > 1.0 {
        state.width = width;
        state.frames = 0;
    }

    let fit_frames = match data.layout {
        GraphLayoutKind::Force | GraphLayoutKind::Random => FIT_FRAMES_SIMULATED,
        _ => FIT_FRAMES_STATIC,
    };
    // Keep fitting every frame until the window has been *seen*: frames only count
    // while the graph is (nearly) fully in view.
    let fit = state.frames < fit_frames;
    if counts_toward_fit(fraction, area, clip) {
        state.frames = state.frames.saturating_add(1);
    }

    let selected = match (&mut state.built, data.layout) {
        (Some(Built::Directed(g)), l) => draw_layout(ui, g, l, &view_id, fit, size),
        (Some(Built::Undirected(g)), l) => draw_layout(ui, g, l, &view_id, fit, size),
        (None, _) => None,
    };
    sync_selection(state, selected)
}

fn draw_layout<Ty: EdgeType>(
    ui: &mut Ui,
    g: &mut Graph<(), (), Ty>,
    layout: GraphLayoutKind,
    id: &str,
    fit: bool,
    size: egui::Vec2,
) -> Option<usize> {
    match layout {
        GraphLayoutKind::Force => {
            draw::<Ty, FruchtermanReingoldState, LayoutForceDirected<FruchtermanReingold>>(
                ui, g, id, fit, size,
            )
        }
        GraphLayoutKind::Tree => {
            draw::<Ty, LayoutStateHierarchical, LayoutHierarchical>(ui, g, id, fit, size)
        }
        GraphLayoutKind::Random => {
            draw::<Ty, LayoutStateRandom, LayoutRandom>(ui, g, id, fit, size)
        }
        GraphLayoutKind::Grid | GraphLayoutKind::Circle => {
            draw::<Ty, FixedState, FixedLayout>(ui, g, id, fit, size)
        }
    }
}

// ------------------------------------------------------------------ cfg, bubbles

/// Draw a control-flow graph. Returns true when the user changed the selection.
pub fn show_cfg(ui: &mut Ui, title: &str, data: &CfgData, state: &mut CfgViewState) -> bool {
    ui.strong(title);
    cfg_view::show(ui, title, data, &mut state.selected)
}

/// Draw circle-packed bubbles: (label, value, group). Area is proportional to value.
pub fn show_bubbles(ui: &mut Ui, title: &str, items: &[(String, f64, String)]) {
    ui.strong(title);
    bubbles::draw(ui, items);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_positions_are_square_ish_and_deterministic() {
        let p = fixed_positions(GraphLayoutKind::Grid, 9);
        assert_eq!(p.len(), 9);
        assert_eq!(p[0], (0.0, 0.0));
        assert_eq!(p[2], (160.0, 0.0), "three columns for nine nodes");
        assert_eq!(p[3], (0.0, 80.0));
        assert_eq!(p[8], (160.0, 160.0));
        assert_eq!(p, fixed_positions(GraphLayoutKind::Grid, 9));
        // Seven nodes: ceil(sqrt(7)) = 3 columns, last row has one node.
        assert_eq!(fixed_positions(GraphLayoutKind::Grid, 7)[6], (0.0, 160.0));
    }

    #[test]
    fn circle_positions_are_equidistant_from_the_centre() {
        for n in [1usize, 2, 3, 8, 20] {
            let p = fixed_positions(GraphLayoutKind::Circle, n);
            assert_eq!(p.len(), n);
            let r0 = (p[0].0.powi(2) + p[0].1.powi(2)).sqrt();
            for (x, y) in &p {
                assert!(((x * x + y * y).sqrt() - r0).abs() < 1e-3);
            }
            if n > 1 {
                // Neighbours are far enough apart to keep node circles apart.
                let d = ((p[0].0 - p[1].0).powi(2) + (p[0].1 - p[1].1).powi(2)).sqrt();
                assert!(d >= 49.0 || n == 2, "n={n}: neighbours only {d} apart");
            }
        }
        // The first node sits at the top, so a tree-like reading starts there.
        let p = fixed_positions(GraphLayoutKind::Circle, 4);
        assert!(p[0].0.abs() < 1e-3 && p[0].1 < 0.0);
    }

    #[test]
    fn force_tree_and_random_start_from_the_circle() {
        let c = fixed_positions(GraphLayoutKind::Circle, 5);
        for l in [
            GraphLayoutKind::Force,
            GraphLayoutKind::Tree,
            GraphLayoutKind::Random,
        ] {
            assert_eq!(fixed_positions(l, 5), c);
        }
        assert!(fixed_positions(GraphLayoutKind::Force, 0).is_empty());
    }

    #[test]
    fn selection_sync_maps_index_to_id_and_reports_change_once() {
        let mut s = GraphViewState {
            ids: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        assert!(
            !sync_selection(&mut s, None),
            "nothing selected, nothing changed"
        );
        assert!(sync_selection(&mut s, Some(1)));
        assert_eq!(s.selected.as_deref(), Some("b"));
        assert!(
            !sync_selection(&mut s, Some(1)),
            "same selection is not a change"
        );
        assert!(sync_selection(&mut s, None), "deselecting is a change");
        assert_eq!(s.selected, None);
        assert!(
            !sync_selection(&mut s, Some(9)),
            "an unknown index selects nothing"
        );
    }

    #[test]
    fn state_clone_keeps_selection_and_drops_the_graph() {
        let mut s = GraphViewState {
            selected: Some("a".into()),
            ids: vec!["a".into()],
            ..Default::default()
        };
        s.built = Some(Built::Directed(build_graph(&sample(
            GraphLayoutKind::Circle,
            true,
        ))));
        let c = s.clone();
        assert_eq!(c.selected.as_deref(), Some("a"));
        assert_eq!(c.built_nodes(), 0, "the graph is rebuilt on the next draw");
        assert_eq!(c, s, "equality is selection only");
    }

    pub(super) fn sample(layout: GraphLayoutKind, directed: bool) -> GraphData {
        GraphData {
            directed,
            layout,
            nodes: vec![
                ("a".into(), "Alpha".into()),
                ("b".into(), "Beta".into()),
                ("c".into(), "Gamma".into()),
            ],
            edges: vec![
                ("a".into(), "b".into(), "0.5".into()),
                ("b".into(), "c".into(), String::new()),
                ("c".into(), "c".into(), "self".into()),
                ("c".into(), "a".into(), String::new()),
            ],
        }
    }

    #[test]
    fn building_keeps_every_node_edge_and_label() {
        let g = build_graph::<Directed>(&sample(GraphLayoutKind::Grid, true));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 4, "the self-loop is kept");
        assert_eq!(
            g.node(NodeIndex::<DefaultIx>::new(0)).unwrap().label(),
            "Alpha"
        );
        let u = build_graph::<Undirected>(&sample(GraphLayoutKind::Grid, false));
        assert_eq!(u.node_count(), 3);
        assert!(!u.is_directed());
    }

    #[test]
    fn visible_fraction_is_the_clipped_share_of_the_area() {
        let area = egui::Rect::from_min_size(pos2(0.0, 100.0), vec2(200.0, 300.0));
        let at = |y0: f32, y1: f32| egui::Rect::from_min_max(pos2(0.0, y0), pos2(200.0, y1));
        assert_eq!(visible_fraction(area, at(0.0, 250.0)), 0.5);
        assert_eq!(visible_fraction(area, at(0.0, 400.0)), 1.0);
        assert_eq!(visible_fraction(area, at(0.0, 700.0)), 1.0);
        assert_eq!(visible_fraction(area, at(500.0, 900.0)), 0.0, "disjoint");
        assert_eq!(
            visible_fraction(area, at(0.0, 100.0)),
            0.0,
            "touching is not visible"
        );
        let empty = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 0.0));
        assert_eq!(visible_fraction(empty, at(0.0, 400.0)), 0.0);
    }

    #[test]
    fn fitting_waits_for_a_nearly_whole_graph() {
        let area = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 300.0));
        let tall_viewport = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 600.0));
        assert!(
            !counts_toward_fit(0.5, area, tall_viewport),
            "half in view is not enough"
        );
        assert!(!counts_toward_fit(0.89, area, tall_viewport));
        assert!(counts_toward_fit(0.9, area, tall_viewport));
        assert!(counts_toward_fit(1.0, area, tall_viewport));
        // A viewport shorter than the graph can never show 90%, so 50% counts.
        let short = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 200.0));
        assert!(!counts_toward_fit(0.4, area, short));
        assert!(counts_toward_fit(0.5, area, short));
        assert!(counts_toward_fit(0.66, area, short));
    }

    #[test]
    fn data_key_changes_with_content() {
        let a = sample(GraphLayoutKind::Force, true);
        let mut b = a.clone();
        assert_eq!(data_key(&a), data_key(&b));
        b.edges.pop();
        assert_ne!(data_key(&a), data_key(&b));
        let mut c = a.clone();
        c.layout = GraphLayoutKind::Tree;
        assert_ne!(data_key(&a), data_key(&c));
    }
}

/// Render tests: `egui_graphs` and the bubbles paint with the painter, which
/// leaves no text for kittest to query, so these assert on what the widgets
/// expose instead: the built graph's node count and positions, returned bubble
/// geometry, and the accessibility labels the cfg blocks carry. Titles are real
/// labels and are queried directly.
#[cfg(test)]
mod render_tests {
    use super::tests::sample;
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    const FRAMES: usize = 12;

    fn render_graph(data: GraphData) -> (Harness<'static, (GraphData, GraphViewState)>, bool) {
        let state = (data, GraphViewState::default());
        let mut h = Harness::builder()
            .with_size(vec2(600.0, 420.0))
            .build_ui_state(
                |ui, (data, st): &mut (GraphData, GraphViewState)| {
                    show_graph(ui, "Services", data, st);
                },
                state,
            );
        // The graph repaints every frame, so run a fixed number of frames.
        for _ in 0..FRAMES {
            h.step();
        }
        let ok = h.state().1.built_nodes() > 0;
        (h, ok)
    }

    #[test]
    fn every_layout_renders_both_directed_and_undirected() {
        for layout in [
            GraphLayoutKind::Force,
            GraphLayoutKind::Tree,
            GraphLayoutKind::Grid,
            GraphLayoutKind::Circle,
            GraphLayoutKind::Random,
        ] {
            for directed in [true, false] {
                let (h, built) = render_graph(sample(layout, directed));
                assert!(built, "{layout:?}/{directed}: nothing was built");
                // The title is an ordinary label.
                h.get_by_label("Services");
                let st = &h.state().1;
                assert_eq!(st.built_nodes(), 3, "{layout:?}/{directed}");
                let p = st.built_positions();
                assert_eq!(p.len(), 3);
                assert!(
                    p.iter().all(|(x, y)| x.is_finite() && y.is_finite()),
                    "{layout:?}/{directed}: {p:?}"
                );
            }
        }
    }

    #[test]
    fn grid_and_circle_keep_their_deterministic_positions() {
        for layout in [GraphLayoutKind::Grid, GraphLayoutKind::Circle] {
            let (h, _) = render_graph(sample(layout, true));
            let want = fixed_positions(layout, 3);
            let got = h.state().1.built_positions();
            for (g, w) in got.iter().zip(&want) {
                assert!(
                    (g.0 - w.0).abs() < 1e-3 && (g.1 - w.1).abs() < 1e-3,
                    "{layout:?}: {got:?} vs {want:?}"
                );
            }
        }
    }

    #[test]
    fn the_tree_layout_puts_children_below_their_parent() {
        let data = GraphData {
            directed: true,
            layout: GraphLayoutKind::Tree,
            nodes: ["root", "left", "right"]
                .iter()
                .map(|n| ((*n).to_owned(), (*n).to_owned()))
                .collect(),
            edges: vec![
                ("root".into(), "left".into(), String::new()),
                ("root".into(), "right".into(), String::new()),
            ],
        };
        let (h, _) = render_graph(data);
        let p = h.state().1.built_positions();
        assert!(p[0].1 < p[1].1 && p[0].1 < p[2].1, "{p:?}");
        assert!(
            (p[1].1 - p[2].1).abs() < 1e-3,
            "siblings share a level: {p:?}"
        );
        assert!(
            (p[1].0 - p[2].0).abs() > 1.0,
            "siblings do not overlap: {p:?}"
        );
    }

    #[test]
    fn the_force_layout_spreads_nodes_out() {
        let (h, _) = render_graph(sample(GraphLayoutKind::Force, true));
        let p = h.state().1.built_positions();
        let d = |a: (f32, f32), b: (f32, f32)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        assert!(d(p[0], p[1]) > 1.0 && d(p[1], p[2]) > 1.0, "{p:?}");
    }

    #[test]
    fn a_data_change_rebuilds_the_graph() {
        let (mut h, _) = render_graph(sample(GraphLayoutKind::Circle, true));
        assert_eq!(h.state().1.built_nodes(), 3);
        h.state_mut().0.nodes.push(("d".into(), "Delta".into()));
        for _ in 0..4 {
            h.step();
        }
        assert_eq!(h.state().1.built_nodes(), 4);
    }

    #[test]
    fn two_graphs_on_one_page_get_separate_views() {
        // Same data twice: their egui_graphs ids must still differ, or they would
        // share pan, zoom and layout state.
        let ids = Rc::new(RefCell::new(Vec::new()));
        let ids2 = ids.clone();
        let mut h = Harness::builder()
            .with_size(vec2(600.0, 800.0))
            .build_ui(move |ui| {
                let data = sample(GraphLayoutKind::Circle, true);
                for n in 0..2 {
                    let mut st = GraphViewState::default();
                    ui.push_id(n, |ui| {
                        show_graph(ui, "Same", &data, &mut st);
                        ids2.borrow_mut().push(ui.id());
                    });
                }
            });
        h.step();
        let ids = ids.borrow();
        assert!(ids.len() >= 2 && ids[0] != ids[1], "{ids:?}");
    }

    #[test]
    fn cfg_blocks_are_labelled_clickable_and_report_selection() {
        use super::CfgEdgeKind as K;
        let data = CfgData {
            blocks: vec![
                (
                    "entry".into(),
                    vec!["items = load(cart)".into(), "if not items:".into()],
                ),
                ("empty".into(), vec!["return error".into()]),
                ("loop".into(), vec!["total += item.price".into()]),
            ],
            edges: vec![
                ("entry".into(), "empty".into(), K::True),
                ("entry".into(), "loop".into(), K::False),
                ("loop".into(), "loop".into(), K::Next),
            ],
        };
        let mut h = Harness::builder()
            .with_size(vec2(700.0, 500.0))
            .build_ui_state(
                |ui, (d, s): &mut (CfgData, CfgViewState)| {
                    show_cfg(ui, "validate_cart()", d, s);
                },
                (data, CfgViewState::default()),
            );
        h.step();
        h.get_by_label("validate_cart()");
        // Each block exposes "id: code lines" so its code is findable.
        h.get_by_label_contains("items = load(cart)");
        h.get_by_label_contains("return error");
        h.get_by_label_contains("loop: total += item.price").click();
        h.step();
        h.step();
        assert_eq!(h.state().1.selected.as_deref(), Some("loop"));
        h.get_by_label_contains("empty: return error").click();
        h.step();
        h.step();
        assert_eq!(h.state().1.selected.as_deref(), Some("empty"));
    }

    #[test]
    fn a_wide_cfg_is_scrollable_and_never_panics() {
        // Eight blocks side by side are wider than a 300 px window.
        let blocks: Vec<_> = (0..8)
            .map(|i| {
                (
                    format!("b{i}"),
                    vec![format!("statement number {i} is long")],
                )
            })
            .collect();
        let data = CfgData {
            blocks,
            edges: vec![],
        };
        let mut h = Harness::builder()
            .with_size(vec2(300.0, 400.0))
            .build_ui_state(
                |ui, (d, s): &mut (CfgData, CfgViewState)| {
                    show_cfg(ui, "wide", d, s);
                },
                (data, CfgViewState::default()),
            );
        h.step();
        h.get_by_label("wide");
        h.get_by_label_contains("b0: statement number 0");
    }

    #[test]
    fn bubbles_render_inside_their_area_with_text_only_where_it_fits() {
        let drawn = Rc::new(RefCell::new(Vec::new()));
        let out = drawn.clone();
        let items: Vec<(String, f64, String)> = vec![
            ("Web".into(), 55.0, "frontend".into()),
            ("Cart".into(), 25.0, "backend".into()),
            ("Payments".into(), 20.0, "backend".into()),
            ("Tiny".into(), 0.5, String::new()),
        ];
        let mut h = Harness::builder()
            .with_size(vec2(500.0, 400.0))
            .build_ui(move |ui| {
                show_bubbles(ui, "Traffic share", &items);
                *out.borrow_mut() = super::bubbles::draw(ui, &items);
            });
        h.step();
        h.get_by_label("Traffic share");
        let d = drawn.borrow();
        assert_eq!(d.len(), 4);
        assert_eq!(d[0].label, "Web");
        assert!(d[0].radius > d[1].radius && d[1].radius > d[3].radius);
        assert!(
            d[0].text_inside,
            "the biggest bubble has room for its label"
        );
        assert!(
            !d[3].text_inside,
            "a tiny bubble must not draw an unreadable label"
        );
        for (i, a) in d.iter().enumerate() {
            for b in &d[i + 1..] {
                assert!(
                    (a.center - b.center).length() >= a.radius + b.radius - 0.5,
                    "{a:?} {b:?}"
                );
            }
        }
    }

    #[test]
    fn empty_bubbles_and_graphs_do_not_panic() {
        let mut h = Harness::builder()
            .with_size(vec2(400.0, 300.0))
            .build_ui(|ui| {
                show_bubbles(ui, "none", &[]);
                let mut st = CfgViewState::default();
                show_cfg(
                    ui,
                    "empty cfg",
                    &CfgData {
                        blocks: vec![],
                        edges: vec![],
                    },
                    &mut st,
                );
            });
        h.step();
        h.get_by_label("none");
    }

    // --------------------------------------------------------------- scrolling

    type Page<T> = (T, f32);

    /// A tall page: `spacer` points of nothing, then the content, in a scroll area
    /// whose offset the test controls.
    fn tall_page<T: 'static>(
        state: T,
        height: f32,
        content: impl Fn(&mut Ui, &mut T) + 'static,
    ) -> Harness<'static, Page<T>> {
        Harness::builder()
            .with_size(vec2(600.0, height))
            .build_ui_state(
                move |ui, (st, offset): &mut Page<T>| {
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .vertical_scroll_offset(*offset)
                        .show(ui, |ui| {
                            ui.add_space(2000.0);
                            content(ui, st);
                            ui.add_space(800.0);
                        });
                },
                (state, 0.0),
            )
    }

    /// Where the nodes landed, relative to the graph's own rect, using the same
    /// metadata `egui_graphs` draws with.
    fn local_node_positions(ui: &Ui, st: &GraphViewState) -> Vec<egui::Pos2> {
        let meta = egui_graphs::MetadataFrame::new(Some(st.view_id.clone())).load(ui);
        st.built_positions()
            .into_iter()
            .map(|(x, y)| meta.canvas_to_screen_pos(pos2(x, y)))
            .collect()
    }

    type Landed = (GraphViewState, Vec<egui::Pos2>);

    /// (graph top, viewport top) in screen y at scroll offset 0; call after a step.
    fn anchors(h: &Harness<'static, Page<Landed>>) -> (f32, f32) {
        let st = &h.state().0.0;
        (st.area.expect("area").min.y, st.clip.expect("clip").min.y)
    }

    /// The scroll offset that puts the graph's top `top` points below the viewport top.
    fn offset_for(a: (f32, f32), top: f32) -> f32 {
        a.0 - (a.1 + top)
    }

    fn assert_fitted(layout: GraphLayoutKind, h: &Harness<'static, Page<Landed>>) {
        let (st, landed) = &h.state().0;
        assert_eq!(st.built_nodes(), 3, "{layout:?}");
        assert_eq!(landed.len(), 3);
        let (w, hgt) = (st.width, GRAPH_HEIGHT);
        for p in landed {
            assert!(
                p.x > -1.0 && p.x < w + 1.0 && p.y > -1.0 && p.y < hgt + 1.0,
                "{layout:?}: node at {p:?} is outside the {w}x{hgt} graph area: {landed:?}"
            );
        }
        let spread = landed.iter().fold(0.0_f32, |m, a| {
            landed.iter().fold(m, |m, b| m.max((*a - *b).length()))
        });
        assert!(spread > 40.0, "{layout:?}: nodes collapsed ({landed:?})");
    }

    fn graph_page(layout: GraphLayoutKind) -> Harness<'static, Page<Landed>> {
        tall_page::<Landed>(
            (GraphViewState::default(), Vec::new()),
            400.0,
            move |ui, (st, landed)| {
                let data = sample(layout, true);
                show_graph(ui, "Far away", &data, st);
                *landed = local_node_positions(ui, st);
            },
        )
    }

    #[test]
    fn a_graph_below_the_fold_is_not_built_and_burns_no_fit_frames() {
        for layout in [GraphLayoutKind::Circle, GraphLayoutKind::Force] {
            let mut h = graph_page(layout);
            for _ in 0..30 {
                h.step();
            }
            let st = &h.state().0.0;
            assert_eq!(
                st.built_nodes(),
                0,
                "{layout:?}: built while clipped out of view"
            );
            assert_eq!(st.frames, 0, "{layout:?}: fit frames ticked while hidden");
        }
    }

    #[test]
    fn a_graph_scrolled_into_view_is_fitted_into_its_rect() {
        for layout in [
            GraphLayoutKind::Circle,
            GraphLayoutKind::Grid,
            GraphLayoutKind::Tree,
            GraphLayoutKind::Force,
            GraphLayoutKind::Random,
        ] {
            let mut h = graph_page(layout);
            // Many frames with the graph off-screen: this is what used to expire the fit.
            for _ in 0..30 {
                h.step();
            }
            let a = anchors(&h);
            h.state_mut().1 = offset_for(a, 40.0);
            for _ in 0..14 {
                h.step();
            }
            assert!(h.state().0.0.frames > 0);
            assert_fitted(layout, &h);
        }
    }

    #[test]
    fn a_graph_half_clipped_at_the_edge_is_fitted_once_fully_scrolled_in() {
        for layout in [
            GraphLayoutKind::Circle,
            GraphLayoutKind::Grid,
            GraphLayoutKind::Force,
        ] {
            let mut h = graph_page(layout);
            h.step();
            let a = anchors(&h);
            // Viewport is 400 high: put the graph's top 250 below the viewport top so
            // only its upper half (150 of 300) is inside it.
            h.state_mut().1 = offset_for(a, 250.0);
            for _ in 0..40 {
                h.step();
            }
            let st = &h.state().0.0;
            assert_eq!(
                st.built_nodes(),
                3,
                "{layout:?}: a partly visible graph is still drawn"
            );
            assert_eq!(
                st.frames, 0,
                "{layout:?}: fit frames were spent while only half the graph was in view"
            );
            // Now scroll it fully in: the fit window runs now, against the whole area.
            h.state_mut().1 = offset_for(a, 40.0);
            for _ in 0..14 {
                h.step();
            }
            assert!(h.state().0.0.frames > 0, "{layout:?}");
            assert_fitted(layout, &h);
        }
    }

    #[test]
    fn a_graph_taller_than_the_viewport_fits_once_half_visible() {
        // A 200-high window cannot show a 300-high graph: 90% is unreachable.
        let mut h = Harness::builder()
            .with_size(vec2(600.0, 200.0))
            .build_ui_state(
                |ui, (st, offset, anchor): &mut (GraphViewState, f32, (f32, f32))| {
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .vertical_scroll_offset(*offset)
                        .show(ui, |ui| {
                            ui.add_space(2000.0);
                            show_graph(ui, "Tall", &sample(GraphLayoutKind::Circle, true), st);
                            ui.add_space(800.0);
                        });
                    if *offset == 0.0 {
                        *anchor = (
                            st.area.map_or(0.0, |r| r.min.y),
                            st.clip.map_or(0.0, |r| r.min.y),
                        );
                    }
                },
                (GraphViewState::default(), 0.0, (0.0, 0.0)),
            );
        h.step();
        let (a0, vt) = h.state().2;
        // 40 points of the graph in view: 13%, well under half.
        h.state_mut().1 = a0 - (vt + 160.0);
        for _ in 0..20 {
            h.step();
        }
        assert_eq!(h.state().0.frames, 0, "13% visible must not count");
        // 170 points in view: 57%, over half but never 90%.
        h.state_mut().1 = a0 - (vt + 30.0);
        for _ in 0..10 {
            h.step();
        }
        assert!(
            h.state().0.frames >= FIT_FRAMES_STATIC,
            "{}",
            h.state().0.frames
        );
    }

    #[test]
    fn the_fit_view_button_re_arms_the_fit_after_the_user_moves_things() {
        let mut h = graph_page(GraphLayoutKind::Circle);
        h.step();
        let a = anchors(&h);
        h.state_mut().1 = offset_for(a, 50.0);
        for _ in 0..14 {
            h.step();
        }
        assert_fitted(GraphLayoutKind::Circle, &h);
        // Simulate zooming/panning far away: the fit window has expired and the
        // nodes are moved far off.
        h.state_mut().0.0.frames = 999;
        if let Some(Built::Directed(g)) = &mut h.state_mut().0.0.built {
            for i in 0..3 {
                g.node_mut(NodeIndex::<DefaultIx>::new(i))
                    .expect("node")
                    .set_location(pos2(9000.0 + 40.0 * i as f32, 9000.0));
            }
        }
        for _ in 0..6 {
            h.step();
        }
        let off = h.state().0.1.clone();
        assert!(
            off.iter().all(|p| p.x > 600.0 || p.y > 300.0),
            "setup failed: {off:?}"
        );
        assert!(
            h.state().0.0.frames >= 999,
            "the fit must stay expired until asked"
        );

        h.get_by_label("Fit view").click();
        for _ in 0..8 {
            h.step();
        }
        assert!(h.state().0.0.frames < 999, "the button re-armed the fit");
        assert_fitted(GraphLayoutKind::Circle, &h);
    }

    #[test]
    fn the_title_stays_a_plain_label_and_the_button_has_its_own() {
        let (h, _) = render_graph(sample(GraphLayoutKind::Circle, true));
        h.get_by_label("Services");
        h.get_by_label("Fit view");
    }

    #[test]
    fn a_resized_window_re_arms_the_fit() {
        let mut h = graph_page(GraphLayoutKind::Circle);
        h.step();
        let a = anchors(&h);
        h.state_mut().1 = offset_for(a, 40.0);
        for _ in 0..20 {
            h.step();
        }
        let frames_before = h.state().0.0.frames;
        assert!(frames_before >= FIT_FRAMES_STATIC);
        h.set_size(vec2(450.0, 400.0));
        h.step();
        h.step();
        let st = &h.state().0.0;
        assert!(
            st.frames < frames_before,
            "fit was not re-armed by the resize ({} -> {})",
            frames_before,
            st.frames
        );
        let landed = &h.state().0.1;
        assert!(
            landed.iter().all(|p| p.x > -1.0 && p.x < st.width + 1.0),
            "{landed:?} vs {}",
            st.width
        );
    }

    fn cfg_data() -> CfgData {
        CfgData {
            blocks: vec![
                (
                    "entry".into(),
                    vec!["items = load(cart)".into(), "if not items:".into()],
                ),
                ("empty".into(), vec!["return error".into()]),
                ("loop".into(), vec!["total += item.price".into()]),
            ],
            edges: vec![
                ("entry".into(), "empty".into(), CfgEdgeKind::True),
                ("entry".into(), "loop".into(), CfgEdgeKind::False),
                ("loop".into(), "loop".into(), CfgEdgeKind::Next),
            ],
        }
    }

    #[test]
    fn a_cfg_scrolled_into_view_renders_and_is_clickable() {
        let mut h = tall_page::<(CfgData, CfgViewState)>(
            (cfg_data(), CfgViewState::default()),
            500.0,
            |ui, (d, s)| {
                show_cfg(ui, "Far cfg", d, s);
            },
        );
        for _ in 0..30 {
            h.step();
        }
        h.state_mut().1 = 1900.0;
        for _ in 0..4 {
            h.step();
        }
        h.get_by_label("Far cfg");
        h.get_by_label_contains("empty: return error").click();
        h.step();
        h.step();
        assert_eq!(h.state().0.1.selected.as_deref(), Some("empty"));
    }

    #[test]
    fn bubbles_scrolled_into_view_are_drawn_where_they_belong() {
        let drawn = Rc::new(RefCell::new(Vec::new()));
        let out = drawn.clone();
        let items: Vec<(String, f64, String)> = vec![
            ("Web".into(), 55.0, String::new()),
            ("Cart".into(), 25.0, String::new()),
        ];
        let mut h = tall_page::<()>((), 400.0, move |ui, _| {
            *out.borrow_mut() = super::bubbles::draw(ui, &items);
        });
        for _ in 0..10 {
            h.step();
        }
        h.state_mut().1 = 1900.0;
        for _ in 0..3 {
            h.step();
        }
        // Bubbles keep no frame counter: geometry is recomputed from the rect
        // every frame, so they are inside their area however long they were hidden.
        let d = drawn.borrow();
        assert_eq!(d.len(), 2);
        let first = d[0].center;
        assert!(d.iter().all(|b| (b.center - first).length() < 400.0));
    }

    #[test]
    fn the_cfg_layout_runs_once_per_data_change_not_every_frame() {
        use super::super::cfg_view::LAYOUT_CALLS;
        LAYOUT_CALLS.with(|c| c.set(0));
        let mut h = Harness::builder()
            .with_size(vec2(700.0, 500.0))
            .build_ui_state(
                |ui, (d, s): &mut (CfgData, CfgViewState)| {
                    show_cfg(ui, "cached", d, s);
                },
                (cfg_data(), CfgViewState::default()),
            );
        for _ in 0..8 {
            h.step();
        }
        assert_eq!(
            LAYOUT_CALLS.with(std::cell::Cell::get),
            1,
            "layout reran on a later frame"
        );
        // Selecting a block repaints but must not re-lay-out.
        h.get_by_label_contains("loop: total").click();
        for _ in 0..3 {
            h.step();
        }
        assert_eq!(LAYOUT_CALLS.with(std::cell::Cell::get), 1);
        // New data does.
        h.state_mut()
            .0
            .blocks
            .push(("tail".into(), vec!["x".into()]));
        h.step();
        assert_eq!(LAYOUT_CALLS.with(std::cell::Cell::get), 2);
    }
}
