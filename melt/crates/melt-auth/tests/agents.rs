//! The agent registry against real Postgres: human-only management, no self-escalation, revoke on change.

use melt_auth::agents::{
    apply as apply_agents, AgentError, AgentRegistry, SCOPE_ISSUE, SCOPE_WRITE,
};
use melt_auth::authenticator::{
    apply as apply_auth, AuthError, Authenticator, Principal, RevocationStore,
};
use melt_auth::token::{
    generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier, CLOCK_SKEW_SECS,
};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::sync::Arc;
use std::sync::Barrier;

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
        apply_agents(&mut app).unwrap();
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

    fn app_pool(&self) -> Pool {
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
            Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
        ))
    }

    fn registry_with(&self, audit: Arc<AuditLog>) -> AgentRegistry {
        AgentRegistry::new(
            self.app_pool(),
            RevocationStore::new(self.app_pool()),
            audit,
            self.issuer.clone(),
        )
        .with_clock(|| NOW + 1)
    }

    fn registry(&self) -> AgentRegistry {
        self.registry_with(self.audit())
    }

    fn authenticator(&self) -> Authenticator {
        Authenticator::new(
            Verifier::new(vec![("k1".into(), self.issuer.verifying_key())]),
            RevocationStore::new(self.app_pool()),
        )
        .with_clock(|| NOW + 1)
    }

    fn principal(&self, kind: TokenKind, sub: &str, scopes: &[&str]) -> Principal {
        let (tok, _) = self
            .issuer
            .issue(&IssueRequest::new(kind, sub, 3600, NOW).scopes(scopes))
            .unwrap();
        self.authenticator().authenticate(&tok).unwrap()
    }

    fn admin_human(&self) -> Principal {
        self.principal(
            TokenKind::User,
            "alice",
            &[
                SCOPE_WRITE,
                SCOPE_ISSUE,
                "orders:read",
                "orders:write",
                "reports:read",
            ],
        )
    }

    fn audit_actions(&self) -> Vec<String> {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap();
        c.query(
            "select action || ':' || actor_id from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect()
    }
}

#[test]
fn a_human_registers_an_agent_and_it_is_recorded_and_audited() {
    let env = Env::new();
    let reg = env.registry();
    let alice = env.admin_human();
    let id = reg
        .register(&alice, "report-bot", &["reports:read"])
        .unwrap();
    let agent = reg.get(&id).unwrap().unwrap();
    assert_eq!(
        (
            agent.name.as_str(),
            agent.scopes.as_slice(),
            agent.active,
            agent.created_by.as_str()
        ),
        (
            "report-bot",
            &["reports:read".to_string()][..],
            true,
            "alice"
        )
    );
    assert_eq!(env.audit_actions(), ["agent.register:alice".to_string()]);
    assert!(reg
        .get("00000000-0000-0000-0000-000000000009")
        .unwrap()
        .is_none());
}

#[test]
fn issuing_raced_with_disable_cannot_leave_a_live_token() {
    let env = Env::new();
    let who = env.admin_human();
    let id = env
        .registry()
        .register(&who, "racing-agent", &["orders:read"])
        .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let (issued, disabled) = std::thread::scope(|scope| {
        let first = env.registry();
        let gate = barrier.clone();
        let issuer_who = who.clone();
        let issuer_id = id.clone();
        let issuer = scope.spawn(move || {
            gate.wait();
            first.issue_token(&issuer_who, &issuer_id, 3600)
        });
        let second = env.registry();
        let gate = barrier.clone();
        let disabler = scope.spawn(move || {
            gate.wait();
            second.disable(&who, &id)
        });
        (issuer.join().unwrap(), disabler.join().unwrap())
    });
    disabled.unwrap();
    match issued {
        Ok((token, _)) => assert!(matches!(
            env.authenticator().authenticate(&token),
            Err(AuthError::Revoked)
        )),
        Err(AgentError::Disabled) => {}
        Err(other) => panic!("unexpected issue result: {other:?}"),
    }
}

