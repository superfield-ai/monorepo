//! End-to-end tests for the canonical authenticated worker API over mutual-TLS QUIC (`melt-quic`)
//! and real Postgres (`melt_runtime::testpg`):
//! - Real API and registered Worker child processes with zero database credentials in the worker.
//! - Caller certificate fingerprint binding to `(tenant, agent_type, worker_id, incarnation)` before
//!   any queue call, spoofing refusal, and defeat run proving foreign claims are detected when
//!   caller/incarnation authorization is removed.
//! - Concurrent `claim` and `begin_drain` race over QUIC, plus a drain that abandons a running handler, drops its
//!   late output and leaves the claim live for the forced `finish_drain`.
//! - Bounded wake hints from Postgres `LISTEN/NOTIFY`, lost notification recovery at `min=0` and
//!   across wake stream disconnects via the post-`LISTEN` reconnection query, independent polling
//!   when the wake stream is down, and defeat run proving queued work is stranded when the wake
//!   reconnection query is removed.
//! - An activity report the API applied but whose reply was lost to a connection reset never makes the worker
//!   halt: the resend carries a new sequence number instead of replaying the applied one.
//! - A claim the API applied but whose reply was lost is not orphaned: the resend carries the same claim number and
//!   gets the task that claim took.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use melt_core::{Config, Redacted};
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{
    ControllerBinding, WorkerApiHandler, WorkerApiServer, WorkerBinding, OP_ACTIVITY, OP_CLAIM,
    OP_DRAIN, OP_REGISTER,
};
use melt_queue::registry::WorkerState;
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{BlockingServer, Identity, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::transport::{QuicControllerClient, QuicWorkerApi, WorkerScope};
use melt_worker::{
    ActivityAck, ActivityReport, Api, ApiError, AuditRecord, Cancel, FailureDisposition, Handler,
    Outcome, Shutdown, Task, Wake, Worker, WorkerConfig, WorkerIdentity,
};
use serde_json::{json, Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> TempDir {
        let parent = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp")))
            .unwrap_or_else(std::env::temp_dir);
        let base = parent.join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestPki {
    dir: TempDir,
    ca_pem: Vec<u8>,
}

struct CertBundle {
    cert_path: PathBuf,
    key_path: PathBuf,
    identity: Identity,
    fingerprint: String,
}

fn run_openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl TestPki {
    fn new() -> TestPki {
        let dir = TempDir::new("melt-worker-quic-pki");
        let p = dir.path();
        run_openssl(
            p,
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
                "/CN=melt-worker-test-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign",
            ],
        );
        std::fs::write(
            p.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
        )
        .unwrap();
        let ca_pem = std::fs::read(p.join("ca.pem")).unwrap();
        TestPki { dir, ca_pem }
    }

    fn trust(&self) -> Trust {
        Trust::from_ca_pem(&self.ca_pem).unwrap()
    }

    fn ca_path(&self) -> PathBuf {
        self.dir.path().join("ca.pem")
    }

    fn issue(&self, name: &str) -> CertBundle {
        let p = self.dir.path();
        let key_file = format!("{name}.key");
        let csr_file = format!("{name}.csr");
        let pem_file = format!("{name}.pem");
        let subj = format!("/CN={name}");
        run_openssl(
            p,
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                &key_file,
                "-out",
                &csr_file,
                "-subj",
                &subj,
            ],
        );
        run_openssl(
            p,
            &[
                "x509",
                "-req",
                "-in",
                &csr_file,
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                &pem_file,
                "-days",
                "2",
                "-extfile",
                "ext.cnf",
            ],
        );
        let cert_path = p.join(&pem_file);
        let key_path = p.join(&key_file);
        let cert_pem = std::fs::read(&cert_path).unwrap();
        let key_pem = std::fs::read(&key_path).unwrap();
        let identity = Identity::from_pem(&cert_pem, &key_pem).unwrap();
        let fingerprint = identity.fingerprint();
        CertBundle {
            cert_path,
            key_path,
            identity,
            fingerprint,
        }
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

struct TestEnv {
    pg: Scope,
    pki: TestPki,
    queue: Arc<Queue>,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
}

impl TestEnv {
    fn new() -> TestEnv {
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

        let app_user = pg.name("app_rw");
        let app_db = pg.name("superfield_app");
        let pg_host = pg.host.to_string();
        let pg_port = pg.port;
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &app_user, "pw", &app_db),
            16,
        )));
        let kms = Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap());
        let audit = Arc::new(AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                4,
            ),
            kms,
        ));
        let handler =
            WorkerApiHandler::with_listen_connector(Arc::clone(&queue), Some(audit), move || {
                Connection::connect(&ConnectOptions {
                    host: pg_host.clone(),
                    port: pg_port,
                    user: app_user.clone(),
                    password: Redacted::new("pw".into()),
                    database: app_db.clone(),
                    timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
                    statement_timeout: None,
                })
            });
        let pki = TestPki::new();
        let server_cert = pki.issue("api-server");
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &server_cert.identity,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        TestEnv {
            pg,
            pki,
            queue,
            handler,
            server,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    fn enqueue(&self, agent_type: &str, key: &str) -> String {
        self.queue
            .enqueue(&NewTask::new(
                agent_type,
                "run_step",
                &json!({ "item_id": key }),
                key,
            ))
            .unwrap()
            .id
    }

    fn task_status(&self, id: &str) -> (String, Option<String>) {
        let mut c = Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap();
        let r = c
            .query(
                "select status, claimed_by from task_queue where id = $1::uuid",
                &[Some(id)],
            )
            .unwrap();
        let row = &r.rows[0];
        (row[0].clone().unwrap(), row[1].clone())
    }
}

fn until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Child-process entrypoint for a real registered Worker process talking to the API over QUIC.
/// Runs when the test binary is spawned with `MELT_WORKER_CHILD_MODE=1`.
#[test]
fn child_worker_process_entrypoint() {
    if std::env::var("MELT_WORKER_CHILD_MODE").ok().as_deref() != Some("1") {
        return;
    }
    // Load WorkerConfig from the process environment first. This refuses to start if any
    // database credential or connection key is present in the worker environment.
    let raw_cfg = Config::from_env();
    let worker_cfg = match WorkerConfig::from_config(&raw_cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("worker config refused startup: {e}");
            std::process::exit(42);
        }
    };
    let addr: SocketAddr = std::env::var("MELT_WORKER_API_ADDR")
        .expect("MELT_WORKER_API_ADDR")
        .parse()
        .expect("socket addr");
    let tenant = std::env::var("MELT_WORKER_TENANT").expect("MELT_WORKER_TENANT");
    let cert_pem =
        std::fs::read(std::env::var("MELT_WORKER_CERT_PATH").unwrap()).expect("cert pem");
    let key_pem = std::fs::read(std::env::var("MELT_WORKER_KEY_PATH").unwrap()).expect("key pem");
    let ca_pem = std::fs::read(std::env::var("MELT_WORKER_CA_PATH").unwrap()).expect("ca pem");
    let out_path = std::env::var("MELT_WORKER_OUT_PATH").expect("MELT_WORKER_OUT_PATH");
    let target_tasks: usize = std::env::var("MELT_WORKER_TARGET_TASKS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);

    let identity = Identity::from_pem(&cert_pem, &key_pem).expect("worker identity");
    let trust = Trust::from_ca_pem(&ca_pem).expect("worker trust");
    let scope = WorkerScope {
        tenant,
        agent_type: worker_cfg.agent_type.clone(),
        worker_id: worker_cfg.worker_id.clone(),
        incarnation: worker_cfg.incarnation.clone().unwrap_or_default(),
    };
    let api = Arc::new(
        QuicWorkerApi::connect(addr, "localhost", &identity, &trust, scope)
            .expect("quic worker api"),
    );

    let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Shutdown::new();
    let stop_for_handler = stop.clone();
    let exec_for_handler = Arc::clone(&executed);
    let handler = move |task: &Task| {
        let mut list = exec_for_handler.lock().unwrap();
        list.push(task.id.clone());
        if list.len() >= target_tasks {
            let s = stop_for_handler.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                s.trigger();
            });
        }
        Outcome::Done(format!("done:{}", task.id).into_bytes())
    };

    let report = Worker::new(worker_cfg, api, Arc::new(handler)).run(&stop);
    let summary = json!({
        "registered": report.registered,
        "registration_refused": report.registration_refused,
        "completed": report.completed,
        "wakes": report.wakes,
        "stopped_by_api": report.stopped_by_api,
        "abandoned": report.abandoned,
        "executed": *executed.lock().unwrap(),
    });
    std::fs::write(out_path, summary.to_string()).expect("write child report");
}

