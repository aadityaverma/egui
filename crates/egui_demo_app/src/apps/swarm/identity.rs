//! Peer identity: ed25519 keypairs and signed envelopes.
//!
//! Design notes:
//! - A peer id is the first 8 bytes of SHA-256(public key), hex (16 chars) --
//!   the same shape as the old random ids, so nothing downstream changes.
//! - The public key travels in EVERY signed envelope (`pk`, 32 bytes). That is
//!   stateless: no Hello ordering, no cache to poison or expire, and a dropped
//!   Hello cannot make later traffic unverifiable. Cost: ~64 hex chars/message.
//! - `Envelope` itself is unchanged; the signature lives in [`SignedEnvelope`],
//!   whose JSON is the envelope's JSON plus optional `pk` and `sig` fields. The
//!   current `Envelope` parser ignores unknown fields, and unsigned JSON parses
//!   as a `SignedEnvelope` with no signature, so both directions interoperate.
//! - Signed bytes are `DOMAIN || canonical_json(envelope)`, where the canonical
//!   form is the envelope's JSON *value* with object keys sorted and no
//!   whitespace. The verifier canonicalises the JSON it actually received
//!   (minus `pk`/`sig`) rather than re-serialising a parsed `Envelope`, so peers
//!   on different app versions (extra / default-skipped fields) still verify.

// Not wired into the UI shell yet (a later lane does that), so the lib sees it as unused.
#![allow(dead_code)]

use super::proto::{Envelope, Payload, PeerId};
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const DOMAIN: &[u8] = b"pocagi.swarm.envelope.v1\0";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerifyError {
    /// No `pk`/`sig` present.
    Unsigned,
    /// `pk` or `sig` is not valid hex of the right length / a valid key.
    Malformed,
    /// Signature does not match the envelope bytes.
    BadSignature,
    /// `origin` is not the hash of the signing key.
    OriginMismatch,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsigned => "unsigned envelope",
            Self::Malformed => "malformed key or signature",
            Self::BadSignature => "signature does not verify",
            Self::OriginMismatch => "origin does not match signing key",
        })
    }
}

impl std::error::Error for VerifyError {}

pub struct Identity {
    key: SigningKey,
}

impl Identity {
    /// Fresh random identity. Panics only if the OS RNG is unavailable.
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        getrandom_03::fill(&mut seed).expect("OS random source unavailable");
        Self::from_bytes(&seed)
    }

    /// Restore from the 32-byte secret seed produced by [`Self::to_bytes`].
    pub fn from_bytes(seed: &[u8; 32]) -> Self {
        Self { key: SigningKey::from_bytes(seed) }
    }

    /// Secret seed, for persisting (e.g. localStorage as hex). Treat as secret.
    pub fn to_bytes(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    pub fn to_hex(&self) -> String {
        hex_encode(&self.to_bytes())
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        let b: [u8; 32] = hex_decode(s)?.try_into().ok()?;
        Some(Self::from_bytes(&b))
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn peer_id(&self) -> PeerId {
        peer_id_from_public_key(&self.public_key_bytes())
    }

    /// Raw Ed25519 signature (hex) over `msg`. Callers own domain separation
    /// (the envelope `DOMAIN` is NOT added): used by `billing.rs` for vouchers
    /// and receipts, each with its own domain prefix.
    pub(super) fn sign_hex(&self, msg: &[u8]) -> String {
        hex_encode(&self.key.sign(msg).to_bytes())
    }

    /// Curve25519 scalar bytes (unclamped; X25519 clamps) for `swarm/crypto.rs`.
    pub(super) fn dh_scalar_bytes(&self) -> [u8; 32] {
        self.key.to_scalar_bytes()
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity({})", self.peer_id())
    }
}

/// First 8 bytes of SHA-256(pubkey), lowercase hex.
pub fn peer_id_from_public_key(pk: &[u8; 32]) -> PeerId {
    hex_encode(&Sha256::digest(pk)[..8])
}

/// Strict Ed25519 verify of hex `sig` over `msg` with hex `pk`. No domain is added.
pub(super) fn verify_hex(pk: &str, sig: &str, msg: &[u8]) -> bool {
    let Some(pk) = hex_decode(pk).and_then(|v| <[u8; 32]>::try_from(v).ok()) else {
        return false;
    };
    let Some(sig) = hex_decode(sig).and_then(|v| <[u8; 64]>::try_from(v).ok()) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else {
        return false;
    };
    vk.verify_strict(msg, &Signature::from_bytes(&sig)).is_ok()
}

/// An envelope plus its optional signature material (hex).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SignedEnvelope {
    #[serde(flatten)]
    pub envelope: Envelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
}

