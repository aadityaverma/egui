# egui demo app
This app demonstrates [`egui`](https://github.com/emilk/egui/) and [`eframe`](https://github.com/emilk/egui/tree/main/crates/eframe).

View the demo app online at <https://egui.rs>.

Run it locally with `cargo run --release -p egui_demo_app`.

`egui_demo_app` can be compiled to WASM and viewed in a browser locally with:

```sh
./scripts/start_server.sh &
./scripts/build_demo_web.sh --open
```

`egui_demo_app` uses [`egui_demo_lib`](https://github.com/emilk/egui/tree/main/crates/egui_demo_lib).


## Running with `wgpu` backend
`(cd egui_demo_app && cargo r --features wgpu)`


## LLM Chat: server providers and web search

The model picker offers this device (WebLLM), LFM3-Omni at `127.0.0.1:8091`, your own
OpenAI-compatible server, and the OpenRouter and NVIDIA free tiers (`src/apps/providers.rs`).
API keys stay in memory unless "Remember on this device" is ticked. Cloud hosts need
"Send my chats to a cloud provider", which is off by default.

### Missing on the pocagi (JS) side

The app already calls these; until they exist the features say so or stay quiet.

1. `pocagiSearch.webSearch(query: string, optionsJson: string): Promise<string>`.
   Options: `{sources: ["searxng"], mask, maskMode, maskSalt, maxTokens}`.
   Result JSON: `{query, block, items, errors}`: `query` as sent (masked), `block` and `items`
   from `sourcesBlock` (items mapped by `sourceList`, block at most `maxTokens`), `errors` as
   `[{code, message, retryAfterMs, domain}]`. It must run `createSearch` on the main thread.
2. `initModel` config with `fallback: [{baseUrl | preset, modelId | autoModel, apiKey, ...}]`:
   the worker should build `createFallbackChain` with `providers = [primary, ...fallback]`
   (primary = the top-level `baseUrl`/`preset`/`modelId`/`apiKey` fields) and pass
   `allowCloud`, `maskPII`, `maskMode`, `maskSalt` as the shared settings. Today the worker
   uses the primary only.
3. `webllm.lastProviderInfo(): string`: `{"host": "...", "switched": true}` when the last
   request moved to another provider, else `{"switched": false}` or `""`.
4. Errors rejected by `webllm.initModel` and `webllm.generate` need `.code` and
   `.retryAfterMs`. The worker posts only `name: message`, so egui currently guesses the code
   from the message text.

Also worth fixing there: `webllm_bridge.js` keeps the last config (with the API key) in
`lastConfigJson` after `unloadModel`; clear it on unload.
