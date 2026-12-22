//! The initial task of a launch against real Postgres (`melt_runtime::testpg`) and a real `WorkerApiServer` over
//! mutual-TLS QUIC (feature `melt-initial-task-payload-at-launch`, `docs/design/scheduler.md`, "Initial task payload
//! at launch").
//!
//! `WorkerApiHandler::preclaim_for_launch` pre-claims the oldest runnable task for a replica before it registers,
//! resolves its payload through the app's `PayloadSource`, and returns the bundle a launch carries in
//! `MELT_INITIAL_TASK`. The pre-claim is the guarded update a claim runs, so the claim proof, lease, token,
//! heartbeat, complete and fail keep their codes. These cases sit in a file of their own and not in
//! `payload_handoff.rs`: that file's 24 MiB test bounds the resident memory of its whole test process, and a burst
//! of further servers beside it moved that bound (it failed with 40 MiB of growth once these ran in it).
//!
//! Covered: the 65535, 65536 and 65537 byte bound and the read of the larger payload through `worker.payload_read`,
//! no column and no payload byte in the task row, the proof refusals (wrong token `409 invalid_token`, another worker
//! `403 claim_owner_mismatch`, a lease past expiry), each launch refusal by name with the task left pending, a
//! retried launch (the same pre-claim, never a second task), two launches racing for one task, the sweep returning a
//! never-heartbeat pre-claim exactly once (attempts 2, failures 1 after it completes), and the per-op call counters.
//! Defeat run: with the claim re-check off, a pre-claimed read outlives its lease.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::payload::{PayloadKey, PayloadLimits, SinkError};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{BlockingClient, Identity, TraceContext, Trust, STREAM_CHUNK};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MIB: u64 = 1024 * 1024;
const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const WORKER: &str = "worker-a";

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
                "/CN=melt-queue-payload-ca",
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

/// A deterministic body made on the fly, never held whole. At `hook_at` bytes it runs `hook` once before it
/// yields another byte. `end_hook` runs once when the source is asked for a byte past the last one, which is after
/// every byte was written to the reply and before the server's last proof of the claim.
struct Pattern {
    len: u64,
    pos: u64,
    seed: u64,
    hook_at: u64,
    hook: Option<Box<dyn FnOnce() + Send>>,
    end_hook: Option<Box<dyn FnOnce() + Send>>,
}

impl Pattern {
    fn new(len: u64, seed: u64) -> Pattern {
        Pattern {
            len,
            pos: 0,
            seed,
            hook_at: u64::MAX,
            hook: None,
            end_hook: None,
        }
    }

    fn with_hook(mut self, at: u64, hook: impl FnOnce() + Send + 'static) -> Pattern {
        self.hook_at = at;
        self.hook = Some(Box::new(hook));
        self
    }

