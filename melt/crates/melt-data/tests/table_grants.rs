//! Per-table grants inside one application database: an evaluator that reads a snapshot, and an app role whose
//! history table is insert-only. Every refusal must be SQLSTATE 42501 (insufficient_privilege).

use melt_core::Redacted;
use melt_data::init::{
    grant_tables, run, Access, InitError, InitPlan, Rights, RoleSpec, TableGrant,
};
use melt_pg::{ConnectOptions, Connection, PgError};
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

fn grant(table: &str, rights: Rights) -> TableGrant {
    TableGrant {
        table: table.into(),
        rights,
    }
}

/// Roles and the one application database they share, named for this test.
struct World {
    db: String,
    app: RoleSpec,
    evaluator: RoleSpec,
    plan: InitPlan,
    admin_pw: String,
}

const APP_PW: &str = "app-pw";
const EVAL_PW: &str = "eval-pw";

fn world(pg: &Scope) -> World {
    let db = pg.name("superfield_grants");
    let app = RoleSpec {
        role: pg.name("app_tg"),
        database: db.clone(),
        access: Access::Tables(vec![
            grant("orders", Rights::ReadWrite),
            grant("order_history", Rights::InsertOnly),
        ]),
    };
    let evaluator = RoleSpec {
        role: pg.name("eval_tg"),
        database: db.clone(),
        access: Access::Tables(vec![grant("po_snapshot", Rights::ReadOnly)]),
    };
    let admin_pw = pg.password.clone();
    let plan = InitPlan {
        admin: opts(shared(), USER, &admin_pw, DATABASE),
        roles: vec![
            (app.clone(), Redacted::new(APP_PW.into())),
            (evaluator.clone(), Redacted::new(EVAL_PW.into())),
        ],
    };
    World {
        db,
        app,
        evaluator,
        plan,
        admin_pw,
    }
}

/// The admin creates the tables, as the layer-two job does, after layer one has made the roles.
fn create_tables(pg: &SharedPg, w: &World) {
    let mut admin = Connection::connect(&opts(pg, USER, &w.admin_pw, &w.db)).unwrap();
    admin
        .batch_execute(
            "create table orders (id int primary key, total int);
             create table order_history (id bigserial primary key, note text not null);
             create table po_lines (id int primary key, sku text);
             create table po_snapshot (id int primary key, sku text);
             insert into po_snapshot values (1, 'A-1');",
        )
        .unwrap();
}

fn as_role(pg: &SharedPg, role: &str, pw: &str, db: &str) -> Connection {
    Connection::connect(&opts(pg, role, pw, db)).unwrap()
}

/// The SQLSTATE of a refused statement. A statement that succeeds fails the test.
fn sqlstate<T>(r: Result<T, PgError>) -> Option<String> {
    match r {
        Ok(_) => panic!("the statement must be refused"),
        Err(e) => e.sqlstate().map(str::to_string),
    }
}

fn set_up(pg: &Scope) -> World {
    let w = world(pg);
    run(&w.plan).unwrap();
    create_tables(shared(), &w);
    grant_tables(&w.plan).unwrap();
    w
}

#[test]
fn evaluator_reads_the_snapshot_and_nothing_else() {
    let pg = shared().scope();
    let w = set_up(&pg);
    let mut eval = as_role(shared(), &w.evaluator.role, EVAL_PW, &w.db);

    let rows = eval
        .query("select count(*)::int from po_snapshot", &[])
        .unwrap();
    assert_eq!(rows.rows[0][0].as_deref(), Some("1"));

    assert_eq!(
        sqlstate(eval.batch_execute("select * from po_lines")).as_deref(),
        Some("42501"),
        "po_lines is not on the evaluator's list"
    );
    assert_eq!(
        sqlstate(eval.batch_execute("insert into po_snapshot values (2, 'B-2')")).as_deref(),
        Some("42501"),
        "the snapshot is read-only"
    );
}

#[test]
fn app_cannot_update_or_delete_its_insert_only_history() {
    let pg = shared().scope();
    let w = set_up(&pg);
    let mut app = as_role(shared(), &w.app.role, APP_PW, &w.db);

    // The sequence behind the serial key is granted, so a plain insert works.
    app.batch_execute("insert into order_history (note) values ('created')")
        .unwrap();
    app.batch_execute("insert into orders values (1, 10)")
        .unwrap();
    app.batch_execute("update orders set total = 11 where id = 1")
        .unwrap();

    assert_eq!(
        sqlstate(app.batch_execute("update order_history set note = 'edited'")).as_deref(),
        Some("42501")
    );
    assert_eq!(
        sqlstate(app.batch_execute("delete from order_history")).as_deref(),
        Some("42501")
    );
    assert_eq!(
        sqlstate(app.batch_execute("select * from order_history")).as_deref(),
        Some("42501"),
        "insert-only also means no read"
    );
}

#[test]
fn a_hand_made_grant_does_not_survive_a_re_run() {
    let pg = shared().scope();
    let w = set_up(&pg);
    let mut admin = Connection::connect(&opts(shared(), USER, &w.admin_pw, &w.db)).unwrap();
    admin
        .batch_execute(&format!(
            "grant update on order_history to \"{}\"",
            w.app.role
        ))
        .unwrap();
    let mut app = as_role(shared(), &w.app.role, APP_PW, &w.db);
    app.batch_execute("update order_history set note = 'x'")
        .expect("the hand-made grant works until the next run");
    drop(app);

    run(&w.plan).unwrap();
    grant_tables(&w.plan).unwrap();
    let mut app = as_role(shared(), &w.app.role, APP_PW, &w.db);
    assert_eq!(
        sqlstate(app.batch_execute("update order_history set note = 'x'")).as_deref(),
        Some("42501")
    );
}

#[test]
fn a_table_that_does_not_exist_yet_is_refused_not_skipped() {
    let pg = shared().scope();
    let w = world(&pg);
    run(&w.plan).unwrap();
    // No tables yet, so the layer-two job has not run.
    match grant_tables(&w.plan) {
        Err(InitError::MissingTable(t)) => assert_eq!(t, "orders"),
        other => panic!("expected MissingTable, got {other:?}"),
    }
}
