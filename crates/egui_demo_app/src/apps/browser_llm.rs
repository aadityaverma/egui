use crate::apps::llm_errors::BridgeError;
use js_sys::Function;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = webllmSupported)]
    pub fn supported() -> Result<js_sys::Promise, JsValue>;

    #[wasm_bindgen(js_namespace = webllm, catch, js_name = initModel)]
    pub fn init_model(
        config_json: &str,
        on_progress: &Function,
    ) -> Result<js_sys::Promise, JsValue>;

    /// Load another model in a staging worker while the current one keeps
    /// answering; `hints_json` is `{"currentMB":..,"nextMB":..}`. Rejects (and
    /// keeps the old model) on failure.
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = switchModel)]
    pub fn switch_model(
        config_json: &str,
        on_progress: &Function,
        hints_json: &str,
    ) -> Result<js_sys::Promise, JsValue>;

    #[wasm_bindgen(js_namespace = webllm, catch)]
    pub fn generate(messages_json: &str, on_token: &Function) -> Result<js_sys::Promise, JsValue>;

    /// Same JS `generate`, with the third argument the UI harness reads
    /// (`{"ui":"json","constrain":true,...}`).
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = generate)]
    pub fn generate_with(
        messages_json: &str,
        on_token: &Function,
        options_json: &str,
    ) -> Result<js_sys::Promise, JsValue>;

    /// The chat messages (JSON) for one documents prompt: kind is
    /// `choice` | `answer` | `narrate` (pocagi `ui/prompt.js`).
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = docsPrompt)]
    fn docs_prompt_js(kind: &str, input_json: &str) -> Result<String, JsValue>;

    #[wasm_bindgen(js_namespace = webllm, catch, js_name = uiSystemPrompt)]
    fn ui_system_prompt_js(profile: &str) -> Result<String, JsValue>;

    /// The model picker's catalogue: JSON `{device, models}` (see `model_picker`).
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = listModels)]
    pub fn list_models() -> Result<js_sys::Promise, JsValue>;

    /// What actually loaded (`{engine, model}` JSON), or "" before a load.
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = loadedModel)]
    fn loaded_model_js() -> Result<String, JsValue>;

    #[wasm_bindgen(js_namespace = webllm, catch, js_name = lastContextInfo)]
    fn last_context_info_js() -> Result<String, JsValue>;

    /// Load from the bridge's single admission queue: (running + waiting) / cap.
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = queueLoad)]
    fn queue_load_js() -> Result<f32, JsValue>;

    #[wasm_bindgen(js_namespace = webllm, js_name = interruptGeneration)]
    pub fn interrupt_generation();

    #[wasm_bindgen(js_namespace = webllm, catch, js_name = unloadModel)]
    pub fn unload_model() -> Result<js_sys::Promise, JsValue>;

    /// NOT IN pocagi YET: which provider of a fallback chain answered last
    /// (JSON `{host, switched, code}`), or "".
    #[wasm_bindgen(js_namespace = webllm, catch, js_name = lastProviderInfo)]
    fn last_provider_info_js() -> Result<String, JsValue>;

    /// NOT IN pocagi YET: see `web_search` (the module) for the JSON.
    #[wasm_bindgen(js_namespace = pocagiSearch, catch, js_name = webSearch)]
    pub fn web_search(query: &str, options_json: &str) -> Result<js_sys::Promise, JsValue>;

    /// The agent loop (B8): can the loaded engine call tools?
    #[wasm_bindgen(js_namespace = pocagiAgent, catch, js_name = available)]
    fn agent_available_js() -> Result<bool, JsValue>;

    /// Run one agent turn; see `agent_turn` for the JSON. Resolves to the result JSON.
    #[wasm_bindgen(js_namespace = pocagiAgent, catch, js_name = run)]
    pub fn agent_run(
        messages_json: &str,
        options_json: &str,
        on_event: &Function,
    ) -> Result<js_sys::Promise, JsValue>;

    /// Abort the running agent turn.
    #[wasm_bindgen(js_namespace = pocagiAgent, catch, js_name = stop)]
    fn agent_stop_js() -> Result<(), JsValue>;
}

/// Whether agent turns can run (false on a bridge without `pocagiAgent`).
pub fn agent_available() -> bool {
    agent_available_js().unwrap_or(false)
}

/// Stop the agent turn, if any (a bridge without `pocagiAgent` has none).
pub fn agent_stop() {
    let _ = agent_stop_js();
}

/// Who answered the last request, or "" (also for a bridge without fallback support).
pub fn last_provider_info() -> String {
    last_provider_info_js().unwrap_or_default()
}

/// Whether the bridge has `lastProviderInfo`, which comes with fallback support.
pub fn fallback_supported() -> bool {
    last_provider_info_js().is_ok()
}

/// A rejected bridge promise: message plus the typed `code` / `retryAfterMs`
/// (`code` NOT forwarded by pocagi's worker yet).
pub fn bridge_error(value: &JsValue) -> BridgeError {
    use wasm_bindgen::JsCast as _;
    let read = |key: &str| js_sys::Reflect::get(value, &JsValue::from_str(key)).ok();
    let message = match value.dyn_ref::<js_sys::Error>() {
        Some(e) => String::from(e.message()),
        None => value.as_string().unwrap_or_else(|| format!("{value:?}")),
    };
    BridgeError {
        code: read("code").and_then(|v| v.as_string()),
        message,
        retry_after_ms: read("retryAfterMs")
            .and_then(|v| v.as_f64())
            .map(|ms| ms.max(0.0) as u64),
    }
}

/// Load reported by the bridge's single admission queue, or 0 for an older
/// bridge that does not expose it (pre-Stage 0 deploys).
pub fn queue_load() -> f32 {
    queue_load_js().unwrap_or(0.0)
}

/// The system prompt the harness prepends in UI mode, for read-only display.
/// An older bridge without `uiSystemPrompt` yields a short explanation instead
/// of an error.
pub fn ui_system_prompt(profile: &str) -> String {
    ui_system_prompt_js(profile).unwrap_or_else(|_| {
        "(this bridge does not expose uiSystemPrompt; rebuild pocagi's JS)".to_owned()
    })
}

/// What the worker actually loaded, or "" (also for an older bridge without it).
pub fn loaded_model() -> String {
    loaded_model_js().unwrap_or_default()
}

/// What the last request sent (`{used, budget, dropped, shortened}` JSON), or ""
/// (also for an older bridge without it).
pub fn last_context_info() -> String {
    last_context_info_js().unwrap_or_default()
}

/// Messages for a documents prompt, or why the bridge cannot build them.
pub fn docs_prompt(kind: &str, input_json: &str) -> Result<String, String> {
    docs_prompt_js(kind, input_json)
        .map_err(|e| format!("this bridge has no docsPrompt; rebuild pocagi's JS ({e:?})"))
}
