//! Transport C: WebRTC data channels between browsers.
//!
//! Signalling runs over a WebSocket on a host that is deliberately *not* the one
//! serving the page. WebRTC cannot negotiate without signalling, so if that rode
//! the same origin as the hub, this transport could never survive the failure it
//! exists to survive.
//!
//! Once negotiated, envelopes travel browser-to-browser with no server in the
//! data path. Delivery is per-peer rather than broadcast, so a message may reach
//! some peers and not others -- which is why [`super::proto`] is idempotent and
//! assumes loss.
//!
//! Signalling has two modes, chosen by [`super::fallback::signal_spec::resolve`]
//! from the `signal=` URL parameter / `signal_url` setting:
//!
//! - **Decentralised (default).** All negotiation is done in JS by
//!   `pocagi/src/signal_trystero.js` (Trystero over Nostr, `BitTorrent` trackers
//!   and MQTT, plus our libp2p relay), reached through `globalThis.pocagiSignal`.
//!   This file is then a thin wrapper: it hands JS the identity's sign/verify
//!   hooks, receives envelopes through a callback, and calls `broadcast`.
//! - **Mac dev fallback.** A `ws(s)://` URL selects the original WebSocket
//!   signalling against `signal/server.ts` with Rust-side negotiation below.
//!
//! wasm only.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use wasm_bindgen::{JsCast as _, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    MessageEvent, RtcConfiguration, RtcDataChannel, RtcDataChannelEvent, RtcDataChannelState,
    RtcIceCandidateInit, RtcPeerConnection, RtcPeerConnectionIceEvent, RtcSdpType,
    RtcSessionDescriptionInit, WebSocket,
};

use super::proto::Envelope;
use super::transport::{SwarmTransport, TransportHealth};

/// Public STUN only. A TURN relay would put a server back in the data path,
/// which is the thing this transport exists to avoid; peers that cannot
/// traverse simply never open a channel and the chain reports it.
const STUN: &str = "stun:stun.l.google.com:19302";

/// Cap on envelopes held while no link is up.
const PENDING_CAP: usize = 64;

struct Shared {
    me: String,
    inbox: Vec<Envelope>,
    /// Open data channels, by remote peer id.
    channels: HashMap<String, RtcDataChannel>,
    /// Connections mid-negotiation, kept alive so they are not dropped.
    conns: HashMap<String, RtcPeerConnection>,
    signal: Option<WebSocket>,
    last_error: Option<String>,
    dropped: usize,
    signal_open: bool,
    /// Wire texts published while no peer link was up yet (decentralised mode).
    pending: Vec<String>,
}

impl Shared {
    fn open_channels(&self) -> usize {
        self.channels
            .values()
            .filter(|c| c.ready_state() == RtcDataChannelState::Open)
            .count()
    }
}

pub struct WebRtcMesh {
    shared: Rc<RefCell<Shared>>,
    /// Present in decentralised mode.
    js: Option<JsSignal>,
}

/// The JS signalling handle plus what must stay alive with it.
struct JsSignal {
    handle: JsValue,
    /// libp2p relay used only to carry signalling frames (backend `relay`).
    relay: Rc<RefCell<Option<super::libp2p_relay::Libp2pRelay>>>,
}

impl Drop for JsSignal {
    fn drop(&mut self) {
        if let Ok(close) = js_sys::Reflect::get(&self.handle, &JsValue::from_str("close"))
            && let Some(f) = close.dyn_ref::<js_sys::Function>()
        {
            let _ = f.call0(&self.handle);
        }
        self.relay.borrow_mut().take();
    }
}

/// Deterministic tie-break so two peers never both offer ("glare"). The lower
/// id offers; the higher waits. Both sides compute the same answer without a
/// round trip.
fn i_offer(me: &str, other: &str) -> bool {
    me < other
}

fn send_signal(shared: &Rc<RefCell<Shared>>, msg: &serde_json::Value) {
    let text = msg.to_string();
    let borrow = shared.borrow();
    if let Some(ws) = borrow.signal.as_ref() {
        let _ = ws.send_with_str(&text);
    }
}

