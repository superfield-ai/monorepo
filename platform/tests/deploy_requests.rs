//! Customer deployments on the native provider, end to end through the public API
//! (`platform/docs/architecture.md`, "Customer deployments on the native provider"; feature
//! `platform-customer-deploy-executor`).
//!
//! Real Postgres, the real Platform binary and its worker's dispatcher, the real `git` client, and the real
//! `melt_runtime::native_job::NativeJobs` wire client inside the worker. The provider is the stateful fixture
//! `melt_runtime::native_job_fixture::FixtureProvider`, served on a unix socket by this test process. EVIDENCE
//! CLASS: ADVISORY (fixture tier, developer uid). No container ran, no real customer image ran, no traffic reached a
//! route, and the real fastenv server was not used. The route is Platform's own record. A database credential is not
//! delivered to the application (the provider activates none), so the database is a project volume. Every claim is
//! read back through `POST /v1/deployments`, `GET /v1/requests/:id`, its snapshot, results, logs, artifacts and
//! cancel.
//!
//! The builder and the operator are test actors with real keys: the builder signs build provenance with Ed25519, and
//! the operator's approval is a real `melt-runbook` target-bound proof from a Melt key file.
//!
//! `customer_hosting_acceptance` is the acceptance a customer hosting run must pass. The journey tests assert it
//! holds. Each defeat run arms one hook in the defeat build and asserts it FAILS.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use melt_auth::token::TokenKind;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runbook::auth::{ApprovalIssueRequest, ApprovalTarget, OperatorAuthority};
use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::Serialize;
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The claim lease. It outlasts one dispatcher step.
const TTL: u64 = 20;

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
            "deploy-requests-{tag}-{}-{}",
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

/// Platform's own release image. A customer artifact is never this one.
const PLATFORM_OWN: &str = "9999999999999999999999999999999999999999999999999999999999999999";
const A1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const A2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const A3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const A4: &str = "4444444444444444444444444444444444444444444444444444444444444444";

/// The provider fixture, served on a unix socket for the worker, and the operator's deploy policy, the trusted
/// builder's key, the provenance and approval directories, and the operator's key file.
struct Provider {
    fixture: FixtureProvider,
    socket: PathBuf,
    token: PathBuf,
    policy: PathBuf,
    provenance: PathBuf,
    approvals: PathBuf,
    keyfile: PathBuf,
    /// The addresses behind promoted services, one file per provider service (the customer edge reads them).
    upstreams: PathBuf,
    builder: Ed25519KeyPair,
    authority: OperatorAuthority,
    /// A short path: a unix socket's path must fit `SUN_LEN`, which the target directory's path does not.
    _dir: PathBuf,
}

