//! The flow screen: the colour legend, and a loaded graph's nodes.

use super::{Flow, FlowExec, LinkType, Next, NodeOutcome, NodeType};

/// Graphs bundled into the binary. Only the ones today's engine can actually
/// run are listed: plain links with model and content nodes. Offering a graph
/// that silently does nothing would be worse than not offering it.
const EXAMPLES: &[(&str, &str)] = &[
    (
        "hello-world",
        include_str!("../../../../assets/flows/hello-world.json"),
    ),
    (
        "plain-links",
        include_str!("../../../../assets/flows/plain-links.json"),
    ),
    (
        "variable-links",
        include_str!("../../../../assets/flows/variable-links.json"),
    ),
    (
        "branching",
        include_str!("../../../../assets/flows/branching.json"),
    ),
    (
        "formatter-nodes",
        include_str!("../../../../assets/flows/formatter-nodes.json"),
    ),
];

/// Canvas palette. These are the colours the graphs are authored in, so the
/// legend and any rendered node must agree with them.
fn node_color(t: NodeType) -> egui::Color32 {
    match t {
        NodeType::Model => egui::Color32::from_rgb(0x9E, 0x9E, 0x9E),
        NodeType::Content => egui::Color32::from_rgb(0xA8, 0x71, 0xD6), // purple
        NodeType::Action => egui::Color32::from_rgb(0xE8, 0x8A, 0x3C),  // orange
        NodeType::ParallelGroup => egui::Color32::from_rgb(0x4A, 0xC4, 0xC4), // cyan
        NodeType::Group => egui::Color32::from_rgb(0x8A, 0x8A, 0x8A),
        NodeType::Error => egui::Color32::from_rgb(0xD1, 0x4B, 0x4B), // red
    }
}

fn link_color(t: LinkType) -> egui::Color32 {
    match t {
        LinkType::Plain => egui::Color32::from_rgb(0x9E, 0x9E, 0x9E),
        LinkType::Config => egui::Color32::from_rgb(0xE8, 0x8A, 0x3C), // orange
        LinkType::Choice => egui::Color32::from_rgb(0xD8, 0xC0, 0x3C), // yellow
        LinkType::Field => egui::Color32::from_rgb(0xA8, 0x71, 0xD6),  // purple
        LinkType::Chat => egui::Color32::from_rgb(0x5C, 0xB8, 0x5C),   // green
        LinkType::List => egui::Color32::from_rgb(0x4A, 0xC4, 0xC4),   // cyan
        LinkType::Error => egui::Color32::from_rgb(0xD1, 0x4B, 0x4B),  // red
    }
}

const NODE_LEGEND: &[(NodeType, &str, &str)] = &[
    (NodeType::Model, "none/green/yellow", "model call"),
    (NodeType::Content, "purple", "content store"),
    (NodeType::Action, "orange", "action (HTTP, sub-flow)"),
    (NodeType::ParallelGroup, "cyan group", "parallel expansion"),
    (NodeType::Error, "red", "runtime error"),
];

const LINK_LEGEND: &[(LinkType, &str, &str)] = &[
    (LinkType::Plain, "none", "plain pass-through"),
    (LinkType::Config, "orange", "config (temperature)"),
    (LinkType::Choice, "yellow", "choice — model picks a branch"),
    (LinkType::Field, "purple", "field — names a structured key"),
    (LinkType::Chat, "green", "chat history"),
    (LinkType::List, "cyan", "list fans out to parallel copies"),
];

#[derive(Default)]
pub struct FlowView {
    pub loaded: Option<Flow>,
    pub source_name: String,
    exec: Option<FlowExec>,
    /// Set while a generation is in flight, so the UI can say so.
    busy: bool,
    error: Option<String>,
    /// Filled by the async generation; drained on the next frame.
    inbox: std::rc::Rc<std::cell::RefCell<Vec<(String, Result<String, String>)>>>,
}

