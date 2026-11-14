//! Service requests end to end (`platform/docs/onboarding.md` section 4): real Postgres, the real Platform
//! binary, and the real `git` client against throwaway repositories. Nothing here runs a service. The tests
//! check what Platform records: one record per idempotency key, a SHA the Superfield remote reaches, the
//! pinned versions, the refusals, and the status and artifacts a caller reads back.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SHA_MISSING: &str = "ffffffffffffffffffffffffffffffffffffffff";
/// The workflow a CI request pins (`ci_runs.rs`).
const WORKFLOW: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

// ---- Postgres and the Platform binary ----

/// A scratch directory under cargo's target tree. It is removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "requests-{tag}-{}-{}",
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
        .stderr(Stdio::null());
    cmd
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

// ---- HTTP ----

#[derive(Debug, Clone)]
struct Reply {
    status: u16,
    body: String,
    #[allow(dead_code)]
    content_type: Option<String>,
    artifact_sha256: Option<String>,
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
    body: Option<&Value>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url).set("Accept", "application/json");
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(k) = idempotency_key {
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
    let content_type = res.header("content-type").map(str::to_string);
    let artifact_sha256 = res.header("x-artifact-sha256").map(str::to_string);
    Reply {
        status: res.status(),
        body: res.into_string().unwrap_or_default(),
        content_type,
        artifact_sha256,
    }
}

fn call_custom(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    bytes: Option<&[u8]>,
) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent.request(method, url);
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let res = match bytes {
        Some(b) => req.send_bytes(b),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    let content_type = res.header("content-type").map(str::to_string);
    let artifact_sha256 = res.header("x-artifact-sha256").map(str::to_string);
    Reply {
        status: res.status(),
        body: res.into_string().unwrap_or_default(),
        content_type,
        artifact_sha256,
    }
}

/// A claimed agent: its session token, its agent ID, and its tenant.
struct Agent {
    token: String,
    agent_id: String,
    tenant: String,
}

/// Pair a fresh browser, then claim its address with a P-256 key: sign the domain followed by the challenge,
/// with low S, as CCSD does.
fn claim(origin: &str) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(origin);
    let token = common::recovery::claim(origin, &address).token;
    let me = call(&format!("{origin}/v1/me"), "GET", Some(&token), None, None).json();
    Agent {
        agent_id: me["agent_id"].as_str().unwrap().to_string(),
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
        token,
    }
}

/// The request the caller files. `body` names the repository, the commit, and the kind's one field.
fn file(api: &Api, a: &Agent, path: &str, key: &str, body: &Value) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "POST",
        Some(&a.token),
        Some(key),
        Some(body),
    )
}

fn read(api: &Api, a: &Agent, request_id: &str) -> Reply {
    call(
        &format!("{}/v1/requests/{request_id}", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    )
}

/// The number of records a tenant holds.
fn record_count(api: &mut Api, tenant: &str) -> usize {
    api.db
        .query(
            "select count(*)::text from service_requests where tenant_id = $1::uuid",
            &[Some(tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

// ---- git, against throwaway repositories only ----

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

/// A local repository in `dir` with one commit, and the SHA of that commit.
fn local_repo(dir: &Path, readme: &str) -> String {
    git_ok(None, dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), readme).unwrap();
    git_ok(None, dir, &["add", "README.md"]);
    git_ok(None, dir, &["commit", "-qm", "first"]);
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

/// Push `main` of `dir` to the tenant's repository on the Superfield remote, as the agent.
fn push(api: &Api, a: &Agent, dir: &Path, name: &str) {
    let url = format!("{}/git/{}/{name}.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
}

/// A tenant with one repository, `app`, that holds one pushed commit and enabled services. Returns the commit SHA.
fn tenant_with_app(api: &Api, a: &Agent, scratch: &Dir) -> String {
    let proj = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "name": "app-project" })),
    );
    assert_eq!(proj.status, 201, "{}", proj.body);
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();

    let create = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "name": "app" })),
    );
    assert_eq!(create.status, 201, "{}", create.body);

    let attach = call(
        &format!("{}/v1/projects/{pid}/repos", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "repository": "app" })),
    );
    assert_eq!(attach.status, 200, "{}", attach.body);

    for s in ["audit", "ci", "task", "app"] {
        let en = call(
            // SCOUT(platform-edge-hygiene-and-dead-surface) TEST: move this deleted alias to
            // `/v1/projects/{pid}/services/{s}/enable`.
            &format!("{}/v1/projects/{pid}/enable", api.origin),
            "POST",
            Some(&a.token),
            None,
            Some(&json!({ "service": s })),
        );
        assert_eq!(en.status, 200, "{}", en.body);
    }

    let dir = scratch.0.join("app");
    std::fs::create_dir_all(&dir).unwrap();
    let sha = local_repo(&dir, "hello\n");
    push(api, a, &dir, "app");
    sha
}

// ---- The tests ----

/// The core promise: a retry of a request is one record, one execution, and the same answer.
#[test]
fn a_retried_request_is_recorded_once_and_answers_the_same_record() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_retry");
    let scratch = Dir::new("retry");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let body = json!({ "repository": "app", "commit_sha": sha, "profile": "default" });

    let first = file(&api, &a, "/v1/audits", "audit-1", &body);
    assert_eq!(first.status, 201, "{}", first.body);
    let first = first.json();
    let id = first["request_id"].as_str().unwrap().to_string();
    assert_eq!(first["kind"], "audit");
    assert_eq!(first["status"], "queued");
    assert_eq!(first["replayed"], false);
    assert_eq!(first["requested_by"], a.agent_id.as_str());
    assert_eq!(
        first["source"],
        json!({ "remote": "superfield", "commit_sha": sha })
    );
    assert_eq!(first["params"], json!({ "profile": "default" }));
    assert_eq!(first["policy_version"], "audit-policy/1");
    assert_eq!(first["request_version"], "service-requests/1");
    assert_eq!(first["artifacts"], json!([]));
    assert_eq!(record_count(&mut api, &a.tenant), 1);

    // A retry with the same key and the same request answers the stored record. It records nothing new.
    let retry = file(&api, &a, "/v1/audits", "audit-1", &body);
    assert_eq!(retry.status, 200, "{}", retry.body);
    let retry = retry.json();
    assert_eq!(retry["request_id"], id.as_str());
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["created_at"], first["created_at"]);
    assert_eq!(record_count(&mut api, &a.tenant), 1);

    // The same key with another request is a conflict, and the stored record is untouched.
    let other = json!({ "repository": "app", "commit_sha": sha, "profile": "strict" });
    let conflict = file(&api, &a, "/v1/audits", "audit-1", &other);
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert_eq!(conflict.json()["error"], "idempotency_key_reused");
    assert_eq!(record_count(&mut api, &a.tenant), 1);

    // A new key is new work, even for the same request.
    let fresh = file(&api, &a, "/v1/audits", "audit-2", &body);
    assert_eq!(fresh.status, 201, "{}", fresh.body);
    assert_ne!(fresh.json()["request_id"], id.as_str());
    assert_eq!(record_count(&mut api, &a.tenant), 2);

    // The record reads back with its source and versions.
    let got = read(&api, &a, &id);
    assert_eq!(got.status, 200, "{}", got.body);
    let got = got.json();
    assert_eq!(got["request_id"], id.as_str());
    assert_eq!(got["status"], "queued");
    assert_eq!(got["source"]["commit_sha"], sha.as_str());
    assert_eq!(got["policy_version"], "audit-policy/1");
    assert!(got.get("replayed").is_none());
}