#[test]
fn real_api_and_registered_worker_processes_execute_without_db_credentials() {
    let mut env = TestEnv::new();
    let worker_cert = env.pki.issue("worker-proc-1");
    let binding = WorkerBinding {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-proc-1".into(),
        incarnation: "inc-proc-1".into(),
    };
    env.handler
        .enroll_worker(worker_cert.fingerprint.clone(), binding.clone());

    let out_file = env.pki.dir.path().join("worker-report.json");
    let exe = std::env::current_exe().expect("test binary path");

    // 1. Prove that a worker child process given a database setting refuses to start at all.
    let db_env_key = ["PG", "PASSWORD"].concat();
    let contaminated = Command::new(&exe)
        .arg("--exact")
        .arg("child_worker_process_entrypoint")
        .arg("--nocapture")
        .env("MELT_WORKER_CHILD_MODE", "1")
        .env("MELT_AGENT_TYPE", "coder")
        .env("MELT_WORKER_ID", "worker-proc-1")
        .env("MELT_INCARNATION_ID", "inc-proc-1")
        .env(&db_env_key, "leaked-secret")
        .output()
        .expect("spawn contaminated worker");
    assert_eq!(
        contaminated.status.code(),
        Some(42),
        "worker process must refuse to start when any database setting is present"
    );

    // 2. Spawn the real registered Worker child process with no database credentials,
    //    talking only to the authenticated QUIC API server.
    let mut cmd = Command::new(&exe);
    cmd.arg("--exact")
        .arg("child_worker_process_entrypoint")
        .arg("--nocapture")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("TMPDIR", std::env::temp_dir())
        .env("MELT_WORKER_CHILD_MODE", "1")
        .env("MELT_AGENT_TYPE", "coder")
        .env("MELT_WORKER_ID", "worker-proc-1")
        .env("MELT_INCARNATION_ID", "inc-proc-1")
        .env("MAX_CONCURRENT_TASKS", "2")
        .env("MELT_CLAIM_SECS", "30")
        .env("MELT_DRAIN_SECS", "2")
        .env("MELT_POLL_MS", "20000")
        .env("MELT_REPORT_MS", "60")
        .env("MELT_WORKER_API_ADDR", env.addr().to_string())
        .env("MELT_WORKER_TENANT", "tenant_a")
        .env("MELT_WORKER_CERT_PATH", &worker_cert.cert_path)
        .env("MELT_WORKER_KEY_PATH", &worker_cert.key_path)
        .env("MELT_WORKER_CA_PATH", env.pki.ca_path())
        .env("MELT_WORKER_OUT_PATH", &out_file)
        .env("MELT_WORKER_TARGET_TASKS", "2");

    let mut child = cmd.spawn().expect("spawn clean worker process");

    // Wait until the child worker process registers, reports accepting in Postgres, and connects its wake listener.
    until(
        "child worker registration and wake listener",
        Duration::from_secs(10),
        || {
            let accepting = env
                .queue
                // SCOUT(melt-queue-tenant-scope-scout) EDIT: forced to change if list_workers gains a tenant argument
                // (the same call recurs later in this file and in tests/payload_handoff.rs).
                .list_workers("coder")
                .unwrap()
                .iter()
                .any(|w| w.worker_id == "worker-proc-1" && w.state == WorkerState::Accepting);
            accepting && env.handler.has_listener("worker-proc-1")
        },
    );

    // Enqueue two tasks; Postgres LISTEN/NOTIFY wakes the child worker over QUIC despite 20s poll_ms.
    let t1 = env.enqueue("coder", "proc-item-1");
    let t2 = env.enqueue("coder", "proc-item-2");

    let status = child.wait().expect("wait for worker child process");
    assert!(status.success(), "worker child exited with {status}");

    let report_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(report_json["registered"], json!(true));
    assert_eq!(report_json["completed"], json!(2));
    assert!(
        report_json["wakes"].as_u64().unwrap_or(0) >= 1,
        "child worker received wake hints over QUIC: {report_json}"
    );
    assert_eq!(env.task_status(&t1).0, "completed");
    assert_eq!(env.task_status(&t2).0, "completed");
    assert_eq!(env.handler.recorded_audits().len(), 2);

    env.server.shutdown();
}

