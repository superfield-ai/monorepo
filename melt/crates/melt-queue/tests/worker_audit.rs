//! `worker.audit` against real Postgres (`melt_runtime::testpg`), through `WorkerApiHandler::handle`
//! (feature melt-queue-worker-audit-bounded-and-claim-bound).
//!
//! - A worker can audit only a task it holds, proven by the live claim token as other worker ops do. Naming a task
//!   another worker holds is refused with 403, even with that worker's token, and writes nothing to the durable
//!   audit log or the test list. A token that is not the live claim is refused with 409, as is an audit after the
//!   task completed.
//! - The in-memory list (the `recorded-audits` test feature) is bounded: 100,000 audit calls leave it at
//!   `MAX_RECORDED_AUDITS`, the newest kept.
//! - Defeat run: with the claim check removed from `handle_audit`, the foreign-task test fails, because worker A's
//!   audit naming worker B's task is accepted and lands in the audit log.

use std::sync::Arc;

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerBinding, MAX_RECORDED_AUDITS, OP_AUDIT};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{Peer, RequestHead, TraceContext};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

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
    queue: Arc<Queue>,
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
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            4,
        )));
        Env { pg, queue }
    }

    fn audit_log(&self) -> Arc<AuditLog> {
        Arc::new(AuditLog::new(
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
        ))
    }

    /// A handler with the durable audit log and workers A and B enrolled under certificates `fp-a` and `fp-b`.
    fn handler(&self, durable: bool) -> Arc<WorkerApiHandler> {
        let o = opts(
            &self.pg,
            &self.pg.name("app_rw"),
            "pw",
            &self.pg.name("superfield_app"),
        );
        let h = WorkerApiHandler::with_listen_connector(
            Arc::clone(&self.queue),
            durable.then(|| self.audit_log()),
            move || Connection::connect(&o),
        );
        for w in ["a", "b"] {
            h.enroll_worker(format!("fp-{w}"), binding(&format!("worker-{w}")));
        }
        h
    }

    /// Durable audit rows naming `task_id`.
    fn durable_rows(&self, task_id: &str) -> Vec<(Option<String>, Option<String>)> {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_audit"),
        ))
        .unwrap()
        .query(
            "select action, actor_id from audit_log where resource_id = $1 order by id",
            &[Some(task_id)],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect()
    }
}

fn binding(worker_id: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker_id.into(),
        incarnation: String::new(),
    }
}

/// One `worker.audit` call from enrolled worker `w` (`a` or `b`).
fn audit(h: &WorkerApiHandler, w: &str, task_id: &str, token: &str, status: &str) -> (u16, Value) {
    let body = json!({
        "tenant": TENANT,
        "agent_type": AGENT,
        "worker_id": format!("worker-{w}"),
        "incarnation": "",
        "task_id": task_id,
        "token": token,
        "record_agent_type": AGENT,
        "operation": "run",
        "input_hash": HASH,
        "output_hash": HASH,
        "status": status,
    });
    let (code, reply) = h.handle(
        Peer {
            fingerprint: format!("fp-{w}"),
        },
        RequestHead {
            trace: TraceContext::new_root(),
            op: OP_AUDIT.into(),
        },
        serde_json::to_vec(&body).unwrap(),
    );
    (code, serde_json::from_slice(&reply).unwrap_or(Value::Null))
}

#[test]
fn worker_audit_naming_a_task_the_worker_does_not_hold_is_refused_with_403_and_writes_nothing() {
    let env = Env::new();
    let h = env.handler(true);
    let q = &env.queue;
    let task = q
        .enqueue(&NewTask::new(AGENT, "work", &json!({}), "held-by-b"))
        .unwrap()
        .id;
    let claim_b = q.claim(AGENT, "worker-b", 600).unwrap().expect("B claims");
    assert_eq!(claim_b.id, task);

    // Worker A names B's task: with a token of its own making, and even with B's live token.
    let guessed = "00000000-0000-4000-8000-000000000000";
    for token in [guessed, claim_b.token.as_str()] {
        let (code, reply) = audit(&h, "a", &task, token, "completed");
        assert_eq!(code, 403, "A audits B's task with {token}: {reply}");
        assert_eq!(reply["error"], "claim_owner_mismatch", "{reply}");
    }
    // B itself, with a token that is not its live claim.
    let (code, reply) = audit(&h, "b", &task, guessed, "completed");
    assert_eq!((code, &reply["error"]), (409, &json!("invalid_token")));
    // A task no one holds.
    let idle = q
        .enqueue(&NewTask::new(AGENT, "work", &json!({}), "idle"))
        .unwrap()
        .id;
    assert_eq!(audit(&h, "a", &idle, guessed, "completed").0, 409);

    assert!(
        env.durable_rows(&task).is_empty(),
        "a refused audit writes nothing"
    );
    assert!(
        env.durable_rows(&idle).is_empty(),
        "a refused audit writes nothing"
    );
    assert!(h.recorded_audits().is_empty());

    // The holder, with its live token, is accepted: one durable row, one recorded copy.
    let (code, reply) = audit(&h, "b", &task, &claim_b.token, "completed");
    assert_eq!(code, 200, "{reply}");
    assert_eq!(
        env.durable_rows(&task),
        [(
            Some("worker.run.completed".to_string()),
            Some("worker-b".to_string())
        )]
    );
    let recorded = h.recorded_audits();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        (recorded[0].worker_id.as_str(), recorded[0].task_id.as_str()),
        ("worker-b", task.as_str())
    );

    // Once the claim ends, the same token proves nothing.
    q.start(&task, &claim_b.token).unwrap();
    q.submitting(&task, &claim_b.token).unwrap();
    q.complete(&task, &claim_b.token).unwrap();
    let (code, reply) = audit(&h, "b", &task, &claim_b.token, "late");
    assert_eq!((code, &reply["error"]), (409, &json!("invalid_token")));
    assert_eq!(env.durable_rows(&task).len(), 1);
    assert_eq!(h.recorded_audits().len(), 1);
}

#[test]
fn a_hundred_thousand_audit_calls_leave_the_in_memory_list_at_its_bound() {
    let env = Env::new();
    let h = env.handler(false);
    let q = &env.queue;
    let task = q
        .enqueue(&NewTask::new(AGENT, "work", &json!({}), "looped"))
        .unwrap()
        .id;
    let claim = q.claim(AGENT, "worker-a", 3600).unwrap().expect("A claims");
    const CALLS: usize = 100_000;
    for i in 0..CALLS {
        let (code, reply) = audit(&h, "a", &task, &claim.token, &format!("s{i}"));
        assert_eq!(code, 200, "call {i}: {reply}");
        if i % 10_000 == 0 {
            assert!(h.recorded_audits().len() <= MAX_RECORDED_AUDITS);
        }
    }
    let recorded = h.recorded_audits();
    assert_eq!(recorded.len(), MAX_RECORDED_AUDITS);
    assert_eq!(
        recorded[0].status,
        format!("s{}", CALLS - MAX_RECORDED_AUDITS),
        "the oldest go first"
    );
    assert_eq!(
        recorded[MAX_RECORDED_AUDITS - 1].status,
        format!("s{}", CALLS - 1)
    );
}
