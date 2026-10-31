//! Task requests on the native provider, end to end through the public API (`platform/docs/architecture.md`,
//! "Task requests on the native provider"; feature `platform-task-request-executor`).
//!
//! Real Postgres, the real Platform binary and its worker's dispatcher, the real `git` client, and the real
//! `melt_runtime::native_job::NativeJobs` wire client inside the worker. The provider is the stateful fixture
//! `melt_runtime::native_job_fixture::FixtureProvider`, served on a unix socket by this test process. EVIDENCE
//! CLASS: ADVISORY (fixture tier). No container ran, no real task image ran, and the real fastenv server was
//! not used. Output files a task writes are not collected because the native server mounts no output volume. A
//! credential mode that needs activation is refused as unsupported. Every claim is read back through the public
//! POST /v1/tasks, GET /v1/requests/:id, cancel, logs and artifact APIs.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The claim lease. It outlasts one dispatcher step.
const TTL: u64 = 20;
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "task-requests-{tag}-{}-{}",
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

/// The provider fixture, served on a unix socket for the worker, and the operator's task catalog.
struct Provider {
    fixture: FixtureProvider,
    socket: PathBuf,
    token: PathBuf,
    catalog: PathBuf,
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
            "tj{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("f.sock");
        let token = dir.join("job.token");
        let catalog = dir.join("catalog.json");
        std::fs::write(&token, "fixture-job-token\n").unwrap();
        let entry = |command: &str, deadline: u64, extra: &str| {
            format!(
                r#"{{"image_repository":"registry.example/task","image_digest":"sha256:{DIGEST}","profile":"native-worker",
                    "command":{command},"memory_bytes":268435456,"pids":64,"deadline_secs":{deadline},"egress":["queue-api"]{extra}}}"#
            )
        };
        std::fs::write(
            &catalog,
            format!(
                r#"{{"operations":{{"ok":{},"bad":{},"hang":{},"hang-short":{},"src":{},"cred":{}}}}}"#,
                entry(r#"["/task","exit","0"]"#, 30, ""),
                entry(r#"["/task","exit","3"]"#, 30, ""),
                entry(r#"["/task","hang"]"#, 600, ""),
                entry(r#"["/task","hang"]"#, 1, ""),
                entry(r#"["/task","hang"]"#, 30, r#","source_mount":"/workspace""#),
                entry(r#"["/task","hang"]"#, 30, r#","credentials_mode":"ccsd-proxy""#),
            ),
        )
        .unwrap();
        let fixture = FixtureProvider::new();
        serve(&socket, Arc::new(fixture.clone())).unwrap();
        Provider {
            fixture,
            socket,
            token,
            catalog,
            _dir: dir,
        }
    }
}

/// The Platform binary on `db` with its task executor on `provider`. `defeat` arms hooks, and only then is the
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
        .env("PLATFORM_DB_HOST", pg.host)
        .env("PLATFORM_DB_PORT", pg.port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", &pg.password)
        .env("PLATFORM_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
        .env("PLATFORM_TASK_CATALOG", &provider.catalog)
        .env("PLATFORM_TASK_FASTENV_SOCKET", &provider.socket)
        .env("PLATFORM_TASK_FASTENV_TOKEN_FILE", &provider.token)
        .env("PLATFORM_TASK_DEADLINE_GRACE_SECS", "3")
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
    let (child, port) = common::spawn_ready(&mut platform_cmd(pg, db, &data_dir, provider, defeat));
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
        .env("PLATFORM_DB_HOST", pg.host)
        .env("PLATFORM_DB_PORT", pg.port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", &pg.password)
        .env("PLATFORM_DB_NAME", db)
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

fn dispatch(api: &Api, a: &Agent, id: &str) -> Value {
    let r = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        &a.token,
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

/// A tenant with a project whose task service is on, and its repository `app` with one pushed commit. Answers the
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
        &format!("{}/v1/projects/{pid}/enable", api.origin),
        "POST",
        &a.token,
        None,
        Some(&json!({ "service": "task" })),
    );
    assert_eq!(en.status, 200, "{}", en.body);
    let dir = scratch.0.join(format!("app-{}", &a.tenant[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    git_ok(None, &dir, &["init", "-q", "-b", "main"]);
    let sha = commit_and_push(api, a, &dir, readme);
    (dir, sha)
}

// ---- Tasks ----

/// `POST /v1/tasks`, the public task request.
fn submit_task(api: &Api, a: &Agent, key: &str, sha: &str, operation: &str) -> Reply {
    call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        &a.token,
        Some(key),
        Some(&json!({ "repository": "app", "commit_sha": sha, "operation": operation })),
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

fn tenant_with_task_project(api: &Api, scratch: &Dir, readme: &str) -> (Agent, String) {
    let a = claim(&api.origin);
    let (_, sha) = tenant_with_app(api, &a, scratch, readme);
    (a, sha)
}

/// Criterion legacy-1 and the test plan: two projects file tasks through the public API. Each runs as a job on the
/// provider, never in the API process. The result, the log and the artifacts are read back through the public API,
/// a task that exits non-zero fails with its code, the run is billed once, and neither project can read the other's
/// request, log or artifact. The provider received the catalog's profile, bounds and endpoint, and no secret.
#[test]
fn two_projects_run_tasks_through_the_public_api_and_cannot_read_each_other() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("journey");
    let mut api = start_api(&pg, "task_journey", &provider, None);
    let scratch = Dir::new("task_journey");
    let (a, sha_a) = tenant_with_task_project(&api, &scratch, "alpha\n");
    let (b, sha_b) = tenant_with_task_project(&api, &scratch, "bravo\n");
    prepay(&mut api, &a.tenant, 10_000);
    prepay(&mut api, &b.tenant, 10_000);

    // Filing a task runs nothing. Only the dispatch path reaches the provider.
    let (ida, opa, usage_a) = filed(submit_task(&api, &a, "ta-1", &sha_a, "ok"));
    assert!(
        provider.fixture.services().is_empty(),
        "filing starts no job"
    );
    let (idb, opb, usage_b) = filed(submit_task(&api, &b, "tb-1", &sha_b, "bad"));
    assert_eq!(
        settle(&api, &a, &ida, &["succeeded", "failed"], 60),
        "succeeded"
    );
    assert_eq!(
        settle(&api, &b, &idb, &["succeeded", "failed"], 60),
        "failed"
    );

    // The provider ran two separate jobs, each under the catalog's bounds, with no tenant secret.
    assert_eq!(provider.fixture.services().len(), 2);
    for op in [&opa, &opb] {
        let spec = provider.fixture.spec_json(op).unwrap();
        assert_eq!(spec["profile"], "native-worker");
        assert_eq!(spec["tier"], "grant");
        assert_eq!(spec["credentials"]["mode"], "none");
        assert_eq!(spec["network"]["egress"], json!(["queue-api"]));
        assert_eq!(spec["network"]["ingress"], json!([]));
        assert_eq!(spec["limits"]["wall_clock_secs"], 30);
        let env = spec["env"].to_string();
        assert!(
            !env.contains(TOKEN) && !env.contains(&a.token) && !env.contains(&b.token),
            "{env}"
        );
        assert!(
            !env.contains(&a.tenant) && !env.contains(&b.tenant),
            "{env}"
        );
    }
    assert_ne!(
        provider.fixture.spec_json(&opa).unwrap()["env"]["PLATFORM_COMMIT_SHA"],
        provider.fixture.spec_json(&opb).unwrap()["env"]["PLATFORM_COMMIT_SHA"]
    );

    // Project A's result, log and artifacts.
    let res = get(&api, &a, &format!("/v1/requests/{ida}/results")).json();
    assert_eq!(res["status"], "succeeded", "{res}");
    assert_eq!(res["incarnation"], opa.as_str());
    let logs = get(&api, &a, &format!("/v1/requests/{ida}/logs"));
    assert_eq!(logs.status, 200, "{}", logs.body);
    assert!(
        logs.body.contains(&format!("task {opa} exit 0")),
        "{}",
        logs.body
    );
    let out = get(
        &api,
        &a,
        &format!("/v1/requests/{ida}/artifacts/task-result.json"),
    );
    assert_eq!(out.status, 200, "{}", out.body);
    let out = out.json();
    assert_eq!(out["exit"]["code"], 0);
    assert_eq!(out["commit_sha"], sha_a.as_str());
    assert_eq!(out["output_files"], "unsupported");
    assert_eq!(billed(&mut api, &usage_a), 1);
    dispatch(&api, &a, &ida);
    assert_eq!(
        billed(&mut api, &usage_a),
        1,
        "another step bills nothing more"
    );

    // Project B's failed task names the observed exit, publishes its log, and is not billed.
    let res = get(&api, &b, &format!("/v1/requests/{idb}/results")).json();
    assert_eq!(res["status"], "failed", "{res}");
    assert_eq!(res["summary"], "task_exit_nonzero: 3", "{res}");
    assert_eq!(billed(&mut api, &usage_b), 0);

    // Denied peer access: B reads none of A's request, results, log or artifacts, and the answers are the 404 of a
    // request that does not exist.
    for path in [
        format!("/v1/requests/{ida}"),
        format!("/v1/requests/{ida}/results"),
        format!("/v1/requests/{ida}/logs"),
        format!("/v1/requests/{ida}/artifacts/task-result.json"),
    ] {
        let r = get(&api, &b, &path);
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    assert_eq!(cancel(&api, &b, &ida).status, 404);

    // Denied secret and image access: a body cannot name an image, an env, a secret or a tenant.
    for extra in [
        json!({"image": "evil@sha256:00"}),
        json!({"env": {"TOKEN": "x"}}),
        json!({"secret": "x"}),
        json!({"tenant_id": a.tenant}),
    ] {
        let mut body = json!({ "repository": "app", "commit_sha": sha_b, "operation": "ok" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = call(
            &format!("{}/v1/tasks", api.origin),
            "POST",
            &b.token,
            Some("tb-x"),
            Some(&body),
        );
        assert_eq!(r.status, 400, "{}", r.body);
    }
    // An operation the catalog lacks fails at the executor, and nothing starts for it.
    let before = provider.fixture.services().len();
    let (idu, _, _) = filed(submit_task(
        &api,
        &b,
        "tb-unknown",
        &sha_b,
        "not-in-the-catalog",
    ));
    assert_eq!(settle(&api, &b, &idu, &["failed"], 30), "failed");
    let res = get(&api, &b, &format!("/v1/requests/{idu}/results")).json();
    assert!(
        res["summary"]
            .as_str()
            .unwrap()
            .contains("unknown_task_operation"),
        "{res}"
    );
    assert_eq!(provider.fixture.services().len(), before);
}

/// The test plan: a task past its deadline and a canceled task each end with no child left on the provider.
/// A task that needs what the provider has not proven is refused as unsupported and starts nothing.
#[test]
fn expiry_cancel_and_unsupported_requests_leave_no_child() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("expiry");
    let mut api = start_api(&pg, "task_expiry", &provider, None);
    let scratch = Dir::new("task_expiry");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    // The deadline: the provider's own kill after the task's wall-clock bound.
    let (id, op, usage) = filed(submit_task(&api, &a, "t-deadline", &sha, "hang-short"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    assert_eq!(
        provider.fixture.live(),
        vec![op.clone()],
        "the child runs on the provider"
    );
    std::thread::sleep(Duration::from_secs(2));
    provider.fixture.expire_deadline(&op);
    assert_eq!(settle(&api, &a, &id, &["failed"], 30), "failed");
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["summary"], "task_deadline_exceeded", "{res}");
    assert_eq!(billed(&mut api, &usage), 0);
    assert!(provider.fixture.live().is_empty());

    // The backstop: a provider that never kills the task is stopped by its exact incarnation after the grace.
    let (id, op, _) = filed(submit_task(&api, &a, "t-backstop", &sha, "hang-short"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    assert_eq!(settle(&api, &a, &id, &["failed"], 60), "failed");
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["summary"], "task_deadline_exceeded", "{res}");
    assert!(
        !provider.fixture.live().contains(&op),
        "the timed-out child is gone"
    );

    // Cancel: the exact child is stopped, and the request ends only once the provider shows nothing alive.
    let (id, op, usage) = filed(submit_task(&api, &a, "t-cancel", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    let c = cancel(&api, &a, &id);
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 60);
    assert!(status == "interrupted" || status == "canceled", "{status}");
    assert!(
        provider.fixture.live().is_empty(),
        "no child survives a cancel"
    );
    assert!(provider.fixture.effects().contains(&format!("stop:{op}")));
    assert_eq!(billed(&mut api, &usage), 0);

    // Unsupported: a source volume the native server does not mount yet, and a credential mode that needs an
    // activation this client does not run. Neither starts a job, and each is named in the result.
    provider.fixture.refuse_volumes(true);
    let before = provider.fixture.services().len();
    for (key, operation, needle) in [
        ("t-src", "src", "job-root-and-volume-mounts"),
        ("t-cred", "cred", "credentials.activation"),
    ] {
        let (id, _, _) = filed(submit_task(&api, &a, key, &sha, operation));
        assert_eq!(settle(&api, &a, &id, &["failed"], 30), "failed");
        let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
        let summary = res["summary"].as_str().unwrap();
        assert!(
            summary.contains("task_unsupported_by_provider") && summary.contains(needle),
            "{res}"
        );
    }
    assert_eq!(provider.fixture.services().len(), before);
}

/// The test plan: recovery. The worker dies while a task runs. A restart finds the same job by the same operation
/// ID, starts nothing twice, and publishes the outcome once.
#[test]
fn a_restart_during_a_task_finds_the_same_job_and_publishes_once() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("recover");
    let mut api = start_api(&pg, "task_recover", &provider, None);
    let scratch = Dir::new("task_recover");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    let (id, op, usage) = filed(submit_task(&api, &a, "t-recover", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    restart(&pg, "task_recover", &provider, &mut api);
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    provider.fixture.finish(&op, 0);
    assert_eq!(settle(&api, &a, &id, &["succeeded"], 60), "succeeded");
    let creates = provider
        .fixture
        .effects()
        .iter()
        .filter(|e| e.starts_with("create:"))
        .count();
    assert_eq!(creates, 1, "the restart started nothing twice");
    assert_eq!(billed(&mut api, &usage), 1);
    dispatch(&api, &a, &id);
    assert_eq!(billed(&mut api, &usage), 1);
}

/// Defeat run: a provider that acknowledges a stop and leaves the child running (the leftover child after a
/// timeout or a cancel). The journey assertions above, a terminal request and an empty provider, fail here: the
/// request never reaches a terminal status, and the child is still listed.
#[test]
fn defeat_run_a_child_left_after_cancel_keeps_the_request_open_and_the_child_listed() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat");
    let mut api = start_api(&pg, "task_defeat", &provider, None);
    let scratch = Dir::new("task_defeat");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    provider.fixture.ignore_stop(true);
    let (id, op, usage) = filed(submit_task(&api, &a, "t-defeat", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    let c = cancel(&api, &a, &id);
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 8);
    assert!(
        status != "interrupted" && status != "canceled",
        "a surviving child must keep the cancel open, got {status}"
    );
    assert_eq!(provider.fixture.live(), vec![op.clone()]);
    assert_eq!(billed(&mut api, &usage), 0);
    // Once the provider really ends the child, the cancel closes.
    provider.fixture.ignore_stop(false);
    provider.fixture.expire_deadline(&op);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 60);
    assert!(status == "interrupted" || status == "canceled", "{status}");
}

/// Defeat run: the defeat build with `weaken-task-profile` armed starts the job under a weaker profile than the
/// catalog names. The profile assertion the journey makes (`spec["profile"] == "native-worker"`) fails on it, so
/// that assertion is load-bearing.
#[test]
fn defeat_run_a_weakened_task_profile_reaches_the_provider() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-profile");
    let mut api = start_api(
        &pg,
        "task_defeat_profile",
        &provider,
        Some("weaken-task-profile"),
    );
    let scratch = Dir::new("task_defeat_profile");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);
    let (id, op, _) = filed(submit_task(&api, &a, "t-weak", &sha, "ok"));
    assert_eq!(
        settle(&api, &a, &id, &["succeeded", "failed"], 60),
        "succeeded"
    );
    let spec = provider.fixture.spec_json(&op).unwrap();
    assert_ne!(
        spec["profile"], "native-worker",
        "the defeat weakened the profile"
    );
    assert_eq!(spec["profile"], "native-service");
}
