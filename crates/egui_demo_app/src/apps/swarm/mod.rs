//! Cross-browser LLM swarm.
//!
//! Layering, outermost first:
//! - `swarm_demo` (sibling module) -- the draggable multi-session demo screen.
//! - `agent` -- decides what to take, and whether to answer or delegate it.
//! - `transport` -- moves [`proto::Envelope`]s between browsers.
//! - `proto` -- the protocol itself: pure, no I/O, no clock, host-testable.

pub mod agent;
pub mod borrow;
// Paid Priority lane (mock credits): vouchers, receipts, buckets. Pure, no I/O.
#[cfg(feature = "swarm-paid")]
pub mod billing;
#[cfg(feature = "swarm-paid")]
pub mod paid;
#[cfg(feature = "swarm-paid")]
pub mod reputation;
pub mod context;
pub mod docs_remote;
pub mod files;
pub mod fallback;
pub mod merge;

#[cfg(feature = "swarm-leases")]
pub mod fault;

// Stage 1: offer/assign/lease policy, behind a flag so the live path stays put.
#[cfg(feature = "swarm-leases")]
pub mod leases;

// libp2p is a wasm-target dependency of this crate.
#[cfg(target_arch = "wasm32")]
pub mod libp2p_relay;

// web-sys RTC bindings exist only on the web target.
pub use pocagi_swarm_core::{crypto, identity, proto};
pub mod stream;
#[cfg(target_arch = "wasm32")]
pub mod ticker;
pub mod transport;
#[cfg(target_arch = "wasm32")]
pub mod webrtc_mesh;
