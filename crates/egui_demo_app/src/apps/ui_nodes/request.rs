//! Building the JSON that crosses into the JS harness. Pure, so it is tested on
//! the host even though the call itself only exists in the browser.

use super::model::Node;
use serde::Serialize;

/// Only the last few turns go to a 360M model: more costs latency and buys nothing.
/// Counts prior messages (user + assistant), not the new user turn.
pub const HISTORY_LIMIT: usize = 6;

/// Rough character cap on everything sent besides the system prompt (history plus
/// the new turn). The model's window is 8k tokens and the largest system prompt
/// is ~2.4k, so ~6000 characters (~1.7k tokens) leaves room for the reply.
pub const HISTORY_CHAR_BUDGET: usize = 6000;

/// Separates what the user typed from the UI changes in a user turn. The JS
/// harness cuts the turn here for intent routing, so the text must match exactly.
pub const CHANGES_MARKER: &str = "\n\nMy changes to your UI:\n";

/// Stands in for typed text when the user only changed widgets.
pub const CHOICES_ONLY: &str = "Here are my choices.";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Msg {
    pub role: &'static str,
    pub content: String,
}

/// Options for `webllm.generate(messages, onToken, options)`.
/// `constrain: false` is the unconstrained arm of the A/B comparison.
/// `profile` is `"full"` (all 28 node types) or `"core"` (the original 11):
/// measured on 30 prompts, core passed validation 97% vs 87% and was ~1 s
/// faster, while full offers far more variety.
pub fn options_json(constrain: bool, profile: &str) -> String {
    serde_json::json!({
        "ui": "json",
        // All 28 node types; `core` would restrict the model to the original 11.
        "profile": profile,
        "constrain": constrain,
        "temperature": 0.3,
        "maxTokens": 400,
    })
    .to_string()
}

/// The element profiles the harness knows: (value sent to the bridge, menu label,
/// hover text). `core` is steadier and faster; richer profiles give more variety
/// but their first message pays a one-off output-grammar compile.
pub const PROFILES: [(&str, &str, &str); 4] = [
    (
        "core",
        "Core (11 elements)",
        "The original 11 elements. Measured steadier (97% vs 87% validation pass on 30 \
         prompts) and ~1 s faster; the smallest output grammar to compile.",
    ),
    (
        "full",
        "Full (28 elements)",
        "Adds inputs, tables, tabs, trees, code and more. More variety, but a larger \
         grammar: slower, and about 10 pts less steady than Core on simple requests.",
    ),
    (
        "viz",
        "Charts and graphs (20)",
        "Core plus 9 visualisations: charts, bars, box plots, bands, heatmaps, timelines, \
         graphs, control-flow graphs and bubbles.",
    ),
    (
        "all",
        "Everything (37)",
        "All elements and all visualisations. The most variety and the largest grammar: \
         the slowest first-time compile.",
    ),
];

/// The profile a persisted or unknown value means. Anything unrecognised is `full`.
pub fn normalise_profile(p: &str) -> &'static str {
    PROFILES
        .iter()
        .map(|(v, _, _)| *v)
        .find(|v| *v == p)
        .unwrap_or("full")
}

/// Menu label for a profile value.
pub fn profile_label(p: &str) -> &'static str {
    let p = normalise_profile(p);
    PROFILES
        .iter()
        .find(|(v, _, _)| *v == p)
        .map_or("Full (28 elements)", |(_, l, _)| *l)
}

/// The model-facing user turn: what the user typed, then the changes they made
/// to earlier replies' widgets. Typed text alone if nothing changed; if only
/// widgets changed, [`CHOICES_ONLY`] stands in for the text.
pub fn user_turn(typed: &str, changes: &[String]) -> String {
    let typed = typed.trim();
    if changes.is_empty() {
        return typed.to_owned();
    }
    let text = if typed.is_empty() {
        CHOICES_ONLY
    } else {
        typed
    };
    format!("{text}{CHANGES_MARKER}{}", changes.join("\n"))
}

/// How an assistant UI reply goes back into the history: the validated nodes as
/// minified JSON -- compact, well-formed, and in exactly the format the model is
/// asked to produce (never the raw text, which may be broken or padded).
pub fn assistant_ui_content(nodes: &[Node]) -> String {
    serde_json::to_string(nodes).expect("nodes serialise")
}

/// Prior `(user, assistant)` exchanges plus the new user turn, trimmed to
/// [`HISTORY_LIMIT`] messages and [`HISTORY_CHAR_BUDGET`] characters by dropping
/// the oldest exchange first. The new user turn is always kept.
pub fn conversation(exchanges: &[(String, String)], user: &str) -> Vec<Msg> {
    let max_pairs = HISTORY_LIMIT / 2;
    let mut start = exchanges.len().saturating_sub(max_pairs);
    let size = |from: usize| -> usize {
        exchanges[from..]
            .iter()
            .map(|(u, a)| u.chars().count() + a.chars().count())
            .sum::<usize>()
            + user.chars().count()
    };
    while start < exchanges.len() && size(start) > HISTORY_CHAR_BUDGET {
        start += 1;
    }
    let mut out = Vec::with_capacity((exchanges.len() - start) * 2 + 1);
    for (u, a) in &exchanges[start..] {
        out.push(Msg {
            role: "user",
            content: u.clone(),
        });
        out.push(Msg {
            role: "assistant",
            content: a.clone(),
        });
    }
    out.push(Msg {
        role: "user",
        content: user.to_owned(),
    });
    out
}

