//! Integration tests for Melt Postgres provisioning per hosted application.
//!
//! Acceptance criteria & test plan:
//! - Melt provisions a Postgres database per app.
//! - Each app gets a credential scoped to its own database only.
//! - Integration test: provision two apps and assert neither credential reaches the other's database.
//! - Follow the master-seed migration policy.

use std::time::Duration;

use melt_core::Redacted;
use melt_data::provision::{deprovision, provision, AppProvisionRequest};
use melt_data::seed::{Seed, Stmt};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{self, DATABASE, USER};

const ALPHA_SEED: Seed = Seed {
    version: 1,
    statements: &[Stmt::Sql(
        "CREATE TABLE IF NOT EXISTS alpha_notes (id bigserial primary key, content text not null)",
    )],
};

const BETA_SEED: Seed = Seed {
    version: 1,
    statements: &[Stmt::Sql(
        "CREATE TABLE IF NOT EXISTS beta_todos (id bigserial primary key, title text not null)",
    )],
};

fn admin_options(pg: &testpg::TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DATABASE.into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    }
}

fn connect_err(opts: &ConnectOptions, msg: &str) -> melt_pg::PgError {
    match Connection::connect(opts) {
        Err(e) => e,
        Ok(_) => panic!("{msg}"),
    }
}

#[test]
fn provision_two_apps_and_assert_neither_credential_reaches_the_other_database() {
    let pg = melt_runtime::testpg::start();
    let admin = admin_options(&pg);

    // 1. Provision two apps: alpha and beta
    let rep_a = provision(
        &admin,
        &AppProvisionRequest::new("alpha").with_seed(&ALPHA_SEED),
    )
    .expect("provision app alpha");
    assert_eq!(rep_a.app_id, "alpha");
    assert_eq!(rep_a.database, "app_alpha");
    assert_eq!(rep_a.role, "app_alpha_rw");
    assert_eq!(rep_a.seed_version, 1);
    assert!(rep_a.seed_changed);

    let rep_b = provision(
        &admin,
        &AppProvisionRequest::new("beta").with_seed(&BETA_SEED),
    )
    .expect("provision app beta");
    assert_eq!(rep_b.app_id, "beta");
    assert_eq!(rep_b.database, "app_beta");
    assert_eq!(rep_b.role, "app_beta_rw");
    assert_eq!(rep_b.seed_version, 1);
    assert!(rep_b.seed_changed);

    // 2. Each app's credential can connect to and query its own database
    let mut conn_a = rep_a.credential.connect().expect("connect app alpha");
    conn_a
        .batch_execute("INSERT INTO alpha_notes (content) VALUES ('hello from alpha')")
        .expect("insert in alpha");
    let rows_a = conn_a
        .query("SELECT content FROM alpha_notes", &[])
        .expect("query alpha");
    assert_eq!(rows_a.rows.len(), 1);
    assert_eq!(rows_a.rows[0][0].as_deref(), Some("hello from alpha"));

    let mut conn_b = rep_b.credential.connect().expect("connect app beta");
    conn_b
        .batch_execute("INSERT INTO beta_todos (title) VALUES ('task for beta')")
        .expect("insert in beta");
    let rows_b = conn_b
        .query("SELECT title FROM beta_todos", &[])
        .expect("query beta");
    assert_eq!(rows_b.rows.len(), 1);
    assert_eq!(rows_b.rows[0][0].as_deref(), Some("task for beta"));

    // 3. Neither credential can connect to the other's database via CCSD policy check
    assert!(
        rep_a.credential.connect_to(&rep_b.database).is_err(),
        "App alpha's credential must refuse connecting to app beta's database under policy"
    );
    assert!(
        rep_b.credential.connect_to(&rep_a.database).is_err(),
        "App beta's credential must refuse connecting to app alpha's database under policy"
    );

    // 4. Assert PostgreSQL itself enforces that neither credential reaches the other's database
    //    Direct ConnectOptions bypass of client-side policy check:
    let cross_a_to_b = ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: rep_a.credential.role.clone(),
        password: Redacted::new(rep_a.credential.password.expose().clone()),
        database: rep_b.database.clone(),
        timeout: Some(Duration::from_secs(5)),
        statement_timeout: None,
    };
    let err_a_to_b = connect_err(
        &cross_a_to_b,
        "PostgreSQL must refuse app alpha reaching app beta's database",
    );
    assert_eq!(
        err_a_to_b.sqlstate(),
        Some("42501"),
        "expected 42501 insufficient_privilege, got: {err_a_to_b}"
    );

    let cross_b_to_a = ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: rep_b.credential.role.clone(),
        password: Redacted::new(rep_b.credential.password.expose().clone()),
        database: rep_a.database.clone(),
        timeout: Some(Duration::from_secs(5)),
        statement_timeout: None,
    };
    let err_b_to_a = connect_err(
        &cross_b_to_a,
        "PostgreSQL must refuse app beta reaching app alpha's database",
    );
    assert_eq!(
        err_b_to_a.sqlstate(),
        Some("42501"),
        "expected 42501 insufficient_privilege, got: {err_b_to_a}"
    );

    // 5. Neither credential reaches the admin database (postgres)
    for (role, pw, name) in [
        (
            &rep_a.credential.role,
            rep_a.credential.password.expose(),
            "alpha",
        ),
        (
            &rep_b.credential.role,
            rep_b.credential.password.expose(),
            "beta",
        ),
    ] {
        let to_admin = ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: role.clone(),
            password: Redacted::new(pw.clone()),
            database: DATABASE.into(),
            timeout: Some(Duration::from_secs(5)),
            statement_timeout: None,
        };
        let err = connect_err(
            &to_admin,
            &format!("{name} must not connect to admin database"),
        );
        assert_eq!(
            err.sqlstate(),
            Some("42501"),
            "expected 42501 connecting to admin database: {err}"
        );
    }
}

