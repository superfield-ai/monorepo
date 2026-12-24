//! `ctx-independent-coding-adapter`: the runnable harness adapter drives the
//! coding profile through the library's public contract, across processes,
//! with no workctl flow (`docs/contextctl/architecture.md` §11.1).

use contextctl::coding::evidence::*;
use contextctl::coding::scope::resolve_scope;
use contextctl::coding::session::open_store;
use contextctl::coding::CodingConfig;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-coding-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const LOCK_V1: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"1.0.0\"\n";
const LOCK_V2: &str = "version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"2.0.0\"\n";

struct Project {
    _base: PathBuf,
    origin: PathBuf,
    work: PathBuf,
    store: PathBuf,
    config: PathBuf,
}

fn project(name: &str) -> Project {
    let base = scratch(name);
    let origin = base.join("origin");
    std::fs::create_dir_all(origin.join("src")).unwrap();
    std::fs::create_dir_all(origin.join("tests")).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    std::fs::write(
        origin.join("src/billing.rs"),
        "pub fn compute_invoice(total: u64) -> u64 {\n    total + tax(total)\n}\n\nfn tax(t: u64) -> u64 {\n    t / 10\n}\n",
    )
    .unwrap();
    std::fs::write(
        origin.join("src/report.rs"),
        "use crate::billing::compute_invoice;\npub fn monthly() -> u64 {\n    compute_invoice(100)\n}\n",
    )
    .unwrap();
    std::fs::write(
        origin.join("tests/billing_test.rs"),
        "#[test]\nfn invoice_adds_tax() {\n    assert_eq!(compute_invoice(100), 110);\n}\n",
    )
    .unwrap();
    std::fs::write(
        origin.join("settings.yaml"),
        "invoice_rounding: compute_invoice_half_up\n",
    )
    .unwrap();
    std::fs::write(origin.join("Cargo.lock"), LOCK_V1).unwrap();
    std::fs::write(origin.join("logo.bin"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "init"]);
    let work = base.join("work");
    git(
        &base,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    let store = base.join("store");
    let config = base.join("coding.json");
    let p = Project {
        _base: base,
        origin,
        work,
        store,
        config,
    };
    let out = adapter(
        &p,
        &[
            "init",
            "--root",
            p.work.to_str().unwrap(),
            "--store",
            p.store.to_str().unwrap(),
        ],
    );
    assert!(out.is_ok(), "{out:?}");
    p
}

fn adapter(p: &Project, args: &[&str]) -> Result<Value, Value> {
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_contextctl-coding")
            .unwrap()
            .leak(),
    )
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_SYSTEM", "/dev/null")
    .arg("--config")
    .arg(&p.config)
    .args(args)
    .output()
    .unwrap();
    if out.status.success() {
        Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    } else {
        Err(serde_json::from_slice(&out.stderr)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.stderr).to_string())))
    }
}

fn set_config(p: &Project, f: impl FnOnce(&mut CodingConfig)) {
    let mut cfg = CodingConfig::load(&p.config).unwrap();
    f(&mut cfg);
    cfg.save(&p.config).unwrap();
}

