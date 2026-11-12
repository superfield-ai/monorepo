//! The task queue against real Postgres.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::registry::{ActivityReport, Registration, ReportedState, WorkerState};
use melt_queue::{apply, listen, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .expect("applying twice is a no-op");
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env { pg }
    }

    fn queue(&self) -> Queue {
        Queue::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            12,
        ))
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

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn sql(&self, sql: &str) {
        self.admin().batch_execute(sql).unwrap();
    }

    fn status_of(&self, id: &str) -> String {
        self.admin()
            .query(
                "select status from task_queue where id = $1::uuid",
                &[Some(id)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
    }
}

fn add(q: &Queue, agent: &str, key: &str) -> String {
    q.enqueue(&NewTask::new(agent, "work", &json!({"doc_id": key}), key))
        .unwrap()
        .id
}

#[test]
fn enqueue_is_idempotent_on_the_key() {
    let env = Env::new();
    let q = env.queue();
    let a = q
        .enqueue(&NewTask::new(
            "coder",
            "index",
            &json!({"doc_id": "d1"}),
            "import:d1",
        ))
        .unwrap();
    let b = q
        .enqueue(&NewTask::new(
            "coder",
            "index",
            &json!({"doc_id": "d1"}),
            "import:d1",
        ))
        .unwrap();
    assert!(a.created && !b.created);
    assert_eq!(a.id, b.id, "a duplicate returns the existing task");
    let n = env
        .admin()
        .query("select count(*)::text from task_queue", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(n.as_deref(), Some("1"));
    // Racing duplicates: still one task.
    let q = Arc::new(q);
    let ids: Vec<String> = (0..8)
        .map(|_| {
            let q = q.clone();
            std::thread::spawn(move || {
                q.enqueue(&NewTask::new(
                    "coder",
                    "index",
                    &json!({"doc_id": "d2"}),
                    "import:d2",
                ))
                .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .map(|e| e.id)
        .collect();
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 1);
}

#[test]
fn identical_keys_for_different_agent_types_create_distinct_tasks() {
    let env = Env::new();
    let q = env.queue();
    let coder = q
        .enqueue(&NewTask::new(
            "coder",
            "work",
            &json!({"doc_id": "a"}),
            "shared-key",
        ))
        .unwrap();
    let analyst = q
        .enqueue(&NewTask::new(
            "analyst",
            "work",
            &json!({"doc_id": "b"}),
            "shared-key",
        ))
        .unwrap();
    assert!(coder.created && analyst.created);
    assert_ne!(coder.id, analyst.id);
    let repeat = q
        .enqueue(&NewTask::new(
            "analyst",
            "work",
            &json!({"doc_id": "b"}),
            "shared-key",
        ))
        .unwrap();
    assert!(!repeat.created);
    assert_eq!(repeat.id, analyst.id);
}

#[test]
fn personal_data_and_bad_shapes_never_reach_the_table() {
    let env = Env::new();
    let q = env.queue();
    for (n, payload) in [
        json!({"email": "a@b.c"}),
        json!({"x": {"ssn": "1"}}),
        json!("s"),
    ]
    .iter()
    .enumerate()
    {
        assert!(matches!(
            q.enqueue(&NewTask::new("coder", "w", payload, &format!("k{n}"))),
            Err(QueueError::Invalid(_))
        ));
    }
    assert!(q
        .enqueue(&NewTask::new("Bad Type", "w", &json!({}), "k"))
        .is_err());
    assert!(q
        .enqueue(&NewTask::new("coder", "bad job!", &json!({}), "k"))
        .is_err());
    assert!(q
        .enqueue(&NewTask::new("coder", "w", &json!({}), ""))
        .is_err());
    let t_payload = json!({});
    let mut t = NewTask::new("coder", "w", &t_payload, "k");
    t.max_attempts = 21;
    assert!(q.enqueue(&t).is_err());
    let n = env
        .admin()
        .query("select count(*)::text from task_queue", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(n.as_deref(), Some("0"));
}

#[test]
fn the_database_itself_refuses_a_bad_agent_type_or_status() {
    let env = Env::new();
    let mut app = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    assert_eq!(app.query("insert into task_queue (agent_type, job_type, idempotency_key) values ('BAD', 'w', 'k')", &[]).err().unwrap().sqlstate(), Some("23514"));
    add(&env.queue(), "coder", "ok");
    assert_eq!(
        app.query("update task_queue set status = 'cancelled'", &[])
            .err()
            .unwrap()
            .sqlstate(),
        Some("23514"),
        "there is no cancel state"
    );
}

#[test]
fn claims_go_by_priority_then_age_and_only_within_the_agent_type() {
    let env = Env::new();
    let q = env.queue();
    let p = |prio: u16| json!({"prio": prio});
    let low_payload = json!({"doc_id": "low"});
    let mut low = NewTask::new("coder", "w", &low_payload, "low");
    low.priority = 500;
    let low = q.enqueue(&low).unwrap().id;
    let first = add(&q, "coder", "first");
    let second = add(&q, "coder", "second");
    let urgent_payload = json!({"doc_id": "urgent"});
    let mut urgent = NewTask::new("coder", "w", &urgent_payload, "urgent");
    urgent.priority = 1;
    let urgent = q.enqueue(&urgent).unwrap().id;
    let other = add(&q, "reviewer", "other");
    let _ = p(1);
    let order: Vec<String> = (0..4)
        .map(|_| q.claim("coder", "w1", 60).unwrap().unwrap().id)
        .collect();
    assert_eq!(order, [urgent, first, second, low]);
    assert!(q.claim("coder", "w1", 60).unwrap().is_none());
    assert_eq!(
        q.claim("reviewer", "w1", 60).unwrap().unwrap().id,
        other,
        "types never mix"
    );
}

#[test]
fn a_claim_race_has_exactly_one_winner_per_task() {
    let env = Env::new();
    let q = Arc::new(env.queue());
    let ids: HashSet<String> = (0..40)
        .map(|i| add(&q, "coder", &format!("t{i}")))
        .collect();
    let won = Arc::new(Mutex::new(Vec::new()));
    let handles: Vec<_> = (0..10)
        .map(|w| {
            let (q, won) = (q.clone(), won.clone());
            std::thread::spawn(move || {
                while let Some(c) = q.claim("coder", &format!("worker-{w}"), 60).unwrap() {
                    won.lock().unwrap().push(c.id);
                }
            })
        })
        .collect();
    handles.into_iter().for_each(|h| h.join().unwrap());
    let won = won.lock().unwrap();
    assert_eq!(won.len(), 40, "every task was claimed");
    assert_eq!(
        won.iter().collect::<HashSet<_>>().len(),
        40,
        "and none twice"
    );
    assert_eq!(won.iter().cloned().collect::<HashSet<_>>(), ids);
}

#[test]
fn the_state_machine_is_enforced_and_tokens_are_single_use() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "t");
    let c = q.claim("coder", "w1", 60).unwrap().unwrap();
    assert_eq!(
        (c.attempt, c.max_attempts, c.payload.clone()),
        (1, 5, json!({"doc_id": "t"}))
    );

    assert!(
        matches!(
            q.complete(&id, &c.token),
            Err(QueueError::InvalidTransition(_))
        ),
        "cannot skip states"
    );
    assert!(matches!(
        q.submitting(&id, &c.token),
        Err(QueueError::InvalidTransition(_))
    ));
    assert!(
        matches!(
            q.start(&id, "00000000-0000-0000-0000-000000000000"),
            Err(QueueError::InvalidTransition(_))
        ),
        "wrong token"
    );
    q.start(&id, &c.token).unwrap();
    assert!(
        matches!(
            q.start(&id, &c.token),
            Err(QueueError::InvalidTransition(_))
        ),
        "not twice"
    );
    q.submitting(&id, &c.token).unwrap();
    q.complete(&id, &c.token).unwrap();
    assert_eq!(env.status_of(&id), "completed");
    assert!(
        matches!(
            q.complete(&id, &c.token),
            Err(QueueError::InvalidTransition(_))
        ),
        "the token is spent"
    );
    assert!(
        matches!(
            q.fail(&id, &c.token, "late", false),
            Err(QueueError::InvalidTransition(_))
        ),
        "and cannot reopen a finished task"
    );
}

#[test]
fn a_task_cannot_be_finished_after_its_claim_expires() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "t");
    let c = q.claim("coder", "w1", 60).unwrap().unwrap();
    env.sql(&format!(
        "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
    ));
    assert!(matches!(
        q.start(&id, &c.token),
        Err(QueueError::InvalidTransition(_))
    ));
    assert!(
        matches!(
            q.heartbeat(&id, &c.token, 60),
            Err(QueueError::InvalidTransition(_))
        ),
        "an expired claim cannot be extended either"
    );
}

#[test]
fn heartbeats_extend_only_live_claims_held_by_the_token() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "t");
    let c = q.claim("coder", "w1", 5).unwrap().unwrap();
    q.heartbeat(&id, &c.token, 600).unwrap();
    let left = env
        .admin()
        .query(
            "select extract(epoch from claim_expires_at - now())::int::text from task_queue",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert!(left > 500, "{left}");
    assert!(q
        .heartbeat(&id, "00000000-0000-0000-0000-000000000000", 60)
        .is_err());
    assert!(q.heartbeat(&id, &c.token, 0).is_err());
    assert!(q.heartbeat(&id, &c.token, 3601).is_err());
}

#[test]
fn failures_retry_with_backoff_then_die_and_dead_rows_are_kept() {
    let env = Env::new();
    let q = env.queue();
    let t_payload = json!({"doc_id": "d"});
    let mut t = NewTask::new("coder", "flaky", &t_payload, "flaky-1");
    t.max_attempts = 3;
    let id = q.enqueue(&t).unwrap().id;

    // Attempt 1 fails: back to pending, not runnable until the backoff passes.
    let c1 = q.claim("coder", "w", 60).unwrap().unwrap();
    assert!(!q.fail(&id, &c1.token, "boom 1", false).unwrap());
    assert_eq!(env.status_of(&id), "pending");
    assert!(q.claim("coder", "w", 60).unwrap().is_none(), "backing off");
    let wait = env
        .admin()
        .query(
            "select extract(epoch from run_after - now())::int::text from task_queue",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert!(
        (1..=2).contains(&wait),
        "first backoff is 2 seconds, saw {wait}"
    );
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
    ));

    // Attempt 2: a longer backoff.
    let c2 = q.claim("coder", "w", 60).unwrap().unwrap();
    assert_eq!(c2.attempt, 2);
    assert_ne!(c1.token, c2.token, "every claim has a new token");
    assert!(!q.fail(&id, &c2.token, "boom 2", false).unwrap());
    let wait = env
        .admin()
        .query(
            "select extract(epoch from run_after - now())::int::text from task_queue",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert!(
        (3..=4).contains(&wait),
        "second backoff is 4 seconds, saw {wait}"
    );
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
    ));

    // Attempt 3 is the last: it dies.
    let c3 = q.claim("coder", "w", 60).unwrap().unwrap();
    assert!(q.fail(&id, &c3.token, "boom 3", false).unwrap());
    assert_eq!(env.status_of(&id), "dead");
    assert!(q.claim("coder", "w", 60).unwrap().is_none());
    let last = env
        .admin()
        .query("select last_error from task_queue", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(last.as_deref(), Some("boom 3"));
    assert_eq!(
        q.dead_counts().unwrap(),
        [("coder".to_string(), "flaky".to_string(), 1)]
    );
}

