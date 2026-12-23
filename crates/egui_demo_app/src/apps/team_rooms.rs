//! Team rooms: a private swarm room named by a link, plus "lend my GPU" and "borrow a peer's GPU".
//!
//! A team room is a room name and a secret. The invite link carries both in the URL *fragment*
//! (`https://pocagi.com/#swarm?room=<name>&k=<secret>`), which browsers never send to a server.
//! The secret does two jobs:
//! - the signalling room is `<name>-<16 hex of SHA-256(name, secret)>`, so someone who only knows
//!   the name (or has the wrong secret) never even meets the members;
//! - it is mixed into every sealed key wrap (`swarm::crypto::set_room_secret`), so even a peer
//!   that reached the room could not read or forge a wrap without it.
//!
//! A room without `k` (`?room=<name>`, the test hook) behaves exactly as before.
//!
//! Everything but the location/storage/UI glue is plain Rust and host-tested.

use super::swarm::{
    agent::Agent,
    proto::{PeerInfo, RoomCaps, short},
};
use hkdf::Hkdf;
use sha2::{Digest as _, Sha256};
use std::cell::{Cell, RefCell};

const ID_DOMAIN: &[u8] = b"pocagi.room.id.v1\0";
const SEAL_INFO: &[u8] = b"pocagi.room.seal.v1";
/// Room names stay short so `<name>-<16 hex>` fits the signalling limit of 64.
pub const MAX_NAME: usize = 40;
const STORE_KEY: &str = "pocagi.team_room";

/// A room name and, for a team room, its secret.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoomSpec {
    pub name: String,
    pub secret: Option<String>,
}

fn word_chars(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= MAX_NAME && word_chars(n)
}

/// The shortest room secret accepted: 22 base64url characters carry 132 bits. A shorter hand-made
/// secret could be guessed offline, because the room id is a plain SHA-256 of name and secret and
/// is published to relays and trackers.
pub const MIN_SECRET_CHARS: usize = 22;

pub fn valid_secret(k: &str) -> bool {
    (MIN_SECRET_CHARS..=64).contains(&k.len()) && word_chars(k)
}

/// Why a secret was refused, in words a person can act on.
pub const SHORT_SECRET_WHY: &str = "That room secret is too short (it needs at least 22 characters, 128 bits). \
A short secret can be guessed offline from the public room id. Ask for a new invite, or create a new team room.";

impl RoomSpec {
    pub fn is_team(&self) -> bool {
        self.secret.is_some()
    }

    /// The signalling room name handed to the transport. Without a secret it is the name
    /// itself (old behaviour); with one, the name plus a hash only members can compute.
    pub fn transport_room(&self) -> String {
        match &self.secret {
            None => self.name.clone(),
            Some(k) => {
                let mut h = Sha256::new();
                h.update(ID_DOMAIN);
                h.update(self.name.as_bytes());
                h.update([0]);
                h.update(k.as_bytes());
                let d = h.finalize();
                let hex: String = d.iter().take(8).map(|b| format!("{b:02x}")).collect();
                format!("{}-{hex}", self.name)
            }
        }
    }

    /// The key mixed into sealed wraps, or `None` for a room without a secret.
    pub fn seal_secret(&self) -> Option<[u8; 32]> {
        let k = self.secret.as_ref()?;
        let mut out = [0u8; 32];
        Hkdf::<Sha256>::new(Some(self.name.as_bytes()), k.as_bytes())
            .expand(SEAL_INFO, &mut out)
            .ok()?;
        Some(out)
    }

    /// The link to give to teammates. `base` is the page URL without query or fragment.
    pub fn invite(&self, base: &str) -> String {
        let mut s = format!("{base}#swarm?room={}", self.name);
        if let Some(k) = &self.secret {
            s.push_str("&k=");
            s.push_str(k);
        }
        s
    }
}

