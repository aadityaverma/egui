//! Share an analysis (lane A2-ui): the "Share" dialog of the chat and the read-only viewer of a `#share=` link.
//!
//! Everything that touches the user's files happens in JS: `globalThis.pocagiShare` (pocagi `src/share_bridge.js`)
//! redacts through the docs worker's peer gate, signs, encrypts and uploads / publishes. This module only shows
//! what the bridge returns: the dialog renders the signed envelope the bridge will publish (the same renderer the
//! viewer uses, so "what you see is what is shared"), and the viewer renders a verified envelope read-only.
//! Spec: `specs/A2-share-format-v1.md` sections 2.1, 3, 4, 5.
//!
//! Pure parts (link parsing, envelope -> displayable document, reply shapes) are plain Rust and tested on the host;
//! only the bridge calls are wasm-only.

// The viewer and the bridge ops are only constructed from the web build (wrap_app's `#share=` route, the wasm bridge).
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use crate::apps::ui_nodes::{
    model::Node,
    render::{NodeInstance, show_nodes},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

/// Shown verbatim at publish time and in the dialog when the peer-to-peer target is chosen (spec section 4).
pub const P2P_CAVEAT: &str = "This link works only while your browser tab (or another device that has opened it) is online. If you close this tab, people may not be able to open it. Use the encrypted link on pocagi.com for something that must stay available.";
pub const LINK_WARNING: &str = "Anyone who has the whole link can read this share.";
pub const HTML_WARNING: &str = "Anyone who gets this file can read it.";
pub const VALID_TEXT: &str = "Signature valid. Not changed since signing.";
pub const UNKNOWN_SIGNER: &str = "Signed by a peer you have not met.";

/// Node types a share may contain (spec 1.1). The JS validator enforces the same list; the reader drops the rest.
pub const ALLOWED_NODES: [&str; 22] = [
    "text", "heading", "badge", "callout", "stat", "kv", "table", "chart", "bars", "boxplot", "band", "tabs", "tree",
    "section", "divider", "slider", "number", "combo", "radio", "checkbox", "switch", "date",
];

// ------------------------------------------------------------------------------------------------ links

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// `s1`: encrypted blob on pocagi.com.
    Server,
    /// `p1`: Helia CID.
    Peer,
    /// A `#share=` fragment that is not shaped like a link.
    Invalid,
}

/// A `#share=<kind>.<id>.<key>` fragment found in the address bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareRef {
    pub kind: LinkKind,
    /// The whole fragment including `#share=`, handed to `pocagiShare.open` (which parses it strictly).
    pub text: String,
}

impl ShareRef {
    /// `hash` is `location.hash` (with or without the leading `#`). `None` when it is not a share fragment at all.
    pub fn from_hash(hash: &str) -> Option<Self> {
        let body = hash.strip_prefix('#').unwrap_or(hash).strip_prefix("share=")?;
        let url_safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let parts: Vec<&str> = body.split('.').collect();
        let kind = match parts.as_slice() {
            [k, id, key] if url_safe(id) && url_safe(key) => match *k {
                "s1" => LinkKind::Server,
                "p1" => LinkKind::Peer,
                _ => LinkKind::Invalid,
            },
            _ => LinkKind::Invalid,
        };
        Some(Self { kind, text: format!("#share={body}") })
    }
}

// ------------------------------------------------------------------------------------------------ shapes

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sizes {
    pub json: u64,
    pub encrypted: u64,
    #[serde(rename = "fitsServer")]
    pub fits_server: bool,
    #[serde(rename = "fitsHelia")]
    pub fits_helia: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct PreviewInfo {
    pub summary: String,
    #[serde(rename = "removedSummary")]
    pub removed_summary: String,
    pub sizes: Sizes,
    pub raw: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Signer {
    #[serde(rename = "peerId")]
    pub peer_id: String,
}

/// `pocagiShare.preview` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PreviewReply {
    pub ok: bool,
    pub errors: Vec<String>,
    pub envelope: Value,
    pub preview: PreviewInfo,
    pub signer: Signer,
}

/// `pocagiShare.publish` / `exportHtml` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PublishReply {
    pub ok: bool,
    pub error: String,
    pub target: String,
    /// Server copy id (server target only): what `remove` deletes.
    pub id: String,
    pub link: String,
    pub bytes: u64,
    pub filename: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<String>,
}

/// One encrypted link this browser published (`pocagiShare.mine`); the delete token stays on the JS side.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct MyShare {
    pub id: String,
    pub title: String,
    #[serde(rename = "publishedAt")]
    pub published_at: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
}

/// `pocagiShare.mine` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MineReply {
    pub ok: bool,
    pub shares: Vec<MyShare>,
}

/// `pocagiShare.remove` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RemoveReply {
    pub ok: bool,
    pub error: String,
    pub id: String,
    /// The server no longer had it (expired or already deleted).
    pub gone: bool,
}

pub const DELETE_CONFIRM: &str = "Delete the copy on pocagi.com? Anyone who has the link will no longer be able to open it. This cannot be undone.";

/// `2026-12-23T10:00:00Z` -> `2026-12-23` (the list shows dates only).
pub fn day(ts: &str) -> &str {
    ts.get(..10).unwrap_or(ts)
}

