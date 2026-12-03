//! Building the JSON that crosses into the JS harness. Pure, so it is tested on
//! the host even though the call itself only exists in the browser.

use serde::Serialize;

/// Only the last few turns go to a 360M model: more costs latency and buys nothing.
pub const HISTORY_LIMIT: usize = 6;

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

/// The user's turn: the prompt, then anything the user did to the previous UI.
pub fn user_turn(prompt: &str, note: &str, state: &str) -> String {
    let mut s = prompt.trim().to_owned();
    if !note.is_empty() {
        s.push_str("\n\n");
        s.push_str(note);
    }
    if !state.is_empty() {
        s.push_str("\n\nCurrent UI state:\n");
        s.push_str(state);
    }
    s
}

/// `history` plus the new user turn, as the JSON array the bridge expects. No
/// system message: the harness adds its own.
pub fn messages_json(history: &[Msg], user: &str) -> String {
    let mut all: Vec<Msg> = history.to_vec();
    all.push(Msg {
        role: "user",
        content: user.to_owned(),
    });
    serde_json::to_string(&all).expect("messages serialise")
}

/// Record a finished exchange, keeping only the most recent turns.
pub fn push_exchange(history: &mut Vec<Msg>, user: String, assistant: String) {
    history.push(Msg {
        role: "user",
        content: user,
    });
    history.push(Msg {
        role: "assistant",
        content: assistant,
    });
    if history.len() > HISTORY_LIMIT {
        let drop = history.len() - HISTORY_LIMIT;
        history.drain(..drop);
    }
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
    fn the_user_turn_appends_note_and_state_in_order() {
        assert_eq!(user_turn("  plan a trip ", "", ""), "plan a trip");
        assert_eq!(
            user_turn("again", "Pressed \"Regenerate\".", "- Volume (slider) = 4"),
            "again\n\nPressed \"Regenerate\".\n\nCurrent UI state:\n- Volume (slider) = 4"
        );
    }

    #[test]
    fn messages_have_no_system_turn() {
        let h = vec![Msg {
            role: "assistant",
            content: "[]".into(),
        }];
        let v: serde_json::Value = serde_json::from_str(&messages_json(&h, "hi")).unwrap();
        let roles: Vec<_> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["assistant", "user"]);
    }

    #[test]
    fn history_keeps_the_last_six_messages() {
        let mut h = Vec::new();
        for i in 0..5 {
            push_exchange(&mut h, format!("u{i}"), format!("a{i}"));
        }
        assert_eq!(h.len(), HISTORY_LIMIT);
        assert_eq!(h[0].content, "u2");
        assert_eq!(h.last().unwrap().content, "a4");
    }
}
