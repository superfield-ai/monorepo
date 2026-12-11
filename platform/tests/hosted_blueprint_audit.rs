//! A Blueprint audit through a Platform deployed on the host-neutral target (feature
//! `platform-blueprint-audit-on-hosted-platform`, owner decision of 15 November 2026: the production host is
//! optional and swappable, `docs/engineering-strategy.md`, "Optional external items").
//!
//! `melt deploy` runs Platform on the HOST TARGET of `common/host_target.rs`: the edge binds every address, its
//! certificate comes from a deploy-configured authority, and every client reaches it by name over TLS with
//! verification on. The image carries bun and a Blueprint release cut from this checkout's commit. The edge's
//! environment pins that release by manifest hash (`PLATFORM_BLUEPRINT_RELEASE_DIGEST`). Inference providers play
//! no part: the deterministic profile calls no model.
//!
//! - `a_blueprint_audit_through_the_hosted_public_api_returns_the_fixture_findings_and_bills_once`: the evidence.
//!   A customer claims an address, pushes the pilot fixture `retired-in-normative-text`, files an audit over TLS,
//!   and reads the report back. Its rule IDs and source locations are the hand labels
//!   (`blueprint/tests/scenarios/retired-in-normative-text/expected.yaml`), and one usage row of 5 minor units is
//!   recorded through retries and extra dispatch steps.
//! - `a_hosted_image_with_no_bun_is_refused_by_name_and_never_audits_with_empty_findings`: the defeat run. The
//!   same deployment from an image without bun never serves an audit, and the failure names bun.
//!
//! The record line (`HOST-TARGET-RECORD`) names the target and its tier. Not proven here: a run at a real
//! production address, a non-loopback target unless `PLATFORM_HOST_TARGET_ADDR` names one, and any model-backed
//! Blueprint profile. The test runs as an ordinary user on the unprivileged tier and never skips.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "common/host_target.rs"]
mod host_target;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use deployed::*;
use host_target::*;
use melt_runtime::Digest;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use support::*;

const SCENARIO: &str = "retired-in-normative-text";
const PROFILE: &str = "blueprint-deterministic";
const PRICES_JSON: &str = r#"{"version":1,"currency":"USD","prices":[{"service":"audit","unit":"run","unit_price_minor":5}]}"#;
const RELEASE_AT: &str = "opt/blueprint-release";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn head_of(repo: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Where the release cut finds the `yaml` package: this checkout's `blueprint/node_modules`, then `NODE_PATH`.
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

/// Cut a release of this checkout's commit with the real command. Answers the manifest digest to pin.
fn cut_release(out: &Path) -> String {
    let res = Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .env("NODE_PATH", node_path())
        .args(["blueprint-release", "--repo"])
        .arg(repo_root())
        .args(["--rev", &head_of(&repo_root()), "--out"])
        .arg(out)
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    hex::encode(Sha256::digest(
        fs::read(out.join("blueprint-release.json")).unwrap(),
    ))
}

fn path_of(e: &Entry) -> &str {
    match e {
        Entry::Dir(p) | Entry::Whiteout(p) | Entry::Opaque(p) | Entry::Symlink(p, _) => p,
        Entry::File(p, _, _) => p,
    }
}

/// The Platform image with the Blueprint release in a layer of its own, and bun with its libraries when
/// `with_bun`. The libraries the Platform layer already holds are not added twice.
fn image_with_release(release: &Path, with_bun: bool) -> Image {
    let mut image = platform_image("blueprint-1");
    let have: BTreeSet<String> = image
        .layers
        .iter()
        .flatten()
        .map(|e| path_of(e).to_string())
        .collect();
    let mut seen = have.clone();
    let mut layer: Vec<Entry> = Vec::new();
    let mut dir = |layer: &mut Vec<Entry>, at: &str| {
        if seen.insert(at.to_string()) {
            layer.push(Entry::Dir(leak(at.to_string())));
        }
    };
    dir(&mut layer, "opt");
    dir(&mut layer, RELEASE_AT);
    let mut names: Vec<_> = fs::read_dir(release)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        layer.push(file(
            &format!("{RELEASE_AT}/{n}"),
            &fs::read(release.join(&n)).unwrap(),
            0o644,
        ));
    }
    if with_bun {
        let bun = fs::canonicalize(which("bun")).unwrap();
        let mut files: Vec<(PathBuf, String)> = vec![(bun.clone(), "usr/bin/bun".into())];
        let mut links: Vec<(String, String)> = Vec::new();
        for (printed, real) in libraries(&bun) {
            let real_at = real
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if !have.contains(&real_at) && !files.iter().any(|(_, at)| *at == real_at) {
                files.push((real.clone(), real_at.clone()));
            }
            let by_name = through_top_link(&printed);
            let by_name_at = by_name
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if by_name_at != real_at && !have.contains(&by_name_at) {
                links.push((by_name_at.clone(), relative_link(&by_name_at, &real_at)));
            }
        }
        for (_, at) in &files {
            let mut parent = Path::new(at).parent();
            while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
                dir(&mut layer, &p.to_string_lossy());
                parent = p.parent();
            }
        }
        for (host, at) in &files {
            layer.push(file(at, &fs::read(host).unwrap(), 0o755));
        }
        let mut done = BTreeSet::new();
        for (at, target) in links {
            if done.insert(at.clone()) {
                layer.push(Entry::Symlink(leak(at), leak(target)));
            }
        }
    }
    image.layers.push(layer);
    image
}