#[test]
fn caller_binding_blocks_spoofing_across_tenant_type_worker_and_incarnation_with_defeat_run() {
    let mut env = TestEnv::new();

    let cert_a = env.pki.issue("worker-a");
    let cert_b = env.pki.issue("worker-b");
    let cert_stranger = env.pki.issue("stranger-unenrolled");
    let cert_ctrl_a = env.pki.issue("controller-a");
    let cert_ctrl_b = env.pki.issue("controller-b");

    let scope_a = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-a".into(),
        incarnation: "inc-a1".into(),
    };
    let scope_b = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-b".into(),
        incarnation: "inc-b1".into(),
    };

    env.handler.enroll_worker(
        cert_a.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_a.tenant.clone(),
            agent_type: scope_a.agent_type.clone(),
            worker_id: scope_a.worker_id.clone(),
            incarnation: scope_a.incarnation.clone(),
        },
    );
    env.handler.enroll_worker(
        cert_b.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_b.tenant.clone(),
            agent_type: scope_b.agent_type.clone(),
            worker_id: scope_b.worker_id.clone(),
            incarnation: scope_b.incarnation.clone(),
        },
    );
    env.handler.enroll_controller(
        cert_ctrl_a.fingerprint.clone(),
        ControllerBinding {
            tenant: "tenant_a".into(),
        },
    );
    env.handler.enroll_controller(
        cert_ctrl_b.fingerprint.clone(),
        ControllerBinding {
            tenant: "tenant_b".into(),
        },
    );

    let api_a = QuicWorkerApi::connect(
        env.addr(),
        "localhost",
        &cert_a.identity,
        &env.pki.trust(),
        scope_a.clone(),
    )
    .unwrap();
    let id_a = WorkerIdentity {
        worker_id: "worker-a".into(),
        incarnation: "inc-a1".into(),
    };

    // Worker A registers and transitions to accepting.
    api_a.register("coder", &id_a, 2).unwrap();
    api_a
        .report_activity(&melt_worker::ActivityReport {
            agent_type: "coder".into(),
            identity: id_a.clone(),
            seq: 1,
            state: melt_worker::Lifecycle::Accepting,
            claim_ids: vec![],
            free_slots: 2,
        })
        .unwrap();

    // Unenrolled certificate (valid CA, not bound in WorkerApiHandler) is refused with 401 before queue calls.
    // SCOUT(melt-quic-bounded-handshake-and-preauth-buffer) TEST: with the transport admit check this unenrolled
    // certificate's connection is closed before any call, so the expected error below changes from `Rejected`.
    let api_stranger = QuicWorkerApi::connect(
        env.addr(),
        "localhost",
        &cert_stranger.identity,
        &env.pki.trust(),
        scope_a.clone(),
    )
    .unwrap();
    assert!(matches!(
        api_stranger.claim_registered("coder", &id_a, 30),
        Err(ApiError::Rejected(_))
    ));

    // Worker B spoofing Worker A's scope on register, activity, claim, wake, and drain is refused with 403.
    let api_b_spoofing_a = QuicWorkerApi::connect(
        env.addr(),
        "localhost",
        &cert_b.identity,
        &env.pki.trust(),
        scope_a.clone(),
    )
    .unwrap();
    let task_id = env.enqueue("coder", "spoof-target-1");

    assert!(matches!(
        api_b_spoofing_a.register("coder", &id_a, 2),
        Err(ApiError::Rejected(_))
    ));
    assert!(matches!(
        api_b_spoofing_a.report_activity(&melt_worker::ActivityReport {
            agent_type: "coder".into(),
            identity: id_a.clone(),
            seq: 2,
            state: melt_worker::Lifecycle::Draining,
            claim_ids: vec![],
            free_slots: 0,
        }),
        Err(ApiError::Rejected(_))
    ));
    assert!(matches!(
        api_b_spoofing_a.claim_registered("coder", &id_a, 30),
        Err(ApiError::Rejected(_))
    ));
    assert!(matches!(
        api_b_spoofing_a.wait_wake("coder", &id_a, Duration::from_millis(50)),
        Err(ApiError::Rejected(_))
    ));
    // SCOUT(melt-protocol-dead-surface-removal) TEST: this raw OP_DRAIN body names tenant_a/coder/worker-a/inc-a1 to prove a spoof is refused with 403;
    // the body fields go, or the test is rewritten for fingerprint-derived scope.
    let (drain_status, _) = api_b_spoofing_a
        .raw_call(
            OP_DRAIN,
            &json!({
                "tenant": "tenant_a",
                "agent_type": "coder",
                "worker_id": "worker-a",
                "incarnation": "inc-a1",
            }),
        )
        .unwrap();
    assert_eq!(
        drain_status, 403,
        "a worker certificate must never be allowed to drain another worker"
    );

    // Worker A spoofing another tenant, another agent_type, or another incarnation is refused with 403.
    // SCOUT(melt-protocol-dead-surface-removal) TEST: these three bodies spoof tenant, agent_type and incarnation and expect 403 from the
    // tenant_mismatch, type_mismatch and incarnation_mismatch checks that go if scope comes from the fingerprint.
    // Rewrite as "a body scope field is ignored and the fingerprint decides", or delete.
    for bad_body in [
        json!({
            "tenant": "tenant_b",
            "agent_type": "coder",
            "worker_id": "worker-a",
            "incarnation": "inc-a1",
            "claim_secs": 30,
        }),
        json!({
            "tenant": "tenant_a",
            "agent_type": "reviewer",
            "worker_id": "worker-a",
            "incarnation": "inc-a1",
            "claim_secs": 30,
        }),
        json!({
            "tenant": "tenant_a",
            "agent_type": "coder",
            "worker_id": "worker-a",
            "incarnation": "inc-spoofed",
            "claim_secs": 30,
        }),
    ] {
        let (st, _) = api_a.raw_call(OP_CLAIM, &bad_body).unwrap();
        assert_eq!(st, 403, "mismatched scope must be refused: {bad_body}");
    }

    // SCOUT(melt-queue-tenant-scope-scout) TEST: no test has a controller read another tenant's queue
    // (scheduler.pending, scheduler.workers, scheduler.idle) or enroll for another agent type; the defeat test for the
    // decision goes here (state none exists in the decision).
    // Controller from tenant_b attempting to drain worker-a in tenant_a is refused with 403.
    let ctrl_b = QuicControllerClient::connect(
        env.addr(),
        "localhost",
        &cert_ctrl_b.identity,
        &env.pki.trust(),
        "tenant_b",
    )
    .unwrap();
    assert!(matches!(
        ctrl_b.begin_drain(&scope_a),
        Err(ApiError::Rejected(_))
    ));

    // Confirm the task is still untouched in pending and worker-a is still Accepting!
    assert_eq!(env.task_status(&task_id), ("pending".into(), None));
    // SCOUT(melt-quic-bounded-handshake-and-preauth-buffer) TEST: this count includes the stranger's 401 refusals,
    // which drop out once unenrolled peers are refused at the transport; recount it.
    assert!(env.handler.rejected_calls() >= 8);

    // --- DEFEAT RUN 1: Remove caller/incarnation authorization before queue calls ---
    // With caller binding disabled, worker-b spoofing worker-a's identity steals the foreign claim!
    env.handler.set_enforce_caller_binding(false);
    let foreign_claim = api_b_spoofing_a
        .claim_registered("coder", &id_a, 30)
        .expect("without caller binding, spoofed claim succeeds")
        .expect("foreign task stolen by spoofing caller");
    assert_eq!(
        foreign_claim.id, task_id,
        "defeat run detected foreign claim stolen when caller/incarnation binding is removed"
    );

    // Restore caller/incarnation binding: worker-b cannot even heartbeat or complete the stolen claim
    // using its own identity because verify_claim_owner sees claimed_by = worker-a != worker-b!
    env.handler.set_enforce_caller_binding(true);
    let api_b = QuicWorkerApi::connect(
        env.addr(),
        "localhost",
        &cert_b.identity,
        &env.pki.trust(),
        scope_b.clone(),
    )
    .unwrap();
    let id_b = WorkerIdentity {
        worker_id: "worker-b".into(),
        incarnation: "inc-b1".into(),
    };
    api_b.register("coder", &id_b, 1).unwrap();
    assert!(
        matches!(
            api_b.start(&foreign_claim.id, &foreign_claim.token),
            Err(ApiError::Rejected(_))
        ),
        "worker-b cannot advance a claim owned by worker-a"
    );

    // Worker A (the true owner) can start and complete the claim.
    api_a
        .start(&foreign_claim.id, &foreign_claim.token)
        .unwrap();
    api_a
        .submitting(&foreign_claim.id, &foreign_claim.token)
        .unwrap();
    api_a
        .complete(&foreign_claim.id, &foreign_claim.token)
        .unwrap();
    assert_eq!(
        env.task_status(&task_id).0,
        "completed",
        "true owner completes the task"
    );

    // Superseding worker-a with a new incarnation inc-a2 immediately revokes inc-a1 at the API layer.
    let cert_a2 = env.pki.issue("worker-a-inc2");
    env.handler.enroll_worker(
        cert_a2.fingerprint.clone(),
        WorkerBinding {
            tenant: "tenant_a".into(),
            agent_type: "coder".into(),
            worker_id: "worker-a".into(),
            incarnation: "inc-a2".into(),
        },
    );
    // SCOUT(melt-protocol-dead-surface-removal) TEST: this raw OP_REGISTER body carries the four scope fields and expects 403 for a stale incarnation;
    // adjust it if scope comes from the fingerprint.
    let (stale_st, _) = api_a
        .raw_call(
            OP_REGISTER,
            &json!({
                "tenant": "tenant_a",
                "agent_type": "coder",
                "worker_id": "worker-a",
                "incarnation": "inc-a1",
                "slots": 1,
            }),
        )
        .unwrap();
    assert_eq!(
        stale_st, 403,
        "superseded incarnation is rejected before touching the queue"
    );

    env.server.shutdown();
}