#[test]
fn a_terminal_failure_dies_on_the_first_attempt() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "bad-input");
    let c = q.claim("coder", "w", 60).unwrap().unwrap();
    assert!(
        q.fail(&id, &c.token, "422 unprocessable", true).unwrap(),
        "retrying cannot fix a client error"
    );
    assert_eq!(env.status_of(&id), "dead");
}

#[test]
fn a_swept_claim_returns_to_the_queue_and_the_old_worker_cannot_finish_it() {
    let env = Env::new();
    let q = env.queue();
    let audit = env.audit();
    let id = add(&q, "coder", "t");
    let old = q.claim("coder", "crashed-worker", 60).unwrap().unwrap();
    q.start(&id, &old.token).unwrap();
    // The worker dies. Its claim runs out.
    env.sql(&format!(
        "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
    ));
    let report = q.sweep(&audit).unwrap();
    assert_eq!((report.requeued, report.dead), (1, 0));
    assert_eq!(env.status_of(&id), "pending");
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
    ));

    let new = q.claim("coder", "healthy-worker", 60).unwrap().unwrap();
    assert_eq!(new.id, id);
    assert_eq!(new.attempt, 2);
    // The crashed worker wakes up and tries to report. It must not be able to.
    assert!(matches!(
        q.submitting(&id, &old.token),
        Err(QueueError::InvalidTransition(_))
    ));
    assert!(matches!(
        q.fail(&id, &old.token, "zombie", true),
        Err(QueueError::InvalidTransition(_))
    ));
    q.start(&id, &new.token).unwrap();
    q.submitting(&id, &new.token).unwrap();
    q.complete(&id, &new.token).unwrap();
    assert_eq!(env.status_of(&id), "completed");

    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let rows = c
        .query(
            "select action, actor_kind, resource_id from audit_log order by id",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0][0].as_deref(),
            rows[0][1].as_deref(),
            rows[0][2].as_deref()
        ),
        (
            Some("task.sweep_requeue"),
            Some("system"),
            Some(id.as_str())
        )
    );
}

#[test]
fn a_sweep_kills_tasks_that_are_out_of_attempts_and_ignores_live_claims() {
    let env = Env::new();
    let q = env.queue();
    let audit = env.audit();
    let t_payload = json!({"doc_id": "a"});
    let mut t = NewTask::new("coder", "w", &t_payload, "a");
    t.max_attempts = 1;
    let doomed = q.enqueue(&t).unwrap().id;
    let live = add(&q, "coder", "b");
    q.claim("coder", "w1", 60).unwrap().unwrap();
    q.claim("coder", "w2", 3600).unwrap().unwrap();
    env.sql(&format!("update task_queue set claim_expires_at = now() - interval '1 second' where id = '{doomed}'"));
    let report = q.sweep(&audit).unwrap();
    assert_eq!((report.requeued, report.dead), (0, 1));
    assert_eq!(env.status_of(&doomed), "dead");
    assert_eq!(
        env.status_of(&live),
        "claimed",
        "a live claim is left alone"
    );
    assert_eq!(
        q.sweep(&audit).unwrap(),
        Default::default(),
        "nothing more to do"
    );
}