/// The edge on the host target with the release pinned by manifest hash. The release directory is in the image.
fn blueprint_edge(h: &Host, t: &HostTarget, digest: &Digest, token: &Path, pin: &str) -> String {
    edge(
        h,
        t,
        digest,
        token,
        &format!(
            "      PLATFORM_BLUEPRINT_RELEASE_DIR: /{RELEASE_AT}\n      PLATFORM_BLUEPRINT_RELEASE_DIGEST: {pin}\n      PLATFORM_BLUEPRINT_TIMEOUT_SECS: '60'\n      PLATFORM_DISPATCH_CLAIM_TTL_SECS: '120'\n"
        ),
    )
}

fn bun_json(script: &str, arg: &Path) -> Value {
    let out = Command::new("bun")
        .args(["--no-install", "-e", script])
        .arg(arg)
        .env("NODE_PATH", node_path())
        .env("BLUEPRINT", repo_root().join("blueprint"))
        .output()
        .expect("bun reads the labels");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The fixture's hand labels, as `(rule_id, file, line, rule_ref, subject, evidence)`.
fn labels() -> BTreeSet<(String, String, u64, String, String, String)> {
    let doc = bun_json(
        "const b = process.env.BLUEPRINT;\n\
         const { safeLoad } = await import(b + '/tooling/pyyaml.ts');\n\
         const { pyGet, pyJson, readText } = await import(b + '/tooling/py.ts');\n\
         console.log(pyJson(pyGet(safeLoad(readText(process.argv[1])), 'findings')));",
        &repo_root()
            .join("blueprint/tests/scenarios")
            .join(SCENARIO)
            .join("expected.yaml"),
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

fn ok(r: Result<(u16, String), String>) -> (u16, Value) {
    let (s, b) = r.unwrap_or_else(|e| panic!("{e}"));
    (s, serde_json::from_str(&b).unwrap_or(Value::String(b)))
}

/// A customer on the target: a paired browser, a claimed agent, and its tenant.
struct Customer {
    token: String,
    tenant: String,
}

fn claim(t: &HostTarget) -> Customer {
    let browser = common::browser::Browser::new();
    let (s, paired) = ok(t.curl(
        &t.ca,
        "POST",
        "/v1/pairings",
        "",
        &json!({ "public_key": browser.public_b64() }).to_string(),
    ));
    assert_eq!(s, 201, "pair: {paired}");
    let address = paired["address"].as_str().unwrap().to_string();
    let token = common::recovery::claim_with(&address, |path, body| {
        t.curl(&t.ca, "POST", path, "", &body.to_string())
            .unwrap_or_else(|e| panic!("{e}"))
    })
    .token;
    let (s, me) = ok(t.curl(&t.ca, "GET", "/v1/me", &token, ""));
    assert_eq!(s, 200, "{me}");
    Customer {
        token,
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
    }
}

fn post(t: &HostTarget, c: &Customer, path: &str, body: Value) -> (u16, Value) {
    ok(t.curl(&t.ca, "POST", path, &c.token, &body.to_string()))
}

fn get(t: &HostTarget, c: &Customer, path: &str) -> (u16, Value) {
    ok(t.curl(&t.ca, "GET", path, &c.token, ""))
}

/// A project with one repository, `rules`, audits enabled, and the fixture pushed to `main`. Answers the commit.
fn push_fixture(t: &HostTarget, c: &Customer, work: &Path) -> String {
    let (s, proj) = post(t, c, "/v1/projects", json!({ "name": "rules-project" }));
    assert_eq!(s, 201, "{proj}");
    let pid = proj["project_id"].as_str().unwrap().to_string();
    let (s, r) = post(t, c, "/v1/repos", json!({ "name": "rules" }));
    assert_eq!(s, 201, "{r}");
    let (s, r) = post(
        t,
        c,
        &format!("/v1/projects/{pid}/repos"),
        json!({ "repository": "rules" }),
    );
    assert_eq!(s, 200, "{r}");
    let (s, r) = post(
        t,
        c,
        &format!("/v1/projects/{pid}/services/audit/enable"),
        json!({ "service": "audit" }),
    );
    assert_eq!(s, 200, "{r}");

    fs::create_dir_all(work).unwrap();
    common::acceptance::copy_tree(
        &repo_root()
            .join("blueprint/tests/scenarios")
            .join(SCENARIO)
            .join("snapshot"),
        work,
    );
    let git = |args: &[&str]| {
        t.git(work, &c.token, args)
            .unwrap_or_else(|e| panic!("{e}"))
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "--allow-empty", "-m", SCENARIO]);
    let url = format!("{}/git/{}/rules.git", t.origin(), c.tenant);
    git(&["push", "-q", &url, "HEAD:refs/heads/main"]);
    git(&["rev-parse", "HEAD"]).trim().to_string()
}

fn deploy_ok(h: &Host, spec: &str) {
    let run = h.deploy(spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("is running"), "{}", run.text);
}

#[test]
fn a_blueprint_audit_through_the_hosted_public_api_returns_the_fixture_findings_and_bills_once() {
    let (h, t) = host_target();
    let work = h.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let Secrets { token } = init_host(&h);

    // The release is cut from this commit, and the deployment pins it by manifest hash.
    let release = work.join("release");
    let pin = cut_release(&release);
    let image = image_with_release(&release, true);
    assert!(
        image
            .layers
            .iter()
            .flatten()
            .any(|e| path_of(e) == "usr/bin/bun"),
        "the image carries bun"
    );
    let digest: Digest = write_image(&h.layout, &image).digest;
    let prices = h.secret("prices.json", PRICES_JSON);
    let spec = h.spec(
        "platform-blueprint-1",
        &format!("{}{}", h.seed_job(&digest), h.prices_job(&digest, &prices)),
        &[blueprint_edge(&h, &t, &digest, &token, &pin)],
    );
    assert!(
        spec.contains(&format!("PLATFORM_BLUEPRINT_RELEASE_DIGEST: {pin}")),
        "the deployment pins the release by manifest hash"
    );
    let lower = spec.to_lowercase();
    for v in VENDOR_HOSTS {
        assert!(!lower.contains(v), "the spec names a vendor host `{v}`");
    }
    deploy_ok(&h, &spec);
    let (s, _) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(s, 200);

    // A customer, by name over TLS: claim, a project with audits enabled, the fixture pushed.
    let c = claim(&t);
    let commit = push_fixture(&t, &c, &work.join("rules"));
    let mut db = h.db("superfield_app").connect();
    let payment = uuid::Uuid::new_v4().to_string();
    db.query(
        "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider,
            provider_session)
         values ($1::uuid, $2, 'USD', 0, 100, 100, 'mock', gen_random_uuid()::text)",
        &[Some(&payment), Some(&c.tenant)],
    )
    .unwrap();
    db.query(
        "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
         values ($1, 'USD', 100, 'payment', $2::uuid, gen_random_uuid()::text)",
        &[Some(&c.tenant), Some(&payment)],
    )
    .unwrap();

    // The audit, through the public API.
    let file_audit = || {
        ok(t.curl_with(
            &t.ca,
            "POST",
            "/v1/audits",
            &c.token,
            &["Idempotency-Key: hosted-audit"],
            &json!({ "repository": "rules", "commit_sha": commit, "profile": PROFILE }).to_string(),
        ))
    };
    let (s, filed) = file_audit();
    assert_eq!(s, 201, "{filed}");
    let id = filed["request_id"].as_str().unwrap().to_string();
    assert_eq!(
        filed["tool_version"],
        format!("blueprint-release/sha256:{pin}").as_str()
    );
    let start = Instant::now();
    loop {
        let (s, doc) = get(&t, &c, &format!("/v1/requests/{id}"));
        assert_eq!(s, 200, "{doc}");
        match doc["status"].as_str().unwrap() {
            "succeeded" => break,
            "failed" => panic!("the hosted audit failed: {doc}"),
            _ => {}
        }
        assert!(
            start.elapsed() < Duration::from_secs(180),
            "the hosted audit never ended: {doc}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let (s, result) = get(&t, &c, &format!("/v1/requests/{id}/results"));
    assert_eq!(s, 200, "{result}");
    assert_eq!(result["status"], "succeeded");
    let (s, report) = get(
        &t,
        &c,
        &format!("/v1/requests/{id}/artifacts/blueprint-audit.json"),
    );
    assert_eq!(s, 200, "{report}");

    // Its rule IDs and source locations are the hand labels, on the commit pushed over TLS, from the pinned release.
    assert_eq!(report["source"]["commit_sha"], commit.as_str());
    assert_eq!(report["blueprint"]["release_digest"], pin.as_str());
    assert_eq!(report["tenant_id"], c.tenant.as_str());
    assert!(!report["tool"]["runtime"]["bun"]
        .as_str()
        .unwrap()
        .is_empty());
    let got: BTreeSet<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            assert_eq!(f["confidence"], "deterministic", "{f}");
            (
                f["rule_id"].as_str().unwrap().to_string(),
                f["location"]["file"].as_str().unwrap().to_string(),
                f["location"]["line"].as_u64().unwrap(),
                f["rule_ref"].as_str().unwrap().to_string(),
                f["subject"].as_str().unwrap().to_string(),
                f["evidence"]["match"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let want = labels();
    assert!(!want.is_empty(), "the fixture has labelled findings");
    assert_eq!(got, want, "the findings are not the labelled findings");
    assert_eq!(report["model_judgments"]["status"], "unsupported");

    // It bills once: one usage row of 5 minor units, through extra dispatcher steps and a retried filing.
    let ledger = |db: &mut melt_pg::Connection| -> Vec<String> {
        db.query(
            "select amount_minor::text from usage_ledger where idempotency_key = $1",
            &[Some(&format!("usage:{id}"))],
        )
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].clone().unwrap())
        .collect()
    };
    assert_eq!(ledger(&mut db), vec!["5".to_string()]);
    let (s, op) = ok(t.curl(
        &t.ca,
        "POST",
        "/v1/tokens",
        TOKEN,
        r#"{"sub":"op-dispatch","scopes":["dispatch:operate"]}"#,
    ));
    assert_eq!(s, 201, "{op}");
    let op = op["token"].as_str().unwrap().to_string();
    for _ in 0..2 {
        let (s, step) = ok(t.curl(
            &t.ca,
            "POST",
            &format!("/v1/requests/{id}/dispatch"),
            &op,
            "{}",
        ));
        assert_eq!(s, 200, "{step}");
    }
    let (s, retry) = file_audit();
    assert_eq!(s, 200, "{retry}");
    assert_eq!(retry["request_id"], id.as_str());
    assert_eq!(ledger(&mut db), vec!["5".to_string()]);

    record(&format!(
        "target={} tier=\"{}\" {} blueprint-audit: release-pin=sha256:{pin} bun-in-image=yes fixture={SCENARIO} findings={} labels-match=yes billed=1x5",
        t.named(),
        t.tier(),
        t.chain_note(&h.scratch),
        got.len()
    ));
    h.stop(&spec);
}

#[test]
fn a_hosted_image_with_no_bun_is_refused_by_name_and_never_audits_with_empty_findings() {
    let (h, t) = host_target();
    let work = h.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let Secrets { token } = init_host(&h);
    let release = work.join("release");
    let pin = cut_release(&release);

    // The same deployment from an image with no bun: the release is pinned, nothing can run it.
    let image = image_with_release(&release, false);
    assert!(
        !image
            .layers
            .iter()
            .flatten()
            .any(|e| path_of(e) == "usr/bin/bun"),
        "the defeat image has no bun"
    );
    let digest: Digest = write_image(&h.layout, &image).digest;
    let prices = h.secret("prices.json", PRICES_JSON);
    let spec = h.spec(
        "platform-blueprint-nobun",
        &format!("{}{}", h.seed_job(&digest), h.prices_job(&digest, &prices)),
        &[blueprint_edge(&h, &t, &digest, &token, &pin)],
    );
    // melt removes a failed new service's container, log included, so a watcher keeps what the edge printed.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        PathBuf,
        String,
    >::new()));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let (seen, stop, root) = (seen.clone(), stop.clone(), h.root.join("containers"));
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for e in fs::read_dir(&root).into_iter().flatten().flatten() {
                    let log = e.path().join("log");
                    if let Ok(text) = fs::read_to_string(&log) {
                        if !text.is_empty() {
                            seen.lock().unwrap().insert(log, text);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let run = h.deploy(&spec);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    watcher.join().unwrap();
    let log: String = seen.lock().unwrap().values().cloned().collect();
    let said = format!("{}\n{log}", run.text);
    assert_ne!(
        run.code, 0,
        "an image with no bun deployed and served: {said}"
    );
    assert!(
        said.contains("blueprint release") && said.to_lowercase().contains("bun"),
        "the failure does not name the Blueprint release and bun: {said}"
    );
    let probe = t.curl(&t.ca, "GET", "/health", "", "");
    assert!(
        probe.is_err(),
        "the target answers although its audit engine cannot run: {probe:?}"
    );
    record(&format!(
        "target={} defeat: image-without-bun=deploy-refused-by-name (blueprint release / bun) no-audit-served",
        t.named()
    ));
    h.stop(&spec);
}