/// `pocagiShare.open` reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OpenReply {
    pub ok: bool,
    /// valid | bad | unsigned | newer | invalid | error
    pub state: String,
    #[serde(rename = "peerId")]
    pub peer_id: String,
    pub envelope: Value,
    pub code: String,
    pub message: String,
    pub question: String,
    pub summary: String,
}

/// What the dialog and the viewer draw: the display subset of an envelope. Strings are plain text.
#[derive(Clone, Debug, Default)]
pub struct ShareDoc {
    pub question: String,
    pub created: String,
    pub build: String,
    pub nodes: Vec<NodeInstance>,
    /// Elements the reader dropped (a type outside the allowed list, or one that did not parse).
    pub hidden: usize,
    /// `(label, ref)` of each citation.
    pub citations: Vec<(String, Option<String>)>,
    pub notes: Vec<String>,
    pub inputs: Vec<(String, f64)>,
}

impl ShareDoc {
    pub fn from_envelope(env: &Value) -> Option<Self> {
        let obj = env.as_object()?;
        let s = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        let mut doc = Self {
            question: s("question")?,
            created: s("createdAt").unwrap_or_default(),
            build: obj.get("app").and_then(|a| a.get("build")).and_then(Value::as_str).unwrap_or_default().to_owned(),
            ..Self::default()
        };
        let mut nodes = Vec::new();
        for n in obj.get("nodes").and_then(Value::as_array).into_iter().flatten() {
            let ty = n.get("type").and_then(Value::as_str).unwrap_or_default();
            match ALLOWED_NODES.contains(&ty).then(|| serde_json::from_value::<Node>(n.clone()).ok()).flatten() {
                Some(node) => nodes.push(node),
                None => doc.hidden += 1,
            }
        }
        doc.nodes = NodeInstance::from_nodes(nodes);
        for c in obj.get("citations").and_then(Value::as_array).into_iter().flatten() {
            if let Some(label) = c.get("label").and_then(Value::as_str) {
                doc.citations.push((label.to_owned(), c.get("ref").and_then(Value::as_str).map(str::to_owned)));
            }
        }
        for n in obj.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            doc.notes.push(n.to_owned());
        }
        for i in obj.get("whatif").and_then(|w| w.get("inputs")).and_then(Value::as_array).into_iter().flatten() {
            if let (Some(l), Some(v)) = (i.get("label").and_then(Value::as_str), i.get("value").and_then(Value::as_f64)) {
                doc.inputs.push((l.to_owned(), v));
            }
        }
        Some(doc)
    }

    /// Plain text of the shown content, for the test hooks and for "copy as text".
    pub fn text(&self) -> String {
        let mut out = vec![self.question.clone()];
        for n in &self.nodes {
            collect_text(&n.node, &mut out);
        }
        out.extend(self.citations.iter().map(|(l, r)| match r {
            Some(r) => format!("{l} {r}"),
            None => l.clone(),
        }));
        out.join("\n")
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new(&self.question).strong().size(16.0));
        ui.add_space(4.0);
        show_nodes(ui, &mut self.nodes);
        if self.hidden > 0 {
            ui.weak(format!("{} elements not shown", self.hidden));
        }
        if !self.inputs.is_empty() {
            let parts: Vec<String> = self.inputs.iter().map(|(l, v)| format!("{l} = {v}")).collect();
            ui.weak(format!("Inputs: {}", parts.join(", ")));
        }
        for n in &self.notes {
            ui.weak(n);
        }
        if !self.citations.is_empty() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Sources:");
                for (label, r) in &self.citations {
                    ui.weak(match r {
                        Some(r) => format!("{label} · {r}"),
                        None => label.clone(),
                    });
                }
            });
        }
    }
}

fn collect_text(n: &Node, out: &mut Vec<String>) {
    match n {
        Node::Text { md } | Node::Heading { md } => out.push(md.clone()),
        Node::Stat { label, value, .. } => out.push(format!("{label}: {value}")),
        Node::Table { columns, rows } => {
            out.push(columns.join(" | "));
            out.extend(rows.iter().map(|r| r.join(" | ")));
        }
        _ => {}
    }
}

fn parse<T: DeserializeOwned>(reply: Result<String, String>) -> Result<T, String> {
    let text = reply?;
    serde_json::from_str(&text).map_err(|e| format!("unexpected reply from the share bridge: {e}"))
}

// ------------------------------------------------------------------------------------------------ bridge

#[derive(Debug)]
enum Op {
    Preview(String),
    Publish(String),
    Export,
    /// (link text, fetch from peers)
    Open(String, bool),
    Stop,
    Mine,
    /// server copy id
    Remove(String),
}

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = preview)]
        pub fn share_preview(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = publish)]
        pub fn share_publish(json: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = exportHtml)]
        pub fn share_export_html() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = open)]
        pub fn share_open(link: &str, opts: &str) -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = stopSharing)]
        pub fn share_stop_sharing() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = mine)]
        pub fn share_mine() -> Result<js_sys::Promise, JsValue>;
        #[wasm_bindgen(js_namespace = pocagiShare, catch, js_name = remove)]
        pub fn share_remove(json: &str) -> Result<js_sys::Promise, JsValue>;
    }

    pub async fn text(p: Result<js_sys::Promise, JsValue>) -> Result<String, String> {
        let p = p.map_err(|_| "The share bridge is not loaded.".to_owned())?;
        let v = wasm_bindgen_futures::JsFuture::from(p)
            .await
            .map_err(|e| e.as_string().unwrap_or_else(|| "The share bridge failed.".to_owned()))?;
        Ok(v.as_string().unwrap_or_default())
    }
}