#[test]
fn a_sweep_is_refused_and_changes_nothing_when_the_audit_store_is_down() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "t");
    q.claim("coder", "w", 60).unwrap().unwrap();
    env.sql(&format!(
        "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
    ));
    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let blind = AuditLog::new(
        Pool::new(dead, 1),
        Arc::new(Kms::new(vec![(1, [1u8; 32])]).unwrap()),
    );
    assert!(matches!(
        q.sweep(&blind),
        Err(QueueError::AuditUnavailable(_))
    ));
    assert_eq!(env.status_of(&id), "claimed", "unchanged");
}

#[test]
fn new_work_notifies_only_the_channel_for_its_type() {
    let env = Env::new();
    let q = env.queue();
    let mut coder = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let mut reviewer = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    assert_eq!(listen(&mut coder, "coder").unwrap(), "task_queue_coder");
    listen(&mut reviewer, "reviewer").unwrap();
    let id = add(&q, "coder", "t");
    let n = coder
        .wait_notification(Duration::from_secs(10))
        .unwrap()
        .expect("the coder channel hears its task");
    assert_eq!(
        (n.channel.as_str(), n.payload.as_str()),
        ("task_queue_coder", id.as_str())
    );
    assert!(
        reviewer
            .wait_notification(Duration::from_millis(500))
            .unwrap()
            .is_none(),
        "the other type hears nothing"
    );

    // A delayed retry does not notify early; polling picks it up once it is ready.
    let c = q.claim("coder", "w", 60).unwrap().unwrap();
    q.fail(&id, &c.token, "again", false).unwrap();
    assert!(coder
        .wait_notification(Duration::from_millis(500))
        .unwrap()
        .is_none());
    assert!(q.claim("coder", "w", 60).unwrap().is_none());
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
    ));
    assert_eq!(q.claim("coder", "w", 60).unwrap().unwrap().id, id);
}

#[test]
fn both_retry_paths_cap_the_actual_sql_backoff_at_fifteen_minutes() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "failed-high-attempt");
    let claim = q.claim("coder", "w", 60).unwrap().unwrap();
    env.sql(&format!(
        "update task_queue set attempts = 10, failures = 9, max_attempts = 20 where id = '{id}'"
    ));
    assert!(!q.fail(&id, &claim.token, "again", false).unwrap());
    let wait = |id: &str| -> f64 {
        env.admin().query(
            "select extract(epoch from run_after - now())::float8::text from task_queue where id = $1::uuid",
            &[Some(id)],
        ).unwrap().rows[0][0].as_ref().unwrap().parse().unwrap()
    };
    assert!((895.0..=900.0).contains(&wait(&id)));

    let swept = add(&q, "coder", "swept-high-attempt");
    q.claim("coder", "w", 60).unwrap().unwrap();
    env.sql(&format!("update task_queue set attempts = 10, failures = 9, max_attempts = 20, claim_expires_at = now() - interval '1 second' where id = '{swept}'"));
    assert_eq!(q.sweep(&env.audit()).unwrap().requeued, 1);
    assert!((895.0..=900.0).contains(&wait(&swept)));
}

#[test]
fn polling_works_with_no_listener_at_all() {
    let env = Env::new();
    let q = env.queue();
    let id = add(&q, "coder", "t");
    assert_eq!(
        q.claim("coder", "w", 60).unwrap().unwrap().id,
        id,
        "a missed notification cannot starve a task"
    );
}

#[test]
fn no_step_of_the_state_machine_works_on_an_expired_claim() {
    let env = Env::new();
    let q = env.queue();
    // Walk one task to each in-flight state, expire the claim there, and try every way of moving it on.
    for (label, steps) in [("claimed", 0), ("running", 1), ("submitting", 2)] {
        let id = add(&q, "coder", &format!("expiry-{label}"));
        let c = q.claim("coder", "w", 60).unwrap().unwrap();
        if steps >= 1 {
            q.start(&id, &c.token).unwrap();
        }
        if steps >= 2 {
            q.submitting(&id, &c.token).unwrap();
        }
        env.sql(&format!("update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"));
        assert!(q.start(&id, &c.token).is_err(), "{label}: start");
        assert!(q.submitting(&id, &c.token).is_err(), "{label}: submitting");
        assert!(q.complete(&id, &c.token).is_err(), "{label}: complete");
        assert!(
            q.fail(&id, &c.token, "late", false).is_err(),
            "{label}: fail"
        );
        assert!(
            q.heartbeat(&id, &c.token, 60).is_err(),
            "{label}: heartbeat"
        );
        assert_eq!(
            env.status_of(&id),
            label,
            "{label}: an expired claim cannot change the task, only the sweep can"
        );
    }
}

fn make_views(env: &Env, types: &[&str]) {
    for t in types {
        melt_queue::views::create_type_view(&mut env.admin(), t, &env.pg.name("app_rw")).unwrap();
    }
}

