//! Passkeys against real Postgres, driven by a software authenticator: registration, assertion, every
//! refusal case, the rate limiter, and the audit trail.

use melt_auth::passkey::{
    apply, PasskeyConfig, PasskeyError, Passkeys, Refusal, MAX_CEREMONY_SECS,
};
use melt_auth::ratelimit::LoginGuard;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::webauthn::{self as soft_authenticator, SoftAuthenticator, UP};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const NOW: u64 = 1_800_000_000;
const RP_ID: &str = "example.test";
const ORIGIN: &str = "https://app.example.test";
const IP: &str = "198.51.100.7";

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
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }

    fn pool(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        )
    }

    fn audit(&self) -> Arc<AuditLog> {
        Arc::new(AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
        ))
    }

    fn passkeys_with(&self, guard: LoginGuard) -> Passkeys {
        let clock = self.clock.clone();
        Passkeys::new(
            self.pool(),
            self.audit(),
            guard,
            &PasskeyConfig {
                rp_id: RP_ID.into(),
                origin: ORIGIN.into(),
            },
        )
        .unwrap()
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn passkeys(&self) -> Passkeys {
        self.passkeys_with(LoginGuard::with_defaults())
    }

    fn app(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn scalar(&self, sql: &str) -> String {
        self.app().query(sql, &[]).unwrap().rows[0][0]
            .clone()
            .unwrap_or_default()
    }

    fn credentials(&self) -> i64 {
        self.scalar("select count(*)::text from passkey_credentials")
            .parse()
            .unwrap()
    }

    fn audit_actions(&self) -> Vec<String> {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap()
        .query(
            "select action || ':' || resource_id || ':' || result from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect()
    }
}

fn authenticator() -> SoftAuthenticator {
    SoftAuthenticator::new(ORIGIN, RP_ID)
}

/// Register a fresh authenticator for `subject`.
fn enrolled(pk: &Passkeys, subject: &str) -> SoftAuthenticator {
    let mut a = authenticator();
    let options = pk.begin_registration(subject).unwrap();
    pk.finish_registration(subject, a.register(&options).as_bytes())
        .unwrap();
    a
}

fn refusal(r: Result<impl std::fmt::Debug, PasskeyError>) -> Refusal {
    match r {
        Err(PasskeyError::Refused(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn ceremony(r: Result<impl std::fmt::Debug, PasskeyError>, want: &str) {
    match refusal(r) {
        Refusal::Ceremony(text) => assert!(text.contains(want), "{text} lacks {want}"),
        other => panic!("expected the verifier to refuse with {want}, got {other:?}"),
    }
}

// ---- registration ----

#[test]
fn registration_stores_the_credential_its_public_key_and_its_counter() {
    let env = Env::new();
    let pk = env.passkeys();
    let options = pk.begin_registration("alice").unwrap();
    let parsed: Value = serde_json::from_str(&options).unwrap();
    assert_eq!(parsed["rp"]["id"], RP_ID);
    assert_eq!(
        parsed["authenticatorSelection"]["userVerification"],
        "required"
    );
    assert!(parsed["timeout"].as_u64().unwrap() <= MAX_CEREMONY_SECS * 1000);
    // The challenge is bound to alice and lives at most 300 seconds.
    assert_eq!(
        env.scalar(
            "select subject || ':' || (expires_at - 1800000000)::text from passkey_ceremonies"
        ),
        format!("alice:{MAX_CEREMONY_SECS}")
    );

    let mut a = authenticator();
    a.counter = 7;
    let id = pk
        .finish_registration("alice", a.register(&options).as_bytes())
        .unwrap();
    assert_eq!(id, soft_authenticator::b64(&a.credential_id));
    let row = env.scalar(&format!(
        "select subject || '|' || sign_count::text || '|' || length(public_key)::text from passkey_credentials where credential_id = '{id}'"
    ));
    let parts: Vec<&str> = row.split('|').collect();
    assert_eq!(parts[0], "alice");
    assert_eq!(parts[1], "7");
    assert!(
        parts[2].parse::<usize>().unwrap() > 40,
        "a stored public key: {row}"
    );
    // The ceremony row is gone: a challenge works once.
    assert_eq!(
        env.scalar("select count(*)::text from passkey_ceremonies"),
        "0"
    );
    assert!(env
        .audit_actions()
        .contains(&"passkey.register:alice:allowed".to_string()));
}

#[test]
fn a_registration_challenge_works_once() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    let options = pk.begin_registration("alice").unwrap();
    let response = a.register(&options);
    pk.finish_registration("alice", response.as_bytes())
        .unwrap();
    assert_eq!(
        refusal(pk.finish_registration("alice", response.as_bytes())),
        Refusal::UnknownChallenge
    );
    assert_eq!(env.credentials(), 1);
}

#[test]
fn a_registration_challenge_issued_to_another_user_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    let options = pk.begin_registration("bob").unwrap();
    assert_eq!(
        refusal(pk.finish_registration("alice", a.register(&options).as_bytes())),
        Refusal::ChallengeForAnotherUser
    );
    assert_eq!(env.credentials(), 0);
}

#[test]
fn an_expired_registration_challenge_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    let options = pk.begin_registration("alice").unwrap();
    env.clock.store(NOW + MAX_CEREMONY_SECS, Ordering::SeqCst);
    assert_eq!(
        refusal(pk.finish_registration("alice", a.register(&options).as_bytes())),
        Refusal::ChallengeExpired
    );
    assert_eq!(env.credentials(), 0);
}

#[test]
fn a_registration_from_another_origin_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    // The relying-party id's own host is not the configured origin.
    a.origin = format!("https://{RP_ID}");
    let options = pk.begin_registration("alice").unwrap();
    ceremony(
        pk.finish_registration("alice", a.register(&options).as_bytes()),
        "Origin",
    );
    assert_eq!(env.credentials(), 0);
}

#[test]
fn a_registration_for_another_relying_party_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    a.rp_id = "evil.test".into();
    let options = pk.begin_registration("alice").unwrap();
    assert!(matches!(
        pk.finish_registration("alice", a.register(&options).as_bytes()),
        Err(PasskeyError::Refused(_))
    ));
    assert_eq!(env.credentials(), 0);
}

#[test]
fn an_unsupported_attestation_format_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = authenticator();
    a.fmt = "fido-u2f".into();
    let options = pk.begin_registration("alice").unwrap();
    assert!(matches!(
        pk.finish_registration("alice", a.register(&options).as_bytes()),
        Err(PasskeyError::Refused(_))
    ));
    assert_eq!(env.credentials(), 0);
    assert!(env
        .audit_actions()
        .contains(&"passkey.register:alice:denied".to_string()));
}

