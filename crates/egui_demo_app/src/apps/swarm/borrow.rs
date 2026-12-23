//! "Borrow a peer's GPU": a chat turn carried to a team-room peer that runs it on its own
//! WebGPU model, with the caller's own messages and decoding options (so grammar-constrained
//! generative UI still works for a browser that has no WebGPU).
//!
//! On the wire it is an ordinary task whose text starts with [`BORROW_MARKER`] followed by
//! `{"m": <messages json>, "o": <options json or "">}`. An old peer that does not know the marker
//! simply answers the JSON as a question; the borrower then sees an unusable answer and may fall
//! back. Sealed when `swarm-sealed` is on, like every task.

/// First characters of a borrowed turn.
pub const BORROW_MARKER: &str = "[[swarm:borrow]] ";

/// Wrap a chat request (messages JSON) and the caller's decoding options for a lender.
pub fn mark(messages_json: &str, options_json: Option<&str>) -> String {
    let body = serde_json::json!({ "m": messages_json, "o": options_json.unwrap_or("") });
    format!("{BORROW_MARKER}{body}")
}

/// `(messages_json, options_json)` of a borrowed turn found anywhere in `text`
/// (the agent may put context before the task text).
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn strip(text: &str) -> Option<(String, Option<String>)> {
    let at = text.find(BORROW_MARKER)?;
    let body = &text[at + BORROW_MARKER.len()..];
    let v: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let m = v.get("m")?.as_str()?.to_owned();
    let o = v.get("o").and_then(|o| o.as_str()).filter(|o| !o.is_empty()).map(str::to_owned);
    Some((m, o))
}

/// The last user message of a messages JSON (the test model echoes it).
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn last_user_text(messages_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(messages_json).ok()?;
    v.as_array()?
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content")?.as_str().map(str::to_owned))
}

/// Is this task text a borrowed turn?
pub fn is_borrowed(text: &str) -> bool {
    text.contains(BORROW_MARKER)
}

/// `text` as a person should read it (the JSON request is not for display).
pub fn for_display(text: &str) -> &str {
    if is_borrowed(text) { "(borrowed GPU turn)" } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_and_without_options() {
        let msgs = r#"[{"role":"user","content":"hi \"there\""}]"#;
        let w = mark(msgs, Some(r#"{"ui":"json"}"#));
        assert!(is_borrowed(&w));
        assert_eq!(strip(&w), Some((msgs.to_owned(), Some(r#"{"ui":"json"}"#.to_owned()))));
        assert_eq!(strip(&mark(msgs, None)), Some((msgs.to_owned(), None)));
        assert_eq!(strip(&format!("context\n{w}")).map(|x| x.0), Some(msgs.to_owned()));
    }

    #[test]
    fn last_user_message() {
        assert_eq!(last_user_text(r#"[{"role":"system","content":"s"},{"role":"user","content":"a"},{"role":"user","content":"b"}]"#).as_deref(), Some("b"));
        assert_eq!(last_user_text("nope"), None);
    }

    #[test]
    fn plain_text_and_junk_are_not_borrowed() {
        assert!(!is_borrowed("what is 2+2?"));
        assert_eq!(strip("what is 2+2?"), None);
        assert_eq!(strip(&format!("{BORROW_MARKER}not json")), None);
        assert_eq!(for_display("hello"), "hello");
        assert_eq!(for_display(&mark("[]", None)), "(borrowed GPU turn)");
    }
}