/// Eight attempts with one key, sent at once, make one record. Every attempt gets that record's ID.
#[test]
fn concurrent_retries_with_one_key_make_one_record() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_race");
    let scratch = Dir::new("race");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let body = json!({ "repository": "app", "commit_sha": sha, "operation": "unit-tests", "workflow_digest": WORKFLOW });

    let replies: Vec<Reply> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (origin, token, body) = (api.origin.clone(), a.token.clone(), body.clone());
                s.spawn(move || {
                    call(
                        &format!("{origin}/v1/ci/runs"),
                        "POST",
                        Some(&token),
                        Some("ci-race"),
                        Some(&body),
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let created = replies.iter().filter(|r| r.status == 201).count();
    assert_eq!(created, 1, "exactly one attempt records the request");
    let ids: Vec<String> = replies
        .iter()
        .map(|r| {
            assert!(
                r.status == 201 || r.status == 200,
                "{} {}",
                r.status,
                r.body
            );
            r.json()["request_id"].as_str().unwrap().to_string()
        })
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(record_count(&mut api, &a.tenant), 1);
}

/// Each kind takes its own field, and a field of another kind or another remote is refused.
#[test]
fn every_kind_is_recorded_with_its_own_field_and_refuses_the_rest() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_kinds");
    let scratch = Dir::new("kinds");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let digest = "a".repeat(64);

    let cases = [
        (
            "/v1/ci/runs",
            "operation",
            "unit-tests",
            "ci",
            "ci-policy/1",
        ),
        (
            "/v1/tasks",
            "operation",
            "agent-run",
            "task",
            "task-policy/1",
        ),
        (
            "/v1/deployments",
            "artifact_digest",
            digest.as_str(),
            "deployment",
            "deployment-policy/1",
        ),
    ];
    for (path, field, value, kind, policy) in cases {
        let mut body = json!({ "repository": "app", "commit_sha": sha });
        body[field] = json!(value);
        // A CI request also pins its workflow (`ci_runs.rs`).
        if kind == "ci" {
            body["workflow_digest"] = json!(WORKFLOW);
        }
        let r = file(&api, &a, path, &format!("{kind}-1"), &body);
        assert_eq!(r.status, 201, "{path}: {}", r.body);
        assert_eq!(r.json()["kind"], kind);
        assert_eq!(r.json()["policy_version"], policy);
        assert_eq!(r.json()["params"][field], json!(value));

        // The field of another kind is an unknown field here.
        let wrong = file(
            &api,
            &a,
            path,
            &format!("{kind}-wrong"),
            &json!({ "repository": "app", "commit_sha": sha, "profile": "default" }),
        );
        assert_eq!(wrong.status, 400, "{path}: {}", wrong.body);
        assert_eq!(wrong.json()["error"], "unknown_field");
    }
    assert_eq!(record_count(&mut api, &a.tenant), 3);
}

/// The Superfield remote is the only source. A SHA it does not reach is refused, and Platform never fetches.
#[test]
fn a_sha_the_superfield_remote_does_not_reach_is_refused_and_recorded_nowhere() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_sha");
    let scratch = Dir::new("sha");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    // A SHA no repository holds.
    let missing = file(
        &api,
        &a,
        "/v1/audits",
        "audit-missing",
        &json!({ "repository": "app", "commit_sha": SHA_MISSING, "profile": "default" }),
    );
    assert_eq!(missing.status, 422, "{}", missing.body);
    assert_eq!(missing.json()["error"], "commit_not_on_superfield_remote");

    // A commit that exists only as a local object, never pushed to a ref, is not on the remote either.
    let dir = scratch.0.join("app");
    let tree = git_ok(None, &dir, &["rev-parse", "HEAD^{tree}"]);
    let unpushed = git_ok(
        None,
        &dir,
        &["commit-tree", &tree, "-p", &sha, "-m", "never pushed"],
    );
    let unreached = file(
        &api,
        &a,
        "/v1/audits",
        "audit-unpushed",
        &json!({ "repository": "app", "commit_sha": unpushed, "profile": "default" }),
    );
    assert_eq!(unreached.status, 422, "{}", unreached.body);
    assert_eq!(record_count(&mut api, &a.tenant), 0);

    // A field that names another remote is refused before anything else is read.
    for field in ["remote", "url", "host"] {
        let mut body = json!({ "repository": "app", "commit_sha": sha, "profile": "default" });
        body[field] = json!("https://github.example/owner/app.git");
        let r = file(&api, &a, "/v1/audits", &format!("audit-{field}"), &body);
        assert_eq!(r.status, 400, "{field}: {}", r.body);
        assert_eq!(r.json()["error"], "unknown_field");
    }

    // A SHA that is not a full lowercase hex name is refused, and so is a missing key.
    let upper = sha.to_ascii_uppercase();
    for bad in ["main", "HEAD", upper.as_str()] {
        let r = file(
            &api,
            &a,
            "/v1/audits",
            "audit-bad-sha",
            &json!({ "repository": "app", "commit_sha": bad, "profile": "default" }),
        );
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
        assert_eq!(r.json()["error"], "invalid_commit_sha");
    }
    let no_key = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        None,
        Some(&json!({ "repository": "app", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(no_key.status, 400);
    assert_eq!(no_key.json()["error"], "idempotency_key_required");
    assert_eq!(record_count(&mut api, &a.tenant), 0);
}

/// A repository outside the caller's tenant answers the same refusal as one that does not exist. The
/// callers without a claimed session are refused before any lookup.
#[test]
fn strangers_and_other_tenants_learn_nothing() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_strangers");
    let scratch = Dir::new("strangers");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let b = claim(&api.origin);
    assert_ne!(a.tenant, b.tenant);

    // The second tenant has no repository named app: the same 404 as a repository that never existed.
    let theirs = file(
        &api,
        &b,
        "/v1/audits",
        "audit-b",
        &json!({ "repository": "app", "commit_sha": sha, "profile": "default" }),
    );
    let never = file(
        &api,
        &b,
        "/v1/audits",
        "audit-b",
        &json!({ "repository": "nowhere", "commit_sha": sha, "profile": "default" }),
    );
    assert_eq!(theirs.status, 404, "{}", theirs.body);
    assert_eq!(theirs.body, never.body);

    // A record of tenant A reads as missing for tenant B.
    let filed = file(
        &api,
        &a,
        "/v1/audits",
        "audit-a",
        &json!({ "repository": "app", "commit_sha": sha, "profile": "default" }),
    );
    let id = filed.json()["request_id"].as_str().unwrap().to_string();
    let missing_id = uuid::Uuid::new_v4().to_string();
    let foreign = read(&api, &b, &id);
    let absent = read(&api, &b, &missing_id);
    assert_eq!(foreign.status, 404);
    assert_eq!(foreign.body, absent.body);

    // No token, and a token without a claimed agent, are refused before anything runs.
    let anonymous = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        None,
        Some("audit-anon"),
        Some(&json!({ "repository": "app", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(anonymous.status, 401);
    let minted = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        Some(&json!({ "sub": "dev-agent", "scopes": ["git:read", "git:write"] })),
    );
    assert_eq!(minted.status, 201, "{}", minted.body);
    let dev = minted.json()["token"].as_str().unwrap().to_string();
    let unclaimed = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&dev),
        Some("audit-dev"),
        Some(&json!({ "repository": "app", "commit_sha": sha, "profile": "default" })),
    );
    assert_eq!(unclaimed.status, 403);
    assert_eq!(unclaimed.json()["error"], "claimed_agent_required");
    assert_eq!(record_count(&mut api, &a.tenant), 1);
    assert_eq!(record_count(&mut api, &b.tenant), 0);
}

/// Status and artifacts: a record starts queued with none. An artifact an executor writes is exposed by name
/// and digest, and the record still names the source and policy it ran under.
#[test]
fn a_record_exposes_its_status_and_the_artifacts_an_executor_wrote() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_status");
    let scratch = Dir::new("status");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file(
        &api,
        &a,
        "/v1/audits",
        "audit-status",
        &json!({ "repository": "app", "commit_sha": sha, "profile": "default" }),
    )
    .json();
    let id = filed["request_id"].as_str().unwrap().to_string();

    // Stands in for an executor: it records one artifact against the request.
    let digest = "b".repeat(64);
    api.db
        .batch_execute(&format!(
            "insert into service_request_artifacts (request_id, name, sha256)
             values ('{id}', 'findings.json', '{digest}')"
        ))
        .unwrap();

    let got = read(&api, &a, &id).json();
    assert_eq!(got["status"], "queued");
    assert_eq!(
        got["artifacts"],
        json!([{ "name": "findings.json", "sha256": digest }])
    );
    assert_eq!(got["source"]["commit_sha"], sha.as_str());
    assert_eq!(got["policy_version"], "audit-policy/1");
    assert_eq!(got["request_version"], "service-requests/1");
}

// ---- Results and artifacts: only the dispatcher records them ----
//
// No customer route uploads an artifact, publishes a result, or posts usage (`platform/docs/architecture.md`,
// "Service request dispatch"). Each test below has the fake executor further down report a run, and the worker's
// own dispatcher records it. The member only reads it back.

/// One audit on a dispatching Platform, filed by a fresh tenant, that the dispatcher's sweep submitted to the fake
/// executor. It is running when `running_audit` returns.
struct Ran {
    api: Api,
    ex: Executor,
    a: Agent,
    id: String,
    op_id: String,
    _scratch: Dir,
}

impl Ran {
    /// The executor finishes the run with `status` and `artifacts`, `tweak` edits its report, and the dispatcher
    /// records it. Waits until the request is `ends`.
    fn finish(&self, status: &str, artifacts: Vec<Value>, tweak: impl Fn(&mut Value), ends: &str) {
        self.ex.finish(&self.op_id, status, artifacts, tweak);
        wait_status(&self.api, &self.a, &self.id, ends);
    }

    /// The artifact's file on disk. Its directory is the run's incarnation: the operation ID.
    fn artifact_path(&self, name: &str) -> PathBuf {
        self.api
            .data_dir
            .join("artifacts")
            .join(&self.a.tenant)
            .join(&self.id)
            .join(&self.op_id)
            .join(name)
    }

    fn get(&self, path: &str, bearer: &str) -> Reply {
        call_custom(
            &format!("{}/v1/requests/{}{path}", self.api.origin, self.id),
            "GET",
            Some(bearer),
            &[],
            None,
        )
    }
}

/// A fresh tenant files one audit on a Platform whose dispatcher sweeps every second, with `extra` settings.
fn running_audit(pg: &TestPg, db: &str, extra: &[(&'static str, String)]) -> Ran {
    let ex = Executor::start();
    let mut env = dispatch_env(&ex, 1, None);
    env.extend(extra.iter().cloned());
    let api = start_dispatch_api(pg, db, &env);
    let scratch = Dir::new(db);
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        &format!("{db}-1"),
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();
    let op_id = filed["operation_id"].as_str().unwrap().to_string();
    ex.wait_attempts(1);
    wait_status(&api, &a, &id, "running");
    Ran {
        api,
        ex,
        a,
        id,
        op_id,
        _scratch: scratch,
    }
}

/// PLAT-N-1: a member session cannot publish a result, upload an artifact, post usage, execute, or step the
/// dispatcher for its own request. The deleted routes answer as unknown, the dispatcher step needs the operator,
/// and the request is unchanged: queued, no result, no artifact, no usage.
#[test]
fn a_member_session_cannot_publish_upload_bill_or_step_its_own_request() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_no_caller_result");
    let scratch = Dir::new("no_caller_result");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-no-caller",
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();
    let bytes = b"made by the caller";
    let digest = hex::encode(Sha256::digest(bytes));
    let result = json!({
        "status": "succeeded",
        "incarnation": "1",
        "summary": "done",
        "logs": "",
        "artifacts": [{ "name": "own.txt", "sha256": digest }]
    });

    let put = call_custom(
        &format!("{}/v1/requests/{id}/artifacts/own.txt", api.origin),
        "PUT",
        Some(&a.token),
        &[("X-Artifact-Sha256", &digest)],
        Some(bytes),
    );
    assert!(
        matches!(put.status, 404 | 405),
        "PUT artifacts: {} {}",
        put.status,
        put.body
    );
    for (path, body) in [
        (
            "artifacts",
            json!({ "name": "own.txt", "content": "made by the caller", "sha256": digest }),
        ),
        ("publish", result.clone()),
        ("results", result.clone()),
        ("usage", json!({ "quantity": 1 })),
        ("execute", json!({})),
    ] {
        let r = call(
            &format!("{}/v1/requests/{id}/{path}", api.origin),
            "POST",
            Some(&a.token),
            None,
            Some(&body),
        );
        assert!(
            matches!(r.status, 404 | 405),
            "POST {path}: {} {}",
            r.status,
            r.body
        );
    }

    // The dispatcher step is the operator's: the owner and a stranger are both refused.
    let b = claim(&api.origin);
    for who in [&a, &b] {
        let step = call(
            &format!("{}/v1/requests/{id}/dispatch", api.origin),
            "POST",
            Some(&who.token),
            None,
            None,
        );
        assert_eq!(step.status, 403, "{}", step.body);
    }

    let doc = read(&api, &a, &id).json();
    assert_eq!(doc["status"], "queued", "{doc}");
    assert_eq!(doc["artifacts"], json!([]), "{doc}");
    assert_eq!(dispatch_record(&api, &a, &id)["status"], "pending");
    let res = call(
        &format!("{}/v1/requests/{id}/results", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(res.status, 404, "{}", res.body);
    assert_eq!(res.json()["error"], "result_unavailable");
    assert_eq!(billed(&mut api, &format!("usage:{id}")), 0);
    let stored = api
        .db
        .query(
            "select count(*)::text from service_request_artifacts where request_id = $1::uuid",
            &[Some(&id)],
        )
        .unwrap();
    assert_eq!(stored.rows[0][0].as_deref(), Some("0"));
    assert!(!api
        .data_dir
        .join("artifacts")
        .join(&a.tenant)
        .join(&id)
        .exists());
}

/// What the dispatcher records reads back whole: the artifact with its digest header, the result under the
/// retention policy, the logs, and one usage row. Then a stored artifact damaged on disk is refused, never served.
#[test]
fn corrupt_object_detection_refuses_to_serve_damaged_bytes() {
    let pg = melt_runtime::testpg::start();
    let mut ran = running_audit(&pg, "requests_art_corrupt", &[]);
    let original_bytes = b"safe authentic artifact contents";
    let hash = hex::encode(Sha256::digest(original_bytes));
    ran.finish(
        "succeeded",
        vec![artifact("data.bin", original_bytes)],
        |_| {},
        "succeeded",
    );
    let token = ran.a.token.clone();

    let dl_good = ran.get("/artifacts/data.bin", &token);
    assert_eq!(dl_good.status, 200, "{}", dl_good.body);
    assert_eq!(dl_good.body.as_bytes(), original_bytes);
    assert_eq!(dl_good.artifact_sha256.as_deref(), Some(hash.as_str()));
    let res = ran.get("/results", &token);
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(
        res.json()["retention_policy_version"],
        "artifact-retention/1"
    );
    let logs = ran.get("/logs", &token);
    assert_eq!(logs.status, 200, "{}", logs.body);
    assert_eq!(logs.json()["logs"], "step 1 ok\nstep 2 ok\n");
    let usage = format!("usage:{}", ran.id);
    assert_eq!(billed(&mut ran.api, &usage), 1);

    let file_on_disk = ran.artifact_path("data.bin");
    assert!(file_on_disk.exists(), "file should exist on disk");
    std::fs::write(&file_on_disk, b"DAMAGED CORRUPTED BYTES").unwrap();

    let dl_corrupt = ran.get("/artifacts/data.bin", &token);
    assert_eq!(dl_corrupt.status, 500, "{}", dl_corrupt.body);
    assert_eq!(dl_corrupt.json()["error"], "artifact_corrupted");
    assert_ne!(dl_corrupt.body, "DAMAGED CORRUPTED BYTES");
}

/// Artifact quotas hold for what an executor reports: an artifact over the cap fails the request by name, and
/// nothing of it is stored or served.
#[test]
fn artifact_quotas_are_enforced() {
    let pg = melt_runtime::testpg::start();
    let ran = running_audit(
        &pg,
        "requests_art_quota",
        &[("PLATFORM_ARTIFACT_MAX_BYTES", "1024".to_string())],
    );
    ran.finish(
        "succeeded",
        vec![artifact("huge.bin", &[7u8; 2048])],
        |_| {},
        "failed",
    );
    let token = ran.a.token.clone();
    let res = ran.get("/results", &token);
    assert_eq!(res.status, 200, "{}", res.body);
    let res = res.json();
    assert_eq!(res["status"], "failed");
    assert_eq!(
        res["summary"], "executor_artifact_rejected: artifact_max_bytes",
        "{res}"
    );
    assert_eq!(res["artifacts"], json!([]), "{res}");
    assert_eq!(ran.get("/artifacts/huge.bin", &token).status, 404);
    assert!(!ran.artifact_path("huge.bin").exists());
}

/// Cross-tenant isolation: Tenant B cannot access Tenant A's artifacts or results,
/// even when Tenant B possesses or guesses the SHA-256 digest.
#[test]
fn cross_tenant_reads_are_isolated_and_guessed_digest_fails() {
    let pg = melt_runtime::testpg::start();
    let ran = running_audit(&pg, "requests_art_isolation", &[]);
    let secret_bytes = b"tenant-a-private-business-secrets";
    let digest = hex::encode(Sha256::digest(secret_bytes));
    ran.finish(
        "succeeded",
        vec![artifact("secret.txt", secret_bytes)],
        |_| {},
        "succeeded",
    );
    let b = claim(&ran.api.origin);
    assert_ne!(ran.a.tenant, b.tenant);

    let foreign_dl = ran.get("/artifacts/secret.txt", &b.token);
    assert_eq!(foreign_dl.status, 404, "foreign artifact read should 404");
    assert_eq!(ran.get("/results", &b.token).status, 404);

    let digest_dl = call_custom(
        // SCOUT(platform-edge-hygiene-and-dead-surface) TEST: if `/v1/artifacts/:digest` is the alias deleted, call
        // `/v1/artifacts/by-digest/{digest}` here.
        &format!("{}/v1/artifacts/{digest}", ran.api.origin),
        "GET",
        Some(&b.token),
        &[],
        None,
    );
    assert_eq!(digest_dl.status, 403);
    assert_eq!(digest_dl.json()["error"], "digest_authorization_forbidden");
}

/// Defeat run: Authorizing by digest possession alone bypasses tenant isolation
/// and exposes foreign artifact data. The shipped build forbids it, even for a request that carries every old
/// `x-defeat-*` header. Only the defeat build with the hook armed discloses the artifact.
#[test]
fn defeat_run_authorize_by_digest_alone() {
    use common::defeat::{all_old_headers, build, shipped};
    let pg = melt_runtime::testpg::start();
    let mut ran = running_audit(&pg, "requests_art_defeat_digest", &[]);
    let confidential = b"proprietary code and keys of tenant A";
    let digest = hex::encode(Sha256::digest(confidential));
    ran.finish(
        "succeeded",
        vec![artifact("confidential.txt", confidential)],
        |_| {},
        "succeeded",
    );
    let b = claim(&ran.api.origin);

    // The shipped build: 403 Forbidden, with or without the old header, and with the hook named in its settings.
    ran.api.rearm(&pg, shipped(), "authorize-by-digest");
    for headers in [vec![], all_old_headers()] {
        let normal = call_custom(
            // SCOUT(platform-edge-hygiene-and-dead-surface) TEST: if `/v1/artifacts/:digest` is the alias deleted, call
            // `/v1/artifacts/by-digest/{digest}` here.
            &format!("{}/v1/artifacts/{digest}", ran.api.origin),
            "GET",
            Some(&b.token),
            &headers,
            None,
        );
        assert_eq!(normal.status, 403, "{}", normal.body);
        assert_eq!(normal.json()["error"], "digest_authorization_forbidden");
    }

    // Defeat run: Authorize by digest possession alone discloses foreign tenant data
    ran.api.rearm(&pg, build(), "authorize-by-digest");
    let defeat = call_custom(
        // SCOUT(platform-edge-hygiene-and-dead-surface) TEST: if `/v1/artifacts/:digest` is the alias deleted, call
        // `/v1/artifacts/by-digest/{digest}` here.
        &format!("{}/v1/artifacts/{digest}", ran.api.origin),
        "GET",
        Some(&b.token),
        &[],
        None,
    );
    assert_eq!(defeat.status, 200, "defeat run discloses foreign artifact");
    assert_eq!(defeat.body.as_bytes(), confidential);
}

/// Raw secrets and host paths an executor reports are scrubbed and never returned in logs or the result.
#[test]
fn raw_secrets_and_host_paths_are_scrubbed() {
    let pg = melt_runtime::testpg::start();
    let ran = running_audit(&pg, "requests_art_scrub", &[]);
    let dirty_logs = "Build failed at /drive2/home/lucas/tmp/file.txt with Bearer secret-token-xyz and password=supersecret";
    let dirty_summary = "Encountered private key: -----BEGIN EC PRIVATE KEY-----\nMIG...==\n-----END EC PRIVATE KEY----- in /var/log/app.log";
    ran.finish(
        "failed",
        vec![],
        |r| {
            r["summary"] = json!(dirty_summary);
            r["error"] = json!(dirty_summary);
            r["logs"] = json!(dirty_logs);
        },
        "failed",
    );
    let token = ran.a.token.clone();

    let logs_doc = ran.get("/logs", &token).json();
    let clean_logs = logs_doc["logs"].as_str().unwrap();
    assert!(!clean_logs.contains("/drive2/home/lucas"));
    assert!(!clean_logs.contains("secret-token-xyz"));
    assert!(!clean_logs.contains("supersecret"));
    assert!(clean_logs.contains("[HOST_PATH]"));
    assert!(clean_logs.contains("[REDACTED]"));

    let res_doc = ran.get("/results", &token).json();
    let clean_sum = res_doc["summary"].as_str().unwrap();
    assert!(!clean_sum.contains("/var/log"));
    assert!(!clean_sum.contains("MIG...=="));
    assert!(clean_sum.contains("[HOST_PATH]"));
    assert!(clean_sum.contains("[REDACTED PRIVATE KEY]"));
}

/// Retention lifecycle: versioned retention, explicit unavailable vs expired outcomes,
/// and auditable deletion with cleanup of expired objects.
#[test]
fn retention_lifecycle_and_auditable_cleanup() {
    let pg = melt_runtime::testpg::start();
    let mut ran = running_audit(&pg, "requests_art_retention", &[]);
    let token = ran.a.token.clone();
    let req_id = ran.id.clone();

    // Explicit unavailable outcome on a running request before its result
    let pre_logs = ran.get("/logs", &token);
    assert_eq!(pre_logs.status, 404);
    assert_eq!(pre_logs.json()["error"], "logs_unavailable");
    let pre_res = ran.get("/results", &token);
    assert_eq!(pre_res.status, 404);
    assert_eq!(pre_res.json()["error"], "result_unavailable");
    let pre_art = ran.get("/artifacts/missing.bin", &token);
    assert_eq!(pre_art.status, 404);
    assert_eq!(pre_art.json()["error"], "artifact_not_found");

    ran.finish(
        "succeeded",
        vec![artifact("expiring.bin", b"artifact to be expired")],
        |_| {},
        "succeeded",
    );
    assert_eq!(ran.get("/artifacts/expiring.bin", &token).status, 200);

    // Simulate expiration in PostgreSQL
    ran.api
        .db
        .batch_execute(&format!(
            "update service_request_results set expires_at = now() - interval '10 seconds' where request_id = '{req_id}';
             update service_request_artifacts set expires_at = now() - interval '10 seconds' where request_id = '{req_id}';
             update service_requests set expires_at = now() - interval '10 seconds' where request_id = '{req_id}';"
        ))
        .unwrap();

    // Explicit expired outcomes (410 Gone)
    let dl_expired = ran.get("/artifacts/expiring.bin", &token);
    assert_eq!(dl_expired.status, 410);
    assert_eq!(dl_expired.json()["error"], "artifact_expired");
    let logs_expired = ran.get("/logs", &token);
    assert_eq!(logs_expired.status, 410);
    assert_eq!(logs_expired.json()["error"], "logs_expired");
    let res_expired = ran.get("/results", &token);
    assert_eq!(res_expired.status, 410);
    assert_eq!(res_expired.json()["error"], "result_expired");

    // Run auditable retention cleanup
    let cleanup = call(
        &format!("{}/v1/requests/retention/cleanup", ran.api.origin),
        "POST",
        Some(&token),
        None,
        None,
    );
    assert_eq!(cleanup.status, 200, "{}", cleanup.body);
    let clean_json = cleanup.json();
    assert_eq!(clean_json["cleaned_requests"], 1);
    assert_eq!(clean_json["cleaned_artifacts"], 1);
    assert_eq!(clean_json["policy_version"], "artifact-retention/1");

    assert!(
        !ran.artifact_path("expiring.bin").exists(),
        "expired artifact file must be deleted from disk"
    );

    let tenant = ran.a.tenant.clone();
    let audit_count: i64 = ran
        .api
        .db
        .query(
            "select count(*)::text from audit_log where action = 'artifact.retention_cleanup' and resource_id = $1",
            &[Some(&tenant)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        audit_count >= 1,
        "cleanup must produce an immutable audit log entry"
    );
}

/// git `rev-parse --verify` of `name` in a bare repository.
fn ref_exists(repo: &Path, name: &str) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(["rev-parse", "--verify", name])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .status
        .success()
}

/// Materialize and durably pin source snapshot before accepting executable work. When the original ref is
/// deleted and `git gc --prune=now` runs, the dispatcher still submits the exact retained source, and the
/// snapshot still serves it.
#[test]
fn source_snapshot_pinning_and_execution_after_ref_deletion_and_gc() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    // The sweep never runs on its own here: the operator's step submits after the ref is gone.
    let env = dispatch_env(&ex, 3600, None);
    let api = start_dispatch_api(&pg, "req_snapshot_pin", &env);
    let scratch = Dir::new("snap_pin");
    let a = claim(&api.origin);
    let sha1 = tenant_with_app(&api, &a, &scratch);

    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-snap-1",
        &sha1,
        ("profile", "default"),
    );
    let req_id = filed["request_id"].as_str().unwrap().to_string();
    let snap_id = filed["snapshot_id"].as_str().unwrap().to_string();
    let manifest_digest = filed["manifest_digest"].as_str().unwrap().to_string();
    let op_id = filed["operation_id"].as_str().unwrap().to_string();

    let snap_reply = call(
        &format!("{}/v1/requests/{req_id}/snapshot", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(snap_reply.status, 200, "{}", snap_reply.body);
    let snap_doc = snap_reply.json();
    assert_eq!(snap_doc["snapshot_id"], snap_id.as_str());
    assert_eq!(snap_doc["commit_sha"], sha1.as_str());
    assert_eq!(snap_doc["manifest_digest"], manifest_digest.as_str());

    // In the remote repository: delete main and run git gc --prune=now.
    let remote_repo = api.data_dir.join("repos").join(&a.tenant).join("app.git");
    for args in [&["branch", "-D", "main"][..], &["gc", "--prune=now"][..]] {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&remote_repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        !ref_exists(&remote_repo, "refs/heads/main"),
        "main ref must be gone"
    );

    // The dispatcher submits the retained source: the accepted commit and manifest, not a ref lookup.
    let step = dispatch_now(&api, &req_id);
    assert_eq!(step.status, 200, "{}", step.body);
    assert_eq!(step.json()["status"], "submitted", "{}", step.body);
    let accepted = ex.accepted();
    let op = &accepted[&op_id];
    assert_eq!(op["commit_sha"], sha1.as_str());
    assert_eq!(op["manifest_digest"], manifest_digest.as_str());
    assert_eq!(op["snapshot_id"], snap_id.as_str());
    assert_eq!(read(&api, &a, &req_id).json()["status"], "running");

    // The file is still served from the retained snapshot after GC.
    let file_after = call(
        &format!(
            "{}/v1/requests/{req_id}/snapshot/files/README.md",
            api.origin
        ),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(file_after.status, 200, "{}", file_after.body);
    assert_eq!(file_after.body.trim(), "hello");
}

/// Reject foreign digests, traversal attacks, symlink escapes, submodules,
/// and cross-tenant snapshot reuse.
#[test]
fn security_rejections_foreign_digests_malicious_paths_and_submodules() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(&pg, "req_security");
    let scratch = Dir::new("security");
    let a = claim(&api.origin);
    let sha1 = tenant_with_app(&api, &a, &scratch);

    let filed = file(
        &api,
        &a,
        "/v1/tasks",
        "task-snap-1",
        &json!({ "repository": "app", "commit_sha": sha1, "operation": "run" }),
    );
    assert_eq!(filed.status, 201, "{}", filed.body);
    let req_id = filed.json()["request_id"].as_str().unwrap().to_string();

    // 1. Foreign digest rejection on snapshot get
    let foreign = "0".repeat(64);
    let bad_digest = call_custom(
        &format!("{}/v1/requests/{req_id}/snapshot", api.origin),
        "GET",
        Some(&a.token),
        &[("x-expected-manifest-digest", &foreign)],
        None,
    );
    assert_eq!(bad_digest.status, 422, "{}", bad_digest.body);
    assert_eq!(bad_digest.json()["error"], "foreign_digest_rejected");

    // 2. Path traversal rejection on snapshot file download
    let trav = call(
        &format!(
            "{}/v1/requests/{req_id}/snapshot/files/sub/..%2F..%2Fetc%2Fpasswd",
            api.origin
        ),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(trav.status, 400, "{}", trav.body);
    assert_eq!(trav.json()["error"], "invalid_path");

    // 3. Cross-tenant snapshot reuse is rejected (answers 404)
    let stranger = claim(&api.origin);
    let cross_get = call(
        &format!("{}/v1/requests/{req_id}/snapshot", api.origin),
        "GET",
        Some(&stranger.token),
        None,
        None,
    );
    assert_eq!(cross_get.status, 404, "{}", cross_get.body);

    // 4. Malicious commit: submodule / .gitmodules escape rejection
    let local = scratch.0.join("app");
    std::fs::write(
        local.join(".gitmodules"),
        "[submodule \"escape\"]\n\tpath = escape\n\turl = https://malicious.network/repo.git\n",
    )
    .unwrap();
    git_ok(None, &local, &["add", ".gitmodules"]);
    git_ok(None, &local, &["commit", "-qm", "add submodule"]);
    let sub_sha = git_ok(None, &local, &["rev-parse", "HEAD"]);
    push(&api, &a, &local, "app");

    let sub_req = file(
        &api,
        &a,
        "/v1/audits",
        "audit-submodule",
        &json!({ "repository": "app", "commit_sha": sub_sha, "profile": "default" }),
    );
    assert_eq!(sub_req.status, 422, "{}", sub_req.body);
    assert_eq!(sub_req.json()["error"], "submodule_escape_rejected");

    // 5. Malicious commit: symlink traversal escaping repository root
    std::fs::remove_file(local.join(".gitmodules")).unwrap();
    git_ok(None, &local, &["rm", ".gitmodules"]);
    std::os::unix::fs::symlink("../../../etc/shadow", local.join("evil_link")).unwrap();
    git_ok(None, &local, &["add", "evil_link"]);
    git_ok(None, &local, &["commit", "-qm", "add evil symlink"]);
    let link_sha = git_ok(None, &local, &["rev-parse", "HEAD"]);
    push(&api, &a, &local, "app");

    let link_req = file(
        &api,
        &a,
        "/v1/audits",
        "audit-symlink",
        &json!({ "repository": "app", "commit_sha": link_sha, "profile": "default" }),
    );
    assert_eq!(link_req.status, 422, "{}", link_req.body);
    assert_eq!(link_req.json()["error"], "symlink_rejected");
    assert_eq!(link_req.json()["path"], "evil_link");
}

/// A crash after the executor finished and before the dispatcher recorded the result loses nothing: the snapshot
/// and its pin stay, and after a restart the dispatcher records the same result. Retention then cleans up the
/// expired snapshot, unpins its Git ref, and counts it.
#[test]
fn crash_during_publication_and_snapshot_retention_cleanup() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let mut api = start_dispatch_api(&pg, "req_crash_cleanup", &env);
    let scratch = Dir::new("crash_cleanup");
    let a = claim(&api.origin);
    let sha1 = tenant_with_app(&api, &a, &scratch);

    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-crash-1",
        &sha1,
        ("profile", "default"),
    );
    let req_id = filed["request_id"].as_str().unwrap().to_string();
    let snap_id = filed["snapshot_id"].as_str().unwrap().to_string();
    let op_id = filed["operation_id"].as_str().unwrap().to_string();

    assert_eq!(dispatch_now(&api, &req_id).json()["status"], "submitted");
    ex.finish(
        &op_id,
        "succeeded",
        vec![artifact("report.txt", b"audit completed successfully")],
        |_| {},
    );

    // The crash comes before the dispatcher hears of the result. The snapshot and its pin stay.
    crash(&mut api);
    let snap_disk = api
        .data_dir
        .join("snapshots")
        .join(&a.tenant)
        .join(&snap_id);
    assert!(snap_disk.exists(), "snapshot must remain on disk");
    let remote_repo = api.data_dir.join("repos").join(&a.tenant).join("app.git");
    let pin = format!("refs/superfield/snapshots/{snap_id}");
    assert!(
        ref_exists(&remote_repo, &pin),
        "pinned ref must exist in git"
    );

    restart(&mut api, &pg, "req_crash_cleanup", &env);
    assert_eq!(dispatch_now(&api, &req_id).json()["status"], "succeeded");
    let res = results(&api, &a, &req_id).json();
    assert_eq!(res["status"], "succeeded", "{res}");
    assert_eq!(res["artifacts"][0]["name"], "report.txt", "{res}");
    assert_eq!(ex.attempts(), vec![op_id]);

    // Expire the request and its snapshot, then run retention cleanup.
    api.db
        .batch_execute(&format!(
            "update service_requests set expires_at = now() - interval '2 days' where request_id = '{req_id}';
             update service_request_artifacts set expires_at = now() - interval '2 days' where request_id = '{req_id}';
             update source_snapshots set expires_at = now() - interval '2 days' where snapshot_id = '{snap_id}';"
        ))
        .unwrap();
    let cleanup = call(
        &format!("{}/v1/requests/retention/cleanup", api.origin),
        "POST",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(cleanup.status, 200, "{}", cleanup.body);
    let cl_json = cleanup.json();
    assert_eq!(cl_json["cleaned_requests"], 1);
    assert_eq!(cl_json["cleaned_snapshots"], 1);
    assert!(!snap_disk.exists(), "snapshot directory must be cleaned up");
    assert!(
        !ref_exists(&remote_repo, &pin),
        "git pin ref must be unpinned"
    );
}

// ---- Dispatch: a bounded executor, crashes, lost replies, and the defeat runs ----
//
// The executor below is a real HTTP server in this test process. It speaks the contract in
// `platform/src/executor.rs`. It can lose a reply, swallow a submission, or hold a submission open, so a test can
// kill the dispatcher before or after a submission lands. A kill is SIGKILL to the Platform worker, which runs the
// dispatcher, and then to the API. Every check after a restart goes through the public request, dispatch, result,
// and artifact APIs.

/// What the executor does with the next submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Accept the operation, then answer 500: the reply is lost.
    LoseReply,
    /// Never accept it and never answer: the dispatcher dies before the submission lands.
    BlackHole,
    /// Accept it and never answer: the dispatcher dies after the submission landed.
    AcceptThenHang,
}

#[derive(Default)]
struct ExecState {
    /// Accepted operations by ID, with the body each was first submitted with.
    accepted: std::collections::BTreeMap<String, Value>,
    /// Terminal reports by operation ID.
    reports: std::collections::HashMap<String, Value>,
    /// Every submission's operation ID, in arrival order, including those swallowed.
    attempts: Vec<String>,
    cancels: Vec<String>,
    modes: std::collections::VecDeque<Mode>,
    /// Operations that stop when a cancel arrives, with the inventory the stopped report carries.
    stop_on_cancel: std::collections::HashMap<String, Option<Value>>,
}

struct Executor {
    state: Arc<(Mutex<ExecState>, Condvar)>,
    url: String,
}

impl Executor {
    fn start() -> Executor {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state: Arc<(Mutex<ExecState>, Condvar)> = Arc::default();
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || exec_serve(stream, &st));
            }
        });
        Executor { state, url }
    }

    fn next(&self, mode: Mode) {
        self.state.0.lock().unwrap().modes.push_back(mode);
    }

    fn attempts(&self) -> Vec<String> {
        self.state.0.lock().unwrap().attempts.clone()
    }

    fn accepted(&self) -> std::collections::BTreeMap<String, Value> {
        self.state.0.lock().unwrap().accepted.clone()
    }

    fn cancels(&self) -> Vec<String> {
        self.state.0.lock().unwrap().cancels.clone()
    }

    /// The accepted operations that belong to one request.
    fn operations_for(&self, request_id: &str) -> Vec<String> {
        self.accepted()
            .into_iter()
            .filter(|(_, body)| body["request_id"] == request_id)
            .map(|(id, _)| id)
            .collect()
    }

    /// Wait until `n` submissions arrived.
    fn wait_attempts(&self, n: usize) {
        let (lock, cv) = &*self.state;
        let guard = lock.lock().unwrap();
        let (guard, timeout) = cv
            .wait_timeout_while(guard, Duration::from_secs(60), |s| s.attempts.len() < n)
            .unwrap();
        assert!(
            !timeout.timed_out(),
            "the executor saw {} submission(s), not {n}",
            guard.attempts.len()
        );
    }

    /// Stop `operation_id` when a cancel of it arrives, and report `inventory` (left out when `None`) with it.
    fn stop_on_cancel(&self, operation_id: &str, inventory: Option<Value>) {
        self.state
            .0
            .lock()
            .unwrap()
            .stop_on_cancel
            .insert(operation_id.to_string(), inventory);
    }

    /// Report an accepted operation's state now, with `inventory` (left out when `None`).
    fn report(&self, operation_id: &str, status: &str, inventory: Option<Value>) {
        let mut s = self.state.0.lock().unwrap();
        assert!(
            s.accepted.contains_key(operation_id),
            "an accepted operation"
        );
        let mut report = json!({ "operation_id": operation_id, "status": status });
        if let Some(inv) = inventory {
            report["inventory"] = inv;
        }
        s.reports.insert(operation_id.to_string(), report);
    }

    /// Lose an accepted operation: the executor no longer knows its ID.
    fn forget(&self, operation_id: &str) {
        let mut s = self.state.0.lock().unwrap();
        s.accepted.remove(operation_id);
        s.reports.remove(operation_id);
    }

    /// Finish an accepted operation. The report echoes the versions it was submitted with, then `tweak` may break it.
    fn finish(
        &self,
        operation_id: &str,
        status: &str,
        artifacts: Vec<Value>,
        tweak: impl Fn(&mut Value),
    ) {
        let mut s = self.state.0.lock().unwrap();
        let body = s
            .accepted
            .get(operation_id)
            .cloned()
            .expect("an accepted operation");
        let mut report = json!({
            "operation_id": operation_id,
            "status": status,
            "tool_version": body["tool_version"],
            "policy_version": body["policy_version"],
            "commit_sha": body["commit_sha"],
            "manifest_digest": body["manifest_digest"],
            "summary": format!("{} finished", body["kind"].as_str().unwrap()),
            "error": "the build broke",
            "logs": "step 1 ok\nstep 2 ok\n",
            "artifacts": artifacts,
        });
        tweak(&mut report);
        s.reports.insert(operation_id.to_string(), report);
    }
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

