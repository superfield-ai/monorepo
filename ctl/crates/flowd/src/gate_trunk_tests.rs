//! `gate-hash-from-trunk-config`: `merge-feature` runs its hash check against
//! the `.forgectl.yaml` at trunk, so a branch that edits `ci.command` cannot
//! gate its own merge with its own run.

use crate::gate::{resolve_gate, GateContext};
use crate::policy::PolicyEntry;
use forge_core::bound::wire::{GateRequest, GateResponse};
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("flowd-gate-trunk-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run one git command in `dir`, returning its trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn passing_line(sha: &str, hash: &str) -> crate::ledger::RunLedgerLine {
    crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: "run-1".to_string(),
        uid: 1000,
        project: "ctl".to_string(),
        sha: sha.to_string(),
        workflow_hash: hash.to_string(),
        step_id: "ci".to_string(),
        exit_code: Some(0),
        duration_ms: 1,
        secrets: vec![],
        network: false,
        profile: Default::default(),
        execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
        workflow_source: None,
        group: None,
        stopped_by: None,
    }
}

fn merge_request(repo: &Path, trunk_sha: &str, hash: &str) -> GateRequest {
    GateRequest {
        protocol: 1,
        kind: "gate".to_string(),
        command: "merge-feature".to_string(),
        project: "ctl".to_string(),
        feature_id: "f1".to_string(),
        repo: repo.display().to_string(),
        args: serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": hash,
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        }),
        session_token: None,
        admitted_session_id: None,
    }
}

fn policy() -> GateContext {
    GateContext {
        policy: vec![PolicyEntry {
            uid: 1000,
            project: "*".to_string(),
            commands: vec!["merge-feature".to_string()],
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        ..Default::default()
    }
}

/// A trunk whose committed `.forgectl.yaml` is `text`. Returns its sha.
fn trunk_with(dir: &Path, text: &str) -> String {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(".forgectl.yaml"), text).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", ".forgectl.yaml"]);
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-q",
            "-m",
            "trunk",
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

const TRUNK_CONFIG: &str = "forge_protocol_version: 1\nci:\n  command: 'cargo test --workspace'\n";
const BRANCH_CONFIG: &str = "forge_protocol_version: 1\nci:\n  command: 'true'\n";

/// A branch that edits `ci.command` sends its own hash and holds a green run
/// under it. Trunk's config computes the hash the gate runs under, so the
/// merge is refused, and the reason names both hashes.
#[test]
fn a_branch_whose_ci_command_differs_from_trunk_is_refused_naming_both_hashes() {
    let log_root = scratch("branch-edits-command");
    let trunk = log_root.join("trunk");
    let trunk_sha = trunk_with(&trunk, TRUNK_CONFIG);
    let trunk_hash = forge_core::config::ci_cost_workflow_hash_of(Some(TRUNK_CONFIG)).unwrap();
    let branch_hash = forge_core::config::ci_cost_workflow_hash_of(Some(BRANCH_CONFIG)).unwrap();
    assert_ne!(trunk_hash, branch_hash);
    crate::ledger::append(&log_root, &passing_line("deadbeef", &branch_hash)).unwrap();

    let req = merge_request(&trunk, &trunk_sha, &branch_hash);
    match resolve_gate(req, &policy(), &log_root, 1000, 1, 0) {
        GateResponse::Refused { reason, .. } => {
            // The hash comparison itself refuses, before the ledger is read,
            // so a request-supplied hash that matches its own run cannot pass.
            assert!(
                reason.contains("merge-feature sent workflow hash"),
                "{reason}"
            );
            assert!(reason.contains(&branch_hash), "{reason}");
            assert!(reason.contains(&trunk_hash), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

/// The same branch, asking with trunk's own hash, reaches the ledger check and
/// finds no run under that hash, so the branch's green run cannot gate it.
#[test]
fn a_green_run_under_the_branch_hash_does_not_satisfy_trunks_hash() {
    let log_root = scratch("branch-run-not-trunk");
    let trunk = log_root.join("trunk");
    let trunk_sha = trunk_with(&trunk, TRUNK_CONFIG);
    let trunk_hash = forge_core::config::ci_cost_workflow_hash_of(Some(TRUNK_CONFIG)).unwrap();
    let branch_hash = forge_core::config::ci_cost_workflow_hash_of(Some(BRANCH_CONFIG)).unwrap();
    crate::ledger::append(&log_root, &passing_line("deadbeef", &branch_hash)).unwrap();

    let req = merge_request(&trunk, &trunk_sha, &trunk_hash);
    match resolve_gate(req, &policy(), &log_root, 1000, 1, 0) {
        GateResponse::Refused { reason, .. } => {
            assert!(reason.contains("different workflow hash"), "{reason}");
            assert!(reason.contains(&trunk_hash), "{reason}");
            assert!(reason.contains(&branch_hash), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

/// A trunk that cannot be read gives no hash to compare, so the request's own
/// hash is never trusted in its place.
#[test]
fn a_merge_whose_trunk_cannot_be_read_is_refused_without_trusting_the_request() {
    let log_root = scratch("trunk-unreadable");
    let trunk = log_root.join("trunk");
    trunk_with(&trunk, TRUNK_CONFIG);
    let hash = forge_core::config::ci_cost_workflow_hash_of(Some(TRUNK_CONFIG)).unwrap();
    crate::ledger::append(&log_root, &passing_line("deadbeef", &hash)).unwrap();

    let unknown = "0123456789012345678901234567890123456789";
    let req = merge_request(&trunk, unknown, &hash);
    match resolve_gate(req, &policy(), &log_root, 1000, 1, 0) {
        GateResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("cannot compute the CI workflow hash"),
                "{reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}
