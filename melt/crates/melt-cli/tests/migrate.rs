//! `melt migrate` as a real process against real Postgres.

use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use std::path::PathBuf;
use std::process::{Command, Output};

fn dir() -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "melt-migrate-{}-{}",
        std::process::id(),
        uuid_like()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn uuid_like() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Runs `melt` in the lower-security opt-in, with the password in the environment as CCSD would set it at activation.
/// The default mode, through the CCSD Postgres broker, is proven in `melt-pg`'s `tests/ccsd_broker.rs`.
fn melt(pg: &TestPg, db: &str, args: &[&str], cwd: &PathBuf) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(args)
        .current_dir(cwd)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

const V1: &str = r#"{"version": 1, "statements": [
  "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)"
]}"#;

const V2: &str = r#"{"version": 2, "statements": [
  "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL, note TEXT)"
]}"#;

#[test]
fn migrate_seeds_checks_reports_and_refuses_a_version_mismatch() {
    let pg = start();
    pg.psql("create database appdb").unwrap();
    let cwd = dir();
    std::fs::create_dir_all(cwd.join("db")).unwrap();
    std::fs::write(cwd.join("db/schema.json"), V1).unwrap();

    // Not seeded yet: check fails, status says so.
    let o = melt(&pg, "appdb", &["migrate", "check"], &cwd);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("does not match"), "{}", err(&o));
    let o = melt(&pg, "appdb", &["migrate", "status"], &cwd);
    assert!(out(&o).contains("not migrated"), "{}", out(&o));

    // Seed, and again: the second run has nothing to do.
    let o = melt(&pg, "appdb", &["migrate", "schema"], &cwd);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "schema: migrated to version 1\n");
    let o = melt(&pg, "appdb", &["migrate", "schema"], &cwd);
    assert_eq!(out(&o), "schema: up to date at version 1\n");
    let o = melt(&pg, "appdb", &["migrate", "check"], &cwd);
    assert!(o.status.success(), "{}", err(&o));

    // Status shows the version, and the journal of data moves.
    let o = melt(&pg, "appdb", &["migrate", "status"], &cwd);
    assert!(
        out(&o).contains("schema version: 1 (file: 1)"),
        "{}",
        out(&o)
    );
    assert!(out(&o).contains("data moves: none"), "{}", out(&o));

    // A move in the journal shows up in status.
    let mut admin = melt_pg::Connection::connect(&melt_pg::ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: melt_core::Redacted::new(pg.password.clone()),
        database: "appdb".into(),
        timeout: Some(std::time::Duration::from_secs(30)),
        statement_timeout: None,
    })
    .unwrap();
    admin
        .batch_execute(
            "insert into data_moves (id, schema_version, state, rows_done, batches) values ('001_backfill', 1, 'done', 7, 2)",
        )
        .unwrap();
    let o = melt(&pg, "appdb", &["migrate", "status"], &cwd);
    assert!(
        out(&o).contains("data move 001_backfill: Done, 7 rows in 2 batches"),
        "{}",
        out(&o)
    );

    // A newer seed file moves the database forward, and the older file is then refused.
    std::fs::write(cwd.join("db/schema2.json"), V2).unwrap();
    let o = melt(
        &pg,
        "appdb",
        &["migrate", "schema", "--file", "db/schema2.json"],
        &cwd,
    );
    assert_eq!(out(&o), "schema: migrated to version 2\n", "{}", err(&o));
    let o = melt(&pg, "appdb", &["migrate", "schema"], &cwd);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("newer"), "{}", err(&o));
    let o = melt(&pg, "appdb", &["migrate", "check"], &cwd);
    assert_eq!(o.status.code(), Some(1));

    let _ = DATABASE;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn migrate_refuses_a_bad_seed_file_and_missing_settings_without_touching_the_database() {
    let pg = start();
    pg.psql("create database appdb2").unwrap();
    let cwd = dir();
    std::fs::create_dir_all(cwd.join("db")).unwrap();
    std::fs::write(
        cwd.join("db/schema.json"),
        r#"{"version": 1, "statements": ["DROP TABLE users"]}"#,
    )
    .unwrap();
    let o = melt(&pg, "appdb2", &["migrate", "schema"], &cwd);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("DROP is refused"), "{}", err(&o));
    // Nothing was created.
    let created = pg
        .psql("select count(*) from pg_database where datname = 'appdb2'")
        .unwrap();
    assert_eq!(created.trim(), "1");

    // No file.
    let empty = dir();
    let o = melt(&pg, "appdb2", &["migrate", "schema"], &empty);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("cannot read"), "{}", err(&o));

    // No connection settings.
    std::fs::write(cwd.join("db/schema.json"), V1).unwrap();
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["migrate", "schema"])
        .current_dir(&cwd)
        .env_remove("MELT_DB_HOST")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("MELT_DB_HOST"), "{}", err(&o));
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&empty);
}

