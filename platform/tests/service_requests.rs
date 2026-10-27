//! Service requests end to end (`platform/docs/onboarding.md` section 4): real Postgres, the real Platform
//! binary, and the real `git` client against throwaway repositories. Nothing here runs a service. The tests
//! check what Platform records: one record per idempotency key, a SHA the Superfield remote reaches, the
//! pinned versions, the refusals, and the status and artifacts a caller reads back.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::Signature;
use serde_json::{json, Value};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SHA_MISSING: &str = "ffffffffffffffffffffffffffffffffffffffff";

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
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let platform = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", dir.0.join("data"))
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("PLATFORM_DB_HOST", pg.host)
            .env("PLATFORM_DB_PORT", pg.port.to_string())
            .env("PLATFORM_DB_USER", USER)
            .env("PLATFORM_DB_PASSWORD", &pg.password)
            .env("PLATFORM_DB_NAME", db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .stderr(Stdio::null());
        cmd
    };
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
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        _dir: dir,
    }
}

// ---- HTTP ----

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
    Reply {
        status: res.status(),
        body: res.into_string().unwrap(),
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
    let key = melt_auth::token::generate_signing_key().unwrap();
    let public = URL_SAFE_NO_PAD.encode(key.verifying_key().to_sec1_point(false).as_bytes());
    let c = call(
        &format!("{origin}/v1/claims/challenges"),
        "POST",
        None,
        None,
        Some(&json!({ "pairing_address": address, "public_key": public })),
    );
    assert_eq!(c.status, 201, "{}", c.body);
    let c = c.json();
    let mut signed = SIGN_DOMAIN.to_vec();
    signed.extend(
        URL_SAFE_NO_PAD
            .decode(c["message"].as_str().unwrap())
            .unwrap(),
    );
    let sig: Signature = key.sign(&signed);
    let sig = URL_SAFE_NO_PAD.encode(sig.normalize_s().to_bytes());
    let claimed = call(
        &format!("{origin}/v1/claims"),
        "POST",
        None,
        None,
        Some(&json!({ "claim_id": c["claim_id"], "public_key": public, "signature": sig })),
    );
    assert_eq!(claimed.status, 201, "{}", claimed.body);
    let token = claimed.json()["session"]["token"]
        .as_str()
        .unwrap()
        .to_string();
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
    let body = json!({ "repository": "app", "commit_sha": sha, "operation": "unit-tests" });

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
