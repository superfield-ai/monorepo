//! External effects under at-least-once execution, on real Postgres. The queue fences its own state with the
//! claim token. It cannot stop a handler from causing an effect twice. These tests show what the destination
//! has to do with `Task::idempotency_key` and `Task::fence` (docs/design/scheduler.md, "Effects and retries").
//!
//! The destination here is a fixture: two tables in the app database, written through the admin role. Each case
//! runs twice. With the destination guards on, the effect is applied once and the stale writer is refused.
//! With the guards off and the queue's tokens unchanged, the effect repeats and the stale write wins. The
//! second run is the defeat run: it shows the first run's assertions are not satisfied by the queue alone.
//!
//! What this proves: the key is the same on every attempt, the fence rises on every claim, the queue refuses
//! the old claim's transitions, and a destination that dedupes on the key and compares the fence behaves as
//! stated. What it does not prove: exactly-once effects in general, cancellation of the old handler, or any
//! protected-profile behavior.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::{apply, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::Task;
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
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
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
            8,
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
}

/// The application's side. `guarded` turns on deduplication by key and the fence comparison. The queue is the
/// same in both modes.
struct Destination {
    c: Connection,
    guarded: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Landed {
    Applied,
    Duplicate,
    StaleWriter,
}

impl Destination {
    fn new(mut c: Connection, guarded: bool) -> Destination {
        c.batch_execute(
            "create table ledger_guarded (idem_key text primary key, fence bigint not null);
             create table ledger_open (idem_key text, fence bigint not null);
             create table doc (k text primary key, fence bigint not null, body text not null)",
        )
        .unwrap();
        Destination { c, guarded }
    }

    /// An append-only effect, such as a payment. One row per key when guarded. The key insert and the effect
    /// are one statement, so a crash cannot leave one without the other.
    fn charge(&mut self, t: &Task) -> Landed {
        let sql = if self.guarded {
            "insert into ledger_guarded (idem_key, fence) values ($1, $2::bigint) on conflict (idem_key) do nothing"
        } else {
            "insert into ledger_open (idem_key, fence) values ($1, $2::bigint)"
        };
        let r = self
            .c
            .query(
                sql,
                &[Some(&t.idempotency_key), Some(&t.fence().to_string())],
            )
            .unwrap();
        if r.affected() == Some(1) {
            Landed::Applied
        } else {
            Landed::Duplicate
        }
    }

