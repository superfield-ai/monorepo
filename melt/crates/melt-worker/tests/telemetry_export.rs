//! `worker.telemetry`: a database-free worker exports spans and logs through the queue API over mutual-TLS QUIC, and
//! the API server writes them to the `episodes` store with the worker's enrolled identity (docs/design/telemetry.md,
//! "Workers"). Real Postgres (`melt_runtime::testpg`) sits behind the API server, and the store is
//! `melt_telemetry::exporter::Exporter` over `melt_telemetry::store::Store`, as an app wires it.
//!
//! - A worker's span and log reach the store tagged with its binding: tenant, worker id, incarnation and agent type,
//!   over whatever the worker put under those keys.
//! - An oversize batch (rows or bytes) is refused by name, `telemetry_batch_too_large`, and an over-rate batch by
//!   name, `telemetry_rate_limited`. Nothing from a refused batch is stored.
//! - A caller bound to another worker is refused, and an API server with no sink answers unsupported.
//! - The worker's own check refuses a batch over the default row bound before it sends a byte.
//! - A worker runs each task under a `worker.task` span whose parent is the span that enqueued it, from the task's
//!   traceparent, and exports it here (feature melt-queue-task-trace-context). A task whose stored traceparent is
//!   malformed starts a new trace. Defeat run: with the queue's column write dropped, the parent assertion fails.
//! - A handler that calls an app op with `QuicWorkerApi::raw_call` sends its task span: the app op sees it as
//!   `AppOpCall::traceparent`, and a child it enqueues with `enqueue_in` has the worker's task span as its parent
//!   (feature melt-queue-app-op-trace-context). Outside a handler there is no current trace. Defeat run: with
//!   `raw_call` sending a new root again, the trace assertion fails.
//! - A handler sees its own task span (feature melt-worker-handler-sees-task-span): `PayloadOut::trace` is the
//!   `worker.task` span, and a span it opens with `PayloadOut::telemetry` on a thread it spawned reaches the store
//!   through `worker.telemetry` with the task span as its parent, as does its log. Defeat run: with
//!   `Worker::defeat_handler_trace_for_test` the handler gets the enqueuer's context, and the parent assertion fails.
//!
//! The dependency half (the worker's tree links no melt-pg, melt-data, melt-auth or telemetry store) is
//! `scripts/check-melt-worker-deps.sh`, with its defeat run in `tests/melt-worker-deps-selftest.sh`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{AppOpCall, WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::telemetry::TelemetryLimits;
use melt_queue::{NewTask, Queue};
use melt_quic::{Identity, TraceContext, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_telemetry::exporter::{Exporter, ExporterConfig};
use melt_telemetry::store::Store;
use melt_worker::telemetry::MAX_BATCH_ROWS;
use melt_worker::transport::{QuicWorkerApi, WorkerScope};
use melt_worker::{
    current_trace, Api, ApiError, Cancel, Handler, Outcome, PayloadOut, Shutdown, Task,
    TelemetryBatch, Worker, WorkerConfig, WorkerLog, WorkerSpan, TASK_SPAN_NAME,
};
use serde_json::{json, Value};

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const WORKER: &str = "worker-a";
const INCARNATION: &str = "inc-1";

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
                "/CN=melt-worker-telemetry-ca",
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

fn binding(worker: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        incarnation: INCARNATION.into(),
    }
}

fn scope(worker: &str) -> WorkerScope {
    WorkerScope {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        incarnation: INCARNATION.into(),
    }
}

struct Env {
    pg: Scope,
    dir: PathBuf,
    pki: Pki,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
    exporter: Arc<Exporter>,
    api: QuicWorkerApi,
}

impl Env {
    fn new(sink: bool) -> Env {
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
        let mut admin = admin(&pg);
        melt_queue::apply(&mut admin).unwrap();
        melt_telemetry::store::apply(&mut admin, &pg.name("app_rw")).unwrap();
        let app = || {
            Pool::new(
                opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
                2,
            )
        };
        let queue = Arc::new(Queue::new(app()));
        let exporter = Arc::new(Exporter::start(
            Store::new(app()),
            ExporterConfig {
                capacity: 1000,
                batch: 100,
                interval: Duration::from_millis(50),
            },
        ));
        let dir = scratch("mw-tel");
        let pki = Pki::new(&dir);
        let handler = WorkerApiHandler::new(queue);
        if sink {
            handler.set_telemetry_sink(Arc::clone(&exporter) as _);
        }
        let worker = pki.issue(WORKER);
        handler.enroll_worker(worker.fingerprint(), binding(WORKER));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.issue("api-server"),
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        let api = QuicWorkerApi::connect(
            server.local_addr(),
            "localhost",
            &worker,
            &pki.trust(),
            scope(WORKER),
        )
        .unwrap();
        Env {
            pg,
            dir,
            pki,
            handler,
            server,
            exporter,
            api,
        }
    }