#[test]
fn a_type_view_shows_only_its_type_and_only_safe_columns() {
    use melt_queue::views::VIEW_COLUMNS;
    let env = Env::new();
    make_views(&env, &["coding", "analysis"]);
    make_views(&env, &["coding"]); // refreshing is safe
    let q = env.queue();
    let coding = q
        .enqueue(&NewTask::new(
            "coding",
            "review",
            &json!({"pr": "p1"}),
            "v-1",
        ))
        .unwrap();
    let analysis = q
        .enqueue(&NewTask::new(
            "analysis",
            "score",
            &json!({"doc_id": "d1"}),
            "v-2",
        ))
        .unwrap();

    // The columns are exactly the safe list, in order, and none of the sensitive ones exist.
    let cols: Vec<String> = env
        .admin()
        .query("select column_name from information_schema.columns where table_name = 'task_queue_view_coding' order by ordinal_position", &[])
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    assert_eq!(
        cols,
        VIEW_COLUMNS
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
    );
    for hidden in [
        "claim_token",
        "claimed_by",
        "claimed_at",
        "claim_expires_at",
        "last_error",
        "idempotency_key",
    ] {
        assert!(!cols.contains(&hidden.to_string()), "{hidden} is exposed");
    }

    // A type sees its own task and never another type's, whatever the id.
    let mine = q.task_view("coding", &coding.id).unwrap().unwrap();
    assert_eq!(
        (mine.job_type.as_str(), mine.status.as_str()),
        ("review", "pending")
    );
    assert_eq!(mine.payload, json!({"pr": "p1"}));
    assert_eq!(q.task_view("coding", &analysis.id).unwrap(), None);
    assert_eq!(q.task_view("analysis", &coding.id).unwrap(), None);
    assert!(q.task_view("analysis", &analysis.id).unwrap().is_some());

    // The rows behind the view do carry a claim token, so the exclusion is the view's doing.
    let claimed = q.claim("coding", "w1", 60).unwrap().unwrap();
    assert!(!claimed.token.is_empty());
    let after = q.task_view("coding", &coding.id).unwrap().unwrap();
    assert_eq!((after.status.as_str(), after.attempts), ("claimed", 1));
    let base_has_token = env
        .admin()
        .query(
            "select count(*)::text from task_queue where claim_token is not null",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(base_has_token, "1");
}

#[test]
fn the_view_is_a_security_barrier() {
    let env = Env::new();
    make_views(&env, &["coding"]);
    let opts = env
        .admin()
        .query("select coalesce(array_to_string(reloptions, ','), '') from pg_class where relname = 'task_queue_view_coding'", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert!(opts.contains("security_barrier=true"), "{opts}");
}

// SCOUT(melt-queue-tenant-scope-scout) TEST: forced to change if pending_count, list_workers and idle_workers gain
// a tenant argument (also the list_workers("coder") and idle_workers("coder", ...) calls later in this file); add a
// cross-tenant defeat case here if the decision is a tenant column.
#[test]
fn pending_counts_are_per_type_and_skip_backed_off_and_claimed_tasks() {
    let env = Env::new();
    make_views(&env, &["coding", "analysis"]);
    let q = env.queue();
    for i in 0..3 {
        q.enqueue(&NewTask::new(
            "coding",
            "review",
            &json!({"n": i}),
            &format!("c-{i}"),
        ))
        .unwrap();
    }
    q.enqueue(&NewTask::new("analysis", "score", &json!({"n": 0}), "a-0"))
        .unwrap();
    assert_eq!(
        (
            q.pending_count("coding").unwrap(),
            q.pending_count("analysis").unwrap()
        ),
        (3, 1)
    );
    let taken = q.claim("coding", "w1", 60).unwrap().unwrap();
    assert_eq!(
        q.pending_count("coding").unwrap(),
        2,
        "a claimed task is not pending"
    );
    env.sql(
        "update task_queue set run_after = now() + interval '1 hour' where id = (select id from task_queue where agent_type = 'coding' and status = 'pending' limit 1)"
    );
    assert_eq!(
        q.pending_count("coding").unwrap(),
        1,
        "a task backed off into the future is not runnable"
    );
    assert_eq!(q.pending_count("analysis").unwrap(), 1);
    let _ = taken;
}

#[test]
fn a_type_without_a_view_is_not_a_registered_type_and_bad_names_are_refused() {
    let env = Env::new();
    let q = env.queue();
    make_views(&env, &["coding"]);
    let e = q.pending_count("research").unwrap_err();
    assert!(
        matches!(&e, QueueError::Invalid(m) if m.contains("no view")),
        "{e}"
    );
    assert!(q
        .task_view("research", "00000000-0000-0000-0000-000000000000")
        .is_err());
    for bad in [
        "",
        "Coding",
        "a-b",
        "a'; drop table task_queue; --",
        &"x".repeat(41),
    ] {
        assert!(q.pending_count(bad).is_err(), "{bad}");
        assert!(
            melt_queue::views::create_type_view(&mut env.admin(), bad, &env.pg.name("app_rw"))
                .is_err(),
            "{bad}"
        );
    }
    let still = env
        .admin()
        .query("select count(*)::text from task_queue", &[])
        .unwrap();
    assert_eq!(still.rows[0][0].as_deref(), Some("0"), "the table survived");
}

#[test]
fn the_grant_gives_a_role_the_view_and_not_the_table() {
    let env = Env::new();
    let viewer = env.pg.name("viewer_x");
    env.sql(&format!("create role {viewer} login password 'pw'; grant connect on database {db} to {viewer}; grant usage on schema public to {viewer}", db = env.pg.name("superfield_app")));
    let q = env.queue();
    q.enqueue(&NewTask::new(
        "coding",
        "review",
        &json!({"pr": "p1"}),
        "g-1",
    ))
    .unwrap();
    melt_queue::views::create_type_view(&mut env.admin(), "coding", &viewer).unwrap();
    let mut as_viewer = Connection::connect(&opts(
        &env.pg,
        &viewer,
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let rows = as_viewer
        .query("select job_type from task_queue_view_coding", &[])
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Some("review".to_string())]]);
    let denied = as_viewer
        .query("select id from task_queue", &[])
        .err()
        .unwrap();
    assert_eq!(
        denied.sqlstate(),
        Some("42501"),
        "no access to the base table"
    );
}

// ---- Worker registration and the drain gate (docs/design/scheduler.md, "Capacity, idle, and drain") ----

fn reg<'a>(worker: &'a str, inc: &'a str) -> Registration<'a> {
    Registration {
        agent_type: "coder",
        worker_id: worker,
        incarnation: inc,
        slots: 2,
    }
}

fn report<'a>(
    worker: &'a str,
    inc: &'a str,
    seq: u64,
    state: ReportedState,
    claims: &'a [String],
) -> ActivityReport<'a> {
    ActivityReport {
        worker_id: worker,
        incarnation: inc,
        seq,
        state,
        claim_ids: claims,
        free_slots: 2 - claims.len() as u32,
    }
}

fn open_gate(q: &Queue, worker: &str, inc: &str) {
    q.register_worker(&reg(worker, inc)).unwrap();
    q.report_activity(&report(worker, inc, 1, ReportedState::Accepting, &[]))
        .unwrap();
}

#[test]
fn a_worker_id_binds_to_one_incarnation_for_good() {
    let env = Env::new();
    let q = env.queue();
    q.register_worker(&reg("w-a", "inc-1")).unwrap();
    q.register_worker(&reg("w-a", "inc-1"))
        .expect("the same registration again is a no-op");
    for (agent, inc) in [("coder", "inc-2"), ("other", "inc-1")] {
        let r = Registration {
            agent_type: agent,
            ..reg("w-a", inc)
        };
        assert!(
            matches!(q.register_worker(&r), Err(QueueError::NotAccepting(_))),
            "{agent} {inc}"
        );
    }
    for bad in [
        Registration {
            slots: 0,
            ..reg("w-b", "i")
        },
        Registration {
            slots: 65,
            ..reg("w-b", "i")
        },
        reg("", "i"),
        reg("w-b", ""),
        reg("w\0b", "i"),
        Registration {
            agent_type: "Bad-Type",
            ..reg("w-b", "i")
        },
    ] {
        assert!(
            matches!(q.register_worker(&bad), Err(QueueError::Invalid(_))),
            "{bad:?}"
        );
    }
    let listed = q.list_workers("coder").unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, WorkerState::Starting);
    assert_eq!(listed[0].incarnation, "inc-1");
}

#[test]
fn only_an_accepting_registered_incarnation_can_claim() {
    let env = Env::new();
    let q = env.queue();
    add(&q, "coder", "t1");
    // An unregistered worker ID keeps the old behaviour.
    let legacy = q
        .claim("coder", "legacy-worker", 30)
        .unwrap()
        .expect("legacy claim");
    q.fail(&legacy.id, &legacy.token, "retry", false).unwrap();
    env.sql("update task_queue set run_after = now()");

    q.register_worker(&reg("w-a", "inc-1")).unwrap();
    for (label, result) in [
        ("starting", q.claim_as("coder", "w-a", Some("inc-1"), 30)),
        ("no incarnation", q.claim("coder", "w-a", 30)),
        (
            "unregistered with incarnation",
            q.claim_as("coder", "ghost", Some("inc-1"), 30),
        ),
    ] {
        assert!(
            matches!(result, Err(QueueError::NotAccepting(_))),
            "{label}"
        );
    }
    q.report_activity(&report("w-a", "inc-1", 1, ReportedState::Accepting, &[]))
        .unwrap();
    assert!(matches!(
        q.claim_as("coder", "w-a", Some("inc-OTHER"), 30),
        Err(QueueError::NotAccepting(_))
    ));
    assert!(matches!(
        q.claim_as("other", "w-a", Some("inc-1"), 30),
        Err(QueueError::NotAccepting(_))
    ));
    let got = q
        .claim_as("coder", "w-a", Some("inc-1"), 30)
        .unwrap()
        .expect("claim");
    assert_eq!(env.status_of(&got.id), "claimed");
}

