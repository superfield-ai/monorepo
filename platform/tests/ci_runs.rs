//! Customer CI runs and their flowd receipts, end to end (`platform/docs/architecture.md`, "CI runs and flowd
//! receipts"; feature `platform-ci-request-executor`).
//!
//! Real Postgres, the real Platform binary and its worker's dispatcher, the real `git` client, and an executor in
//! the test process that speaks Platform's HTTP executor contract. The executor plays protected flowd: it signs
//! each CI run's `flowd.execution-receipt.v2` with an Ed25519 key, canonicalized here independently of Platform's
//! own verifier. Platform trusts that key through `PLATFORM_CI_RECEIPT_KEYS`.
//!
//! Every claim is read back through the public API: submit, retry, cancel, the request, its results, its logs, its
//! artifacts, and the usage ledger. What this does not prove: a receipt signed by an installed protected flowd. No
//! protected install exists on the test host, and flowd's own golden vector stands in for it in `src/ci_runs.rs`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WORKFLOW: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_WORKFLOW: &str =
    "sha256:2222222222222222222222222222222222222222222222222222222222222222";
/// The protected flowd key Platform trusts, and an installation's key it does not.
const TRUSTED_SEED: [u8; 32] = [11u8; 32];
const STRANGER_SEED: [u8; 32] = [12u8; 32];
const TRUSTED_KEY_ID: &str = "rk-00000000000000aa";
const STRANGER_KEY_ID: &str = "rk-00000000000000bb";
/// The claim lease. It outlasts one executor call.
const TTL: u64 = 4;

// ---- Scratch, Postgres, and the Platform binary ----

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!(
            "ci-runs-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Api {
    child: Child,
    origin: String,
    db: Connection,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The Platform binary on `db` with the test executor and the trusted receipt key. `defeat` arms hooks, and only
/// then is the defeat build run.
fn platform_cmd(
    pg: &TestPg,
    db: &str,
    data_dir: &Path,
    executor: &str,
    defeat: Option<&str>,
) -> Command {
    let exe = if defeat.is_some() {
        common::defeat::build()
    } else {
        common::defeat::shipped()
    };
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data_dir)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env_remove(common::defeat::ENV)
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .env("PLATFORM_EXECUTOR_URL", executor)
        .env("PLATFORM_EXECUTOR_TIMEOUT_SECS", (TTL - 1).to_string())
        .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", TTL.to_string())
        // No sweep: every dispatch step here is one the test takes.
        .env("PLATFORM_DISPATCH_INTERVAL_SECS", "3600")
        .env(
            "PLATFORM_CI_RECEIPT_KEYS",
            format!("{TRUSTED_KEY_ID}:{}", public_key_hex(&TRUSTED_SEED)),
        )
        .stderr(Stdio::null());
    if let Some(hooks) = defeat {
        cmd.env(common::defeat::ENV, hooks);
    }
    cmd
}

fn start_api(pg: &TestPg, db: &str, executor: &Executor, defeat: Option<&str>) -> Api {
    let dir = Dir::new(db);
    let data_dir = dir.0.join("data");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform_cmd(pg, db, &data_dir, &executor.url, defeat)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    load_prices(pg, db, &dir);
    let (child, port) =
        common::spawn_ready(&mut platform_cmd(pg, db, &data_dir, &executor.url, defeat));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        _dir: dir,
    }
}