    /// Wait for the exporter to write what it holds, then read every span and log row as `(tenant, resource)`.
    fn stored(&self) -> Vec<(String, Value)> {
        assert!(
            self.exporter.flush(Duration::from_secs(20)),
            "exporter drains"
        );
        let rows = admin(&self.pg)
            .query(
                "select tenant, resource::text from episodes.spans \
                 union all select tenant, resource::text from episodes.logs",
                &[],
            )
            .unwrap()
            .rows;
        rows.into_iter()
            .map(|r| {
                (
                    r[0].clone().unwrap(),
                    serde_json::from_str(r[1].as_deref().unwrap()).unwrap(),
                )
            })
            .collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn admin(pg: &Scope) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
}

/// A span whose resource tries to claim another tenant and another worker.
fn span(n: u64) -> WorkerSpan {
    WorkerSpan {
        trace_id: format!("{:032x}", n + 1),
        span_id: format!("{:016x}", n + 1),
        parent_span_id: None,
        name: "worker.step".into(),
        kind: 1,
        start_unix_nano: 1_000,
        end_unix_nano: 2_000,
        status_code: 1,
        status_message: None,
        attributes: json!({ "step": n }),
        resource: json!({
            "service.name": "worker",
            "tenant.id": "tenant_b",
            "melt.worker.id": "worker-z",
            "melt.worker.agent_type": "reviewer",
        }),
        events: json!([]),
    }
}

fn log(n: u64) -> WorkerLog {
    WorkerLog {
        time_unix_nano: 3_000,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: format!("step {n} done"),
        trace_id: Some(format!("{:032x}", n + 1)),
        span_id: Some(format!("{:016x}", n + 1)),
        attributes: json!({ "event": "step.done" }),
        resource: json!({ "service.name": "worker", "tenant.id": "tenant_b" }),
    }
}

fn spans(n: u64) -> TelemetryBatch {
    TelemetryBatch {
        spans: (0..n).map(span).collect(),
        logs: Vec::new(),
    }
}

fn refused<T: std::fmt::Debug>(r: Result<T, ApiError>, code: &str) -> ApiError {
    let e = r.expect_err("the batch is refused");
    let msg = match &e {
        ApiError::Rejected(m) | ApiError::Transient(m) | ApiError::Unsupported(m) => m,
    };
    assert!(msg.contains(code), "want {code}, got {e:?}");
    e
}

#[test]
fn a_workers_span_and_log_reach_the_store_tagged_with_its_binding() {
    let env = Env::new(true);
    let receipt = env
        .api
        .export_telemetry(&TelemetryBatch {
            spans: vec![span(1)],
            logs: vec![log(1)],
        })
        .unwrap();
    assert_eq!((receipt.accepted, receipt.dropped), (2, 0));
    let rows = env.stored();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (tenant, resource) in rows {
        assert_eq!(tenant, TENANT);
        assert_eq!(resource["tenant.id"], TENANT);
        assert_eq!(resource["melt.worker.id"], WORKER);
        assert_eq!(resource["melt.worker.incarnation"], INCARNATION);
        assert_eq!(resource["melt.worker.agent_type"], AGENT);
        assert_eq!(
            resource["service.name"], "worker",
            "the worker's own keys stay"
        );
    }
}

#[test]
fn an_oversize_batch_is_refused_by_name_and_nothing_is_stored() {
    let env = Env::new(true);
    env.handler.set_telemetry_limits(TelemetryLimits {
        max_batch_rows: 2,
        ..TelemetryLimits::default()
    });
    let e = refused(
        env.api.export_telemetry(&spans(3)),
        "telemetry_batch_too_large",
    );
    assert!(matches!(e, ApiError::Rejected(_)));
    env.handler.set_telemetry_limits(TelemetryLimits {
        max_batch_bytes: 512,
        ..TelemetryLimits::default()
    });
    let e = refused(
        env.api.export_telemetry(&spans(2)),
        "telemetry_batch_too_large",
    );
    assert!(matches!(e, ApiError::Rejected(_)));
    assert!(env.stored().is_empty());
    // The worker's own bound refuses a batch over the default before sending.
    let e = refused(
        env.api.export_telemetry(&spans(MAX_BATCH_ROWS as u64 + 1)),
        "telemetry_batch_too_large",
    );
    assert!(matches!(e, ApiError::Rejected(_)));
}

#[test]
fn an_over_rate_batch_is_refused_by_name_and_nothing_from_it_is_stored() {
    let env = Env::new(true);
    env.handler.set_telemetry_limits(TelemetryLimits {
        rows_per_sec: 1,
        burst_rows: 3,
        ..TelemetryLimits::default()
    });
    env.api.export_telemetry(&spans(3)).unwrap();
    let e = refused(
        env.api.export_telemetry(&spans(3)),
        "telemetry_rate_limited",
    );
    assert!(
        matches!(e, ApiError::Transient(_)),
        "over the rate may be tried later"
    );
    assert_eq!(env.stored().len(), 3);
}

#[test]
fn a_caller_bound_to_another_worker_is_refused() {
    let env = Env::new(true);
    let other = env.pki.issue("worker-b");
    env.handler
        .enroll_worker(other.fingerprint(), binding("worker-b"));
    let spoof = QuicWorkerApi::connect(
        env.server.local_addr(),
        "localhost",
        &other,
        &env.pki.trust(),
        scope(WORKER),
    )
    .unwrap();
    // SCOUT(melt-protocol-dead-surface-removal) TEST: asserts the `worker_mismatch` code that goes if worker scope
    // comes from the fingerprint.
    refused(spoof.export_telemetry(&spans(1)), "worker_mismatch");
    assert!(env.stored().is_empty());
}

#[test]
fn an_api_server_without_a_sink_answers_unsupported() {
    let env = Env::new(false);
    let e = refused(env.api.export_telemetry(&spans(1)), "telemetry_unavailable");
    assert!(matches!(e, ApiError::Unsupported(_)));
}

/// One stored span, as the trace view reads it.
#[derive(Debug)]
struct StoredSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    attributes: Value,
}

