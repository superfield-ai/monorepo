//! One-time challenges against real Postgres: issue, verify, replay, expiry, key mismatch, high S, and the
//! CCSD domain prefix.

use melt_auth::challenge::{apply, ChallengeError, ChallengeStore, PUBLIC_KEY_LEN};
use melt_auth::token::generate_signing_key;
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

/// ccsd's `SIGN_DOMAIN`, copied so this crate links no CCSD code. If ccsd changes it, the interop test
/// here must change with it.
const CCSD_SIGN_DOMAIN: &[u8] = b"ccsd-proof-of-possession-v1\0";
const NOW: u64 = 1_800_000_000;

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Env {
    pg: Scope,
    clock: Arc<AtomicU64>,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }

    fn store(&self) -> ChallengeStore {
        let clock = self.clock.clone();
        ChallengeStore::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            8,
        ))
        .with_clock(move || clock.load(Ordering::SeqCst))
    }
}

fn public(key: &SigningKey) -> [u8; PUBLIC_KEY_LEN] {
    let mut out = [0u8; PUBLIC_KEY_LEN];
    out.copy_from_slice(key.verifying_key().to_sec1_point(false).as_bytes());
    out
}

/// Signs `domain || message` the way ccsd does: low-S, fixed `r || s`.
fn sign(key: &SigningKey, domain: &[u8], message: &[u8]) -> Vec<u8> {
    let mut signed = domain.to_vec();
    signed.extend_from_slice(message);
    let sig: Signature = key.sign(&signed);
    sig.normalize_s().to_bytes().to_vec()
}

#[test]
fn challenge_lifecycle() {
    let env = Env::new();
    let store = env.store();
    let key = generate_signing_key().unwrap();
    let pk = public(&key);
    let context = b"origin=https://app.superfield.co;v=1;pairing=abc";

    // A good response verifies once, then is a replay.
    let c = store.issue(&pk, context, 60).unwrap();
    assert_eq!(c.expires_at, NOW + 60);
    let sig = sign(&key, CCSD_SIGN_DOMAIN, &c.message);
    store.verify(&c.id, &pk, CCSD_SIGN_DOMAIN, &sig).unwrap();
    assert!(matches!(
        store.verify(&c.id, &pk, CCSD_SIGN_DOMAIN, &sig),
        Err(ChallengeError::Replayed)
    ));

    // The challenge bytes commit to the context.
    let other = store.issue(&pk, b"pairing=other", 60).unwrap();
    assert_ne!(c.message, other.message);

    // A signature under the wrong domain prefix does not verify, and does not consume the challenge.
    let sig_bare = sign(&key, b"", &other.message);
    assert!(matches!(
        store.verify(&other.id, &pk, CCSD_SIGN_DOMAIN, &sig_bare),
        Err(ChallengeError::BadSignature)
    ));
    let sig_ok = sign(&key, CCSD_SIGN_DOMAIN, &other.message);
    store
        .verify(&other.id, &pk, CCSD_SIGN_DOMAIN, &sig_ok)
        .unwrap();

    // An empty prefix works for a signer that signs the bytes as given.
    let plain = store.issue(&pk, b"", 60).unwrap();
    store
        .verify(&plain.id, &pk, b"", &sign(&key, b"", &plain.message))
        .unwrap();

    // Unknown and malformed IDs are refused.
    assert!(matches!(
        store.verify(&uuid::Uuid::new_v4().to_string(), &pk, b"", &sig),
        Err(ChallengeError::Unknown)
    ));
    assert!(matches!(
        store.verify("not-a-uuid", &pk, b"", &sig),
        Err(ChallengeError::Malformed)
    ));
}

#[test]
fn expired_challenge_is_refused() {
    let env = Env::new();
    let store = env.store();
    let key = generate_signing_key().unwrap();
    let pk = public(&key);
    let c = store.issue(&pk, b"ctx", 30).unwrap();
    let sig = sign(&key, b"", &c.message);
    env.clock.store(NOW + 30, Ordering::SeqCst);
    assert!(matches!(
        store.verify(&c.id, &pk, b"", &sig),
        Err(ChallengeError::Expired)
    ));
    // Purging removes it for good.
    assert_eq!(store.purge_expired(NOW + 31).unwrap(), 1);
    assert!(matches!(
        store.verify(&c.id, &pk, b"", &sig),
        Err(ChallengeError::Unknown)
    ));
    // A lifetime of zero or above the cap is refused at issue.
    assert!(matches!(
        store.issue(&pk, b"ctx", 0),
        Err(ChallengeError::Malformed)
    ));
    assert!(matches!(
        store.issue(&pk, b"ctx", 601),
        Err(ChallengeError::Malformed)
    ));
}

#[test]
fn another_key_cannot_answer() {
    let env = Env::new();
    let store = env.store();
    let key = generate_signing_key().unwrap();
    let intruder = generate_signing_key().unwrap();
    let pk = public(&key);
    let c = store.issue(&pk, b"ctx", 60).unwrap();

    // Naming a different key than the challenge was issued for is a mismatch.
    let theirs = sign(&intruder, b"", &c.message);
    assert!(matches!(
        store.verify(&c.id, &public(&intruder), b"", &theirs),
        Err(ChallengeError::KeyMismatch)
    ));
    // Naming the right key with a signature from another key fails verification.
    assert!(matches!(
        store.verify(&c.id, &pk, b"", &theirs),
        Err(ChallengeError::BadSignature)
    ));
    // The rightful holder can still answer.
    store
        .verify(&c.id, &pk, b"", &sign(&key, b"", &c.message))
        .unwrap();
}

#[test]
fn high_s_signature_is_refused() {
    let env = Env::new();
    let store = env.store();
    let key = generate_signing_key().unwrap();
    let pk = public(&key);
    let c = store.issue(&pk, b"ctx", 60).unwrap();
    let low = Signature::from_slice(&sign(&key, b"", &c.message)).unwrap();
    // Negating s gives the other valid signature for the same message, in high-S form.
    let (r, s) = low.split_scalars();
    let high = Signature::from_scalars(r.to_bytes(), (-*s.as_ref()).to_bytes()).unwrap();
    assert_ne!(high, low);
    assert!(matches!(
        store.verify(&c.id, &pk, b"", &high.to_bytes()),
        Err(ChallengeError::HighS)
    ));
    store.verify(&c.id, &pk, b"", &low.to_bytes()).unwrap();
}

#[test]
fn racing_responses_have_one_winner() {
    let env = Env::new();
    let store = Arc::new(env.store());
    let key = generate_signing_key().unwrap();
    let pk = public(&key);
    let c = store.issue(&pk, b"ctx", 60).unwrap();
    let sig = sign(&key, b"", &c.message);
    let start = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (store, id, sig, start) = (store.clone(), c.id.clone(), sig.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                store.verify(&id, &pk, b"", &sig).is_ok()
            })
        })
        .collect();
    let wins = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(wins, 1);
}