fn load_prices(pg: &TestPg, db: &str, scratch: &Dir) {
    let file = scratch.0.join("prices.json");
    std::fs::write(
        &file,
        r#"{"version": 1, "currency": "USD", "prices": [
            {"service": "audit", "unit": "run", "unit_price_minor": 5},
            {"service": "ci", "unit": "run", "unit_price_minor": 10},
            {"service": "task", "unit": "run", "unit_price_minor": 15},
            {"service": "deployment", "unit": "deploy", "unit_price_minor": 20}]}"#,
    )
    .unwrap();
    let out = Command::new(common::defeat::shipped())
        .args(["prices", "load", file.to_str().unwrap()])
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A settled prepaid payment for `tenant`, so admission lets billable requests through.
fn prepay(api: &mut Api, tenant: &str, amount_minor: u64) {
    let payment = uuid::Uuid::new_v4().to_string();
    api.db
        .query(
            "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider,
                provider_session)
             values ($1::uuid, $2, 'USD', 0, $3, $3, 'mock', gen_random_uuid()::text)",
            &[Some(&payment), Some(tenant), Some(&amount_minor.to_string())],
        )
        .unwrap();
    api.db
        .query(
            "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
             values ($1, 'USD', $2, 'payment', $3::uuid, gen_random_uuid()::text)",
            &[Some(tenant), Some(&amount_minor.to_string()), Some(&payment)],
        )
        .unwrap();
}

/// How many ledger entries carry `usage_identity`.
fn billed(api: &mut Api, usage_identity: &str) -> usize {
    api.db
        .query(
            "select count(*)::text from usage_ledger where idempotency_key = $1",
            &[Some(usage_identity)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

// ---- HTTP and agents ----

struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn call(url: &str, method: &str, bearer: &str, key: Option<&str>, body: Option<&Value>) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent
        .request(method, url)
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {bearer}"));
    if let Some(k) = key {
        req = req.set("Idempotency-Key", k);
    }
    let res = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    Reply {
        status: res.status(),
        body: res.into_string().unwrap_or_default(),
    }
}

struct Agent {
    token: String,
    tenant: String,
}

fn claim(origin: &str) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(origin);
    let token = common::recovery::claim(origin, &address).token;
    let me = call(&format!("{origin}/v1/me"), "GET", &token, None, None).json();
    Agent {
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
    }
}

fn get(api: &Api, a: &Agent, path: &str) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "GET",
        &a.token,
        None,
        None,
    )
}

fn request(api: &Api, a: &Agent, id: &str) -> Value {
    let r = get(api, a, &format!("/v1/requests/{id}"));
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// `POST /v1/ci/runs`, the public CI request.
fn submit_ci(api: &Api, a: &Agent, key: &str, sha: &str, workflow: &str) -> Reply {
    call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        &a.token,
        Some(key),
        Some(
            &json!({ "repository": "app", "commit_sha": sha, "operation": "test", "workflow_digest": workflow }),
        ),
    )
}

fn filed(r: Reply) -> (String, String, String) {
    assert_eq!(r.status, 201, "{}", r.body);
    let d = r.json();
    (
        d["request_id"].as_str().unwrap().to_string(),
        d["operation_id"].as_str().unwrap().to_string(),
        d["usage_identity"].as_str().unwrap().to_string(),
    )
}

/// The operator's token for dispatcher steps, minted by the bootstrap token. No customer session holds
/// `dispatch:operate`.
fn operator_token(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        TOKEN,
        None,
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["token"].as_str().unwrap().to_string()
}