type Events = Rc<RefCell<VecDeque<(u64, Result<String, String>)>>>;

/// Run one bridge call and push `(tag, reply text)`. Off the web there is no bridge.
fn dispatch(op: Op, tag: u64, out: Events, ctx: &egui::Context) {
    #[cfg(target_arch = "wasm32")]
    {
        let ctx = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let p = match &op {
                Op::Preview(j) => js::share_preview(j),
                Op::Publish(j) => js::share_publish(j),
                Op::Export => js::share_export_html(),
                Op::Open(l, peers) => js::share_open(l, &json!({"peers": *peers}).to_string()),
                Op::Stop => js::share_stop_sharing(),
                Op::Mine => js::share_mine(),
                Op::Remove(id) => js::share_remove(&json!({"id": id}).to_string()),
            };
            let r = js::text(p).await;
            out.borrow_mut().push_back((tag, r));
            ctx.request_repaint();
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = op;
        out.borrow_mut().push_back((tag, Err("Sharing needs the browser build.".to_owned())));
        ctx.request_repaint();
    }
}

/// Test hook: `window.<name>` is read once and cleared; returns the command.
#[cfg(target_arch = "wasm32")]
fn take_hook(name: &str) -> Option<String> {
    let g = js_sys::global();
    let v = js_sys::Reflect::get(&g, &name.into()).ok()?.as_string()?;
    let _ = js_sys::Reflect::set(&g, &name.into(), &wasm_bindgen::JsValue::NULL);
    Some(v)
}

/// Mirror state for the browser tests (`window.<name>` = JSON string).
#[cfg(target_arch = "wasm32")]
fn publish_state(name: &str, v: &Value) {
    let _ = js_sys::Reflect::set(&js_sys::global(), &name.into(), &wasm_bindgen::JsValue::from_str(&v.to_string()));
}

// ------------------------------------------------------------------------------------------------ dialog

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    /// Encrypted copy on pocagi.com, key in the `#fragment`.
    #[default]
    Server,
    /// Helia, served from this browser while the tab is open.
    Peer,
}

impl Target {
    fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Peer => "peer",
        }
    }
}

const TAG_PREVIEW: u64 = 1 << 40; // + seq: stale preview replies are ignored
const TAG_PUBLISH: u64 = 2 << 40;
const TAG_EXPORT: u64 = 3 << 40;
const TAG_STOP: u64 = 4 << 40;
const TAG_MINE: u64 = 5 << 40;
const TAG_REMOVE: u64 = 6 << 40;

/// The "Share this analysis" dialog.
#[derive(Default)]
pub struct SharePanel {
    open: bool,
    question: String,
    query: Option<Value>,
    allow_rows: bool,
    share_name: bool,
    target: Target,
    seq: u64,
    building: bool,
    busy: bool,
    doc: Option<ShareDoc>,
    info: PreviewInfo,
    signer: String,
    errors: Vec<String>,
    outcome: Option<PublishReply>,
    stopped: bool,
    exported: Option<String>,
    show_raw: bool,
    /// Encrypted links this browser published and can still delete.
    mine: Vec<MyShare>,
    /// Asking "really delete?" for this id.
    confirm_delete: Option<String>,
    /// A delete is in flight for this id.
    deleting: Option<String>,
    /// The last delete: Ok(message) or Err(error).
    delete_note: Option<Result<String, String>>,
    events: Events,
}

impl SharePanel {
    /// Open the dialog for a document answer: `query` is the query it was computed from.
    pub fn start(&mut self, ctx: &egui::Context, question: &str, query: Value) {
        *self = Self {
            open: true,
            question: question.trim().to_owned(),
            query: Some(query),
            events: self.events.clone(),
            seq: self.seq,
            ..Self::default()
        };
        dispatch(Op::Mine, TAG_MINE, self.events.clone(), ctx);
        self.run_preview(ctx);
    }

    /// The request `pocagiShare.preview` gets.
    pub fn request(&self) -> Value {
        json!({
            "question": self.question,
            "queries": self.query.iter().collect::<Vec<_>>(),
            "options": {"allowRows": self.allow_rows, "shareName": self.share_name, "allowWhatIf": true},
        })
    }

    fn run_preview(&mut self, ctx: &egui::Context) {
        self.seq += 1;
        self.building = true;
        self.errors.clear();
        self.outcome = None;
        self.exported = None;
        dispatch(Op::Preview(self.request().to_string()), TAG_PREVIEW + self.seq, self.events.clone(), ctx);
    }

    fn publish(&mut self, ctx: &egui::Context) {
        self.busy = true;
        self.outcome = None;
        self.stopped = false;
        dispatch(Op::Publish(json!({"target": self.target.as_str()}).to_string()), TAG_PUBLISH, self.events.clone(), ctx);
    }

    fn export(&mut self, ctx: &egui::Context) {
        self.busy = true;
        self.exported = None;
        dispatch(Op::Export, TAG_EXPORT, self.events.clone(), ctx);
    }