#[test]
fn reports_are_bound_to_the_incarnation_ordered_and_reconciled() {
    let env = Env::new();
    let q = env.queue();
    open_gate(&q, "w-a", "inc-1");
    let id = add(&q, "coder", "t1");
    let held = q
        .claim_as("coder", "w-a", Some("inc-1"), 30)
        .unwrap()
        .unwrap();
    assert_eq!(held.id, id);

    // A stale or replayed sequence, the wrong incarnation and an unknown worker are refused.
    for (label, r) in [
        (
            "replay",
            report("w-a", "inc-1", 1, ReportedState::Accepting, &[]),
        ),
        (
            "wrong incarnation",
            report("w-a", "inc-2", 9, ReportedState::Accepting, &[]),
        ),
        (
            "unknown worker",
            report("w-z", "inc-1", 9, ReportedState::Accepting, &[]),
        ),
    ] {
        assert!(
            matches!(q.report_activity(&r), Err(QueueError::NotAccepting(_))),
            "{label}"
        );
    }
    // The queue shows a live claim that this report omits, and the report names one the queue does not know.
    let phantom = "550e8400-e29b-41d4-a716-446655440000".to_string();
    let ack = q
        .report_activity(&report(
            "w-a",
            "inc-1",
            2,
            ReportedState::Accepting,
            std::slice::from_ref(&phantom),
        ))
        .unwrap();
    assert_eq!(ack.state, WorkerState::Accepting);
    assert_eq!(ack.unknown_to_queue, [phantom]);
    assert_eq!(ack.missing_from_report, std::slice::from_ref(&held.id));
    // An honest report reconciles.
    let ack = q
        .report_activity(&report(
            "w-a",
            "inc-1",
            3,
            ReportedState::Accepting,
            std::slice::from_ref(&held.id),
        ))
        .unwrap();
    assert!(ack.unknown_to_queue.is_empty() && ack.missing_from_report.is_empty());
    assert!(matches!(
        q.report_activity(&report(
            "w-a",
            "inc-1",
            4,
            ReportedState::Accepting,
            &["not-a-uuid".to_string()]
        )),
        Err(QueueError::Invalid(_))
    ));
    let rec = &q.list_workers("coder").unwrap()[0];
    assert_eq!((rec.activity_seq, rec.free_slots), (3, 1));
    assert_eq!(rec.reported_claims, [held.id]);
}

#[test]
fn a_drain_cannot_be_reopened_by_a_report() {
    let env = Env::new();
    let q = env.queue();
    open_gate(&q, "w-a", "inc-1");
    // The worker itself reports draining, as it does on SIGTERM. The gate closes without a scheduler call.
    let ack = q
        .report_activity(&report("w-a", "inc-1", 2, ReportedState::Draining, &[]))
        .unwrap();
    assert_eq!(ack.state, WorkerState::Draining);
    let ack = q
        .report_activity(&report("w-a", "inc-1", 3, ReportedState::Accepting, &[]))
        .unwrap();
    assert_eq!(
        ack.state,
        WorkerState::Draining,
        "a later accepting report does not undo it"
    );
    let t1 = add(&q, "coder", "t1");
    assert!(matches!(
        q.claim_as("coder", "w-a", Some("inc-1"), 30),
        Err(QueueError::NotAccepting(_))
    ));
    assert_eq!(env.status_of(&t1), "pending");
}

#[test]
fn drain_acknowledgment_returns_owned_claims_and_refuses_new_ones() {
    let env = Env::new();
    let q = env.queue();
    open_gate(&q, "w-a", "inc-1");
    open_gate(&q, "w-b", "inc-1");
    let t1 = add(&q, "coder", "t1");
    add(&q, "coder", "t2");
    let held = q
        .claim_as("coder", "w-a", Some("inc-1"), 30)
        .unwrap()
        .unwrap();
    assert_eq!(held.id, t1);

    assert!(matches!(
        q.begin_drain("w-a", "inc-WRONG"),
        Err(QueueError::NotAccepting(_))
    ));
    assert!(matches!(
        q.begin_drain("ghost", "inc-1"),
        Err(QueueError::NotAccepting(_))
    ));
    let ack = q.begin_drain("w-a", "inc-1").unwrap();
    assert_eq!(ack.state, WorkerState::Draining);
    assert_eq!(ack.owned_claims, std::slice::from_ref(&t1));
    assert_eq!(
        q.begin_drain("w-a", "inc-1").unwrap().owned_claims,
        std::slice::from_ref(&t1),
        "repeatable"
    );

    assert!(matches!(
        q.claim_as("coder", "w-a", Some("inc-1"), 30),
        Err(QueueError::NotAccepting(_))
    ));
    // Token-guarded transitions still work for the claim it already holds.
    q.start(&held.id, &held.token).unwrap();
    q.submitting(&held.id, &held.token).unwrap();
    q.complete(&held.id, &held.token).unwrap();
    // Another accepting replica takes the work that arrived during the drain.
    let other = q
        .claim_as("coder", "w-b", Some("inc-1"), 30)
        .unwrap()
        .expect("w-b claims t2");
    assert_ne!(other.id, t1);
    // The first worker has nothing left, so a graceful finish succeeds.
    assert!(q
        .finish_drain("w-a", "inc-1", false)
        .unwrap()
        .abandoned
        .is_empty());
    assert_eq!(
        q.list_workers("coder").unwrap()[0].state,
        WorkerState::Stopped
    );
    assert!(matches!(
        q.begin_drain("w-a", "inc-1"),
        Err(QueueError::NotAccepting(_))
    ));
}

#[test]
fn racing_claims_against_a_drain_never_leak_a_claim_past_the_acknowledgment() {
    let env = Env::new();
    for round in 0..12 {
        let q = Arc::new(env.queue());
        let worker = format!("w-race-{round}");
        open_gate(&q, &worker, "inc-1");
        for i in 0..40 {
            add(&q, "coder", &format!("race-{round}-{i}"));
        }
        let go = Arc::new(std::sync::Barrier::new(3));
        let claimers: Vec<_> = (0..2)
            .map(|_| {
                let (q, go, worker) = (q.clone(), go.clone(), worker.clone());
                std::thread::spawn(move || {
                    go.wait();
                    let mut got = 0;
                    loop {
                        match q.claim_as("coder", &worker, Some("inc-1"), 30) {
                            Ok(Some(_)) => got += 1,
                            Ok(None) => break,
                            Err(QueueError::NotAccepting(_)) => break,
                            Err(e) => panic!("{e}"),
                        }
                    }
                    got
                })
            })
            .collect();
        go.wait();
        std::thread::sleep(Duration::from_millis(5 * (round % 4)));
        let ack = q.begin_drain(&worker, "inc-1").unwrap();
        // After the acknowledgment, nothing more may be claimed.
        assert!(matches!(
            q.claim_as("coder", &worker, Some("inc-1"), 30),
            Err(QueueError::NotAccepting(_))
        ));
        let total: usize = claimers.into_iter().map(|h| h.join().unwrap()).sum();
        let mut held: Vec<String> = env
            .admin()
            .query(
                "select id::text from task_queue where claimed_by = $1 order by id",
                &[Some(&worker)],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r[0].clone().unwrap())
            .collect();
        held.sort();
        let mut owned = ack.owned_claims.clone();
        owned.sort();
        assert_eq!(held.len(), total);
        assert_eq!(
            owned, held,
            "round {round}: the acknowledgment names every claim the worker ever got"
        );
    }
}