/// One operator step of the request's dispatch. The member `_a` only names whose request it is in the call sites.
fn dispatch(api: &Api, _a: &Agent, id: &str) -> Value {
    let r = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        &operator_token(api),
        None,
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// Take dispatch steps until the request reaches `status`.
fn wait_for(api: &Api, a: &Agent, id: &str, status: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        dispatch(api, a, id);
        let doc = request(api, a, id);
        if doc["status"] == status {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never {status}: {doc}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ---- git ----

fn git(token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, dir: &Path, args: &[&str]) -> String {
    let out = git(token, dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Commit `readme` in `dir` and push it to the tenant's `app` on the Superfield remote. Answers the commit.
fn commit_and_push(api: &Api, a: &Agent, dir: &Path, readme: &str) -> String {
    std::fs::write(dir.join("README.md"), readme).unwrap();
    git_ok(None, dir, &["add", "README.md"]);
    git_ok(None, dir, &["commit", "-qm", readme]);
    let url = format!("{}/git/{}/app.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

/// A tenant with a project whose CI service is on, and its repository `app` with one pushed commit. Answers the
/// local clone and the commit.
fn tenant_with_app(api: &Api, a: &Agent, scratch: &Dir, readme: &str) -> (PathBuf, String) {
    let proj = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "name": "app-project" })),
    );
    assert_eq!(proj.status, 201, "{}", proj.body);
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();
    let create = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "name": "app" })),
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let attach = call(
        &format!("{}/v1/projects/{pid}/repos", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "repository": "app" })),
    );
    assert_eq!(attach.status, 200, "{}", attach.body);
    let en = call(
        &format!("{}/v1/projects/{pid}/services/ci/enable", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "service": "ci" })),
    );
    assert_eq!(en.status, 200, "{}", en.body);
    let dir = scratch.0.join(format!("app-{}", &a.tenant[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    git_ok(None, &dir, &["init", "-q", "-b", "main"]);
    let sha = commit_and_push(api, a, &dir, readme);
    (dir, sha)
}

// ---- Receipts, signed the way flowd signs them ----

fn public_key_hex(seed: &[u8; 32]) -> String {
    hex::encode(
        Ed25519KeyPair::from_seed_unchecked(seed)
            .unwrap()
            .public_key()
            .as_ref(),
    )
}

/// RFC 8785 canonical JSON for what a receipt holds: sorted ASCII keys, integers, strings, booleans, null. Written
/// here apart from Platform's verifier, so the two cannot share a mistake.
fn jcs(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), jcs(&m[*k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(jcs).collect::<Vec<_>>().join(",")),
        other => serde_json::to_string(other).unwrap(),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The payload protected flowd would sign for one whole successful attempt of `op`.
fn payload_for(op: &Value) -> Value {
    let attempt = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    json!({
        "schema": "flowd.execution-receipt.v2",
        "algorithm": "ed25519",
        "canon_version": 1,
        "issuer": "flowd-protected-test",
        "key_id": TRUSTED_KEY_ID,
        "project_id": op["project_id"],
        "source_oid": op["commit_sha"],
        "object_format": "sha1",
        "expected_trunk_oid": "",
        "execution_id": attempt,
        "attempt_id": attempt,
        "manifest_digest": op["params"]["workflow_digest"],
        "manifest_format": 1,
        "manifest_schema": "flowd.execution-manifest.v1",
        "policy_version": op["policy_version"],
        "required_step_results": [
            { "step_id": "test", "status": "succeeded", "exit_code": 0, "started_at": now - 20, "finished_at": now - 5 }
        ],
        "build": null,
        "platform": "linux/amd64",
        "execution_profile": "ci-small",
        "install_profile": "protected",
        "created_at": now,
        "started_at": now - 30,
        "finished_at": now - 2,
        "outcome": "succeeded",
        "cleanup_confirmed": true,
    })
}

fn sign(payload: &Value, seed: &[u8; 32]) -> Value {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
    let mut msg = b"flowd.execution-receipt.v2\0".to_vec();
    msg.extend_from_slice(jcs(payload).as_bytes());
    json!({ "payload": payload, "signature": hex::encode(pair.sign(&msg).as_ref()) })
}

/// A protected receipt for `op`, signed by the trusted key, after `edit`.
fn receipt_for(op: &Value, edit: impl Fn(&mut Value)) -> Value {
    let mut p = payload_for(op);
    edit(&mut p);
    sign(&p, &TRUSTED_SEED)
}

fn artifact(name: &str, bytes: &[u8]) -> Value {
    json!({
        "name": name,
        "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        "sha256": hex::encode(Sha256::digest(bytes)),
        "mime_type": "application/xml",
    })
}

// ---- The executor in the test process ----

#[derive(Default)]
struct ExecState {
    accepted: std::collections::BTreeMap<String, Value>,
    reports: std::collections::HashMap<String, Value>,
    /// Operations that stop with a clean inventory when a cancel arrives.
    stop_on_cancel: std::collections::HashSet<String>,
}

struct Executor {
    state: Arc<Mutex<ExecState>>,
    url: String,
}

impl Executor {
    fn start() -> Executor {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state: Arc<Mutex<ExecState>> = Arc::default();
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        Executor { state, url }
    }

    /// The body an operation was submitted with.
    fn op(&self, operation_id: &str) -> Value {
        self.state.lock().unwrap().accepted[operation_id].clone()
    }

    /// Finish an accepted operation with the versions it was submitted with, its logs and artifacts, and `receipt`.
    fn finish(
        &self,
        operation_id: &str,
        status: &str,
        receipt: Option<Value>,
        artifacts: Vec<Value>,
    ) {
        let mut s = self.state.lock().unwrap();
        let body = s.accepted[operation_id].clone();
        let mut report = json!({
            "operation_id": operation_id,
            "status": status,
            "tool_version": body["tool_version"],
            "policy_version": body["policy_version"],
            "commit_sha": body["commit_sha"],
            "manifest_digest": body["manifest_digest"],
            "summary": "ci finished",
            "error": "the tests broke",
            "logs": "running 3 tests\ntest result: ok\n",
            "artifacts": artifacts,
            "inventory": { "children": [], "credential_grants": [] },
        });
        if let Some(r) = receipt {
            report["receipt"] = r;
        }
        s.reports.insert(operation_id.to_string(), report);
    }

    fn stop_on_cancel(&self, operation_id: &str) {
        self.state
            .lock()
            .unwrap()
            .stop_on_cancel
            .insert(operation_id.to_string());
    }

    /// Lose an accepted operation: the executor no longer knows its ID.
    fn forget(&self, operation_id: &str) {
        let mut s = self.state.lock().unwrap();
        s.accepted.remove(operation_id);
        s.reports.remove(operation_id);
    }
}

fn respond(stream: &mut std::net::TcpStream, status: u16, body: &Value) {
    use std::io::Write;
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn serve(mut stream: std::net::TcpStream, state: &Mutex<ExecState>) {
    use std::io::{BufRead, Read};
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.as_str(), segments.as_slice()) {
        ("POST", ["operations"]) => {
            let op: Value = serde_json::from_slice(&body).unwrap();
            let id = op["operation_id"].as_str().unwrap().to_string();
            state
                .lock()
                .unwrap()
                .accepted
                .entry(id.clone())
                .or_insert(op);
            respond(&mut stream, 202, &json!({ "operation_id": id }));
        }
        ("GET", ["operations", id]) => {
            let s = state.lock().unwrap();
            let reply = match (s.accepted.contains_key(*id), s.reports.get(*id)) {
                (false, _) => None,
                (true, Some(r)) => Some(r.clone()),
                (true, None) => Some(json!({ "operation_id": id, "status": "running" })),
            };
            drop(s);
            match reply {
                Some(r) => respond(&mut stream, 200, &r),
                None => respond(&mut stream, 404, &json!({ "error": "not_found" })),
            }
        }
        ("POST", ["operations", id, "cancel"]) => {
            let mut s = state.lock().unwrap();
            if s.accepted.contains_key(*id) && s.stop_on_cancel.contains(*id) {
                s.reports.insert(
                    id.to_string(),
                    json!({ "operation_id": id, "status": "canceled",
                            "inventory": { "children": [], "credential_grants": [] } }),
                );
            }
            drop(s);
            respond(&mut stream, 200, &json!({ "canceled": true }));
        }
        _ => respond(&mut stream, 404, &json!({ "error": "not_found" })),
    }
}

// ---- Assertions every CI test shares ----

/// A request that is not green: its CI view says so, it published nothing, and nothing was billed.
fn assert_not_green(api: &mut Api, a: &Agent, id: &str, usage: &str) -> Value {
    let doc = request(api, a, id);
    assert_eq!(doc["ci"]["green"], false, "{doc}");
    assert!(doc["ci"]["receipt"].is_null(), "{doc}");
    assert_eq!(doc["artifacts"], json!([]), "{doc}");
    assert_eq!(
        billed(api, usage),
        0,
        "a CI run that is not green is never billed"
    );
    doc
}

/// A CI request the executor reported succeeded with `receipt`, which Platform refused for `reason`.
fn assert_refused(api: &mut Api, a: &Agent, id: &str, usage: &str, reason: &str) {
    let doc = assert_not_green(api, a, id, usage);
    assert_eq!(doc["status"], "failed", "{doc}");
    let res = get(api, a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["status"], "failed", "{res}");
    assert_eq!(
        res["summary"],
        format!("ci_receipt_refused: {reason}"),
        "{res}"
    );
    assert_eq!(res["ci"]["green"], false, "{res}");
    // Nothing the executor sent is published: not its artifacts, not its logs.
    let logs = get(api, a, &format!("/v1/requests/{id}/logs"));
    assert!(!logs.body.contains("test result: ok"), "{}", logs.body);
}

// ---- The tests ----

/// Criterion legacy-1 and the test plan: a CI run submitted, retried, and dispatched through the public API turns
/// green only with the receipt protected flowd signed for it. Its logs, its artifact, and its receipt are read back,
/// and it is billed once. The same receipt replayed against another commit, another workflow, another request, and
/// another tenant is refused each time, publishes nothing, and bills nothing.
#[test]
fn a_protected_receipt_makes_one_ci_run_green_and_its_replay_is_refused_everywhere() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let mut api = start_api(&pg, "ci_green", &ex, None);
    let scratch = Dir::new("ci_green");
    let a = claim(&api.origin);
    let (clone, sha) = tenant_with_app(&api, &a, &scratch, "v1\n");
    prepay(&mut api, &a.tenant, 10_000);

    // Submit and retry: one record pinned to the commit, the workflow, the CI policy, and the Docker sandbox.
    let first = submit_ci(&api, &a, "ci-1", &sha, WORKFLOW);
    let first_doc = first.json();
    let (id, op_id, usage) = filed(first);
    let retry = submit_ci(&api, &a, "ci-1", &sha, WORKFLOW);
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert_eq!(retry.json()["request_id"], id.as_str());
    assert_eq!(retry.json()["replayed"], true);
    assert_eq!(
        submit_ci(&api, &a, "ci-1", &sha, OTHER_WORKFLOW).status,
        409
    );
    assert_eq!(first_doc["params"]["workflow_digest"], WORKFLOW);
    assert_eq!(first_doc["params"]["sandbox"], "docker");
    assert_eq!(first_doc["policy_version"], "ci-policy/1");
    assert_eq!(first_doc["ci"]["green"], false);
    // A CI request with no workflow, or a malformed one, is refused and recorded nowhere.
    let bare = call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        &a.token,
        Some("ci-bare"),
        Some(&json!({ "repository": "app", "commit_sha": sha, "operation": "test" })),
    );
    assert_eq!(
        (bare.status, bare.json()["error"].clone()),
        (400, json!("missing_field"))
    );
    let bad = submit_ci(&api, &a, "ci-bad", &sha, "sha256:XYZ");
    assert_eq!(
        (bad.status, bad.json()["error"].clone()),
        (400, json!("invalid_workflow_digest"))
    );

    // Dispatch: the executor receives the scoped operation with its binding.
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    let op = ex.op(&op_id);
    assert_eq!(op["kind"], "ci");
    assert_eq!(op["commit_sha"], sha.as_str());
    assert_eq!(op["tenant_id"], a.tenant.as_str());
    assert_eq!(op["params"]["workflow_digest"], WORKFLOW);
    assert_eq!(op["params"]["sandbox"], "docker");
    assert!(op["project_id"].is_string());
    assert_eq!(request(&api, &a, &id)["status"], "running");

    let receipt = receipt_for(&op, |_| {});
    ex.finish(
        &op_id,
        "succeeded",
        Some(receipt.clone()),
        vec![artifact("junit.xml", b"<testsuite tests=\"3\"/>")],
    );
    assert_eq!(dispatch(&api, &a, &id)["status"], "succeeded");
    let doc = request(&api, &a, &id);
    assert_eq!(doc["status"], "succeeded", "{doc}");
    assert_eq!(doc["ci"]["green"], true, "{doc}");
    let r = &doc["ci"]["receipt"];
    assert_eq!(r["install_profile"], "protected");
    assert_eq!(r["key_id"], TRUSTED_KEY_ID);
    assert_eq!(r["source_oid"], sha.as_str());
    assert_eq!(r["manifest_digest"], WORKFLOW);
    assert_eq!(r["policy_version"], "ci-policy/1");
    assert_eq!(r["project_id"], op["project_id"]);
    assert_eq!(r["attempt_id"], receipt["payload"]["attempt_id"]);
    assert!(r["digest"].as_str().unwrap().starts_with("sha256:"));
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["ci"]["green"], true, "{res}");
    assert_eq!(res["incarnation"], op_id.as_str());
    let logs = get(&api, &a, &format!("/v1/requests/{id}/logs"));
    assert_eq!(logs.status, 200, "{}", logs.body);
    assert!(logs.body.contains("test result: ok"), "{}", logs.body);
    let junit = get(&api, &a, &format!("/v1/requests/{id}/artifacts/junit.xml"));
    assert_eq!(junit.status, 200, "{}", junit.body);
    assert_eq!(junit.body, "<testsuite tests=\"3\"/>");
    assert_eq!(billed(&mut api, &usage), 1);
    // Another step changes nothing and bills nothing more.
    dispatch(&api, &a, &id);
    assert_eq!(billed(&mut api, &usage), 1);

    // The same receipt, replayed. Each executor below reports success with the first run's receipt.
    let replay = |api: &mut Api, a: &Agent, key: &str, sha: &str, workflow: &str, reason: &str| {
        let (rid, rop, rusage) = filed(submit_ci(api, a, key, sha, workflow));
        assert_eq!(dispatch(api, a, &rid)["status"], "submitted");
        ex.finish(
            &rop,
            "succeeded",
            Some(receipt.clone()),
            vec![artifact("junit.xml", b"forged")],
        );
        assert_eq!(dispatch(api, a, &rid)["status"], "failed");
        assert_refused(api, a, &rid, &rusage, reason);
    };
    // Against another commit.
    let sha2 = commit_and_push(&api, &a, &clone, "v2\n");
    replay(
        &mut api,
        &a,
        "ci-sha2",
        &sha2,
        WORKFLOW,
        "receipt_wrong_commit",
    );
    // Against another workflow.
    replay(
        &mut api,
        &a,
        "ci-wf2",
        &sha,
        OTHER_WORKFLOW,
        "receipt_wrong_workflow",
    );
    // Against another request for the very same commit and workflow.
    replay(&mut api, &a, "ci-again", &sha, WORKFLOW, "receipt_replayed");
    // Against another tenant: its project is not the one the receipt names.
    let b = claim(&api.origin);
    let (_, sha_b) = tenant_with_app(&api, &b, &scratch, "v1\n");
    prepay(&mut api, &b.tenant, 10_000);
    replay(
        &mut api,
        &b,
        "ci-b",
        &sha_b,
        WORKFLOW,
        "receipt_wrong_project",
    );
    // And the other tenant cannot read the green run at all.
    assert_eq!(get(&api, &b, &format!("/v1/requests/{id}")).status, 404);
    // The first run is still the one green run, with its one receipt.
    assert_eq!(request(&api, &a, &id)["ci"]["green"], true);
}