impl Env {
    fn queue(&self) -> Queue {
        Queue::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            2,
        ))
    }

    /// Run a real worker over QUIC until it has handled one task, then read the task spans it exported.
    fn run_one_task(&self) -> Vec<StoredSpan> {
        self.run_one_task_with(|_, _| {}, |_| {})
    }

    /// [`Env::run_one_task`] with `work` run inside the handler, given the worker's own API client and the task,
    /// and `setup` run on that client before the worker starts.
    fn run_one_task_with(
        &self,
        work: impl Fn(&QuicWorkerApi, &Task) + Send + Sync + 'static,
        setup: impl FnOnce(&QuicWorkerApi),
    ) -> Vec<StoredSpan> {
        // An unregistered worker: its binding has no incarnation, and it claims with none.
        let id = self.pki.issue("worker-run");
        self.handler.enroll_worker(
            id.fingerprint(),
            WorkerBinding {
                incarnation: String::new(),
                ..binding("worker-run")
            },
        );
        let api = Arc::new(
            QuicWorkerApi::connect(
                self.server.local_addr(),
                "localhost",
                &id,
                &self.pki.trust(),
                WorkerScope {
                    incarnation: String::new(),
                    ..scope("worker-run")
                },
            )
            .unwrap(),
        );
        setup(&api);
        let stop = Shutdown::new();
        let after_one = stop.clone();
        let own = Arc::clone(&api);
        let handler = Arc::new(move |task: &Task| {
            work(&own, task);
            after_one.trigger();
            Outcome::Done(b"ok".to_vec())
        });
        let cfg = WorkerConfig {
            agent_type: AGENT.into(),
            worker_id: "worker-run".into(),
            max_concurrent: 1,
            claim_secs: 30,
            drain_secs: 10,
            poll_ms: 50,
            incarnation: None,
            report_ms: 5000,
        };
        let report = Worker::new(cfg, api, handler).run(&stop);
        assert_eq!(report.completed, 1, "{report:?}");
        assert!(
            self.exporter.flush(Duration::from_secs(20)),
            "exporter drains"
        );
        admin(&self.pg)
            .query(
                "select trace_id, span_id, parent_span_id, attributes::text from episodes.spans where name = $1",
                &[Some(TASK_SPAN_NAME)],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| StoredSpan {
                trace_id: r[0].clone().unwrap(),
                span_id: r[1].clone().unwrap(),
                parent_span_id: r[2].clone(),
                attributes: serde_json::from_str(r[3].as_deref().unwrap()).unwrap(),
            })
            .collect()
    }
}