/// Hold the connection open until the peer goes away: the dispatcher never hears back.
fn exec_hang(stream: &mut std::net::TcpStream) {
    use std::io::Read;
    let mut sink = [0u8; 64];
    while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
}

fn exec_serve(mut stream: std::net::TcpStream, state: &(Mutex<ExecState>, Condvar)) {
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
    let (lock, cv) = state;
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.as_str(), segments.as_slice()) {
        ("POST", ["operations"]) => {
            let op: Value = serde_json::from_slice(&body).unwrap();
            let id = op["operation_id"].as_str().unwrap().to_string();
            let mode = {
                let mut s = lock.lock().unwrap();
                s.attempts.push(id.clone());
                let mode = s.modes.pop_front();
                if mode != Some(Mode::BlackHole) {
                    // The executor deduplicates by operation ID: a second submission of an ID is the same work.
                    s.accepted.entry(id.clone()).or_insert(op);
                }
                cv.notify_all();
                mode
            };
            match mode {
                None => exec_respond(&mut stream, 202, &json!({ "operation_id": id })),
                Some(Mode::LoseReply) => {
                    exec_respond(&mut stream, 500, &json!({ "error": "lost" }))
                }
                Some(Mode::BlackHole) | Some(Mode::AcceptThenHang) => exec_hang(&mut stream),
            }
        }
        ("GET", ["operations", id]) => {
            let s = lock.lock().unwrap();
            let reply = match (s.accepted.contains_key(*id), s.reports.get(*id)) {
                (false, _) => None,
                (true, Some(r)) => Some(r.clone()),
                (true, None) => Some(json!({ "operation_id": id, "status": "running" })),
            };
            drop(s);
            match reply {
                Some(r) => exec_respond(&mut stream, 200, &r),
                None => exec_respond(&mut stream, 404, &json!({ "error": "not_found" })),
            }
        }
        ("POST", ["operations", id, "cancel"]) => {
            let mut s = lock.lock().unwrap();
            s.cancels.push(id.to_string());
            if s.accepted.contains_key(*id) {
                if let Some(inventory) = s.stop_on_cancel.get(*id).cloned() {
                    let mut report = json!({ "operation_id": id, "status": "canceled" });
                    if let Some(inv) = inventory {
                        report["inventory"] = inv;
                    }
                    s.reports.insert(id.to_string(), report);
                }
            }
            drop(s);
            exec_respond(&mut stream, 200, &json!({ "canceled": true }));
        }
        _ => exec_respond(&mut stream, 404, &json!({ "error": "not_found" })),
    }
}

