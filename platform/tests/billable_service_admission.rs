//! Integration tests for feature `platform-billable-service-admission`.
//!
//! Acceptance Criteria:
//! 1. Integrate service enablement, caller grants, tenant quotas and existing 402 admission before expensive
//!    work for every executor; pin source, price/policy versions and logical usage identity.
//! 2. Post usage idempotently through the existing ledger under retries, cancellation and uncertain exits;
//!    preserve the decided rule that an admitted operation crossing its balance completes and later requests
//!    receive 402. Bound concurrent work through enforced quotas and report unpriced/unknown outcomes honestly.
//!
//! Test Plan:
//! - Run real prepaid/advance/exhausted-balance requests for each service kind, concurrent retries, lost
//!   completion and ledger redelivery; verify denial precedes provider side effects and each charge occurs once.
//! - Defeat run: Skip the payment gate or change usage identity on retry and show unpaid work or duplicate billing.
//!
//! Usage comes only from the dispatcher's completion (review finding PLAT-N-1, feature
//! `platform-remove-caller-as-executor-routes`): no customer route posts usage. These tests run a fake executor that
//! finishes every operation it holds, and the operator steps the dispatcher. The change-usage-identity defeat run
//! retired with the caller usage route, the hook's only gate.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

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
            "billable-{tag}-{}-{}",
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
    /// Keeps the fake executor's listener alive for the server's lifetime.
    _executor: FakeExecutor,
    child: Child,
    origin: String,
    db: Connection,
    db_name: String,
    extra_env: Vec<(String, String)>,
    _dir: Dir,
}

impl Api {
    /// Stop the server and start `exe`, the shipped or the defeat build, on the same database and data directory
    /// with `hooks` in `PLATFORM_DEFEAT`. The shipped build ignores the setting.
    fn rearm(&mut self, pg: &TestPg, exe: &Path, hooks: &str) {
        let extra: Vec<(&str, &str)> = self
            .extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let cmd = platform_cmd(exe, pg, &self.db_name, &self._dir.0, &extra);
        let port = common::defeat::respawn(&mut self.child, cmd, hooks);
        self.origin = format!("http://127.0.0.1:{port}");
    }
}

/// The Platform build `exe` on `db`, with its data under `dir`.
fn platform_cmd(
    exe: &Path,
    pg: &TestPg,
    db: &str,
    dir: &Path,
    extra_env: &[(&str, &str)],
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", dir.join("data"))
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
        .stderr(Stdio::null());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A fake executor: it holds every operation submitted to it and reports each one `succeeded` at once, echoing the
/// pinned versions, so a dispatcher step completes the request and the dispatcher records its usage.
struct FakeExecutor {
    url: String,
}

impl FakeExecutor {
    fn start() -> FakeExecutor {
        use std::collections::HashMap;
        use std::io::{BufRead, Read, Write};
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held: Arc<Mutex<HashMap<String, Value>>> = Arc::default();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let held = held.clone();
                std::thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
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
                    let (status, reply) = match (method.as_str(), segments.as_slice()) {
                        ("POST", ["operations"]) => {
                            let op: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let id = op["operation_id"].as_str().unwrap_or("").to_string();
                            held.lock().unwrap().entry(id.clone()).or_insert(op);
                            (202, json!({ "operation_id": id }))
                        }
                        ("GET", ["operations", id]) => match held.lock().unwrap().get(*id) {
                            Some(op) => (
                                200,
                                json!({
                                    "operation_id": id,
                                    "status": "succeeded",
                                    "tool_version": op["tool_version"],
                                    "policy_version": op["policy_version"],
                                    "commit_sha": op["commit_sha"],
                                    "manifest_digest": op["manifest_digest"],
                                    "summary": "finished",
                                    "logs": "ok\n",
                                    "artifacts": [],
                                    "inventory": { "children": [], "credential_grants": [] },
                                }),
                            ),
                            None => (404, json!({ "error": "not_found" })),
                        },
                        ("POST", ["operations", _, "cancel"]) => (200, json!({ "canceled": true })),
                        _ => (404, json!({ "error": "not_found" })),
                    };
                    let text = reply.to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            }
        });
        FakeExecutor { url }
    }
}

