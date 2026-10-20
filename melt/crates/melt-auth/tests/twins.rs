//! Twin credentials against real Postgres: isolation from production, from other twins, and teardown.

use melt_auth::authenticator::{
    apply as apply_auth, AuthError, Authenticator, Environment, Principal, RevocationStore,
};
use melt_auth::token::{
    generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier, CLOCK_SKEW_SECS,
};
use melt_auth::twins::{apply as apply_twins, TwinError, TwinTokens, SCOPE_ISSUE};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::Arc;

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
    issuer: Arc<Issuer>,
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
        let mut app =
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap();
        apply_auth(&mut app).unwrap();
        apply_twins(&mut app).unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            issuer: Arc::new(Issuer::new(generate_signing_key().unwrap(), "k1")),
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
            6,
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

    fn twins(&self) -> TwinTokens {
        TwinTokens::new(self.pool(), self.audit(), self.issuer.clone()).with_clock(|| NOW + 1)
    }

    fn auth(&self, env: Environment) -> Authenticator {
        Authenticator::new(
            Verifier::new(vec![("k1".into(), self.issuer.verifying_key())]),
            RevocationStore::new(self.pool()),
        )
        .with_clock(|| NOW + 1)
        .with_environment(env)
    }

    fn person(&self, kind: TokenKind, scopes: &[&str]) -> Principal {
        let (tok, _) = self
            .issuer
            .issue(&IssueRequest::new(kind, "requester", 3600, NOW).scopes(scopes))
            .unwrap();
        self.auth(Environment::Production)
            .authenticate(&tok)
            .unwrap()
    }
}

#[test]
fn a_twin_credential_works_in_its_twin_and_nowhere_else() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    let (tok, claims) = env
        .twins()
        .issue(
            &alice,
            "twin-1",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800,
        )
        .unwrap();
    assert_eq!(claims.twin.as_deref(), Some("twin-1"));

    let in_twin = env.auth(Environment::Twin("twin-1".into()));
    let p = in_twin.authenticate(&tok).expect("works in its own twin");
    assert_eq!(p.twin.as_deref(), Some("twin-1"));

    let production = env.auth(Environment::Production);
    assert!(
        matches!(production.authenticate(&tok), Err(AuthError::Forbidden(_))),
        "useless against production"
    );
    let other = env.auth(Environment::Twin("twin-2".into()));
    assert!(
        matches!(other.authenticate(&tok), Err(AuthError::Forbidden(_))),
        "useless in another twin"
    );
}

#[test]
fn a_production_credential_is_useless_inside_a_twin() {
    let env = Env::new();
    let (prod_tok, _) = env
        .issuer
        .issue(&IssueRequest::new(TokenKind::Agent, "bot", 3600, NOW).scopes(&["sim:run"]))
        .unwrap();
    assert!(env
        .auth(Environment::Production)
        .authenticate(&prod_tok)
        .is_ok());
    assert!(matches!(
        env.auth(Environment::Twin("twin-1".into()))
            .authenticate(&prod_tok),
        Err(AuthError::Forbidden(_))
    ));
}

#[test]
fn a_wrong_environment_never_consumes_a_delegated_token() {
    let env = Env::new();
    // A delegated token minted inside a twin, presented to production first: refused without being burned.
    let (tok, claims) = env
        .issuer
        .issue(
            &IssueRequest::new(TokenKind::Delegated, "w", 600, NOW)
                .scopes(&["task:submit"])
                .bound_to("t1", "u1")
                .in_twin("twin-1"),
        )
        .unwrap();
    let production = env.auth(Environment::Production);
    assert!(matches!(
        production.authenticate_delegated(&tok, "t1"),
        Err(AuthError::Forbidden(_))
    ));
    assert!(
        !RevocationStore::new(env.pool())
            .is_revoked(&claims.jti)
            .unwrap(),
        "the refusal did not use the token up"
    );
    assert!(
        env.auth(Environment::Twin("twin-1".into()))
            .authenticate_delegated(&tok, "t1")
            .is_ok(),
        "it still works where it belongs"
    );
}

