//! The migration runner against real Postgres.

use melt_core::Redacted;
use melt_data::migrate::{pending, run, status, Compat, MigrateError, Migration};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use std::time::Duration;

fn conn(pg: &TestPg) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DATABASE.into(),
        timeout: Some(Duration::from_secs(30)),
    })
    .unwrap()
}

const GOOD: Compat = Compat {
    no_breaking_column_change: true,
    new_columns_safe: true,
    constraints_accept_old_writes: true,
    backfill_nonblocking: true,
    rollback_note: "corrective migration drops the column",
};

fn ok(_: &mut Connection) -> Result<(), String> {
    Ok(())
}

fn table_exists(name: &str, c: &mut Connection) -> bool {
    c.query("select (to_regclass($1) is not null)::text", &[Some(name)])
        .unwrap()
        .rows[0][0]
        .as_deref()
        == Some("true")
}

fn expects_table_t(c: &mut Connection) -> Result<(), String> {
    if table_exists("t", c) {
        Ok(())
    } else {
        Err("table t is missing".into())
    }
}

fn expects_no_table_t(c: &mut Connection) -> Result<(), String> {
    if table_exists("t", c) {
        Err("table t already exists".into())
    } else {
        Ok(())
    }
}

fn always_fails(_: &mut Connection) -> Result<(), String> {
    Err("check refused".into())
}

