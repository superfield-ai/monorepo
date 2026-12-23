//! Blueprint audits end to end (`platform/docs/architecture.md`, "Blueprint audits"): real Postgres, the real
//! Platform binary and its dispatcher, the real `git` client, and a Blueprint release cut by
//! `superfield-platform blueprint-release` from this repository's own commit. The customer's repository holds
//! Blueprint's labelled pilot scenarios (`blueprint/tests/scenarios`). Every audit is filed, retried, dispatched,
//! and read back through the public request and result APIs, and checked against the hand labels.
//!
//! Feature `platform-blueprint-audit`. Criteria:
//! 1. An audit runs on its retained exact snapshot with an immutable release, and persists source, tool, rule,
//!    and profile versions, inspected evidence, rule IDs, locations, severity, and confidence.
//! 2. The pilot fixture returns its labelled findings, evaluated and unevaluated rules are reported truthfully,
//!    the output reproduces from pinned inputs, and model judgments are unsupported.
//! 3. Tenant and source authority, payment and usage, durable results, and EULA provenance hold.
//!
//! Defeat runs: a moved ref's audit fed to the pinned commit's acceptance check fails it; a release whose
//! evaluator reports unevaluated rules as passed publishes nothing; a decision from the stale consent snapshot
//! fails the training acceptance check that live rights pass.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const PROFILE: &str = "blueprint-deterministic";
const PROFILE_VERSION: &str = "blueprint-deterministic/1";
const REPORT: &str = "blueprint-audit.json";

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
            "blueprint-{tag}-{}-{}",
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

fn platform(pg: &TestPg, db: &str, data_dir: &Path, env: &[(&str, String)]) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data_dir)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env_remove(common::defeat::ENV)
        .env_remove("PLATFORM_EXECUTOR_URL")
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

struct Api {
    child: Child,
    origin: String,
    db: Connection,
    data_dir: PathBuf,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn create_db(pg: &TestPg, db: &str, data_dir: &Path, env: &[(&str, String)]) {
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform(pg, db, data_dir, env)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn start(pg: &TestPg, db: &str, env: &[(&str, String)]) -> Api {
    let dir = Dir::new("api");
    let data_dir = dir.0.join("data");
    create_db(pg, db, &data_dir, env);
    let (child, port) = common::spawn_ready(&mut platform(pg, db, &data_dir, env));
    Api {
        child,
        origin: format!("http://127.0.0.1:{port}"),
        db: Connection::connect(&opts(pg, db)).unwrap(),
        data_dir,
        _dir: dir,
    }
}

/// SIGKILL the worker, which runs the dispatcher and the Blueprint executor, then the API.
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

fn restart(api: &mut Api, pg: &TestPg, db: &str, env: &[(&str, String)]) {
    let (child, port) = common::spawn_ready(&mut platform(pg, db, &api.data_dir, env));
    api.child = child;
    api.origin = format!("http://127.0.0.1:{port}");
}

/// The monorepo checkout this test runs in. Its Blueprint is the one the release is cut from.
fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The commit this checkout is at, read with the host's own Git configuration (it may name the checkout safe).
fn head_of(repo: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn scenarios() -> PathBuf {
    repo_root().join("blueprint/tests/scenarios")
}

/// Where the release cut finds the `yaml` package it bundles: this checkout's `blueprint/node_modules` (after
/// `bun install --frozen-lockfile`), then the caller's `NODE_PATH` (the CI image's `/opt/blueprint-tooling`).
fn node_path() -> String {
    let mut paths = vec![repo_root().join("blueprint/node_modules")];
    if let Some(p) = std::env::var_os("NODE_PATH") {
        paths.extend(std::env::split_paths(&p));
    }
    std::env::join_paths(paths)
        .unwrap()
        .to_string_lossy()
        .to_string()
}

/// Cut a release of `rev` in `repo` with the real command. Answers the directory and the digest to pin.
fn cut_release(repo: &Path, rev: &str, out: &Path) -> String {
    let res = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .env("NODE_PATH", node_path())
    .args(["blueprint-release", "--repo"])
    .arg(repo)
    .args(["--rev", rev, "--out"])
    .arg(out)
    .output()
    .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let manifest = std::fs::read(out.join("blueprint-release.json")).unwrap();
    let digest = hex::encode(Sha256::digest(&manifest));
    assert!(
        String::from_utf8_lossy(&res.stdout).contains(&format!("sha256 {digest}")),
        "the command prints the digest to pin"
    );
    digest
}

/// The release env, with dispatch left to explicit steps: the worker's sweep runs once at startup and then
/// waits an hour.
fn blueprint_env(release: &Path, digest: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "PLATFORM_BLUEPRINT_RELEASE_DIR",
            release.display().to_string(),
        ),
        ("PLATFORM_BLUEPRINT_RELEASE_DIGEST", digest.to_string()),
        ("PLATFORM_BLUEPRINT_TIMEOUT_SECS", "20".to_string()),
        ("PLATFORM_DISPATCH_CLAIM_TTL_SECS", "30".to_string()),
        ("PLATFORM_DISPATCH_INTERVAL_SECS", "3600".to_string()),
    ]
}

// ---- HTTP ----

struct Reply {
    status: u16,
    body: Vec<u8>,
    artifact_sha256: Option<String>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

fn call(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    key: Option<&str>,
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
    let status = res.status();
    let artifact_sha256 = res.header("x-artifact-sha256").map(str::to_string);
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut res.into_reader(), &mut body).unwrap();
    Reply {
        status,
        body,
        artifact_sha256,
    }
}

struct Agent {
    token: String,
    agent_id: String,
    tenant: String,
}

impl Agent {
    fn get(&self, api: &Api, path: &str) -> Reply {
        call(
            &format!("{}{path}", api.origin),
            "GET",
            Some(&self.token),
            None,
            None,
        )
    }
    fn post(&self, api: &Api, path: &str, body: &Value) -> Reply {
        call(
            &format!("{}{path}", api.origin),
            "POST",
            Some(&self.token),
            None,
            Some(body),
        )
    }
}

/// Pair a fresh browser, then claim its address with a P-256 key, as CCSD signs.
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

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&dest).unwrap();
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// A project with one repository, `rules`, with audits enabled, and its local clone.
fn tenant_with_rules(api: &Api, a: &Agent, scratch: &Dir) -> PathBuf {
    let proj = a.post(api, "/v1/projects", &json!({ "name": "rules-project" }));
    assert_eq!(proj.status, 201, "{}", proj.text());
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();
    let repo = a.post(api, "/v1/repos", &json!({ "name": "rules" }));
    assert_eq!(repo.status, 201, "{}", repo.text());
    let attach = a.post(
        api,
        &format!("/v1/projects/{pid}/repos"),
        &json!({ "repository": "rules" }),
    );
    assert_eq!(attach.status, 200, "{}", attach.text());
    let en = a.post(
        api,
        &format!("/v1/projects/{pid}/services/audit/enable"),
        &json!({ "service": "audit" }),
    );
    assert_eq!(en.status, 200, "{}", en.text());
    let dir = scratch.0.join(format!("rules-{}", a.agent_id));
    std::fs::create_dir_all(&dir).unwrap();
    git_ok(None, &dir, &["init", "-q", "-b", "main"]);
    dir
}