/// Enqueue under `enqueuer` on `queue`, run a worker, and return its one task span.
fn task_span_under(env: &Env, queue: &Queue, enqueuer: &TraceContext) -> StoredSpan {
    let header = enqueuer.traceparent();
    let payload = json!({"doc_id": "d1"});
    queue
        .enqueue(&NewTask::new(AGENT, "summarize", &payload, "k1").with_traceparent(Some(&header)))
        .unwrap();
    let mut spans = env.run_one_task();
    assert_eq!(spans.len(), 1, "{spans:?}");
    spans.remove(0)
}

/// The worker span is a child of the enqueuer's span: the same trace, the enqueuer's span id as its parent.
fn assert_child_of(span: &StoredSpan, enqueuer: &TraceContext) {
    assert_eq!(
        span.trace_id, enqueuer.trace_id,
        "the worker joins the enqueuer's trace"
    );
    assert_eq!(
        span.parent_span_id.as_deref(),
        Some(enqueuer.span_id.as_str()),
        "the worker span's parent is the enqueuer's span"
    );
    assert_ne!(
        span.span_id, enqueuer.span_id,
        "the worker span is its own span"
    );
}

#[test]
fn a_workers_task_span_is_a_child_of_the_enqueuers_span() {
    let env = Env::new(true);
    let enqueuer = TraceContext::new_root();
    let span = task_span_under(&env, &env.queue(), &enqueuer);
    assert_child_of(&span, &enqueuer);
    assert_eq!(span.attributes["melt.task.job_type"], "summarize");
    assert_eq!(span.attributes["melt.task.outcome"], "completed");
}

#[test]
fn a_sweep_fired_tasks_span_is_a_child_of_the_sweep_span() {
    let env = Env::new(true);
    let q = env.queue();
    let p = json!({"feed_id": "f1"});
    const T0: i64 = 1_793_750_400;
    q.create_schedule(
        &melt_queue::schedules::NewSchedule {
            created_by: "user-a",
            agent_type: AGENT,
            job_type: "poll",
            payload_template: &p,
            cron_expr: "every 300s",
            timezone: "UTC",
        },
        T0,
    )
    .unwrap();
    let tick = q.sweep_schedules(T0 + 300).unwrap();
    assert_eq!(tick.fired.len(), 1);
    let sweep = TraceContext::parse(tick.traceparent.as_deref().unwrap()).unwrap();
    let spans = env.run_one_task();
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_child_of(&spans[0], &sweep);
}

#[test]
fn a_malformed_stored_traceparent_starts_a_new_trace() {
    let env = Env::new(true);
    let payload = json!({"doc_id": "d1"});
    let e = env
        .queue()
        .enqueue(&NewTask::new(AGENT, "summarize", &payload, "k1"))
        .unwrap();
    // Written around the queue: the claim and the worker both refuse to trust it.
    admin(&env.pg)
        .query(
            "update task_queue set traceparent = '00-zz-not-a-span-01' where id = $1::uuid",
            &[Some(&e.id)],
        )
        .unwrap();
    let spans = env.run_one_task();
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(spans[0].parent_span_id, None, "no parent is trusted");
    assert!(
        TraceContext::parse(&format!("00-{}-{}-01", spans[0].trace_id, spans[0].span_id)).is_some()
    );
}

