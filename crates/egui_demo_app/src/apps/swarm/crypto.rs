//! End-to-end sealing of envelope payloads (feature `swarm-sealed`).
//!
//! Design:
//! - Key agreement: the ed25519 identity doubles as an X25519 key. The secret is
//!   the SHA-512(seed) scalar (`SigningKey::to_scalar_bytes`), the public key is the
//!   birational Montgomery image of the ed25519 public key (`to_montgomery`). Every
//!   signed envelope already carries the sender's ed25519 `pk`, so there is nothing
//!   new to announce, nothing new to spoof, and a peer's encryption key is bound to its
//!   peer id for free. (Cost: signing and DH share one key; HKDF info is
//!   domain-separated, and the dalek docs accept this with that caveat. No forward
//!   secrecy: a leaked identity seed reads past traffic.)
//! - Scheme, one path for targeted and broadcast: a random 32-byte content key CK
//!   encrypts the JSON of the inner payload (ChaCha20-Poly1305, random nonce, header
//!   as AAD). CK is wrapped per recipient under
//!   HKDF-SHA256(ECDH(sender, recipient), salt = nonce, info = domain||sender||recipient),
//!   AAD = header || recipient. Targeted = a one-entry recipient list.
//! - Header AAD covers `msg_id`, `task_id`, `root_id`, `kind`, `origin`, `target`, `max_hops` and
//!   `deadline`. `hops` and `path` are excluded because relays rewrite them.
//! - Sealed kinds (by payload): Opine, Chunk, Call, Raw, Result, Token, Offer. These
//!   carry prompts or answers. Clear: Hello (bootstraps keys), Close, Bid, Assign, Ack,
//!   `Renew`, `RenewAck`, Reject (routing/control, no user content).
//! - Order on the wire: seal, then sign (the signature covers ciphertext); decrypt only
//!   after verification.

// Stats/test hooks are consumed by swarm_demo.rs and tests, not by the lib itself.
#![allow(dead_code)]

use super::identity::{hex_decode, hex_encode, peer_id_from_public_key, write_canonical, Identity};
use super::proto::{Envelope, Payload, PeerId, SealedKey};
use chacha20poly1305::aead::{Aead as _, Payload as AeadPayload};
use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit as _, Nonce};
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::montgomery::MontgomeryPoint;
use hkdf::Hkdf;
use sha2::Sha256;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const VERSION: u8 = 1;
const DOMAIN: &[u8] = b"pocagi.swarm.seal.v1\0";
const MAX_KNOWN: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenError {
    /// Payload is not `Sealed`.
    NotSealed,
    /// No wrapped key for any of our identities (normal on a broadcast medium).
    NotForMe,
    /// Bad hex/length/version, key mismatch, or nested seal.
    Malformed,
    /// Authentication failed: tampered ciphertext, header or key.
    Auth,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CryptoStats {
    pub sealed: usize,
    pub opened: usize,
    pub dropped_undecryptable: usize,
    /// Plaintext user content received while sealing is required.
    pub dropped_plaintext: usize,
    /// Sealed with an empty recipient list (target or all peers unknown).
    pub seal_no_recipient: usize,
}

thread_local! {
    static KNOWN: RefCell<(HashMap<PeerId, ([u8; 32], u64)>, u64)> = RefCell::new((HashMap::new(), 0));
    static STATS: Cell<CryptoStats> = const { Cell::new(CryptoStats { sealed: 0, opened: 0, dropped_undecryptable: 0, dropped_plaintext: 0, seal_no_recipient: 0 }) };
    static FORCE: Cell<Option<bool>> = const { Cell::new(None) };
    /// Team-room secret mixed into every key wrap (None: public swarm, unchanged wire format).
    static ROOM_SECRET: Cell<Option<[u8; 32]>> = const { Cell::new(None) };
}

/// Mix a team-room secret into the wrap keys. Someone who knows the room name and
/// can sign envelopes still cannot open (or forge a wrap for) a message without it.
/// `None` restores the secretless scheme, byte-for-byte what older peers use.
pub fn set_room_secret(secret: Option<[u8; 32]>) {
    ROOM_SECRET.with(|c| c.set(secret));
}

pub fn room_secret() -> Option<[u8; 32]> {
    ROOM_SECRET.with(Cell::get)
}

pub fn stats() -> CryptoStats {
    STATS.with(Cell::get)
}

pub fn reset_stats() {
    STATS.with(|c| c.set(CryptoStats::default()));
}

pub(super) fn bump(f: impl FnOnce(&mut CryptoStats)) {
    STATS.with(|c| {
        let mut s = c.get();
        f(&mut s);
        c.set(s);
    });
}

/// Override the feature-derived policy (tests).
pub fn set_enabled(e: Option<bool>) {
    FORCE.with(|c| c.set(e));
}

pub fn enabled() -> bool {
    FORCE.with(Cell::get).unwrap_or(cfg!(feature = "swarm-sealed"))
}

/// Remember a verified peer's ed25519 public key (called by `wire::decode`).
pub fn note_peer(peer: &PeerId, ed_pk: &[u8; 32]) {
    KNOWN.with(|k| {
        let (map, tick) = &mut *k.borrow_mut();
        *tick += 1;
        if let (true, Some(old)) = (
            map.len() >= MAX_KNOWN && !map.contains_key(peer),
            map.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()),
        ) {
            map.remove(&old);
        }
        map.insert(peer.clone(), (*ed_pk, *tick));
    });
}

