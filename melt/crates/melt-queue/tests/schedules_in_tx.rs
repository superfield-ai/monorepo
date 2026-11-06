//! `Queue::create_schedule_in` and `Queue::set_schedule_enabled_in` against real Postgres (feature
//! `melt-queue-schedule-writes-in-caller-tx`): an app's audit row and the schedule change it records commit together,
//! and a rolled-back caller transaction leaves neither.
//!
//! Postgres comes from `melt_runtime::testpg`. Evidence class: ADVISORY (developer-host rootless Postgres).
//! Defeat run: `defeat_run_a_schedule_write_on_its_own_connection_survives_the_rollback` turns on
//! `Queue::defeat_schedule_writes_in_caller_tx_for_test`, which makes the `_in` calls open their own connection, and
//! shows the schedule change outlives the caller's rollback.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::escape::quote_ident;
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use melt_queue::schedules::NewSchedule;
use melt_queue::{apply, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};

/// 2026-11-04T00:00:00Z, a multiple of 300.
const T0: i64 = 1_793_750_400;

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

struct Env {
    pg: Scope,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let env = Env { pg };
        apply(&mut env.admin()).unwrap();
        let app_role = quote_ident(&env.pg.name("app_rw")).unwrap();
        env.admin()
            .batch_execute(&format!(
                "create table app_audit (id text primary key, action text not null);
                 grant select, insert on app_audit to {app_role}"
            ))
            .unwrap();
        env
    }

    fn app_opts(&self) -> ConnectOptions {
        opts(
            &self.pg,
            &self.pg.name("app_rw"),
            "pw",
            &self.pg.name("superfield_app"),
        )
    }

    fn queue(&self) -> Queue {
        Queue::new(Pool::new(self.app_opts(), 4))
    }

    /// The app's own connection, on which it opens the transaction.
    fn app(&self) -> Connection {
        Connection::connect(&self.app_opts()).unwrap()
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn scalar(&self, sql: &str, params: &[Option<&str>]) -> String {
        self.admin().query(sql, params).unwrap().rows[0][0]
            .clone()
            .unwrap()
    }

    fn audits(&self, id: &str) -> i64 {
        self.scalar(
            "select count(*)::text from app_audit where id = $1",
            &[Some(id)],
        )
        .parse()
        .unwrap()
    }

    fn schedules_by(&self, who: &str) -> i64 {
        self.scalar(
            "select count(*)::text from cron_schedules where created_by = $1",
            &[Some(who)],
        )
        .parse()
        .unwrap()
    }

    fn enabled(&self, id: &str) -> bool {
        self.scalar(
            "select enabled::text from cron_schedules where id = $1::uuid",
            &[Some(id)],
        ) == "true"
    }
}

fn payload() -> Value {
    json!({"report_id": "r-1"})
}

fn schedule<'a>(who: &'a str, p: &'a Value) -> NewSchedule<'a> {
    NewSchedule {
        created_by: who,
        agent_type: "etl",
        job_type: "nightly.recompute",
        payload_template: p,
        cron_expr: "every 300s",
        timezone: "UTC",
    }
}

fn audit(tx: &mut melt_pg::Transaction<'_>, id: &str, action: &str) -> Result<(), PgError> {
    tx.query(
        "insert into app_audit (id, action) values ($1, $2)",
        &[Some(id), Some(action)],
    )
    .map(|_| ())
}

fn fault() -> QueueError {
    QueueError::Pg(PgError::Protocol(
        "injected fault after the schedule write".into(),
    ))
}

#[test]
fn create_schedule_in_and_its_audit_row_commit_together() {
    let env = Env::new();
    let q = env.queue();
    let p = payload();
    let mut app = env.app();
    let id = app
        .transaction(|tx| {
            let id = q.create_schedule_in(tx, &schedule("user-a", &p), T0)?;
            audit(tx, "a1", "schedule.create")?;
            assert_eq!(
                env.schedules_by("user-a"),
                0,
                "the schedule is not visible outside the transaction before commit"
            );
            Ok::<_, QueueError>(id)
        })
        .unwrap();
    assert_eq!(env.schedules_by("user-a"), 1);
    assert_eq!(env.audits("a1"), 1);
    assert!(env.enabled(&id));
}