/// A fresh room: `team-xxxxxx` and a 22-character base64url secret (132 bits: 6 bits per character,
/// drawn with `byte & 63`, which is unbiased).
pub fn generate() -> RoomSpec {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut b = [0u8; 28];
    getrandom_03::fill(&mut b).expect("OS random source unavailable");
    let pick = |x: u8| ALPHABET[usize::from(x) % ALPHABET.len()] as char;
    let name: String = b[..6].iter().map(|x| pick(*x)).collect();
    let secret: String = b[6..].iter().map(|x| B64URL[usize::from(x & 63)] as char).collect();
    RoomSpec { name: format!("team-{name}"), secret: Some(secret) }
}

fn param(s: &str, key: &str) -> Option<String> {
    s.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| v.to_owned())
    })
}

/// `room=..&k=..` parameters (no leading `?`/`#`).
pub fn parse_params(s: &str) -> Option<RoomSpec> {
    let name = param(s, "room").filter(|n| valid_name(n))?;
    let secret = param(s, "k").filter(|k| valid_secret(k));
    Some(RoomSpec { name, secret })
}

/// Parse an invite: a full link, a bare `#swarm?room=..&k=..`, or just `room=..&k=..`.
/// A malformed `k` makes the whole link invalid rather than silently joining unprotected.
pub fn parse_invite(link: &str) -> Option<RoomSpec> {
    let link = link.trim();
    let tail = match link.split_once('#') {
        Some((_, frag)) => frag,
        None => link.split_once('?').map_or(link, |(_, q)| q),
    };
    let tail = tail.split_once('?').map_or(tail, |(_, q)| q);
    let spec = parse_params(tail)?;
    if param(tail, "k").is_some() && spec.secret.is_none() {
        return None;
    }
    Some(spec)
}

/// Does an invite carry a `k=` that is too short (so the link must be re-created)?
pub fn invite_problem(link: &str) -> Option<&'static str> {
    let link = link.trim();
    let tail = match link.split_once('#') {
        Some((_, frag)) => frag,
        None => link.split_once('?').map_or(link, |(_, q)| q),
    };
    let tail = tail.split_once('?').map_or(tail, |(_, q)| q);
    param(tail, "k").filter(|k| !valid_secret(k)).map(|_| SHORT_SECRET_WHY)
}

/// The room this page was opened for. The secret is read ONLY from the fragment
/// (`#swarm?room=..&k=..`), which is never sent to a server; query strings are logged and sent in
/// `Referer`. The query (`?room=..`) only names a room (the test hook), and honours `&k=` only
/// together with `test=1`. A fragment whose `k` is present but invalid opens nothing (it must not
/// silently join an unprotected room).
pub fn from_location(search: &str, hash: &str) -> Option<RoomSpec> {
    let q = search.strip_prefix('?').unwrap_or(search);
    let frag = hash.strip_prefix('#').unwrap_or(hash);
    let frag = frag.split_once('?').map_or(frag, |(_, r)| r);
    if param(frag, "k").is_some_and(|k| !valid_secret(&k)) {
        return None;
    }
    let from_frag = parse_params(frag);
    let mut from_query = parse_params(q);
    if param(q, "test").as_deref() != Some("1") {
        if let Some(spec) = from_query.as_mut() {
            spec.secret = None;
        }
    }
    match (from_query, from_frag) {
        (Some(q), Some(f)) if q.name == f.name => Some(RoomSpec { name: q.name, secret: f.secret.or(q.secret) }),
        (Some(q), _) => Some(q),
        (None, f) => f,
    }
}

// ------------------------------------------------------------------ device capability

/// How this member looks to the room, from the table the agent keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub peer_id: String,
    pub short_id: String,
    pub nickname: String,
    pub me: bool,
    /// `None` for a peer that does not advertise capabilities (older build).
    pub webgpu: Option<bool>,
    pub lending: Option<bool>,
    pub model_id: String,
    pub model_ready: bool,
    pub tier: String,
    pub tok_per_s_x10: u32,
}