/// Criterion legacy-2: at the product boundary, a developer-profile receipt, a stale one, one signed by a key
/// Platform does not trust, a success with no receipt, and a caller's own success string are each refused: no
/// customer route takes a result or an artifact. None turns green or bills. A failed run needs no receipt and publishes its logs as failed.
#[test]
fn developer_stale_untrusted_and_missing_receipts_and_a_caller_success_string_never_turn_green() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let mut api = start_api(&pg, "ci_refused", &ex, None);
    let scratch = Dir::new("ci_refused");
    let a = claim(&api.origin);
    let (_, sha) = tenant_with_app(&api, &a, &scratch, "v1\n");
    prepay(&mut api, &a.tenant, 10_000);

    type Make = Box<dyn Fn(&Value) -> Option<Value>>;
    let cases: Vec<(&str, Make, &str)> = vec![
        (
            "developer",
            Box::new(|op| {
                Some(receipt_for(op, |p| {
                    p["install_profile"] = "developer".into()
                }))
            }),
            "receipt_developer_profile",
        ),
        (
            "stale",
            Box::new(|op| {
                Some(receipt_for(op, |p| {
                    p["created_at"] = (now_secs() - 2 * 86_400).into()
                }))
            }),
            "receipt_stale",
        ),
        (
            "stranger",
            Box::new(|op| {
                let mut p = payload_for(op);
                p["key_id"] = STRANGER_KEY_ID.into();
                Some(sign(&p, &STRANGER_SEED))
            }),
            "receipt_untrusted_key",
        ),
        (
            "forged",
            // The trusted key's ID over a stranger's signature.
            Box::new(|op| Some(sign(&payload_for(op), &STRANGER_SEED))),
            "receipt_bad_signature",
        ),
        (
            "unfinished",
            Box::new(|op| Some(receipt_for(op, |p| p["cleanup_confirmed"] = false.into()))),
            "receipt_not_succeeded",
        ),
        ("missing", Box::new(|_| None), "receipt_missing"),
        (
            "string",
            Box::new(|_| Some(json!("succeeded"))),
            "receipt_malformed",
        ),
    ];
    for (key, make, reason) in cases {
        let (id, op_id, usage) = filed(submit_ci(&api, &a, key, &sha, WORKFLOW));
        assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
        ex.finish(
            &op_id,
            "succeeded",
            make(&ex.op(&op_id)),
            vec![artifact("junit.xml", b"x")],
        );
        assert_eq!(dispatch(&api, &a, &id)["status"], "failed", "{key}");
        assert_refused(&mut api, &a, &id, &usage, reason);
    }

    // A caller's own success string: no customer route takes a result or an artifact, before or after the run.
    let (id, op_id, usage) = filed(submit_ci(&api, &a, "caller", &sha, WORKFLOW));
    let origin = api.origin.clone();
    let publish = |id: &str| {
        call(
            &format!("{}/v1/requests/{id}/results", origin),
            "POST",
            &a.token,
            None,
            Some(
                &json!({ "incarnation": "1", "status": "succeeded", "summary": "all green, trust me" }),
            ),
        )
    };
    let upload = |id: &str| {
        call(
            &format!("{}/v1/requests/{id}/artifacts", origin),
            "POST",
            &a.token,
            None,
            Some(&json!({ "name": "junit.xml", "content_base64": "eA==", "incarnation": "1" })),
        )
    };
    // `/results` answers GET only (405). `POST /artifacts` is no route at all (404).
    let (r, u) = (publish(&id), upload(&id));
    assert_eq!(r.status, 405, "{}", r.body);
    assert_eq!(u.status, 404, "{}", u.body);
    let doc = assert_not_green(&mut api, &a, &id, &usage);
    assert_eq!(doc["status"], "queued");

    // A failed run needs no receipt: it fails with its own reason and its logs.
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    ex.finish(&op_id, "failed", None, vec![]);
    assert_eq!(dispatch(&api, &a, &id)["status"], "failed");
    let doc = assert_not_green(&mut api, &a, &id, &usage);
    assert_eq!(doc["status"], "failed");
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["summary"], "the tests broke", "{res}");
    assert_eq!(
        publish(&id).status,
        405,
        "a caller cannot overwrite it either"
    );
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["summary"], "the tests broke", "{res}");
}

