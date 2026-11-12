//! The dead-task notice against real Postgres (docs/design/scheduler.md, "Dead tasks").
//!
//! - A task that uses up its attempts in `Queue::fail` emits one notice naming the task id, job type and
//!   `created_by`. A terminal failure emits one too.
//! - A claim that expires past the task's attempts emits the same notice from `Queue::sweep`. A requeue emits none.
//! - A product takes every notice once through `Queue::take_dead_tasks`, with no read of `task_queue`. A take inside
//!   a rolled-back transaction leaves the notices for the next take.
//! - Defeat run: `Queue::defeat_sweep_dead_notice_for_test` drops the notice from the claim-expiry path, and the
//!   claim-expiry assertion fails.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use melt_queue::{apply, DeadCause, DeadTask, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
use std::sync::Arc;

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
        for _ in 0..2 {
            apply(
                &mut Connection::connect(&opts(
                    &pg,
                    USER,
                    &pg.password,
                    &pg.name("superfield_app"),
                ))
                .unwrap(),
            )
            .expect("applying twice is a no-op");
        }
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env { pg }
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

    fn audit(&self) -> AuditLog {
        AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [1u8; 32])]).unwrap()),
        )
    }

    fn sql(&self, sql: &str) {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .batch_execute(sql)
        .unwrap();
    }

    fn expire(&self, id: &str) {
        self.sql(&format!(
            "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
        ));
    }

    fn wake(&self, id: &str) {
        self.sql(&format!(
            "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
        ));
    }
}

const AGENT: &str = "ingest";

fn add(q: &Queue, key: &str, max_attempts: u8, created_by: Option<&str>) -> String {
    let payload = json!({ "doc_id": key });
    let mut t = NewTask::new(AGENT, "fetch_page", &payload, key).with_created_by(created_by);
    t.max_attempts = max_attempts;
    q.enqueue(&t).unwrap().id
}

fn one(notices: Vec<DeadTask>) -> DeadTask {
    assert_eq!(notices.len(), 1, "exactly one notice: {notices:?}");
    notices.into_iter().next().unwrap()
}

#[test]
fn a_task_that_exhausts_its_attempts_emits_one_dead_task_notice() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "exhaust", 2, Some("user-a"));

    let c = q.claim(AGENT, "w", 60).unwrap().unwrap();
    assert!(!q.fail(&id, &c.token, "boom 1", false).unwrap());
    assert!(
        q.take_dead_tasks(AGENT, 10).unwrap().is_empty(),
        "a retry is not a death"
    );
    env.wake(&id);
    let c = q.claim(AGENT, "w", 60).unwrap().unwrap();
    assert!(q.fail(&id, &c.token, "boom 2", false).unwrap());

    let n = one(q.take_dead_tasks(AGENT, 10).unwrap());
    assert_eq!(n.task_id, id);
    assert_eq!(n.agent_type, AGENT);
    assert_eq!(n.job_type, "fetch_page");
    assert_eq!(n.created_by.as_deref(), Some("user-a"));
    assert_eq!(n.cause, DeadCause::Failed);
    assert!(
        n.dead_at.ends_with('Z') && n.dead_at.contains('T'),
        "{}",
        n.dead_at
    );
    assert!(
        q.take_dead_tasks(AGENT, 10).unwrap().is_empty(),
        "a taken notice is never handed out again"
    );
}

#[test]
fn a_terminal_failure_emits_one_notice_and_a_task_no_person_caused_names_none() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "terminal", 5, None);
    let c = q.claim(AGENT, "w", 60).unwrap().unwrap();
    assert!(q.fail(&id, &c.token, "422", true).unwrap());
    let n = one(q.take_dead_tasks(AGENT, 10).unwrap());
    assert_eq!(
        (n.task_id.as_str(), n.cause),
        (id.as_str(), DeadCause::Terminal)
    );
    assert_eq!(n.created_by, None);
}