fn location_search() -> String {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .unwrap_or_default()
}

/// Value of `key` in a `?a=b&c=d` string (percent-decoded, `+` as space).
fn param(search: &str, key: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then(|| {
            js_sys::decode_uri_component(&v.replace('+', " "))
                .ok()
                .and_then(|s| s.as_string())
                .unwrap_or_else(|| v.to_owned())
        })
    })
}

impl WebRtcMesh {
    /// `signal_url` is the signalling setting: `auto` / a backend list
    /// (`nostr`, `torrent`, `mqtt`, `relay`) for the decentralised stack, or a
    /// `ws(s)://` URL for the Mac dev server (the old `wss://<mac>...`
    /// placeholder means `auto`). The `signal=` URL parameter overrides it.
    pub fn connect(signal_url: &str, me: &str) -> Self {
        use super::fallback::signal_spec::{SignalMode, resolve};
        let search = location_search();
        match resolve(signal_url, param(&search, "signal").as_deref()) {
            SignalMode::Legacy(url) => Self::connect_legacy(&url, me),
            SignalMode::Backends(backends) => Self::connect_js(&backends, me, &search),
        }
    }

    fn empty_shared(me: &str) -> Rc<RefCell<Shared>> {
        Rc::new(RefCell::new(Shared {
            me: me.to_owned(),
            inbox: Vec::new(),
            channels: HashMap::new(),
            conns: HashMap::new(),
            signal: None,
            last_error: None,
            dropped: 0,
            signal_open: false,
            pending: Vec::new(),
        }))
    }

