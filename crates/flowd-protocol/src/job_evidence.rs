//! Evidence for a job DAG run (`dag-evidence-policy`).
//!
//! A protected gate used to accept only one whole sequential receipt. A job
//! workflow runs many jobs, so its result may carry a [`JobEvidence`] record
//! instead: one explicit schema version ([`JOB_EVIDENCE_SCHEMA`]) that binds
//! every job's receipt to one graph execution digest and one manifest.
//!
//! Nothing here changes the signed receipt payload. The binding rides in a
//! field the receipt already signs: each job receipt names the step
//! [`evidence_step_id`], which contains the graph execution digest, the job
//! id and the attempt number. A receipt moved to another job, another attempt
//! or another graph execution therefore fails the existing step check.
//!
//! The graph digest is computed with the receipt canonicalizer ([`crate::jcs`]),
//! the only canonicalization this protocol has. This module is data and
//! digests only. Policy (trusted keys, freshness, cache and skip rules) is
//! applied where the gate consumes it, in `forge_core::job_evidence_gate`.

use crate::jcs;
use crate::ExecutionReceipt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The one evidence schema version this build verifies.
pub const JOB_EVIDENCE_SCHEMA: &str = "forge.job-evidence.v1";

/// How a job ended, as the evidence records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    Succeeded,
    Failed,
    Cancelled,
    /// Never ran: blocked by a failed need, or not scheduled.
    Skipped,
}

/// One job of the graph, as bound into the graph digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceJobSpec {
    pub job: String,
    pub required: bool,
    #[serde(default)]
    pub needs: Vec<String>,
    /// Declared output names.
    #[serde(default)]
    pub outputs: Vec<String>,
}

/// One attempt at one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAttemptEvidence {
    pub attempt: u32,
    pub outcome: JobOutcome,
    /// The attempt ran to the end and its cleanup was confirmed.
    pub complete: bool,
    /// Declared output name to the `sha256:` digest the producer recorded.
    #[serde(default)]
    pub producer_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub receipt: Option<ExecutionReceipt>,
}

/// A job's success reused from an earlier execution of the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheReuse {
    /// The graph execution digest the reused receipt was signed under.
    pub from_graph_digest: String,
}

/// Everything recorded for one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEvidenceEntry {
    pub job: String,
    pub outcome: JobOutcome,
    #[serde(default)]
    pub attempts: Vec<JobAttemptEvidence>,
    /// The one attempt the evidence selects. Required for a succeeded job.
    #[serde(default)]
    pub selected_attempt: Option<u32>,
    /// Set only when the selected success was not produced by this execution.
    #[serde(default)]
    pub reused: Option<CacheReuse>,
}

/// The explicit job evidence record carried by a job-workflow result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEvidence {
    /// [`JOB_EVIDENCE_SCHEMA`].
    pub schema: String,
    /// [`JobEvidence::compute_digest`] of the fields below.
    pub graph_digest: String,
    pub execution_id: String,
    pub source_oid: String,
    pub workflow_hash: String,
    /// The approved manifest every job receipt must carry.
    pub manifest_digest: String,
    pub graph: Vec<EvidenceJobSpec>,
    pub jobs: Vec<JobEvidenceEntry>,
}

impl JobEvidence {
    /// The graph execution digest these fields imply: the canonical bytes of
    /// the schema, execution id, commit, workflow hash and graph, hashed with
    /// [`jcs::digest`]. Job outcomes are not part of it, so the digest names
    /// the execution, not how it went. The manifest digest is left out on
    /// purpose: the manifest lists the receipt step ids, which contain this
    /// digest. Receipts bind the manifest (their signed `manifest_digest` must
    /// equal [`JobEvidence::manifest_digest`] and the pinned manifest).
    pub fn compute_digest(&self) -> Result<String, String> {
        graph_execution_digest(
            &self.schema,
            &self.execution_id,
            &self.source_oid,
            &self.workflow_hash,
            &self.graph,
        )
    }
}

/// See [`JobEvidence::compute_digest`].
pub fn graph_execution_digest(
    schema: &str,
    execution_id: &str,
    source_oid: &str,
    workflow_hash: &str,
    graph: &[EvidenceJobSpec],
) -> Result<String, String> {
    let value = serde_json::json!({
        "schema": schema,
        "execution_id": execution_id,
        "source_oid": source_oid,
        "workflow_hash": workflow_hash,
        "graph": graph,
    });
    let canonical = jcs::canonicalize_restricted(&value).map_err(|e| e.to_string())?;
    Ok(jcs::digest(&canonical))
}

/// The step id a job receipt must sign for `job` attempt `attempt` of the
/// graph execution `graph_digest`.
pub fn evidence_step_id(graph_digest: &str, job: &str, attempt: u32) -> String {
    format!("job-evidence/{graph_digest}/{job}#{attempt}")
}
