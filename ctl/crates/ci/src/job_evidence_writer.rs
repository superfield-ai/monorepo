//! The result writer for a finished job workflow (`job-evidence-writer-and-policy-cli`).
//!
//! [`write_job_evidence_result`] is the one caller of
//! [`crate::job_evidence_producer::job_evidence_for_run`]. It writes a
//! `StepResultFile` for step `ci` at the key the merge gate reads, and only
//! when evidence is owed: the plan store has a readable trust policy that pins
//! no manifest and this node holds a receipt key. Otherwise it reads nothing
//! more, writes nothing and answers `Ok(false)`, so `ci-exec` behaves as it
//! did. An unreadable policy writes nothing (the gate fails closed on it).
//! Signing stays in the producer. Only step `ci` is written.

use crate::fan_out_host::{load_run_state, JobWorkflowRequest};
use crate::job_evidence_producer::{job_evidence_for_run, FinishedRun};
use forge_core::plan::results::{
    write_step_result, ResultKey, StepResultFile, RESULT_FORMAT_VERSION,
};
use forge_core::receipt_key::ReceiptKey;
use forge_core::StepConclusion;
use std::path::Path;

/// The step name the gate looks for.
pub const EVIDENCE_STEP: &str = "ci";

/// Write the evidence result for the finished run in `request.run_dir`.
/// `result_key` is the gate's key (`WORKFLOW_NAME`, `ci_cost_workflow_hash()`,
/// `effective_ci_image()`) with `sha` set to the run's commit. Returns whether
/// a file was written.
pub fn write_job_evidence_result(
    store: &Path,
    key: Option<&ReceiptKey>,
    result_key: &ResultKey,
    request: &JobWorkflowRequest<'_>,
    conclusion: StepConclusion,
    finished_at: u64,
) -> Result<bool, String> {
    // Nothing is owed without a readable policy and a key: stop before any
    // run state is read, so those runs behave exactly as before.
    if key.is_none()
        || forge_core::executor_trust::read_policy(store)
            .ok()
            .flatten()
            .is_none()
    {
        return Ok(false);
    }
    let (graph, state) = load_run_state(request)?;
    let execution_id = request
        .run_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("run")
        .to_string();
    let run = FinishedRun {
        sha: request.sha,
        workflow_hash: request.workflow_hash,
        execution_id: &execution_id,
        started_at: request.now,
        finished_at,
    };
    let Some(evidence) = job_evidence_for_run(store, key, &run, &graph, &state) else {
        return Ok(false);
    };
    write_step_result(
        store,
        &StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: result_key.sha.clone(),
            workflow: result_key.workflow.clone(),
            workflow_hash: result_key.workflow_hash.clone(),
            image: result_key.image.clone(),
            step: EVIDENCE_STEP.to_string(),
            conclusion,
            tests_collected: 0,
            tests_executed: 0,
            tests_skipped: 0,
            recorded_at: finished_at,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: Some(evidence),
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
    )?;
    Ok(true)
}

#[cfg(test)]
#[path = "job_evidence_writer_tests.rs"]
mod job_evidence_writer_tests;
