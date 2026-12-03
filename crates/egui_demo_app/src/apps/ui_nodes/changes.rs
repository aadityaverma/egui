//! What the user changed in a reply's UI since it was last sent to the model.
//!
//! Each turn keeps a `baseline` copy of its nodes (the values as last sent, or as
//! the model produced them). Comparing the live nodes against it gives the lines
//! that go into the next user turn, so the model hears about every toggle, drag
//! and edit exactly once. Pure: no egui, runs under plain `cargo test`.

use super::render::{NodeInstance, value_entries};

/// Prefix for a change made in a reply older than the latest one.
pub const EARLIER_REPLY: &str = "[earlier reply] ";

/// One line per value that differs from the baseline, e.g.
/// `- Dark mode (checkbox): false -> true`. Passwords say only that they changed.
///
/// `baseline` and `current` must be the same validated nodes (a turn's own
/// nodes and its snapshot), so their value entries line up one to one.
pub fn changes_since(baseline: &[NodeInstance], current: &[NodeInstance]) -> Vec<String> {
    let before = value_entries(baseline);
    let after = value_entries(current);
    before
        .iter()
        .zip(&after)
        .filter(|(b, a)| b.change != a.change)
        .map(|(b, a)| {
            if a.secret {
                format!("- {}: (changed, hidden)", a.subject)
            } else {
                format!("- {}: {} -> {}", a.subject, b.change, a.change)
            }
        })
        .collect()
}

