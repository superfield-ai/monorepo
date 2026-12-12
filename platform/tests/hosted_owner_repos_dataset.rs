//! Stage 6 at tier `host-neutral-owner-repos` (feature `stage-6-expert-model-from-labelled-audit-data`, owner decision
//! of 11 December 2026, `docs/engineering-strategy.md` section 4, "Optional items built against local real
//! counterparts").
//!
//! `melt deploy` runs Platform on the host target, as `hosted_blueprint_audit.rs` does, with a Blueprint release cut
//! from this checkout and pinned by manifest hash. The owner, as the first customer, claims a tenant and accepts the
//! EULA, which grants training until withdrawn. The owner's tenant pushes Blueprint's rules tree at six commits of
//! the owner's own repositories (`blueprint/tests/fixtures/owner-repos-sources.json`: Blueprint's own repository,
//! whose history joined this monorepo on 23 October 2026, and this monorepo after that) and audits each one through
//! the public API over TLS. It then admits the reviewed set `owner-repos-1`
//! (`blueprint/tests/fixtures/reviewed-owner-repos.json`) over those audits through `POST /v1/datasets/admit`. AI
//! agents made its labels and reviews: one agent labelled, and a second agent that did not label reviewed every
//! scenario, so each held-out review is independent of its labeler.
//!
//! - The evidence: the record names the dataset's size per split and class, its provenance (the repository
//!   commits, the release digest, `content_sha256`) and the tier. The frozen harness then evaluates the baselines and
//!   the reference candidate on the same sources, and `superfield-platform engine-promote` judges the report with
//!   `platform-expert-model`'s frozen gates. It refuses, so the configured engine stays.
//! - Defeat runs: a held-out scenario renamed into a train family is refused with `family_split_leakage`, and after
//!   the owner withdraws training permission a new admission excludes every scenario as `consent_withdrawn`.
//!
//! The record lines (`HOST-TARGET-RECORD`) name the tier. Not proven here: the real host, a model-backed Blueprint
//! profile, and the engine with a real upstream model, which the CI image does not carry (`blueprint/docs/
//! research-program.md`, "Owner-repos-1 result", records that hand run). The test needs this repository's full
//! history: a shallow clone fails naming the missing commit. It runs as an ordinary user and never skips.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "common/host_target.rs"]
mod host_target;
#[path = "common/hosted_blueprint.rs"]
mod hosted_blueprint;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use deployed::*;
use host_target::*;
use hosted_blueprint::*;
use melt_runtime::Digest;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use support::write_image;

/// The tier the owner decision of 11 December 2026 names for this record.
const TIER: &str = "host-neutral-owner-repos";
const DATASET: &str = "blueprint/tests/fixtures/reviewed-owner-repos.json";
const SOURCES: &str = "blueprint/tests/fixtures/owner-repos-sources.json";
const REPORT: &str = "blueprint-audit.json";
const SPLITS: [&str; 3] = ["train", "validation", "held_out"];
const CLASSES: [&str; 5] = [
    "positive",
    "negative",
    "conflicting",
    "deprecated",
    "insufficient_context",
];

fn read_json(rel: &str) -> Value {
    serde_json::from_slice(&fs::read(repo_root().join(rel)).unwrap()).unwrap()
}