#[test]
fn atomic_claim_and_drain_race_and_forced_drain_cancellation_over_quic() {
    let mut env = TestEnv::new();

    let cert_w1 = env.pki.issue("worker-race-1");
    let cert_ctrl = env.pki.issue("controller-race");
    let scope_w1 = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-race-1".into(),
        incarnation: "inc-race-1".into(),
    };
    env.handler.enroll_worker(
        cert_w1.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_w1.tenant.clone(),
            agent_type: scope_w1.agent_type.clone(),
            worker_id: scope_w1.worker_id.clone(),
            incarnation: scope_w1.incarnation.clone(),
        },
    );
    env.handler.enroll_controller(
        cert_ctrl.fingerprint.clone(),
        ControllerBinding {
            tenant: "tenant_a".into(),
        },
    );

    let api_w1 = Arc::new(
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert_w1.identity,
            &env.pki.trust(),
            scope_w1.clone(),
        )
        .unwrap(),
    );
    let ctrl = Arc::new(
        QuicControllerClient::connect(
            env.addr(),
            "localhost",
            &cert_ctrl.identity,
            &env.pki.trust(),
            "tenant_a",
        )
        .unwrap(),
    );
    let id_w1 = WorkerIdentity {
        worker_id: "worker-race-1".into(),
        incarnation: "inc-race-1".into(),
    };

    api_w1.register("coder", &id_w1, 8).unwrap();
    api_w1
        .report_activity(&melt_worker::ActivityReport {
            agent_type: "coder".into(),
            identity: id_w1.clone(),
            seq: 1,
            state: melt_worker::Lifecycle::Accepting,
            claim_ids: vec![],
            free_slots: 8,
        })
        .unwrap();

    for i in 0..24 {
        env.enqueue("coder", &format!("race-task-{i}"));
    }

    // 1. Race concurrent claim_registered and begin_drain over real QUIC connections.
    let barrier = Arc::new(Barrier::new(2));
    let drain_done = Arc::new(AtomicBool::new(false));
    let claimed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let post_drain_claims = Arc::new(AtomicUsize::new(0));

    let claim_thread = {
        let api = Arc::clone(&api_w1);
        let id = id_w1.clone();
        let barrier = Arc::clone(&barrier);
        let drain_done = Arc::clone(&drain_done);
        let claimed_ids = Arc::clone(&claimed_ids);
        let post_drain = Arc::clone(&post_drain_claims);
        std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..24 {
                let was_drained = drain_done.load(Ordering::SeqCst);
                match api.claim_registered("coder", &id, 60) {
                    Ok(Some(task)) => {
                        if was_drained {
                            post_drain.fetch_add(1, Ordering::SeqCst);
                        }
                        claimed_ids.lock().unwrap().push(task.id);
                    }
                    Ok(None) => {}
                    Err(ApiError::Rejected(_)) => {
                        break;
                    }
                    Err(other) => panic!("unexpected claim error: {other:?}"),
                }
            }
        })
    };

    let drain_thread = {
        let ctrl = Arc::clone(&ctrl);
        let scope = scope_w1.clone();
        let barrier = Arc::clone(&barrier);
        let drain_done = Arc::clone(&drain_done);
        std::thread::spawn(move || {
            barrier.wait();
            std::thread::sleep(Duration::from_millis(2));
            let ack = ctrl.begin_drain(&scope).expect("begin_drain over QUIC");
            drain_done.store(true, Ordering::SeqCst);
            ack
        })
    };

    claim_thread.join().unwrap();
    let drain_ack = drain_thread.join().unwrap();
    assert_eq!(drain_ack.state, "draining");
    assert_eq!(
        post_drain_claims.load(Ordering::SeqCst),
        0,
        "no claim may succeed after begin_drain returns"
    );

    // Every task claimed by worker-race-1 must appear in drain_ack.owned_claims.
    let mut held = claimed_ids.lock().unwrap().clone();
    held.sort();
    let mut ack_owned = drain_ack.owned_claims.clone();
    ack_owned.sort();
    assert_eq!(
        held, ack_owned,
        "DrainReply::owned_claims must equal the exact set of claims that won the race"
    );

    // Any further claim over QUIC is refused with Rejected.
    assert!(matches!(
        api_w1.claim_registered("coder", &id_w1, 60),
        Err(ApiError::Rejected(_))
    ));

    // Release any raced claims via forced finish_drain and sweep so the queue is clean for part 2.
    let finished = ctrl.finish_drain(&scope_w1, true).unwrap();
    assert_eq!(finished.abandoned.len(), held.len());
    env.queue
        .sweep(&AuditLog::new(
            Pool::new(
                opts(
                    &env.pg,
                    &env.pg.name("audit_w"),
                    "pw",
                    &env.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap()),
        ))
        .unwrap();
    // Clear remaining pending tasks from part 1.
    Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap()
    .batch_execute("delete from task_queue")
    .unwrap();

    // 2. A drain over QUIC with no grace abandons a running handler and drops its late output. The abandoned claim
    //    stays live until the forced finish_drain, which hands it to the sweep.
    let cert_w2 = env.pki.issue("worker-cancel-2");
    let scope_w2 = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-cancel-2".into(),
        incarnation: "inc-cancel-2".into(),
    };
    env.handler.enroll_worker(
        cert_w2.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_w2.tenant.clone(),
            agent_type: scope_w2.agent_type.clone(),
            worker_id: scope_w2.worker_id.clone(),
            incarnation: scope_w2.incarnation.clone(),
        },
    );
    let api_w2 = Arc::new(
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert_w2.identity,
            &env.pki.trust(),
            scope_w2.clone(),
        )
        .unwrap(),
    );

    struct BlockingCancellableHandler {
        started: AtomicBool,
        saw_cancel: AtomicBool,
    }
    impl Handler for BlockingCancellableHandler {
        fn handle(&self, task: &Task) -> Outcome {
            self.handle_cancellable(task, &Cancel::default())
        }
        fn handle_cancellable(&self, _: &Task, cancel: &Cancel) -> Outcome {
            self.started.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if cancel.is_requested() {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    return Outcome::Done(b"late-cancelled-result".to_vec());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Outcome::Retry("timed out".into())
        }
    }

    let cancel_task_id = env.enqueue("coder", "forced-drain-task");
    let handler_w2 = Arc::new(BlockingCancellableHandler {
        started: AtomicBool::new(false),
        saw_cancel: AtomicBool::new(false),
    });
    let cfg_w2 = WorkerConfig {
        agent_type: "coder".into(),
        worker_id: "worker-cancel-2".into(),
        max_concurrent: 1,
        // Longer than the whole of part 2, so the claim never lapses on its own: only the drain may end it.
        claim_secs: 30,
        drain_secs: 0,
        poll_ms: 40,
        incarnation: Some("inc-cancel-2".into()),
        report_ms: 40,
    };
    let stop_w2 = Shutdown::new();
    let stop_w2_clone = stop_w2.clone();
    let h_w2 = {
        let api = Arc::clone(&api_w2);
        let h = Arc::clone(&handler_w2);
        std::thread::spawn(move || Worker::new(cfg_w2, api, h).run(&stop_w2_clone))
    };

    until("handler_w2 to start", Duration::from_secs(5), || {
        handler_w2.started.load(Ordering::SeqCst)
    });

    // Controller begins drain over QUIC.
    let drain_w2 = ctrl.begin_drain(&scope_w2).unwrap();
    assert_eq!(drain_w2.owned_claims, vec![cancel_task_id.clone()]);

    // The worker learns of the drain from its next activity report. With no grace it abandons the task, cancels the
    // handler and drops the handler's late result. The audit of the task is the last thing its task thread does.
    until(
        "worker-cancel-2 to settle the abandoned task",
        Duration::from_secs(10),
        || {
            env.handler
                .recorded_audits()
                .iter()
                .any(|a| a.task_id == cancel_task_id)
        },
    );
    assert!(handler_w2.saw_cancel.load(Ordering::SeqCst));

    // Non-forced finish_drain is refused while the claim is still live.
    assert!(matches!(
        ctrl.finish_drain(&scope_w2, false),
        Err(ApiError::Rejected(_))
    ));

    // Forced finish_drain expires the claim and marks the worker stopped.
    let forced_out = ctrl.finish_drain(&scope_w2, true).unwrap();
    assert_eq!(forced_out.abandoned, vec![cancel_task_id.clone()]);

    // The worker stopped on the drain, named the claim as abandoned, and reported no outcome for it.
    let report_w2 = h_w2.join().unwrap();
    assert!(report_w2.stopped_by_api);
    assert_eq!(
        report_w2.completed, 0,
        "revoked claim must never be recorded as completed"
    );
    assert_eq!(report_w2.abandoned, 1);
    assert_eq!(report_w2.abandoned_claims, vec![cancel_task_id.clone()]);
    assert_ne!(
        env.task_status(&cancel_task_id).0,
        "completed",
        "late output from a drained worker must never complete the task"
    );
    let audits = env.handler.recorded_audits();
    let settled: Vec<&str> = audits
        .iter()
        .filter(|a| a.task_id == cancel_task_id)
        .map(|a| a.status.as_str())
        .collect();
    assert_eq!(settled, ["abandoned"]);

    env.server.shutdown();
}

