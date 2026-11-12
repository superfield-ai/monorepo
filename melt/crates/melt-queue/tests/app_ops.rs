//! App ops (`WorkerApiHandler::register_app_op`) against real Postgres (`melt_runtime::testpg`) and a real
//! `WorkerApiServer` over mutual-TLS QUIC (docs/design/scheduler.md, "App ops").
//!
//! - A bound worker with a live claim reaches the app's handler with its enrolled binding, the proven task id and
//!   the JSON body.
//! - Refusals before the handler runs: an agent type the op does not allow, no live claim (wrong token, completed
//!   task), a claim of another worker (a certificate bound to another worker naming this worker, and another
//!   worker naming this worker's task and token), and an unregistered op. A name that would shadow a built-in op is
//!   refused at registration.
//! - Defeat run: with the caller binding off, the wrong-worker case fails, because worker B reaches the handler as
//!   worker A.
//! - The handler gets the proven task's `created_by` from its row, never from the body, and a child task it enqueues
//!   with it names the same person (TQ-P-006, feature melt-queue-enqueue-carries-created-by).
//! - The handler gets the proven task's `job_type` and payload from its row, never from the body, so an app op needs
//!   no SQL against `task_queue` (feature melt-queue-dead-task-event-and-app-op-task-fields).
//! - The handler gets the caller's `traceparent` from the body, validated: a task it enqueues with `enqueue_in` in its
//!   own transaction carries the worker's trace. A malformed value is dropped. The trace context is never identity:
//!   the binding and the claim proof decide alone (feature melt-queue-app-op-trace-context). Defeat run: a caller
//!   that sends only a new root trace, as `raw_call` did before, fails the trace assertion. The worker half, a real
//!   handler calling `QuicWorkerApi::raw_call`, is `crates/melt-worker/tests/telemetry_export.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{
    AppOpCall, AppOpError, WorkerApiHandler, WorkerApiServer, WorkerBinding, BUILT_IN_OPS,
};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{BlockingClient, Identity, TraceContext, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const OTHER_AGENT: &str = "reviewer";
const WORKER: &str = "worker-a";
const OP: &str = "app.page_commit";

fn scratch(prefix: &str) -> PathBuf {
    let parent = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = parent.join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Pki {
    dir: PathBuf,
    ca: Vec<u8>,
}

impl Pki {
    fn new(dir: &Path) -> Pki {
        let dir = dir.join("pki");
        std::fs::create_dir_all(&dir).unwrap();
        openssl(
            &dir,
            &[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "2",
                "-subj",
                "/CN=melt-queue-app-ops-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign",
            ],
        );
        std::fs::write(
            dir.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
        )
        .unwrap();
        let ca = std::fs::read(dir.join("ca.pem")).unwrap();
        Pki { dir, ca }
    }

    fn trust(&self) -> Trust {
        Trust::from_ca_pem(&self.ca).unwrap()
    }

    fn issue(&self, name: &str) -> Identity {
        let (key, csr, pem) = (
            format!("{name}.key"),
            format!("{name}.csr"),
            format!("{name}.pem"),
        );
        openssl(
            &self.dir,
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                &key,
                "-out",
                &csr,
                "-subj",
                &format!("/CN={name}"),
            ],
        );
        openssl(
            &self.dir,
            &[
                "x509",
                "-req",
                "-in",
                &csr,
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                &pem,
                "-days",
                "2",
                "-extfile",
                "ext.cnf",
            ],
        );
        Identity::from_pem(
            &std::fs::read(self.dir.join(&pem)).unwrap(),
            &std::fs::read(self.dir.join(&key)).unwrap(),
        )
        .unwrap()
    }
}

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
    _pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
    calls: Arc<Mutex<Vec<AppOpCall>>>,
    client: BlockingClient,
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
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            4,
        )));
        let dir = scratch("melt-queue-app-ops");
        let pki = Pki::new(&dir);
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        handler
            .register_app_op(
                OP,
                &[AGENT],
                Arc::new(move |call: &AppOpCall| {
                    seen.lock().unwrap().push(call.clone());
                    (200, json!({ "committed": call.body.get("page").cloned() }))
                }),
            )
            .unwrap();
        let worker = pki.issue("worker-a");
        handler.enroll_worker(worker.fingerprint(), binding(AGENT, WORKER));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.issue("api-server"),
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        let client =
            BlockingClient::new(server.local_addr(), "localhost", &worker, &pki.trust()).unwrap();
        Env {
            _pg: pg,
            dir,
            pki,
            queue,
            handler,
            server,
            calls,
            client,
        }
    }

    /// Enroll another worker certificate and return a client that presents it.
    fn enroll(&self, cert: &str, agent_type: &str, worker_id: &str) -> BlockingClient {
        let id = self.pki.issue(cert);
        self.handler
            .enroll_worker(id.fingerprint(), binding(agent_type, worker_id));
        BlockingClient::new(
            self.server.local_addr(),
            "localhost",
            &id,
            &self.pki.trust(),
        )
        .unwrap()
    }

    /// Enqueue one task of `agent_type` and claim it as `worker_id`. Returns `(task_id, token)`.
    fn claimed(&self, agent_type: &str, worker_id: &str, key: &str) -> (String, String) {
        let id = self
            .queue
            .enqueue(&NewTask::new(
                agent_type,
                "ingest_page",
                &json!({ "k": key }),
                key,
            ))
            .unwrap()
            .id;
        let task = self
            .queue
            .claim(agent_type, worker_id, 60)
            .unwrap()
            .unwrap();
        assert_eq!(task.id, id);
        (id, task.token)
    }

    fn handler_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn binding(agent_type: &str, worker_id: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: agent_type.into(),
        worker_id: worker_id.into(),
        incarnation: String::new(),
    }
}

