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
/// On-screen voice helper (B5): the state machine.
#[allow(dead_code)]
pub mod helper_agent;
/// The helper's wiring: the `pocagiHelper` bridge, the chat app and the overlay.
/// Agent turns (B8): the chat side of the page's agent loop (`pocagiAgent`).
pub mod agent_turn;
pub mod helper_ui;
/// The helper's 3D mascot (B6): procedural mesh, pose from the helper state, glow callback.
pub mod mascot;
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
pub mod providers;
pub mod llm_errors;
pub mod web_search;
pub use chat_app::ChatApp;

pub mod landing;
/// "Help host pocagi" opt-in: consent text, caps, status line (view over `pocagiHosting`).
pub mod hosting_ui;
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

/// wasm-bindgen merges two imported functions with the same Rust name and signature even when their
/// `js_namespace` differs, so one bridge silently calls the other (this sent the share dialog's preview to
/// `pocagiDocs.preview` and the mock wallet's `call` to `pocagiCircles.call`). Every imported function name must
/// therefore be unique across namespaces; give clashing ones a prefixed Rust name plus `js_name`.
#[cfg(test)]
mod wasm_import_names {
    use std::collections::BTreeMap;

    fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push((p.display().to_string(), std::fs::read_to_string(&p).unwrap()));
            }
        }
    }

    #[test]
    fn imported_function_names_are_unique_across_namespaces() {
        let mut files = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut clashes = Vec::new();
        for (path, src) in &files {
            let mut ns: Option<String> = None;
            for line in src.lines() {
                let t = line.trim();
                if t.starts_with("#[wasm_bindgen(") {
                    ns = t.split("js_namespace = ").nth(1).map(|r| {
                        r.split([',', ')']).next().unwrap_or("").trim().to_owned()
                    });
                    continue;
                }
                let Some(ns_now) = ns.take() else { continue };
                let Some(rest) = t.strip_prefix("pub fn ").or_else(|| t.strip_prefix("fn ")) else { continue };
                let name = rest.split(['(', '<']).next().unwrap_or("").to_owned();
                if let Some((p0, n0)) = seen.get(&name) {
                    if *n0 != ns_now {
                        clashes.push(format!("{name}: {n0} ({p0}) vs {ns_now} ({path})"));
                    }
                } else {
                    seen.insert(name, (path.clone(), ns_now));
                }
            }
        }
        assert!(clashes.is_empty(), "same-name wasm imports in different namespaces: {clashes:#?}");
    }
}
