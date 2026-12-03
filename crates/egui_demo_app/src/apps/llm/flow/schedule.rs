//! Ordering a flow's nodes.
//!
//! Plain links need no structured model output, so this half of the engine is
//! fully reliable and is built first.

use std::collections::HashMap;

use super::{Flow, FlowError};

/// One node ready to execute, with the values its incoming links carry.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub node_id: String,
    /// `(link label, upstream output)`. The label is empty for unlabelled links.
    pub inputs: Vec<(String, String)>,
}

pub struct Schedule {
    /// Nodes still to run, in a valid dependency order.
    pending: Vec<String>,
    /// node id -> incoming (label, upstream id)
    incoming: HashMap<String, Vec<(String, String)>>,
}

impl Schedule {
    pub fn new(flow: &Flow) -> Result<Self, FlowError> {
        // Only linked nodes execute: a floating node is an explanatory note.
        let linked: Vec<&str> = flow
            .nodes
            .iter()
            .map(|n| n.id.as_str())
            .filter(|id| !flow.incoming(id).is_empty() || !flow.outgoing(id).is_empty())
            .collect();

        let mut incoming: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for id in &linked {
            let deps = flow
                .incoming(id)
                .into_iter()
                .map(|l| (l.label.clone().unwrap_or_default(), l.from.clone()))
                .collect();
            incoming.insert((*id).to_owned(), deps);
        }

        // Kahn's algorithm: whatever is left when nothing more is ready is a cycle.
        let mut order = Vec::new();
        let mut placed: Vec<String> = Vec::new();
        loop {
            let ready: Vec<String> = linked
                .iter()
                .map(|s| (*s).to_owned())
                .filter(|id| !placed.contains(id))
                .filter(|id| {
                    incoming[id]
                        .iter()
                        .all(|(_, from)| placed.contains(from) || !linked.contains(&from.as_str()))
                })
                .collect();

            if ready.is_empty() {
                break;
            }
            for id in ready {
                placed.push(id.clone());
                order.push(id);
            }
        }

        if placed.len() != linked.len() {
            return Err(FlowError::Cycle);
        }

        order.reverse(); // pop() from the back yields dependency order
        Ok(Self {
            pending: order,
            incoming,
        })
    }

    /// The next node whose upstreams have all produced output.
    pub fn next(&mut self, outputs: &HashMap<String, String>) -> Option<Step> {
        let pos = self.pending.iter().rposition(|id| {
            self.incoming[id]
                .iter()
                .all(|(_, from)| outputs.contains_key(from) || !self.incoming.contains_key(from))
        })?;
        let node_id = self.pending.remove(pos);

        let inputs = self.incoming[&node_id]
            .iter()
            .filter_map(|(label, from)| outputs.get(from).map(|v| (label.clone(), v.clone())))
            .collect();

        Some(Step { node_id, inputs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain() -> Flow {
        Flow::from_json(
            r#"{
          "nodes":[
            {"id":"a","type":"text","text":"first","nodeType":"model"},
            {"id":"b","type":"text","text":"second","nodeType":"model"},
            {"id":"c","type":"text","text":"","nodeType":"content"}
          ],
          "edges":[
            {"id":"e1","fromNode":"a","toNode":"b","linkType":"plain"},
            {"id":"e2","fromNode":"b","toNode":"c","linkType":"plain"}
          ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn runs_nodes_in_dependency_order() {
        let f = chain();
        let mut s = Schedule::new(&f).unwrap();
        let mut out = HashMap::new();
        assert_eq!(s.next(&out).unwrap().node_id, "a");
        out.insert("a".to_owned(), "A".to_owned());
        assert_eq!(s.next(&out).unwrap().node_id, "b");
        out.insert("b".to_owned(), "B".to_owned());
        assert_eq!(s.next(&out).unwrap().node_id, "c");
    }

    #[test]
    fn a_node_receives_its_upstream_output_as_input() {
        let f = chain();
        let mut s = Schedule::new(&f).unwrap();
        let mut out = HashMap::new();
        s.next(&out);
        out.insert("a".to_owned(), "A".to_owned());
        let step = s.next(&out).unwrap();
        assert_eq!(step.inputs, vec![(String::new(), "A".to_owned())]);
    }

    #[test]
    fn a_labelled_link_names_its_value() {
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"x","nodeType":"model"},
                   {"id":"b","type":"text","text":"{{animal}}","nodeType":"model"}],
          "edges":[{"id":"e","fromNode":"a","toNode":"b","label":"animal","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut s = Schedule::new(&f).unwrap();
        let mut out = HashMap::new();
        s.next(&out);
        out.insert("a".to_owned(), "cat".to_owned());
        assert_eq!(
            s.next(&out).unwrap().inputs,
            vec![("animal".to_owned(), "cat".to_owned())]
        );
    }

    #[test]
    fn a_cycle_is_rejected_rather_than_hanging() {
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"x","nodeType":"model"},
                   {"id":"b","type":"text","text":"y","nodeType":"model"}],
          "edges":[{"id":"e1","fromNode":"a","toNode":"b","linkType":"plain"},
                   {"id":"e2","fromNode":"b","toNode":"a","linkType":"plain"}]}"#,
        )
        .unwrap();
        assert!(matches!(Schedule::new(&f), Err(FlowError::Cycle)));
    }

    #[test]
    fn a_floating_node_never_runs() {
        // Explanatory nodes carry no links and must not execute.
        let f = Flow::from_json(
            r#"{
          "nodes":[{"id":"a","type":"text","text":"a note","nodeType":"model"},
                   {"id":"b","type":"text","text":"run me","nodeType":"model"},
                   {"id":"c","type":"text","text":"","nodeType":"content"}],
          "edges":[{"id":"e","fromNode":"b","toNode":"c","linkType":"plain"}]}"#,
        )
        .unwrap();
        let mut s = Schedule::new(&f).unwrap();
        let mut out = HashMap::new();
        let mut ran = vec![];
        while let Some(step) = s.next(&out) {
            ran.push(step.node_id.clone());
            out.insert(step.node_id, "x".to_owned());
        }
        assert!(
            !ran.contains(&"a".to_owned()),
            "floating nodes do not execute"
        );
        assert_eq!(ran, vec!["b".to_owned(), "c".to_owned()]);
    }
}