/// Write each source's rules tree under `out/<source>/snapshot/rules` with Blueprint's own materializer. Answers
/// the git tree ID of each.
fn materialize(out: &Path) -> BTreeMap<String, String> {
    let run = Command::new("bun")
        .current_dir(repo_root().join("blueprint"))
        .args([
            "--no-install",
            "evaluation/owner_repo_snapshots.ts",
            "--repo",
        ])
        .arg(repo_root())
        .arg("--out")
        .arg(out)
        .env("NODE_PATH", node_path())
        .output()
        .expect("bun materializes the owner's sources");
    assert!(
        run.status.success(),
        "the owner's sources need this repository's full history: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    serde_json::from_slice(&run.stdout).unwrap()
}

/// One audited source: the commit pushed to Platform, the request, its report, and the SHA-256 of the report bytes.
struct Audited {
    commit: String,
    request_id: String,
    report: Value,
    report_sha256: String,
}

/// Replace the repository's tree with `snapshot` and push it to `main`. The commit message names the origin.
fn push_source(
    t: &HostTarget,
    c: &Customer,
    clone: &Path,
    snapshot: &Path,
    origin: &str,
) -> String {
    for e in fs::read_dir(clone).unwrap().flatten() {
        if e.file_name() != ".git" {
            let _ = fs::remove_dir_all(e.path());
            let _ = fs::remove_file(e.path());
        }
    }
    common::acceptance::copy_tree(snapshot, clone);
    let git = |args: &[&str]| {
        t.git(clone, &c.token, args)
            .unwrap_or_else(|e| panic!("{e}"))
    };
    git(&["add", "-A"]);
    git(&["commit", "-q", "--allow-empty", "-m", origin]);
    let url = format!("{}/git/{}/blueprint.git", t.origin(), c.tenant);
    git(&["push", "-q", "--force", &url, "HEAD:refs/heads/main"]);
    git(&["rev-parse", "HEAD"]).trim().to_string()
}

/// File a deterministic Blueprint audit of `commit` and wait for its report.
fn audit(t: &HostTarget, c: &Customer, key: &str, commit: &str) -> (String, Value, String) {
    let (s, filed) = ok(t.curl_with(
        &t.ca,
        "POST",
        "/v1/audits",
        &c.token,
        &[&format!("Idempotency-Key: {key}")],
        &json!({ "repository": "blueprint", "commit_sha": commit, "profile": PROFILE }).to_string(),
    ));
    assert_eq!(s, 201, "{filed}");
    let id = filed["request_id"].as_str().unwrap().to_string();
    let start = Instant::now();
    loop {
        let (s, doc) = get(t, c, &format!("/v1/requests/{id}"));
        assert_eq!(s, 200, "{doc}");
        match doc["status"].as_str().unwrap() {
            "succeeded" => break,
            "failed" => panic!("the audit of {commit} failed: {doc}"),
            _ => {}
        }
        assert!(
            start.elapsed() < Duration::from_secs(240),
            "the audit of {commit} never ended: {doc}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let (s, bytes) = t
        .curl(
            &t.ca,
            "GET",
            &format!("/v1/requests/{id}/artifacts/{REPORT}"),
            &c.token,
            "",
        )
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(s, 200, "{bytes}");
    let sha = hex::encode(Sha256::digest(bytes.as_bytes()));
    (id, serde_json::from_str(&bytes).unwrap(), sha)
}

/// The admission body for `owner-repos-1` over the tenant's audits. `edit` changes the scenarios first.
fn admission(name: &str, audits: &BTreeMap<String, Audited>, edit: impl Fn(&mut [Value])) -> Value {
    let d = read_json(DATASET);
    let mut scenarios: Vec<Value> = d["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let mut s = s.clone();
            let obj = s.as_object_mut().unwrap();
            let source = obj.remove("source").unwrap();
            let id = audits[source.as_str().unwrap()].request_id.clone();
            obj.insert("source_request_id".into(), id.into());
            s
        })
        .collect();
    edit(&mut scenarios);
    json!({
        "name": name,
        "run_type": "training",
        "reviewed": { "version": d["version"], "scenarios": scenarios },
    })
}

fn ids(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

/// The rule IDs the report's findings name.
fn finding_rules(report: &Value) -> BTreeSet<String> {
    report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let subject = f["subject"].as_str().unwrap();
            subject
                .split_once('.')
                .map_or(subject, |(r, _)| r)
                .to_string()
        })
        .collect()
}

/// The frozen harness on the admitted set: its `--json` report, written to a file because the harness exits as
/// soon as it has written, which can cut a pipe short.
fn evaluate(scenarios: &Path, out: &Path) -> Value {
    let run = Command::new("bun")
        .current_dir(repo_root().join("blueprint"))
        .args(["--no-install", "evaluate_baselines.ts", "--pilot"])
        .arg(repo_root().join(DATASET))
        .arg("--scenarios")
        .arg(scenarios)
        .arg("--json")
        .env("NODE_PATH", node_path())
        .stdout(fs::File::create(out).unwrap())
        .output()
        .expect("bun runs the frozen harness");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    serde_json::from_str(&fs::read_to_string(out).unwrap()).unwrap()
}

/// The index the engine serves on this release (`blueprint/engine/core.ts`, `releaseIndex`).
fn engine_index_sha256() -> String {
    let run = Command::new("bun")
        .current_dir(repo_root().join("blueprint"))
        .args([
            "--no-install",
            "-e",
            "const { releaseIndex } = await import('./engine/core.ts'); console.log(releaseIndex().sha256);",
        ])
        .env("NODE_PATH", node_path())
        .output()
        .expect("bun reads the engine index");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8(run.stdout).unwrap().trim().to_string()
}

/// `superfield-platform engine-promote` on `report` for the Blueprint engine over a configured prior engine.
/// Answers whether it promoted, what it said, and whether it wrote a record.
fn engine_promote(dir: &Path, report: &Path) -> (bool, String, bool) {
    let out = dir.join("promotion.json");
    let run = Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .env("PLATFORM_DAVE_PROVIDER", "configured")
        .env("PLATFORM_DAVE_BASE_URL", "http://127.0.0.1:9/v1")
        .env("PLATFORM_DAVE_MODEL", "configured-model")
        .env_remove("PLATFORM_DAVE_PROVIDERS_FILE")
        .env_remove("PLATFORM_DAVE_PROMOTION_FILE")
        .arg("engine-promote")
        .arg("--report")
        .arg(report)
        .arg("--manifest")
        .arg(repo_root().join("blueprint/engine/engine.json"))
        .args(["--index-sha256", &engine_index_sha256()])
        .args([
            "--provider",
            "blueprint",
            "--base-url",
            "http://127.0.0.1:8/v1",
        ])
        .args(["--model", "blueprint-agent-v0", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    (run.status.success(), said, out.exists())
}

/// Held-out outcome correctness of `model` under `condition`, as `correct/n`.
fn held_out(report: &Value, model: &str, condition: &str) -> String {
    let row = report["models"]
        .as_array()
        .and_then(|ms| ms.iter().find(|m| m["id"] == model))
        .map(|m| m["results"][condition]["held_out"].clone())
        .unwrap_or(Value::Null);
    format!("{}/{}", row["correct"], row["n"])
}

#[test]
fn the_owners_repositories_are_audited_on_the_hosted_platform_and_their_reviewed_dataset_is_admitted_judged_and_withdrawn(
) {
    let (h, t) = host_target();
    let work = h.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let Secrets { token } = init_host(&h);

    // Platform on the host target, the release cut from this commit and pinned by manifest hash.
    let release = work.join("release");
    let pin = cut_release(&release);
    let image = image_with_release(&release, true);
    let digest: Digest = write_image(&h.layout, &image).digest;
    let prices = h.secret("prices.json", PRICES_JSON);
    let spec = h.spec(
        "platform-owner-repos-1",
        &format!("{}{}", h.seed_job(&digest), h.prices_job(&digest, &prices)),
        &[blueprint_edge(&h, &t, &digest, &token, &pin)],
    );
    let lower = spec.to_lowercase();
    for v in VENDOR_HOSTS {
        assert!(!lower.contains(v), "the spec names a vendor host `{v}`");
    }
    deploy_ok(&h, &spec);
    let (s, _) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(s, 200);

    // The owner is the first customer: a claimed tenant that accepts the EULA, which grants training.
    let c = claim(&t);
    let (s, terms) = get(&t, &c, "/v1/eula/terms");
    assert_eq!(s, 200, "{terms}");
    let (s, accepted) = post(
        &t,
        &c,
        "/v1/eula/accept",
        json!({ "terms_version": terms["version"] }),
    );
    assert_eq!(s, 201, "{accepted}");
    let (s, rights) = get(&t, &c, "/v1/eula/rights");
    assert_eq!(s, 200, "{rights}");
    assert_eq!(rights["effective_training_permission"], true, "{rights}");
    let granted_at = rights["accepted_at"].as_str().unwrap().to_string();

    // Fund the owner's audits: six at 5 minor units each.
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

    // A project with the repository `blueprint` and audits enabled.
    let (s, proj) = post(&t, &c, "/v1/projects", json!({ "name": "owner-repos" }));
    assert_eq!(s, 201, "{proj}");
    let pid = proj["project_id"].as_str().unwrap().to_string();
    let (s, r) = post(&t, &c, "/v1/repos", json!({ "name": "blueprint" }));
    assert_eq!(s, 201, "{r}");
    let (s, r) = post(
        &t,
        &c,
        &format!("/v1/projects/{pid}/repos"),
        json!({ "repository": "blueprint" }),
    );
    assert_eq!(s, 200, "{r}");
    let (s, r) = post(
        &t,
        &c,
        &format!("/v1/projects/{pid}/services/audit/enable"),
        json!({ "service": "audit" }),
    );
    assert_eq!(s, 200, "{r}");

    // Each source: the owner's rules tree at its commit, pushed over TLS and audited with the pinned release.
    let scenarios_dir = work.join("scenarios");
    let trees = materialize(&scenarios_dir);
    let sources = read_json(SOURCES)["sources"].clone();
    let clone = work.join("blueprint");
    fs::create_dir_all(&clone).unwrap();
    t.git(&clone, &c.token, &["init", "-q", "-b", "main"])
        .unwrap_or_else(|e| panic!("{e}"));
    let mut audits: BTreeMap<String, Audited> = BTreeMap::new();
    for (name, src) in sources.as_object().unwrap() {
        let origin = format!(
            "{name}: {} {}:{}",
            src["repository"].as_str().unwrap(),
            src["commit"].as_str().unwrap(),
            src["path"].as_str().unwrap()
        );
        let commit = push_source(
            &t,
            &c,
            &clone,
            &scenarios_dir.join(name).join("snapshot"),
            &origin,
        );
        let (request_id, report, report_sha256) = audit(&t, &c, &format!("owner-{name}"), &commit);
        assert_eq!(report["source"]["commit_sha"], commit.as_str());
        assert_eq!(report["blueprint"]["release_digest"], pin.as_str());
        assert_eq!(report["tenant_id"], c.tenant.as_str());
        audits.insert(
            name.clone(),
            Audited {
                commit,
                request_id,
                report,
                report_sha256,
            },
        );
    }
    assert_eq!(audits.len(), 6);

    // The labels agree with what the hosted audit found: every positive rule is a finding of its source.
    let dataset = read_json(DATASET);
    let scenarios = dataset["scenarios"].as_array().unwrap();
    for s in scenarios {
        let found = finding_rules(&audits[s["source"].as_str().unwrap()].report);
        let named: Vec<&str> = s["applicable_rule_ids"]
            .as_array()
            .unwrap()
            .iter()
            .chain(s["inapplicable_rule_ids"].as_array().unwrap())
            .map(|r| r.as_str().unwrap())
            .filter(|r| *r != "retired-terms")
            .collect();
        match s["class"].as_str().unwrap() {
            "positive" => assert!(named.iter().all(|r| found.contains(*r)), "{s}"),
            "negative" | "deprecated" => assert!(named.iter().all(|r| !found.contains(*r)), "{s}"),
            _ => {}
        }
        assert!(
            s["labeler"].as_str().unwrap().starts_with("ai-agent:")
                && s["reviewer"].as_str().unwrap().starts_with("ai-agent:")
                && s["labeler"] != s["reviewer"],
            "AI agents label and review, the reviewer is not the labeler: {s}"
        );
    }

    // The reviewed dataset, admitted through the public API under the owner's live grant.
    let body = admission("owner-repos-1", &audits, |_| {});
    let (s, admitted) = post(&t, &c, "/v1/datasets/admit", body.clone());
    assert_eq!(s, 201, "{admitted}");
    assert_eq!(admitted["admitted_count"], scenarios.len(), "{admitted}");
    assert_eq!(admitted["excluded_count"], 0, "{admitted}");
    assert_eq!(admitted["defeat_mode"], false);
    assert!(admitted["consent_lineage"]
        .as_array()
        .unwrap()
        .iter()
        .all(|l| l["verification"] == "live_unwithdrawn_grant"
            && l["tenant_id"] == c.tenant.as_str()));
    let m = &admitted["reviewed"];
    assert_eq!(m["format"], "reviewed-dataset/1");
    assert_eq!(m["version"], "owner-repos-1");
    let content_sha256 = m["content_sha256"].as_str().unwrap().to_string();
    assert_eq!(content_sha256.len(), 64);

    // Size: scenarios per split and class, as the dataset file has them.
    let mut size = Vec::new();
    for split in SPLITS {
        for class in CLASSES {
            let want: BTreeSet<String> = scenarios
                .iter()
                .filter(|s| s["split"] == split && s["class"] == class)
                .map(|s| s["scenario_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(
                ids(&m["splits"][split]["classes"][class]),
                want,
                "{split} {class}"
            );
            if !want.is_empty() {
                size.push(format!("{split}.{class}={}", want.len()));
            }
        }
    }
    for class in CLASSES {
        assert!(
            !ids(&m["splits"]["held_out"]["classes"][class]).is_empty(),
            "the held-out split holds {class}"
        );
    }

    // Provenance: Platform's own reading of each source, from the pinned release, on the pushed commit.
    let manifest_sources = m["sources"].as_array().unwrap();
    assert_eq!(manifest_sources.len(), audits.len());
    let mut provenance = Vec::new();
    for (name, a) in &audits {
        let src = manifest_sources
            .iter()
            .find(|s| s["request_id"] == a.request_id.as_str())
            .unwrap_or_else(|| panic!("{name} is a source of the manifest"));
        assert_eq!(src["tenant_id"], c.tenant.as_str());
        assert_eq!(src["commit_sha"], a.commit.as_str());
        assert_eq!(src["release_digest"], pin.as_str());
        assert_eq!(src["report_sha256"], a.report_sha256.as_str());
        provenance.push(format!(
            "{name}={}@{}:{}(tree {})",
            sources[name]["repository"].as_str().unwrap(),
            &sources[name]["commit"].as_str().unwrap()[..12],
            sources[name]["path"].as_str().unwrap(),
            &trees[name][..12]
        ));
    }
    // Every held-out review is independent of its labeler.
    assert!(m["reviewers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| m["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["scenario_id"] == r["scenario_id"] && s["split"] == "held_out"))
        .all(|r| r["independent"] == true && r["review_status"] == "approved"));
    // A rebuild from the same reviewed input under the same rights gives the same bytes.
    let (s, again) = post(&t, &c, "/v1/datasets/admit", body.clone());
    assert_eq!(s, 201, "{again}");
    assert_eq!(again["reviewed"]["content_sha256"], content_sha256.as_str());
    let dataset_id = admitted["dataset_id"].as_str().unwrap().to_string();

    record(&format!(
        "target={} address-tier=\"{}\" tier={TIER} owner=first-customer training-grant={granted_at} eula-terms={} dataset={dataset_id} version=owner-repos-1 scenarios={} {} release=sha256:{pin} content_sha256={content_sha256} sources: {} labels=ai-agents reviewer=ai-agent-distinct-from-labeler",
        t.named(),
        t.tier(),
        terms["version"],
        scenarios.len(),
        size.join(" "),
        provenance.join(" ")
    ));

    // The frozen harness on the same sources, then platform-expert-model's frozen gates through engine-promote.
    let report_file = work.join("owner-repos-1-report.json");
    let report = evaluate(&scenarios_dir, &report_file);
    assert_eq!(report["inputs"]["dataset"]["version"], "owner-repos-1");
    assert_eq!(
        report["promotion"]["candidate"]["promoted"], false,
        "{}",
        report["promotion"]
    );
    let (promoted, said, wrote) = engine_promote(&work, &report_file);
    assert!(!promoted, "{said}");
    assert!(!wrote, "a refused promotion writes no record");
    assert!(said.contains("promotion refused"), "{said}");
    assert!(
        said.contains("the configured engine configured-model stays active"),
        "{said}"
    );
    record(&format!(
        "tier={TIER} evaluation=owner-repos-1 evaluation_digest={} held-out: exact={} lexical={} candidate(retrieved)={} retrieval-generative=not-run(no model in this run) engine-promote=refused baseline=stays",
        report["evaluation_digest"].as_str().unwrap(),
        held_out(&report, "exact", "snapshot"),
        held_out(&report, "lexical", "snapshot"),
        held_out(&report, "candidate", "retrieved"),
    ));

    // Defeat: a held-out scenario renamed into a train family is refused, and nothing is admitted.
    let leaked = admission("owner-repos-leak", &audits, |s| {
        let i = s
            .iter()
            .position(|x| x["scenario_id"] == "branch-ruleset-checklist")
            .unwrap();
        s[i]["family_id"] = "ci-vendor-process".into();
    });
    let (s, refused) = post(&t, &c, "/v1/datasets/admit", leaked);
    assert_eq!(s, 422, "{refused}");
    assert_eq!(refused["error"], "family_split_leakage", "{refused}");

    // Defeat: the owner withdraws training permission. A new admission leaves out every scenario of its audits.
    let (s, w) = post(
        &t,
        &c,
        "/v1/eula/withdraw",
        json!({ "reason": "owner-repos-1 defeat run" }),
    );
    assert_eq!(s, 200, "{w}");
    let (s, after) = post(&t, &c, "/v1/datasets/admit", body);
    assert_eq!(s, 201, "{after}");
    assert_eq!(after["admitted_count"], 0, "{after}");
    assert_eq!(after["excluded_count"], scenarios.len(), "{after}");
    assert!(after["excluded_items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["reason"] == "consent_withdrawn"));
    assert!(after["reviewed"]["scenarios"]
        .as_array()
        .unwrap()
        .is_empty());
    record(&format!(
        "tier={TIER} defeat: family-across-splits=422 family_split_leakage; withdrawn-owner-tenant=0 admitted, {} excluded consent_withdrawn",
        scenarios.len()
    ));
    h.stop(&spec);
}