pub fn known_peer(peer: &str) -> Option<[u8; 32]> {
    KNOWN.with(|k| k.borrow().0.get(peer).map(|v| v.0))
}

pub fn known_peers() -> Vec<(PeerId, [u8; 32])> {
    KNOWN.with(|k| {
        let mut v: Vec<_> = k.borrow().0.iter().map(|(p, x)| (p.clone(), x.0)).collect();
        v.sort();
        v
    })
}

pub fn forget_peers() {
    KNOWN.with(|k| k.borrow_mut().0.clear());
}

/// Does this payload carry user content that must be sealed?
pub fn is_sealable(p: &Payload) -> bool {
    matches!(
        p,
        Payload::Opine { .. }
            | Payload::Chunk { .. }
            | Payload::Call { .. }
            | Payload::Raw { .. }
            | Payload::Result { .. }
            | Payload::Token { .. }
            | Payload::Offer { .. }
            // Shared-widget votes and ticks are user content too.
            | Payload::WidgetOp { .. }
    )
}

fn header_aad(env: &Envelope) -> Vec<u8> {
    let v = serde_json::json!({
        "msg_id": env.msg_id, "task_id": env.task_id, "root_id": env.root_id,
        "kind": env.kind, "origin": env.origin, "target": env.target,
        "max_hops": env.max_hops, "deadline": env.deadline,
    });
    let mut out = DOMAIN.to_vec();
    write_canonical(&v, &mut out);
    out
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom_03::fill(&mut b).expect("OS random source unavailable");
    b
}

/// X25519 public key for an ed25519 public key.
fn montgomery_of(ed_pk: &[u8; 32]) -> Option<MontgomeryPoint> {
    Some(CompressedEdwardsY(*ed_pk).decompress()?.to_montgomery())
}

fn wrap_key(my_scalar: &[u8; 32], their_ed_pk: &[u8; 32], salt: &[u8], sender: &str, recipient: &str) -> Option<Key> {
    let shared = montgomery_of(their_ed_pk)?.mul_clamped(*my_scalar).to_bytes();
    if shared == [0u8; 32] {
        return None; // low-order point
    }
    let mut info = DOMAIN.to_vec();
    info.extend_from_slice(b"wrap\0");
    info.extend_from_slice(sender.as_bytes());
    info.push(0);
    info.extend_from_slice(recipient.as_bytes());
    if let Some(room) = room_secret() {
        info.extend_from_slice(b"\0room\0");
        info.extend_from_slice(&room);
    }
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), &shared).expand(&info, &mut out).ok()?;
    Some(*Key::from_slice(&out))
}

