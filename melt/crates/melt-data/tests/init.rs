//! The init job against real Postgres: roles, databases, and the insert-only audit role.

use melt_core::Redacted;
use melt_data::init::{default_roles, run, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::time::Duration;

fn opts(pg: &TestPg, user: &str, password: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(password.into()),
        database: db.into(),
        timeout: Some(Duration::from_secs(30)),
    }
}

fn plan(pg: &TestPg, passwords: [&str; 3]) -> InitPlan {
    let roles = default_roles()
        .into_iter()
        .zip(passwords)
        .map(|(r, p)| (r, Redacted::new(p.to_string())))
        .collect();
    InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    }
}

fn login(pg: &TestPg, user: &str, pw: &str, db: &str) -> Result<Connection, melt_pg::PgError> {
    Connection::connect(&opts(pg, user, pw, db))
}

#[test]
fn init_creates_separated_roles_and_is_idempotent() {
    let pg = melt_runtime::testpg::start();
    run(&plan(&pg, ["app-pw", "an-pw", "au-pw"])).unwrap();
    run(&plan(&pg, ["app-pw", "an-pw", "au-pw"])).expect("second run is a no-op");

    // Each role reaches only its own database.
    for (user, pw, own, others) in [
        (
            "app_rw",
            "app-pw",
            "superfield_app",
            ["superfield_analytics", "superfield_audit"],
        ),
        (
            "analytics_w",
            "an-pw",
            "superfield_analytics",
            ["superfield_app", "superfield_audit"],
        ),
        (
            "audit_w",
            "au-pw",
            "superfield_audit",
            ["superfield_app", "superfield_analytics"],
        ),
    ] {
        assert!(login(&pg, user, pw, own).is_ok(), "{user} must reach {own}");
        for other in others {
            let e = login(&pg, user, pw, other)
                .err()
                .expect("cross-database login must fail");
            assert_eq!(e.sqlstate(), Some("42501"), "{user} -> {other}: {e}");
        }
        // Nor can it log in to the admin database, which is open to everyone by default.
        let e = login(&pg, user, pw, DATABASE)
            .err()
            .expect("a runtime role must not reach the admin database");
        assert_eq!(e.sqlstate(), Some("42501"), "{user} -> {DATABASE}: {e}");
    }

    // Runtime roles cannot escalate.
    let attrs = pg.psql("select string_agg(rolname || ':' || rolsuper::text || rolcreatedb::text || rolcreaterole::text, ',' order by rolname) from pg_roles where rolname in ('app_rw','analytics_w','audit_w')").unwrap();
    assert_eq!(
        attrs,
        "analytics_w:falsefalsefalse,app_rw:falsefalsefalse,audit_w:falsefalsefalse"
    );
}

#[test]
fn audit_role_can_only_insert() {
    let pg = melt_runtime::testpg::start();
    run(&plan(&pg, ["a", "b", "c"])).unwrap();

    // Layer two creates tables as admin. Default privileges then give audit_w INSERT only.
    let mut admin = login(&pg, USER, &pg.password, "superfield_audit").unwrap();
    admin
        .batch_execute("create table audit_log (id bigserial primary key, action text not null)")
        .unwrap();

    let mut audit = login(&pg, "audit_w", "c", "superfield_audit").unwrap();
    assert_eq!(
        audit
            .query(
                "insert into audit_log (action) values ($1)",
                &[Some("read")]
            )
            .unwrap()
            .affected(),
        Some(1)
    );
    for sql in [
        "update audit_log set action = 'x'",
        "delete from audit_log",
        "truncate audit_log",
        "select * from audit_log",
        "drop table audit_log",
        "alter table audit_log add column y int",
        "create table sneaky (x int)",
    ] {
        let e = audit
            .query(sql, &[])
            .err()
            .unwrap_or_else(|| panic!("must be denied: {sql}"));
        assert_eq!(e.sqlstate(), Some("42501"), "{sql}: {e}");
    }
    // The row is really there.
    assert_eq!(
        admin
            .query("select count(*)::int from audit_log", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("1")
    );

    // The app role has read-write on its own tables but cannot do DDL.
    let mut admin_app = login(&pg, USER, &pg.password, "superfield_app").unwrap();
    admin_app
        .batch_execute("create table things (id serial primary key, v text)")
        .unwrap();
    let mut app = login(&pg, "app_rw", "a", "superfield_app").unwrap();
    app.query("insert into things (v) values ($1)", &[Some("x")])
        .unwrap();
    app.query("update things set v = $1", &[Some("y")]).unwrap();
    assert_eq!(
        app.query("select v from things", &[]).unwrap().rows[0][0].as_deref(),
        Some("y")
    );
    app.query("delete from things", &[]).unwrap();
    assert_eq!(
        app.query("drop table things", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
    assert_eq!(
        app.query("create table sneaky (x int)", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
}

#[test]
fn rerun_rotates_passwords() {
    let pg = melt_runtime::testpg::start();
    run(&plan(&pg, ["old", "old", "old"])).unwrap();
    run(&plan(&pg, ["new", "new", "new"])).unwrap();
    assert!(login(&pg, "app_rw", "old", "superfield_app").is_err());
    assert!(login(&pg, "app_rw", "new", "superfield_app").is_ok());
}
