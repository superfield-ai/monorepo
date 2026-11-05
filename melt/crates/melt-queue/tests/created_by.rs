//! `created_by` on tasks enqueued directly and on tasks a claimed task causes, against real Postgres
//! (feature melt-queue-enqueue-carries-created-by, blueprint TQ-P-006, TQ-X-007).
//!
//! - An enqueue with `created_by` writes it, and the claim shows it. An enqueue with none stays None.
//! - A blank or over-long `created_by` is refused and nothing is written.
//! - A task a schedule fired enqueues a child through [`Queue::enqueue_for_task`]; the child carries the
//!   schedule's person, read from the parent row under its live claim. A caller-named `created_by` is refused, and
//!   a wrong parent token writes nothing.
//! - Defeat run: with the column dropped from the insert, the inherit assertion fails.
//!
//! Postgres comes from `melt_runtime::testpg`. Evidence class: ADVISORY (developer-host rootless Postgres).

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::schedules::NewSchedule;
use melt_queue::{apply, Claimed, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;

/// 2026-11-04T00:00:00Z.
const T0: i64 = 1_793_750_400;
const POLL: &str = "poller";
const DOWNLOAD: &str = "fetcher";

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

    fn created_by(&self, id: &str) -> Option<String> {
        self.admin()
            .query(
                "select created_by from task_queue where id = $1::uuid",
                &[Some(id)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
    }

    fn tasks(&self) -> usize {
        self.admin()
            .query("select count(*)::text from task_queue", &[])
            .unwrap()
            .rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }
}

#[test]
fn an_enqueue_with_created_by_writes_it_and_the_claim_shows_it() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"doc_id": "d1"});
    let e = q
        .enqueue(&NewTask::new(DOWNLOAD, "get", &p, "k1").with_created_by(Some("user-a")))
        .unwrap();
    assert_eq!(env.created_by(&e.id).as_deref(), Some("user-a"));
    let c = q.claim(DOWNLOAD, "w1", 60).unwrap().unwrap();
    assert_eq!(c.id, e.id);
    assert_eq!(c.created_by.as_deref(), Some("user-a"));

    // enqueue_in writes it too.
    let mut admin = env.admin();
    let e2 = admin
        .transaction(|tx| {
            q.enqueue_in(
                tx,
                &NewTask::new(DOWNLOAD, "get", &p, "k2").with_created_by(Some("user-b")),
            )
        })
        .unwrap();
    assert_eq!(env.created_by(&e2.id).as_deref(), Some("user-b"));
}

#[test]
fn an_enqueue_with_none_stays_none() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"doc_id": "d1"});
    let e = q.enqueue(&NewTask::new(DOWNLOAD, "get", &p, "k1")).unwrap();
    assert_eq!(env.created_by(&e.id), None);
    assert_eq!(
        q.claim(DOWNLOAD, "w1", 60).unwrap().unwrap().created_by,
        None
    );
}

#[test]
fn a_blank_or_overlong_created_by_is_refused_and_nothing_is_written() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"doc_id": "d1"});
    let long = "u".repeat(257);
    for bad in ["", "   ", "\t", long.as_str(), "a\nb"] {
        let r = q.enqueue(&NewTask::new(DOWNLOAD, "get", &p, "k").with_created_by(Some(bad)));
        assert!(matches!(r, Err(QueueError::Invalid(_))), "{bad:?}: {r:?}");
    }
    assert_eq!(env.tasks(), 0);
}

/// Fire a schedule written by `who` and claim the task it fired.
fn fired_parent(q: &Queue, who: &str) -> Claimed {
    let p = json!({"feed_id": "f1"});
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
    assert_eq!(q.sweep_schedules(T0 + 300).unwrap().fired.len(), 1);
    let parent = q.claim(POLL, "poll-worker", 60).unwrap().unwrap();
    assert_eq!(parent.created_by.as_deref(), Some(who));
    parent
}

/// The child's `created_by` after a schedule-fired parent enqueues it through the inherit path.
fn inherited(q: &Queue, env: &Env) -> Option<String> {
    let parent = fired_parent(q, "user-a");
    let p = json!({"item_id": "i1"});
    let child = q
        .enqueue_for_task(
            &parent.id,
            &parent.token,
            &NewTask::new(DOWNLOAD, "download", &p, "item:i1"),
        )
        .unwrap();
    assert!(child.created);
    env.created_by(&child.id)
}

#[test]
fn a_schedule_fired_parent_passes_its_created_by_to_a_child() {
    let env = Env::new();
    let q = env.queue();
    assert_eq!(inherited(&q, &env).as_deref(), Some("user-a"));
    let c = q.claim(DOWNLOAD, "w1", 60).unwrap().unwrap();
    assert_eq!(c.created_by.as_deref(), Some("user-a"));
}

#[test]
fn a_caller_named_created_by_on_the_inherit_path_is_refused() {
    let env = Env::new();
    let q = env.queue();
    let parent = fired_parent(&q, "user-a");
    let p = json!({"item_id": "i1"});
    let before = env.tasks();
    let r = q.enqueue_for_task(
        &parent.id,
        &parent.token,
        &NewTask::new(DOWNLOAD, "download", &p, "item:i1").with_created_by(Some("user-mallory")),
    );
    assert!(matches!(r, Err(QueueError::Invalid(_))), "{r:?}");
    assert_eq!(env.tasks(), before, "nothing is written");
}

#[test]
fn a_wrong_parent_token_writes_nothing() {
    let env = Env::new();
    let q = env.queue();
    let parent = fired_parent(&q, "user-a");
    let p = json!({"item_id": "i1"});
    let before = env.tasks();
    let r = q.enqueue_for_task(
        &parent.id,
        "00000000-0000-0000-0000-000000000000",
        &NewTask::new(DOWNLOAD, "download", &p, "item:i1"),
    );
    assert!(matches!(r, Err(QueueError::InvalidTransition(_))), "{r:?}");
    assert_eq!(env.tasks(), before);
}

#[test]
fn a_parent_no_person_caused_gives_a_child_with_none() {
    let env = Env::new();
    let q = env.queue();
    let p = json!({"feed_id": "f1"});
    q.enqueue(&NewTask::new(POLL, "poll", &p, "direct"))
        .unwrap();
    let parent = q.claim(POLL, "poll-worker", 60).unwrap().unwrap();
    let child = q
        .enqueue_for_task(
            &parent.id,
            &parent.token,
            &NewTask::new(DOWNLOAD, "download", &p, "item:i1"),
        )
        .unwrap();
    assert_eq!(env.created_by(&child.id), None, "no identity is invented");
}

#[test]
fn defeat_run_without_the_column_in_the_insert_the_inherit_test_fails() {
    let env = Env::new();
    let mut q = env.queue();
    q.defeat_enqueue_created_by_for_test();
    assert_ne!(
        inherited(&q, &env).as_deref(),
        Some("user-a"),
        "defeat run: the inherit assertion must fail when the insert drops created_by"
    );
}