#[test]
fn a_graceful_finish_refuses_while_claims_are_live_and_a_forced_one_hands_them_to_the_sweep() {
    let env = Env::new();
    let q = env.queue();
    open_gate(&q, "w-a", "inc-1");
    let t1 = add(&q, "coder", "t1");
    let held = q
        .claim_as("coder", "w-a", Some("inc-1"), 600)
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            q.finish_drain("w-a", "inc-1", false),
            Err(QueueError::NotAccepting(_))
        ),
        "not draining yet"
    );
    q.begin_drain("w-a", "inc-1").unwrap();
    assert!(matches!(
        q.finish_drain("w-a", "inc-1", false),
        Err(QueueError::NotAccepting(_))
    ));
    assert_eq!(
        env.status_of(&t1),
        "claimed",
        "a refused finish changes nothing"
    );
    assert_eq!(
        q.list_workers("coder").unwrap()[0].state,
        WorkerState::Draining
    );

    let out = q.finish_drain("w-a", "inc-1", true).unwrap();
    assert_eq!(out.abandoned, std::slice::from_ref(&t1));
    // The worker cannot finish it any more: the token guard rejects the late result.
    assert!(matches!(
        q.start(&held.id, &held.token),
        Err(QueueError::InvalidTransition(_))
    ));
    assert!(matches!(
        q.fail(&held.id, &held.token, "late", false),
        Err(QueueError::InvalidTransition(_))
    ));
    // The sweep requeues it and audits the reset. Nothing here says its effects were undone.
    let report = q.sweep(&env.audit()).unwrap();
    assert_eq!(report.requeued, 1);
    assert_eq!(env.status_of(&t1), "pending");
    assert_eq!(
        q.list_workers("coder").unwrap()[0].state,
        WorkerState::Stopped
    );
}

#[test]
fn idle_means_fresh_reports_with_no_claims_for_long_enough() {
    let env = Env::new();
    let q = env.queue();
    open_gate(&q, "w-idle", "inc-1");
    open_gate(&q, "w-busy", "inc-1");
    open_gate(&q, "w-silent", "inc-1");
    open_gate(&q, "w-new", "inc-1");
    add(&q, "coder", "t1");
    let held = q
        .claim_as("coder", "w-busy", Some("inc-1"), 600)
        .unwrap()
        .unwrap();
    q.report_activity(&report(
        "w-busy",
        "inc-1",
        2,
        ReportedState::Accepting,
        std::slice::from_ref(&held.id),
    ))
    .unwrap();
    // The first report of each worker was one second ago, except w-new's, which is now.
    env.sql("update worker_registry set idle_since = now() - interval '100 seconds' where worker_id <> 'w-new' and worker_id <> 'w-busy'");
    env.sql("update worker_registry set reported_at = now() - interval '100 seconds' where worker_id = 'w-silent'");
    assert_eq!(q.idle_workers("coder", 60, 30).unwrap(), ["w-idle"]);
    // A worker that reports no claims while the queue shows one is not idle: the queue is authoritative.
    q.report_activity(&report("w-idle", "inc-1", 2, ReportedState::Accepting, &[]))
        .unwrap();
    env.sql("update task_queue set claimed_by = 'w-idle'");
    assert!(q.idle_workers("coder", 60, 30).unwrap().is_empty());
    // A draining worker is never listed.
    env.sql("update task_queue set claimed_by = 'w-busy'");
    assert_eq!(q.idle_workers("coder", 60, 30).unwrap(), ["w-idle"]);
    q.begin_drain("w-idle", "inc-1").unwrap();
    assert!(q.idle_workers("coder", 60, 30).unwrap().is_empty());
    assert!(q.idle_workers("Bad", 60, 30).is_err());
}

#[test]
fn a_wake_channel_goes_only_to_an_accepting_worker_of_that_type() {
    let env = Env::new();
    let q = env.queue();
    q.register_worker(&reg("w-a", "inc-1")).unwrap();
    assert_eq!(
        q.authorize_wake("coder", "w-a", "inc-1").unwrap(),
        "task_queue_coder"
    );
    for (agent, worker, inc) in [
        ("other", "w-a", "inc-1"),
        ("coder", "w-a", "inc-2"),
        ("coder", "ghost", "inc-1"),
    ] {
        assert!(
            matches!(
                q.authorize_wake(agent, worker, inc),
                Err(QueueError::NotAccepting(_))
            ),
            "{agent} {worker} {inc}"
        );
    }
    assert!(q.authorize_wake("Bad Type", "w-a", "inc-1").is_err());
    q.begin_drain("w-a", "inc-1").unwrap();
    assert!(matches!(
        q.authorize_wake("coder", "w-a", "inc-1"),
        Err(QueueError::NotAccepting(_))
    ));
}

#[test]
fn a_claim_waits_for_a_drain_in_progress_and_a_drain_waits_for_a_claim_in_progress() {
    let env = Env::new();
    let q = Arc::new(env.queue());
    open_gate(&q, "w-a", "inc-1");
    let t1 = add(&q, "coder", "t1");

    // A drain that has updated the row but not committed. The claim must wait for it, then be refused.
    let mut draining = env.admin();
    draining.batch_execute("begin").unwrap();
    draining
        .batch_execute("update worker_registry set state = 'draining' where worker_id = 'w-a'")
        .unwrap();
    let claim = {
        let q = q.clone();
        std::thread::spawn(move || q.claim_as("coder", "w-a", Some("inc-1"), 30))
    };
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !claim.is_finished(),
        "the claim read the old state instead of waiting for the drain"
    );
    draining.batch_execute("commit").unwrap();
    assert!(matches!(
        claim.join().unwrap(),
        Err(QueueError::NotAccepting(_))
    ));
    assert_eq!(env.status_of(&t1), "pending");

    // A claim that holds the row. The drain must wait for it, then list its task.
    env.sql("update worker_registry set state = 'accepting' where worker_id = 'w-a'");
    let mut claiming = env.admin();
    claiming.batch_execute("begin").unwrap();
    claiming
        .query(
            "select 1 from worker_registry where worker_id = 'w-a' for share",
            &[],
        )
        .unwrap();
    claiming
        .batch_execute("update task_queue set status = 'claimed', claimed_by = 'w-a', claim_expires_at = now() + interval '60 seconds', claim_token = gen_random_uuid()")
        .unwrap();
    let drain = {
        let q = q.clone();
        std::thread::spawn(move || q.begin_drain("w-a", "inc-1"))
    };
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !drain.is_finished(),
        "the drain did not wait for the claim in progress"
    );
    claiming.batch_execute("commit").unwrap();
    assert_eq!(drain.join().unwrap().unwrap().owned_claims, [t1]);
}