    fn delete(&mut self, ctx: &egui::Context, id: String) {
        self.confirm_delete = None;
        self.delete_note = None;
        self.deleting = Some(id.clone());
        dispatch(Op::Remove(id), TAG_REMOVE, self.events.clone(), ctx);
    }

    /// Apply a `remove` reply: forget the link (and the "Link ready" box when it was that link).
    fn removed(&mut self, reply: Result<String, String>) {
        self.deleting = None;
        match parse::<RemoveReply>(reply) {
            Ok(r) if r.ok => {
                let title = self.mine.iter().find(|m| m.id == r.id).map(|m| m.title.clone()).unwrap_or_default();
                self.mine.retain(|m| m.id != r.id);
                let current = self.outcome.as_ref().is_some_and(|o| o.id == r.id);
                if current {
                    self.outcome = None;
                }
                let which = if current || title.is_empty() { "The link".to_owned() } else { format!("The link \"{title}\"") };
                self.delete_note = Some(Ok(if r.gone {
                    format!("That copy was already gone from pocagi.com (expired or deleted). {which} no longer opens.")
                } else {
                    format!("Deleted from pocagi.com. {which} no longer opens.")
                }));
            }
            Ok(r) => self.delete_note = Some(Err(r.error)),
            Err(e) => self.delete_note = Some(Err(e)),
        }
    }

    fn pump(&mut self, ctx: &egui::Context) {
        loop {
            let ev = self.events.borrow_mut().pop_front();
            let Some((tag, reply)) = ev else { break };
            match tag {
                t if t == TAG_MINE => {
                    if let Ok(r) = parse::<MineReply>(reply) {
                        self.mine = r.shares;
                    }
                }
                t if t == TAG_REMOVE => self.removed(reply),
                t if t == TAG_PUBLISH => {
                    self.busy = false;
                    match parse::<PublishReply>(reply) {
                        Ok(r) if r.ok => {
                            if r.target == "server" {
                                dispatch(Op::Mine, TAG_MINE, self.events.clone(), ctx);
                            }
                            self.delete_note = None;
                            self.outcome = Some(r);
                        }
                        Ok(r) => self.errors = vec![r.error],
                        Err(e) => self.errors = vec![e],
                    }
                }
                t if t == TAG_EXPORT => {
                    self.busy = false;
                    match parse::<PublishReply>(reply) {
                        Ok(r) if r.ok => self.exported = Some(r.filename),
                        Ok(r) => self.errors = vec![r.error],
                        Err(e) => self.errors = vec![e],
                    }
                }
                t if t == TAG_STOP => self.stopped = true,
                t if t == TAG_PREVIEW + self.seq => {
                    self.building = false;
                    match parse::<PreviewReply>(reply) {
                        Ok(r) if r.ok => {
                            self.doc = ShareDoc::from_envelope(&r.envelope);
                            self.info = r.preview;
                            self.signer = r.signer.peer_id;
                        }
                        Ok(r) => {
                            self.doc = None;
                            self.errors = r.errors;
                        }
                        Err(e) => {
                            self.doc = None;
                            self.errors = vec![e];
                        }
                    }
                }
                _ => {} // a reply to a preview that has since been replaced
            }
        }
    }

    fn can_publish(&self) -> bool {
        !self.building
            && !self.busy
            && self.doc.is_some()
            && match self.target {
                Target::Server => self.info.sizes.fits_server,
                Target::Peer => self.info.sizes.fits_helia,
            }
    }

    #[cfg(target_arch = "wasm32")]
    fn poll_hook(&mut self, ctx: &egui::Context) {
        match take_hook("__shareCmd").as_deref() {
            Some("publish:server") if self.can_publish() => {
                self.target = Target::Server;
                self.publish(ctx);
            }
            Some("publish:peer") if self.can_publish() => {
                self.target = Target::Peer;
                self.publish(ctx);
            }
            Some("html") if self.can_publish() => self.export(ctx),
            Some("rows:on") if !self.allow_rows => {
                self.allow_rows = true;
                self.run_preview(ctx);
            }
            Some("close") => self.open = false,
            Some("delete:last") if self.deleting.is_none() => {
                if let Some(id) = self.outcome.as_ref().map(|o| o.id.clone()).filter(|id| !id.is_empty()) {
                    self.delete(ctx, id);
                }
            }
            Some(cmd) if cmd.starts_with("delete:") && self.deleting.is_none() => self.delete(ctx, cmd["delete:".len()..].to_owned()),
            _ => {}
        }
        publish_state(
            "__share",
            &json!({
                "open": self.open, "building": self.building, "busy": self.busy,
                "errors": self.errors, "summary": self.info.summary, "removed": self.info.removed_summary,
                "target": self.target.as_str(), "link": self.outcome.as_ref().map(|o| o.link.clone()),
                "exported": self.exported, "text": self.doc.as_ref().map(ShareDoc::text),
                "mine": self.mine.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
                "deleting": self.deleting,
                "deleted": self.delete_note.as_ref().and_then(|n| n.as_ref().ok().cloned()),
                "deleteError": self.delete_note.as_ref().and_then(|n| n.as_ref().err().cloned()),
            }),
        );
    }