#[test]
fn agents_and_other_non_humans_cannot_manage_agents() {
    let env = Env::new();
    let reg = env.registry();
    let alice = env.admin_human();
    let id = reg.register(&alice, "bot", &["reports:read"]).unwrap();
    let mut twin = alice.clone();
    twin.twin = Some("sandbox".into());
    assert!(matches!(
        reg.register(&twin, "child", &["reports:read"]),
        Err(AgentError::Forbidden(_))
    ));
    assert!(matches!(
        reg.issue_token(&twin, &id, 60),
        Err(AgentError::Forbidden(_))
    ));
    // An agent that somehow holds the registry scopes still cannot use them.
    for kind in [TokenKind::Agent, TokenKind::Worker] {
        let p = env.principal(
            kind,
            "not-a-human",
            &[SCOPE_WRITE, SCOPE_ISSUE, "reports:read"],
        );
        assert!(
            matches!(
                reg.register(&p, "child", &["reports:read"]),
                Err(AgentError::Forbidden(_))
            ),
            "{kind:?} registering"
        );
        assert!(
            matches!(
                reg.update_scopes(&p, &id, &["reports:read", "orders:write"]),
                Err(AgentError::Forbidden(_))
            ),
            "{kind:?} widening itself"
        );
        assert!(
            matches!(
                reg.issue_token(&p, &id, 3600),
                Err(AgentError::Forbidden(_))
            ),
            "{kind:?} minting a token"
        );
        assert!(
            matches!(reg.disable(&p, &id), Err(AgentError::Forbidden(_))),
            "{kind:?} disabling"
        );
    }
    assert_eq!(
        env.audit_actions().len(),
        1,
        "refused attempts left no audit entries and changed nothing"
    );
}

#[test]
fn a_human_without_the_registry_scope_is_refused() {
    let env = Env::new();
    let reg = env.registry();
    let bob = env.principal(TokenKind::User, "bob", &["reports:read"]);
    assert!(matches!(
        reg.register(&bob, "bot", &["reports:read"]),
        Err(AgentError::Forbidden(_))
    ));
    let writer_only = env.principal(TokenKind::User, "carol", &[SCOPE_WRITE, "reports:read"]);
    let id = reg
        .register(&writer_only, "bot", &["reports:read"])
        .unwrap();
    assert!(
        matches!(
            reg.issue_token(&writer_only, &id, 3600),
            Err(AgentError::Forbidden(_))
        ),
        "write does not imply issue"
    );
}

#[test]
fn a_human_cannot_grant_scopes_they_do_not_hold() {
    let env = Env::new();
    let reg = env.registry();
    let limited = env.principal(
        TokenKind::User,
        "dave",
        &[SCOPE_WRITE, SCOPE_ISSUE, "reports:read"],
    );
    assert!(
        matches!(
            reg.register(&limited, "bot", &["reports:read", "admin:*"]),
            Err(AgentError::Forbidden(_))
        ),
        "registering an agent is not a way around a permission"
    );
    let id = reg.register(&limited, "bot", &["reports:read"]).unwrap();
    assert!(matches!(
        reg.update_scopes(&limited, &id, &["orders:write"]),
        Err(AgentError::Forbidden(_))
    ));
    // A wildcard holder can grant anything inside the wildcard.
    let orders_admin = env.principal(TokenKind::User, "erin", &[SCOPE_WRITE, "orders:*"]);
    assert!(reg
        .register(
            &orders_admin,
            "orders-bot",
            &["orders:read", "orders:write"]
        )
        .is_ok());
    assert!(matches!(
        reg.register(&orders_admin, "wide-bot", &["orders:read", "reports:read"]),
        Err(AgentError::Forbidden(_))
    ));
}