impl SignedEnvelope {
    /// Wrap without a signature (legacy behaviour).
    pub fn unsigned(envelope: Envelope) -> Self {
        Self { envelope, pk: None, sig: None }
    }

    pub fn is_signed(&self) -> bool {
        self.pk.is_some() && self.sig.is_some()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("envelope serialises")
    }

    /// Parses signed and unsigned (legacy) JSON alike.
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }

    /// See [`verify_envelope`].
    pub fn verify(&self) -> Result<PeerId, VerifyError> {
        verify_envelope(self)
    }
}

/// Deterministic JSON: sorted object keys, no whitespace.
pub(super) fn write_canonical(v: &serde_json::Value, out: &mut Vec<u8>) {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push(b'{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend(serde_json::to_vec(k).expect("string serialises"));
                out.push(b':');
                write_canonical(&m[k], out);
            }
            out.push(b'}');
        }
        Value::Array(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(x, out);
            }
            out.push(b']');
        }
        other => out.extend(serde_json::to_vec(other).expect("value serialises")),
    }
}

/// Signed bytes for a received JSON object: `pk`/`sig` removed, keys sorted.
pub fn canonical_bytes_value(v: &serde_json::Value) -> Vec<u8> {
    let mut v = v.clone();
    if let Some(m) = v.as_object_mut() {
        m.remove("pk");
        m.remove("sig");
    }
    let mut out = DOMAIN.to_vec();
    write_canonical(&v, &mut out);
    out
}

/// Canonical bytes of a typed envelope. Goes through its serialised text (not
/// `to_value`) so numbers are exactly what a receiver parses off the wire.
pub fn canonical_bytes(env: &Envelope) -> Vec<u8> {
    let text = serde_json::to_string(env).expect("envelope serialises");
    let v: serde_json::Value = serde_json::from_str(&text).expect("own json parses");
    canonical_bytes_value(&v)
}

/// Sign `env` as `id`. The caller should have set `env.origin` to `id.peer_id()`;
/// verification fails otherwise.
pub fn sign_envelope(id: &Identity, env: Envelope) -> SignedEnvelope {
    let sig = id.key.sign(&canonical_bytes(&env));
    SignedEnvelope {
        envelope: env,
        pk: Some(hex_encode(&id.public_key_bytes())),
        sig: Some(hex_encode(&sig.to_bytes())),
    }
}

/// Check the signature against the embedded key AND that `origin` is that
/// key's peer id. Returns the verified origin.
pub fn verify_envelope(s: &SignedEnvelope) -> Result<PeerId, VerifyError> {
    verify_parts(s.pk.as_deref(), s.sig.as_deref(), &canonical_bytes(&s.envelope), &s.envelope.origin)
}

fn verify_parts(pk: Option<&str>, sig: Option<&str>, msg: &[u8], origin: &str) -> Result<PeerId, VerifyError> {
    let (Some(pk), Some(sig)) = (pk, sig) else {
        return Err(VerifyError::Unsigned);
    };
    let pk: [u8; 32] = hex_decode(pk).and_then(|v| v.try_into().ok()).ok_or(VerifyError::Malformed)?;
    let sig: [u8; 64] = hex_decode(sig).and_then(|v| v.try_into().ok()).ok_or(VerifyError::Malformed)?;
    let vk = VerifyingKey::from_bytes(&pk).map_err(|_e| VerifyError::Malformed)?;
    vk.verify_strict(msg, &Signature::from_bytes(&sig)).map_err(|_e| VerifyError::BadSignature)?;
    let id = peer_id_from_public_key(&pk);
    if id != origin {
        return Err(VerifyError::OriginMismatch);
    }
    Ok(id)
}

