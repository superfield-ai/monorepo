//! The init job against real Postgres: roles, databases, and the insert-only audit role.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{shared, Scope, SharedPg, DATABASE, USER};

fn opts(pg: &SharedPg, user: &str, password: &str, db: &str) -> ConnectOptions {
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

fn plan(pg: &Scope, passwords: [&str; 3]) -> InitPlan {
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .zip(passwords)
        .map(|(r, p)| (r, Redacted::new(p.to_string())))
        .collect();
    InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    }
}

fn login(pg: &SharedPg, user: &str, pw: &str, db: &str) -> Result<Connection, melt_pg::PgError> {
    Connection::connect(&opts(pg, user, pw, db))
}

/// The three roles and their databases, named for this test.
struct Names {
    app: (String, String),
    analytics: (String, String),
    audit: (String, String),
}

fn names(pg: &Scope) -> Names {
    let n = |r: &str, d: &str| (pg.name(r), pg.name(d));
    Names {
        app: n("app_rw", "superfield_app"),
        analytics: n("analytics_w", "superfield_analytics"),
        audit: n("audit_w", "superfield_audit"),
    }
}

#[test]
fn init_creates_separated_roles_and_is_idempotent() {
    let pg = shared().scope();
    let n = names(&pg);
    run(&plan(&pg, ["app-pw", "an-pw", "au-pw"])).unwrap();
    run(&plan(&pg, ["app-pw", "an-pw", "au-pw"])).expect("second run is a no-op");

    // Each role reaches only its own database.
    for (user, pw, own, others) in [
        ("app-pw", &n.app, [&n.analytics, &n.audit]),
        ("an-pw", &n.analytics, [&n.app, &n.audit]),
        ("au-pw", &n.audit, [&n.app, &n.analytics]),
    ]
    .map(|(pw, me, others)| (&me.0, pw, &me.1, others.map(|o| &o.1)))
    {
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
    let attrs = pg.psql(&format!("select string_agg(split_part(rolname, '_{sfx}', 1) || ':' || rolsuper::text || rolcreatedb::text || rolcreaterole::text, ',' order by rolname) from pg_roles where rolname like '%\\_{sfx}'", sfx = pg.suffix)).unwrap();
    assert_eq!(
        attrs,
        "analytics_w:falsefalsefalse,app_rw:falsefalsefalse,audit_w:falsefalsefalse"
    );
}

#[test]
fn audit_role_can_only_insert() {
    let pg = shared().scope();
    let n = names(&pg);
    run(&plan(&pg, ["a", "b", "c"])).unwrap();

    // Layer two creates tables as admin. Default privileges then give audit_w INSERT only.
    let mut admin = login(&pg, USER, &pg.password, &n.audit.1).unwrap();
    admin
        .batch_execute("create table audit_log (id bigserial primary key, action text not null)")
        .unwrap();

    let mut audit = login(&pg, &n.audit.0, "c", &n.audit.1).unwrap();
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
    let mut admin_app = login(&pg, USER, &pg.password, &n.app.1).unwrap();
    admin_app
        .batch_execute("create table things (id serial primary key, v text)")
        .unwrap();
    let mut app = login(&pg, &n.app.0, "a", &n.app.1).unwrap();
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
    let pg = shared().scope();
    let n = names(&pg);
    run(&plan(&pg, ["old", "old", "old"])).unwrap();
    run(&plan(&pg, ["new", "new", "new"])).unwrap();
    assert!(login(&pg, &n.app.0, "old", &n.app.1).is_err());
    assert!(login(&pg, &n.app.0, "new", &n.app.1).is_ok());
}

/// What two tests that run at once in one cluster must satisfy: each role reaches its own database and the other
/// test's database refuses it. Panics with the first breach.
fn assert_apart(
    pg: &SharedPg,
    a: &[melt_data::init::RoleSpec; 3],
    b: &[melt_data::init::RoleSpec; 3],
) {
    for (mine, theirs) in [(a, b), (b, a)] {
        for (m, t) in mine.iter().zip(theirs) {
            assert!(
                login(pg, &m.role, "pw", &m.database).is_ok(),
                "{} must reach its own database {}",
                m.role,
                m.database
            );
            let e = login(pg, &m.role, "pw", &t.database)
                .err()
                .unwrap_or_else(|| {
                    panic!("{} reached {}, another test's database", m.role, t.database)
                });
            assert_eq!(
                e.sqlstate(),
                Some("42501"),
                "{} -> {}: {e}",
                m.role,
                t.database
            );
        }
    }
}

fn init_with(pg: &SharedPg, roles: [melt_data::init::RoleSpec; 3]) {
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles: roles
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect(),
    })
    .unwrap();
}

fn count_named(pg: &SharedPg, suffix: &str) -> (String, String) {
    let one = |sql: String| pg.psql(&sql).unwrap();
    (
        one(format!(
            "select count(*) from pg_roles where rolname like '%\\_{suffix}'"
        )),
        one(format!(
            "select count(*) from pg_database where datname like '%\\_{suffix}'"
        )),
    )
}

#[test]
fn two_tests_in_one_cluster_cannot_reach_each_others_roles_or_databases() {
    // Both run at once, each in a scope of its own, on the one cluster of this binary.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let pg = shared().scope();
                let mine = default_roles_for(&pg.suffix);
                init_with(&pg, mine.clone());
                barrier.wait();
                (pg, mine)
            })
        })
        .collect();
    let [(pg_a, a), (pg_b, b)]: [_; 2] = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_ne!(pg_a.suffix, pg_b.suffix);
    assert_apart(&pg_a, &a, &b);
    // Each sees exactly its own three roles and three databases under its suffix.
    assert_eq!(count_named(&pg_a, &pg_a.suffix), ("3".into(), "3".into()));

    // Ending one test takes its names and nothing of the other's. Ending it again is a no-op.
    let (sa, sb) = (pg_a.suffix.clone(), pg_b.suffix.clone());
    drop(pg_a);
    shared().drop_suffixed(&sa);
    assert_eq!(count_named(&pg_b, &sa), ("0".into(), "0".into()));
    assert_eq!(count_named(&pg_b, &sb), ("3".into(), "3".into()));
    assert!(login(&pg_b, &b[0].role, "pw", &b[0].database).is_ok());
}

#[test]
fn a_scope_cleans_up_after_a_test_that_stopped_halfway() {
    let pg = shared().scope();
    let suffix = pg.suffix.clone();
    // A crashed test: the roles exist, one database is gone, the rest is there.
    init_with(&pg, default_roles_for(&suffix));
    pg.psql(&format!("drop database superfield_audit_{suffix}"))
        .unwrap();
    drop(pg);
    assert_eq!(count_named(shared(), &suffix), ("0".into(), "0".into()));
}

#[test]
fn defeat_run_a_fixed_name_shared_by_two_tests_fails_the_isolation_check() {
    // The mistake the suffix prevents: both tests use the same fixed names. The check must then fail.
    let pg = shared().scope();
    let fixed = format!("fixed{}", pg.suffix);
    let (a, b) = (default_roles_for(&fixed), default_roles_for(&fixed));
    init_with(&pg, a.clone());
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| assert_apart(&pg, &a, &b)));
    pg.drop_suffixed(&fixed);
    assert!(
        result.is_err(),
        "two tests with one fixed name must not pass the isolation check"
    );
}