fn m(id: &'static str, up: &'static [&'static str]) -> Migration {
    Migration {
        id,
        compat: GOOD,
        pre_check: ok,
        up,
        post_check: ok,
        transactional: true,
    }
}

#[test]
fn applies_in_order_records_and_is_a_no_op_the_second_time() {
    let pg = start();
    let mut c = conn(&pg);
    let list = [
        Migration {
            pre_check: expects_no_table_t,
            post_check: expects_table_t,
            ..m(
                "001_create_t",
                &["create table if not exists t (id int primary key)"],
            )
        },
        m(
            "002_add_name",
            &["alter table t add column if not exists name text"],
        ),
    ];
    let r = run(&mut c, &list).unwrap();
    assert_eq!(
        (r.applied.as_slice(), r.already_applied),
        (&["001_create_t", "002_add_name"][..], 0)
    );
    assert_eq!(status(&mut c).unwrap().len(), 2);
    let again = run(&mut c, &list).unwrap();
    assert_eq!((again.applied.len(), again.already_applied), (0, 2));
    assert!(pending(&mut c, &list).unwrap().is_empty());
}

#[test]
fn pending_lists_what_the_next_run_would_apply() {
    let pg = start();
    let mut c = conn(&pg);
    let first = [m("001_a", &["create table if not exists a (x int)"])];
    run(&mut c, &first).unwrap();
    let both = [
        m("001_a", &["create table if not exists a (x int)"]),
        m("002_b", &["create table if not exists b (x int)"]),
    ];
    let p = pending(&mut c, &both).unwrap();
    assert_eq!(p.iter().map(|m| m.id).collect::<Vec<_>>(), ["002_b"]);
}

#[test]
fn a_failed_pre_check_stops_the_run_and_records_nothing() {
    let pg = start();
    let mut c = conn(&pg);
    let list = [
        m("001_ok", &["create table if not exists first_ok (x int)"]),
        Migration {
            pre_check: always_fails,
            ..m(
                "002_blocked",
                &["create table if not exists never_made (x int)"],
            )
        },
        m(
            "003_after",
            &["create table if not exists also_never (x int)"],
        ),
    ];
    let e = run(&mut c, &list).unwrap_err();
    assert!(
        matches!(
            e,
            MigrateError::Failed {
                id: "002_blocked",
                step: "pre-check",
                ..
            }
        ),
        "{e}"
    );
    assert!(
        table_exists("first_ok", &mut c),
        "earlier migration stays applied"
    );
    assert!(!table_exists("never_made", &mut c) && !table_exists("also_never", &mut c));
    assert_eq!(
        status(&mut c).unwrap().keys().collect::<Vec<_>>(),
        ["001_ok"]
    );
}

#[test]
fn a_failed_post_check_rolls_back_and_can_be_retried_after_a_fix() {
    let pg = start();
    let mut c = conn(&pg);
    let broken = [Migration {
        post_check: always_fails,
        ..m("001_make_t", &["create table t (id int)"])
    }];
    let e = run(&mut c, &broken).unwrap_err();
    assert!(
        matches!(
            e,
            MigrateError::Failed {
                step: "post-check",
                ..
            }
        ),
        "{e}"
    );
    assert!(
        !table_exists("t", &mut c),
        "the transaction rolled the table back"
    );
    assert!(status(&mut c).unwrap().is_empty(), "not recorded");
    let fixed = [Migration {
        post_check: expects_table_t,
        ..m("001_make_t", &["create table t (id int)"])
    }];
    assert_eq!(run(&mut c, &fixed).unwrap().applied, ["001_make_t"]);
    assert!(table_exists("t", &mut c));
}

#[test]
fn a_failing_statement_rolls_back_the_whole_migration() {
    let pg = start();
    let mut c = conn(&pg);
    let list = [m(
        "001_half",
        &[
            "create table half_done (x int)",
            "select * from no_such_table",
        ],
    )];
    let e = run(&mut c, &list).unwrap_err();
    assert!(matches!(e, MigrateError::Failed { step: "up", .. }), "{e}");
    assert!(!table_exists("half_done", &mut c), "no partial migration");
    assert!(status(&mut c).unwrap().is_empty());
}

#[test]
fn non_transactional_migrations_can_use_concurrent_index_builds() {
    let pg = start();
    let mut c = conn(&pg);
    run(
        &mut c,
        &[m(
            "001_t",
            &["create table if not exists t (id int, k int)"],
        )],
    )
    .unwrap();
    let list = [
        m("001_t", &["create table if not exists t (id int, k int)"]),
        Migration {
            transactional: false,
            ..m(
                "002_idx",
                &["create index concurrently if not exists t_k on t (k)"],
            )
        },
    ];
    assert_eq!(run(&mut c, &list).unwrap().applied, ["002_idx"]);
    assert_eq!(
        c.query(
            "select count(*)::int from pg_indexes where indexname = 't_k'",
            &[]
        )
        .unwrap()
        .rows[0][0]
            .as_deref(),
        Some("1")
    );
}

#[test]
fn an_invalid_list_is_refused_before_the_database_is_touched() {
    let pg = start();
    let mut c = conn(&pg);
    let mut bad = m("001_x", &["select 1"]);
    bad.compat.backfill_nonblocking = false;
    let e = run(&mut c, &[bad]).unwrap_err();
    assert!(matches!(e, MigrateError::Invalid(_)), "{e}");
    assert!(
        !table_exists("schema_migrations", &mut c),
        "nothing was created, not even the bookkeeping table"
    );
}

#[test]
fn a_database_ahead_of_the_migrator_is_refused() {
    let pg = start();
    let mut c = conn(&pg);
    run(
        &mut c,
        &[m("001_a", &["select 1"]), m("002_b", &["select 1"])],
    )
    .unwrap();
    let older = [m("001_a", &["select 1"])];
    assert!(matches!(run(&mut c, &older), Err(MigrateError::UnknownApplied(id)) if id == "002_b"));
    assert!(matches!(
        pending(&mut c, &older),
        Err(MigrateError::UnknownApplied(_))
    ));
}

#[test]
fn a_new_migration_cannot_be_inserted_before_an_applied_one() {
    let pg = start();
    let mut c = conn(&pg);
    run(
        &mut c,
        &[m("001_a", &["select 1"]), m("003_c", &["select 1"])],
    )
    .unwrap();
    let list = [
        m("001_a", &["select 1"]),
        m("002_late", &["create table should_not_exist (id int)"]),
        m("003_c", &["select 1"]),
    ];
    assert!(matches!(
        pending(&mut c, &list),
        Err(MigrateError::Invalid(_))
    ));
    assert!(matches!(run(&mut c, &list), Err(MigrateError::Invalid(_))));
    assert!(!table_exists("should_not_exist", &mut c));
}

#[test]
fn only_one_migrator_runs_at_a_time() {
    let pg = start();
    let mut holder = conn(&pg);
    holder
        .query(
            "select pg_advisory_lock($1::bigint)",
            &[Some(&0x6d65_6c74_6d69_6772i64.to_string())],
        )
        .unwrap();
    let mut c = conn(&pg);
    assert!(matches!(
        run(&mut c, &[m("001_a", &["select 1"])]),
        Err(MigrateError::Locked)
    ));
    holder
        .query(
            "select pg_advisory_unlock($1::bigint)",
            &[Some(&0x6d65_6c74_6d69_6772i64.to_string())],
        )
        .unwrap();
    assert_eq!(
        run(&mut c, &[m("001_a", &["select 1"])]).unwrap().applied,
        ["001_a"]
    );
}

/// Expand, then contract: the old code keeps working between the two steps.
#[test]
fn expand_then_contract_keeps_old_code_working_in_between() {
    let pg = start();
    let mut c = conn(&pg);
    let base = m(
        "001_users",
        &["create table if not exists users (id serial primary key, fullname text not null)"],
    );
    let expand = m(
        "002_expand_split_name",
        &[
            "alter table users add column if not exists first_name text",
            "update users set first_name = split_part(fullname, ' ', 1) where first_name is null",
        ],
    );
    run(&mut c, &[base, expand]).unwrap();
    c.query(
        "insert into users (fullname) values ($1)",
        &[Some("Ada Lovelace")],
    )
    .unwrap();
    // Old code still writes only `fullname`. The new column is nullable, so the write succeeds.
    c.query(
        "insert into users (fullname) values ($1)",
        &[Some("Grace Hopper")],
    )
    .unwrap();
    assert_eq!(
        c.query(
            "select count(*)::int from users where first_name is null",
            &[]
        )
        .unwrap()
        .rows[0][0]
            .as_deref(),
        Some("2")
    );
}

/// Guards the helper itself: a helper that always says "missing" would make every negative assertion above pass for free.
#[test]
fn the_table_helper_can_say_yes_and_no() {
    let pg = start();
    let mut c = conn(&pg);
    assert!(!table_exists("nope", &mut c));
    c.batch_execute("create table yep (x int)").unwrap();
    assert!(table_exists("yep", &mut c));
}
