//! Web search for a chat turn (off by default) and the "Sources" list under an answer.
//!
//! The bridge `globalThis.pocagiSearch.webSearch(query, optionsJson)` (pocagi
//! `ui/search`) masks the query, asks pocagi.com/search and returns the prompt
//! block with its source list. Only the typed query leaves the device.

// The bridge calls that use most of this exist only on the web.
#![cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]

use super::llm_errors::wait_text;
use super::providers::MaskMode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Shown next to the toggle.
pub const WHAT_IS_SENT: &str =
    "Sends only your question (personal data masked) to pocagi.com/search.";

/// One source, as `sourceList` builds it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceItem {
    pub n: u32,
    pub title: String,
    pub url: String,
    pub host: String,
    /// ISO-8601, when the result had one.
    pub date: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SearchProblem {
    pub code: String,
    pub message: String,
    pub retry_after_ms: Option<f64>,
}

/// What `webSearch` resolves to.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Outcome {
    /// The query as sent (masked).
    pub query: String,
    /// The text to add to the prompt ("" when there are no results).
    pub block: String,
    pub items: Vec<SourceItem>,
    pub errors: Vec<SearchProblem>,
}

/// Kept with a reply.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSources {
    pub query: String,
    pub items: Vec<SourceItem>,
    /// Problems in plain words.
    pub problems: Vec<String>,
}

pub fn options_json(mask: bool, mode: MaskMode, salt: &str) -> String {
    json!({
        "sources": ["searxng"],
        "mask": mask,
        "maskMode": mode.js(),
        "maskSalt": salt,
        "maxTokens": 600,
    })
    .to_string()
}

pub fn problem_text(p: &SearchProblem) -> String {
    match p.code.as_str() {
        "rate_limited" => match p.retry_after_ms {
            Some(ms) => format!(
                "Search is rate limited. Try again in {}.",
                wait_text(ms.max(0.0) as u64)
            ),
            None => "Search is rate limited. Try again later.".to_owned(),
        },
        "blocked" => format!("Blocked from search. {}", p.message),
        "auth_failed" => "Search rejected the key.".to_owned(),
        "timeout" | "transient" => "Search did not answer. Try again.".to_owned(),
        _ => format!("Search failed. {}", p.message),
    }
    .trim_end()
    .to_owned()
}

impl Outcome {
    pub fn sources(&self) -> WebSources {
        let mut problems: Vec<String> = Vec::new();
        for p in &self.errors {
            let text = problem_text(p);
            if !problems.contains(&text) {
                problems.push(text);
            }
        }
        if self.items.is_empty() && problems.is_empty() {
            problems.push("Search found nothing.".to_owned());
        }
        WebSources {
            query: self.query.clone(),
            items: self.items.clone(),
            problems,
        }
    }
}

/// Add the results block to the last user message of this request only
/// (not to the saved conversation), as the harness does.
pub fn append_block(request_json: &str, block: &str) -> String {
    let parsed: Result<Value, _> = serde_json::from_str(request_json);
    let Ok(mut messages) = parsed else {
        return request_json.to_owned();
    };
    if block.is_empty() {
        return request_json.to_owned();
    }
    let last_user = messages
        .as_array_mut()
        .and_then(|a| a.iter_mut().rev().find(|m| m["role"] == "user"));
    if let Some(m) = last_user {
        let content = m["content"].as_str().unwrap_or_default();
        m["content"] = Value::String(format!("{content}\n\n{block}"));
    }
    messages.to_string()
}

/// Only web links are made clickable.
pub fn is_web_link(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    u.starts_with("https://") || u.starts_with("http://")
}

/// "example.org · 2024-05-01".
pub fn detail_line(item: &SourceItem) -> String {
    let date = item.date.as_deref().and_then(|d| d.get(..10));
    match date {
        Some(d) if !item.host.is_empty() => format!("{} · {d}", item.host),
        Some(d) => d.to_owned(),
        None => item.host.clone(),
    }
}

/// Search problems, then the collapsed "Sources" list with links in a new tab.
pub fn sources_ui(ui: &mut egui::Ui, web: &WebSources) {
    for p in &web.problems {
        ui.colored_label(ui.visuals().warn_fg_color, p);
    }
    if web.items.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(format!("Sources ({})", web.items.len()))
        .id_salt("web_sources")
        .show(ui, |ui| {
            ui.weak(format!("Searched for: {}", web.query));
            for item in &web.items {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("[{}]", item.n));
                    if is_web_link(&item.url) {
                        ui.add(
                            egui::Hyperlink::from_label_and_url(&item.title, &item.url)
                                .open_in_new_tab(true),
                        );
                    } else {
                        ui.label(&item.title);
                    }
                    ui.weak(detail_line(item));
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = r#"{"query":"who won","block":"Web results ...","masked":{},
      "items":[{"n":1,"title":"Final","url":"https://a.org/x","host":"a.org","date":"2022-12-18T00:00:00.000Z","source":"searxng"},
               {"n":2,"title":"Other","url":"https://b.org","host":"b.org"}],
      "errors":[{"code":"blocked","message":"A result from c.org was blocked."},
                {"code":"rate_limited","message":"m","retryAfterMs":4000}]}"#;

    #[test]
    fn the_bridge_reply_becomes_a_source_list() {
        let o: Outcome = serde_json::from_str(REPLY).unwrap();
        let w = o.sources();
        assert_eq!(detail_line(&w.items[0]), "a.org · 2022-12-18");
        assert_eq!(detail_line(&w.items[1]), "b.org");
        assert_eq!(
            w.problems,
            [
                "Blocked from search. A result from c.org was blocked.",
                "Search is rate limited. Try again in 4 seconds."
            ]
        );
        assert_eq!(
            Outcome::default().sources().problems,
            ["Search found nothing."]
        );
    }

    #[test]
    fn the_block_goes_on_the_last_user_message_only() {
        let req = r#"[{"role":"user","content":"a"},{"role":"assistant","content":"b"},{"role":"user","content":"c","pinned":true}]"#;
        let v: Value = serde_json::from_str(&append_block(req, "BLOCK")).unwrap();
        assert_eq!(v[0]["content"], "a");
        assert_eq!(v[2]["content"], "c\n\nBLOCK");
        assert_eq!(v[2]["pinned"], true);
        assert_eq!(append_block(req, ""), req);
        assert_eq!(append_block("nonsense", "BLOCK"), "nonsense");
    }

    #[test]
    fn only_web_links_are_clickable_and_the_options_name_the_server() {
        assert!(is_web_link("https://a.org") && !is_web_link("javascript:alert(1)"));
        let v: Value = serde_json::from_str(&options_json(true, MaskMode::Redact, "ab")).unwrap();
        assert_eq!(v["sources"][0], "searxng");
        assert_eq!(v["maskMode"], "redact");
    }

    #[test]
    fn the_sources_render() {
        let o: Outcome = serde_json::from_str(REPLY).unwrap();
        let w = o.sources();
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| sources_ui(ui, &w));
    }
}
