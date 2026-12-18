//! Building the JSON that crosses into the JS harness. Pure, so it is tested on
//! the host even though the call itself only exists in the browser.

use super::model::Node;
use serde::{Deserialize, Serialize};

/// Hard safety cap on prior messages sent to the bridge. The worker trims to a
/// device-aware token budget itself (oldest first, never pinned ones); this only
/// bounds the JSON for very long conversations. Pinned messages older than the
/// cap are still sent.
pub const MESSAGE_CAP: usize = 40;

/// Largest text file that can be attached (bytes).
pub const ATTACHMENT_MAX_BYTES: usize = 256 * 1024;

/// Attachment content above this size is not kept in browser storage across a
/// reload (localStorage holds ~5 MB for the whole app).
pub const PERSIST_ATTACHMENT_MAX: usize = 64 * 1024;

/// Separates what the user typed from the UI changes in a user turn. The JS
/// harness cuts the turn here for intent routing, so the text must match exactly.
pub const CHANGES_MARKER: &str = "\n\nMy changes to your UI:\n";

/// Stands in for typed text when the user only changed widgets.
pub const CHOICES_ONLY: &str = "Here are my choices.";

/// Stands in for typed text when the user only attached files.
pub const ATTACHMENT_ONLY: &str = "Please read the attached file.";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Msg {
    pub role: &'static str,
    pub content: String,
    /// Pinned messages always stay in the model's context (the worker never
    /// trims them). Only serialised when true.
    #[serde(skip_serializing_if = "is_false")]
    pub pinned: bool,
}

// serde's `skip_serializing_if` passes a reference.
fn is_false(b: &bool) -> bool {
    !*b
}

impl Msg {
    pub fn new(role: &'static str, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            pinned: false,
        }
    }

    #[must_use]
    pub fn pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }
}

/// Options for `webllm.generate(messages, onToken, options)`.
/// `constrain: false` is the unconstrained arm of the A/B comparison.
/// `profile` is `"full"` (all 28 node types) or `"core"` (the original 11):
/// measured on 30 prompts, core passed validation 97% vs 87% and was ~1 s
/// faster, while full offers far more variety.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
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

/// Prior messages (oldest first) plus the new user turn. Keeps the last
/// [`MESSAGE_CAP`] prior messages, and every pinned one even if older; the
/// worker does the real, token-based trimming.
pub fn conversation(history: &[Msg], user: Msg) -> Vec<Msg> {
    let start = history.len().saturating_sub(MESSAGE_CAP);
    let mut out: Vec<Msg> = history[..start]
        .iter()
        .filter(|m| m.pinned)
        .cloned()
        .collect();
    out.extend(history[start..].iter().cloned());
    out.push(user);
    out
}

/// The message list as the JSON array the bridge expects.
pub fn messages_json(messages: &[Msg]) -> String {
    serde_json::to_string(messages).expect("messages serialise")
}

// ---------------------------------------------------------------- attachments

/// A text file the user dropped into the chat.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Attachment {
    pub name: String,
    /// Size in bytes of the original file.
    pub size: usize,
    pub content: String,
    /// The content was too large to keep across a reload; only name and size remain.
    pub content_dropped: bool,
}

impl Attachment {
    /// The copy kept in browser storage: large content is dropped.
    pub fn persisted(&self) -> Self {
        let mut a = self.clone();
        if a.content.len() > PERSIST_ATTACHMENT_MAX {
            a.content.clear();
            a.content_dropped = true;
        }
        a
    }
}

/// Accept a dropped file as a text attachment: UTF-8, no NUL bytes, at most
/// [`ATTACHMENT_MAX_BYTES`]. Anything else is refused with a reason.
pub fn text_attachment(name: &str, bytes: &[u8]) -> Result<Attachment, &'static str> {
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err("too large (text files up to 256 KB)");
    }
    let text = std::str::from_utf8(bytes).map_err(|_err| "not a text file")?;
    if text.contains('\0') {
        return Err("not a text file");
    }
    Ok(Attachment {
        name: name.to_owned(),
        size: bytes.len(),
        content: text.to_owned(),
        content_dropped: false,
    })
}