    fn connect_js(backends: &[&'static str], me: &str, search: &str) -> Self {
        let shared = Self::empty_shared(me);
        let relay: Rc<RefCell<Option<super::libp2p_relay::Libp2pRelay>>> =
            Rc::new(RefCell::new(None));

        let global = js_sys::global();
        let hook = js_sys::Reflect::get(&global, &JsValue::from_str("pocagiSignal"))
            .ok()
            .filter(|h| !h.is_undefined() && !h.is_null());
        let start = hook
            .as_ref()
            .and_then(|h| js_sys::Reflect::get(h, &JsValue::from_str("start")).ok())
            .and_then(|f| f.dyn_into::<js_sys::Function>().ok());
        let (Some(hook), Some(start)) = (hook, start) else {
            shared.borrow_mut().last_error =
                Some("signalling unavailable: pocagiSignal missing (webllm_bridge.js not loaded)".to_owned());
            return Self { shared, js: None };
        };

        let opts = js_sys::Object::new();
        let set = |k: &str, v: &JsValue| {
            let _ = js_sys::Reflect::set(&opts, &JsValue::from_str(k), v);
        };
        set("me", &JsValue::from_str(me));
        let list = js_sys::Array::new();
        for b in backends {
            list.push(&JsValue::from_str(b));
        }
        set("backends", &list);
        // A team room signals in a room only its members can name (see team_rooms.rs).
        if let Some(room) = crate::apps::team_rooms::active_team() {
            set("roomId", &JsValue::from_str(&room.transport_room()));
        }

        // Identity hooks. The signing key never leaves Rust; JS only ever sees
        // proofs (a signed envelope carrying a binding string).
        let me_owned = me.to_owned();
        let sign = Closure::<dyn FnMut(String) -> String>::new(move |binding: String| {
            super::fallback::link_proof::make(&me_owned, &binding)
        });
        set("signLink", sign.as_ref());
        sign.forget();
        let verify = Closure::<dyn FnMut(String) -> JsValue>::new(move |proof: String| {
            match super::fallback::link_proof::verify(&proof) {
                Some((pid, binding)) => {
                    let o = js_sys::Object::new();
                    let _ = js_sys::Reflect::set(&o, &"pid".into(), &JsValue::from_str(&pid));
                    let _ = js_sys::Reflect::set(&o, &"binding".into(), &JsValue::from_str(&binding));
                    o.into()
                }
                None => JsValue::NULL,
            }
        });
        set("verifyLink", verify.as_ref());
        verify.forget();

        // Envelopes from authenticated links; each is still signature-checked.
        {
            let shared = Rc::clone(&shared);
            let on_msg = Closure::<dyn FnMut(String, String)>::new(move |_pid: String, text: String| {
                match super::identity::wire::decode(&text) {
                    super::identity::wire::Decoded::Accept(env) => shared.borrow_mut().inbox.push(env),
                    super::identity::wire::Decoded::Dropped => {}
                    super::identity::wire::Decoded::NotEnvelope => shared.borrow_mut().dropped += 1,
                }
            });
            set("onMessage", on_msg.as_ref());
            on_msg.forget();
        }

        // Backend `relay`: the libp2p relay carries our signalling frames. The
        // JS handle does not exist until `start` returns, so route through a cell.
        let handle_cell: Rc<RefCell<Option<JsValue>>> = Rc::new(RefCell::new(None));
        if backends.contains(&"relay") {
            let host = web_sys::window()
                .and_then(|w| w.location().hostname().ok())
                .unwrap_or_default();
            let addr = super::fallback::signal_spec::relay_addr(&host, param(search, "relay").as_deref());
            let cell = Rc::clone(&handle_cell);
            let on_raw = Closure::<dyn FnMut(String)>::new(move |text: String| {
                let Some(h) = cell.borrow().clone() else {
                    return;
                };
                if let Ok(f) = js_sys::Reflect::get(&h, &"relayIn".into())
                    && let Some(f) = f.dyn_ref::<js_sys::Function>()
                {
                    let _ = f.call1(&h, &JsValue::from_str(&text));
                }
            });
            let transport = super::libp2p_relay::Libp2pRelay::connect_with_raw(
                &addr,
                Some(on_raw.as_ref().unchecked_ref::<js_sys::Function>().clone()),
            );
            on_raw.forget();
            *relay.borrow_mut() = Some(transport);

            let relay_for_send = Rc::clone(&relay);
            let send = Closure::<dyn FnMut(String)>::new(move |text: String| {
                if let Some(r) = relay_for_send.borrow().as_ref() {
                    r.publish_raw(&text);
                }
            });
            let relay_obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&relay_obj, &"send".into(), send.as_ref());
            send.forget();
            set("relay", &relay_obj);
        }

        match start.call1(&hook, &opts) {
            Ok(handle) => {
                *handle_cell.borrow_mut() = Some(handle.clone());
                Self {
                    shared,
                    js: Some(JsSignal { handle, relay }),
                }
            }
            Err(err) => {
                shared.borrow_mut().last_error = Some(format!("signalling start failed: {err:?}"));
                Self { shared, js: None }
            }
        }
    }

    fn connect_legacy(signal_url: &str, me: &str) -> Self {
        let shared = Self::empty_shared(me);

        let url = format!("{signal_url}?peer={me}");
        let ws = match WebSocket::new(&url) {
            Ok(ws) => ws,
            Err(err) => {
                shared.borrow_mut().last_error = Some(format!("signalling unreachable: {err:?}"));
                return Self { shared, js: None };
            }
        };

        {
            let shared = shared.clone();
            let on_open = Closure::<dyn FnMut()>::new(move || {
                shared.borrow_mut().signal_open = true;
            });
            ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
            on_open.forget();
        }
        {
            let shared = shared.clone();
            let on_err = Closure::<dyn FnMut(JsValue)>::new(move |_e: JsValue| {
                let mut s = shared.borrow_mut();
                s.signal_open = false;
                s.last_error = Some("signalling socket error".to_owned());
            });
            ws.set_onerror(Some(on_err.as_ref().unchecked_ref()));
            on_err.forget();
        }
        {
            let shared = shared.clone();
            let on_close = Closure::<dyn FnMut(JsValue)>::new(move |_e: JsValue| {
                let mut s = shared.borrow_mut();
                s.signal_open = false;
                s.last_error = Some("signalling closed".to_owned());
            });
            ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
            on_close.forget();
        }
        {
            let shared = shared.clone();
            let on_msg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
                let Some(text) = ev.data().as_string() else {
                    return;
                };
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) else {
                    return;
                };
                handle_signal(&shared, msg);
            });
            ws.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
            on_msg.forget();
        }

        shared.borrow_mut().signal = Some(ws);
        Self { shared, js: None }
    }
}