/// Replace `env.payload` with a `Sealed` payload readable by `recipients`
/// (peer id, ed25519 pk) only. The caller signs the result afterwards.
pub fn seal(sender: &Identity, mut env: Envelope, recipients: &[(PeerId, [u8; 32])]) -> Envelope {
    let aad = header_aad(&env);
    let plain = serde_json::to_vec(&env.payload).expect("payload serialises");
    let ck: [u8; 32] = random();
    let nonce: [u8; 12] = random();
    let ct = ChaCha20Poly1305::new(Key::from_slice(&ck))
        .encrypt(Nonce::from_slice(&nonce), AeadPayload { msg: &plain, aad: &aad })
        .expect("encrypt");
    let me = sender.peer_id();
    let scalar = sender.dh_scalar_bytes();
    let mut keys = Vec::new();
    for (rid, rpk) in recipients {
        if *rid == me {
            continue;
        }
        let Some(wk) = wrap_key(&scalar, rpk, &nonce, &me, rid) else { continue };
        let mut waad = aad.clone();
        waad.extend_from_slice(rid.as_bytes());
        // The wrap key is unique per message (salted with the random nonce), so a fixed nonce is safe.
        let w = ChaCha20Poly1305::new(&wk)
            .encrypt(Nonce::from_slice(&[0u8; 12]), AeadPayload { msg: &ck, aad: &waad })
            .expect("encrypt");
        keys.push(SealedKey { to: rid.clone(), ct: hex_encode(&w) });
    }
    bump(|s| {
        s.sealed += 1;
        if keys.is_empty() {
            s.seal_no_recipient += 1;
        }
    });
    env.payload = Payload::Sealed { v: VERSION, nonce: hex_encode(&nonce), ct: hex_encode(&ct), keys };
    env
}

/// Open a sealed envelope as one of `ids`. `sender_pk` must be the (already
/// signature-verified) ed25519 key of `env.origin`.
pub fn open(ids: &[&Identity], sender_pk: &[u8; 32], env: &Envelope) -> Result<Payload, OpenError> {
    let Payload::Sealed { v, nonce, ct, keys } = &env.payload else {
        return Err(OpenError::NotSealed);
    };
    if *v != VERSION || peer_id_from_public_key(sender_pk) != env.origin {
        return Err(OpenError::Malformed);
    }
    let (me, k) = ids
        .iter()
        .find_map(|i| {
            let pid = i.peer_id();
            keys.iter().find(|k| k.to == pid).map(|k| (*i, k))
        })
        .ok_or(OpenError::NotForMe)?;
    let nonce: [u8; 12] = hex_decode(nonce).and_then(|b| b.try_into().ok()).ok_or(OpenError::Malformed)?;
    let ct = hex_decode(ct).ok_or(OpenError::Malformed)?;
    let wrapped = hex_decode(&k.ct).ok_or(OpenError::Malformed)?;
    let aad = header_aad(env);
    let rid = me.peer_id();
    let wk = wrap_key(&me.dh_scalar_bytes(), sender_pk, &nonce, &env.origin, &rid).ok_or(OpenError::Malformed)?;
    let mut waad = aad.clone();
    waad.extend_from_slice(rid.as_bytes());
    let ck = ChaCha20Poly1305::new(&wk)
        .decrypt(Nonce::from_slice(&[0u8; 12]), AeadPayload { msg: &wrapped, aad: &waad })
        .map_err(|_e| OpenError::Auth)?;
    if ck.len() != 32 {
        return Err(OpenError::Malformed);
    }
    let plain = ChaCha20Poly1305::new(Key::from_slice(&ck))
        .decrypt(Nonce::from_slice(&nonce), AeadPayload { msg: &ct, aad: &aad })
        .map_err(|_e| OpenError::Auth)?;
    match serde_json::from_slice::<Payload>(&plain) {
        Ok(Payload::Sealed { .. }) | Err(_) => Err(OpenError::Malformed),
        Ok(p) => Ok(p),
    }
}

#[cfg(test)]
mod tests {
    use super::super::identity::wire::{self, Decoded};
    use super::super::proto::Kind;
    use super::*;

    const PROMPT: &str = "secret prompt: the launch code is hunter2-zebra";

