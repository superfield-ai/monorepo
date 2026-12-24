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
use melt_runtime::native_job_fixture::{
    serve_controlled, FixtureProvider, Receipts, ServerControl,
};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The claim lease. It outlasts one dispatcher step.
const TTL: u64 = 20;
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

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
    /// The native server's volume directory, and a host file no job may publish.
    volumes: PathBuf,
    secret: PathBuf,
    /// Drops the open connections, as a restarted server would.
    control: ServerControl,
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
        let volumes = dir.join("vols");
        std::fs::create_dir_all(&volumes).unwrap();
        let secret = dir.join("host-secret.txt");
        std::fs::write(&secret, "TOP-SECRET-HOST\n").unwrap();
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
                r#"{{"operations":{{"ok":{},"bad":{},"hang":{},"hang-short":{},"src":{},"cred":{},"srcok":{},"outok":{},"outlink":{},"credok":{},"filemode":{},"credhang":{}}}}}"#,
                entry(r#"["/task","exit","0"]"#, 30, ""),
                entry(r#"["/task","exit","3"]"#, 30, ""),
                entry(r#"["/task","hang"]"#, 600, ""),
                entry(r#"["/task","hang"]"#, 1, ""),
                entry(r#"["/task","hang"]"#, 30, r#","source_mount":"/workspace""#),
                entry(r#"["/task","hang"]"#, 30, r#","credentials_mode":"ccsd-proxy""#),
                entry(
                    r#"["/task","verify-source","README.md"]"#,
                    30,
                    r#","source_mount":"/workspace""#
                ),
                entry(
                    r#"["/task","write","result.txt","hello-out"]"#,
                    30,
                    r#","output_mount":"/out""#
                ),
                entry(
                    &format!(r#"["/task","link","leak.txt","{}"]"#, secret.display()),
                    30,
                    r#","output_mount":"/out""#
                ),
                entry(
                    r#"["/task","use-credential"]"#,
                    30,
                    r#","credentials_mode":"ccsd-proxy""#
                ),
                entry(
                    r#"["/task","use-credential"]"#,
                    30,
                    r#","credentials_mode":"file""#
                ),
                entry(
                    r#"["/task","hang"]"#,
                    600,
                    r#","credentials_mode":"ccsd-proxy""#
                ),
            ),
        )
        .unwrap();
        let fixture = FixtureProvider::new();
        fixture.set_volume_root(&volumes);
        // The worker reads the capabilities once, when it connects, so the modes are declared here.
        fixture.set_credential_modes(&["none", "file", "ccsd-proxy"]);
        let control = serve_controlled(&socket, Arc::new(fixture.clone())).unwrap();
        Provider {
            fixture,
            socket,
            token,
            catalog,
            volumes,
            secret,
            control,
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
    let mut cmd = platform_base(pg, db, data_dir, defeat);
    cmd.env("PLATFORM_TASK_CATALOG", &provider.catalog)
        .env("PLATFORM_TASK_FASTENV_SOCKET", &provider.socket)
        .env("PLATFORM_TASK_FASTENV_TOKEN_FILE", &provider.token)
        .env("PLATFORM_TASK_VOLUME_ROOT", &provider.volumes);
    cmd
}

/// The Platform binary on `db`, with no task provider named.
fn platform_base(pg: &TestPg, db: &str, data_dir: &Path, defeat: Option<&str>) -> Command {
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
    start_api_with(pg, db, &|data_dir| {
        platform_cmd(pg, db, data_dir, provider, defeat)
    })
}

/// As `start_api`, with the Platform command built by `mk` from the data directory.
fn start_api_with(pg: &TestPg, db: &str, mk: &dyn Fn(&Path) -> Command) -> Api {
    let dir = Dir::new(db);
    let data_dir = dir.0.join("data");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = mk(&data_dir).arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    load_prices(pg, db, &dir);
    let (child, port) = common::spawn_ready(&mut mk(&data_dir));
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

/// The operator's token: only the bootstrap token mints `dispatch:operate`, and no customer session holds it.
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

/// One dispatcher step for `id`, taken by the operator. The member only reads the record.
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
        &format!("{}/v1/projects/{pid}/services/task/enable", api.origin),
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

/// Review finding PLAT-N-1 (feature `platform-remove-caller-as-executor-routes`), on the real binary: a member files
/// a task and the dispatcher hands it to the provider. While it runs, the member tries to end it with its own result
/// through every caller-as-executor route. Each is refused, the request stays `running` with its dispatch record
/// `submitted`, no result is recorded, and nothing is billed. Only the dispatcher publishes a task's result.
#[test]
fn a_member_cannot_publish_the_result_of_its_own_running_task() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("caller_result");
    let mut api = start_api(&pg, "task_caller_result", &provider, None);
    let scratch = Dir::new("task_caller_result");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    let (id, op, usage) = filed(submit_task(&api, &a, "t-own-result", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    assert_eq!(
        provider.fixture.live(),
        vec![op.clone()],
        "the provider runs it"
    );

    let forged = json!({ "status": "failed", "logs": "" });
    for path in ["results", "publish"] {
        let r = call(
            &format!("{}/v1/requests/{id}/{path}", api.origin),
            "POST",
            &a.token,
            None,
            Some(&forged),
        );
        assert!(
            r.status == 404 || r.status == 405,
            "POST /{path} by the member: {} {}",
            r.status,
            r.body
        );
    }
    let put = ureq::put(&format!(
        "{}/v1/requests/{id}/artifacts/forged.json",
        api.origin
    ))
    .set("Authorization", &format!("Bearer {}", a.token))
    .set("Content-Type", "application/json")
    .send_string("{}");
    let put_status = match put {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(e) => panic!("PUT artifact: {e}"),
    };
    assert!(
        put_status == 404 || put_status == 405,
        "PUT artifact: {put_status}"
    );
    for (path, body) in [
        (
            "artifacts",
            json!({ "name": "forged.json", "content_base64": "e30=" }),
        ),
        ("usage", json!({ "quantity": 1 })),
        ("execute", json!({})),
    ] {
        let r = call(
            &format!("{}/v1/requests/{id}/{path}", api.origin),
            "POST",
            &a.token,
            None,
            Some(&body),
        );
        assert!(
            r.status == 404 || r.status == 405,
            "POST /{path} by the member: {} {}",
            r.status,
            r.body
        );
    }
    // The member cannot step the dispatcher either: that is the operator's call.
    let step = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        &a.token,
        None,
        None,
    );
    assert_eq!(step.status, 403, "{}", step.body);

    // Nothing moved: still running, still submitted, no result, no bill, the job still alive on the provider.
    let doc = request(&api, &a, &id);
    assert_eq!(doc["status"], "running", "{doc}");
    let rec = get(&api, &a, &format!("/v1/requests/{id}/dispatch")).json();
    assert_eq!(rec["status"], "submitted", "{rec}");
    let res = get(&api, &a, &format!("/v1/requests/{id}/results"));
    assert_ne!(res.status, 200, "no result is recorded: {}", res.body);
    assert_eq!(billed(&mut api, &usage), 0);
    assert_eq!(provider.fixture.live(), vec![op.clone()]);

    // Clean up through the real path: a cancel stops the exact child.
    let c = cancel(&api, &a, &id);
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 60);
    assert!(status == "interrupted" || status == "canceled", "{status}");
}

/// Review finding PLAT-N-1, the billing half: a task's usage comes only from the dispatcher's completion. When the
/// provider finishes the task, the dispatcher records its result and exactly one usage-ledger row under the identity
/// admission pinned. Another operator step changes nothing.
#[test]
fn the_dispatcher_completing_a_task_writes_exactly_one_usage_row() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("one_usage");
    let mut api = start_api(&pg, "task_one_usage", &provider, None);
    let scratch = Dir::new("task_one_usage");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    let (id, op, usage) = filed(submit_task(&api, &a, "t-one-usage", &sha, "ok"));
    assert_eq!(billed(&mut api, &usage), 0, "filing bills nothing");
    assert_eq!(
        settle(&api, &a, &id, &["succeeded", "failed"], 60),
        "succeeded"
    );
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["status"], "succeeded", "{res}");
    assert_eq!(res["incarnation"], op.as_str());
    assert_eq!(billed(&mut api, &usage), 1);
    let rec = dispatch(&api, &a, &id);
    assert_eq!(rec["status"], "succeeded", "{rec}");
    assert_eq!(
        billed(&mut api, &usage),
        1,
        "a later step bills nothing more"
    );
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

// ---- Native real run: volumes, credentials, reconnect ----

/// The volume directories the native server holds right now (staged sources and output volumes).
/// Settle the request and assert it is `want`, showing the result when it is not.
fn settle_is(api: &Api, a: &Agent, id: &str, want: &str) {
    let got = settle(api, a, id, &["succeeded", "failed"], 60);
    let res = get(api, a, &format!("/v1/requests/{id}/results")).body;
    assert_eq!(got, want, "{res}");
}

fn volume_dirs(provider: &Provider) -> Vec<String> {
    std::fs::read_dir(&provider.volumes)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect()
}

/// Criterion legacy-1, the fixture tier (advisory): the pinned source reaches the job through a read-only volume,
/// a file the task writes comes back as an artifact of its own request only, the volumes are gone afterwards, and
/// a launcher that mounts no volume is refused by name. The output fence refuses a symlink to a host file.
#[test]
fn source_is_delivered_and_output_files_are_collected_for_two_projects() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("volumes");
    let mut api = start_api(&pg, "task_volumes", &provider, None);
    let scratch = Dir::new("task_volumes");
    let (a, sha_a) = tenant_with_task_project(&api, &scratch, "alpha\n");
    let (b, sha_b) = tenant_with_task_project(&api, &scratch, "bravo\n");
    prepay(&mut api, &a.tenant, 10_000);
    prepay(&mut api, &b.tenant, 10_000);

    // Source delivery: each job reads its own tenant's pinned README from the read-only volume.
    let (ida, opa, _) = filed(submit_task(&api, &a, "va-1", &sha_a, "srcok"));
    let (idb, opb, _) = filed(submit_task(&api, &b, "vb-1", &sha_b, "srcok"));
    settle_is(&api, &a, &ida, "succeeded");
    settle_is(&api, &b, &idb, "succeeded");
    let la = get(&api, &a, &format!("/v1/requests/{ida}/logs")).body;
    let lb = get(&api, &b, &format!("/v1/requests/{idb}/logs")).body;
    assert!(la.contains("source README.md: alpha"), "{la}");
    assert!(lb.contains("source README.md: bravo"), "{lb}");
    assert!(!la.contains("bravo") && !lb.contains("alpha"));
    for op in [&opa, &opb] {
        let vols = provider.fixture.spec_json(op).unwrap()["volumes"].clone();
        assert_eq!(vols.as_array().unwrap().len(), 1, "{vols}");
        assert_eq!(vols[0]["read_only"], true);
        assert_eq!(vols[0]["path"], "/workspace");
    }
    let src_a = provider.fixture.spec_json(&opa).unwrap()["volumes"][0]["name"].clone();
    let src_b = provider.fixture.spec_json(&opb).unwrap()["volumes"][0]["name"].clone();
    assert_ne!(src_a, src_b, "no volume is shared across tenants");

    // Output collection: the file the task wrote is an artifact of its own request.
    let (ido, opo, usage) = filed(submit_task(&api, &a, "va-out", &sha_a, "outok"));
    settle_is(&api, &a, &ido, "succeeded");
    let vols = provider.fixture.spec_json(&opo).unwrap()["volumes"].clone();
    assert_eq!(vols[0]["read_only"], false, "{vols}");
    assert_eq!(vols[0]["path"], "/out");
    let out = get(
        &api,
        &a,
        &format!("/v1/requests/{ido}/artifacts/output.result.txt"),
    );
    assert_eq!(out.status, 200, "{}", out.body);
    assert_eq!(out.body, "hello-out");
    let res = get(
        &api,
        &a,
        &format!("/v1/requests/{ido}/artifacts/task-result.json"),
    )
    .json();
    assert_eq!(
        res["output_files"]["collected"][0]["name"], "output.result.txt",
        "{res}"
    );
    assert_eq!(
        get(
            &api,
            &b,
            &format!("/v1/requests/{ido}/artifacts/output.result.txt")
        )
        .status,
        404,
        "another project reads none of the output"
    );
    assert_eq!(billed(&mut api, &usage), 1);
    assert!(
        volume_dirs(&provider).is_empty(),
        "staged and output volumes are removed: {:?}",
        volume_dirs(&provider)
    );

    // The fence: a symlink to a host file is refused, and the file is published nowhere.
    let (idl, _, usage) = filed(submit_task(&api, &a, "va-link", &sha_a, "outlink"));
    settle_is(&api, &a, &idl, "failed");
    let res = get(&api, &a, &format!("/v1/requests/{idl}/results")).json();
    assert!(
        res["summary"]
            .as_str()
            .unwrap()
            .contains("task_output_refused"),
        "{res}"
    );
    let leak = get(
        &api,
        &a,
        &format!("/v1/requests/{idl}/artifacts/output.leak.txt"),
    );
    assert_eq!(leak.status, 404, "{}", leak.body);
    assert!(!leak.body.contains("TOP-SECRET-HOST"));
    assert_eq!(billed(&mut api, &usage), 0);

    // What the installed launcher cannot do is refused by name.
    provider.fixture.refuse_volumes(true);
    let (idr, _, _) = filed(submit_task(&api, &a, "va-refuse", &sha_a, "outok"));
    assert_eq!(settle(&api, &a, &idr, &["failed"], 30), "failed");
    let res = get(&api, &a, &format!("/v1/requests/{idr}/results")).json();
    let summary = res["summary"].as_str().unwrap();
    assert!(
        summary.contains("task_unsupported_by_provider")
            && summary.contains("job-root-and-volume-mounts"),
        "{res}"
    );
    assert!(
        volume_dirs(&provider).is_empty(),
        "a refused job leaves no volume"
    );
}

/// Criterion legacy-2, the fixture tier (advisory): `file` and `ccsd-proxy` run only with a consumed receipt, the
/// task uses its credential at once, and a provider that cannot deliver a receipt (the version 1 wire) or that lies
/// about one starts nothing. Peers and secrets stay refused.
#[test]
fn credential_modes_run_only_with_a_consumed_receipt() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("creds");
    let mut api = start_api(&pg, "task_creds", &provider, None);
    let scratch = Dir::new("task_creds");
    let (a, sha_a) = tenant_with_task_project(&api, &scratch, "alpha\n");
    let (b, _) = tenant_with_task_project(&api, &scratch, "bravo\n");
    prepay(&mut api, &a.tenant, 10_000);

    // The version 1 wire delivers no receipt: refused by name, nothing left prepared.
    provider
        .fixture
        .set_credential_modes(&["none", "file", "ccsd-proxy"]);
    let (id, _, _) = filed(submit_task(&api, &a, "c-withheld", &sha_a, "credok"));
    assert_eq!(settle(&api, &a, &id, &["failed"], 30), "failed");
    let summary = get(&api, &a, &format!("/v1/requests/{id}/results")).json()["summary"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(summary.contains("credentials.activation"), "{summary}");
    assert!(provider.fixture.live().is_empty());

    // A provider that activates with no receipt and says so: stopped, unsupported, never ran its task.
    provider.fixture.set_receipts(Receipts::Lie);
    let (id, _, _) = filed(submit_task(&api, &a, "c-lie", &sha_a, "credok"));
    assert_eq!(settle(&api, &a, &id, &["failed"], 30), "failed");
    let summary = get(&api, &a, &format!("/v1/requests/{id}/results")).json()["summary"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(summary.contains("credentials.activation"), "{summary}");
    assert!(provider.fixture.live().is_empty());

    // Immediate credential use under both modes, with a receipt consumed at activation.
    provider.fixture.set_receipts(Receipts::Issue);
    for (key, op_name, mode) in [
        ("c-proxy", "credok", "ccsd-proxy"),
        ("c-file", "filemode", "file"),
    ] {
        let (id, op, usage) = filed(submit_task(&api, &a, key, &sha_a, op_name));
        assert_eq!(
            settle(&api, &a, &id, &["succeeded", "failed"], 60),
            "succeeded",
            "{mode}"
        );
        let spec = provider.fixture.spec_json(&op).unwrap();
        assert_eq!(spec["credentials"]["mode"], mode);
        let env = spec["env"].to_string();
        assert!(
            !env.contains(TOKEN) && !env.contains(&a.token) && !env.contains(&a.tenant),
            "{env}"
        );
        let logs = get(&api, &a, &format!("/v1/requests/{id}/logs")).body;
        assert!(logs.contains("used its credential"), "{logs}");
        let res = get(
            &api,
            &a,
            &format!("/v1/requests/{id}/artifacts/task-result.json"),
        )
        .json();
        assert_eq!(res["credentials_mode"], mode);
        assert_eq!(res["credential_receipt_consumed"], true);
        assert_eq!(billed(&mut api, &usage), 1);
        // Denied peer access.
        assert_eq!(
            get(&api, &b, &format!("/v1/requests/{id}/results")).status,
            404
        );
        assert_eq!(
            get(&api, &b, &format!("/v1/requests/{id}/logs")).status,
            404
        );
    }

    // Cancel of a credentialed job that is running: the grant is listed until the child ends.
    let (id, op, _) = filed(submit_task(&api, &a, "c-hang", &sha_a, "credhang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    provider.fixture.ignore_stop(true);
    let c = cancel(&api, &a, &id);
    assert!(c.status == 202 || c.status == 200, "{}", c.body);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 8);
    assert!(status != "interrupted" && status != "canceled", "{status}");
    provider.fixture.ignore_stop(false);
    provider.fixture.expire_deadline(&op);
    let status = settle(&api, &a, &id, &["interrupted", "canceled"], 60);
    assert!(status == "interrupted" || status == "canceled", "{status}");
}

/// Criterion legacy-3, the fixture tier (advisory): the worker's connection to the native server drops while a task
/// runs. The next lookup dials again, finds the same job, and the request finishes once.
#[test]
fn a_dropped_native_socket_is_dialed_again_and_the_task_finishes_once() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("reconnect");
    let mut api = start_api(&pg, "task_reconnect", &provider, None);
    let scratch = Dir::new("task_reconnect");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);

    let (id, op, usage) = filed(submit_task(&api, &a, "r-1", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    provider.control.drop_connections();
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    provider.control.drop_connections();
    provider.fixture.finish(&op, 0);
    settle_is(&api, &a, &id, "succeeded");
    let creates = provider
        .fixture
        .effects()
        .iter()
        .filter(|e| e.starts_with("create:"))
        .count();
    assert_eq!(creates, 1, "the reconnect started nothing twice");
    assert_eq!(billed(&mut api, &usage), 1);

    // A start after a drop is sent on the new connection, once.
    provider.control.drop_connections();
    let (id2, _, _) = filed(submit_task(&api, &a, "r-2", &sha, "ok"));
    settle_is(&api, &a, &id2, "succeeded");
}

/// Defeat run: with `follow-output-symlinks` the collector follows a link and publishes a host file. The fence
/// assertions of the volume journey (a refused task and no `output.leak.txt`) fail on it.
#[test]
fn defeat_run_following_output_symlinks_publishes_a_host_file() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-fence");
    let mut api = start_api(
        &pg,
        "task_defeat_fence",
        &provider,
        Some("follow-output-symlinks"),
    );
    let scratch = Dir::new("task_defeat_fence");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);
    let (id, _, _) = filed(submit_task(&api, &a, "df-1", &sha, "outlink"));
    settle_is(&api, &a, &id, "succeeded");
    let leak = get(
        &api,
        &a,
        &format!("/v1/requests/{id}/artifacts/output.leak.txt"),
    );
    assert_eq!(leak.status, 200, "{}", leak.body);
    assert!(
        leak.body.contains("TOP-SECRET-HOST"),
        "the defeat published the host file {}",
        provider.secret.display()
    );
}

/// Defeat run: with `skip-credential-receipt-check` a provider that activated no receipt still runs the task, which
/// then has no credential. The credential journey's refusal (`credentials.activation`) fails on it.
#[test]
fn defeat_run_a_skipped_receipt_check_runs_a_task_with_no_credential() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-receipt");
    let mut api = start_api(
        &pg,
        "task_defeat_receipt",
        &provider,
        Some("skip-credential-receipt-check"),
    );
    let scratch = Dir::new("task_defeat_receipt");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);
    provider
        .fixture
        .set_credential_modes(&["none", "ccsd-proxy"]);
    provider.fixture.set_receipts(Receipts::Lie);
    let (id, _, _) = filed(submit_task(&api, &a, "dr-1", &sha, "credok"));
    settle_is(&api, &a, &id, "failed");
    let res = get(&api, &a, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(
        res["summary"], "task_exit_nonzero: 13",
        "the task ran with no credential: {res}"
    );
}

/// Defeat run: with `skip-reconnect` the worker never dials again, so the request cannot finish after the socket
/// drops. The reconnect journey's `succeeded` fails on it.
#[test]
fn defeat_run_without_reconnect_a_dropped_socket_strands_the_task() {
    let pg = melt_runtime::testpg::start();
    let provider = Provider::start("defeat-reconnect");
    let mut api = start_api(
        &pg,
        "task_defeat_reconnect",
        &provider,
        Some("skip-reconnect"),
    );
    let scratch = Dir::new("task_defeat_reconnect");
    let (a, sha) = tenant_with_task_project(&api, &scratch, "alpha\n");
    prepay(&mut api, &a.tenant, 10_000);
    let (id, op, _) = filed(submit_task(&api, &a, "dc-1", &sha, "hang"));
    assert_eq!(settle(&api, &a, &id, &["running"], 30), "running");
    provider.control.drop_connections();
    provider.fixture.finish(&op, 0);
    let status = settle(&api, &a, &id, &["succeeded"], 12);
    assert_ne!(status, "succeeded", "no reconnect, no outcome");
}

// ---- a task on the real fastenv serve, read through the public API (feature `platform-task-program-output-in-task-log`) ----

use std::io::Read as _;

/// The shipped `fastenv` binary, built once.
fn fastenv_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "fastenv-cli",
                "--bin",
                "fastenv",
                "--message-format=json",
            ])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for fastenv-cli");
        assert!(out.status.success(), "cargo build -p fastenv-cli failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/fastenv"))
                .expect("cargo reported no fastenv executable"),
        )
    })
    .clone()
}

