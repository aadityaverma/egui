//! "Help host pocagi": the opt-in to serve the app shell to other visitors (R0 9.5, 9.6, 12.6).
//!
//! The settings live in the page's JS bridge `globalThis.pocagiHosting`
//! (pocagi `src/release/hosting_settings.js`), which persists them in `localStorage`
//! and pushes them into the peer hub. This file is a view over it. Off by default (D2):
//! with no bridge, or no stored choice, nothing is served.
//!
//! The consent text MUST say that peers can see the user's IP address and that pocagi
//! traffic is visible to them (D2, R0 12.6).

use crate::apps::landing::format_bytes;

/// Shown next to the toggle, always. Keep in step with `CONSENT_TEXT` in `hosting_settings.js`.
pub const CONSENT: &str = "Other pocagi visitors will connect to your browser to download pocagi itself from you. \
While this is on, the peers you serve can see your IP address, and they can see that the traffic is pocagi traffic. \
Only the public, signed pocagi app files are shared: never your documents, chats or models. \
You can turn it off at any time. It is off unless you turn it on.";

pub const MIN_DAILY_MB: u32 = 10;
pub const MAX_DAILY_MB: u32 = 5000;
pub const MAX_UPLOADS: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub daily_mb: u32,
    pub max_uploads: u32,
    pub not_on_mobile_data: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            daily_mb: 500,
            max_uploads: MAX_UPLOADS,
            not_on_mobile_data: true,
        }
    }
}

impl Settings {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let d = Self::default();
        let num = |k: &str, lo: u32, hi: u32, dflt: u32| {
            v.get(k)
                .and_then(serde_json::Value::as_f64)
                .filter(|n| n.is_finite())
                .map_or(dflt, |n| (n.round().clamp(f64::from(lo), f64::from(hi))) as u32)
        };
        Self {
            enabled: v.get("enabled").and_then(serde_json::Value::as_bool) == Some(true),
            daily_mb: num("dailyMB", MIN_DAILY_MB, MAX_DAILY_MB, d.daily_mb),
            max_uploads: num("maxUploads", 1, MAX_UPLOADS, d.max_uploads),
            not_on_mobile_data: v.get("notOnMobileData").and_then(serde_json::Value::as_bool) != Some(false),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled,
            "dailyMB": self.daily_mb,
            "maxUploads": self.max_uploads,
            "notOnMobileData": self.not_on_mobile_data,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub enabled: bool,
    pub serving: bool,
    /// `off`, `ready`, `mobile-data`, `no-hub`, `daily-cap`, `no-build`, `hidden`.
    pub reason: String,
    pub build: Option<String>,
    pub peers: u64,
    pub served_today: u64,
    pub served_session: u64,
    pub daily_cap: u64,
}

impl Status {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let n = |k: &str| {
            v.get(k)
                .and_then(serde_json::Value::as_f64)
                .filter(|x| x.is_finite() && *x >= 0.0)
                .map_or(0, |x| x as u64)
        };
        Self {
            enabled: v.get("enabled").and_then(serde_json::Value::as_bool) == Some(true),
            serving: v.get("serving").and_then(serde_json::Value::as_bool) == Some(true),
            reason: v
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("off")
                .to_owned(),
            build: v.get("build").and_then(|b| match b {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            }),
            peers: n("peers"),
            served_today: n("servedToday"),
            served_session: n("servedSession"),
            daily_cap: n("dailyCap"),
        }
    }
}

/// "Serving build 7 to 3 peers · 12.0 MB today" and its paused or off variants.
pub fn status_line(s: &Status) -> String {
    let today = format_bytes(s.served_today);
    let build = s.build.as_deref().map_or(String::new(), |b| format!(" build {b}"));
    match s.reason.as_str() {
        _ if !s.enabled => "Not hosting".to_owned(),
        "mobile-data" => "Paused on mobile data".to_owned(),
        "no-hub" => "Not available on this page".to_owned(),
        "no-build" => "Waiting for a verified build to share".to_owned(),
        "daily-cap" => format!("Paused: daily limit reached · {today} today"),
        "hidden" => format!("Paused while this tab is hidden · {today} today"),
        _ if s.serving && s.peers == 0 => format!("Ready to serve{build} · no peers yet · {today} today"),
        _ if s.serving => {
            let plural = if s.peers == 1 { "peer" } else { "peers" };
            format!("Serving{build} to {} {plural} · {today} today", s.peers)
        }
        _ => format!("Not serving · {today} today"),
    }
}