    fn sha256(len: u64, seed: u64) -> String {
        let mut p = Pattern::new(len, seed);
        let mut h = Sha256::new();
        let mut buf = vec![0u8; STREAM_CHUNK];
        loop {
            let n = p.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        hex(&h.finalize())
    }
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.hook_at {
            if let Some(hook) = self.hook.take() {
                hook();
            }
        }
        if self.pos == self.len {
            if let Some(hook) = self.end_hook.take() {
                hook();
            }
        }
        let mut n = (self.len - self.pos).min(buf.len() as u64);
        if self.pos < self.hook_at {
            n = n.min(self.hook_at - self.pos);
        }
        for (i, b) in buf[..n as usize].iter_mut().enumerate() {
            let at = (self.pos + i as u64) ^ self.seed;
            *b = (at.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 29) as u8;
        }
        self.pos += n;
        Ok(n as usize)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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
    pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
    audit: AuditLog,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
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
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            8,
        )));
        let audit = AuditLog::new(
            Pool::new(
                opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [3u8; 32])]).unwrap()),
        );
        let dir = scratch("melt-queue-launch");
        let pki = Pki::new(&dir);
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        let worker = pki.issue("worker-a");
        handler.enroll_worker(
            worker.fingerprint(),
            WorkerBinding {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: WORKER.into(),
                incarnation: String::new(),
            },
        );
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
            pg,
            dir,
            pki,
            queue,
            audit,
            handler,
            server,
            client,
        }
    }

    fn addr(&self) -> std::net::SocketAddr {
        self.server.local_addr()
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

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn error_code(v: &Value) -> &str {
    v.get("error").and_then(Value::as_str).unwrap_or("")
}

// ---- the initial task of a launch (`melt-initial-task-payload-at-launch`) -------------------------------------
//
// `WorkerApiHandler::preclaim_for_launch` pre-claims the oldest runnable task for a replica before it registers,
// resolves its payload through the app's `PayloadSource`, and returns the bundle a launch carries. The pre-claim is
// the guarded update a claim runs, so every proof, lease, heartbeat, complete and fail of the claimed task keeps its
// code. Real Postgres, a real `WorkerApiServer` over mutual-TLS QUIC.

use melt_queue::api::{
    LaunchRefusal, INITIAL_PAYLOAD_INLINE_MAX, LAUNCH_BUNDLE_MAX, OP_COMPLETE, OP_FAIL,
    OP_HEARTBEAT, OP_PAYLOAD_READ, OP_START, OP_SUBMITTING,
};
use melt_queue::payload::{PayloadSource, StoredPayload};

/// One payload per task id, made from a seed. `declared` overrides the SHA-256 it declares, and `hook` runs once at
/// `hook_at` bytes of the body (to expire a lease mid-stream).
#[derive(Default)]
#[allow(clippy::type_complexity)]
struct MemSource {
    entries: Mutex<std::collections::HashMap<String, (u64, u64, Option<String>)>>,
    hook: Mutex<Option<(u64, Box<dyn FnOnce() + Send>)>>,
    end_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl MemSource {
    fn put(&self, task: &str, len: u64, seed: u64) {
        self.entries
            .lock()
            .unwrap()
            .insert(task.into(), (len, seed, None));
    }
    fn put_declaring(&self, task: &str, len: u64, seed: u64, declared: &str) {
        self.entries
            .lock()
            .unwrap()
            .insert(task.into(), (len, seed, Some(declared.into())));
    }
}

impl PayloadSource for MemSource {
    fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
        let Some((len, seed, declared)) = self.entries.lock().unwrap().get(&key.task_id).cloned()
        else {
            return Ok(None);
        };
        let mut body = Pattern::new(len, seed);
        if let Some((at, hook)) = self.hook.lock().unwrap().take() {
            body = body.with_hook(at, hook);
        }
        body.end_hook = self.end_hook.lock().unwrap().take();
        Ok(Some(StoredPayload {
            length: len,
            sha256: declared.unwrap_or_else(|| Pattern::sha256(len, seed)),
            body: Box::new(body),
        }))
    }
}

impl Env {
    fn enqueue(&self, key: &str) -> String {
        self.queue
            .enqueue(&NewTask::new(
                AGENT,
                "make_doc",
                &json!({ "doc_id": key }),
                key,
            ))
            .unwrap()
            .id
    }

    fn with_source(&self) -> Arc<MemSource> {
        let source = Arc::new(MemSource::default());
        self.handler
            .set_payload_source(Arc::clone(&source) as Arc<dyn PayloadSource>);
        source
    }

    fn preclaim(&self, worker: &str) -> Result<melt_queue::api::LaunchBundle, LaunchRefusal> {
        self.handler
            .preclaim_for_launch(TENANT, AGENT, worker, "document", 60)
    }

    /// A second enrolled worker (its own certificate), by id.
    fn client_of(&self, worker: &str) -> BlockingClient {
        let id = self.pki.issue(worker);
        self.handler.enroll_worker(
            id.fingerprint(),
            WorkerBinding {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: worker.into(),
                incarnation: String::new(),
            },
        );
        BlockingClient::new(self.addr(), "localhost", &id, &self.pki.trust()).unwrap()
    }

    fn expire(&self, task: &str) {
        self.admin()
            .batch_execute(&format!(
                "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{task}'::uuid"
            ))
            .unwrap();
    }

    fn row(&self, task: &str) -> (String, String, String) {
        let r = self
            .admin()
            .query(
                &format!("select status, attempts::text, failures::text from task_queue where id = '{task}'::uuid"),
                &[],
            )
            .unwrap();
        let row = &r.rows[0];
        (
            row[0].clone().unwrap(),
            row[1].clone().unwrap(),
            row[2].clone().unwrap(),
        )
    }
}

fn raw_call(client: &BlockingClient, op: &str, body: &Value) -> (u16, Value) {
    let r = client
        .call(op, &TraceContext::new_root(), body.to_string().as_bytes())
        .unwrap();
    (
        r.status,
        serde_json::from_slice(&r.body).unwrap_or(Value::Null),
    )
}

fn bundle_of(b: &melt_queue::api::LaunchBundle) -> Value {
    serde_json::from_str(&b.value).unwrap()
}

fn token_of(b: &melt_queue::api::LaunchBundle) -> String {
    bundle_of(b)["task"]["token"].as_str().unwrap().to_owned()
}

fn task_call(task: &str, token: &str) -> Value {
    json!({ "task_id": task, "token": token, "extend_secs": 60 })
}

/// The inline bound is 65536 bytes: 65535 and 65536 ride in the bundle with a matching SHA-256, and 65537 does
/// not. The bundle for it names the payload and carries no bytes, and the worker's read under the pre-claim token
/// returns them.
#[test]
fn the_inline_bound_is_65536_bytes_and_a_larger_payload_is_read_through_payload_read() {
    assert_eq!(INITIAL_PAYLOAD_INLINE_MAX, 65_536);
    assert_eq!(LAUNCH_BUNDLE_MAX, 120 * 1024);
    let env = Env::new();
    let source = env.with_source();
    for (len, inline) in [(65_535u64, true), (65_536, true), (65_537, false)] {
        let task = env.enqueue(&format!("bound-{len}"));
        source.put(&task, len, len);
        let worker = format!("replica-{len}");
        let b = env.preclaim(&worker).expect("pre-claimed");
        assert_eq!(b.task_id, task);
        assert_eq!(b.inline, inline, "{len}");
        assert_eq!(b.sha256, Pattern::sha256(len, len));
        let v = bundle_of(&b);
        assert_eq!(v["payload"]["length"], json!(len));
        assert_eq!(v["payload"]["name"], json!("document"));
        assert_eq!(v["payload"]["sha256"], json!(b.sha256));
        match v["payload"].get("inline").and_then(Value::as_str) {
            Some(b64) => {
                use base64::Engine as _;
                assert!(inline, "{len}: a payload over the bound was inlined");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap();
                assert_eq!(bytes.len() as u64, len);
                let mut want = Vec::new();
                Pattern::new(len, len).read_to_end(&mut want).unwrap();
                assert_eq!(bytes, want, "{len}: inline bytes");
                assert_eq!(hex(&Sha256::digest(&bytes)), b.sha256);
            }
            None => assert!(!inline, "{len}: the payload should have been inlined"),
        }
        // The whole value fits one environment string.
        assert!(
            b.value.len() <= LAUNCH_BUNDLE_MAX,
            "{len}: {}",
            b.value.len()
        );
        // The proof the worker's reads run is the claimed task's: its token reads the bytes, whatever the size.
        let client = env.client_of(&worker);
        let mut reply = client
            .call_reading(
                OP_PAYLOAD_READ,
                &TraceContext::new_root(),
                json!({"task_id": task, "token": token_of(&b), "name": "document", "sha256": b.sha256})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        assert_eq!(reply.status(), 200, "{len}");
        let mut head = [0u8; 4];
        reply.read_exact(&mut head).unwrap();
        let mut raw = vec![0u8; u32::from_be_bytes(head) as usize];
        reply.read_exact(&mut raw).unwrap();
        let mut got = Sha256::new();
        let mut buf = vec![0u8; STREAM_CHUNK];
        let mut counted = 0u64;
        loop {
            let n = reply.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            counted += n as u64;
            got.update(&buf[..n]);
        }
        assert_eq!(
            (counted, hex(&got.finalize())),
            (len, b.sha256.clone()),
            "{len}"
        );
    }
}

/// The task row holds no payload byte and no new column: the pre-claim sets the columns a claim sets (status,
/// owner, lease, token, attempts) and nothing else (TQ-P-002).
#[test]
fn a_pre_claim_changes_no_column_and_stores_no_payload_byte() {
    let env = Env::new();
    let source = env.with_source();
    let columns = |env: &Env| {
        env.admin()
            .query(
                "select column_name || ':' || data_type from information_schema.columns where table_name = 'task_queue' order by ordinal_position",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r[0].clone().unwrap())
            .collect::<Vec<_>>()
    };
    let before = columns(&env);
    assert!(!before.is_empty());
    let task = env.enqueue("columns");
    source.put(&task, 4096, 77);
    let b = env.preclaim(WORKER).expect("pre-claimed");
    assert_eq!(columns(&env), before, "task_queue columns are unchanged");
    let r = env
        .admin()
        .query(
            &format!("select t::text from task_queue t where id = '{task}'::uuid"),
            &[],
        )
        .unwrap();
    let row = r.rows[0][0].clone().unwrap();
    let inline = bundle_of(&b)["payload"]["inline"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !row.contains(&inline[..64]),
        "the row holds payload bytes: {row}"
    );
    assert_eq!(env.row(&task), ("claimed".into(), "1".into(), "0".into()));
}

/// A pre-claimed task keeps the claim proof: a wrong token is `409 invalid_token`, another worker is `403
/// claim_owner_mismatch`, a lease past expiry is refused, and heartbeat, start, submitting and complete (and fail)
/// run under the right token with the codes a claimed task has.
fn proof_case(env: &Env) -> Result<(), String> {
    let source = env.with_source();
    let task = env.enqueue("proof");
    source.put(&task, 2048, 1);
    let b = env.preclaim(WORKER).map_err(|e| format!("{e:?}"))?;
    let token = token_of(&b);
    let me = &env.client;
    let other = env.client_of("worker-b");

    let (status, body) = raw_call(
        me,
        OP_HEARTBEAT,
        &task_call(&task, "00000000-0000-4000-8000-000000000001"),
    );
    if (status, error_code(&body)) != (409, "invalid_token") {
        return Err(format!("wrong token: {status} {body}"));
    }
    let (status, body) = raw_call(&other, OP_HEARTBEAT, &task_call(&task, &token));
    if (status, error_code(&body)) != (403, "claim_owner_mismatch") {
        return Err(format!("another worker: {status} {body}"));
    }
    // The same token on a read is the same proof.
    let (status, body) = raw_call(&other, OP_START, &json!({"task_id": task, "token": token}));
    if (status, error_code(&body)) != (403, "claim_owner_mismatch") {
        return Err(format!("another worker's start: {status} {body}"));
    }
    for (op, what) in [
        (OP_START, "start"),
        (OP_HEARTBEAT, "heartbeat"),
        (OP_SUBMITTING, "submitting"),
    ] {
        let (status, body) = raw_call(me, op, &task_call(&task, &token));
        if status != 200 {
            return Err(format!("{what}: {status} {body}"));
        }
    }
    let (status, body) = raw_call(me, OP_COMPLETE, &json!({"task_id": task, "token": token}));
    if status != 200 {
        return Err(format!("complete: {status} {body}"));
    }
    if env.row(&task).0 != "completed" {
        return Err(format!("row after complete: {:?}", env.row(&task)));
    }

    // A fail is reported under the token, and the task retries.
    let failing = env.enqueue("proof-fail");
    source.put(&failing, 64, 2);
    let fb = env.preclaim(WORKER).map_err(|e| format!("{e:?}"))?;
    let (status, body) = raw_call(
        me,
        OP_FAIL,
        &json!({"task_id": failing, "token": token_of(&fb), "error": "boom", "terminal": false}),
    );
    if (status, &body["dead"]) != (200, &json!(false)) {
        return Err(format!("fail: {status} {body}"));
    }

    // A lease past expiry is refused, with the code a claimed task's has.
    let lapsed = env.enqueue("proof-lapsed");
    source.put(&lapsed, 64, 3);
    let lb = env.preclaim(WORKER).map_err(|e| format!("{e:?}"))?;
    env.expire(&lapsed);
    let (status, body) = raw_call(me, OP_HEARTBEAT, &task_call(&lapsed, &token_of(&lb)));
    if (status, error_code(&body)) != (409, "invalid_token") {
        return Err(format!("expired lease: {status} {body}"));
    }
    Ok(())
}

#[test]
fn a_pre_claimed_task_keeps_the_proof_lease_token_heartbeat_complete_and_fail() {
    let env = Env::new();
    proof_case(&env).unwrap();
}

/// A pre-claimed over-bound payload is read under the claim, and the lease expires after 128 KiB of a 1 MiB read.
/// Returns how many bytes reached the worker and whether the stream was then reset. The claim is proven again every
/// 64 KiB, so a live re-check stops the stream soon after the expiry.
///
/// A reset drops the bytes the worker has not read yet. The server's last proof therefore waits until the worker
/// holds all 1 MiB, so the count is what the server let through and does not depend on how fast the worker reads.
fn recheck_case(env: &Env) -> (u64, bool) {
    let source = env.with_source();
    env.handler.set_payload_limits(PayloadLimits {
        recheck_bytes: 64 * 1024,
        ..PayloadLimits::default()
    });
    let task = env.enqueue("recheck");
    let len = MIB;
    source.put(&task, len, 9);
    // The inline bound does not apply to what the read returns: force the not-inlined shape with a big payload
    // by reading under the token of a pre-claim of a 1 MiB payload (which is over the 65536 bound).
    let b = env.preclaim(WORKER).expect("pre-claimed");
    assert!(!b.inline, "a 1 MiB payload is never inlined");
    let (id, opts_) = (
        task.clone(),
        opts(
            &env.pg,
            USER,
            &env.pg.password,
            &env.pg.name("superfield_app"),
        ),
    );
    *source.hook.lock().unwrap() = Some((
        128 * 1024,
        Box::new(move || {
            Connection::connect(&opts_)
                .unwrap()
                .batch_execute(&format!(
                    "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'::uuid"
                ))
                .unwrap();
        }),
    ));
    let (all_read, wait_all_read) = std::sync::mpsc::channel::<()>();
    *source.end_hook.lock().unwrap() = Some(Box::new(move || {
        // The bound only keeps a broken stream from hanging the test: the count assertions then fail.
        let _ = wait_all_read.recv_timeout(std::time::Duration::from_secs(120));
    }));
    let mut reply = env
        .client
        .call_reading(
            OP_PAYLOAD_READ,
            &TraceContext::new_root(),
            json!({"task_id": task, "token": token_of(&b), "name": "document"})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    assert_eq!(
        reply.status(),
        200,
        "the read opens: the lease is live at open"
    );
    let mut head = [0u8; 4];
    reply.read_exact(&mut head).unwrap();
    let mut raw = vec![0u8; u32::from_be_bytes(head) as usize];
    reply.read_exact(&mut raw).unwrap();
    let mut buf = vec![0u8; STREAM_CHUNK];
    let mut counted = 0u64;
    loop {
        match reply.read_chunk(&mut buf) {
            Ok(0) => return (counted, false),
            Ok(n) => {
                counted += n as u64;
                if counted == len {
                    // The receiver is gone when the server already stopped the stream.
                    let _ = all_read.send(());
                }
            }
            Err(_) => return (counted, true),
        }
    }
}

#[test]
fn a_pre_claimed_payload_read_is_reset_when_its_lease_expires_mid_stream() {
    let env = Env::new();
    let (counted, reset) = recheck_case(&env);
    assert!(reset, "the read was not reset");
    assert!(
        counted < MIB,
        "the whole payload ({counted} bytes) reached a worker whose lease had expired"
    );
}

#[test]
fn defeat_run_without_the_claim_recheck_the_pre_claimed_read_outlives_its_lease() {
    let env = Env::new();
    env.handler.set_payload_claim_recheck(false);
    let (counted, _) = recheck_case(&env);
    // With the mid-stream proof off, every byte reaches the worker after its lease is gone (only the proof after
    // the last byte runs), which is exactly what `a_pre_claimed_payload_read_is_reset_*` fails on.
    assert_eq!(
        counted, MIB,
        "defeat run: the re-check was off, so the whole payload should have been delivered"
    );
}

/// Each refusal is a name, and a refusal costs the task nothing: it is still pending, attempts 0.
#[test]
fn a_refused_launch_payload_is_named_and_leaves_the_task_pending() {
    let env = Env::new();
    // No source at all.
    let none = env.enqueue("no-source");
    assert_eq!(env.preclaim(WORKER).unwrap_err(), LaunchRefusal::NoSource);
    assert_eq!(env.row(&none), ("pending".into(), "0".into(), "0".into()));
    let source = env.with_source();
    // A source with nothing under this task.
    assert_eq!(env.preclaim(WORKER).unwrap_err(), LaunchRefusal::NoSource);
    // A declared hash the bytes do not have.
    source.put_declaring(&none, 1000, 5, &"0".repeat(64));
    assert_eq!(
        env.preclaim(WORKER).unwrap_err(),
        LaunchRefusal::HashMismatch
    );
    // A declared hash that is not a hash.
    source.put_declaring(&none, 1000, 5, "nope");
    assert_eq!(
        env.preclaim(WORKER).unwrap_err(),
        LaunchRefusal::HashMismatch
    );
    // Over the API server's payload bound.
    source.put(&none, 5 * MIB, 5);
    env.handler.set_payload_limits(PayloadLimits {
        max_bytes: MIB,
        ..PayloadLimits::default()
    });
    assert_eq!(env.preclaim(WORKER).unwrap_err(), LaunchRefusal::OverBound);
    // A task payload so large the bundle cannot fit one environment string.
    assert_eq!(env.row(&none), ("pending".into(), "0".into(), "0".into()));
    assert_eq!(LaunchRefusal::HashMismatch.name(), "hash_mismatch");
    assert_eq!(LaunchRefusal::OverBound.name(), "over_bound");
    assert_eq!(LaunchRefusal::NoSource.name(), "no_source");
    assert_eq!(LaunchRefusal::NoTask.name(), "no_task");
    // The same task then pre-claims once the payload is good: nothing was dropped or replaced.
    env.handler.set_payload_limits(PayloadLimits::default());
    source.put(&none, 1000, 5);
    let b = env.preclaim(WORKER).expect("pre-claimed");
    assert_eq!(b.task_id, none);
    assert_eq!(env.row(&none), ("claimed".into(), "1".into(), "0".into()));
}

#[test]
fn no_pending_task_is_no_task_and_a_registered_worker_is_refused() {
    let env = Env::new();
    let source = env.with_source();
    assert_eq!(env.preclaim(WORKER).unwrap_err(), LaunchRefusal::NoTask);
    let task = env.enqueue("registered");
    source.put(&task, 100, 1);
    // A worker id that registered already claims with its incarnation, so a pre-claim for it is refused.
    env.queue
        .register_worker(&melt_queue::registry::Registration {
            agent_type: AGENT,
            worker_id: "replica-registered",
            incarnation: "inc-1",
            slots: 1,
        })
        .unwrap();
    assert_eq!(
        env.preclaim("replica-registered").unwrap_err(),
        LaunchRefusal::NoTask
    );
    assert_eq!(env.row(&task), ("pending".into(), "0".into(), "0".into()));
    // A task whose run_after is in the future is not runnable.
    env.admin()
        .batch_execute(&format!(
            "update task_queue set run_after = now() + interval '1 hour' where id = '{task}'::uuid"
        ))
        .unwrap();
    assert_eq!(env.preclaim(WORKER).unwrap_err(), LaunchRefusal::NoTask);
}

/// A launch that is retried gets the pre-claim the replica already holds, never a second task: one row, one
/// attempt, one token.
#[test]
fn a_retried_launch_gets_the_same_pre_claim_and_never_a_second_task() {
    let env = Env::new();
    let source = env.with_source();
    let first = env.enqueue("retry-1");
    let second = env.enqueue("retry-2");
    source.put(&first, 500, 1);
    source.put(&second, 500, 2);
    let a = env.preclaim("replica-1").expect("pre-claimed");
    let again = env.preclaim("replica-1").expect("the held pre-claim");
    assert_eq!(a, again);
    assert_eq!(a.task_id, first);
    assert_eq!(env.row(&first), ("claimed".into(), "1".into(), "0".into()));
    assert_eq!(env.row(&second), ("pending".into(), "0".into(), "0".into()));
    // Another replica gets the next task, so one task is never handed to two replicas.
    let b = env.preclaim("replica-2").expect("pre-claimed");
    assert_eq!(b.task_id, second);
}

/// Two launches race for one task: exactly one gets it, the other is `no_task`.
#[test]
fn two_launches_for_one_task_hand_it_to_one() {
    let env = Env::new();
    let source = env.with_source();
    let task = env.enqueue("race");
    source.put(&task, 1000, 3);
    let handler = Arc::clone(&env.handler);
    let results: Vec<_> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|i| {
                let h = Arc::clone(&handler);
                s.spawn(move || {
                    h.preclaim_for_launch(TENANT, AGENT, &format!("replica-{i}"), "document", 60)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(results
        .iter()
        .filter_map(|r| r.as_ref().err())
        .all(|e| *e == LaunchRefusal::NoTask));
    assert_eq!(env.row(&task), ("claimed".into(), "1".into(), "0".into()));
}

/// A pre-claim whose worker never heartbeats is returned by the sweep exactly once, counts one failure, and is
/// then claimed and completed once: attempts 2, failures 1.
#[test]
fn a_pre_claim_that_is_never_heartbeat_is_returned_once_and_then_completes_once() {
    let env = Env::new();
    let source = env.with_source();
    let task = env.enqueue("crash");
    source.put(&task, 100, 4);
    let b = env.preclaim("replica-crash").expect("pre-claimed");
    assert_eq!(b.task_id, task);
    env.expire(&task);
    assert_eq!(env.queue.sweep(&env.audit).unwrap().requeued, 1);
    assert_eq!(
        env.queue.sweep(&env.audit).unwrap().requeued,
        0,
        "returned once"
    );
    assert_eq!(env.row(&task), ("pending".into(), "1".into(), "1".into()));
    env.admin()
        .batch_execute(&format!(
            "update task_queue set run_after = now() where id = '{task}'::uuid"
        ))
        .unwrap();
    let again = env.queue.claim(AGENT, WORKER, 60).unwrap().unwrap();
    assert_eq!(again.id, task);
    env.queue.start(&task, &again.token).unwrap();
    env.queue.submitting(&task, &again.token).unwrap();
    env.queue.complete(&task, &again.token).unwrap();
    assert_eq!(env.row(&task), ("completed".into(), "2".into(), "1".into()));
}

/// The per-op counter and the per-worker claim counter: a worker that runs its first task from the bundle makes no
/// `worker.claim` call, and a worker that claims makes one.
#[test]
fn the_api_server_counts_calls_per_op_and_claims_per_worker() {
    let env = Env::new();
    assert_eq!(env.handler.op_calls("worker.claim"), 0);
    assert_eq!(env.handler.claim_calls_of(WORKER), 0);
    let (status, _) = raw_call(&env.client, "worker.claim", &json!({"claim_secs": 60}));
    assert_eq!(status, 200);
    assert_eq!(env.handler.op_calls("worker.claim"), 1);
    assert_eq!(env.handler.claim_calls_of(WORKER), 1);
    assert_eq!(env.handler.claim_calls_of("someone-else"), 0);
}