/// A seed that names Melt's layer-two DDL in `include` gets those tables from `melt migrate seed`, with no DDL text
/// copied into the file, and its own statements after them.
#[test]
fn migrate_applies_the_layer_two_ddl_a_seed_includes() {
    let pg = start();
    pg.psql("create database appdb3").unwrap();
    let cwd = dir();
    std::fs::create_dir_all(cwd.join("db")).unwrap();
    std::fs::write(
        cwd.join("db/schema.json"),
        r#"{"version": 1,
            "include": ["melt-auth/authenticator", "melt-auth/password", "melt-auth/passkey", "melt-queue"],
            "statements": ["CREATE TABLE ledger (id BIGINT PRIMARY KEY)"]}"#,
    )
    .unwrap();
    let o = melt(&pg, "appdb3", &["migrate", "schema"], &cwd);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "schema: migrated to version 1\n");
    let o = melt(&pg, "appdb3", &["migrate", "schema"], &cwd);
    assert_eq!(out(&o), "schema: up to date at version 1\n", "{}", err(&o));

    let mut admin = melt_pg::Connection::connect(&melt_pg::ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: melt_core::Redacted::new(pg.password.clone()),
        database: "appdb3".into(),
        timeout: Some(std::time::Duration::from_secs(30)),
        statement_timeout: None,
    })
    .unwrap();
    for table in [
        "revoked_tokens",
        "password_credentials",
        "passkey_credentials",
        "passkey_ceremonies",
        "task_queue",
        "ledger",
    ] {
        let r = admin
            .query("select (to_regclass($1) is not null)::text", &[Some(table)])
            .unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("true"), "{table} is missing");
    }

    // A name melt migrate does not know is refused before any connection.
    std::fs::write(
        cwd.join("db/unknown.json"),
        r#"{"version": 2, "include": ["melt-auth/nothing"], "statements": []}"#,
    )
    .unwrap();
    let o = melt(
        &pg,
        "appdb3",
        &["migrate", "schema", "--file", "db/unknown.json"],
        &cwd,
    );
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("unknown include"), "{}", err(&o));
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The old command and file name still work for one release and say they are renamed. `status` prints what a run
/// left, and changes nothing.
#[test]
fn migrate_accepts_the_old_names_with_a_warning_and_status_reports_what_was_left() {
    let pg = start();
    pg.psql("create database appdb4").unwrap();
    let cwd = dir();
    std::fs::create_dir_all(cwd.join("db")).unwrap();
    std::fs::write(cwd.join("db/seed.json"), V2).unwrap();

    let o = melt(&pg, "appdb4", &["migrate", "seed"], &cwd);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o), "schema: migrated to version 2\n");
    assert!(
        err(&o).contains("`melt migrate seed` is renamed `melt migrate schema`"),
        "{}",
        err(&o)
    );
    assert!(
        err(&o).contains("db/seed.json is renamed db/schema.json"),
        "{}",
        err(&o)
    );
    melt_pg::Connection::connect(&melt_pg::ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: melt_core::Redacted::new(pg.password.clone()),
        database: "appdb4".into(),
        timeout: Some(std::time::Duration::from_secs(30)),
        statement_timeout: None,
    })
    .unwrap()
    .batch_execute("insert into ledger values (1, 5, 'kept')")
    .unwrap();

    // The new names, with a schema that no longer holds the column: it is left, and both commands say so.
    std::fs::write(
        cwd.join("db/schema.json"),
        r#"{"version": 3, "statements": ["CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)"]}"#,
    )
    .unwrap();
    let left = "left: column ledger.note: not in the file and holds data: left in place\n";
    let o = melt(&pg, "appdb4", &["migrate", "status"], &cwd);
    assert!(
        out(&o).contains("schema version: 2 (file: 3)"),
        "{}",
        out(&o)
    );
    assert!(out(&o).contains(left), "{}", out(&o));
    let o = melt(&pg, "appdb4", &["migrate", "schema"], &cwd);
    assert_eq!(out(&o), format!("{left}schema: migrated to version 3\n"));
    assert_eq!(err(&o), "");
    let o = melt(&pg, "appdb4", &["migrate", "status"], &cwd);
    assert!(out(&o).contains(left), "{}", out(&o));
    assert!(!out(&o).contains("pending:"), "{}", out(&o));
    let _ = std::fs::remove_dir_all(&cwd);
}
