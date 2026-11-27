//! App JWT signing tests (ADR 0002, "core signs the App JWT").
//!
//! Honest scope: a TEST RSA key (`tests/data/app-test-key.pk8`, generated for
//! these tests, never a real GitHub App key), a second test key for the
//! defeat runs, and a test clock. No GitHub is involved. The signature is
//! verified with `ring`'s own verifier against the key's public half, so a
//! pass shows core produced a valid RSASSA-PKCS1-v1_5 SHA-256 signature, and
//! the "different key" defeat run shows the verification is not vacuous.
//! The end to end proof with the real broker binary is
//! `tests/app_jwt_signer_process.rs`. Developer-host evidence, advisory.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::signature::{RsaKeyPair, UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};
use zeroize::Zeroizing;

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::provider::{ProviderCapabilities, RevocationMode};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const OTHER_BROKER: u32 = 3001;
const OUTSIDER: u32 = 4000;
const APP_ID: u64 = 123_456;
const KEY_PATH: &str = "/app/github-app-key";
const KEY: &[u8] = include_bytes!("../tests/data/app-test-key.pk8");
const OTHER_KEY: &[u8] = include_bytes!("../tests/data/app-test-key-other.pk8");
const NOW: u64 = 1_700_000_000;

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    defeat: bool,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(NOW)),
        defeat: false,
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [
            (BROKER, "github".to_string()),
            (OTHER_BROKER, "other".to_string()),
        ]
        .into_iter()
        .collect();
        c.providers = [(
            "github".to_string(),
            ProviderCapabilities {
                scopes: set(&["contents:read"]),
                min_lifetime_secs: 60,
                max_lifetime_secs: 3600,
                revocation: RevocationMode::Supported,
            },
        )]
        .into_iter()
        .collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_app_jwt_check = self.defeat;
        c
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    /// A runtime holding the mint root and the App key, with no mint begun.
    fn stocked(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        let mut p = policy(vec![rule(
            "app",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                max_local_lifetime_secs: Some(60),
                max_upstream_lifetime_secs: Some(600),
                scopes: Some(set(&["contents:read"])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        )]);
        p.policy_epoch = 1;
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let root = Zeroizing::new(b"SYNTHETIC-PROVIDER-ROOT-reference-only".to_vec());
        rt.import_secret(ADMIN, APP, "/app/key", 1, "github", root)
            .unwrap();
        rt.import_secret(
            ADMIN,
            APP,
            KEY_PATH,
            1,
            "ccsd-app-key.github",
            encode_app_key(APP_ID, KEY),
        )
        .unwrap();
        rt
    }

    /// Reserves a mint for `BROKER`, so the broker has one in progress.
    fn begin(&self, rt: &Runtime) {
        let ids = SessionIds {
            service_id: [1; 16],
            incarnation_id: [101; 16],
            nonce: [51; 16],
            digest: [8; 32],
            job_deadline: None,
        };
        let mut r = request();
        r.upstream_lifetime_secs = Some(300);
        r.scopes = set(&["contents:read"]);
        r.local_lifetime_secs = 60;
        let id = rt.prepare_session(APP, ids, r).unwrap();
        rt.bind_session(
            APP,
            id,
            Evidence {
                incarnation_id: [101; 16],
                nonce: [51; 16],
                service_id: [1; 16],
                digest: [8; 32],
                observed_at: self.now(),
            },
        )
        .unwrap();
        rt.begin_mint(
            BROKER,
            id,
            MintRequest {
                path: "/app/key".into(),
                scopes: set(&["contents:read"]),
                destination: Some("api.github.test".into()),
                upstream_lifetime_secs: 300,
            },
            Liveness {
                incarnation_id: [101; 16],
                observed_at: self.now(),
            },
        )
        .unwrap();
    }

    /// A runtime with a mint in progress for `BROKER`.
    fn minting(&self) -> Runtime {
        let rt = self.stocked();
        self.begin(&rt);
        rt
    }
}

fn seg(v: &str) -> String {
    URL_SAFE_NO_PAD.encode(v)
}

fn jwt_input(header: &str, claims: &str) -> Vec<u8> {
    format!("{}.{}", seg(header), seg(claims)).into_bytes()
}

const HEADER: &str = r#"{"alg":"RS256","typ":"JWT"}"#;

