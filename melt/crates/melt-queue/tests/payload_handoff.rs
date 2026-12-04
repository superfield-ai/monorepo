//! `worker.payload` against real Postgres (`melt_runtime::testpg`) and a real `WorkerApiServer` over mutual-TLS
//! QUIC. A counting sink wraps the filesystem reference sink and records every `begin`, write, `commit` and
//! `abort`, so each refusal can be shown to abort and to leave no committed bytes.
//!
//! Covered: the bound (declared and counted), wrong token, a token of an earlier attempt after the sweep requeued
//! the task, a completed task, a lease that expires mid-stream, a replay after commit, a foreign caller, a length
//! and a hash mismatch, bounded memory on a 24 MiB body, and the unchanged buffered cap on every other operation.
//! Defeat runs: with the claim re-check off the mid-stream expiry case fails, with the bound check off the
//! over-bound case fails, and with a sink that keeps every chunk the memory bound fails.
//!
//! Resident memory belongs to a whole process, and libtest runs the tests of this binary side by side. The memory
//! bound is therefore measured in a process of its own: the test starts this binary again with only itself selected.

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding, OP_CLAIM, OP_PAYLOAD};
use melt_queue::payload::{
    dir_is_empty, encode_header, FsPayloadSink, PayloadKey, PayloadLimits, PayloadSink,
    PayloadUpload, SinkError,
};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{BlockingClient, Identity, TraceContext, Trust, DEFAULT_MAX_BODY, STREAM_CHUNK};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MIB: u64 = 1024 * 1024;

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

/// Wraps the filesystem sink and counts every call the API server makes.
struct CountingSink {
    inner: FsPayloadSink,
    begins: AtomicUsize,
    commits: AtomicUsize,
    aborts: AtomicUsize,
    largest_write: Arc<AtomicUsize>,
    written: Arc<AtomicU64>,
    /// When set, every chunk is also kept here until the commit, as by a path that buffers the whole payload (a
    /// defeat run). It is dropped before the reply, so only the memory sampler can see it.
    held: Mutex<Option<Vec<u8>>>,
}

struct CountingUpload {
    inner: Box<dyn PayloadUpload>,
    sink: Arc<CountingSink>,
}

#[derive(Clone)]
struct SharedSink(Arc<CountingSink>);

impl PayloadSink for SharedSink {
    fn begin(&self, key: &PayloadKey) -> Result<Box<dyn PayloadUpload>, SinkError> {
        self.0.begins.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingUpload {
            inner: self.0.inner.begin(key)?,
            sink: Arc::clone(&self.0),
        }))
    }
    fn is_committed(&self, key: &PayloadKey) -> Result<bool, SinkError> {
        self.0.inner.is_committed(key)
    }
    fn discard_uncommitted(&self) -> Result<u64, SinkError> {
        self.0.inner.discard_uncommitted()
    }
}

impl PayloadUpload for CountingUpload {
    fn write(&mut self, chunk: &[u8]) -> Result<(), SinkError> {
        self.sink
            .largest_write
            .fetch_max(chunk.len(), Ordering::SeqCst);
        self.sink
            .written
            .fetch_add(chunk.len() as u64, Ordering::SeqCst);
        if let Some(held) = self.sink.held.lock().unwrap().as_mut() {
            held.extend_from_slice(chunk);
        }
        self.inner.write(chunk)
    }
    fn commit(self: Box<Self>) -> Result<(), SinkError> {
        let r = self.inner.commit();
        if let Some(held) = self.sink.held.lock().unwrap().as_mut() {
            *held = Vec::new();
        }
        if r.is_ok() {
            self.sink.commits.fetch_add(1, Ordering::SeqCst);
        }
        r
    }
    fn abort(self: Box<Self>) {
        self.sink.aborts.fetch_add(1, Ordering::SeqCst);
        self.inner.abort();
    }
}

/// A deterministic body made on the fly, never held whole. At `hook_at` bytes it runs `hook` once before it
/// yields another byte.
struct Pattern {
    len: u64,
    pos: u64,
    seed: u64,
    hook_at: u64,
    hook: Option<Box<dyn FnOnce() + Send>>,
}

