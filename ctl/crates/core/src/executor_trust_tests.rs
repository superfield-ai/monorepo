//! Tests for `executor-trust-receipts`: the gate trusts only named executor
//! keys, receipts are verified where the gate consumes them, and the fleet
//! inventory reports silence as unknown rather than revoked.

use super::*;
use crate::config::{Config, Layer, Resolved};
use crate::node::Signer;
use crate::plan::git;
use crate::plan::results::{
    read_step_result, write_step_result, ResultKey, StepResultFile, RESULT_FORMAT_VERSION,
    WORKFLOW_NAME,
};
use crate::plan::test_support::scratch_name;
use crate::types::StepConclusion;
use crate::Database;
use forge_flowd_protocol::receipt_canon::vectors::fixed_payload;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::PathBuf;

const NOW: u64 = 1_000;
const SHA: &str = "c0ffee0000000000000000000000000000000001";

struct Keys {
    pair: Ed25519KeyPair,
    id: String,
}

fn keys(id: &str) -> Keys {
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    Keys {
        pair: Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap(),
        id: id.to_string(),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn trusted(k: &Keys, profiles: &[&str]) -> TrustedExecutor {
    TrustedExecutor {
        key_id: k.id.clone(),
        public_key: hex(k.pair.public_key().as_ref()),
        allowed_profiles: profiles.iter().map(|s| s.to_string()).collect(),
    }
}

fn receipt(k: &Keys, sha: &str) -> ExecutionReceipt {
    let mut payload = fixed_payload();
    payload.key_id = k.id.clone();
    payload.source_oid = sha.to_string();
    payload.project_id = "ctl".to_string();
    // The steps any gated name in these tests may ask for.
    payload.required_step_results = ["ci", "build", "test"]
        .iter()
        .map(|id| forge_flowd_protocol::ReceiptStepResult {
            step_id: id.to_string(),
            status: forge_flowd_protocol::AttemptStepStatus::Succeeded,
            exit_code: Some(0),
            started_at: 100,
            finished_at: 150,
        })
        .collect();
    let sig = k.pair.sign(&payload.signed_message().unwrap());
    ExecutionReceipt {
        payload,
        signature: hex(sig.as_ref()),
        manifest: None,
    }
}

fn scratch(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(scratch_name(&format!("forgectl-etr-{name}")));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("proj.plan");
    Database::new().save(&store).unwrap();
    (root, store)
}

fn config(store: &std::path::Path, required: &[&str]) -> Config {
    Config {
        required_checks: Resolved {
            value: required.iter().map(|s| s.to_string()).collect(),
            layer: Layer::Project,
        },
        store_path: Some(store.to_path_buf()),
        ..Config::default()
    }
}

fn put_result(store: &std::path::Path, cfg: &Config, step: &str, rc: Option<ExecutionReceipt>) {
    write_step_result(
        store,
        &StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: SHA.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: cfg.ci_cost_workflow_hash(),
            image: cfg.effective_ci_image().to_string(),
            step: step.to_string(),
            conclusion: StepConclusion::Success,
            tests_collected: 0,
            tests_executed: 0,
            tests_skipped: 0,
            recorded_at: 1,
            receipt: rc,
            selection: Vec::new(),
            profile: None,
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: None,
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        },
    )
    .unwrap();
}

fn blockers(store: &std::path::Path, required: &[&str]) -> Vec<&'static str> {
    let cfg = config(store, required);
    let f = feature("x");
    feature_blockers(&cfg, Some(&f))
}

fn feature(id: &str) -> crate::types::Feature {
    crate::types::Feature {
        archived_at: None,
        id: id.to_string(),
        problem: "p".to_string(),
        branch_name: format!("feature/{id}"),
        status: crate::model::FeatureStatus::Specced,
        acceptance_criteria: Vec::new(),
        checklist: Vec::new(),
        test_plan: Vec::new(),
        agent_handoff: String::new(),
        dependencies: Vec::new(),
        parallel_safe: false,
        parallel_group: None,
        kind: crate::model::FeatureKind::Feature,
        risk: 1,
        expected_touchpoints: Vec::new(),
        test_surfaces: Vec::new(),
        branch_sha: Some(SHA.to_string()),
        merge_commit: None,
        draft: false,
        mergeable: false,
        branch_behind: false,
        adhoc: false,
        bumped_now: false,
        priority_rank: 0,
        barriers: Vec::new(),
        claimed_by: None,
        claim_override: None,
        claimed_at: None,
        claim_holder: None,
        ci_checks_green: false,
        ci_interrupted: false,
        ci_infrastructure_class: None,
        ci_tests_collected: 0,
        ci_tests_executed: 0,
        ci_tests_skipped: 0,
        ci_head_sha: None,
        ci_run_id: None,
        ci_run_started_at: None,
        ci_run_pid: None,
        ci_code_sha: None,
        review_verdict: crate::model::GateVerdict::None,
        review_head_sha: None,
        independent_review: None,
        spec_quality: None,
        ci_output: None,
        adopted_ci_evidence: None,
        superseded_merge_commits: Vec::new(),
    }
}

