//! Error answers of the queue API hold no text of an underlying error, and the server log holds that text under the
//! answer's request id (feature melt-queue-503-carries-no-internal-text).
//!
//! The server log is standard error. Each test runs its scenario in a child process of this test binary, so it can
//! read what the API server wrote there. The child asserts every answer: exactly the keys `error`, `message` and
//! `request_id`, the fixed code and message, and no planted marker. It then names each log line it expects, and the
//! parent looks for that line.
//!
//! Covered: a database that refuses every connection with a marker in its error (every op that answers a database
//! failure with an error, both payload directions and an app op included), a real Postgres stopped under the server, a durable audit log
//! whose insert fails with a marker, a payload sink and source and a wake listener that fail with a marker, a lost
//! listener session, and malformed requests.
//!
//! Defeat run: with `failure_response` in `src/api.rs` answering with the cause instead of the fixed message, each of
//! these tests fails.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anomaly::model::Row;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, PgError, Pool};
use melt_queue::api::*;
use melt_queue::payload::{
    encode_header, PayloadKey, PayloadSink, PayloadSource, PayloadUpload, SinkError, StoredPayload,
};
use melt_queue::telemetry::TelemetrySink;
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{BlockingClient, Identity, Peer, RequestHead, TraceContext, Trust};
use melt_runtime::testpg::{shared, DATABASE, USER};
use serde_json::{json, Value};

const CHILD: &str = "MELT_QUEUE_ERROR_ANSWER_CHILD";
const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const TASK: &str = "00000000-0000-4000-8000-000000000000";
const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const QUEUE_DOWN: &str = "the queue is unavailable, retry later";
const WAKE_DOWN: &str = "wake stream unavailable";
const STORAGE_DOWN: &str = "payload storage is unavailable, retry later";

// ---- the child process and its log ----

/// Run `scenario` in a child process, then require one server log line for every [`expect_logged`] it called.
fn with_server_log(test: &str, lines: usize, scenario: fn()) {
    if std::env::var(CHILD).as_deref() == Ok(test) {
        scenario();
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the scenario failed\n--- stdout\n{stdout}\n--- stderr\n{log}"
    );
    let expected: Vec<(&str, &str)> = stdout
        .lines()
        .filter_map(|l| l.split_once("EXPECT\t")?.1.split_once('\t'))
        .collect();
    assert_eq!(expected.len(), lines, "{stdout}");
    for (id, cause) in expected {
        let head = format!("melt-queue: request {id}: ");
        assert!(
            log.lines()
                .any(|l| l.starts_with(&head) && l.contains(cause)),
            "no log line for request {id} holding {cause:?}\n--- stderr\n{log}"
        );
    }
}

/// The whole of an error answer: three keys, the fixed code and message, a request id, and no `marker` anywhere.
fn assert_answer(
    what: &str,
    (status, body): (u16, Vec<u8>),
    want: (u16, &str, &str),
    marker: &str,
) -> String {
    let text = String::from_utf8(body).unwrap();
    assert!(!text.contains(marker), "{what} leaks {marker:?}: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["error", "message", "request_id"], "{what}: {text}");
    assert_eq!(
        (status, v["error"].as_str(), v["message"].as_str()),
        (want.0, Some(want.1), Some(want.2)),
        "{what}: {text}"
    );
    let id = v["request_id"].as_str().unwrap();
    assert!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "{what}: {text}"
    );
    id.to_string()
}

/// [`assert_answer`], and tell the parent which log line this answer must have.
fn expect_logged(
    what: &str,
    answer: (u16, Vec<u8>),
    want: (u16, &str, &str),
    marker: &str,
    cause: &str,
) {
    let id = assert_answer(what, answer, want, marker);
    println!("\nEXPECT\t{id}\t{cause}");
}

// ---- fixtures ----

