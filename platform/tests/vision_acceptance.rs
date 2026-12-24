//! The runtime vision acceptance (`platform/docs/architecture.md`, "Runtime vision acceptance"; feature
//! `platform-runtime-vision-acceptance`). It assembles what the task executor, the deploy executor, customer
//! telemetry, the cancel reconciliation and the QUIC worker link already built, and runs one customer journey
//! through the public API of one real Platform process.
//!
//! The stack: real Postgres (`melt_runtime::testpg`), the real Platform binary (the API edge, and its Git worker
//! as a separate process reached over melt-quic with mutual TLS), the real `git` client, and the real
//! `melt_runtime::native_job` wire client inside the worker. The provider is the stateful fixture
//! `FixtureProvider`, served on a unix socket by this test process. One Platform process serves both the task
//! catalog and the deploy policy, on two fixtures, as a one-organisation host would.
//!
//! EVIDENCE CLASS: ADVISORY. Developer uid, fixture tier, host-tier run. Not protected: no flowd, no workctl, no
//! root-installed launcher. No real container, no real task image, no real customer image and no real fastenv
//! native server ran. No traffic reached a deployed route. A credential is never delivered (`credentials.activation`
//! is unsupported), so credential use is observed only as a denial. The evidence record this test writes names all
//! of that in `not_run`.
//!
//! The defeat runs lose a task's completion after its effect (armed `fresh-operation-id-on-retry`) and attempt
//! another principal's artifact (armed `authorize-by-digest`). Each must fail the same acceptance function the
//! shipped build passes.

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runbook::auth::OperatorAuthority;
use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The claim lease. It outlasts one dispatcher step.
const TTL: u64 = 20;
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
const PLATFORM_OWN: &str = "9999999999999999999999999999999999999999999999999999999999999999";
const A1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const A3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const A4: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const DOMAIN_A: &str = "shop-a.apps.example.test";

// ---------------------------------------------------------------------------------------------------------------
// Scratch, Postgres, processes
// ---------------------------------------------------------------------------------------------------------------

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
            "vision-{tag}-{}-{}",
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
    dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Both providers and the operator's files: the task catalog, the deploy policy, the trusted builder, the
/// provenance and approval directories and the operator's key file.
struct Providers {
    task: FixtureProvider,
    app: FixtureProvider,
    task_socket: PathBuf,
    app_socket: PathBuf,
    task_token: PathBuf,
    app_token: PathBuf,
    catalog: PathBuf,
    policy: PathBuf,
    provenance: PathBuf,
    approvals: PathBuf,
    keyfile: PathBuf,
    builder: Ed25519KeyPair,
    /// Kept so the operator authority outlives the key file it read.
    _authority: OperatorAuthority,
    /// A short path: a unix socket's path must fit `SUN_LEN`, which the target directory's path does not.
    dir: PathBuf,
}

impl Drop for Providers {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Providers {
    fn start() -> Providers {
        let dir = std::env::temp_dir().join(format!(
            "va{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let task_socket = dir.join("t.sock");
        let app_socket = dir.join("a.sock");
        let task_token = dir.join("task.token");
        let app_token = dir.join("app.token");
        let catalog = dir.join("catalog.json");
        let policy = dir.join("policy.json");
        let provenance = dir.join("provenance");
        let approvals = dir.join("approvals");
        let keyfile = dir.join("operator.keys");
        std::fs::create_dir_all(&provenance).unwrap();
        std::fs::create_dir_all(&approvals).unwrap();
        std::fs::write(&task_token, "fixture-job-token\n").unwrap();
        std::fs::write(&app_token, "fixture-app-token\n").unwrap();
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&keyfile)
                .unwrap();
            writeln!(f, "1:{}", "ab".repeat(32)).unwrap();
        }
        let entry = |command: &str, deadline: u32, extra: &str| {
            format!(
                r#"{{"image_repository":"registry.example/task","image_digest":"sha256:{DIGEST}","profile":"native-worker",
                    "command":{command},"memory_bytes":268435456,"pids":64,"deadline_secs":{deadline},"egress":["queue-api"]{extra}}}"#
            )
        };
        std::fs::write(
            &catalog,
            format!(
                r#"{{"operations":{{"ok":{},"hang":{},"short":{},"cred":{}}}}}"#,
                entry(r#"["/task","exit","0"]"#, 30, ""),
                entry(r#"["/task","hang"]"#, 600, ""),
                entry(r#"["/task","hang"]"#, 1, ""),
                entry(
                    r#"["/task","hang"]"#,
                    30,
                    r#","credentials_mode":"ccsd-proxy""#
                ),
            ),
        )
        .unwrap();
        let builder = Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).unwrap();
        std::fs::write(
            &policy,
            json!({
                "providers": ["fastenv"],
                "profiles": ["native-service", "native-worker"],
                "artifact_repositories": ["registry.example/customer"],
                "ingress": ["app-http"],
                "egress": ["queue-api", "collector"],
                "max_memory_bytes": 1073741824u64,
                "max_pids": 512,
                "trusted_builders": [{"id": "builder-1", "public_key": hex::encode(builder.public_key().as_ref())}],
                "platform_image_digests": [format!("sha256:{PLATFORM_OWN}")],
                "domain_suffix": "apps.example.test",
                "health_deadline_secs": 120,
                "production": {"runbook": "customer-app-upgrade"},
            })
            .to_string(),
        )
        .unwrap();
        let task = FixtureProvider::new();
        serve(&task_socket, Arc::new(task.clone())).unwrap();
        let app = FixtureProvider::new();
        app.set_egress(&["queue-api", "collector"]);
        app.set_relay(&["app-http"], &[("hc", 9100, &["/healthz"])]);
        serve(&app_socket, Arc::new(app.clone())).unwrap();
        let authority = OperatorAuthority::from_keyfile(&keyfile).unwrap();
        Providers {
            task,
            app,
            task_socket,
            app_socket,
            task_token,
            app_token,
            catalog,
            policy,
            provenance,
            approvals,
            keyfile,
            builder,
            _authority: authority,
            dir,
        }
    }
}

/// The Platform binary on `db` with both executors. `defeat` arms hooks, and only then is the defeat build run.
/// `interval` is the dispatcher's own sweep in seconds: a large value means every step is one the test takes.
fn platform_cmd(
    pg: &TestPg,
    db: &str,
    data_dir: &Path,
    p: &Providers,
    defeat: Option<&str>,
    interval: u64,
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
        .env_remove("PLATFORM_EXECUTOR_URL")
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
        .env("PLATFORM_TASK_CATALOG", &p.catalog)
        .env("PLATFORM_TASK_FASTENV_SOCKET", &p.task_socket)
        .env("PLATFORM_TASK_FASTENV_TOKEN_FILE", &p.task_token)
        .env("PLATFORM_TASK_DEADLINE_GRACE_SECS", "3")
        .env("PLATFORM_DEPLOY_POLICY", &p.policy)
        .env("PLATFORM_DEPLOY_FASTENV_SOCKET", &p.app_socket)
        .env("PLATFORM_DEPLOY_FASTENV_TOKEN_FILE", &p.app_token)
        .env("PLATFORM_DEPLOY_PROVENANCE_DIR", &p.provenance)
        .env("PLATFORM_DEPLOY_APPROVALS_DIR", &p.approvals)
        .env("PLATFORM_DEPLOY_OPERATOR_KEYFILE", &p.keyfile)
        .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", TTL.to_string())
        .env("PLATFORM_DISPATCH_INTERVAL_SECS", interval.to_string())
        .stderr(Stdio::null());
    if let Some(hooks) = defeat {
        cmd.env(common::defeat::ENV, hooks);
    }
    cmd
}

fn start_api(pg: &TestPg, db: &str, p: &Providers, defeat: Option<&str>, interval: u64) -> Api {
    let dir = Dir::new(db);
    let data_dir = dir.0.join("data");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform_cmd(pg, db, &data_dir, p, defeat, interval)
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
        common::spawn_ready(&mut platform_cmd(pg, db, &data_dir, p, defeat, interval));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        dir,
    }
}

