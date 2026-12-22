//! Bindings to `globalThis.pocagiDocs` (pocagi `src/docs/api.js`, the docs
//! worker's main-thread client) and the shapes it returns.
//!
//! Contract owned by the orchestrator: lanes I (Documents panel) and J (chat
//! flow) both use it and must not change it; ask instead. The JSON shapes
//! mirror `src/docs/api.js` (API_VERSION 1). Unknown fields are ignored so the
//! JS side can add fields without breaking older wasm.

use serde::{Deserialize, Serialize};

#[cfg(target_arch = "wasm32")]
pub mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn ready() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn add(name: &str, bytes: &[u8]) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch, js_name = pickFiles)]
        pub fn pick_files() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn list() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn remove(id: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch, js_name = setFlags)]
        pub fn set_flags(id: &str, flags_json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn preview(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn cards(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn search(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn resolve(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn run(json: &str) -> Result<js_sys::Promise, JsValue>;
        /// A peer's question `{q, from}`, answered here under the owner's policy.
        #[wasm_bindgen(js_namespace = pocagiDocs, catch, js_name = answerPeer)]
        pub fn answer_peer(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiDocs, catch, js_name = peerLog)]
        pub fn peer_log() -> Result<js_sys::Promise, JsValue>;
        /// Audit a spreadsheet: `{findings: [...]}` (pocagi `src/docs/formula/audit.js`).
        #[wasm_bindgen(js_namespace = pocagiDocs, catch)]
        pub fn audit(id: &str) -> Result<js_sys::Promise, JsValue>;
    }

    /// Await a bridge promise that resolves to a string (JSON or an id).
    pub async fn text(p: Result<js_sys::Promise, JsValue>) -> Result<String, String> {
        let p = p.map_err(|e| format!("{e:?}"))?;
        let v = wasm_bindgen_futures::JsFuture::from(p)
            .await
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))?;
        Ok(v.as_string().unwrap_or_default())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Flags {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, rename = "shareAnswers")]
    pub share_answers: bool,
    #[serde(default, rename = "shareName")]
    pub share_name: bool,
    /// Peers may get raw rows (at most 20). Default: aggregates only.
    #[serde(default, rename = "allowRows")]
    pub allow_rows: bool,
    /// Peers may ask what-if questions.
    #[serde(default, rename = "allowWhatIf")]
    pub allow_what_if: bool,
    /// Column allowlist for peers; empty means no column limit.
    #[serde(default)]
    pub columns: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct IssueCounts {
    #[serde(default)]
    pub info: u32,
    #[serde(default)]
    pub warning: u32,
    #[serde(default)]
    pub error: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Issue {
    pub level: String,
    pub message: String,
    #[serde(default)]
    pub r#where: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct WorkbookInfo {
    #[serde(default)]
    pub sheets: u32,
    #[serde(default)]
    pub tables: u32,
    #[serde(default)]
    pub formulas: u32,
    #[serde(default, rename = "matchRate")]
    pub match_rate: Option<f64>,
    /// Distinct column names across the tables, for the peer allowlist picker.
    #[serde(default)]
    pub columns: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct DocumentInfo {
    #[serde(default)]
    pub pages: Option<u32>,
    #[serde(default)]
    pub blocks: u32,
    #[serde(default, rename = "ocrPages")]
    pub ocr_pages: Option<u32>,
}

/// One row of the Documents panel (`list()`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct FileStatus {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub size: u64,
    /// queued | parsing | ocr | indexing | embedding | ready | error
    pub stage: String,
    #[serde(default)]
    pub progress: f32,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub issues: IssueCounts,
    #[serde(default, rename = "issueList")]
    pub issue_list: Vec<Issue>,
    #[serde(default)]
    pub flags: Flags,
    #[serde(default)]
    pub workbook: Option<WorkbookInfo>,
    #[serde(default)]
    pub document: Option<DocumentInfo>,
    #[serde(default)]
    pub semantic: bool,
}

/// One audit finding (`audit(id)`): a formula or structure problem found in a workbook.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Finding {
    /// circular | external-link | ref-error | hard-coded | pattern-break | total-range | hidden | truncated
    #[serde(default)]
    pub check: String,
    /// error | warning | info
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub sheet: String,
    #[serde(default)]
    pub cells: Vec<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub evidence: serde_json::Value,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct AuditReport {
    #[serde(default)]
    pub findings: Vec<Finding>,
}

/// What a citation chip points at.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Source {
    pub file: String,
    pub name: String,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub block: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Column {
    pub name: String,
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Passage {
    pub file: String,
    pub name: String,
    pub block: String,
    pub text: String,
    #[serde(default)]
    pub prov: serde_json::Value,
    #[serde(default)]
    pub score: f64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Card {
    pub file: String,
    pub name: String,
    #[serde(default)]
    pub table: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct SearchResult {
    #[serde(default)]
    pub passages: Vec<Passage>,
    #[serde(default)]
    pub cards: Vec<Card>,
    #[serde(default)]
    pub semantic: bool,
}

/// A query's result (`run()`). `query`-specific extras stay as raw JSON.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct QueryResult {
    pub kind: String,
    #[serde(default)]
    pub columns: Vec<Column>,
    #[serde(default)]
    pub rows: Vec<Vec<serde_json::Value>>,
    #[serde(default, rename = "totalRows")]
    pub total_rows: u64,
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub whatif: Option<serde_json::Value>,
    #[serde(default)]
    pub explain: Option<serde_json::Value>,
    #[serde(default)]
    pub passages: Vec<Passage>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Candidate {
    /// A Query object, passed back to `run()` unchanged.
    pub query: serde_json::Value,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub why: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Resolution {
    /// doc | data | cell | whatif
    pub route: String,
    #[serde(default)]
    pub candidates: Vec<Candidate>,
    #[serde(default)]
    pub decided: bool,
    #[serde(default)]
    pub ask: Option<String>,
}

/// A citation in a peer's answer. It points at someone else's file: never an id, never openable here.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct PeerCitation {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub section: Option<String>,
}

/// `answerPeer()`'s result. Unknown fields (a rows array, say) are dropped on parse, on purpose.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct PeerAnswer {
    #[serde(default)]
    pub answer: String,
    #[serde(default)]
    pub citations: Vec<PeerCitation>,
    #[serde(default)]
    pub refused: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// One row of `peerLog()`: a request a peer made to this browser.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct PeerLogEntry {
    #[serde(default)]
    pub at: f64,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub outcome: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_parse_from_the_js_contract_and_ignore_new_fields() {
        let f: FileStatus = serde_json::from_str(
            r#"{"id":"ab","name":"s.xlsx","kind":"xlsx","size":10,"stage":"ready","progress":1,
                "issues":{"info":1,"warning":0,"error":0},"flags":{"enabled":true,"shareAnswers":false,"shareName":false},
                "workbook":{"sheets":2,"tables":3,"formulas":9,"matchRate":0.98},"semantic":true,"future":1}"#,
        )
        .unwrap();
        assert_eq!(f.workbook.unwrap().match_rate, Some(0.98));
        assert!(f.flags.enabled);

        let r: Resolution = serde_json::from_str(
            r#"{"route":"data","decided":false,"candidates":[{"query":{"kind":"table","file":"ab","table":"Sales!A1:F9"},"score":0.7,"why":"Revenue by Region"}]}"#,
        )
        .unwrap();
        assert_eq!(r.candidates[0].query["kind"], "table");

        let q: QueryResult = serde_json::from_str(
            r#"{"kind":"table","columns":[{"name":"Region","type":"text"}],"rows":[["West",12.5]],"totalRows":1,
                "sources":[{"file":"ab","name":"s.xlsx","ref":"Sales!B2:B40"}],"notes":[]}"#,
        )
        .unwrap();
        assert_eq!(q.sources[0].r#ref.as_deref(), Some("Sales!B2:B40"));
    }
}