/// The Platform binary on `db`, with an executor and dispatch settings.
/// A setting that arms a defeat hook runs the defeat build. Every other run is the shipped build.
fn dispatch_cmd(pg: &TestPg, db: &str, data_dir: &Path, env: &[(&str, String)]) -> Command {
    let exe = if env.iter().any(|(k, _)| *k == common::defeat::ENV) {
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
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// The claim lease and executor timeout the crash tests use. The lease outlasts one executor call.
const TTL: u64 = 4;

fn dispatch_env(
    executor: &Executor,
    interval: u64,
    defeat: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("PLATFORM_EXECUTOR_URL", executor.url.clone()),
        ("PLATFORM_EXECUTOR_TIMEOUT_SECS", (TTL - 1).to_string()),
        ("PLATFORM_DISPATCH_CLAIM_TTL_SECS", TTL.to_string()),
        ("PLATFORM_DISPATCH_INTERVAL_SECS", interval.to_string()),
    ];
    if let Some(d) = defeat {
        env.push((common::defeat::ENV, d.to_string()));
    }
    env
}

fn start_dispatch_api(pg: &TestPg, db: &str, env: &[(&str, String)]) -> Api {
    let dir = Dir::new("dispatch");
    let data_dir = dir.0.join("data");
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = dispatch_cmd(pg, db, &data_dir, env)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Requests here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(&mut Connection::connect(&opts(pg, db)).unwrap());
    let (child, port) = common::spawn_ready(&mut dispatch_cmd(pg, db, &data_dir, env));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        data_dir,
        db_name: db.to_string(),
        _dir: dir,
    }
}

