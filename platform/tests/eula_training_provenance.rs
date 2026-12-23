//! Integration tests for features `platform-eula-training-provenance` and `platform-dataset-admit-tenant-scope`.
//!
//! Test Plan:
//! - Accept configured versioned terms, create audit data, withdraw and rebuild a dataset;
//!   prove old and new data are excluded from later training while prior trained model records remain valid.
//! - Defeat run: Use a permanent finding boolean or stale consent snapshot at later-run admission and show
//!   withdrawn material enters the controlled dataset.
//! - Two tenants with audit results: tenant B's agent admitting, reading, or training on a dataset never sees
//!   tenant A's results (404), its own admission still admits its consented results, and withdrawal stays per
//!   tenant (`platform/docs/architecture.md`, "Datasets and models").
//! - Defeat run: arm `dataset-any-tenant` in the defeat build and show tenant B admits and reads tenant A's results.

mod common;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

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
            "eula-{tag}-{}-{}",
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
    data_dir: PathBuf,
    db_name: String,
    _dir: Dir,
}

impl Api {
    /// Stop the server and start `exe`, the shipped or the defeat build, on the same database and data directory
    /// with `hooks` in `PLATFORM_DEFEAT`. The shipped build ignores the setting.
    fn rearm(&mut self, pg: &TestPg, exe: &Path, hooks: &str) {
        let cmd = platform_cmd(exe, pg, &self.db_name, &self.data_dir);
        let port = common::defeat::respawn(&mut self.child, cmd, hooks);
        self.origin = format!("http://127.0.0.1:{port}");
    }
}

/// The Platform build `exe` on `db`, with its data in `data_dir`.
fn platform_cmd(exe: &Path, pg: &TestPg, db: &str, data_dir: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data_dir)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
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
        // Audit results come only from the dispatcher, so every server here dispatches to the test's executor.
        // The sweep waits an hour: the tests step it as the operator.
        .env("PLATFORM_EXECUTOR_URL", executor_url())
        .env("PLATFORM_EXECUTOR_TIMEOUT_SECS", "10")
        .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", "30")
        .env("PLATFORM_DISPATCH_INTERVAL_SECS", "3600")
        .stderr(Stdio::null());
    cmd
}

// ---- The executor in the test process ----

/// A fake executor shared by every server in this test process. It accepts each operation and reports it
/// succeeded at once, echoing the pinned versions, with no artifacts.
fn executor_url() -> &'static str {
    static URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    URL.get_or_init(|| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Value>>> =
            Default::default();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let accepted = accepted.clone();
                std::thread::spawn(move || exec_serve(stream, &accepted));
            }
        });
        url
    })
}

fn exec_respond(stream: &mut std::net::TcpStream, status: u16, body: &Value) {
    use std::io::Write;
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn exec_serve(
    mut stream: std::net::TcpStream,
    accepted: &std::sync::Mutex<std::collections::HashMap<String, Value>>,
) {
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
            accepted.lock().unwrap().entry(id.clone()).or_insert(op);
            exec_respond(&mut stream, 202, &json!({ "operation_id": id }));
        }
        ("GET", ["operations", id]) => {
            let op = accepted.lock().unwrap().get(*id).cloned();
            match op {
                Some(op) => exec_respond(
                    &mut stream,
                    200,
                    &json!({
                        "operation_id": id,
                        "status": "succeeded",
                        "tool_version": op["tool_version"],
                        "policy_version": op["policy_version"],
                        "commit_sha": op["commit_sha"],
                        "manifest_digest": op["manifest_digest"],
                        "summary": "audit finished",
                        "logs": "evaluated\n",
                        "artifacts": [],
                        "inventory": { "children": [], "credential_grants": [] },
                    }),
                ),
                None => exec_respond(&mut stream, 404, &json!({ "error": "not_found" })),
            }
        }
        ("POST", ["operations", id, "cancel"]) => exec_respond(
            &mut stream,
            200,
            &json!({ "canceled": true, "operation_id": id }),
        ),
        _ => exec_respond(&mut stream, 404, &json!({ "error": "not_found" })),
    }
}