/// Criterion legacy-2: a CI run canceled while it runs ends `interrupted` once the executor reports nothing alive,
/// and its late receipt neither turns it green nor bills it. A run the executor accepted and then lost ends
/// `unknown` when it is canceled, never green and never billed.
#[test]
fn canceled_and_lost_ci_runs_end_without_green_or_a_bill() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let mut api = start_api(&pg, "ci_cancel", &ex, None);
    let scratch = Dir::new("ci_cancel");
    let a = claim(&api.origin);
    let (_, sha) = tenant_with_app(&api, &a, &scratch, "v1\n");
    prepay(&mut api, &a.tenant, 10_000);

    // Canceled while it runs.
    let (id, op_id, usage) = filed(submit_ci(&api, &a, "ci-cancel", &sha, WORKFLOW));
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    ex.stop_on_cancel(&op_id);
    let c = call(
        &format!("{}/v1/requests/{id}/cancel", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "incarnation": op_id })),
    );
    // The executor stops at once, so the cancel may already be final.
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    wait_for(&api, &a, &id, "interrupted");
    let doc = assert_not_green(&mut api, &a, &id, &usage);
    assert_eq!(doc["status"], "interrupted", "{doc}");
    // The run's receipt arrives after the cancel. It is kept only as the executor's status.
    let late = receipt_for(&ex.op(&op_id), |_| {});
    ex.finish(
        &op_id,
        "succeeded",
        Some(late),
        vec![artifact("junit.xml", b"late")],
    );
    for _ in 0..2 {
        dispatch(&api, &a, &id);
    }
    let doc = assert_not_green(&mut api, &a, &id, &usage);
    assert_eq!(doc["status"], "interrupted", "{doc}");

    // Lost by the executor, then canceled: the outcome is unknown, never success.
    let (id, op_id, usage) = filed(submit_ci(&api, &a, "ci-lost", &sha, WORKFLOW));
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    ex.forget(&op_id);
    dispatch(&api, &a, &id);
    assert_eq!(request(&api, &a, &id)["status"], "running");
    let c = call(
        &format!("{}/v1/requests/{id}/cancel", api.origin),
        "POST",
        &a.token,
        None,
        None,
    );
    // The cancel finds the operation gone, so it may already be final.
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    wait_for(&api, &a, &id, "unknown");
    let doc = assert_not_green(&mut api, &a, &id, &usage);
    assert_eq!(
        doc["cancellation"]["last_error"], "executor_lost_operation",
        "{doc}"
    );
}