impl Pattern {
    fn new(len: u64, seed: u64) -> Pattern {
        Pattern {
            len,
            pos: 0,
            seed,
            hook_at: u64::MAX,
            hook: None,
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

fn sha_of_file(path: &Path) -> String {
    let mut f = std::fs::File::open(path).unwrap();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; STREAM_CHUNK];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    hex(&h.finalize())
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

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const WORKER: &str = "worker-a";

struct Env {
    pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
    audit: AuditLog,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
    sink: Arc<CountingSink>,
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
        let dir = scratch("melt-queue-payload");
        let pki = Pki::new(&dir);
        let sink = Arc::new(CountingSink {
            inner: FsPayloadSink::new(dir.join("sink")).unwrap(),
            begins: AtomicUsize::new(0),
            commits: AtomicUsize::new(0),
            aborts: AtomicUsize::new(0),
            largest_write: Arc::new(AtomicUsize::new(0)),
            written: Arc::new(AtomicU64::new(0)),
            held: Mutex::new(None),
        });
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        handler
            .set_payload_sink(Arc::new(SharedSink(Arc::clone(&sink))))
            .unwrap();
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
            sink,
            client,
        }
    }

    fn addr(&self) -> SocketAddr {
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

    /// Enqueue one task and claim it as the worker. Returns `(task_id, token)`.
    fn claimed(&self, key: &str) -> (String, String) {
        let id = self
            .queue
            .enqueue(&NewTask::new(
                AGENT,
                "make_doc",
                &json!({ "doc_id": key }),
                key,
            ))
            .unwrap()
            .id;
        let task = self.queue.claim(AGENT, WORKER, 60).unwrap().unwrap();
        assert_eq!(task.id, id);
        (id, task.token)
    }

    fn header(&self, task: &str, token: &str, length: u64, sha256: &str) -> Value {
        json!({
            "tenant": TENANT,
            "agent_type": AGENT,
            "worker_id": WORKER,
            "incarnation": "",
            "task_id": task,
            "token": token,
            "name": "document",
            "length": length,
            "sha256": sha256,
        })
    }

    fn send_with(client: &BlockingClient, header: &Value, body: &mut dyn Read) -> (u16, Value) {
        match client.call_streaming(
            OP_PAYLOAD,
            &TraceContext::new_root(),
            &encode_header(header),
            body,
        ) {
            Ok(r) => (
                r.status,
                serde_json::from_slice(&r.body).unwrap_or(Value::Null),
            ),
            Err(e) => (0, json!({ "error": "transport", "message": e.to_string() })),
        }
    }

    fn send(&self, header: &Value, body: &mut dyn Read) -> (u16, Value) {
        Env::send_with(&self.client, header, body)
    }

    fn key(&self, task: &str) -> PayloadKey {
        PayloadKey {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            task_id: task.into(),
            name: "document".into(),
        }
    }

    fn committed(&self, task: &str) -> bool {
        self.sink.inner.committed_path(&self.key(task)).exists()
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.sink.begins.load(Ordering::SeqCst),
            self.sink.commits.load(Ordering::SeqCst),
            self.sink.aborts.load(Ordering::SeqCst),
        )
    }

    fn staging_empty(&self) -> bool {
        dir_is_empty(&self.sink.inner.staging_dir())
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

fn resident_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Set only in the process that measures memory, to [`PROBE_STREAMS`] or [`PROBE_KEEPS`].
const MEMORY_PROBE: &str = "MELT_QUEUE_PAYLOAD_MEMORY_PROBE";
const PROBE_STREAMS: &str = "streams";
const PROBE_KEEPS: &str = "keeps";
const MEMORY_TEST: &str = "a_24_mib_payload_commits_exactly_its_bytes_in_bounded_memory";
/// The probe prints this after its last assertion, so a probe that ran no test cannot pass.
const PROBE_PASSED: &str = "payload memory probe passed";

/// Run [`MEMORY_TEST`] alone in a new process of this test binary. Returns whether it passed, and its output with
/// every line marked, so that no CI report counts the probe's own `test result:` line.
fn memory_probe(mode: &str) -> (bool, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([MEMORY_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(MEMORY_PROBE, mode)
        .output()
        .expect("the memory probe starts");
    let text = [out.stdout, out.stderr]
        .iter()
        .flat_map(|stream| {
            String::from_utf8_lossy(stream)
                .lines()
                .map(|line| format!("probe| {line}\n"))
                .collect::<Vec<_>>()
        })
        .collect();
    (out.status.success(), text)
}

#[test]
fn a_24_mib_payload_commits_exactly_its_bytes_in_bounded_memory() {
    if let Ok(mode) = std::env::var(MEMORY_PROBE) {
        return measure_a_24_mib_payload(&mode);
    }
    let (passed, output) = memory_probe(PROBE_STREAMS);
    assert!(
        passed && output.contains(PROBE_PASSED),
        "the memory probe failed:\n{output}"
    );
    for line in output.lines().filter(|l| l.contains(PROBE_PASSED)) {
        eprintln!("{line}");
    }
}

#[test]
fn defeat_run_a_sink_that_keeps_the_payload_fails_the_memory_bound() {
    let (passed, output) = memory_probe(PROBE_KEEPS);
    assert!(
        !passed && output.contains("KiB for a 24 MiB payload"),
        "with the whole payload kept in memory, the memory bound must fail:\n{output}"
    );
}

/// The body of [`MEMORY_TEST`]. It needs its process to itself.
fn measure_a_24_mib_payload(mode: &str) {
    let env = Env::new();
    match mode {
        PROBE_STREAMS => {}
        PROBE_KEEPS => *env.sink.held.lock().unwrap() = Some(Vec::new()),
        other => panic!("unknown {MEMORY_PROBE} value {other:?}"),
    }
    let (task, token) = env.claimed("big");
    let len = 24 * MIB;
    let sha = Pattern::sha256(len, 1);

    let before = resident_kib();
    assert!(before > 0, "VmRSS could not be read");
    let (stop, peak) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(before)),
    );
    let sampler = {
        let (stop, peak) = (Arc::clone(&stop), Arc::clone(&peak));
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                peak.fetch_max(resident_kib(), Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let (status, body) = env.send(
        &env.header(&task, &token, len, &sha),
        &mut Pattern::new(len, 1),
    );
    stop.store(true, Ordering::SeqCst);
    sampler.join().unwrap();

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["length"], json!(len));
    assert_eq!(body["sha256"], json!(sha));
    let path = env.sink.inner.committed_path(&env.key(&task));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    assert_eq!(sha_of_file(&path), sha);
    assert_eq!(env.counts(), (1, 1, 0));
    let largest = env.sink.largest_write.load(Ordering::SeqCst);
    assert!(
        largest <= 64 * 1024,
        "a sink write of {largest} bytes is over 64 KiB"
    );
    let growth = peak.load(Ordering::SeqCst).saturating_sub(before);
    assert!(
        growth < 8 * 1024,
        "resident memory grew {growth} KiB for a 24 MiB payload"
    );
    assert!(env.staging_empty());
    // The task row is untouched by the payload: it is still claimed, and complete stays the small call it was.
    env.queue.start(&task, &token).unwrap();
    env.queue.submitting(&task, &token).unwrap();
    env.queue.complete(&task, &token).unwrap();
    eprintln!("{PROBE_PASSED}: resident memory grew {growth} KiB");
}

#[test]
fn a_declared_length_over_the_bound_is_refused_before_any_body_byte_is_read() {
    let env = Env::new();
    env.handler.set_payload_limits(PayloadLimits {
        max_bytes: 4 * MIB,
        ..PayloadLimits::default()
    });
    let (task, token) = env.claimed("declared");
    let queries = env.handler.payload_claim_queries();
    let (status, body) = env.send(
        &env.header(&task, &token, 5 * MIB, &Pattern::sha256(5 * MIB, 2)),
        &mut Pattern::new(5 * MIB, 2),
    );
    assert_eq!(status, 413, "{body}");
    assert_eq!(error_code(&body), "payload_too_large");
    assert_eq!(env.counts(), (0, 0, 0), "begin is never called");
    assert_eq!(env.handler.payload_claim_queries(), queries);
    assert!(!env.committed(&task));
}

/// A client declares 1 MiB and sends 8 MiB. Returns why the API did not stop it at the bound, if it did not.
fn over_bound_case(env: &Env) -> Result<(), String> {
    env.handler.set_payload_limits(PayloadLimits {
        max_bytes: 4 * MIB,
        ..PayloadLimits::default()
    });
    let (task, token) = env.claimed("lying");
    let declared = MIB;
    let (status, body) = env.send(
        &env.header(&task, &token, declared, &Pattern::sha256(declared, 3)),
        &mut Pattern::new(8 * MIB, 3),
    );
    if status != 413 || error_code(&body) != "payload_too_large" {
        return Err(format!(
            "expected 413 payload_too_large, got {status} {body}"
        ));
    }
    let written = env.sink.written.load(Ordering::SeqCst);
    if written > declared {
        return Err(format!(
            "{written} bytes reached the sink past the {declared} declared"
        ));
    }
    let (begins, commits, aborts) = env.counts();
    if (begins, commits, aborts) != (1, 0, 1) {
        return Err(format!(
            "expected one begin and one abort, got {begins} begins, {commits} commits, {aborts} aborts"
        ));
    }
    if env.committed(&task) || !env.staging_empty() {
        return Err("bytes were left in the sink".into());
    }
    Ok(())
}

#[test]
fn a_client_that_sends_more_than_it_declared_is_stopped_at_the_bound() {
    let env = Env::new();
    over_bound_case(&env).unwrap();
}

#[test]
fn defeat_run_without_the_bound_check_the_over_bound_case_fails() {
    let env = Env::new();
    env.handler.set_payload_bound_check(false);
    let result = over_bound_case(&env);
    let err = result.expect_err("with the bound check off, the over-bound case must fail");
    // The body runs past the bound to its end and is refused only by the end-of-stream length check.
    assert!(err.contains("got 422"), "{err}");
    // The declared-length refusal also needs the switch.
    let (task, token) = env.claimed("declared-defeat");
    let (status, _) = env.send(
        &env.header(&task, &token, 5 * MIB, &Pattern::sha256(5 * MIB, 4)),
        &mut Pattern::new(5 * MIB, 4),
    );
    assert_ne!(status, 413);
}

#[test]
fn a_payload_for_a_task_the_worker_no_longer_holds_is_refused_with_invalid_token() {
    let env = Env::new();
    let len = 256 * 1024;
    let sha = Pattern::sha256(len, 5);
    let refused = |task: &str, token: &str, what: &str| {
        let (status, body) = env.send(
            &env.header(task, token, len, &sha),
            &mut Pattern::new(len, 5),
        );
        assert_eq!(status, 409, "{what}: {body}");
        assert_eq!(error_code(&body), "invalid_token", "{what}");
        assert!(!env.committed(task), "{what}: nothing is stored");
    };

    // A wrong token for a live claim.
    let (live, _) = env.claimed("wrong-token");
    refused(&live, "00000000-0000-4000-8000-000000000001", "wrong token");
    refused(&live, "not-a-uuid", "malformed token");

    // A token from an earlier attempt, after the sweep requeued the task and the worker claimed it again.
    let (swept, old_token) = env.claimed("swept");
    env.admin()
        .batch_execute(&format!(
            "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{swept}'::uuid"
        ))
        .unwrap();
    assert_eq!(env.queue.sweep(&env.audit).unwrap().requeued, 1);
    env.admin()
        .batch_execute(&format!(
            "update task_queue set run_after = now() where id = '{swept}'::uuid"
        ))
        .unwrap();
    let again = env.queue.claim(AGENT, WORKER, 60).unwrap().unwrap();
    assert_eq!(again.id, swept);
    assert_ne!(again.token, old_token);
    refused(&swept, &old_token, "earlier attempt's token");

    // A completed task.
    let (done, token) = env.claimed("completed");
    env.queue.start(&done, &token).unwrap();
    env.queue.submitting(&done, &token).unwrap();
    env.queue.complete(&done, &token).unwrap();
    refused(&done, &token, "completed task");

    assert_eq!(env.counts(), (0, 0, 0), "no upload was begun");
    assert!(env.staging_empty());
}

/// The claim lease expires after 512 KiB of a 4 MiB stream. Returns why the API did not abort it, if it did not.
fn mid_stream_expiry_case(env: &Env) -> Result<(), String> {
    let (task, token) = env.claimed("expiring");
    let len = 4 * MIB;
    let opts = opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    );
    let id = task.clone();
    let sink = Arc::clone(&env.sink);
    let mut body = Pattern::new(len, 6).with_hook(512 * 1024, move || {
        // QUIC flow control lets the client run ahead of the server. Expire the claim only once the server has
        // passed its open check and begun the upload, so the expiry lands mid-stream.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while sink.begins.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        Connection::connect(&opts)
            .unwrap()
            .batch_execute(&format!(
                "update task_queue set claim_expires_at = now() - interval '1 second' where id = '{id}'::uuid"
            ))
            .unwrap();
    });
    let (status, reply) = env.send(
        &env.header(&task, &token, len, &Pattern::sha256(len, 6)),
        &mut body,
    );
    if status != 409 || error_code(&reply) != "invalid_token" {
        return Err(format!("expected 409 invalid_token, got {status} {reply}"));
    }
    let (begins, commits, aborts) = env.counts();
    if (begins, commits, aborts) != (1, 0, 1) {
        return Err(format!(
            "expected one begin and one abort, got {begins} begins, {commits} commits, {aborts} aborts"
        ));
    }
    if env.committed(&task) || !env.staging_empty() {
        return Err("committed or staged bytes remain".into());
    }
    Ok(())
}

#[test]
fn a_claim_that_expires_mid_stream_aborts_the_upload() {
    let env = Env::new();
    mid_stream_expiry_case(&env).unwrap();
}

#[test]
fn defeat_run_without_the_claim_recheck_the_mid_stream_expiry_case_fails() {
    let env = Env::new();
    env.handler.set_payload_claim_recheck(false);
    let err = mid_stream_expiry_case(&env)
        .expect_err("with the re-check off, the mid-stream expiry case must fail");
    // The payload whose claim expired mid-stream is stored.
    assert!(err.contains("got 200"), "{err}");
}

#[test]
fn a_replay_after_commit_is_refused_and_the_stored_bytes_are_unchanged() {
    let env = Env::new();
    let (task, token) = env.claimed("replay");
    let len = 300 * 1024;
    let sha = Pattern::sha256(len, 7);
    let (status, body) = env.send(
        &env.header(&task, &token, len, &sha),
        &mut Pattern::new(len, 7),
    );
    assert_eq!(status, 200, "{body}");
    let path = env.sink.inner.committed_path(&env.key(&task));
    assert_eq!(sha_of_file(&path), sha);

    // The same task and token again, once with the same bytes and once with other bytes.
    for seed in [7, 8] {
        let other = Pattern::sha256(len, seed);
        let (status, body) = env.send(
            &env.header(&task, &token, len, &other),
            &mut Pattern::new(len, seed),
        );
        assert_eq!(status, 409, "{body}");
        assert_eq!(error_code(&body), "payload_already_committed");
    }
    assert_eq!(sha_of_file(&path), sha, "the stored bytes are unchanged");
    assert_eq!(env.counts(), (1, 1, 0));
}

#[test]
fn a_header_cannot_name_another_scope_so_a_caller_of_another_worker_tenant_or_agent_type_gets_no_claim(
) {
    let env = Env::new();
    let (task, token) = env.claimed("foreign");
    let len = 64 * 1024;
    let sha = Pattern::sha256(len, 9);
    for (name, binding) in [
        (
            "other-worker",
            WorkerBinding {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: "worker-b".into(),
                incarnation: String::new(),
            },
        ),
        (
            "other-tenant",
            WorkerBinding {
                tenant: "tenant_b".into(),
                agent_type: AGENT.into(),
                worker_id: "worker-c".into(),
                incarnation: String::new(),
            },
        ),
        (
            "other-type",
            WorkerBinding {
                tenant: TENANT.into(),
                agent_type: "reviewer".into(),
                worker_id: "worker-d".into(),
                incarnation: String::new(),
            },
        ),
    ] {
        let id = env.pki.issue(name);
        env.handler.enroll_worker(id.fingerprint(), binding);
        let client = BlockingClient::new(env.addr(), "localhost", &id, &env.pki.trust()).unwrap();
        // The header names worker A's scope, its task and its live token. The scope is not read: the call runs as
        // the certificate's worker, which holds no claim of the task.
        let (status, body) = Env::send_with(
            &client,
            &env.header(&task, &token, len, &sha),
            &mut Pattern::new(len, 9),
        );
        assert_eq!(status, 409, "{name}: {body}");
        assert_eq!(error_code(&body), "invalid_token", "{name}");
    }
    assert_eq!(env.counts(), (0, 0, 0));
    assert!(!env.committed(&task));
}

#[test]
fn a_length_or_hash_mismatch_at_end_of_stream_is_refused_and_aborts() {
    let env = Env::new();
    let len = 200 * 1024;
    let (short, token) = env.claimed("short");
    let (status, body) = env.send(
        &env.header(&short, &token, len, &Pattern::sha256(len, 10)),
        &mut Pattern::new(len - 1, 10),
    );
    assert_eq!(status, 422, "{body}");
    assert_eq!(error_code(&body), "payload_length_mismatch");
    assert_eq!(env.counts(), (1, 0, 1));
    assert!(!env.committed(&short));

    let (hash, token) = env.claimed("hash");
    let (status, body) = env.send(
        &env.header(&hash, &token, len, &Pattern::sha256(len, 11)),
        &mut Pattern::new(len, 12),
    );
    assert_eq!(status, 422, "{body}");
    assert_eq!(error_code(&body), "payload_length_mismatch");
    assert_eq!(env.counts(), (2, 0, 2));
    assert!(!env.committed(&hash));
    assert!(env.staging_empty());
}

#[test]
fn the_buffered_cap_still_applies_to_every_other_worker_operation() {
    let env = Env::new();
    let mut oversized = json!({
        "tenant": TENANT, "agent_type": AGENT, "worker_id": WORKER, "incarnation": "", "claim_secs": 30,
    })
    .to_string()
    .into_bytes();
    oversized.resize(DEFAULT_MAX_BODY + 1, b' ');
    let refused = env
        .client
        .call(OP_CLAIM, &TraceContext::new_root(), &oversized);
    assert!(
        refused.is_err(),
        "an ordinary call over the cap is refused, got {:?}",
        refused.map(|r| r.status)
    );
    let small = json!({
        "tenant": TENANT, "agent_type": AGENT, "worker_id": WORKER, "incarnation": "", "claim_secs": 30,
    });
    let ok = env
        .client
        .call_retrying(
            OP_CLAIM,
            &TraceContext::new_root(),
            small.to_string().as_bytes(),
        )
        .unwrap();
    assert_eq!(ok.status, 200);
    // worker.payload sent as an ordinary call still reaches the streamed handler, never the buffered one.
    let (task, token) = env.claimed("ordinary");
    let len = 1024;
    let mut body = encode_header(&env.header(&task, &token, len, &Pattern::sha256(len, 13)));
    let mut bytes = vec![0u8; len as usize];
    Pattern::new(len, 13).read_exact(&mut bytes).unwrap();
    body.extend_from_slice(&bytes);
    let r = env
        .client
        .call(OP_PAYLOAD, &TraceContext::new_root(), &body)
        .unwrap();
    assert_eq!(r.status, 200);
    assert!(env.committed(&task));
}

#[test]
fn an_api_server_without_a_sink_refuses_payloads() {
    let env = Env::new();
    let bare = WorkerApiHandler::new(Arc::clone(&env.queue));
    let worker = env.pki.issue("bare-worker");
    bare.enroll_worker(
        worker.fingerprint(),
        WorkerBinding {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            worker_id: WORKER.into(),
            incarnation: String::new(),
        },
    );
    let mut server = WorkerApiServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        &env.pki.issue("bare-server"),
        &env.pki.trust(),
        bare,
    )
    .unwrap();
    let client =
        BlockingClient::new(server.local_addr(), "localhost", &worker, &env.pki.trust()).unwrap();
    let (task, token) = env.claimed("no-sink");
    let (status, _) = Env::send_with(
        &client,
        &env.header(&task, &token, 10, &Pattern::sha256(10, 14)),
        &mut Pattern::new(10, 14),
    );
    assert_eq!(status, 501);
    server.shutdown();
}