fn claims(iat: u64, exp: u64, iss: u64) -> String {
    format!(r#"{{"iat":{iat},"exp":{exp},"iss":{iss}}}"#)
}

/// A good App JWT signing input as of `NOW`, the shape the adapter builds.
fn good() -> Vec<u8> {
    jwt_input(HEADER, &claims(NOW - 60, NOW + 540, APP_ID))
}

fn verifies(key_der: &[u8], input: &[u8], sig: &[u8]) -> bool {
    let pair = RsaKeyPair::from_pkcs8(key_der).unwrap();
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pair.public().as_ref())
        .verify(input, sig)
        .is_ok()
}

fn fault(r: Result<Vec<u8>, Refusal>) -> AppJwtFault {
    match r {
        Err(Refusal::AppJwt(f)) => f,
        other => panic!("expected an App JWT refusal, got {other:?}"),
    }
}

// ---- the signature --------------------------------------------------------------

#[test]
fn a_well_formed_app_jwt_is_signed_and_the_signature_verifies_with_the_public_key() {
    let e = env();
    let rt = e.minting();
    let input = good();
    let sig = rt.sign_app_jwt(BROKER, KEY_PATH, &input).unwrap();
    assert_eq!(sig.len(), 256);
    assert!(verifies(KEY, &input, &sig));
    // The signature binds the signing input.
    let mut other = input.clone();
    other[10] ^= 1;
    assert!(!verifies(KEY, &other, &sig));
    // Defeat run: the other key's public half does not verify it, so the
    // verification above is not vacuous.
    assert!(!verifies(OTHER_KEY, &input, &sig));
}

