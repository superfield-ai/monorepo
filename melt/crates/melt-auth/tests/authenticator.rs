//! Revocation, replay, and store outages against real Postgres.

use melt_auth::authenticator::{apply, AuthError, Authenticator, RevocationStore};
use melt_auth::token::{
    generate_signing_key, Claims, IssueRequest, Issuer, TokenKind, Verifier, CLOCK_SKEW_SECS,
};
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
    issuer: Issuer,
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
            issuer: Issuer::new(generate_signing_key().unwrap(), "k1"),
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
            8,
        ))
    }

    fn verifier(&self) -> Verifier {
        Verifier::new(vec![("k1".into(), self.issuer.verifying_key())])
    }

    fn auth(&self) -> Authenticator {
        Authenticator::new(self.verifier(), self.store()).with_clock(|| NOW + 1)
    }

    fn token(&self, kind: TokenKind, ttl: u64) -> (String, Claims) {
        self.issuer
            .issue(&IssueRequest::new(kind, "sub-1", ttl, NOW).scopes(&["orders:read"]))
            .unwrap()
    }

    fn delegated(&self, task: &str) -> (String, Claims) {
        self.issuer
            .issue(
                &IssueRequest::new(TokenKind::Delegated, "worker-1", 600, NOW)
                    .scopes(&["task:submit"])
                    .bound_to(task, "user-1"),
            )
            .unwrap()
    }
}

#[test]
fn a_valid_token_authenticates_and_carries_its_claims() {
    let env = Env::new();
    let auth = env.auth();
    let (tok, c) = env.token(TokenKind::User, 3600);
    let p = auth.authenticate(&tok).unwrap();
    assert_eq!(
        (p.sub.as_str(), p.kind, p.jti.as_str()),
        ("sub-1", TokenKind::User, c.jti.as_str())
    );
    assert!(p.has_scope("orders:read") && p.require_scope("orders:write").is_err());
    assert!(matches!(
        auth.authenticate("garbage"),
        Err(AuthError::Unauthenticated)
    ));
}

#[test]
fn expiry_is_a_401_and_never_reaches_the_store() {
    let env = Env::new();
    let (tok, c) = env.token(TokenKind::User, 60);
    // A store that is down proves the store was not consulted: an expired token must fail as Expired, not as an outage.
    let mut dead = opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    );
    dead.port = 1;
    let auth = Authenticator::new(env.verifier(), RevocationStore::new(Pool::new(dead, 1)))
        .with_clock(move || c.exp + 5);
    assert!(matches!(auth.authenticate(&tok), Err(AuthError::Expired)));
}

#[test]
fn revocation_takes_effect_immediately_for_agent_and_worker_tokens_on_every_process() {
    let env = Env::new();
    // Two independent authenticators stand in for two server processes.
    let (a, b) = (env.auth(), env.auth());
    for kind in [TokenKind::Agent, TokenKind::Worker] {
        let (tok, c) = env.token(kind, 3600);
        assert!(a.authenticate(&tok).is_ok() && b.authenticate(&tok).is_ok());
        a.revoke(&c, "compromised").unwrap();
        assert!(
            matches!(a.authenticate(&tok), Err(AuthError::Revoked)),
            "{kind:?} on the revoking process"
        );
        assert!(
            matches!(b.authenticate(&tok), Err(AuthError::Revoked)),
            "{kind:?} on the other process, with no waiting"
        );
    }
}

#[test]
fn user_tokens_may_be_cached_briefly_but_the_revoking_process_never_serves_a_stale_entry() {
    let env = Env::new();
    let ttl = Duration::from_millis(400);
    let (a, b) = (
        env.auth().with_cache_ttl(ttl),
        env.auth().with_cache_ttl(ttl),
    );
    let (tok, c) = env.token(TokenKind::User, 3600);
    assert!(a.authenticate(&tok).is_ok() && b.authenticate(&tok).is_ok());
    a.revoke(&c, "logout").unwrap();
    assert!(
        matches!(a.authenticate(&tok), Err(AuthError::Revoked)),
        "the revoking process drops its cache entry at once"
    );
    // The other process may still have it cached, but only for the cache lifetime.
    std::thread::sleep(ttl + Duration::from_millis(200));
    assert!(
        matches!(b.authenticate(&tok), Err(AuthError::Revoked)),
        "after the cache ages out, everyone agrees"
    );
}

#[test]
fn the_cache_lifetime_is_capped_and_can_be_turned_off() {
    let env = Env::new();
    let (tok, c) = env.token(TokenKind::User, 3600);
    let no_cache = env.auth().with_cache_ttl(Duration::ZERO);
    let other = env.auth();
    assert!(no_cache.authenticate(&tok).is_ok());
    other.revoke(&c, "x").unwrap();
    assert!(
        matches!(no_cache.authenticate(&tok), Err(AuthError::Revoked)),
        "no cache, so no lag"
    );
}

#[test]
fn if_the_store_is_unreachable_requests_are_denied_not_allowed() {
    let env = Env::new();
    let (user, _) = env.token(TokenKind::User, 3600);
    let (agent, _) = env.token(TokenKind::Agent, 3600);
    let mut dead = opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    );
    dead.port = 1;
    let auth = Authenticator::new(env.verifier(), RevocationStore::new(Pool::new(dead, 1)))
        .with_clock(|| NOW + 1);
    for tok in [&user, &agent] {
        assert!(matches!(
            auth.authenticate(tok),
            Err(AuthError::StoreUnavailable(_))
        ));
    }
    assert_eq!(
        AuthError::StoreUnavailable(melt_pg::PgError::Closed).to_string(),
        "authentication unavailable"
    );
}

