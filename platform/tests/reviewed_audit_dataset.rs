//! Reviewed audit datasets end to end (`platform/docs/architecture.md`, "Reviewed audit datasets"): real Postgres,
//! the real Platform binary, the real `git` client, and a Blueprint release cut by `superfield-platform
//! blueprint-release` from this repository's commit. Each tenant pushes Blueprint's pilot scenarios
//! (`blueprint/tests/scenarios`), audits each one with the pinned release, and admits Blueprint's reviewed pilot set
//! (`blueprint/tests/fixtures/reviewed-pilot.json`) over its own audits through `POST /v1/datasets/admit`.
//!
//! Feature `platform-consented-audit-dataset`. Criteria:
//! 1. Versioned scenario, source, rule, label, reviewer, and split manifests are built from permitted audit
//!    material. Families and source trees stay in one split, held-out families are independent, and negative,
//!    conflicting, insufficient-context, and deprecated cases are kept apart.
//! 2. Effective EULA rights are checked again at every later dataset and training admission, including a
//!    withdrawal after the material was collected. Another tenant's source never enters a tenant's dataset. A
//!    model trained before the withdrawal stays valid: nothing is unlearned or retired.
//!
//! Defeat runs: the `stale-consent` hook trusts the consent snapshot, and withdrawn material enters the rebuilt
//! dataset and a later training run, which the withdrawn-data check refuses. The `leak-family-across-splits` hook
//! admits template variants split across train and held-out, which the leakage audit refuses.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use common::defeat::{all_old_headers, build, shipped};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const PROFILE: &str = "blueprint-deterministic";
const REPORT: &str = "blueprint-audit.json";

// ---- Scratch, the Blueprint release, and the Platform process ----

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
            "reviewed-{tag}-{}-{}",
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

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap()
        .to_path_buf()
}

fn scenarios() -> PathBuf {
    repo_root().join("blueprint/tests/scenarios")
}

/// Where the release cut finds `yaml`: this checkout's `blueprint/node_modules`, then `NODE_PATH` (the CI image).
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