#[test]
fn a_credential_id_registered_twice_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    let options = pk.begin_registration("bob").unwrap();
    assert_eq!(
        refusal(pk.finish_registration("bob", a.register(&options).as_bytes())),
        Refusal::DuplicateCredential
    );
    assert_eq!(env.credentials(), 1);
}

// ---- assertion ----

#[test]
fn an_assertion_verifies_and_writes_the_counter_back() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    let options = pk.begin_assertion("alice", IP).unwrap();
    let parsed: Value = serde_json::from_str(&options).unwrap();
    assert_eq!(parsed["rpId"], RP_ID);
    assert_eq!(parsed["userVerification"], "required");
    assert!(parsed["timeout"].as_u64().unwrap() <= MAX_CEREMONY_SECS * 1000);
    assert_eq!(
        parsed["allowCredentials"][0]["id"],
        soft_authenticator::b64(&a.credential_id)
    );
    let subject = pk
        .finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .unwrap();
    assert_eq!(subject, "alice");
    assert_eq!(
        env.scalar("select sign_count::text from passkey_credentials"),
        "1"
    );
}

#[test]
fn an_assertion_from_another_origin_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.origin = format!("https://{RP_ID}");
    let options = pk.begin_assertion("alice", IP).unwrap();
    ceremony(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        "Origin",
    );
}