fn handle_signal(shared: &Rc<RefCell<Shared>>, msg: serde_json::Value) {
    let kind = msg.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let me = shared.borrow().me.clone();

    match kind {
        "peers" => {
            let peers: Vec<String> = msg
                .get("peers")
                .and_then(|p| p.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for other in peers {
                if i_offer(&me, &other) {
                    start_offer(shared, other);
                }
            }
        }
        "joined" => {
            if let Some(other) = msg.get("peer").and_then(|p| p.as_str()) {
                if i_offer(&me, other) {
                    start_offer(shared, other.to_owned());
                }
            }
        }
        "left" => {
            if let Some(other) = msg.get("peer").and_then(|p| p.as_str()) {
                let mut s = shared.borrow_mut();
                s.channels.remove(other);
                s.conns.remove(other);
            }
        }
        "offer" => {
            let (Some(from), Some(sdp)) = (
                msg.get("from").and_then(|f| f.as_str()),
                msg.get("sdp").and_then(|s| s.as_str()),
            ) else {
                return;
            };
            accept_offer(shared, from.to_owned(), sdp.to_owned());
        }
        "answer" => {
            let (Some(from), Some(sdp)) = (
                msg.get("from").and_then(|f| f.as_str()),
                msg.get("sdp").and_then(|s| s.as_str()),
            ) else {
                return;
            };
            apply_answer(shared, from.to_owned(), sdp.to_owned());
        }
        "ice" => {
            let (Some(from), Some(cand)) = (
                msg.get("from").and_then(|f| f.as_str()),
                msg.get("cand").and_then(|c| c.as_str()),
            ) else {
                return;
            };
            let mid = msg.get("mid").and_then(|m| m.as_str()).map(str::to_owned);
            let mline = msg
                .get("mline")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as u16);
            add_ice(shared, from, cand, mid, mline);
        }
        _ => {}
    }
}

/// Model-weight sharing (backlog 2.9). If the page installed
/// `globalThis.pocagiModelShare` (only when `share_model=1`), open a second,
/// pre-negotiated data channel (id 1, label "model") on this connection and hand
/// it to JS, which owns the shard protocol (`pocagi/src/model_share.js`). Both
/// sides create it with the same id, so no extra signalling is needed and the
/// existing signalling path is untouched. Bytes never touch Rust or the hub.
fn attach_model_channel(pc: &RtcPeerConnection, other: &str) {
    attach_hook_channel(pc, other, "pocagiModelShare", 1, "model");
}

/// Release-bundle sharing (p2p hosting, `specs/R0-release-v1.md` 9.1). Same
/// shape as the model channel: if the page installed `globalThis.pocagiBundle`
/// (`pocagi/src/release/peer.js`), open the pre-negotiated channel id 2, label
/// "bundle", next to channel 1 and hand it to JS. Channels 1 and 2 share one
/// SCTP association. No page hook, no channel.
fn attach_bundle_channel(pc: &RtcPeerConnection, other: &str) {
    attach_hook_channel(pc, other, "pocagiBundle", 2, "bundle");
}