/// SIGKILL the worker, which runs the dispatcher, then the API. Nothing gets a chance to clean up.
fn crash(api: &mut Api) {
    let pid = api.child.id();
    let mut workers = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
    {
        let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        workers.extend(
            children
                .split_whitespace()
                .filter_map(|p| p.parse::<i32>().ok()),
        );
    }
    assert!(!workers.is_empty(), "the API runs a worker");
    for w in &workers {
        // SAFETY: kill(2) on a PID this test's own child spawned.
        assert_eq!(unsafe { libc::kill(*w, libc::SIGKILL) }, 0);
    }
    let _ = api.child.kill();
    let _ = api.child.wait();
}

/// Start a new Platform on the same database and data directory.
fn restart(api: &mut Api, pg: &TestPg, db: &str, env: &[(&str, String)]) {
    let (child, port) = common::spawn_ready(&mut dispatch_cmd(pg, db, &api.data_dir, env));
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
}

/// The operator's token: only the bootstrap token mints `dispatch:operate`, and no member session holds it.
fn operator_token(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["token"].as_str().unwrap().to_string()
}

/// The operator steps the dispatcher for one request now (`POST /v1/requests/:id/dispatch`).
fn dispatch_now(api: &Api, request_id: &str) -> Reply {
    call(
        &format!("{}/v1/requests/{request_id}/dispatch", api.origin),
        "POST",
        Some(&operator_token(api)),
        None,
        None,
    )
}

/// Start an operator's dispatch step that will never get an answer, because the test kills Platform under it.
fn dispatch_in_background(api: &Api, request_id: &str) {
    let url = format!("{}/v1/requests/{request_id}/dispatch", api.origin);
    let token = operator_token(api);
    std::thread::spawn(move || {
        let _ = ureq::post(&url)
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(Duration::from_secs(120))
            .call();
    });
}

fn dispatch_record(api: &Api, a: &Agent, request_id: &str) -> Value {
    let r = call(
        &format!("{}/v1/requests/{request_id}/dispatch", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    r.json()
}

/// Wait until the request reaches `status` through the public request API.
fn wait_status(api: &Api, a: &Agent, request_id: &str, status: &str) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let doc = read(api, a, request_id).json();
        if doc["status"] == status {
            return doc;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "request {request_id} never reached {status}: {doc}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Wait until the dispatch record reaches `status` through the public dispatch API.
fn wait_dispatch(api: &Api, a: &Agent, request_id: &str, status: &str) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let doc = dispatch_record(api, a, request_id);
        if doc["status"] == status {
            return doc;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "dispatch of {request_id} never reached {status}: {doc}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn file_kind(api: &Api, a: &Agent, path: &str, key: &str, sha: &str, field: (&str, &str)) -> Value {
    let mut body = json!({ "repository": "app", "commit_sha": sha, field.0: field.1 });
    // A CI request also pins its workflow (`ci_runs.rs`).
    if path == "/v1/ci/runs" {
        body["workflow_digest"] = json!(WORKFLOW);
    }
    let filed = file(api, a, path, key, &body);
    assert_eq!(filed.status, 201, "{}", filed.body);
    filed.json()
}

fn artifact(name: &str, bytes: &[u8]) -> Value {
    json!({
        "name": name,
        "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        "sha256": hex::encode(Sha256::digest(bytes)),
        "mime_type": "application/json",
    })
}

fn results(api: &Api, a: &Agent, request_id: &str) -> Reply {
    call(
        &format!("{}/v1/requests/{request_id}/results", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    )
}

/// Criterion 1: admission records one durable executor identity with the exact versions, and the worker's own
/// dispatcher, with no caller step, submits one scoped operation and publishes its durable result.
#[test]
fn the_dispatcher_submits_one_pinned_operation_and_publishes_its_durable_result() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 1, None);
    let api = start_dispatch_api(&pg, "disp_flow", &env);
    let scratch = Dir::new("disp_flow");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-disp-1",
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();
    let op_id = filed["operation_id"].as_str().unwrap().to_string();
    assert!(op_id.starts_with("op-"), "{filed}");
    assert_eq!(filed["tool_version"], "audit-tool/1");
    assert_eq!(filed["policy_version"], "audit-policy/1");
    assert!(filed["dispatch_status"].is_string(), "{filed}");

    // The record pins the identity and the exact versions before anything leaves Platform.
    let rec = dispatch_record(&api, &a, &id);
    assert_eq!(rec["operation_id"], op_id.as_str());
    assert_eq!(rec["tool_version"], "audit-tool/1");
    assert_eq!(rec["policy_version"], "audit-policy/1");
    assert_eq!(rec["source"]["commit_sha"], sha.as_str());
    assert_eq!(rec["source"]["snapshot_id"], filed["snapshot_id"]);
    assert_eq!(rec["source"]["manifest_digest"], filed["manifest_digest"]);

    // Another tenant learns nothing about the record.
    let b = claim(&api.origin);
    let foreign = call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "GET",
        Some(&b.token),
        None,
        None,
    );
    assert_eq!(foreign.status, 404, "{}", foreign.body);
    // A member session never steps the dispatcher, for its own request or another tenant's.
    for who in [&a, &b] {
        let step = call(
            &format!("{}/v1/requests/{id}/dispatch", api.origin),
            "POST",
            Some(&who.token),
            None,
            None,
        );
        assert_eq!(step.status, 403, "{}", step.body);
    }

    // The worker's sweep submits it. Nobody called dispatch for this tenant.
    ex.wait_attempts(1);
    let running = wait_status(&api, &a, &id, "running");
    assert_eq!(running["dispatch_status"], "submitted");
    let accepted = ex.accepted();
    assert_eq!(
        accepted.keys().cloned().collect::<Vec<_>>(),
        vec![op_id.clone()]
    );
    let op = &accepted[&op_id];
    assert_eq!(op["request_id"], id.as_str());
    assert_eq!(op["tenant_id"], a.tenant.as_str());
    assert_eq!(op["kind"], "audit");
    assert_eq!(op["repository"], "app");
    assert_eq!(op["commit_sha"], sha.as_str());
    assert_eq!(op["snapshot_id"], filed["snapshot_id"]);
    assert_eq!(op["manifest_digest"], filed["manifest_digest"]);
    assert_eq!(op["tool_version"], "audit-tool/1");
    assert_eq!(op["policy_version"], "audit-policy/1");
    assert_eq!(op["params"], json!({ "profile": "default" }));

    let report = br#"{"findings":0}"#;
    ex.finish(
        &op_id,
        "succeeded",
        vec![artifact("report.json", report)],
        |_| {},
    );
    wait_status(&api, &a, &id, "succeeded");

    let res = results(&api, &a, &id);
    assert_eq!(res.status, 200, "{}", res.body);
    let res = res.json();
    assert_eq!(res["status"], "succeeded");
    assert_eq!(res["summary"], "audit finished");
    assert_eq!(res["incarnation"], op_id.as_str());
    assert_eq!(res["artifacts"][0]["name"], "report.json");
    let got = call(
        &format!("{}/v1/requests/{id}/artifacts/report.json", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(got.body.as_bytes(), report);

    let done = dispatch_record(&api, &a, &id);
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["attempts"], 1);
    assert_eq!(done["submit_outcome"], "accepted");
    assert_eq!(ex.attempts(), vec![op_id]);
}

/// Criterion 2, crash before the submission lands: the dispatcher dies while the executor has not accepted the
/// operation. After a restart the lease is honored until it expires. Then the next step looks up the same ID,
/// finds nothing, and submits that same ID. One logical operation, one durable result.
#[test]
fn a_crash_before_the_submission_lands_recovers_the_same_operation_after_the_lease() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    // No sweep: every step in this test is one the test takes.
    let env = dispatch_env(&ex, 3600, None);
    let mut api = start_dispatch_api(&pg, "disp_before", &env);
    let scratch = Dir::new("disp_before");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    // A task: a succeeded CI report would also need a flowd receipt (`ci_runs.rs`), which `tests/ci_runs.rs` covers.
    let filed = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "task-before",
        &sha,
        ("operation", "build"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();
    let op_id = filed["operation_id"].as_str().unwrap().to_string();

    ex.next(Mode::BlackHole);
    dispatch_in_background(&api, &id);
    ex.wait_attempts(1);
    crash(&mut api);
    assert!(ex.accepted().is_empty(), "the submission never landed");

    restart(&mut api, &pg, "disp_before", &env);
    let rec = dispatch_record(&api, &a, &id);
    assert_eq!(rec["status"], "claimed", "{rec}");
    assert_eq!(rec["operation_id"], op_id.as_str());

    // The dead dispatcher's lease still holds. A step now submits nothing.
    let held = dispatch_now(&api, &id);
    assert_eq!(held.status, 200, "{}", held.body);
    assert_eq!(held.json()["status"], "claimed");
    assert_eq!(ex.attempts().len(), 1);

    std::thread::sleep(Duration::from_secs(TTL + 1));
    let resumed = dispatch_now(&api, &id);
    assert_eq!(resumed.status, 200, "{}", resumed.body);
    assert_eq!(resumed.json()["status"], "submitted", "{}", resumed.body);
    assert_eq!(resumed.json()["attempts"], 2);
    assert_eq!(
        ex.attempts(),
        vec![op_id.clone(), op_id.clone()],
        "the same ID, never a fresh one"
    );
    assert_eq!(ex.operations_for(&id), vec![op_id.clone()]);

    ex.finish(&op_id, "succeeded", vec![], |_| {});
    let done = dispatch_now(&api, &id);
    assert_eq!(done.json()["status"], "succeeded", "{}", done.body);
    assert_eq!(read(&api, &a, &id).json()["status"], "succeeded");
    let res = results(&api, &a, &id);
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["summary"], "task finished");
    assert_eq!(ex.operations_for(&id).len(), 1);
}

/// Criterion 2, crash after the submission landed and a lost reply: in both cases the executor holds the
/// operation and Platform does not know. After the lease expires, the worker's own sweep looks up the same ID,
/// finds it, and never submits again. Each request ends as one logical operation and one durable result.
#[test]
fn a_crash_after_submission_and_a_lost_reply_reconcile_to_one_operation_each() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let manual = dispatch_env(&ex, 3600, None);
    let mut api = start_dispatch_api(&pg, "disp_after", &manual);
    let scratch = Dir::new("disp_after");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    // The dispatcher dies after the executor accepted the operation, before the reply.
    let first = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "task-after",
        &sha,
        ("operation", "lint"),
    );
    let first_id = first["request_id"].as_str().unwrap().to_string();
    let first_op = first["operation_id"].as_str().unwrap().to_string();
    ex.next(Mode::AcceptThenHang);
    dispatch_in_background(&api, &first_id);
    ex.wait_attempts(1);
    crash(&mut api);
    assert_eq!(ex.operations_for(&first_id), vec![first_op.clone()]);

    // Restart with the sweep on. It recovers both requests by itself.
    let swept = dispatch_env(&ex, 1, None);
    restart(&mut api, &pg, "disp_after", &swept);

    // The executor accepts the next operation and its reply is lost.
    ex.next(Mode::LoseReply);
    let second = file_kind(
        &api,
        &a,
        "/v1/ci/runs",
        "ci-lost",
        &sha,
        ("operation", "test"),
    );
    let second_id = second["request_id"].as_str().unwrap().to_string();
    let second_op = second["operation_id"].as_str().unwrap().to_string();
    let uncertain = wait_dispatch(&api, &a, &second_id, "claimed");
    // `claimed` commits before the dispatcher looks the ID up and submits it (architecture.md, "Service request
    // dispatch", rule 2), so the record can read `claimed` while the executor has not seen the operation yet.
    // Wait for the executor to receive the second submission before reading what it holds.
    ex.wait_attempts(2);
    assert_eq!(ex.operations_for(&second_id), vec![second_op.clone()]);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while dispatch_record(&api, &a, &second_id)["submit_outcome"] != "unknown" {
        assert!(std::time::Instant::now() < deadline, "{uncertain}");
        std::thread::sleep(Duration::from_millis(100));
    }

    wait_dispatch(&api, &a, &first_id, "submitted");
    wait_dispatch(&api, &a, &second_id, "submitted");
    wait_status(&api, &a, &first_id, "running");
    wait_status(&api, &a, &second_id, "running");
    // One submission each. The recovery looked the operations up and submitted nothing again.
    assert_eq!(ex.attempts(), vec![first_op.clone(), second_op.clone()]);

    ex.finish(
        &first_op,
        "succeeded",
        vec![artifact("lint.json", b"[]")],
        |_| {},
    );
    ex.finish(&second_op, "failed", vec![], |_| {});
    wait_status(&api, &a, &first_id, "succeeded");
    wait_status(&api, &a, &second_id, "failed");
    let r1 = results(&api, &a, &first_id).json();
    assert_eq!(r1["artifacts"][0]["name"], "lint.json");
    let r2 = results(&api, &a, &second_id).json();
    assert_eq!(r2["status"], "failed");
    assert_eq!(r2["summary"], "the build broke");
    assert_eq!(ex.operations_for(&first_id), vec![first_op]);
    assert_eq!(ex.operations_for(&second_id), vec![second_op]);
    assert_eq!(ex.accepted().len(), 2, "two requests, two operations");
}