#[test]
fn an_assertion_for_another_relying_party_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.rp_id = "evil.test".into();
    let options = pk.begin_assertion("alice", IP).unwrap();
    ceremony(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        "RpIdHash",
    );
}

#[test]
fn a_replayed_assertion_challenge_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    // A synced passkey: the counter stays zero, so only the single-use challenge stops a replay.
    a.increment = false;
    let options = pk.begin_assertion("alice", IP).unwrap();
    let response = a.assert(&options);
    pk.finish_assertion("alice", IP, response.as_bytes())
        .unwrap();
    assert_eq!(
        refusal(pk.finish_assertion("alice", IP, response.as_bytes())),
        Refusal::UnknownChallenge
    );
}

#[test]
fn an_expired_assertion_challenge_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    let options = pk.begin_assertion("alice", IP).unwrap();
    env.clock
        .store(NOW + MAX_CEREMONY_SECS + 1, Ordering::SeqCst);
    assert_eq!(
        refusal(pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())),
        Refusal::ChallengeExpired
    );
}

#[test]
fn an_assertion_challenge_issued_to_another_user_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut alice = enrolled(&pk, "alice");
    let _bob = enrolled(&pk, "bob");
    let bobs = pk.begin_assertion("bob", IP).unwrap();
    assert_eq!(
        refusal(pk.finish_assertion("alice", IP, alice.assert(&bobs).as_bytes())),
        Refusal::ChallengeForAnotherUser
    );
}

#[test]
fn a_counter_that_goes_down_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.counter = 10;
    let options = pk.begin_assertion("alice", IP).unwrap();
    pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .unwrap();
    a.counter = 3;
    let options = pk.begin_assertion("alice", IP).unwrap();
    ceremony(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        "SignatureCounter",
    );
}

#[test]
fn a_repeated_counter_is_refused_once_the_stored_counter_is_above_zero() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    let options = pk.begin_assertion("alice", IP).unwrap();
    pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .unwrap();
    // The authenticator reports the same counter again: a cloned key.
    a.increment = false;
    let options = pk.begin_assertion("alice", IP).unwrap();
    ceremony(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        "SignatureCounter",
    );
}

#[test]
fn a_zero_counter_reported_again_is_accepted_for_a_synced_passkey() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.increment = false;
    for _ in 0..2 {
        let options = pk.begin_assertion("alice", IP).unwrap();
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
            .unwrap();
    }
    assert_eq!(
        env.scalar("select sign_count::text from passkey_credentials"),
        "0"
    );
}

#[test]
fn a_tampered_signature_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.tamper_signature = true;
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert!(matches!(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        Err(PasskeyError::Refused(_))
    ));
    assert_eq!(
        env.scalar("select sign_count::text from passkey_credentials"),
        "0"
    );
}

#[test]
fn an_assertion_without_user_verification_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    a.flags = UP;
    let options = pk.begin_assertion("alice", IP).unwrap();
    ceremony(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
        "UserNotVerified",
    );
}

#[test]
fn a_credential_that_belongs_to_another_user_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut alice = enrolled(&pk, "alice");
    let _bob = enrolled(&pk, "bob");
    // Alice signs bob's challenge with her own credential and claims to be bob.
    let bobs = pk.begin_assertion("bob", IP).unwrap();
    assert_eq!(
        refusal(pk.finish_assertion("bob", IP, alice.assert(&bobs).as_bytes())),
        Refusal::CredentialOfAnotherUser
    );
}

