//! `Connection::transaction` against real Postgres: commit on Ok, rollback on Err and on panic.
//! The server comes from `melt_runtime::testpg`. These tests cannot be skipped.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use melt_runtime::testpg::{TestPg, CLIENT_TIMEOUT, DATABASE, USER};
use std::time::Duration;

fn options(pg: &TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DATABASE.into(),
        timeout: Some(CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn count(c: &mut Connection) -> String {
    c.query("select count(*)::text from tx_rows", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
}

/// A connection to a fresh server with an empty `tx_rows` table.
fn table(pg: &TestPg) -> Connection {
    let mut c = Connection::connect(&options(pg)).unwrap();
    c.batch_execute("create table tx_rows (x int primary key)")
        .unwrap();
    c
}

#[test]
fn ok_commits_and_returns_the_value() {
    let pg = melt_runtime::testpg::start();
    let mut c = table(&pg);
    let kept: Result<i32, PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (1)", &[])?;
        Ok(7)
    });
    assert_eq!(kept.unwrap(), 7);
    assert_eq!(count(&mut c), "1");
}

#[test]
fn err_rolls_back_and_returns_the_error() {
    let pg = melt_runtime::testpg::start();
    let mut c = table(&pg);
    let failed: Result<(), PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (1)", &[])?;
        Err(PgError::Protocol("caller gives up".into()))
    });
    assert!(matches!(failed, Err(PgError::Protocol(m)) if m == "caller gives up"));
    assert_eq!(count(&mut c), "0", "Err leaves no rows");

    // A server error in the closure rolls back the earlier insert too.
    let dup: Result<(), PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (2)", &[])?;
        tx.query("insert into tx_rows values (2)", &[])?;
        Ok(())
    });
    assert!(matches!(dup, Err(PgError::Server { .. })), "{dup:?}");
    assert_eq!(count(&mut c), "0", "a server error leaves no rows");
}

#[test]
fn panic_rolls_back_and_the_panic_carries_on() {
    let pg = melt_runtime::testpg::start();
    let mut c = table(&pg);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<(), PgError> = c.transaction(|tx| {
            tx.query("insert into tx_rows values (1)", &[])?;
            panic!("closure panics");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(count(&mut c), "0", "panic leaves no rows");
    assert!(!c.is_broken());
}

/// A closure that swallows a server error and returns `Ok` gets an error, not a silent rollback reported as success.
#[test]
fn ok_after_a_swallowed_error_is_an_error_and_leaves_no_rows() {
    let pg = melt_runtime::testpg::start();
    let mut c = table(&pg);

    let swallowed: Result<(), PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (1)", &[])?;
        assert!(tx.query("select * from no_such_table", &[]).is_err());
        Ok(())
    });
    assert!(
        matches!(&swallowed, Err(PgError::Protocol(m)) if m.contains("rolled back")),
        "{swallowed:?}"
    );
    assert_eq!(count(&mut c), "0");

    // The connection is back to idle and takes the next transaction.
    c.transaction(|tx| tx.query("insert into tx_rows values (2)", &[]).map(|_| ()))
        .unwrap();
    assert_eq!(count(&mut c), "1");
}

/// A pooled connection whose closure panicked goes back to the pool idle, with nothing written.
#[test]
fn a_pooled_transaction_that_panics_returns_an_idle_connection() {
    let pg = melt_runtime::testpg::start();
    let pool = Pool::new(options(&pg), 1);
    pool.get(Duration::from_secs(5))
        .unwrap()
        .batch_execute("create table tx_rows (x int primary key)")
        .unwrap();

    let p = pool.clone();
    let panicked = std::thread::spawn(move || {
        let mut c = p.get(Duration::from_secs(5)).unwrap();
        let _: Result<(), PgError> = c.transaction(|tx| {
            tx.query("insert into tx_rows values (1)", &[])?;
            panic!("closure panics");
        });
    })
    .join();
    assert!(panicked.is_err());

    let mut c = pool.get(Duration::from_secs(5)).unwrap();
    assert_eq!(count(&mut c), "0");
    assert_eq!(pool.open(), 1, "the connection was reused, not dropped");
}

#[test]
fn a_transaction_inside_an_open_one_is_refused() {
    let pg = melt_runtime::testpg::start();
    let mut c = Connection::connect(&options(&pg)).unwrap();
    c.batch_execute("begin").unwrap();
    let nested: Result<(), PgError> = c.transaction(|_| Ok(()));
    assert!(matches!(nested, Err(PgError::Protocol(m)) if m.contains("already open")));
    c.batch_execute("rollback").unwrap();
}

/// The guard owns the commit. A closure that commits by itself gets an error, so its caller never reads the call's
/// `Ok` as a promise that everything in it was atomic.
#[test]
fn a_closure_that_ends_the_transaction_itself_gets_an_error() {
    let pg = melt_runtime::testpg::start();
    let mut c = table(&pg);
    let ended: Result<(), PgError> = c.transaction(|tx| {
        tx.batch_execute("insert into tx_rows values (1); commit")?;
        Ok(())
    });
    assert!(
        matches!(&ended, Err(PgError::Protocol(m)) if m.contains("ended inside")),
        "{ended:?}"
    );
    assert!(!c.is_broken());
}