#[test]
fn twin_credentials_last_at_most_an_hour() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE]);
    assert!(env
        .twins()
        .issue(&alice, "t", TokenKind::User, "requester", &[], 3600)
        .is_ok());
    assert!(matches!(
        env.twins()
            .issue(&alice, "t", TokenKind::User, "requester", &[], 3601),
        Err(TwinError::Token(_))
    ));
}

#[test]
fn teardown_revokes_every_credential_for_that_twin_and_only_that_twin() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    let twins = env.twins();
    let t1: Vec<_> = (0..3)
        .map(|_| {
            twins
                .issue(
                    &alice,
                    "twin-1",
                    TokenKind::User,
                    "requester",
                    &["sim:run"],
                    1800,
                )
                .unwrap()
        })
        .collect();
    let (survivor, _) = twins
        .issue(
            &alice,
            "twin-2",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800,
        )
        .unwrap();
    let a1 = env.auth(Environment::Twin("twin-1".into()));
    let a2 = env.auth(Environment::Twin("twin-2".into()));
    assert!(t1.iter().all(|(t, _)| a1.authenticate(t).is_ok()));

    assert_eq!(twins.teardown(&alice, "twin-1").unwrap(), 3);
    for (t, _) in &t1 {
        assert!(
            matches!(a1.authenticate(t), Err(AuthError::Revoked)),
            "revoked the moment the twin is gone"
        );
    }
    assert!(
        a2.authenticate(&survivor).is_ok(),
        "the other twin is untouched"
    );
    assert_eq!(
        twins.teardown(&alice, "twin-1").unwrap(),
        0,
        "tearing down twice is harmless"
    );
}

#[test]
fn only_a_person_or_an_agent_with_the_scope_may_manage_twins_and_never_beyond_their_own_scopes() {
    let env = Env::new();
    let twins = env.twins();
    let plain = env.person(TokenKind::User, &["sim:run"]);
    assert!(
        matches!(
            twins.issue(&plain, "t", TokenKind::Agent, "b", &[], 60),
            Err(TwinError::Forbidden(_))
        ),
        "no twin scope"
    );
    {
        let p = env.person(TokenKind::Worker, &[SCOPE_ISSUE, "sim:run"]);
        assert!(
            matches!(
                twins.issue(&p, "t", TokenKind::Agent, "b", &[], 60),
                Err(TwinError::Forbidden(_))
            ),
            "a worker"
        );
        assert!(matches!(
            twins.teardown(&p, "t"),
            Err(TwinError::Forbidden(_))
        ));
    }
    let agent = env.person(TokenKind::Agent, &[SCOPE_ISSUE, "sim:run"]);
    assert!(matches!(
        twins.issue(&agent, "t", TokenKind::User, "requester", &[], 60),
        Err(TwinError::Forbidden(_))
    ));
    assert!(matches!(
        twins.issue(&agent, "t", TokenKind::Agent, "another-agent", &[], 60),
        Err(TwinError::Forbidden(_))
    ));
    assert!(
        twins
            .issue(&agent, "t", TokenKind::Agent, "requester", &["sim:run"], 60)
            .is_ok(),
        "an agent may request its own simulation twin"
    );
    let limited = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    assert!(
        matches!(
            twins.issue(
                &limited,
                "t",
                TokenKind::User,
                "requester",
                &["admin:*"],
                60
            ),
            Err(TwinError::Forbidden(_))
        ),
        "no scope escalation through a twin"
    );
    assert!(
        matches!(
            twins.issue(&limited, "t", TokenKind::Delegated, "b", &[], 60),
            Err(TwinError::Invalid(_))
        ),
        "delegated tokens are per task"
    );
    assert!(matches!(
        twins.issue(&limited, "bad id", TokenKind::User, "requester", &[], 60),
        Err(TwinError::Token(_))
    ));
}

#[test]
fn a_twin_credential_cannot_mint_more_twin_credentials() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    let (tok, _) = env
        .twins()
        .issue(
            &alice,
            "twin-1",
            TokenKind::User,
            "requester",
            &[SCOPE_ISSUE, "sim:run"],
            600,
        )
        .unwrap();
    let inside = env
        .auth(Environment::Twin("twin-1".into()))
        .authenticate(&tok)
        .unwrap();
    assert!(
        matches!(
            env.twins().issue(
                &inside,
                "twin-9",
                TokenKind::User,
                "requester",
                &["sim:run"],
                60
            ),
            Err(TwinError::Forbidden(_))
        ),
        "a sandbox cannot spawn sandboxes"
    );
}

