//! Tests for `executor-trust-receipts-manifest-digest`: under a trust policy
//! that pins a manifest digest the producer signs the manifest built from the
//! trunk-pinned policy, and only when its digest is the pinned one.

use super::*;
use crate::exec::CiExecReport;
use crate::manifest::{build_manifest_for_commit, pin_policy_from_trunk, PinSpec};
use crate::worker::ran_record;
use forge_core::executor_trust::{merge_blockers_at, set_bindings, trust_executor};
use forge_core::plan::results::{write_step_result, ResultKey};
use forge_core::StepConclusion;
use forge_flowd_protocol::TrustedExecutor;
use std::path::PathBuf;

const STEP: &str = "gates";
const NOW: u64 = 1_000;
const TRUNK_YAML: &str = "ci:\n  workflow: gate.yaml\n";
const GATE_FLOW: &str = "name: gate\nsteps:\n  - id: gates\n    run: cargo test\n";

struct Fixture {
    root: PathBuf,
    store: PathBuf,
    repo: PathBuf,
    key: ReceiptKey,
    trunk_sha: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit_yaml(repo: &Path, yaml: &str, msg: &str) -> String {
    commit_files(repo, &[(".forgectl.yaml", yaml)], msg)
}

fn commit_files(repo: &Path, files: &[(&str, &str)], msg: &str) -> String {
    for (path, text) in files {
        std::fs::write(repo.join(path), text).unwrap();
    }
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

fn spec() -> PinSpec {
    PinSpec {
        object_format: "sha1".to_string(),
        execution_profile: "local".to_string(),
        policy_version: "v1".to_string(),
        secret_versions: Default::default(),
    }
}

/// A trunk repo, a plan store that trusts a fresh key, and bindings that pin
/// `pin` (or the real trunk manifest digest when `pin` is `None`).
fn fixture(name: &str, pin: Option<&str>) -> Fixture {
    let root = std::env::temp_dir().join(format!(
        "forge-ci-rpp-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let trunk_sha = commit_files(
        &repo,
        &[(".forgectl.yaml", TRUNK_YAML), ("gate.yaml", GATE_FLOW)],
        "trunk",
    );
    let store = root.join("proj.plan");
    forge_core::plan::bootstrap(&store).unwrap();
    let key = ReceiptKey::generate("rk-test", "node-test").unwrap();
    trust_executor(
        &store,
        "proj",
        TrustedExecutor {
            key_id: key.key_id().to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: Vec::new(),
        },
        &forge_core::node::Signer::default(),
    )
    .unwrap();
    let digest = match pin {
        Some(d) => d.to_string(),
        None => pinned_digest(&repo, &trunk_sha),
    };
    set_bindings(
        &store,
        "v1",
        &digest,
        0,
        &forge_core::node::Signer::default(),
    )
    .unwrap();
    Fixture {
        root,
        store,
        repo,
        key,
        trunk_sha,
    }
}

fn pinned_digest(repo: &Path, sha: &str) -> String {
    let repo = repo.to_str().unwrap();
    let policy = pin_policy_from_trunk(repo, "main", &spec()).unwrap();
    build_manifest_for_commit(repo, &policy, "proj", repo, sha)
        .unwrap()
        .manifest
        .digest()
        .unwrap()
}

fn job_at(sha: &str) -> forge_core::ci_queue::QueuedJob {
    forge_core::ci_queue::QueuedJob {
        format_version: 1,
        job_id: "j1".to_string(),
        sha: sha.to_string(),
        workflow: "ci".to_string(),
        workflow_hash: "hash1".to_string(),
        image: None,
        step: forge_core::FlowStep {
            id: STEP.to_string(),
            run: vec!["true".to_string()],
            ..Default::default()
        },
        job_ref: "r".to_string(),
        source_node: "n".to_string(),
        enqueued_at: 1,
        workflow_source: None,
    }
}

fn ok_report() -> CiExecReport {
    CiExecReport {
        conclusion: StepConclusion::Success,
        exit_code: Some(0),
        outcome: serde_json::Value::Null,
        log: None,
        log_note: None,
        slot: 0,
        duration_secs: 5,
        cost: Default::default(),
        cleaned_up: true,
        cleanup_note: None,
    }
}

fn key_for(sha: &str) -> ResultKey {
    ResultKey {
        sha: sha.to_string(),
        workflow: "ci".to_string(),
        workflow_hash: "hash1".to_string(),
        image: String::new(),
    }
}

/// Record the job's result and return (receipt present, merge blockers).
fn run(f: &Fixture, sha: &str) -> (Option<ExecutionReceipt>, Vec<&'static str>) {
    let record = ran_record(
        &f.store,
        Some(&f.key),
        &job_at(sha),
        NOW,
        &ok_report(),
        &f.repo,
    );
    write_step_result(&f.store, &record).unwrap();
    let blockers = merge_blockers_at(&f.store, &key_for(sha), &[STEP.to_string()], NOW);
    (record.receipt, blockers)
}

#[test]
fn a_pinned_policy_result_signs_the_pinned_manifest_and_passes_the_gate() {
    let f = fixture("ok", None);
    let (receipt, blockers) = run(&f, &f.trunk_sha);
    let receipt = receipt.expect("a receipt over the pinned manifest");
    assert_eq!(
        receipt.payload.manifest_digest,
        pinned_digest(&f.repo, &f.trunk_sha)
    );
    assert_ne!(
        receipt.manifest.as_ref().unwrap().policy_revision,
        "",
        "the signed manifest is the trunk-built one, not the synthetic one"
    );
    assert_eq!(blockers, Vec::<&str>::new());
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_candidate_that_leaves_the_gate_file_alone_still_signs_the_pinned_digest() {
    let f = fixture("cand-ok", None);
    git(&f.repo, &["checkout", "-q", "-b", "cand"]);
    let sha = commit_files(&f.repo, &[("notes.txt", "hello")], "unrelated change");
    git(&f.repo, &["checkout", "-q", "main"]);
    // The digest binds the commit, so the operator pins this candidate's.
    let digest = pinned_digest(&f.repo, &sha);
    set_bindings(
        &f.store,
        "v1",
        &digest,
        0,
        &forge_core::node::Signer::default(),
    )
    .unwrap();
    let (receipt, blockers) = run(&f, &sha);
    assert!(receipt.is_some());
    assert_eq!(blockers, Vec::<&str>::new());
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_wrong_pinned_digest_fails_closed() {
    let f = fixture("wrong", Some("sha256:deadbeef"));
    let (receipt, blockers) = run(&f, &f.trunk_sha);
    assert!(receipt.is_none());
    assert_eq!(blockers, vec!["executor-receipt-missing"]);
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn an_unreadable_trunk_policy_fails_closed() {
    let f = fixture("unreadable", None);
    git(&f.repo, &["branch", "-m", "main", "elsewhere"]);
    // No ref named main now, and HEAD names "elsewhere" whose policy is the
    // same file, so break the file itself on trunk.
    let sha = commit_yaml(&f.repo, "ci: [oops\n  : :", "break policy");
    let (receipt, blockers) = run(&f, &sha);
    assert!(receipt.is_none());
    assert_eq!(blockers, vec!["executor-receipt-missing"]);
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_candidate_that_alters_a_gate_step_fails_closed() {
    let f = fixture("altered", None);
    git(&f.repo, &["checkout", "-q", "-b", "cand"]);
    let sha = commit_files(
        &f.repo,
        &[(
            "gate.yaml",
            "name: gate\nsteps:\n  - id: gates\n    run: 'true'\n",
        )],
        "weaken",
    );
    git(&f.repo, &["checkout", "-q", "main"]);
    let (receipt, blockers) = run(&f, &sha);
    assert!(receipt.is_none());
    assert_eq!(blockers, vec!["executor-receipt-missing"]);
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_candidate_that_removes_a_gate_step_fails_closed() {
    let f = fixture("removed", None);
    git(&f.repo, &["checkout", "-q", "-b", "cand"]);
    let sha = commit_files(
        &f.repo,
        &[(
            "gate.yaml",
            "name: gate\nsteps:\n  - id: other\n    run: cargo test\n",
        )],
        "drop gate",
    );
    git(&f.repo, &["checkout", "-q", "main"]);
    let (receipt, blockers) = run(&f, &sha);
    assert!(receipt.is_none());
    assert_eq!(blockers, vec!["executor-receipt-missing"]);
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_sha_with_no_buildable_manifest_fails_closed() {
    let f = fixture("nosha", None);
    let (receipt, blockers) = run(&f, "0123456789012345678901234567890123456789");
    assert!(receipt.is_none());
    assert_eq!(blockers, vec!["executor-receipt-missing"]);
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn a_pinned_policy_without_a_repo_fails_closed() {
    let f = fixture("norepo", None);
    let receipt = receipt_for_result(
        &f.store,
        Some(&f.key),
        &FinishedStep {
            sha: &f.trunk_sha,
            step: STEP,
            succeeded: true,
            cleanup_confirmed: true,
            started_at: 1,
            finished_at: 2,
            repo: None,
            trunk_ref: None,
        },
    );
    assert!(receipt.is_none());
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn an_unpinned_policy_signs_the_synthetic_manifest_as_before() {
    let f = fixture("unpinned", None);
    set_bindings(&f.store, "v1", "", 0, &forge_core::node::Signer::default()).unwrap();
    // The repo is never read when nothing is pinned: point at none.
    let record = ran_record(
        &f.store,
        Some(&f.key),
        &job_at(&f.trunk_sha),
        NOW,
        &ok_report(),
        Path::new("/nonexistent-repo"),
    );
    let receipt = record.receipt.expect("unpinned policy still signs");
    let m = receipt.manifest.as_ref().unwrap();
    assert_eq!(m.policy_revision, "", "synthetic manifest, no policy pin");
    assert_eq!(m.steps[0].command, "");
    write_step_result(&f.store, &{
        let mut r = ran_record(
            &f.store,
            Some(&f.key),
            &job_at(&f.trunk_sha),
            NOW,
            &ok_report(),
            Path::new("/nonexistent-repo"),
        );
        r.receipt = Some(receipt);
        r
    })
    .unwrap();
    assert_eq!(
        merge_blockers_at(&f.store, &key_for(&f.trunk_sha), &[STEP.to_string()], NOW),
        Vec::<&str>::new()
    );
    let _ = std::fs::remove_dir_all(&f.root);
}
