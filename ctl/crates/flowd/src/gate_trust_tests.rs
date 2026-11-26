//! `trust-rotation-wiring`: the node's `trust:` block reaches a real
//! `merge-feature` request, so a receipt from a retired key is refused
//! through `resolve_gate` unless the historical policy admits it.

use crate::config::{HistoricalReceiptPolicy, RetiredReceiptKey, TrustConfig};
use crate::gate::{resolve_gate, GateContext};
use crate::policy::PolicyEntry;
use forge_core::bound::wire::{GateRequest, GateResponse};
use forge_flowd_protocol as proto;
use std::collections::HashMap;

const NOW: u64 = 1000;
const KEY_ID: &str = "exec-key-1";

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("flowd-gate-trust-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn project(key: &crate::receipt::ReceiptKey) -> proto::RegisteredProject {
    proto::RegisteredProject {
        project_id: "ctl".to_string(),
        repository: "/nonexistent/caller".to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec!["refs/staging/*".to_string()],
        gate_flow: forge_flowd_protocol::GateFlowPin {
            name: "ci".to_string(),
            path: ".forgectl/gate.yaml".to_string(),
            digest: format!("sha256:{}", "ab".repeat(32)),
        },
        execution_profile: "ci-unprivileged".to_string(),
        image: "rust:1.80".to_string(),
        builder_image: "docker:cli".to_string(),
        builder_platform: "linux/amd64".to_string(),
        image_contexts: Vec::new(),
        secrets: Vec::new(),
        mounts: Vec::new(),
        network_rules: Vec::new(),
        allowed_parameters: Vec::new(),
        defaults: proto::ManifestDefaults {
            max_runtime_seconds: 3600,
            lease_seconds: 600,
            max_attempt_duration_seconds: 14400,
        },
        runtime_limits: proto::ResourceLimits::default(),
        policy_version: "v1".to_string(),
        allow_submodules: false,
        trusted_executors: vec![proto::TrustedExecutor {
            key_id: KEY_ID.to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: vec!["ci-unprivileged".to_string()],
        }],
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: Some(86400),
        ancestry_rule: Some(proto::AncestryRule::FastForwardOrMerge),
        pinned_policy: None,
        application: None,
    }
}

fn receipt(
    key: &crate::receipt::ReceiptKey,
    head: &str,
    created_at: u64,
) -> proto::ExecutionReceipt {
    let manifest = proto::ExecutionManifest {
        project_id: "ctl".to_string(),
        source_oid: head.to_string(),
        object_format: "sha1".to_string(),
        gate_eligible: true,
        required_step_ids: vec!["ci".to_string()],
        steps: vec![proto::ManifestStep {
            id: "ci".to_string(),
            command: "cargo test".to_string(),
            timeout_seconds: Some(600),
        }],
        workflow: "ci".to_string(),
        flow_path: ".forgectl/gate.yaml".to_string(),
        flow_digest: format!("sha256:{}", "ab".repeat(32)),
        execution_profile: "ci-unprivileged".to_string(),
        policy_version: "v1".to_string(),
        ..proto::ExecutionManifest::default()
    };
    let op = proto::OperationId::new();
    let payload = proto::ReceiptPayload {
        schema: proto::RECEIPT_SCHEMA.to_string(),
        algorithm: proto::RECEIPT_ALGORITHM.to_string(),
        canon_version: proto::jcs::JCS_VERSION,
        issuer: "node-1".to_string(),
        key_id: KEY_ID.to_string(),
        project_id: "ctl".to_string(),
        source_oid: head.to_string(),
        object_format: "sha1".to_string(),
        expected_trunk_oid: String::new(),
        execution_id: op,
        attempt_id: op,
        manifest_digest: manifest.digest().unwrap(),
        manifest_format: manifest.format,
        manifest_schema: manifest.schema.clone(),
        policy_version: "v1".to_string(),
        required_step_results: vec![proto::ReceiptStepResult {
            step_id: "ci".to_string(),
            status: proto::AttemptStepStatus::Succeeded,
            exit_code: Some(0),
            started_at: created_at - 30,
            finished_at: created_at - 10,
        }],
        build: None,
        platform: "linux/amd64".to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        install_profile: proto::InstallProfile::Protected,
        created_at,
        started_at: created_at - 40,
        finished_at: created_at,
        outcome: "succeeded".to_string(),
        cleanup_confirmed: true,
    };
    key.sign_payload(&payload, Some(manifest)).unwrap()
}

