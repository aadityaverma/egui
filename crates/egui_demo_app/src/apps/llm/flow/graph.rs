//! Loading flow graphs.
//!
//! Colour is the type: a node's colour says whether it calls the model, stores
//! content or performs an action, and a link's colour says how its value
//! travels. Both the raw `color` and the derived `nodeType`/`linkType` are
//! present in the shipped examples; this reads the derived field.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeType {
    /// Colourless, green or yellow: sends its text to the model.
    Model,
    /// Purple: stores and displays text.
    Content,
    /// Orange: an HTTP call or a reference to another flow.
    Action,
    Group,
    /// Cyan group: one copy per item from an incoming list link.
    ParallelGroup,
    /// Red: produced at run time, never authored.
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkType {
    Plain,
    Config,
    Choice,
    Field,
    Chat,
    List,
    Error,
}

#[derive(Debug, PartialEq)]
pub enum FlowError {
    Json(String),
    UnknownNodeType(String),
    UnknownLinkType(String),
    Cycle,
}

/// A node's bounds on the canvas.
///
/// Group membership is geometric: a group contains the nodes its rectangle
/// encloses. There is no parent field in the format, so dropping these makes
/// loop and parallel groups unimplementable.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    /// True when `self` fully encloses `other`. Authors are told to make groups
    /// fully enclose their members, and a partial overlap is flagged as an error
    /// by the editor, so strict containment is the right reading.
    pub fn encloses(&self, other: &Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }
}

#[derive(Clone, Debug)]
pub struct FlowNode {
    pub id: String,
    pub node_type: NodeType,
    pub text: String,
    pub label: Option<String>,
    pub rect: Rect,
}

#[derive(Clone, Debug)]
pub struct FlowLink {
    pub from: String,
    pub to: String,
    pub link_type: LinkType,
    pub label: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Flow {
    pub nodes: Vec<FlowNode>,
    pub links: Vec<FlowLink>,
}

#[derive(Deserialize)]
struct RawNode {
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(rename = "nodeType", default)]
    node_type: Option<String>,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    width: f64,
    #[serde(default)]
    height: f64,
}

#[derive(Deserialize)]
struct RawLink {
    #[serde(rename = "fromNode")]
    from: String,
    #[serde(rename = "toNode")]
    to: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(rename = "linkType", default)]
    link_type: Option<String>,
}

#[derive(Deserialize)]
struct RawFlow {
    #[serde(default)]
    nodes: Vec<RawNode>,
    #[serde(default)]
    edges: Vec<RawLink>,
}

/// A loop group is a group whose label carries a positive integer.
///
/// Labels are seen both as a bare count ("3") and, after a run, as
/// "current/total" ("2/2"), so the total is the last number present.
pub fn loop_count(label: Option<&str>) -> Option<usize> {
    let label = label?;
    let last = label
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .next_back()?;
    match last.parse::<usize>() {
        Ok(n) if n > 0 => Some(n),
        _ => None,
    }
}

fn node_type(s: Option<&str>) -> Result<NodeType, FlowError> {
    Ok(match s.unwrap_or("model") {
        "model" => NodeType::Model,
        "content" => NodeType::Content,
        "action" => NodeType::Action,
        "group" => NodeType::Group,
        "parallel-group" => NodeType::ParallelGroup,
        "error" => NodeType::Error,
        other => return Err(FlowError::UnknownNodeType(other.to_owned())),
    })
}

fn link_type(s: Option<&str>) -> Result<LinkType, FlowError> {
    Ok(match s.unwrap_or("plain") {
        "plain" => LinkType::Plain,
        "config" => LinkType::Config,
        "choice" => LinkType::Choice,
        "field" => LinkType::Field,
        "chat" => LinkType::Chat,
        "list" => LinkType::List,
        "error" => LinkType::Error,
        other => return Err(FlowError::UnknownLinkType(other.to_owned())),
    })
}

impl Flow {
    pub fn from_json(text: &str) -> Result<Self, FlowError> {
        let raw: RawFlow =
            serde_json::from_str(text).map_err(|e| FlowError::Json(e.to_string()))?;

        let nodes = raw
            .nodes
            .into_iter()
            .map(|n| {
                Ok(FlowNode {
                    node_type: node_type(n.node_type.as_deref())?,
                    id: n.id,
                    text: n.text,
                    label: n.label,
                    rect: Rect {
                        x: n.x,
                        y: n.y,
                        width: n.width,
                        height: n.height,
                    },
                })
            })
            .collect::<Result<Vec<_>, FlowError>>()?;

        let links = raw
            .edges
            .into_iter()
            .map(|e| {
                Ok(FlowLink {
                    link_type: link_type(e.link_type.as_deref())?,
                    from: e.from,
                    to: e.to,
                    label: e.label,
                })
            })
            .collect::<Result<Vec<_>, FlowError>>()?;

        Ok(Self { nodes, links })
    }

    pub fn outgoing(&self, id: &str) -> Vec<&FlowLink> {
        self.links.iter().filter(|l| l.from == id).collect()
    }

    pub fn incoming(&self, id: &str) -> Vec<&FlowLink> {
        self.links.iter().filter(|l| l.to == id).collect()
    }

    /// Ids of the nodes this group encloses, excluding the group itself and any
    /// nested group.
    pub fn members_of(&self, group_id: &str) -> Vec<&FlowNode> {
        let Some(group) = self.nodes.iter().find(|n| n.id == group_id) else {
            return Vec::new();
        };
        self.nodes
            .iter()
            .filter(|n| n.id != group_id)
            .filter(|n| !matches!(n.node_type, NodeType::Group | NodeType::ParallelGroup))
            .filter(|n| group.rect.encloses(&n.rect))
            .collect()
    }