/// Defeat run for criterion 2: a dispatcher that answers a lost reply with a fresh operation ID makes duplicate
/// work. The same lost reply that reconciles to one operation above ends here with two for one request.
#[test]
fn defeat_run_a_fresh_operation_id_on_retry_duplicates_work() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, Some("fresh-operation-id-on-retry"));
    let api = start_dispatch_api(&pg, "disp_defeat_fresh", &env);
    let scratch = Dir::new("disp_defeat_fresh");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-fresh",
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();

    ex.next(Mode::LoseReply);
    let lost = dispatch_now(&api, &id);
    assert_eq!(lost.json()["submit_outcome"], "unknown", "{}", lost.body);
    std::thread::sleep(Duration::from_secs(TTL + 1));
    let retried = dispatch_now(&api, &id);
    assert_eq!(retried.json()["status"], "submitted", "{}", retried.body);

    let ops = ex.operations_for(&id);
    assert_eq!(ops.len(), 2, "the defeat must show duplicate work: {ops:?}");
    assert_ne!(retried.json()["operation_id"], filed["operation_id"]);
}

/// Defeat run for criterion 1: a dispatcher that marks the record dispatched before the executor holds its
/// identity loses work. The same crash that recovers above leaves this request stranded: the record says
/// submitted, the executor never heard of it, and nothing ever submits it.
#[test]
fn defeat_run_marking_dispatched_before_the_executor_identity_loses_work() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, Some("mark-dispatched-before-identity"));
    let mut api = start_dispatch_api(&pg, "disp_defeat_mark", &env);
    let scratch = Dir::new("disp_defeat_mark");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-mark",
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();

    ex.next(Mode::BlackHole);
    dispatch_in_background(&api, &id);
    ex.wait_attempts(1);
    crash(&mut api);
    restart(&mut api, &pg, "disp_defeat_mark", &env);

    std::thread::sleep(Duration::from_secs(TTL + 1));
    for _ in 0..3 {
        let step = dispatch_now(&api, &id);
        assert_eq!(step.status, 200, "{}", step.body);
    }
    let rec = dispatch_record(&api, &a, &id);
    assert_eq!(rec["status"], "submitted", "{rec}");
    assert_eq!(rec["last_error"], "executor_lost_operation", "{rec}");
    assert!(
        ex.accepted().is_empty(),
        "the work is lost: the executor never held it"
    );
    assert_eq!(ex.attempts().len(), 1, "and nothing ever submits it again");
    assert_ne!(read(&api, &a, &id).json()["status"], "succeeded");
}

/// A report that breaks the pins publishes nothing: a result run under another tool version, an artifact whose
/// bytes do not match its digest, and an artifact name that escapes the request's directory all fail the request.
#[test]
fn a_report_that_breaks_the_pins_fails_the_request_and_publishes_nothing() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let api = start_dispatch_api(&pg, "disp_pins", &env);
    let scratch = Dir::new("disp_pins");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    type Tweak = fn(&mut Value);
    let cases: [(&str, Tweak, &str); 3] = [
        (
            "tool",
            |r| r["tool_version"] = "audit-tool/2".into(),
            "executor_version_mismatch: tool_version",
        ),
        (
            "digest",
            |r| r["artifacts"][0]["sha256"] = "0".repeat(64).into(),
            "executor_artifact_rejected: checksum_mismatch",
        ),
        (
            "escape",
            |r| r["artifacts"][0]["name"] = "../../escape".into(),
            "executor_artifact_rejected: invalid_name",
        ),
    ];
    for (key, tweak, error) in cases {
        let filed = file_kind(&api, &a, "/v1/audits", key, &sha, ("profile", "default"));
        let id = filed["request_id"].as_str().unwrap().to_string();
        let op = filed["operation_id"].as_str().unwrap().to_string();
        assert_eq!(dispatch_now(&api, &id).json()["status"], "submitted");
        ex.finish(
            &op,
            "succeeded",
            vec![artifact("report.json", b"{}")],
            tweak,
        );
        let done = dispatch_now(&api, &id).json();
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["last_error"], error, "{done}");
        let res = results(&api, &a, &id).json();
        assert_eq!(res["status"], "failed");
        assert_eq!(res["summary"], error);
        assert_eq!(res["artifacts"], json!([]), "{res}");
    }
    assert!(!api.data_dir.join("escape").exists());
    assert!(!api.data_dir.join("artifacts").join("escape").exists());
}

/// A cancel of queued work ends it at once. A cancel of running work asks the executor to stop and waits for its
/// confirmation. Nothing is submitted after a cancel, and a late report is never published.
#[test]
fn a_canceled_request_is_never_submitted_again_and_its_late_result_is_dropped() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let api = start_dispatch_api(&pg, "disp_cancel", &env);
    let scratch = Dir::new("disp_cancel");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    let running = file_kind(&api, &a, "/v1/tasks", "task-run", &sha, ("operation", "a"));
    let running_id = running["request_id"].as_str().unwrap().to_string();
    let running_op = running["operation_id"].as_str().unwrap().to_string();
    assert_eq!(
        dispatch_now(&api, &running_id).json()["status"],
        "submitted"
    );
    let queued = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "task-queued",
        &sha,
        ("operation", "b"),
    );
    let queued_id = queued["request_id"].as_str().unwrap().to_string();

    let c = cancel(&api, &a, &running_id, None);
    assert_eq!(c.status, 202, "{}", c.body);
    assert_eq!(c.json()["status"], "cancel_pending");
    assert_eq!(
        dispatch_record(&api, &a, &running_id)["status"],
        "canceling"
    );
    let c = cancel(&api, &a, &queued_id, None);
    assert_eq!(c.status, 200, "{}", c.body);
    assert_eq!(c.json()["status"], "canceled");
    assert_eq!(dispatch_record(&api, &a, &queued_id)["status"], "canceled");
    assert_eq!(ex.cancels(), vec![running_op.clone()]);

    ex.finish(&running_op, "succeeded", vec![], |r| {
        r["inventory"] = clean()
    });
    for id in [&running_id, &queued_id] {
        assert_eq!(dispatch_now(&api, id).json()["status"], "canceled");
        assert_eq!(results(&api, &a, id).status, 404);
    }
    assert_eq!(read(&api, &a, &running_id).json()["status"], "interrupted");
    assert_eq!(read(&api, &a, &queued_id).json()["status"], "canceled");
    assert_eq!(
        ex.attempts(),
        vec![running_op],
        "the queued request was never submitted"
    );
}

/// An inventory with nothing alive: no child and no credential grant.
fn clean() -> Value {
    json!({ "children": [], "credential_grants": [] })
}

/// `POST /v1/requests/<id>/cancel`, pinned to `incarnation` when one is given.
fn cancel(api: &Api, a: &Agent, request_id: &str, incarnation: Option<&str>) -> Reply {
    let body = incarnation.map(|i| json!({ "incarnation": i }));
    call(
        &format!("{}/v1/requests/{request_id}/cancel", api.origin),
        "POST",
        Some(&a.token),
        None,
        body.as_ref(),
    )
}

/// The audit entries of one request with `action`, each entry's detail.
fn audit_details(api: &mut Api, request_id: &str, action: &str) -> Vec<Value> {
    api.db
        .query(
            "select detail::text from audit_log where resource_id = $1 and action = $2 order by id",
            &[Some(request_id), Some(action)],
        )
        .unwrap()
        .rows
        .iter()
        .map(|r| serde_json::from_str(r[0].as_deref().unwrap_or("null")).unwrap())
        .collect()
}