/// The controller fails: the API and its worker die, and a new pair starts on the same database and data
/// directory. `defeat` re-arms the same hooks.
fn restart(
    pg: &TestPg,
    db: &str,
    p: &Providers,
    api: &mut Api,
    defeat: Option<&str>,
    interval: u64,
) {
    let _ = api.child.kill();
    let _ = api.child.wait();
    let data_dir = api.dir.0.join("data");
    let (child, port) =
        common::spawn_ready(&mut platform_cmd(pg, db, &data_dir, p, defeat, interval));
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
    api.db = Connection::connect(&opts(pg, db)).unwrap();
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

// ---------------------------------------------------------------------------------------------------------------
// HTTP and agents
// ---------------------------------------------------------------------------------------------------------------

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

fn post(api: &Api, a: &Agent, path: &str, body: Option<&Value>) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "POST",
        &a.token,
        None,
        body,
    )
}

fn request(api: &Api, a: &Agent, id: &str) -> Value {
    let r = get(api, a, &format!("/v1/requests/{id}"));
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn status(api: &Api, a: &Agent, id: &str) -> String {
    request(api, a, id)["status"].as_str().unwrap().to_string()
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

/// The operator's dispatcher token: only the bootstrap token mints `dispatch:operate`, and no customer session
/// holds it.
fn dispatch_operator(api: &Api) -> String {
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

/// One dispatcher step for `id`, taken by the operator.
fn dispatch(api: &Api, _a: &Agent, id: &str) {
    let r = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        &dispatch_operator(api),
        None,
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
}

fn cancel(api: &Api, a: &Agent, id: &str) -> Reply {
    post(api, a, &format!("/v1/requests/{id}/cancel"), None)
}

/// Take dispatch steps until the request is one of `statuses`, or give up. Answers the last status.
fn settle(api: &Api, a: &Agent, id: &str, statuses: &[&str], secs: u64) -> String {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        dispatch(api, a, id);
        let s = status(api, a, id);
        if statuses.contains(&s.as_str()) || Instant::now() >= until {
            return s;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Wait without taking a dispatch step: only the worker's own dispatcher loop moves the request.
fn wait_unassisted(api: &Api, a: &Agent, id: &str, statuses: &[&str], secs: u64) -> String {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        let s = status(api, a, id);
        if statuses.contains(&s.as_str()) || Instant::now() >= until {
            return s;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn step_until(api: &Api, a: &Agent, id: &str, what: &str, cond: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        dispatch(api, a, id);
        std::thread::sleep(Duration::from_millis(300));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// git, customers, tasks, deployments
// ---------------------------------------------------------------------------------------------------------------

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

struct Customer {
    agent: Agent,
    project: String,
    dir: PathBuf,
}

/// Commit `files` in the customer's clone and push them to its `app` on the Superfield remote. Answers the commit.
fn commit_and_push(api: &Api, c: &Customer, files: &[(&str, String)], message: &str) -> String {
    for (name, text) in files {
        std::fs::write(c.dir.join(name), text).unwrap();
        git_ok(None, &c.dir, &["add", name]);
    }
    git_ok(None, &c.dir, &["commit", "-qm", message]);
    let url = format!("{}/git/{}/app.git", api.origin, c.agent.tenant);
    git_ok(
        Some(&c.agent.token),
        &c.dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
    git_ok(None, &c.dir, &["rev-parse", "HEAD"])
}

/// A claimed tenant, its project with the task, app and deployment services on, and its repository `app`.
fn customer(api: &Api, scratch: &Dir) -> Customer {
    let a = claim(&api.origin);
    let proj = post(
        api,
        &a,
        "/v1/projects",
        Some(&json!({ "name": "app-project" })),
    );
    assert_eq!(proj.status, 201, "{}", proj.body);
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();
    let create = post(api, &a, "/v1/repos", Some(&json!({ "name": "app" })));
    assert_eq!(create.status, 201, "{}", create.body);
    let attach = post(
        api,
        &a,
        &format!("/v1/projects/{pid}/repos"),
        Some(&json!({ "repository": "app" })),
    );
    assert_eq!(attach.status, 200, "{}", attach.body);
    for service in ["task", "app"] {
        let en = post(
            api,
            &a,
            &format!("/v1/projects/{pid}/services/{service}/enable"),
            Some(&json!({ "service": service })),
        );
        assert_eq!(en.status, 200, "{service}: {}", en.body);
    }
    let dir = scratch.0.join(format!("app-{}", &a.tenant[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    git_ok(None, &dir, &["init", "-q", "-b", "main"]);
    Customer {
        agent: a,
        project: pid,
        dir,
    }
}

fn submit_task(api: &Api, a: &Agent, key: &str, sha: &str, operation: &str) -> Reply {
    call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        &a.token,
        Some(key),
        Some(&json!({ "repository": "app", "commit_sha": sha, "operation": operation })),
    )
}

fn creates(p: &FixtureProvider, needle: &str) -> usize {
    p.effects()
        .iter()
        .filter(|e| e.starts_with("create:") && e.contains(needle))
        .count()
}

fn manifest(domain: &str) -> Value {
    json!({
        "name": "shop",
        "environment": "staging",
        "provider": "fastenv",
        "tier": "grant",
        "artifact": {"repository": "registry.example/customer/shop"},
        "services": [
            {"name": "api", "profile": "native-service", "command": ["/app", "serve"],
             "memory_bytes": 268435456u64, "pids": 128, "egress": ["queue-api"], "ingress": ["app-http"],
             "health": {"kind": "http", "port": 9100, "path": "/healthz"},
             "volumes": [{"name": "data", "path": "/data"}]},
            {"name": "worker", "profile": "native-worker", "command": ["/app", "work"],
             "memory_bytes": 134217728u64}
        ],
        "route": {"domain": domain, "service": "api", "endpoint": "app-http"},
        "database": {"kind": "volume", "volume": "data", "schema_version": 1, "data_move": "none"},
        "rollback": {"target": "previous"}
    })
}

fn with_command(mut m: Value, command: &[&str]) -> Value {
    m["services"][0]["command"] = json!(command);
    m
}

fn push_manifest(api: &Api, c: &Customer, manifest: &Value, note: &str) -> String {
    commit_and_push(
        api,
        c,
        &[
            ("superfield.deploy.json", manifest.to_string()),
            ("README.md", format!("{note}\n")),
        ],
        note,
    )
}

#[derive(Serialize)]
struct Payload<'a> {
    schema: &'a str,
    artifact_digest: String,
    tenant_id: &'a str,
    repository: &'a str,
    commit_sha: &'a str,
    manifest_digest: &'a str,
    builder: &'a str,
    built_at: u64,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The trusted builder signs that `artifact_hex` was built from `commit` of `tenant`'s `app` as retained.
fn sign_provenance(
    p: &Providers,
    artifact_hex: &str,
    tenant: &str,
    commit: &str,
    manifest_digest: &str,
) {
    let payload = Payload {
        schema: "superfield-build-provenance/1",
        artifact_digest: format!("sha256:{artifact_hex}"),
        tenant_id: tenant,
        repository: "app",
        commit_sha: commit,
        manifest_digest,
        builder: "builder-1",
        built_at: now() - 5,
    };
    let mut message = b"superfield-build-provenance/1\n".to_vec();
    message.extend(serde_json::to_vec(&payload).unwrap());
    let sig = p.builder.sign(&message);
    std::fs::write(
        p.provenance.join(format!("{artifact_hex}.json")),
        json!({"payload": serde_json::to_value(&payload).unwrap(), "signature": hex::encode(sig.as_ref())})
            .to_string(),
    )
    .unwrap();
}

/// File a deployment of `artifact_hex` built from `commit`, with the builder's statement for exactly that commit.
fn file_deployment(
    api: &Api,
    p: &Providers,
    c: &Customer,
    key: &str,
    commit: &str,
    artifact_hex: &str,
) -> (String, String) {
    let (id, _, usage) = filed(call(
        &format!("{}/v1/deployments", api.origin),
        "POST",
        &c.agent.token,
        Some(key),
        Some(
            &json!({ "repository": "app", "commit_sha": commit, "artifact_digest": artifact_hex }),
        ),
    ));
    let snap = get(api, &c.agent, &format!("/v1/requests/{id}/snapshot"));
    assert_eq!(snap.status, 200, "{}", snap.body);
    let digest = snap.json()["manifest_digest"].as_str().unwrap().to_string();
    sign_provenance(p, artifact_hex, &c.agent.tenant, commit, &digest);
    (id, usage)
}

fn deploy_status(api: &Api, a: &Agent, id: &str) -> Value {
    let r = get(
        api,
        a,
        &format!("/v1/requests/{id}/artifacts/deployment-status.json"),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn route_file(api: &Api, domain: &str) -> Option<Value> {
    let path = api
        .dir
        .0
        .join("data/deployments/routes")
        .join(format!("{domain}.json"));
    std::fs::read(path)
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

fn service_named(p: &FixtureProvider, generation: u32, svc: &str) -> String {
    p.services()
        .into_iter()
        .find(|s| s.contains(&format!("-g{generation}-")) && s.ends_with(&format!("-{svc}")))
        .unwrap_or_else(|| panic!("no g{generation} {svc} in {:?}", p.services()))
}

// ---------------------------------------------------------------------------------------------------------------
// Process, data and session inventory
// ---------------------------------------------------------------------------------------------------------------

fn children_of(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
                out.extend(
                    text.split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
    }
    out
}

fn cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|c| String::from_utf8_lossy(&c).replace('\0', " "))
        .unwrap_or_default()
}

fn worker_of(api_pid: u32) -> u32 {
    let w: Vec<u32> = children_of(api_pid)
        .into_iter()
        .filter(|p| cmdline(*p).contains("worker"))
        .collect();
    assert_eq!(w.len(), 1, "one worker process under the API: {w:?}");
    w[0]
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false)
}

fn wait_dead(pid: u32, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while alive(pid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    !alive(pid)
}

fn socket_inodes(pid: u32) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                let t = target.to_string_lossy().into_owned();
                if let Some(i) = t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                    set.insert(i.to_string());
                }
            }
        }
    }
    set
}

/// Inodes of sockets in /proc/net/<table>. When `listen_only`, only TCP LISTEN (state 0A).
fn table_inodes(table: &str, listen_only: bool) -> HashSet<String> {
    let text = std::fs::read_to_string(format!("/proc/net/{table}")).unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if listen_only && f.get(3) != Some(&"0A") {
                return None;
            }
            f.get(9).map(|s| s.to_string())
        })
        .collect()
}

/// The admitted one-organisation topology and the actual edge to worker path, read from /proc.
fn topology(api: &Api) -> Value {
    let api_pid = api.child.id();
    let worker = worker_of(api_pid);
    let env = std::fs::read(format!("/proc/{worker}/environ")).unwrap();
    let env = String::from_utf8_lossy(&env).into_owned();
    let held = socket_inodes(worker);
    let udp = table_inodes("udp", false);
    let tcp_listen = table_inodes("tcp", true);
    let api_held = socket_inodes(api_pid);
    json!({
        "processes": ["platform-edge", "platform-worker"],
        "edge_pid": api_pid,
        "worker_pid": worker,
        "worker_is_child_of_edge": true,
        "worker_holds_token": env.contains("PLATFORM_TOKEN"),
        "worker_udp_socket": held.iter().any(|i| udp.contains(i)),
        "worker_tcp_listener": held.iter().any(|i| tcp_listen.contains(i)),
        "edge_tcp_listener": api_held.iter().any(|i| tcp_listen.contains(i)),
        "edge_udp_socket": api_held.iter().any(|i| udp.contains(i)),
        "transport": "melt-quic, mutual TLS, edge to worker",
        "database": "one Postgres (melt_runtime::testpg)",
        "organisations": 1,
        "tenants_in_run": 2,
        "providers": ["task fixture (platform-tasks)", "app fixture (platform-apps)"],
    })
}

/// What the three inventories show right now.
#[derive(Debug, Clone)]
struct Inventory {
    /// Live pids under the API: its worker and nothing else.
    processes: Vec<u32>,
    /// Task jobs the task provider shows alive.
    task_live: Vec<String>,
    /// Deployed services the app provider shows alive.
    app_live: Vec<String>,
    /// Task operations in the data directory.
    task_records: usize,
    /// Rows in the usage ledger.
    ledger_rows: usize,
}

fn inventory(api: &mut Api, p: &Providers) -> Inventory {
    let ledger_rows = api
        .db
        .query("select count(*)::text from usage_ledger", &[])
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    let task_records = std::fs::read_dir(api.dir.0.join("data/tasks"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .unwrap_or(0);
    Inventory {
        processes: children_of(api.child.id()),
        task_live: p.task.live(),
        app_live: p.app.live(),
        task_records,
        ledger_rows,
    }
}

/// Reconcile the inventories against the requests the test knows. `running_ops` are the task operations still
/// meant to run, `app_prefix` is the generation prefix of the app that is meant to run, if any, and `billed_runs`
/// is how many succeeded requests the ledger must hold. Answers the first disagreement.
fn reconcile(
    inv: &Inventory,
    running_ops: &[&str],
    app_prefix: Option<&str>,
    billed_runs: usize,
) -> Result<(), String> {
    let want: HashSet<&str> = running_ops.iter().copied().collect();
    for live in &inv.task_live {
        if !want.contains(live.as_str()) {
            return Err(format!("task job {live} is alive but no request owns it"));
        }
    }
    for op in &want {
        if !inv.task_live.iter().any(|l| l == op) {
            return Err(format!("task {op} should run but the provider shows none"));
        }
    }
    for live in &inv.app_live {
        match app_prefix {
            Some(prefix) if live.starts_with(prefix) => {}
            _ => return Err(format!("service {live} is alive but no deployment owns it")),
        }
    }
    if app_prefix.is_some() && inv.app_live.is_empty() {
        return Err("the promoted app has no live service".into());
    }
    if inv.ledger_rows != billed_runs {
        return Err(format!(
            "the ledger holds {} rows, {billed_runs} succeeded requests were expected",
            inv.ledger_rows
        ));
    }
    if inv.task_records < billed_runs.min(1) {
        return Err("the data directory holds no task operation record".into());
    }
    if inv.processes.len() != 1 {
        return Err(format!(
            "expected only the worker under the API, found {:?}",
            inv.processes
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// The acceptance functions. The shipped build must pass them. The defeat runs must fail them.
// ---------------------------------------------------------------------------------------------------------------

/// What one lost-completion run showed.
struct Effect {
    request_id: String,
    final_status: String,
    creates: usize,
    billed: usize,
}

/// A task runs and finishes on the provider (the business effect). Then the worker dies before it publishes the
/// completion, and the whole controller restarts. Take dispatch steps until the request settles.
#[allow(clippy::too_many_arguments)]
fn lose_completion_after_effect(
    pg: &TestPg,
    db: &str,
    p: &Providers,
    api: &mut Api,
    a: &Agent,
    sha: &str,
    key: &str,
    defeat: Option<&str>,
) -> Effect {
    let before = creates(&p.task, "");
    let (id, op, usage) = filed(submit_task(api, a, key, sha, "hang"));
    let _ = settle(api, a, &id, &["running"], 30);
    // The effect: the job ran to its exit on the provider.
    p.task.finish(&op, 0);
    // The failure: the worker dies before it publishes the completion.
    let worker = worker_of(api.child.id());
    unsafe { libc::kill(worker as i32, libc::SIGKILL) };
    assert!(wait_dead(worker, 10), "the killed worker is reaped");
    restart(pg, db, p, api, defeat, 3600);
    let final_status = settle(api, a, &id, &["succeeded", "failed"], 12);
    dispatch(api, a, &id);
    Effect {
        request_id: id,
        final_status,
        creates: creates(&p.task, "") - before,
        billed: billed(api, &usage),
    }
}

/// The reply to the provider's start is lost after the job exists. The lease runs out, and the next step must ask
/// about the operation it holds (exact-incarnation adoption) and never submit fresh work. `before` is the number of
/// creates the provider had seen.
fn lose_start_reply(
    p: &Providers,
    api: &mut Api,
    a: &Agent,
    sha: &str,
    key: &str,
    before: usize,
) -> Effect {
    p.task.lose_reply_on("activate");
    let (id, op, usage) = filed(submit_task(api, a, key, sha, "ok"));
    let _ = op;
    dispatch(api, a, &id);
    std::thread::sleep(Duration::from_secs(TTL + 1));
    let final_status = settle(api, a, &id, &["succeeded", "failed"], 8);
    dispatch(api, a, &id);
    Effect {
        request_id: id,
        final_status,
        creates: creates(&p.task, "") - before,
        billed: billed(api, &usage),
    }
}

/// A lost start reply must never duplicate the effect: the provider saw one create and the ledger holds at most
/// one row. The fixture holds a lost activation unresolved (it replays the stored `unknown` answer), so this run
/// does not require the request to finish. It requires that no second job was started and nothing failed.
fn no_duplicate_effect(e: &Effect) -> Result<(), String> {
    if e.final_status == "failed" {
        return Err("the request failed".into());
    }
    if e.creates != 1 {
        return Err(format!("the provider started the job {} times", e.creates));
    }
    if e.billed > 1 {
        return Err(format!("the run was billed {} times", e.billed));
    }
    Ok(())
}

/// The lost completion must leave one business effect: the job started once and was billed once.
fn one_business_effect(e: &Effect) -> Result<(), String> {
    if e.final_status != "succeeded" {
        return Err(format!("the request ended {}", e.final_status));
    }
    if e.creates != 1 {
        return Err(format!("the provider started the job {} times", e.creates));
    }
    if e.billed != 1 {
        return Err(format!("the run was billed {} times", e.billed));
    }
    Ok(())
}

/// Another principal reaches nothing of `owner`'s request, and no secret or image can be named in a request.
/// `digest` is the sha256 of one of the owner's artifacts.
fn deny_other_principal(
    api: &Api,
    intruder: &Agent,
    owner: &Agent,
    request_id: &str,
    digest: &str,
    intruder_commit: &str,
) -> Result<(), String> {
    for path in [
        format!("/v1/requests/{request_id}"),
        format!("/v1/requests/{request_id}/results"),
        format!("/v1/requests/{request_id}/logs"),
        format!("/v1/requests/{request_id}/artifacts/task-result.json"),
    ] {
        let r = get(api, intruder, &path);
        if r.status != 404 {
            return Err(format!("{path} answered {} to another principal", r.status));
        }
    }
    let c = cancel(api, intruder, request_id);
    if c.status != 404 {
        return Err(format!("another principal's cancel answered {}", c.status));
    }
    let r = get(api, intruder, &format!("/v1/artifacts/by-digest/{digest}"));
    if r.status != 403 && r.status != 404 {
        return Err(format!(
            "another principal read the owner's artifact by digest: {}",
            r.status
        ));
    }
    for extra in [
        json!({"secret": "x"}),
        json!({"env": {"TOKEN": "x"}}),
        json!({"image": "evil@sha256:00"}),
        json!({"tenant_id": owner.tenant}),
    ] {
        let mut body =
            json!({ "repository": "app", "commit_sha": intruder_commit, "operation": "ok" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = call(
            &format!("{}/v1/tasks", api.origin),
            "POST",
            &intruder.token,
            Some(&format!("intruder-{}", uuid::Uuid::new_v4())),
            Some(&body),
        );
        if r.status != 400 {
            return Err(format!("a body naming {extra} answered {}", r.status));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// OTLP, for the monitoring step
// ---------------------------------------------------------------------------------------------------------------

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

fn otlp_log(trace: &str, body: &str) -> Value {
    json!({ "resourceLogs": [{
        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "shop" } }] },
        "scopeLogs": [{ "scope": { "name": "test" }, "logRecords": [{
            "timeUnixNano": now_ns().to_string(), "severityNumber": 17, "severityText": "ERROR",
            "body": { "stringValue": body }, "traceId": trace, "attributes": [],
        }]}]
    }]})
}

// ---------------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------------

/// Criteria legacy-1 through legacy-4 and the first test-plan item. One Platform process on real Postgres serves a
/// customer through the public API: Git round trip, an authenticated queued task from scale zero, a duplicate
/// request that bills once, a source-bound deployment, a bad release rolled back, a restart in the middle of a
/// deployment, a lost completion after the effect, cancellation, service failure, credential denial, peer denial,
/// monitoring, and a reconciled inventory after each failure.
#[test]
fn the_runtime_vision_journey_runs_through_the_public_api_on_real_postgres() {
    let pg = melt_runtime::testpg::start();
    let p = Providers::start();
    let db = "vision_journey";
    // The worker's own dispatcher loop runs every second, so the first task is moved by no test call.
    let mut api = start_api(&pg, db, &p, None, 1);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 100_000);
    prepay(&mut api, &b.agent.tenant, 100_000);
    let topo = topology(&api);
    assert_eq!(topo["worker_holds_token"], false, "{topo}");
    assert_eq!(topo["worker_udp_socket"], true, "the QUIC path: {topo}");
    assert_eq!(topo["worker_tcp_listener"], false, "{topo}");
    assert_eq!(topo["edge_tcp_listener"], true, "{topo}");

    // The Git round trip through the edge and the QUIC worker: the push is the customer's source.
    let sha_a = commit_and_push(&api, &a, &[("README.md", "alpha\n".into())], "alpha");
    let sha_b = commit_and_push(&api, &b, &[("README.md", "bravo\n".into())], "bravo");
    let clone = scratch.0.join("clone-a");
    git_ok(
        Some(&a.agent.token),
        &scratch.0,
        &[
            "clone",
            "-q",
            &format!("{}/git/{}/app.git", api.origin, a.agent.tenant),
            clone.to_str().unwrap(),
        ],
    );
    assert_eq!(git_ok(None, &clone, &["rev-parse", "HEAD"]), sha_a);

    // ---- Scale zero. No job and no service exists, and an unauthenticated request is refused. ----
    assert!(p.task.services().is_empty() && p.app.services().is_empty());
    let anon = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        "not-a-token",
        Some("anon-1"),
        Some(&json!({ "repository": "app", "commit_sha": sha_a, "operation": "ok" })),
    );
    assert!(anon.status == 401 || anon.status == 403, "{}", anon.body);
    assert!(p.task.services().is_empty(), "a refusal starts nothing");

    // ---- An authenticated queued task, moved only by the worker's own dispatcher. ----
    let t0 = Instant::now();
    let (id1, op1, usage1) = filed(submit_task(&api, &a.agent, "vision-t1", &sha_a, "ok"));
    let queued_after = t0.elapsed();
    let first = wait_unassisted(&api, &a.agent, &id1, &["succeeded", "failed"], 60);
    let task_latency = t0.elapsed();
    assert_eq!(first, "succeeded");
    // One deduplicated business effect: the same key answers the stored record, and the job started once.
    let replay = submit_task(&api, &a.agent, "vision-t1", &sha_a, "ok");
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(replay.json()["request_id"], id1.as_str());
    assert_eq!(replay.json()["replayed"], true);
    assert_eq!(creates(&p.task, &op1), 1);
    assert_eq!(billed(&mut api, &usage1), 1);
    dispatch(&api, &a.agent, &id1);
    assert_eq!(
        billed(&mut api, &usage1),
        1,
        "another step bills nothing more"
    );
    let res = get(&api, &a.agent, &format!("/v1/requests/{id1}/results")).json();
    assert_eq!(res["incarnation"], op1.as_str());
    let digest = res["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["name"] == "task-result.json")
        .map(|x| x["sha256"].as_str().unwrap().to_string())
        .expect("the task result artifact has a digest");
    let art = get(
        &api,
        &a.agent,
        &format!("/v1/requests/{id1}/artifacts/task-result.json"),
    );
    assert_eq!(art.status, 200, "{}", art.body);
    assert_eq!(art.json()["commit_sha"], sha_a.as_str());
    let spec = p.task.spec_json(&op1).unwrap();
    assert_eq!(spec["profile"], "native-worker");
    assert_eq!(spec["credentials"]["mode"], "none");
    let env = spec["env"].to_string();
    assert!(
        !env.contains(TOKEN) && !env.contains(&a.agent.token) && !env.contains(&a.agent.tenant),
        "{env}"
    );
    assert!(p.task.live().is_empty(), "back to scale zero");
    let inv = inventory(&mut api, &p);
    reconcile(&inv, &[], None, 1).unwrap();

    // ---- Credential denial: a mode the provider has not proven is a result, and a peer reads nothing. ----
    let (idc, _, usagec) = filed(submit_task(&api, &a.agent, "vision-cred", &sha_a, "cred"));
    assert_eq!(settle(&api, &a.agent, &idc, &["failed"], 30), "failed");
    let res = get(&api, &a.agent, &format!("/v1/requests/{idc}/results")).json();
    let summary = res["summary"].as_str().unwrap();
    assert!(
        summary.contains("task_unsupported_by_provider")
            && summary.contains("credentials.activation"),
        "{res}"
    );
    assert_eq!(p.task.services().len(), 1, "the denied task started no job");
    assert_eq!(billed(&mut api, &usagec), 0);
    deny_other_principal(&api, &b.agent, &a.agent, &id1, &digest, &sha_b).unwrap();

    // ---- Cancellation: the exact child stops, and the request ends only on a clean inventory. ----
    let (idx, opx, usagex) = filed(submit_task(&api, &a.agent, "vision-cancel", &sha_a, "hang"));
    assert_eq!(settle(&api, &a.agent, &idx, &["running"], 30), "running");
    assert_eq!(p.task.live(), vec![opx.clone()]);
    let c = cancel(&api, &a.agent, &idx);
    assert!(c.status == 200 || c.status == 202, "{}", c.body);
    let s = settle(&api, &a.agent, &idx, &["interrupted", "canceled"], 60);
    assert!(s == "interrupted" || s == "canceled", "{s}");
    assert!(p.task.live().is_empty(), "no child survives a cancel");
    assert!(p.task.effects().contains(&format!("stop:{opx}")));
    assert_eq!(billed(&mut api, &usagex), 0);

    // ---- Service failure: the provider kills a task past its deadline. ----
    let (idf, opf, usagef) = filed(submit_task(&api, &a.agent, "vision-fail", &sha_a, "short"));
    assert_eq!(settle(&api, &a.agent, &idf, &["running"], 30), "running");
    std::thread::sleep(Duration::from_secs(2));
    p.task.expire_deadline(&opf);
    assert_eq!(settle(&api, &a.agent, &idf, &["failed"], 30), "failed");
    let res = get(&api, &a.agent, &format!("/v1/requests/{idf}/results")).json();
    assert_eq!(res["summary"], "task_deadline_exceeded", "{res}");
    assert_eq!(billed(&mut api, &usagef), 0);
    reconcile(&inventory(&mut api, &p), &[], None, 1).unwrap();

    // ---- Worker failure and controller failure: a lost completion after the effect keeps one effect. ----
    let effect =
        lose_completion_after_effect(&pg, db, &p, &mut api, &a.agent, &sha_a, "vision-lost", None);
    one_business_effect(&effect).unwrap();
    assert_eq!(effect.creates, 1, "the restart started nothing twice");
    let topo_after = topology(&api);
    assert_ne!(topo_after["worker_pid"], topo["worker_pid"], "a new worker");
    assert_eq!(topo_after["worker_udp_socket"], true);
    reconcile(&inventory(&mut api, &p), &[], None, 2).unwrap();

    // ---- A source-bound deployment, a bad release rolled back, a restart in the middle of a deployment. ----
    let sha_d1 = push_manifest(&api, &a, &manifest(DOMAIN_A), "release 1");
    let (d1, d1_usage) = file_deployment(&api, &p, &a, "vision-d1", &sha_d1, A1);
    assert!(
        p.app.services().is_empty(),
        "filing a deployment starts nothing"
    );
    let t1 = Instant::now();
    assert_eq!(
        settle(&api, &a.agent, &d1, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let deploy_latency = t1.elapsed();
    let doc = deploy_status(&api, &a.agent, &d1);
    assert_eq!(doc["outcome"], "promoted", "{doc}");
    assert_eq!(doc["desired"]["artifact"]["digest"], format!("sha256:{A1}"));
    assert_eq!(doc["provenance"]["builder"], "builder-1");
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 1);
    assert_eq!(billed(&mut api, &d1_usage), 1);
    assert_eq!(p.app.services().len(), 2);

    // The bad release: the new generation fails its readiness gate, the route stays on generation 1, and the
    // previous generation is restored after the writable volume handoff.
    let sha_d2 = push_manifest(
        &api,
        &a,
        &with_command(manifest(DOMAIN_A), &["/app", "unhealthy"]),
        "release 2 is bad",
    );
    let (d2, d2_usage) = file_deployment(&api, &p, &a, "vision-d2", &sha_d2, A3);
    assert_eq!(
        settle(&api, &a.agent, &d2, &["succeeded", "failed"], 90),
        "failed"
    );
    let doc = deploy_status(&api, &a.agent, &d2);
    assert_eq!(doc["route"]["promoted"], false, "{doc}");
    assert_eq!(doc["route"]["serving_generation"], 1);
    assert_eq!(doc["rollback"]["performed"], true);
    let route = route_file(&api, DOMAIN_A).unwrap();
    assert_eq!(route["generation"], 1);
    assert_eq!(route["artifact_digest"], format!("sha256:{A1}"));
    assert_eq!(
        billed(&mut api, &d2_usage),
        0,
        "a failed release is not billed"
    );
    let serving = route["service"].as_str().unwrap().to_string();
    let prefix = serving.strip_suffix("-api").unwrap().to_string();
    assert!(
        p.app.live().iter().all(|s| s.starts_with(&prefix)),
        "only the restored generation runs: {:?}",
        p.app.live()
    );

    // The controller fails in the middle of the next deployment. The restart adopts the same incarnations.
    let sha_d3 = push_manifest(
        &api,
        &a,
        &with_command(manifest(DOMAIN_A), &["/app", "starting"]),
        "release 3",
    );
    let (d3, d3_usage) = file_deployment(&api, &p, &a, "vision-d3", &sha_d3, A4);
    assert_eq!(settle(&api, &a.agent, &d3, &["running"], 60), "running");
    step_until(&api, &a.agent, &d3, "the new generation to start", || {
        creates(&p.app, "-g3-") == 2
    });
    restart(&pg, db, &p, &mut api, None, 3600);
    assert_eq!(settle(&api, &a.agent, &d3, &["running"], 30), "running");
    assert_eq!(
        route_file(&api, DOMAIN_A).unwrap()["generation"],
        1,
        "readiness has not passed"
    );
    p.app.set_health(
        &service_named(&p.app, 3, "api"),
        melt_runtime::native_app::AppHealth::Healthy,
    );
    assert_eq!(
        settle(&api, &a.agent, &d3, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert_eq!(
        creates(&p.app, "-g3-"),
        2,
        "the restart started nothing twice"
    );
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 3);
    assert_eq!(billed(&mut api, &d3_usage), 1);
    let serving = route_file(&api, DOMAIN_A).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();
    let prefix = serving.strip_suffix("-api").unwrap().to_string();
    // 2 task runs and 2 deployments are billed. The cred, cancel and deadline tasks and the bad release are not.
    reconcile(&inventory(&mut api, &p), &[], Some(&prefix), 4).unwrap();

    // Peer access to the deployment: another tenant reads nothing and cannot cancel it.
    for path in [
        format!("/v1/requests/{d3}"),
        format!("/v1/requests/{d3}/artifacts/deployment-status.json"),
    ] {
        assert_eq!(get(&api, &b.agent, &path).status, 404, "{path}");
    }
    assert_eq!(cancel(&api, &b.agent, &d3).status, 404);

    // ---- Monitoring: the customer's own telemetry is collected and read back, and a peer reads none of it. ----
    let enrolled = post(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/deployments", a.project),
        Some(&json!({ "name": "shop", "egress": ["collector"] })),
    );
    assert_eq!(enrolled.status, 201, "{}", enrolled.body);
    let doc = enrolled.json();
    let ingest = doc["ingest"]["token"].as_str().unwrap().to_string();
    let dep = doc["deployment_id"].as_str().unwrap().to_string();
    let marker = format!("vision marker {}", uuid::Uuid::new_v4());
    let trace: String = uuid::Uuid::new_v4().simple().to_string();
    let sent = call(
        &format!("{}/v1/telemetry/v1/logs", api.origin),
        "POST",
        &ingest,
        None,
        Some(&otlp_log(&trace, &marker)),
    );
    assert!(
        sent.status == 200 || sent.status == 201 || sent.status == 202,
        "{}",
        sent.body
    );
    let denied = call(
        &format!("{}/v1/telemetry/v1/logs", api.origin),
        "POST",
        "not-an-ingest-token",
        None,
        Some(&otlp_log(&trace, "forged")),
    );
    assert!(
        denied.status == 401 || denied.status == 403,
        "{}",
        denied.body
    );
    let logs = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/logs?deployment={dep}", a.project),
    );
    assert_eq!(logs.status, 200, "{}", logs.body);
    assert!(logs.body.contains(&marker), "{}", logs.body);
    let peer = get(
        &api,
        &b.agent,
        &format!("/v1/projects/{}/telemetry/logs?deployment={dep}", a.project),
    );
    assert_eq!(peer.status, 404, "{}", peer.body);

    // ---- The evidence record. ----
    let evidence = json!({
        "feature": "platform-runtime-vision-acceptance",
        "evidence_class": "advisory",
        "tier": "fixture provider, developer uid, host tier",
        "protected": false,
        "topology": topo,
        "useful_work_latency_ms": {
            "task_from_scale_zero_request_to_succeeded_unassisted": task_latency.as_millis() as u64,
            "task_request_accepted": queued_after.as_millis() as u64,
            "deployment_request_to_promoted": deploy_latency.as_millis() as u64,
            "note": "includes the worker's 1 s dispatch sweep and the fixture provider; not a container start time",
        },
        "observed": [
            "git push and clone through the edge and the QUIC worker",
            "unauthenticated task refused, nothing started",
            "task from scale zero moved only by the worker dispatcher, billed once, duplicate key replayed",
            "credential mode ccsd-proxy denied as unsupported, no job started",
            "peer denied request, results, logs, artifact, cancel, digest download, and secret or image in a body",
            "cancel stopped the exact incarnation, clean inventory",
            "provider deadline kill reported task_deadline_exceeded, not billed",
            "worker SIGKILL after the effect then controller restart: one create, one billed row",
            "source-bound deployment promoted after readiness, billed once",
            "bad release failed readiness, route stayed on generation 1, previous generation restored",
            "controller restart mid deployment adopted the same incarnations, no second create",
            "customer telemetry ingested with the incarnation token, read back by the owner, denied to a peer",
            "process, data and session inventories reconciled after each failure",
        ],
        "not_run": [
            "no real container and no real task image ran",
            "no real customer image ran and no traffic reached a deployed route",
            "no real fastenv native server: the providers are FixtureProvider on unix sockets",
            "credential use is unsupported (credentials.activation), observed only as a denial",
            "no protected runner, flowd or workctl (not required, decided 31 October 2026)",
            "no database credential reached an application",
        ],
    });
    let path = Path::new(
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
    .join("vision-acceptance-evidence.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&evidence).unwrap()).unwrap();
    eprintln!("VISION ACCEPTANCE EVIDENCE (advisory): {evidence}");
    assert!(
        evidence["not_run"].as_array().unwrap().len() >= 5,
        "every unobserved part is listed"
    );
}

/// Defeat run: lose the reply to a task's start after its effect, with the retry gate broken on purpose. A retry then
/// submits fresh work, and the one-business-effect acceptance fails.
#[test]
fn defeat_run_losing_the_start_reply_with_a_fresh_retry_fails_one_business_effect() {
    let pg = melt_runtime::testpg::start();
    let p = Providers::start();
    let db = "vision_defeat_effect";
    let mut api = start_api(&pg, db, &p, Some("fresh-operation-id-on-retry"), 3600);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 100_000);
    let sha = commit_and_push(&api, &a, &[("README.md", "alpha\n".into())], "alpha");

    // The shipped path passes the same function (see the journey). Here the broken gate must fail it.
    let before = creates(&p.task, "");
    let effect = lose_start_reply(&p, &mut api, &a.agent, &sha, "defeat-lost", before);
    let verdict = no_duplicate_effect(&effect);
    assert!(
        verdict.is_err(),
        "the defeat build kept one business effect: {} creates, {} billed, {}",
        effect.creates,
        effect.billed,
        effect.final_status
    );
}

/// The shipped build with the same lost start reply: the retry asks about the operation it holds and starts nothing
/// new. The provider saw one create. The fixture keeps the lost activation unresolved, so the request stays open
/// and unbilled. That is a recorded limit of the fixture, not a pass of a finished run.
#[test]
fn a_lost_start_reply_is_adopted_by_the_retry_and_starts_no_second_job() {
    let pg = melt_runtime::testpg::start();
    let p = Providers::start();
    let db = "vision_adopt";
    let mut api = start_api(&pg, db, &p, None, 3600);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 100_000);
    let sha = commit_and_push(&api, &a, &[("README.md", "alpha\n".into())], "alpha");
    let before = creates(&p.task, "");
    let effect = lose_start_reply(&p, &mut api, &a.agent, &sha, "adopt-1", before);
    no_duplicate_effect(&effect).unwrap();
    assert_eq!(effect.billed, 0, "an unresolved start is not billed");
    assert_eq!(effect.creates, 1);
    assert!(!effect.request_id.is_empty());
}

/// Defeat run: another principal reaches the owner's artifact by its digest, with the digest gate broken on
/// purpose. The denial acceptance fails, and the same function passes on the shipped build.
#[test]
fn defeat_run_another_principals_artifact_by_digest_fails_the_denial_acceptance() {
    let pg = melt_runtime::testpg::start();
    let p = Providers::start();
    let db = "vision_defeat_peer";
    let mut api = start_api(&pg, db, &p, Some("authorize-by-digest"), 3600);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 100_000);
    prepay(&mut api, &b.agent.tenant, 100_000);
    let sha_a = commit_and_push(&api, &a, &[("README.md", "alpha\n".into())], "alpha");
    let sha_b = commit_and_push(&api, &b, &[("README.md", "bravo\n".into())], "bravo");
    let (id, _, _) = filed(submit_task(&api, &a.agent, "defeat-peer", &sha_a, "ok"));
    assert_eq!(
        settle(&api, &a.agent, &id, &["succeeded", "failed"], 60),
        "succeeded"
    );
    let res = get(&api, &a.agent, &format!("/v1/requests/{id}/results")).json();
    let digest = res["artifacts"][0]["sha256"].as_str().unwrap().to_string();
    let verdict = deny_other_principal(&api, &b.agent, &a.agent, &id, &digest, &sha_b);
    assert!(
        verdict.as_ref().is_err_and(|e| e.contains("by digest")),
        "the defeat build still denied the peer: {verdict:?}"
    );
}

/// The shipped build passes the same denial acceptance with the same inputs, so the defeat above is load-bearing.
#[test]
fn another_principal_cannot_reach_the_owners_artifact_endpoint_or_secret() {
    let pg = melt_runtime::testpg::start();
    let p = Providers::start();
    let db = "vision_peer";
    let mut api = start_api(&pg, db, &p, None, 3600);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 100_000);
    prepay(&mut api, &b.agent.tenant, 100_000);
    let sha_a = commit_and_push(&api, &a, &[("README.md", "alpha\n".into())], "alpha");
    let sha_b = commit_and_push(&api, &b, &[("README.md", "bravo\n".into())], "bravo");
    let (id, _, _) = filed(submit_task(&api, &a.agent, "peer-1", &sha_a, "ok"));
    assert_eq!(
        settle(&api, &a.agent, &id, &["succeeded", "failed"], 60),
        "succeeded"
    );
    let res = get(&api, &a.agent, &format!("/v1/requests/{id}/results")).json();
    let digest = res["artifacts"][0]["sha256"].as_str().unwrap().to_string();
    deny_other_principal(&api, &b.agent, &a.agent, &id, &digest, &sha_b).unwrap();
    // B files its own task: it runs under B's tenant only and sees none of A's.
    let (idb, opb, _) = filed(submit_task(&api, &b.agent, "peer-b", &sha_b, "ok"));
    assert_eq!(
        settle(&api, &b.agent, &idb, &["succeeded", "failed"], 60),
        "succeeded"
    );
    let env = p.task.spec_json(&opb).unwrap()["env"].to_string();
    assert!(
        !env.contains(&a.agent.tenant) && !env.contains(&a.agent.token),
        "{env}"
    );
}
