//! Integration tests for feature `platform-projects-service-enablement`.
//!
//! Test Plan:
//! - Drive actual APIs for two tenants through create/attach/enable/disable and an idempotent existing-data move;
//!   verify original Git push/fetch and service admission.
//! - Defeat run: Trust a body-supplied tenant or skip service enablement and show a foreign/disabled service request is admitted.

mod common;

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
            "proj-{tag}-{}-{}",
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

fn run_moves(pg: &TestPg, db: &str) {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.args(["moves", "run"])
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
    assert!(
        out.status.success(),
        "moves run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn post(api: &Api, token: &str, path: &str, body: &Value) -> Reply {
    call(
        &format!("{}{path}", api.origin),
        "POST",
        Some(token),
        None,
        &[],
        Some(body),
    )
}

fn count(api: &mut Api, sql: &str) -> i64 {
    api.db.query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// A project change and its audit row are one transaction. With the audit store down, creating a project, attaching
/// a repository and enabling a service are each refused and leave no change. With it back, each lands and writes its
/// row. Defeat run: writing the audit after the commit with its error discarded (the old `let _ = log.record...`)
/// answers success and leaves the change, so this test failed on the first refused call.
#[test]
fn an_audit_write_failure_refuses_the_project_change() {
    let pg = melt_runtime::testpg::start();
    let mut api = start_api(&pg, "proj_audit_down");
    let a = claim(&api.origin);
    let made = post(&api, &a.token, "/v1/projects", &json!({ "name": "p" }));
    assert_eq!(made.status, 201, "{}", made.body);
    let pid = made.json()["project_id"].as_str().unwrap().to_string();
    let repo = post(&api, &a.token, "/v1/repos", &json!({ "name": "r" }));
    assert_eq!(repo.status, 201, "{}", repo.body);
    let audited = |api: &mut Api, action: &str| {
        count(
            api,
            &format!("select count(*)::text from audit_log where action = '{action}'"),
        )
    };

    api.db
        .batch_execute(
            "create function refuse_audit() returns trigger language plpgsql as $$
             begin raise exception 'audit store down'; end $$;
             create trigger refuse_audit before insert on audit_log
             for each row execute function refuse_audit()",
        )
        .unwrap();
    let r = post(&api, &a.token, "/v1/projects", &json!({ "name": "q" }));
    assert!(r.status >= 500, "{}: {}", r.status, r.body);
    assert_eq!(
        count(
            &mut api,
            "select count(*)::text from projects where name = 'q'"
        ),
        0
    );
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{pid}/repos"),
        &json!({ "repository": "r" }),
    );
    assert!(r.status >= 500, "{}: {}", r.status, r.body);
    assert_eq!(
        count(
            &mut api,
            "select count(*)::text from repos where name = 'r' and project_id is not null"
        ),
        0
    );
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{pid}/services/audit/enable"),
        &json!({}),
    );
    assert!(r.status >= 500, "{}: {}", r.status, r.body);
    assert_eq!(
        count(&mut api, "select count(*)::text from project_services"),
        0
    );

    api.db
        .batch_execute("drop trigger refuse_audit on audit_log")
        .unwrap();
    let before = audited(&mut api, "project.create");
    let r = post(&api, &a.token, "/v1/projects", &json!({ "name": "q" }));
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(audited(&mut api, "project.create"), before + 1);
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{pid}/repos"),
        &json!({ "repository": "r" }),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(audited(&mut api, "project.attach_repo"), 1);
    let r = post(
        &api,
        &a.token,
        &format!("/v1/projects/{pid}/services/audit/enable"),
        &json!({}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(audited(&mut api, "project.enable_service"), 1);
}

/// The deleted aliases answer 404. The surviving spellings are `/v1/projects/:id/repos`,
/// `/v1/projects/:id/services/:service/enable` and `/disable`, `/v1/eula/rights` and
/// `/v1/artifacts/by-digest/:digest`.
#[test]
fn the_deleted_route_aliases_answer_404() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(&pg, "proj_no_aliases");
    let a = claim(&api.origin);
    let made = post(&api, &a.token, "/v1/projects", &json!({ "name": "p" }));
    let pid = made.json()["project_id"].as_str().unwrap().to_string();
    for path in [
        format!("/v1/projects/{pid}/attach"),
        format!("/v1/projects/{pid}/enable"),
        format!("/v1/projects/{pid}/disable"),
    ] {
        let r = post(
            &api,
            &a.token,
            &path,
            &json!({ "repository": "r", "service": "audit" }),
        );
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    for path in [
        "/v1/eula/status".to_string(),
        format!("/v1/artifacts/{}", "a".repeat(64)),
    ] {
        let r = call(
            &format!("{}{path}", api.origin),
            "GET",
            Some(&a.token),
            None,
            &[],
            None,
        );
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    let r = call(
        &format!("{}/v1/eula/rights", api.origin),
        "GET",
        Some(&a.token),
        None,
        &[],
        None,
    );
    assert_ne!(r.status, 404, "{}", r.body);
}

#[test]
fn two_tenants_project_lifecycle_repository_association_and_service_enablement() {
    let pg = melt_runtime::testpg::start();
    let db = "proj_lifecycle";
    let mut api = start_api(&pg, db);
    let scratch = Dir::new("two_tenants");

    // 1. Two tenants
    let t1 = claim(&api.origin);
    let t2 = claim(&api.origin);
    assert_ne!(t1.tenant, t2.tenant);

    // 2. Existing data move test
    // Create legacy repos so bare Git repositories exist on disk
    let cr1 = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "name": "legacy-one" })),
    );
    assert_eq!(cr1.status, 201, "{}", cr1.body);
    let cr2 = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&t2.token),
        None,
        &[],
        Some(&json!({ "name": "legacy-two" })),
    );
    assert_eq!(cr2.status, 201, "{}", cr2.body);

    // Unassociate them to simulate pre-existing legacy repositories
    api.db
        .batch_execute("update repos set project_id = null where name like 'legacy-%'")
        .unwrap();

    // Verify unassociated state
    let unassociated: String = api
        .db
        .query(
            "select count(*)::text from repos where project_id is null and name like 'legacy-%'",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(unassociated, "2");

    // Run the data move to converge existing repositories into default projects
    run_moves(&pg, db);

    // Verify convergence: repos now have project_id set and pointing to a 'default' project
    let remaining_unassociated: String = api
        .db
        .query(
            "select count(*)::text from repos where project_id is null and name like 'legacy-%'",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(remaining_unassociated, "0");

    let p1_name: String = api
        .db
        .query(
            "select p.name from repos r join projects p on p.project_id = r.project_id where r.owner = $1 and r.name = 'legacy-one'",
            &[Some(&t1.tenant)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(p1_name, "default");

    // Idempotent: run the data move a second time; changes nothing
    run_moves(&pg, db);

    let still_associated: String = api
        .db
        .query(
            "select count(*)::text from repos where project_id is not null and name like 'legacy-%'",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(still_associated, "2");

    // Verify original Git push and fetch on converged legacy repo: URL is preserved
    let leg_dir = scratch.0.join("legacy_local");
    std::fs::create_dir_all(&leg_dir).unwrap();
    let sha_leg = local_repo(&leg_dir, "legacy code\n");
    let push_url = format!("{}/git/{}/legacy-one.git", api.origin, t1.tenant);
    git_ok(
        Some(&t1.token),
        &leg_dir,
        &["push", "-q", &push_url, "HEAD:refs/heads/main"],
    );

    let clone_dir = scratch.0.join("legacy_clone");
    git_ok(
        Some(&t1.token),
        &scratch.0,
        &["clone", "-q", &push_url, clone_dir.to_str().unwrap()],
    );
    let head = git_ok(None, &clone_dir, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_leg);

    // 3. Drive APIs: create projects
    let p1 = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "name": "project-alpha" })),
    );
    assert_eq!(p1.status, 201, "{}", p1.body);
    let p1_doc = p1.json();
    let p1_id = p1_doc["project_id"].as_str().unwrap().to_string();
    assert_eq!(p1_doc["tenant_id"], t1.tenant);
    assert_eq!(p1_doc["name"], "project-alpha");
    assert_eq!(p1_doc["services"]["audit"], false);
    assert_eq!(p1_doc["services"]["ci"], false);
    assert_eq!(p1_doc["services"]["task"], false);
    assert_eq!(p1_doc["services"]["app"], false);

    let p2 = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&t2.token),
        None,
        &[],
        Some(&json!({ "name": "project-beta" })),
    );
    assert_eq!(p2.status, 201, "{}", p2.body);
    let p2_id = p2.json()["project_id"].as_str().unwrap().to_string();

    // Verify tenant isolation: tenant 1 cannot read tenant 2's project
    let get_foreign = call(
        &format!("{}/v1/projects/{p2_id}", api.origin),
        "GET",
        Some(&t1.token),
        None,
        &[],
        None,
    );
    assert_eq!(get_foreign.status, 404);

    let get_own = call(
        &format!("{}/v1/projects/{p1_id}", api.origin),
        "GET",
        Some(&t1.token),
        None,
        &[],
        None,
    );
    assert_eq!(get_own.status, 200);
    assert_eq!(get_own.json()["name"], "project-alpha");

    // 4. Attach repository
    let repo_create = call(
        &format!("{}/v1/repos", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "name": "service-box" })),
    );
    assert_eq!(repo_create.status, 201, "{}", repo_create.body);

    let attach = call(
        &format!("{}/v1/projects/{p1_id}/repos", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "repository": "service-box" })),
    );
    assert_eq!(attach.status, 200, "{}", attach.body);

    let p1_after_attach = call(
        &format!("{}/v1/projects/{p1_id}", api.origin),
        "GET",
        Some(&t1.token),
        None,
        &[],
        None,
    );
    let repos_list = p1_after_attach.json()["repositories"]
        .as_array()
        .unwrap()
        .clone();
    assert!(repos_list.iter().any(|r| r == "service-box"));

    // Cross-tenant attach refused: tenant 1 attempts to attach tenant 2's repo
    let foreign_attach = call(
        &format!("{}/v1/projects/{p1_id}/repos", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "repository": "legacy-two" })),
    );
    assert_eq!(foreign_attach.status, 404);

    // 5. Git push commit to service-box
    let sbox_dir = scratch.0.join("sbox_local");
    std::fs::create_dir_all(&sbox_dir).unwrap();
    let sha_sbox = local_repo(&sbox_dir, "fn main() {}\n");
    let sbox_push_url = format!("{}/git/{}/service-box.git", api.origin, t1.tenant);
    git_ok(
        Some(&t1.token),
        &sbox_dir,
        &["push", "-q", &sbox_push_url, "HEAD:refs/heads/main"],
    );

    // 6. Before service enablement: requests are refused before expensive work
    let pre_enable_audit = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&t1.token),
        Some("pre-enable-audit"),
        &[],
        Some(&json!({ "repository": "service-box", "commit_sha": sha_sbox, "profile": "default" })),
    );
    assert_eq!(pre_enable_audit.status, 403, "{}", pre_enable_audit.body);
    assert_eq!(pre_enable_audit.json()["error"], "service_disabled");

    // 7. Explicit service enablement
    let en_audit = call(
        &format!("{}/v1/projects/{p1_id}/services/audit/enable", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "service": "audit" })),
    );
    assert_eq!(en_audit.status, 200, "{}", en_audit.body);
    assert_eq!(en_audit.json()["enabled"], true);

    // Service request is now admitted
    let admitted_audit = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&t1.token),
        Some("admitted-audit-1"),
        &[],
        Some(&json!({ "repository": "service-box", "commit_sha": sha_sbox, "profile": "default" })),
    );
    assert_eq!(admitted_audit.status, 201, "{}", admitted_audit.body);
    assert_eq!(admitted_audit.json()["status"], "queued");

    // Enable ci, task, app
    for s in ["ci", "task", "app"] {
        let en = call(
            &format!("{}/v1/projects/{p1_id}/services/{s}/enable", api.origin),
            "POST",
            Some(&t1.token),
            None,
            &[],
            None,
        );
        assert_eq!(en.status, 200, "{}", en.body);
    }

    // Verify admission for ci, task, deployment
    let ci_run = call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        Some(&t1.token),
        Some("ci-req-1"),
        &[],
        Some(
            &json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
    );
    assert_eq!(ci_run.status, 201, "{}", ci_run.body);

    let task_run = call(
        &format!("{}/v1/tasks", api.origin),
        "POST",
        Some(&t1.token),
        Some("task-req-1"),
        &[],
        Some(&json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "build" })),
    );
    assert_eq!(task_run.status, 201, "{}", task_run.body);

    let deploy_run = call(
        &format!("{}/v1/deployments", api.origin),
        "POST",
        Some(&t1.token),
        Some("deploy-req-1"),
        &[],
        Some(
            &json!({ "repository": "service-box", "commit_sha": sha_sbox, "artifact_digest": "a".repeat(64) }),
        ),
    );
    assert_eq!(deploy_run.status, 201, "{}", deploy_run.body);

    // 8. Disable service
    let dis_ci = call(
        &format!("{}/v1/projects/{p1_id}/services/ci/disable", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "service": "ci" })),
    );
    assert_eq!(dis_ci.status, 200, "{}", dis_ci.body);
    assert_eq!(dis_ci.json()["enabled"], false);

    // Disabled service is now refused
    let disabled_ci_run = call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        Some(&t1.token),
        Some("ci-req-2"),
        &[],
        Some(
            &json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
    );
    assert_eq!(disabled_ci_run.status, 403, "{}", disabled_ci_run.body);
    assert_eq!(disabled_ci_run.json()["error"], "service_disabled");

    // Cross-tenant service request is refused
    let cross_tenant_req = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&t2.token),
        Some("cross-tenant-1"),
        &[],
        Some(&json!({ "repository": "service-box", "commit_sha": sha_sbox, "profile": "default" })),
    );
    assert_eq!(cross_tenant_req.status, 404);

    // 9. Attributable audit verification
    let audit_entries = api
        .db
        .query(
            "select action, actor_id, resource_id, result
             from audit_log
             where resource_type = 'project' and resource_id = $1
             order by id",
            &[Some(&p1_id)],
        )
        .unwrap();
    let actions: Vec<String> = audit_entries
        .rows
        .iter()
        .map(|r| r[0].clone().unwrap())
        .collect();
    assert!(actions.contains(&"project.create".to_string()));
    assert!(actions.contains(&"project.attach_repo".to_string()));
    assert!(actions.contains(&"project.enable_service".to_string()));
    assert!(actions.contains(&"project.disable_service".to_string()));

    for row in audit_entries.rows {
        assert_eq!(
            row[1].as_deref(),
            Some(format!("agent:{}", t1.agent_id).as_str())
        );
        assert_eq!(row[3].as_deref(), Some("allowed"));
    }

    // 10. Defeat runs. The shipped build holds each gate, even for a request that carries every old
    // `x-defeat-*` header, and with the hook named in its settings. Only the defeat build with the hook armed
    // breaks it.
    use common::defeat::{all_old_headers, build, shipped};
    // Defeat 1: Trust a body-supplied tenant
    // Shipped build: supplying a foreign tenant in the body is refused (never trusted)
    api.rearm(&pg, shipped(), "trust-body-tenant");
    for headers in [vec![], all_old_headers()] {
        // SCOUT(platform-edge-hygiene-and-dead-surface) TEST: once the body tenant fields are gated behind the
        // `defeat-hooks` cargo feature, the shipped build no longer answers 404 here: it ignores the field and creates the project in the
        // caller's own tenant (201), or answers 400 if the request refuses unknown fields; assert that answer.
        let body_foreign = call(
            &format!("{}/v1/projects", api.origin),
            "POST",
            Some(&t1.token),
            None,
            &headers,
            Some(&json!({ "name": "rogue", "tenant_id": t2.tenant })),
        );
        assert_eq!(body_foreign.status, 404, "foreign tenant must be refused");
        // A service request names no tenant: the field is unknown.
        let body_tenant_request = call(
            &format!("{}/v1/ci/runs", api.origin),
            "POST",
            Some(&t1.token),
            Some("ci-body-tenant"),
            &headers,
            Some(
                &json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc", "tenant_id": t2.tenant }),
            ),
        );
        assert_eq!(
            body_tenant_request.status, 400,
            "{}",
            body_tenant_request.body
        );
        assert_eq!(body_tenant_request.json()["error"], "unknown_field");
    }

    // Defeat condition: when trusting body tenant, a foreign tenant request is admitted
    api.rearm(&pg, build(), "trust-body-tenant");
    let defeat_foreign = call(
        &format!("{}/v1/projects", api.origin),
        "POST",
        Some(&t1.token),
        None,
        &[],
        Some(&json!({ "name": "defeat-proj", "tenant_id": t2.tenant })),
    );
    assert_eq!(
        defeat_foreign.status, 201,
        "defeat: body-supplied tenant is trusted"
    );
    assert_eq!(defeat_foreign.json()["tenant_id"], t2.tenant);

    // Defeat 2: Skip service enablement
    // Shipped build: ci service is disabled, so it is refused
    api.rearm(&pg, shipped(), "skip-service-enablement");
    for headers in [vec![], all_old_headers()] {
        let ci_refused = call(
            &format!("{}/v1/ci/runs", api.origin),
            "POST",
            Some(&t1.token),
            Some("ci-defeat-control"),
            &headers,
            Some(
                &json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
            ),
        );
        assert_eq!(ci_refused.status, 403, "{}", ci_refused.body);
        assert_eq!(ci_refused.json()["error"], "service_disabled");
    }

    // Defeat condition: when skipping service enablement, disabled service request is admitted
    api.rearm(&pg, build(), "skip-service-enablement");
    let ci_admitted_defeat = call(
        &format!("{}/v1/ci/runs", api.origin),
        "POST",
        Some(&t1.token),
        Some("ci-defeat-active"),
        &[],
        Some(
            &json!({ "repository": "service-box", "commit_sha": sha_sbox, "operation": "test", "workflow_digest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }),
        ),
    );
    assert_eq!(
        ci_admitted_defeat.status, 201,
        "defeat: disabled service request is admitted"
    );
}
