//! Where the chat model runs: this device (`WebLLM`) or an OpenAI-compatible server
//! (pocagi `src/ui/engines/openai_compat.js`). Plain data and views, testable on the host.
//!
//! Privacy rules: an API key lives in memory only, unless the person ticks
//! "Remember on this device" ([`SecretKey`] serialises as empty otherwise, and its
//! `Debug` never prints it). Cloud hosts need the separate consent switch, off by default.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const LFM3_URL: &str = "http://127.0.0.1:8091";
const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
const NVIDIA_URL: &str = "https://integrate.api.nvidia.com";

/// Reply length asked from a server in plain chat.
const SERVER_MAX_TOKENS: u32 = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderKind {
    #[default]
    Device,
    Lfm3,
    Server,
    OpenRouter,
    Nvidia,
}

impl ProviderKind {
    pub const ALL: [Self; 5] = [
        Self::Device,
        Self::Lfm3,
        Self::Server,
        Self::OpenRouter,
        Self::Nvidia,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Device => "This device (WebLLM)",
            Self::Lfm3 => "LFM3-Omni on this computer",
            Self::Server => "Your own server",
            Self::OpenRouter => "OpenRouter (free models)",
            Self::Nvidia => "NVIDIA API (free tier)",
        }
    }
}

/// An API key. Serialises as empty unless `remember` is ticked.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SecretKey {
    pub value: String,
    pub remember: bool,
}

impl Serialize for SecretKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut st = s.serialize_struct("SecretKey", 2)?;
        let kept = if self.remember {
            self.value.as_str()
        } else {
            ""
        };
        st.serialize_field("value", kept)?;
        st.serialize_field("remember", &self.remember)?;
        st.end()
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = if self.value.is_empty() {
            "empty"
        } else {
            "hidden"
        };
        write!(f, "SecretKey({state}, remember: {})", self.remember)
    }
}

/// One server's settings. Each provider has its own, so a key only goes to its own host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Slot {
    pub base_url: String,
    pub model: String,
    /// "Use the server's first model".
    pub first_model: bool,
    pub key: SecretKey,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaskMode {
    #[default]
    Redact,
    Pseudonym,
}

impl MaskMode {
    pub fn js(self) -> &'static str {
        match self {
            Self::Redact => "redact",
            Self::Pseudonym => "pseudonym",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Redact => "Replace with [REDACTED]",
            Self::Pseudonym => "Replace with a stable code",
        }
    }
}

/// Persisted with the chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    pub kind: ProviderKind,
    pub server: Slot,
    pub openrouter: Slot,
    pub nvidia: Slot,
    /// Tried in order when the chosen provider is rate limited or has a temporary problem.
    pub fallback: Vec<ProviderKind>,
    /// "Send my chats to a cloud provider".
    pub allow_cloud: bool,
    pub mask_pii: bool,
    pub mask_mode: MaskMode,
    /// Per-session salt for the stable codes.
    #[serde(skip, default = "new_salt")]
    pub mask_salt: String,
}

