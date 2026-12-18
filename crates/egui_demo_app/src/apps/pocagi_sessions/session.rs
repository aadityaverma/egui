//! A chat session: transcript, streaming reveal, and the state block that
//! carries widget values back to the model.

// Built and unit-tested but not wired into the running app yet.
#![cfg_attr(not(test), expect(dead_code))]

use super::dsl::{self, Accepted, RejectedTag};
use super::widgets::WidgetInstance;
use crate::apps::llm::{SessionId, SessionWindow};

/// Cap on both what is sent to the model and what is persisted, so
/// `localStorage` cannot grow without bound.
pub const HISTORY_LIMIT: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum Role {
    User,
    Assistant,
    System,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct ChatMessage {
    pub role: Role,
    /// Prose only. Tag text is stripped and never shown.
    pub content: String,
    pub widgets: Vec<WidgetInstance>,
    /// Captured for the debug panel, never the transcript.
    pub rejected: Vec<RejectedTag>,
    /// A tag is open in the stream: keep showing the waiting indicator.
    pub pending: bool,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            widgets: Vec::new(),
            rejected: Vec::new(),
            pending: false,
        }
    }

    pub fn assistant_empty() -> Self {
        Self {
            role: Role::Assistant,
            content: String::new(),
            widgets: Vec::new(),
            rejected: Vec::new(),
            pending: false,
        }
    }
}

/// What the user is allowed to see of a partially-streamed reply.
///
/// The unit of reveal is one complete, validated tag: prose streams freely, but
/// from the first `[` onwards nothing appears until a tag closes *and* passes
/// validation. That is what stops `[slider label="Tem` ever reaching the screen.
pub struct Revealed {
    pub prose: String,
    pub widgets: Vec<Accepted>,
    pub rejected: Vec<RejectedTag>,
    pub waiting: bool,
}

pub fn reveal(raw: &str) -> Revealed {
    let parsed = dsl::parse(raw);
    let (widgets, rejected) = dsl::validate_all(&parsed.tags);
    Revealed {
        prose: parsed.prose,
        widgets,
        rejected,
        waiting: parsed.pending,
    }
}

/// True if a finished reply should be retried rather than shown.
///
/// A reply with no tags at all is a perfectly normal outcome -- the user may
/// simply have asked a question. Only a reply that *tried* to emit widgets and
/// produced nothing valid is worth another attempt.
pub fn should_retry(revealed: &Revealed) -> bool {
    revealed.widgets.is_empty() && !revealed.rejected.is_empty()
}

#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
pub struct ChatSession {
    /// Window chrome is shared with the rest of the LLM features rather than
    /// reimplemented here.
    pub window: SessionWindow,
    pub draft: String,
    pub messages: Vec<ChatMessage>,
    /// Raw stream for the in-flight assistant reply, before reveal.
    /// Never persisted: a reload must not come back mid-reply, claiming a
    /// generation is still in flight when the worker is gone.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub streaming: Option<String>,
    pub status: String,
}

impl ChatSession {
    pub fn new(id: SessionId) -> Self {
        Self {
            window: SessionWindow::new(id),
            draft: String::new(),
            messages: Vec::new(),
            streaming: None,
            status: String::new(),
        }
    }

    #[inline]
    pub fn id(&self) -> SessionId {
        self.window.id
    }

    /// Values of every live widget in the session, newest message last.
    ///
    /// Sent with the next turn so the model can see what the user did to the UI
    /// it generated.
    pub fn state_block(&self) -> String {
        let mut lines = Vec::new();
        for message in &self.messages {
            for w in &message.widgets {
                lines.push(w.state_line());
            }
        }
        if lines.is_empty() {
            return String::new();
        }
        format!("Current UI state:\n{}", lines.join("\n"))
    }

    /// The last `HISTORY_LIMIT` messages, as prose, for the model.
    pub fn history(&self) -> Vec<(Role, String)> {
        self.messages
            .iter()
            .rev()
            .take(HISTORY_LIMIT)
            .rev()
            .map(|m| (m.role, m.content.clone()))
            .collect()
    }

    pub fn push_user(&mut self, text: String) {
        self.messages.push(ChatMessage::user(text));
        self.trim();
    }

    fn trim(&mut self) {
        if self.messages.len() > HISTORY_LIMIT {
            let excess = self.messages.len() - HISTORY_LIMIT;
            self.messages.drain(0..excess);
        }
    }

    pub fn begin_stream(&mut self) {
        self.streaming = Some(String::new());
        self.messages.push(ChatMessage::assistant_empty());
        self.trim();
    }

    pub fn push_token(&mut self, token: &str) {
        let Some(raw) = self.streaming.as_mut() else {
            return;
        };
        raw.push_str(token);
        let revealed = reveal(raw);
        if let Some(last) = self.messages.last_mut() {
            last.content = revealed.prose;
            last.pending = revealed.waiting;
            // Widgets are rebuilt from scratch each token, but a widget the user
            // has already touched must keep its value -- rebuilding would snap a
            // dragged slider back to the generated default.
            let existing: std::collections::HashMap<String, WidgetInstance> =
                last.widgets.drain(..).map(|w| (w.id.clone(), w)).collect();
            last.widgets = revealed
                .widgets
                .into_iter()
                .map(|a| match existing.get(&a.id) {
                    Some(prev) if prev.source == a.source => prev.clone(),
                    _ => WidgetInstance::from_accepted(a),
                })
                .collect();
            last.rejected = revealed.rejected;
        }
    }