/// Parse wire JSON and verify against the exact received content. `None` if it
/// is not an envelope at all (e.g. a hub control frame). Otherwise the parsed
/// envelope and the verification result.
pub fn parse_and_verify(json: &str) -> Option<(Envelope, Result<PeerId, VerifyError>)> {
    parse_and_verify_pk(json).map(|(e, r, _pk)| (e, r))
}

/// As [`parse_and_verify`], also returning the received `pk` (decoded) when well formed.
pub fn parse_and_verify_pk(json: &str) -> Option<(Envelope, Result<PeerId, VerifyError>, Option<[u8; 32]>)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let env: Envelope = serde_json::from_value(v.clone()).ok()?;
    let field = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
    let res = verify_parts(field("pk"), field("sig"), &canonical_bytes_value(&v), &env.origin);
    let pk = field("pk").and_then(hex_decode).and_then(|b| b.try_into().ok());
    Some((env, res, pk))
}

/// Inbound decision: accept (`true`) or drop. Pure, so the matrix is testable
/// independent of the cargo feature.
pub fn admit(res: &Result<PeerId, VerifyError>, require_signed: bool) -> bool {
    match res {
        Ok(_) => true,
        Err(VerifyError::Unsigned) => !require_signed,
        Err(_) => false,
    }
}

/// Inbound policy. Only available with `swarm-signed`; without it the agent
/// keeps accepting everything, exactly as before.
#[cfg(feature = "swarm-signed")]
#[derive(Clone, Copy, Debug)]
pub struct Verifier {
    /// Reject envelopes with no signature (otherwise unsigned ones pass, but
    /// signed-and-invalid ones are still dropped).
    pub require_signed: bool,
}

#[cfg(feature = "swarm-signed")]
impl Default for Verifier {
    fn default() -> Self {
        Self { require_signed: true }
    }
}