/// Run an audit to its result the only way one gets a result: the operator steps the dispatcher, which submits
/// it to the executor and records the executor's report. No customer route publishes a result.
fn run_audit(api: &Api, request_id: &str) {
    let operator = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        &[],
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(operator.status, 201, "{}", operator.body);
    let operator = operator.json()["token"].as_str().unwrap().to_string();
    for _ in 0..20 {
        let step = call(
            &format!("{}/v1/requests/{request_id}/dispatch", api.origin),
            "POST",
            Some(&operator),
            None,
            &[],
            None,
        );
        assert_eq!(step.status, 200, "{}", step.body);
        if step.json()["status"] == "succeeded" {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("audit {request_id} never succeeded");
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let data_dir = dir.0.join("data");
    let platform = || platform_cmd(common::defeat::shipped(), pg, db, &data_dir);
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Requests here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(&mut Connection::connect(&opts(pg, db)).unwrap());
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        data_dir,
        db_name: db.to_string(),
        _dir: dir,
    }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn call(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    idempotency_key: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let mut req = match method {
        "GET" => agent.get(url),
        "POST" => agent.post(url),
        "PUT" => agent.put(url),
        _ => panic!("unsupported method {method}"),
    };
    if let Some(token) = bearer {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    if let Some(key) = idempotency_key {
        req = req.set("Idempotency-Key", key);
    }
    for (k, v) in extra_headers {
        req = req.set(k, v);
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
        body: res.into_string().unwrap(),
    }
}

#[allow(dead_code)]
struct Agent {
    token: String,
    agent_id: String,
    tenant: String,
}

fn claim(origin: &str) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(origin);
    let token = common::recovery::claim(origin, &address).token;
    let me = call(
        &format!("{origin}/v1/me"),
        "GET",
        Some(&token),
        None,
        &[],
        None,
    )
    .json();
    Agent {
        agent_id: me["agent_id"].as_str().unwrap().to_string(),
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
    }
}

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
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, dir: &Path, args: &[&str]) -> String {
    let out = git(token, dir, args);
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn local_repo(dir: &Path, readme: &str) -> String {
    git_ok(None, dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), readme).unwrap();
    git_ok(None, dir, &["add", "README.md"]);
    git_ok(None, dir, &["commit", "-qm", "first"]);
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

fn push(api: &Api, a: &Agent, dir: &Path, name: &str) {
    let url = format!("{}/git/{}/{name}.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
}

fn setup_repo_and_project(api: &Api, a: &Agent, scratch: &Dir) -> String {
    let proj = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "name": "eula-proj" })),
    );
    assert_eq!(proj.status, 201, "{}", proj.body);
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();

    let create = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "name": "eula-app" })),
    );
    assert_eq!(create.status, 201, "{}", create.body);

    let attach = call(
        &format!("{}/v1/projects/{pid}/repos", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "repository": "eula-app" })),
    );
    assert_eq!(attach.status, 200, "{}", attach.body);

    for s in ["audit", "ci", "task", "app"] {
        let en = call(
            &format!("{}/v1/projects/{pid}/services/{s}/enable", api.origin),
            "POST",
            Some(&a.token),
            None,
            &[],
            Some(&json!({ "service": s })),
        );
        assert_eq!(en.status, 200, "{}", en.body);
    }

    let dir = scratch.0.join("eula-app");
    std::fs::create_dir_all(&dir).unwrap();
    let sha = local_repo(&dir, "eula app content\n");
    push(api, a, &dir, "eula-app");
    sha
}