impl Member {
    pub fn caps_text(&self) -> String {
        let gpu = match self.webgpu {
            Some(true) => "WebGPU",
            Some(false) => "no WebGPU",
            None => "device unknown",
        };
        let model = if self.model_ready {
            if self.tier.is_empty() { self.model_id.clone() } else { format!("{} ({})", self.model_id, self.tier) }
        } else {
            "no model loaded".to_owned()
        };
        let lend = match self.lending {
            Some(true) => "lending",
            Some(false) => "not lending",
            None => "lending unknown",
        };
        format!("{gpu} · {model} · {lend}")
    }
}

/// The room's members as this peer sees them (itself first), peers gone silent left out.
pub fn members(agent: &Agent, my_caps: Option<&RoomCaps>, my_model_ready: bool, now_ms: u64) -> Vec<Member> {
    let mut out = vec![Member {
        peer_id: agent.peer_id.clone(),
        short_id: short(&agent.peer_id),
        nickname: agent.nickname.clone(),
        me: true,
        webgpu: my_caps.map(|c| c.webgpu),
        lending: my_caps.map(|c| c.lending),
        model_id: agent.model_id.clone(),
        model_ready: my_model_ready,
        tier: my_caps.map(|c| c.tier.clone()).unwrap_or_default(),
        tok_per_s_x10: 0,
    }];
    for p in agent.peers.sorted() {
        if p.peer_id == agent.peer_id || p.is_stale(now_ms) {
            continue;
        }
        out.push(member_of(p, agent.peers.room_caps(&p.peer_id)));
    }
    out
}

fn member_of(p: &PeerInfo, caps: Option<&RoomCaps>) -> Member {
    Member {
        peer_id: p.peer_id.clone(),
        short_id: short(&p.peer_id),
        nickname: p.nickname.clone(),
        me: false,
        webgpu: caps.map(|c| c.webgpu),
        lending: caps.map(|c| c.lending),
        model_id: p.model_id.clone(),
        model_ready: p.model_ready,
        tier: caps.map(|c| c.tier.clone()).unwrap_or_default(),
        tok_per_s_x10: (p.tok_per_s.max(0.0) * 10.0) as u32,
    }
}

/// The best peer to borrow from: WebGPU, lending, model loaded; fastest first, id breaks ties.
pub fn pick_lender(members: &[Member]) -> Option<&Member> {
    members
        .iter()
        .filter(|m| !m.me && m.webgpu == Some(true) && m.lending == Some(true) && m.model_ready)
        .max_by(|a, b| a.tok_per_s_x10.cmp(&b.tok_per_s_x10).then_with(|| b.peer_id.cmp(&a.peer_id)))
}

/// What the model picker should offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BorrowOffer {
    /// This browser has a usable GPU: nothing to borrow.
    NotNeeded,
    /// No GPU here and nobody lending right now.
    NoLender,
    Available { peer_id: String, label: String },
}

pub fn borrow_offer(gpu_ok: bool, members: &[Member]) -> BorrowOffer {
    if gpu_ok {
        return BorrowOffer::NotNeeded;
    }
    match pick_lender(members) {
        Some(m) => BorrowOffer::Available { peer_id: m.peer_id.clone(), label: format!("{}#{}", m.nickname, m.short_id) },
        None => BorrowOffer::NoLender,
    }
}

/// While borrowing: keep going, or the lender left and the turn must fall back?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Borrowing {
    Keep,
    /// Fall back to the local model; show this notice.
    LenderLeft(String),
}

pub fn borrow_check(gpu_ok: bool, members: &[Member]) -> Borrowing {
    match borrow_offer(gpu_ok, members) {
        BorrowOffer::Available { .. } | BorrowOffer::NotNeeded => Borrowing::Keep,
        BorrowOffer::NoLender => Borrowing::LenderLeft(
            "The peer lending its GPU left the room. Using this browser's CPU model instead (generative UI is less reliable there).".to_owned(),
        ),
    }
}

// ------------------------------------------------------------------ process state

thread_local! {
    static ACTIVE: RefCell<Option<Option<RoomSpec>>> = const { RefCell::new(None) };
    static LENDING: Cell<bool> = const { Cell::new(false) };
    static TIER: RefCell<String> = const { RefCell::new(String::new()) };
    static CATALOG_GPU: Cell<Option<bool>> = const { Cell::new(None) };
    static GPU_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    /// The page was opened with an invite whose secret is too short.
    static SHORT_LINK: Cell<bool> = const { Cell::new(false) };
}