// SCOUT(melt-protocol-dead-surface-removal) TEST: this body builder carries tenant, agent_type, worker_id and incarnation; drop them (keep task_id,
// token and page) if scope comes from the fingerprint. Callers: wrong_worker_case and the app-op tests.
fn request(agent_type: &str, worker_id: &str, task: &str, token: &str) -> Value {
    json!({
        "tenant": TENANT,
        "agent_type": agent_type,
        "worker_id": worker_id,
        "incarnation": "",
        "task_id": task,
        "token": token,
        "page": 7,
    })
}

fn call(client: &BlockingClient, op: &str, req: &Value) -> (u16, Value) {
    let r = client
        .call(op, &TraceContext::new_root(), req.to_string().as_bytes())
        .unwrap();
    (
        r.status,
        serde_json::from_slice(&r.body).unwrap_or(Value::Null),
    )
}

fn error_code(v: &Value) -> &str {
    v.get("error").and_then(Value::as_str).unwrap_or("")
}

#[test]
fn a_bound_worker_with_a_live_claim_reaches_the_handler_with_its_binding_and_task_id() {
    let env = Env::new();
    let (task, token) = env.claimed(AGENT, WORKER, "live");
    let req = request(AGENT, WORKER, &task, &token);
    let (status, body) = call(&env.client, OP, &req);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({ "committed": 7 }));
    let calls = env.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].binding, binding(AGENT, WORKER));
    assert_eq!(calls[0].task_id, task);
    assert_eq!(calls[0].body, req);
}

