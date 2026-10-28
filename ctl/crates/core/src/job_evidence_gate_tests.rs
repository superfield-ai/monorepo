//! Tests for `dag-evidence-policy`: the explicit job evidence schema, bound
//! to one graph execution digest and manifest, is verified where the gate
//! consumes it. Each rule has a test that fails without it.

use super::*;
use crate::config::Config;
use crate::executor_trust::{
    job_evidence_refusals, merge_blockers_at, read_policy, set_bindings, trust_executor,
    JOB_EVIDENCE_REFUSED,
};
use crate::node::Signer;
use crate::plan::results::{
    write_step_result, ResultKey, StepResultFile, RESULT_FORMAT_VERSION, WORKFLOW_NAME,
};
use crate::plan::test_support::scratch_name;
use crate::types::StepConclusion;
use crate::Database;
use forge_flowd_protocol::job_evidence::{CacheReuse, JobAttemptEvidence, JobEvidence, JobOutcome};
use forge_flowd_protocol::receipt_canon::vectors::fixed_payload;
use forge_flowd_protocol::{
    AttemptStepStatus, ExecutionReceipt, ReceiptStepResult, TrustedExecutor,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::collections::BTreeMap;

const NOW: u64 = 1_000;
const SHA: &str = "c0ffee0000000000000000000000000000000001";
const MANIFEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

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

fn trusted(k: &Keys) -> TrustedExecutor {
    TrustedExecutor {
        key_id: k.id.clone(),
        public_key: hex(k.pair.public_key().as_ref()),
        allowed_profiles: Vec::new(),
    }
}

fn policy(k: &Keys) -> TrustPolicy {
    TrustPolicy {
        project_id: "ctl".to_string(),
        generation: 1,
        executors: vec![trusted(k)],
        ..TrustPolicy::default()
    }
}

/// A real signed receipt naming exactly `step`.
fn receipt(k: &Keys, step: &str, finished_at: u64) -> ExecutionReceipt {
    let mut payload = fixed_payload();
    payload.key_id = k.id.clone();
    payload.source_oid = SHA.to_string();
    payload.manifest_digest = MANIFEST.to_string();
    payload.finished_at = finished_at;
    payload.required_step_results = vec![ReceiptStepResult {
        step_id: step.to_string(),
        status: AttemptStepStatus::Succeeded,
        exit_code: Some(0),
        started_at: finished_at - 10,
        finished_at,
    }];
    let sig = k.pair.sign(&payload.signed_message().unwrap());
    ExecutionReceipt {
        payload,
        signature: hex(sig.as_ref()),
        manifest: None,
    }
}

fn spec(job: &str, required: bool, needs: &[&str], outputs: &[&str]) -> EvidenceJobSpec {
    EvidenceJobSpec {
        job: job.to_string(),
        required,
        needs: needs.iter().map(|s| s.to_string()).collect(),
        outputs: outputs.iter().map(|s| s.to_string()).collect(),
    }
}

fn attempt(k: &Keys, graph: &str, job: &str, n: u32, outputs: &[&str]) -> JobAttemptEvidence {
    JobAttemptEvidence {
        attempt: n,
        outcome: JobOutcome::Succeeded,
        complete: true,
        producer_digests: outputs
            .iter()
            .map(|o| (o.to_string(), DIGEST.to_string()))
            .collect(),
        receipt: Some(receipt(k, &evidence_step_id(graph, job, n), 950)),
    }
}

fn entry(job: &str, attempts: Vec<JobAttemptEvidence>, selected: u32) -> JobEvidenceEntry {
    JobEvidenceEntry {
        job: job.to_string(),
        outcome: JobOutcome::Succeeded,
        attempts,
        selected_attempt: Some(selected),
        reused: None,
    }
}

/// The graph digest of the fixed graph below.
fn graph_digest(graph: &[EvidenceJobSpec]) -> String {
    JobEvidence {
        schema: JOB_EVIDENCE_SCHEMA.to_string(),
        graph_digest: String::new(),
        execution_id: "run-1".to_string(),
        source_oid: SHA.to_string(),
        workflow_hash: "wf".to_string(),
        manifest_digest: MANIFEST.to_string(),
        graph: graph.to_vec(),
        jobs: Vec::new(),
    }
    .compute_digest()
    .unwrap()
}

fn graph() -> Vec<EvidenceJobSpec> {
    vec![
        spec("build", true, &[], &["bin"]),
        spec("test", true, &["build"], &[]),
        spec("lint", false, &[], &[]),
    ]
}

/// A complete, valid evidence record for the graph above.
fn good(k: &Keys) -> JobEvidence {
    let g = graph();
    let d = graph_digest(&g);
    JobEvidence {
        schema: JOB_EVIDENCE_SCHEMA.to_string(),
        graph_digest: d.clone(),
        execution_id: "run-1".to_string(),
        source_oid: SHA.to_string(),
        workflow_hash: "wf".to_string(),
        manifest_digest: MANIFEST.to_string(),
        graph: g,
        jobs: vec![
            entry("build", vec![attempt(k, &d, "build", 1, &["bin"])], 1),
            entry("test", vec![attempt(k, &d, "test", 1, &[])], 1),
        ],
    }
}

fn check(p: &TrustPolicy, ev: &JobEvidence) -> Result<(), String> {
    verify_job_evidence(p, ev, SHA, NOW)
}

/// The refusal must name the schema and the failing job.
fn assert_refused(r: Result<(), String>, job: &str, why: &str) {
    let e = r.expect_err("evidence must be refused");
    assert!(e.contains(JOB_EVIDENCE_SCHEMA), "names the schema: {e}");
    assert!(e.contains(&format!("job '{job}'")), "names job {job}: {e}");
    assert!(e.contains(why), "mentions {why}: {e}");
}

#[test]
fn complete_evidence_passes() {
    let k = keys("rk-a");
    check(&policy(&k), &good(&k)).unwrap();
}

#[test]
fn unknown_schema_version_is_refused_by_name() {
    let k = keys("rk-a");
    let mut ev = good(&k);
    ev.schema = "forge.job-evidence.v9".to_string();
    let e = check(&policy(&k), &ev).unwrap_err();
    assert!(e.contains("forge.job-evidence.v9"), "{e}");
}

#[test]
fn stale_receipt_is_rejected() {
    let k = keys("rk-a");
    let mut p = policy(&k);
    p.freshness_window_secs = 30;
    // Receipts finished at 950, now 1000: 50s old, window 30s.
    assert_refused(check(&p, &good(&k)), "build", "stale");
    // A wide window accepts the very same evidence.
    p.freshness_window_secs = 600;
    check(&p, &good(&k)).unwrap();
}

#[test]
fn job_substitution_is_rejected() {
    let k = keys("rk-a");
    let p = policy(&k);
    let d = graph_digest(&graph());
    // The receipt signed for `build` presented as the `test` job.
    let mut ev = good(&k);
    ev.jobs[1].attempts[0].receipt = Some(receipt(&k, &evidence_step_id(&d, "build", 1), 950));
    assert_refused(check(&p, &ev), "test", "receipt refused");
    // A receipt for another attempt number of the same job.
    let mut ev = good(&k);
    ev.jobs[1].attempts[0].receipt = Some(receipt(&k, &evidence_step_id(&d, "test", 2), 950));
    assert_refused(check(&p, &ev), "test", "receipt refused");
    // Evidence for a job the graph does not have.
    let mut ev = good(&k);
    ev.jobs
        .push(entry("evil", vec![attempt(&k, &d, "evil", 1, &[])], 1));
    assert_refused(check(&p, &ev), "evil", "not a job of the graph");
    // A required job with no evidence at all.
    let mut ev = good(&k);
    ev.jobs.remove(1);
    assert_refused(check(&p, &ev), "test", "no evidence");
}

#[test]
fn mixed_execution_receipts_fail() {
    let k = keys("rk-a");
    let p = policy(&k);
    // `test` carries a genuine receipt, but from another graph execution.
    let other = graph_digest(&[
        spec("build", true, &[], &["bin"]),
        spec("x", true, &[], &[]),
    ]);
    let mut ev = good(&k);
    ev.jobs[1].attempts[0].receipt = Some(receipt(&k, &evidence_step_id(&other, "test", 1), 950));
    assert_refused(check(&p, &ev), "test", "receipt refused");
    // Re-labelling the graph digest breaks the digest binding itself.
    let mut ev = good(&k);
    ev.graph_digest = other;
    let e = check(&p, &ev).unwrap_err();
    assert!(
        e.contains(JOB_EVIDENCE_SCHEMA) && e.contains("graph digest"),
        "{e}"
    );
    // Dropping a required job from the graph also changes the digest.
    let mut ev = good(&k);
    ev.graph.remove(1);
    ev.jobs.remove(1);
    assert!(check(&p, &ev).unwrap_err().contains("graph digest"));
    // A different manifest than the evidence names.
    let mut ev = good(&k);
    ev.jobs[0].attempts[0]
        .receipt
        .as_mut()
        .unwrap()
        .payload
        .manifest_digest = DIGEST.to_string();
    assert!(check(&p, &ev).is_err());
    // Evidence for another commit.
    assert!(verify_job_evidence(&p, &good(&k), "other", NOW).is_err());
}

#[test]
fn pinned_manifest_must_match_the_evidence_manifest() {
    let k = keys("rk-a");
    let mut p = policy(&k);
    p.pinned_manifest_digest = DIGEST.to_string();
    let e = check(&p, &good(&k)).unwrap_err();
    assert!(
        e.contains(JOB_EVIDENCE_SCHEMA) && e.contains("pinned"),
        "{e}"
    );
    p.pinned_manifest_digest = MANIFEST.to_string();
    check(&p, &good(&k)).unwrap();
}

#[test]
fn required_skipped_job_fails_unless_policy_permits() {
    let k = keys("rk-a");
    let mut p = policy(&k);
    let mut ev = good(&k);
    ev.jobs[1] = JobEvidenceEntry {
        job: "test".to_string(),
        outcome: JobOutcome::Skipped,
        attempts: Vec::new(),
        selected_attempt: None,
        reused: None,
    };
    assert_refused(check(&p, &ev), "test", "skipped");
    p.job_evidence.allow_skipped = vec!["test".to_string()];
    check(&p, &ev).unwrap();
    // An optional job may be skipped, failed or cancelled freely.
    let mut ev = good(&k);
    for o in [
        JobOutcome::Skipped,
        JobOutcome::Failed,
        JobOutcome::Cancelled,
    ] {
        ev.jobs.retain(|e| e.job != "lint");
        ev.jobs.push(JobEvidenceEntry {
            job: "lint".to_string(),
            outcome: o,
            attempts: Vec::new(),
            selected_attempt: None,
            reused: None,
        });
        check(&policy(&k), &ev).unwrap();
    }
    // A required failure is never excused by the skip allowance.
    let mut ev = good(&k);
    ev.jobs[0].outcome = JobOutcome::Failed;
    assert_refused(check(&p, &ev), "build", "Failed");
}

#[test]
fn cache_reuse_needs_a_validated_policy() {
    let k = keys("rk-a");
    let mut p = policy(&k);
    let prior = graph_digest(&[
        spec("build", true, &[], &["bin"]),
        spec("old", true, &[], &[]),
    ]);
    let mut ev = good(&k);
    // `build` reuses a success signed under the prior execution.
    ev.jobs[0] = entry("build", vec![attempt(&k, &prior, "build", 1, &["bin"])], 1);
    ev.jobs[0].reused = Some(CacheReuse {
        from_graph_digest: prior.clone(),
    });
    assert_refused(check(&p, &ev), "build", "validated cache policy");
    // Enabled but with no age bound is not a validated policy.
    p.job_evidence.allow_cache_reuse = true;
    assert_refused(check(&p, &ev), "build", "validated cache policy");
    p.job_evidence.cache_max_age_secs = 600;
    check(&p, &ev).unwrap();
    // Too old for the cache policy.
    p.job_evidence.cache_max_age_secs = 10;
    assert_refused(check(&p, &ev), "build", "older than the cache policy");
    // Reuse cannot launder a receipt from yet another execution.
    p.job_evidence.cache_max_age_secs = 600;
    ev.jobs[0].reused = Some(CacheReuse {
        from_graph_digest: graph_digest(&[spec("zzz", true, &[], &[])]),
    });
    assert_refused(check(&p, &ev), "build", "receipt refused");
    // Without the reuse claim the prior-execution receipt is a mixed one.
    ev.jobs[0].reused = None;
    assert_refused(check(&p, &ev), "build", "receipt refused");
}

#[test]
fn one_selected_attempt_with_producer_digests() {
    let k = keys("rk-a");
    let p = policy(&k);
    let d = graph_digest(&graph());
    // A failed first attempt and a successful second one: the second is
    // the selected attempt.
    let mut ev = good(&k);
    let mut first = attempt(&k, &d, "build", 1, &[]);
    first.outcome = JobOutcome::Failed;
    first.receipt = None;
    ev.jobs[0] = entry(
        "build",
        vec![first, attempt(&k, &d, "build", 2, &["bin"])],
        2,
    );
    check(&p, &ev).unwrap();
    // Selecting the failed attempt is refused.
    ev.jobs[0].selected_attempt = Some(1);
    assert_refused(check(&p, &ev), "build", "not a successful complete attempt");
    // No selection at all.
    ev.jobs[0].selected_attempt = None;
    assert_refused(check(&p, &ev), "build", "no attempt is selected");
    // A selection that names no recorded attempt.
    ev.jobs[0].selected_attempt = Some(7);
    assert_refused(check(&p, &ev), "build", "not recorded");
    // An incomplete attempt cannot be selected even if it says succeeded.
    let mut ev = good(&k);
    ev.jobs[0].attempts[0].complete = false;
    assert_refused(check(&p, &ev), "build", "not a successful complete attempt");
    // The same attempt number twice is ambiguous.
    let mut ev = good(&k);
    let dup = ev.jobs[0].attempts[0].clone();
    ev.jobs[0].attempts.push(dup);
    assert_refused(check(&p, &ev), "build", "twice");
    // Producer digests are required for every declared output and valid.
    let mut ev = good(&k);
    ev.jobs[0].attempts[0].producer_digests.clear();
    assert_refused(check(&p, &ev), "build", "producer digests");
    let mut ev = good(&k);
    ev.jobs[0].attempts[0]
        .producer_digests
        .insert("bin".to_string(), "md5:abc".to_string());
    assert_refused(check(&p, &ev), "build", "not sha256");
    // A selected attempt without a receipt.
    let mut ev = good(&k);
    ev.jobs[0].attempts[0].receipt = None;
    assert_refused(check(&p, &ev), "build", "no receipt");
}

fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(scratch_name(&format!("forgectl-jeg-{name}")));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("proj.plan");
    Database::new().save(&store).unwrap();
    (root, store)
}