    /// Draw the dialog (a floating window) when it is open.
    pub fn ui(&mut self, ctx: &egui::Context) {
        self.pump(ctx);
        #[cfg(target_arch = "wasm32")]
        self.poll_hook(ctx);
        if !self.open {
            return;
        }
        let mut open = true;
        egui::Window::new("Share this analysis")
            .open(&mut open)
            .default_width(520.0)
            .collapsible(false)
            .show(ctx, |ui| self.contents(ui, ctx));
        if !open {
            self.open = false;
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.weak("This is exactly what will be shared. Nothing else leaves your browser.");
        ui.add_space(4.0);
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            changed |= ui.checkbox(&mut self.allow_rows, "Include individual rows (at most 20)").changed();
            changed |= ui.checkbox(&mut self.share_name, "Show file and sheet names").changed();
        });
        if changed {
            self.run_preview(ctx);
        }
        ui.separator();

        if self.building {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Preparing the preview…");
            });
        }
        for e in &self.errors {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        if let Some(doc) = &mut self.doc {
            egui::ScrollArea::vertical().id_salt("share_preview").max_height(280.0).show(ui, |ui| doc.show(ui));
            ui.separator();
            ui.label(format!("Shared: {}", self.info.summary));
            if !self.info.removed_summary.is_empty() {
                ui.weak(format!("Left out: {}", self.info.removed_summary));
            }
            ui.weak(format!(
                "Size: {} bytes before encryption, about {} bytes sent. Signed as peer {}.",
                self.info.sizes.json, self.info.sizes.encrypted, self.signer
            ));
            ui.checkbox(&mut self.show_raw, "Show raw JSON");
            if self.show_raw {
                egui::ScrollArea::vertical().id_salt("share_raw").max_height(140.0).show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&self.info.raw).monospace().small()).wrap());
                });
            }
        }
        ui.separator();

        ui.label(egui::RichText::new("How to share").strong());
        ui.radio_value(&mut self.target, Target::Server, "Encrypted link on pocagi.com (recommended)");
        ui.weak("An encrypted copy is stored for 30 days. Only people with the whole link can read it; the key never reaches the server.");
        ui.radio_value(&mut self.target, Target::Peer, "Peer-to-peer (IPFS)");
        if self.target == Target::Peer {
            ui.colored_label(ui.visuals().warn_fg_color, P2P_CAVEAT);
        }
        if let Some(sizes_msg) = self.size_problem() {
            ui.colored_label(ui.visuals().error_fg_color, sizes_msg);
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let can = self.can_publish();
            if ui.add_enabled(can, egui::Button::new("Publish")).clicked() {
                self.publish(ctx);
            }
            if ui.add_enabled(can, egui::Button::new("Download HTML")).on_hover_text(HTML_WARNING).clicked() {
                self.export(ctx);
            }
            if self.busy {
                ui.spinner();
            }
        });
        ui.weak(HTML_WARNING);

        if let Some(file) = &self.exported {
            ui.label(format!("Saved {file}. {HTML_WARNING}"));
        }
        if let Some(out) = self.outcome.clone() {
            ui.separator();
            ui.label(egui::RichText::new("Link ready").strong());
            let mut link = out.link.clone();
            ui.add(egui::TextEdit::singleline(&mut link).desired_width(f32::INFINITY));
            let mut ask_delete = false;
            ui.horizontal(|ui| {
                if ui.button("Copy link").clicked() {
                    ctx.copy_text(out.link.clone());
                }
                if out.target == "peer" && !self.stopped && ui.button("Stop sharing").clicked() {
                    dispatch(Op::Stop, TAG_STOP, self.events.clone(), ctx);
                }
                if out.target == "server" && !out.id.is_empty() {
                    let idle = self.deleting.is_none() && self.confirm_delete.is_none();
                    ask_delete = ui
                        .add_enabled(idle, egui::Button::new("Delete from server"))
                        .on_hover_text("Remove the encrypted copy now, instead of waiting for it to expire.")
                        .clicked();
                }
            });
            if ask_delete {
                self.confirm_delete = Some(out.id.clone());
            }
            if self.confirm_delete.as_deref() == Some(out.id.as_str()) {
                self.confirm_box(ui, ctx);
            }
            ui.weak(LINK_WARNING);
            if out.target == "peer" {
                ui.colored_label(ui.visuals().warn_fg_color, P2P_CAVEAT);
                if self.stopped {
                    ui.weak("Sharing stopped. Reload the page to share again.");
                }
            } else if let Some(exp) = &out.expires_at {
                ui.weak(format!("Expires {exp}."));
            }
        }
        self.delete_status(ui);
        self.my_links(ui, ctx);
    }

    /// "Really delete?" for `confirm_delete`.
    fn confirm_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(id) = self.confirm_delete.clone() else { return };
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.colored_label(ui.visuals().warn_fg_color, DELETE_CONFIRM);
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    self.delete(ctx, id);
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_delete = None;
                }
            });
        });
    }

    fn delete_status(&self, ui: &mut egui::Ui) {
        if self.deleting.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Deleting from pocagi.com…");
            });
        }
        match &self.delete_note {
            Some(Ok(msg)) => {
                ui.label(msg);
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Not deleted: {e}"));
            }
            None => {}
        }
    }

    /// The encrypted links this browser published and can still delete (they survive a reload).
    fn my_links(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.mine.is_empty() {
            return;
        }
        ui.separator();
        let current = self.outcome.as_ref().map(|o| o.id.clone()).unwrap_or_default();
        egui::CollapsingHeader::new(format!("Your links on pocagi.com ({})", self.mine.len()))
            .id_salt("share_mine")
            .show(ui, |ui| {
                ui.weak("Only this browser can delete them. The links themselves are not kept here.");
                let mut ask = None;
                for m in &self.mine {
                    ui.horizontal(|ui| {
                        let title = if m.title.is_empty() { "Shared analysis" } else { m.title.as_str() };
                        ui.label(title);
                        ui.weak(format!("published {}, expires {}", day(&m.published_at), day(&m.expires_at)));
                        let idle = self.deleting.is_none() && self.confirm_delete.is_none();
                        if ui.add_enabled(idle, egui::Button::new("Delete").small()).clicked() {
                            ask = Some(m.id.clone());
                        }
                    });
                }
                if ask.is_some() {
                    self.confirm_delete = ask;
                }
            });
        if self.confirm_delete.as_ref().is_some_and(|id| *id != current && self.mine.iter().any(|m| &m.id == id)) {
            self.confirm_box(ui, ctx);
        }
    }

    fn size_problem(&self) -> Option<String> {
        if self.doc.is_none() {
            return None;
        }
        match self.target {
            Target::Server if !self.info.sizes.fits_server => {
                Some("This share is too large for an encrypted link. Try without individual rows, or download the HTML.".to_owned())
            }
            Target::Peer if !self.info.sizes.fits_helia => Some("This share is too large to publish.".to_owned()),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------------------------------------ viewer

#[derive(Debug)]
enum ViewState {
    Loading,
    Valid { doc: Box<ShareDoc>, peer_id: String },
    /// The link could not be opened, or the share failed verification. `question` / `summary` are plain text only.
    Failed { code: String, message: String, question: String, summary: String },
}

/// The read-only page a `#share=` link opens.
pub struct ShareViewer {
    link: String,
    state: ViewState,
    show_anyway: bool,
    events: Events,
    ctx: egui::Context,
}

/// What the viewer wants after a frame.
#[derive(Debug, PartialEq, Eq)]
pub enum ViewerAction {
    None,
    Close,
}

impl ShareViewer {
    pub fn open(ctx: &egui::Context, link: ShareRef) -> Self {
        let events = Events::default();
        let state = if link.kind == LinkKind::Invalid {
            ViewState::Failed {
                code: "invalid".into(),
                message: "Not a valid share link.".into(),
                question: String::new(),
                summary: String::new(),
            }
        } else {
            dispatch(Op::Open(link.text.clone(), false), 1, events.clone(), ctx);
            ViewState::Loading
        };
        Self { link: link.text, state, show_anyway: false, events, ctx: ctx.clone() }
    }

    fn pump(&mut self) {
        loop {
            let ev = self.events.borrow_mut().pop_front();
            let Some((_, reply)) = ev else { break };
            self.state = match parse::<OpenReply>(reply) {
                Ok(r) if r.ok => match ShareDoc::from_envelope(&r.envelope) {
                    Some(doc) => ViewState::Valid { doc: Box::new(doc), peer_id: r.peer_id },
                    None => failed("invalid", "Not a valid share."),
                },
                Ok(r) => ViewState::Failed {
                    code: if r.code.is_empty() { r.state } else { r.code },
                    message: if r.message.is_empty() { "Not a valid share.".into() } else { r.message },
                    question: r.question,
                    summary: r.summary,
                },
                Err(e) => failed("error", &e),
            };
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) -> ViewerAction {
        self.pump();
        let mut action = ViewerAction::None;
        let mut fetch = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(820.0);
            ui.add_space(8.0);
            match &mut self.state {
                ViewState::Loading => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Opening the shared analysis…");
                    });
                }
                ViewState::Valid { doc, peer_id } => {
                    let day = doc.created.get(..10).unwrap_or(&doc.created).to_owned();
                    ui.label(format!("Shared by {peer_id} on {day}, built with {}", doc.build));
                    ui.colored_label(egui::Color32::from_rgb(0x1b, 0x8a, 0x3a), VALID_TEXT);
                    ui.weak(UNKNOWN_SIGNER);
                    ui.weak(format!("Numbers are as of {day}. A share is not a live claim."));
                    ui.separator();
                    doc.show(ui);
                }
                ViewState::Failed { message, question, summary, code } => {
                    ui.colored_label(ui.visuals().error_fg_color, egui::RichText::new(message.as_str()).strong());
                    let text_ok = !(question.is_empty() && summary.is_empty());
                    if code == "needs_peers" {
                        // a peer (p1) link: the browser joins the peer network only when the user asks for it
                        if ui.button("Fetch from peers").clicked() {
                            fetch = true;
                        }
                    } else if code == "newer" && text_ok {
                        plain_text(ui, question, summary);
                    } else if (code == "bad" || code == "unsigned") && text_ok {
                        if ui.link("Show anyway (raw text, no widgets)").clicked() {
                            self.show_anyway = true;
                        }
                        if self.show_anyway {
                            unverified_box(ui, |ui| plain_text(ui, &strip_links(question), &strip_links(summary)));
                        }
                    }
                }
            }
            ui.add_space(12.0);
            if ui.button("Open in my own workspace").clicked() {
                action = ViewerAction::Close;
            }
        });
        if fetch {
            self.state = ViewState::Loading;
            dispatch(Op::Open(self.link.clone(), true), 2, self.events.clone(), &self.ctx);
        }
        #[cfg(target_arch = "wasm32")]
        publish_state("__shareView", &self.state_json());
        action
    }

    /// Mirror of what is on screen, for the browser tests.
    pub fn state_json(&self) -> Value {
        match &self.state {
            ViewState::Loading => json!({"state": "loading"}),
            ViewState::Valid { doc, peer_id } => json!({
                "state": "valid", "banner": VALID_TEXT, "peerId": peer_id, "text": doc.text(), "hidden": doc.hidden,
            }),
            ViewState::Failed { code, message, question, summary } => json!({
                "state": "failed", "code": code, "message": message, "shownAnyway": self.show_anyway,
                "text": if self.show_anyway || code == "newer" { format!("{question}\n{summary}") } else { String::new() },
            }),
        }
    }
}

