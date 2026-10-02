//! Tests for `executor-trust-receipts-producer` on the worker path: a result
//! recorded for a project with a trust policy carries a receipt the gate
//! accepts, and every case that must not carry one still blocks by name.

use super::*;
use crate::exec::CiExecReport;
use crate::worker::ran_record;
use forge_core::executor_trust::{merge_blockers_at, trust_executor};
use forge_core::plan::results::{read_step_result, write_step_result, ResultKey};
use forge_core::StepConclusion;
use forge_flowd_protocol::TrustedExecutor;
use std::path::PathBuf;

const SHA: &str = "c0ffee0000000000000000000000000000000001";
const STEP: &str = "gates";
const NOW: u64 = 1_000;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "forge-ci-rp-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn store(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    forge_core::plan::bootstrap(&store).unwrap();
    (root, store)
}

fn job() -> forge_core::ci_queue::QueuedJob {
    forge_core::ci_queue::QueuedJob {
        format_version: 1,
        job_id: "j1".to_string(),
        sha: SHA.to_string(),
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

fn report(conclusion: StepConclusion, cleaned_up: bool) -> CiExecReport {
    CiExecReport {
        conclusion,
        exit_code: Some(0),
        outcome: serde_json::Value::Null,
        log: None,
        log_note: None,
        slot: 0,
        duration_secs: 5,
        cost: Default::default(),
        cleaned_up,
        cleanup_note: None,
    }
}

fn result_key() -> ResultKey {
    let j = job();
    ResultKey {
        sha: j.sha,
        workflow: j.workflow,
        workflow_hash: j.workflow_hash,
        image: String::new(),
    }
}

fn node_key() -> ReceiptKey {
    ReceiptKey::generate("rk-test", "node-test").unwrap()
}

fn trust(store: &Path, key: &ReceiptKey) {
    trust_executor(
        store,
        "proj",
        TrustedExecutor {
            key_id: key.key_id().to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: Vec::new(),
        },
        &forge_core::node::Signer::default(),
    )
    .unwrap();
}

fn blockers(store: &Path) -> Vec<&'static str> {
    merge_blockers_at(store, &result_key(), &[STEP.to_string()], NOW)
}

#[test]
fn a_worker_result_under_a_trust_policy_carries_a_receipt_the_gate_accepts() {
    let (root, store) = store("ok");
    let key = node_key();
    trust(&store, &key);
    let record = ran_record(
        &store,
        Some(&key),
        &job(),
        NOW,
        &report(StepConclusion::Success, true),
        Path::new("/nonexistent-repo"),
    );
    let receipt = record.receipt.clone().expect("a receipt must be produced");
    assert_eq!(receipt.payload.source_oid, SHA);
    assert_eq!(receipt.payload.key_id, key.key_id());
    write_step_result(&store, &record).unwrap();
    assert!(read_step_result(&store, &result_key(), STEP)
        .unwrap()
        .receipt
        .is_some());
    assert_eq!(blockers(&store), Vec::<&str>::new());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_receipt_is_bound_to_the_job_sha() {
    let (root, store) = store("bound");
    let key = node_key();
    trust(&store, &key);
    let record = ran_record(
        &store,
        Some(&key),
        &job(),
        NOW,
        &report(StepConclusion::Success, true),
        Path::new("/nonexistent-repo"),
    );
    // The same receipt filed under a different commit does not pass.
    let mut other = result_key();
    other.sha = "d0ffee0000000000000000000000000000000002".to_string();
    let mut moved = record.clone();
    moved.sha = other.sha.clone();
    write_step_result(&store, &moved).unwrap();
    assert_eq!(
        merge_blockers_at(&store, &other, &[STEP.to_string()], NOW),
        vec!["executor-receipt-untrusted"]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_receipt_for_a_failed_step_an_unconfirmed_cleanup_or_a_node_without_a_key() {
    let (root, store) = store("neg");
    let key = node_key();
    trust(&store, &key);
    let cases = [
        (
            "failed step",
            Some(&key),
            report(StepConclusion::Failure, true),
        ),
        (
            "unconfirmed cleanup",
            Some(&key),
            report(StepConclusion::Success, false),
        ),
        ("no key", None, report(StepConclusion::Success, true)),
    ];
    for (label, k, rep) in cases {
        let record = ran_record(&store, k, &job(), NOW, &rep, Path::new("/nonexistent-repo"));
        assert!(record.receipt.is_none(), "{label}");
        write_step_result(&store, &record).unwrap();
        assert_eq!(
            blockers(&store),
            vec!["executor-receipt-missing"],
            "{label}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unreadable_policy_still_fails_closed() {
    let (root, store) = store("unreadable");
    let key = node_key();
    trust(&store, &key);
    std::fs::write(
        store.join("executor-trust/policy.yaml"),
        "generation: [oops\n  : :",
    )
    .unwrap();
    let record = ran_record(
        &store,
        Some(&key),
        &job(),
        NOW,
        &report(StepConclusion::Success, true),
        Path::new("/nonexistent-repo"),
    );
    assert!(record.receipt.is_none());
    write_step_result(&store, &record).unwrap();
    assert_eq!(blockers(&store), vec!["executor-policy-unreadable"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_project_without_a_policy_writes_the_same_bytes_and_needs_no_key() {
    let (root, store) = store("nopolicy");
    let key = node_key();
    let with_key = ran_record(
        &store,
        Some(&key),
        &job(),
        NOW,
        &report(StepConclusion::Success, true),
        Path::new("/nonexistent-repo"),
    );
    let without = ran_record(
        &store,
        None,
        &job(),
        NOW,
        &report(StepConclusion::Success, true),
        Path::new("/nonexistent-repo"),
    );
    assert!(with_key.receipt.is_none());
    assert_eq!(
        serde_json::to_string(&with_key).unwrap(),
        serde_json::to_string(&without).unwrap()
    );
    // The pre-change record: receipt None, everything else from the job.
    let mut expected = without.clone();
    expected.receipt = None;
    assert_eq!(without, expected);
    write_step_result(&store, &with_key).unwrap();
    assert_eq!(blockers(&store), Vec::<&str>::new());
    assert!(
        !store.join("executor-trust").exists(),
        "no policy dir may appear"
    );
    let _ = std::fs::remove_dir_all(&root);
}