fn attach_hook_channel(pc: &RtcPeerConnection, other: &str, hook_name: &str, id: u16, label: &str) {
    let global = js_sys::global();
    let Ok(hook) = js_sys::Reflect::get(&global, &JsValue::from_str(hook_name)) else {
        return;
    };
    if hook.is_undefined() || hook.is_null() {
        return;
    }
    let init = web_sys::RtcDataChannelInit::new();
    init.set_negotiated(true);
    init.set_id(id);
    let channel = pc.create_data_channel_with_data_channel_dict(label, &init);
    channel.set_binary_type(web_sys::RtcDataChannelType::Arraybuffer);
    if let Ok(add) = js_sys::Reflect::get(&hook, &JsValue::from_str("addPeer")) {
        if let Some(f) = add.dyn_ref::<js_sys::Function>() {
            let _ = f.call2(&hook, &JsValue::from_str(other), &channel);
        }
    }
}

fn new_peer_connection(
    shared: &Rc<RefCell<Shared>>,
    other: &str,
) -> Result<RtcPeerConnection, JsValue> {
    let ice = serde_json::json!([{ "urls": STUN }]).to_string();
    let servers = js_sys::JSON::parse(&ice)?;
    let cfg = RtcConfiguration::new();
    cfg.set_ice_servers(&servers);
    let pc = RtcPeerConnection::new_with_configuration(&cfg)?;
    attach_model_channel(&pc, other);
    attach_bundle_channel(&pc, other);

    // Trickle our candidates to the far side as they are discovered.
    {
        let shared = shared.clone();
        let other = other.to_owned();
        let on_ice = Closure::<dyn FnMut(RtcPeerConnectionIceEvent)>::new(
            move |ev: RtcPeerConnectionIceEvent| {
                let Some(cand) = ev.candidate() else {
                    return; // null candidate = gathering finished
                };
                // addIceCandidate rejects a candidate with no sdpMid AND no
                // sdpMLineIndex, so both must survive the trip.
                send_signal(
                    &shared,
                    &serde_json::json!({
                        "kind": "ice",
                        "to": other,
                        "cand": cand.candidate(),
                        "mid": cand.sdp_mid(),
                        "mline": cand.sdp_m_line_index(),
                    }),
                );
            },
        );
        pc.set_onicecandidate(Some(on_ice.as_ref().unchecked_ref()));
        on_ice.forget();
    }

    // The answering side receives the channel rather than creating it.
    {
        let shared = shared.clone();
        let other = other.to_owned();
        let on_dc =
            Closure::<dyn FnMut(RtcDataChannelEvent)>::new(move |ev: RtcDataChannelEvent| {
                let channel = ev.channel();
                wire_channel(&shared, &other, &channel);
                shared.borrow_mut().channels.insert(other.clone(), channel);
            });
        pc.set_ondatachannel(Some(on_dc.as_ref().unchecked_ref()));
        on_dc.forget();
    }

    Ok(pc)
}

fn wire_channel(shared: &Rc<RefCell<Shared>>, other: &str, channel: &RtcDataChannel) {
    let shared_msg = shared.clone();
    let on_msg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let Some(text) = ev.data().as_string() else {
            return;
        };
        match super::identity::wire::decode(&text) {
            super::identity::wire::Decoded::Accept(env) => shared_msg.borrow_mut().inbox.push(env),
            // Policy drops are counted in the wire stats.
            super::identity::wire::Decoded::Dropped => {}
            super::identity::wire::Decoded::NotEnvelope => shared_msg.borrow_mut().dropped += 1,
        }
    });
    channel.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
    on_msg.forget();

    let shared_open = shared.clone();
    let on_open = Closure::<dyn FnMut(JsValue)>::new(move |_e: JsValue| {
        shared_open.borrow_mut().last_error = None;
    });
    channel.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();

    let shared_close = shared.clone();
    let other_close = other.to_owned();
    let on_close = Closure::<dyn FnMut(JsValue)>::new(move |_e: JsValue| {
        shared_close.borrow_mut().channels.remove(&other_close);
    });
    channel.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    on_close.forget();
}