/// What a worker did through its [`Api`], in order, so a test can wait for a state instead of sleeping.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiEvent {
    EmptyClaim,
    Audited(String),
    QuietWake,
}

/// Delegates every call to a [`QuicWorkerApi`] and records the [`ApiEvent`]s a test waits on.
struct ObservedApi {
    inner: Arc<QuicWorkerApi>,
    events: Mutex<Vec<ApiEvent>>,
}

impl ObservedApi {
    fn new(inner: Arc<QuicWorkerApi>) -> ObservedApi {
        ObservedApi {
            inner,
            events: Mutex::new(Vec::new()),
        }
    }

    fn saw(&self, event: &ApiEvent) -> bool {
        self.events.lock().unwrap().contains(event)
    }

    /// True once the worker has audited `task_id` and then found the queue empty. With one slot, that claim is the
    /// worker's own post-task check, so it now sleeps on its poll timer until a wake hint pulses it.
    fn idle_after(&self, task_id: &str) -> bool {
        let events = self.events.lock().unwrap();
        events
            .iter()
            .position(|e| matches!(e, ApiEvent::Audited(id) if id == task_id))
            .is_some_and(|at| events[at..].contains(&ApiEvent::EmptyClaim))
    }

    fn record(&self, event: ApiEvent) {
        self.events.lock().unwrap().push(event);
    }
}

impl Api for ObservedApi {
    fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        self.inner.claim(agent_type, worker_id, secs)
    }
    fn start(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.inner.start(task_id, token)
    }
    fn heartbeat(&self, task_id: &str, token: &str, extend_secs: u32) -> Result<(), ApiError> {
        self.inner.heartbeat(task_id, token, extend_secs)
    }
    fn submitting(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.inner.submitting(task_id, token)
    }
    fn complete(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.inner.complete(task_id, token)
    }
    fn fail(
        &self,
        task_id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError> {
        self.inner.fail(task_id, token, error, terminal)
    }
    fn audit(&self, record: &AuditRecord) -> Result<(), ApiError> {
        let r = self.inner.audit(record);
        self.record(ApiEvent::Audited(record.task_id.clone()));
        r
    }
    fn register(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        slots: u32,
    ) -> Result<(), ApiError> {
        self.inner.register(agent_type, identity, slots)
    }
    fn claim_registered(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        let r = self
            .inner
            .claim_registered(agent_type, identity, claim_secs);
        if matches!(r, Ok(None)) {
            self.record(ApiEvent::EmptyClaim);
        }
        r
    }
    fn report_activity(&self, report: &ActivityReport) -> Result<ActivityAck, ApiError> {
        self.inner.report_activity(report)
    }
    fn wait_wake(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        timeout: Duration,
    ) -> Result<Wake, ApiError> {
        let r = self.inner.wait_wake(agent_type, identity, timeout);
        if matches!(r, Ok(Wake::Quiet)) {
            self.record(ApiEvent::QuietWake);
        }
        r
    }
    fn reconnect_recovery(&self) -> bool {
        self.inner.reconnect_recovery()
    }
}

