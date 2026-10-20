//! testpg talks only to a Postgres the harness started itself (feature melt-testpg-refuse-outside-harness).
//!
//! The proof is a random token the harness writes into the cluster at start (`melt.harness_token`) and keeps in memory.
//! Every connection `shared()`, `TestDb` and `TestPg` make reads it first. This is its own test binary, and one test,
//! because it tampers with its cluster's marker on purpose. The test runs in a child process that has the demo's
//! connection settings in its environment.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testchild::in_child;
use melt_runtime::testpg::{self, shared};

fn raw(pg: &testpg::SharedPg) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: testpg::USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: testpg::DATABASE.into(),
        timeout: Some(testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap()
}

/// Run `sql` without the marker check, then wait until a new session sees the marker as `want`.
fn retag(pg: &testpg::SharedPg, sql: &str, want: &str) {
    raw(pg).batch_execute(sql).unwrap();
    raw(pg).batch_execute("select pg_reload_conf()").unwrap();
    for _ in 0..300 {
        let seen = raw(pg)
            .query("select current_setting('melt.harness_token', true)", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap_or_default();
        if seen == want {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the marker never became {want:?}");
}

fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> Option<String> {
    let err = std::panic::catch_unwind(f).err()?;
    err.downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
}

#[test]
fn testpg_refuses_a_cluster_without_the_harness_marker_and_ignores_the_environment() {
    // The demo's port and a connection string in the environment change nothing: testpg starts its own cluster.
    if !in_child(|c| {
        c.env(
            "DATABASE_URL",
            "postgres://postgres@127.0.0.1:54329/postgres",
        )
        .env("PGPORT", "54329")
        .env("PGHOST", "127.0.0.1");
    }) {
        return;
    }
    let pg = shared();
    assert_ne!(
        pg.port, 54329,
        "testpg followed the environment to the demo's port"
    );

    // A cluster the harness started carries the marker, and the checked paths work.
    assert_eq!(pg.psql("select 1").unwrap(), "1");
    drop(pg.database());

    // Another process's token: refused, and the message says so.
    retag(
        pg,
        "alter role postgres set melt.harness_token = 'not-ours'",
        "not-ours",
    );
    let err = pg.psql("select 1").unwrap_err();
    assert!(
        err.contains("another process's melt.harness_token"),
        "{err}"
    );
    let text = panic_text(|| {
        let _ = pg.database();
    })
    .expect("a cluster with another process's token handed out a database");
    assert!(
        text.contains("another process's melt.harness_token"),
        "{text}"
    );

    // No marker at all, as on a plain cluster the harness never started: refused, and the message names what is missing.
    retag(pg, "alter role postgres reset melt.harness_token", "");
    let err = pg.psql("select 1").unwrap_err();
    assert!(err.contains("no melt.harness_token marker"), "{err}");
    let text = panic_text(|| {
        let _ = pg.database();
    })
    .expect("a cluster with no marker handed out a database");
    assert!(text.contains("no melt.harness_token marker"), "{text}");
}