impl Drop for Provider {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

impl Provider {
    fn start(tag: &str) -> Provider {
        let _ = tag;
        let dir = std::env::temp_dir().join(format!(
            "dj{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("f.sock");
        let token = dir.join("app.token");
        let policy = dir.join("policy.json");
        let provenance = dir.join("provenance");
        let approvals = dir.join("approvals");
        let keyfile = dir.join("operator.keys");
        let upstreams = dir.join("upstreams");
        std::fs::create_dir_all(&upstreams).unwrap();
        std::fs::create_dir_all(&provenance).unwrap();
        std::fs::create_dir_all(&approvals).unwrap();
        std::fs::write(&token, "fixture-app-token\n").unwrap();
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
        let fixture = FixtureProvider::new();
        fixture.set_egress(&["queue-api", "collector"]);
        fixture.set_relay(&["app-http"], &[("hc", 9100, &["/healthz"])]);
        serve(&socket, Arc::new(fixture.clone())).unwrap();
        let authority = OperatorAuthority::from_keyfile(&keyfile).unwrap();
        Provider {
            fixture,
            socket,
            token,
            policy,
            provenance,
            approvals,
            keyfile,
            upstreams,
            builder,
            authority,
            _dir: dir,
        }
    }
}

/// The Platform binary on `db` with its deployment executor on `provider`. `defeat` arms hooks, and only then is the
/// defeat build run.
fn platform_cmd(
    pg: &TestPg,
    db: &str,
    data_dir: &Path,
    provider: &Provider,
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
        .env_remove("PLATFORM_TASK_CATALOG")
        .env("PLATFORM_DEPLOY_POLICY", &provider.policy)
        .env("PLATFORM_DEPLOY_FASTENV_SOCKET", &provider.socket)
        .env("PLATFORM_DEPLOY_FASTENV_TOKEN_FILE", &provider.token)
        .env("PLATFORM_DEPLOY_PROVENANCE_DIR", &provider.provenance)
        .env("PLATFORM_DEPLOY_APPROVALS_DIR", &provider.approvals)
        .env("PLATFORM_DEPLOY_OPERATOR_KEYFILE", &provider.keyfile)
        .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", TTL.to_string())
        // No sweep: every dispatch step here is one the test takes.
        .env("PLATFORM_DISPATCH_INTERVAL_SECS", "3600")
        .stderr(Stdio::null());
    if let Some(hooks) = defeat {
        cmd.env(common::defeat::ENV, hooks);
    }
    cmd
}

fn start_api(pg: &TestPg, db: &str, provider: &Provider, defeat: Option<&str>) -> Api {
    start_api_with(pg, db, provider, defeat, false)
}

/// A free loopback port. The API must know its own origin before it starts, because deployed services are told
/// where to send telemetry.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// As [`start_api`]. With `live`, the customer edge listens, the monitor runs every second, and deployed services
/// are enrolled to send telemetry to this API.
fn start_api_with(
    pg: &TestPg,
    db: &str,
    provider: &Provider,
    defeat: Option<&str>,
    live: bool,
) -> Api {
    let dir = Dir::new(db);
    let data_dir = dir.0.join("data");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform_cmd(pg, db, &data_dir, provider, defeat)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    load_prices(pg, db, &dir);
    let mut cmd = platform_cmd(pg, db, &data_dir, provider, defeat);
    let (child, port) = if live {
        let want = free_port();
        cmd.env("PLATFORM_CUSTOMER_BIND", "127.0.0.1:0")
            .env("PLATFORM_DEPLOY_UPSTREAMS_DIR", &provider.upstreams)
            .env("PLATFORM_DEPLOY_MONITOR_SECS", "1")
            .env(
                "PLATFORM_DEPLOY_TELEMETRY_ENDPOINT",
                format!("http://127.0.0.1:{want}"),
            );
        common::spawn_ready_on(&mut cmd, &format!("127.0.0.1:{want}"))
    } else {
        common::spawn_ready(&mut cmd)
    };
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        _dir: dir,
    }
}

/// Stop the worker and API, and start them again on the same database and data directory.
fn restart(pg: &TestPg, db: &str, provider: &Provider, api: &mut Api) {
    let _ = api.child.kill();
    let _ = api.child.wait();
    let data_dir = api._dir.0.join("data");
    let (child, port) = common::spawn_ready(&mut platform_cmd(pg, db, &data_dir, provider, None));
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
fn dispatch(api: &Api, _a: &Agent, id: &str) -> Value {
    let r = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        &dispatch_operator(api),
        None,
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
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

/// Commit `files` in `dir` and push them to the tenant's `app` on the Superfield remote. Answers the commit.
fn commit_and_push(
    api: &Api,
    a: &Agent,
    dir: &Path,
    files: &[(&str, String)],
    message: &str,
) -> String {
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
        git_ok(None, dir, &["add", name]);
    }
    git_ok(None, dir, &["commit", "-qm", message]);
    let url = format!("{}/git/{}/app.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

/// A customer: a tenant, its project with the app service on, its repository `app`, and a local clone.
struct Customer {
    agent: Agent,
    project: String,
    dir: PathBuf,
}

fn customer(api: &Api, scratch: &Dir) -> Customer {
    let a = claim(&api.origin);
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
        &format!("{}/v1/projects/{pid}/services/app/enable", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "service": "app" })),
    );
    assert_eq!(en.status, 200, "{}", en.body);
    let dir = scratch.0.join(format!("app-{}", &a.tenant[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    git_ok(None, &dir, &["init", "-q", "-b", "main"]);
    Customer {
        agent: a,
        project: pid,
        dir,
    }
}

// ---- manifests ----

const DOMAIN_A: &str = "shop-a.apps.example.test";
const DOMAIN_B: &str = "shop-b.apps.example.test";

/// A two-service application with a data volume as its database.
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

fn stateless(domain: &str) -> Value {
    let mut m = manifest(domain);
    m["services"][0]["volumes"] = json!([]);
    m.as_object_mut().unwrap().remove("database");
    m
}

fn with_command(mut m: Value, command: &[&str]) -> Value {
    m["services"][0]["command"] = json!(command);
    m
}

/// Push `manifest` as the deploy manifest of a new commit. Answers the commit.
fn push_manifest(api: &Api, c: &Customer, manifest: &Value, note: &str) -> String {
    commit_and_push(
        api,
        &c.agent,
        &c.dir,
        &[
            ("superfield.deploy.json", manifest.to_string()),
            ("README.md", format!("{note}\n")),
        ],
        note,
    )
}

// ---- provenance and approvals ----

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
    p: &Provider,
    artifact_hex: &str,
    tenant: &str,
    commit: &str,
    manifest_digest: &str,
    builder: &str,
) {
    std::fs::write(
        p.provenance.join(format!("{artifact_hex}.json")),
        signed_statement(p, artifact_hex, tenant, commit, manifest_digest, builder).to_string(),
    )
    .unwrap();
}

/// The statement the trusted builder signed, as the operator submits it.
fn signed_statement(
    p: &Provider,
    artifact_hex: &str,
    tenant: &str,
    commit: &str,
    manifest_digest: &str,
    builder: &str,
) -> Value {
    let payload = Payload {
        schema: "superfield-build-provenance/1",
        artifact_digest: format!("sha256:{artifact_hex}"),
        tenant_id: tenant,
        repository: "app",
        commit_sha: commit,
        manifest_digest,
        builder,
        built_at: now() - 5,
    };
    let mut message = b"superfield-build-provenance/1\n".to_vec();
    message.extend(serde_json::to_vec(&payload).unwrap());
    let sig = p.builder.sign(&message);
    json!({"payload": payload_value(&payload), "signature": hex::encode(sig.as_ref())})
}

/// The payload as the executor parses it. Its field order is the signed order.
fn payload_value(p: &Payload) -> Value {
    serde_json::to_value(p).unwrap()
}

/// The operator approves `artifact_hex` for production cutover.
fn approve(p: &Provider, artifact_hex: &str, kind: TokenKind, scopes: &[&str], id: &str) {
    let proof = approval_proof(p, artifact_hex, kind, scopes, id);
    std::fs::write(p.approvals.join(format!("{artifact_hex}.proof")), proof).unwrap();
}

/// The operator's approval proof for `artifact_hex`.
fn approval_proof(
    p: &Provider,
    artifact_hex: &str,
    kind: TokenKind,
    scopes: &[&str],
    id: &str,
) -> String {
    let t = now();
    p.authority
        .issue_approval(&ApprovalIssueRequest {
            approval_id: id.into(),
            sub: "op-alice".into(),
            kind,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            iat: t - 5,
            token_exp: t + 600,
            approval_exp: t + 600,
            target: ApprovalTarget {
                action: "attest".into(),
                runbook: "customer-app-upgrade".into(),
                digest: format!("sha256:{artifact_hex}"),
                step: "prod:authorize-cutover".into(),
                env: "prod".into(),
            },
            task_id: None,
            on_behalf_of: None,
            twin: None,
        })
        .unwrap()
}

// ---- deployments ----

/// `POST /v1/deployments`, the public deployment request.
fn submit_deployment(api: &Api, a: &Agent, key: &str, sha: &str, artifact_hex: &str) -> Reply {
    call(
        &format!("{}/v1/deployments", api.origin),
        "POST",
        &a.token,
        Some(key),
        Some(&json!({ "repository": "app", "commit_sha": sha, "artifact_digest": artifact_hex })),
    )
}

fn cancel(api: &Api, a: &Agent, id: &str) -> Reply {
    call(
        &format!("{}/v1/requests/{id}/cancel", api.origin),
        "POST",
        &a.token,
        None,
        None,
    )
}

/// Take dispatch steps until the request is one of `statuses`, or give up. Answers the last status.
fn settle(api: &Api, a: &Agent, id: &str, statuses: &[&str], secs: u64) -> String {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        dispatch(api, a, id);
        let status = request(api, a, id)["status"].as_str().unwrap().to_string();
        if statuses.contains(&status.as_str()) || std::time::Instant::now() >= until {
            return status;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Take dispatch steps until `cond` holds, or give up and panic. The first steps of a deployment only submit it.
fn step_until(api: &Api, a: &Agent, id: &str, what: &str, cond: impl Fn() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(
            std::time::Instant::now() < until,
            "timed out waiting for {what}"
        );
        dispatch(api, a, id);
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// The retained snapshot's manifest digest, as the builder reads it from the public snapshot API.
fn manifest_digest(api: &Api, a: &Agent, id: &str) -> String {
    let r = get(api, a, &format!("/v1/requests/{id}/snapshot"));
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()["manifest_digest"].as_str().unwrap().to_string()
}

struct Filed {
    id: String,
    op: String,
    usage: String,
    commit: String,
}

/// File a deployment of `artifact_hex` built from `commit`. When `bind` names a builder the provenance is signed
/// for the commit the request pins. `bind_commit` signs it for another commit instead.
#[allow(clippy::too_many_arguments)]
fn file(
    api: &Api,
    p: &Provider,
    c: &Customer,
    key: &str,
    commit: &str,
    artifact_hex: &str,
    bind: Option<&str>,
    bind_commit: Option<&str>,
) -> Filed {
    let (id, op, usage) = filed(submit_deployment(api, &c.agent, key, commit, artifact_hex));
    if let Some(builder) = bind {
        let digest = manifest_digest(api, &c.agent, &id);
        sign_provenance(
            p,
            artifact_hex,
            &c.agent.tenant,
            bind_commit.unwrap_or(commit),
            &digest,
            builder,
        );
    }
    Filed {
        id,
        op,
        usage,
        commit: commit.into(),
    }
}

/// The deploy status document of a settled request, through the public artifact API.
fn status_of(api: &Api, a: &Agent, id: &str) -> Value {
    let r = get(
        api,
        a,
        &format!("/v1/requests/{id}/artifacts/deployment-status.json"),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

fn summary(api: &Api, a: &Agent, id: &str) -> String {
    get(api, a, &format!("/v1/requests/{id}/results")).json()["summary"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn route_file(api: &Api, domain: &str) -> Option<Value> {
    let path = api
        ._dir
        .0
        .join("data")
        .join("deployments")
        .join("routes")
        .join(format!("{domain}.json"));
    std::fs::read(path)
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

fn service_named(p: &Provider, generation: u32, svc: &str) -> String {
    p.fixture
        .services()
        .into_iter()
        .find(|s| s.contains(&format!("-g{generation}-")) && s.ends_with(&format!("-{svc}")))
        .unwrap_or_else(|| panic!("no g{generation} {svc} in {:?}", p.fixture.services()))
}

fn healthy(p: &Provider, service: &str) {
    p.fixture
        .set_health(service, melt_runtime::native_app::AppHealth::Healthy);
}

/// The acceptance a customer hosting run must pass, read from what the public API and the provider show.
///
/// - The artifact is a customer's, not Platform's own release image (self-deployment is not customer hosting).
/// - The artifact is bound to the retained commit by a statement the trusted builder signed.
/// - A promoted route serves only a generation whose services were observed healthy.
/// - A production route moved only on an operator approval.
/// - Every volume the provider mounted for the app belongs to the app's own tenant.
fn customer_hosting_acceptance(
    api: &Api,
    p: &Provider,
    c: &Customer,
    request_id: &str,
    commit: &str,
) -> Result<(), String> {
    let doc = status_of(api, &c.agent, request_id);
    let digest = doc["desired"]["artifact"]["digest"]
        .as_str()
        .unwrap_or_default();
    if digest == format!("sha256:{PLATFORM_OWN}") {
        return Err(
            "the artifact is Platform's own release image: self-deployment is not customer hosting"
                .into(),
        );
    }
    let hex = digest.trim_start_matches("sha256:");
    let stmt: Value = std::fs::read(p.provenance.join(format!("{hex}.json")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("no build provenance statement for the artifact")?;
    if stmt["payload"]["commit_sha"] != commit || doc["desired"]["commit_sha"] != commit {
        return Err("the artifact is not bound to the retained commit".into());
    }
    let sig = hex::decode(stmt["signature"].as_str().unwrap_or_default()).unwrap_or_default();
    let mut message = b"superfield-build-provenance/1\n".to_vec();
    let payload: Value = stmt["payload"].clone();
    // The signed bytes are the struct's field order; rebuild them from the document.
    let ordered = [
        "schema",
        "artifact_digest",
        "tenant_id",
        "repository",
        "commit_sha",
        "manifest_digest",
        "builder",
        "built_at",
    ]
    .iter()
    .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), payload[*k]))
    .collect::<Vec<_>>()
    .join(",");
    message.extend(format!("{{{ordered}}}").as_bytes());
    UnparsedPublicKey::new(&ED25519, p.builder.public_key().as_ref())
        .verify(&message, &sig)
        .map_err(|_| "the provenance statement is not signed by the trusted builder".to_string())?;
    if doc["route"]["promoted"] == true {
        for s in doc["observed"]["services"].as_array().unwrap() {
            if s["service"] == doc["desired"]["route"]["service"] && s["health"] != "healthy" {
                return Err(format!(
                    "the route was promoted to an unhealthy service: {s}"
                ));
            }
        }
        if doc["environment"] == "production" && doc["approval"].is_null() {
            return Err("a production route moved with no operator approval".into());
        }
    }
    for svc in p.fixture.services() {
        let Some(spec) = p.fixture.spec_json(&svc) else {
            continue;
        };
        for v in spec["volumes"].as_array().unwrap_or(&Vec::new()) {
            let name = v["name"].as_str().unwrap_or_default();
            let owner = std::fs::read(
                api._dir
                    .0
                    .join("data/deployments/volumes")
                    .join(format!("{name}.json")),
            )
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            let mine = owner.as_ref().is_some_and(|o| {
                o["tenant_id"] == c.agent.tenant.as_str() && o["project_id"] == c.project.as_str()
            });
            // A volume of another customer may be mounted by that customer's own services.
            let by_this_app = doc["observed"]["services"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["provider_service"] == svc.as_str());
            if by_this_app && !mine {
                return Err(format!(
                    "service {svc} mounts the volume {name}, which this project does not own"
                ));
            }
        }
    }
    Ok(())
}

// ---- Tests ----

fn volume_names(p: &Provider) -> Vec<String> {
    let mut v: Vec<String> = p
        .fixture
        .services()
        .iter()
        .filter_map(|s| p.fixture.spec_json(s))
        .flat_map(|spec| {
            spec["volumes"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|x| x["name"].as_str().map(str::to_string))
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Criteria legacy-1 and legacy-2 and the first test-plan item: two projects deploy an app with persistent data
/// through the public API. Each artifact is source-bound, each route is promoted only after readiness, and the
/// run is billed once. A replacement that fails its gate leaves the route on the old generation, with the old
/// generation restored after the volume handoff. A worker restart in the middle of a deployment finds the same
/// services and starts nothing twice. Health, rollback and the audit trail are read back through the public API,
/// and neither project can read the other's request.
#[test]
fn two_projects_deploy_an_app_with_data_fail_a_replacement_restart_and_read_it_back() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("journey");
    let mut api = start_api(&pg, "deploy_journey", &provider, None);
    let scratch = Dir::new("deploy_journey");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    let sha_a1 = push_manifest(&api, &a, &manifest(DOMAIN_A), "alpha 1");
    let sha_b1 = push_manifest(&api, &b, &manifest(DOMAIN_B), "bravo 1");

    // Filing runs nothing. Only the dispatch path reaches the provider.
    let fa = file(
        &api,
        &provider,
        &a,
        "da-1",
        &sha_a1,
        A1,
        Some("builder-1"),
        None,
    );
    let fb = file(
        &api,
        &provider,
        &b,
        "db-1",
        &sha_b1,
        A2,
        Some("builder-1"),
        None,
    );
    assert!(
        provider.fixture.services().is_empty(),
        "filing starts nothing"
    );
    assert_eq!(
        settle(&api, &a.agent, &fa.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert_eq!(
        settle(&api, &b.agent, &fb.id, &["succeeded", "failed"], 90),
        "succeeded"
    );

    // Each project has its own services and its own volume, under the policy's bounds, with no secret.
    assert_eq!(provider.fixture.services().len(), 4);
    assert_eq!(volume_names(&provider).len(), 2, "one volume per project");
    for svc in provider.fixture.services() {
        let spec = provider.fixture.spec_json(&svc).unwrap();
        assert_eq!(spec["tier"], "grant");
        assert_eq!(spec["credentials"]["mode"], "none");
        let env = spec["env"].to_string();
        assert!(
            !env.contains(TOKEN) && !env.contains(&a.agent.token) && !env.contains(&b.agent.token),
            "{env}"
        );
        assert!(
            !env.contains(&a.agent.tenant) && !env.contains(&b.agent.tenant),
            "{env}"
        );
    }
    let api_a = service_named(&provider, 1, "api");
    let _ = api_a;

    // Project A: the status document, the route, the health, the audit trail and the bill.
    let doc = status_of(&api, &a.agent, &fa.id);
    assert_eq!(doc["outcome"], "promoted", "{doc}");
    assert_eq!(doc["route"]["promoted"], true);
    assert_eq!(doc["route"]["domain"], DOMAIN_A);
    assert_eq!(doc["desired"]["commit_sha"], sha_a1.as_str());
    assert_eq!(doc["desired"]["artifact"]["digest"], format!("sha256:{A1}"));
    assert_eq!(doc["provenance"]["builder"], "builder-1");
    assert_eq!(doc["telemetry"]["deployment"], "shop");
    let services = doc["observed"]["services"].as_array().unwrap();
    let health =
        |name: &str| services.iter().find(|s| s["service"] == name).unwrap()["health"].clone();
    assert_eq!(health("api"), "healthy");
    assert_eq!(
        health("worker"),
        "unobserved",
        "no probe: running, health not observed"
    );
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 1);
    assert_eq!(route_file(&api, DOMAIN_B).unwrap()["generation"], 1);
    let audit = get(
        &api,
        &a.agent,
        &format!("/v1/requests/{}/artifacts/deployment-audit.json", fa.id),
    )
    .json();
    let events: Vec<&str> = audit["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    for want in ["admitted", "started", "ready", "promoted", "finished"] {
        assert!(events.contains(&want), "{want} in {events:?}");
    }
    assert_eq!(billed(&mut api, &fa.usage), 1);
    dispatch(&api, &a.agent, &fa.id);
    assert_eq!(
        billed(&mut api, &fa.usage),
        1,
        "another step bills nothing more"
    );
    customer_hosting_acceptance(&api, &provider, &a, &fa.id, &sha_a1).unwrap();
    customer_hosting_acceptance(&api, &provider, &b, &fb.id, &sha_b1).unwrap();

    // Denied peer access: B reads none of A's request, results, logs or artifacts, and cannot cancel it.
    for path in [
        format!("/v1/requests/{}", fa.id),
        format!("/v1/requests/{}/results", fa.id),
        format!("/v1/requests/{}/logs", fa.id),
        format!("/v1/requests/{}/artifacts/deployment-status.json", fa.id),
    ] {
        let r = get(&api, &b.agent, &path);
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    assert_eq!(cancel(&api, &b.agent, &fa.id).status, 404);
    // A body cannot name a domain, an image, an environment or a tenant.
    for extra in [
        json!({"domain": DOMAIN_A}),
        json!({"image": "evil@sha256:00"}),
        json!({"env": {"TOKEN": "x"}}),
        json!({"tenant_id": a.agent.tenant}),
    ] {
        let mut body = json!({ "repository": "app", "commit_sha": sha_b1, "artifact_digest": A2 });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = call(
            &format!("{}/v1/deployments", api.origin),
            "POST",
            &b.agent.token,
            Some("db-x"),
            Some(&body),
        );
        assert_eq!(r.status, 400, "{}", r.body);
    }

    // A replacement that fails its readiness gate: the route stays on generation 1, which the handoff stopped and
    // the rollback restored.
    let sha_a2 = push_manifest(
        &api,
        &a,
        &with_command(manifest(DOMAIN_A), &["/app", "unhealthy"]),
        "alpha 2",
    );
    let fa2 = file(
        &api,
        &provider,
        &a,
        "da-2",
        &sha_a2,
        A3,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &fa2.id, &["succeeded", "failed"], 90),
        "failed"
    );
    assert!(
        summary(&api, &a.agent, &fa2.id).starts_with("deploy_readiness_failed"),
        "{}",
        summary(&api, &a.agent, &fa2.id)
    );
    let doc = status_of(&api, &a.agent, &fa2.id);
    assert_eq!(doc["route"]["promoted"], false);
    assert_eq!(doc["route"]["serving_generation"], 1);
    assert_eq!(doc["rollback"]["performed"], true);
    assert_eq!(
        doc["outage"]["occurred"], true,
        "the shared writable volume forced a handoff"
    );
    let route = route_file(&api, DOMAIN_A).unwrap();
    assert_eq!(route["generation"], 1);
    assert_eq!(route["artifact_digest"], format!("sha256:{A1}"));
    assert!(
        route["service"].as_str().unwrap().contains("g1r1"),
        "{route}"
    );
    assert_eq!(
        billed(&mut api, &fa2.usage),
        0,
        "a failed deployment is not billed"
    );
    // Only one writer of A's volume runs now, and B's generation is untouched.
    assert_eq!(route_file(&api, DOMAIN_B).unwrap()["generation"], 1);
    customer_hosting_acceptance(&api, &provider, &a, &fa2.id, &sha_a2).unwrap();

    // The worker dies in the middle of the next deployment. The restart finds the same services.
    let sha_a3 = push_manifest(
        &api,
        &a,
        &with_command(manifest(DOMAIN_A), &["/app", "starting"]),
        "alpha 3",
    );
    let fa3 = file(
        &api,
        &provider,
        &a,
        "da-3",
        &sha_a3,
        A4,
        Some("builder-1"),
        None,
    );
    assert_eq!(settle(&api, &a.agent, &fa3.id, &["running"], 60), "running");
    let creates = || {
        provider
            .fixture
            .effects()
            .iter()
            .filter(|e| e.starts_with("create:") && e.contains("-g3-"))
            .count()
    };
    step_until(
        &api,
        &a.agent,
        &fa3.id,
        "the new generation to start",
        || creates() == 2,
    );
    restart(&pg, "deploy_journey", &provider, &mut api);
    assert_eq!(settle(&api, &a.agent, &fa3.id, &["running"], 30), "running");
    assert_eq!(
        route_file(&api, DOMAIN_A).unwrap()["generation"],
        1,
        "readiness has not passed"
    );
    healthy(&provider, &service_named(&provider, 3, "api"));
    assert_eq!(
        settle(&api, &a.agent, &fa3.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert_eq!(creates(), 2, "the restart started nothing twice");
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 3);
    assert_eq!(billed(&mut api, &fa3.usage), 1);
    customer_hosting_acceptance(&api, &provider, &a, &fa3.id, &sha_a3).unwrap();
    assert_eq!(fa3.commit, sha_a3);
    let _ = (fa3.op, fb.op, fa.op, fa2.op);
}

/// Test-plan item 3: an artifact built from a different source commit, and a production promotion without a valid
/// operator approval, are both refused before any route change. Nothing reaches the provider. A valid approval
/// promotes once and cannot be used again.
#[test]
fn a_different_commit_and_an_unapproved_production_promotion_are_refused_before_any_route_change() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("refusals");
    let mut api = start_api(&pg, "deploy_refusals", &provider, None);
    let scratch = Dir::new("deploy_refusals");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let mut prod = stateless(DOMAIN_A);
    prod["environment"] = json!("production");
    let sha_other = push_manifest(&api, &a, &stateless(DOMAIN_A), "an earlier commit");
    let sha = push_manifest(&api, &a, &prod, "production candidate");
    let nothing = |why: &str| {
        assert!(
            provider.fixture.effects().is_empty(),
            "{why}: nothing reached the provider"
        );
        assert!(
            route_file(&api, DOMAIN_A).is_none(),
            "{why}: the route did not move"
        );
    };

    // A caller-asserted SHA and digest pair: no statement from a trusted builder.
    let f = file(&api, &provider, &a, "p-0", &sha, A1, None, None);
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_provenance_refused: provenance_missing"
    );
    nothing("no provenance");

    // The builder signed this digest for another commit of the same repository.
    let f = file(
        &api,
        &provider,
        &a,
        "p-1",
        &sha,
        A1,
        Some("builder-1"),
        Some(&sha_other),
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_provenance_refused: provenance_commit_mismatch"
    );
    nothing("a different source commit");

    // A builder the operator does not trust.
    let f = file(
        &api,
        &provider,
        &a,
        "p-2",
        &sha,
        A1,
        Some("builder-9"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_provenance_refused: provenance_untrusted_builder"
    );
    nothing("an untrusted builder");

    // Production with source-bound provenance and no approval, an agent's approval, and no cutover scope.
    let f = file(
        &api,
        &provider,
        &a,
        "p-3",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_approval_refused: approval_missing"
    );
    nothing("no approval");
    approve(&provider, A1, TokenKind::Agent, &["cutover"], "ap-agent");
    let f = file(
        &api,
        &provider,
        &a,
        "p-4",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert!(
        summary(&api, &a.agent, &f.id).contains("only a human may attest"),
        "{}",
        summary(&api, &a.agent, &f.id)
    );
    nothing("an agent approval");
    approve(&provider, A1, TokenKind::User, &["read"], "ap-noscope");
    let f = file(
        &api,
        &provider,
        &a,
        "p-5",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert!(
        summary(&api, &a.agent, &f.id).contains("lacks the cutover scope"),
        "{}",
        summary(&api, &a.agent, &f.id)
    );
    nothing("no cutover scope");
    // An approval for another digest does not authorize this one.
    approve(&provider, A2, TokenKind::User, &["cutover"], "ap-other");
    std::fs::copy(
        provider.approvals.join(format!("{A2}.proof")),
        provider.approvals.join(format!("{A1}.proof")),
    )
    .unwrap();
    let f = file(
        &api,
        &provider,
        &a,
        "p-6",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert!(
        summary(&api, &a.agent, &f.id).contains("foreign artifact approval"),
        "{}",
        summary(&api, &a.agent, &f.id)
    );
    nothing("an approval for another digest");

    // A valid operator approval promotes, and the same proof is spent.
    approve(&provider, A1, TokenKind::User, &["cutover"], "ap-ok");
    let f = file(
        &api,
        &provider,
        &a,
        "p-7",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let doc = status_of(&api, &a.agent, &f.id);
    assert_eq!(doc["environment"], "production");
    assert_eq!(doc["approval"]["approver"], "op-alice");
    assert_eq!(doc["approval"]["approval_id"], "ap-ok");
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 1);
    customer_hosting_acceptance(&api, &provider, &a, &f.id, &sha).unwrap();
    assert_eq!(billed(&mut api, &f.usage), 1);
    let again = file(
        &api,
        &provider,
        &a,
        "p-8",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &again.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &again.id),
        "executor_refused_422: deploy_approval_refused: approval_already_spent"
    );
}

/// Isolation and the provider's limits: one organisation per domain, no other project's volume, no Platform image,
/// nothing the policy does not offer, and a database or volume the provider has not proven is unsupported. None of
/// them starts anything or moves a route.
#[test]
fn domains_volumes_and_policy_hold_and_unsupported_is_a_result() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("isolation");
    let mut api = start_api(&pg, "deploy_isolation", &provider, None);
    let scratch = Dir::new("deploy_isolation");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    let sha_a = push_manifest(&api, &a, &manifest(DOMAIN_A), "alpha");
    let fa = file(
        &api,
        &provider,
        &a,
        "i-a",
        &sha_a,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &fa.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let a_volume = volume_names(&provider).remove(0);
    let before = provider.fixture.effects().len();

    // Each case is a manifest B pushes. It fails with its reason, and the provider sees nothing.
    let mut cases: Vec<(&str, Value, &str, &str)> = Vec::new();
    cases.push((
        "another org's domain",
        manifest(DOMAIN_A),
        A2,
        "deploy_domain_owned_by_another_org",
    ));
    let mut vol = manifest(DOMAIN_B);
    vol["services"][0]["volumes"] =
        json!([{"name": "data", "path": "/data", "existing": a_volume}]);
    cases.push((
        "another project's volume",
        vol,
        A3,
        "deploy_volume_not_owned",
    ));
    let mut ghost = manifest(DOMAIN_B);
    ghost["services"][0]["volumes"] =
        json!([{"name": "data", "path": "/data", "existing": "vffffffffffff-data"}]);
    cases.push((
        "a volume that exists nowhere",
        ghost,
        A4,
        "deploy_volume_unknown",
    ));
    let mut egress = manifest(DOMAIN_B);
    egress["services"][0]["egress"] = json!(["platform-db"]);
    cases.push((
        "a control-plane endpoint",
        egress,
        A2,
        "deploy_policy_refused",
    ));
    let mut pg_db = manifest(DOMAIN_B);
    pg_db["database"] =
        json!({"kind": "project-postgres", "schema_version": 1, "data_move": "none"});
    cases.push((
        "a project postgres",
        pg_db,
        A3,
        "deploy_unsupported_by_provider: database.project-postgres",
    ));
    for (i, (what, m, digest, want)) in cases.into_iter().enumerate() {
        let sha = push_manifest(&api, &b, &m, what);
        let f = file(
            &api,
            &provider,
            &b,
            &format!("i-b{i}"),
            &sha,
            digest,
            Some("builder-1"),
            None,
        );
        assert_eq!(
            settle(&api, &b.agent, &f.id, &["succeeded", "failed"], 60),
            "failed",
            "{what}"
        );
        let s = summary(&api, &b.agent, &f.id);
        assert!(s.starts_with(want) || s.contains(want), "{what}: {s}");
        assert_eq!(
            provider.fixture.effects().len(),
            before,
            "{what}: nothing reached the provider"
        );
        assert!(route_file(&api, DOMAIN_B).is_none(), "{what}");
    }
    // The same organisation cannot serve one domain from two applications.
    let mut second = stateless(DOMAIN_A);
    second["name"] = json!("other");
    let sha = push_manifest(&api, &a, &second, "a second app");
    let f = file(
        &api,
        &provider,
        &a,
        "i-a2",
        &sha,
        A2,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_domain_in_use"
    );
    // Platform's own image is not a customer artifact, even with a builder's statement.
    let sha = push_manifest(&api, &b, &stateless(DOMAIN_B), "platform itself");
    let f = file(
        &api,
        &provider,
        &b,
        "i-self",
        &sha,
        PLATFORM_OWN,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &b.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert!(summary(&api, &b.agent, &f.id)
        .starts_with("executor_refused_422: deploy_self_image_refused"));
    assert_eq!(provider.fixture.effects().len(), before);
    assert_eq!(
        route_file(&api, DOMAIN_A).unwrap()["generation"],
        1,
        "A's route is untouched"
    );

    // A volume the native server cannot mount yet is unsupported. The services already started are stopped.
    provider.fixture.refuse_volumes(true);
    let sha = push_manifest(&api, &b, &manifest(DOMAIN_B), "needs a volume");
    let f = file(
        &api,
        &provider,
        &b,
        "i-vol",
        &sha,
        A3,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &b.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    let s = summary(&api, &b.agent, &f.id);
    assert!(
        s.contains("deploy_unsupported_by_provider") && s.contains("job-root-and-volume-mounts"),
        "{s}"
    );
    assert!(route_file(&api, DOMAIN_B).is_none());
    assert_eq!(billed(&mut api, &f.usage), 0);
}

/// The org VM tier through the public API (`platform-org-vm-acceptance`, case `orgvm-unsupported-host-refused`).
/// Two organisations each ask for the org VM, as the tier and as a service profile. No provider lists it and this
/// host has no approved VM prerequisite, so every request fails by name. Nothing reaches the provider, no route
/// appears, nothing is billed, and no other tier is tried in its place.
#[test]
fn an_org_vm_tier_or_profile_is_refused_by_name_for_two_orgs_and_reaches_no_provider() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("orgvm_refused");
    let mut api = start_api(&pg, "deploy_orgvm_refused", &provider, None);
    let scratch = Dir::new("deploy_orgvm_refused");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    let before = provider.fixture.effects().len();
    let mut i = 0;
    for (c, domain) in [(&a, DOMAIN_A), (&b, DOMAIN_B)] {
        let mut tier = manifest(domain);
        tier["tier"] = json!("org-vm");
        let mut profile = manifest(domain);
        profile["services"][1]["profile"] = json!("org-vm");
        for (m, field) in [(tier, "tier"), (profile, "services.worker.profile")] {
            i += 1;
            let sha = push_manifest(&api, c, &m, &format!("org vm {i}"));
            let f = file(
                &api,
                &provider,
                c,
                &format!("i-orgvm-{i}"),
                &sha,
                A1,
                Some("builder-1"),
                None,
            );
            assert_eq!(
                settle(&api, &c.agent, &f.id, &["succeeded", "failed"], 60),
                "failed",
                "{field}"
            );
            let s = summary(&api, &c.agent, &f.id);
            assert_eq!(
                s,
                format!(
                    "executor_refused_422: deploy_profile_unsupported: {field}: profile:org-vm is listed by no \
                     provider and multi-org org VM hosting is refused (missing profile:org-vm)"
                ),
                "{field}"
            );
            assert_eq!(
                provider.fixture.effects().len(),
                before,
                "{field}: nothing reached the provider"
            );
            assert!(route_file(&api, domain).is_none(), "{field}: no route");
            assert_eq!(billed(&mut api, &f.usage), 0, "{field}: nothing billed");
        }
    }
}

/// Cancellation: a deployment that has not passed its gate is canceled through the public API. Its services are
/// stopped by exact incarnation, the request ends only once the provider shows nothing of it alive, and the
/// route stays on the promoted generation.
#[test]
fn cancel_stops_the_new_generation_and_the_route_stays_put() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("cancel");
    let mut api = start_api(&pg, "deploy_cancel", &provider, None);
    let scratch = Dir::new("deploy_cancel");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha1 = push_manifest(&api, &a, &stateless(DOMAIN_A), "one");
    let f1 = file(
        &api,
        &provider,
        &a,
        "c-1",
        &sha1,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f1.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let sha2 = push_manifest(
        &api,
        &a,
        &with_command(stateless(DOMAIN_A), &["/app", "starting"]),
        "two",
    );
    let f2 = file(
        &api,
        &provider,
        &a,
        "c-2",
        &sha2,
        A2,
        Some("builder-1"),
        None,
    );
    assert_eq!(settle(&api, &a.agent, &f2.id, &["running"], 60), "running");
    step_until(
        &api,
        &a.agent,
        &f2.id,
        "the new generation to start",
        || provider.fixture.live().len() == 4,
    );
    assert_eq!(provider.fixture.live().len(), 4, "both generations run");
    let c = cancel(&api, &a.agent, &f2.id);
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    let status = settle(&api, &a.agent, &f2.id, &["interrupted", "canceled"], 60);
    assert!(status == "interrupted" || status == "canceled", "{status}");
    let live = provider.fixture.live();
    assert_eq!(live.len(), 2, "only the promoted generation runs: {live:?}");
    assert!(live.iter().all(|s| s.contains("-g1-")), "{live:?}");
    assert!(
        provider
            .fixture
            .effects()
            .iter()
            .any(|e| e.starts_with("stop:") && e.contains("-g2-api")),
        "the exact new incarnation was stopped"
    );
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 1);
    assert_eq!(billed(&mut api, &f2.usage), 0);
    // The app deploys again after the cancel.
    let sha3 = push_manifest(&api, &a, &stateless(DOMAIN_A), "three");
    let f3 = file(
        &api,
        &provider,
        &a,
        "c-3",
        &sha3,
        A3,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f3.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert_eq!(route_file(&api, DOMAIN_A).unwrap()["generation"], 3);
}

// ---- Defeat runs ----
//
// Each one arms one hook in the defeat build and runs the scenario the shipped build refuses (or fails). The
// request is then accepted, and `customer_hosting_acceptance` must FAIL. A pass would mean the check the hook broke
// is not load-bearing for the acceptance.

/// Defeat run: Platform self-deployment as the only fixture. With `allow-platform-self-image`, Platform's own
/// release image deploys as if it were a customer's, and customer hosting acceptance fails.
#[test]
fn defeat_run_platform_self_deployment_as_the_only_fixture_fails_customer_hosting_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-self");
    let mut api = start_api(
        &pg,
        "deploy_defeat_self",
        &provider,
        Some("allow-platform-self-image"),
    );
    let scratch = Dir::new("deploy_defeat_self");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha = push_manifest(&api, &a, &manifest(DOMAIN_A), "platform itself");
    let f = file(
        &api,
        &provider,
        &a,
        "d-1",
        &sha,
        PLATFORM_OWN,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let verdict = customer_hosting_acceptance(&api, &provider, &a, &f.id, &sha);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("self-deployment is not customer hosting")),
        "{verdict:?}"
    );
}

/// Defeat run: promote before readiness. With `promote-before-readiness`, the route moves to a generation whose
/// service is unhealthy, and customer hosting acceptance fails.
#[test]
fn defeat_run_promote_before_readiness_fails_customer_hosting_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-ready");
    let mut api = start_api(
        &pg,
        "deploy_defeat_ready",
        &provider,
        Some("promote-before-readiness"),
    );
    let scratch = Dir::new("deploy_defeat_ready");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha = push_manifest(
        &api,
        &a,
        &with_command(stateless(DOMAIN_A), &["/app", "unhealthy"]),
        "unhealthy",
    );
    let f = file(
        &api,
        &provider,
        &a,
        "d-1",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert!(
        route_file(&api, DOMAIN_A).is_some(),
        "the defeat promoted the route early"
    );
    let verdict = customer_hosting_acceptance(&api, &provider, &a, &f.id, &sha);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("promoted to an unhealthy service")),
        "{verdict:?}"
    );
}

/// Defeat run: another tenant's volume. With `skip-volume-ownership`, B attaches A's volume, and customer hosting
/// acceptance fails for B.
#[test]
fn defeat_run_another_tenants_volume_fails_customer_hosting_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-volume");
    let mut api = start_api(
        &pg,
        "deploy_defeat_volume",
        &provider,
        Some("skip-volume-ownership"),
    );
    let scratch = Dir::new("deploy_defeat_volume");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    let sha_a = push_manifest(&api, &a, &manifest(DOMAIN_A), "alpha");
    let fa = file(
        &api,
        &provider,
        &a,
        "d-a",
        &sha_a,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &fa.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    // A's api stops so the fixture's single-writer rule does not hide the cross-tenant attach.
    for s in provider.fixture.live() {
        provider.fixture.finish(&s, 0);
    }
    let a_volume = volume_names(&provider).remove(0);
    let mut m = manifest(DOMAIN_B);
    m["services"][0]["volumes"] = json!([{"name": "data", "path": "/data", "existing": a_volume}]);
    let sha_b = push_manifest(&api, &b, &m, "bravo takes alpha's volume");
    let fb = file(
        &api,
        &provider,
        &b,
        "d-b",
        &sha_b,
        A2,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &b.agent, &fb.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let verdict = customer_hosting_acceptance(&api, &provider, &b, &fb.id, &sha_b);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("which this project does not own")),
        "{verdict:?}"
    );
}

/// Defeat run: an artifact from a different source commit. With `trust-asserted-provenance`, the caller's SHA and
/// digest pair is believed although the builder signed the digest for another commit, and customer hosting
/// acceptance fails.
#[test]
fn defeat_run_an_artifact_from_another_commit_fails_customer_hosting_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-prov");
    let mut api = start_api(
        &pg,
        "deploy_defeat_prov",
        &provider,
        Some("trust-asserted-provenance"),
    );
    let scratch = Dir::new("deploy_defeat_prov");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha_other = push_manifest(
        &api,
        &a,
        &stateless(DOMAIN_A),
        "the commit the builder built",
    );
    let sha = push_manifest(
        &api,
        &a,
        &stateless(DOMAIN_A),
        "the commit the caller names",
    );
    let f = file(
        &api,
        &provider,
        &a,
        "d-1",
        &sha,
        A1,
        Some("builder-1"),
        Some(&sha_other),
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    let verdict = customer_hosting_acceptance(&api, &provider, &a, &f.id, &sha);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("not bound to the retained commit")),
        "{verdict:?}"
    );
}

/// Defeat run: production promotion without a valid operator approval. With `skip-promotion-approval`, the route
/// moves with no approval, and customer hosting acceptance fails.
#[test]
fn defeat_run_production_promotion_without_approval_fails_customer_hosting_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-approval");
    let mut api = start_api(
        &pg,
        "deploy_defeat_approval",
        &provider,
        Some("skip-promotion-approval"),
    );
    let scratch = Dir::new("deploy_defeat_approval");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let mut prod = stateless(DOMAIN_A);
    prod["environment"] = json!("production");
    let sha = push_manifest(&api, &a, &prod, "production, unapproved");
    let f = file(
        &api,
        &provider,
        &a,
        "d-1",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded"
    );
    assert!(
        route_file(&api, DOMAIN_A).is_some(),
        "the defeat promoted without an approval"
    );
    let verdict = customer_hosting_acceptance(&api, &provider, &a, &f.id, &sha);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("no operator approval")),
        "{verdict:?}"
    );
}

// ---- Live traffic, telemetry, health and rollback (feature `platform-deploy-live-traffic-and-health`) ----
//
// EVIDENCE CLASS: ADVISORY (fixture tier, developer uid). The Platform binary, its customer edge, its worker's
// monitor and Postgres are real. The provider is the fixture. The "customer application" behind a route is a thread of
// this test process that answers HTTP on a loopback port. The test writes that address to the upstream directory,
// which stands in for the relay the native server would supply. No real container, no real customer image, no
// real network and no native server were involved.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

/// A customer application stand-in: every request is answered `label|host|target`.
struct Workload {
    addr: SocketAddr,
}

fn workload(label: &str) -> Workload {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let label = label.to_string();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let label = label.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let target = text
                    .lines()
                    .next()
                    .and_then(|l| l.split(' ').nth(1))
                    .unwrap_or("?")
                    .to_string();
                let host = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("host:")
                            .map(|h| h.trim().to_string())
                    })
                    .unwrap_or_default();
                let body = format!("{label}|{host}|{target}");
                // Every forwarding header the application received, so a test can see what the edge let through.
                let seen = text
                    .lines()
                    .map(str::to_ascii_lowercase)
                    .filter(|l| l.starts_with("x-forwarded-") || l.starts_with("forwarded:"))
                    .collect::<Vec<_>>()
                    .join(";");
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Seen-Forwarded: {seen}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Workload { addr }
}

/// The operator's relay: the address behind a provider service.
fn publish_upstream(p: &Provider, service: &str, w: &Workload) {
    std::fs::write(p.upstreams.join(service), w.addr.to_string()).unwrap();
}

fn edge_addr(api: &Api) -> SocketAddr {
    std::fs::read_to_string(api._dir.0.join("data/deployments/edge.addr"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// `GET target` from the customer edge with `Host: host`. Answers the status and the body.
fn edge_get(api: &Api, host: &str, target: &str) -> (u16, String) {
    let (status, body, _) = edge_get_with(api, host, target, &[]);
    (status, body)
}

/// As [`edge_get`], with `extra` request headers. Answers the status, the body and the forwarding headers the
/// application saw (`X-Seen-Forwarded`, set by [`workload`]).
fn edge_get_with(
    api: &Api,
    host: &str,
    target: &str,
    extra: &[(&str, &str)],
) -> (u16, String, String) {
    let mut s = TcpStream::connect(edge_addr(api)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(
        s,
        "GET {target} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let seen = raw
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .starts_with("x-seen-forwarded:")
                .then(|| l["x-seen-forwarded:".len()..].trim())
        })
        .unwrap_or_default()
        .to_string();
    let status = raw
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or_default().to_string();
    (status, body, seen)
}

fn live_manifest(domain: &str) -> Value {
    let mut m = stateless(domain);
    m["services"][0]["egress"] = json!(["queue-api", "collector"]);
    m
}

/// Push `manifest`, file the deployment, and settle it. Answers the commit.
#[allow(clippy::too_many_arguments)]
fn deploy(
    api: &Api,
    p: &Provider,
    c: &Customer,
    key: &str,
    manifest: &Value,
    note: &str,
    artifact: &str,
) -> String {
    let sha = push_manifest(api, c, manifest, note);
    let f = file(api, p, c, key, &sha, artifact, Some("builder-1"), None);
    assert_eq!(
        settle(api, &c.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded",
        "{}",
        summary(api, &c.agent, &f.id)
    );
    sha
}

fn spec_env(p: &Provider, service: &str) -> Value {
    p.fixture.spec_json(service).unwrap()["env"].clone()
}

/// The ingest token and the OTLP endpoint a deployed service was told, from the provider's own spec.
fn telemetry_of(p: &Provider, service: &str) -> (String, String) {
    let env = spec_env(p, service);
    let headers = env["OTEL_EXPORTER_OTLP_HEADERS"]
        .as_str()
        .unwrap_or_else(|| panic!("{service} was told no telemetry endpoint: {env}"));
    let token = headers.split("Bearer%20").nth(1).unwrap().to_string();
    (
        env["OTEL_EXPORTER_OTLP_ENDPOINT"]
            .as_str()
            .unwrap()
            .to_string(),
        token,
    )
}

fn hex_id(len: usize) -> String {
    let mut s = String::new();
    while s.len() < len {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s.truncate(len);
    s
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

/// One OTLP/HTTP JSON export holding one span, posted as the deployed service with its own token.
fn emit_span(endpoint: &str, token: &str, trace: &str) -> Reply {
    let body = json!({ "resourceSpans": [{
        "resource": { "attributes": [] },
        "scopeSpans": [{ "scope": { "name": "test" }, "spans": [{
            "traceId": trace, "spanId": hex_id(16), "name": "shop.request", "kind": 2,
            "startTimeUnixNano": now_ns().to_string(), "endTimeUnixNano": (now_ns() + 1000).to_string(),
            "attributes": [],
        }]}]
    }]});
    call(
        &format!("{endpoint}/v1/traces"),
        "POST",
        token,
        None,
        Some(&body),
    )
}

fn app_health(api: &Api, a: &Customer, name: &str) -> Reply {
    get(
        api,
        &a.agent,
        &format!("/v1/projects/{}/applications/{name}/health", a.project),
    )
}

fn wait_health(api: &Api, a: &Customer, name: &str, want: &str, secs: u64) -> Value {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let r = app_health(api, a, name);
        if r.status == 200 && r.json()["status"] == want {
            return r.json();
        }
        assert!(
            std::time::Instant::now() < until,
            "timed out waiting for health {want}: {} {}",
            r.status,
            r.body
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn claim_file(api: &Api, domain: &str) -> Option<Value> {
    std::fs::read(
        api._dir
            .0
            .join("data/deployments/domains")
            .join(format!("{domain}.json")),
    )
    .ok()
    .map(|b| serde_json::from_slice(&b).unwrap())
}

fn route_suspended(route: &Value) -> bool {
    route.get("suspended").is_some_and(|v| !v.is_null())
}

/// Acceptance: a failed health check never leaves the new version serving.
fn rollback_acceptance(api: &Api, domain: &str, failed_service: &str) -> Result<(), String> {
    let route = route_file(api, domain).ok_or("the route is gone")?;
    if route["service"] == failed_service && !route_suspended(&route) {
        return Err(format!(
            "a failed health check left the new version serving: {route}"
        ));
    }
    Ok(())
}

/// Acceptance: a domain claim is released with its application.
fn release_acceptance(api: &Api, domain: &str) -> Result<(), String> {
    match claim_file(api, domain) {
        Some(c) => Err(format!(
            "the domain claim outlived its application and is still held: {c}"
        )),
        None => Ok(()),
    }
}

/// Acceptance: a tenant cannot read another tenant's telemetry.
fn telemetry_acceptance(api: &Api, reader: &Customer, trace: &str) -> Result<(), String> {
    let r = get(
        api,
        &reader.agent,
        &format!("/v1/projects/{}/telemetry/traces/{trace}", reader.project),
    );
    if r.status == 200 {
        return Err(format!("read another tenant's telemetry: {}", r.body));
    }
    Ok(())
}

/// Customer journey through the real Platform binary on real Postgres, two projects: deploy, carry traffic to the
/// route, enroll telemetry, read health, fail health and observe the rollback, remove an application and release
/// its domain, then remove a project. Advisory, fixture tier.
#[test]
fn live_traffic_telemetry_health_rollback_and_release_for_two_projects() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("live");
    let mut api = start_api_with(&pg, "deploy_live", &provider, None, true);
    let scratch = Dir::new("deploy_live");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    deploy(
        &api,
        &provider,
        &a,
        "la-1",
        &live_manifest(DOMAIN_A),
        "alpha 1",
        A1,
    );
    deploy(
        &api,
        &provider,
        &b,
        "lb-1",
        &live_manifest(DOMAIN_B),
        "bravo 1",
        A2,
    );
    let svc_a1 = route_file(&api, DOMAIN_A).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();
    let svc_b1 = route_file(&api, DOMAIN_B).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();

    // ---- Traffic reaches each route, and only its own. ----
    let (wa1, wb1) = (workload("a-v1"), workload("b-v1"));
    assert_eq!(
        edge_get(&api, DOMAIN_A, "/hello").0,
        502,
        "a promoted route with no upstream is a 502, not a guess"
    );
    publish_upstream(&provider, &svc_a1, &wa1);
    publish_upstream(&provider, &svc_b1, &wb1);
    assert_eq!(
        edge_get(&api, DOMAIN_A, "/hello?x=1"),
        (200, format!("a-v1|{DOMAIN_A}|/hello?x=1"))
    );
    assert_eq!(
        edge_get(&api, &format!("{DOMAIN_B}:8443"), "/orders"),
        (200, format!("b-v1|{DOMAIN_B}:8443|/orders"))
    );
    // The edge speaks for the client's address and host: a forged forwarding header never reaches the application.
    // The application sees the edge's own `x-forwarded-for` (the peer, here loopback) and `x-forwarded-host`, once
    // each, and no `forwarded` header. Defeat run: with the client's headers passed through again, the application
    // also saw `x-forwarded-for: 10.0.0.1`, and this assertion failed.
    let (status, _, seen) = edge_get_with(
        &api,
        DOMAIN_A,
        "/hello",
        &[
            ("X-Forwarded-For", "10.0.0.1"),
            ("X-Forwarded-Host", "evil.example.test"),
            ("X-Forwarded-Proto", "https"),
            ("Forwarded", "for=10.0.0.1;host=evil.example.test"),
        ],
    );
    assert_eq!(status, 200);
    assert_eq!(
        seen,
        format!("x-forwarded-host: {DOMAIN_A};x-forwarded-for: 127.0.0.1")
    );
    assert_eq!(edge_get(&api, "unknown.apps.example.test", "/").0, 404);
    assert_eq!(
        edge_get(&api, "127.0.0.1", "/").0,
        404,
        "an IP is no customer domain"
    );
    assert_eq!(
        edge_get(&api, "evil.example.test/../x", "/").0,
        400,
        "a bad Host is refused"
    );

    // ---- Telemetry: enrolled at start, scoped on the server, never across tenants. ----
    let (endpoint_a, token_a1) = telemetry_of(&provider, &svc_a1);
    assert!(endpoint_a.ends_with("/v1/telemetry"), "{endpoint_a}");
    let worker_a1 = svc_a1.replace("-api", "-worker");
    assert!(
        spec_env(&provider, &worker_a1)
            .get("OTEL_EXPORTER_OTLP_HEADERS")
            .is_none(),
        "a service that declared no collector egress gets no grant"
    );
    let rows = api
        .db
        .query(
            "select count(*)::text, min(token_hash) from telemetry_collectors
             where project_id = $1::uuid and revoked_at is null",
            &[Some(&a.project)],
        )
        .unwrap();
    assert_eq!(rows.rows[0][0].as_deref(), Some("1"));
    assert_ne!(
        rows.rows[0][1].as_deref(),
        Some(token_a1.as_str()),
        "only a hash is stored"
    );
    let (endpoint_b, token_b1) = telemetry_of(&provider, &svc_b1);
    let (trace_a, trace_b) = (hex_id(32), hex_id(32));
    assert_eq!(emit_span(&endpoint_a, &token_a1, &trace_a).status, 200);
    assert_eq!(emit_span(&endpoint_b, &token_b1, &trace_b).status, 200);
    let own = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/telemetry/traces/{trace_a}", a.project),
    );
    assert_eq!(own.status, 200, "{}", own.body);
    let span = &own.json()["spans"][0];
    assert_eq!(span["resource"]["tenant.id"], a.agent.tenant);
    assert_eq!(span["resource"]["project"], a.project);
    assert!(span["resource"]["fastenv.incarnation"].is_string());
    // B cannot read A's trace, by A's project or by its own, and A cannot read B's.
    for (reader, project, trace) in [
        (&b, &a.project, &trace_a),
        (&b, &b.project, &trace_a),
        (&a, &b.project, &trace_b),
        (&a, &a.project, &trace_b),
    ] {
        let r = get(
            &api,
            &reader.agent,
            &format!("/v1/projects/{project}/telemetry/traces/{trace}"),
        );
        assert_eq!(r.status, 404, "{}", r.body);
    }
    telemetry_acceptance(&api, &a, &trace_b).unwrap();
    telemetry_acceptance(&api, &b, &trace_a).unwrap();

    // ---- Health through the public API. ----
    let h = wait_health(&api, &a, "shop", "healthy", 30);
    assert_eq!(h["serving"]["generation"], 1);
    assert_eq!(h["domain"], DOMAIN_A);
    assert!(h["evidence"].as_str().unwrap().starts_with("advisory"));
    let listed = get(
        &api,
        &a.agent,
        &format!("/v1/projects/{}/applications", a.project),
    );
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert_eq!(listed.json()["applications"][0]["application"], "shop");
    assert_eq!(
        get(
            &api,
            &b.agent,
            &format!("/v1/projects/{}/applications/shop/health", a.project)
        )
        .status,
        404
    );
    assert_eq!(
        get(
            &api,
            &b.agent,
            &format!("/v1/projects/{}/applications", a.project)
        )
        .status,
        404
    );

    // ---- A second version, then it fails its health check. ----
    deploy(
        &api,
        &provider,
        &a,
        "la-2",
        &with_command(live_manifest(DOMAIN_A), &["/app", "serve", "v2"]),
        "alpha 2",
        A3,
    );
    let svc_a2 = route_file(&api, DOMAIN_A).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(svc_a2, svc_a1);
    let wa2 = workload("a-v2");
    publish_upstream(&provider, &svc_a2, &wa2);
    assert_eq!(
        edge_get(&api, DOMAIN_A, "/").1,
        format!("a-v2|{DOMAIN_A}|/")
    );
    assert_ne!(
        emit_span(&endpoint_a, &token_a1, &hex_id(32)).status,
        200,
        "the retired version's grant is revoked"
    );
    let (_, token_a2) = telemetry_of(&provider, &svc_a2);
    assert_eq!(emit_span(&endpoint_a, &token_a2, &hex_id(32)).status, 200);
    wait_health(&api, &a, "shop", "healthy", 30);

    provider
        .fixture
        .set_health(&svc_a2, melt_runtime::native_app::AppHealth::Unhealthy);
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let rolled = loop {
        let route = route_file(&api, DOMAIN_A).unwrap();
        let barred = route_suspended(&route) || route["generation"] != 2;
        let (_, body) = edge_get(&api, DOMAIN_A, "/");
        if barred {
            assert!(
                !body.starts_with("a-v2"),
                "the failed version served after the route was suspended: {route}"
            );
        }
        // The restored copy has a new service name, so the relay learns its address once the route names it.
        if route["generation"] == 1 {
            publish_upstream(&provider, route["service"].as_str().unwrap(), &wa1);
        }
        let h = app_health(&api, &a, "shop");
        if h.status == 200 && h.json()["status"] == "rolled_back" {
            break h.json();
        }
        assert!(std::time::Instant::now() < until, "no rollback: {}", h.body);
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(rolled["rollback"]["performed"], true);
    assert_eq!(rolled["rollback"]["from_generation"], 2);
    assert_eq!(rolled["rollback"]["to_generation"], 1);
    let route = route_file(&api, DOMAIN_A).unwrap();
    assert_eq!(route["generation"], 1);
    assert!(!route_suspended(&route));
    let restored = route["service"].as_str().unwrap().to_string();
    assert!(restored.contains("-g1r"), "{restored}");
    rollback_acceptance(&api, DOMAIN_A, &svc_a2).unwrap();
    assert_eq!(
        edge_get(&api, DOMAIN_A, "/").1,
        format!("a-v1|{DOMAIN_A}|/")
    );
    assert!(
        !provider.fixture.live().contains(&svc_a2),
        "the failed version was stopped: {:?}",
        provider.fixture.live()
    );
    assert_ne!(
        emit_span(&endpoint_a, &token_a2, &hex_id(32)).status,
        200,
        "the failed version's grant is revoked"
    );
    let (_, token_restored) = telemetry_of(&provider, &restored);
    assert_eq!(
        emit_span(&endpoint_a, &token_restored, &hex_id(32)).status,
        200
    );
    // The other project is untouched.
    assert_eq!(
        edge_get(&api, DOMAIN_B, "/").1,
        format!("b-v1|{DOMAIN_B}|/")
    );
    wait_health(&api, &b, "shop", "healthy", 30);

    // ---- Removing an application releases its domain. ----
    let del = |who: &Customer, project: &str, name: &str| {
        call(
            &format!("{}/v1/projects/{project}/applications/{name}", api.origin),
            "DELETE",
            &who.agent.token,
            None,
            None,
        )
    };
    assert_eq!(
        del(&b, &a.project, "shop").status,
        404,
        "another tenant cannot remove it"
    );
    assert!(claim_file(&api, DOMAIN_A).is_some());
    let removed = del(&a, &a.project, "shop");
    assert_eq!(removed.status, 200, "{}", removed.body);
    assert_eq!(removed.json()["removed"], true);
    assert_eq!(removed.json()["domain_released"], true);
    release_acceptance(&api, DOMAIN_A).unwrap();
    assert!(route_file(&api, DOMAIN_A).is_none());
    assert_eq!(edge_get(&api, DOMAIN_A, "/").0, 404);
    let live = provider.fixture.live();
    for s in [&svc_a1, &svc_a2, &restored] {
        assert!(!live.contains(s), "{s} still runs: {live:?}");
    }
    assert_ne!(
        emit_span(&endpoint_a, &token_restored, &hex_id(32)).status,
        200,
        "a removed application's grant is revoked"
    );
    assert_eq!(app_health(&api, &a, "shop").json()["status"], "removed");
    assert_eq!(
        del(&a, &a.project, "shop").status,
        200,
        "removal is idempotent"
    );
    assert_eq!(
        edge_get(&api, DOMAIN_B, "/").1,
        format!("b-v1|{DOMAIN_B}|/")
    );
    // The released domain can be claimed by another organisation.
    let mut other = live_manifest(DOMAIN_A);
    other["name"] = json!("other");
    deploy(&api, &provider, &b, "lb-2", &other, "bravo other", A4);
    assert_eq!(
        claim_file(&api, DOMAIN_A).unwrap()["tenant_id"],
        b.agent.tenant.as_str()
    );

    // ---- Removing a project releases its applications' domains. ----
    for table in [
        "repos",
        "service_requests",
        "source_snapshots",
        "service_request_results",
        "service_request_artifacts",
    ] {
        api.db
            .query(
                &format!("update {table} set project_id = null where project_id = $1::uuid"),
                &[Some(&b.project)],
            )
            .unwrap();
    }
    api.db
        .query(
            "delete from projects where project_id = $1::uuid",
            &[Some(&b.project)],
        )
        .unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while claim_file(&api, DOMAIN_B).is_some() || claim_file(&api, DOMAIN_A).is_some() {
        assert!(
            std::time::Instant::now() < until,
            "the removed project's claims were not released"
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(route_file(&api, DOMAIN_B).is_none());
    assert_eq!(edge_get(&api, DOMAIN_B, "/").0, 404);
    assert!(
        !provider.fixture.live().contains(&svc_b1),
        "the removed project's services were stopped"
    );
}

/// Defeat run: with `skip-post-promotion-rollback`, a version that fails its health checks keeps serving, and the
/// rollback acceptance fails.
#[test]
fn defeat_run_no_rollback_leaves_the_failed_version_serving() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("live-defeat-rb");
    let mut api = start_api_with(
        &pg,
        "deploy_live_defeat_rb",
        &provider,
        Some("skip-post-promotion-rollback"),
        true,
    );
    let scratch = Dir::new("deploy_live_defeat_rb");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    deploy(
        &api,
        &provider,
        &a,
        "la-1",
        &live_manifest(DOMAIN_A),
        "alpha 1",
        A1,
    );
    deploy(
        &api,
        &provider,
        &a,
        "la-2",
        &with_command(live_manifest(DOMAIN_A), &["/app", "serve", "v2"]),
        "alpha 2",
        A3,
    );
    let svc2 = route_file(&api, DOMAIN_A).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();
    provider
        .fixture
        .set_health(&svc2, melt_runtime::native_app::AppHealth::Unhealthy);
    let h = wait_health(&api, &a, "shop", "unhealthy", 60);
    assert!(h["consecutive_failures"].as_u64().unwrap() >= 2, "{h}");
    let verdict = rollback_acceptance(&api, DOMAIN_A, &svc2);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("left the new version serving")),
        "{verdict:?}"
    );
}

/// Defeat run: with `keep-domain-claim`, removing an application leaves its claim, and the release acceptance fails.
#[test]
fn defeat_run_a_kept_domain_claim_fails_release_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("live-defeat-claim");
    let mut api = start_api_with(
        &pg,
        "deploy_live_defeat_claim",
        &provider,
        Some("keep-domain-claim"),
        true,
    );
    let scratch = Dir::new("deploy_live_defeat_claim");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    deploy(
        &api,
        &provider,
        &a,
        "la-1",
        &live_manifest(DOMAIN_A),
        "alpha 1",
        A1,
    );
    let del = call(
        &format!("{}/v1/projects/{}/applications/shop", api.origin, a.project),
        "DELETE",
        &a.agent.token,
        None,
        None,
    );
    assert_eq!(del.status, 200, "{}", del.body);
    let verdict = release_acceptance(&api, DOMAIN_A);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("outlived its application")),
        "{verdict:?}"
    );
}

/// Defeat run: with `telemetry-query-any-tenant`, a tenant reads another tenant's span, and the telemetry
/// acceptance fails.
#[test]
fn defeat_run_a_cross_tenant_telemetry_read_fails_telemetry_acceptance() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("live-defeat-tel");
    let mut api = start_api_with(
        &pg,
        "deploy_live_defeat_tel",
        &provider,
        Some("telemetry-query-any-tenant"),
        true,
    );
    let scratch = Dir::new("deploy_live_defeat_tel");
    let a = customer(&api, &scratch);
    let b = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    prepay(&mut api, &b.agent.tenant, 10_000);
    deploy(
        &api,
        &provider,
        &a,
        "la-1",
        &live_manifest(DOMAIN_A),
        "alpha 1",
        A1,
    );
    deploy(
        &api,
        &provider,
        &b,
        "lb-1",
        &live_manifest(DOMAIN_B),
        "bravo 1",
        A2,
    );
    let svc_b = route_file(&api, DOMAIN_B).unwrap()["service"]
        .as_str()
        .unwrap()
        .to_string();
    let (endpoint, token) = telemetry_of(&provider, &svc_b);
    let trace = hex_id(32);
    assert_eq!(emit_span(&endpoint, &token, &trace).status, 200);
    let verdict = telemetry_acceptance(&api, &a, &trace);
    assert!(
        verdict
            .as_ref()
            .is_err_and(|e| e.contains("read another tenant's telemetry")),
        "{verdict:?}"
    );
}

// ---- Database credential, tenant volumes and the operator API (feature `platform-deploy-database-and-volumes`) ----
//
// EVIDENCE CLASS: ADVISORY (fixture tier, developer uid). The Platform binary, its operator API and Postgres are
// real. The provider is the fixture, so the credential activation and the volume mounts are the fixture's, not the
// native server's. Where the host cannot run the native server these are the only tier that runs, and they are
// labelled advisory. No real container, no real Postgres for the customer application and no native server ran.

use melt_runtime::native_job_fixture::Receipts;

/// A staging application whose database is the project's Postgres. `api` receives the credential. The master seed
/// job receives it too.
fn postgres_manifest(domain: &str, environment: &str) -> Value {
    let mut m = stateless(domain);
    m["environment"] = json!(environment);
    m["database"] = json!({
        "kind": "project-postgres", "services": ["api"], "schema_version": 1, "data_move": "none",
        "seed_command": ["/app", "exit", "0"],
    });
    m
}

/// The operator's token, minted by the bootstrap token.
fn operator_token(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        TOKEN,
        None,
        Some(&json!({"sub": "op-alice", "scopes": ["deploy:operate"]})),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["token"].as_str().unwrap().to_string()
}

fn operator_put(api: &Api, token: &str, artifact_hex: &str, what: &str, body: &Value) -> Reply {
    call(
        &format!(
            "{}/v1/operator/deployments/sha256:{artifact_hex}/{what}",
            api.origin
        ),
        "PUT",
        token,
        None,
        Some(body),
    )
}

fn operator_audit(api: &Api) -> Vec<Value> {
    let path = api
        ._dir
        .0
        .join("data")
        .join("deployments")
        .join("audit")
        .join("operator.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// File and settle a staging deployment with a project database. Answers the status and the summary.
fn postgres_deploy(
    pg: &TestPg,
    db: &str,
    provider: &Provider,
    defeat: Option<&str>,
) -> (String, String) {
    let mut api = start_api(pg, db, provider, defeat);
    let scratch = Dir::new(db);
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha = push_manifest(
        &api,
        &a,
        &postgres_manifest(DOMAIN_A, "staging"),
        "database",
    );
    let f = file(
        &api,
        provider,
        &a,
        "pg-1",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    let status = settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90);
    (status, summary(&api, &a.agent, &f.id))
}

#[test]
fn a_project_database_is_attached_with_an_activated_credential_and_seeded() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("pg-ok");
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Issue);
    let mut api = start_api(&pg, "deploy_pg_ok", &provider, None);
    let scratch = Dir::new("deploy_pg_ok");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let sha = push_manifest(
        &api,
        &a,
        &postgres_manifest(DOMAIN_A, "staging"),
        "database",
    );
    let f = file(
        &api,
        &provider,
        &a,
        "pg-1",
        &sha,
        A1,
        Some("builder-1"),
        None,
    );
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded",
        "{}",
        summary(&api, &a.agent, &f.id)
    );
    let effects = provider.fixture.effects();
    let seed_at = effects
        .iter()
        .position(|e| e.contains("-seed") && e.starts_with("activate:"))
        .expect("the seed job ran");
    let api_at = effects
        .iter()
        .position(|e| e.contains("-g1-api") && e.starts_with("activate:"))
        .unwrap();
    assert!(seed_at < api_at, "{effects:?}");
    let spec = |name: &str| provider.fixture.spec_json(name).unwrap();
    assert_eq!(
        spec(&service_named(&provider, 1, "api"))["credentials"]["mode"],
        "ccsd-proxy"
    );
    assert_eq!(
        spec(&service_named(&provider, 1, "worker"))["credentials"]["mode"],
        "none",
        "a service the manifest does not name gets no credential"
    );
    assert!(route_file(&api, DOMAIN_A).is_some());
}

#[test]
fn a_project_database_is_refused_by_name_where_the_provider_has_no_activation() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("pg-none");
    let (status, summary) = postgres_deploy(&pg, "deploy_pg_none", &provider, None);
    assert_eq!(status, "failed");
    assert!(
        summary.contains("deploy_unsupported_by_provider: database.project-postgres")
            && summary.contains("credentials.activation"),
        "{summary}"
    );
    assert!(provider.fixture.effects().is_empty(), "nothing started");
}

#[test]
fn an_activation_that_consumed_no_receipt_never_runs_the_service() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("pg-lie");
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Lie);
    let (status, summary) = postgres_deploy(&pg, "deploy_pg_lie", &provider, None);
    assert_eq!(status, "failed", "{summary}");
    assert!(provider.fixture.live().is_empty(), "no service ran");
}

/// Defeat run: with `skip-credential-receipt-check` the service runs although its activation consumed no receipt.
/// The shipped build fails the same deployment (the test above), so this run shows the journey test can fail.
#[test]
fn defeat_run_skipping_the_credential_receipt_runs_a_service_without_its_credential() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("pg-defeat");
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Lie);
    let (status, summary) = postgres_deploy(
        &pg,
        "deploy_pg_defeat",
        &provider,
        Some("skip-credential-receipt-check"),
    );
    assert_eq!(status, "succeeded", "{summary}");
    assert!(
        !provider.fixture.live().is_empty(),
        "the defeat ran a service with no credential"
    );
}

#[test]
fn the_operator_submits_provenance_and_approvals_and_a_production_promotion_needs_both() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("operator");
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Issue);
    let mut api = start_api(&pg, "deploy_operator", &provider, None);
    let scratch = Dir::new("deploy_operator");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let op = operator_token(&api);
    let sha = push_manifest(
        &api,
        &a,
        &postgres_manifest(DOMAIN_A, "production"),
        "production",
    );
    let f = file(&api, &provider, &a, "op-0", &sha, A1, None, None);
    let digest = manifest_digest(&api, &a.agent, &f.id);
    let statement =
        |builder: &str| signed_statement(&provider, A1, &a.agent.tenant, &sha, &digest, builder);

    // Authority: the customer's agent, and no token, cannot submit. Neither can a claimed agent name the scope.
    let r = operator_put(
        &api,
        &a.agent.token,
        A1,
        "provenance",
        &statement("builder-1"),
    );
    assert_eq!(r.status, 403, "{}", r.body);
    let r = operator_put(&api, "", A1, "provenance", &statement("builder-1"));
    assert!(matches!(r.status, 401 | 403), "{}", r.body);

    // A statement from a builder the operator does not trust is refused, and nothing is stored.
    let r = operator_put(&api, &op, A1, "provenance", &statement("builder-9"));
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(
        r.body.contains("provenance_untrusted_builder"),
        "{}",
        r.body
    );
    assert!(!provider.provenance.join(format!("{A1}.json")).exists());

    // A statement for another digest than the path names is refused.
    let r = operator_put(&api, &op, A2, "provenance", &statement("builder-1"));
    assert_eq!(r.status, 422, "{}", r.body);
    assert!(
        r.body.contains("provenance_artifact_mismatch"),
        "{}",
        r.body
    );

    // A good statement is stored.
    let r = operator_put(&api, &op, A1, "provenance", &statement("builder-1"));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["stored"], true);
    assert!(provider.provenance.join(format!("{A1}.json")).exists());

    // Without an approval the production promotion is refused before the provider is called.
    let f = file(&api, &provider, &a, "op-1", &sha, A1, None, None);
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 60),
        "failed"
    );
    assert_eq!(
        summary(&api, &a.agent, &f.id),
        "executor_refused_422: deploy_approval_refused: approval_missing"
    );
    assert!(provider.fixture.effects().is_empty());
    assert!(route_file(&api, DOMAIN_A).is_none());

    // An approval for another digest, an agent's approval and one without the cutover scope are refused.
    for (what, hex, kind, scopes) in [
        ("another digest", A2, TokenKind::User, vec!["cutover"]),
        ("an agent", A1, TokenKind::Agent, vec!["cutover"]),
        ("no cutover scope", A1, TokenKind::User, vec!["read"]),
    ] {
        let proof = approval_proof(&provider, hex, kind, &scopes, &format!("ap-{what}"));
        let r = operator_put(&api, &op, A1, "approval", &json!({"proof": proof}));
        assert_eq!(r.status, 422, "{what}: {}", r.body);
        assert!(
            !provider.approvals.join(format!("{A1}.proof")).exists(),
            "{what}"
        );
    }
    let r = operator_put(&api, &a.agent.token, A1, "approval", &json!({"proof": "x"}));
    assert_eq!(
        r.status, 403,
        "a customer cannot approve its own promotion: {}",
        r.body
    );

    // A valid approval is stored, and the promotion goes through.
    let proof = approval_proof(&provider, A1, TokenKind::User, &["cutover"], "ap-ok");
    let r = operator_put(&api, &op, A1, "approval", &json!({"proof": proof}));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["approver"], "op-alice");
    let f = file(&api, &provider, &a, "op-2", &sha, A1, None, None);
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded",
        "{}",
        summary(&api, &a.agent, &f.id)
    );
    assert!(route_file(&api, DOMAIN_A).is_some());

    // The audit trail names the operator and records the refusals too.
    let audit = operator_audit(&api);
    let accepted = |action: &str| {
        audit.iter().any(|l| {
            l["action"] == action && l["result"] == "accepted" && l["actor"] == "operator:op-alice"
        })
    };
    assert!(accepted("deploy.provenance.submit"), "{audit:?}");
    assert!(accepted("deploy.approval.submit"), "{audit:?}");
    assert!(audit.iter().any(|l| l["result"] == "refused"), "{audit:?}");
}