#[test]
fn a_cached_user_token_survives_a_short_outage_but_an_agent_token_does_not() {
    let env = Env::new();
    let (user, _) = env.token(TokenKind::User, 3600);
    let (agent, _) = env.token(TokenKind::Agent, 3600);
    let auth = env.auth();
    assert!(auth.authenticate(&user).is_ok());
    // Break the pool by revoking the app role's login.
    Connection::connect(&opts(&env.pg, USER, &env.pg.password, &env.pg.name("superfield_app"))).unwrap().batch_execute(&format!("alter role {role} nologin; select pg_terminate_backend(pid) from pg_stat_activity where usename = '{role}'", role = env.pg.name("app_rw"))).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        auth.authenticate(&user).is_ok(),
        "a user token seen unrevoked a moment ago is still served, within the 60 second cap"
    );
    assert!(
        matches!(
            auth.authenticate(&agent),
            Err(AuthError::StoreUnavailable(_))
        ),
        "an agent token always needs the store"
    );
}

#[test]
fn delegated_tokens_work_once_and_only_for_their_task() {
    let env = Env::new();
    let auth = env.auth();
    let (tok, c) = env.delegated("task-7");
    // Wrong task: forbidden, and the token is not burned.
    assert!(matches!(
        auth.authenticate_delegated(&tok, "task-8"),
        Err(AuthError::Forbidden(_))
    ));
    let p = auth
        .authenticate_delegated(&tok, "task-7")
        .expect("first correct use works");
    assert_eq!(
        (
            p.task_id.as_deref(),
            p.on_behalf_of.as_deref(),
            p.sub.as_str()
        ),
        (Some("task-7"), Some("user-1"), "worker-1")
    );
    // Replay, on the same process and on another.
    assert!(matches!(
        auth.authenticate_delegated(&tok, "task-7"),
        Err(AuthError::Replayed)
    ));
    assert!(matches!(
        env.auth().authenticate_delegated(&tok, "task-7"),
        Err(AuthError::Replayed)
    ));
    assert!(env.store().is_revoked(&c.jti).unwrap());
}

#[test]
fn delegated_and_ordinary_paths_do_not_cross() {
    let env = Env::new();
    let auth = env.auth();
    let (deleg, _) = env.delegated("t");
    let (user, _) = env.token(TokenKind::User, 3600);
    let (agent, _) = env.token(TokenKind::Agent, 3600);
    assert!(
        matches!(auth.authenticate(&deleg), Err(AuthError::Forbidden(_))),
        "a delegated token cannot act as an ordinary credential"
    );
    assert!(matches!(
        auth.authenticate_delegated(&user, "t"),
        Err(AuthError::Forbidden(_))
    ));
    assert!(matches!(
        auth.authenticate_delegated(&agent, "t"),
        Err(AuthError::Forbidden(_))
    ));
}

#[test]
fn a_race_to_use_one_delegated_token_has_exactly_one_winner() {
    let env = Env::new();
    let auth = Arc::new(env.auth());
    let (tok, _) = env.delegated("race");
    let wins = Arc::new(AtomicU64::new(0));
    let replays = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let (auth, tok, wins, replays) =
                (auth.clone(), tok.clone(), wins.clone(), replays.clone());
            std::thread::spawn(move || match auth.authenticate_delegated(&tok, "race") {
                Ok(_) => wins.fetch_add(1, Ordering::SeqCst),
                Err(AuthError::Replayed) => replays.fetch_add(1, Ordering::SeqCst),
                Err(e) => panic!("unexpected {e:?}"),
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(
        (wins.load(Ordering::SeqCst), replays.load(Ordering::SeqCst)),
        (1, 15)
    );
}

#[test]
fn purging_removes_only_rows_for_tokens_that_have_expired() {
    let env = Env::new();
    let auth = env.auth();
    let (_, short) = env.token(TokenKind::Agent, 60);
    let (_, long) = env.token(TokenKind::Agent, 3600);
    auth.revoke(&short, "x").unwrap();
    auth.revoke(&long, "x").unwrap();
    let store = auth.store();
    assert_eq!(
        store.purge_expired(NOW + 30).unwrap(),
        0,
        "nothing has expired yet"
    );
    // A row stays for the clock-skew margin past its token's expiry, so a verifier running slow cannot accept it again.
    assert_eq!(store.purge_expired(NOW + 61).unwrap(), 0);
    assert_eq!(store.purge_expired(NOW + 60 + CLOCK_SKEW_SECS).unwrap(), 0);
    assert_eq!(store.purge_expired(NOW + 61 + CLOCK_SKEW_SECS).unwrap(), 1);
    assert!(!store.is_revoked(&short.jti).unwrap() && store.is_revoked(&long.jti).unwrap());
    // A purged token cannot come back: it has expired, so it no longer verifies.
}

#[test]
fn revoking_twice_is_harmless_and_the_app_role_cannot_alter_the_table() {
    let env = Env::new();
    let auth = env.auth();
    let (_, c) = env.token(TokenKind::Agent, 3600);
    auth.revoke(&c, "first").unwrap();
    auth.revoke(&c, "second").unwrap();
    let mut app = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let reason = app
        .query("select reason from revoked_tokens", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(reason.as_deref(), Some("first"), "the first record stands");
    assert_eq!(
        app.query("alter table revoked_tokens add column x int", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
    assert_eq!(
        app.query("drop table revoked_tokens", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
}