/// The room this page is in, resolved once (URL first, then the room this browser last created or joined).
pub fn active() -> Option<RoomSpec> {
    if let Some(v) = ACTIVE.with(|a| a.borrow().clone()) {
        return v;
    }
    let (search, hash) = location_parts();
    let spec = from_location(&search, &hash).or_else(stored);
    SHORT_LINK.with(|c| c.set(invite_problem(&hash).is_some()));
    set_active(spec.clone());
    spec
}

pub fn set_active(spec: Option<RoomSpec>) {
    ACTIVE.with(|a| *a.borrow_mut() = Some(spec));
}

/// The active room when it is a team room.
pub fn active_team() -> Option<RoomSpec> {
    active().filter(RoomSpec::is_team)
}

/// Make the room's secret effective in the sealing layer. Call before any envelope is sent.
pub fn install() {
    super::swarm::crypto::set_room_secret(active().and_then(|s| s.seal_secret()));
}

pub fn lending() -> bool {
    LENDING.with(Cell::get)
}

pub fn set_lending(on: bool) {
    LENDING.with(|c| c.set(on));
}

pub fn set_tier(tier: &str) {
    TIER.with(|t| *t.borrow_mut() = tier.to_owned());
}

/// What the model picker's catalogue says about WebGPU (`device.webgpu`).
pub fn set_catalog_gpu(webgpu: bool) {
    CATALOG_GPU.with(|c| c.set(Some(webgpu)));
}

/// Test hook: pretend this browser has (`Some(true)`) or lacks (`Some(false)`) a usable WebGPU.
#[cfg_attr(not(any(test, target_arch = "wasm32")), expect(dead_code))]
pub fn set_gpu_override(v: Option<bool>) {
    GPU_OVERRIDE.with(|c| c.set(v));
}

/// Usable WebGPU here: the catalogue's verdict once known, else whether the browser exposes one.
pub fn gpu_ok() -> bool {
    if let Some(v) = GPU_OVERRIDE.with(Cell::get) {
        return v;
    }
    CATALOG_GPU.with(Cell::get).unwrap_or_else(navigator_has_gpu)
}

/// What this peer advertises in `Hello`; `None` outside a team room.
pub fn local_caps() -> Option<RoomCaps> {
    active_team()?;
    Some(RoomCaps { webgpu: gpu_ok(), lending: lending() && gpu_ok(), tier: TIER.with(|t| t.borrow().clone()) })
}

// ------------------------------------------------------------------ browser glue

