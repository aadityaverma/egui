//! Cross-browser LLM swarm.
//!
//! Layering, outermost first:
//! - `swarm_demo` (sibling module) -- the draggable multi-session demo screen.
//! - `agent` -- decides what to take, and whether to answer or delegate it.
//! - `transport` -- moves [`proto::Envelope`]s between browsers.
//! - `proto` -- the protocol itself: pure, no I/O, no clock, host-testable.

pub mod agent;
pub mod fallback;

// libp2p is a wasm-target dependency of this crate.
#[cfg(target_arch = "wasm32")]
pub mod libp2p_relay;

// web-sys RTC bindings exist only on the web target.
pub mod proto;
pub mod transport;
#[cfg(target_arch = "wasm32")]
pub mod webrtc_mesh;