/// Defeat run: the queue drops `traceparent` from its insert, so the worker's span has no parent and the parent
/// assertion of [`a_workers_task_span_is_a_child_of_the_enqueuers_span`] fails.
#[test]
fn defeat_run_without_the_column_write_the_worker_span_has_no_parent() {
    let env = Env::new(true);
    let mut q = env.queue();
    q.defeat_enqueue_traceparent_for_test();
    let enqueuer = TraceContext::new_root();
    let span = task_span_under(&env, &q, &enqueuer);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_child_of(&span, &enqueuer)
    }));
    assert!(r.is_err(), "the parent assertion must fail: {span:?}");
    assert_eq!(span.parent_span_id, None);
}

/// Each app op call: the `traceparent` it was handed and the id of the child it enqueued.
type FanOutCalls = Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;

const TRACE_FAN_OUT: &str = "app.trace_fan_out";
const OTHER_AGENT: &str = "reviewer";

/// Register an app op that records the `traceparent` it is handed and enqueues one child task for another agent
/// type with `enqueue_in`, in a transaction on the app's own connection, passing that `traceparent` on. Returns the
/// recorded calls and the child ids.
fn register_trace_fan_out(env: &Env) -> FanOutCalls {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let queue = env.queue();
    let app = opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    );
    env.handler
        .register_app_op(
            TRACE_FAN_OUT,
            &[AGENT],
            Arc::new(move |call: &AppOpCall| {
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
                    Ok(e) => {
                        record
                            .lock()
                            .unwrap()
                            .push((call.traceparent.clone(), e.id.clone()));
                        (200, json!({ "child": e.id }))
                    }
                    Err(e) => (400, json!({ "error": e.to_string() })),
                }
            }),
        )
        .unwrap();
    seen
}

/// Enqueue a task under `enqueuer`, run a worker whose handler calls [`TRACE_FAN_OUT`] with `raw_call`, and return
/// its task span, the `traceparent` the app op saw, and the child's stored `traceparent`.
fn app_op_under(
    env: &Env,
    enqueuer: &TraceContext,
    setup: impl FnOnce(&QuicWorkerApi),
) -> (StoredSpan, Option<String>, Option<String>) {
    let seen = register_trace_fan_out(env);
    let header = enqueuer.traceparent();
    let payload = json!({"doc_id": "d1"});
    env.queue()
        .enqueue(&NewTask::new(AGENT, "summarize", &payload, "k1").with_traceparent(Some(&header)))
        .unwrap();
    let mut spans = env.run_one_task_with(
        |api, task| {
            // SCOUT(melt-protocol-dead-surface-removal) TEST: the raw_call body below carries the four scope fields; drop them (and this `scope`) if scope
            // comes from the fingerprint.
            let scope = api.scope();
            let (status, body) = api
                .raw_call(
                    TRACE_FAN_OUT,
                    &json!({
                        "tenant": scope.tenant,
                        "agent_type": scope.agent_type,
                        "worker_id": scope.worker_id,
                        "incarnation": scope.incarnation,
                        "task_id": task.id,
                        "token": task.token,
                    }),
                )
                .unwrap();
            assert_eq!(status, 200, "{body}");
        },
        setup,
    );
    assert_eq!(spans.len(), 1, "{spans:?}");
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "the app op ran once: {calls:?}");
    let (saw, child) = calls.into_iter().next().unwrap();
    let rows = admin(&env.pg)
        .query(
            "select traceparent from task_queue where id = $1::uuid",
            &[Some(&child)],
        )
        .unwrap()
        .rows;
    (spans.remove(0), saw, rows[0][0].clone())
}

/// The app op saw the worker's task span, and its child's parent is that span, in the enqueuer's trace.
fn assert_child_of_task_span(span: &StoredSpan, saw: Option<&str>, child: Option<&str>) {
    let task_span = format!("00-{}-{}-01", span.trace_id, span.span_id);
    assert_eq!(
        saw,
        Some(task_span.as_str()),
        "the app op sees the worker's task span"
    );
    assert_eq!(
        child,
        Some(task_span.as_str()),
        "the child's parent is the worker's task span"
    );
}

#[test]
fn an_app_op_a_handler_calls_sees_the_task_span_and_its_enqueue_in_child_carries_it() {
    let env = Env::new(true);
    let enqueuer = TraceContext::new_root();
    let (span, saw, child) = app_op_under(&env, &enqueuer, |_| {});
    assert_child_of(&span, &enqueuer);
    assert_child_of_task_span(&span, saw.as_deref(), child.as_deref());
    // The child's worker joins the same trace.
    let claimed = env
        .queue()
        .claim(OTHER_AGENT, "worker-r", 60)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.traceparent, child);
    // Outside a handler there is no current trace.
    assert_eq!(current_trace(), None);
}