const REAL_PRINCIPAL: &str = "platform-worker";

/// A spawned helper that is killed and reaped when this guard drops, so a start that fails leaves no process.
/// `take` defuses it once a `RealFastenv` owns the process.
struct Reaped(Option<Child>);

impl Reaped {
    fn new(c: Child) -> Reaped {
        SPAWNED.with(|s| s.borrow_mut().push(c.id()));
        Reaped(Some(c))
    }
    fn get(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
    fn take(mut self) -> Child {
        self.0.take().unwrap()
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

thread_local! {
    /// The pids `RealFastenv::start_waiting` spawned on this thread, for the test that checks a failed start leaves none.
    static SPAWNED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A real `fastenv serve` with the installed launcher, its domain watchdog, the operator socket, the pinned image
/// from a local authorized registry stand-in, and (when `capture` is set) the `capture` section.
/// A reserved cgroup root of this one server, under this user's delegated subtree. `fastenv serve` and
/// `fastenv watchdog` default to one shared root, and a server's recovery at open kills the members of any
/// `inc-` child that is not in its own journal, so two servers started at once would kill each other's
/// prepared jobs. Each server therefore gets its own `cgroup_root`, removed when this guard drops.
struct CgroupRoot {
    name: String,
    dir: Option<PathBuf>,
}

impl CgroupRoot {
    fn new(tag: &str) -> CgroupRoot {
        let name = format!(
            "tg-{tag}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        // The delegated subtree is the `user@UID.service` prefix of this process's own cgroup.
        let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let path = mine.trim().rsplit(':').next().unwrap_or("").to_owned();
        let mut dir = PathBuf::from("/sys/fs/cgroup");
        let mut found = false;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            dir.push(seg);
            if seg.starts_with("user@") && seg.ends_with(".service") {
                found = true;
                break;
            }
        }
        CgroupRoot {
            dir: found.then(|| dir.join(&name)),
            name,
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn remove_tree(dir: &Path) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    Self::remove_tree(&e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }
}

impl Drop for CgroupRoot {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            // Only this server's own uniquely named root: kill what is left in it, then remove it.
            let _ = std::fs::write(dir.join("cgroup.kill"), "1");
            Self::remove_tree(dir);
        }
    }
}

struct RealFastenv {
    child: Child,
    watchdog: Child,
    dir: PathBuf,
    v1: PathBuf,
    operator: PathBuf,
    cfg: PathBuf,
    catalog: PathBuf,
    volumes: PathBuf,
    _registry: melt_runtime::testregistry::RegistryStandIn,
    /// Declared last: it drops after the processes are killed.
    _cgroup: CgroupRoot,
}

impl Drop for RealFastenv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.watchdog.kill();
        let _ = self.watchdog.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl RealFastenv {
    /// `None` where this host delegates no cgroup subtree (the caller names that as not run).
    #[allow(clippy::zombie_processes)]
    fn start(tag: &str, capture: Option<u64>) -> Option<RealFastenv> {
        Self::start_waiting(tag, capture, Duration::from_secs(30))
    }

    /// As `start`, with `wait` as the time the sockets have to appear (zero forces the no-sockets failure).
    #[allow(clippy::zombie_processes)]
    fn start_waiting(tag: &str, capture: Option<u64>, wait: Duration) -> Option<RealFastenv> {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let dir = base.join(format!(
            "tr-{tag}-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..6]
        ));
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        }
        // A short directory: a socket address holds 107 bytes.
        let rd = base.join(format!(
            "rg-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().to_string()[..6]
        ));
        std::fs::create_dir_all(&rd).unwrap();
        let mut reg = melt_runtime::testregistry::RegistryStandIn::start(&rd).unwrap();
        reg.remove_on_drop(rd.clone());
        let layer = melt_runtime::testregistry::job_root_layer(&["/bin/sh"]).unwrap();
        let served = reg.serve("r/t", &layer).unwrap();
        let unserved = format!("sha256:{}", "ab".repeat(32));
        let cgroup = CgroupRoot::new(tag);
        let mut config = json!({
            "state_dir": dir.join("op"),
            "cgroup_root": cgroup.name(),
            "controllers": {REAL_PRINCIPAL: {
                "ops": ["create","prepare","activate","stop","remove","status","operation","capabilities","events","logs"],
                "deployments": ["platform-tasks"],
                "images": [served, unserved],
                "profiles": ["native-worker"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
                "job_prefix": "op-", "job_max_ttl_secs": 3600,
            }},
            "images": {
                "cache_dir": dir.join("cache"), "registry_socket": reg.socket(), "policy_revision": 1,
                "principals": {REAL_PRINCIPAL: ["r/t"]},
                "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": 120,
            },
        });
        if let Some(bound) = capture {
            config["capture"] = json!({"max_raw_bytes": bound});
        }
        let cfg = dir.join("operator.json");
        std::fs::write(&cfg, config.to_string()).unwrap();
        // Each process is guarded right after its spawn: every early exit below kills and reaps it.
        let watchdog = Reaped::new(
            Command::new(fastenv_bin())
                .arg("watchdog")
                .arg("--wire-config")
                .arg(&cfg)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let v1 = dir.join("v1.sock");
        let operator = dir.join("op").join("operator").join("operator.sock");
        let mut child = Reaped::new(
            Command::new(fastenv_bin())
                .arg("serve")
                .arg("--wire-config")
                .arg(&cfg)
                .arg("--wire-socket")
                .arg(&v1)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let until = std::time::Instant::now() + wait;
        while !(operator.exists() && v1.exists()) {
            if let Some(st) = child.get().try_wait().unwrap() {
                let mut err = String::new();
                let _ = child.get().stderr.take().unwrap().read_to_string(&mut err);
                if err.contains("delegated") {
                    melt_runtime::record_skip(
                        env!("CARGO_CRATE_NAME"),
                        &format!("a real fastenv serve needs a delegated cgroup subtree: {err}"),
                    );
                    let _ = std::fs::remove_dir_all(&dir);
                    return None;
                }
                panic!("fastenv serve exited {st}: {err}");
            }
            if std::time::Instant::now() >= until {
                let _ = child.get().kill();
                let mut err = String::new();
                let _ = child.get().stderr.take().unwrap().read_to_string(&mut err);
                panic!("fastenv serve opened no sockets: {err}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        // The catalog names the digest the registry serves, and its task prints a marker on each stream.
        let d = served.strip_prefix("sha256:").unwrap();
        let catalog = dir.join("catalog.json");
        std::fs::write(
            &catalog,
            format!(
                r#"{{"operations":{{"print":{{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                    "command":["/bin/sh","-c","echo OUT-public-marker; echo ERR-public-marker >&2; exit 0"],
                    "memory_bytes":268435456,"pids":64,"deadline_secs":60}}}}}}"#
            ),
        )
        .unwrap();
        let volumes = dir.join("vols");
        std::fs::create_dir_all(&volumes).unwrap();
        Some(RealFastenv {
            child: child.take(),
            watchdog: watchdog.take(),
            dir,
            v1,
            operator,
            cfg,
            catalog,
            volumes,
            _registry: reg,
            _cgroup: cgroup,
        })
    }

    /// The Platform binary as a controller that holds one grant per task through the operator socket.
    fn platform_cmd(&self, pg: &TestPg, db: &str, data_dir: &Path) -> Command {
        let mut cmd = platform_base(pg, db, data_dir, None);
        cmd.env("PLATFORM_TASK_CATALOG", &self.catalog)
            .env("PLATFORM_TASK_FASTENV_SOCKET", &self.v1)
            .env("PLATFORM_TASK_FASTENV_OPERATOR_SOCKET", &self.operator)
            .env("PLATFORM_TASK_FASTENV_PRINCIPAL", REAL_PRINCIPAL)
            .env("PLATFORM_TASK_VOLUME_ROOT", &self.volumes);
        cmd
    }

    /// Enroll the Platform process (by pid) as the controller, through the real verb.
    fn enroll(&self, pid: u32) {
        let o = Command::new(fastenv_bin())
            .arg("enroll-controller")
            .arg("--wire-config")
            .arg(&self.cfg)
            .args(["--principal", REAL_PRINCIPAL])
            .args(["--pid", &pid.to_string()])
            .arg("--out")
            .arg(self.dir.join("shared.token"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
}

/// The pid of the worker process the API spawned, read from the kernel's child list.
fn worker_pid(api: u32) -> u32 {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let kids =
            std::fs::read_to_string(format!("/proc/{api}/task/{api}/children")).unwrap_or_default();
        if let Some(pid) = kids.split_whitespace().next().and_then(|p| p.parse().ok()) {
            return pid;
        }
        assert!(
            std::time::Instant::now() < until,
            "the API has no worker child"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What a run of the catalog task `print` shows through the public API.
struct RealRun {
    /// Project A's `task.log` artifact body.
    log: String,
    /// Project B's status for A's request, and for A's `task.log`.
    other_request: u16,
    other_log: u16,
}

/// Run `print` for project A on a real fastenv serve and read `task.log` through the public API. `None` where this
/// host cannot run a real serve.
fn real_run(tag: &str, capture: Option<u64>) -> Option<RealRun> {
    let fastenv = RealFastenv::start(tag, capture)?;
    let pg = melt_runtime::testpg::start();
    let db = format!("task_real_{tag}");
    let mut api = start_api_with(&pg, &db, &|d| fastenv.platform_cmd(&pg, &db, d));
    // The dispatcher, so the process that asks for grants and starts jobs, is the API's worker child.
    fastenv.enroll(worker_pid(api.child.id()));
    let scratch = Dir::new(&db);
    let (a, sha_a) = tenant_with_task_project(&api, &scratch, "alpha\n");
    let (b, _) = tenant_with_task_project(&api, &scratch, "bravo\n");
    prepay(&mut api, &a.tenant, 10_000);
    let (ida, _, _) = filed(submit_task(&api, &a, "tr-1", &sha_a, "print"));
    let status = settle(&api, &a, &ida, &["succeeded", "failed"], 120);
    let res = get(&api, &a, &format!("/v1/requests/{ida}/results")).json();
    assert_eq!(status, "succeeded", "{res}");
    let log = get(&api, &a, &format!("/v1/requests/{ida}/artifacts/task.log"));
    assert_eq!(log.status, 200, "{}", log.body);
    let other_request = get(&api, &b, &format!("/v1/requests/{ida}")).status;
    let other_log = get(&api, &b, &format!("/v1/requests/{ida}/artifacts/task.log")).status;
    Some(RealRun {
        log: log.body,
        other_request,
        other_log,
    })
}

/// The task's program output is in `task.log` fetched through the public API on a real fastenv serve with the
/// installed launcher and the capture section, and another project's request for it is a 404.
#[test]
fn real_fastenv_a_tasks_program_output_is_in_task_log_through_the_public_api_and_another_project_gets_404(
) {
    let Some(r) = real_run("cap", Some(16 * 1024)) else {
        return;
    };
    assert!(
        r.log.contains("OUT-public-marker"),
        "stdout is in task.log: {:?}",
        r.log
    );
    assert!(
        r.log.contains("ERR-public-marker"),
        "stderr is in task.log: {:?}",
        r.log
    );
    assert_eq!(r.other_request, 404);
    assert_eq!(r.other_log, 404);
}

/// Defeat run: with no `capture` section the same task succeeds and its `task.log` holds no marker.
#[test]
fn defeat_run_real_fastenv_with_no_capture_section_the_public_task_log_holds_no_program_output() {
    let Some(r) = real_run("nocap", None) else {
        return;
    };
    assert!(
        !r.log.contains("OUT-public-marker") && !r.log.contains("ERR-public-marker"),
        "{:?}",
        r.log
    );
}

#[test]
fn a_real_fastenv_start_that_fails_leaves_no_watchdog_or_serve_process() {
    if std::env::var_os("FASTENV_HOST_GRANT").is_none() {
        melt_runtime::record_skip(env!("CARGO_CRATE_NAME"), "FASTENV_HOST_GRANT is not set");
        return;
    }
    SPAWNED.with(|s| s.borrow_mut().clear());
    let r = std::panic::catch_unwind(|| {
        RealFastenv::start_waiting("leak", Some(1 << 20), Duration::ZERO).is_some()
    });
    assert!(r.is_err(), "the forced failure must fail the start: {r:?}");
    let pids = SPAWNED.with(|s| s.borrow().clone());
    assert_eq!(pids.len(), 2, "{pids:?}");
    for pid in pids {
        // kill -0 on the exact pid: a reaped child has no /proc entry.
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "pid {pid} is still alive"
        );
    }
}