#[test]
fn wake_hints_min_zero_reconnect_snapshot_and_independent_polling_with_defeat_run() {
    let mut env = TestEnv::new();

    // 1. Cold start at min=0: enqueue a task while 0 workers exist (NOTIFY fires with no listener).
    //    Then start a registered worker with a 30-second poll_ms AND delay its initial claim check
    //    by enqueuing a second task during a simulated wake outage before reconnect.
    let cert_w1 = env.pki.issue("worker-wake-1");
    let scope_w1 = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-wake-1".into(),
        incarnation: "inc-wake-1".into(),
    };
    env.handler.enroll_worker(
        cert_w1.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_w1.tenant.clone(),
            agent_type: scope_w1.agent_type.clone(),
            worker_id: scope_w1.worker_id.clone(),
            incarnation: scope_w1.incarnation.clone(),
        },
    );

    let api_w1 = Arc::new(
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert_w1.identity,
            &env.pki.trust(),
            scope_w1.clone(),
        )
        .unwrap(),
    );
    let completed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let handler_ids = Arc::clone(&completed_ids);
    let handler = Arc::new(move |task: &Task| {
        handler_ids.lock().unwrap().push(task.id.clone());
        Outcome::Done(b"ok".to_vec())
    });

    let cfg_long_poll = WorkerConfig {
        agent_type: "coder".into(),
        worker_id: "worker-wake-1".into(),
        max_concurrent: 1,
        claim_secs: 30,
        drain_secs: 2,
        poll_ms: 30_000,
        incarnation: Some("inc-wake-1".into()),
        report_ms: 100,
    };
    let stop = Shutdown::new();
    let stop_clone = stop.clone();
    let observed_w1 = Arc::new(ObservedApi::new(Arc::clone(&api_w1)));
    let api_clone = Arc::clone(&observed_w1);
    let handler_clone = Arc::clone(&handler);
    let worker_thread = std::thread::spawn(move || {
        Worker::new(cfg_long_poll, api_clone, handler_clone).run(&stop_clone)
    });

    until("worker-wake-1 accepting", Duration::from_secs(5), || {
        env.queue
            .list_workers("coder")
            .unwrap()
            .iter()
            .any(|w| w.worker_id == "worker-wake-1" && w.state == WorkerState::Accepting)
    });
    // Before the live task, the worker must be idle on its 30s poll timer (its first claim found nothing) and
    // its wake stream must be past the connect-time snapshot with `LISTEN` active (a quiet wake came back).
    // Otherwise the live task's NOTIFY can fire with no listener, or the first claim takes it with no hint.
    until(
        "worker-wake-1 idle on wake stream",
        Duration::from_secs(5),
        || {
            observed_w1.saw(&ApiEvent::EmptyClaim)
                && observed_w1.saw(&ApiEvent::QuietWake)
                && env.handler.has_listener("worker-wake-1")
        },
    );

    // A. Live wake hint over QUIC cuts the 30-second poll short.
    let started_live = Instant::now();
    let live_task = env.enqueue("coder", "wake-live-1");
    until(
        "live wake hint to complete task",
        Duration::from_secs(5),
        || completed_ids.lock().unwrap().contains(&live_task),
    );
    assert!(
        started_live.elapsed() < Duration::from_secs(10),
        "wake hint cut 30s poll short"
    );

    // B. --- DEFEAT RUN 2: Remove wake reconnection query during wake stream outage ---
    // Disable both the server's post-LISTEN reconnect snapshot query and the client's reconnect
    // pulse recovery, then drop the wake stream and enqueue a task while disconnected.
    // The worker must first finish the live task and make its post-task claim, or that claim can take the
    // stranded task and hide the defeat.
    until(
        "worker-wake-1 idle after live task",
        Duration::from_secs(5),
        || observed_w1.idle_after(&live_task),
    );
    env.handler.set_wake_reconnect_query(false);
    api_w1.set_reconnect_recovery(false);
    env.handler.set_wake_outage(true);
    env.server.disconnect_peer(&cert_w1.fingerprint);
    std::thread::sleep(Duration::from_millis(120));

    // Enqueue while wake stream is down (Postgres NOTIFY fires with no active listener).
    let stranded_task = env.enqueue("coder", "wake-stranded-defeat");
    std::thread::sleep(Duration::from_millis(80));

    // Restore the wake stream on the API server, still with reconnect query disabled. The worker's listener
    // must be back before the observation window, so the window covers a reconnected stream, not a down one.
    env.handler.set_wake_outage(false);
    until(
        "worker-wake-1 wake listener after outage",
        Duration::from_secs(5),
        || env.handler.has_listener("worker-wake-1"),
    );
    std::thread::sleep(Duration::from_millis(700));

    // Because the wake reconnection query was removed, the worker reconnected its wake listener
    // AFTER the notification had already fired and never queried pending work, so the task is stranded!
    assert_eq!(
        env.task_status(&stranded_task).0,
        "pending",
        "defeat run detected: without the wake reconnection query, work enqueued during wake disconnect is stranded"
    );
    assert!(!completed_ids.lock().unwrap().contains(&stranded_task));

    // C. Re-enable the wake reconnection query and reconnect the wake stream:
    //    the post-LISTEN reconnect snapshot query immediately discovers the stranded task!
    let snapshots_before = env.handler.reconnect_snapshots();
    env.handler.set_wake_reconnect_query(true);
    api_w1.set_reconnect_recovery(true);
    api_w1.drop_wake_connection();
    env.server.disconnect_peer(&cert_w1.fingerprint);

    until(
        "reconnect snapshot query to recover stranded task",
        Duration::from_secs(6),
        || completed_ids.lock().unwrap().contains(&stranded_task),
    );
    assert!(
        env.handler.reconnect_snapshots() > snapshots_before,
        "server executed post-LISTEN reconnect snapshot query"
    );

    stop.trigger();
    let report_w1 = worker_thread.join().unwrap();
    assert!(report_w1.wakes >= 2);
    assert_eq!(report_w1.completed, 2);

    // D. Independent polling runs on its own timer when the wake stream is permanently down.
    env.handler.set_wake_outage(true);
    let cert_w2 = env.pki.issue("worker-poll-only");
    let scope_w2 = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: "worker-poll-only".into(),
        incarnation: "inc-poll-only".into(),
    };
    env.handler.enroll_worker(
        cert_w2.fingerprint.clone(),
        WorkerBinding {
            tenant: scope_w2.tenant.clone(),
            agent_type: scope_w2.agent_type.clone(),
            worker_id: scope_w2.worker_id.clone(),
            incarnation: scope_w2.incarnation.clone(),
        },
    );
    let api_w2 = Arc::new(
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert_w2.identity,
            &env.pki.trust(),
            scope_w2,
        )
        .unwrap(),
    );
    let cfg_short_poll = WorkerConfig {
        agent_type: "coder".into(),
        worker_id: "worker-poll-only".into(),
        max_concurrent: 1,
        claim_secs: 30,
        drain_secs: 2,
        poll_ms: 100,
        incarnation: Some("inc-poll-only".into()),
        report_ms: 100,
    };
    let stop_w2 = Shutdown::new();
    let stop_w2_clone = stop_w2.clone();
    let handler_w2 = Arc::clone(&handler);
    let poll_thread = std::thread::spawn(move || {
        Worker::new(cfg_short_poll, api_w2, handler_w2).run(&stop_w2_clone)
    });

    let poll_task = env.enqueue("coder", "poll-fallback-task");
    until(
        "independent polling to complete task while wake is down",
        Duration::from_secs(6),
        || completed_ids.lock().unwrap().contains(&poll_task),
    );
    stop_w2.trigger();
    let report_w2 = poll_thread.join().unwrap();
    assert_eq!(report_w2.completed, 1);
    assert_eq!(
        report_w2.wakes, 0,
        "task completed via independent polling with zero wake hints"
    );

    env.server.shutdown();
}

