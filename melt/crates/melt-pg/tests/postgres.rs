//! Runs against a real Postgres in a throwaway container on a random port (blueprint TEST-P-001, ENV-P-005).
//! The container comes from `melt_runtime::testpg`.
//! A missing Docker fails the run loudly. These tests cannot be skipped.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError};
use std::time::Duration;

use melt_runtime::testpg::{TestPg, DATABASE, USER};

fn options(pg: &TestPg, password: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(password.into()),
        database: DATABASE.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn pg() -> TestPg {
    melt_runtime::testpg::start()
}

#[test]
fn postgres_behaviour() {
    let pg = pg();
    let mut c = Connection::connect(&options(&pg, &pg.password)).expect("connect");

    // Parameters: text, integer cast, NULL, and a value that would break naive SQL formatting.
    let hostile = "x'); drop table t; --";
    let r = c
        .query(
            "select $1::text, $2::int, $3::text",
            &[Some(hostile), Some("42"), None],
        )
        .unwrap();
    assert_eq!(r.columns.len(), 3);
    assert_eq!(
        r.rows,
        vec![vec![
            Some(hostile.to_string()),
            Some("42".to_string()),
            None
        ]]
    );
    assert_eq!(r.tag, "SELECT 1");

    // Multi-byte text round trip.
    let r = c.query("select $1::text", &[Some("héllo ✓")]).unwrap();
    assert_eq!(r.rows[0][0].as_deref(), Some("héllo ✓"));

    // Batch DDL plus affected counts.
    c.batch_execute(
        "create table t (id int primary key, note text); insert into t values (1,'a'),(2,'b')",
    )
    .unwrap();
    let r = c
        .query(
            "update t set note = $1 where id >= $2",
            &[Some("z"), Some("1")],
        )
        .unwrap();
    assert_eq!(r.affected(), Some(2));

    // Server error carries SQLSTATE and the connection stays usable afterwards.
    let e = c
        .query("insert into t values ($1, 'dup')", &[Some("1")])
        .unwrap_err();
    assert_eq!(e.sqlstate(), Some("23505"));
    let r = c.query("select count(*)::int from t", &[]).unwrap();
    assert_eq!(r.rows[0][0].as_deref(), Some("2"));

    // Error inside a batch is also recoverable.
    let e = c
        .batch_execute("select 1; select * from missing_table")
        .unwrap_err();
    assert_eq!(e.sqlstate(), Some("42P01"));
    assert!(c.query("select 1", &[]).is_ok());

    // NUL bytes never reach the wire.
    assert!(matches!(
        c.query("select '\0'", &[]),
        Err(PgError::Protocol(_))
    ));
}

#[test]
fn commit_reports_an_aborted_transaction_as_failure() {
    let pg = pg();
    let mut c = Connection::connect(&options(&pg, &pg.password)).unwrap();
    c.batch_execute("begin").unwrap();
    assert!(c.query("select * from no_such_table", &[]).is_err());
    assert!(
        matches!(c.batch_execute("commit"), Err(PgError::Protocol(message)) if message.contains("rolled back"))
    );
    assert!(c.query("select 1", &[]).is_ok());
}

#[test]
fn wrong_password_is_rejected() {
    let pg = pg();
    let e = Connection::connect(&options(&pg, "not-the-password"))
        .err()
        .expect("must fail");
    assert_eq!(e.sqlstate(), Some("28P01"), "{e}");
}

#[test]
fn listen_notify_delivers_across_connections() {
    let pg = pg();
    let mut listener = Connection::connect(&options(&pg, &pg.password)).unwrap();
    let mut sender = Connection::connect(&options(&pg, &pg.password)).unwrap();
    listener.batch_execute("listen task_queue_coder").unwrap();

    assert_eq!(
        listener
            .wait_notification(Duration::from_millis(200))
            .unwrap(),
        None
    );

    sender
        .query(
            "select pg_notify($1, $2)",
            &[Some("task_queue_coder"), Some("task-1")],
        )
        .unwrap();
    let n = listener
        .wait_notification(Duration::from_secs(5))
        .unwrap()
        .expect("notification");
    assert_eq!(n.channel, "task_queue_coder");
    assert_eq!(n.payload, "task-1");

    // A notification that arrives while a query runs is kept, not lost.
    sender
        .query(
            "select pg_notify($1, $2)",
            &[Some("task_queue_coder"), Some("task-2")],
        )
        .unwrap();
    listener.query("select pg_sleep(0.2)", &[]).unwrap();
    let got = listener.take_notifications();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, "task-2");
}

#[test]
fn scram_applies_saslprep_to_the_password() {
    let pg = pg();
    pg.psql("create role prepped login password 'pässwörd one'")
        .unwrap();
    let connect = |password: &str| {
        let mut o = options(&pg, password);
        o.user = "prepped".into();
        Connection::connect(&o)
    };
    assert!(connect("pässwörd one").is_ok(), "the exact password");
    // SASLprep maps a no-break space to an ASCII space, on the server and in the client. Without it this login fails.
    assert!(
        connect("pässwörd\u{a0}one").is_ok(),
        "a no-break space is the same password"
    );
    assert_eq!(
        connect("passwort one")
            .err()
            .and_then(|e| e.sqlstate().map(String::from)),
        Some("28P01".into())
    );
}

/// `statement_timeout` reaches the server in the startup message: the session shows it, and a statement over it ends
/// with SQLSTATE 57014 on a connection that stays usable. `None` keeps the server's default.
#[test]
fn a_statement_timeout_is_set_at_startup_and_ends_a_slow_statement_by_name() {
    let pg = pg();
    let mut plain = Connection::connect(&options(&pg, &pg.password)).unwrap();
    let default = plain.query("show statement_timeout", &[]).unwrap().rows[0][0].clone();
    let mut o = options(&pg, &pg.password);
    o.statement_timeout = Some(Duration::from_millis(1500));
    let mut c = Connection::connect(&o).unwrap();
    let shown = c.query("show statement_timeout", &[]).unwrap().rows[0][0].clone();
    assert_eq!(shown.as_deref(), Some("1500ms"));
    assert_ne!(default, shown);
    let e = c.query("select pg_sleep(60)", &[]).unwrap_err();
    assert_eq!(e.sqlstate(), Some("57014"), "{e:?}");
    assert!(!c.is_broken());
    assert_eq!(
        c.query("select 1", &[]).unwrap().rows[0][0].as_deref(),
        Some("1")
    );
}
