//! `Connection::transaction` against real Postgres: commit on Ok, rollback on Err and on panic.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, PgError};
use melt_runtime::testpg::TestPg;
use std::time::Duration;

fn connect(pg: &TestPg) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: "postgres".into(),
        password: Redacted::new(pg.password.clone()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(30)),
    })
    .unwrap()
}

fn count(c: &mut Connection) -> String {
    c.query("select count(*)::text from tx_rows", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
}

#[test]
fn commit_on_ok_and_rollback_on_err_or_panic() {
    let pg = melt_runtime::testpg::start();
    let mut c = connect(&pg);
    c.batch_execute("create table tx_rows (x int primary key)")
        .unwrap();

    let kept: Result<i32, PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (1)", &[])?;
        Ok(7)
    });
    assert_eq!(kept.unwrap(), 7);
    assert_eq!(count(&mut c), "1");

    let failed: Result<(), PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (2)", &[])?;
        Err(PgError::Protocol("caller gives up".into()))
    });
    assert!(failed.is_err());
    assert_eq!(count(&mut c), "1", "Err leaves no rows");

    // A server error in the closure rolls back the earlier insert too.
    let dup: Result<(), PgError> = c.transaction(|tx| {
        tx.query("insert into tx_rows values (3)", &[])?;
        tx.query("insert into tx_rows values (1)", &[])?;
        Ok(())
    });
    assert!(dup.is_err());
    assert_eq!(count(&mut c), "1");

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<(), PgError> = c.transaction(|tx| {
            tx.query("insert into tx_rows values (4)", &[])?;
            panic!("closure panics");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(count(&mut c), "1", "panic leaves no rows");
    assert!(!c.is_broken());
}