fn start_offer(shared: &Rc<RefCell<Shared>>, other: String) {
    if shared.borrow().conns.contains_key(&other) {
        return; // already negotiating with this peer
    }
    let Ok(pc) = new_peer_connection(shared, &other) else {
        shared.borrow_mut().last_error = Some("could not create peer connection".to_owned());
        return;
    };

    let channel = pc.create_data_channel("swarm");
    wire_channel(shared, &other, &channel);
    shared.borrow_mut().channels.insert(other.clone(), channel);
    shared.borrow_mut().conns.insert(other.clone(), pc.clone());

    let shared = shared.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let offer = match JsFuture::from(pc.create_offer()).await {
            Ok(o) => o,
            Err(err) => {
                shared.borrow_mut().last_error = Some(format!("create_offer: {err:?}"));
                return;
            }
        };
        let sdp = js_sys::Reflect::get(&offer, &JsValue::from_str("sdp"))
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();

        let desc = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
        desc.set_sdp(&sdp);
        if let Err(err) = JsFuture::from(pc.set_local_description(&desc)).await {
            shared.borrow_mut().last_error = Some(format!("set_local_description: {err:?}"));
            return;
        }
        send_signal(
            &shared,
            &serde_json::json!({ "kind": "offer", "to": other, "sdp": sdp }),
        );
    });
}

fn accept_offer(shared: &Rc<RefCell<Shared>>, other: String, sdp: String) {
    let Ok(pc) = new_peer_connection(shared, &other) else {
        shared.borrow_mut().last_error = Some("could not create peer connection".to_owned());
        return;
    };
    shared.borrow_mut().conns.insert(other.clone(), pc.clone());

    let shared = shared.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let remote = RtcSessionDescriptionInit::new(RtcSdpType::Offer);
        remote.set_sdp(&sdp);
        if let Err(err) = JsFuture::from(pc.set_remote_description(&remote)).await {
            shared.borrow_mut().last_error = Some(format!("set_remote_description: {err:?}"));
            return;
        }

        let answer = match JsFuture::from(pc.create_answer()).await {
            Ok(a) => a,
            Err(err) => {
                shared.borrow_mut().last_error = Some(format!("create_answer: {err:?}"));
                return;
            }
        };
        let answer_sdp = js_sys::Reflect::get(&answer, &JsValue::from_str("sdp"))
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();

        let local = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
        local.set_sdp(&answer_sdp);
        if let Err(err) = JsFuture::from(pc.set_local_description(&local)).await {
            shared.borrow_mut().last_error = Some(format!("set_local_description: {err:?}"));
            return;
        }
        send_signal(
            &shared,
            &serde_json::json!({ "kind": "answer", "to": other, "sdp": answer_sdp }),
        );
    });
}

fn apply_answer(shared: &Rc<RefCell<Shared>>, other: String, sdp: String) {
    let Some(pc) = shared.borrow().conns.get(&other).cloned() else {
        return;
    };
    let shared = shared.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let remote = RtcSessionDescriptionInit::new(RtcSdpType::Answer);
        remote.set_sdp(&sdp);
        if let Err(err) = JsFuture::from(pc.set_remote_description(&remote)).await {
            shared.borrow_mut().last_error = Some(format!("answer rejected: {err:?}"));
        }
    });
}

fn add_ice(
    shared: &Rc<RefCell<Shared>>,
    other: &str,
    cand: &str,
    mid: Option<String>,
    mline: Option<u16>,
) {
    let Some(pc) = shared.borrow().conns.get(other).cloned() else {
        return;
    };
    let init = RtcIceCandidateInit::new(cand);
    if let Some(mid) = mid.as_deref() {
        init.set_sdp_mid(Some(mid));
    }
    if let Some(mline) = mline {
        init.set_sdp_m_line_index(Some(mline));
    }
    match web_sys::RtcIceCandidate::new(&init) {
        Ok(candidate) => {
            let _ = pc.add_ice_candidate_with_opt_rtc_ice_candidate(Some(&candidate));
        }
        Err(err) => {
            shared.borrow_mut().last_error = Some(format!("bad ice candidate: {err:?}"));
        }
    }
}