#[test]
fn twin_management_is_audited_first_and_refused_when_the_audit_store_is_down() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    env.twins()
        .issue(
            &alice,
            "twin-1",
            TokenKind::User,
            "requester",
            &["sim:run"],
            60,
        )
        .unwrap();
    env.twins().teardown(&alice, "twin-1").unwrap();
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let actions: Vec<String> = c
        .query("select action from audit_log order by id", &[])
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    assert_eq!(actions, ["twin.issue", "twin.teardown"]);

    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let blind = TwinTokens::new(
        env.pool(),
        Arc::new(AuditLog::new(
            Pool::new(dead, 1),
            Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
        )),
        env.issuer.clone(),
    )
    .with_clock(|| NOW + 1);
    assert!(matches!(
        blind.issue(&alice, "twin-2", TokenKind::User, "requester", &[], 60),
        Err(TwinError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.teardown(&alice, "twin-2"),
        Err(TwinError::AuditUnavailable(_))
    ));
    let n = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
    .query(
        "select count(*)::text from twin_tokens where twin_id = 'twin-2'",
        &[],
    )
    .unwrap()
    .rows[0][0]
        .clone();
    assert_eq!(n.as_deref(), Some("0"), "nothing was minted");
}

#[test]
fn a_torn_down_twin_is_on_record_and_nothing_more_is_minted_for_it() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    let twins = env.twins();
    twins
        .issue(
            &alice,
            "twin-9",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800,
        )
        .unwrap();
    assert_eq!(twins.teardown(&alice, "twin-9").unwrap(), 1);
    // Tearing down again is harmless and revokes nothing new.
    assert_eq!(twins.teardown(&alice, "twin-9").unwrap(), 0);

    assert!(matches!(
        twins.issue(
            &alice,
            "twin-9",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800
        ),
        Err(TwinError::Forbidden(_))
    ));
    // Other twins are unaffected.
    assert!(twins
        .issue(
            &alice,
            "twin-10",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800
        )
        .is_ok());
    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let rows = admin
        .query("select twin_id, torn_down_by from twin_teardowns", &[])
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![
            Some("twin-9".to_string()),
            Some("requester".to_string())
        ]]
    );
}

#[test]
fn twin_token_rows_are_purged_only_after_the_skew_margin() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE]);
    let twins = env.twins();
    let (_, claims) = twins
        .issue(&alice, "twin-p", TokenKind::User, "requester", &[], 600)
        .unwrap();
    assert_eq!(twins.purge_expired(claims.exp).unwrap(), 0);
    assert_eq!(
        twins.purge_expired(claims.exp + CLOCK_SKEW_SECS).unwrap(),
        0
    );
    assert_eq!(
        twins
            .purge_expired(claims.exp + CLOCK_SKEW_SECS + 1)
            .unwrap(),
        1
    );
}

#[test]
fn a_user_twin_token_seen_in_the_wrong_environment_is_refused_every_time() {
    let env = Env::new();
    let alice = env.person(TokenKind::User, &[SCOPE_ISSUE, "sim:run"]);
    let (tok, claims) = env
        .twins()
        .issue(
            &alice,
            "twin-1",
            TokenKind::User,
            "requester",
            &["sim:run"],
            1800,
        )
        .unwrap();
    let production = env.auth(Environment::Production);
    for _ in 0..3 {
        assert!(matches!(
            production.authenticate(&tok),
            Err(AuthError::Forbidden(_))
        ));
    }
    // Revoking it changes nothing for production: still refused as forbidden, never as accepted from a cache.
    RevocationStore::new(env.pool())
        .revoke(&claims.jti, claims.exp, "test")
        .unwrap();
    assert!(matches!(
        production.authenticate(&tok),
        Err(AuthError::Forbidden(_)) | Err(AuthError::Revoked)
    ));
}