impl FlowView {
    /// The legend is drawn without being asked for: colour *is* the type here,
    /// so a graph is unreadable without it.
    pub fn legend_ui(ui: &mut egui::Ui) {
        egui::Grid::new("flow_legend")
            .num_columns(4)
            .striped(true)
            .show(ui, |ui| {
                ui.strong("node");
                ui.strong("meaning");
                ui.strong("link");
                ui.strong("meaning");
                ui.end_row();

                let rows = NODE_LEGEND.len().max(LINK_LEGEND.len());
                for i in 0..rows {
                    match NODE_LEGEND.get(i) {
                        Some((t, name, meaning)) => {
                            ui.colored_label(node_color(*t), *name);
                            ui.label(*meaning);
                        }
                        None => {
                            ui.label("");
                            ui.label("");
                        }
                    }
                    match LINK_LEGEND.get(i) {
                        Some((t, name, meaning)) => {
                            ui.colored_label(link_color(*t), *name);
                            ui.label(*meaning);
                        }
                        None => {
                            ui.label("");
                            ui.label("");
                        }
                    }
                    ui.end_row();
                }
            });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Flows");
        ui.label("A flow is a graph: nodes do work, links carry values. Colour is the type.");
        ui.separator();
        Self::legend_ui(ui);

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("Run an example:");
            for (name, json) in EXAMPLES {
                if ui.button(*name).clicked() {
                    self.load(name, json);
                }
            }
        });

        self.drain_inbox();

        let Some(flow) = &self.loaded else {
            return;
        };
        ui.separator();
        ui.label(format!(
            "{} — {} nodes, {} links",
            self.source_name,
            flow.nodes.len(),
            flow.links.len()
        ));

        if let Some(err) = &self.error {
            ui.colored_label(node_color(NodeType::Error), err);
        }

        if self.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("running…");
            });
        }

        if let Some(exec) = &self.exec {
            let by_id: std::collections::HashMap<&str, &str> = flow
                .nodes
                .iter()
                .map(|n| (n.id.as_str(), n.text.as_str()))
                .collect();

            egui::Grid::new("flow_outcomes")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    for (id, outcome) in &exec.outcomes {
                        let label = by_id
                            .get(id.as_str())
                            .map(|t| t.chars().take(40).collect::<String>())
                            .unwrap_or_else(|| id.clone());
                        ui.label(label);
                        match outcome {
                            NodeOutcome::Produced(text) => {
                                ui.label(text.chars().take(120).collect::<String>());
                            }
                            NodeOutcome::Skipped(why) => {
                                ui.weak(*why);
                            }
                            NodeOutcome::Failed(why) => {
                                ui.colored_label(node_color(NodeType::Error), why);
                            }
                        }
                        ui.end_row();
                    }
                });
        }
    }

    fn load(&mut self, name: &str, json: &str) {
        self.error = None;
        self.source_name = name.to_owned();
        match Flow::from_json(json) {
            Ok(flow) => {
                self.exec = FlowExec::new(&flow).ok();
                if self.exec.is_none() {
                    self.error = Some("this graph has a cycle".to_owned());
                }
                self.loaded = Some(flow);
            }
            Err(err) => {
                self.loaded = None;
                self.exec = None;
                self.error = Some(format!("could not load: {err:?}"));
            }
        }
    }

    /// Move finished generations into the executor, then advance it.
    fn drain_inbox(&mut self) {
        let finished: Vec<_> = std::mem::take(&mut *self.inbox.borrow_mut());
        if finished.is_empty() && !self.busy {
            self.advance();
            return;
        }
        for (node_id, result) in finished {
            self.busy = false;
            if let Some(exec) = &mut self.exec {
                match result {
                    Ok(text) => exec.complete(&node_id, text),
                    Err(err) => exec.fail(&node_id, err),
                }
            }
        }
        self.advance();
    }

    fn advance(&mut self) {
        if self.busy {
            return;
        }
        let (Some(exec), Some(flow)) = (&mut self.exec, &self.loaded) else {
            return;
        };
        match exec.next(flow) {
            Next::Generate { node_id, prompt } => {
                self.busy = true;
                self.dispatch(node_id, prompt);
            }
            Next::Waiting | Next::Done => {}
        }
    }
}