/// Holds one reply of `op` after the API applied the call, until the test has reset the peer's connections, so
/// that reply is lost on the wire. This is what `disconnect_peer` does to an in-flight call by chance.
struct LostReply {
    op: &'static str,
    /// Which applied replies to hold.
    hold_if: fn(&Value) -> bool,
    armed: AtomicBool,
    /// The request body of the held call.
    applied: Mutex<Option<Value>>,
    applied_cv: std::sync::Condvar,
    released: Mutex<bool>,
    release_cv: std::sync::Condvar,
}

impl LostReply {
    fn new(op: &'static str, hold_if: fn(&Value) -> bool) -> Arc<LostReply> {
        Arc::new(LostReply {
            op,
            hold_if,
            armed: AtomicBool::new(false),
            applied: Mutex::new(None),
            applied_cv: std::sync::Condvar::new(),
            released: Mutex::new(false),
            release_cv: std::sync::Condvar::new(),
        })
    }

    /// Wait until the API has applied the held call, and return its request body.
    fn wait_applied(&self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut applied = self.applied.lock().unwrap();
        while applied.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for a held {}", self.op);
            applied = self.applied_cv.wait_timeout(applied, left).unwrap().0;
        }
        applied.clone().unwrap()
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.release_cv.notify_all();
    }
}

/// An enrolled worker whose API server holds replies with `hook`, and a QUIC client to that server.
struct LostReplyRig {
    server: BlockingServer,
    cert: CertBundle,
    api: Arc<QuicWorkerApi>,
    scope: WorkerScope,
}

fn lost_reply_rig(env: &TestEnv, worker: &str, hook: &Arc<LostReply>) -> LostReplyRig {
    let cert = env.pki.issue(worker);
    let scope = WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: worker.into(),
        incarnation: format!("inc-{worker}"),
    };
    env.handler.enroll_worker(
        cert.fingerprint.clone(),
        WorkerBinding {
            tenant: scope.tenant.clone(),
            agent_type: scope.agent_type.clone(),
            worker_id: scope.worker_id.clone(),
            incarnation: scope.incarnation.clone(),
        },
    );
    let (handler, server_hook) = (Arc::clone(&env.handler), Arc::clone(hook));
    let server_cert = env.pki.issue(&format!("api-server-{worker}"));
    let server = BlockingServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        &server_cert.identity,
        &env.pki.trust(),
        move |peer, head, body| {
            let op_matches = head.op == server_hook.op;
            let request = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
            let reply = handler.handle(peer, head, body);
            let applied = reply.0 == 200
                && (server_hook.hold_if)(
                    &serde_json::from_slice::<Value>(&reply.1).unwrap_or(Value::Null),
                );
            if op_matches && applied && server_hook.armed.swap(false, Ordering::SeqCst) {
                *server_hook.applied.lock().unwrap() = Some(request);
                server_hook.applied_cv.notify_all();
                let mut released = server_hook.released.lock().unwrap();
                while !*released {
                    released = server_hook.release_cv.wait(released).unwrap();
                }
            }
            reply
        },
    )
    .unwrap();
    let api = Arc::new(
        QuicWorkerApi::connect(
            server.local_addr(),
            "localhost",
            &cert.identity,
            &env.pki.trust(),
            scope.clone(),
        )
        .unwrap(),
    );
    LostReplyRig {
        server,
        cert,
        api,
        scope,
    }
}

#[test]
fn applied_activity_report_with_lost_reply_does_not_halt_the_worker() {
    let env = TestEnv::new();
    let hook = LostReply::new(OP_ACTIVITY, |_| true);
    let LostReplyRig {
        mut server,
        cert,
        api,
        scope,
    } = lost_reply_rig(&env, "worker-lost-reply", &hook);
    let completed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::clone(&completed);
    let task_handler = Arc::new(move |task: &Task| {
        done.lock().unwrap().push(task.id.clone());
        Outcome::Done(b"ok".to_vec())
    });
    let cfg = WorkerConfig {
        agent_type: "coder".into(),
        worker_id: scope.worker_id.clone(),
        max_concurrent: 1,
        claim_secs: 30,
        drain_secs: 2,
        poll_ms: 100,
        incarnation: Some(scope.incarnation.clone()),
        report_ms: 50,
    };
    let stop = Shutdown::new();
    let worker = {
        let (stop, api) = (stop.clone(), Arc::clone(&api));
        std::thread::spawn(move || Worker::new(cfg, api, task_handler).run(&stop))
    };
    until(
        "worker-lost-reply accepting",
        Duration::from_secs(10),
        || {
            env.queue
                .list_workers("coder")
                .unwrap()
                .iter()
                .any(|w| w.worker_id == "worker-lost-reply" && w.state == WorkerState::Accepting)
        },
    );

    // Hold the next activity reply, reset the connection under it, then let the handler return into a dead stream.
    hook.armed.store(true, Ordering::SeqCst);
    let applied_seq = hook.wait_applied()["seq"].as_u64().unwrap();
    assert!(server.close_peer_connections(&cert.fingerprint) >= 1);
    hook.release();

    // The worker keeps reporting with higher sequence numbers and keeps claiming work.
    until(
        "activity report after the lost reply",
        Duration::from_secs(10),
        || {
            env.queue
                .list_workers("coder")
                .unwrap()
                .iter()
                .any(|w| w.worker_id == "worker-lost-reply" && w.activity_seq > applied_seq)
        },
    );
    let task = env.enqueue("coder", "after-lost-activity-reply");
    until(
        "task claimed after the lost activity reply",
        Duration::from_secs(10),
        || completed.lock().unwrap().contains(&task),
    );

    // A worker that took the refused replay as lost authorization would have reported draining and stopped claiming.
    let state = env
        .queue
        .list_workers("coder")
        .unwrap()
        .into_iter()
        .find(|w| w.worker_id == "worker-lost-reply")
        .map(|w| w.state);
    assert_eq!(state, Some(WorkerState::Accepting));

    stop.trigger();
    let report = worker.join().unwrap();
    assert_eq!(report.completed, 1);
    assert_eq!(env.task_status(&task).0, "completed");
    server.shutdown();
}

#[test]
fn applied_claim_with_lost_reply_is_recovered_by_the_resend() {
    let env = TestEnv::new();
    // Hold the first claim reply that carries a task, so the API has claimed it for the worker and the reply is lost.
    let hook = LostReply::new(OP_CLAIM, |reply| !reply["task"].is_null());
    let LostReplyRig {
        mut server,
        cert,
        api,
        scope,
    } = lost_reply_rig(&env, "worker-lost-claim", &hook);
    let completed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::clone(&completed);
    let task_handler = Arc::new(move |task: &Task| {
        done.lock().unwrap().push(task.id.clone());
        Outcome::Done(b"ok".to_vec())
    });
    // The claim lease outlasts the test, so only the resend can hand the claimed task to the worker in time.
    let cfg = WorkerConfig {
        agent_type: "coder".into(),
        worker_id: scope.worker_id.clone(),
        max_concurrent: 1,
        claim_secs: 30,
        drain_secs: 2,
        poll_ms: 100,
        incarnation: Some(scope.incarnation.clone()),
        report_ms: 50,
    };
    let stop = Shutdown::new();
    let worker = {
        let (stop, api) = (stop.clone(), Arc::clone(&api));
        std::thread::spawn(move || Worker::new(cfg, api, task_handler).run(&stop))
    };
    until(
        "worker-lost-claim accepting",
        Duration::from_secs(10),
        || {
            env.queue
                .list_workers("coder")
                .unwrap()
                .iter()
                .any(|w| w.worker_id == "worker-lost-claim" && w.state == WorkerState::Accepting)
        },
    );

    hook.armed.store(true, Ordering::SeqCst);
    let task = env.enqueue("coder", "lost-claim-reply");
    let request = hook.wait_applied()["claim_request"].as_u64();
    assert!(request.is_some(), "a registered claim carries its number");
    assert_eq!(
        env.task_status(&task),
        ("claimed".to_string(), Some("worker-lost-claim".to_string()))
    );
    assert!(server.close_peer_connections(&cert.fingerprint) >= 1);
    hook.release();

    // The worker resends the claim with the same number and gets the task the lost reply carried.
    until(
        "the task whose claim reply was lost",
        Duration::from_secs(10),
        || completed.lock().unwrap().contains(&task),
    );
    stop.trigger();
    let report = worker.join().unwrap();
    assert_eq!(report.completed, 1);
    assert_eq!(report.lost_claims, 0);
    assert_eq!(env.task_status(&task).0, "completed");
    server.shutdown();
}

