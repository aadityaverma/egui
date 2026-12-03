//! Generative UI chat: the local LLM's replies render as live egui widgets.
//!
//! See `pocagi/docs/superpowers/specs/2026-09-21-generative-ui-chat-design.md`.

pub mod app;
pub mod dsl;
pub mod prompt;
pub mod retry;
pub mod session;
pub mod widgets;