fn signer() -> Signer {
    Signer::default()
}

#[test]
fn no_policy_means_the_gate_is_unchanged() {
    let (root, store) = scratch("nopolicy");
    let cfg = config(&store, &[]);
    put_result(&store, &cfg, "ci", None);
    assert!(blockers(&store, &[]).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn plan_paired_untrusted_executor_receipt_fails_the_gate() {
    let (root, store) = scratch("untrusted");
    let good = keys("rk-good");
    let paired = keys("rk-paired-node");
    trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let cfg = config(&store, &[]);

    // No receipt at all (what a paired node's result looks like today).
    put_result(&store, &cfg, "ci", None);
    assert_eq!(blockers(&store, &[]), vec!["executor-receipt-missing"]);

    // A well-formed receipt from a key the policy does not name.
    put_result(&store, &cfg, "ci", Some(receipt(&paired, SHA)));
    assert_eq!(blockers(&store, &[]), vec!["executor-receipt-untrusted"]);

    // The named key satisfies it.
    put_result(&store, &cfg, "ci", Some(receipt(&good, SHA)));
    assert!(blockers(&store, &[]).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_required_check_needs_a_trusted_receipt() {
    let (root, store) = scratch("required");
    let good = keys("rk-good");
    trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let cfg = config(&store, &["build", "test"]);
    put_result(&store, &cfg, "build", Some(receipt(&good, SHA)));
    put_result(&store, &cfg, "test", None);
    assert_eq!(
        blockers(&store, &["build", "test"]),
        vec!["executor-receipt-missing"]
    );
    put_result(&store, &cfg, "test", Some(receipt(&good, SHA)));
    assert!(blockers(&store, &["build", "test"]).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn receipt_must_verify_not_merely_exist() {
    let (root, store) = scratch("verify");
    let good = keys("rk-good");
    trust_executor(&store, "ctl", trusted(&good, &["ci-small"]), &signer()).unwrap();
    let policy = read_policy(&store).unwrap().unwrap();
    let ok = receipt(&good, SHA);
    assert!(verify(&policy, &ok, SHA, "ci", NOW).is_ok());

    // Another commit.
    assert!(verify(&policy, &ok, "other", "ci", NOW)
        .unwrap_err()
        .contains("commit"));
    // Tampered payload under the right key id: signature no longer matches.
    let mut forged = ok.clone();
    forged.payload.finished_at += 1;
    assert!(verify(&policy, &forged, SHA, "ci", NOW)
        .unwrap_err()
        .contains("signature"));
    // Signed by a different key but claiming the trusted id.
    let mut imposter = receipt(&keys("rk-good"), SHA);
    imposter.payload.key_id = good.id.clone();
    assert!(verify(&policy, &imposter, SHA, "ci", NOW).is_err());
    // Profile outside the allowlist.
    let mut p2 = policy.clone();
    p2.executors[0].allowed_profiles = vec!["other-profile".to_string()];
    assert!(verify(&p2, &ok, SHA, "ci", NOW)
        .unwrap_err()
        .contains("profile"));
    // Developer install.
    let mut dev = ok.clone();
    dev.payload.install_profile = forge_flowd_protocol::InstallProfile::Developer;
    dev.signature = hex(good
        .pair
        .sign(&dev.payload.signed_message().unwrap())
        .as_ref());
    assert!(verify(&policy, &dev, SHA, "ci", NOW)
        .unwrap_err()
        .contains("protected"));
    // Wrong project.
    let mut p3 = policy.clone();
    p3.project_id = "other".to_string();
    assert!(verify(&p3, &ok, SHA, "ci", NOW)
        .unwrap_err()
        .contains("project"));
    // Revoked.
    revoke_executor(&store, &good.id, "leaked", 5, &signer()).unwrap();
    let revoked = read_policy(&store).unwrap().unwrap();
    assert!(verify(&revoked, &ok, SHA, "ci", NOW)
        .unwrap_err()
        .contains("revoked"));
    assert!(trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn receipts_are_verified_on_the_node_that_consumes_them() {
    let (root, node_a) = scratch("transport");
    let good = keys("rk-good");
    trust_executor(&node_a, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let cfg = config(&node_a, &[]);
    put_result(&node_a, &cfg, "ci", Some(receipt(&good, SHA)));

    let node_b = root.join("node-b");
    let bare = crate::plan::bare_dir(&node_a);
    git::output(
        &root,
        &[
            "clone",
            "--quiet",
            bare.to_str().unwrap(),
            node_b.to_str().unwrap(),
        ],
    )
    .unwrap();
    // Node B read the receipt out of git and the policy out of git.
    let key = ResultKey {
        sha: SHA.to_string(),
        workflow: WORKFLOW_NAME.to_string(),
        workflow_hash: cfg.ci_cost_workflow_hash(),
        image: cfg.effective_ci_image().to_string(),
    };
    assert!(read_step_result(&node_b, &key, "ci")
        .unwrap()
        .receipt
        .is_some());
    assert!(blockers(&node_b, &[]).is_empty());

    // Flip one byte of the synced result on B: consumption must refuse it.
    let path = node_b.join(format!("ci/{SHA}/{}/ci.yaml", key.dir_name()));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("finished_at: 205")
            || text.contains("finished_at: '205'")
            || text.contains("\"205\"")
    );
    let tampered = text.replace("205", "206");
    std::fs::write(&path, tampered).unwrap();
    assert_eq!(blockers(&node_b, &[]), vec!["executor-receipt-untrusted"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn database_gate_reports_the_receipt_reason() {
    let (root, store) = scratch("dbgate");
    let good = keys("rk-good");
    trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let cfg = config(&store, &[]);
    put_result(&store, &cfg, "ci", None);
    let mut db = Database::new();
    db.set_config(cfg.clone());
    db.add_feature(feature("x"));
    assert!(db
        .check_merge_ready("x")
        .contains(&"executor-receipt-missing"));
    put_result(&store, &cfg, "ci", Some(receipt(&good, SHA)));
    assert!(!db
        .check_merge_ready("x")
        .contains(&"executor-receipt-missing"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unknown_nodes_are_incomplete_coverage_not_revoked() {
    let (root, store) = scratch("fleet");
    let good = keys("rk-good");
    let s = signer();
    trust_executor(&store, "ctl", trusted(&good, &[]), &s).unwrap();
    for id in ["node-a", "node-b"] {
        crate::roster::write_entry(
            &store,
            &crate::roster::RosterEntry {
                id: id.to_string(),
                label: String::new(),
                url: "u".to_string(),
                pubkey: "ssh-ed25519 AAAA".to_string(),
            },
            &s,
            "test: add peer",
        )
        .unwrap();
    }
    let g1 = policy_commit_for_generation(&store, 1).unwrap().unwrap();
    record_node(&store, "node-a", vec![good.id.clone()], 1, &g1, &s).unwrap();
    let c = coverage(&store).unwrap();
    let standing = |c: &Coverage, id: &str| c.nodes.iter().find(|n| n.0 == id).unwrap().1;
    assert_eq!(standing(&c, "node-a"), NodeStanding::Current);
    assert_eq!(standing(&c, "node-b"), NodeStanding::Unknown);
    assert!(!c.complete());
    // Unknown is not a key revocation: the policy revoked nothing.
    assert!(read_policy(&store).unwrap().unwrap().revoked.is_empty());

    // A policy change leaves the acknowledged node behind.
    trust_executor(&store, "ctl", trusted(&keys("rk-two"), &[]), &s).unwrap();
    assert_eq!(
        standing(&coverage(&store).unwrap(), "node-a"),
        NodeStanding::Behind
    );
    // A node cannot acknowledge a generation that does not exist yet.
    assert!(record_node(&store, "node-a", vec![], 9, "x", &s).is_err());
    let g2 = policy_commit_for_generation(&store, 2).unwrap().unwrap();
    record_node(&store, "node-a", vec![], 2, &g2, &s).unwrap();
    record_node(&store, "node-b", vec![], 2, &g2, &s).unwrap();
    assert!(coverage(&store).unwrap().complete());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_corrupt_policy_file_fails_closed_and_names_the_file() {
    let (root, store) = scratch("corrupt");
    let good = keys("rk-good");
    trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let cfg = config(&store, &[]);
    put_result(&store, &cfg, "ci", Some(receipt(&good, SHA)));
    assert!(blockers(&store, &[]).is_empty());

    let path = store.join("executor-trust/policy.yaml");
    std::fs::write(&path, "generation: [not, a, number\n  : :").unwrap();
    assert_eq!(blockers(&store, &[]), vec!["executor-policy-unreadable"]);
    let err = read_policy(&store).unwrap_err();
    assert!(err.contains("policy.yaml"), "{err}");
    // Mutations and the fleet view refuse too, rather than starting afresh.
    assert!(trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).is_err());
    assert!(revoke_executor(&store, "rk-good", "x", 1, &signer()).is_err());
    assert!(record_node(&store, "n", vec![], 0, "", &signer()).is_err());
    assert!(coverage(&store).is_err());

    // An unreadable file (a directory in its place) is the same refusal.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(blockers(&store, &[]), vec!["executor-policy-unreadable"]);

    // Only a missing file means no policy.
    std::fs::remove_dir(&path).unwrap();
    assert!(read_policy(&store).unwrap().is_none());
    assert!(blockers(&store, &[]).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// A receipt re-signed after `edit`, so only the edited binding can fail.
fn resigned(
    k: &Keys,
    r: &ExecutionReceipt,
    edit: impl FnOnce(&mut forge_flowd_protocol::ReceiptPayload),
) -> ExecutionReceipt {
    let mut payload = r.payload.clone();
    edit(&mut payload);
    let sig = k.pair.sign(&payload.signed_message().unwrap());
    ExecutionReceipt {
        payload,
        signature: hex(sig.as_ref()),
        manifest: None,
    }
}

#[test]
fn verify_rejects_each_skipped_binding_with_its_own_reason() {
    let (root, store) = scratch("bindings");
    let good = keys("rk-good");
    trust_executor(&store, "ctl", trusted(&good, &[]), &signer()).unwrap();
    let base = read_policy(&store).unwrap().unwrap();
    let ok = receipt(&good, SHA);
    assert!(verify(&base, &ok, SHA, "ci", NOW).is_ok());

    // Policy version.
    let mut versioned = base.clone();
    versioned.policy_version = "v9".to_string();
    let e = verify(&versioned, &ok, SHA, "ci", NOW).unwrap_err();
    assert!(e.contains("policy version"), "{e}");
    let mut same = base.clone();
    same.policy_version = ok.payload.policy_version.clone();
    assert!(verify(&same, &ok, SHA, "ci", NOW).is_ok());

    // Step sequence: the gated step must be named, and succeeded.
    let e = verify(&base, &ok, SHA, "lint", NOW).unwrap_err();
    assert!(e.contains("step"), "{e}");
    let failed_step = resigned(&good, &ok, |p| {
        p.required_step_results[0].status = forge_flowd_protocol::AttemptStepStatus::Failed;
    });
    assert!(verify(&base, &failed_step, SHA, "ci", NOW)
        .unwrap_err()
        .contains("step"));

    // Pinned manifest digest.
    let mut pinned = base.clone();
    pinned.pinned_manifest_digest = "sha256:other".to_string();
    let e = verify(&pinned, &ok, SHA, "ci", NOW).unwrap_err();
    assert!(e.contains("pinned"), "{e}");
    pinned.pinned_manifest_digest = ok.payload.manifest_digest.clone();
    assert!(verify(&pinned, &ok, SHA, "ci", NOW).is_ok());
    assert_eq!(base.pinned_manifest(), None);

    // Freshness: finished_at is 205.
    let mut fresh = base.clone();
    fresh.freshness_window_secs = 100;
    assert!(verify(&fresh, &ok, SHA, "ci", 300).is_ok());
    let e = verify(&fresh, &ok, SHA, "ci", 306).unwrap_err();
    assert!(e.contains("stale"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bindings_are_set_through_the_signed_policy_and_raise_the_generation() {
    let (root, store) = scratch("setbind");
    assert!(set_bindings(&store, "v1", "", 0, &signer()).is_err());
    trust_executor(&store, "ctl", trusted(&keys("rk-a"), &[]), &signer()).unwrap();
    let p = set_bindings(&store, "v1", "sha256:abc", 60, &signer()).unwrap();
    assert_eq!(p.generation, 2);
    assert_eq!(p.pinned_manifest(), Some("sha256:abc"));
    assert_eq!(read_policy(&store).unwrap().unwrap(), p);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_node_cannot_acknowledge_a_generation_it_cannot_prove() {
    let (root, store) = scratch("proof");
    let s = signer();
    trust_executor(&store, "ctl", trusted(&keys("rk-one"), &[]), &s).unwrap();
    trust_executor(&store, "ctl", trusted(&keys("rk-two"), &[]), &s).unwrap();
    let g1 = policy_commit_for_generation(&store, 1).unwrap().unwrap();
    let g2 = policy_commit_for_generation(&store, 2).unwrap().unwrap();
    assert_ne!(g1, g2);
    assert_eq!(policy_commit_for_generation(&store, 3).unwrap(), None);

    // No proof, a made-up proof and another generation's proof are refused.
    let e = record_node(&store, "node-a", vec![], 2, "", &s).unwrap_err();
    assert!(e.contains("unproven"), "{e}");
    let e = record_node(&store, "node-a", vec![], 2, "deadbeef", &s).unwrap_err();
    assert!(e.contains("unproven"), "{e}");
    let e = record_node(&store, "node-a", vec![], 2, &g1, &s).unwrap_err();
    assert!(e.contains("unproven"), "{e}");
    assert!(read_node(&store, "node-a").is_none());

    // The right commit is accepted.
    let entry = record_node(&store, "node-a", vec![], 2, &g2, &s).unwrap();
    assert_eq!(entry.acknowledged_generation, 2);
    let _ = std::fs::remove_dir_all(&root);
}