/// The snapshot directories and pin refs the tenant holds now: (directories, their bytes, refs).
fn snapshot_footprint(api: &Api, tenant: &str) -> (usize, u64, usize) {
    fn bytes(p: &Path) -> u64 {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => std::fs::read_dir(p)
                .map(|d| d.flatten().map(|e| bytes(&e.path())).sum())
                .unwrap_or(0),
            Ok(m) => m.len(),
            Err(_) => 0,
        }
    }
    let base = api.data_dir.join("snapshots").join(tenant);
    let dirs: Vec<PathBuf> = std::fs::read_dir(&base)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let size = dirs.iter().map(|d| bytes(d)).sum();
    let refs = Command::new("git")
        .arg("--git-dir")
        .arg(api.data_dir.join("repos").join(tenant).join("app.git"))
        .args(["for-each-ref", "refs/superfield/snapshots/"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    let refs = String::from_utf8_lossy(&refs.stdout).lines().count();
    (dirs.len(), size, refs)
}

/// Submit a queued request and cancel it, `rounds` times. Answers the tenant's snapshot footprint after each cancel.
fn submit_and_cancel(
    api: &Api,
    a: &Agent,
    sha: &str,
    tag: &str,
    rounds: usize,
) -> Vec<(usize, u64, usize)> {
    (0..rounds)
        .map(|i| {
            let filed = file(
                api,
                a,
                "/v1/audits",
                &format!("loop-{tag}-{i}"),
                &json!({ "repository": "app", "commit_sha": sha, "profile": "default" }),
            );
            assert_eq!(filed.status, 201, "{}", filed.body);
            let id = filed.json()["request_id"].as_str().unwrap().to_string();
            let done = cancel(api, a, &id, None);
            assert_eq!(done.status, 200, "{}", done.body);
            assert_eq!(done.json()["status"], "canceled");
            snapshot_footprint(api, &a.tenant)
        })
        .collect()
}

/// A canceled request releases its snapshot directory and pin ref, so a submit-and-cancel loop holds no disk. The
/// loop runs past the tenant's concurrent request cap (10), and the cancel outcome stays `canceled`.
#[test]
fn submit_and_cancel_in_a_loop_keeps_disk_bounded() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_cancel_loop");
    let scratch = Dir::new("cancel_loop");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    let rounds = submit_and_cancel(&api, &a, &sha, "shipped", 12);
    for (i, footprint) in rounds.iter().enumerate() {
        assert_eq!(
            *footprint,
            (0, 0, 0),
            "after cancel {i} the tenant still holds a snapshot"
        );
    }
    let held = api
        .db
        .query(
            "select count(*)::text from source_snapshots where tenant_id = $1::uuid and deleted_at is null",
            &[Some(&a.tenant)],
        )
        .unwrap();
    assert_eq!(held.rows[0][0].as_deref(), Some("0"));
    let canceled = api
        .db
        .query(
            "select count(*)::text from service_requests
             where tenant_id = $1::uuid and status = 'canceled' and expires_at is null",
            &[Some(&a.tenant)],
        )
        .unwrap();
    assert_eq!(
        canceled.rows[0][0].as_deref(),
        Some("12"),
        "the cancel outcome stays"
    );
}

/// Defeat run: with `keep-snapshot-on-cancel` a cancel keeps its snapshot, and every round of the same loop adds a
/// directory and a pin ref.
#[test]
fn defeat_run_keeping_the_snapshot_on_cancel_grows_the_disk() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "requests_cancel_loop_defeat");
    let scratch = Dir::new("cancel_loop_defeat");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    api.rearm(&pg, common::defeat::build(), "keep-snapshot-on-cancel");

    let rounds = submit_and_cancel(&api, &a, &sha, "defeat", 6);
    for (i, (dirs, size, refs)) in rounds.iter().enumerate() {
        assert_eq!(
            (*dirs, *refs),
            (i + 1, i + 1),
            "round {i} kept its snapshot"
        );
        assert!(*size > 0);
    }
    assert!(rounds[5].1 > rounds[0].1, "the bytes grow with the loop");
}

/// Criterion legacy-1: cancel is authorized, idempotent, and names an exact incarnation. Queued work ends
/// `canceled` at once. Starting work, where a dispatcher holds the claim, waits out the lease before it trusts a
/// lookup. Running work reports `cancel_pending`, then `cleanup_pending` while a child survives, and ends
/// `interrupted` only when the executor reports nothing alive. A stale incarnation and a foreign tenant change
/// nothing.
#[test]
fn cancel_names_the_exact_incarnation_and_reports_pending_cleanup_before_it_ends() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let mut api = start_dispatch_api(&pg, "cancel_states", &env);
    let scratch = Dir::new("cancel_states");
    let a = claim(&api.origin);
    let b = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    // Queued: no executor ever held it.
    let queued = file_kind(&api, &a, "/v1/ci/runs", "ci-q", &sha, ("operation", "q"));
    let queued_id = queued["request_id"].as_str().unwrap().to_string();
    let queued_op = queued["operation_id"].as_str().unwrap().to_string();
    let stale = format!("op-{}", uuid::Uuid::new_v4());
    let refused = cancel(&api, &a, &queued_id, Some(&stale));
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.json()["error"], "stale_incarnation");
    assert_eq!(read(&api, &a, &queued_id).json()["status"], "queued");
    let done = cancel(&api, &a, &queued_id, Some(&queued_op));
    assert_eq!(done.status, 200, "{}", done.body);
    let doc = done.json();
    assert_eq!(doc["status"], "canceled");
    assert_eq!(doc["replayed"], false);
    assert_eq!(doc["cancellation"]["state"], "canceled");
    assert_eq!(doc["cancellation"]["final"], true);
    assert_eq!(doc["cancellation"]["incarnation"], queued_op.as_str());
    assert_eq!(doc["cancellation"]["requested_by"], a.agent_id.as_str());
    let again = cancel(&api, &a, &queued_id, None);
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.json()["replayed"], true);
    assert_eq!(again.json()["cancellation"], doc["cancellation"]);
    assert_eq!(dispatch_now(&api, &queued_id).json()["status"], "canceled");
    assert!(ex.attempts().is_empty(), "queued work is never submitted");
    assert!(ex.cancels().is_empty(), "nothing downstream to stop");

    // Running: the executor holds the operation.
    let running = file_kind(&api, &a, "/v1/tasks", "task-r", &sha, ("operation", "r"));
    let run_id = running["request_id"].as_str().unwrap().to_string();
    let run_op = running["operation_id"].as_str().unwrap().to_string();
    assert_eq!(dispatch_now(&api, &run_id).json()["status"], "submitted");

    // Another tenant cannot cancel it, and learns nothing, even with the right incarnation.
    for inc in [None, Some(run_op.as_str())] {
        let foreign = cancel(&api, &b, &run_id, inc);
        assert_eq!(foreign.status, 404, "{}", foreign.body);
        assert_eq!(foreign.json()["error"], "not_found");
    }
    let stale = cancel(&api, &a, &run_id, Some(&stale));
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(stale.json()["error"], "stale_incarnation");
    assert_eq!(read(&api, &a, &run_id).json()["status"], "running");
    assert!(
        ex.cancels().is_empty(),
        "a refused cancel reaches no executor"
    );

    let pending = cancel(&api, &a, &run_id, Some(&run_op));
    assert_eq!(pending.status, 202, "{}", pending.body);
    let doc = pending.json();
    assert_eq!(doc["status"], "cancel_pending");
    assert_eq!(doc["cancellation"]["final"], false);
    assert_eq!(doc["cancellation"]["executor_status"], "running");
    assert_eq!(ex.cancels(), vec![run_op.clone()], "the exact incarnation");
    assert_eq!(dispatch_record(&api, &a, &run_id)["status"], "canceling");

    // A repeat is the same cancel: nothing new is recorded.
    let again = cancel(&api, &a, &run_id, None);
    assert_eq!(again.status, 202, "{}", again.body);
    assert_eq!(again.json()["replayed"], true);
    assert_eq!(audit_details(&mut api, &run_id, "request.cancel").len(), 1);

    // The executor stops the run, but a child VM and a credential grant are still alive.
    ex.report(
        &run_op,
        "canceled",
        Some(json!({ "children": [{ "id": "vm-7" }], "credential_grants": ["grant-3"] })),
    );
    dispatch_now(&api, &run_id);
    let doc = read(&api, &a, &run_id).json();
    assert_eq!(doc["status"], "cleanup_pending", "{doc}");
    assert_eq!(doc["cancellation"]["last_error"], "survivors_remain");
    assert_eq!(
        doc["cancellation"]["inventory"]["children"]["ids"],
        json!(["vm-7"])
    );
    assert_eq!(
        doc["cancellation"]["inventory"]["credential_grants"]["ids"],
        json!(["grant-3"])
    );
    // Nothing of the run is accepted while the cancel is open: no member route publishes a result or an artifact.
    for path in ["publish", "results", "artifacts"] {
        let r = call(
            &format!("{}/v1/requests/{run_id}/{path}", api.origin),
            "POST",
            Some(&a.token),
            None,
            Some(
                &json!({ "incarnation": run_op, "status": "succeeded", "logs": "", "artifacts": [] }),
            ),
        );
        assert!(
            matches!(r.status, 404 | 405),
            "{path}: {} {}",
            r.status,
            r.body
        );
    }
    assert_eq!(read(&api, &a, &run_id).json()["artifacts"], json!([]));

    // The child ends and the grant is revoked: the request ends interrupted.
    ex.report(&run_op, "canceled", Some(clean()));
    dispatch_now(&api, &run_id);
    let doc = read(&api, &a, &run_id).json();
    assert_eq!(doc["status"], "interrupted", "{doc}");
    assert_eq!(doc["cancellation"]["final"], true);
    assert_eq!(doc["cancellation"]["executor_status"], "canceled");
    assert_eq!(doc["cancellation"]["inventory"]["children"]["count"], 0);
    assert_eq!(dispatch_record(&api, &a, &run_id)["status"], "canceled");
    assert_eq!(results(&api, &a, &run_id).status, 404);
    assert_eq!(ex.attempts(), vec![run_op.clone()], "submitted once");

    // Starting: a dispatcher holds the claim and its submission has not landed.
    let starting = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-s",
        &sha,
        ("profile", "default"),
    );
    let start_id = starting["request_id"].as_str().unwrap().to_string();
    let start_op = starting["operation_id"].as_str().unwrap().to_string();
    ex.next(Mode::BlackHole);
    dispatch_in_background(&api, &start_id);
    ex.wait_attempts(2);
    let pending = cancel(&api, &a, &start_id, Some(&start_op));
    assert_eq!(pending.status, 202, "{}", pending.body);
    let doc = pending.json();
    assert_eq!(doc["cancellation"]["dispatch_status_at_cancel"], "claimed");
    // The executor does not hold it, but a submission may still be in flight until the lease ends.
    assert_eq!(
        doc["cancellation"]["last_error"], "awaiting_claim_expiry",
        "{doc}"
    );
    std::thread::sleep(Duration::from_secs(TTL + 1));
    dispatch_now(&api, &start_id);
    let doc = read(&api, &a, &start_id).json();
    assert_eq!(doc["status"], "canceled", "{doc}");
    assert!(!ex.accepted().contains_key(&start_op), "it never ran");
    assert_eq!(
        ex.attempts().iter().filter(|o| **o == start_op).count(),
        1,
        "the cancel stopped every later submission"
    );

    // Each final outcome is audited once, with its state.
    for (id, state) in [
        (&queued_id, "canceled"),
        (&run_id, "interrupted"),
        (&start_id, "canceled"),
    ] {
        assert_eq!(audit_details(&mut api, id, "request.cancel").len(), 1);
        let outcomes = audit_details(&mut api, id, "request.cancel_outcome");
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0]["state"], state);
        assert_eq!(outcomes[0]["tenant_id"], a.tenant.as_str());
    }
}