fn start_api(pg: &TestPg, db: &str, extra_env: &[(&str, &str)]) -> Api {
    let executor = FakeExecutor::start();
    let mut extra_env: Vec<(&str, &str)> = extra_env.to_vec();
    // The operator steps the dispatcher; the worker's own sweep stays out of the way.
    let executor_url = executor.url.clone();
    extra_env.push(("PLATFORM_EXECUTOR_URL", &executor_url));
    extra_env.push(("PLATFORM_DISPATCH_INTERVAL_SECS", "3600"));
    let extra_env = extra_env.as_slice();
    let dir = Dir::new("api");
    let platform = || platform_cmd(common::defeat::shipped(), pg, db, &dir.0, extra_env);
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        _executor: executor,
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        db_name: db.to_string(),
        extra_env: extra_env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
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
    let mut req = ureq::request(method, url).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(k) = idempotency_key {
        req = req.set("Idempotency-Key", k);
    }
    for (name, val) in extra_headers {
        req = req.set(name, val);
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

fn local_repo(dir: &Path, readme: &str) -> String {
    git_ok(None, dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), readme).unwrap();
    git_ok(None, dir, &["add", "README.md"]);
    git_ok(None, dir, &["commit", "-qm", "first"]);
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

fn load_prices(pg: &TestPg, db: &str, prices_json: &str) {
    let pfile = std::env::temp_dir().join(format!("prices-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&pfile, prices_json).unwrap();
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.args(["prices", "load", pfile.to_str().unwrap()])
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        );
    let out = cmd.output().unwrap();
    let _ = std::fs::remove_file(&pfile);
    assert!(
        out.status.success(),
        "prices load failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_repo_with_services(api: &Api, agent: &Agent, scratch: &Dir, repo_name: &str) -> String {
    let p_res = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": format!("proj-{}", repo_name) })),
    );
    assert_eq!(p_res.status, 201, "{}", p_res.body);
    let pid = p_res.json()["project_id"].as_str().unwrap().to_string();

    let r_res = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "name": repo_name })),
    );
    assert_eq!(r_res.status, 201, "{}", r_res.body);

    let att = call(
        &format!("{}/v1/projects/{pid}/repos", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        Some(&json!({ "repository": repo_name })),
    );
    assert_eq!(att.status, 200, "{}", att.body);

    for s in ["audit", "ci", "task", "app"] {
        let en = call(
            &format!("{}/v1/projects/{pid}/services/{s}/enable", api.origin),
            "POST",
            Some(&agent.token),
            None,
            &[],
            Some(&json!({ "service": s })),
        );
        assert_eq!(en.status, 200, "{}", en.body);
    }

    let local_dir = scratch.0.join(repo_name);
    std::fs::create_dir_all(&local_dir).unwrap();
    let sha = local_repo(&local_dir, "fn main() {}\n");
    let push_url = format!("{}/git/{}/{repo_name}.git", api.origin, agent.tenant);
    git_ok(
        Some(&agent.token),
        &local_dir,
        &["push", "-q", &push_url, "HEAD:refs/heads/main"],
    );
    sha
}

fn get_balance(db: &mut Connection, tenant: &str) -> i64 {
    let rows = db
        .query(
            "select coalesce((select sum(amount_minor) from balance_credits where tenant_id = $1), 0)
                  - coalesce((select sum(amount_minor) from usage_ledger where tenant_id = $1), 0)",
            &[Some(tenant)],
        )
        .unwrap()
        .rows;
    rows[0][0].as_deref().unwrap_or("0").parse::<i64>().unwrap()
}

/// The ledger rows under one usage identity, with their amounts.
fn ledger_amounts(db: &mut Connection, usage_identity: &str) -> Vec<i64> {
    db.query(
        "select amount_minor::text from usage_ledger where idempotency_key = $1",
        &[Some(usage_identity)],
    )
    .unwrap()
    .rows
    .iter()
    .map(|r| r[0].as_deref().unwrap().parse().unwrap())
    .collect()
}

/// The operator's dispatcher token: only the bootstrap token mints `dispatch:operate`, and no customer session
/// holds it.
fn dispatch_operator(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        &[],
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["token"].as_str().unwrap().to_string()
}