#[test]
fn a_caller_of_an_agent_type_the_op_does_not_allow_is_refused_before_the_handler() {
    let env = Env::new();
    // The reviewer holds a live claim of its own task, so only the agent type check refuses it.
    let client = env.enroll("worker-r", OTHER_AGENT, "worker-r");
    let (task, token) = env.claimed(OTHER_AGENT, "worker-r", "reviewer-task");
    let (status, body) = call(
        &client,
        OP,
        &request(OTHER_AGENT, "worker-r", &task, &token),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(error_code(&body), "agent_type_not_allowed");
    assert_eq!(env.handler_calls(), 0);
}

#[test]
fn a_caller_without_a_live_claim_is_refused_before_the_handler() {
    let env = Env::new();
    let refused = |task: &str, token: &str, what: &str| {
        let (status, body) = call(&env.client, OP, &request(AGENT, WORKER, task, token));
        assert_eq!(status, 409, "{what}: {body}");
        assert_eq!(error_code(&body), "invalid_token", "{what}");
    };
    let (live, _) = env.claimed(AGENT, WORKER, "wrong-token");
    refused(&live, "00000000-0000-4000-8000-000000000001", "wrong token");
    refused(&live, "", "no token");
    refused("", "", "no task");
    let (done, token) = env.claimed(AGENT, WORKER, "completed");
    env.queue.start(&done, &token).unwrap();
    env.queue.submitting(&done, &token).unwrap();
    env.queue.complete(&done, &token).unwrap();
    refused(&done, &token, "completed task");
    assert_eq!(env.handler_calls(), 0);
}

// SCOUT(melt-protocol-dead-surface-removal) TEST: if worker scope comes from the fingerprint, the wrong-worker,
// tenant_mismatch, type_mismatch, worker_mismatch and incarnation_mismatch assertions move to fingerprint-derived
// scope; proposed `a_body_scope_field_is_ignored_and_the_fingerprint_decides`.
/// Worker B uses worker A's live claim, first naming itself, then naming worker A. Returns why the API let B reach
/// the handler, if it did.
fn wrong_worker_case(env: &Env) -> Result<(), String> {
    let (task, token) = env.claimed(AGENT, WORKER, "foreign");
    let other = env.enroll("worker-b", AGENT, "worker-b");
    let (status, body) = call(&other, OP, &request(AGENT, "worker-b", &task, &token));
    if (status, error_code(&body)) != (409, "invalid_token") {
        return Err(format!(
            "B as itself: expected 409 invalid_token, got {status} {body}"
        ));
    }
    let (status, body) = call(&other, OP, &request(AGENT, WORKER, &task, &token));
    if (status, error_code(&body)) != (403, "worker_mismatch") {
        return Err(format!(
            "B as A: expected 403 worker_mismatch, got {status} {body}"
        ));
    }
    if env.handler_calls() != 0 {
        return Err("the handler ran for worker B".into());
    }
    Ok(())
}

#[test]
fn a_claim_of_another_worker_is_refused_before_the_handler() {
    let env = Env::new();
    wrong_worker_case(&env).unwrap();
}

// SCOUT(melt-protocol-dead-surface-removal) TEST: this defeat run calls `set_enforce_caller_binding`, so the test
// binary needs the `defeat` feature once the switch is gated. Add the test plan's release check (proposed
// `a_release_build_exports_no_defeat_switch`): a release-profile build of melt-queue has no
// `set_enforce_caller_binding` symbol.
#[test]
fn defeat_run_without_the_caller_binding_the_wrong_worker_case_fails() {
    let env = Env::new();
    env.handler.set_enforce_caller_binding(false);
    let err = wrong_worker_case(&env)
        .expect_err("with the caller binding off, the wrong-worker case must fail");
    // Worker B reaches the handler as worker A.
    assert!(err.contains("B as A") && err.contains("got 200"), "{err}");
}

#[test]
fn an_app_op_cannot_shadow_a_built_in_op_or_take_a_reserved_or_invalid_name() {
    let env = Env::new();
    let noop = || -> Arc<melt_queue::api::AppOpFn> { Arc::new(|_: &AppOpCall| (200, json!({}))) };
    assert!(
        BUILT_IN_OPS.contains(&"worker.park"),
        "worker.park is a built-in op, so no app op may take its name"
    );
    for name in BUILT_IN_OPS
        .iter()
        .copied()
        .chain(["worker.export", "scheduler.extra"])
    {
        assert_eq!(
            env.handler.register_app_op(name, &[AGENT], noop()),
            Err(AppOpError::Reserved(name.to_string())),
            "{name}"
        );
    }
    for name in ["", "App.op", "1op", "app op", &"a".repeat(65)] {
        assert_eq!(
            env.handler.register_app_op(name, &[AGENT], noop()),
            Err(AppOpError::InvalidName(name.to_string())),
            "{name:?}"
        );
    }
    assert_eq!(
        env.handler.register_app_op(OP, &[AGENT], noop()),
        Err(AppOpError::Duplicate(OP.to_string()))
    );
    assert_eq!(
        env.handler.register_app_op("app.other", &[], noop()),
        Err(AppOpError::InvalidAgentTypes)
    );
    // A built-in op still runs its own code: worker.claim answers as a claim, never as the app's handler.
    let (status, body) = call(
        &env.client,
        "worker.claim",
        // SCOUT(melt-protocol-dead-surface-removal) TEST: hand-written worker.claim body with the four scope fields; drop them if scope comes from the
        // fingerprint.
        &json!({ "tenant": TENANT, "agent_type": AGENT, "worker_id": WORKER, "incarnation": "" }),
    );
    assert_ne!(status, 404, "{body}");
    assert_eq!(env.handler_calls(), 0);
}

#[test]
fn an_unregistered_op_still_answers_unsupported_op() {
    let env = Env::new();
    let (task, token) = env.claimed(AGENT, WORKER, "unregistered");
    let (status, body) = call(
        &env.client,
        "app.not_registered",
        &request(AGENT, WORKER, &task, &token),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(error_code(&body), "unsupported_op");
    assert_eq!(env.handler_calls(), 0);
}

/// Enqueue one task acting for `created_by` and claim it as [`WORKER`]. Returns `(task_id, token)`.
fn claimed_for(env: &Env, created_by: &str, key: &str) -> (String, String) {
    let id = env
        .queue
        .enqueue(
            &NewTask::new(AGENT, "poll_feed", &json!({ "k": key }), key)
                .with_created_by(Some(created_by)),
        )
        .unwrap()
        .id;
    let task = env.queue.claim(AGENT, WORKER, 60).unwrap().unwrap();
    assert_eq!(task.id, id);
    assert_eq!(task.created_by.as_deref(), Some(created_by));
    (id, task.token)
}

#[test]
fn an_app_op_child_task_inherits_the_proven_parents_created_by_and_never_the_bodys() {
    const FAN_OUT: &str = "app.fan_out";
    let env = Env::new();
    let queue = Arc::clone(&env.queue);
    env.handler
        .register_app_op(
            FAN_OUT,
            &[AGENT],
            Arc::new(move |call: &AppOpCall| {
                let key = format!("child:{}", call.task_id);
                let payload = json!({ "item_id": "i-1" });
                match queue.enqueue(
                    &NewTask::new(OTHER_AGENT, "download_item", &payload, &key)
                        .with_created_by(call.created_by.as_deref()),
                ) {
                    Ok(e) => (200, json!({ "child": e.id })),
                    Err(e) => (400, json!({ "error": e.to_string() })),
                }
            }),
        )
        .unwrap();
    let (task, token) = claimed_for(&env, "user-a", "parent");
    let mut req = request(AGENT, WORKER, &task, &token);
    // A body naming another person must not reach the child.
    req["created_by"] = json!("user-mallory");
    let (status, body) = call(&env.client, FAN_OUT, &req);
    assert_eq!(status, 200, "{body}");
    let child = body["child"].as_str().unwrap().to_string();
    let rows = Connection::connect(&opts(
        &env._pg,
        USER,
        &env._pg.password,
        &env._pg.name("superfield_app"),
    ))
    .unwrap()
    .query(
        "select created_by from task_queue where id = $1::uuid",
        &[Some(&child)],
    )
    .unwrap()
    .rows;
    assert_eq!(
        rows[0][0].as_deref(),
        Some("user-a"),
        "the child names the parent's person, not the body's"
    );
    // A claimed child shows it too.
    let claimed = env
        .queue
        .claim(OTHER_AGENT, "worker-r", 60)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, child);
    assert_eq!(claimed.created_by.as_deref(), Some("user-a"));
}

#[test]
fn an_app_op_sees_the_proven_tasks_job_type_and_payload_and_never_the_bodys() {
    let env = Env::new();
    let (task, token) = env.claimed(AGENT, WORKER, "typed");
    let mut req = request(AGENT, WORKER, &task, &token);
    // A body naming another job type or payload must not reach the handler as the task's.
    req["job_type"] = json!("forged_job");
    req["payload"] = json!({ "k": "forged" });
    let (status, body) = call(&env.client, OP, &req);
    assert_eq!(status, 200, "{body}");
    let calls = env.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].job_type, "ingest_page");
    assert_eq!(calls[0].payload, json!({ "k": "typed" }));
}

