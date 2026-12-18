//! Executing a flow.
//!
//! The model is reached through a trait, so the whole engine is testable with a
//! stub and never needs a real model in tests.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

use std::collections::HashMap;

use super::{Flow, FlowError, NodeType, Schedule, render_template};

pub trait NodeRunner {
    fn run_model(&mut self, prompt: &str) -> String;
}

/// What a node did, for the UI and for debugging.
#[derive(Clone, Debug, PartialEq)]
pub enum NodeOutcome {
    Produced(String),
    /// Node kinds this engine does not execute yet, with the reason.
    Skipped(&'static str),
    /// The model failed. Downstream nodes still run, so one bad reply cannot
    /// stall the whole flow.
    Failed(String),
}

pub struct FlowRun {
    pub outputs: HashMap<String, String>,
    pub outcomes: Vec<(String, NodeOutcome)>,
}

pub fn run_flow<R: NodeRunner>(flow: &Flow, runner: &mut R) -> Result<FlowRun, FlowError> {
    let mut schedule = Schedule::new(flow)?;
    let mut outputs: HashMap<String, String> = HashMap::new();
    let mut outcomes = Vec::new();

    let by_id: HashMap<&str, &super::FlowNode> =
        flow.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

    while let Some(step) = schedule.next(&outputs) {
        let Some(node) = by_id.get(step.node_id.as_str()) else {
            continue;
        };

        let outcome = match node.node_type {
            NodeType::Model => {
                let prompt = render_template(&node.text, &step.inputs, None);
                NodeOutcome::Produced(runner.run_model(&prompt))
            }
            // A content node stores what reaches it; it never calls the model.
            NodeType::Content => {
                let joined = step
                    .inputs
                    .iter()
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                NodeOutcome::Produced(joined)
            }
            NodeType::Action => NodeOutcome::Skipped("action nodes need HTTP, which is CORS-bound"),
            NodeType::Group | NodeType::ParallelGroup => {
                NodeOutcome::Skipped("groups are not scheduled yet")
            }
            NodeType::Error => NodeOutcome::Skipped("error nodes are produced at run time"),
        };

        if let NodeOutcome::Produced(text) = &outcome {
            outputs.insert(step.node_id.clone(), text.clone());
        } else {
            // Unblock downstream nodes rather than deadlocking the schedule.
            outputs.insert(step.node_id.clone(), String::new());
        }
        outcomes.push((step.node_id, outcome));
    }

    Ok(FlowRun { outputs, outcomes })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Echoes a marker so ordering and substitution are both observable.
    struct Stub {
        calls: Vec<String>,
    }

    impl NodeRunner for Stub {
        fn run_model(&mut self, prompt: &str) -> String {
            self.calls.push(prompt.to_owned());
            format!("<{prompt}>")
        }
    }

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
    fn a_two_node_flow_runs_and_fills_the_content_node() {
        let mut stub = Stub { calls: vec![] };
        let run = run_flow(&hello(), &mut stub).unwrap();
        assert_eq!(stub.calls, vec!["Hello world!"]);
        assert_eq!(
            run.outputs["b"], "<Hello world!>",
            "content nodes store what reaches them"
        );
    }

    #[test]
    fn a_content_node_never_calls_the_model() {
        let mut stub = Stub { calls: vec![] };
        run_flow(&hello(), &mut stub).unwrap();
        assert_eq!(stub.calls.len(), 1, "only the model node calls the model");
    }

    #[test]
    fn a_labelled_link_reaches_the_prompt_as_a_placeholder() {
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"cat","nodeType":"model"},
                   {"id":"b","type":"text","text":"describe {{animal}}","nodeType":"model"}],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","label":"animal","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut stub = Stub { calls: vec![] };
        run_flow(&f, &mut stub).unwrap();
        assert_eq!(stub.calls[1], "describe <cat>");
    }

    /// The shipped `basics/hello-world` graph, run for real rather than a
    /// fixture shaped like it.
    #[test]
    fn the_shipped_hello_world_example_runs() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../pocagi/docs/flows/examples/basics/hello-world.json");
        if !path.exists() {
            eprintln!("corpus not found at {}, skipping", path.display());
            return;
        }
        let flow = Flow::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut stub = Stub { calls: vec![] };
        let run = run_flow(&flow, &mut stub).unwrap();

        assert_eq!(
            stub.calls,
            vec!["Hello world!"],
            "exactly the one linked model node runs; the explanatory nodes float"
        );
        assert!(
            run.outputs.values().any(|v| v == "<Hello world!>"),
            "the content node received the model's output"
        );
    }

    #[test]
    fn an_action_node_is_skipped_with_a_reason_rather_than_failing() {
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"x","nodeType":"model"},
                   {"id":"b","type":"text","text":"https://example.com","nodeType":"action"}],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut stub = Stub { calls: vec![] };
        let run = run_flow(&f, &mut stub).unwrap();
        assert!(matches!(
            run.outcomes
                .iter()
                .find(|(id, _)| id == "b")
                .map(|(_, o)| o),
            Some(NodeOutcome::Skipped(_))
        ));
    }
}
