# pocagi branch

This branch of egui carries the app side of [pocagi](https://github.com/aadityaverma/pocagi)
(live at [pocagi.com](https://pocagi.com), CV tab at [adityav.dev](https://adityav.dev)), all in
`crates/egui_demo_app/src/apps/`:

- `ui_nodes/` — validator, markdown → `LayoutJob`, and renderers for 37 model-generated node types,
  including `egui_plot` charts, `egui_graphs` graphs, a port of `egui-cfg` and bubble packing.
- `chat_app.rs`, `browser_llm.rs`, `llm/` — the in-browser LLM chat (WebLLM bridge) and flows.
- `swarm/`, `swarm_demo.rs`, `p2p_chat.rs` — peer-to-peer transports (WebSocket hub, libp2p, WebRTC).
- `cv_app.rs` — the CV tab, rendered from `pocagi/cv/cv.json`.

It expects the pocagi repo checked out next to it (`../pocagi`): fixtures and the CV are
`include_str!`-ed from there. Build with `../pocagi/build.sh`.

Deployment details are placeholders in this public copy (e.g. `<tailnet>`).