/// The message list as the JSON array the bridge expects.
pub fn messages_json(messages: &[Msg]) -> String {
    serde_json::to_string(messages).expect("messages serialise")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_carry_exactly_what_the_bridge_reads() {
        let v: serde_json::Value = serde_json::from_str(&options_json(true, "full")).unwrap();
        assert_eq!(v["ui"], "json");
        assert_eq!(v["profile"], "full");
        assert_eq!(v["constrain"], true);
        assert_eq!(v["temperature"], 0.3);
        assert_eq!(v["maxTokens"], 400);
        let off: serde_json::Value = serde_json::from_str(&options_json(false, "core")).unwrap();
        assert_eq!(off["constrain"], false);
        assert_eq!(off["profile"], "core");
    }

    #[test]
    fn every_profile_is_one_the_bridge_accepts_and_unknown_means_full() {
        let values: Vec<_> = PROFILES.iter().map(|(v, _, _)| *v).collect();
        assert_eq!(values, ["core", "full", "viz", "all"]);
        for v in values {
            assert_eq!(normalise_profile(v), v);
            let o: serde_json::Value = serde_json::from_str(&options_json(true, v)).unwrap();
            assert_eq!(o["profile"], v);
        }
        assert_eq!(normalise_profile("nonsense"), "full");
        assert_eq!(normalise_profile(""), "full");
        assert_eq!(profile_label("viz"), "Charts and graphs (20)");
        assert_eq!(profile_label("???"), "Full (28 elements)");
    }

    #[test]
    fn the_user_turn_is_typed_text_then_the_changes_block() {
        assert_eq!(user_turn("  plan a trip ", &[]), "plan a trip");
        let changes = vec![
            "- Dark mode (checkbox): false -> true".to_owned(),
            "- Volume (slider): 40 -> 72".to_owned(),
        ];
        assert_eq!(
            user_turn("make it cheaper", &changes),
            "make it cheaper\n\nMy changes to your UI:\n- Dark mode (checkbox): false -> true\n- Volume (slider): 40 -> 72"
        );
        assert_eq!(
            user_turn("   ", &changes[..1]),
            "Here are my choices.\n\nMy changes to your UI:\n- Dark mode (checkbox): false -> true"
        );
        // The JS harness splits on exactly this marker for intent routing.
        assert!(user_turn("x", &changes).contains("\n\nMy changes to your UI:"));
    }

    #[test]
    fn assistant_history_is_the_minified_validated_nodes() {
        let v = crate::apps::ui_nodes::parse_and_validate(
            "Sure!\n[ {\"type\":\"text\", \"md\":\"Hi\"},\n {\"type\":\"button\",\"label\":\"Go\"} ]",
        );
        assert_eq!(
            assistant_ui_content(&v.nodes),
            r#"[{"type":"text","md":"Hi"},{"type":"button","label":"Go"}]"#
        );
    }

    #[test]
    fn messages_have_no_system_turn_and_end_with_the_user() {
        let msgs = conversation(&[("hi".into(), "[]".into())], "again");
        let v: serde_json::Value = serde_json::from_str(&messages_json(&msgs)).unwrap();
        let roles: Vec<_> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
    }

    #[test]
    fn history_keeps_the_last_three_exchanges() {
        let ex: Vec<_> = (0..5).map(|i| (format!("u{i}"), format!("a{i}"))).collect();
        let msgs = conversation(&ex, "now");
        assert_eq!(msgs.len(), HISTORY_LIMIT + 1);
        assert_eq!(msgs[0].content, "u2");
        assert_eq!(msgs.last().unwrap().content, "now");
    }

    #[test]
    fn history_drops_the_oldest_exchange_to_fit_the_character_budget() {
        let big = "x".repeat(3000);
        let ex = vec![
            ("u0".to_owned(), big.clone()),
            ("u1".to_owned(), big.clone()),
            ("u2".to_owned(), "short".to_owned()),
        ];
        let msgs = conversation(&ex, "now");
        let total: usize = msgs.iter().map(|m| m.content.chars().count()).sum();
        assert!(total <= HISTORY_CHAR_BUDGET, "{total} chars");
        assert_eq!(
            msgs[0].content, "u1",
            "only the oldest exchange was dropped"
        );
        assert_eq!(msgs.len(), 5);
    }

    #[test]
    fn the_new_user_turn_survives_even_when_it_alone_is_over_budget() {
        let huge = "y".repeat(HISTORY_CHAR_BUDGET + 10);
        let msgs = conversation(&[("u".into(), "a".into())], &huge);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, huge);
    }
}