// Parked tasks (feature melt-worker-parked-outcome, docs/design/scheduler.md "Parked tasks").

const PARK_TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

/// One column of one task row, as text.
fn column(env: &Env, id: &str, expr: &str) -> Option<String> {
    env.admin()
        .query(
            &format!("select ({expr})::text from task_queue where id = $1::uuid"),
            &[Some(id)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
}

/// Every column of one task row, so a test can show a refused call changed none of them.
fn whole_row(env: &Env, id: &str) -> String {
    column(
        env,
        id,
        "(select row_to_json(t) from task_queue t where t.id = task_queue.id)",
    )
    .unwrap()
}

/// Seconds from now until the task's `run_after`.
fn wait_secs(env: &Env, id: &str) -> f64 {
    column(env, id, "extract(epoch from run_after - now())::float8")
        .unwrap()
        .parse()
        .unwrap()
}

fn add_with(q: &Queue, agent: &str, key: &str, max_attempts: u8) -> String {
    let payload = json!({"doc_id": key});
    let mut t = NewTask::new(agent, "wait", &payload, key)
        .with_created_by(Some("user-7"))
        .with_traceparent(Some(PARK_TRACEPARENT));
    t.max_attempts = max_attempts;
    q.enqueue(&t).unwrap().id
}

#[test]
fn a_parked_task_keeps_its_identity_and_waits_for_its_wake_time() {
    let env = Env::new();
    let q = env.queue();
    let id = add_with(&q, "parker", "batch-1", 5);
    let identity = "id::text || '|' || payload::text || '|' || idempotency_key || '|' || created_by || '|' || traceparent";
    let before = column(&env, &id, identity).unwrap();
    let c = q.claim("parker", "w", 60).unwrap().unwrap();
    q.start(&id, &c.token).unwrap();

    q.park(&id, &c.token, 60).unwrap();
    assert_eq!(env.status_of(&id), "pending");
    let wait = wait_secs(&env, &id);
    assert!(
        (59.0..=61.0).contains(&wait),
        "run_after is now plus 60 s, saw {wait}"
    );
    for col in ["claim_token", "claim_expires_at", "claimed_by"] {
        assert_eq!(column(&env, &id, col), None, "{col} is cleared");
    }
    assert_eq!(
        column(&env, &id, identity).unwrap(),
        before,
        "the task keeps its identity"
    );
    assert!(
        q.claim("parker", "w", 60).unwrap().is_none(),
        "no claim before the wake time"
    );
    assert!(q.complete(&id, &c.token).is_err(), "the old token is spent");

    // A short park: refused before its wake time, claimed after it, still the same task.
    let short = add_with(&q, "parker", "batch-2", 5);
    let c = q.claim("parker", "w", 60).unwrap().unwrap();
    assert_eq!(c.id, short);
    q.park(&short, &c.token, 1).unwrap();
    assert!(
        q.claim("parker", "w", 60).unwrap().is_none(),
        "no claim before the wake time"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let woken = loop {
        if let Some(t) = q.claim("parker", "w2", 60).unwrap() {
            break t;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the parked task never woke"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(woken.id, short);
    assert_eq!(woken.idempotency_key, "batch-2");
    assert_eq!(woken.created_by.as_deref(), Some("user-7"));
    assert_eq!(woken.traceparent.as_deref(), Some(PARK_TRACEPARENT));
    assert_eq!(woken.payload, json!({"doc_id": "batch-2"}));
}

#[test]
fn a_park_does_not_count_against_the_failure_budget() {
    let env = Env::new();
    let q = env.queue();

    // max_attempts 1: three parks, then a completion.
    let one = add_with(&q, "parker_one", "one", 1);
    for _ in 0..3 {
        let c = q.claim("parker_one", "w", 60).unwrap().unwrap();
        q.park(&one, &c.token, 0).unwrap();
        assert_eq!(env.status_of(&one), "pending");
    }
    let c = q.claim("parker_one", "w", 60).unwrap().unwrap();
    q.start(&one, &c.token).unwrap();
    q.submitting(&one, &c.token).unwrap();
    q.complete(&one, &c.token).unwrap();
    assert_eq!(env.status_of(&one), "completed");

    // max_attempts 2: two parks, then two failures. Only the second failure kills it.
    let two = add_with(&q, "parker_two", "two", 2);
    for _ in 0..2 {
        let c = q.claim("parker_two", "w", 60).unwrap().unwrap();
        q.park(&two, &c.token, 0).unwrap();
    }
    let c = q.claim("parker_two", "w", 60).unwrap().unwrap();
    assert!(
        !q.fail(&two, &c.token, "first failure", false).unwrap(),
        "one failure of two"
    );
    assert_eq!(env.status_of(&two), "pending");
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{two}'"
    ));
    let c = q.claim("parker_two", "w", 60).unwrap().unwrap();
    assert!(
        q.fail(&two, &c.token, "second failure", false).unwrap(),
        "the second failure is the last"
    );
    assert_eq!(env.status_of(&two), "dead");
}

/// The defeat run. Its task has max_attempts 2, not 1: with max_attempts 1 a single failure ends a task whatever
/// the parks, so only a budget of two shows the park's claim being charged (melt/docs/decisions.md, 2026-11-10).
#[test]
fn defeat_run_a_park_that_counts_an_attempt_kills_a_waiting_task() {
    let env = Env::new();
    let audit = env.audit();
    for defeat in [false, true] {
        for path in ["sweep", "fail"] {
            let mut q = env.queue();
            if defeat {
                q.defeat_park_counter_for_test();
            }
            let agent = format!("defeat_{path}_{defeat}");
            let id = add_with(&q, &agent, &agent, 2);
            let c = q.claim(&agent, "w", 60).unwrap().unwrap();
            q.park(&id, &c.token, 0).unwrap();
            let c = q.claim(&agent, "w", 60).unwrap().unwrap();
            assert_eq!(c.id, id);
            if path == "sweep" {
                env.sql(&format!(
                    "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
                ));
                q.sweep(&audit).unwrap();
            } else {
                q.fail(&id, &c.token, "one retryable failure", false)
                    .unwrap();
            }
            let want = if defeat { "dead" } else { "pending" };
            assert_eq!(
                env.status_of(&id),
                want,
                "defeat {defeat}, {path}: a park that counts an attempt kills a task with budget left"
            );
        }
    }
}

#[test]
fn the_fence_still_rises_across_a_park() {
    let env = Env::new();
    let q = env.queue();
    let id = add_with(&q, "parker", "fence", 5);
    let before = q.claim("parker", "w", 60).unwrap().unwrap();
    q.park(&id, &before.token, 0).unwrap();
    let after = q.claim("parker", "w", 60).unwrap().unwrap();
    assert_eq!(after.id, id);
    assert!(
        after.attempt > before.attempt,
        "the claim after a park has a higher fence: {} then {}",
        before.attempt,
        after.attempt
    );
    assert_ne!(after.token, before.token);
}

#[test]
fn a_park_is_refused_without_a_live_claim_or_with_a_bad_delay() {
    let env = Env::new();
    let q = env.queue();
    let id = add_with(&q, "parker", "refused", 5);
    let c = q.claim("parker", "w", 60).unwrap().unwrap();

    let row = whole_row(&env, &id);
    assert!(matches!(
        q.park(&id, "550e8400-e29b-41d4-a716-446655440000", 10),
        Err(QueueError::InvalidTransition(_))
    ));
    assert_eq!(whole_row(&env, &id), row, "a wrong token changes nothing");
    assert!(matches!(
        q.park(&id, &c.token, 86_401),
        Err(QueueError::Invalid(_))
    ));
    assert_eq!(
        whole_row(&env, &id),
        row,
        "a delay above a day changes nothing"
    );
    q.park(&id, &c.token, 86_400).unwrap();
    assert_eq!(env.status_of(&id), "pending", "a day is allowed");

    let expired = add_with(&q, "parker_expired", "expired", 5);
    let c = q.claim("parker_expired", "w", 60).unwrap().unwrap();
    env.sql(&format!(
        "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{expired}'"
    ));
    let row = whole_row(&env, &expired);
    assert!(matches!(
        q.park(&expired, &c.token, 10),
        Err(QueueError::InvalidTransition(_))
    ));
    assert_eq!(
        whole_row(&env, &expired),
        row,
        "an expired claim changes nothing"
    );

    let done = add_with(&q, "parker_done", "done", 5);
    let c = q.claim("parker_done", "w", 60).unwrap().unwrap();
    q.start(&done, &c.token).unwrap();
    q.submitting(&done, &c.token).unwrap();
    q.complete(&done, &c.token).unwrap();
    let row = whole_row(&env, &done);
    assert!(matches!(
        q.park(&done, &c.token, 10),
        Err(QueueError::InvalidTransition(_))
    ));
    assert_eq!(
        whole_row(&env, &done),
        row,
        "a completed task changes nothing"
    );
}

#[test]
fn parks_do_not_lengthen_the_retry_backoff() {
    let env = Env::new();
    let q = env.queue();
    let id = add_with(&q, "parker", "backoff", 3);
    for _ in 0..10 {
        let c = q.claim("parker", "w", 60).unwrap().unwrap();
        q.park(&id, &c.token, 0).unwrap();
    }
    let c = q.claim("parker", "w", 60).unwrap().unwrap();
    assert_eq!(c.attempt, 11);
    assert!(!q.fail(&id, &c.token, "first real failure", false).unwrap());
    let wait = wait_secs(&env, &id);
    assert!(
        wait > 0.0 && wait <= 3.0,
        "the first failure after ten parks backs off as a first failure, 2 s: saw {wait}"
    );
}

/// Make a backed-off task claimable now, as if its retry delay had passed.
fn due_now(env: &Env, id: &str) {
    env.sql(&format!(
        "update task_queue set run_after = now() - interval '1 second' where id = '{id}'"
    ));
}

/// A long parked batch: 50 parks, and one transient failure after every tenth wake. Five failures in all, as many as
/// `max_attempts`, but never two in a row, so the task is still pending at the end. Returns the status it ends in and
/// the number of parks it reached.
fn long_parked_batch(env: &Env, q: &Queue, agent: &str) -> (String, u32) {
    let id = add_with(q, agent, agent, 5);
    let mut parks = 0;
    while parks < 50 {
        let Some(c) = q.claim(agent, "w", 60).unwrap() else {
            break;
        };
        assert_eq!(c.id, id);
        q.park(&id, &c.token, 0).unwrap();
        parks += 1;
        if parks % 10 == 0 {
            let Some(c) = q.claim(agent, "w", 60).unwrap() else {
                break;
            };
            q.fail(&id, &c.token, "transient", false).unwrap();
            due_now(env, &id);
        }
    }
    (env.status_of(&id), parks)
}

#[test]
fn a_long_parked_task_survives_failures_spread_across_its_wakes() {
    let env = Env::new();
    let q = env.queue();
    let (status, parks) = long_parked_batch(&env, &q, "long_batch");
    assert_eq!(parks, 50, "the task parked 50 times");
    assert_eq!(
        status, "pending",
        "five failures, never two in a row, leave a max_attempts 5 task alive"
    );
}

/// The defeat run: with the park's reset of `failures` defeated, the budget counts failures over the task's whole
/// life, and the long parked batch dies at its fifth failure.
#[test]
fn defeat_run_a_lifetime_failure_count_kills_the_long_parked_task() {
    let env = Env::new();
    let mut q = env.queue();
    q.defeat_failure_reset_for_test();
    let (status, _) = long_parked_batch(&env, &q, "long_batch_defeat");
    assert_eq!(
        status, "dead",
        "a lifetime count kills the batch at its fifth failure"
    );
}

#[test]
fn max_attempts_failures_in_a_row_kill_the_task_on_either_path() {
    let env = Env::new();
    let audit = env.audit();
    let q = env.queue();
    for last in ["fail", "sweep"] {
        let agent = format!("in_a_row_{last}");
        let id = add_with(&q, &agent, &agent, 3);
        // A park first: the budget it resets is already full, so the three failures after it are what count.
        let c = q.claim(&agent, "w", 60).unwrap().unwrap();
        q.park(&id, &c.token, 0).unwrap();
        for n in 1..=3 {
            let c = q.claim(&agent, "w", 60).unwrap().unwrap();
            let expired = n == 2 || (n == 3 && last == "sweep");
            if expired {
                env.sql(&format!(
                    "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
                ));
                q.sweep(&audit).unwrap();
            } else {
                q.fail(&id, &c.token, "transient", false).unwrap();
            }
            if n < 3 {
                assert_eq!(env.status_of(&id), "pending", "{last}: failure {n} of 3");
                due_now(&env, &id);
            }
        }
        assert_eq!(env.status_of(&id), "dead", "{last}: three in a row");
        assert_eq!(
            env.admin()
                .query(
                    "select count(*)::text from task_dead_notices where task_id = $1::uuid",
                    &[Some(&id)],
                )
                .unwrap()
                .rows[0][0]
                .as_deref(),
            Some("1"),
            "{last}: the dead transition wrote its one notice"
        );
    }
}

#[test]
fn a_task_that_just_woke_backs_off_as_a_first_failure() {
    let env = Env::new();
    let q = env.queue();
    let id = add_with(&q, "woke", "woke", 20);
    // Ten failures in a row push the backoff to its cap.
    for _ in 0..10 {
        let c = q.claim("woke", "w", 60).unwrap().unwrap();
        q.fail(&id, &c.token, "transient", false).unwrap();
        due_now(&env, &id);
    }
    let c = q.claim("woke", "w", 60).unwrap().unwrap();
    q.park(&id, &c.token, 0).unwrap();
    let c = q.claim("woke", "w", 60).unwrap().unwrap();
    assert!(!q
        .fail(&id, &c.token, "one error after the wake", false)
        .unwrap());
    let wait = wait_secs(&env, &id);
    assert!(
        wait > 0.0 && wait <= 3.0,
        "the first failure after a wake backs off 2 s, not the cap: saw {wait}"
    );
}