    /// Finish the stream. Returns the reveal so the caller can decide to retry.
    pub fn end_stream(&mut self) -> Option<Revealed> {
        let raw = self.streaming.take()?;
        let revealed = reveal(&raw);
        if let Some(last) = self.messages.last_mut() {
            last.pending = false;
        }
        Some(revealed)
    }

    /// Give up after the retry budget: show the prose, drop the tags entirely.
    /// A reply without widgets is a normal outcome, not an error.
    pub fn degrade_to_prose(&mut self) {
        if let Some(last) = self.messages.last_mut() {
            last.widgets.clear();
            last.pending = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_streams_before_any_tag_appears() {
        let r = reveal("Here is a volume control");
        assert_eq!(r.prose, "Here is a volume control");
        assert!(!r.waiting);
        assert!(r.widgets.is_empty());
    }

    #[test]
    fn a_partial_tag_is_withheld_and_marks_waiting() {
        let r = reveal("Sure:\n[slider label=\"Tem");
        assert_eq!(r.prose, "Sure:");
        assert!(r.widgets.is_empty());
        assert!(r.waiting);
        assert!(
            !r.prose.contains('['),
            "raw tag text must never reach the transcript"
        );
    }

    #[test]
    fn a_tag_appears_only_once_closed_and_valid() {
        let partial = reveal(r#"[slider label="Volume" min=0 max=1"#);
        assert!(partial.widgets.is_empty());

        let complete = reveal(r#"[slider label="Volume" min=0 max=1 value=0.5]"#);
        assert_eq!(complete.widgets.len(), 1);
        assert!(!complete.waiting);
    }

    #[test]
    fn an_invalid_completed_tag_is_dropped_silently() {
        let r = reveal(r#"[dropdown label="Size"]"#);
        assert!(r.widgets.is_empty());
        assert_eq!(r.rejected.len(), 1, "captured for the debug panel");
        assert!(r.prose.is_empty(), "and never shown as prose");
    }

    #[test]
    fn a_reply_with_no_tags_is_not_retried() {
        let r = reveal("I can't do that.");
        assert!(!should_retry(&r), "a prose answer is a normal outcome");
    }

    #[test]
    fn a_reply_whose_tags_all_failed_is_retried() {
        let r = reveal("[dropdown label=\"a\"]\n[widget label=\"b\"]");
        assert!(should_retry(&r));
    }

    #[test]
    fn a_reply_with_one_good_tag_is_kept() {
        let r = reveal("[dropdown label=\"a\"]\n[button label=\"Go\"]");
        assert!(
            !should_retry(&r),
            "partial success beats another 8-30 s wait"
        );
    }

    #[test]
    fn a_dragged_slider_keeps_its_value_as_more_tokens_arrive() {
        let mut s = ChatSession::new(1);
        s.begin_stream();
        s.push_token(r#"[slider label="Volume" min=0 max=1 value=0.5]"#);

        // User drags it before the reply finishes.
        if let Some(w) = s.messages.last_mut().and_then(|m| m.widgets.first_mut()) {
            w.state = super::super::widgets::WidgetState::Num(0.9);
        }

        s.push_token("\n[button label=\"Go\"]");
        let widgets = &s.messages.last().expect("message").widgets;
        assert_eq!(widgets.len(), 2);
        assert_eq!(
            widgets[0].state,
            super::super::widgets::WidgetState::Num(0.9),
            "rebuilding on each token must not snap a dragged slider back"
        );
    }

    #[test]
    fn state_block_reads_back_every_widget() {
        let mut s = ChatSession::new(1);
        s.begin_stream();
        s.push_token(r#"[slider label="Temperature" min=0 max=1 value=0.72][checkbox label="Dark mode" value=true]"#);
        s.end_stream();
        let block = s.state_block();
        assert!(block.starts_with("Current UI state:"));
        assert!(block.contains("- temperature (slider) = 0.72"));
        assert!(block.contains("- dark_mode (checkbox) = true"));
    }

    #[test]
    fn state_block_is_empty_when_nothing_was_generated() {
        let s = ChatSession::new(1);
        assert!(s.state_block().is_empty(), "do not send an empty header");
    }

    #[test]
    fn history_is_capped() {
        let mut s = ChatSession::new(1);
        for i in 0..30 {
            s.push_user(format!("msg {i}"));
        }
        assert_eq!(s.messages.len(), HISTORY_LIMIT);
        assert_eq!(s.history().len(), HISTORY_LIMIT);
        assert_eq!(s.messages[0].content, "msg 10", "oldest are dropped first");
    }

    #[test]
    fn degrading_drops_widgets_but_keeps_the_prose() {
        let mut s = ChatSession::new(1);
        s.begin_stream();
        s.push_token("Here you go:\n[button label=\"Go\"]");
        s.end_stream();
        s.degrade_to_prose();
        let last = s.messages.last().expect("message");
        assert_eq!(last.content, "Here you go:");
        assert!(last.widgets.is_empty());
    }
}