/// `handle[name](arg)`; `None` if the handle has no such function or it throws.
fn call_method(handle: &JsValue, name: &str, arg: &JsValue) -> Option<JsValue> {
    let f = js_sys::Reflect::get(handle, &JsValue::from_str(name)).ok()?;
    let f = f.dyn_ref::<js_sys::Function>()?;
    f.call1(handle, arg).ok()
}

impl SwarmTransport for WebRtcMesh {
    fn name(&self) -> &'static str {
        "webrtc-mesh"
    }

    fn publish(&mut self, env: &Envelope) {
        let text = super::identity::wire::encode(env);
        if let Some(js) = &self.js {
            // One logical link per remote peer; JS picks the best open backend.
            let sent = call_method(&js.handle, "broadcast", &JsValue::from_str(&text))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if sent < 1.0 {
                // No authenticated link yet. This is routine right after the
                // chain escalates to C mid-session: the peer table still lists
                // peers seen over the previous rung, but the WebRTC links need
                // seconds to come up. One-shot envelopes (an Offer) would be lost,
                // so keep them (bounded) and flush on the first live link; the
                // envelope deadline still expires stale ones.
                let mut shared = self.shared.borrow_mut();
                if shared.pending.len() >= PENDING_CAP {
                    shared.pending.remove(0);
                    shared.dropped += 1;
                }
                shared.pending.push(text);
            }
            return;
        }
        let mut shared = self.shared.borrow_mut();
        let mut sent = 0usize;
        // Per-peer, not broadcast: a channel that is not open yet simply misses
        // this envelope. Gossip repeats, and the protocol tolerates loss.
        let dead: Vec<String> = shared
            .channels
            .iter()
            .filter_map(|(peer, ch)| {
                if ch.ready_state() == RtcDataChannelState::Open {
                    if ch.send_with_str(&text).is_ok() {
                        sent += 1;
                    }
                    None
                } else if ch.ready_state() == RtcDataChannelState::Closed {
                    Some(peer.clone())
                } else {
                    None
                }
            })
            .collect();
        for peer in dead {
            shared.channels.remove(&peer);
        }
        if sent == 0 {
            shared.dropped += 1;
        }
    }

    fn drain(&mut self) -> Vec<Envelope> {
        if let Some(js) = &self.js {
            let queued = std::mem::take(&mut self.shared.borrow_mut().pending);
            let mut keep = Vec::new();
            for text in queued {
                let sent = call_method(&js.handle, "broadcast", &JsValue::from_str(&text))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if sent < 1.0 {
                    keep.push(text);
                }
            }
            self.shared.borrow_mut().pending = keep;
        }
        std::mem::take(&mut self.shared.borrow_mut().inbox)
    }

    fn health(&self) -> TransportHealth {
        if let Some(js) = &self.js {
            let status = call_method(&js.handle, "status", &JsValue::UNDEFINED).unwrap_or(JsValue::NULL);
            let get = |k: &str| js_sys::Reflect::get(&status, &JsValue::from_str(k)).ok();
            let peers = get("peers").and_then(|v| v.as_f64()).unwrap_or(0.0) as usize;
            if peers > 0 {
                return TransportHealth::Up { peers };
            }
            if get("allFailed").and_then(|v| v.as_bool()).unwrap_or(false) {
                let reason = get("error")
                    .and_then(|v| v.as_string())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "every signalling backend failed".to_owned());
                return TransportHealth::Down { reason };
            }
            return TransportHealth::Connecting;
        }
        let shared = self.shared.borrow();
        let open = shared.open_channels();
        if open > 0 {
            return TransportHealth::Up { peers: open };
        }
        if let Some(err) = &shared.last_error {
            return TransportHealth::Down {
                reason: err.clone(),
            };
        }
        // Signalling connected but nobody to pair with yet is still "connecting":
        // a mesh of one is not a failure, it is an empty room.
        TransportHealth::Connecting
    }

    fn dropped(&self) -> usize {
        self.shared.borrow().dropped
    }
}