/// One operator step of the dispatcher for `id`. Answers the dispatch record.
fn step(api: &Api, id: &str) -> Value {
    let r = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        Some(&dispatch_operator(api)),
        None,
        &[],
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// Step the dispatcher until the fake executor's run of `id` is recorded `succeeded`. The dispatcher's completion
/// records the request's one usage event.
fn complete(api: &Api, id: &str) {
    for _ in 0..20 {
        if step(api, id)["status"] == "succeeded" {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    panic!("request {id} never succeeded: {}", step(api, id));
}

fn add_prepaid_credit(db: &mut Connection, tenant: &str, amount_minor: u64) {
    let payment_id = uuid::Uuid::new_v4().to_string();
    db.query(
        "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider, provider_session)
         values ($1::uuid, $2, 'USD', 0, $3, $3, 'mock', gen_random_uuid()::text)",
        &[Some(&payment_id), Some(tenant), Some(&amount_minor.to_string())],
    )
    .unwrap();
    db.query(
        "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
         values ($1, 'USD', $2, 'payment', $3::uuid, gen_random_uuid()::text)",
        &[Some(tenant), Some(&amount_minor.to_string()), Some(&payment_id)],
    )
    .unwrap();
}

fn add_advance(db: &mut Connection, tenant: &str, agent: &str, amount_minor: u64) {
    let decision_id = uuid::Uuid::new_v4().to_string();
    db.query(
        "insert into eligibility_decisions (decision_id, tenant_id, agent_id, version, score, threshold, eligible, signals)
         values ($1::uuid, $2, $3, 'sybil-v2', 4, 4, true, '{}')",
        &[Some(&decision_id), Some(tenant), Some(agent)],
    )
    .unwrap();
    db.query(
        "insert into advances (tenant_id, decision_id, currency, amount_minor, terms_version)
         values ($1, $2::uuid, 'USD', $3, 'advance-terms-v1')",
        &[
            Some(tenant),
            Some(&decision_id),
            Some(&amount_minor.to_string()),
        ],
    )
    .unwrap();
}

const DEFAULT_PRICES: &str = r#"{
    "version": 1,
    "currency": "USD",
    "prices": [
        {"service": "audit", "unit": "run", "unit_price_minor": 5},
        {"service": "ci", "unit": "run", "unit_price_minor": 10},
        {"service": "task", "unit": "run", "unit_price_minor": 15},
        {"service": "deployment", "unit": "deploy", "unit_price_minor": 20}
    ]
}"#;

/// Feature `platform-billing-fails-closed-with-reserved-admission`, criterion legacy-1: with no price version loaded,
/// each of audit, CI, task and deployment answers `503 service_not_priced`, naming its service and unit, the same
/// way, and writes no request, no dispatch, and no reservation. Even a funded tenant runs nothing unbilled.
#[test]
fn an_empty_price_catalog_refuses_every_service_kind() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_empty_catalog";
    let mut api = start_api(&pg, db, &[]);
    let scratch = Dir::new("empty_catalog");
    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "unpriced-box");
    add_prepaid_credit(&mut api.db, &agent.tenant, 10_000);

    let kinds = [
        (
            "/v1/audits",
            json!({ "repository": "unpriced-box", "commit_sha": sha, "profile": "default" }),
            "audit",
            "run",
        ),
        (
            "/v1/ci/runs",
            json!({ "repository": "unpriced-box", "commit_sha": sha, "operation": "test", "workflow_digest": format!("sha256:{}", "c".repeat(64)) }),
            "ci",
            "run",
        ),
        (
            "/v1/tasks",
            json!({ "repository": "unpriced-box", "commit_sha": sha, "operation": "build" }),
            "task",
            "run",
        ),
        (
            "/v1/deployments",
            json!({ "repository": "unpriced-box", "commit_sha": sha, "artifact_digest": "a".repeat(64) }),
            "deployment",
            "deploy",
        ),
    ];
    for (path, body, service, unit) in kinds {
        let r = call(
            &format!("{}{path}", api.origin),
            "POST",
            Some(&agent.token),
            Some(&format!("k-unpriced-{service}")),
            &[],
            Some(&body),
        );
        assert_eq!(r.status, 503, "{path}: {}", r.body);
        assert_eq!(
            r.json(),
            json!({ "error": "service_not_priced", "service": service, "unit": unit }),
            "{path}"
        );
    }
    for table in [
        "service_requests",
        "service_request_dispatches",
        "admission_reservations",
        "usage_ledger",
    ] {
        let n = api
            .db
            .query(&format!("select count(*)::text from {table}"), &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        assert_eq!(n, "0", "{table} holds nothing for an unpriced request");
    }
}

#[test]
fn real_prepaid_advance_and_exhausted_balance_for_all_service_kinds() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_admission_all_kinds";
    let mut api = start_api(&pg, db, &[]);
    load_prices(&pg, db, DEFAULT_PRICES);
    let scratch = Dir::new("kinds_test");

    // 1. Prepaid customer: all 4 service kinds admitted and charged once
    let prepaid_agent = claim(&api.origin);
    let sha_prep = setup_repo_with_services(&api, &prepaid_agent, &scratch, "prep-box");
    add_prepaid_credit(&mut api.db, &prepaid_agent.tenant, 100); // $1.00 prepaid

    // 1a. Audit
    let audit_res = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&prepaid_agent.token),
        Some("k-audit-1"),
        &[],
        Some(&json!({ "repository": "prep-box", "commit_sha": sha_prep, "profile": "default" })),
    );
    assert_eq!(audit_res.status, 201, "{}", audit_res.body);
    let audit_doc = audit_res.json();
    assert_eq!(audit_doc["status"], "queued");
    assert_eq!(audit_doc["price_version"], 1);
    assert!(audit_doc["usage_identity"].as_str().is_some());
    let audit_id = audit_doc["request_id"].as_str().unwrap();

    // 1b. CI
    let ci_res = call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        Some(&prepaid_agent.token),
        Some("k-ci-1"),
        &[],
        Some(
            &json!({ "repository": "prep-box", "commit_sha": sha_prep, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
    );
    assert_eq!(ci_res.status, 201, "{}", ci_res.body);
    let ci_doc = ci_res.json();
    let ci_id = ci_doc["request_id"].as_str().unwrap();

    // 1c. Task
    let task_res = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&prepaid_agent.token),
        Some("k-task-1"),
        &[],
        Some(&json!({ "repository": "prep-box", "commit_sha": sha_prep, "operation": "build" })),
    );
    assert_eq!(task_res.status, 201, "{}", task_res.body);
    let task_doc = task_res.json();
    let task_id = task_doc["request_id"].as_str().unwrap();

    // 1d. Deployment
    let deploy_res = call(
        &format!("{}/v1/deployments", api.origin),
        "POST",
        Some(&prepaid_agent.token),
        Some("k-deploy-1"),
        &[],
        Some(
            &json!({ "repository": "prep-box", "commit_sha": sha_prep, "artifact_digest": "a".repeat(64) }),
        ),
    );
    assert_eq!(deploy_res.status, 201, "{}", deploy_res.body);
    let deploy_doc = deploy_res.json();
    let deploy_id = deploy_doc["request_id"].as_str().unwrap();

    // The dispatcher completes each run and records its one usage event. A CI run is green only on a verified flowd
    // receipt (`ci_runs.rs`), which this fake executor does not sign, so the CI request is admitted here and billed
    // in `tests/ci_runs.rs`.
    let _ = ci_id;
    for (doc, id, expected_amount) in [
        (&audit_doc, audit_id, 5),
        (&task_doc, task_id, 15),
        (&deploy_doc, deploy_id, 20),
    ] {
        complete(&api, id);
        let identity = doc["usage_identity"].as_str().unwrap();
        assert_eq!(ledger_amounts(&mut api.db, identity), vec![expected_amount]);
    }

    // Verify balance: 100 - (5 + 15 + 20) = 60
    let bal = get_balance(&mut api.db, &prepaid_agent.tenant);
    assert_eq!(bal, 60);

    // 2. Advance customer: 0 prepaid balance, accepted advance admits requests
    let adv_agent = claim(&api.origin);
    let sha_adv = setup_repo_with_services(&api, &adv_agent, &scratch, "adv-box");
    add_advance(&mut api.db, &adv_agent.tenant, &adv_agent.agent_id, 1000); // $10.00 advance

    let adv_task = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&adv_agent.token),
        Some("k-adv-task-1"),
        &[],
        Some(&json!({ "repository": "adv-box", "commit_sha": sha_adv, "operation": "lint" })),
    );
    assert_eq!(adv_task.status, 201, "{}", adv_task.body);
    let adv_task_id = adv_task.json()["request_id"].as_str().unwrap().to_string();
    let adv_identity = adv_task.json()["usage_identity"]
        .as_str()
        .unwrap()
        .to_string();

    complete(&api, &adv_task_id);
    assert_eq!(ledger_amounts(&mut api.db, &adv_identity), vec![15]);

    // 3. Exhausted-balance customer: 0 prepaid balance and no advance
    let exh_agent = claim(&api.origin);
    let sha_exh = setup_repo_with_services(&api, &exh_agent, &scratch, "exh-box");

    // All 4 kinds answer 402 Payment Required
    for (endpoint, payload) in [
        (
            "/v1/audits",
            json!({ "repository": "exh-box", "commit_sha": sha_exh, "profile": "default" }),
        ),
        (
            "/v1/ci/runs",
            json!({ "repository": "exh-box", "commit_sha": sha_exh, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
        (
            "/v1/tasks",
            json!({ "repository": "exh-box", "commit_sha": sha_exh, "operation": "build" }),
        ),
        (
            "/v1/deployments",
            json!({ "repository": "exh-box", "commit_sha": sha_exh, "artifact_digest": "b".repeat(64) }),
        ),
    ] {
        let denied = call(
            &format!("{}{endpoint}", api.origin),
            "POST",
            Some(&exh_agent.token),
            Some("k-exh-1"),
            &[],
            Some(&payload),
        );
        assert_eq!(
            denied.status, 402,
            "expected 402 for {endpoint}: {}",
            denied.body
        );
        let doc = denied.json();
        assert_eq!(doc["error"], "payment_required");
        assert_eq!(doc["amount_owed"]["currency"], "USD");
        assert!(doc["billing_url"].as_str().unwrap().contains("/billing/"));
    }

    // Verify denial precedes provider side effects: 0 requests and 0 charges for exh_agent
    let req_count: i64 = api
        .db
        .query(
            "select count(*)::text from service_requests where tenant_id = $1::uuid",
            &[Some(&exh_agent.tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(req_count, 0, "no service requests recorded on denial");

    let usage_count: i64 = api
        .db
        .query(
            "select count(*)::text from usage_ledger where tenant_id = $1",
            &[Some(&exh_agent.tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(usage_count, 0, "no usage recorded on denial");
}

#[test]
fn operation_crossing_balance_completes_and_later_requests_get_402() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_crossing_balance";
    let mut api = start_api(&pg, db, &[]);
    load_prices(&pg, db, DEFAULT_PRICES);
    let scratch = Dir::new("crossing");

    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "cross-box");

    // Give tenant 6 minor units of prepaid balance
    add_prepaid_credit(&mut api.db, &agent.tenant, 6);

    // Request 1: a task costs 15 minor units. Admitted because balance > 0 (6 > 0).
    let r1 = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-cross-1"),
        &[],
        Some(&json!({ "repository": "cross-box", "commit_sha": sha, "operation": "test" })),
    );
    assert_eq!(r1.status, 201, "{}", r1.body);
    let r1_id = r1.json()["request_id"].as_str().unwrap().to_string();
    let r1_identity = r1.json()["usage_identity"].as_str().unwrap().to_string();

    // The run completes and the dispatcher records its usage (15 minor units), even though it takes the balance to
    // 6 - 15 = -9.
    complete(&api, &r1_id);
    assert_eq!(ledger_amounts(&mut api.db, &r1_identity), vec![15]);

    let bal = get_balance(&mut api.db, &agent.tenant);
    assert_eq!(bal, -9);
    // The overdraft bound in billing.md: past zero by less than the one admitted request's price (15).
    assert!(-bal < 15);

    // Later request from the same tenant: balance is negative (-9) and no advance.
    // Must receive 402 Payment Required with amount_owed = 9!
    let r2 = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-cross-2"),
        &[],
        Some(&json!({ "repository": "cross-box", "commit_sha": sha, "operation": "build" })),
    );
    assert_eq!(r2.status, 402, "{}", r2.body);
    let r2_json = r2.json();
    assert_eq!(r2_json["error"], "payment_required");
    assert_eq!(r2_json["amount_owed"]["minor"], 9);
    assert_eq!(r2_json["amount_owed"]["currency"], "USD");
}

/// Retries bill once. A retried submission answers the same record and usage identity, and the run's usage comes
/// only from the dispatcher's completion: one ledger row, which a repeated completion step does not add to.
#[test]
fn concurrent_retries_and_a_repeated_completion_bill_once() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_idempotent_usage";
    let mut api = start_api(&pg, db, &[]);
    load_prices(&pg, db, DEFAULT_PRICES);
    let scratch = Dir::new("idempotency");

    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "idem-box");
    add_prepaid_credit(&mut api.db, &agent.tenant, 500);

    // Concurrent/repeated submission with the same idempotency key
    let r_first = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&agent.token),
        Some("idem-key-1"),
        &[],
        Some(&json!({ "repository": "idem-box", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(r_first.status, 201, "{}", r_first.body);
    let req_id = r_first.json()["request_id"].as_str().unwrap().to_string();
    let usage_id = r_first.json()["usage_identity"]
        .as_str()
        .unwrap()
        .to_string();

    let r_retry = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&agent.token),
        Some("idem-key-1"),
        &[],
        Some(&json!({ "repository": "idem-box", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(r_retry.status, 200, "{}", r_retry.body);
    assert_eq!(r_retry.json()["replayed"], true);
    assert_eq!(r_retry.json()["request_id"], req_id);
    assert_eq!(r_retry.json()["usage_identity"], usage_id);

    // Exactly one service_request record stored
    let count: i64 = api.db
        .query(
            "select count(*)::text from service_requests where tenant_id = $1::uuid and idempotency_key = 'idem-key-1'",
            &[Some(&agent.tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(count, 1);

    // The dispatcher completes the run and records its usage once. Further steps, as after a lost reply, change
    // nothing: the record is terminal and the identity already holds its one event.
    complete(&api, &req_id);
    for _ in 0..2 {
        assert_eq!(step(&api, &req_id)["status"], "succeeded");
    }

    // Usage ledger has exactly one row for this usage identity
    let ledger_count: i64 = api
        .db
        .query(
            "select count(*)::text from usage_ledger where idempotency_key = $1",
            &[Some(&usage_id)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(ledger_count, 1, "exactly one charge recorded in ledger");
}

#[test]
fn concurrent_work_quota_bounds_and_cancellation_frees_capacity() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_concurrency_quota";
    // Set concurrent request limit to 2 for this test
    let mut api = start_api(&pg, db, &[("PLATFORM_TENANT_MAX_CONCURRENT_REQUESTS", "2")]);
    load_prices(&pg, db, DEFAULT_PRICES);
    let scratch = Dir::new("concurrency_quota");

    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "bound-box");
    add_prepaid_credit(&mut api.db, &agent.tenant, 1000);

    // Request 1: active = 1 -> 201
    let r1 = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-bound-1"),
        &[],
        Some(&json!({ "repository": "bound-box", "commit_sha": sha, "operation": "build" })),
    );
    assert_eq!(r1.status, 201, "{}", r1.body);
    let id1 = r1.json()["request_id"].as_str().unwrap().to_string();

    // Request 2: active = 2 -> 201
    let r2 = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-bound-2"),
        &[],
        Some(&json!({ "repository": "bound-box", "commit_sha": sha, "operation": "test" })),
    );
    assert_eq!(r2.status, 201, "{}", r2.body);

    // Request 3: active = 2 == limit -> 429 Quota Exceeded!
    let r3 = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-bound-3"),
        &[],
        Some(&json!({ "repository": "bound-box", "commit_sha": sha, "operation": "lint" })),
    );
    assert_eq!(r3.status, 429, "{}", r3.body);
    let r3_json = r3.json();
    assert_eq!(r3_json["error"], "quota_exceeded");
    assert_eq!(r3_json["limit"], "concurrent_requests");

    // Cancel Request 1 -> status becomes canceled, active drops to 1
    let cancel_res = call(
        &format!("{}/v1/requests/{id1}/cancel", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(cancel_res.status, 200, "{}", cancel_res.body);
    assert_eq!(cancel_res.json()["status"], "canceled");

    // Idempotent cancel test: canceling again returns 200 with status canceled
    let cancel_again = call(
        &format!("{}/v1/requests/{id1}/cancel", api.origin),
        "POST",
        Some(&agent.token),
        None,
        &[],
        None,
    );
    assert_eq!(cancel_again.status, 200, "{}", cancel_again.body);
    assert_eq!(cancel_again.json()["status"], "canceled");

    // Request 3 is now admitted!
    let r3_admitted = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-bound-3"),
        &[],
        Some(&json!({ "repository": "bound-box", "commit_sha": sha, "operation": "lint" })),
    );
    assert_eq!(r3_admitted.status, 201, "{}", r3_admitted.body);
}

#[test]
fn unpriced_service_reported_honestly_as_503() {
    let pg = melt_runtime::testpg::start();
    let db = "billable_unpriced";
    let api = start_api(&pg, db, &[]);
    // Price version without 'deployment' price
    let partial_prices = r#"{
        "version": 1,
        "currency": "USD",
        "prices": [
            {"service": "audit", "unit": "run", "unit_price_minor": 5}
        ]
    }"#;
    load_prices(&pg, db, partial_prices);
    let scratch = Dir::new("unpriced");

    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "unpriced-box");

    // Calling deployment when deployment is unpriced returns 503 service_not_priced
    let dep_res = call(
        &format!("{}/v1/deployments", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-unpriced-1"),
        &[],
        Some(
            &json!({ "repository": "unpriced-box", "commit_sha": sha, "artifact_digest": "c".repeat(64) }),
        ),
    );
    assert_eq!(dep_res.status, 503, "{}", dep_res.body);
    assert_eq!(dep_res.json()["error"], "service_not_priced");
    assert_eq!(dep_res.json()["service"], "deployment");
}

/// Defeat run for the payment gate. The shipped build refuses unpaid work, even for a request that carries every old
/// `x-defeat-*` header under a `PLATFORM_DEFEAT` setting that names the hook. The defeat build with the hook armed
/// admits the unpaid work. (The change-usage-identity run retired with the caller usage route, its only gate: usage
/// now comes only from the dispatcher, and the retry test above shows it bills once.)
#[test]
fn defeat_run_skip_payment_gate() {
    use common::defeat::{all_old_headers, build, shipped};
    let pg = melt_runtime::testpg::start();
    let db = "billable_defeat_runs";
    let mut api = start_api(&pg, db, &[]);
    load_prices(&pg, db, DEFAULT_PRICES);
    let scratch = Dir::new("defeat");

    let agent = claim(&api.origin);
    let sha = setup_repo_with_services(&api, &agent, &scratch, "defeat-box");
    let audit = json!({ "repository": "defeat-box", "commit_sha": sha, "profile": "default" });

    // Defeat 1: skip the payment gate on an exhausted balance.
    // The shipped build refuses it, with and without the old header, and with the hook named in its settings.
    api.rearm(&pg, shipped(), "skip-payment-gate");
    for headers in [vec![], all_old_headers()] {
        let denied = call(
            &format!("{}/v1/audits", api.origin),
            "POST",
            Some(&agent.token),
            Some("k-defeat-1"),
            &headers,
            Some(&audit),
        );
        assert_eq!(denied.status, 402, "{}", denied.body);
    }

    // The defeat build with the hook armed admits unpaid work.
    api.rearm(&pg, build(), "skip-payment-gate");
    let defeat_admitted = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&agent.token),
        Some("k-defeat-1"),
        &[],
        Some(&audit),
    );
    assert_eq!(
        defeat_admitted.status, 201,
        "skipping payment gate admitted unpaid work: {}",
        defeat_admitted.body
    );
}
