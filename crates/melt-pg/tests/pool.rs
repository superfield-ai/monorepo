//! Pool behaviour against real Postgres: reuse, limits, broken connections, role separation.

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Pool, Pools};
use melt_runtime::testpg::{start_or_skip, TestPg};
use std::time::Duration;

fn opts(pg: &TestPg, user: &str, password: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(password.into()),
        database: db.into(),
        timeout: Some(Duration::from_secs(10)),
    }
}

#[test]
fn pool_reuses_limits_and_drops_broken_connections() {
    let Some(pg) = start_or_skip() else { return };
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
fn waiting_checkout_wakes_when_a_connection_returns() {
    let Some(pg) = start_or_skip() else { return };
    let pool = Pool::new(opts(&pg, "postgres", &pg.password, "postgres"), 1);
    let held = pool.get(Duration::from_secs(5)).unwrap();
    let p2 = pool.clone();
    let waiter = std::thread::spawn(move || p2.get(Duration::from_secs(10)).map(|_| ()));
    std::thread::sleep(Duration::from_millis(200));
    drop(held);
    assert!(waiter.join().unwrap().is_ok());
}

#[test]
fn three_roles_on_three_databases() {
    let Some(pg) = start_or_skip() else { return };
    pg.psql("create role app_rw login password 'a'; create role analytics_w login password 'b'; create role audit_w login password 'c'").unwrap();
    for (db, owner) in [
        ("superfield_app", "app_rw"),
        ("superfield_analytics", "analytics_w"),
        ("superfield_audit", "audit_w"),
    ] {
        pg.psql(&format!("create database {db} owner {owner}"))
            .unwrap();
    }
    let pools = Pools::new(
        Pool::new(opts(&pg, "app_rw", "a", "superfield_app"), 2),
        Pool::new(opts(&pg, "analytics_w", "b", "superfield_analytics"), 2),
        Pool::new(opts(&pg, "audit_w", "c", "superfield_audit"), 2),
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
        vec![Some("app_rw".into()), Some("superfield_app".into())]
    );
    assert_eq!(
        who(&pools.analytics),
        vec![
            Some("analytics_w".into()),
            Some("superfield_analytics".into())
        ]
    );
    assert_eq!(
        who(&pools.audit),
        vec![Some("audit_w".into()), Some("superfield_audit".into())]
    );

    // A role cannot log in to another role's database once CONNECT is revoked from PUBLIC.
    pg.psql("revoke connect on database superfield_audit from public")
        .unwrap();
    assert!(pools.app.get(wait).is_ok());
    let cross = Pool::new(opts(&pg, "app_rw", "a", "superfield_audit"), 1);
    let e = cross
        .get(wait)
        .err()
        .expect("cross-database login must fail");
    assert_eq!(e.sqlstate(), Some("42501"), "{e}");
}