/// The options with what changes on every call taken out: the challenge. What is left is what a caller can compare.
fn options_shape(options: &str) -> Value {
    let mut v: Value = serde_json::from_str(options).unwrap();
    v.as_object_mut().unwrap().remove("challenge");
    v
}

fn allowed_ids(options: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(options).unwrap();
    v["allowCredentials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

/// The structure of the options with the credential ids blanked: keys, values, the number of credentials, and each id's
/// length.
fn options_skeleton(options: &str) -> Value {
    let mut v = options_shape(options);
    for c in v["allowCredentials"].as_array_mut().unwrap() {
        let len = c["id"].as_str().unwrap().len();
        c["id"] = Value::from(len);
    }
    v
}

/// Decided 7 November 2026 (`docs/decisions.md`): a subject with no passkey gets decoy options, never a refusal, so the
/// passkey path does not reveal whether a username has a passkey. The defeat run: answer `NoCredentials` again for a
/// subject with no credential, or offer it a fresh random id each call, and this test fails.
#[test]
fn defeat_run_a_subject_with_no_passkey_is_indistinguishable_from_one_with_a_passkey() {
    let env = Env::new();
    let pk = env.passkeys();
    let _alice = enrolled(&pk, "alice");
    let real = pk.begin_assertion("alice", IP).unwrap();
    let decoy = pk.begin_assertion("nobody", IP).unwrap();
    // The same keys and values, one credential each, ids of one length, the same transports.
    assert_eq!(options_skeleton(&decoy), options_skeleton(&real));
    // Asked again, each subject is offered the same credential: a decoy does not change between calls.
    let again = pk.begin_assertion("nobody", IP).unwrap();
    assert_eq!(allowed_ids(&again), allowed_ids(&decoy));
    assert_eq!(
        allowed_ids(&pk.begin_assertion("alice", IP).unwrap()),
        allowed_ids(&real)
    );
    // Another subject gets another decoy.
    let other = pk.begin_assertion("somebody-else", IP).unwrap();
    assert_ne!(allowed_ids(&other), allowed_ids(&decoy));
    // Each start stored a ceremony, as a real one does.
    assert_eq!(
        env.scalar("select count(*)::text from passkey_ceremonies where kind = 'assert'"),
        "5"
    );
}

#[test]
fn a_decoy_assertion_signs_no_one_in() {
    let env = Env::new();
    let pk = env.passkeys();
    // Mallory holds a real passkey, and answers the decoy challenge for a subject with none.
    let mut mallory = enrolled(&pk, "mallory");
    let decoy = pk.begin_assertion("nobody", IP).unwrap();
    assert_eq!(
        refusal(pk.finish_assertion("nobody", IP, mallory.assert(&decoy).as_bytes())),
        Refusal::CredentialOfAnotherUser
    );
    // An authenticator nobody registered is unknown, as against a real subject.
    let mut stranger = authenticator();
    let decoy = pk.begin_assertion("nobody", IP).unwrap();
    assert_eq!(
        refusal(pk.finish_assertion("nobody", IP, stranger.assert(&decoy).as_bytes())),
        Refusal::UnknownCredential
    );
    assert!(env
        .audit_actions()
        .contains(&"passkey.assert:nobody:denied".to_string()));
}

#[test]
fn processes_that_share_the_decoy_key_offer_one_subject_the_same_decoy() {
    let env = Env::new();
    let a = env.passkeys().with_decoy_key([9u8; 32]);
    let b = env.passkeys().with_decoy_key([9u8; 32]);
    let c = env.passkeys().with_decoy_key([8u8; 32]);
    let from_a = allowed_ids(&a.begin_assertion("nobody", IP).unwrap());
    assert_eq!(
        from_a,
        allowed_ids(&b.begin_assertion("nobody", IP).unwrap())
    );
    assert_ne!(
        from_a,
        allowed_ids(&c.begin_assertion("nobody", IP).unwrap())
    );
}

#[test]
fn the_relying_party_and_origin_come_from_configuration_only() {
    let env = Env::new();
    for (rp_id, origin) in [
        ("example.test", "http://app.example.test"),
        ("example.test", "https://app.other.test"),
        ("not a domain", "https://app.example.test"),
        ("example.test", "https://app.example.test/path"),
    ] {
        assert!(
            matches!(
                Passkeys::new(
                    env.pool(),
                    env.audit(),
                    LoginGuard::with_defaults(),
                    &PasskeyConfig {
                        rp_id: rp_id.into(),
                        origin: origin.into(),
                    },
                ),
                Err(PasskeyError::Config(_))
            ),
            "{rp_id} {origin}"
        );
    }
    let pk = env.passkeys();
    assert_eq!((pk.rp_id(), pk.origin()), (RP_ID, ORIGIN));
}

// ---- the local plain-http origin ----

const LOCAL_ORIGIN: &str = "http://localhost:8094";

fn configured(env: &Env, rp_id: &str, origin: &str) -> Result<Passkeys, PasskeyError> {
    Passkeys::new(
        env.pool(),
        env.audit(),
        LoginGuard::with_defaults(),
        &PasskeyConfig {
            rp_id: rp_id.into(),
            origin: origin.into(),
        },
    )
}

#[test]
fn the_localhost_http_origin_is_accepted_under_the_relying_party_localhost() {
    let env = Env::new();
    for origin in [
        "http://localhost",
        "http://localhost:1",
        "http://localhost:80",
        LOCAL_ORIGIN,
        "http://localhost:65535",
    ] {
        let pk =
            configured(&env, "localhost", origin).unwrap_or_else(|e| panic!("{origin}: {e:?}"));
        assert_eq!((pk.rp_id(), pk.origin()), ("localhost", origin));
    }
}

/// Defeat run: accept every `http://` origin, and this test fails.
#[test]
fn defeat_run_every_other_plain_http_origin_is_refused() {
    let env = Env::new();
    let mut cases: Vec<(&str, &str)> = [
        "http://127.0.0.1:8094",
        "http://app.localhost",
        "http://localhost.example.com",
        "http://localhost@example.com",
        "http://localhost:8094/x",
        "http://localhost:0",
        "http://localhost:abc",
        "http://example.com",
        // Other spellings of the loopback address.
        "http://127.0.0.1",
        "http://[::1]:8094",
        "http://0.0.0.0:8094",
        // Look-alike hosts.
        "http://localhost.",
        "http://localhost.:8094",
        "http://localhostx",
        "http://xlocalhost",
        "http://localhost-example.com",
        "http://LOCALHOST:8094",
        "http://l\u{43e}calhost:8094",
        // A userinfo part.
        "http://localhost:8094@example.com",
        "http://user@localhost:8094",
        // A port that is not a decimal number from 1 to 65535.
        "http://localhost:",
        "http://localhost:65536",
        "http://localhost:99999999999999999999",
        "http://localhost:+8094",
        "http://localhost:-1",
        "http://localhost:08094",
        "http://localhost: 8094",
        "http://localhost:\u{ff18}",
        "http://localhost:8094:8095",
        // Anything after the port, or around the origin.
        "http://localhost/",
        "http://localhost:8094/",
        "http://localhost:8094?x",
        "http://localhost:8094#x",
        "http://localhost:8094\\x",
        "http://localhost:8094 ",
        "http://localhost:8094\n",
        " http://localhost:8094",
        // Another spelling of the scheme, or none.
        "HTTP://localhost:8094",
        "http:/localhost:8094",
        "http:localhost:8094",
        "localhost:8094",
        "ws://localhost:8094",
        "",
    ]
    .into_iter()
    .map(|origin| ("localhost", origin))
    .collect();
    // The local origin under any relying-party id other than `localhost`, spelled exactly.
    for rp_id in [
        "example.com",
        "LOCALHOST",
        "localhost.",
        "app.localhost",
        "",
    ] {
        cases.push((rp_id, "http://localhost"));
        cases.push((rp_id, LOCAL_ORIGIN));
    }
    // No relying-party id gets a plain-http origin of its own host, loopback or not.
    cases.push(("example.com", "http://example.com"));
    cases.push(("app.localhost", "http://app.localhost"));
    cases.push(("localhost.", "http://localhost.:8094"));
    cases.push(("127.0.0.1", "http://127.0.0.1:8094"));
    for (rp_id, origin) in cases {
        let got = configured(&env, rp_id, origin).map(|pk| pk.origin().to_string());
        assert!(
            matches!(got, Err(PasskeyError::Config(_))),
            "{rp_id:?} {origin:?}: {got:?}"
        );
    }
}

#[test]
fn ceremonies_at_the_localhost_origin_verify_it_exactly() {
    let env = Env::new();
    let pk = configured(&env, "localhost", LOCAL_ORIGIN)
        .unwrap()
        .with_clock(|| NOW);
    let others = [
        "http://localhost:8095",
        "https://localhost:8094",
        "http://localhost",
        "http://127.0.0.1:8094",
        "http://localhost:8094/",
    ];

    // A registration from any other origin stores nothing.
    for other in others {
        let mut a = SoftAuthenticator::new(other, "localhost");
        let options = pk.begin_registration("alice").unwrap();
        ceremony(
            pk.finish_registration("alice", a.register(&options).as_bytes()),
            "Origin",
        );
    }
    assert_eq!(env.credentials(), 0);

    let mut a = SoftAuthenticator::new(LOCAL_ORIGIN, "localhost");
    let options = pk.begin_registration("alice").unwrap();
    pk.finish_registration("alice", a.register(&options).as_bytes())
        .unwrap();
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert_eq!(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
            .unwrap(),
        "alice"
    );

    // The same key, credential and relying party: only the origin in the client data differs. A new limiter for
    // each, so no refusal here is the rate limiter's.
    for other in others {
        let pk = configured(&env, "localhost", LOCAL_ORIGIN)
            .unwrap()
            .with_clock(|| NOW);
        a.origin = other.into();
        let options = pk.begin_assertion("alice", IP).unwrap();
        ceremony(
            pk.finish_assertion("alice", IP, a.assert(&options).as_bytes()),
            "Origin",
        );
    }
}

// ---- rate limit and audit ----

#[test]
fn every_assertion_success_and_failure_is_audited() {
    let env = Env::new();
    let pk = env.passkeys();
    let mut a = enrolled(&pk, "alice");
    let options = pk.begin_assertion("alice", IP).unwrap();
    pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .unwrap();
    a.tamper_signature = true;
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert!(pk
        .finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .is_err());
    assert!(pk.finish_assertion("alice", IP, b"not json").is_err());
    let actions: Vec<String> = env
        .audit_actions()
        .into_iter()
        .filter(|a| a.starts_with("passkey.assert"))
        .collect();
    assert_eq!(
        actions,
        vec![
            "passkey.assert:alice:allowed",
            "passkey.assert:alice:denied",
            "passkey.assert:alice:denied",
        ]
    );
}

#[test]
fn repeated_assertion_failures_hit_the_login_rate_limiter() {
    let env = Env::new();
    let pk = env.passkeys();
    let _a = enrolled(&pk, "alice");
    let mut limited = false;
    for _ in 0..40 {
        match pk.finish_assertion("alice", IP, b"{}") {
            Err(PasskeyError::RateLimited(_)) => {
                limited = true;
                break;
            }
            Err(PasskeyError::Refused(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(limited, "the login guard slowed repeated failures");
    assert!(matches!(
        pk.begin_assertion("alice", IP),
        Err(PasskeyError::RateLimited(_))
    ));
    assert!(env
        .audit_actions()
        .iter()
        .any(|a| a == "passkey.assert:alice:denied"));
}