#[test]
fn a_rolled_back_create_schedule_in_leaves_neither_the_schedule_nor_the_audit_row() {
    let env = Env::new();
    let q = env.queue();
    let p = payload();
    let mut app = env.app();
    let r: Result<(), QueueError> = app.transaction(|tx| {
        q.create_schedule_in(tx, &schedule("user-b", &p), T0)?;
        audit(tx, "b1", "schedule.create")?;
        Err(fault())
    });
    assert!(r.is_err());
    assert_eq!(env.schedules_by("user-b"), 0, "the schedule rolled back");
    assert_eq!(env.audits("b1"), 0, "the audit row rolled back");
}

#[test]
fn set_schedule_enabled_in_commits_with_its_audit_row_and_a_rollback_leaves_neither() {
    let env = Env::new();
    let q = env.queue();
    let p = payload();
    let id = q.create_schedule(&schedule("user-c", &p), T0).unwrap();
    assert!(env.enabled(&id), "the existing pooled create still works");

    let mut app = env.app();
    let r: Result<(), QueueError> = app.transaction(|tx| {
        q.set_schedule_enabled_in(tx, &id, false, T0 + 1)?;
        audit(tx, "c1", "schedule.disable")?;
        Err(fault())
    });
    assert!(r.is_err());
    assert!(env.enabled(&id), "the disable rolled back");
    assert_eq!(env.audits("c1"), 0);

    app.transaction(|tx| {
        q.set_schedule_enabled_in(tx, &id, false, T0 + 1)?;
        audit(tx, "c2", "schedule.disable")?;
        Ok::<_, QueueError>(())
    })
    .unwrap();
    assert!(!env.enabled(&id));
    assert_eq!(env.audits("c2"), 1);

    // The existing pooled call still works.
    q.set_schedule_enabled(&id, true, T0 + 2).unwrap();
    assert!(env.enabled(&id));
}

#[test]
fn the_in_calls_refuse_what_the_pooled_calls_refuse_and_write_nothing() {
    let env = Env::new();
    let q = env.queue();
    let p = payload();
    let mut app = env.app();

    let r = app.transaction(|tx| q.create_schedule_in(tx, &schedule("  ", &p), T0));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    assert!(matches!(
        q.create_schedule(&schedule("  ", &p), T0),
        Err(QueueError::Invalid(_))
    ));

    let mut bad = schedule("user-d", &p);
    bad.cron_expr = "0 * * * *";
    let r = app.transaction(|tx| q.create_schedule_in(tx, &bad, T0));
    assert!(matches!(r, Err(QueueError::Invalid(_))));

    let pii = json!({"email": "x"});
    let r = app.transaction(|tx| q.create_schedule_in(tx, &schedule("user-d", &pii), T0));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    assert_eq!(env.schedules_by("user-d"), 0);

    let r = app.transaction(|tx| q.set_schedule_enabled_in(tx, "not-a-uuid", true, T0));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    let missing = "00000000-0000-0000-0000-000000000000";
    let r = app.transaction(|tx| q.set_schedule_enabled_in(tx, missing, true, T0));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    assert!(matches!(
        q.set_schedule_enabled(missing, true, T0),
        Err(QueueError::Invalid(_))
    ));
}

#[test]
fn defeat_run_a_schedule_write_on_its_own_connection_survives_the_rollback() {
    let env = Env::new();
    let mut q = env.queue();
    q.defeat_schedule_writes_in_caller_tx_for_test();
    let p = payload();
    let mut app = env.app();
    let r: Result<(), QueueError> = app.transaction(|tx| {
        q.create_schedule_in(tx, &schedule("user-e", &p), T0)?;
        audit(tx, "e1", "schedule.create")?;
        Err(fault())
    });
    assert!(r.is_err());
    assert_eq!(env.audits("e1"), 0, "the audit row rolled back");
    assert_eq!(
        env.schedules_by("user-e"),
        1,
        "defeated: the schedule was committed on its own connection and outlived the caller's rollback, \
         which is the split the real create_schedule_in prevents"
    );
}
