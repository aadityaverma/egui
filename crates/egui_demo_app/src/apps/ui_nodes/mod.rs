//! Model-driven UI: a JSON array of nodes from the local LLM becomes egui widgets.
//!
//! The contract lives in `pocagi/docs/ui-node-contract.md`; the golden cases in
//! `pocagi/test/fixtures/ui_nodes_cases.json` are shared with the JS harness, so
//! both validators must agree. Everything here except [`render`] and
//! [`markdown::to_layout_job`] is pure Rust and runs under plain `cargo test`.

pub mod bubbles;
pub mod cfg_view;
pub mod changes;
pub mod charts;
pub mod formula;
pub mod gallery;
pub mod graphs;
pub mod markdown;
pub mod model;
pub mod render;
pub mod request;
pub mod retrieve;
pub mod stream;
pub mod validate;

pub use model::Issue;
pub use render::{Interaction, NodeInstance, show_nodes};
pub use validate::parse_and_validate;