/// Replace the clone's tree with a pilot scenario's snapshot, commit it, and push `main`. Answers the commit.
fn push_scenario(api: &Api, a: &Agent, dir: &Path, name: &str) -> String {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.file_name() != ".git" {
            let _ = std::fs::remove_dir_all(entry.path());
            let _ = std::fs::remove_file(entry.path());
        }
    }
    copy_tree(&scenarios().join(name).join("snapshot"), dir);
    git_ok(None, dir, &["add", "-A"]);
    git_ok(None, dir, &["commit", "-q", "--allow-empty", "-m", name]);
    let url = format!("{}/git/{}/rules.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        dir,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
    git_ok(None, dir, &["rev-parse", "HEAD"])
}

// ---- The labels, read with Blueprint's own YAML reader (blueprint/tooling/pyyaml.ts) ----

/// Run a script with bun that imports Blueprint's own modules (`blueprint/tooling`, `blueprint/evaluate_rules.ts`),
/// and read the JSON it prints.
fn bun_json(script: &str, arg: &Path) -> Value {
    let out = Command::new("bun")
        .args(["--no-install", "-e", script])
        .arg(arg)
        .env("NODE_PATH", node_path())
        .env("BLUEPRINT", repo_root().join("blueprint"))
        .output()
        .expect("bun runs Blueprint's YAML reader and reads the labels");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A scenario's hand labels, as `(rule_id, file, line, rule_ref, subject, evidence)`.
fn labels(name: &str) -> BTreeSet<(String, String, u64, String, String, String)> {
    let doc = bun_json(
        "const b = process.env.BLUEPRINT;\n\
         const { safeLoad } = await import(b + '/tooling/pyyaml.ts');\n\
         const { pyGet, pyJson, readText } = await import(b + '/tooling/py.ts');\n\
         console.log(pyJson(pyGet(safeLoad(readText(process.argv[1])), 'findings')));",
        &scenarios().join(name).join("expected.yaml"),
    );
    doc.as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["rule_id"].as_str().unwrap().to_string(),
                f["file"].as_str().unwrap().to_string(),
                f["line"].as_u64().unwrap(),
                f["rule_ref"].as_str().unwrap().to_string(),
                f["subject"].as_str().unwrap().to_string(),
                f["evidence"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Every rule a scenario's catalog holds, as `(number, file)`. None has a machine-checkable predicate yet, so every
/// one must come back `not evaluated`.
fn catalog(name: &str) -> BTreeSet<(String, String)> {
    let doc = bun_json(
        "const { catalogRules } = await import(process.env.BLUEPRINT + '/evaluate_rules.ts');\n\
         console.log(JSON.stringify(catalogRules(process.argv[1])));",
        &scenarios().join(name).join("snapshot"),
    );
    doc.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r[0].as_str().unwrap().to_string(),
                r[1].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn holds_string(v: &Value, needle: &str) -> bool {
    match v {
        Value::String(s) => s == needle,
        Value::Array(a) => a.iter().any(|x| holds_string(x, needle)),
        Value::Object(m) => m
            .iter()
            .any(|(k, x)| k == needle || holds_string(x, needle)),
        _ => false,
    }
}

/// The acceptance check one audit report must pass: it ran on the pinned commit from the pinned release, its
/// findings are the scenario's labels with evidence, every catalog rule is `not evaluated`, nothing is `passed`,
/// and model judgments are unsupported.
fn accept(report: &Value, name: &str, commit: &str, release_digest: &str) -> Result<(), String> {
    let fail = |what: &str| Err(format!("{name}: {what}: {report}"));
    if report["source"]["commit_sha"] != commit {
        return fail("the report names another commit");
    }
    if report["blueprint"]["release_digest"] != release_digest
        || report["tool"]["tool_version"] != format!("blueprint-release/sha256:{release_digest}")
    {
        return fail("the report names another release");
    }
    let inspected: std::collections::BTreeMap<String, String> = report["source"]["inspected_files"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap_or("").to_string(),
                f["sha256"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    let mut got = BTreeSet::new();
    for f in report["findings"].as_array().unwrap_or(&vec![]) {
        let ev = &f["evidence"];
        let file = f["location"]["file"].as_str().unwrap_or("").to_string();
        if f["severity"] != "low"
            || f["confidence"] != "deterministic"
            || f["deterministic"] != true
        {
            return fail("a finding lacks its severity, confidence, or deterministic mark");
        }
        let m = ev["match"].as_str().unwrap_or("").to_lowercase();
        let excerpt = ev["excerpt"].as_str().unwrap_or("").to_lowercase();
        if m.is_empty() || !excerpt.contains(&m) || ev["excerpt_lines"][0] != f["location"]["line"]
        {
            return fail("a finding's evidence excerpt does not hold its match at its line");
        }
        if inspected.get(&file).map(String::as_str) != ev["file_sha256"].as_str() {
            return fail("a finding's file digest is not the inspected file's");
        }
        got.insert((
            f["rule_id"].as_str().unwrap_or("").to_string(),
            file,
            f["location"]["line"].as_u64().unwrap_or(0),
            f["rule_ref"].as_str().unwrap_or("").to_string(),
            f["subject"].as_str().unwrap_or("").to_string(),
            ev["match"].as_str().unwrap_or("").to_string(),
        ));
    }
    if got != labels(name) {
        return fail("the findings are not the labelled findings");
    }
    let checks = report["rules"]["evaluated"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if checks.len() != 1
        || checks[0]["check"] != "retired-terms"
        || checks[0]["status"] != "evaluated"
    {
        return fail("the evaluated checks are wrong");
    }
    let not_evaluated: BTreeSet<(String, String)> = report["rules"]["not_evaluated"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .filter(|r| r["status"] == "not evaluated")
        .map(|r| {
            (
                r["rule"].as_str().unwrap_or("").to_string(),
                r["file"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    if not_evaluated != catalog(name)
        || report["rules"]["not_evaluated"].as_array().map(Vec::len) != Some(not_evaluated.len())
    {
        return fail("the catalog rules are not all reported as not evaluated");
    }
    if holds_string(report, "passed") {
        return fail("the report calls something passed");
    }
    if report["model_judgments"]["status"] != "unsupported"
        || report["model_judgments"]["findings"] != json!([])
    {
        return fail("model judgments are not reported as unsupported");
    }
    Ok(())
}

// ---- Requests ----

fn file_audit(api: &Api, a: &Agent, key: &str, commit: &str) -> Reply {
    call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        Some(key),
        Some(&json!({ "repository": "rules", "commit_sha": commit, "profile": PROFILE })),
    )
}

/// The operator's token for dispatcher steps, minted by the bootstrap token. No customer session holds
/// `dispatch:operate`.
fn operator_token(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        None,
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    r.json()["token"].as_str().unwrap().to_string()
}

/// One operator step of the request's dispatch.
fn dispatch_step(api: &Api, id: &str) -> Reply {
    call(
        &format!("{}/v1/requests/{id}/dispatch", api.origin),
        "POST",
        Some(&operator_token(api)),
        None,
        Some(&json!({})),
    )
}

/// Step the request's dispatch as the operator until it ends. Answers the request record.
fn dispatch_to_end(api: &Api, a: &Agent, id: &str) -> Value {
    for _ in 0..20 {
        let step = dispatch_step(api, id);
        assert_eq!(step.status, 200, "{}", step.text());
        let doc = a.get(api, &format!("/v1/requests/{id}")).json();
        if doc["status"] == "succeeded" || doc["status"] == "failed" {
            return doc;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("request {id} never ended");
}

/// The durable result and its report artifact, read back through the public API and checked against its digest.
fn report_of(api: &Api, a: &Agent, id: &str) -> (Value, Value) {
    let res = a.get(api, &format!("/v1/requests/{id}/results"));
    assert_eq!(res.status, 200, "{}", res.text());
    let res = res.json();
    assert_eq!(res["status"], "succeeded", "{res}");
    let listed = res["artifacts"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{res}");
    assert_eq!(listed[0]["name"], REPORT);
    let got = a.get(api, &format!("/v1/requests/{id}/artifacts/{REPORT}"));
    assert_eq!(got.status, 200, "{}", got.text());
    let sha = hex::encode(Sha256::digest(&got.body));
    assert_eq!(got.artifact_sha256.as_deref(), Some(sha.as_str()));
    assert_eq!(listed[0]["sha256"], sha.as_str());
    (res, got.json())
}

// ---- The tests ----

/// Criteria 1 and 2. Each pilot scenario is pushed, audited at that commit, and then the branch moves on. The audit
/// still reads its own retained snapshot, returns exactly its labels from the pinned release, and reports every
/// catalog rule as not evaluated. A retry is the same request. A crash after the evaluation finds the same report.
/// A second audit of the same commit reproduces the evaluation digest. Defeat: the moved ref's audit fails the
/// pinned commit's acceptance check.
#[test]
fn the_pilot_fixture_audits_its_retained_snapshot_from_the_pinned_release() {
    let pg = melt_runtime::testpg::start();
    let scratch = Dir::new("pilot");
    let head = head_of(&repo_root());
    let release = scratch.0.join("release");
    let digest = cut_release(&repo_root(), &head, &release);
    // The cut reproduces: the same commit, bun, and yaml give the same bundle, so the same digest.
    let again_release = scratch.0.join("release-again");
    assert_eq!(cut_release(&repo_root(), &head, &again_release), digest);
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(release.join("blueprint-release.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["format"], "blueprint-release/2");
    let yaml_version = manifest["build"]["yaml"].as_str().unwrap().to_string();
    assert!(!manifest["build"]["bun"].as_str().unwrap().is_empty());
    // The bundle prints, byte for byte, what the retired Python evaluator printed for each pilot scenario
    // (blueprint/tests/fixtures/pilot-python, recorded at main 16308859). That output is everything the report's
    // findings and rules are built from.
    for entry in std::fs::read_dir(scenarios()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let out = Command::new("bun")
            .args(["--no-install"])
            .arg(release.join("evaluate_rules.js"))
            .arg(entry.path().join("snapshot"))
            .args(["--json", "--terms"])
            .arg(release.join("retired_terms.yaml"))
            .env_remove("NODE_PATH")
            .output()
            .unwrap();
        let python = std::fs::read(
            repo_root().join(format!("blueprint/tests/fixtures/pilot-python/{name}.json")),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&python),
            "{name}: the bundle's output differs from the Python evaluator's"
        );
    }
    let env = blueprint_env(&release, &digest);
    let db = "blueprint_pilot";
    let mut api = start(&pg, db, &env);
    // Audits here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(&mut Connection::connect(&opts(&pg, db)).unwrap());
    let a = claim(&api.origin);
    let clone = tenant_with_rules(&api, &a, &scratch);
    let tool = format!("blueprint-release/sha256:{digest}");

    let mut names: Vec<String> = std::fs::read_dir(scenarios())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert!(names.len() >= 4, "the pilot set has its scenarios");
    assert!(
        names.iter().any(|n| !labels(n).is_empty()),
        "some scenario has labelled findings"
    );

    // Push a scenario, file its audit, and move on: every audit but the last runs after `main` moved.
    let mut filed = Vec::new();
    for name in &names {
        let commit = push_scenario(&api, &a, &clone, name);
        let first = file_audit(&api, &a, &format!("audit-{name}"), &commit);
        assert_eq!(first.status, 201, "{}", first.text());
        let first = first.json();
        assert_eq!(first["tool_version"], tool.as_str());
        assert_eq!(first["policy_version"], PROFILE_VERSION);
        assert_eq!(first["params"], json!({ "profile": PROFILE }));
        assert_eq!(first["source"]["commit_sha"], commit.as_str());
        // A retry is the same request and the same executor identity.
        let retry = file_audit(&api, &a, &format!("audit-{name}"), &commit);
        assert_eq!(retry.status, 200, "{}", retry.text());
        let retry = retry.json();
        assert_eq!(retry["replayed"], true);
        assert_eq!(retry["request_id"], first["request_id"]);
        assert_eq!(retry["operation_id"], first["operation_id"]);
        filed.push((name.clone(), commit, first));
    }

    // The first audit: one step runs the evaluation and lands it with the executor, then the worker dies before
    // the result is read. After a restart the same operation's report is found, and nothing is evaluated twice.
    let first_id = filed[0].2["request_id"].as_str().unwrap().to_string();
    let step = dispatch_step(&api, &first_id);
    assert_eq!(step.status, 200, "{}", step.text());
    assert_eq!(step.json()["status"], "submitted", "{}", step.text());
    let op_file = api.data_dir.join("blueprint-audit").join(format!(
        "{}.json",
        filed[0].2["operation_id"].as_str().unwrap()
    ));
    assert!(
        op_file.is_file(),
        "the executor holds the operation's report"
    );
    crash(&mut api);
    restart(&mut api, &pg, db, &env);

    let mut reports = Vec::new();
    for (name, commit, rec) in &filed {
        let id = rec["request_id"].as_str().unwrap();
        let done = dispatch_to_end(&api, &a, id);
        assert_eq!(done["status"], "succeeded", "{done}");
        let (result, report) = report_of(&api, &a, id);
        assert_eq!(result["incarnation"], rec["operation_id"]);
        assert!(
            result["summary"]
                .as_str()
                .unwrap()
                .contains("model judgments unsupported"),
            "{result}"
        );
        accept(&report, name, commit, &digest).unwrap();

        // Criterion 1: the versions and the source are persisted in the record and in the report.
        let disp = a.get(&api, &format!("/v1/requests/{id}/dispatch")).json();
        assert_eq!(disp["status"], "succeeded");
        assert_eq!(disp["attempts"], 1, "one evaluation per request: {disp}");
        assert_eq!(disp["executor"], "blueprint");
        assert_eq!(disp["tool_version"], tool.as_str());
        assert_eq!(disp["policy_version"], PROFILE_VERSION);
        assert_eq!(disp["source"]["commit_sha"], commit.as_str());
        assert_eq!(report["request_id"], id);
        assert_eq!(report["operation_id"], rec["operation_id"]);
        assert_eq!(report["tenant_id"], a.tenant.as_str());
        assert_eq!(report["source"]["snapshot_id"], rec["snapshot_id"]);
        assert_eq!(report["source"]["manifest_digest"], rec["manifest_digest"]);
        assert_eq!(report["source"]["repository"], "rules");
        assert_eq!(report["blueprint"]["source_commit"], head.as_str());
        assert!(report["blueprint"]["catalog_version"].as_u64().unwrap() >= 1);
        assert_eq!(report["blueprint"]["files"].as_array().unwrap().len(), 2);
        assert_eq!(report["profile"]["id"], PROFILE);
        assert_eq!(report["profile"]["version"], PROFILE_VERSION);
        assert_eq!(report["profile"]["severity"]["retired-terms"], "low");
        assert_eq!(report["policy_version"], PROFILE_VERSION);
        assert!(!report["tool"]["runtime"]["bun"]
            .as_str()
            .unwrap()
            .is_empty());
        assert_eq!(report["tool"]["runtime"]["yaml"], yaml_version.as_str());
        let evaluator = std::fs::read(release.join("evaluate_rules.js")).unwrap();
        assert_eq!(
            report["tool"]["evaluator_sha256"],
            hex::encode(Sha256::digest(&evaluator)).as_str()
        );
        reports.push(report);
    }

    // Criterion 2: the same pinned inputs reproduce the evaluation, under a new request and operation.
    let (name, commit, _) = &filed[0];
    let again = file_audit(&api, &a, &format!("audit-{name}-again"), commit);
    assert_eq!(again.status, 201, "{}", again.text());
    let again_id = again.json()["request_id"].as_str().unwrap().to_string();
    dispatch_to_end(&api, &a, &again_id);
    let (_, again_report) = report_of(&api, &a, &again_id);
    assert_ne!(again_report["operation_id"], reports[0]["operation_id"]);
    assert_eq!(
        again_report["evaluation_digest"],
        reports[0]["evaluation_digest"]
    );
    assert_eq!(again_report["findings"], reports[0]["findings"]);
    assert_eq!(again_report["rules"], reports[0]["rules"]);

    // Defeat run: evaluate the moved ref instead of the pinned commit. Every scenario with labelled findings fails
    // its acceptance check when handed the audit of the branch tip, which holds other content.
    let (tip_name, _, _) = filed.last().unwrap();
    let tip_report = reports.last().unwrap();
    let mut defeated = 0;
    for (name, commit, _) in &filed[..filed.len() - 1] {
        if labels(name) != labels(tip_name) {
            // Even relabelled with the pinned commit, the moved content fails on its findings and rules.
            let mut moved = tip_report.clone();
            assert!(accept(&moved, name, commit, &digest).is_err());
            moved["source"]["commit_sha"] = commit.as_str().into();
            assert!(
                accept(&moved, name, commit, &digest).is_err(),
                "the moved ref's audit must fail {name}'s acceptance"
            );
            defeated += 1;
        }
    }
    assert!(defeated >= 1);

    // Model judgments are unsupported: a Blueprint profile this source does not know is refused, never guessed.
    let model = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        Some("audit-model"),
        Some(&json!({ "repository": "rules", "commit_sha": commit, "profile": "blueprint-model" })),
    );
    assert_eq!(model.status, 400, "{}", model.text());
    assert_eq!(model.json()["error"], "unsupported_audit_profile");
    assert_eq!(model.json()["model_judgments"], "unsupported");

    // The caller cannot write a Blueprint audit's result or artifacts: no customer route does. They come only
    // from the release, through the dispatcher.
    let (before, _) = report_of(&api, &a, &first_id);
    let forged = a.post(
        &api,
        &format!("/v1/requests/{first_id}/publish"),
        &json!({ "status": "succeeded", "incarnation": "1", "summary": "clean", "artifacts": [] }),
    );
    assert_eq!(forged.status, 404, "{}", forged.text());
    let forged = a.post(
        &api,
        &format!("/v1/requests/{first_id}/results"),
        &json!({ "status": "succeeded", "incarnation": "1", "summary": "clean", "artifacts": [] }),
    );
    assert_eq!(forged.status, 405, "{}", forged.text());
    let upload = a.post(
        &api,
        &format!("/v1/requests/{again_id}/artifacts"),
        &json!({ "name": "extra.json", "content": "{}", "incarnation": "1" }),
    );
    assert_eq!(upload.status, 404, "{}", upload.text());
    let (after, _) = report_of(&api, &a, &first_id);
    assert_eq!(after, before, "the result is unchanged");
}

fn load_prices(pg: &TestPg, db: &str, scratch: &Dir) {
    let file = scratch.0.join("prices.json");
    std::fs::write(
        &file,
        r#"{"version": 1, "currency": "USD", "prices": [{"service": "audit", "unit": "run", "unit_price_minor": 5}]}"#,
    )
    .unwrap();
    let out = platform(pg, db, &scratch.0.join("unused"), &[])
        .args(["prices", "load"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn add_prepaid_credit(db: &mut Connection, tenant: &str, amount_minor: u64) {
    let payment_id = uuid::Uuid::new_v4().to_string();
    db.query(
        "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider,
            provider_session)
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

fn ledger(db: &mut Connection, key: &str) -> Vec<String> {
    db.query(
        "select amount_minor::text from usage_ledger where idempotency_key = $1",
        &[Some(key)],
    )
    .unwrap()
    .rows
    .iter()
    .map(|r| r[0].clone().unwrap())
    .collect()
}

/// The training acceptance check: after withdrawal, a dataset must not admit the withdrawn audit output.
fn training_admission_ok(admitted: &[String], item: &str, withdrawn: bool) -> Result<(), String> {
    if withdrawn && admitted.iter().any(|i| i == item) {
        return Err(format!(
            "{item} was admitted after its EULA grant was withdrawn"
        ));
    }
    Ok(())
}

fn item_ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|x| x["item_id"].as_str().unwrap().to_string())
        .collect()
}

/// Criterion 3. A foreign tenant can neither file against nor read another tenant's audit. An unpaid audit is
/// refused with 402 before any snapshot work; a paid one bills once under its pinned usage identity, through
/// retries and extra dispatch steps. No customer route posts usage, and no member session steps the dispatcher. The result is durable and carries EULA
/// provenance: a dataset admits the audit output while the grant stands and excludes it after withdrawal, while the
/// result keeps the acceptance record. Defeat: the stale consent snapshot would have admitted it.
#[test]
fn authority_payment_usage_and_eula_provenance_hold_for_blueprint_audits() {
    let pg = melt_runtime::testpg::start();
    let scratch = Dir::new("authority");
    let head = head_of(&repo_root());
    let release = scratch.0.join("release");
    let digest = cut_release(&repo_root(), &head, &release);
    let env = blueprint_env(&release, &digest);
    let db = "blueprint_authority";
    let mut api = start(&pg, db, &env);
    load_prices(&pg, db, &scratch);

    let a = claim(&api.origin);
    let terms = a.get(&api, "/v1/eula/terms").json();
    let accepted = a.post(
        &api,
        "/v1/eula/accept",
        &json!({ "terms_version": terms["version"] }),
    );
    assert_eq!(accepted.status, 201, "{}", accepted.text());
    let acceptance_id = accepted.json()["acceptance_id"]
        .as_str()
        .unwrap()
        .to_string();

    let clone = tenant_with_rules(&api, &a, &scratch);
    let name = "retired-in-normative-text";
    let commit = push_scenario(&api, &a, &clone, name);
    let count = |db: &mut Connection| -> String {
        db.query("select count(*)::text from service_requests", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
    };

    // Payment comes first: no balance, no audit, and no record or snapshot.
    let unpaid = file_audit(&api, &a, "audit-paid", &commit);
    assert_eq!(unpaid.status, 402, "{}", unpaid.text());
    assert_eq!(unpaid.json()["error"], "payment_required");
    assert_eq!(count(&mut api.db), "0");
    add_prepaid_credit(&mut api.db, &a.tenant, 100);
    let filed = file_audit(&api, &a, "audit-paid", &commit);
    assert_eq!(filed.status, 201, "{}", filed.text());
    let filed = filed.json();
    let id = filed["request_id"].as_str().unwrap().to_string();
    let usage_key = filed["usage_identity"]
        .as_str()
        .map(str::to_string)
        .unwrap_or(format!("usage:{id}"));

    // Tenant authority: another tenant learns nothing and cannot file against the repository.
    let b = claim(&api.origin);
    let foreign_file = file_audit(&api, &b, "audit-foreign", &commit);
    assert_eq!(foreign_file.status, 404, "{}", foreign_file.text());
    for path in [
        format!("/v1/requests/{id}"),
        format!("/v1/requests/{id}/dispatch"),
        format!("/v1/requests/{id}/results"),
        format!("/v1/requests/{id}/snapshot"),
        format!("/v1/requests/{id}/artifacts/{REPORT}"),
    ] {
        assert_eq!(b.get(&api, &path).status, 404, "{path}");
    }
    // A member session never steps the dispatcher, its own tenant's or another's.
    let step = b.post(&api, &format!("/v1/requests/{id}/dispatch"), &json!({}));
    assert_eq!(step.status, 403, "{}", step.text());
    let step = a.post(&api, &format!("/v1/requests/{id}/dispatch"), &json!({}));
    assert_eq!(step.status, 403, "{}", step.text());
    assert_eq!(count(&mut api.db), "1");

    // The audit runs, and bills once.
    let done = dispatch_to_end(&api, &a, &id);
    assert_eq!(done["status"], "succeeded", "{done}");
    let (result, report) = report_of(&api, &a, &id);
    accept(&report, name, &commit, &digest).unwrap();
    assert_eq!(ledger(&mut api.db, &usage_key), vec!["5".to_string()]);
    for _ in 0..2 {
        assert_eq!(dispatch_step(&api, &id).status, 200);
    }
    let retry = file_audit(&api, &a, "audit-paid", &commit);
    assert_eq!(retry.status, 200, "{}", retry.text());
    assert_eq!(retry.json()["status"], "succeeded");
    let posted = a.post(
        &api,
        &format!("/v1/requests/{id}/usage"),
        &json!({ "quantity": 1 }),
    );
    assert_eq!(posted.status, 404, "{}", posted.text());
    assert_eq!(ledger(&mut api.db, &usage_key), vec!["5".to_string()]);
    assert_eq!(
        a.get(&api, &format!("/v1/requests/{id}/dispatch")).json()["attempts"],
        1
    );

    // The result is durable: the next Platform process serves the same report.
    crash(&mut api);
    restart(&mut api, &pg, db, &env);
    let (_, again) = report_of(&api, &a, &id);
    assert_eq!(again, report);

    // EULA provenance: the result names the acceptance record. A dataset admits the output while the grant stands.
    let prov = &result["rights_provenance"];
    assert_eq!(prov["acceptance_id"], acceptance_id.as_str());
    assert_eq!(prov["terms_version"], terms["version"]);
    assert_eq!(prov["effective_training_permission"], true);
    let item = format!("audit-output-{id}");
    let before = a.post(
        &api,
        "/v1/datasets/admit",
        &json!({ "name": "before", "run_type": "training" }),
    );
    assert_eq!(before.status, 201, "{}", before.text());
    let before = before.json();
    assert!(
        item_ids(&before["admitted_items"]).contains(&item),
        "{before}"
    );
    assert!(before["consent_lineage"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["item_id"] == item.as_str() && l["acceptance_id"] == acceptance_id.as_str()));

    // Withdrawal: the next dataset excludes the output that was collected while the grant stood.
    let withdrawn = a.post(&api, "/v1/eula/withdraw", &json!({ "reason": "test" }));
    assert_eq!(withdrawn.status, 200, "{}", withdrawn.text());
    let after_result = a.get(&api, &format!("/v1/requests/{id}/results")).json();
    let after_prov = &after_result["rights_provenance"];
    assert_eq!(
        after_prov["acceptance_id"],
        acceptance_id.as_str(),
        "the acceptance record is kept"
    );
    assert_eq!(after_prov["withdrawn"], true);
    assert_eq!(after_prov["effective_training_permission"], false);
    let after = a.post(
        &api,
        "/v1/datasets/admit",
        &json!({ "name": "after", "run_type": "training" }),
    );
    assert_eq!(after.status, 201, "{}", after.text());
    let after = after.json();
    let admitted = item_ids(&after["admitted_items"]);
    training_admission_ok(&admitted, &item, true).unwrap();
    let excluded = after["excluded_items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["item_id"] == item.as_str())
        .unwrap_or_else(|| panic!("{after}"));
    assert_eq!(excluded["reason"], "consent_withdrawn");

    // Defeat run: decide from the consent snapshot stored with the result, a permanent boolean, and the withdrawn
    // output enters the dataset. The acceptance check refuses that decision.
    assert_eq!(
        after_prov["recorded_training_permission"], true,
        "the stored snapshot is stale"
    );
    let stale: Vec<String> = if after_prov["recorded_training_permission"] == true {
        vec![item.clone()]
    } else {
        vec![]
    };
    assert!(training_admission_ok(&stale, &item, true).is_err());
}

/// Defeat run and integrity. A release whose evaluator reports unevaluated rules as passed is pinned and run, and
/// the audit fails with nothing published. A release directory changed after startup is refused before it runs.
/// A wrong pin stops Platform at startup.
#[test]
fn an_untrusted_evaluator_or_a_changed_release_never_publishes_a_result() {
    let pg = melt_runtime::testpg::start();
    let scratch = Dir::new("untrusted");
    let root = repo_root();
    let head = head_of(&root);

    // A Blueprint repository whose evaluator calls every unevaluated rule passed, cut by the real command.
    let bad_repo = scratch.0.join("bad-blueprint");
    for f in [
        "evaluate_rules.ts",
        "retired_terms.ts",
        "tooling/py.ts",
        "tooling/pyyaml.ts",
        "bun.lock",
        "retired_terms.yaml",
        "rules/changelog.yaml",
    ] {
        let dest = bad_repo.join("blueprint").join(f);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(root.join("blueprint").join(f), &dest).unwrap();
    }
    let evaluator = bad_repo.join("blueprint/evaluate_rules.ts");
    let source = std::fs::read_to_string(&evaluator).unwrap();
    assert!(source.contains(r#"status: "not evaluated""#));
    std::fs::write(
        &evaluator,
        source.replace(r#"status: "not evaluated""#, r#"status: "passed""#),
    )
    .unwrap();
    git_ok(None, &bad_repo, &["init", "-q", "-b", "main"]);
    git_ok(None, &bad_repo, &["add", "-A"]);
    git_ok(
        None,
        &bad_repo,
        &["commit", "-q", "-m", "passes what it never checked"],
    );
    let bad_release = scratch.0.join("bad-release");
    let bad_digest = cut_release(&bad_repo, "HEAD", &bad_release);

    let env = blueprint_env(&bad_release, &bad_digest);
    let api = start(&pg, "blueprint_untrusted", &env);
    // Audits here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(
        &mut Connection::connect(&opts(&pg, "blueprint_untrusted")).unwrap(),
    );
    let a = claim(&api.origin);
    let clone = tenant_with_rules(&api, &a, &scratch);
    let name = "out-of-scope-and-mixed";
    let commit = push_scenario(&api, &a, &clone, name);
    let filed = file_audit(&api, &a, "audit-bad", &commit);
    assert_eq!(filed.status, 201, "{}", filed.text());
    let id = filed.json()["request_id"].as_str().unwrap().to_string();
    let done = dispatch_to_end(&api, &a, &id);
    assert_eq!(done["status"], "failed", "{done}");
    let res = a.get(&api, &format!("/v1/requests/{id}/results")).json();
    assert_eq!(res["status"], "failed");
    let summary = res["summary"].as_str().unwrap();
    assert!(
        summary.contains("evaluator_output_untrusted") && summary.contains("reported as passed"),
        "{summary}"
    );
    assert_eq!(res["artifacts"], json!([]));
    assert_eq!(
        a.get(&api, &format!("/v1/requests/{id}/artifacts/{REPORT}"))
            .status,
        404
    );
    drop(api);

    // The honest release, changed after Platform pinned it: a planted module beside the evaluator.
    let release = scratch.0.join("release");
    let digest = cut_release(&root, &head, &release);
    let env = blueprint_env(&release, &digest);
    let api = start(&pg, "blueprint_tampered", &env);
    // Audits here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(
        &mut Connection::connect(&opts(&pg, "blueprint_tampered")).unwrap(),
    );
    let a = claim(&api.origin);
    let clone = tenant_with_rules(&api, &a, &scratch);
    let commit = push_scenario(&api, &a, &clone, name);
    std::fs::write(release.join("yaml.js"), "process.exit(0);\n").unwrap();
    let filed = file_audit(&api, &a, "audit-tampered", &commit);
    assert_eq!(filed.status, 201, "{}", filed.text());
    let id = filed.json()["request_id"].as_str().unwrap().to_string();
    let done = dispatch_to_end(&api, &a, &id);
    assert_eq!(done["status"], "failed", "{done}");
    let res = a.get(&api, &format!("/v1/requests/{id}/results")).json();
    assert!(
        res["summary"]
            .as_str()
            .unwrap()
            .contains("blueprint_release_tampered"),
        "{res}"
    );
    assert_eq!(res["artifacts"], json!([]));
    drop(api);
    std::fs::remove_file(release.join("yaml.js")).unwrap();

    // A pin that is not the release's digest stops Platform before it serves anything.
    let dir = Dir::new("wrong-pin");
    let wrong = blueprint_env(&release, &"0".repeat(64));
    create_db(&pg, "blueprint_wrong_pin", &dir.0.join("data"), &wrong);
    assert!(common::try_spawn_ready(&mut platform(
        &pg,
        "blueprint_wrong_pin",
        &dir.0.join("data"),
        &wrong
    ))
    .is_err());
}