#[test]
fn eula_acceptance_withdrawal_and_dataset_provenance_lifecycle() {
    let pg = melt_runtime::testpg::start();
    let db = "eula_lifecycle";
    let mut api = start_api(&pg, db);
    let scratch = Dir::new("eula_lifecycle");
    let a = claim(&api.origin);

    // 1. Initial State: missing acceptance never implies permission
    let rights_init = call(
        &format!("{}/v1/eula/rights", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(rights_init.status, 200, "{}", rights_init.body);
    let r_init = rights_init.json();
    assert_eq!(r_init["tenant_id"], a.tenant.as_str());
    assert_eq!(r_init["accepted"], false);
    assert_eq!(r_init["withdrawn"], false);
    assert_eq!(
        r_init["effective_training_permission"], false,
        "missing acceptance must never imply permission"
    );

    // 2. Fetch configured terms
    let terms_reply = call(
        &format!("{}/v1/eula/terms", api.origin),
        "GET",
        None,
        None,
        &[],
        None,
    );
    assert_eq!(terms_reply.status, 200, "{}", terms_reply.body);
    let terms = terms_reply.json();
    let version = terms["version"].as_str().unwrap().to_string();
    assert!(!version.is_empty());
    assert!(terms["data_grants"].as_array().unwrap().len() >= 2);

    // Mismatched terms version is rejected
    let bad_accept = call(
        &format!("{}/v1/eula/accept", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "terms_version": "non-existent-version" })),
    );
    assert_eq!(bad_accept.status, 400, "{}", bad_accept.body);
    assert_eq!(bad_accept.json()["error"], "terms_version_mismatch");

    // 3. Durably accept versioned terms
    let accept_reply = call(
        &format!("{}/v1/eula/accept", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "terms_version": version })),
    );
    assert_eq!(accept_reply.status, 201, "{}", accept_reply.body);
    let acc = accept_reply.json();
    assert_eq!(acc["tenant_id"], a.tenant.as_str());
    assert_eq!(acc["effective_training_permission"], true);
    assert_eq!(acc["terms_version"], version.as_str());

    // Verify queryable effective rights state
    let rights_accepted = call(
        &format!("{}/v1/eula/rights", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(rights_accepted.status, 200, "{}", rights_accepted.body);
    let r_acc = rights_accepted.json();
    assert_eq!(r_acc["accepted"], true);
    assert_eq!(r_acc["withdrawn"], false);
    assert_eq!(r_acc["effective_training_permission"], true);

    // 4. Create Audit Data (Run 1)
    let sha = setup_repo_and_project(&api, &a, &scratch);
    let audit1 = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        Some("audit-eula-1"),
        &[],
        Some(&json!({ "repository": "eula-app", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(audit1.status, 201, "{}", audit1.body);
    let req1_id = audit1.json()["request_id"].as_str().unwrap().to_string();

    // The dispatcher records audit 1's result.
    run_audit(&api, &req1_id);

    // Retrieve results for audit 1 and verify consent lineage / rights provenance
    let res1 = call(
        &format!("{}/v1/requests/{req1_id}/results", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(res1.status, 200, "{}", res1.body);
    let r1_body = res1.json();
    let prov1 = &r1_body["rights_provenance"];
    assert_eq!(prov1["tenant_id"], a.tenant.as_str());
    assert_eq!(prov1["terms_version"], version.as_str());
    assert_eq!(prov1["recorded_training_permission"], true);
    assert_eq!(prov1["effective_training_permission"], true);
    assert_eq!(prov1["withdrawn"], false);
    assert_eq!(r1_body["consent_lineage"], *prov1);

    // 5. Admit Dataset 1 and Train Model 1
    let admit1 = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({
            "name": "dataset-run-1",
            "run_type": "training",
        })),
    );
    assert_eq!(admit1.status, 201, "{}", admit1.body);
    let ds1 = admit1.json();
    assert_eq!(ds1["admitted_count"], 1);
    assert_eq!(ds1["excluded_count"], 0);
    assert_eq!(ds1["defeat_mode"], false);
    let ds1_id = ds1["dataset_id"].as_str().unwrap().to_string();
    assert!(!ds1["manifest_sha256"].as_str().unwrap().is_empty());
    assert_eq!(ds1["consent_lineage"].as_array().unwrap().len(), 1);

    // Train model 1
    let train1 = call(
        &format!("{}/v1/models/train", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({
            "name": "blueprint-expert-m1",
            "dataset_id": ds1_id,
            "run_type": "training",
        })),
    );
    assert_eq!(train1.status, 201, "{}", train1.body);
    let m1 = train1.json();
    let m1_id = m1["model_id"].as_str().unwrap().to_string();
    assert_eq!(m1["status"], "valid");
    assert_eq!(m1["retired"], false);

    // Verify model 1 reads back
    let get_m1 = call(
        &format!("{}/v1/models/{m1_id}", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(get_m1.status, 200, "{}", get_m1.body);
    assert_eq!(get_m1.json()["status"], "valid");

    // 6. Authenticated Withdrawal
    let withdraw_reply = call(
        &format!("{}/v1/eula/withdraw", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "reason": "tenant_privacy_preference" })),
    );
    assert_eq!(withdraw_reply.status, 200, "{}", withdraw_reply.body);
    let w_body = withdraw_reply.json();
    assert_eq!(w_body["withdrawn"], true);
    assert_eq!(w_body["effective_training_permission"], false);

    // Verify queryable effective rights state after withdrawal
    let rights_withdrawn = call(
        &format!("{}/v1/eula/rights", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(rights_withdrawn.status, 200, "{}", rights_withdrawn.body);
    let r_w = rights_withdrawn.json();
    assert_eq!(r_w["withdrawn"], true);
    assert_eq!(r_w["effective_training_permission"], false);

    // Prior audit output now reflects dynamic live withdrawal while retaining recorded snapshot
    let res1_after_withdraw = call(
        &format!("{}/v1/requests/{req1_id}/results", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    )
    .json();
    assert_eq!(
        res1_after_withdraw["rights_provenance"]["recorded_training_permission"], true,
        "recorded snapshot is preserved"
    );
    assert_eq!(
        res1_after_withdraw["rights_provenance"]["effective_training_permission"], false,
        "effective permission is revoked"
    );
    assert_eq!(
        res1_after_withdraw["rights_provenance"]["withdrawn"], true,
        "live withdrawal state is queryable"
    );

    // Create Audit Data 2 while withdrawn
    let audit2 = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        Some("audit-eula-2"),
        &[],
        Some(&json!({ "repository": "eula-app", "commit_sha": sha, "profile": "strict" })),
    );
    assert_eq!(audit2.status, 201, "{}", audit2.body);
    let req2_id = audit2.json()["request_id"].as_str().unwrap().to_string();

    run_audit(&api, &req2_id);

    let res2 = call(
        &format!("{}/v1/requests/{req2_id}/results", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    )
    .json();
    assert_eq!(
        res2["rights_provenance"]["recorded_training_permission"], false,
        "newly collected data has recorded_training_permission = false"
    );

    // 7. Rebuild Dataset (Normal run): Exclude withdrawn data from every future dataset admission
    let admit_rebuild = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({
            "name": "dataset-run-2-rebuild",
            "run_type": "training",
        })),
    );
    assert_eq!(admit_rebuild.status, 201, "{}", admit_rebuild.body);
    let ds_rebuild = admit_rebuild.json();
    assert_eq!(
        ds_rebuild["admitted_count"], 0,
        "withdrawn data must be excluded from later training"
    );
    assert!(
        ds_rebuild["excluded_count"].as_i64().unwrap() >= 2,
        "both old data (run 1) and new data (run 2) must be excluded"
    );

    let excluded = ds_rebuild["excluded_items"].as_array().unwrap();
    let old_item_excluded = excluded
        .iter()
        .find(|x| x["item_id"] == format!("audit-output-{req1_id}"))
        .expect("old data collected during active consent must be excluded once withdrawn");
    assert_eq!(old_item_excluded["reason"], "consent_withdrawn");

    // CRITICAL: Preserve the owner decision that already trained models need not be retired or untrained!
    let m1_still_valid = call(
        &format!("{}/v1/models/{m1_id}", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_eq!(m1_still_valid.status, 200, "{}", m1_still_valid.body);
    let m1_doc = m1_still_valid.json();
    assert_eq!(
        m1_doc["status"], "valid",
        "prior trained model must remain valid after withdrawal"
    );
    assert_eq!(
        m1_doc["retired"], false,
        "prior trained model must not be retired or untrained"
    );

    // 8. Defeat Run:
    // Use a permanent finding boolean or stale consent snapshot at later-run admission
    // and show withdrawn material enters the controlled dataset.
    // The shipped build keeps withdrawn material out, even for a request that carries every old `x-defeat-*`
    // header and the old body fields, and with both hooks named in its settings.
    use common::defeat::{all_old_headers, build, shipped};
    api.rearm(&pg, shipped(), "stale-consent,use-permanent-boolean");
    let shipped_admit = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&a.token),
        None,
        &all_old_headers(),
        Some(&json!({
            "name": "dataset-run-shipped",
            "run_type": "training",
            "defeat_stale_consent": true,
            "defeat_use_permanent_boolean": true,
        })),
    );
    assert_eq!(shipped_admit.status, 201, "{}", shipped_admit.body);
    let ds_shipped = shipped_admit.json();
    assert_eq!(ds_shipped["defeat_mode"], false);
    assert_eq!(
        ds_shipped["admitted_count"], 0,
        "the shipped build admits no withdrawn material"
    );

    // The defeat build, with each hook armed alone.
    for hook in ["stale-consent", "use-permanent-boolean"] {
        api.rearm(&pg, build(), hook);
        let defeat_admit = call(
            &format!("{}/v1/datasets/admit", api.origin),
            "POST",
            Some(&a.token),
            None,
            &[],
            Some(&json!({
                "name": format!("dataset-run-defeat-{hook}"),
                "run_type": "training",
            })),
        );
        assert_eq!(defeat_admit.status, 201, "{}", defeat_admit.body);
        let ds_defeat = defeat_admit.json();
        assert_eq!(ds_defeat["defeat_mode"], true);
        assert!(
            ds_defeat["admitted_count"].as_i64().unwrap() >= 1,
            "defeat run using permanent finding boolean / stale snapshot must allow withdrawn material into the controlled dataset"
        );

        let admitted_defeat = ds_defeat["admitted_items"].as_array().unwrap();
        assert!(
            admitted_defeat
                .iter()
                .any(|x| x["item_id"] == format!("audit-output-{req1_id}")),
            "withdrawn material enters the controlled dataset in defeat run ({hook})"
        );
    }
    api.rearm(&pg, shipped(), "");

    // 9. sf CLI integration
    let state_file = scratch.0.join("sf_session.json");
    std::fs::write(
        &state_file,
        json!({
            "origin": api.origin,
            "token": a.token,
            "agent_id": a.agent_id,
            "expires_at": 9_999_999_999u64,
        })
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let sf_out = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(["eula", "--status"])
        .env("SF_STATE", &state_file)
        .output()
        .unwrap();
    assert!(
        sf_out.status.success(),
        "sf eula --status: {}",
        String::from_utf8_lossy(&sf_out.stderr)
    );
    let sf_json: Value = serde_json::from_slice(&sf_out.stdout).unwrap();
    assert_eq!(sf_json["tenant_id"], a.tenant.as_str());
    assert_eq!(sf_json["withdrawn"], true);
}

/// One tenant's agent with one audit result, recorded by the dispatcher, under an accepted EULA.
fn tenant_with_audit(api: &Api, tag: &str) -> (Agent, String) {
    let a = claim(&api.origin);
    let version = call(
        &format!("{}/v1/eula/terms", api.origin),
        "GET",
        None,
        None,
        &[],
        None,
    )
    .json()["version"]
        .as_str()
        .unwrap()
        .to_string();
    let accept = call(
        &format!("{}/v1/eula/accept", api.origin),
        "POST",
        Some(&a.token),
        None,
        &[],
        Some(&json!({ "terms_version": version })),
    );
    assert_eq!(accept.status, 201, "{}", accept.body);
    let scratch = Dir::new(tag);
    let sha = setup_repo_and_project(api, &a, &scratch);
    let audit = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        Some(&format!("audit-scope-{tag}")),
        &[],
        Some(&json!({ "repository": "eula-app", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(audit.status, 201, "{}", audit.body);
    let request_id = audit.json()["request_id"].as_str().unwrap().to_string();
    run_audit(api, &request_id);
    (a, request_id)
}

fn post(api: &Api, who: &Agent, path: &str, body: Value) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "POST",
        Some(&who.token),
        None,
        &[],
        Some(&body),
    )
}

fn get(api: &Api, who: &Agent, path: &str) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "GET",
        Some(&who.token),
        None,
        &[],
        None,
    )
}

/// The tenants named anywhere in an admission or dataset answer.
fn tenants_in(doc: &Value) -> Vec<String> {
    let mut out: Vec<String> = ["admitted_items", "excluded_items", "consent_lineage"]
        .iter()
        .flat_map(|k| doc[*k].as_array().cloned().unwrap_or_default())
        .map(|x| x["tenant_id"].as_str().unwrap_or("").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

#[test]
fn dataset_admission_reads_and_training_stay_in_the_callers_tenant() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "eula_tenant_scope");
    let (a, a_req) = tenant_with_audit(&api, "a");
    let (b, b_req) = tenant_with_audit(&api, "b");
    let a_item = format!("audit-output-{a_req}");
    let b_item = format!("audit-output-{b_req}");
    let nobody = uuid::Uuid::new_v4().to_string();

    // 1. Tenant B admits with no items: only B's own audit result is a candidate.
    let b_all = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-all", "run_type": "training" }),
    );
    assert_eq!(b_all.status, 201, "{}", b_all.body);
    let b_all = b_all.json();
    assert_eq!(b_all["tenant_id"], b.tenant.as_str());
    assert_eq!(b_all["admitted_count"], 1, "{b_all}");
    assert_eq!(b_all["excluded_count"], 0, "{b_all}");
    assert_eq!(b_all["admitted_items"][0]["item_id"], b_item.as_str());
    assert_eq!(tenants_in(&b_all), vec![b.tenant.clone()]);
    let text = b_all.to_string();
    assert!(
        !text.contains(&a.tenant) && !text.contains(&a_req),
        "tenant B's admission names nothing of tenant A: {text}"
    );

    // 2. An item naming tenant A is refused before any rights lookup, exactly like an item naming no tenant at
    //    all, alone or beside B's own item. B learns nothing of A's EULA state.
    let item = |tenant: &str| json!({ "item_id": "probe", "tenant_id": tenant });
    let foreign = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-a", "run_type": "training", "items": [item(&a.tenant)] }),
    );
    let missing = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-a", "run_type": "training", "items": [item(&nobody)] }),
    );
    let mixed = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-a", "run_type": "training",
                "items": [item(&b.tenant), item(&a.tenant.to_ascii_uppercase())] }),
    );
    for r in [&foreign, &missing, &mixed] {
        assert_eq!(r.status, 404, "{}", r.body);
        assert_eq!(r.body, foreign.body, "a refusal reveals nothing");
    }
    assert_eq!(foreign.json()["error"], "not_found");

    // The authorized path: B's items naming B are admitted on B's live grant.
    let own = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-own", "run_type": "training", "items": [item(&b.tenant)] }),
    );
    assert_eq!(own.status, 201, "{}", own.body);
    assert_eq!(own.json()["admitted_count"], 1, "{}", own.body);
    assert_eq!(
        own.json()["consent_lineage"][0]["verification"],
        "live_unwithdrawn_grant"
    );

    // 3. Tenant A's own dataset holds only A's result. B cannot read it, train on it, or read A's model; each
    //    answer is byte for byte the answer for an ID that does not exist.
    let a_ds = post(
        &api,
        &a,
        "/v1/datasets/admit",
        json!({ "name": "a-own", "run_type": "training" }),
    );
    assert_eq!(a_ds.status, 201, "{}", a_ds.body);
    let a_ds = a_ds.json();
    assert_eq!(tenants_in(&a_ds), vec![a.tenant.clone()]);
    assert_eq!(a_ds["admitted_items"][0]["item_id"], a_item.as_str());
    let a_ds_id = a_ds["dataset_id"].as_str().unwrap().to_string();

    let a_read = get(&api, &a, &format!("/v1/datasets/{a_ds_id}"));
    assert_eq!(a_read.status, 200, "{}", a_read.body);
    assert_eq!(a_read.json()["tenant_id"], a.tenant.as_str());
    let b_read = get(&api, &b, &format!("/v1/datasets/{a_ds_id}"));
    let b_read_missing = get(&api, &b, &format!("/v1/datasets/{nobody}"));
    assert_eq!(b_read.status, 404, "{}", b_read.body);
    assert_eq!(b_read.body, b_read_missing.body);
    assert_eq!(b_read.json()["error"], "dataset_not_found");

    let b_train = post(
        &api,
        &b,
        "/v1/models/train",
        json!({ "name": "b-on-a", "dataset_id": a_ds_id }),
    );
    let b_train_missing = post(
        &api,
        &b,
        "/v1/models/train",
        json!({ "name": "b-on-a", "dataset_id": nobody }),
    );
    assert_eq!(b_train.status, 404, "{}", b_train.body);
    assert_eq!(b_train.body, b_train_missing.body);

    let a_model = post(
        &api,
        &a,
        "/v1/models/train",
        json!({ "name": "a-model", "dataset_id": a_ds_id }),
    );
    assert_eq!(a_model.status, 201, "{}", a_model.body);
    let a_model_id = a_model.json()["model_id"].as_str().unwrap().to_string();
    assert_eq!(
        get(&api, &a, &format!("/v1/models/{a_model_id}")).status,
        200
    );
    let b_model = get(&api, &b, &format!("/v1/models/{a_model_id}"));
    let b_model_missing = get(&api, &b, &format!("/v1/models/{nobody}"));
    assert_eq!(b_model.status, 404, "{}", b_model.body);
    assert_eq!(b_model.body, b_model_missing.body);

    // 4. Provenance stays per tenant: A's withdrawal excludes A's result from A's next admission, leaves A's
    //    model valid, and changes nothing for B.
    let withdraw = post(
        &api,
        &a,
        "/v1/eula/withdraw",
        json!({ "reason": "scope-test" }),
    );
    assert_eq!(withdraw.status, 200, "{}", withdraw.body);
    let a_after = post(
        &api,
        &a,
        "/v1/datasets/admit",
        json!({ "name": "a-after", "run_type": "training" }),
    )
    .json();
    assert_eq!(a_after["admitted_count"], 0, "{a_after}");
    assert_eq!(a_after["excluded_items"][0]["item_id"], a_item.as_str());
    assert_eq!(a_after["excluded_items"][0]["reason"], "consent_withdrawn");
    assert_eq!(
        get(&api, &a, &format!("/v1/models/{a_model_id}")).json()["status"],
        "valid"
    );
    let b_after = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-after", "run_type": "training" }),
    )
    .json();
    assert_eq!(b_after["admitted_count"], 1, "{b_after}");
    assert_eq!(tenants_in(&b_after), vec![b.tenant.clone()]);

    // 5. Defeat run. The shipped build keeps the scope with the hook named in its settings and every old header.
    use common::defeat::{all_old_headers, build, shipped};
    api.rearm(&pg, shipped(), "dataset-any-tenant");
    let shipped_admit = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&b.token),
        None,
        &all_old_headers(),
        Some(&json!({ "name": "b-shipped", "run_type": "training" })),
    );
    assert_eq!(shipped_admit.status, 201, "{}", shipped_admit.body);
    assert_eq!(tenants_in(&shipped_admit.json()), vec![b.tenant.clone()]);
    assert_eq!(
        get(&api, &b, &format!("/v1/datasets/{a_ds_id}")).status,
        404
    );

    // The defeat build with the scope dropped: B admits A's result and reads A's dataset.
    api.rearm(&pg, build(), "dataset-any-tenant");
    let defeat_admit = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-defeat", "run_type": "training" }),
    );
    assert_eq!(defeat_admit.status, 201, "{}", defeat_admit.body);
    let defeat_doc = defeat_admit.json();
    assert!(
        tenants_in(&defeat_doc).contains(&a.tenant),
        "with the scope dropped, tenant B's admission reaches tenant A's results: {defeat_doc}"
    );
    let defeat_read = get(&api, &b, &format!("/v1/datasets/{a_ds_id}"));
    assert_eq!(
        defeat_read.status, 200,
        "with the scope dropped, tenant B reads tenant A's dataset: {}",
        defeat_read.body
    );
    let defeat_items = post(
        &api,
        &b,
        "/v1/datasets/admit",
        json!({ "name": "b-a", "run_type": "training", "items": [item(&a.tenant)] }),
    );
    assert_eq!(defeat_items.status, 201, "{}", defeat_items.body);
    api.rearm(&pg, shipped(), "");
    assert_eq!(
        get(&api, &b, &format!("/v1/datasets/{a_ds_id}")).status,
        404
    );

    // 6. A retired agent's session reaches no dataset or model, not even its own tenant's
    //    (`platform/docs/onboarding.md`, "What is retired"). The tenant lookup skips a retired agent, so the
    //    test retires A's agent the way a restoration does, by setting `retired_at`.
    api.db
        .query(
            "update agents set retired_at = now() where agent_id = $1::uuid",
            &[Some(a.agent_id.as_str())],
        )
        .unwrap();
    let retired = [
        post(
            &api,
            &a,
            "/v1/datasets/admit",
            json!({ "name": "a-retired", "run_type": "training" }),
        ),
        get(&api, &a, &format!("/v1/datasets/{a_ds_id}")),
        post(
            &api,
            &a,
            "/v1/models/train",
            json!({ "name": "a-retired", "dataset_id": a_ds_id }),
        ),
        get(&api, &a, &format!("/v1/models/{a_model_id}")),
    ];
    for r in &retired {
        assert!(
            (400..500).contains(&r.status),
            "a retired agent reaches nothing: {} {}",
            r.status,
            r.body
        );
        assert!(
            !r.body.contains(&a.tenant) && !r.body.contains(&a_ds_id),
            "{}",
            r.body
        );
    }
}