/// Test plan: restart the dispatcher. A pending cancel survives a SIGKILL of the worker, and the restarted sweep
/// asks the executor again until it confirms. A submission that landed while starting is found and stopped. An
/// operation the executor accepted and then lost ends `unknown`, never `canceled`.
#[test]
fn a_pending_cancel_survives_a_restart_and_a_lost_operation_ends_unknown() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let manual = dispatch_env(&ex, 3600, None);
    let mut api = start_dispatch_api(&pg, "cancel_restart", &manual);
    let scratch = Dir::new("cancel_restart");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    // Running, canceled, and the executor has not stopped it when the worker dies.
    let first = file_kind(&api, &a, "/v1/tasks", "task-1", &sha, ("operation", "one"));
    let first_id = first["request_id"].as_str().unwrap().to_string();
    let first_op = first["operation_id"].as_str().unwrap().to_string();
    assert_eq!(dispatch_now(&api, &first_id).json()["status"], "submitted");
    assert_eq!(cancel(&api, &a, &first_id, None).status, 202);

    // Starting: the submission landed and the reply never came back before the worker died.
    let second = file_kind(&api, &a, "/v1/ci/runs", "ci-2", &sha, ("operation", "two"));
    let second_id = second["request_id"].as_str().unwrap().to_string();
    let second_op = second["operation_id"].as_str().unwrap().to_string();
    ex.next(Mode::AcceptThenHang);
    dispatch_in_background(&api, &second_id);
    ex.wait_attempts(2);
    crash(&mut api);

    // Running, then lost by the executor.
    restart(&mut api, &pg, "cancel_restart", &manual);
    assert_eq!(read(&api, &a, &first_id).json()["status"], "cancel_pending");
    assert_eq!(dispatch_record(&api, &a, &second_id)["status"], "claimed");
    let pending = cancel(&api, &a, &second_id, Some(&second_op));
    assert_eq!(pending.status, 202, "{}", pending.body);
    // The executor holds the operation the dead dispatcher submitted, so the cancel waits for it to stop.
    assert_eq!(pending.json()["cancellation"]["executor_status"], "running");

    let third = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "task-3",
        &sha,
        ("operation", "three"),
    );
    let third_id = third["request_id"].as_str().unwrap().to_string();
    let third_op = third["operation_id"].as_str().unwrap().to_string();
    assert_eq!(dispatch_now(&api, &third_id).json()["status"], "submitted");
    assert_eq!(cancel(&api, &a, &third_id, None).status, 202);
    ex.forget(&third_op);
    dispatch_now(&api, &third_id);
    let doc = read(&api, &a, &third_id).json();
    assert_eq!(doc["status"], "unknown", "{doc}");
    assert_eq!(doc["cancellation"]["last_error"], "executor_lost_operation");
    assert_eq!(dispatch_record(&api, &a, &third_id)["status"], "canceled");

    // The executor stops both. The restarted worker's own sweep finds out, with no caller step.
    let cancels_before = ex.cancels().len();
    ex.report(&first_op, "canceled", Some(clean()));
    ex.stop_on_cancel(&second_op, Some(clean()));
    crash(&mut api);
    let swept = dispatch_env(&ex, 1, None);
    restart(&mut api, &pg, "cancel_restart", &swept);
    wait_status(&api, &a, &first_id, "interrupted");
    wait_status(&api, &a, &second_id, "interrupted");
    assert!(ex.cancels().len() > cancels_before, "the sweep asked again");
    assert_eq!(ex.operations_for(&first_id), vec![first_op.clone()]);
    assert_eq!(ex.operations_for(&second_id), vec![second_op.clone()]);
    assert_eq!(
        ex.attempts(),
        vec![first_op, second_op, third_op],
        "nothing was submitted again"
    );
    for id in [&first_id, &second_id, &third_id] {
        assert_eq!(results(&api, &a, id).status, 404);
    }
    // The audit holds every final outcome. The sweep writes it, so wait for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while audit_details(&mut api, &second_id, "request.cancel_outcome").is_empty() {
        assert!(std::time::Instant::now() < deadline, "no audited outcome");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        audit_details(&mut api, &third_id, "request.cancel_outcome")[0]["state"],
        "unknown"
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

/// Criterion legacy-2: a cancel races the executor's completion on several requests at once. Each request ends with
/// one outcome. Either the completion was recorded first: the result and its artifact are published, the run is
/// billed once, and the cancel answers `409 already_terminal`. Or the cancel was recorded first: nothing of the run
/// is published, nothing is billed, and the request ends `interrupted` with the executor's completion on record.
/// Repeated steps and cancels change neither.
#[test]
fn a_cancel_racing_completion_ends_with_one_outcome_billed_at_most_once() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let db = "cancel_race";
    let mut api = start_dispatch_api(&pg, db, &env);
    let scratch = Dir::new("cancel_race");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    prepay(&mut api, &a.tenant, 10_000);

    // Completion first, then the cancel.
    let early = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "race-early",
        &sha,
        ("operation", "e"),
    );
    let early_id = early["request_id"].as_str().unwrap().to_string();
    let early_op = early["operation_id"].as_str().unwrap().to_string();
    let early_usage = early["usage_identity"].as_str().unwrap().to_string();
    assert_eq!(dispatch_now(&api, &early_id).json()["status"], "submitted");
    ex.finish(
        &early_op,
        "succeeded",
        vec![artifact("out.txt", b"done")],
        |r| r["inventory"] = clean(),
    );
    assert_eq!(dispatch_now(&api, &early_id).json()["status"], "succeeded");
    let late = cancel(&api, &a, &early_id, Some(&early_op));
    assert_eq!(late.status, 409, "{}", late.body);
    assert_eq!(late.json()["error"], "already_terminal");
    assert_eq!(read(&api, &a, &early_id).json()["status"], "succeeded");
    assert!(read(&api, &a, &early_id).json()["cancellation"].is_null());
    assert_eq!(billed(&mut api, &early_usage), 1);

    // The cancel first, then the completion: the run's output and its bill are dropped.
    let first = file_kind(
        &api,
        &a,
        "/v1/tasks",
        "race-cancel",
        &sha,
        ("operation", "c"),
    );
    let first_id = first["request_id"].as_str().unwrap().to_string();
    let first_op = first["operation_id"].as_str().unwrap().to_string();
    let first_usage = first["usage_identity"].as_str().unwrap().to_string();
    assert_eq!(dispatch_now(&api, &first_id).json()["status"], "submitted");
    assert_eq!(cancel(&api, &a, &first_id, None).status, 202);
    ex.finish(
        &first_op,
        "succeeded",
        vec![artifact("out.txt", b"late")],
        |r| r["inventory"] = clean(),
    );
    for _ in 0..3 {
        dispatch_now(&api, &first_id);
        assert_eq!(cancel(&api, &a, &first_id, None).status, 200);
    }
    let doc = read(&api, &a, &first_id).json();
    assert_eq!(doc["status"], "interrupted", "{doc}");
    assert_eq!(doc["cancellation"]["executor_status"], "succeeded");
    assert_eq!(doc["artifacts"], json!([]), "{doc}");
    assert_eq!(results(&api, &a, &first_id).status, 404);
    let got = call(
        &format!("{}/v1/requests/{first_id}/artifacts/out.txt", api.origin),
        "GET",
        Some(&a.token),
        None,
        None,
    );
    assert_ne!(got.status, 200, "{}", got.body);
    assert_eq!(billed(&mut api, &first_usage), 0);
    assert_eq!(
        audit_details(&mut api, &first_id, "request.cancel_outcome").len(),
        1
    );

    // Both at once, on several requests.
    let mut racing = Vec::new();
    for i in 0..6 {
        let filed = file_kind(
            &api,
            &a,
            "/v1/tasks",
            &format!("race-{i}"),
            &sha,
            ("operation", "race"),
        );
        let id = filed["request_id"].as_str().unwrap().to_string();
        let op = filed["operation_id"].as_str().unwrap().to_string();
        let usage = filed["usage_identity"].as_str().unwrap().to_string();
        assert_eq!(dispatch_now(&api, &id).json()["status"], "submitted");
        ex.finish(&op, "succeeded", vec![artifact("out.txt", b"raced")], |r| {
            r["inventory"] = clean()
        });
        racing.push((id, usage));
    }
    let origin = api.origin.clone();
    // The member cancels. The operator steps the dispatcher.
    let (member, operator) = (a.token.clone(), operator_token(&api));
    let threads: Vec<_> = racing
        .iter()
        .flat_map(|(id, _)| {
            ["cancel", "dispatch"].map(|step| {
                let url = format!("{origin}/v1/requests/{id}/{step}");
                let token = if step == "cancel" {
                    member.clone()
                } else {
                    operator.clone()
                };
                std::thread::spawn(move || call(&url, "POST", Some(&token), None, None))
            })
        })
        .collect();
    for t in threads {
        let r = t.join().unwrap();
        assert!(matches!(r.status, 200 | 202 | 409), "{}", r.body);
    }
    for (id, usage) in &racing {
        // Let any open cancel finish reconciling.
        for _ in 0..3 {
            dispatch_now(&api, id);
        }
        let doc = read(&api, &a, id).json();
        match doc["status"].as_str().unwrap() {
            "succeeded" => {
                assert!(doc["cancellation"].is_null(), "{doc}");
                assert_eq!(
                    results(&api, &a, id).json()["artifacts"][0]["name"],
                    "out.txt"
                );
                assert_eq!(billed(&mut api, usage), 1, "{doc}");
                assert_eq!(cancel(&api, &a, id, None).status, 409);
            }
            "interrupted" => {
                assert_eq!(doc["cancellation"]["executor_status"], "succeeded", "{doc}");
                assert_eq!(results(&api, &a, id).status, 404);
                assert_eq!(doc["artifacts"], json!([]), "{doc}");
                assert_eq!(billed(&mut api, usage), 0, "{doc}");
                assert_eq!(
                    audit_details(&mut api, id, "request.cancel_outcome").len(),
                    1
                );
            }
            other => panic!("request {id} ended {other}: {doc}"),
        }
    }
    assert_eq!(ex.accepted().len(), 8, "one operation per request");
    assert_eq!(ex.attempts().len(), 8, "and each submitted once");
}

/// Defeat run for criterion legacy-2: the shipped build keeps a cancel open while the executor reports a live
/// child, a live credential grant, or no inventory at all. A build that acknowledges the cancel while something
/// survives ends the request with the child and the grant still alive.
#[test]
fn defeat_run_acknowledging_a_cancel_while_a_child_or_grant_survives() {
    let pg = melt_runtime::testpg::start();
    let ex = Executor::start();
    let env = dispatch_env(&ex, 3600, None);
    let db = "cancel_defeat";
    let mut api = start_dispatch_api(&pg, db, &env);
    let scratch = Dir::new("cancel_defeat");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);

    let survivors = [
        (
            "child",
            Some(json!({ "children": [{ "id": "vm-1" }], "credential_grants": [] })),
        ),
        (
            "grant",
            Some(json!({ "children": [], "credential_grants": [{ "id": "grant-1" }] })),
        ),
        ("silent", None),
    ];
    let mut ids = Vec::new();
    for (key, inventory) in &survivors {
        let filed = file_kind(&api, &a, "/v1/tasks", key, &sha, ("operation", key));
        let id = filed["request_id"].as_str().unwrap().to_string();
        let op = filed["operation_id"].as_str().unwrap().to_string();
        assert_eq!(dispatch_now(&api, &id).json()["status"], "submitted");
        ex.stop_on_cancel(&op, inventory.clone());
        let c = cancel(&api, &a, &id, Some(&op));
        assert_eq!(c.status, 202, "{}", c.body);
        ids.push(id);
    }
    // The shipped build: each stays open, however often it is stepped.
    for id in &ids {
        for _ in 0..2 {
            dispatch_now(&api, id);
        }
        let doc = read(&api, &a, id).json();
        assert_eq!(doc["status"], "cleanup_pending", "{doc}");
        assert_eq!(doc["cancellation"]["final"], false);
    }
    assert_eq!(
        read(&api, &a, &ids[2]).json()["cancellation"]["last_error"],
        "inventory_missing"
    );

    // The defeat build, on the same database: the cancel is acknowledged with the child and the grant alive.
    crash(&mut api);
    let armed = dispatch_env(&ex, 3600, Some("accept-cancel-with-survivors"));
    restart(&mut api, &pg, db, &armed);
    for id in &ids {
        dispatch_now(&api, id);
    }
    let child = read(&api, &a, &ids[0]).json();
    assert_eq!(
        child["status"], "interrupted",
        "the defeat must end the cancel: {child}"
    );
    assert_eq!(child["cancellation"]["inventory"]["children"]["count"], 1);
    let grant = read(&api, &a, &ids[1]).json();
    assert_eq!(grant["status"], "interrupted", "{grant}");
    assert_eq!(
        grant["cancellation"]["inventory"]["credential_grants"]["count"],
        1
    );
}

/// Without an executor nothing is dispatched: a request keeps its identity and stays queued, and a dispatch step
/// is refused by name.
#[test]
fn without_an_executor_requests_stay_queued_and_a_dispatch_step_is_refused() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(&pg, "disp_none");
    let scratch = Dir::new("disp_none");
    let a = claim(&api.origin);
    let sha = tenant_with_app(&api, &a, &scratch);
    let filed = file_kind(
        &api,
        &a,
        "/v1/audits",
        "audit-none",
        &sha,
        ("profile", "default"),
    );
    let id = filed["request_id"].as_str().unwrap().to_string();
    assert_eq!(filed["status"], "queued");
    assert_eq!(filed["dispatch_status"], "pending");

    let refused = dispatch_now(&api, &id);
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_eq!(refused.json()["error"], "executor_unavailable");
    assert_eq!(dispatch_record(&api, &a, &id)["status"], "pending");
    assert_eq!(read(&api, &a, &id).json()["status"], "queued");
}