/// Changes across a whole conversation: `(baseline, current)` per reply, oldest
/// first. Lines from any reply but the last are marked [`EARLIER_REPLY`].
pub fn pending_changes<'a>(
    turns: impl IntoIterator<Item = (&'a [NodeInstance], &'a [NodeInstance])>,
) -> Vec<String> {
    let per_turn: Vec<Vec<String>> = turns
        .into_iter()
        .map(|(baseline, current)| changes_since(baseline, current))
        .collect();
    let last = per_turn.len().saturating_sub(1);
    per_turn
        .into_iter()
        .enumerate()
        .flat_map(|(i, lines)| {
            lines.into_iter().map(move |l| {
                if i < last {
                    format!("{EARLIER_REPLY}{l}")
                } else {
                    l
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::ui_nodes::graphs::{CfgViewState, GraphViewState};
    use crate::apps::ui_nodes::parse_and_validate;
    use crate::apps::ui_nodes::render::NodeState;

    fn nodes(json: &str) -> Vec<NodeInstance> {
        let v = parse_and_validate(json);
        assert!(v.issues.is_empty(), "fixture must be clean: {:?}", v.issues);
        NodeInstance::from_nodes(v.nodes)
    }

    #[test]
    fn nothing_changed_means_no_lines() {
        let n = nodes(
            r#"[{"type":"text","md":"x"},{"type":"checkbox","label":"Dark mode","checked":false}]"#,
        );
        assert!(changes_since(&n.clone(), &n).is_empty());
    }

    #[test]
    fn every_value_bearing_node_reports_its_change() {
        // The validator caps a reply at 6 nodes and a section at 4 children, so the
        // fixture is three replies' worth of nodes side by side.
        let mut base = nodes(
            r#"[{"type":"text","md":"x"},
            {"type":"checkbox","label":"Dark mode","checked":false},
            {"type":"switch","label":"Notify","checked":true},
            {"type":"slider","label":"Volume","min":0,"max":100,"value":40},
            {"type":"number","label":"Weight","value":3,"min":0,"max":10,"unit":"kg"},
            {"type":"combo","label":"Theme","options":["Light","Dark"],"selected":"Light"}]"#,
        );
        base.extend(nodes(
            r##"[{"type":"text","md":"y"},
            {"type":"radio","label":"Size","options":["Medium","Large"],"selected":"Medium"},
            {"type":"section","title":"More","open":true,"children":[
              {"type":"checklist","items":[{"label":"Rain jacket","checked":false},{"label":"Water","checked":true}]},
              {"type":"input","label":"Name","value":"","hint":"","kind":"text"},
              {"type":"input","label":"Pin","value":"1234","hint":"","kind":"password"},
              {"type":"color","label":"Accent","value":"#3366ff"}]}]"##,
        ));
        base.extend(nodes(
            r#"[{"type":"text","md":"z"},
            {"type":"date","label":"Start date","value":"2026-03-14"},
            {"type":"rating","label":"Quality","value":2},
            {"type":"sortable","label":"Steps","items":["A","B","C"]},
            {"type":"tabs","tabs":[{"title":"One","md":"a"},{"title":"Two","md":"b"}]}]"#,
        ));
        let mut cur = base.clone();
        cur[1].state = NodeState::Bool(true);
        cur[2].state = NodeState::Bool(false);
        cur[3].state = NodeState::Num(72.0);
        cur[4].state = NodeState::Num(5.0);
        cur[5].state = NodeState::Choice("Dark".into());
        cur[7].state = NodeState::Choice("Large".into());
        let sec = &mut cur[8].children;
        sec[0].state = NodeState::Bools(vec![true, true]);
        sec[1].state = NodeState::Text("Asha".into());
        sec[2].state = NodeState::Text("9999".into());
        sec[3].state = NodeState::Rgb([0xff, 0x88, 0x00]);
        cur[10].state = NodeState::Date(jiff::civil::date(2026, 4, 2));
        cur[11].state = NodeState::Rating(4);
        cur[12].state = NodeState::Order(vec!["C".into(), "A".into(), "B".into()]);
        cur[13].state = NodeState::Index(1);

        assert_eq!(
            changes_since(&base, &cur),
            [
                "- Dark mode (checkbox): false -> true",
                "- Notify (switch): true -> false",
                "- Volume (slider): 40 -> 72",
                "- Weight (number): 3 kg -> 5 kg",
                "- Theme (combo): Light -> Dark",
                "- Size (radio): Medium -> Large",
                "- Rain jacket (checklist item): unchecked -> checked",
                "- Name (input): \"\" -> \"Asha\"",
                "- Pin (input): (changed, hidden)",
                "- Accent (color): #3366ff -> #ff8800",
                "- Start date (date): 2026-03-14 -> 2026-04-02",
                "- Quality (rating): 2 -> 4",
                "- Steps (sortable): A > B > C -> C > A > B",
                "- tabs: One -> Two",
            ]
        );
    }

    #[test]
    fn a_password_never_appears_in_a_change_line() {
        let base = nodes(
            r#"[{"type":"text","md":"x"},{"type":"input","label":"Pin","value":"","hint":"","kind":"password"}]"#,
        );
        let mut cur = base.clone();
        cur[1].state = NodeState::Text("s3cret".into());
        let lines = changes_since(&base, &cur);
        assert_eq!(lines, ["- Pin (input): (changed, hidden)"]);
        assert!(!lines.concat().contains("s3cret"));
    }

    #[test]
    fn graph_and_cfg_selection_counts_as_a_change() {
        let base = nodes(
            r#"[{"type":"text","md":"x"},
            {"type":"graph","title":"Net","directed":true,"layout":"force","nodes":[{"id":"a","label":"A"},{"id":"b","label":"B"}],"edges":[]},
            {"type":"cfg","title":"f()","blocks":[{"id":"entry","code":["x"]},{"id":"exit","code":["y"]}],"edges":[]}]"#,
        );
        let mut cur = base.clone();
        cur[1].state = NodeState::Graph(GraphViewState {
            selected: Some("b".into()),
            ..Default::default()
        });
        cur[2].state = NodeState::Cfg(CfgViewState {
            selected: Some("exit".into()),
        });
        assert_eq!(
            changes_since(&base, &cur),
            [
                "- Net (graph) selected: none -> b",
                "- f() (cfg) selected: none -> exit"
            ]
        );
    }

    #[test]
    fn earlier_replies_are_marked_and_the_latest_is_not() {
        let a = nodes(
            r#"[{"type":"text","md":"x"},{"type":"checkbox","label":"Dark mode","checked":false}]"#,
        );
        let mut a2 = a.clone();
        a2[1].state = NodeState::Bool(true);
        let b = nodes(
            r#"[{"type":"text","md":"y"},{"type":"slider","label":"Volume","min":0,"max":10,"value":2}]"#,
        );
        let mut b2 = b.clone();
        b2[1].state = NodeState::Num(5.0);
        let lines = pending_changes([(a.as_slice(), a2.as_slice()), (b.as_slice(), b2.as_slice())]);
        assert_eq!(
            lines,
            [
                "[earlier reply] - Dark mode (checkbox): false -> true",
                "- Volume (slider): 2 -> 5"
            ]
        );
    }
}
