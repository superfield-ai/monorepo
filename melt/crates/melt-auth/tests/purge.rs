//! The maintenance purge: one pass removes rows no verifier can still accept, and keeps the rest.

use melt_auth::agents::{apply as apply_agents, AgentRegistry};
use melt_auth::authenticator::{apply as apply_auth, RevocationStore};
use melt_auth::purge::{run, Purged};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::recovery::KdfParams;
use melt_auth::recovery_flow::{apply as apply_recovery, Devices, RecoveryService};
use melt_auth::token::{generate_signing_key, Issuer, CLOCK_SKEW_SECS};
use melt_auth::twins::{apply as apply_twins, TwinTokens};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run as init_run, InitPlan};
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

struct NoDevices;

impl Devices for NoDevices {
    fn enrolled(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(vec![])
    }
    fn revoke_all(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn notify(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn one_pass_purges_every_ledger_past_the_skew_margin_and_keeps_live_rows() {
    let pg = shared().scope();
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    init_run(&InitPlan {
        admin: opts(&pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    let mut admin =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    apply_auth(&mut admin).unwrap();
    apply_agents(&mut admin).unwrap();
    apply_twins(&mut admin).unwrap();
    apply_recovery(&mut admin).unwrap();
    apply_audit(
        &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
            .unwrap(),
    )
    .unwrap();

    // One expired row and one live row in each ledger.
    let (old, live) = (NOW - 1000, NOW + 1000);
    admin
        .batch_execute(&format!(
            "insert into revoked_tokens (jti, expires_at, reason) values
                 ('00000000-0000-0000-0000-000000000001', {old}, 'x'), ('00000000-0000-0000-0000-000000000002', {live}, 'x');
             insert into agents (id, name, scopes, status, created_by)
                 values ('00000000-0000-0000-0000-0000000000a1', 'bot', '{{}}', 'active', 'alice');
             insert into agent_tokens (jti, agent_id, expires_at) values
                 ('00000000-0000-0000-0000-000000000011', '00000000-0000-0000-0000-0000000000a1', {old}),
                 ('00000000-0000-0000-0000-000000000012', '00000000-0000-0000-0000-0000000000a1', {live});
             insert into twin_tokens (jti, twin_id, expires_at) values
                 ('00000000-0000-0000-0000-000000000021', 't', {old}), ('00000000-0000-0000-0000-000000000022', 't', {live});
             insert into recovery_grants (id, user_id, expires_at) values
                 ('00000000-0000-0000-0000-000000000031', 'ada', {old}), ('00000000-0000-0000-0000-000000000032', 'ada', {live})"
        ))
        .unwrap();

    let pool = || {
        Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            4,
        )
    };
    let audit = Arc::new(AuditLog::new(
        Pool::new(
            opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
            2,
        ),
        Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap()),
    ));
    let issuer = Arc::new(Issuer::new(generate_signing_key().unwrap(), "k1"));
    let store = RevocationStore::new(pool());
    let agents = AgentRegistry::new(
        pool(),
        RevocationStore::new(pool()),
        audit.clone(),
        issuer.clone(),
    );
    let twins = TwinTokens::new(pool(), audit.clone(), issuer);
    let recovery = RecoveryService::new(
        pool(),
        audit,
        Arc::new(NoDevices),
        LoginGuard::with_defaults(),
        KdfParams::FLOOR,
    )
    .unwrap();

    // Inside the margin nothing is removed: a slow verifier could still accept those tokens.
    let inside = old + CLOCK_SKEW_SECS;
    assert_eq!(
        run(inside, &store, &agents, &twins, &recovery).unwrap(),
        Purged::default()
    );

    // Past the margin, exactly the expired row of each kind goes.
    let after = old + CLOCK_SKEW_SECS + 1;
    assert_eq!(
        run(after, &store, &agents, &twins, &recovery).unwrap(),
        Purged {
            revoked_tokens: 1,
            agent_tokens: 1,
            twin_tokens: 1,
            recovery_grants: 1
        }
    );
    // A second pass has nothing left to do, and the live rows are still there.
    assert_eq!(
        run(after, &store, &agents, &twins, &recovery).unwrap(),
        Purged::default()
    );
    for table in [
        "revoked_tokens",
        "agent_tokens",
        "twin_tokens",
        "recovery_grants",
    ] {
        let n = admin
            .query(&format!("select count(*)::text from {table}"), &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        assert_eq!(n, "1", "{table}");
    }
}
