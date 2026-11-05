//! `Queue::enqueue_in` against real Postgres: an app's rows and its tasks commit or roll back together, and the
//! worker is notified only when the caller's transaction commits.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::escape::quote_ident;
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use melt_queue::{apply, listen, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::json;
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
        let env = Env { pg };
        apply(&mut env.admin()).unwrap();
        let app_role = quote_ident(&env.pg.name("app_rw")).unwrap();
        env.admin()
            .batch_execute(&format!(
                "create table app_docs (id text primary key); grant select, insert on app_docs to {app_role}"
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

    fn count(&self, sql: &str, param: &str) -> i64 {
        self.admin().query(sql, &[Some(param)]).unwrap().rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn docs(&self, id: &str) -> i64 {
        self.count("select count(*) from app_docs where id = $1", id)
    }

    fn tasks(&self, key: &str) -> i64 {
        self.count(
            "select count(*) from task_queue where idempotency_key = $1",
            key,
        )
    }
}

fn task<'a>(payload: &'a serde_json::Value, key: &'a str) -> NewTask<'a> {
    NewTask::new("ingest", "index", payload, key)
}

#[test]
fn an_app_row_and_its_task_commit_together_and_the_worker_hears_only_the_commit() {
    let env = Env::new();
    let q = env.queue();
    let mut worker_side = env.app();
    listen(&mut worker_side, "ingest").unwrap();
    let payload = json!({"doc_id": "d1"});

    let mut app = env.app();
    let id = app
        .transaction(|tx| {
            tx.query("insert into app_docs (id) values ($1)", &[Some("d1")])?;
            let e = q.enqueue_in(tx, &task(&payload, "ingest:d1"))?;
            assert!(e.created);
            assert_eq!(
                env.tasks("ingest:d1"),
                0,
                "the task is not visible outside the transaction before commit"
            );
            assert!(
                worker_side
                    .wait_notification(Duration::from_millis(500))
                    .unwrap()
                    .is_none(),
                "no notify is delivered before the commit"
            );
            Ok::<_, QueueError>(e.id)
        })
        .unwrap();

    assert_eq!(env.docs("d1"), 1);
    assert_eq!(env.tasks("ingest:d1"), 1);
    let n = worker_side
        .wait_notification(Duration::from_secs(10))
        .unwrap()
        .expect("the commit notifies the worker channel");
    assert_eq!(
        (n.channel.as_str(), n.payload.as_str()),
        ("task_queue_ingest", id.as_str())
    );
    let claimed = q.claim("ingest", "w1", 60).unwrap().unwrap();
    assert_eq!(claimed.id, id);
    assert_eq!(claimed.payload, payload);
}

#[test]
fn a_fault_after_enqueue_rolls_back_the_row_the_task_and_the_notify() {
    let env = Env::new();
    let q = env.queue();
    let mut worker_side = env.app();
    listen(&mut worker_side, "ingest").unwrap();
    let payload = json!({"doc_id": "d2"});

    let mut app = env.app();
    let r: Result<(), QueueError> = app.transaction(|tx| {
        tx.query("insert into app_docs (id) values ($1)", &[Some("d2")])?;
        q.enqueue_in(tx, &task(&payload, "ingest:d2"))?;
        Err(QueueError::Pg(PgError::Protocol(
            "injected fault after enqueue".into(),
        )))
    });
    assert!(r.is_err());

    assert_eq!(env.docs("d2"), 0, "the app row rolled back");
    assert_eq!(env.tasks("ingest:d2"), 0, "the task rolled back");
    assert!(
        worker_side
            .wait_notification(Duration::from_secs(1))
            .unwrap()
            .is_none(),
        "a rolled-back enqueue wakes no worker"
    );
    assert!(q.claim("ingest", "w1", 60).unwrap().is_none());
    // The key is free again: a retry of the whole transaction enqueues it.
    let mut app = env.app();
    let e = app
        .transaction(|tx| q.enqueue_in(tx, &task(&payload, "ingest:d2")))
        .unwrap();
    assert!(e.created);
}

#[test]
fn the_same_key_twice_in_one_transaction_yields_one_task() {
    let env = Env::new();
    let q = env.queue();
    let payload = json!({"doc_id": "d3"});

    let mut app = env.app();
    let (a, b) = app
        .transaction(|tx| {
            let a = q.enqueue_in(tx, &task(&payload, "ingest:d3"))?;
            let b = q.enqueue_in(tx, &task(&payload, "ingest:d3"))?;
            Ok::<_, QueueError>((a, b))
        })
        .unwrap();
    assert!(a.created);
    assert!(!b.created);
    assert_eq!(a.id, b.id);
    assert_eq!(env.tasks("ingest:d3"), 1);
    // A later pooled enqueue with the same key also returns the committed task.
    let c = q.enqueue(&task(&payload, "ingest:d3")).unwrap();
    assert_eq!((c.id, c.created), (a.id, false));
}

#[test]
fn enqueue_in_refuses_what_enqueue_refuses_and_writes_nothing() {
    let env = Env::new();
    let q = env.queue();
    let bad = json!({"email": "x"});
    let mut app = env.app();
    let r = app.transaction(|tx| q.enqueue_in(tx, &task(&bad, "ingest:bad")));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    assert!(matches!(
        q.enqueue(&task(&bad, "ingest:bad")),
        Err(QueueError::Invalid(_))
    ));
    let ok = json!({"doc_id": "d4"});
    let r = app.transaction(|tx| q.enqueue_in(tx, &NewTask::new("Bad-Type", "index", &ok, "k")));
    assert!(matches!(r, Err(QueueError::Invalid(_))));
    assert_eq!(env.tasks("ingest:bad"), 0);
}