fn result_key(cfg: &Config) -> ResultKey {
    ResultKey {
        sha: SHA.to_string(),
        workflow: WORKFLOW_NAME.to_string(),
        workflow_hash: cfg.ci_cost_workflow_hash(),
        image: cfg.effective_ci_image().to_string(),
    }
}

fn put(store: &std::path::Path, cfg: &Config, ev: Option<JobEvidence>) {
    write_step_result(
        store,
        &StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: SHA.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: cfg.ci_cost_workflow_hash(),
            image: cfg.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: StepConclusion::Success,
            tests_collected: 0,
            tests_executed: 0,
            tests_skipped: 0,
            recorded_at: 1,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: ev,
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

#[test]
fn merge_gate_applies_evidence_rules_only_with_a_policy_and_evidence() {
    let (root, store) = scratch("gate");
    let cfg = Config::default();
    let key = result_key(&cfg);
    let steps = vec!["ci".to_string()];
    let k = keys("rk-a");
    let blockers = |s: &std::path::Path| merge_blockers_at(s, &key, &steps, NOW);

    // No policy: evidence (even broken) changes nothing.
    let mut broken = good(&k);
    broken.jobs.clear();
    put(&store, &cfg, Some(broken.clone()));
    assert!(blockers(&store).is_empty());

    trust_executor(&store, "ctl", trusted(&k), &Signer::default()).unwrap();
    // A policy and no evidence: the pre-existing single receipt rule.
    put(&store, &cfg, None);
    assert_eq!(blockers(&store), vec!["executor-receipt-missing"]);
    // Valid evidence satisfies the gate with no whole-attempt receipt.
    put(&store, &cfg, Some(good(&k)));
    assert!(blockers(&store).is_empty());
    // Broken evidence is refused by name, with the schema and job in the text.
    put(&store, &cfg, Some(broken));
    assert_eq!(blockers(&store), vec![JOB_EVIDENCE_REFUSED]);
    let text = job_evidence_refusals(&store, &key, &steps, NOW);
    assert_eq!(text.len(), 1);
    assert!(text[0].contains(JOB_EVIDENCE_SCHEMA) && text[0].contains("job 'build'"));
    // A stale receipt under a freshness window is refused through the gate.
    put(&store, &cfg, Some(good(&k)));
    set_bindings(&store, "", "", 30, &Signer::default()).unwrap();
    assert_eq!(blockers(&store), vec![JOB_EVIDENCE_REFUSED]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn job_evidence_rules_round_trip_and_stay_out_of_old_files() {
    let (root, store) = scratch("policy");
    let k = keys("rk-a");
    let s = Signer::default();
    trust_executor(&store, "ctl", trusted(&k), &s).unwrap();
    let text = std::fs::read_to_string(store.join("executor-trust/policy.yaml")).unwrap();
    assert!(
        !text.contains("job_evidence"),
        "default rules stay unwritten: {text}"
    );
    assert!(set_job_evidence_policy(
        &store,
        JobEvidencePolicy {
            allow_cache_reuse: true,
            ..JobEvidencePolicy::default()
        },
        &s
    )
    .is_err());
    let rules = JobEvidencePolicy {
        allow_cache_reuse: true,
        cache_max_age_secs: 60,
        allow_skipped: vec!["lint".to_string()],
    };
    set_job_evidence_policy(&store, rules.clone(), &s).unwrap();
    assert_eq!(read_policy(&store).unwrap().unwrap().job_evidence, rules);
    // A result with no evidence writes no evidence key.
    let cfg = Config::default();
    put(&store, &cfg, None);
    let dir = store.join(format!("ci/{SHA}/{}", result_key(&cfg).dir_name()));
    let file = std::fs::read_to_string(dir.join("ci.yaml")).unwrap();
    assert!(!file.contains("job_evidence"), "{file}");
    let _ = BTreeMap::<String, String>::new();
    let _ = std::fs::remove_dir_all(&root);
}