/// Claim-expiry case: a task with one attempt whose claim expires goes dead in the sweep. Returns the notices a
/// product then takes.
fn claim_expiry_case(env: &Env, q: &Queue, key: &str) -> (String, Vec<DeadTask>) {
    let id = add(q, key, 1, Some("user-b"));
    let c = q.claim(AGENT, "crashed", 60).unwrap().unwrap();
    assert_eq!(c.id, id);
    env.expire(&id);
    let report = q.sweep(&env.audit()).unwrap();
    assert_eq!((report.requeued, report.dead), (0, 1));
    (id, q.take_dead_tasks(AGENT, 10).unwrap())
}

#[test]
fn a_claim_that_expires_past_max_attempts_emits_the_same_notice() {
    let env = Env::new();
    let q = env.queue();

    // An expiry with attempts left requeues, and emits nothing.
    let live = add(&q, "requeued", 3, Some("user-b"));
    q.claim(AGENT, "w", 60).unwrap().unwrap();
    env.expire(&live);
    assert_eq!(q.sweep(&env.audit()).unwrap().requeued, 1);
    assert!(q.take_dead_tasks(AGENT, 10).unwrap().is_empty());
    env.sql(&format!("delete from task_queue where id = '{live}'"));

    let (id, notices) = claim_expiry_case(&env, &q, "expired");
    let n = one(notices);
    assert_eq!(n.task_id, id);
    assert_eq!(n.job_type, "fetch_page");
    assert_eq!(n.created_by.as_deref(), Some("user-b"));
    assert_eq!(n.cause, DeadCause::ClaimExpired);
    assert_eq!(
        q.sweep(&env.audit()).unwrap(),
        Default::default(),
        "a second sweep finds nothing and emits nothing"
    );
    assert!(q.take_dead_tasks(AGENT, 10).unwrap().is_empty());
}

#[test]
fn defeat_run_without_the_claim_expiry_notice_the_expiry_case_fails() {
    let env = Env::new();
    let mut q = env.queue();
    q.defeat_sweep_dead_notice_for_test();
    let (_, notices) = claim_expiry_case(&env, &q, "defeated");
    assert!(
        notices.is_empty(),
        "with the notice dropped from the sweep, the expiry case sees no notice and its assertion fails"
    );
}

#[test]
fn every_dead_task_is_found_once_per_agent_type_and_a_rolled_back_take_leaves_it() {
    let env = Env::new();
    let q = env.queue();
    let mut ids = Vec::new();
    for i in 0..3 {
        let id = add(&q, &format!("many-{i}"), 1, None);
        let c = q.claim(AGENT, "w", 60).unwrap().unwrap();
        assert!(q.fail(&id, &c.token, "boom", false).unwrap());
        ids.push(id);
    }
    // Another agent type's notice is not this product's.
    let other = q
        .enqueue(&NewTask::new("other", "x", &json!({}), "other"))
        .unwrap()
        .id;
    let c = q.claim("other", "w", 60).unwrap().unwrap();
    assert!(q.fail(&other, &c.token, "boom", true).unwrap());

    // A take whose transaction rolls back takes nothing.
    let mut conn = Connection::connect(&env.app_opts()).unwrap();
    let r: Result<(), QueueError> = conn.transaction(|tx| {
        let got = q.take_dead_tasks_in(tx, AGENT, 2)?;
        assert_eq!(got.len(), 2);
        Err(QueueError::Pg(PgError::Protocol("cleanup failed".into())))
    });
    assert!(r.is_err());

    // A committed take in pages of two finds all three, once.
    let mut seen = Vec::new();
    loop {
        let page = conn
            .transaction(|tx| q.take_dead_tasks_in(tx, AGENT, 2))
            .unwrap();
        if page.is_empty() {
            break;
        }
        seen.extend(page.into_iter().map(|n| n.task_id));
    }
    seen.sort();
    ids.sort();
    assert_eq!(seen, ids);
    assert_eq!(one(q.take_dead_tasks("other", 10).unwrap()).task_id, other);
}

#[test]
fn a_take_refuses_bad_input() {
    let env = Env::new();
    let q = env.queue();
    for (agent, limit) in [("Bad-Type", 1), (AGENT, 0), (AGENT, 501)] {
        assert!(matches!(
            q.take_dead_tasks(agent, limit),
            Err(QueueError::Invalid(_))
        ));
    }
}