#[test]
fn an_app_op_on_a_task_no_person_caused_gets_no_created_by() {
    let env = Env::new();
    let (task, token) = env.claimed(AGENT, WORKER, "nobody");
    let mut req = request(AGENT, WORKER, &task, &token);
    req["created_by"] = json!("user-mallory");
    let (status, body) = call(&env.client, OP, &req);
    assert_eq!(status, 200, "{body}");
    let calls = env.calls.lock().unwrap().clone();
    assert_eq!(
        calls[0].created_by, None,
        "no identity is invented or taken from the body"
    );
}

const TRACE_FAN_OUT: &str = "app.trace_fan_out";

/// Register an app op that enqueues one child task with `enqueue_in`, in a transaction on the app's own connection,
/// passing on the call's `traceparent`. It replies with the child id and records each call in `env.calls`.
fn register_trace_fan_out(env: &Env) {
    let queue = Arc::clone(&env.queue);
    let seen = Arc::clone(&env.calls);
    let app = opts(
        &env._pg,
        &env._pg.name("app_rw"),
        "pw",
        &env._pg.name("superfield_app"),
    );
    env.handler
        .register_app_op(
            TRACE_FAN_OUT,
            &[AGENT],
            Arc::new(move |call: &AppOpCall| {
                seen.lock().unwrap().push(call.clone());
                let key = format!("trace-child:{}", call.task_id);
                let payload = json!({ "item_id": "i-1" });
                let mut conn = Connection::connect(&app).unwrap();
                let r = conn.transaction(|tx| {
                    queue.enqueue_in(
                        tx,
                        &NewTask::new(OTHER_AGENT, "download_item", &payload, &key)
                            .with_traceparent(call.traceparent.as_deref()),
                    )
                });
                match r {
                    Ok(e) => (200, json!({ "child": e.id })),
                    Err(e) => (400, json!({ "error": e.to_string() })),
                }
            }),
        )
        .unwrap();
}