#[test]
fn a_header_without_typ_is_accepted_and_another_typ_is_refused() {
    let e = env();
    let rt = e.minting();
    let c = claims(NOW - 60, NOW + 540, APP_ID);
    assert!(rt
        .sign_app_jwt(BROKER, KEY_PATH, &jwt_input(r#"{"alg":"RS256"}"#, &c))
        .is_ok());
    let r = rt.sign_app_jwt(
        BROKER,
        KEY_PATH,
        &jwt_input(r#"{"alg":"RS256","typ":"JWS"}"#, &c),
    );
    assert_eq!(fault(r), AppJwtFault::NotAppJwt);
}

// ---- refused, and no signature ---------------------------------------------------

#[test]
fn a_peer_that_is_not_the_configured_broker_gets_no_signature() {
    let e = env();
    let rt = e.minting();
    for uid in [OUTSIDER, APP, ADMIN] {
        assert_eq!(
            rt.sign_app_jwt(uid, KEY_PATH, &good()),
            Err(Refusal::Unauthorized),
            "uid {uid}"
        );
    }
}

#[test]
fn a_signing_input_that_is_not_an_app_jwt_gets_no_signature() {
    let e = env();
    let rt = e.minting();
    let c = claims(NOW - 60, NOW + 540, APP_ID);
    let long_pad = "A".repeat(2000);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("arbitrary bytes", b"sign this please".to_vec()),
        ("empty", Vec::new()),
        ("not utf8", vec![0xff, 0xfe, b'.', 0xfd]),
        ("one segment", seg(HEADER).into_bytes()),
        (
            "three segments",
            format!("{}.{}.{}", seg(HEADER), seg(&c), seg("x")).into_bytes(),
        ),
        ("alg none", jwt_input(r#"{"alg":"none"}"#, &c)),
        ("alg HS256", jwt_input(r#"{"alg":"HS256","typ":"JWT"}"#, &c)),
        (
            "an extra header field",
            jwt_input(r#"{"alg":"RS256","typ":"JWT","kid":"x"}"#, &c),
        ),
        (
            "an extra claim",
            jwt_input(
                HEADER,
                &format!(
                    r#"{{"iat":{},"exp":{},"iss":{APP_ID},"sub":"x"}}"#,
                    NOW - 60,
                    NOW + 540
                ),
            ),
        ),
        (
            "a missing claim",
            jwt_input(
                HEADER,
                &format!(r#"{{"exp":{},"iss":{APP_ID}}}"#, NOW + 540),
            ),
        ),
        (
            "a duplicate claim",
            jwt_input(
                HEADER,
                &format!(
                    r#"{{"iat":{},"exp":{},"iss":{APP_ID},"iss":1}}"#,
                    NOW - 60,
                    NOW + 540
                ),
            ),
        ),
        (
            "a string iss",
            jwt_input(
                HEADER,
                &format!(
                    r#"{{"iat":{},"exp":{},"iss":"{APP_ID}"}}"#,
                    NOW - 60,
                    NOW + 540
                ),
            ),
        ),
        (
            "a fractional exp",
            jwt_input(
                HEADER,
                &format!(
                    r#"{{"iat":{},"exp":{}.5,"iss":{APP_ID}}}"#,
                    NOW - 60,
                    NOW + 540
                ),
            ),
        ),
        (
            "a payload that is an array of the three values",
            jwt_input(HEADER, &format!("[{},{},{APP_ID}]", NOW - 60, NOW + 540)),
        ),
        (
            "a header that is an array",
            jwt_input(r#"["RS256","JWT"]"#, &c),
        ),
        (
            "leading space before the object",
            jwt_input(HEADER, &format!(" {c}")),
        ),
        (
            "padded base64",
            format!("{}=.{}", seg(HEADER), seg(&c)).into_bytes(),
        ),
        (
            "standard alphabet",
            format!("{}.{}", "eyJhbGciOiJSUzI1NiJ9+/", seg(&c)).into_bytes(),
        ),
        ("too long", format!("{long_pad}.{long_pad}").into_bytes()),
    ];
    for (name, input) in cases {
        assert_eq!(
            fault(rt.sign_app_jwt(BROKER, KEY_PATH, &input)),
            AppJwtFault::NotAppJwt,
            "{name}"
        );
    }
}

#[test]
fn an_expiry_beyond_ten_minutes_or_a_bad_time_gets_no_signature() {
    let e = env();
    let rt = e.minting();
    let lifetime = |iat: u64, exp: u64| jwt_input(HEADER, &claims(iat, exp, APP_ID));
    let bad = [
        ("exp 601 s after iat", lifetime(NOW - 60, NOW + 541)),
        ("exp one hour after iat", lifetime(NOW, NOW + 3600)),
        ("exp equal to iat", lifetime(NOW, NOW)),
        ("exp before iat", lifetime(NOW, NOW - 1)),
        ("already expired", lifetime(NOW - 700, NOW - 100)),
        ("expiring now", lifetime(NOW - 60, NOW)),
        ("iat in the future", lifetime(NOW + 1, NOW + 500)),
        ("exp more than ten minutes ahead", lifetime(NOW, NOW + 601)),
    ];
    for (name, input) in bad {
        assert_eq!(
            fault(rt.sign_app_jwt(BROKER, KEY_PATH, &input)),
            AppJwtFault::BadLifetime,
            "{name}"
        );
    }
    // The exact bounds are accepted: ten minutes after iat, and ahead of now.
    for ok in [lifetime(NOW - 60, NOW + 540), lifetime(NOW, NOW + 600)] {
        assert!(rt.sign_app_jwt(BROKER, KEY_PATH, &ok).is_ok());
    }
}

#[test]
fn another_app_id_gets_no_signature() {
    let e = env();
    let rt = e.minting();
    for iss in [APP_ID + 1, 1, 0, u64::MAX] {
        let input = jwt_input(HEADER, &claims(NOW - 60, NOW + 540, iss));
        assert_eq!(
            fault(rt.sign_app_jwt(BROKER, KEY_PATH, &input)),
            AppJwtFault::WrongApp,
            "iss {iss}"
        );
    }
}

#[test]
fn a_broker_with_no_mint_in_progress_gets_no_signature() {
    let e = env();
    let rt = e.stocked();
    assert_eq!(
        fault(rt.sign_app_jwt(BROKER, KEY_PATH, &good())),
        AppJwtFault::NoMintInProgress
    );
    e.begin(&rt);
    assert!(rt.sign_app_jwt(BROKER, KEY_PATH, &good()).is_ok());
    // The reservation expires after its deadline.
    e.advance(crate::provider::MINT_DEADLINE_SECS + 1);
    let input = jwt_input(HEADER, &claims(e.now() - 60, e.now() + 540, APP_ID));
    assert_eq!(
        fault(rt.sign_app_jwt(BROKER, KEY_PATH, &input)),
        AppJwtFault::NoMintInProgress
    );
}

#[test]
fn a_missing_key_another_kind_of_entry_and_another_identitys_key_look_the_same() {
    let e = env();
    let rt = e.minting();
    for path in ["/app/missing", "/app/key"] {
        assert_eq!(
            fault(rt.sign_app_jwt(BROKER, path, &good())),
            AppJwtFault::NoKey,
            "{path}"
        );
    }
    // A key held for the other identity is not this broker's.
    rt.import_secret(
        ADMIN,
        APP,
        "/app/other-key",
        1,
        "ccsd-app-key.other",
        encode_app_key(APP_ID, KEY),
    )
    .unwrap();
    assert_eq!(
        fault(rt.sign_app_jwt(BROKER, "/app/other-key", &good())),
        AppJwtFault::NoKey
    );
}

#[test]
fn an_app_key_import_must_hold_an_app_id_and_a_usable_rsa_key() {
    let e = env();
    let rt = e.stocked();
    let put = |value: Zeroizing<Vec<u8>>| {
        rt.import_secret(ADMIN, APP, "/app/new-key", 1, "ccsd-app-key.github", value)
    };
    assert_eq!(
        put(Zeroizing::new(b"short".to_vec())),
        Err(af(AppJwtFault::BadKey))
    );
    assert_eq!(
        put(Zeroizing::new(b"NOT-A-KEY-NOT-A-KEY".to_vec())),
        Err(af(AppJwtFault::BadKey))
    );
    assert_eq!(
        put(encode_app_key(0, KEY)),
        Err(af(AppJwtFault::BadKey)),
        "app id zero"
    );
    assert_eq!(
        put(encode_app_key(APP_ID, &KEY[..KEY.len() - 10])),
        Err(af(AppJwtFault::BadKey)),
        "a truncated key"
    );
    assert!(put(encode_app_key(APP_ID, KEY)).is_ok());
}

// ---- the key never leaves core ---------------------------------------------------

#[test]
fn no_release_serves_the_app_key_and_no_file_or_output_holds_it() {
    let e = env();
    let rt = e.minting();
    // The owner's static release serves only static secrets.
    assert!(rt.release_static_secret(APP, KEY_PATH).is_err());
    // A signature and every Debug output hold no key byte.
    let sig = rt.sign_app_jwt(BROKER, KEY_PATH, &good()).unwrap();
    let needle = &KEY[KEY.len() / 2..KEY.len() / 2 + 32];
    let holds = |hay: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    assert!(!holds(&sig));
    let refusal = format!("{:?}", rt.sign_app_jwt(BROKER, KEY_PATH, b"x"));
    assert!(!holds(refusal.as_bytes()));
    // Every file the store wrote is sealed or secret-free.
    fn walk(dir: &std::path::Path, f: &mut dyn FnMut(&[u8])) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, f);
            } else if let Ok(bytes) = std::fs::read(&p) {
                f(&bytes);
            }
        }
    }
    let mut files = 0;
    walk(e.dir.path(), &mut |bytes| {
        files += 1;
        assert!(!holds(bytes), "a store file holds the App key");
    });
    assert!(files > 0);
}

#[test]
fn a_signature_and_a_refusal_are_each_audited_with_the_input_digest_only() {
    use crate::audit::{AuditRecord, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
    use sha2::{Digest, Sha256};
    let e = env();
    let rt = e.minting();
    let input = good();
    rt.sign_app_jwt(BROKER, KEY_PATH, &input).unwrap();
    let junk = b"sign this please".to_vec();
    assert!(rt.sign_app_jwt(BROKER, KEY_PATH, &junk).is_err());
    rt.verify_audit().unwrap();
    rt.shutdown_clean().unwrap();
    let mut records = Vec::new();
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
        if let Some(sa) = a {
            records.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    let signs: Vec<&AuditRecord> = records
        .iter()
        .filter(|r| r.action == AuditAction::AppJwtSign as u8)
        .collect();
    assert_eq!(signs.len(), 2);
    let digest = |b: &[u8]| -> [u8; 32] { Sha256::digest(b).into() };
    assert_eq!(
        (signs[0].principal_uid, signs[0].outcome, signs[0].detail),
        (BROKER, OUTCOME_ALLOWED, digest(&input))
    );
    assert!(signs[1].outcome > OUTCOME_DENIED_BASE);
    assert_eq!(signs[1].detail, digest(&junk));
}

// ---- defeat runs -----------------------------------------------------------------

#[test]
fn defeat_run_without_the_input_check_core_signs_any_bytes() {
    let mut e = env();
    e.defeat = true;
    let rt = e.minting();
    let junk = b"this is not a jwt at all".to_vec();
    let sig = rt.sign_app_jwt(BROKER, KEY_PATH, &junk).unwrap();
    // The refusal tests above would fail: here the junk is signed and verifies.
    assert!(verifies(KEY, &junk, &sig));
    // The UID check is not part of the defeat.
    assert_eq!(
        rt.sign_app_jwt(OUTSIDER, KEY_PATH, &junk),
        Err(Refusal::Unauthorized)
    );
}

#[test]
fn sign_app_jwt_owes_the_record_of_a_replaced_seal_service() {
    let e = env();
    let rt = e.minting();
    // It writes no record of its own before the App key is opened.
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, BROKER, 0, || {
        rt.sign_app_jwt(BROKER, KEY_PATH, &good()).err()
    });
}