fn trust(retired_at: u64, policy: bool) -> TrustConfig {
    TrustConfig {
        retired_receipt_keys: vec![RetiredReceiptKey {
            key_id: KEY_ID.to_string(),
            retired_at,
        }],
        historical_receipts: policy.then(|| HistoricalReceiptPolicy {
            reason: "audit of pre-rotation merges".to_string(),
        }),
        ..TrustConfig::default()
    }
}

/// Run one `merge-feature` request carrying a receipt created at
/// `created_at` through `resolve_gate` under `trust`; return the refusal
/// reason, or `None` when it was not refused.
fn merge_refusal(name: &str, created_at: u64, trust: TrustConfig) -> Option<String> {
    let log_root = scratch(name);
    let head = "1111111111111111111111111111111111111111";
    // The trunk the gate reads its CI hash from: one commit, no `.forgectl.yaml`.
    let trunk = log_root.join("trunk");
    std::fs::create_dir_all(&trunk).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&trunk)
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
    let trunk_sha = git(&["rev-parse", "HEAD"]);
    let default_hash = forge_core::config::ci_cost_workflow_hash_of(None).unwrap();
    crate::ledger::append(
        &log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: head.to_string(),
            workflow_hash: default_hash.clone(),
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
        },
    )
    .unwrap();
    let key = crate::receipt::ReceiptKey::generate(KEY_ID, "node-1").unwrap();
    let rcpt = receipt(&key, head, created_at);
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), project(&key));
    let ctx = GateContext {
        policy: vec![PolicyEntry {
            uid: 1000,
            project: "*".to_string(),
            commands: vec!["merge-feature".to_string()],
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        registered_projects: projects,
        trust,
        ..GateContext::default()
    };
    let req = GateRequest {
        protocol: 1,
        kind: "gate".to_string(),
        command: "merge-feature".to_string(),
        project: "ctl".to_string(),
        feature_id: "f1".to_string(),
        repo: trunk.display().to_string(),
        args: serde_json::json!({
            "head_sha": head,
            "branch": "feature/f1",
            "workflow_hash": default_hash,
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
            "receipt": serde_json::to_value(&rcpt).unwrap(),
        }),
        session_token: None,
        admitted_session_id: None,
    };
    let response = resolve_gate(req, &ctx, &log_root, 1000, 42, NOW);
    std::fs::remove_dir_all(&log_root).ok();
    match response {
        GateResponse::Refused { reason, .. } => Some(reason),
        _ => None,
    }
}

#[test]
fn retired_key_receipt_is_refused_through_resolve_gate_without_the_policy() {
    let reason = merge_refusal("nopolicy", NOW - 5, trust(NOW, false)).expect("must be refused");
    assert!(
        reason.contains("execution receipt verification failed"),
        "{reason}"
    );
    assert!(reason.contains("retired"), "{reason}");
}

#[test]
fn retired_key_receipt_after_retirement_is_refused_even_with_the_policy() {
    let reason = merge_refusal("after", NOW - 5, trust(NOW - 100, true)).expect("must be refused");
    assert!(reason.contains("retired"), "{reason}");
}

#[test]
fn retired_key_receipt_at_or_before_retirement_passes_the_trust_check_with_the_policy() {
    let refusal = merge_refusal("before", NOW - 5, trust(NOW, true));
    assert!(
        !refusal.unwrap_or_default().contains("retired"),
        "the historical policy must let the receipt past the retired-key check"
    );
}

#[test]
fn default_trust_changes_nothing() {
    let refusal = merge_refusal("default", NOW - 5, TrustConfig::default());
    assert!(!refusal.unwrap_or_default().contains("retired"));
}
