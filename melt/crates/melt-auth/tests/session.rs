//! Browser sessions against real Postgres: issue, verify, the lifetime cap, revoke, and store outages.

use melt_auth::authenticator::{apply, AuthError, RevocationStore};
use melt_auth::session::{
    is_restricted, RestrictedAction, SessionCheck, SessionError, Sessions, DEFAULT_COOKIE_NAME,
    SESSION_MAX_TTL_SECS,
};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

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
    key: p256::ecdsa::SigningKey,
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
            key: generate_signing_key().unwrap(),
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }

    fn store(&self) -> RevocationStore {
        RevocationStore::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        ))
    }

    fn issuer(&self) -> Issuer {
        Issuer::new(self.key.clone(), "k1")
    }

    fn verifier(&self) -> Verifier {
        Verifier::new(vec![("k1".into(), *self.key.verifying_key())])
    }

    fn sessions_with(&self, store: RevocationStore, ttl: u64) -> Sessions {
        let clock = self.clock.clone();
        Sessions::new(self.issuer(), self.verifier(), store, ttl)
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn sessions(&self) -> Sessions {
        self.sessions_with(self.store(), 900)
    }
}

#[test]
fn an_issued_session_verifies_with_its_subject_and_scopes() {
    let env = Env::new();
    let s = env.sessions();
    let session = s.issue("alice", &["orders:read"]).unwrap();
    assert_eq!(session.claims.kind, TokenKind::User);
    assert_eq!(session.max_age_secs, 900);
    let claims = s.authenticate(&session.token).unwrap();
    assert_eq!(claims.sub, "alice");
    assert_eq!(claims.scopes, vec!["orders:read".to_string()]);
    assert_eq!(s.cookie_name(), DEFAULT_COOKIE_NAME);
}

#[test]
fn the_cookie_is_hardened_and_lives_no_longer_than_the_token() {
    let env = Env::new();
    let s = env.sessions();
    let session = s.issue("alice", &[]).unwrap();
    let header = s.set_cookie_header(&session);
    for part in [
        "HttpOnly",
        "Secure",
        "SameSite=Strict",
        "Path=/",
        "Max-Age=900",
    ] {
        assert!(header.contains(part), "{header} lacks {part}");
    }
    assert!(header.starts_with(&format!("{DEFAULT_COOKIE_NAME}={}", session.token)));
    let clear = s.clear_cookie_header();
    assert!(clear.contains("Max-Age=0") && clear.contains("HttpOnly"));
}

#[test]
fn the_lifetime_is_capped_at_one_hour() {
    let env = Env::new();
    assert!(matches!(
        Sessions::new(
            env.issuer(),
            env.verifier(),
            env.store(),
            SESSION_MAX_TTL_SECS + 1
        ),
        Err(SessionError::Config(_))
    ));
    assert!(matches!(
        Sessions::new(env.issuer(), env.verifier(), env.store(), 0),
        Err(SessionError::Config(_))
    ));
    let s = env.sessions_with(env.store(), SESSION_MAX_TTL_SECS);
    let session = s.issue("alice", &[]).unwrap();
    assert_eq!(
        session.claims.exp - session.claims.iat,
        SESSION_MAX_TTL_SECS
    );
    assert!(session.max_age_secs <= SESSION_MAX_TTL_SECS);
}

#[test]
fn a_session_expires_at_its_lifetime() {
    let env = Env::new();
    let s = env.sessions();
    let session = s.issue("alice", &[]).unwrap();
    env.clock.store(NOW + 900 + 31, Ordering::SeqCst);
    assert!(matches!(
        s.authenticate(&session.token),
        Err(AuthError::Expired)
    ));
}

#[test]
fn a_revoked_session_is_refused_on_the_next_request() {
    let env = Env::new();
    let s = env.sessions();
    let session = s.issue("alice", &[]).unwrap();
    let claims = s.authenticate(&session.token).unwrap();
    s.revoke(&claims).unwrap();
    assert!(matches!(
        s.authenticate(&session.token),
        Err(AuthError::Revoked)
    ));
    // Another process sharing the store sees it at once: the session never trusts a cache.
    let other = env.sessions();
    assert!(matches!(
        other.authenticate(&session.token),
        Err(AuthError::Revoked)
    ));
}