    fn charges(&mut self, key: &str) -> usize {
        let table = if self.guarded {
            "ledger_guarded"
        } else {
            "ledger_open"
        };
        self.c
            .query(
                &format!("select count(*)::text from {table} where idem_key = $1"),
                &[Some(key)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A mutable effect, such as an overwrite of a document. When guarded, the write lands only if its fence is
    /// higher than the stored one.
    fn put(&mut self, t: &Task, body: &str) -> Landed {
        let sql = if self.guarded {
            "insert into doc (k, fence, body) values ($1, $2::bigint, $3)
             on conflict (k) do update set fence = excluded.fence, body = excluded.body where doc.fence < excluded.fence"
        } else {
            "insert into doc (k, fence, body) values ($1, $2::bigint, $3)
             on conflict (k) do update set fence = excluded.fence, body = excluded.body"
        };
        let r = self
            .c
            .query(
                sql,
                &[
                    Some(&t.idempotency_key),
                    Some(&t.fence().to_string()),
                    Some(body),
                ],
            )
            .unwrap();
        if r.affected() == Some(1) {
            Landed::Applied
        } else {
            Landed::StaleWriter
        }
    }

    fn body(&mut self, key: &str) -> String {
        self.c
            .query("select body from doc where k = $1", &[Some(key)])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
    }
}

fn as_task(c: melt_queue::Claimed) -> (Task, String) {
    let token = c.token.clone();
    (
        Task {
            id: c.id,
            job_type: c.job_type,
            payload: c.payload,
            idempotency_key: c.idempotency_key,
            attempt: c.attempt,
            max_attempts: c.max_attempts,
            token: c.token,
            traceparent: c.traceparent,
        },
        token,
    )
}

/// Let the claim lapse, sweep it back to the queue and make it runnable now.
fn expire_and_requeue(env: &Env, q: &Queue, id: &str) {
    env.admin()
        .batch_execute(&format!(
            "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'"
        ))
        .unwrap();
    assert_eq!(q.sweep(&env.audit()).unwrap().requeued, 1);
    env.admin()
        .batch_execute(&format!(
            "update task_queue set run_after = now() where id = '{id}'"
        ))
        .unwrap();
}

struct LostAck {
    key_first: String,
    key_second: String,
    fence_first: u64,
    fence_second: u64,
    first_applied: Landed,
    second_applied: Landed,
    rows: usize,
    old_complete_refused: bool,
    final_status: String,
}

/// The handler commits its effect, the completion never reaches the queue, the claim expires and the sweep
/// hands the task to a second claim.
fn lost_completion(guarded: bool) -> LostAck {
    let env = Env::new();
    let q = env.queue();
    let key = "invoice-17";
    let id = q
        .enqueue(&NewTask::new("coder", "charge", &json!({}), key))
        .unwrap()
        .id;
    let mut dest = Destination::new(env.admin(), guarded);

    let (t1, tok1) = as_task(q.claim("coder", "w-1", 60).unwrap().unwrap());
    q.start(&t1.id, &t1.token).unwrap();
    let first_applied = dest.charge(&t1);
    // The completion is lost here: the worker never reaches `complete`, or the API never answers.

    expire_and_requeue(&env, &q, &id);
    let (t2, _) = as_task(q.claim("coder", "w-2", 60).unwrap().unwrap());
    q.start(&t2.id, &t2.token).unwrap();
    let second_applied = dest.charge(&t2);
    q.submitting(&t2.id, &t2.token).unwrap();
    q.complete(&t2.id, &t2.token).unwrap();

    let old_complete_refused = matches!(
        q.complete(&t1.id, &tok1),
        Err(QueueError::InvalidTransition(_))
    );
    let final_status = env
        .admin()
        .query(
            "select status from task_queue where id = $1::uuid",
            &[Some(&id)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    LostAck {
        key_first: t1.idempotency_key.clone(),
        key_second: t2.idempotency_key.clone(),
        fence_first: t1.fence(),
        fence_second: t2.fence(),
        first_applied,
        second_applied,
        rows: dest.charges(key),
        old_complete_refused,
        final_status,
    }
}

#[test]
fn a_lost_completion_repeats_no_effect_when_the_destination_dedupes_on_the_key() {
    let r = lost_completion(true);
    assert_eq!(
        r.key_first, r.key_second,
        "the key is stable across retries"
    );
    assert_eq!(r.key_first, "invoice-17");
    assert!(r.fence_second > r.fence_first, "the fence rises per claim");
    assert_eq!((r.fence_first, r.fence_second), (1, 2));
    assert_eq!(r.first_applied, Landed::Applied);
    assert_eq!(
        r.second_applied,
        Landed::Duplicate,
        "the retry ran the handler again"
    );
    assert_eq!(r.rows, 1, "one effect at the destination");
    assert!(
        r.old_complete_refused,
        "the queue refuses the old claim's token"
    );
    assert_eq!(r.final_status, "completed");
}

#[test]
fn defeat_run_without_destination_dedup_the_queue_tokens_alone_repeat_the_effect() {
    let r = lost_completion(false);
    // The queue behaved exactly as above. Only the destination guard is off.
    assert!(r.old_complete_refused);
    assert_eq!(r.final_status, "completed");
    assert_eq!(r.second_applied, Landed::Applied);
    assert_eq!(
        r.rows, 2,
        "the effect repeated, so the guarded case's rows == 1 fails"
    );
}

struct Resumed {
    stale_result: Landed,
    body: String,
    old_submitting_refused: bool,
    old_complete_refused: bool,
    final_status: String,
}

/// A handler outlives its claim. A second claim writes. The first handler then resumes and writes.
fn stale_writer(guarded: bool) -> Resumed {
    let env = Env::new();
    let q = env.queue();
    let key = "doc-9";
    let id = q
        .enqueue(&NewTask::new("coder", "rewrite", &json!({}), key))
        .unwrap()
        .id;
    let mut dest = Destination::new(env.admin(), guarded);

    let (t1, tok1) = as_task(q.claim("coder", "w-1", 60).unwrap().unwrap());
    q.start(&t1.id, &t1.token).unwrap();
    // The first handler stalls. Its claim lapses and is swept.
    expire_and_requeue(&env, &q, &id);
    let (t2, _) = as_task(q.claim("coder", "w-2", 60).unwrap().unwrap());
    q.start(&t2.id, &t2.token).unwrap();
    assert_eq!(dest.put(&t2, "new"), Landed::Applied);
    q.submitting(&t2.id, &t2.token).unwrap();
    q.complete(&t2.id, &t2.token).unwrap();

    // The old handler was never stopped. It resumes and writes.
    let stale_result = dest.put(&t1, "old");
    let old_submitting_refused = matches!(
        q.submitting(&t1.id, &tok1),
        Err(QueueError::InvalidTransition(_))
    );
    let old_complete_refused = matches!(
        q.complete(&t1.id, &tok1),
        Err(QueueError::InvalidTransition(_))
    );
    let final_status = env
        .admin()
        .query(
            "select status from task_queue where id = $1::uuid",
            &[Some(&id)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    Resumed {
        stale_result,
        body: dest.body(key),
        old_submitting_refused,
        old_complete_refused,
        final_status,
    }
}

#[test]
fn a_resumed_old_attempt_is_refused_by_the_destination_fence() {
    let r = stale_writer(true);
    assert!(r.old_submitting_refused && r.old_complete_refused);
    assert_eq!(r.final_status, "completed");
    assert_eq!(r.stale_result, Landed::StaleWriter);
    assert_eq!(r.body, "new", "the successor's write stands");
}

#[test]
fn defeat_run_without_a_destination_fence_the_stale_write_wins_despite_queue_tokens() {
    let r = stale_writer(false);
    // The queue still refused the old token for its own state.
    assert!(r.old_submitting_refused && r.old_complete_refused);
    assert_eq!(r.final_status, "completed");
    assert_eq!(r.stale_result, Landed::Applied);
    assert_eq!(
        r.body, "old",
        "the stale write overwrote the successor, so the guarded case fails"
    );
}
