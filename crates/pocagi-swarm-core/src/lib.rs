//! Transport-neutral core of the pocagi swarm, shared by the egui/wasm app and the native
//! companion agent: wire protocol ([`proto`]), peer identity and signing ([`identity`]),
//! end-to-end sealing ([`crypto`]). Nothing here touches egui, web-sys or a network.
//!
//! Features: `swarm-signed` (enforce signatures), `swarm-sealed` (seal user content; implies
//! `swarm-signed`).

pub mod crypto;
pub mod identity;
pub mod proto;

/// OS randomness. Native uses getrandom 0.3; wasm uses getrandom 0.2 with its `js` feature,
/// which needs no `--cfg getrandom_backend` rustflag, so the crate builds for
/// `wasm32-unknown-unknown` with a bare `cargo check`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fill_random(buf: &mut [u8]) {
    getrandom_03::fill(buf).expect("OS random source unavailable");
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn fill_random(buf: &mut [u8]) {
    getrandom_02::getrandom(buf).expect("OS random source unavailable");
}
