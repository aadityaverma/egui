#[cfg(all(feature = "glow", not(feature = "wgpu")))]
mod custom3d_glow;

#[cfg(feature = "wgpu")]
mod custom3d_wgpu;

mod fractal_clock;

#[cfg(feature = "http")]
mod http_app;

#[cfg(feature = "image_viewer")]
mod image_viewer;

#[cfg(feature = "image_viewer")]
pub use image_viewer::ImageViewer;

#[cfg(all(feature = "glow", not(feature = "wgpu")))]
pub use custom3d_glow::Custom3d;

#[cfg(feature = "wgpu")]
pub use custom3d_wgpu::Custom3d;

pub use fractal_clock::FractalClock;

#[cfg(feature = "http")]
pub use http_app::HttpApp;

// Binds JS via wasm-bindgen, so it only exists on the web target. Without this
// gate the crate does not compile on the host and `cargo test` cannot run.
#[cfg(target_arch = "wasm32")]
pub mod browser_llm;

mod chat_app;
/// Bindings and shapes for the documents feature's JS bridge (`pocagiDocs`).
pub mod docs_bridge;
#[cfg(feature = "swarm-paid")]
pub mod billing_bridge;
pub mod docs_chat;
/// Benchmarking circles section (a view over `pocagiCircles`).
pub mod circles_ui;
/// The Documents side panel (file list, previews, citation opening).
pub mod docs_panel;
/// "Make an app from this sheet": the sheet-to-app builder dialog (lane A4).
pub mod app_export_ui;
/// Share an analysis: the chat's Share dialog and the `#share=` viewer.
pub mod share_ui;
mod chat_swarm;
pub mod shared_widgets;
pub mod model_picker;
pub use chat_app::ChatApp;

pub mod landing;
pub use landing::LandingApp;

pub mod cv_app;
pub use cv_app::CvApp;

pub mod pocagi_sessions;
pub mod swarm;
pub mod team_rooms;
mod swarm_demo;
mod swarm_files;
pub mod ui_nodes;
pub use swarm_demo::SwarmDemo;

mod p2p_chat;
pub use p2p_chat::P2pChatApp;

pub mod llm;