#[test]
fn a_session_interrupted_across_processes_restores_its_dirty_work_without_workctl() {
    let p = project("restore");
    // Dirty work: a tracked edit and a new untracked file.
    std::fs::write(
        p.work.join("src/billing.rs"),
        "pub fn compute_invoice(total: u64) -> u64 {\n    total + tax(total) + 1\n}\n\nfn tax(t: u64) -> u64 {\n    t / 10\n}\n",
    )
    .unwrap();
    std::fs::write(p.work.join("notes.txt"), "half-finished idea\n").unwrap();
    let scope = adapter(&p, &["scope"]).unwrap();
    assert!(scope["dirty_digest"].is_string());
    adapter(&p, &["record", "goal: fix the invoice rounding"]).unwrap();
    adapter(&p, &["record", "tried adding one before tax"]).unwrap();
    let cp = adapter(&p, &["checkpoint"]).unwrap();
    assert_eq!(cp["prefix"], 2);
    let reqs = adapter(&p, &["snapshot"]).unwrap();
    let reqs_path = p._base.join("reqs.json");
    std::fs::write(&reqs_path, serde_json::to_vec(&reqs).unwrap()).unwrap();
    adapter(&p, &["record", "tail: ran the invoice test"]).unwrap();

    // The process and the workspace are gone.
    std::fs::remove_dir_all(&p.work).unwrap();

    // With the workspace required to be present, the continuation says so.
    set_config(&p, |c| {
        c.recovery_profile = contextctl::continuation::Profile::WorkspacePresent
    });
    let gone = adapter(
        &p,
        &[
            "resume",
            "--boundary",
            "3",
            "--requirements",
            reqs_path.to_str().unwrap(),
        ],
    );
    let gone = gone.unwrap();
    assert_eq!(gone["available"], false);

    // Portable recovery needs no workspace: retained artifacts verify.
    set_config(&p, |c| {
        c.recovery_profile = contextctl::continuation::Profile::PortableArtifacts
    });
    // (evidence is optional for a session that ran no tests)
    let resumed = adapter(
        &p,
        &[
            "resume",
            "--boundary",
            "3",
            "--requirements",
            reqs_path.to_str().unwrap(),
        ],
    );
    let resumed = resumed.unwrap();
    let why = resumed["unavailable"].to_string();
    assert!(
        why.contains("ResultEvidence"),
        "portable recovery asks for result evidence: {why}"
    );
    assert_eq!(resumed["receipt"]["capture_frontier"], 3);
    assert_eq!(resumed["receipt"]["coverage_frontier"], 2);
    assert_eq!(resumed["tail"].as_array().unwrap().len(), 1);

    // The runner restores the workspace and the dirty work comes back exactly.
    let dest = p._base.join("restored");
    let restored = adapter(
        &p,
        &[
            "restore",
            "--requirements",
            reqs_path.to_str().unwrap(),
            "--clone-from",
            p.origin.to_str().unwrap(),
            "--dest",
            dest.to_str().unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(restored["dirty_digest"], scope["dirty_digest"]);
    assert_eq!(
        std::fs::read_to_string(dest.join("notes.txt")).unwrap(),
        "half-finished idea\n"
    );
    assert!(std::fs::read_to_string(dest.join("src/billing.rs"))
        .unwrap()
        .contains("+ 1"));
}

#[test]
fn a_destroyed_workspace_cannot_be_restored_from_a_commit_alone() {
    let p = project("commit-only");
    std::fs::write(p.work.join("scratch.txt"), "uncommitted\n").unwrap();
    let scope = adapter(&p, &["scope"]).unwrap();
    // A requirements file that names the dirty work but whose record was
    // never retained: restore refuses rather than returning a clean tree.
    let reqs = serde_json::json!({
        "workspace": {"repository": scope["repository"], "commit": scope["commit"], "dirty_digest": scope["dirty_digest"]},
        "artifacts": []
    });
    let path = p._base.join("reqs.json");
    std::fs::write(&path, reqs.to_string()).unwrap();
    let dest = p._base.join("restored");
    let err = adapter(
        &p,
        &[
            "restore",
            "--requirements",
            path.to_str().unwrap(),
            "--clone-from",
            p.origin.to_str().unwrap(),
            "--dest",
            dest.to_str().unwrap(),
        ],
    )
    .unwrap_err();
    assert!(
        err["error"].as_str().unwrap().contains("not retained"),
        "{err}"
    );
}

#[test]
fn discovery_finds_files_symbols_callers_tests_and_config_with_source_maps() {
    let p = project("discover");
    let d = adapter(&p, &["discover", "compute_invoice"]).unwrap();
    let hits = d["hits"].as_array().unwrap();
    let kinds: BTreeSet<(String, String)> = hits
        .iter()
        .map(|h| {
            (
                h["kind"].as_str().unwrap().into(),
                h["path"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        kinds.contains(&("symbol".into(), "src/billing.rs".into())),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&("caller".into(), "src/report.rs".into())),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&("test".into(), "tests/billing_test.rs".into())),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&("config".into(), "settings.yaml".into())),
        "{kinds:?}"
    );
    let sym = hits.iter().find(|h| h["kind"] == "symbol").unwrap();
    assert_eq!(sym["line"], 1);
    assert_eq!(sym["file_digest"].as_str().unwrap().len(), 64);
    // A file-name hit.
    let d = adapter(&p, &["discover", "billing"]).unwrap();
    assert!(d["hits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["kind"] == "file" && h["path"] == "src/billing.rs"));
}

#[test]
fn coverage_travels_with_results_and_an_empty_result_is_an_unknown_touchpoint() {
    let p = project("coverage");
    let d = adapter(&p, &["discover", "nothing_like_this_exists"]).unwrap();
    assert_eq!(d["unknown_touchpoint"], true);
    assert!(d["hits"].as_array().unwrap().is_empty());
    let skipped = d["coverage"]["skipped"].to_string();
    assert!(
        skipped.contains("logo.bin") && skipped.contains("not text"),
        "{skipped}"
    );
    assert!(d["coverage"]["files_scanned"].as_u64().unwrap() >= 5);
    set_config(&p, |c| c.discovery_max_hits = 1);
    let d = adapter(&p, &["discover", "compute_invoice"]).unwrap();
    assert_eq!(d["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        d["coverage"]["hits_truncated"], true,
        "a capped search says it is capped"
    );
    set_config(&p, |c| c.discovery_max_file_bytes = 10);
    let d = adapter(&p, &["discover", "compute_invoice"]).unwrap();
    assert!(d["coverage"]["skipped"]
        .to_string()
        .contains("over the size limit"));
}

#[test]
fn the_original_code_stays_retrievable_until_it_changes_and_then_says_so() {
    let p = project("source");
    let d = adapter(&p, &["discover", "compute_invoice"]).unwrap();
    let hit = d["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["kind"] == "symbol")
        .unwrap()
        .clone();
    let src = adapter(&p, &["source", "--hit", &hit.to_string()]).unwrap();
    assert!(src["text"]
        .as_str()
        .unwrap()
        .contains("pub fn compute_invoice"));
    std::fs::write(p.work.join("src/billing.rs"), "// rewritten\n").unwrap();
    let err = adapter(&p, &["source", "--hit", &hit.to_string()]).unwrap_err();
    assert!(err["error"].as_str().unwrap().contains("Changed"), "{err}");
    let escape = serde_json::json!({"kind": "symbol", "path": "../../etc/passwd", "line": 1, "text": "", "file_digest": ""});
    assert!(adapter(&p, &["source", "--hit", &escape.to_string()]).is_err());
}

#[test]
fn discovery_is_a_superset_of_a_plain_search_and_adds_roles_and_coverage() {
    let p = project("baseline");
    let native = git(&p.work, &["grep", "-l", "compute_invoice"]);
    let native: BTreeSet<String> = native.lines().map(String::from).collect();
    let d = adapter(&p, &["discover", "compute_invoice"]).unwrap();
    let found: BTreeSet<String> = d["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap().into())
        .collect();
    assert!(
        native.is_subset(&found),
        "native {native:?} found {found:?}"
    );
    assert!(d["coverage"]["files_scanned"].is_number());
}

#[test]
fn command_evidence_needs_an_authoritative_producer_the_current_workspace_and_an_image() {
    let p = project("evidence");
    let output = p._base.join("out.txt");
    std::fs::write(&output, "test result: ok. 1 passed").unwrap();
    let args = |producer: &'static str, image: &'static str| -> Vec<String> {
        [
            "evidence",
            "--command",
            "cargo test",
            "--image",
            image,
            "--output-file",
            output.to_str().unwrap(),
            "--exit-code",
            "0",
            "--producer",
            producer,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    };
    let run = |a: Vec<String>| adapter(&p, &a.iter().map(String::as_str).collect::<Vec<_>>());
    let ok = run(args("runner", "sha256:imagedigest")).unwrap();
    assert_eq!(ok["evidence_digest"].as_str().unwrap().len(), 64);
    let agent = run(args("the-agent", "sha256:imagedigest")).unwrap_err();
    assert!(
        agent["error"]
            .as_str()
            .unwrap()
            .contains("not an authoritative producer"),
        "{agent}"
    );
    let no_image = run(args("runner", " ")).unwrap_err();
    assert!(
        no_image["error"]
            .as_str()
            .unwrap()
            .contains("environment image"),
        "{no_image}"
    );

    // Evidence about another workspace state is refused: the library call,
    // with a claimed digest that is not the current one.
    let cfg = CodingConfig::load(&p.config).unwrap();
    let store = open_store(&cfg).unwrap();
    let scope = resolve_scope(&p.work).unwrap();
    let stale = CommandEvidence {
        command: "cargo test".into(),
        image: "sha256:imagedigest".into(),
        workspace_digest: "0".repeat(64),
        result_digest: "1".repeat(64),
        exit_code: 0,
        producer: "runner".into(),
    };
    let producers: BTreeSet<String> = BTreeSet::from(["runner".to_string()]);
    let err = record_command_evidence(&store, &stale, &scope, &producers, "x").unwrap_err();
    assert!(
        matches!(err, EvidenceError::WorkspaceMismatch { .. }),
        "{err:?}"
    );
    // Editing the workspace after the run makes the same claim stale.
    let before = scope.state_digest();
    std::fs::write(p.work.join("edit.txt"), "x").unwrap();
    let after = resolve_scope(&p.work).unwrap();
    assert_ne!(before, after.state_digest());
}

#[test]
fn evidence_is_captured_into_the_session_and_resume_binds_it_to_the_workspace() {
    let p = project("evidence-resume");
    std::fs::write(p.work.join("wip.txt"), "wip\n").unwrap();
    adapter(&p, &["record", "goal: make the invoice test pass"]).unwrap();
    let output = p._base.join("out.txt");
    std::fs::write(&output, "ok").unwrap();
    let ev = adapter(
        &p,
        &[
            "evidence",
            "--command",
            "cargo test",
            "--image",
            "sha256:img",
            "--output-file",
            output.to_str().unwrap(),
            "--exit-code",
            "0",
            "--producer",
            "runner",
        ],
    )
    .unwrap();
    adapter(&p, &["checkpoint"]).unwrap();
    let mut reqs = adapter(&p, &["snapshot"]).unwrap();
    reqs["artifacts"].as_array_mut().unwrap().push(serde_json::json!({
        "role": "result_evidence", "digest": ev["evidence_digest"], "locator": {"kind": "retained"}
    }));
    let path = p._base.join("reqs.json");
    std::fs::write(&path, reqs.to_string()).unwrap();
    let r = adapter(
        &p,
        &[
            "resume",
            "--boundary",
            "2",
            "--requirements",
            path.to_str().unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(r["available"], true, "{}", r["unavailable"]);
    // The run's workspace was clean-of-wip evidence only if it matched: change
    // the workspace and the retained evidence no longer binds.
    std::fs::write(p.work.join("wip.txt"), "changed since the test ran\n").unwrap();
    let again_reqs = adapter(&p, &["snapshot"]).unwrap();
    let mut again = again_reqs.clone();
    again["artifacts"].as_array_mut().unwrap().push(serde_json::json!({
        "role": "result_evidence", "digest": ev["evidence_digest"], "locator": {"kind": "retained"}
    }));
    let path2 = p._base.join("reqs2.json");
    std::fs::write(&path2, again.to_string()).unwrap();
    let r = adapter(
        &p,
        &[
            "resume",
            "--boundary",
            "2",
            "--requirements",
            path2.to_str().unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(r["available"], false);
    assert!(
        r["unavailable"]
            .to_string()
            .contains("EvidenceBoundToOtherWorkspace"),
        "{}",
        r["unavailable"]
    );
}

#[test]
fn a_failed_approach_applies_only_where_it_was_learned_and_asks_for_revalidation_elsewhere() {
    let p = project("advice");
    adapter(
        &p,
        &[
            "fail",
            "round-half-up",
            "using widgetlib's half-up rounding panics",
            "--deps",
            "widgetlib",
        ],
    )
    .unwrap();
    let a = adapter(&p, &["advice"]).unwrap();
    assert_eq!(a[0]["status"]["status"], "applicable", "{a}");

    // A dependency upgrade: the old failure is not a permanent prohibition.
    std::fs::write(p.work.join("Cargo.lock"), LOCK_V2).unwrap();
    let a = adapter(&p, &["advice"]).unwrap();
    assert_eq!(a[0]["status"]["status"], "revalidate_first", "{a}");
    assert_eq!(a[0]["status"]["reasons"][0]["reason"], "dependency_changed");
    assert_eq!(a[0]["status"]["reasons"][0]["recorded"], "1.0.0");
    assert_eq!(a[0]["status"]["reasons"][0]["current"], "2.0.0");

    // Another branch with the original dependency: reuse needs revalidation.
    std::fs::write(p.work.join("Cargo.lock"), LOCK_V1).unwrap();
    git(&p.work, &["checkout", "-q", "-b", "feature/other"]);
    let a = adapter(&p, &["advice"]).unwrap();
    assert_eq!(a[0]["status"]["status"], "revalidate_first");
    assert_eq!(a[0]["status"]["reasons"][0]["reason"], "branch_differs");
}

#[test]
fn delivery_receipts_name_the_exact_revisions_and_omit_advice_that_does_not_apply() {
    let p = project("deliver");
    adapter(
        &p,
        &[
            "fail",
            "round-half-up",
            "half-up rounding panics",
            "--deps",
            "widgetlib",
        ],
    )
    .unwrap();
    adapter(&p, &["fail", "no-deps", "do not call tax twice"]).unwrap();
    let d = adapter(&p, &["deliver"]).unwrap();
    let revs = d["revisions"].as_array().unwrap();
    assert_eq!(revs.len(), 2, "{d}");
    assert!(d["delivery_id"].is_string() && d["manifest_digest"].is_string());
    assert!(revs.iter().all(|r| r[1].as_str().unwrap().starts_with('r')));

    // After the upgrade the dependency-scoped advice is not delivered as
    // applicable, and the adapter's advice view says to revalidate it.
    std::fs::write(p.work.join("Cargo.lock"), LOCK_V2).unwrap();
    let d = adapter(&p, &["deliver"]).unwrap();
    let delivered: Vec<String> = d["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect();
    assert_eq!(delivered, vec!["failed-no-deps".to_string()], "{d}");
    let a = adapter(&p, &["advice"]).unwrap();
    let round = a
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["record_id"] == "failed-round-half-up")
        .unwrap();
    assert_eq!(round["status"]["status"], "revalidate_first");
}

#[test]
fn revalidation_either_keeps_the_advice_for_the_new_scope_or_retires_it() {
    let p = project("revalidate");
    let cfg = CodingConfig::load(&p.config).unwrap();
    let store = open_store(&cfg).unwrap();
    let fa = FailedApproach {
        id: "x".into(),
        description: "technique x fails".into(),
        relevant_dependencies: vec!["widgetlib".into()],
        evidence: None,
    };
    let scope1 = resolve_scope(&p.work).unwrap();
    record_failed_approach(&store, &fa, &scope1, "t").unwrap();
    std::fs::write(p.work.join("Cargo.lock"), LOCK_V2).unwrap();
    let scope2 = resolve_scope(&p.work).unwrap();
    assert!(matches!(
        advice(&store, &scope2, 10)[0].status,
        AdviceStatus::RevalidateFirst { .. }
    ));
    revalidate_failed_approach(&store, &fa, &scope2, Revalidation::StillFails, "t").unwrap();
    assert_eq!(
        advice(&store, &scope2, 10)[0].status,
        AdviceStatus::Applicable
    );
    // Under the old version it now needs revalidation instead.
    assert!(matches!(
        advice(&store, &scope1, 10)[0].status,
        AdviceStatus::RevalidateFirst { .. }
    ));
    revalidate_failed_approach(
        &store,
        &fa,
        &scope2,
        Revalidation::NowWorks { now: 50 },
        "t",
    )
    .unwrap();
    assert_eq!(
        advice(&store, &scope2, 100)[0].status,
        AdviceStatus::Superseded
    );
}

#[test]
fn an_unknown_configuration_version_is_refused() {
    let p = project("version");
    set_config(&p, |c| c.version = "coding/9".into());
    let err = adapter(&p, &["scope"]).unwrap_err();
    assert!(err["error"].as_str().unwrap().contains("coding/1"), "{err}");
}

#[test]
fn profiles_advertise_what_this_deployment_lacks() {
    let p = project("profiles");
    let a = adapter(&p, &["profiles"]).unwrap();
    assert_eq!(a["ContextOnly"], "Available");
    assert!(a["PortableArtifacts"]
        .as_str()
        .unwrap()
        .contains("RunnerRestore"));
}

#[test]
fn restore_refuses_a_tampered_record_and_an_untracked_path_that_escapes() {
    use contextctl::coding::scope::{restore_workspace, DirtyState};
    let p = project("tamper");
    let scope = resolve_scope(&p.work).unwrap();
    let origin = p.origin.to_str().unwrap();
    let escape = DirtyState {
        patch_hex: String::new(),
        untracked: vec![("../evil.txt".into(), "6869".into())],
    };
    let dest = p._base.join("r1");
    let err = restore_workspace(
        &dest,
        origin,
        &scope.commit,
        Some(&escape),
        Some(&escape.digest()),
    )
    .unwrap_err();
    assert!(err.contains("escapes the workspace"), "{err}");
    assert!(!p._base.join("evil.txt").exists());

    let honest = DirtyState {
        patch_hex: String::new(),
        untracked: vec![("a.txt".into(), "6869".into())],
    };
    let dest = p._base.join("r2");
    let err = restore_workspace(
        &dest,
        origin,
        &scope.commit,
        Some(&honest),
        Some(&"0".repeat(64)),
    )
    .unwrap_err();
    assert!(err.contains("does not match its digest"), "{err}");

    let dest = p._base.join("r3");
    let ok = restore_workspace(
        &dest,
        origin,
        &scope.commit,
        Some(&honest),
        Some(&honest.digest()),
    )
    .unwrap();
    assert_eq!(ok.dirty_digest, Some(honest.digest()));
}