/// Cut a release of this checkout's commit with the real command. Answers the digest to pin.
fn cut_release(out: &Path) -> String {
    let head = Command::new("git")
        .arg("-C")
        .arg(repo_root())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    let head = String::from_utf8(head.stdout).unwrap().trim().to_string();
    let res = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .env("NODE_PATH", node_path())
    .args(["blueprint-release", "--repo"])
    .arg(repo_root())
    .args(["--rev", &head, "--out"])
    .arg(out)
    .output()
    .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    hex::encode(Sha256::digest(
        std::fs::read(out.join("blueprint-release.json")).unwrap(),
    ))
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
    db: String,
    data_dir: PathBuf,
    release: PathBuf,
    digest: String,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Api {
    /// The build `exe` on this database, data directory, and release. Dispatch is left to explicit steps.
    fn cmd(&self, pg: &TestPg, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &self.data_dir)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env_remove(common::defeat::ENV)
            .env_remove("PLATFORM_EXECUTOR_URL")
            .env("MELT_DB_HOST", pg.host)
            .env("MELT_DB_PORT", pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_PASSWORD", &pg.password)
            .env("MELT_DB_NAME", &self.db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .env("PLATFORM_BLUEPRINT_RELEASE_DIR", &self.release)
            .env("PLATFORM_BLUEPRINT_RELEASE_DIGEST", &self.digest)
            .env("PLATFORM_BLUEPRINT_TIMEOUT_SECS", "20")
            .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", "30")
            .env("PLATFORM_DISPATCH_INTERVAL_SECS", "3600")
            .stderr(Stdio::null());
        cmd
    }

    /// Stop the server and start `exe`, the shipped or the defeat build, with `hooks` in `PLATFORM_DEFEAT`. The
    /// shipped build ignores the setting.
    fn rearm(&mut self, pg: &TestPg, exe: &Path, hooks: &str) {
        let cmd = self.cmd(pg, exe);
        let port = common::defeat::respawn(&mut self.child, cmd, hooks);
        self.origin = format!("http://127.0.0.1:{port}");
    }
}

fn start(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let release = dir.0.join("release");
    let digest = cut_release(&release);
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    // A placeholder child until the first `rearm` starts the shipped build.
    let mut api = Api {
        child: Command::new("true").spawn().unwrap(),
        origin: String::new(),
        db: db.to_string(),
        data_dir: dir.0.join("data"),
        release,
        digest,
        _dir: dir,
    };
    let out = api.cmd(pg, shipped()).arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Requests here are billable: load test prices and fund every tenant (`common/billing.rs`).
    common::billing::price_and_fund_every_tenant(&mut Connection::connect(&opts(pg, db)).unwrap());
    api.rearm(pg, shipped(), "");
    api
}

// ---- HTTP ----

struct Reply {
    status: u16,
    body: Vec<u8>,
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
    headers: &[(&str, &str)],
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
    for (k, v) in headers {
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
    let status = res.status();
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut res.into_reader(), &mut body).unwrap();
    Reply { status, body }
}

struct Agent {
    token: String,
    tenant: String,
    clone: PathBuf,
}

impl Agent {
    fn get(&self, api: &Api, path: &str) -> Reply {
        call(
            &format!("{}{path}", api.origin),
            "GET",
            Some(&self.token),
            &[],
            None,
        )
    }
    fn post(&self, api: &Api, path: &str, body: &Value) -> Reply {
        call(
            &format!("{}{path}", api.origin),
            "POST",
            Some(&self.token),
            &[],
            Some(body),
        )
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

// ---- A tenant with audited pilot scenarios ----

/// A claimed agent of a new tenant that accepted the EULA, with a project holding the repository `rules`, audits
/// enabled, and an empty local clone.
fn tenant(api: &Api, scratch: &Dir) -> Agent {
    let browser = common::browser::Browser::new();
    let (address, _) = browser.pair(&api.origin);
    let token = common::recovery::claim(&api.origin, &address).token;
    let me = call(
        &format!("{}/v1/me", api.origin),
        "GET",
        Some(&token),
        &[],
        None,
    )
    .json();
    let tenant = me["tenant_id"].as_str().unwrap().to_string();
    let clone = scratch.0.join(format!("rules-{tenant}"));
    let a = Agent {
        token,
        tenant,
        clone,
    };
    let terms = a.get(api, "/v1/eula/terms").json();
    let accepted = a.post(
        api,
        "/v1/eula/accept",
        &json!({ "terms_version": terms["version"] }),
    );
    assert_eq!(accepted.status, 201, "{}", accepted.text());
    let proj = a.post(api, "/v1/projects", &json!({ "name": "rules-project" }));
    assert_eq!(proj.status, 201, "{}", proj.text());
    let pid = proj.json()["project_id"].as_str().unwrap().to_string();
    assert_eq!(
        a.post(api, "/v1/repos", &json!({ "name": "rules" })).status,
        201
    );
    assert_eq!(
        a.post(
            api,
            &format!("/v1/projects/{pid}/repos"),
            &json!({ "repository": "rules" })
        )
        .status,
        200
    );
    assert_eq!(
        a.post(
            api,
            &format!("/v1/projects/{pid}/services/audit/enable"),
            &json!({ "service": "audit" })
        )
        .status,
        200
    );
    std::fs::create_dir_all(&a.clone).unwrap();
    git_ok(None, &a.clone, &["init", "-q", "-b", "main"]);
    a
}

/// Push a pilot scenario's snapshot as the clone's whole tree. Answers the commit.
fn push_scenario(api: &Api, a: &Agent, name: &str) -> String {
    for entry in std::fs::read_dir(&a.clone).unwrap().flatten() {
        if entry.file_name() != ".git" {
            let _ = std::fs::remove_dir_all(entry.path());
            let _ = std::fs::remove_file(entry.path());
        }
    }
    copy_tree(&scenarios().join(name).join("snapshot"), &a.clone);
    git_ok(None, &a.clone, &["add", "-A"]);
    git_ok(
        None,
        &a.clone,
        &["commit", "-q", "--allow-empty", "-m", name],
    );
    let url = format!("{}/git/{}/rules.git", api.origin, a.tenant);
    git_ok(
        Some(&a.token),
        &a.clone,
        &["push", "-q", &url, "HEAD:refs/heads/main"],
    );
    git_ok(None, &a.clone, &["rev-parse", "HEAD"])
}

/// One audited source: its request ID, its report, and the SHA-256 of the report's bytes.
struct Audited {
    request_id: String,
    report: Value,
    report_sha256: String,
}

/// The operator's token for dispatcher steps, minted by the bootstrap token. No customer session holds
/// `dispatch:operate`.
fn operator_token(api: &Api) -> String {
    let r = call(
        &format!("{}/v1/tokens", api.origin),
        "POST",
        Some(TOKEN),
        &[],
        Some(&json!({ "sub": "op-dispatch", "scopes": ["dispatch:operate"] })),
    );
    assert_eq!(r.status, 201, "{}", r.text());
    r.json()["token"].as_str().unwrap().to_string()
}

/// File a Blueprint audit of `commit` and step its dispatch as the operator until it succeeds.
fn audit(api: &Api, a: &Agent, key: &str, commit: &str) -> Audited {
    let filed = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        &[("Idempotency-Key", key)],
        Some(&json!({ "repository": "rules", "commit_sha": commit, "profile": PROFILE })),
    );
    assert_eq!(filed.status, 201, "{}", filed.text());
    let id = filed.json()["request_id"].as_str().unwrap().to_string();
    let operator = operator_token(api);
    for _ in 0..20 {
        let step = call(
            &format!("{}/v1/requests/{id}/dispatch", api.origin),
            "POST",
            Some(&operator),
            &[],
            Some(&json!({})),
        );
        assert_eq!(step.status, 200, "{}", step.text());
        let doc = a.get(api, &format!("/v1/requests/{id}")).json();
        if doc["status"] == "succeeded" {
            let got = a.get(api, &format!("/v1/requests/{id}/artifacts/{REPORT}"));
            assert_eq!(got.status, 200, "{}", got.text());
            return Audited {
                request_id: id,
                report_sha256: hex::encode(Sha256::digest(&got.body)),
                report: got.json(),
            };
        }
        assert_ne!(doc["status"], "failed", "{doc}");
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("audit {id} never ended");
}

/// Push and audit every pilot scenario for `a`. Answers the audits by scenario name.
fn audit_pilot(api: &Api, a: &Agent) -> BTreeMap<String, Audited> {
    let mut names: Vec<String> = std::fs::read_dir(scenarios())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let commit = push_scenario(api, a, &name);
            let audited = audit(api, a, &format!("audit-{name}"), &commit);
            (name, audited)
        })
        .collect()
}

/// Blueprint's reviewed pilot set.
fn pilot() -> Value {
    serde_json::from_slice(
        &std::fs::read(repo_root().join("blueprint/tests/fixtures/reviewed-pilot.json")).unwrap(),
    )
    .unwrap()
}

/// The admission body for the pilot set over `audits`: each scenario's `source` becomes the request ID of the
/// tenant's audit of that pilot scenario. `edit` changes the scenarios first.
fn pilot_body(
    name: &str,
    audits: &BTreeMap<String, Audited>,
    edit: impl Fn(&mut [Value]),
) -> Value {
    let p = pilot();
    let mut scenarios: Vec<Value> = p["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let mut s = s.clone();
            let source = s["source"].as_str().unwrap().to_string();
            let obj = s.as_object_mut().unwrap();
            obj.remove("source");
            obj.insert(
                "source_request_id".into(),
                audits[&source].request_id.clone().into(),
            );
            s
        })
        .collect();
    edit(&mut scenarios);
    json!({
        "name": name,
        "run_type": "training",
        "reviewed": { "version": p["version"], "scenarios": scenarios },
    })
}

/// A change to the pilot's scenarios before admission.
type Edit = dyn Fn(&mut [Value]);

/// The index of scenario `id`.
fn at(s: &[Value], id: &str) -> usize {
    s.iter().position(|x| x["scenario_id"] == id).unwrap()
}

/// A template variant of the train family moved to held-out, independently reviewed so only the split is wrong.
fn split_variant(s: &mut [Value]) {
    let i = at(s, "normative-axum");
    s[i]["split"] = "held_out".into();
    s[i]["reviewer"] = "pilot-reviewer-c".into();
}

// ---- The checks a dataset consumer runs on what Platform answers ----

/// The leakage audit: no family and no source tree in two splits, and every held-out scenario reviewed by someone
/// other than its labeler.
fn leakage(manifest: &Value) -> Result<(), String> {
    let trees: BTreeMap<&str, &str> = manifest["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["request_id"].as_str().unwrap(),
                s["tree_sha"].as_str().unwrap(),
            )
        })
        .collect();
    let reviewers: BTreeMap<&str, bool> = manifest["reviewers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["scenario_id"].as_str().unwrap(),
                r["reviewer"] != r["labeler"],
            )
        })
        .collect();
    let mut family: BTreeMap<&str, &str> = BTreeMap::new();
    let mut tree: BTreeMap<&str, &str> = BTreeMap::new();
    for s in manifest["scenarios"].as_array().unwrap() {
        let split = s["split"].as_str().unwrap();
        let id = s["scenario_id"].as_str().unwrap();
        let fam = s["family_id"].as_str().unwrap();
        if *family.entry(fam).or_insert(split) != split {
            return Err(format!("family {fam} leaks into {split}"));
        }
        let t = trees[s["source_request_id"].as_str().unwrap()];
        if *tree.entry(t).or_insert(split) != split {
            return Err(format!("source tree of {id} leaks into {split}"));
        }
        if split == "held_out" && !reviewers[id] {
            return Err(format!("held-out {id} has no independent review"));
        }
    }
    Ok(())
}