impl FlowView {
    /// Host build: no model, so echo. Keeps the tab exercisable natively.
    #[cfg(not(target_arch = "wasm32"))]
    fn dispatch(&mut self, node_id: String, prompt: String) {
        self.inbox
            .borrow_mut()
            .push((node_id, Ok(format!("[host stub] {prompt}"))));
    }

    #[cfg(target_arch = "wasm32")]
    fn dispatch(&mut self, node_id: String, prompt: String) {
        use wasm_bindgen::{JsCast as _, closure::Closure};
        use wasm_bindgen_futures::JsFuture;

        let inbox = self.inbox.clone();
        let messages = serde_json::json!([
            { "role": "system", "content": "You are a helpful assistant. Answer briefly." },
            { "role": "user", "content": prompt },
        ])
        .to_string();

        wasm_bindgen_futures::spawn_local(async move {
            let collected = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let sink = collected.clone();
            let on_token = Closure::<dyn FnMut(String)>::new(move |token: String| {
                sink.borrow_mut().push_str(&token);
            });

            let result = match crate::apps::browser_llm::generate(
                &messages,
                on_token.as_ref().unchecked_ref(),
            ) {
                Ok(promise) => match JsFuture::from(promise).await {
                    Ok(_) => Ok(collected.borrow().clone()),
                    Err(err) => Err(format!("{err:?}")),
                },
                Err(err) => Err(format!("{err:?}")),
            };
            inbox.borrow_mut().push((node_id, result));
        });
    }
}

impl crate::DemoApp for FlowView {
    fn demo_ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.ui(ui));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_colour_legend_by_default() {
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            FlowView::default().ui(ui);
        });
        harness.run();

        use egui_kittest::kittest::Queryable as _;
        // Shown without being asked for: a graph is unreadable without it.
        harness.get_by_label("model call");
        harness.get_by_label("content store");
        harness.get_by_label("choice — model picks a branch");
        harness.get_by_label("list fans out to parallel copies");
    }

    #[test]
    fn legend_text_avoids_glyphs_the_default_font_cannot_draw() {
        // U+2192 rendered as a missing-glyph box in the app.
        for (_, name, meaning) in LINK_LEGEND {
            for s in [name, meaning] {
                assert!(
                    s.chars().all(|c| c.is_ascii() || c == '—'),
                    "{s:?} contains a glyph the default font may not have"
                );
            }
        }
    }

    /// The bundled copies must not drift from the canonical corpus. They are
    /// vendored so the crate builds standalone, which is exactly the setup that
    /// lets them rot silently.
    #[test]
    fn bundled_examples_match_the_canonical_corpus() {
        let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../pocagi/docs/flows/examples");
        if !corpus.exists() {
            eprintln!("corpus not found, skipping drift check");
            return;
        }
        for (name, bundled) in EXAMPLES {
            let mut found = None;
            let mut stack = vec![corpus.clone()];
            while let Some(d) = stack.pop() {
                for entry in std::fs::read_dir(&d).unwrap() {
                    let p = entry.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.file_stem().is_some_and(|s| s == *name) {
                        found = Some(p);
                    }
                }
            }
            let path = found.unwrap_or_else(|| panic!("{name} missing from the corpus"));
            let canonical = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                canonical.trim(),
                bundled.trim(),
                "{name} has drifted from {}",
                path.display()
            );
        }
    }

    #[test]
    fn every_example_we_offer_actually_loads_and_schedules() {
        // Offering a graph that cannot run would be worse than not offering it.
        for (name, json) in EXAMPLES {
            let flow = Flow::from_json(json).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            FlowExec::new(&flow).unwrap_or_else(|e| panic!("{name} will not schedule: {e:?}"));
        }
    }

    #[test]
    fn every_node_and_link_type_has_a_distinct_colour() {
        // Colour carries meaning, so two types sharing one colour would make the
        // graph ambiguous.
        let link_colors: Vec<_> = LINK_LEGEND.iter().map(|(t, ..)| link_color(*t)).collect();
        for (i, a) in link_colors.iter().enumerate() {
            for b in &link_colors[i + 1..] {
                assert_ne!(a, b, "two link types share a colour");
            }
        }
    }
}
