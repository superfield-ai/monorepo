//! Passkeys against real Postgres, driven by a software authenticator: registration, assertion, every
//! refusal case, the rate limiter, and the audit trail.

#[path = "support/soft_authenticator.rs"]
mod soft_authenticator;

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
use serde_json::Value;
use soft_authenticator::{SoftAuthenticator, UP};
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

#[test]
fn a_subject_with_no_passkey_cannot_start_an_assertion() {
    let env = Env::new();
    let pk = env.passkeys();
    assert_eq!(
        refusal(pk.begin_assertion("nobody", IP)),
        Refusal::NoCredentials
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
