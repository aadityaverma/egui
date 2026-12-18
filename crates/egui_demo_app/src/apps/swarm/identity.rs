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
//! - Signed bytes are `DOMAIN || serde_json(envelope)`. All envelope fields are
//!   structs, enums and Vecs (no maps), so serialisation order is fixed.

// Not wired into the UI shell yet (a later lane does that), so the lib sees it as unused.
#![allow(dead_code)]

use super::proto::{Envelope, PeerId};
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

/// Everything except the signature material, in a fixed order.
pub fn canonical_bytes(env: &Envelope) -> Vec<u8> {
    let mut out = DOMAIN.to_vec();
    out.extend(serde_json::to_vec(env).expect("envelope serialises"));
    out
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
    let (Some(pk), Some(sig)) = (&s.pk, &s.sig) else {
        return Err(VerifyError::Unsigned);
    };
    let pk: [u8; 32] = hex_decode(pk).and_then(|v| v.try_into().ok()).ok_or(VerifyError::Malformed)?;
    let sig: [u8; 64] = hex_decode(sig).and_then(|v| v.try_into().ok()).ok_or(VerifyError::Malformed)?;
    let vk = VerifyingKey::from_bytes(&pk).map_err(|_e| VerifyError::Malformed)?;
    vk.verify_strict(&canonical_bytes(&s.envelope), &Signature::from_bytes(&sig))
        .map_err(|_e| VerifyError::BadSignature)?;
    let id = peer_id_from_public_key(&pk);
    if id != s.envelope.origin {
        return Err(VerifyError::OriginMismatch);
    }
    Ok(id)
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
        let s = SignedEnvelope::from_json(json).ok()?;
        self.check(&s).ok()?;
        Some(s.envelope)
    }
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

    fn env_for(id: &Identity) -> Envelope {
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
