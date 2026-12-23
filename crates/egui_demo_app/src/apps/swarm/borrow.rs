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

/// The earlier exchanges that may go to a lender (security review H2). A borrowed turn carries only
/// what the lender needs to generate this reply: the system prompt and the conversation's chat text.
/// An exchange whose content came from the user's documents or attached files (`is_document`) is
/// left out unless the user opted in for this turn.
pub fn select_history<T>(exchanges: &[T], is_document: impl Fn(&T) -> bool, include_documents: bool) -> Vec<&T> {
    exchanges.iter().filter(|e| include_documents || !is_document(e)).collect()
}

thread_local! {
    /// Test hook: the message JSON of the borrowed turns this peer received as a lender (newest last).
    static RECEIVED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Record the messages JSON a lender is about to run (kept for the `test=1` debug snapshot only).
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn note_received(messages_json: &str) {
    RECEIVED.with(|r| {
        let mut r = r.borrow_mut();
        if r.len() >= 8 {
            r.remove(0);
        }
        r.push(messages_json.chars().take(20_000).collect());
    });
}

/// What this peer received as a lender, for the debug snapshot.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn received() -> Vec<String> {
    RECEIVED.with(|r| r.borrow().clone())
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
    fn history_for_a_lender_drops_document_exchanges_unless_opted_in() {
        let turns = [("chat a", false), ("what is Q3 payroll", true), ("chat b", false)];
        let kept = select_history(&turns, |t| t.1, false);
        assert_eq!(kept.iter().map(|t| t.0).collect::<Vec<_>>(), ["chat a", "chat b"]);
        let all = select_history(&turns, |t| t.1, true);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn lender_side_recorder_keeps_the_latest_turns() {
        for i in 0..10 {
            note_received(&format!("m{i}"));
        }
        let got = received();
        assert_eq!(got.len(), 8);
        assert_eq!(got.last().map(String::as_str), Some("m9"));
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
