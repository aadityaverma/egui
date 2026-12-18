//! Stepwise flow execution.
//!
//! `run_flow` is synchronous, which suits tests but not a browser: inference
//! there is a promise that settles frames later. This drives the same schedule
//! one node at a time, so the caller can dispatch an async generation and feed
//! the result back when it arrives.
//!
//! The stepping is pure -- no egui, no wasm -- so the state machine is tested on
//! the host and the browser glue stays thin.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

use std::collections::HashMap;

use super::{Flow, FlowError, NodeOutcome, NodeType, Schedule, loop_count, render_template};

/// What the driver should do next.
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    /// Send this prompt to the model, then call `complete`.
    Generate {
        node_id: String,
        prompt: String,
    },
    /// Nothing to do until the in-flight generation completes.
    Waiting,
    Done,
}

pub struct FlowExec {
    schedule: Schedule,
    outputs: HashMap<String, String>,
    pub outcomes: Vec<(String, NodeOutcome)>,
    inflight: Option<String>,
    /// Inputs of the in-flight node, kept so a loop iteration can re-render its
    /// prompt without re-running the schedule.
    pending_inputs: HashMap<String, Vec<(String, String)>>,
    /// node id -> (current iteration, total) for nodes inside a loop group.
    loops: HashMap<String, (usize, usize)>,
}

impl FlowExec {
    pub fn new(flow: &Flow) -> Result<Self, FlowError> {
        // Group membership is geometric, so loop counts are resolved up front
        // by asking which nodes each labelled group encloses.
        let mut loops = HashMap::new();
        for group in flow
            .nodes
            .iter()
            .filter(|n| matches!(n.node_type, NodeType::Group))
        {
            let Some(total) = loop_count(group.label.as_deref()) else {
                continue;
            };
            if total <= 1 {
                continue;
            }
            for member in flow.members_of(&group.id) {
                // Innermost group wins: a nested loop resets per outer pass, so
                // the tighter count is the one that governs this node.
                let entry = loops.entry(member.id.clone()).or_insert((0, total));
                if total < entry.1 {
                    *entry = (0, total);
                }
            }
        }

        Ok(Self {
            schedule: Schedule::new(flow)?,
            outputs: HashMap::new(),
            outcomes: Vec::new(),
            inflight: None,
            pending_inputs: HashMap::new(),
            loops,
        })
    }

    pub fn outputs(&self) -> &HashMap<String, String> {
        &self.outputs
    }

    /// Advance until something needs the model, or the flow is finished.
    ///
    /// Nodes that need no model -- content, and the kinds this engine skips --
    /// are resolved inline, so the driver only ever handles generation.
    pub fn next(&mut self, flow: &Flow) -> Next {
        if self.inflight.is_some() {
            return Next::Waiting;
        }

        let by_id: HashMap<&str, &super::FlowNode> =
            flow.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        // A looping node is re-dispatched until it has run its full count,
        // before the schedule moves on.
        let owing: Option<String> = self
            .pending_inputs
            .keys()
            .find(|id| self.loop_pending(id))
            .cloned();
        if let Some(node_id) = owing {
            if let Some(node) = by_id.get(node_id.as_str()) {
                let iteration = self.loops.get(&node_id).map(|(i, _)| *i);
                let inputs = self
                    .pending_inputs
                    .get(&node_id)
                    .cloned()
                    .unwrap_or_default();
                let prompt = render_template(&node.text, &inputs, iteration);
                self.inflight = Some(node_id.clone());
                return Next::Generate { node_id, prompt };
            }
        }

        loop {
            let Some(step) = self.schedule.next(&self.outputs) else {
                return Next::Done;
            };
            let Some(node) = by_id.get(step.node_id.as_str()) else {
                continue;
            };

            match node.node_type {
                NodeType::Model => {
                    let iteration = self.loops.get(&step.node_id).map(|(i, _)| *i);
                    let prompt = render_template(&node.text, &step.inputs, iteration);
                    self.inflight = Some(step.node_id.clone());
                    self.pending_inputs
                        .insert(step.node_id.clone(), step.inputs.clone());
                    return Next::Generate {
                        node_id: step.node_id,
                        prompt,
                    };
                }
                NodeType::Content => {
                    let joined = step
                        .inputs
                        .iter()
                        .map(|(_, v)| v.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.record(step.node_id, NodeOutcome::Produced(joined));
                }
                NodeType::Action => self.record(
                    step.node_id,
                    NodeOutcome::Skipped("action nodes need HTTP, which is CORS-bound"),
                ),
                NodeType::Group | NodeType::ParallelGroup => self.record(
                    step.node_id,
                    NodeOutcome::Skipped("groups are not scheduled yet"),
                ),
                NodeType::Error => self.record(
                    step.node_id,
                    NodeOutcome::Skipped("error nodes are produced at run time"),
                ),
            }
        }
    }

    /// Feed back the result of the generation `next` asked for.
    pub fn complete(&mut self, node_id: &str, text: String) {
        if self.inflight.as_deref() == Some(node_id) {
            self.inflight = None;
        }

        // A node inside a loop group runs once per iteration. Only the last
        // response is published downstream, which is what the examples describe.
        if let Some((current, total)) = self.loops.get_mut(node_id) {
            *current += 1;
            if *current < *total {
                self.outcomes
                    .push((node_id.to_owned(), NodeOutcome::Produced(text)));
                return;
            }
        }
        self.pending_inputs.remove(node_id);
        self.record(node_id.to_owned(), NodeOutcome::Produced(text));
    }

    /// True while `node_id` still owes the loop another pass.
    fn loop_pending(&self, node_id: &str) -> bool {
        self.loops
            .get(node_id)
            .is_some_and(|(current, total)| current < total)
    }

    /// A generation that failed still has to unblock its downstream nodes, or
    /// the flow stalls forever on one bad reply.
    pub fn fail(&mut self, node_id: &str, reason: String) {
        if self.inflight.as_deref() == Some(node_id) {
            self.inflight = None;
        }
        self.outputs.insert(node_id.to_owned(), String::new());
        self.outcomes
            .push((node_id.to_owned(), NodeOutcome::Failed(reason)));
    }

    fn record(&mut self, node_id: String, outcome: NodeOutcome) {
        let value = match &outcome {
            NodeOutcome::Produced(t) => t.clone(),
            // Skipped and failed nodes still publish an empty output so the
            // schedule can move past them.
            _ => String::new(),
        };
        self.outputs.insert(node_id.clone(), value);
        self.outcomes.push((node_id, outcome));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Flow {
        Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"Hello world!","nodeType":"model"},
                   {"id":"b","type":"text","text":"","nodeType":"content"}],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","linkType":"plain"}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn asks_for_a_generation_then_finishes_once_fed_back() {
        let f = hello();
        let mut ex = FlowExec::new(&f).unwrap();

        let Next::Generate { node_id, prompt } = ex.next(&f) else {
            panic!("expected a generation request");
        };
        assert_eq!(node_id, "a");
        assert_eq!(prompt, "Hello world!");

        // Nothing else may start while one generation is in flight.
        assert_eq!(ex.next(&f), Next::Waiting);

        ex.complete("a", "<hi>".to_owned());
        assert_eq!(ex.next(&f), Next::Done);
        assert_eq!(ex.outputs()["b"], "<hi>", "the content node received it");
    }