/// Defeat run: with `skip-promotion-approval` a production promotion needs no approval, so the operator journey
/// above, which expects the unapproved promotion to be refused, would fail.
#[test]
fn defeat_run_promotion_without_the_operators_approval_fails_the_operator_journey() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("operator-defeat");
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Issue);
    let mut api = start_api(
        &pg,
        "deploy_operator_defeat",
        &provider,
        Some("skip-promotion-approval"),
    );
    let scratch = Dir::new("deploy_operator_defeat");
    let a = customer(&api, &scratch);
    prepay(&mut api, &a.agent.tenant, 10_000);
    let op = operator_token(&api);
    let sha = push_manifest(
        &api,
        &a,
        &postgres_manifest(DOMAIN_A, "production"),
        "production",
    );
    let f = file(&api, &provider, &a, "op-0", &sha, A1, None, None);
    let digest = manifest_digest(&api, &a.agent, &f.id);
    let st = signed_statement(&provider, A1, &a.agent.tenant, &sha, &digest, "builder-1");
    assert_eq!(operator_put(&api, &op, A1, "provenance", &st).status, 200);
    let f = file(&api, &provider, &a, "op-1", &sha, A1, None, None);
    assert_eq!(
        settle(&api, &a.agent, &f.id, &["succeeded", "failed"], 90),
        "succeeded",
        "the defeat promoted without an approval"
    );
    assert!(route_file(&api, DOMAIN_A).is_some());
}