    /// Nodes with no incoming link. A node with no links at all is floating and
    /// is excluded: explanatory notes must never execute.
    pub fn roots(&self) -> Vec<&FlowNode> {
        self.nodes
            .iter()
            .filter(|n| self.incoming(&n.id).is_empty() && !self.outgoing(&n.id).is_empty())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = r#"{
      "nodes":[
        {"id":"a","type":"text","text":"Hello world!","nodeType":"model"},
        {"id":"b","type":"text","text":"","color":"6","nodeType":"content"}
      ],
      "edges":[{"id":"e","fromNode":"a","toNode":"b","linkType":"plain"}]
    }"#;

    #[test]
    fn loads_nodes_and_links_with_their_types() {
        let f = Flow::from_json(HELLO).unwrap();
        assert_eq!(f.nodes.len(), 2);
        assert_eq!(f.nodes[0].node_type, NodeType::Model);
        assert_eq!(f.nodes[1].node_type, NodeType::Content);
        assert_eq!(f.links[0].link_type, LinkType::Plain);
    }

    #[test]
    fn a_root_is_a_linked_node_with_no_incoming_link() {
        let f = Flow::from_json(HELLO).unwrap();
        let roots: Vec<_> = f.roots().iter().map(|n| n.id.clone()).collect();
        assert_eq!(roots, vec!["a"]);
    }

    #[test]
    fn link_type_falls_back_to_plain_when_absent() {
        let j = r#"{"nodes":[{"id":"a","type":"text","text":"x"}],
                    "edges":[{"id":"e","fromNode":"a","toNode":"a"}]}"#;
        assert_eq!(
            Flow::from_json(j).unwrap().links[0].link_type,
            LinkType::Plain
        );
    }

    #[test]
    fn an_unknown_link_type_is_surfaced_not_silently_treated_as_plain() {
        // Treating a choice link as plain would change what the graph means.
        let j = r#"{"nodes":[{"id":"a","type":"text","text":"x"}],
                    "edges":[{"id":"e","fromNode":"a","toNode":"a","linkType":"telepathy"}]}"#;
        assert!(matches!(
            Flow::from_json(j),
            Err(FlowError::UnknownLinkType(t)) if t == "telepathy"
        ));
    }

    #[test]
    fn groups_are_loaded_so_loop_counts_survive() {
        let j =
            r#"{"nodes":[{"id":"g","type":"group","label":"3","nodeType":"group"}],"edges":[]}"#;
        let f = Flow::from_json(j).unwrap();
        assert_eq!(f.nodes[0].node_type, NodeType::Group);
        assert_eq!(f.nodes[0].label.as_deref(), Some("3"));
    }

    /// The shipped corpus is the real compatibility surface; a loader that only
    /// handles hand-written fixtures is not a loader. Skipped when the corpus is
    /// not present, so the suite still runs from a checkout without it.
    #[test]
    fn every_shipped_example_loads() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../pocagi/docs/flows/examples");
        if !dir.exists() {
            eprintln!("corpus not found at {}, skipping", dir.display());
            return;
        }

        let mut checked = 0;
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).expect("readable dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "json") {
                    let text = std::fs::read_to_string(&path).expect("readable file");
                    Flow::from_json(&text)
                        .unwrap_or_else(|e| panic!("{} failed to load: {e:?}", path.display()));
                    checked += 1;
                }
            }
        }
        assert!(checked >= 40, "expected the full corpus, found {checked}");
    }

    #[test]
    fn a_group_encloses_the_nodes_inside_its_rectangle() {
        let j = r#"{"nodes":[
            {"id":"g","type":"group","label":"3","nodeType":"group","x":0,"y":0,"width":100,"height":100},
            {"id":"inside","type":"text","text":"a","nodeType":"model","x":10,"y":10,"width":20,"height":20},
            {"id":"outside","type":"text","text":"b","nodeType":"model","x":200,"y":200,"width":20,"height":20}
          ],"edges":[]}"#;
        let f = Flow::from_json(j).unwrap();
        let ids: Vec<_> = f.members_of("g").iter().map(|n| n.id.clone()).collect();
        assert_eq!(
            ids,
            vec!["inside"],
            "membership is geometric, not link-based"
        );
    }

    #[test]
    fn a_node_straddling_the_edge_is_not_a_member() {
        let j = r#"{"nodes":[
            {"id":"g","type":"group","label":"2","nodeType":"group","x":0,"y":0,"width":100,"height":100},
            {"id":"straddle","type":"text","text":"a","nodeType":"model","x":90,"y":10,"width":40,"height":20}
          ],"edges":[]}"#;
        assert!(Flow::from_json(j).unwrap().members_of("g").is_empty());
    }

    #[test]
    fn loop_count_reads_a_bare_integer_and_a_progress_label() {
        assert_eq!(loop_count(Some("3")), Some(3));
        // Seen after a run: "current/total".
        assert_eq!(loop_count(Some("2/2")), Some(2));
        assert_eq!(
            loop_count(Some("Loop groups")),
            None,
            "a name is not a count"
        );
        assert_eq!(loop_count(Some("0")), None, "zero is not a loop");
        assert_eq!(loop_count(None), None);
    }

    #[test]
    fn a_floating_node_is_not_a_root() {
        let j = r#"{"nodes":[{"id":"note","type":"text","text":"explanation","nodeType":"model"}],
                    "edges":[]}"#;
        assert!(Flow::from_json(j).unwrap().roots().is_empty());
    }
}
