//! Where a job workflow run gets its job evidence (`dag-evidence-policy`).
//!
//! [`job_evidence_for_run`] answers `None`, so nothing new is written, unless
//! the plan store has an executor trust policy that pins no manifest and this
//! node holds a receipt key. It folds the scheduler's persisted
//! [`JobRunState`] into one [`JobEvidence`]: one selected attempt per job,
//! the producer digests the driver recorded, and a receipt for every
//! succeeded job signed through `forge_core::receipt_key::sign_ci_manifest`
//! (the one signing path) over one shared manifest that lists every receipt
//! step. Nothing here verifies: verification stays at the merge gate
//! (`forge_core::job_evidence_gate`).
//!
//! A policy that pins a manifest digest is refused here (`None`): the pinned
//! manifest is built from trunk and does not list job steps, so a receipt for
//! a job step cannot honestly be signed under it yet.

use forge_core::executor_trust;
use forge_flow::{JobGraph, JobRunState, JobState};
use forge_core::receipt_key::{sign_ci_manifest, CiStepClaim, ReceiptKey};
use forge_flowd_protocol::job_evidence::{
    evidence_step_id, EvidenceJobSpec, JobAttemptEvidence, JobEvidence, JobEvidenceEntry,
    JobOutcome, JOB_EVIDENCE_SCHEMA,
};
use forge_flowd_protocol::{ExecutionManifest, ManifestStep};
use std::path::Path;

/// What the producer needs to know about the finished run.
pub struct FinishedRun<'a> {
    pub sha: &'a str,
    pub workflow_hash: &'a str,
    /// Names this one execution of the graph (the run directory's identity).
    pub execution_id: &'a str,
    pub started_at: u64,
    pub finished_at: u64,
}

fn outcome_of(state: &JobState) -> JobOutcome {
    match state {
        JobState::Succeeded => JobOutcome::Succeeded,
        JobState::Failed { .. } => JobOutcome::Failed,
        JobState::Cancelled => JobOutcome::Cancelled,
        JobState::Pending | JobState::Admitted { .. } | JobState::Blocked { .. } => {
            JobOutcome::Skipped
        }
    }
}

/// The job evidence for a finished run, or `None` when none is owed or possible.
pub fn job_evidence_for_run(
    store: &Path,
    key: Option<&ReceiptKey>,
    run: &FinishedRun<'_>,
    graph: &JobGraph,
    state: &JobRunState,
) -> Option<JobEvidence> {
    let policy = executor_trust::read_policy(store).ok().flatten()?;
    if policy.pinned_manifest().is_some() {
        return None;
    }
    let key = key?;
    let profile = policy
        .executors
        .iter()
        .find(|e| e.key_id == key.key_id())
        .and_then(|e| e.allowed_profiles.first().cloned())
        .unwrap_or_else(|| "local".to_string());
    let specs: Vec<EvidenceJobSpec> = graph
        .jobs
        .iter()
        .map(|j| EvidenceJobSpec {
            job: j.id.clone(),
            required: j.required,
            needs: j.needs.clone(),
            outputs: j.outputs.clone(),
        })
        .collect();
    let mut evidence = JobEvidence {
        schema: JOB_EVIDENCE_SCHEMA.to_string(),
        graph_digest: String::new(),
        execution_id: run.execution_id.to_string(),
        source_oid: run.sha.to_string(),
        workflow_hash: run.workflow_hash.to_string(),
        manifest_digest: String::new(),
        graph: specs,
        jobs: Vec::new(),
    };
    evidence.graph_digest = evidence.compute_digest().ok()?;
    // The succeeded jobs and the one attempt selected for each.
    let succeeded: Vec<(&str, u32)> = graph
        .jobs
        .iter()
        .filter(|j| state.states.get(&j.id).map(outcome_of) == Some(JobOutcome::Succeeded))
        .map(|j| {
            (
                j.id.as_str(),
                state.attempts.get(&j.id).copied().unwrap_or(1),
            )
        })
        .collect();
    let step_ids: Vec<String> = succeeded
        .iter()
        .map(|(job, n)| evidence_step_id(&evidence.graph_digest, job, *n))
        .collect();
    let manifest = ExecutionManifest {
        project_id: policy.project_id.clone(),
        source_oid: run.sha.to_string(),
        workflow: format!("job-evidence/{}", evidence.graph_digest),
        required_step_ids: step_ids.clone(),
        steps: step_ids
            .iter()
            .map(|id| ManifestStep {
                id: id.clone(),
                command: String::new(),
                timeout_seconds: None,
            })
            .collect(),
        execution_profile: profile.clone(),
        policy_version: policy.policy_version.clone(),
        ..ExecutionManifest::default()
    };
    evidence.manifest_digest = manifest.digest().ok()?;
    for j in &graph.jobs {
        let st = state.states.get(&j.id)?;
        let outcome = outcome_of(st);
        let mut entry = JobEvidenceEntry {
            job: j.id.clone(),
            outcome,
            attempts: Vec::new(),
            selected_attempt: None,
            reused: None,
        };
        if outcome == JobOutcome::Succeeded {
            let n = state.attempts.get(&j.id).copied().unwrap_or(1);
            let step = evidence_step_id(&evidence.graph_digest, &j.id, n);
            let claim = CiStepClaim {
                project_id: &policy.project_id,
                source_oid: run.sha,
                step_id: &step,
                execution_profile: &profile,
                policy_version: &policy.policy_version,
                started_at: run.started_at,
                finished_at: run.finished_at,
            };
            let receipt =
                sign_ci_manifest(key, manifest.clone(), &claim, true, true, run.finished_at)
                    .ok()?;
            entry.attempts.push(JobAttemptEvidence {
                attempt: n,
                outcome,
                complete: true,
                producer_digests: state.artifacts.get(&j.id).cloned().unwrap_or_default(),
                receipt: Some(receipt),
            });
            entry.selected_attempt = Some(n);
        }
        evidence.jobs.push(entry);
    }
    Some(evidence)
}

#[cfg(test)]
#[path = "job_evidence_producer_tests.rs"]
mod job_evidence_producer_tests;