fn new_salt() -> String {
    let mut b = [0u8; 8];
    if getrandom_03::fill(&mut b).is_err() {
        return String::new();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Default for ProviderSettings {
    fn default() -> Self {
        let first = Slot {
            first_model: true,
            ..Slot::default()
        };
        Self {
            kind: ProviderKind::Device,
            server: first.clone(),
            openrouter: Slot::default(),
            nvidia: first,
            fallback: Vec::new(),
            allow_cloud: false,
            mask_pii: true,
            mask_mode: MaskMode::Redact,
            mask_salt: new_salt(),
        }
    }
}

/// The host (with port) of an `http(s)` address, or `None`.
pub fn host_of(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let host = authority.rsplit('@').next()?.to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The host without its port or IPv6 brackets.
fn name_of(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.split(':').next().unwrap_or(host)
    }
}

/// Same rule as `describeEndpoint` in `openai_compat.js`: this computer.
pub fn is_loopback(url: &str) -> bool {
    host_of(url).is_some_and(|h| {
        let h = name_of(&h);
        h == "localhost"
            || h.ends_with(".localhost")
            || h == "::1"
            || h.parse::<std::net::Ipv4Addr>()
                .is_ok_and(|a| a.is_loopback())
    })
}

/// Neither this computer nor the local network. An unreadable address counts as cloud.
pub fn is_cloud(url: &str) -> bool {
    let Some(host) = host_of(url) else {
        return true;
    };
    if is_loopback(url) {
        return false;
    }
    let h = name_of(&host);
    if let Ok(a) = h.parse::<std::net::Ipv4Addr>() {
        return !(a.is_private() || a.is_link_local());
    }
    if let Ok(a) = h.parse::<std::net::Ipv6Addr>() {
        let s = a.segments()[0];
        return !((s & 0xfe00) == 0xfc00 || s == 0xfe80);
    }
    !(h.ends_with(".local") || h.ends_with(".lan") || h.ends_with(".internal"))
}

impl ProviderSettings {
    pub fn slot(&self, kind: ProviderKind) -> Option<&Slot> {
        match kind {
            ProviderKind::Server => Some(&self.server),
            ProviderKind::OpenRouter => Some(&self.openrouter),
            ProviderKind::Nvidia => Some(&self.nvidia),
            ProviderKind::Device | ProviderKind::Lfm3 => None,
        }
    }

    pub fn slot_mut(&mut self, kind: ProviderKind) -> Option<&mut Slot> {
        match kind {
            ProviderKind::Server => Some(&mut self.server),
            ProviderKind::OpenRouter => Some(&mut self.openrouter),
            ProviderKind::Nvidia => Some(&mut self.nvidia),
            ProviderKind::Device | ProviderKind::Lfm3 => None,
        }
    }

    pub fn url(&self, kind: ProviderKind) -> &str {
        match kind {
            ProviderKind::Device => "",
            ProviderKind::Lfm3 => LFM3_URL,
            ProviderKind::Server => self.server.base_url.trim(),
            ProviderKind::OpenRouter => OPENROUTER_URL,
            ProviderKind::Nvidia => NVIDIA_URL,
        }
    }

    pub fn is_server(&self) -> bool {
        self.kind != ProviderKind::Device
    }

    /// Why this provider can't be used yet, apart from consent.
    fn incomplete(&self, kind: ProviderKind) -> Option<&'static str> {
        match kind {
            ProviderKind::Device | ProviderKind::Lfm3 => None,
            ProviderKind::Server => {
                if host_of(&self.server.base_url).is_none() {
                    Some("Enter the server address, starting with http:// or https://")
                } else if !self.server.first_model && self.server.model.trim().is_empty() {
                    Some("Enter a model name, or use the server's first model")
                } else {
                    None
                }
            }
            ProviderKind::OpenRouter => (!self.openrouter.model.trim().ends_with(":free"))
                .then_some("Enter a free model name (it ends in \":free\")"),
            ProviderKind::Nvidia => (!self.nvidia.first_model
                && self.nvidia.model.trim().is_empty())
            .then_some("Enter a model name, or use the server's first model"),
        }
    }

    /// Why Connect is not possible for the chosen provider.
    pub fn problem(&self) -> Option<&'static str> {
        if !self.is_server() {
            return None;
        }
        self.incomplete(self.kind).or_else(|| {
            (is_cloud(self.url(self.kind)) && !self.allow_cloud)
                .then_some("Turn on \"Send my chats to a cloud provider\" to use this server")
        })
    }

    /// The fallbacks that will actually be sent: complete, not the primary, and
    /// no cloud host without consent.
    pub fn usable_fallback(&self) -> Vec<ProviderKind> {
        let mut out: Vec<ProviderKind> = Vec::new();
        for &k in &self.fallback {
            if k != self.kind
                && k != ProviderKind::Device
                && !out.contains(&k)
                && self.incomplete(k).is_none()
                && (self.allow_cloud || !is_cloud(self.url(k)))
            {
                out.push(k);
            }
        }
        out
    }

    /// The providers in use, the chosen one first.
    fn chain(&self) -> Vec<ProviderKind> {
        if !self.is_server() {
            return Vec::new();
        }
        let mut chain = vec![self.kind];
        chain.extend(self.usable_fallback());
        chain
    }

    /// Cloud hosts that may receive chats. Empty without consent.
    pub fn cloud_hosts(&self) -> Vec<String> {
        if !self.allow_cloud {
            return Vec::new();
        }
        self.chain()
            .into_iter()
            .filter(|k| is_cloud(self.url(*k)))
            .filter_map(|k| host_of(self.url(k)))
            .collect()
    }

    /// Every provider in use runs on this computer, so document text may go to it.
    pub fn stays_on_computer(&self) -> bool {
        self.chain().into_iter().all(|k| is_loopback(self.url(k)))
    }

    /// Keys, to scrub from any text that is shown or stored.
    pub fn secrets(&self) -> Vec<&str> {
        [&self.server, &self.openrouter, &self.nvidia]
            .into_iter()
            .map(|s| s.key.value.trim())
            .filter(|k| k.len() >= 4)
            .collect()
    }

    fn entry(&self, kind: ProviderKind) -> Value {
        let mut v = json!({});
        match kind {
            ProviderKind::Device => {}
            ProviderKind::Lfm3 => {
                v = json!({
                    "baseUrl": LFM3_URL, "modelId": "lfm3-omni", "autoModel": true,
                    "provider": "llamacpp", "contextWindow": 16384,
                });
            }
            ProviderKind::Server => v["baseUrl"] = json!(self.url(kind)),
            ProviderKind::OpenRouter => v["preset"] = json!("openrouter-free"),
            ProviderKind::Nvidia => v["preset"] = json!("nvidia-free"),
        }
        if let Some(slot) = self.slot(kind) {
            if slot.first_model && kind != ProviderKind::OpenRouter {
                v["autoModel"] = json!(true);
            } else {
                v["modelId"] = json!(slot.model.trim());
            }
            let key = slot.key.value.trim();
            if !key.is_empty() {
                v["apiKey"] = json!(key);
            }
        }
        v
    }

    /// The `initModel` config for a server provider; `None` for this device.
    /// It holds the API key: pass it to the bridge only, never log or store it.
    ///
    /// The chosen provider's settings are at the top level and the others in
    /// `fallback`, so a bridge without fallback support still uses the chosen one.
    pub fn config_json(&self, profile: &str) -> Option<String> {
        if !self.is_server() {
            return None;
        }
        let mut v = self.entry(self.kind);
        v["engine"] = json!("openai");
        v["allowCloud"] = json!(self.allow_cloud);
        v["maskPII"] = json!(self.mask_pii);
        v["maskMode"] = json!(self.mask_mode.js());
        v["maskSalt"] = json!(self.mask_salt);
        v["profile"] = json!(profile);
        v["maxNewTokens"] = json!(SERVER_MAX_TOKENS);
        let fallback: Vec<Value> = self
            .usable_fallback()
            .into_iter()
            .map(|k| self.entry(k))
            .collect();
        if !fallback.is_empty() {
            v["fallback"] = Value::Array(fallback);
        }
        Some(v.to_string())
    }
}

