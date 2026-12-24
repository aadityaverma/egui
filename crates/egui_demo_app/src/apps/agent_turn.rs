//! Agent turns (B8): the chat's side of `globalThis.pocagiAgent`, the B7 agent loop that runs
//! in the page. This module is the plain logic (no JS): which messages go, the options, and
//! reading the loop's events and result. `chat_app.rs` does the calling.
//!
//! The loop may use tools: web search (only when the user's Web search switch is on), small
//! widgets, and the helper's highlight and click. A click still needs the user's "Click it".

use serde::Deserialize;
use serde_json::{Value, json};

use super::llm_errors::BridgeError;

/// The most tool rounds one agent turn may take.
pub const MAX_TURNS: u32 = 6;

/// The conversation as the agent takes it: user and assistant turns with plain text only.
/// `None` when the newest user turn is not plain text (it carries files): that turn stays an
/// ordinary chat.
pub fn messages_json(request_json: &str) -> Option<String> {
    let all: Vec<Value> = serde_json::from_str(request_json).ok()?;
    let last_user = all.iter().rev().find(|m| m["role"] == "user")?;
    last_user["content"].as_str()?;
    let kept: Vec<Value> = all
        .iter()
        .filter(|m| matches!(m["role"].as_str(), Some("user" | "assistant")))
        .filter_map(|m| Some(json!({ "role": m["role"], "content": m["content"].as_str()? })))
        .collect();
    Some(Value::Array(kept).to_string())
}

/// Options for `pocagiAgent.run`. `search_settings` is the web search options JSON (masking);
/// `None` keeps search off.
pub fn options_json(search_settings: Option<&str>, targets: &[String]) -> String {
    let settings: Value = search_settings
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    json!({
        "search": search_settings.is_some(),
        "searchSettings": settings,
        "maxTurns": MAX_TURNS,
        "targets": targets,
    })
    .to_string()
}

/// What the loop reports while it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    Text(String),
    ToolStart(String),
    ToolEnd { name: String, ok: bool },
}

#[derive(Deserialize)]
struct RawEvent {
    t: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    phase: String,
    #[serde(default)]
    ok: bool,
}

/// One event from the loop, or `None` for kinds the chat doesn't show.
pub fn parse_event(json: &str) -> Option<AgentEvent> {
    let e: RawEvent = serde_json::from_str(json).ok()?;
    match (e.t.as_str(), e.phase.as_str()) {
        ("text", _) => Some(AgentEvent::Text(e.text)),
        ("tool", "start") => Some(AgentEvent::ToolStart(e.name)),
        ("tool", "end") => Some(AgentEvent::ToolEnd {
            name: e.name,
            ok: e.ok,
        }),
        _ => None,
    }
}

/// The status line while a tool runs.
pub fn tool_status(name: &str) -> String {
    match name {
        "web_search" => "searching the web…".to_owned(),
        "highlight" => "pointing it out…".to_owned(),
        "click" => "waiting for you to press \"Click it\"…".to_owned(),
        "render_widget" => "drawing a widget…".to_owned(),
        other => format!("using {other}…"),
    }
}

#[derive(Deserialize)]
struct RawResult {
    #[serde(default, rename = "stopReason")]
    stop_reason: String,
    #[serde(default)]
    error: Option<RawError>,
}

#[derive(Deserialize)]
struct RawError {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default, rename = "retryAfterMs")]
    retry_after_ms: Option<f64>,
}

/// How a run ended.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentOutcome {
    Done,
    Stopped,
    Failed(BridgeError),
}

/// Read `pocagiAgent.run`'s result.
pub fn parse_result(json: &str) -> AgentOutcome {
    let Ok(r) = serde_json::from_str::<RawResult>(json) else {
        return AgentOutcome::Failed(BridgeError {
            code: Some("transient".to_owned()),
            message: "The agent sent an unreadable reply.".to_owned(),
            retry_after_ms: None,
        });
    };
    if let Some(e) = r.error {
        return AgentOutcome::Failed(BridgeError {
            code: e.code,
            message: e.message,
            retry_after_ms: e.retry_after_ms.map(|ms| ms.max(0.0) as u64),
        });
    }
    match r.stop_reason.as_str() {
        "aborted" => AgentOutcome::Stopped,
        _ => AgentOutcome::Done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_keep_plain_user_and_assistant_turns() {
        let req = r#"[{"role":"system","content":"be nice"},{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"where is send?"}]"#;
        let out: Vec<Value> = serde_json::from_str(&messages_json(req).unwrap()).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["role"], "user");
        assert_eq!(out[2]["content"], "where is send?");
    }

    #[test]
    fn a_turn_with_files_is_not_an_agent_turn() {
        let req = r#"[{"role":"user","content":[{"type":"text","text":"see file"}]}]"#;
        assert!(messages_json(req).is_none());
        assert!(messages_json("not json").is_none());
        assert!(messages_json("[]").is_none());
    }

    #[test]
    fn older_turns_with_files_are_dropped_not_the_whole_turn() {
        let req = r#"[{"role":"user","content":[{"type":"text","text":"old file"}]},{"role":"assistant","content":"ok"},{"role":"user","content":"now"}]"#;
        let out: Vec<Value> = serde_json::from_str(&messages_json(req).unwrap()).unwrap();
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn search_is_off_unless_settings_are_given() {
        let off: Value = serde_json::from_str(&options_json(None, &[])).unwrap();
        assert_eq!(off["search"], false);
        assert_eq!(off["maxTurns"], MAX_TURNS);
        let on: Value = serde_json::from_str(&options_json(
            Some(r#"{"mask":true}"#),
            &["send".to_owned()],
        ))
        .unwrap();
        assert_eq!(on["search"], true);
        assert_eq!(on["searchSettings"]["mask"], true);
        assert_eq!(on["targets"][0], "send");
    }

    #[test]
    fn events_parse() {
        assert_eq!(
            parse_event(r#"{"t":"text","text":"Hi"}"#),
            Some(AgentEvent::Text("Hi".into()))
        );
        assert_eq!(
            parse_event(r#"{"t":"tool","name":"highlight","phase":"start"}"#),
            Some(AgentEvent::ToolStart("highlight".into()))
        );
        assert_eq!(
            parse_event(r#"{"t":"tool","name":"click","phase":"end","ok":false}"#),
            Some(AgentEvent::ToolEnd {
                name: "click".into(),
                ok: false
            })
        );
        assert_eq!(parse_event(r#"{"t":"widget","node":{}}"#), None);
        assert_eq!(parse_event("{"), None);
    }

    #[test]
    fn results_parse() {
        assert_eq!(
            parse_result(r#"{"text":"x","stopReason":"stop","turns":1}"#),
            AgentOutcome::Done
        );
        assert_eq!(
            parse_result(r#"{"text":"","stopReason":"aborted","turns":1}"#),
            AgentOutcome::Stopped
        );
        match parse_result(
            r#"{"stopReason":"error","error":{"code":"rate_limited","message":"slow","retryAfterMs":3000}}"#,
        ) {
            AgentOutcome::Failed(e) => {
                assert_eq!(e.code.as_deref(), Some("rate_limited"));
                assert_eq!(e.retry_after_ms, Some(3000));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_result("nope"), AgentOutcome::Failed(_)));
    }

    #[test]
    fn tool_status_lines() {
        assert!(tool_status("click").contains("Click it"));
        assert_eq!(tool_status("odd"), "using odd…");
    }
}