/// Call [`TRACE_FAN_OUT`] for a fresh live claim with the body's `traceparent` set to `traceparent` (left out for
/// `None`), sending `header` in the stream header. Returns the call the handler saw and the child's stored
/// `traceparent`.
fn trace_fan_out(
    env: &Env,
    key: &str,
    header: &TraceContext,
    traceparent: Option<Value>,
) -> (AppOpCall, Option<String>) {
    let (task, token) = env.claimed(AGENT, WORKER, key);
    let mut req = request(AGENT, WORKER, &task, &token);
    if let Some(tp) = traceparent {
        req["traceparent"] = tp;
    }
    let r = env
        .client
        .call(TRACE_FAN_OUT, header, req.to_string().as_bytes())
        .unwrap();
    let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
    assert_eq!(r.status, 200, "{body}");
    let child = body["child"].as_str().unwrap().to_string();
    let rows = Connection::connect(&opts(
        &env._pg,
        USER,
        &env._pg.password,
        &env._pg.name("superfield_app"),
    ))
    .unwrap()
    .query(
        "select traceparent from task_queue where id = $1::uuid",
        &[Some(&child)],
    )
    .unwrap()
    .rows;
    let call = env.calls.lock().unwrap().last().cloned().unwrap();
    (call, rows[0][0].clone())
}

/// The app op saw the worker's span, and the child it enqueued carries it: the same trace, the worker's span as
/// its parent.
fn assert_in_workers_trace(call: &AppOpCall, child: Option<&str>, worker_span: &TraceContext) {
    assert_eq!(
        call.traceparent.as_deref(),
        Some(worker_span.traceparent().as_str()),
        "the app op sees the worker's trace context"
    );
    let child = child
        .and_then(TraceContext::parse)
        .expect("the child carries a trace context");
    assert_eq!(
        child.trace_id, worker_span.trace_id,
        "the child joins the worker's trace"
    );
    assert_eq!(
        child.span_id, worker_span.span_id,
        "the child's parent is the worker's span"
    );
}