thread_local! {
    static SERVER_ENGINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The page has one model worker, shared with swarm serving. While it holds a
/// server engine (and maybe the person's key), peers must not be answered with it.
pub fn set_server_engine(active: bool) {
    SERVER_ENGINE.with(|s| s.set(active));
}

pub fn server_engine_active() -> bool {
    SERVER_ENGINE.with(std::cell::Cell::get)
}

/// `webllm.lastProviderInfo()` JSON (`{host, switched}`) as "switched to <host>".
pub fn switched_note(json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    if v.get("switched")?.as_bool() != Some(true) {
        return None;
    }
    Some(format!("switched to {}", v.get("host")?.as_str()?))
}

/// The status line for a connected server: `model` is "name @ host", and a host
/// other than the chosen one means the fallback list took over.
pub fn connected_status(model: &str, chosen_host: Option<&str>) -> String {
    match (model.rsplit_once(" @ "), chosen_host) {
        (Some((_, host)), Some(chosen)) if host != chosen => {
            format!("Connected to {model} (switched to {host})")
        }
        _ => format!("Connected to {model}"),
    }
}

/// The "where the model runs" section of the model picker.
pub fn provider_ui(ui: &mut egui::Ui, p: &mut ProviderSettings) {
    ui.strong("Where the model runs");
    for kind in ProviderKind::ALL {
        ui.radio_value(&mut p.kind, kind, kind.label());
    }
    if !p.is_server() {
        return;
    }
    let kind = p.kind;
    ui.separator();
    slot_ui(ui, p, kind);

    ui.add_space(4.0);
    egui::CollapsingHeader::new("Fallback list (optional)")
        .id_salt("provider_fallback")
        .show(ui, |ui| fallback_ui(ui, p));
    if let Some(problem) = p.problem() {
        ui.colored_label(ui.visuals().warn_fg_color, problem);
    } else {
        ui.weak("Close this window and press Connect.");
    }
}

fn slot_ui(ui: &mut egui::Ui, p: &mut ProviderSettings, kind: ProviderKind) {
    if kind == ProviderKind::Lfm3 {
        ui.weak("llama.cpp at 127.0.0.1:8091. Chats leave the browser but stay on this computer.");
        return;
    }
    ui.push_id(("slot", kind as u8), |ui| {
        if let Some(host) = host_of(p.url(kind)) {
            ui.weak(format!("Chats are sent to {host}."));
        }
        let Some(slot) = p.slot_mut(kind) else {
            return;
        };
        egui::Grid::new("slot_grid").num_columns(2).show(ui, |ui| {
            if kind == ProviderKind::Server {
                ui.label("Address");
                ui.add(
                    egui::TextEdit::singleline(&mut slot.base_url)
                        .hint_text("http://127.0.0.1:8080"),
                );
                ui.end_row();
            }
            ui.label("Model");
            ui.add_enabled(
                !slot.first_model || kind == ProviderKind::OpenRouter,
                egui::TextEdit::singleline(&mut slot.model).hint_text(
                    if kind == ProviderKind::OpenRouter {
                        "name ending in :free"
                    } else {
                        "model name"
                    },
                ),
            );
            ui.end_row();
            ui.label("API key");
            ui.add(egui::TextEdit::singleline(&mut slot.key.value).password(true));
            ui.end_row();
        });
        if kind != ProviderKind::OpenRouter {
            ui.checkbox(&mut slot.first_model, "Use the server's first model");
        }
        ui.checkbox(&mut slot.key.remember, "Remember on this device")
            .on_hover_text(
                "Off: the key is forgotten when the page closes. On: it is saved in this browser.",
            );
    });
}

fn fallback_ui(ui: &mut egui::Ui, p: &mut ProviderSettings) {
    ui.weak("Tried in this order when rate limited or temporarily failing.");
    let mut up = None;
    let mut remove = None;
    for (i, kind) in p.fallback.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(format!("{}. {}", i + 1, kind.label()));
            if ui.add_enabled(i > 0, egui::Button::new("Up")).clicked() {
                up = Some(i);
            }
            if ui.button("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = up {
        p.fallback.swap(i, i - 1);
    }
    if let Some(i) = remove {
        p.fallback.remove(i);
    }
    ui.horizontal_wrapped(|ui| {
        for kind in ProviderKind::ALL {
            if kind != ProviderKind::Device
                && kind != p.kind
                && !p.fallback.contains(&kind)
                && ui.button(format!("Add {}", kind.label())).clicked()
            {
                p.fallback.push(kind);
            }
        }
    });
    for kind in p.fallback.clone() {
        if kind == p.kind {
            continue;
        }
        ui.separator();
        ui.label(kind.label());
        slot_ui(ui, p, kind);
        let why = p.incomplete(kind).or_else(|| {
            (is_cloud(p.url(kind)) && !p.allow_cloud)
                .then_some("Skipped until cloud sending is turned on")
        });
        if let Some(why) = why {
            ui.weak(why);
        }
    }
}

/// The consent switch, and when on, who gets the data, the bytes sent and masking.
/// `sent` is the privacy meter's count for other servers.
pub fn consent_ui(ui: &mut egui::Ui, p: &mut ProviderSettings, sent: Option<u64>) {
    ui.checkbox(&mut p.allow_cloud, "Send my chats to a cloud provider");
    if !p.allow_cloud {
        return;
    }
    let hosts = p.cloud_hosts();
    if hosts.is_empty() {
        ui.weak("The chosen provider is not a cloud service, so nothing goes to one.");
    } else {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            format!("Your chats are sent to {}.", hosts.join(", then ")),
        );
    }
    match sent {
        Some(n) => ui.weak(format!(
            "Privacy meter: {} sent to other servers.",
            crate::apps::landing::format_bytes(n)
        )),
        None => ui.weak("Privacy meter: not available."),
    };
    ui.checkbox(&mut p.mask_pii, "Mask personal data")
        .on_hover_text("Card, Aadhaar, PAN, email and phone numbers are masked before sending.");
    if p.mask_pii {
        ui.horizontal(|ui| {
            for mode in [MaskMode::Redact, MaskMode::Pseudonym] {
                ui.radio_value(&mut p.mask_mode, mode, mode.label());
            }
        });
    }
}

