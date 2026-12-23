//! Bindings to `globalThis.pocagiBilling` (pocagi `src/billing_bridge.js`): the
//! mock wallet of the paid Priority lane. Credits only, never money.
//!
//! [`HostWallet`] implements the swarm's [`Wallet`] seam. In the browser it calls
//! the JS bridge's one entry point (`call`, JSON in and out); a real rail would
//! replace the JS side and leave this file and the wire types alone. On the host
//! (native runs, unit tests) it is an in-memory [`MockWallet`].

#[cfg(not(target_arch = "wasm32"))]
use super::swarm::paid::MockWallet;
use super::swarm::paid::{Wallet, WalletCall, WalletResult};

/// Millicredits a fresh mock wallet starts with (1000 credits).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub const STARTING_MC: u64 = 1_000_000;

#[cfg(target_arch = "wasm32")]
mod js {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        // `billing_call`, not `call`: wasm-bindgen merges same-named imports across namespaces
        // (pocagiCircles.call), which sent wallet calls to the circles bridge. See apps::wasm_import_names.
        #[wasm_bindgen(js_namespace = pocagiBilling, catch, js_name = call)]
        pub fn billing_call(json: &str) -> Result<String, JsValue>;
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static NATIVE: std::cell::RefCell<MockWallet> = std::cell::RefCell::new(MockWallet::new(STARTING_MC));
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HostWallet;

impl Wallet for HostWallet {
    #[cfg(not(target_arch = "wasm32"))]
    fn call(&mut self, c: WalletCall) -> WalletResult {
        NATIVE.with(|w| w.borrow_mut().call(c))
    }

    #[cfg(target_arch = "wasm32")]
    fn call(&mut self, c: WalletCall) -> WalletResult {
        let (req, fallback) = request(&c);
        let Ok(text) = js::billing_call(&req.to_string()) else {
            // No bridge on this page (an older build of index.html): spend nothing.
            return fallback;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return fallback;
        };
        parse(&c, &v).unwrap_or(fallback)
    }
}

/// The bridge request for a call, and what to answer when there is no bridge.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn request(c: &WalletCall) -> (serde_json::Value, WalletResult) {
    use serde_json::json;
    match c {
        WalletCall::Balance => (json!({"op": "balance"}), WalletResult::Balance(0)),
        WalletCall::Reserve { channel_id, amount_mc } => (
            json!({"op": "reserve", "channel_id": channel_id, "amount_mc": amount_mc}),
            WalletResult::Reserved { channel_id: channel_id.clone(), hold_id: None, balance_mc: 0 },
        ),
        WalletCall::Settle { channel_id, final_receipt_json } => (
            json!({"op": "settle", "channel_id": channel_id, "receipt": final_receipt_json}),
            WalletResult::Settled { channel_id: channel_id.clone(), debited_mc: 0, balance_mc: 0 },
        ),
        WalletCall::Release { hold_id } => (json!({"op": "release", "hold_id": hold_id}), WalletResult::Released { balance_mc: 0 }),
        WalletCall::Earn { channel_id, seq, amount_mc, cap_mc } => (
            json!({"op": "earn", "channel_id": channel_id, "seq": seq, "amount_mc": amount_mc, "cap_mc": cap_mc}),
            WalletResult::Earned { channel_id: channel_id.clone(), credited_mc: 0, balance_mc: 0 },
        ),
        WalletCall::MeterFiles { bytes } => (json!({"op": "meter_files", "bytes": bytes}), WalletResult::Metered),
        WalletCall::Rails => (json!({"op": "rails"}), WalletResult::Rails(vec!["mock".to_owned()])),
    }
}

/// The bridge's JSON answer as a [`WalletResult`] (field names match `billing_bridge.js`).
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn parse(c: &WalletCall, v: &serde_json::Value) -> Option<WalletResult> {
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
    let balance_mc = n("balance_mc");
    Some(match c {
        WalletCall::Balance => WalletResult::Balance(balance_mc?),
        WalletCall::Reserve { channel_id, .. } => WalletResult::Reserved {
            channel_id: channel_id.clone(),
            hold_id: v.get("hold_id").and_then(serde_json::Value::as_str).map(str::to_owned),
            balance_mc: balance_mc?,
        },
        WalletCall::Settle { channel_id, .. } => {
            WalletResult::Settled { channel_id: channel_id.clone(), debited_mc: n("debited_mc")?, balance_mc: balance_mc? }
        }
        WalletCall::Release { .. } => WalletResult::Released { balance_mc: balance_mc? },
        WalletCall::Earn { channel_id, .. } => {
            WalletResult::Earned { channel_id: channel_id.clone(), credited_mc: n("credited_mc")?, balance_mc: balance_mc? }
        }
        WalletCall::MeterFiles { .. } => WalletResult::Metered,
        WalletCall::Rails => WalletResult::Rails(
            v.get("rails")?.as_array()?.iter().filter_map(|r| r.as_str().map(str::to_owned)).collect(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_answers_round_trip_the_bridge_json() {
        let call = WalletCall::Settle { channel_id: "c1".into(), final_receipt_json: Some("{}".into()) };
        let (req, _) = request(&call);
        assert_eq!(req["op"], "settle");
        assert_eq!(req["channel_id"], "c1");
        let ans = serde_json::json!({"debited_mc": 7, "balance_mc": 993});
        assert_eq!(parse(&call, &ans), Some(WalletResult::Settled { channel_id: "c1".into(), debited_mc: 7, balance_mc: 993 }));
        let res = WalletCall::Reserve { channel_id: "c2".into(), amount_mc: 5 };
        assert_eq!(
            parse(&res, &serde_json::json!({"hold_id": null, "balance_mc": 3})),
            Some(WalletResult::Reserved { channel_id: "c2".into(), hold_id: None, balance_mc: 3 })
        );
        assert_eq!(parse(&WalletCall::Balance, &serde_json::json!({"error": "x"})), None);
    }

    #[test]
    fn the_host_wallet_starts_at_a_thousand_credits() {
        let mut w = HostWallet;
        assert_eq!(w.call(WalletCall::Balance), WalletResult::Balance(STARTING_MC));
        assert!(matches!(
            w.call(WalletCall::Reserve { channel_id: "t".into(), amount_mc: 10 }),
            WalletResult::Reserved { hold_id: Some(_), .. }
        ));
    }
}