#[test]
fn only_a_user_token_is_a_session() {
    let env = Env::new();
    let s = env.sessions();
    let (agent, _) = env
        .issuer()
        .issue(&IssueRequest::new(TokenKind::Agent, "bot", 900, NOW))
        .unwrap();
    assert!(matches!(
        s.authenticate(&agent),
        Err(AuthError::Unauthenticated)
    ));
}

#[test]
fn a_token_signed_by_another_key_is_refused() {
    let env = Env::new();
    let s = env.sessions();
    let stranger = Issuer::new(generate_signing_key().unwrap(), "k1");
    let (token, _) = stranger
        .issue(&IssueRequest::new(TokenKind::User, "alice", 900, NOW))
        .unwrap();
    assert!(matches!(
        s.authenticate(&token),
        Err(AuthError::Unauthenticated)
    ));
}

#[test]
fn an_unreachable_revocation_store_denies_the_session() {
    let env = Env::new();
    // Port 1 on loopback refuses every connection.
    let down = RevocationStore::new(Pool::new(
        ConnectOptions {
            host: "127.0.0.1".into(),
            port: 1,
            user: "nobody".into(),
            password: Redacted::new("pw".into()),
            database: "none".into(),
            timeout: Some(Duration::from_secs(2)),
            statement_timeout: None,
        },
        1,
    ));
    let s = env.sessions_with(down, 900);
    let session = s.issue("alice", &[]).unwrap();
    assert!(matches!(
        s.authenticate(&session.token),
        Err(AuthError::StoreUnavailable(_))
    ));
    assert!(s.revoke(&session.claims).is_err());
}

#[test]
fn a_restricted_session_may_read_its_identity_and_sign_out_and_nothing_ordinary() {
    let env = Env::new();
    let s = env.sessions();
    let restricted = s.issue_restricted("alice").unwrap();
    // Every ordinary route refuses it.
    assert!(matches!(
        s.authenticate(&restricted.token),
        Err(AuthError::Unauthenticated)
    ));
    // Each named action accepts it, with its own subject.
    for action in [
        RestrictedAction::RotatePassword,
        RestrictedAction::RegisterPasskey,
        RestrictedAction::ReadOwnIdentity,
        RestrictedAction::SignOut,
    ] {
        let claims = s.authenticate_for(&restricted.token, action).unwrap();
        assert_eq!(claims.sub, "alice", "{action:?}");
        assert!(is_restricted(&claims), "{action:?}");
    }
    // Signing out under SignOut ends it for every action.
    let claims = s
        .authenticate_for(&restricted.token, RestrictedAction::SignOut)
        .unwrap();
    s.revoke(&claims).unwrap();
    assert!(matches!(
        s.authenticate_for(&restricted.token, RestrictedAction::ReadOwnIdentity),
        Err(AuthError::Revoked)
    ));
}

#[test]
fn check_tells_a_restricted_session_from_a_full_one_in_one_lookup_and_refuses_the_rest() {
    let env = Env::new();
    let s = env.sessions();
    let full = s.issue("alice", &["orders:read"]).unwrap();
    let restricted = s.issue_restricted("bob").unwrap();
    match s.check(&full.token).unwrap() {
        SessionCheck::Full(c) => assert_eq!(c.sub, "alice"),
        other => panic!("{other:?}"),
    }
    match s.check(&restricted.token).unwrap() {
        SessionCheck::Restricted(c) => assert_eq!(c.sub, "bob"),
        other => panic!("{other:?}"),
    }
    // A revoked restricted session is refused, not reported as restricted: check reads revocation like authenticate.
    s.revoke(&restricted.claims).unwrap();
    assert!(matches!(
        s.check(&restricted.token),
        Err(AuthError::Revoked)
    ));
    assert!(s.check("not.a.token").is_err());
}
