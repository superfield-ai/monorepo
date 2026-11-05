//! The W3C `traceparent` a task carries from its enqueuer to its worker, against real Postgres (feature
//! melt-queue-task-trace-context, `docs/design/scheduler.md`, "Trace context on tasks").
//!
//! - `enqueue` and `enqueue_in` under a span write its traceparent, and the claim shows it, so the worker's span can
//!   name the enqueuer's span as its parent.
//! - `enqueue_for_task` gives the child the caller's traceparent, or the parent row's when the caller has none.
//! - A schedule sweep starts one trace per tick: every task it fires carries the sweep span's traceparent.
//! - A malformed traceparent is dropped on enqueue and on claim, never trusted. The task is still enqueued.
//! - Defeat run: with the column dropped from the insert, the parent assertion fails.
//!
//! The worker half (the exported task span is the enqueuer's child) is
//! `crates/melt-worker/tests/telemetry_export.rs`. Postgres comes from `melt_runtime::testpg`. Evidence class:
//! ADVISORY (developer-host rootless Postgres).

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::schedules::NewSchedule;
use melt_queue::{apply, NewTask, Queue};
use melt_quic::TraceContext;
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;

/// 2026-11-04T00:00:00Z.
const T0: i64 = 1_793_750_400;
const AGENT: &str = "fetcher";
const POLL: &str = "poller";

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
        env
    }

    fn queue(&self) -> Queue {
        Queue::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        ))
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

    fn stored(&self, id: &str) -> Option<String> {
        self.admin()
            .query(
                "select traceparent from task_queue where id = $1::uuid",
                &[Some(id)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
    }
}

/// The span the claimed task names as its parent, as the worker reads it.
fn parent_of(traceparent: Option<&str>) -> TraceContext {
    TraceContext::parse(traceparent.expect("the claim carries a traceparent"))
        .expect("the claim's traceparent is well formed")
}

/// Enqueue under `span`, claim, and the claim names `span` as the parent: its trace id and its span id.
fn enqueue_and_claim_carry_the_enqueuers_span(q: &Queue) {
    let span = TraceContext::new_root();
    let header = span.traceparent();
    let p = json!({"doc_id": "d1"});
    let e = q
        .enqueue(&NewTask::new(AGENT, "get", &p, "k1").with_traceparent(Some(&header)))
        .unwrap();
    let c = q.claim(AGENT, "w1", 60).unwrap().unwrap();
    assert_eq!(c.id, e.id);
    let parent = parent_of(c.traceparent.as_deref());
    assert_eq!(
        parent.trace_id, span.trace_id,
        "the task joins the enqueuer's trace"
    );
    assert_eq!(
        parent.span_id, span.span_id,
        "the worker span's parent is the enqueuer's span"
    );
}

#[test]
fn an_enqueue_under_a_span_records_it_and_the_claim_shows_it() {
    let env = Env::new();
    let q = env.queue();
    enqueue_and_claim_carry_the_enqueuers_span(&q);

    // enqueue_in writes it too, in the caller's transaction.
    let span = TraceContext::new_root();
    let header = span.traceparent();
    let p = json!({"doc_id": "d2"});
    let mut admin = env.admin();
    let e = admin
        .transaction(|tx| {
            q.enqueue_in(
                tx,
                &NewTask::new(AGENT, "get", &p, "k2").with_traceparent(Some(&header)),
            )
        })
        .unwrap();
    assert_eq!(env.stored(&e.id), Some(header));
}

#[test]
fn an_enqueue_with_no_span_stays_none() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"doc_id": "d1"});
    let e = q.enqueue(&NewTask::new(AGENT, "get", &p, "k1")).unwrap();
    assert_eq!(env.stored(&e.id), None);
    assert_eq!(q.claim(AGENT, "w1", 60).unwrap().unwrap().traceparent, None);
}

#[test]
fn a_malformed_traceparent_is_dropped_never_trusted() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"doc_id": "d1"});
    let good = TraceContext::new_root().traceparent();
    let bad = [
        "".to_string(),
        "not a traceparent".to_string(),
        // Version ff is forbidden.
        format!("ff{}", &good[2..]),
        // All-zero trace id and span id.
        format!("00-{}-{}-01", "0".repeat(32), "1".repeat(16)),
        format!("00-{}-{}-01", "1".repeat(32), "0".repeat(16)),
        // Upper-case hex, a short span id, and a trailing field on version 00.
        good.to_ascii_uppercase(),
        format!("00-{}-{}-01", "a".repeat(32), "b".repeat(15)),
        format!("{good}-extra"),
        // A SQL comment breakout attempt.
        format!("00-{}-{}*/-01", "a".repeat(32), "b".repeat(14)),
    ];
    for (n, header) in bad.iter().enumerate() {
        let key = format!("bad-{n}");
        let e = q
            .enqueue(&NewTask::new(AGENT, "get", &p, &key).with_traceparent(Some(header)))
            .expect("a malformed traceparent does not refuse the task");
        assert_eq!(env.stored(&e.id), None, "{header:?} is not stored");
    }

    // A value written around the queue, straight into the column, is dropped on the way out too.
    let e = q
        .enqueue(&NewTask::new(AGENT, "get", &p, "planted"))
        .unwrap();
    env.admin()
        .query(
            "update task_queue set traceparent = 'planted-value', priority = 0 where id = $1::uuid",
            &[Some(&e.id)],
        )
        .unwrap();
    let c = q.claim(AGENT, "w1", 60).unwrap().unwrap();
    assert_eq!(c.id, e.id);
    assert_eq!(c.traceparent, None, "a planted value is never handed out");
}