fn connect_options(host: &str, port: u16, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: host.into(),
        port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

/// A seeded cluster: the app and audit databases with the roles of one suffix.
#[derive(Clone)]
struct Db {
    host: String,
    port: u16,
    admin_password: String,
    suffix: String,
}

impl Db {
    fn seed(host: &str, port: u16, admin_password: &str, suffix: &str) -> Db {
        let db = Db {
            host: host.into(),
            port,
            admin_password: admin_password.into(),
            suffix: suffix.into(),
        };
        let roles = default_roles_for(suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: db.admin(DATABASE),
            roles,
        })
        .unwrap();
        apply(&mut Connection::connect(&db.admin(&db.name("superfield_app"))).unwrap()).unwrap();
        apply_audit(&mut Connection::connect(&db.admin(&db.name("superfield_audit"))).unwrap())
            .unwrap();
        db
    }

    fn name(&self, stem: &str) -> String {
        format!("{stem}_{}", self.suffix)
    }

    fn admin(&self, database: &str) -> ConnectOptions {
        connect_options(&self.host, self.port, USER, &self.admin_password, database)
    }

    fn app(&self) -> ConnectOptions {
        let (user, db) = (self.name("app_rw"), self.name("superfield_app"));
        connect_options(&self.host, self.port, &user, "pw", &db)
    }

    fn queue(&self) -> Arc<Queue> {
        Arc::new(Queue::new(Pool::new(self.app(), 4)))
    }

    fn audit_log(&self) -> Arc<AuditLog> {
        let (user, db) = (self.name("audit_w"), self.name("superfield_audit"));
        Arc::new(AuditLog::new(
            Pool::new(connect_options(&self.host, self.port, &user, "pw", &db), 2),
            Arc::new(Kms::new(vec![(1, [1u8; 32])]).unwrap()),
        ))
    }
}

/// A Postgres that is going down: it answers every startup with `FATAL 57P03` and a message holding `marker`.
fn stopped_postgres(marker: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut len = [0u8; 4];
            if s.read_exact(&mut len).is_err() {
                continue;
            }
            let mut startup = vec![0u8; (u32::from_be_bytes(len) as usize).saturating_sub(4)];
            if s.read_exact(&mut startup).is_err() {
                continue;
            }
            let fields =
                format!("SFATAL\0C57P03\0Mthe database system is shutting down {marker}\0\0");
            let mut reply = vec![b'E'];
            reply.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
            reply.extend_from_slice(fields.as_bytes());
            let _ = s.write_all(&reply);
        }
    });
    port
}

fn worker(id: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: id.into(),
        incarnation: "i1".into(),
    }
}

/// Worker `w` under certificate `fp-w` and a controller of the tenant under `fp-ctl`.
fn enroll(h: &WorkerApiHandler) {
    h.enroll_worker("fp-w", worker("w"));
    h.enroll_controller(
        "fp-ctl",
        ControllerBinding {
            tenant: TENANT.into(),
        },
    );
}

fn call_raw(h: &WorkerApiHandler, fp: &str, op: &str, body: &[u8]) -> (u16, Vec<u8>) {
    h.handle(
        Peer {
            fingerprint: fp.into(),
        },
        RequestHead {
            trace: TraceContext::new_root(),
            op: op.into(),
        },
        body.to_vec(),
    )
}

fn call(h: &WorkerApiHandler, fp: &str, op: &str, body: Value) -> (u16, Vec<u8>) {
    call_raw(h, fp, op, body.to_string().as_bytes())
}

