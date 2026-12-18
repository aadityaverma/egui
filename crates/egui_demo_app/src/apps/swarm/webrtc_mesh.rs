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

impl WebRtcMesh {
    /// `signal_url` is the independent signalling endpoint, e.g.
    /// `wss://<mac>.<tailnet>.ts.net:8443/signal`.
    pub fn connect(signal_url: &str, me: &str) -> Self {
        let shared = Rc::new(RefCell::new(Shared {
            me: me.to_owned(),
            inbox: Vec::new(),
            channels: HashMap::new(),
            conns: HashMap::new(),
            signal: None,
            last_error: None,
            dropped: 0,
            signal_open: false,
        }));

        let url = format!("{signal_url}?peer={me}");
        let ws = match WebSocket::new(&url) {
            Ok(ws) => ws,
            Err(err) => {
                shared.borrow_mut().last_error = Some(format!("signalling unreachable: {err:?}"));
                return Self { shared };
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
        Self { shared }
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
    let global = js_sys::global();
    let Ok(hook) = js_sys::Reflect::get(&global, &JsValue::from_str("pocagiModelShare")) else {
        return;
    };
    if hook.is_undefined() || hook.is_null() {
        return;
    }
    let init = web_sys::RtcDataChannelInit::new();
    init.set_negotiated(true);
    init.set_id(1);
    let channel = pc.create_data_channel_with_data_channel_dict("model", &init);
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

impl SwarmTransport for WebRtcMesh {
    fn name(&self) -> &'static str {
        "webrtc-mesh"
    }

    fn publish(&mut self, env: &Envelope) {
        let text = super::identity::wire::encode(env);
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
        std::mem::take(&mut self.shared.borrow_mut().inbox)
    }

    fn health(&self) -> TransportHealth {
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