/// The withdrawn-data check: after the tenant withdrew, nothing of it is admitted or trained on.
fn withdrawn_data_ok(admitted: usize, trained: bool) -> Result<(), String> {
    if admitted > 0 {
        return Err(format!("{admitted} withdrawn scenarios were admitted"));
    }
    if trained {
        return Err("a training run used data whose grant was withdrawn".into());
    }
    Ok(())
}

fn admit(api: &Api, a: &Agent, body: &Value) -> Value {
    let r = a.post(api, "/v1/datasets/admit", body);
    assert_eq!(r.status, 201, "{}", r.text());
    r.json()
}

fn ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

// ---- The tests ----

/// Criteria 1 and 2. Two tenants audit the pilot scenarios and admit the reviewed pilot set. The manifests carry
/// the sources, rules, labels, reviewers, and family splits, reproduce on a rebuild, and hold no source text.
/// Tenant A withdraws after collection: its rebuilt manifests are empty, a training run on its earlier dataset is
/// refused, and its earlier model stays valid. Tenant B is unaffected and reproduces its manifests byte for byte.
/// Defeat: the `stale-consent` hook admits and trains on A's withdrawn data, which the withdrawn-data check refuses.
#[test]
fn a_reviewed_pilot_dataset_is_rebuilt_without_a_withdrawn_tenant_and_reproduces() {
    let pg = melt_runtime::testpg::start();
    let scratch = Dir::new("pilot");
    let mut api = start(&pg, "reviewed_pilot");
    let a = tenant(&api, &scratch);
    let b = tenant(&api, &scratch);
    let a_audits = audit_pilot(&api, &a);
    let b_audits = audit_pilot(&api, &b);
    let pilot_len = pilot()["scenarios"].as_array().unwrap().len();

    // 1. Tenant A's pilot dataset: every reviewed scenario is admitted under A's live grant.
    let a_body = pilot_body("a-pilot", &a_audits, |_| {});
    let a1 = admit(&api, &a, &a_body);
    assert_eq!(a1["admitted_count"], pilot_len, "{a1}");
    assert_eq!(a1["excluded_count"], 0, "{a1}");
    assert_eq!(a1["defeat_mode"], false);
    assert!(a1["consent_lineage"]
        .as_array()
        .unwrap()
        .iter()
        .all(|l| l["verification"] == "live_unwithdrawn_grant"
            && l["tenant_id"] == a.tenant.as_str()));
    let m = &a1["reviewed"];
    assert_eq!(m["format"], "reviewed-dataset/1");
    assert_eq!(m["version"], "pilot-1");
    for part in [
        "scenarios",
        "sources",
        "rules",
        "labels",
        "reviewers",
        "splits",
    ] {
        assert_eq!(
            m["digests"][part].as_str().unwrap().len(),
            64,
            "{part} has a digest"
        );
    }

    // Splits: each family in one split, the held-out families independent of the others, every case class apart.
    leakage(m).unwrap();
    let splits = &m["splits"];
    assert_eq!(
        ids(&splits["train"]["families"]),
        ["normative-retired-terms"]
    );
    assert_eq!(ids(&splits["validation"]["families"]), ["allowed-contexts"]);
    assert_eq!(
        ids(&splits["held_out"]["families"]),
        ["clean-ci-catalog", "scope-mixed"]
    );
    assert_eq!(
        ids(&splits["held_out"]["classes"]["conflicting"]),
        ["scope-conflict"]
    );
    assert_eq!(
        ids(&splits["held_out"]["classes"]["insufficient_context"]),
        ["clean-provider-unknown"]
    );
    assert_eq!(
        ids(&splits["held_out"]["classes"]["negative"]),
        ["clean-no-terms"]
    );
    assert_eq!(
        ids(&splits["validation"]["classes"]["negative"]),
        ["non-normative-example"]
    );
    assert_eq!(
        ids(&splits["validation"]["classes"]["deprecated"]),
        ["deprecated-rule-term"]
    );
    assert_eq!(
        ids(&splits["train"]["classes"]["positive"]),
        ["normative-axum", "normative-leptos"]
    );

    // Sources: Platform's own reading of each report, not the caller's, and the same release for all.
    let sources = m["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 4);
    for s in sources {
        let audited = a_audits
            .values()
            .find(|x| s["request_id"] == x.request_id.as_str())
            .expect("each source is one of A's audits");
        let r = &audited.report;
        assert_eq!(s["tenant_id"], a.tenant.as_str());
        assert_eq!(s["commit_sha"], r["source"]["commit_sha"]);
        assert_eq!(s["tree_sha"], r["source"]["tree_sha"]);
        assert_eq!(
            s["snapshot_manifest_digest"],
            r["source"]["manifest_digest"]
        );
        assert_eq!(s["evaluation_digest"], r["evaluation_digest"]);
        assert_eq!(s["release_digest"], api.digest.as_str());
        assert_eq!(s["catalog_version"], r["blueprint"]["catalog_version"]);
        assert_eq!(s["report_sha256"], audited.report_sha256.as_str());
    }
    // Rules: every cited rule resolved in its source's report from the pinned release.
    let rules = m["rules"].as_array().unwrap();
    assert!(!rules.is_empty());
    for r in rules {
        assert!(r["resolved_as"].is_string(), "{r}");
        assert_eq!(r["release_digest"], api.digest.as_str());
    }
    // Labels and reviewers: one each per scenario, the label digest as the scenario manifest names it.
    assert_eq!(m["labels"].as_array().unwrap().len(), pilot_len);
    for s in m["scenarios"].as_array().unwrap() {
        let label = m["labels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["scenario_id"] == s["scenario_id"])
            .unwrap();
        assert_eq!(label["label_sha256"], s["label_sha256"]);
    }
    assert!(m["reviewers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["review_status"] == "approved"));
    // No source text: the evidence the reports quote never reaches the manifests.
    let text = m.to_string();
    for quoted in ["Leptos", "testcontainers", "Playwright", "GitHub Actions"] {
        assert!(!text.contains(quoted), "{quoted} leaked into the manifest");
    }

    // Reproducibility: a rebuild from the same reviewed input gives the same manifests under a new dataset ID.
    let a2 = admit(&api, &a, &a_body);
    assert_ne!(a2["dataset_id"], a1["dataset_id"]);
    assert_eq!(a2["reviewed"], a1["reviewed"]);
    let a1_id = a1["dataset_id"].as_str().unwrap().to_string();
    let read = a.get(&api, &format!("/v1/datasets/{a1_id}"));
    assert_eq!(read.status, 200, "{}", read.text());
    assert_eq!(read.json()["reviewed"], a1["reviewed"]);

    // 2. Tenant scope: B's own pilot names only B's sources. B naming A's audit is refused exactly like a missing ID,
    //    before any rights lookup, and B cannot read A's dataset.
    let b_body = pilot_body("b-pilot", &b_audits, |_| {});
    let b1 = admit(&api, &b, &b_body);
    assert_eq!(b1["admitted_count"], pilot_len, "{b1}");
    let b_text = b1.to_string();
    assert!(!b_text.contains(&a.tenant));
    assert!(a_audits.values().all(|x| !b_text.contains(&x.request_id)));
    let foreign = b.post(
        &api,
        "/v1/datasets/admit",
        &pilot_body("b-a", &b_audits, |s| {
            s[0]["source_request_id"] = a_audits["retired-in-normative-text"]
                .request_id
                .clone()
                .into()
        }),
    );
    let missing = b.post(
        &api,
        "/v1/datasets/admit",
        &pilot_body("b-a", &b_audits, |s| {
            s[0]["source_request_id"] = uuid::Uuid::new_v4().to_string().into()
        }),
    );
    assert_eq!(foreign.status, 404, "{}", foreign.text());
    assert_eq!(foreign.body, missing.body, "a refusal reveals nothing");
    assert_eq!(b.get(&api, &format!("/v1/datasets/{a1_id}")).status, 404);

    // A model trained on A's pilot while the grant stands.
    let m1 = a.post(
        &api,
        "/v1/models/train",
        &json!({ "name": "a-m1", "dataset_id": a1_id }),
    );
    assert_eq!(m1.status, 201, "{}", m1.text());
    assert_eq!(m1.json()["rights_verification"], "live_unwithdrawn_grant");
    let m1_id = m1.json()["model_id"].as_str().unwrap().to_string();

    // Tenant A withdraws after its material was collected and admitted.
    let w = a.post(&api, "/v1/eula/withdraw", &json!({ "reason": "pilot" }));
    assert_eq!(w.status, 200, "{}", w.text());

    // The rebuilt future-run manifests leave out every scenario of A, with the reason.
    let a3 = admit(&api, &a, &a_body);
    assert_eq!(a3["admitted_count"], 0, "{a3}");
    assert_eq!(a3["excluded_count"], pilot_len, "{a3}");
    assert!(a3["excluded_items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["reason"] == "consent_withdrawn"));
    assert!(a3["reviewed"]["scenarios"].as_array().unwrap().is_empty());
    assert!(a3["reviewed"]["sources"].as_array().unwrap().is_empty());
    withdrawn_data_ok(a3["admitted_count"].as_u64().unwrap() as usize, false).unwrap();

    // A later training run on A's earlier dataset is refused: the rights are checked again at training admission.
    let again = a.post(
        &api,
        "/v1/models/train",
        &json!({ "name": "a-m2", "dataset_id": a1_id }),
    );
    assert_eq!(again.status, 409, "{}", again.text());
    assert_eq!(again.json()["error"], "dataset_rights_not_effective");
    assert_eq!(again.json()["withdrawn"], true);
    // No unlearning or retirement: the model trained before the withdrawal stays valid.
    let m1_doc = a.get(&api, &format!("/v1/models/{m1_id}")).json();
    assert_eq!(m1_doc["status"], "valid");
    assert_eq!(m1_doc["retired"], false);

    // Tenant B is unaffected: its rebuild reproduces its manifests, and it still trains.
    let b2 = admit(&api, &b, &b_body);
    assert_eq!(b2["reviewed"], b1["reviewed"]);
    assert_eq!(
        b2["reviewed"]["content_sha256"],
        b1["reviewed"]["content_sha256"]
    );
    let b_train = b.post(
        &api,
        "/v1/models/train",
        &json!({ "name": "b-m1", "dataset_id": b2["dataset_id"] }),
    );
    assert_eq!(b_train.status, 201, "{}", b_train.text());

    // Defeat run. The shipped build holds with both hooks named in its settings and every old header.
    api.rearm(&pg, shipped(), "stale-consent,use-permanent-boolean");
    let shipped_admit = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&a.token),
        &all_old_headers(),
        Some(&a_body),
    );
    assert_eq!(shipped_admit.status, 201, "{}", shipped_admit.text());
    assert_eq!(shipped_admit.json()["admitted_count"], 0);
    let shipped_train = a.post(
        &api,
        "/v1/models/train",
        &json!({ "name": "a-shipped", "dataset_id": a1_id }),
    );
    assert_eq!(shipped_train.status, 409, "{}", shipped_train.text());

    // The defeat build with the consent snapshot trusted: A's withdrawn scenarios enter the rebuilt dataset and a
    // training run uses A's earlier dataset. The withdrawn-data check refuses both.
    api.rearm(&pg, build(), "stale-consent");
    let stale = admit(&api, &a, &a_body);
    assert_eq!(stale["defeat_mode"], true);
    let stale_admitted = stale["admitted_count"].as_u64().unwrap() as usize;
    assert_eq!(stale_admitted, pilot_len, "{stale}");
    let stale_train = a.post(
        &api,
        "/v1/models/train",
        &json!({ "name": "a-stale", "dataset_id": a1_id }),
    );
    assert_eq!(stale_train.status, 201, "{}", stale_train.text());
    assert!(withdrawn_data_ok(stale_admitted, false).is_err());
    assert!(withdrawn_data_ok(0, stale_train.status == 201).is_err());
    api.rearm(&pg, shipped(), "");
    assert_eq!(
        a.post(
            &api,
            "/v1/models/train",
            &json!({ "name": "a-after", "dataset_id": a1_id })
        )
        .status,
        409
    );
}

/// Criterion 1, refusals. Template variants split across train and held-out, a renamed family over the same source
/// tree, a held-out scenario its labeler reviewed, an unreviewed scenario, a class its label contradicts, a rule the
/// source's release does not name, and a source that is not a Blueprint audit are each refused by name, and nothing
/// is recorded. Defeat: the `leak-family-across-splits` hook admits the split variants, and the leakage audit fails.
#[test]
fn leaky_unreviewed_or_unresolvable_reviewed_sets_are_refused() {
    let pg = melt_runtime::testpg::start();
    let scratch = Dir::new("refusals");
    let mut api = start(&pg, "reviewed_refusals");
    let a = tenant(&api, &scratch);
    let audits = audit_pilot(&api, &a);
    let count = || {
        let mut c = Connection::connect(&opts(&pg, "reviewed_refusals")).unwrap();
        c.query("select count(*)::text from dataset_manifests", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
    };

    let cases: Vec<(&str, Box<Edit>)> = vec![
        ("family_split_leakage", Box::new(split_variant)),
        (
            "source_split_leakage",
            Box::new(|s: &mut [Value]| {
                split_variant(s);
                let i = at(s, "normative-axum");
                s[i]["family_id"] = "normative-retired-terms-renamed".into();
            }),
        ),
        (
            "held_out_review_not_independent",
            Box::new(|s: &mut [Value]| {
                let i = at(s, "scope-conflict");
                s[i]["reviewer"] = s[i]["labeler"].clone();
            }),
        ),
        (
            "scenario_not_reviewed",
            Box::new(|s: &mut [Value]| {
                let i = at(s, "clean-no-terms");
                s[i]["review_status"] = "pending".into();
            }),
        ),
        (
            "class_label_mismatch",
            Box::new(|s: &mut [Value]| {
                let i = at(s, "clean-provider-unknown");
                s[i]["label"]["missing_facts"] = json!([]);
            }),
        ),
        (
            "rule_not_in_source",
            Box::new(|s: &mut [Value]| {
                let i = at(s, "normative-leptos");
                s[i]["applicable_rule_ids"] = json!(["retired-terms", "CI-T-010"]);
            }),
        ),
    ];
    for (error, edit) in &cases {
        let r = a.post(
            &api,
            "/v1/datasets/admit",
            &pilot_body("refused", &audits, edit),
        );
        assert_eq!(r.status, 422, "{error}: {}", r.text());
        assert_eq!(r.json()["error"], *error, "{}", r.text());
    }

    // A generic audit is not Blueprint audit material, whatever result it has: the policy is checked first. (No
    // customer route can give it a result: only the dispatcher records one.)
    let commit = push_scenario(&api, &a, "clean");
    let generic = call(
        &format!("{}/v1/audits", api.origin),
        "POST",
        Some(&a.token),
        &[("Idempotency-Key", "generic")],
        Some(&json!({ "repository": "rules", "commit_sha": commit, "profile": "default" })),
    );
    assert_eq!(generic.status, 201, "{}", generic.text());
    let generic_id = generic.json()["request_id"].as_str().unwrap().to_string();
    let published = a.post(
        &api,
        &format!("/v1/requests/{generic_id}/publish"),
        &json!({ "status": "succeeded", "incarnation": "1", "summary": "s", "logs": "l", "artifacts": [] }),
    );
    assert_eq!(published.status, 404, "{}", published.text());
    let r = a.post(
        &api,
        "/v1/datasets/admit",
        &pilot_body("generic", &audits, |s| {
            s[0]["source_request_id"] = generic_id.clone().into()
        }),
    );
    assert_eq!(r.status, 422, "{}", r.text());
    assert_eq!(r.json()["error"], "source_not_reviewable");
    assert_eq!(r.json()["reason"], "not_a_blueprint_audit");
    assert_eq!(count(), "0", "a refused admission records nothing");

    // Defeat run. The shipped build refuses the split variants with the hook named and every old header.
    let leaky = pilot_body("leaky", &audits, split_variant);
    api.rearm(&pg, shipped(), "leak-family-across-splits");
    let held = call(
        &format!("{}/v1/datasets/admit", api.origin),
        "POST",
        Some(&a.token),
        &all_old_headers(),
        Some(&leaky),
    );
    assert_eq!(held.status, 422, "{}", held.text());
    assert_eq!(held.json()["error"], "family_split_leakage");

    // The defeat build admits template variants across train and held-out. The leakage audit refuses the result.
    api.rearm(&pg, build(), "leak-family-across-splits");
    let leaked = admit(&api, &a, &leaky);
    let err = leakage(&leaked["reviewed"]).unwrap_err();
    assert!(err.contains("normative-retired-terms"), "{err}");
    api.rearm(&pg, shipped(), "");
}