/// A well formed body for every buffered op that reads the database. A claim token must be a UUID to reach it.
fn database_ops(task: &str, token: &str) -> Vec<(&'static str, &'static str, Value)> {
    let claim = json!({ "task_id": task, "token": token });
    let target =
        json!({ "tenant": TENANT, "agent_type": AGENT, "worker_id": "w", "incarnation": "i1" });
    let with = |base: &Value, extra: Value| {
        let mut v = base.clone();
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    vec![
        ("fp-w", OP_REGISTER, json!({ "slots": 1 })),
        (
            "fp-w",
            OP_ACTIVITY,
            json!({ "seq": 1, "free_slots": 1, "state": "accepting", "claim_ids": [] }),
        ),
        ("fp-w", OP_CLAIM, json!({ "claim_secs": 60 })),
        ("fp-w", OP_WAKE, json!({ "timeout_ms": 10 })),
        ("fp-w", OP_START, claim.clone()),
        (
            "fp-w",
            OP_HEARTBEAT,
            with(&claim, json!({ "extend_secs": 60 })),
        ),
        ("fp-w", OP_SUBMITTING, claim.clone()),
        ("fp-w", OP_COMPLETE, claim.clone()),
        ("fp-w", OP_FAIL, with(&claim, json!({ "error": "boom" }))),
        (
            "fp-w",
            OP_PARK,
            with(&claim, json!({ "wake_after_secs": 1 })),
        ),
        (
            "fp-w",
            OP_AUDIT,
            with(
                &claim,
                json!({ "operation": "run", "input_hash": HASH, "output_hash": HASH, "status": "completed" }),
            ),
        ),
        ("fp-w", "app.cursor", claim),
        ("fp-ctl", OP_PENDING, target.clone()),
        ("fp-ctl", OP_WORKERS, target.clone()),
        (
            "fp-ctl",
            OP_IDLE,
            with(
                &target,
                json!({ "idle_after_secs": 1, "stale_after_secs": 60 }),
            ),
        ),
        ("fp-ctl", OP_DRAIN, target.clone()),
        ("fp-ctl", OP_FINISH, target),
    ]
}

fn scratch(prefix: &str) -> PathBuf {
    let parent = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp")))
        .unwrap_or_else(std::env::temp_dir);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = parent.join(format!("{prefix}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn openssl(dir: &Path, args: &str) {
    let out = Command::new("openssl")
        .args(args.split_whitespace())
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real API server over mutual-TLS QUIC with one client, enrolled as worker `w`, for the streamed ops.
struct Wire {
    dir: PathBuf,
    _server: WorkerApiServer,
    client: BlockingClient,
}

impl Wire {
    fn new(handler: &Arc<WorkerApiHandler>) -> Wire {
        let dir = scratch("melt-queue-error-answers");
        let ec = "-newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes";
        openssl(
            &dir,
            &format!(
                "req -x509 {ec} -keyout ca.key -out ca.pem -days 2 -subj /CN=melt-queue-errors-ca \
                 -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign"
            ),
        );
        std::fs::write(
            dir.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
        )
        .unwrap();
        let issue = |name: &str| {
            openssl(
                &dir,
                &format!("req {ec} -keyout {name}.key -out {name}.csr -subj /CN={name}"),
            );
            openssl(
                &dir,
                &format!(
                    "x509 -req -in {name}.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out {name}.pem -days 2 \
                     -extfile ext.cnf"
                ),
            );
            Identity::from_pem(
                &std::fs::read(dir.join(format!("{name}.pem"))).unwrap(),
                &std::fs::read(dir.join(format!("{name}.key"))).unwrap(),
            )
            .unwrap()
        };
        let trust = Trust::from_ca_pem(&std::fs::read(dir.join("ca.pem")).unwrap()).unwrap();
        let identity = issue("worker-w");
        handler.enroll_worker(identity.fingerprint(), worker("w"));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &issue("api-server"),
            &trust,
            Arc::clone(handler),
        )
        .unwrap();
        let client =
            BlockingClient::new(server.local_addr(), "localhost", &identity, &trust).unwrap();
        Wire {
            dir,
            _server: server,
            client,
        }
    }

    /// `worker.payload` with these bytes ahead of a four byte body.
    fn payload(&self, head: &[u8]) -> (u16, Vec<u8>) {
        let r = self
            .client
            .call_streaming(
                OP_PAYLOAD,
                &TraceContext::new_root(),
                head,
                &mut &b"data"[..],
            )
            .unwrap();
        (r.status, r.body)
    }

    fn payload_read(&self, body: &[u8]) -> (u16, Vec<u8>) {
        let r = self
            .client
            .call_reading(OP_PAYLOAD_READ, &TraceContext::new_root(), body)
            .unwrap();
        let status = r.status();
        (status, r.read_to_limit(1 << 16).unwrap())
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn payload_header(task: &str, token: &str) -> Value {
    json!({ "task_id": task, "token": token, "name": "document", "length": 4, "sha256": HASH })
}

/// A payload store and source that fail with a marker. With `bad_hash` the source opens, and declares no sha256.
struct BrokenStorage {
    marker: &'static str,
    bad_hash: AtomicBool,
}

impl PayloadSink for BrokenStorage {
    fn begin(&self, _: &PayloadKey) -> Result<Box<dyn PayloadUpload>, SinkError> {
        Err(SinkError::Io(self.marker.into()))
    }
    fn is_committed(&self, _: &PayloadKey) -> Result<bool, SinkError> {
        Ok(false)
    }
    fn discard_uncommitted(&self) -> Result<u64, SinkError> {
        Ok(0)
    }
}

impl PayloadSource for BrokenStorage {
    fn open(&self, _: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
        if self.bad_hash.load(Ordering::SeqCst) {
            return Ok(Some(StoredPayload {
                length: 4,
                sha256: self.marker.into(),
                body: Box::new(std::io::empty()),
            }));
        }
        Err(SinkError::Io(self.marker.into()))
    }
}

struct DropRows;

impl TelemetrySink for DropRows {
    fn submit(&self, _: Row) -> bool {
        false
    }
}

// ---- the database is down ----

#[test]
fn a_database_that_refuses_connections_leaves_no_text_in_any_answer() {
    with_server_log(
        "a_database_that_refuses_connections_leaves_no_text_in_any_answer",
        database_ops(TASK, TASK).len() + 2,
        || {
            const MARKER: &str = "MARKER-database-down-7f3a";
            let port = stopped_postgres(MARKER);
            let down = move || connect_options("127.0.0.1", port, "app_rw", "pw", "superfield_app");
            let queue = Arc::new(Queue::new(Pool::new(down(), 2)));
            let h = WorkerApiHandler::with_listen_connector(queue, None, move || {
                Connection::connect(&down())
            });
            enroll(&h);
            h.register_app_op("app.cursor", &[AGENT], Arc::new(|_| (200, json!({}))))
                .unwrap();
            for (fp, op, body) in database_ops(TASK, TASK) {
                expect_logged(
                    op,
                    call(&h, fp, op, body),
                    (503, "transient", QUEUE_DOWN),
                    MARKER,
                    MARKER,
                );
            }
            h.set_payload_source(Arc::new(BrokenStorage {
                marker: MARKER,
                bad_hash: AtomicBool::new(false),
            }));
            h.set_payload_sink(Arc::new(BrokenStorage {
                marker: MARKER,
                bad_hash: AtomicBool::new(false),
            }))
            .unwrap();
            let wire = Wire::new(&h);
            let header = payload_header(TASK, TASK);
            expect_logged(
                "payload",
                wire.payload(&encode_header(&header)),
                (503, "transient", QUEUE_DOWN),
                MARKER,
                MARKER,
            );
            expect_logged(
                "payload_read",
                wire.payload_read(header.to_string().as_bytes()),
                (503, "transient", QUEUE_DOWN),
                MARKER,
                MARKER,
            );
        },
    );
}

#[test]
fn a_postgres_stopped_under_the_server_leaves_no_text_in_any_answer() {
    with_server_log(
        "a_postgres_stopped_under_the_server_leaves_no_text_in_any_answer",
        database_ops(TASK, TASK).len() - 1,
        || {
            let pg = melt_runtime::testpg::start();
            let db = Db::seed(pg.host, pg.port, &pg.password, "stop");
            let queue = db.queue();
            let h = WorkerApiHandler::with_listen_connector(queue, None, {
                let db = db.clone();
                move || Connection::connect(&db.app())
            });
            enroll(&h);
            assert_eq!(call(&h, "fp-w", OP_REGISTER, json!({ "slots": 1 })).0, 200);
            drop(pg);
            for (fp, op, body) in database_ops(TASK, TASK) {
                // The app op is not registered here. The test above covers it.
                if op == "app.cursor" {
                    continue;
                }
                // The cause differs by how far the dead connection got, so the line is matched by status and code.
                let (status, answer) = call(&h, fp, op, body);
                let id = assert_answer(op, (status, answer), (503, "transient", QUEUE_DOWN), "io:");
                println!("\nEXPECT\t{id}\t503 transient: \"");
            }
        },
    );
}

// ---- the audit sink, payload storage and the wake listener fail ----

#[test]
fn a_failing_audit_sink_storage_or_listener_leaves_no_text_in_any_answer() {
    with_server_log(
        "a_failing_audit_sink_storage_or_listener_leaves_no_text_in_any_answer",
        6,
        || {
            const MARKER: &str = "MARKER-sink-91c2";
            let pg = shared().scope();
            let db = Db::seed(pg.host, pg.port, &pg.password, &pg.suffix);
            Connection::connect(&db.admin(&db.name("superfield_audit")))
                .unwrap()
                .batch_execute(&format!(
                    "create function refuse_audit() returns trigger language plpgsql as \
                     $$ begin raise exception '{MARKER}'; end $$;
                     create trigger refuse_audit before insert on audit_log \
                     for each row execute function refuse_audit()"
                ))
                .unwrap();
            let queue = db.queue();
            let h = WorkerApiHandler::with_listen_connector(
                Arc::clone(&queue),
                Some(db.audit_log()),
                || Err(PgError::Protocol(MARKER.into())),
            );
            let wire = Wire::new(&h);
            // `Wire` enrolled worker `w` under its certificate. The in-process calls use `fp-w`.
            h.enroll_worker("fp-w", worker("w"));
            let storage = Arc::new(BrokenStorage {
                marker: MARKER,
                bad_hash: AtomicBool::new(false),
            });
            h.set_payload_sink(storage.clone()).unwrap();
            h.set_payload_source(storage.clone());

            assert_eq!(call(&h, "fp-w", OP_REGISTER, json!({ "slots": 1 })).0, 200);
            let accepting =
                json!({ "seq": 1, "free_slots": 1, "state": "accepting", "claim_ids": [] });
            assert_eq!(call(&h, "fp-w", OP_ACTIVITY, accepting).0, 200);
            queue
                .enqueue(&NewTask::new(AGENT, "work", &json!({}), "audited"))
                .unwrap();
            let task = queue
                .claim_as(AGENT, "w", Some("i1"), 600)
                .unwrap()
                .unwrap();

            let audit = json!({ "task_id": task.id, "token": task.token, "operation": "run",
                "input_hash": HASH, "output_hash": HASH, "status": "completed" });
            expect_logged(
                "audit",
                call(&h, "fp-w", OP_AUDIT, audit),
                (503, "transient", "the audit record could not be stored"),
                MARKER,
                MARKER,
            );
            assert!(
                h.recorded_audits().is_empty(),
                "an audit that was not stored is not accepted"
            );

            let header = payload_header(&task.id, &task.token);
            expect_logged(
                "payload sink",
                wire.payload(&encode_header(&header)),
                (503, "transient", STORAGE_DOWN),
                MARKER,
                MARKER,
            );
            let mut read = header.clone();
            read["sha256"] = json!("");
            expect_logged(
                "payload source",
                wire.payload_read(read.to_string().as_bytes()),
                (503, "transient", STORAGE_DOWN),
                MARKER,
                MARKER,
            );
            storage.bad_hash.store(true, Ordering::SeqCst);
            expect_logged(
                "payload source hash",
                wire.payload_read(read.to_string().as_bytes()),
                (503, "transient", STORAGE_DOWN),
                MARKER,
                "declared no valid sha256",
            );

            let wake = json!({ "timeout_ms": 10 });
            expect_logged(
                "wake connect",
                call(&h, "fp-w", OP_WAKE, wake.clone()),
                (503, "transient", WAKE_DOWN),
                MARKER,
                MARKER,
            );

            // A listener session the database ends while the server holds it.
            let h = WorkerApiHandler::with_listen_connector(Arc::clone(&queue), None, {
                let db = db.clone();
                move || Connection::connect(&db.app())
            });
            enroll(&h);
            assert_eq!(call(&h, "fp-w", OP_WAKE, wake.clone()).0, 200);
            Connection::connect(&db.admin(DATABASE))
                .unwrap()
                .query(
                    "select pg_terminate_backend(pid, 5000) from pg_stat_activity \
                     where datname = $1 and query ilike 'listen %'",
                    &[Some(&db.name("superfield_app"))],
                )
                .unwrap();
            let (status, answer) = call(&h, "fp-w", OP_WAKE, wake);
            let id = assert_answer(
                "wake session",
                (status, answer),
                (503, "transient", WAKE_DOWN),
                "terminating",
            );
            println!("\nEXPECT\t{id}\t503 transient: \"");
        },
    );
}

// ---- malformed requests ----

#[test]
fn a_malformed_request_gets_a_fixed_answer_and_its_detail_goes_to_the_log() {
    with_server_log(
        "a_malformed_request_gets_a_fixed_answer_and_its_detail_goes_to_the_log",
        8,
        || {
            const MARKER: &str = "MARKER-request-5d10";
            // No request here reaches the database.
            let nowhere = connect_options("127.0.0.1", 1, "app_rw", "pw", "superfield_app");
            let h = WorkerApiHandler::new(Arc::new(Queue::new(Pool::new(nowhere, 1))));
            enroll(&h);
            h.set_telemetry_sink(Arc::new(DropRows));

            expect_logged(
                "not JSON",
                call_raw(&h, "fp-w", OP_CLAIM, format!("{{{MARKER}").as_bytes()),
                (400, "bad_json", "request body must be JSON"),
                MARKER,
                "line 1 column 2",
            );
            expect_logged(
                "a bad telemetry row",
                call(&h, "fp-w", OP_TELEMETRY, json!({ "spans": [MARKER] })),
                (
                    422,
                    "invalid_telemetry_row",
                    "a telemetry row is malformed or invalid",
                ),
                MARKER,
                "spans[0]: a span must be an object",
            );
            // A refusal the queue itself makes before it takes a connection.
            expect_logged(
                "a value the queue refuses",
                call(&h, "fp-w", OP_REGISTER, json!({ "slots": 0 })),
                (400, "invalid", "the request is invalid"),
                MARKER,
                "slots must be 1 to 64",
            );

            let wire = Wire::new(&h);
            h.set_payload_sink(Arc::new(BrokenStorage {
                marker: MARKER,
                bad_hash: AtomicBool::new(false),
            }))
            .unwrap();
            h.set_payload_source(Arc::new(BrokenStorage {
                marker: MARKER,
                bad_hash: AtomicBool::new(false),
            }));
            let mut head = (MARKER.len() as u32).to_be_bytes().to_vec();
            head.extend_from_slice(MARKER.as_bytes());
            expect_logged(
                "a payload header that is not JSON",
                wire.payload(&head),
                (
                    400,
                    "bad_payload_header",
                    "the payload header could not be read",
                ),
                MARKER,
                "header is not JSON",
            );
            expect_logged(
                "a payload header cut short",
                {
                    let r = wire
                        .client
                        .call_streaming(
                            OP_PAYLOAD,
                            &TraceContext::new_root(),
                            &[0, 0],
                            &mut std::io::empty(),
                        )
                        .unwrap();
                    (r.status, r.body)
                },
                (
                    400,
                    "bad_payload_header",
                    "the payload header could not be read",
                ),
                MARKER,
                "400 bad_payload_header: \"",
            );
            expect_logged(
                "a read body that is not JSON",
                wire.payload_read(format!("{{{MARKER}").as_bytes()),
                (400, "bad_json", "request body must be a JSON object"),
                MARKER,
                "line 1 column 2",
            );
            expect_logged(
                "a read body that is not an object",
                wire.payload_read(format!("[\"{MARKER}\"]").as_bytes()),
                (400, "bad_json", "request body must be a JSON object"),
                MARKER,
                "the body is not a JSON object",
            );
            expect_logged(
                "a telemetry batch over the byte bound",
                call_raw(&h, "fp-w", OP_TELEMETRY, &vec![b' '; 2 * 1024 * 1024]),
                (
                    413,
                    "telemetry_batch_too_large",
                    "the telemetry batch is over its bound",
                ),
                MARKER,
                "over the bound of",
            );

            // Refusals with no underlying error have the same shape.
            for (what, answer, want) in [
                (
                    "a missing field",
                    call(&h, "fp-w", OP_CLAIM, json!({ "claim_secs": MARKER })),
                    (400, "invalid", "claim_secs must be u32"),
                ),
                (
                    "an unknown op",
                    call(&h, "fp-w", MARKER, json!({})),
                    (404, "unsupported_op", "unknown worker API operation"),
                ),
                (
                    "an unenrolled peer",
                    call(&h, MARKER, OP_CLAIM, json!({})),
                    (
                        401,
                        "unauthenticated_peer",
                        "peer certificate is not enrolled as a worker",
                    ),
                ),
                (
                    "a refusal before the body is read",
                    h.admit_call(
                        &Peer {
                            fingerprint: MARKER.into(),
                        },
                        OP_CLAIM,
                    )
                    .unwrap_err(),
                    (
                        401,
                        "unauthenticated_peer",
                        "peer certificate is not enrolled as a worker",
                    ),
                ),
            ] {
                assert_answer(what, answer, want, MARKER);
            }
        },
    );
}