    #[test]
    fn content_nodes_resolve_without_asking_the_driver() {
        let f = hello();
        let mut ex = FlowExec::new(&f).unwrap();
        ex.next(&f);
        ex.complete("a", "x".to_owned());
        // The content node is handled inline, so the next call is already Done.
        assert_eq!(ex.next(&f), Next::Done);
    }

    #[test]
    fn a_failed_generation_does_not_stall_the_flow() {
        let f = hello();
        let mut ex = FlowExec::new(&f).unwrap();
        ex.next(&f);
        ex.fail("a", "model exploded".to_owned());
        assert_eq!(ex.next(&f), Next::Done, "downstream still runs");
        assert!(
            ex.outcomes
                .iter()
                .any(|(_, o)| matches!(o, NodeOutcome::Failed(_)))
        );
    }

    fn looped() -> Flow {
        // A group labelled "3" enclosing one model node, feeding a content node
        // that sits outside the group.
        Flow::from_json(
            r#"{
          "nodes":[
            {"id":"g","type":"group","label":"3","nodeType":"group","x":0,"y":0,"width":100,"height":100},
            {"id":"a","type":"text","text":"pass {{#}}","nodeType":"model","x":10,"y":10,"width":20,"height":20},
            {"id":"b","type":"text","text":"","nodeType":"content","x":300,"y":300,"width":20,"height":20}
          ],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","linkType":"plain"}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_node_in_a_loop_group_runs_once_per_iteration() {
        let f = looped();
        let mut ex = FlowExec::new(&f).unwrap();
        let mut prompts = Vec::new();

        for _ in 0..3 {
            let Next::Generate { node_id, prompt } = ex.next(&f) else {
                panic!("expected another iteration");
            };
            prompts.push(prompt);
            ex.complete(&node_id, "ok".to_owned());
        }

        assert_eq!(
            prompts,
            vec!["pass 0", "pass 1", "pass 2"],
            "the loop index is bound to each pass"
        );
        assert_eq!(ex.next(&f), Next::Done);
    }

    #[test]
    fn only_the_last_response_leaves_the_loop() {
        let f = looped();
        let mut ex = FlowExec::new(&f).unwrap();
        for i in 0..3 {
            let Next::Generate { node_id, .. } = ex.next(&f) else {
                panic!("expected iteration {i}");
            };
            ex.complete(&node_id, format!("reply {i}"));
        }
        ex.next(&f);
        assert_eq!(
            ex.outputs()["b"],
            "reply 2",
            "downstream sees only the final pass"
        );
    }

    #[test]
    fn a_group_with_a_name_instead_of_a_count_does_not_loop() {
        let f = Flow::from_json(
            r#"{
          "nodes":[
            {"id":"g","type":"group","label":"Basic groups","nodeType":"group","x":0,"y":0,"width":100,"height":100},
            {"id":"a","type":"text","text":"once","nodeType":"model","x":10,"y":10,"width":20,"height":20},
            {"id":"b","type":"text","text":"","nodeType":"content","x":300,"y":300,"width":20,"height":20}
          ],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut ex = FlowExec::new(&f).unwrap();
        let Next::Generate { node_id, .. } = ex.next(&f) else {
            panic!("expected one generation");
        };
        ex.complete(&node_id, "x".to_owned());
        assert_eq!(
            ex.next(&f),
            Next::Done,
            "a named group runs its members once"
        );
    }

    #[test]
    fn a_labelled_link_reaches_the_prompt() {
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"cat","nodeType":"model"},
                   {"id":"b","type":"text","text":"describe {{animal}}","nodeType":"model"}],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","label":"animal","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut ex = FlowExec::new(&f).unwrap();
        ex.next(&f);
        ex.complete("a", "tabby".to_owned());
        let Next::Generate { prompt, .. } = ex.next(&f) else {
            panic!("expected second generation");
        };
        assert_eq!(prompt, "describe tabby");
    }
}
