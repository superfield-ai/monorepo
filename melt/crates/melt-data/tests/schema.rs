//! Layer two against real Postgres, then used as the app role.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_data::schema::apply_app;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn setup(pg: &Scope) -> (Connection, Connection) {
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    let mut admin =
        Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    apply_app(&mut admin).unwrap();
    let app = Connection::connect(&opts(
        pg,
        &pg.name("app_rw"),
        "pw",
        &pg.name("superfield_app"),
    ))
    .unwrap();
    (admin, app)
}

#[test]
fn graph_tables_work_for_the_app_role_and_rerun_is_safe() {
    let pg = shared().scope();
    let (mut admin, mut app) = setup(&pg);
    apply_app(&mut admin).expect("second apply is a no-op");

    // New type is a row, not a table.
    app.query(
        "insert into entity_types (type, schema) values ($1, $2::jsonb)",
        &[Some("customer"), Some(r#"{"type":"object"}"#)],
    )
    .unwrap();
    let id = app
        .query(
            "insert into entities (type, properties) values ($1, $2::jsonb) returning id::text",
            &[Some("customer"), Some(r#"{"name":"Ada"}"#)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(id.len(), 36);
    let got = app
        .query(
            "select properties->>'name', version::text from entities where id = $1::uuid",
            &[Some(&id)],
        )
        .unwrap();
    assert_eq!(got.rows[0], vec![Some("Ada".into()), Some("1".into())]);

    // Unknown types are refused by the database itself.
    let e = app
        .query("insert into entities (type) values ($1)", &[Some("ghost")])
        .err()
        .unwrap();
    assert_eq!(e.sqlstate(), Some("23503"));

    // Relations need real endpoints and disappear with them.
    let other = app
        .query(
            "insert into entities (type) values ($1) returning id::text",
            &[Some("customer")],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    app.query(
        "insert into relations (source_id, target_id, type) values ($1::uuid, $2::uuid, $3)",
        &[Some(&id), Some(&other), Some("refers")],
    )
    .unwrap();
    let bad = "00000000-0000-0000-0000-000000000000";
    assert_eq!(
        app.query(
            "insert into relations (source_id, target_id, type) values ($1::uuid, $2::uuid, $3)",
            &[Some(&id), Some(bad), Some("x")]
        )
        .err()
        .unwrap()
        .sqlstate(),
        Some("23503")
    );
    app.query("delete from entities where id = $1::uuid", &[Some(&other)])
        .unwrap();
    assert_eq!(
        app.query("select count(*)::int from relations", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("0")
    );

    // A sensitive property list needs a key id.
    let e = app
        .query(
            "insert into entity_types (type, schema, sensitive) values ($1, '{}', array['ssn'])",
            &[Some("person")],
        )
        .err()
        .unwrap();
    assert_eq!(e.sqlstate(), Some("23514"));
    assert!(app.query("insert into entity_types (type, schema, sensitive, kms_key_id) values ($1, '{}', array['ssn'], $2)", &[Some("person"), Some("key-person")]).is_ok());

    // Version cannot go below one.
    assert_eq!(
        app.query("update entities set version = 0", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("23514")
    );

    // The app role still cannot change the schema.
    assert_eq!(
        app.query("alter table entities add column x int", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
    assert_eq!(
        app.query("drop table relations", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("42501")
    );
}

#[test]
fn other_roles_cannot_touch_the_graph() {
    let pg = shared().scope();
    let _ = setup(&pg);
    // analytics_w and audit_w cannot even connect to the app database.
    for u in [pg.name("analytics_w"), pg.name("audit_w")] {
        let e = Connection::connect(&opts(&pg, &u, "pw", &pg.name("superfield_app")))
            .err()
            .unwrap();
        assert_eq!(e.sqlstate(), Some("42501"), "{u}");
    }
}