/// Defeat run: `raw_call` sends a new root trace and no body `traceparent`, as it did before this feature. The app
/// op sees no trace, the child starts none, and the trace assertion of
/// [`an_app_op_a_handler_calls_sees_the_task_span_and_its_enqueue_in_child_carries_it`] fails.
#[test]
fn defeat_run_raw_call_sending_a_new_root_again_fails_the_trace_assertion() {
    let env = Env::new(true);
    let enqueuer = TraceContext::new_root();
    let (span, saw, child) =
        app_op_under(&env, &enqueuer, |api| api.defeat_raw_call_trace_for_test());
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_child_of_task_span(&span, saw.as_deref(), child.as_deref())
    }));
    assert!(
        r.is_err(),
        "the trace assertion must fail: {span:?} {saw:?} {child:?}"
    );
    assert_eq!(saw, None);
    assert_eq!(child, None);
}

const HANDLER_SPAN: &str = "handler.step";

/// A handler that opens a span and writes logs from a thread it spawns, with the task's telemetry handle, and
/// records the trace it was handed.
struct SpanningHandler {
    stop: Shutdown,
    handed: Arc<std::sync::Mutex<Option<TraceContext>>>,
}

impl Handler for SpanningHandler {
    fn handle(&self, _task: &Task) -> Outcome {
        unreachable!("the worker calls handle_with_output")
    }

    fn handle_with_output(&self, _task: &Task, _cancel: &Cancel, out: &PayloadOut<'_>) -> Outcome {
        *self.handed.lock().unwrap() = Some(out.trace().clone());
        let telemetry = out.telemetry().clone();
        // A spawned thread has no current trace: the handle is how it reaches the task span.
        std::thread::spawn(move || {
            assert_eq!(current_trace(), None);
            let mut step = telemetry.span(HANDLER_SPAN);
            step.set_attribute("step", 1);
            assert!(step.log(9, "inside the step"));
            assert!(step.end_ok());
            assert!(telemetry.info("handler done"));
        })
        .join()
        .unwrap();
        self.stop.trigger();
        Outcome::Done(b"ok".to_vec())
    }
}

/// Every stored span as `(name, span)`, and every stored log as `(body, trace_id, span_id)`.
type Stored = (Vec<(String, StoredSpan)>, Vec<(String, String, String)>);

impl Env {
    /// Enqueue one task under `enqueuer`, run a worker with [`SpanningHandler`], and read back what was stored and
    /// the trace the handler was handed.
    fn run_spanning_handler(
        &self,
        enqueuer: &TraceContext,
        defeat: bool,
    ) -> (Stored, TraceContext) {
        let header = enqueuer.traceparent();
        let payload = json!({"doc_id": "d1"});
        self.queue()
            .enqueue(
                &NewTask::new(AGENT, "summarize", &payload, "k1").with_traceparent(Some(&header)),
            )
            .unwrap();
        let id = self.pki.issue("worker-span");
        self.handler.enroll_worker(
            id.fingerprint(),
            WorkerBinding {
                incarnation: String::new(),
                ..binding("worker-span")
            },
        );
        let api = Arc::new(
            QuicWorkerApi::connect(
                self.server.local_addr(),
                "localhost",
                &id,
                &self.pki.trust(),
                WorkerScope {
                    incarnation: String::new(),
                    ..scope("worker-span")
                },
            )
            .unwrap(),
        );
        let stop = Shutdown::new();
        let handed = Arc::new(std::sync::Mutex::new(None));
        let handler = Arc::new(SpanningHandler {
            stop: stop.clone(),
            handed: Arc::clone(&handed),
        });
        let cfg = WorkerConfig {
            agent_type: AGENT.into(),
            worker_id: "worker-span".into(),
            max_concurrent: 1,
            claim_secs: 30,
            drain_secs: 10,
            poll_ms: 50,
            incarnation: None,
            report_ms: 5000,
        };
        let mut worker = Worker::new(cfg, api, handler);
        if defeat {
            worker = worker.defeat_handler_trace_for_test();
        }
        let report = worker.run(&stop);
        assert_eq!(report.completed, 1, "{report:?}");
        assert!(
            self.exporter.flush(Duration::from_secs(20)),
            "exporter drains"
        );
        let mut db = admin(&self.pg);
        let spans = db
            .query(
                "select name, trace_id, span_id, parent_span_id, attributes::text from episodes.spans",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| {
                (
                    r[0].clone().unwrap(),
                    StoredSpan {
                        trace_id: r[1].clone().unwrap(),
                        span_id: r[2].clone().unwrap(),
                        parent_span_id: r[3].clone(),
                        attributes: serde_json::from_str(r[4].as_deref().unwrap()).unwrap(),
                    },
                )
            })
            .collect();
        let logs = db
            .query("select body, trace_id, span_id from episodes.logs", &[])
            .unwrap()
            .rows
            .into_iter()
            .map(|r| {
                (
                    r[0].clone().unwrap(),
                    r[1].clone().unwrap(),
                    r[2].clone().unwrap(),
                )
            })
            .collect();
        let handed = handed.lock().unwrap().clone().expect("the handler ran");
        ((spans, logs), handed)
    }
}