#[test]
fn an_app_op_sees_the_workers_trace_and_an_enqueue_in_child_carries_it() {
    let env = Env::new();
    register_trace_fan_out(&env);
    let worker_span = TraceContext::new_root();
    let (call, child) = trace_fan_out(
        &env,
        "traced",
        &worker_span.child(),
        Some(json!(worker_span.traceparent())),
    );
    assert_in_workers_trace(&call, child.as_deref(), &worker_span);
    // The worker that claims the child sees the same trace parent.
    let claimed = env
        .queue
        .claim(OTHER_AGENT, "worker-r", 60)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.traceparent, Some(worker_span.traceparent()));
}

#[test]
fn a_malformed_traceparent_is_dropped_and_never_passed_on() {
    let env = Env::new();
    register_trace_fan_out(&env);
    let malformed = [
        json!("00-zz-not-a-span-01"),
        json!(format!("00-{}-{}-01", "0".repeat(32), "1".repeat(16))),
        json!(format!("01-{}-{}-01", "a".repeat(32), "b".repeat(16))),
        json!(format!("00-{}-{}-01", "A".repeat(32), "b".repeat(16))),
        json!(42),
        json!({ "trace_id": "a" }),
    ];
    for (n, tp) in malformed.into_iter().enumerate() {
        let (call, child) = trace_fan_out(
            &env,
            &format!("malformed-{n}"),
            &TraceContext::new_root(),
            Some(tp.clone()),
        );
        assert_eq!(call.traceparent, None, "{tp} is dropped");
        assert_eq!(child, None, "{tp} never reaches the child");
        assert_eq!(
            call.body["traceparent"], tp,
            "the body is still handed over as sent"
        );
    }
}

#[test]
fn a_trace_context_is_never_identity() {
    let env = Env::new();
    register_trace_fan_out(&env);
    // Another worker's task, under its own trace.
    let (other_task, _other_token) = env.claimed(AGENT, "worker-b", "other");
    let other_span = TraceContext::new_root();
    // Worker A sends worker B's trace context: it is only a correlation hint, and A stays A.
    let (seen, _) = trace_fan_out(
        &env,
        "mine",
        &other_span.child(),
        Some(json!(other_span.traceparent())),
    );
    assert_eq!(
        seen.binding,
        binding(AGENT, WORKER),
        "the binding comes from the certificate"
    );
    assert_ne!(seen.task_id, other_task);
    // A trace context does not stand in for the claim proof: naming worker B's task without its token is refused.
    let before = env.handler_calls();
    let mut req = request(
        AGENT,
        WORKER,
        &other_task,
        "00000000-0000-0000-0000-000000000000",
    );
    req["traceparent"] = json!(other_span.traceparent());
    let (status, body) = call(&env.client, TRACE_FAN_OUT, &req);
    assert_eq!(status, 409, "{body}");
    assert_eq!(error_code(&body), "invalid_token");
    assert_eq!(env.handler_calls(), before, "the handler never ran");
}

/// Defeat run: a caller that sends a new root trace in the header and no body `traceparent`, as `raw_call` did
/// before this feature. The app op sees no trace, and the trace assertion of
/// [`an_app_op_sees_the_workers_trace_and_an_enqueue_in_child_carries_it`] fails.
#[test]
fn defeat_run_a_new_root_without_the_body_traceparent_fails_the_trace_assertion() {
    let env = Env::new();
    register_trace_fan_out(&env);
    let worker_span = TraceContext::new_root();
    let (call, child) = trace_fan_out(&env, "root-only", &TraceContext::new_root(), None);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_in_workers_trace(&call, child.as_deref(), &worker_span)
    }));
    assert!(
        r.is_err(),
        "the trace assertion must fail: {call:?} {child:?}"
    );
    assert_eq!(call.traceparent, None);
    assert_eq!(child, None);
}