/// Every column of one task row, so the test can show a refused call changed none of them.
fn whole_task_row(env: &TestEnv, id: &str) -> String {
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    c.query(
        "select row_to_json(t)::text from task_queue t where t.id = $1::uuid",
        &[Some(id)],
    )
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap()
}

/// `worker.park` over the real mTLS QUIC worker API is bound to the claim owner exactly as `worker.fail` is
/// (feature melt-worker-parked-outcome).
#[test]
fn park_over_quic_is_bound_to_the_claim_owner() {
    let mut env = TestEnv::new();
    let cert_a = env.pki.issue("park-worker-a");
    let cert_b = env.pki.issue("park-worker-b");
    let scope = |w: &str, inc: &str| WorkerScope {
        tenant: "tenant_a".into(),
        agent_type: "coder".into(),
        worker_id: w.into(),
        incarnation: inc.into(),
    };
    let (scope_a, scope_b) = (scope("worker-a", "inc-a1"), scope("worker-b", "inc-b1"));
    for (cert, s) in [(&cert_a, &scope_a), (&cert_b, &scope_b)] {
        env.handler.enroll_worker(
            cert.fingerprint.clone(),
            WorkerBinding {
                tenant: s.tenant.clone(),
                agent_type: s.agent_type.clone(),
                worker_id: s.worker_id.clone(),
                incarnation: s.incarnation.clone(),
            },
        );
    }
    let connect = |cert: &CertBundle, s: &WorkerScope| {
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert.identity,
            &env.pki.trust(),
            s.clone(),
        )
        .unwrap()
    };
    let (api_a, api_b) = (connect(&cert_a, &scope_a), connect(&cert_b, &scope_b));
    for (api, s) in [(&api_a, &scope_a), (&api_b, &scope_b)] {
        let id = WorkerIdentity {
            worker_id: s.worker_id.clone(),
            incarnation: s.incarnation.clone(),
        };
        api.register("coder", &id, 1).unwrap();
        api.report_activity(&melt_worker::ActivityReport {
            agent_type: "coder".into(),
            identity: id,
            seq: 1,
            state: melt_worker::Lifecycle::Accepting,
            claim_ids: vec![],
            free_slots: 1,
        })
        .unwrap();
    }
    let id_a = WorkerIdentity {
        worker_id: "worker-a".into(),
        incarnation: "inc-a1".into(),
    };

    // A stale token: worker A's first claim, which the sweep took back.
    let task_id = env.enqueue("coder", "park-target");
    let stale = api_a.claim_registered("coder", &id_a, 30).unwrap().unwrap();
    let mut admin = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    admin
        .batch_execute(&format!(
            "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{task_id}'"
        ))
        .unwrap();
    let audit = AuditLog::new(
        Pool::new(
            opts(
                &env.pg,
                &env.pg.name("audit_w"),
                "pw",
                &env.pg.name("superfield_audit"),
            ),
            2,
        ),
        Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap()),
    );
    assert_eq!(env.queue.sweep(&audit).unwrap().requeued, 1);
    admin
        .batch_execute(&format!(
            "update task_queue set run_after = now() - interval '1 second' where id = '{task_id}'"
        ))
        .unwrap();
    let live = api_a.claim_registered("coder", &id_a, 30).unwrap().unwrap();
    assert_eq!(live.id, task_id);
    assert_ne!(live.token, stale.token);

    // SCOUT(melt-protocol-dead-surface-removal) TEST: this closure builds a worker body with the four scope fields (tenant, agent_type, worker_id,
    // incarnation); drop them if scope comes from the fingerprint.
    let body = |s: &WorkerScope, token: &str| {
        json!({
            "tenant": s.tenant,
            "agent_type": s.agent_type,
            "worker_id": s.worker_id,
            "incarnation": s.incarnation,
            "task_id": task_id,
            "token": token,
            "error": "refused",
            "terminal": false,
            "wake_after_secs": 60,
        })
    };
    let row = whole_task_row(&env, &task_id);

    // Worker B, enrolled and registered, with A's live token: refused as worker.fail is.
    let (fail_b, _) = api_b
        .raw_call("worker.fail", &body(&scope_b, &live.token))
        .unwrap();
    let (park_b, park_b_body) = api_b
        .raw_call("worker.park", &body(&scope_b, &live.token))
        .unwrap();
    assert_ne!(fail_b, 200);
    assert_eq!(park_b, fail_b, "another worker's park: {park_b_body}");
    assert_eq!(
        whole_task_row(&env, &task_id),
        row,
        "another worker's park changes nothing"
    );

    // Worker A with its stale token: refused as worker.fail is.
    let (fail_stale, _) = api_a
        .raw_call("worker.fail", &body(&scope_a, &stale.token))
        .unwrap();
    let (park_stale, park_stale_body) = api_a
        .raw_call("worker.park", &body(&scope_a, &stale.token))
        .unwrap();
    assert_ne!(fail_stale, 200);
    assert_eq!(
        park_stale, fail_stale,
        "a stale token's park: {park_stale_body}"
    );
    assert_eq!(
        whole_task_row(&env, &task_id),
        row,
        "a stale token's park changes nothing"
    );

    // Worker A with its live token: parked.
    let (ok, ok_body) = api_a
        .raw_call("worker.park", &body(&scope_a, &live.token))
        .unwrap();
    assert_eq!(ok, 200, "{ok_body}");
    assert_eq!(env.task_status(&task_id), ("pending".into(), None));
    assert!(
        api_a
            .claim_registered("coder", &id_a, 30)
            .unwrap()
            .is_none(),
        "the parked task waits for its wake time"
    );

    // The Api method speaks the same op: a second task parks through QuicWorkerApi::park.
    let second = env.enqueue("coder", "park-through-api");
    let claim = api_a.claim_registered("coder", &id_a, 30).unwrap().unwrap();
    assert_eq!(claim.id, second);
    api_a.park(&claim.id, &claim.token, 60).unwrap();
    assert_eq!(env.task_status(&second), ("pending".into(), None));

    env.server.shutdown();
}
