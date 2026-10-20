//! The task queue against real Postgres.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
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
        "update task_queue set attempts = 10, max_attempts = 20 where id = '{id}'"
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
    env.sql(&format!("update task_queue set attempts = 10, max_attempts = 20, claim_expires_at = now() - interval '1 second' where id = '{swept}'"));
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
