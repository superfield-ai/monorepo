//! The operator authentication path issues first-enrollment passkey grants: only a verified human operator with
//! the enrollment scope, holding an approval bound to that one subject, gets a grant, against real Postgres.

use melt_auth::passkey::{apply, PasskeyConfig, Passkeys, Refusal};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::token::TokenKind;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runbook::auth::{
    enrollment_target, issue_enrollment_grant, ApprovalIssueRequest, EnrollmentGrantError,
    EnrollmentGrantRequest, OperatorAuthority, ENROLLMENT_SCOPE,
};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::Arc;

const NOW: u64 = 1_800_000_000;
const SEED: [u8; 32] = [9u8; 32];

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

fn passkeys(pg: &Scope) -> Passkeys {
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    apply(
        &mut Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app")))
            .unwrap(),
    )
    .unwrap();
    apply_audit(
        &mut Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_audit")))
            .unwrap(),
    )
    .unwrap();
    let audit = AuditLog::new(
        Pool::new(
            opts(pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
            2,
        ),
        Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
    );
    Passkeys::new(
        Pool::new(
            opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            4,
        ),
        Arc::new(audit),
        LoginGuard::with_defaults(),
        &PasskeyConfig {
            rp_id: "example.test".into(),
            origin: "https://app.example.test".into(),
        },
    )
    .unwrap()
    .with_clock(|| NOW)
}

fn proof(auth: &OperatorAuthority, kind: TokenKind, scopes: &[&str], subject: &str) -> String {
    auth.issue_approval(&ApprovalIssueRequest {
        approval_id: "enroll-1".into(),
        sub: "operator-1".into(),
        kind,
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        iat: NOW,
        token_exp: NOW + 600,
        approval_exp: NOW + 300,
        target: enrollment_target(subject, "prod"),
        task_id: None,
        on_behalf_of: None,
        twin: None,
    })
    .unwrap()
}

fn request(subject: &str) -> EnrollmentGrantRequest<'_> {
    EnrollmentGrantRequest {
        subject,
        env: "prod",
        ttl_secs: 600,
        allow_existing: false,
    }
}

fn auth_reason(r: Result<impl std::fmt::Debug, EnrollmentGrantError>) -> String {
    match r {
        Err(EnrollmentGrantError::Auth(refusal)) => refusal.reason,
        other => panic!("expected an operator refusal, got {other:?}"),
    }
}

#[test]
fn a_verified_operator_issues_a_grant_that_starts_an_enrollment() {
    let pg = shared().scope();
    let pk = passkeys(&pg);
    let auth = OperatorAuthority::from_seed("k1", &SEED);
    let p = proof(&auth, TokenKind::User, &[ENROLLMENT_SCOPE], "alice");
    let grant =
        issue_enrollment_grant(&auth.verifier(), Some(&p), NOW, &pk, &request("alice")).unwrap();
    assert_eq!(grant.subject(), "alice");
    assert_eq!(grant.expires_at(), NOW + 600);
    // The grant is real: it starts an enrollment for alice and for no one else.
    pk.begin_enrollment("alice", Some(grant.expose())).unwrap();
    match pk.begin_enrollment("bob", Some(grant.expose())) {
        Err(melt_auth::passkey::PasskeyError::Refused(r)) => {
            assert_eq!(r, Refusal::GrantForAnotherUser)
        }
        other => panic!("{other:?}"),
    }
    // The issuer is the verified operator, not a name the caller chose.
    let issued_by = Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
        .unwrap()
        .query("select issued_by from passkey_enrollment_grants", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(issued_by.as_deref(), Some("operator-1"));
}

#[test]
fn no_grant_without_a_valid_human_operator_proof_for_that_subject_and_scope() {
    let pg = shared().scope();
    let pk = passkeys(&pg);
    let auth = OperatorAuthority::from_seed("k1", &SEED);
    let verifier = auth.verifier();

    assert_eq!(
        auth_reason(issue_enrollment_grant(
            &verifier,
            None,
            NOW,
            &pk,
            &request("alice")
        )),
        "missing operator approval proof"
    );
    let agent = proof(&auth, TokenKind::Agent, &[ENROLLMENT_SCOPE], "alice");
    assert!(auth_reason(issue_enrollment_grant(
        &verifier,
        Some(&agent),
        NOW,
        &pk,
        &request("alice")
    ))
    .contains("delegated or agent proof refused"));
    // An approval bound to bob does not issue a grant for alice.
    let for_bob = proof(&auth, TokenKind::User, &[ENROLLMENT_SCOPE], "bob");
    assert!(auth_reason(issue_enrollment_grant(
        &verifier,
        Some(&for_bob),
        NOW,
        &pk,
        &request("alice")
    ))
    .contains("foreign artifact approval"));
    let unscoped = proof(&auth, TokenKind::User, &["deploy"], "alice");
    assert!(auth_reason(issue_enrollment_grant(
        &verifier,
        Some(&unscoped),
        NOW,
        &pk,
        &request("alice")
    ))
    .contains(ENROLLMENT_SCOPE));
    let stranger = OperatorAuthority::from_seed("k1", &[3u8; 32]);
    let forged = proof(&stranger, TokenKind::User, &[ENROLLMENT_SCOPE], "alice");
    assert!(issue_enrollment_grant(&verifier, Some(&forged), NOW, &pk, &request("alice")).is_err());
    let expired = proof(&auth, TokenKind::User, &[ENROLLMENT_SCOPE], "alice");
    assert_eq!(
        auth_reason(issue_enrollment_grant(
            &verifier,
            Some(&expired),
            NOW + 400,
            &pk,
            &request("alice")
        )),
        "operator approval has expired"
    );

    let rows = Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
        .unwrap()
        .query("select count(*)::text from passkey_enrollment_grants", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(
        rows.as_deref(),
        Some("0"),
        "no refused request left a grant"
    );
}