fn one<'a>(spans: &'a [(String, StoredSpan)], name: &str) -> &'a StoredSpan {
    let found: Vec<_> = spans.iter().filter(|(n, _)| n == name).collect();
    assert_eq!(found.len(), 1, "one {name} span: {spans:?}");
    &found[0].1
}

/// The handler was handed the task span, and its span and logs hang off that span in the store.
fn assert_handler_under_task_span(stored: &Stored, handed: &TraceContext) {
    let (spans, logs) = stored;
    let task = one(spans, TASK_SPAN_NAME);
    let step = one(spans, HANDLER_SPAN);
    assert_eq!(
        (handed.trace_id.as_str(), handed.span_id.as_str()),
        (task.trace_id.as_str(), task.span_id.as_str()),
        "the handler is handed the task span"
    );
    assert_eq!(
        step.trace_id, task.trace_id,
        "the handler span is in the task's trace"
    );
    assert_eq!(
        step.parent_span_id.as_deref(),
        Some(task.span_id.as_str()),
        "the handler span's parent is the task span"
    );
    assert_eq!(step.attributes["step"], 1);
    let log = |body: &str| {
        logs.iter()
            .find(|(b, _, _)| b == body)
            .unwrap_or_else(|| panic!("log {body:?} stored: {logs:?}"))
            .clone()
    };
    let (_, trace, span) = log("handler done");
    assert_eq!(
        (trace.as_str(), span.as_str()),
        (task.trace_id.as_str(), task.span_id.as_str())
    );
    let (_, trace, span) = log("inside the step");
    assert_eq!(
        (trace.as_str(), span.as_str()),
        (step.trace_id.as_str(), step.span_id.as_str())
    );
}

#[test]
fn a_handlers_span_from_a_spawned_thread_has_the_task_span_as_parent_and_reaches_the_store() {
    let env = Env::new(true);
    let enqueuer = TraceContext::new_root();
    let (stored, handed) = env.run_spanning_handler(&enqueuer, false);
    assert_handler_under_task_span(&stored, &handed);
    assert_child_of(one(&stored.0, TASK_SPAN_NAME), &enqueuer);
    assert_eq!(
        stored.0.len(),
        2,
        "the task span and the handler's one span"
    );
}

/// Defeat run: the worker hands the handler the enqueuer's context instead of the task span, so the handler span's
/// parent is the enqueuer's span and the parent assertion of
/// [`a_handlers_span_from_a_spawned_thread_has_the_task_span_as_parent_and_reaches_the_store`] fails.
#[test]
fn defeat_run_handing_the_enqueuer_context_fails_the_parent_assertion() {
    let env = Env::new(true);
    let enqueuer = TraceContext::new_root();
    let (stored, handed) = env.run_spanning_handler(&enqueuer, true);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_handler_under_task_span(&stored, &handed)
    }));
    assert!(r.is_err(), "the parent assertion must fail: {stored:?}");
    assert_eq!(
        one(&stored.0, HANDLER_SPAN).parent_span_id.as_deref(),
        Some(enqueuer.span_id.as_str()),
        "without the change the handler span hangs off the enqueuer"
    );
}
