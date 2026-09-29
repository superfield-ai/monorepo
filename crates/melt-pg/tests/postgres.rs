//! Runs against a real Postgres in a throwaway container on a random port (blueprint TEST-P-001, ENV-P-005).
//! This helper moves to `melt-runtime` when that crate can launch containers itself.
//! Set `MELT_REQUIRE_DOCKER=1` in CI so a missing Docker fails the run instead of skipping.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError};
use std::process::Command;
use std::time::{Duration, Instant};

const PASSWORD: &str = "melt-test-password";

struct TestPg {
    id: String,
    port: u16,
}

impl TestPg {
    fn start() -> Option<TestPg> {
        let run = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "-e",
                &format!("POSTGRES_PASSWORD={PASSWORD}"),
                "-p",
                "127.0.0.1::5432",
                "postgres:16",
            ])
            .output()
            .ok()?;
        if !run.status.success() {
            eprintln!(
                "docker run failed: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            return None;
        }
        let id = String::from_utf8_lossy(&run.stdout).trim().to_string();
        let mapped = Command::new("docker")
            .args(["port", &id, "5432/tcp"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&mapped.stdout);
        let port: u16 = text
            .lines()
            .next()?
            .rsplit(':')
            .next()?
            .trim()
            .parse()
            .ok()?;
        let pg = TestPg { id, port };
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if Connection::connect(&pg.options("postgres", PASSWORD)).is_ok() {
                return Some(pg);
            }
            if Instant::now() > deadline {
                panic!("postgres did not become ready");
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn options(&self, user: &str, password: &str) -> ConnectOptions {
        ConnectOptions {
            host: "127.0.0.1".into(),
            port: self.port,
            user: user.into(),
            password: Redacted::new(password.into()),
            database: "postgres".into(),
            timeout: Some(Duration::from_secs(10)),
        }
    }
}

impl Drop for TestPg {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.id]).output();
    }
}

fn pg() -> Option<TestPg> {
    let started = TestPg::start();
    if started.is_none() {
        assert!(
            std::env::var("MELT_REQUIRE_DOCKER").is_err(),
            "docker is required but unavailable"
        );
        eprintln!("SKIPPED: docker unavailable");
    }
    started
}

#[test]
fn postgres_behaviour() {
    let Some(pg) = pg() else { return };
    let mut c = Connection::connect(&pg.options("postgres", PASSWORD)).expect("connect");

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
fn wrong_password_is_rejected() {
    let Some(pg) = pg() else { return };
    let e = Connection::connect(&pg.options("postgres", "not-the-password"))
        .err()
        .expect("must fail");
    assert_eq!(e.sqlstate(), Some("28P01"), "{e}");
}

#[test]
fn listen_notify_delivers_across_connections() {
    let Some(pg) = pg() else { return };
    let mut listener = Connection::connect(&pg.options("postgres", PASSWORD)).unwrap();
    let mut sender = Connection::connect(&pg.options("postgres", PASSWORD)).unwrap();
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