/// Bytes served, from a `pocagiMeter.snapshot()` JSON string (the `hosting` category).
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn hosting_sent_from_snapshot(json: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let n = v.get("hosting")?.get("sent")?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n as u64)
}

/// "Served to other visitors: 12.0 MB".
pub fn hosting_meter_text(sent: Option<u64>) -> String {
    format!("Served to other visitors: {}", format_bytes(sent.unwrap_or(0)))
}

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::JsCast as _;

    fn bridge() -> Option<wasm_bindgen::JsValue> {
        let b = js_sys::Reflect::get(&js_sys::global(), &"pocagiHosting".into()).ok()?;
        (!b.is_undefined() && !b.is_null()).then_some(b)
    }

    /// Call `pocagiHosting.<method>(arg?)` and return its result as JSON.
    pub fn call(method: &str, arg: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        let b = bridge()?;
        let f: js_sys::Function = js_sys::Reflect::get(&b, &method.into()).ok()?.dyn_into().ok()?;
        let out = match arg {
            Some(a) => {
                let a = js_sys::JSON::parse(&a.to_string()).ok()?;
                f.call1(&b, &a).ok()?
            }
            None => f.call0(&b).ok()?,
        };
        let s = js_sys::JSON::stringify(&out).ok()?.as_string()?;
        serde_json::from_str(&s).ok()
    }

    pub fn hosting_sent() -> Option<u64> {
        let meter = js_sys::Reflect::get(&js_sys::global(), &"pocagiMeter".into()).ok()?;
        let f: js_sys::Function = js_sys::Reflect::get(&meter, &"snapshot".into()).ok()?.dyn_into().ok()?;
        let snap = f.call0(&meter).ok()?;
        super::hosting_sent_from_snapshot(&js_sys::JSON::stringify(&snap).ok()?.as_string()?)
    }
}