/// Bytes sent to other servers, out of a `pocagiMeter.snapshot()` JSON string.
pub fn other_sent_from_snapshot(json: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(json).ok()?;
    v.get("other")?.get("sent")?.as_f64().map(|n| n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-test-0123456789";

    fn with_keys(remember: bool) -> ProviderSettings {
        let mut p = ProviderSettings::default();
        for slot in [&mut p.server, &mut p.openrouter, &mut p.nvidia] {
            slot.key = SecretKey {
                value: KEY.to_owned(),
                remember,
            };
        }
        p
    }

    #[test]
    fn a_key_is_persisted_only_when_remember_is_ticked() {
        let off = serde_json::to_string(&with_keys(false)).unwrap();
        assert!(!off.contains(KEY), "{off}");
        let back: ProviderSettings = serde_json::from_str(&off).unwrap();
        assert!(back.secrets().is_empty());
        let on = serde_json::to_string(&with_keys(true)).unwrap();
        let back: ProviderSettings = serde_json::from_str(&on).unwrap();
        assert_eq!(back.server.key.value, KEY);
    }

    #[test]
    fn debug_never_prints_a_key() {
        assert!(!format!("{:?}", with_keys(true)).contains(KEY));
    }

    #[test]
    fn defaults_are_private() {
        let p = ProviderSettings::default();
        assert_eq!(p.kind, ProviderKind::Device);
        assert!(!p.allow_cloud);
        assert!(p.mask_pii);
        assert_eq!(p.config_json("full"), None);
        let old: ProviderSettings = serde_json::from_str("{}").unwrap();
        assert!(!old.allow_cloud && old.mask_pii);
    }

    #[test]
    fn local_and_cloud_addresses_are_told_apart() {
        for url in [
            "http://127.0.0.1:8091",
            "http://localhost/v1",
            "http://[::1]:80",
        ] {
            assert!(is_loopback(url) && !is_cloud(url), "{url}");
        }
        for url in [
            "http://192.168.1.4:8080",
            "http://box.local",
            "http://[fd00::1]",
        ] {
            assert!(!is_loopback(url) && !is_cloud(url), "{url}");
        }
        for url in [
            "https://openrouter.ai/api/v1",
            "http://127.0.0.1@evil.example",
            "https://127.example.com",
            "https://fdic.gov",
            "nonsense",
        ] {
            assert!(!is_loopback(url) && is_cloud(url), "{url}");
        }
    }

    #[test]
    fn a_cloud_server_needs_consent_and_free_names_are_checked() {
        let mut p = ProviderSettings {
            kind: ProviderKind::OpenRouter,
            ..ProviderSettings::default()
        };
        p.openrouter.model = "some/model".to_owned();
        assert!(p.problem().unwrap().contains(":free"));
        p.openrouter.model = "some/model:free".to_owned();
        assert!(p.problem().unwrap().contains("cloud provider"));
        assert!(p.cloud_hosts().is_empty());
        p.allow_cloud = true;
        assert_eq!(p.problem(), None);
        assert_eq!(p.cloud_hosts(), ["openrouter.ai"]);
    }

    #[test]
    fn the_config_carries_the_primary_on_top_and_consented_fallbacks() {
        let mut p = with_keys(false);
        p.kind = ProviderKind::Lfm3;
        p.fallback = vec![ProviderKind::Nvidia, ProviderKind::Lfm3];
        let v: Value = serde_json::from_str(&p.config_json("core").unwrap()).unwrap();
        assert_eq!(v["engine"], "openai");
        assert_eq!(v["baseUrl"], LFM3_URL);
        assert_eq!(v["allowCloud"], false);
        assert!(v.get("apiKey").is_none(), "no other provider's key");
        assert!(
            v.get("fallback").is_none(),
            "no cloud fallback without consent"
        );
        assert!(p.stays_on_computer());

        p.allow_cloud = true;
        let v: Value = serde_json::from_str(&p.config_json("core").unwrap()).unwrap();
        assert_eq!(v["fallback"][0]["preset"], "nvidia-free");
        assert_eq!(v["fallback"][0]["apiKey"], KEY);
        assert_eq!(v["fallback"][0]["autoModel"], true);
        assert_eq!(p.cloud_hosts(), ["integrate.api.nvidia.com"]);
        assert!(!p.stays_on_computer());
    }

    #[test]
    fn the_meter_reading_is_the_other_category() {
        assert_eq!(
            other_sent_from_snapshot(r#"{"other":{"sent":42,"received":1}}"#),
            Some(42)
        );
        assert_eq!(other_sent_from_snapshot("{}"), None);
    }

    #[test]
    fn a_fallback_switch_is_reported() {
        assert_eq!(
            switched_note(r#"{"host":"b.example","switched":true}"#).as_deref(),
            Some("switched to b.example")
        );
        assert_eq!(switched_note(r#"{"host":"b","switched":false}"#), None);
        assert_eq!(switched_note(""), None);
        assert_eq!(connected_status("m @ a", Some("a")), "Connected to m @ a");
        assert!(connected_status("m @ b", Some("a")).contains("switched to b"));
    }

    #[test]
    fn the_settings_render_for_every_provider() {
        let ctx = egui::Context::default();
        for kind in ProviderKind::ALL {
            let mut p = ProviderSettings {
                kind,
                allow_cloud: true,
                fallback: vec![ProviderKind::Server, ProviderKind::OpenRouter],
                ..ProviderSettings::default()
            };
            let _ = ctx.run_ui(Default::default(), |ui| {
                provider_ui(ui, &mut p);
                consent_ui(ui, &mut p, Some(2048));
            });
        }
    }
}