#[cfg(target_arch = "wasm32")]
fn location_parts() -> (String, String) {
    web_sys::window()
        .map(|w| {
            let l = w.location();
            (l.search().unwrap_or_default(), l.hash().unwrap_or_default())
        })
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
fn location_parts() -> (String, String) {
    (String::new(), String::new())
}

#[cfg(target_arch = "wasm32")]
fn navigator_has_gpu() -> bool {
    web_sys::window()
        .and_then(|w| js_sys::Reflect::get(&w.navigator(), &"gpu".into()).ok())
        .is_some_and(|g| !g.is_undefined() && !g.is_null())
}

#[cfg(not(target_arch = "wasm32"))]
fn navigator_has_gpu() -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn stored() -> Option<RoomSpec> {
    #[cfg(target_arch = "wasm32")]
    {
        let raw = storage()?.get_item(STORE_KEY).ok().flatten()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let name = v.get("name")?.as_str()?.to_owned();
        let secret = v.get("k")?.as_str()?.to_owned();
        (valid_name(&name) && valid_secret(&secret)).then_some(RoomSpec { name, secret: Some(secret) })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = STORE_KEY;
        None
    }
}

fn store(spec: Option<&RoomSpec>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(st) = storage() {
        match spec.and_then(|s| s.secret.as_ref().map(|k| (s, k))) {
            Some((s, k)) => {
                let _ = st.set_item(STORE_KEY, &serde_json::json!({ "name": s.name, "k": k }).to_string());
            }
            None => {
                let _ = st.remove_item(STORE_KEY);
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = spec;
}

/// Page URL without query or fragment, the base of an invite link.
pub fn page_base() -> String {
    #[cfg(target_arch = "wasm32")]
    if let Some(w) = web_sys::window() {
        let l = w.location();
        return format!("{}{}", l.origin().unwrap_or_default(), l.pathname().unwrap_or_default());
    }
    "https://pocagi.com/".to_owned()
}

/// Remember `spec` and put its invite in the address bar without reloading (test hook; the
/// transport has not started yet).
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn adopt(spec: &RoomSpec) {
    store(Some(spec));
    set_active(Some(spec.clone()));
    install();
    #[cfg(target_arch = "wasm32")]
    if let Some(w) = web_sys::window() {
        let _ = w.location().set_hash(&format!("swarm?room={}&k={}", spec.name, spec.secret.clone().unwrap_or_default()));
    }
}

/// Join `spec` for real: remember it, point the address bar at its invite and reload, so the
/// whole page (signalling, sealing, caches) starts clean inside the room.
pub fn join_and_reload(spec: &RoomSpec) {
    store(Some(spec));
    #[cfg(target_arch = "wasm32")]
    if let Some(w) = web_sys::window() {
        let l = w.location();
        let _ = l.set_search("");
        let _ = l.set_hash(&format!("swarm?room={}&k={}", spec.name, spec.secret.clone().unwrap_or_default()));
        let _ = l.reload();
    }
    #[cfg(not(target_arch = "wasm32"))]
    set_active(Some(spec.clone()));
}

/// Leave and forget the room (drops the stored secret and the invite from the address bar).
pub fn leave_and_reload() {
    store(None);
    set_active(None);
    #[cfg(target_arch = "wasm32")]
    if let Some(w) = web_sys::window() {
        let l = w.location();
        if let Ok(path) = l.pathname() {
            let _ = l.set_href(&path);
        }
    }
}

// ------------------------------------------------------------------ the panel

/// What the person asked for in the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    None,
    Create,
    Join(RoomSpec),
    Leave,
}

#[derive(Default)]
pub struct PanelState {
    pub join_text: String,
    pub join_error: Option<String>,
}

pub fn panel(ui: &mut egui::Ui, st: &mut PanelState, members: &[Member]) -> PanelAction {
    let mut act = PanelAction::None;
    let team = active_team();
    egui::CollapsingHeader::new("Team room").id_salt("team_room").default_open(true).show(ui, |ui| {
        match &team {
            None => {
                if SHORT_LINK.with(Cell::get) {
                    ui.colored_label(ui.visuals().warn_fg_color, SHORT_SECRET_WHY);
                }
                ui.weak("A private room only people with the link can enter. The secret stays in the link's fragment, which is never sent to a server.");
                ui.horizontal(|ui| {
                    if ui.button("Create team room").clicked() {
                        act = PanelAction::Create;
                    }
                    ui.add(egui::TextEdit::singleline(&mut st.join_text).hint_text("paste an invite link").desired_width(260.0));
                    if ui.button("Join").clicked() {
                        match parse_invite(&st.join_text) {
                            Some(spec) if spec.is_team() => act = PanelAction::Join(spec),
                            Some(_) => st.join_error = Some("That link has no secret (k=...).".to_owned()),
                            None => {
                                st.join_error = Some(match invite_problem(&st.join_text) {
                                    Some(why) => why.to_owned(),
                                    None => "That is not a team room invite link.".to_owned(),
                                });
                            }
                        }
                    }
                });
                if let Some(e) = &st.join_error {
                    ui.colored_label(ui.visuals().warn_fg_color, e);
                }
            }
            Some(spec) => {
                ui.label(format!("Room {}", spec.name));
                let mut link = spec.invite(&page_base());
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut link).desired_width(360.0));
                    if ui.button("Copy invite").clicked() {
                        ui.ctx().copy_text(spec.invite(&page_base()));
                    }
                });
                let can_lend = gpu_ok();
                let mut lend = lending() && can_lend;
                ui.add_enabled_ui(can_lend, |ui| {
                    if ui
                        .checkbox(&mut lend, "Lend my GPU to this room")
                        .on_hover_text("Room members can run chat turns on this browser's model. Off by default; your documents never leave.")
                        .on_disabled_hover_text("This browser has no usable WebGPU.")
                        .changed()
                    {
                        set_lending(lend);
                    }
                });
                ui.separator();
                ui.strong(format!("Members ({})", members.len()));
                for m in members {
                    ui.horizontal(|ui| {
                        ui.monospace(&m.short_id);
                        ui.label(if m.me { format!("{} (you)", m.nickname) } else { m.nickname.clone() });
                        ui.weak(m.caps_text());
                    });
                }
                if ui.button("Leave and forget this room").clicked() {
                    act = PanelAction::Leave;
                }
            }
        }
    });
    act
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, k: Option<&str>) -> RoomSpec {
        RoomSpec { name: name.into(), secret: k.map(str::to_owned) }
    }

    #[test]
    fn invite_build_and_parse_round_trip() {
        let s = spec("team-abc123", Some("k3y9k3y9k3y9k3y9k3y9k3"));
        let link = s.invite("https://pocagi.com/");
        assert_eq!(link, "https://pocagi.com/#swarm?room=team-abc123&k=k3y9k3y9k3y9k3y9k3y9k3");
        assert_eq!(parse_invite(&link), Some(s.clone()));
        assert_eq!(parse_invite("#swarm?room=team-abc123&k=k3y9k3y9k3y9k3y9k3y9k3"), Some(s.clone()));
        assert_eq!(parse_invite("room=team-abc123&k=k3y9k3y9k3y9k3y9k3y9k3"), Some(s));
        // The secret lives only in the fragment.
        assert!(!link.split('#').next().unwrap().contains("k3y9"));
    }

    #[test]
    fn invites_without_k_or_with_a_bad_k() {
        assert_eq!(parse_invite("https://pocagi.com/#swarm?room=plain"), Some(spec("plain", None)));
        assert_eq!(parse_invite("https://pocagi.com/?room=plain"), Some(spec("plain", None)));
        // A present but malformed secret must not silently join an unprotected room.
        assert_eq!(parse_invite("#swarm?room=plain&k=short"), None);
        assert_eq!(parse_invite("#swarm?room=bad name&k=abcdefgh12"), None);
        assert_eq!(parse_invite("#swarm?room=plain&k=password"), None, "8 chars is offline-guessable");
        assert_eq!(parse_invite("#swarm?room=plain&k=abcdefghijklmnopqrstu"), None, "21 chars is one short");
        assert!(parse_invite("#swarm?room=plain&k=abcdefghijklmnopqrstuv").is_some(), "22 chars is the minimum");
        assert!(invite_problem("#swarm?room=plain&k=password").is_some());
        assert!(invite_problem("#swarm?room=plain&k=abcdefghijklmnopqrstuv").is_none());
        assert_eq!(parse_invite("https://pocagi.com/#swarm"), None);
        assert_eq!(parse_invite("garbage"), None);
        assert_eq!(parse_invite(&format!("room={}", "x".repeat(MAX_NAME + 1))), None);
    }

    #[test]
    fn location_prefers_the_fragment_secret_and_ignores_the_test_snapshot_hash() {
        let k = "abcdefgh12345678ABCDEF";
        assert_eq!(from_location("", &format!("#swarm?room=r1&k={k}")), Some(spec("r1", Some(k))));
        assert_eq!(from_location("?room=r1", &format!("#swarm?room=r1&k={k}")), Some(spec("r1", Some(k))));
        assert_eq!(from_location("?room=r1&x=1", "#snap={\"a\":1}"), Some(spec("r1", None)));
        assert_eq!(from_location("?room=r1", &format!("#swarm?room=other&k={k}")), Some(spec("r1", None)));
        assert_eq!(from_location("", "#snap=%7B%7D"), None);
        assert_eq!(from_location("?test=1", ""), None);
    }

    #[test]
    fn the_secret_is_read_only_from_the_fragment_never_the_query_string() {
        let k = "abcdefgh12345678ABCDEF";
        // Production: a `k` in the query string is ignored, the room opens without a secret.
        assert_eq!(from_location(&format!("?room=r1&k={k}"), ""), Some(spec("r1", None)));
        assert_eq!(from_location(&format!("?anchor=swarm&room=r1&k={k}"), "#snap=1"), Some(spec("r1", None)));
        // Test hook: `test=1` keeps `k` in the query working.
        assert_eq!(from_location(&format!("?test=1&room=r1&k={k}"), ""), Some(spec("r1", Some(k))));
        // A fragment with a too-short secret opens nothing rather than an unprotected room.
        assert_eq!(from_location("", "#swarm?room=r1&k=short"), None);
        assert_eq!(from_location("?room=r1", "#swarm?room=r1&k=short"), None);
    }

    #[test]
    fn generated_secrets_have_at_least_128_bits() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let s = generate().secret.unwrap();
            // 22 base64url characters = 132 bits.
            assert_eq!(s.len(), 22);
            assert!(s.len() * 6 >= 128 && valid_secret(&s));
            assert!(s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
            seen.insert(s);
        }
        assert_eq!(seen.len(), 50);
        assert!(!valid_secret("abcdefgh12345678"), "16 chars (an old hand-typed secret) is refused");
        assert!(!valid_secret(&"a".repeat(65)) && !valid_secret(&format!("{}!", "a".repeat(22))));
    }

    #[test]
    fn transport_room_and_seal_secret_depend_on_the_secret() {
        let plain = spec("r1", None);
        assert_eq!(plain.transport_room(), "r1");
        assert_eq!(plain.seal_secret(), None);
        let a = spec("r1", Some("aaaaaaaa11"));
        let b = spec("r1", Some("bbbbbbbb22"));
        let c = spec("r2", Some("aaaaaaaa11"));
        assert_ne!(a.transport_room(), b.transport_room());
        assert_ne!(a.transport_room(), c.transport_room());
        assert_eq!(a.transport_room(), spec("r1", Some("aaaaaaaa11")).transport_room());
        assert!(a.transport_room().starts_with("r1-") && a.transport_room().len() == 3 + 16);
        assert!(a.transport_room().len() <= 64);
        assert!(a.seal_secret().is_some());
        assert_ne!(a.seal_secret(), b.seal_secret());
        assert_ne!(a.seal_secret(), c.seal_secret());
        // The room id does not reveal the seal key.
        let longest = spec(&"n".repeat(MAX_NAME), Some("aaaaaaaa11"));
        assert!(longest.transport_room().len() <= 64);
    }

    #[test]
    fn generated_rooms_are_valid_and_unique() {
        let (a, b) = (generate(), generate());
        assert!(valid_name(&a.name) && valid_secret(a.secret.as_deref().unwrap()));
        assert_ne!(a, b);
        assert_eq!(parse_invite(&a.invite("https://x/")), Some(a));
    }

    #[test]
    fn a_wrong_secret_lands_in_a_different_room_and_cannot_open_messages() {
        use super::super::swarm::{crypto, identity::Identity, proto::{Envelope, Kind, Payload}};
        let right = spec("r1", Some("aaaaaaaa11"));
        let wrong = spec("r1", Some("bbbbbbbb22"));
        assert_ne!(right.transport_room(), wrong.transport_room());
        let (a, b) = (Identity::generate(), Identity::generate());
        let env = Envelope {
            msg_id: "m".into(), task_id: "t".into(), root_id: "t".into(), kind: Kind::Task, origin: a.peer_id(), target: None,
            hops: 0, max_hops: 3, deadline: 9, path: vec![a.peer_id()], payload: Payload::Opine { topic: "private".into() },
        };
        let rec = [(b.peer_id(), b.public_key_bytes())];
        crypto::set_room_secret(right.seal_secret());
        let sealed = crypto::seal(&a, env, &rec);
        assert!(crypto::open(&[&b], &a.public_key_bytes(), &sealed).is_ok());
        crypto::set_room_secret(wrong.seal_secret());
        assert!(crypto::open(&[&b], &a.public_key_bytes(), &sealed).is_err());
        crypto::set_room_secret(None);
        assert!(crypto::open(&[&b], &a.public_key_bytes(), &sealed).is_err());
    }

    fn member(id: &str, gpu: Option<bool>, lend: Option<bool>, ready: bool, tps: u32) -> Member {
        Member {
            peer_id: id.into(), short_id: short(id), nickname: format!("n{id}"), me: false, webgpu: gpu, lending: lend,
            model_id: "m".into(), model_ready: ready, tier: String::new(), tok_per_s_x10: tps,
        }
    }

    #[test]
    fn only_a_lending_webgpu_peer_with_a_model_can_be_borrowed_and_the_fastest_wins() {
        let ms = vec![
            member("aaaa1", Some(true), Some(false), true, 900),
            member("bbbb2", Some(false), Some(true), true, 900),
            member("cccc3", Some(true), Some(true), false, 900),
            member("dddd4", None, None, true, 900),
            member("eeee5", Some(true), Some(true), true, 100),
            member("ffff6", Some(true), Some(true), true, 300),
        ];
        assert_eq!(pick_lender(&ms).map(|m| m.peer_id.as_str()), Some("ffff6"));
        let mut me = member("me00", Some(true), Some(true), true, 9999);
        me.me = true;
        assert_eq!(pick_lender(&[me]), None, "never borrow from yourself");
        assert_eq!(pick_lender(&[]), None);
    }

    #[test]
    fn the_picker_offers_borrowing_only_without_a_gpu_and_with_a_lender() {
        let lender = member("ffff6", Some(true), Some(true), true, 300);
        assert_eq!(borrow_offer(true, &[lender.clone()]), BorrowOffer::NotNeeded);
        assert_eq!(borrow_offer(false, &[]), BorrowOffer::NoLender);
        assert_eq!(borrow_offer(false, &[member("x", Some(true), Some(false), true, 1)]), BorrowOffer::NoLender);
        assert!(matches!(borrow_offer(false, &[lender.clone()]), BorrowOffer::Available { peer_id, .. } if peer_id == "ffff6"));
        assert_eq!(borrow_check(false, &[lender]), Borrowing::Keep);
        assert!(matches!(borrow_check(false, &[]), Borrowing::LenderLeft(n) if n.contains("left the room")));
        // Having a GPU again (or never needing one) never forces a fallback notice.
        assert_eq!(borrow_check(true, &[]), Borrowing::Keep);
    }

    #[test]
    fn capability_text_covers_old_peers() {
        assert_eq!(member("a", None, None, false, 0).caps_text(), "device unknown · no model loaded · lending unknown");
        let mut m = member("a", Some(true), Some(true), true, 0);
        m.tier = "Balanced".into();
        assert_eq!(m.caps_text(), "WebGPU · m (Balanced) · lending");
    }

    #[test]
    fn local_caps_exist_only_in_a_team_room_and_lending_needs_a_gpu() {
        set_active(None);
        assert_eq!(local_caps(), None);
        set_active(Some(spec("r1", None)));
        assert_eq!(local_caps(), None, "a plain named room advertises nothing");
        set_active(Some(spec("r1", Some("aaaaaaaa11"))));
        CATALOG_GPU.with(|c| c.set(Some(true)));
        set_lending(true);
        assert_eq!(local_caps(), Some(RoomCaps { webgpu: true, lending: true, tier: String::new() }));
        set_gpu_override(Some(false));
        assert_eq!(local_caps(), Some(RoomCaps { webgpu: false, lending: false, tier: String::new() }));
        set_gpu_override(None);
        set_lending(false);
        CATALOG_GPU.with(|c| c.set(None));
        set_active(None);
    }
}