/// "980 B", "12 KB", "1.5 MB".
pub fn human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Most bytes of one attachment sent inline. Larger files are reduced to this.
pub const INLINE_ATTACHMENT_MAX: usize = 12 * 1024;

/// Passages sent when retrieval replaces truncation.
const RETRIEVED_PASSAGES: usize = 3;

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Start and end of `text` with a marker between, at most `max` bytes in total.
fn head_and_tail(text: &str, max: usize) -> String {
    let marker = "\n[... middle omitted ...]\n";
    let keep = max.saturating_sub(marker.len());
    let head = &text[..floor_boundary(text, keep / 2)];
    let tail = &text[ceil_boundary(text, text.len() - (keep - keep / 2))..];
    format!("{head}{marker}{tail}")
}

/// What goes inside the code fence for one attachment: whole if it fits
/// [`INLINE_ATTACHMENT_MAX`]; otherwise the top BM25 passages for `question`
/// under a header; otherwise (no term overlap) the start and end.
pub fn attachment_body(name: &str, content: &str, question: &str) -> String {
    if content.len() <= INLINE_ATTACHMENT_MAX {
        return content.to_owned();
    }
    let (n, passages) = super::retrieve::top_k(content, question, RETRIEVED_PASSAGES);
    if passages.is_empty() {
        return head_and_tail(content, INLINE_ATTACHMENT_MAX);
    }
    let nums: Vec<String> = passages.iter().map(|p| (p.index + 1).to_string()).collect();
    let mut out = format!("[excerpts from {name}, passages {} of {n}]", nums.join("/"));
    for p in &passages {
        out.push_str("\n---\n");
        out.push_str(&content[p.start..p.end]);
    }
    if out.len() > INLINE_ATTACHMENT_MAX {
        // Multi-byte text can make three 800-char chunks exceed the byte budget.
        let cut = floor_boundary(&out, INLINE_ATTACHMENT_MAX);
        out.truncate(cut);
    }
    out
}

/// Attached files go first, then the typed text, then the changes block (which
/// stays last so the harness can still split on [`CHANGES_MARKER`]). Large files
/// are reduced to the passages relevant to the typed text.
pub fn user_content(files: &[Attachment], turn: &str) -> String {
    let question = turn.split(CHANGES_MARKER).next().unwrap_or(turn);
    let mut out = String::new();
    for f in files {
        if f.content_dropped {
            out.push_str(&format!(
                "File \"{}\": (content not kept after reload)\n\n",
                f.name
            ));
        } else {
            out.push_str(&format!(
                "File \"{}\":\n```\n{}\n```\n\n",
                f.name,
                attachment_body(&f.name, &f.content, question)
            ));
        }
    }
    out.push_str(turn);
    out
}

// -------------------------------------------------------------------- context

/// The worker's context plan for the loaded model (`loadedModel().plan`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContextPlan {
    pub load_ctx: u32,
    pub budget: u32,
    pub why: String,
}

/// What the last request actually sent (`lastContextInfo()`), token estimates.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct LastContext {
    pub used: u32,
    pub budget: u32,
    pub dropped: u32,
    pub shortened: bool,
}

/// `(plan, deviceMemoryGB)` from `loadedModel()` JSON.
pub fn parse_plan(loaded_json: &str) -> (Option<ContextPlan>, Option<f64>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(loaded_json) else {
        return (None, None);
    };
    let plan = v
        .get("plan")
        .and_then(|p| serde_json::from_value::<ContextPlan>(p.clone()).ok())
        .filter(|p| p.load_ctx > 0);
    let mem = v.get("deviceMemoryGB").and_then(serde_json::Value::as_f64);
    (plan, mem)
}

/// `lastContextInfo()` JSON, or `None` for "" / before any request.
pub fn parse_last_context(json: &str) -> Option<LastContext> {
    serde_json::from_str::<LastContext>(json)
        .ok()
        .filter(|c| c.budget > 0)
}

/// "1.9k" for 1900, "850" below a thousand.
fn tokens(n: u32) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", f64::from(n) / 1000.0)
    }
}