#[test]
fn a_sweep_fired_task_starts_a_trace_from_the_sweep_span() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"feed_id": "f1"});
    for who in ["user-a", "user-b"] {
        q.create_schedule(
            &NewSchedule {
                created_by: who,
                agent_type: POLL,
                job_type: "poll",
                payload_template: &p,
                cron_expr: "every 300s",
                timezone: "UTC",
            },
            T0,
        )
        .unwrap();
    }
    let tick = q.sweep_schedules(T0 + 300).unwrap();
    assert_eq!(tick.fired.len(), 2);
    let sweep = parent_of(tick.traceparent.as_deref());
    for _ in 0..2 {
        let c = q.claim(POLL, "poll-worker", 60).unwrap().unwrap();
        let parent = parent_of(c.traceparent.as_deref());
        assert_eq!(
            parent, sweep,
            "every task of the tick is a child of its sweep span"
        );
    }

    // The next tick is a new trace.
    let next = q.sweep_schedules(T0 + 600).unwrap();
    assert_eq!(next.fired.len(), 2);
    assert_ne!(
        parent_of(next.traceparent.as_deref()).trace_id,
        sweep.trace_id
    );
}

#[test]
fn a_child_task_takes_the_callers_span_or_else_its_parents() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"feed_id": "f1"});
    q.create_schedule(
        &NewSchedule {
            created_by: "user-a",
            agent_type: POLL,
            job_type: "poll",
            payload_template: &p,
            cron_expr: "every 300s",
            timezone: "UTC",
        },
        T0,
    )
    .unwrap();
    let tick = q.sweep_schedules(T0 + 300).unwrap();
    let parent = q.claim(POLL, "poll-worker", 60).unwrap().unwrap();
    assert_eq!(parent.traceparent, tick.traceparent);

    // No span from the caller: the child stays in the parent's trace.
    let item = json!({"item_id": "i1"});
    let inherited = q
        .enqueue_for_task(
            &parent.id,
            &parent.token,
            &NewTask::new(AGENT, "get", &item, "i1"),
        )
        .unwrap();
    assert_eq!(env.stored(&inherited.id), tick.traceparent);

    // The caller's span, such as the worker's task span, wins when well formed.
    let task_span = parent_of(parent.traceparent.as_deref()).child();
    let header = task_span.traceparent();
    let named = q
        .enqueue_for_task(
            &parent.id,
            &parent.token,
            &NewTask::new(AGENT, "get", &item, "i2").with_traceparent(Some(&header)),
        )
        .unwrap();
    assert_eq!(env.stored(&named.id), Some(header));

    // A malformed caller value is dropped and the parent's is used.
    let dropped = q
        .enqueue_for_task(
            &parent.id,
            &parent.token,
            &NewTask::new(AGENT, "get", &item, "i3").with_traceparent(Some("garbage")),
        )
        .unwrap();
    assert_eq!(env.stored(&dropped.id), tick.traceparent);
}

/// Defeat run: with `traceparent` dropped from the insert, the claim names no parent and the parent assertion of
/// the enqueue test fails. Also covers the sweep: its fired task carries no traceparent.
#[test]
fn defeat_run_without_the_column_write_the_claim_names_no_parent() {
    let env = Env::new();
    let mut q = env.queue();
    q.defeat_enqueue_traceparent_for_test();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        enqueue_and_claim_carry_the_enqueuers_span(&q)
    }));
    assert!(
        r.is_err(),
        "the parent assertion must fail when the column is not written"
    );

    let p = json!({"feed_id": "f1"});
    q.create_schedule(
        &NewSchedule {
            created_by: "user-a",
            agent_type: POLL,
            job_type: "poll",
            payload_template: &p,
            cron_expr: "every 300s",
            timezone: "UTC",
        },
        T0,
    )
    .unwrap();
    assert_eq!(q.sweep_schedules(T0 + 300).unwrap().fired.len(), 1);
    let c = q.claim(POLL, "poll-worker", 60).unwrap().unwrap();
    assert_eq!(c.traceparent, None);
}
