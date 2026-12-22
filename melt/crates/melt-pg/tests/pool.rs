//! Pool behaviour against real Postgres: reuse, limits, broken connections, role separation.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Pool, Pools};
use melt_runtime::testpg::{shared, Scope};
use std::time::Duration;

fn opts(pg: &Scope, user: &str, password: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(password.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

#[test]
fn pool_reuses_limits_and_drops_broken_connections() {
    let pg = shared().scope();
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 2);
    let wait = Duration::from_millis(300);

    let mut a = pool.get(wait).unwrap();
    let b = pool.get(wait).unwrap();
    assert_eq!(pool.open(), 2);
    // A third checkout must time out while both are held.
    assert!(pool.get(Duration::from_millis(100)).is_err());

    a.query("create temp table marker (x int)", &[]).unwrap();
    drop(a);
    // The same connection comes back, so its temp table is still there.
    let mut again = pool.get(wait).unwrap();
    assert!(again.query("select count(*)::int from marker", &[]).is_ok());
    drop(b);
    drop(again);
    assert_eq!(pool.open(), 2);

    // Kill a pooled connection from the server side. The next use fails, then the pool replaces it.
    let mut victim = pool.get(wait).unwrap();
    let pid = victim
        .query("select pg_backend_pid()::text", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    pg.psql(&format!("select pg_terminate_backend({pid})"))
        .unwrap();
    assert!(victim.query("select 1", &[]).is_err());
    assert!(victim.is_broken());
    drop(victim);
    assert_eq!(pool.open(), 1, "broken connection is discarded");
    let mut fresh = pool.get(wait).unwrap();
    assert!(fresh.query("select 1", &[]).is_ok());
}

#[test]
fn a_reused_connection_still_waits_for_a_slow_answer() {
    let pg = shared().scope();
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 1);
    let wait = Duration::from_secs(5);
    let pid = |c: &mut melt_pg::Pooled| {
        c.query("select pg_backend_pid()::text", &[]).unwrap().rows[0][0].clone()
    };
    let mut first = pool.get(wait).unwrap();
    let opened = pid(&mut first);
    drop(first);
    let mut again = pool.get(wait).unwrap();
    // The server cannot answer before 300 ms, so a socket left nonblocking fails here.
    again.query("select pg_sleep(0.3)", &[]).unwrap();
    assert_eq!(pid(&mut again), opened, "the same connection");
}

#[test]
fn waiting_checkout_wakes_when_a_connection_returns() {
    let pg = shared().scope();
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 1);
    let held = pool.get(Duration::from_secs(5)).unwrap();
    let p2 = pool.clone();
    let waiter = std::thread::spawn(move || p2.get(Duration::MAX).map(|_| ()));
    std::thread::sleep(Duration::from_millis(200));
    drop(held);
    assert!(waiter.join().unwrap().is_ok());
}

#[test]
fn returning_a_connection_rolls_back_an_open_transaction() {
    let pg = shared().scope();
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 1);
    let wait = Duration::from_secs(5);
    let mut first = pool.get(wait).unwrap();
    first
        .batch_execute("create temp table tx_marker (n int)")
        .unwrap();
    first.batch_execute("begin").unwrap();
    first
        .batch_execute("insert into tx_marker values (1)")
        .unwrap();
    drop(first);
    let mut next = pool.get(wait).unwrap();
    let rows = next
        .query("select count(*)::text from tx_marker", &[])
        .unwrap();
    assert_eq!(rows.rows[0][0].as_deref(), Some("0"));
}

#[test]
fn checkout_replaces_a_connection_closed_while_idle() {
    let pg = shared().scope();
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 1);
    let mut first = pool.get(Duration::from_secs(5)).unwrap();
    let pid = first
        .query("select pg_backend_pid()::text", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    drop(first);
    pg.psql(&format!("select pg_terminate_backend({pid}, 5000)"))
        .unwrap();
    let mut next = pool.get(Duration::from_secs(5)).unwrap();
    assert_eq!(
        next.query("select 1", &[]).unwrap().rows[0][0].as_deref(),
        Some("1")
    );
}

#[test]
fn three_roles_on_three_databases() {
    let pg = shared().scope();
    let n = |stem: &str| pg.name(stem);
    let (app, analytics, audit) = (n("app_rw"), n("analytics_w"), n("audit_w"));
    let (app_db, analytics_db, audit_db) = (
        n("superfield_app"),
        n("superfield_analytics"),
        n("superfield_audit"),
    );
    pg.psql(&format!("create role {app} login password 'a'; create role {analytics} login password 'b'; create role {audit} login password 'c'")).unwrap();
    for (db, owner) in [
        (&app_db, &app),
        (&analytics_db, &analytics),
        (&audit_db, &audit),
    ] {
        pg.psql(&format!("create database {db} owner {owner}"))
            .unwrap();
    }
    let pools = Pools::new(
        Pool::new(opts(&pg, &app, "a", &app_db), 2),
        Pool::new(opts(&pg, &analytics, "b", &analytics_db), 2),
        Pool::new(opts(&pg, &audit, "c", &audit_db), 2),
    )
    .unwrap();
    let wait = Duration::from_secs(5);
    let who = |p: &Pool| {
        p.get(wait)
            .unwrap()
            .query("select current_user::text, current_database()::text", &[])
            .unwrap()
            .rows[0]
            .clone()
    };
    assert_eq!(
        who(&pools.app),
        vec![Some(app.clone()), Some(app_db.clone())]
    );
    assert_eq!(
        who(&pools.analytics),
        vec![Some(analytics.clone()), Some(analytics_db.clone())]
    );
    assert_eq!(
        who(&pools.audit),
        vec![Some(audit.clone()), Some(audit_db.clone())]
    );

    // A role cannot log in to another role's database once CONNECT is revoked from PUBLIC.
    pg.psql(&format!(
        "revoke connect on database {audit_db} from public"
    ))
    .unwrap();
    assert!(pools.app.get(wait).is_ok());
    let cross = Pool::new(opts(&pg, &app, "a", &audit_db), 1);
    let e = cross
        .get(wait)
        .err()
        .expect("cross-database login must fail");
    assert_eq!(e.sqlstate(), Some("42501"), "{e}");
}