/// The weak line under the composer, e.g. "Context ~1.9k / 3.6k tokens · model
/// window 4096 (8 GB device) · 2 older messages left out — pin to keep".
/// `None` until a model has loaded with a plan.
pub fn context_line(
    plan: Option<&ContextPlan>,
    device_memory_gb: Option<f64>,
    last: Option<&LastContext>,
) -> Option<String> {
    let plan = plan?;
    let device = match device_memory_gb {
        Some(gb) => format!(" ({} GB device)", gb.round() as i64),
        None => String::new(),
    };
    let window = format!("model window {}{device}", plan.load_ctx);
    let mut line = match last {
        Some(c) => format!(
            "Context ~{} / {} tokens · {window}",
            tokens(c.used),
            tokens(c.budget)
        ),
        None => format!("Context budget {} tokens · {window}", tokens(plan.budget)),
    };
    if let Some(c) = last {
        if c.dropped > 0 {
            line.push_str(&format!(
                " · {} older message{} left out — pin to keep",
                c.dropped,
                if c.dropped == 1 { "" } else { "s" }
            ));
        }
        if c.shortened {
            line.push_str(" · a pinned file was shortened to fit");
        }
    }
    Some(line)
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
        let msgs = conversation(
            &[Msg::new("user", "hi"), Msg::new("assistant", "[]")],
            Msg::new("user", "again"),
        );
        let v: serde_json::Value = serde_json::from_str(&messages_json(&msgs)).unwrap();
        let roles: Vec<_> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert!(
            v[0].get("pinned").is_none(),
            "unpinned messages carry no flag"
        );
    }

    #[test]
    fn pinned_flags_reach_the_json() {
        let msgs = conversation(
            &[Msg::new("assistant", "[]").pinned(true)],
            Msg::new("user", "x").pinned(true),
        );
        let v: serde_json::Value = serde_json::from_str(&messages_json(&msgs)).unwrap();
        assert_eq!(v[0]["pinned"], true);
        assert_eq!(v[1]["pinned"], true);
    }

    #[test]
    fn the_cap_keeps_the_last_forty_plus_older_pinned_messages() {
        let mut history: Vec<Msg> = (0..60).map(|i| Msg::new("user", format!("m{i}"))).collect();
        history[3].pinned = true;
        let msgs = conversation(&history, Msg::new("user", "now"));
        assert_eq!(msgs.len(), 1 + MESSAGE_CAP + 1);
        assert_eq!(
            msgs[0].content, "m3",
            "an old pinned message is kept, in order"
        );
        assert_eq!(msgs[1].content, "m20");
        assert_eq!(msgs.last().unwrap().content, "now");
        // Below the cap nothing is dropped here: the worker trims by tokens.
        let long: Vec<Msg> = (0..10)
            .map(|i| Msg::new("user", "x".repeat(5000 + i)))
            .collect();
        assert_eq!(conversation(&long, Msg::new("user", "y")).len(), 11);
    }

    #[test]
    fn large_attachments_send_relevant_passages_within_budget() {
        let mut doc = String::new();
        for i in 0..400 {
            doc.push_str(&format!("Paragraph {i} talks about routine harbour scheduling.\n\n"));
            if i == 200 {
                doc.push_str("The kraken containment fee is nine credits.\n\n");
            }
        }
        assert!(doc.len() > INLINE_ATTACHMENT_MAX);
        let body = attachment_body("log.txt", &doc, "what is the kraken fee?");
        assert!(body.starts_with("[excerpts from log.txt, passages "));
        assert!(body.contains("kraken containment fee"));
        assert!(body.len() <= INLINE_ATTACHMENT_MAX);
        // no overlap with the question: start + end fallback
        let fb = attachment_body("log.txt", &doc, "quantum chromodynamics");
        assert!(fb.starts_with("Paragraph 0") && fb.contains("middle omitted"));
        assert!(fb.trim_end().ends_with("scheduling."));
        assert!(fb.len() <= INLINE_ATTACHMENT_MAX);
        // small files stay whole
        assert_eq!(attachment_body("s.txt", "tiny", "q"), "tiny");
    }

    #[test]
    fn multibyte_attachments_stay_bounded_and_valid() {
        let doc = "日本語のテキストです。".repeat(3000);
        for q in ["日本語", "zzz"] {
            let body = attachment_body("jp.txt", &doc, q);
            assert!(body.len() <= INLINE_ATTACHMENT_MAX);
        }
    }

    #[test]
    fn attachments_come_first_and_the_changes_block_stays_last() {
        let files = vec![
            Attachment {
                name: "notes.md".into(),
                size: 5,
                content: "hello".into(),
                content_dropped: false,
            },
            Attachment {
                name: "big.log".into(),
                size: 900_000,
                content: String::new(),
                content_dropped: true,
            },
        ];
        let turn = user_turn("summarise", &["- A (checkbox): false -> true".into()]);
        let content = user_content(&files, &turn);
        assert_eq!(
            content,
            "File \"notes.md\":\n```\nhello\n```\n\n\
             File \"big.log\": (content not kept after reload)\n\n\
             summarise\n\nMy changes to your UI:\n- A (checkbox): false -> true"
        );
        assert_eq!(user_content(&[], "plain"), "plain");
    }

    #[test]
    fn only_utf8_text_up_to_256_kb_is_accepted() {
        let ok = text_attachment("a.csv", b"x,y\n1,2").unwrap();
        assert_eq!((ok.name.as_str(), ok.size), ("a.csv", 7));
        assert!(text_attachment("img.png", &[0x89, 0x50, 0x4e, 0x47, 0xff, 0xfe]).is_err());
        assert!(text_attachment("nul.bin", b"ab\0cd").is_err());
        assert!(text_attachment("big.txt", &vec![b'a'; ATTACHMENT_MAX_BYTES + 1]).is_err());
        assert!(text_attachment("edge.txt", &vec![b'a'; ATTACHMENT_MAX_BYTES]).is_ok());
        assert_eq!(human_size(980), "980 B");
        assert_eq!(human_size(12 * 1024), "12 KB");
        assert_eq!(human_size(3 * 1024 * 1024 / 2), "1.5 MB");
    }

    #[test]
    fn large_attachment_content_is_not_persisted() {
        let small = text_attachment("s.txt", &vec![b'a'; 10 * 1024]).unwrap();
        assert_eq!(small.persisted(), small);
        let big = text_attachment("b.txt", &vec![b'a'; 100 * 1024]).unwrap();
        let p = big.persisted();
        assert!(p.content.is_empty() && p.content_dropped);
        assert_eq!(p.size, 100 * 1024, "name and size remain");
    }

    #[test]
    fn the_context_line_covers_plan_only_usage_dropped_and_shortened() {
        let plan = ContextPlan {
            load_ctx: 4096,
            budget: 3632,
            why: "model context 4096".into(),
        };
        assert_eq!(context_line(None, Some(8.0), None), None);
        assert_eq!(
            context_line(Some(&plan), None, None).unwrap(),
            "Context budget 3.6k tokens · model window 4096"
        );
        let last = LastContext {
            used: 1900,
            budget: 3632,
            dropped: 2,
            shortened: false,
        };
        assert_eq!(
            context_line(Some(&plan), Some(8.0), Some(&last)).unwrap(),
            "Context ~1.9k / 3.6k tokens · model window 4096 (8 GB device) · 2 older messages left out — pin to keep"
        );
        let one = LastContext {
            used: 850,
            budget: 3632,
            dropped: 1,
            shortened: true,
        };
        assert_eq!(
            context_line(Some(&plan), None, Some(&one)).unwrap(),
            "Context ~850 / 3.6k tokens · model window 4096 · 1 older message left out — pin to keep · a pinned file was shortened to fit"
        );
    }

    #[test]
    fn plan_and_last_context_parse_from_the_bridge_json() {
        let (plan, mem) = parse_plan(
            r#"{"engine":"webllm","model":"X-MLC","plan":{"loadCtx":2048,"budget":1584,"why":"4 GB device"},"deviceMemoryGB":4}"#,
        );
        assert_eq!(plan.unwrap().load_ctx, 2048);
        assert_eq!(mem, Some(4.0));
        let (none, no_mem) = parse_plan(r#"{"engine":"webllm","model":"X","deviceMemoryGB":null}"#);
        assert!(none.is_none() && no_mem.is_none());
        assert_eq!(parse_plan("").0, None);
        let c = parse_last_context(r#"{"used":100,"budget":3000,"dropped":0,"shortened":false}"#)
            .unwrap();
        assert_eq!(c.used, 100);
        assert_eq!(parse_last_context(""), None);
    }
}