#[test]
fn provision_follows_master_seed_migration_policy_and_is_idempotent() {
    let pg = melt_runtime::testpg::start();
    let admin = admin_options(&pg);

    // Initial provision with custom seed
    let rep1 = provision(
        &admin,
        &AppProvisionRequest::new("my-service").with_seed(&ALPHA_SEED),
    )
    .expect("first provision");
    assert!(rep1.seed_changed);
    assert_eq!(rep1.seed_version, 1);

    // Verify master seed schema_meta is recorded
    let mut conn = rep1.credential.connect().expect("connect app");
    let meta_rows = conn
        .query("SELECT version FROM schema_meta WHERE id", &[])
        .expect("query schema_meta");
    assert_eq!(meta_rows.rows[0][0].as_deref(), Some("1"));

    // Verify framework property graph tables exist
    let graph_rows = conn
        .query(
            "SELECT count(*)::text FROM information_schema.tables WHERE table_name in ('entities', 'entity_types', 'relations')",
            &[],
        )
        .expect("check framework tables");
    assert_eq!(graph_rows.rows[0][0].as_deref(), Some("3"));

    // App role cannot execute DDL (schema is admin-owned)
    let ddl_err = conn
        .batch_execute("CREATE TABLE rogue_table (x integer)")
        .expect_err("runtime role must not have DDL rights");
    assert_eq!(ddl_err.sqlstate(), Some("42501"));

    // Write application data
    conn.batch_execute("INSERT INTO alpha_notes (content) VALUES ('persisted note')")
        .expect("insert data");

    // Second provision run: must be idempotent and preserve existing data
    let rep2 = provision(
        &admin,
        &AppProvisionRequest::new("my-service").with_seed(&ALPHA_SEED),
    )
    .expect("second provision");
    assert!(!rep2.seed_changed, "second run should not change seed");
    assert_eq!(rep2.seed_version, 1);

    // Existing data is untouched
    let mut conn2 = rep2.credential.connect().expect("connect after rerun");
    let rows = conn2
        .query(
            "SELECT content FROM alpha_notes WHERE content = 'persisted note'",
            &[],
        )
        .expect("query persisted note");
    assert_eq!(rows.rows.len(), 1);

    // Deprovision cleans up cleanly
    deprovision(&admin, "my-service").expect("deprovision");

    // After deprovision, database no longer exists:
    let admin_to_dropped = ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: rep2.database.clone(),
        timeout: Some(Duration::from_secs(5)),
        statement_timeout: None,
    };
    let drop_err = connect_err(&admin_to_dropped, "database must be gone after deprovision");
    assert_eq!(drop_err.sqlstate(), Some("3D000")); // 3D000: database does not exist

    // App role is also dropped, so its credentials cannot authenticate
    let to_dropped = ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: rep2.credential.role,
        password: Redacted::new(rep2.credential.password.expose().clone()),
        database: rep2.database,
        timeout: Some(Duration::from_secs(5)),
        statement_timeout: None,
    };
    assert!(
        Connection::connect(&to_dropped).is_err(),
        "app credentials must fail after deprovision"
    );
}