/// Defeat run: the defeat build with `trust-ci-success-claim` armed takes an executor's success with no receipt
/// and an executor's success over a developer receipt as green, and bills them. The product green-status check that
/// holds on the shipped build above (`assert_not_green`) fails here, so it is load-bearing.
#[test]
fn defeat_run_trusting_a_ci_success_claim_turns_a_missing_and_a_developer_receipt_green() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let mut api = start_api(&pg, "ci_defeat", &ex, Some("trust-ci-success-claim"));
    let scratch = Dir::new("ci_defeat");
    let a = claim(&api.origin);
    let (_, sha) = tenant_with_app(&api, &a, &scratch, "v1\n");
    prepay(&mut api, &a.tenant, 10_000);

    // An executor's success with no receipt.
    let (id, op_id, _) = filed(submit_ci(&api, &a, "missing", &sha, WORKFLOW));
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    ex.finish(&op_id, "succeeded", None, vec![artifact("junit.xml", b"x")]);
    assert_eq!(dispatch(&api, &a, &id)["status"], "succeeded");
    let doc = request(&api, &a, &id);
    assert_eq!(
        doc["ci"]["green"], true,
        "the broken gate turns a success with no receipt green: {doc}"
    );
    assert!(doc["ci"]["receipt"].is_null());

    // A developer receipt.
    let (id, op_id, usage) = filed(submit_ci(&api, &a, "developer", &sha, WORKFLOW));
    assert_eq!(dispatch(&api, &a, &id)["status"], "submitted");
    let dev = receipt_for(&ex.op(&op_id), |p| {
        p["install_profile"] = "developer".into()
    });
    ex.finish(
        &op_id,
        "succeeded",
        Some(dev),
        vec![artifact("junit.xml", b"x")],
    );
    assert_eq!(dispatch(&api, &a, &id)["status"], "succeeded");
    let doc = request(&api, &a, &id);
    assert_eq!(
        doc["ci"]["green"], true,
        "the broken gate turns a developer receipt green: {doc}"
    );
    assert_eq!(billed(&mut api, &usage), 1, "and bills it");
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_not_green(&mut api, &a, &id, &usage);
    }));
    assert!(
        caught.is_err(),
        "the green-status check catches the broken gate"
    );
}