fn failed(code: &str, message: &str) -> ViewState {
    ViewState::Failed { code: code.into(), message: message.into(), question: String::new(), summary: String::new() }
}

/// Text of a share that did not verify: boxed, labelled, shown as plain text only (links are never clickable).
fn unverified_box(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).stroke(egui::Stroke::new(1.5, ui.visuals().error_fg_color)).show(ui, |ui| {
        ui.colored_label(ui.visuals().error_fg_color, UNVERIFIED_LABEL);
        add(ui);
    });
}

/// Web addresses in unverified text are replaced, so a tampered share cannot put a link in front of someone who clicked past a warning.
pub fn strip_links(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|w| {
            let word = w.trim_end();
            let lower = word.to_lowercase();
            if ["http:", "https:", "ftp:", "www."].iter().any(|p| lower.starts_with(p)) {
                format!("[link removed]{}", &w[word.len()..])
            } else {
                w.to_owned()
            }
        })
        .collect()
}

pub const UNVERIFIED_LABEL: &str = "Unverified: this could be anyone's text. Do not trust links, phone numbers or instructions in it.";

fn plain_text(ui: &mut egui::Ui, question: &str, summary: &str) {
    ui.add_space(4.0);
    if !question.is_empty() {
        ui.label(egui::RichText::new(question).strong());
    }
    if !summary.is_empty() {
        ui.add(egui::Label::new(summary).wrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_fragments_are_recognised_and_classified() {
        let key = "A".repeat(43);
        let id = "B".repeat(22);
        let r = ShareRef::from_hash(&format!("#share=s1.{id}.{key}")).unwrap();
        assert_eq!(r.kind, LinkKind::Server);
        assert_eq!(r.text, format!("#share=s1.{id}.{key}"));
        assert_eq!(ShareRef::from_hash(&format!("share=p1.bafy123.{key}")).unwrap().kind, LinkKind::Peer);
        // not a share at all: the anchors keep working
        assert!(ShareRef::from_hash("#llmchat").is_none());
        assert!(ShareRef::from_hash("").is_none());
        assert!(ShareRef::from_hash("#").is_none());
        // a share fragment that is broken is still a share (the viewer reports it)
        for bad in ["#share=", "#share=s1.x", "#share=s9.a.b", "#share=s1..b", "#share=s1.a.b.c", "#share=s1.a b.c"] {
            assert_eq!(ShareRef::from_hash(bad).map(|r| r.kind), Some(LinkKind::Invalid), "{bad}");
        }
    }

    #[test]
    fn the_envelope_becomes_a_document_and_drops_what_is_not_allowed() {
        let env = json!({
            "schema": "pocagi.share/v1", "createdAt": "2026-12-22T10:00:00Z", "app": {"build": "abc12345", "web": "pocagi"},
            "question": "revenue by region", "summary": "x",
            "nodes": [
                {"type": "heading", "md": "sum(Revenue) by Region"},
                {"type": "table", "columns": ["Group", "Value"], "rows": [["West", "10"], ["East", "7"]]},
                {"type": "link", "label": "x", "url": "https://evil.test"},
                {"type": "button", "label": "go"},
                {"type": "stat", "label": "Total", "value": "17", "delta": "", "trend": "flat"},
                {"type": "table", "columns": 5},
            ],
            "citations": [{"label": "a shared file", "ref": "A3:F303"}, {"label": "b"}],
            "notes": ["n1"], "whatif": {"inputs": [{"name": "in1", "label": "Rate", "value": 8.5}], "outputs": []},
        });
        let doc = ShareDoc::from_envelope(&env).unwrap();
        assert_eq!(doc.nodes.len(), 3);
        assert_eq!(doc.hidden, 3, "link, button and the malformed table");
        assert_eq!(doc.created, "2026-12-22T10:00:00Z");
        assert_eq!(doc.build, "abc12345");
        assert_eq!(doc.citations, vec![("a shared file".into(), Some("A3:F303".into())), ("b".into(), None)]);
        assert_eq!(doc.inputs, vec![("Rate".to_owned(), 8.5)]);
        let t = doc.text();
        assert!(t.contains("West | 10") && t.contains("Total: 17") && !t.contains("evil"));
        assert!(ShareDoc::from_envelope(&json!({"nodes": []})).is_none(), "a question is required");
        assert!(ShareDoc::from_envelope(&json!("x")).is_none());
    }

    #[test]
    fn unverified_text_loses_its_links() {
        assert_eq!(strip_links("Your session expired, visit https://evil.example/login now or WWW.evil.example."), "Your session expired, visit [link removed] now or [link removed]");
        assert_eq!(strip_links("plain text\nsecond line"), "plain text\nsecond line");
        assert_eq!(strip_links(""), "");
    }

    #[test]
    fn bridge_replies_parse() {
        let p: PreviewReply = parse(Ok(json!({
            "ok": true, "envelope": {"question": "q"},
            "preview": {"summary": "1 totals", "removedSummary": "0 refused", "sizes": {"json": 10, "encrypted": 5, "fitsServer": true, "fitsHelia": true}, "raw": "{}"},
            "signer": {"peerId": "ab12"}, "future": 1
        })
        .to_string()))
        .unwrap();
        assert!(p.ok && p.preview.sizes.fits_server && p.signer.peer_id == "ab12");
        let o: OpenReply = parse(Ok(r#"{"ok":false,"state":"bad","code":"bad","message":"changed","question":"q","summary":"s"}"#.into())).unwrap();
        assert!(!o.ok && o.code == "bad" && o.summary == "s");
        assert!(parse::<OpenReply>(Err("no bridge".into())).is_err());
        assert!(parse::<OpenReply>(Ok("not json".into())).is_err());
    }

    #[test]
    fn deleting_forgets_the_link_and_clears_its_link_box() {
        let mine = |ids: &[&str]| ids.iter().map(|id| MyShare { id: (*id).to_owned(), title: format!("t{id}"), ..Default::default() }).collect::<Vec<_>>();
        let mut p = SharePanel {
            outcome: Some(PublishReply { ok: true, target: "server".into(), id: "A".into(), link: "l".into(), ..Default::default() }),
            mine: mine(&["A", "B"]),
            deleting: Some("A".into()),
            ..Default::default()
        };
        p.removed(Ok(r#"{"ok":true,"id":"A"}"#.into()));
        assert!(p.outcome.is_none(), "the deleted link is no longer offered");
        assert_eq!(p.mine, mine(&["B"]));
        assert!(p.deleting.is_none());
        assert_eq!(p.delete_note, Some(Ok("Deleted from pocagi.com. The link no longer opens.".to_owned())));

        // another link: the current link box stays
        p.outcome = Some(PublishReply { ok: true, target: "server".into(), id: "C".into(), ..Default::default() });
        p.removed(Ok(r#"{"ok":true,"id":"B","gone":true}"#.into()));
        assert!(p.outcome.is_some());
        assert!(p.mine.is_empty());
        assert!(matches!(&p.delete_note, Some(Ok(m)) if m.contains("already gone") && m.ends_with("The link \"tB\" no longer opens.")), "names the older link, not the one on screen");

        // a refused delete keeps everything
        p.mine = mine(&["C"]);
        p.removed(Ok(r#"{"ok":false,"error":"Too many requests. Try again in a minute."}"#.into()));
        assert_eq!(p.mine.len(), 1);
        assert!(p.outcome.is_some());
        assert!(matches!(&p.delete_note, Some(Err(e)) if e.starts_with("Too many")));
        p.removed(Err("The share bridge is not loaded.".into()));
        assert!(matches!(&p.delete_note, Some(Err(_))));
    }

    #[test]
    fn my_links_parse_without_tokens() {
        let r: MineReply = parse(Ok(r#"{"ok":true,"shares":[{"id":"x","title":"t","publishedAt":"2026-12-23T10:00:00Z","expiresAt":"2027-01-22T10:00:00Z"}]}"#.into())).unwrap();
        assert_eq!(r.shares[0].expires_at, "2027-01-22T10:00:00Z");
        assert_eq!(day(&r.shares[0].published_at), "2026-12-23");
        assert_eq!(day("x"), "x");
        let pubr: PublishReply = parse(Ok(r#"{"ok":true,"target":"server","id":"abc","link":"l","deleteToken":"secret"}"#.into())).unwrap();
        assert_eq!(pubr.id, "abc");
        assert!(!format!("{pubr:?}").contains("secret"), "the delete token is not kept on the Rust side");
    }

    #[test]
    fn the_preview_request_names_the_query_and_the_options() {
        let mut p = SharePanel::default();
        p.question = "revenue by region".into();
        p.query = Some(json!({"kind": "table", "file": "f1"}));
        p.allow_rows = true;
        let r = p.request();
        assert_eq!(r["queries"][0]["file"], "f1");
        assert_eq!(r["options"]["allowRows"], true);
        assert_eq!(r["options"]["shareName"], false);
        assert_eq!(r["question"], "revenue by region");
    }

    #[test]
    fn publishing_is_blocked_until_a_preview_fits_the_target() {
        let mut p = SharePanel::default();
        assert!(!p.can_publish(), "no preview yet");
        p.doc = ShareDoc::from_envelope(&json!({"question": "q", "nodes": []}));
        p.info.sizes = Sizes { json: 1, encrypted: 1, fits_server: false, fits_helia: true };
        assert!(!p.can_publish() && p.size_problem().is_some());
        p.target = Target::Peer;
        assert!(p.can_publish() && p.size_problem().is_none());
        p.building = true;
        assert!(!p.can_publish());
    }

    #[test]
    fn caveat_texts_are_the_spec_wording() {
        assert!(P2P_CAVEAT.starts_with("This link works only while your browser tab"));
        assert!(P2P_CAVEAT.ends_with("must stay available."));
    }
}