    fn env(from: &Identity, target: Option<&Identity>, payload: Payload) -> Envelope {
        Envelope {
            msg_id: "m1".into(),
            task_id: "t1".into(),
            root_id: "t1".into(),
            kind: Kind::Task,
            origin: from.peer_id(),
            target: target.map(Identity::peer_id),
            hops: 0,
            max_hops: 3,
            deadline: 99,
            path: vec![from.peer_id()],
            payload,
        }
    }

    fn rec(i: &Identity) -> (PeerId, [u8; 32]) {
        (i.peer_id(), i.public_key_bytes())
    }

    fn opine() -> Payload {
        Payload::Opine { topic: PROMPT.into() }
    }

    #[test]
    fn a_room_secret_is_part_of_the_wrap_key() {
        let (a, b) = (Identity::generate(), Identity::generate());
        let pk = a.public_key_bytes();
        // Without a secret: unchanged behaviour.
        set_room_secret(None);
        let plain = seal(&a, env(&a, None, opine()), &[rec(&b)]);
        assert_eq!(open(&[&b], &pk, &plain), Ok(opine()));
        // With one: same secret opens, none or a different one does not.
        set_room_secret(Some([7u8; 32]));
        let sealed = seal(&a, env(&a, None, opine()), &[rec(&b)]);
        assert_eq!(open(&[&b], &pk, &sealed), Ok(opine()));
        set_room_secret(Some([8u8; 32]));
        assert_eq!(open(&[&b], &pk, &sealed), Err(OpenError::Auth));
        set_room_secret(None);
        assert_eq!(open(&[&b], &pk, &sealed), Err(OpenError::Auth));
        // A secretless message does not open for a room member either (and vice versa).
        set_room_secret(Some([7u8; 32]));
        assert_eq!(open(&[&b], &pk, &plain), Err(OpenError::Auth));
        set_room_secret(None);
    }

    #[test]
    fn targeted_round_trip() {
        let (a, b) = (Identity::generate(), Identity::generate());
        let sealed = seal(&a, env(&a, Some(&b), opine()), &[rec(&b)]);
        let Payload::Sealed { ct, keys, .. } = &sealed.payload else { panic!() };
        assert_eq!(keys.len(), 1);
        assert!(!ct.contains(&hex_encode(PROMPT.as_bytes())));
        assert_eq!(open(&[&b], &a.public_key_bytes(), &sealed), Ok(opine()));
    }

    #[test]
    fn broadcast_three_recipients_fourth_cannot() {
        let (a, b, c, d, x) = (
            Identity::generate(),
            Identity::generate(),
            Identity::generate(),
            Identity::generate(),
            Identity::generate(),
        );
        let sealed = seal(&a, env(&a, None, opine()), &[rec(&b), rec(&c), rec(&d)]);
        for r in [&b, &c, &d] {
            assert_eq!(open(&[r], &a.public_key_bytes(), &sealed), Ok(opine()));
        }
        assert_eq!(open(&[&x], &a.public_key_bytes(), &sealed), Err(OpenError::NotForMe));
    }

    #[test]
    fn tamper_ciphertext_and_header_fail() {
        let (a, b) = (Identity::generate(), Identity::generate());
        let sealed = seal(&a, env(&a, None, opine()), &[rec(&b)]);
        let pk = a.public_key_bytes();
        let mut t = sealed.clone();
        if let Payload::Sealed { ct, .. } = &mut t.payload {
            let mut raw = hex_decode(ct).unwrap();
            raw[0] ^= 1;
            *ct = hex_encode(&raw);
        }
        assert_eq!(open(&[&b], &pk, &t), Err(OpenError::Auth));
        for mutate in [
            (|e: &mut Envelope| e.deadline += 1) as fn(&mut Envelope),
            |e| e.msg_id = "other".into(),
            |e| e.target = Some("0000000000000000".into()),
            |e| e.kind = Kind::Result,
        ] {
            let mut t = sealed.clone();
            mutate(&mut t);
            assert_eq!(open(&[&b], &pk, &t), Err(OpenError::Auth));
        }
        // hops/path are rewritten by relays and are not authenticated here.
        let mut t = sealed.clone();
        t.hops = 2;
        t.path.push("ffffffffffffffff".into());
        assert_eq!(open(&[&b], &pk, &t), Ok(opine()));
    }