#[cfg(feature = "swarm-signed")]
impl Verifier {
    /// `Ok(())` to process the envelope, `Err` to drop it.
    pub fn check(&self, s: &SignedEnvelope) -> Result<(), VerifyError> {
        match verify_envelope(s) {
            Ok(_) => Ok(()),
            Err(VerifyError::Unsigned) if !self.require_signed => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Parse a wire string and apply the policy; `None` means drop.
    pub fn accept(&self, json: &str) -> Option<Envelope> {
        let (env, res) = parse_and_verify(json)?;
        admit(&res, self.require_signed).then_some(env)
    }
}

/// Process-wide wire codec used by every transport: signs on the way out,
/// verifies and counts drops on the way in. A single choke point keeps
/// transports ignorant of identity. State is thread-local (wasm is
/// single-threaded; native tests stay isolated per test thread).
pub mod wire {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Test-only misbehaviour, enabled by `?test=1&forge=...`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Forge {
        /// Sign with a throwaway key but keep our real `origin`.
        WrongKey,
        /// Sign correctly, then alter the JSON.
        Tamper,
    }

    thread_local! {
        // Every identity this tab speaks as (the demo agent and the chat agent are
        // separate peers); `encode` signs with the one whose peer id is the origin.
        static LOCAL: RefCell<Vec<Identity>> = const { RefCell::new(Vec::new()) };
        static FORGE: Cell<Option<Forge>> = const { Cell::new(None) };
        static UNSIGNED: Cell<usize> = const { Cell::new(0) };
        static FORGED: Cell<usize> = const { Cell::new(0) };
        static REQUIRE: Cell<Option<bool>> = const { Cell::new(None) };
    }

    /// Install `id` for signing envelopes whose origin is `id.peer_id()`.
    /// Re-installing the same identity replaces it; the latest one is also the
    /// fallback for envelopes whose origin matches none.
    pub fn set_identity(id: Identity) {
        LOCAL.with(|l| {
            let mut l = l.borrow_mut();
            let pid = id.peer_id();
            l.retain(|x| x.peer_id() != pid);
            l.push(id);
        });
    }

    /// Forget every installed identity (host tests that play several peers on one thread).
    pub fn clear_identities() {
        LOCAL.with(|l| l.borrow_mut().clear());
    }

    pub fn set_forge(f: Option<Forge>) {
        FORGE.with(|c| c.set(f));
    }

    /// Override the feature-derived policy (tests).
    pub fn set_require_signed(r: Option<bool>) {
        REQUIRE.with(|c| c.set(r));
    }

    fn require_signed() -> bool {
        REQUIRE.with(Cell::get).unwrap_or(cfg!(feature = "swarm-signed"))
    }

    /// (`dropped_unsigned`, `dropped_forged`)
    pub fn stats() -> (usize, usize) {
        (UNSIGNED.with(Cell::get), FORGED.with(Cell::get))
    }

    pub fn reset_stats() {
        UNSIGNED.with(|c| c.set(0));
        FORGED.with(|c| c.set(0));
    }

    /// Wire text for `env`. Signed when an identity is installed; unsigned
    /// otherwise (host unit tests of bare transports).
    pub fn encode(env: &Envelope) -> String {
        LOCAL.with(|l| {
            let l = l.borrow();
            let Some(id) = l.iter().find(|i| i.peer_id() == env.origin).or_else(|| l.last()) else {
                return serde_json::to_string(env).expect("envelope serialises");
            };
            // Seal first, then sign: the signature covers the ciphertext.
            let env = &maybe_seal(&l, id, env);
            match FORGE.with(Cell::get) {
                None => sign_envelope(id, env.clone()).to_json(),
                Some(Forge::WrongKey) => sign_envelope(&Identity::generate(), env.clone()).to_json(),
                Some(Forge::Tamper) => {
                    let json = sign_envelope(id, env.clone()).to_json();
                    let mut v: serde_json::Value = serde_json::from_str(&json).expect("own json");
                    v["deadline"] = (env.deadline.wrapping_add(1)).into();
                    v.to_string()
                }
            }
        })
    }

    /// Seal user-content payloads for the currently known peers when enabled.
    /// Never falls back to plaintext: with no known recipient the envelope is
    /// sealed to nobody (unreadable) rather than sent in clear.
    fn maybe_seal(local: &[Identity], id: &Identity, env: &Envelope) -> Envelope {
        use super::super::crypto;
        if !crypto::enabled() || !crypto::is_sealable(&env.payload) {
            return env.clone();
        }
        let recipients: Vec<(PeerId, [u8; 32])> = match &env.target {
            Some(t) => local
                .iter()
                .find(|i| &i.peer_id() == t)
                .map(|i| (i.peer_id(), i.public_key_bytes()))
                .or_else(|| crypto::known_peer(t).map(|pk| (t.clone(), pk)))
                .into_iter()
                .collect(),
            None => {
                let mut r = crypto::known_peers();
                for i in local {
                    if !r.iter().any(|(p, _)| *p == i.peer_id()) {
                        r.push((i.peer_id(), i.public_key_bytes()));
                    }
                }
                r
            }
        };
        crypto::seal(id, env.clone(), &recipients)
    }

    thread_local! {
        // msg_ids of envelopes that arrived signed (verified) AND sealed (opened). Bounded.
        static SECURE: RefCell<(std::collections::HashSet<String>, std::collections::VecDeque<String>)> =
            RefCell::new(Default::default());
    }
    const SECURE_CAP: usize = 4096;

    /// Remember that `msg_id` was delivered signed and sealed.
    pub(crate) fn note_secure(msg_id: &str) {
        SECURE.with(|s| {
            let (set, order) = &mut *s.borrow_mut();
            if set.insert(msg_id.to_owned()) {
                order.push_back(msg_id.to_owned());
                while order.len() > SECURE_CAP {
                    if let Some(old) = order.pop_front() {
                        set.remove(&old);
                    }
                }
            }
        });
    }

    /// Did `msg_id` arrive with a verified signature and an opened seal? Documents tasks require it.
    pub fn was_secure(msg_id: &str) -> bool {
        SECURE.with(|s| s.borrow().0.contains(msg_id))
    }

    /// Can this tab send signed AND sealed envelopes right now? Asking peers about their documents needs it.
    pub fn secure_ready() -> bool {
        super::super::crypto::enabled() && require_signed() && LOCAL.with(|l| !l.borrow().is_empty())
    }

    #[allow(clippy::large_enum_variant)]
    pub enum Decoded {
        Accept(Envelope),
        /// Signature policy failure; already counted.
        Dropped,
        /// Not an envelope (hub control frame, garbage).
        NotEnvelope,
    }

    pub fn decode(text: &str) -> Decoded {
        decode_with(text, require_signed())
    }

    pub fn decode_with(text: &str, require: bool) -> Decoded {
        use super::super::crypto;
        let Some((mut env, res, pk)) = parse_and_verify_pk(text) else {
            return Decoded::NotEnvelope;
        };
        if admit(&res, require) {
            if let (Ok(_), Some(pk)) = (&res, &pk) {
                crypto::note_peer(&env.origin, pk);
            }
            if matches!(env.payload, Payload::Sealed { .. }) {
                // Open only after the signature verified (`res` is Ok); an unsigned
                // sealed envelope has no sender key to derive from.
                let opened = LOCAL.with(|l| {
                    let l = l.borrow();
                    if l.iter().any(|i| i.peer_id() == env.origin) {
                        return None; // our own broadcast echoed back
                    }
                    let (Ok(_), Some(pk)) = (&res, &pk) else {
                        return Some(Err(crypto::OpenError::Malformed));
                    };
                    let ids: Vec<&Identity> = l.iter().collect();
                    Some(crypto::open(&ids, pk, &env))
                });
                match opened {
                    Some(Ok(p)) => {
                        env.payload = p;
                        note_secure(&env.msg_id);
                        crypto::bump(|s| s.opened += 1);
                    }
                    Some(Err(_)) => {
                        crypto::bump(|s| s.dropped_undecryptable += 1);
                        return Decoded::Dropped;
                    }
                    None => return Decoded::Dropped,
                }
            } else if crypto::enabled() && crypto::is_sealable(&env.payload) {
                crypto::bump(|s| s.dropped_plaintext += 1);
                return Decoded::Dropped;
            }
            return Decoded::Accept(env);
        }
        let counter = if res == Err(VerifyError::Unsigned) { &UNSIGNED } else { &FORGED };
        counter.with(|c| c.set(c.get() + 1));
        Decoded::Dropped
    }
}

/// Parse a persisted seed or create+persist a new identity. `get`/`set` abstract
/// the storage so the round trip is host-testable.
pub fn load_or_create(get: impl FnOnce() -> Option<String>, set: impl FnOnce(&str)) -> Identity {
    if let Some(id) = get().and_then(|s| Identity::from_hex(s.trim())) {
        return id;
    }
    let id = Identity::generate();
    set(&id.to_hex());
    id
}

pub fn hex_encode(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter().fold(String::with_capacity(b.len() * 2), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::super::proto::{Kind, Payload};
    use super::*;

    pub(super) fn env_for(id: &Identity) -> Envelope {
        Envelope {
            msg_id: "m1".into(),
            task_id: "t1".into(),
            root_id: "t1".into(),
            kind: Kind::Task,
            origin: id.peer_id(),
            target: Some("deadbeefdeadbeef".into()),
            hops: 0,
            max_hops: 3,
            deadline: 99,
            path: vec![id.peer_id()],
            payload: Payload::Opine { topic: "x".into() },
        }
    }

    #[test]
    fn round_trip() {
        let id = Identity::generate();
        let s = sign_envelope(&id, env_for(&id));
        assert_eq!(s.verify(), Ok(id.peer_id()));
        let back = SignedEnvelope::from_json(&s.to_json()).unwrap();
        assert_eq!(back.verify(), Ok(id.peer_id()));
    }

    #[test]
    fn tampered_payload_rejected() {
        let id = Identity::generate();
        let mut s = sign_envelope(&id, env_for(&id));
        s.envelope.payload = Payload::Opine { topic: "evil".into() };
        assert_eq!(s.verify(), Err(VerifyError::BadSignature));
        let mut s = sign_envelope(&id, env_for(&id));
        s.envelope.target = None;
        assert_eq!(s.verify(), Err(VerifyError::BadSignature));
    }

    #[test]
    fn tampered_origin_rejected() {
        let id = Identity::generate();
        let mut s = sign_envelope(&id, env_for(&id));
        s.envelope.origin = "0000000000000000".into();
        assert_eq!(s.verify(), Err(VerifyError::BadSignature));
    }

    #[test]
    fn pubkey_origin_mismatch_rejected() {
        // Attacker signs correctly with their own key but claims a victim's id.
        let victim = Identity::generate();
        let attacker = Identity::generate();
        let mut e = env_for(&attacker);
        e.origin = victim.peer_id();
        let s = sign_envelope(&attacker, e);
        assert_eq!(s.verify(), Err(VerifyError::OriginMismatch));
        // Swapping in the victim's pk invalidates the signature instead.
        let mut s2 = sign_envelope(&attacker, env_for(&attacker));
        s2.pk = Some(hex_encode(&victim.public_key_bytes()));
        assert_eq!(s2.verify(), Err(VerifyError::BadSignature));
    }

    #[test]
    fn malformed_material_rejected() {
        let id = Identity::generate();
        let mut s = sign_envelope(&id, env_for(&id));
        s.sig = Some("zz".into());
        assert_eq!(s.verify(), Err(VerifyError::Malformed));
    }

    #[test]
    fn key_persistence_round_trip() {
        let id = Identity::generate();
        let again = Identity::from_bytes(&id.to_bytes());
        assert_eq!(id.peer_id(), again.peer_id());
        let hexed = Identity::from_hex(&id.to_hex()).unwrap();
        assert_eq!(id.public_key_bytes(), hexed.public_key_bytes());
        assert!(Identity::from_hex("abcd").is_none());
        let s = sign_envelope(&again, env_for(&id));
        assert!(s.verify().is_ok());
    }

    #[test]
    fn peer_id_format_matches_legacy() {
        // swarm_demo's persistent_peer_id: 8 random bytes as lowercase hex.
        let p = Identity::generate().peer_id();
        assert_eq!(p.len(), 16);
        assert!(p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    }

    #[test]
    fn unsigned_legacy_json_still_parses() {
        let id = Identity::generate();
        let legacy = serde_json::to_string(&env_for(&id)).unwrap();
        let s = SignedEnvelope::from_json(&legacy).unwrap();
        assert!(!s.is_signed());
        assert_eq!(s.verify(), Err(VerifyError::Unsigned));
        // And an old parser accepts signed JSON.
        let signed = sign_envelope(&id, env_for(&id)).to_json();
        let old: Envelope = serde_json::from_str(&signed).unwrap();
        assert_eq!(old, env_for(&id));
    }

    #[test]
    fn unknown_extra_field_still_verifies() {
        let id = Identity::generate();
        let json = sign_envelope(&id, env_for(&id)).to_json();
        // A newer peer's envelope carries a field we do not know, signed over it.
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v.as_object_mut().unwrap().remove("sig");
        v["future_field"] = serde_json::json!({"b": 1, "a": [1, 2]});
        let sig = id.key.sign(&canonical_bytes_value(&v));
        v["sig"] = hex_encode(&sig.to_bytes()).into();
        let (env, res) = parse_and_verify(&v.to_string()).unwrap();
        assert_eq!(res, Ok(id.peer_id()));
        assert_eq!(env, env_for(&id));
        // Dropping that field afterwards breaks it.
        v.as_object_mut().unwrap().remove("future_field");
        assert_eq!(parse_and_verify(&v.to_string()).unwrap().1, Err(VerifyError::BadSignature));
    }

    #[test]
    fn key_order_and_whitespace_irrelevant() {
        let id = Identity::generate();
        let json = sign_envelope(&id, env_for(&id)).to_json();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let mut pairs: Vec<_> = v.as_object().unwrap().iter().collect();
        pairs.reverse();
        let body: Vec<String> = pairs.iter().map(|(k, v)| format!("\"{k}\" : {v}")).collect();
        let shuffled = format!("{{ {} }}", body.join(" ,\n "));
        assert_eq!(parse_and_verify(&shuffled).unwrap().1, Ok(id.peer_id()));
    }

    #[test]
    fn payload_text_round_trips_through_signature() {
        let id = Identity::generate();
        let mut e = env_for(&id);
        e.payload = Payload::Opine { topic: "0.1".into() };
        let s = sign_envelope(&id, e);
        assert_eq!(parse_and_verify(&s.to_json()).unwrap().1, Ok(id.peer_id()));
    }

    #[test]
    fn admit_matrix() {
        let ok: Result<PeerId, VerifyError> = Ok("x".into());
        let uns = Err(VerifyError::Unsigned);
        let bad = Err(VerifyError::BadSignature);
        let mm = Err(VerifyError::OriginMismatch);
        for (res, require, want) in [
            (&ok, true, true), (&ok, false, true),
            (&uns, true, false), (&uns, false, true),
            (&bad, true, false), (&bad, false, false),
            (&mm, true, false), (&mm, false, false),
        ] {
            assert_eq!(admit(res, require), want, "{res:?} require={require}");
        }
    }

    #[test]
    fn wire_encode_signs_and_decode_policy_counts() {
        use wire::{decode_with, Decoded};
        wire::reset_stats();
        super::super::crypto::set_enabled(Some(false)); // this test is about signing only
        let id = Identity::generate();
        let env = env_for(&id);
        wire::set_identity(Identity::from_bytes(&id.to_bytes()));
        let good = wire::encode(&env);
        assert!(SignedEnvelope::from_json(&good).unwrap().is_signed());
        assert!(matches!(decode_with(&good, true), Decoded::Accept(e) if e == env));
        let unsigned = serde_json::to_string(&env).unwrap();
        assert!(matches!(decode_with(&unsigned, true), Decoded::Dropped));
        assert!(matches!(decode_with(&unsigned, false), Decoded::Accept(_)));
        wire::set_forge(Some(wire::Forge::WrongKey));
        let wrong = wire::encode(&env);
        wire::set_forge(Some(wire::Forge::Tamper));
        let tampered = wire::encode(&env);
        wire::set_forge(None);
        for bad in [&wrong, &tampered] {
            assert!(matches!(decode_with(bad, true), Decoded::Dropped));
            assert!(matches!(decode_with(bad, false), Decoded::Dropped));
        }
        assert!(matches!(decode_with("{\"members\":3}", true), Decoded::NotEnvelope));
        assert_eq!(wire::stats(), (1, 4));
    }

    #[test]
    fn identity_seed_persistence_round_trip() {
        let stored = std::cell::RefCell::new(None::<String>);
        let a = load_or_create(|| stored.borrow().clone(), |s| *stored.borrow_mut() = Some(s.to_owned()));
        assert!(stored.borrow().is_some());
        let b = load_or_create(|| stored.borrow().clone(), |_| panic!("must not regenerate"));
        assert_eq!(a.peer_id(), b.peer_id());
        // Corrupt storage regenerates.
        let c = load_or_create(|| Some("zz".into()), |s| *stored.borrow_mut() = Some(s.to_owned()));
        assert_eq!(c.peer_id().len(), 16);
    }

    #[cfg(not(feature = "swarm-signed"))]
    #[test]
    fn unsigned_accepted_without_feature() {
        let id = Identity::generate();
        let legacy = serde_json::to_string(&env_for(&id)).unwrap();
        assert!(SignedEnvelope::from_json(&legacy).is_ok());
    }

    #[cfg(feature = "swarm-signed")]
    #[test]
    fn policy_rejects_unsigned_and_forged() {
        let id = Identity::generate();
        let v = Verifier::default();
        let unsigned = serde_json::to_string(&env_for(&id)).unwrap();
        assert!(v.accept(&unsigned).is_none());
        assert!(Verifier { require_signed: false }.accept(&unsigned).is_some());
        let good = sign_envelope(&id, env_for(&id)).to_json();
        assert_eq!(v.accept(&good), Some(env_for(&id)));
        let mut forged = sign_envelope(&id, env_for(&id));
        forged.envelope.origin = "1111111111111111".into();
        assert!(v.accept(&forged.to_json()).is_none());
        assert!(Verifier { require_signed: false }.accept(&forged.to_json()).is_none());
    }
}

#[cfg(test)]
mod multi_identity_tests {
    use super::tests::env_for;
    use super::*;

    #[test]
    fn each_origin_is_signed_by_its_own_identity() {
        let demo = Identity::generate();
        let chat = Identity::generate();
        let (demo_env, chat_env) = (env_for(&demo), env_for(&chat));
        wire::set_identity(demo);
        wire::set_identity(chat);
        for env in [demo_env, chat_env] {
            let origin = env.origin.clone();
            let signed = SignedEnvelope::from_json(&wire::encode(&env)).expect("parses");
            assert_eq!(verify_envelope(&signed), Ok(origin));
        }
    }
}