fn load_settings() -> Option<Settings> {
    #[cfg(target_arch = "wasm32")]
    {
        js::call("get", None).map(|v| Settings::from_json(&v))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

fn save_settings(_s: &Settings) -> Option<Settings> {
    #[cfg(target_arch = "wasm32")]
    {
        js::call("set", Some(&_s.to_json())).map(|v| Settings::from_json(&v))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

fn load_status() -> Status {
    #[cfg(target_arch = "wasm32")]
    {
        js::call("status", None).map_or_else(
            || Status { reason: "no-hub".to_owned(), ..Status::default() },
            |v| Status::from_json(&v),
        )
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Status { reason: "no-hub".to_owned(), ..Status::default() }
    }
}

fn load_hosting_sent() -> Option<u64> {
    #[cfg(target_arch = "wasm32")]
    {
        js::hosting_sent()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

/// Panel state kept in egui memory; the bridge owns the persisted truth.
#[derive(Clone)]
struct PanelState {
    settings: Settings,
    loaded: bool,
}

/// The "Help host pocagi" menu button for the top bar. Shows the consent text, the toggle,
/// the caps, the status line and the bytes served.
pub fn hosting_menu(ui: &mut egui::Ui) {
    let id = egui::Id::new("pocagi_hosting_panel");
    let mut st = ui.data_mut(|d| {
        d.get_temp::<PanelState>(id).unwrap_or(PanelState {
            settings: Settings::default(),
            loaded: false,
        })
    });
    if !st.loaded {
        if let Some(s) = load_settings() {
            st.settings = s;
        }
        st.loaded = true;
    }
    let status = load_status();
    let label = if st.settings.enabled { "🌐 Hosting: on" } else { "🌐 Help host pocagi" };
    ui.menu_button(label, |ui| {
        ui.set_max_width(360.0);
        ui.label(egui::RichText::new("Help host pocagi").strong());
        ui.add(egui::Label::new(CONSENT).wrap());
        let mut next = st.settings.clone();
        ui.checkbox(&mut next.enabled, "Help host pocagi (off by default)");
        ui.add_enabled_ui(next.enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label("Daily upload limit");
                ui.add(
                    egui::DragValue::new(&mut next.daily_mb)
                        .range(MIN_DAILY_MB..=MAX_DAILY_MB)
                        .suffix(" MB"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("At the same time");
                ui.add(egui::DragValue::new(&mut next.max_uploads).range(1..=MAX_UPLOADS).suffix(" uploads"));
            });
            ui.checkbox(&mut next.not_on_mobile_data, "Not on mobile data");
        });
        if next != st.settings {
            st.settings = save_settings(&next).unwrap_or(next);
        }
        ui.separator();
        ui.label(status_line(&status));
        ui.label(egui::RichText::new(hosting_meter_text(load_hosting_sent())).small());
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
    });
    ui.data_mut(|d| d.insert_temp(id, st));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_is_off() {
        let s = Settings::default();
        assert!(!s.enabled);
        assert_eq!((s.daily_mb, s.max_uploads), (500, 2));
        assert!(s.not_on_mobile_data);
        assert_eq!(Settings::from_json(&json!({})), s);
        assert_eq!(Settings::from_json(&json!({"enabled": "yes"})), s);
    }

    #[test]
    fn consent_names_ip_and_traffic() {
        assert!(CONSENT.contains("IP address"));
        assert!(CONSENT.contains("pocagi traffic"));
        assert!(CONSENT.contains("off unless you turn it on"));
    }

    #[test]
    fn settings_roundtrip_and_clamp() {
        let s = Settings { enabled: true, daily_mb: 120, max_uploads: 1, not_on_mobile_data: false };
        assert_eq!(Settings::from_json(&s.to_json()), s);
        let c = Settings::from_json(&json!({"dailyMB": 1e9, "maxUploads": 9, "enabled": true}));
        assert_eq!((c.daily_mb, c.max_uploads), (MAX_DAILY_MB, MAX_UPLOADS));
        assert_eq!(Settings::from_json(&json!({"maxUploads": 0})).max_uploads, 1);
    }

    #[test]
    fn status_lines() {
        let mut s = Status::default();
        assert_eq!(status_line(&s), "Not hosting");
        s.enabled = true;
        s.reason = "ready".into();
        s.serving = true;
        s.build = Some("7".into());
        s.peers = 3;
        s.served_today = 12 * 1024 * 1024;
        assert_eq!(status_line(&s), "Serving build 7 to 3 peers · 12.0 MB today");
        s.peers = 1;
        assert!(status_line(&s).contains("1 peer ·"));
        s.peers = 0;
        assert!(status_line(&s).starts_with("Ready to serve build 7 · no peers yet"));
        s.serving = false;
        s.reason = "mobile-data".into();
        assert_eq!(status_line(&s), "Paused on mobile data");
        s.reason = "daily-cap".into();
        assert!(status_line(&s).starts_with("Paused: daily limit"));
    }

    #[test]
    fn status_from_json() {
        let s = Status::from_json(&json!({"enabled": true, "serving": true, "reason": "ready", "build": 9,
            "peers": 2, "servedToday": 5, "servedSession": 4, "dailyCap": 10}));
        assert_eq!((s.build.as_deref(), s.peers, s.served_today, s.daily_cap), (Some("9"), 2, 5, 10));
        assert_eq!(Status::from_json(&json!({"peers": -3})).peers, 0);
    }

    #[test]
    fn meter_hosting_category() {
        let j = r#"{"files":{"sent":0,"received":0},"hosting":{"sent":2048,"received":0}}"#;
        assert_eq!(hosting_sent_from_snapshot(j), Some(2048));
        assert_eq!(hosting_sent_from_snapshot("{}"), None);
        assert_eq!(hosting_meter_text(Some(2048)), "Served to other visitors: 2.0 KB");
        assert_eq!(hosting_meter_text(None), "Served to other visitors: 0 B");
    }
}