#[test]
fn invalid_names_and_scopes_are_refused() {
    let env = Env::new();
    let reg = env.registry();
    let alice = env.admin_human();
    for name in ["", &"x".repeat(129)] {
        assert!(
            matches!(
                reg.register(&alice, name, &["reports:read"]),
                Err(AgentError::Invalid(_))
            ),
            "{name:?}"
        );
    }
    for bad in ["has space", "", "semi;colon"] {
        assert!(
            matches!(
                reg.register(&alice, "bot", &[bad]),
                Err(AgentError::Invalid(_))
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn issued_tokens_carry_the_registered_scopes_are_capped_at_a_day_and_authenticate() {
    let env = Env::new();
    let reg = env.registry();
    let alice = env.admin_human();
    let id = reg
        .register(&alice, "bot", &["reports:read", "orders:read"])
        .unwrap();
    let (tok, claims) = reg.issue_token(&alice, &id, 24 * 3600).unwrap();
    assert_eq!(
        (claims.kind, claims.sub.as_str(), claims.scopes.clone()),
        (
            TokenKind::Agent,
            id.as_str(),
            vec!["reports:read".to_string(), "orders:read".to_string()]
        )
    );
    let p = env.authenticator().authenticate(&tok).unwrap();
    assert!(p.has_scope("reports:read") && !p.has_scope("orders:write"));
    assert!(
        matches!(
            reg.issue_token(&alice, &id, 24 * 3600 + 1),
            Err(AgentError::Token(_))
        ),
        "longer than a day is refused"
    );
    assert!(matches!(
        reg.issue_token(&alice, "00000000-0000-0000-0000-000000000009", 60),
        Err(AgentError::NotFound)
    ));
}

#[test]
fn every_agent_gets_its_own_credentials() {
    let env = Env::new();
    let reg = env.registry();
    let alice = env.admin_human();
    let a = reg.register(&alice, "a", &["reports:read"]).unwrap();
    let b = reg.register(&alice, "b", &["reports:read"]).unwrap();
    let (_, ca) = reg.issue_token(&alice, &a, 3600).unwrap();
    let (_, cb) = reg.issue_token(&alice, &b, 3600).unwrap();
    assert_ne!(
        (ca.sub.clone(), ca.jti.clone()),
        (cb.sub.clone(), cb.jti.clone())
    );
    // Revoking one agent's tokens leaves the other untouched.
    reg.disable(&alice, &a).unwrap();
    assert!(env
        .authenticator()
        .authenticate(
            &env.issuer
                .issue(&IssueRequest::new(TokenKind::Agent, &b, 60, NOW))
                .unwrap()
                .0
        )
        .is_ok());
    assert!(reg.revocations().is_revoked(&ca.jti).unwrap());
    assert!(!reg.revocations().is_revoked(&cb.jti).unwrap());
}

#[test]
fn changing_scopes_revokes_outstanding_tokens_and_a_reissue_carries_the_new_scopes() {
    let env = Env::new();
    let reg = env.registry();
    let auth = env.authenticator();
    let alice = env.admin_human();
    let id = reg.register(&alice, "bot", &["reports:read"]).unwrap();
    let (old_tok, _) = reg.issue_token(&alice, &id, 3600).unwrap();
    let (old_tok2, _) = reg.issue_token(&alice, &id, 3600).unwrap();
    assert!(auth.authenticate(&old_tok).is_ok());

    reg.update_scopes(&alice, &id, &["reports:read", "orders:read"])
        .unwrap();
    assert!(
        matches!(auth.authenticate(&old_tok), Err(AuthError::Revoked)),
        "the old token dies with the change, immediately"
    );
    assert!(
        matches!(auth.authenticate(&old_tok2), Err(AuthError::Revoked)),
        "every outstanding token, not just one"
    );

    let (new_tok, claims) = reg.issue_token(&alice, &id, 3600).unwrap();
    assert_eq!(claims.scopes, ["reports:read", "orders:read"]);
    let p = auth.authenticate(&new_tok).unwrap();
    assert!(p.has_scope("orders:read"));
    assert!(env
        .audit_actions()
        .contains(&"agent.update_scopes:alice".to_string()));
}

#[test]
fn a_disabled_agent_loses_its_tokens_and_cannot_be_issued_more_and_stays_disabled() {
    let env = Env::new();
    let reg = env.registry();
    let auth = env.authenticator();
    let alice = env.admin_human();
    let id = reg.register(&alice, "bot", &["reports:read"]).unwrap();
    let (tok, _) = reg.issue_token(&alice, &id, 3600).unwrap();
    reg.disable(&alice, &id).unwrap();
    assert!(matches!(auth.authenticate(&tok), Err(AuthError::Revoked)));
    assert!(matches!(
        reg.issue_token(&alice, &id, 3600),
        Err(AgentError::Disabled)
    ));
    assert!(!reg.get(&id).unwrap().unwrap().active);
    // Scope changes on a disabled agent do not bring it back.
    reg.update_scopes(&alice, &id, &["reports:read"]).unwrap();
    assert!(matches!(
        reg.issue_token(&alice, &id, 3600),
        Err(AgentError::Disabled)
    ));
}

#[test]
fn expired_tokens_are_not_needlessly_added_to_the_revocation_table() {
    let env = Env::new();
    let alice = env.admin_human();
    // Issue at NOW, then act at a much later time, when the token has already expired.
    let early = env.registry_with(env.audit());
    let id = early.register(&alice, "bot", &["reports:read"]).unwrap();
    let (_, claims) = early.issue_token(&alice, &id, 60).unwrap();
    let at = |t: u64| {
        AgentRegistry::new(
            env.app_pool(),
            RevocationStore::new(env.app_pool()),
            env.audit(),
            env.issuer.clone(),
        )
        .with_clock(move || t)
    };

    // Inside the clock-skew margin a slow verifier could still accept the token, so it is revoked.
    let inside = at(claims.exp + 10);
    inside
        .update_scopes(&alice, &id, &["reports:read", "orders:read"])
        .unwrap();
    assert!(
        inside.revocations().is_revoked(&claims.jti).unwrap(),
        "a token inside the skew margin must be revoked"
    );
}

#[test]
fn a_token_expired_beyond_the_skew_margin_needs_no_revocation_row() {
    let env = Env::new();
    let alice = env.admin_human();
    let early = env.registry_with(env.audit());
    let id = early.register(&alice, "bot", &["reports:read"]).unwrap();
    let (_, claims) = early.issue_token(&alice, &id, 60).unwrap();
    let late = AgentRegistry::new(
        env.app_pool(),
        RevocationStore::new(env.app_pool()),
        env.audit(),
        env.issuer.clone(),
    )
    .with_clock(move || claims.exp + CLOCK_SKEW_SECS + 10);
    late.update_scopes(&alice, &id, &["reports:read", "orders:read"])
        .unwrap();
    assert!(
        !late.revocations().is_revoked(&claims.jti).unwrap(),
        "an expired token needs no revocation row"
    );
    // The purge keeps a token's row for the skew margin, then removes it.
    assert_eq!(late.purge_expired(claims.exp + 5).unwrap(), 0);
    assert_eq!(
        late.purge_expired(claims.exp + CLOCK_SKEW_SECS + 10)
            .unwrap(),
        1
    );
}

#[test]
fn if_the_audit_store_is_down_agent_management_is_refused_and_nothing_changes() {
    let env = Env::new();
    let good = env.registry();
    let alice = env.admin_human();
    let id = good.register(&alice, "bot", &["reports:read"]).unwrap();
    let (tok, _) = good.issue_token(&alice, &id, 3600).unwrap();

    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let blind = env.registry_with(Arc::new(AuditLog::new(
        Pool::new(dead, 1),
        Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
    )));
    assert!(matches!(
        blind.register(&alice, "ghost", &["reports:read"]),
        Err(AgentError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.issue_token(&alice, &id, 3600),
        Err(AgentError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.update_scopes(&alice, &id, &["orders:read"]),
        Err(AgentError::AuditUnavailable(_))
    ));
    assert!(matches!(
        blind.disable(&alice, &id),
        Err(AgentError::AuditUnavailable(_))
    ));

    let agent = good.get(&id).unwrap().unwrap();
    assert_eq!(
        (agent.scopes, agent.active),
        (vec!["reports:read".to_string()], true),
        "nothing changed"
    );
    assert!(
        env.authenticator().authenticate(&tok).is_ok(),
        "and no token was revoked"
    );
    assert_eq!(
        good.get("00000000-0000-0000-0000-000000000001").unwrap(),
        None
    );
}