    #[test]
    fn wrong_recipient_and_swapped_key_fail() {
        let (a, b, c) = (Identity::generate(), Identity::generate(), Identity::generate());
        let sealed = seal(&a, env(&a, None, opine()), &[rec(&b), rec(&c)]);
        // c presents b's wrapped key as its own.
        let mut t = sealed.clone();
        if let Payload::Sealed { keys, .. } = &mut t.payload {
            let kb = keys.iter().find(|k| k.to == b.peer_id()).unwrap().ct.clone();
            keys.iter_mut().find(|k| k.to == c.peer_id()).unwrap().ct = kb;
        }
        assert_eq!(open(&[&c], &a.public_key_bytes(), &t), Err(OpenError::Auth));
        // Wrong sender key.
        assert!(open(&[&b], &c.public_key_bytes(), &sealed).is_err());
    }

    #[test]
    fn sealable_kinds() {
        assert!(is_sealable(&opine()));
        assert!(is_sealable(&Payload::Result { grounded: false, text: "x".into(), by: "p".into(), partial: false, attempt: 0 }));
        assert!(is_sealable(&Payload::Token { attempt: 0, seq: 0, text: "x".into(), is_final: false }));
        assert!(!is_sealable(&Payload::Hello {
            nickname: "n".into(),
            model_id: "m".into(),
            model_ready: true,
            caps: vec![],
            load: 0.0,
            tok_per_s: 0.0,
            max_ctx: 0, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
        }));
        assert!(!is_sealable(&Payload::Assign { attempt: 0, lease_ms: 1, voucher: None  }));
    }

    fn setup(sealed: bool) {
        wire::clear_identities();
        forget_peers();
        reset_stats();
        set_enabled(Some(sealed));
        wire::set_require_signed(Some(true));
    }

    #[test]
    fn hello_stays_clear_and_feature_off_is_noop() {
        setup(true);
        let a = Identity::generate();
        let hello = Payload::Hello {
            nickname: "alice-visible".into(),
            model_id: "m".into(),
            model_ready: true,
            caps: vec![],
            load: 0.0,
            tok_per_s: 0.0,
            max_ctx: 0, lane: crate::apps::swarm::proto::Lane::Free, models: vec![], price_per_1k: None, accepted_rails: vec!["mock".into()], room_caps: None,
        };
        wire::set_identity(Identity::from_bytes(&a.to_bytes()));
        let text = wire::encode(&env(&a, None, hello));
        assert!(text.contains("alice-visible"));
        // Off: even sealable content stays plaintext and verifies.
        set_enabled(Some(false));
        let text = wire::encode(&env(&a, None, opine()));
        assert!(text.contains(PROMPT) && !text.contains("sealed"));
        wire::clear_identities();
        let Decoded::Accept(e) = wire::decode(&text) else { panic!() };
        assert_eq!(e.payload, opine());
        assert_eq!(stats(), CryptoStats::default());
    }

