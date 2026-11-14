//! `merge-lands-without-push-credential`: the gate records a landing it did
//! not push as a durable `Pending` push record, and still refuses for the
//! reasons that concern the work.

use crate::gate::{resolve_gate, GateContext};
use crate::policy::PolicyEntry;
use forge_core::bound::wire::{GateRequest, GateResponse};
use forge_flowd_protocol::PushStatus;
use std::sync::Arc;

/// `merge-feature` from a caller whose trunk is the commit `trunk_sha` at `repo`.
fn request(repo: &std::path::Path, trunk_sha: &str) -> GateRequest {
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
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        }),
        session_token: None,
        admitted_session_id: None,
    }
}

/// The hash flowd computes for a trunk with no `.forgectl.yaml`.
fn default_hash() -> String {
    forge_core::config::ci_cost_workflow_hash_of(None).unwrap()
}

/// A scratch trunk at `dir`: one commit, no `.forgectl.yaml`. Returns its sha.
fn trunk_at(dir: &std::path::Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t.t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "trunk",
    ]);
    git(&["rev-parse", "HEAD"])
}

fn ctx(durable: Option<Arc<forge_flowd_proto_grpc::DurableStore>>) -> GateContext {
    GateContext {
        policy: vec![PolicyEntry {
            uid: 1000,
            project: "*".to_string(),
            commands: vec!["merge-feature".to_string()],
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        push: None,
        durable,
        ..GateContext::default()
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("flowd-pending-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn passing_line() -> crate::ledger::RunLedgerLine {
    crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: "run-1".to_string(),
        uid: 1000,
        project: "ctl".to_string(),
        sha: "deadbeef".to_string(),
        workflow_hash: default_hash(),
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

#[test]
fn a_node_with_no_push_section_records_a_pending_push_and_answers_done() {
    let dir = scratch("record");
    let log_root = dir.join("log");
    crate::ledger::append(&log_root, &passing_line()).unwrap();
    let trunk = dir.join("trunk");
    let trunk_sha = trunk_at(&trunk);
    let store = Arc::new(
        forge_flowd_proto_grpc::DurableStore::create_or_open(
            dir.join("state"),
            "inst",
            Default::default(),
        )
        .unwrap(),
    );

    let response = resolve_gate(
        request(&trunk, &trunk_sha),
        &ctx(Some(store.clone())),
        &log_root,
        1000,
        1,
        0,
    );

    match response {
        GateResponse::Done { output } => {
            assert!(output.starts_with(forge_core::bound::wire::PUSH_PENDING_MARKER));
            assert_eq!(output.lines().count(), 1, "{output}");
        }
        other => panic!("expected Done, got {other:?}"),
    }
    let pushes = store.list_pushes().unwrap();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].status, PushStatus::Pending);
    assert_eq!(pushes[0].feature_id, "f1");
    assert_eq!(pushes[0].destination_ref, "refs/heads/main");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_node_with_no_push_section_still_refuses_a_missing_run_ledger_line() {
    let dir = scratch("no-ledger");
    let trunk = dir.join("trunk");
    let trunk_sha = trunk_at(&trunk);
    let response = resolve_gate(
        request(&trunk, &trunk_sha),
        &ctx(None),
        &dir.join("log"),
        1000,
        1,
        0,
    );
    assert!(
        matches!(response, GateResponse::Refused { .. }),
        "{response:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_node_with_no_push_section_still_refuses_a_workflow_hash_mismatch() {
    let dir = scratch("hash");
    let log_root = dir.join("log");
    let mut line = passing_line();
    line.workflow_hash = "other".to_string();
    crate::ledger::append(&log_root, &line).unwrap();
    let trunk = dir.join("trunk");
    let trunk_sha = trunk_at(&trunk);
    let response = resolve_gate(
        request(&trunk, &trunk_sha),
        &ctx(None),
        &log_root,
        1000,
        1,
        0,
    );
    assert!(
        matches!(response, GateResponse::Refused { .. }),
        "{response:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
