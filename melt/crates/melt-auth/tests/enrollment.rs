//! First-enrollment grants against real Postgres, driven by the software authenticator: an operator-issued
//! grant enrolls one passkey, once, for its subject. Every refusal names its reason, two racing finishes store
//! one credential, and the grant text is never stored or audited in the clear.

use melt_auth::passkey::{
    apply, EnrollmentGrant, GrantRequest, PasskeyConfig, PasskeyError, Passkeys, Refusal,
    MAX_ENROLLMENT_GRANT_SECS,
};
use melt_auth::ratelimit::LoginGuard;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::webauthn::SoftAuthenticator;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const NOW: u64 = 1_800_000_000;
const RP_ID: &str = "example.test";
const ORIGIN: &str = "https://app.example.test";
const IP: &str = "198.51.100.7";
const OPERATOR: &str = "operator-1";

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

fn grant(pk: &Passkeys, subject: &str, ttl_secs: u64, allow_existing: bool) -> EnrollmentGrant {
    pk.issue_enrollment_grant(&GrantRequest {
        subject,
        operator: OPERATOR,
        ttl_secs,
        allow_existing,
    })
    .unwrap()
}

/// Begin and finish one enrollment for `subject` with `grant`, as a browser would.
fn enroll(
    pk: &Passkeys,
    subject: &str,
    grant: Option<&str>,
) -> (SoftAuthenticator, Result<String, PasskeyError>) {
    let mut a = authenticator();
    let options = pk.begin_registration(subject).unwrap();
    let out = pk.finish_enrollment(subject, grant, a.register(&options).as_bytes());
    (a, out)
}

fn refusal(r: Result<impl std::fmt::Debug, PasskeyError>) -> Refusal {
    match r {
        Err(PasskeyError::Refused(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn a_grant_enrolls_a_first_passkey_once_and_the_passkey_signs_in() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "alice", 600, false);
    assert_eq!(g.subject(), "alice");
    assert_eq!(g.expires_at(), NOW + 600);

    let mut a = authenticator();
    let options = pk.begin_enrollment("alice", Some(g.expose())).unwrap();
    let id = pk
        .finish_enrollment("alice", Some(g.expose()), a.register(&options).as_bytes())
        .unwrap();
    assert_eq!(env.credentials(), 1);
    assert_eq!(
        env.scalar("select (used_at is not null)::text from passkey_enrollment_grants"),
        "true"
    );

    // The enrolled passkey signs in.
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert_eq!(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
            .unwrap(),
        "alice"
    );
    let actions = env.audit_actions();
    assert!(actions.contains(&"passkey.enrollment_grant:alice:allowed".to_string()));
    assert!(actions.contains(&"passkey.enroll:alice:allowed".to_string()));
    assert!(!id.is_empty());
}

#[test]
fn a_grant_is_stored_only_as_a_hash_and_never_audited_or_printed() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "alice", 600, false);
    let text = g.expose().to_string();
    let (id, secret) = text.split_once('.').unwrap();
    let secret_bytes = melt_test::webauthn::unb64(secret);
    assert_eq!(secret_bytes.len(), 32);
    let row = env.scalar(
        "select grant_id || '|' || verifier || '|' || subject || '|' || issued_by from passkey_enrollment_grants",
    );
    assert_eq!(
        row,
        format!(
            "{id}|{}|alice|{OPERATOR}",
            hex(&Sha256::digest(&secret_bytes))
        )
    );
    assert!(!row.contains(secret), "the secret is not stored");
    assert!(!format!("{g:?}").contains(secret), "Debug hides the grant");
    let audit = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap()
    .query(
        "select coalesce(string_agg(row_to_json(a)::text, ' '), '') from audit_log a",
        &[],
    )
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap_or_default();
    assert!(
        !audit.contains(secret),
        "the audit log never holds the secret"
    );
}

#[test]
fn a_grant_lives_at_most_the_maximum_and_never_zero_seconds() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "alice", 86_400, false);
    assert_eq!(g.expires_at(), NOW + MAX_ENROLLMENT_GRANT_SECS);
    assert!(matches!(
        pk.issue_enrollment_grant(&GrantRequest {
            subject: "alice",
            operator: OPERATOR,
            ttl_secs: 0,
            allow_existing: false,
        }),
        Err(PasskeyError::Config(_))
    ));
    assert!(matches!(
        pk.issue_enrollment_grant(&GrantRequest {
            subject: "alice",
            operator: " ",
            ttl_secs: 60,
            allow_existing: false,
        }),
        Err(PasskeyError::Config(_))
    ));
}

#[test]
fn a_missing_grant_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    grant(&pk, "alice", 600, false);
    assert_eq!(
        refusal(pk.begin_enrollment("alice", None)),
        Refusal::GrantMissing
    );
    assert_eq!(
        refusal(pk.begin_enrollment("alice", Some("  "))),
        Refusal::GrantMissing
    );
    let (_, out) = enroll(&pk, "alice", None);
    assert_eq!(refusal(out), Refusal::GrantMissing);
    assert_eq!(env.credentials(), 0);
    assert!(env
        .audit_actions()
        .contains(&"passkey.enroll:alice:denied".to_string()));
}