    #[test]
    fn three_peer_flow_eavesdropper_sees_nothing() {
        setup(true);
        let (a, b, c) = (Identity::generate(), Identity::generate(), Identity::generate());
        let seed = |i: &Identity| Identity::from_bytes(&i.to_bytes());
        // A learned B and C from their (signed) Hellos.
        note_peer(&b.peer_id(), &b.public_key_bytes());
        note_peer(&c.peer_id(), &c.public_key_bytes());
        wire::set_identity(seed(&a));
        let text = wire::encode(&env(&a, None, opine()));
        let direct = wire::encode(&env(&a, Some(&b), Payload::Result { grounded: false, text: PROMPT.into(), by: a.peer_id(), partial: false, attempt: 0 }));
        for t in [&text, &direct] {
            assert!(!t.contains("hunter2") && !t.contains("secret prompt"), "plaintext leaked: {t}");
        }
        assert!(text.contains("\"sig\""), "sealed envelope is signed");
        // Receivers open after verification.
        for r in [&b, &c] {
            wire::clear_identities();
            wire::set_identity(seed(r));
            let Decoded::Accept(e) = wire::decode(&text) else { panic!("{:?}", stats()) };
            assert_eq!(e.payload, opine());
        }
        // Targeted: only B.
        wire::clear_identities();
        wire::set_identity(seed(&c));
        assert!(matches!(wire::decode(&direct), Decoded::Dropped));
        wire::clear_identities();
        wire::set_identity(seed(&b));
        assert!(matches!(wire::decode(&direct), Decoded::Accept(_)));
        // Eavesdropper with no identity at all.
        wire::clear_identities();
        reset_stats();
        assert!(matches!(wire::decode(&text), Decoded::Dropped));
        assert_eq!(stats().dropped_undecryptable, 1);
        // A forged-in-flight tweak of the ciphertext breaks the signature first.
        let tampered = text.replacen("\"ct\":\"", "\"ct\":\"00", 1);
        wire::set_identity(seed(&b));
        assert!(matches!(wire::decode(&tampered), Decoded::Dropped));
        // Plaintext user content is refused while sealing is required.
        let p = {
            set_enabled(Some(false));
            wire::clear_identities();
            wire::set_identity(seed(&a));
            wire::encode(&env(&a, None, opine()))
        };
        set_enabled(Some(true));
        wire::clear_identities();
        wire::set_identity(seed(&b));
        reset_stats();
        assert!(matches!(wire::decode(&p), Decoded::Dropped));
        assert_eq!(stats().dropped_plaintext, 1);
    }

    #[test]
    fn unknown_target_is_never_sent_in_clear() {
        setup(true);
        let (a, b) = (Identity::generate(), Identity::generate());
        wire::set_identity(Identity::from_bytes(&a.to_bytes()));
        let text = wire::encode(&env(&a, Some(&b), opine()));
        assert!(!text.contains(PROMPT));
        assert_eq!(stats().seal_no_recipient, 1);
    }

    #[test]
    fn file_grounded_task_and_result_are_sealed_to_the_task_group() {
        use crate::apps::swarm::files;
        setup(true);
        let (a, b, x) = (Identity::generate(), Identity::generate(), Identity::generate());
        let seed = |i: &Identity| Identity::from_bytes(&i.to_bytes());
        note_peer(&b.peer_id(), &b.public_key_bytes());
        wire::set_identity(seed(&a));
        let question = "which zeppelin hangar budget did hunter2 approve?";
        let task = Payload::Opine { topic: files::mark(question) };
        let t = wire::encode(&env(&a, Some(&b), task.clone()));
        wire::clear_identities();
        note_peer(&a.peer_id(), &a.public_key_bytes());
        wire::set_identity(seed(&b));
        let answer = Payload::Result {
            text: "grounded answer: 4.2 million".into(),
            by: b.peer_id(),
            partial: false,
            attempt: 1,
            grounded: true,
        };
        let mut result_env = env(&b, Some(&a), answer.clone());
        result_env.kind = Kind::Result;
        let r = wire::encode(&result_env);
        for (wire_text, secrets) in [(&t, ["zeppelin", "swarm:files"]), (&r, ["4.2 million", "\"grounded\":true"])] {
            for secret in secrets {
                assert!(!wire_text.contains(secret), "leaked {secret}: {wire_text}");
            }
            assert!(wire_text.contains("\"sealed\""), "sealed on the wire");
        }
        // Only the addressed peer opens the task; an outsider and the hub cannot.
        wire::clear_identities();
        wire::set_identity(seed(&x));
        assert!(matches!(wire::decode(&t), Decoded::Dropped));
        wire::clear_identities();
        wire::set_identity(seed(&b));
        let Decoded::Accept(opened) = wire::decode(&t) else { panic!("{:?}", stats()) };
        assert_eq!(opened.payload, task);
        wire::clear_identities();
        wire::set_identity(seed(&a));
        let Decoded::Accept(res) = wire::decode(&r) else { panic!("{:?}", stats()) };
        assert_eq!(res.payload, answer);
    }
}