#[test]
fn a_reused_grant_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    // The grant allows an existing passkey, so only its single use stops the second enrollment.
    let g = grant(&pk, "alice", 600, true);
    let (_, first) = enroll(&pk, "alice", Some(g.expose()));
    first.unwrap();
    assert_eq!(
        refusal(pk.begin_enrollment("alice", Some(g.expose()))),
        Refusal::GrantUsed
    );
    let (_, again) = enroll(&pk, "alice", Some(g.expose()));
    assert_eq!(refusal(again), Refusal::GrantUsed);
    assert_eq!(env.credentials(), 1);
}

#[test]
fn an_expired_grant_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "alice", 60, false);
    env.clock.store(NOW + 60, Ordering::SeqCst);
    assert_eq!(
        refusal(pk.begin_enrollment("alice", Some(g.expose()))),
        Refusal::GrantExpired
    );
    let (_, out) = enroll(&pk, "alice", Some(g.expose()));
    assert_eq!(refusal(out), Refusal::GrantExpired);
    assert_eq!(env.credentials(), 0);
    // A grant expired before the sweep is removed by it.
    assert_eq!(pk.purge_expired_grants(NOW + 61).unwrap(), 1);
}

#[test]
fn a_grant_for_another_subject_is_refused() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "bob", 600, false);
    assert_eq!(
        refusal(pk.begin_enrollment("alice", Some(g.expose()))),
        Refusal::GrantForAnotherUser
    );
    let (_, out) = enroll(&pk, "alice", Some(g.expose()));
    assert_eq!(refusal(out), Refusal::GrantForAnotherUser);
    assert_eq!(env.credentials(), 0);
    // The refusal did not use the grant: bob can still enroll with it.
    let (_, bob) = enroll(&pk, "bob", Some(g.expose()));
    bob.unwrap();
    assert_eq!(env.credentials(), 1);
}

#[test]
fn a_forged_or_malformed_grant_is_refused_as_unknown() {
    let env = Env::new();
    let pk = env.passkeys();
    let g = grant(&pk, "alice", 600, false);
    let (id, _) = g.expose().split_once('.').unwrap();
    let forged = format!("{id}.{}", melt_test::webauthn::b64(&[7u8; 32]));
    let unissued = format!(
        "{}.{}",
        "0".repeat(32),
        g.expose().split_once('.').unwrap().1
    );
    for bad in [forged.as_str(), unissued.as_str(), "nonsense", "abc.def"] {
        assert_eq!(
            refusal(pk.begin_enrollment("alice", Some(bad))),
            Refusal::GrantUnknown,
            "{bad}"
        );
        let (_, out) = enroll(&pk, "alice", Some(bad));
        assert_eq!(refusal(out), Refusal::GrantUnknown, "{bad}");
    }
    assert_eq!(env.credentials(), 0);
    // The real grant still works.
    let (_, ok) = enroll(&pk, "alice", Some(g.expose()));
    ok.unwrap();
}

#[test]
fn a_subject_with_a_passkey_is_refused_unless_the_grant_allows_it() {
    let env = Env::new();
    let pk = env.passkeys();
    let first = grant(&pk, "alice", 600, false);
    enroll(&pk, "alice", Some(first.expose())).1.unwrap();

    let plain = grant(&pk, "alice", 600, false);
    assert_eq!(
        refusal(pk.begin_enrollment("alice", Some(plain.expose()))),
        Refusal::AlreadyEnrolled
    );
    let (_, out) = enroll(&pk, "alice", Some(plain.expose()));
    assert_eq!(refusal(out), Refusal::AlreadyEnrolled);
    assert_eq!(env.credentials(), 1);

    let another = grant(&pk, "alice", 600, true);
    enroll(&pk, "alice", Some(another.expose())).1.unwrap();
    assert_eq!(env.credentials(), 2);
}

#[test]
fn two_concurrent_finishes_with_one_grant_store_exactly_one_credential() {
    let env = Env::new();
    let pk = Arc::new(env.passkeys());
    for round in 1..=5 {
        // The grant allows an existing passkey, so only the grant's single use decides the race.
        let token = grant(&pk, "alice", 600, true).expose().to_string();
        // Two browsers each start a ceremony with the same, still unused grant.
        let responses: Vec<String> = (0..2)
            .map(|_| authenticator().register(&pk.begin_enrollment("alice", Some(&token)).unwrap()))
            .collect();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = responses
            .into_iter()
            .map(|response| {
                let (pk, token, barrier) = (pk.clone(), token.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    pk.finish_enrollment("alice", Some(&token), response.as_bytes())
                })
            })
            .collect();
        let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let won = outcomes.iter().filter(|o| o.is_ok()).count();
        assert_eq!(won, 1, "round {round}: {outcomes:?}");
        for o in outcomes.into_iter().filter(|o| o.is_err()) {
            assert_eq!(refusal(o), Refusal::GrantUsed, "round {round}");
        }
        assert_eq!(env.credentials(), round, "one grant, one credential");
    }
}
