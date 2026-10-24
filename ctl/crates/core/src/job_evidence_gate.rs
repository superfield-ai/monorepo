//! The gate's rules for job DAG evidence (`dag-evidence-policy`).
//!
//! Applies only when a CI result carries a [`JobEvidence`] record and the
//! project has an executor trust policy. A project with no policy, and every
//! result without evidence, is judged exactly as before by
//! [`crate::executor_trust`].
//!
//! Every refusal names the schema and the failing job. Per-job receipts are
//! checked by [`crate::executor_trust::verify`] (signature, trusted key,
//! revocation, commit, manifest pin, freshness), against the step id
//! [`evidence_step_id`], so the receipt's own signed bytes bind it to one job,
//! one attempt and one graph execution.

use std::collections::BTreeSet;

use forge_flow_model::jobs::is_valid_digest;
use forge_flowd_protocol::job_evidence::{
    evidence_step_id, EvidenceJobSpec, JobEvidence, JobEvidenceEntry, JobOutcome,
    JOB_EVIDENCE_SCHEMA,
};
use serde::{Deserialize, Serialize};

use crate::executor_trust::TrustPolicy;

/// The policy's job evidence rules. All optional, all off by default.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobEvidencePolicy {
    /// A job success from an earlier graph execution may be reused. Needs a
    /// non-zero `cache_max_age_secs` to count as a validated policy.
    #[serde(default)]
    pub allow_cache_reuse: bool,
    /// A reused receipt older than this many seconds is refused.
    #[serde(default)]
    pub cache_max_age_secs: u64,
    /// Job ids whose required skip does not fail the gate.
    #[serde(default)]
    pub allow_skipped: Vec<String>,
}

impl JobEvidencePolicy {
    pub fn is_default(&self) -> bool {
        *self == JobEvidencePolicy::default()
    }
}

/// Set the job evidence rules in the trust policy. Raises the generation.
pub fn set_job_evidence_policy(
    store: &std::path::Path,
    rules: JobEvidencePolicy,
    signer: &crate::node::Signer,
) -> Result<TrustPolicy, String> {
    if crate::executor_trust::read_policy(store)?.is_none() {
        return Err("no executor trust policy is configured".to_string());
    }
    if rules.allow_cache_reuse && rules.cache_max_age_secs == 0 {
        return Err("cache reuse needs a non-zero cache_max_age_secs".to_string());
    }
    crate::executor_trust::update_policy(
        store,
        "",
        signer,
        "executor-trust: set job evidence rules",
        |p| {
            p.job_evidence = rules;
            Ok(())
        },
    )
}

fn refuse<T>(job: Option<&str>, why: impl std::fmt::Display) -> Result<T, String> {
    match job {
        Some(j) => Err(format!(
            "job evidence {JOB_EVIDENCE_SCHEMA}: job '{j}': {why}"
        )),
        None => Err(format!("job evidence {JOB_EVIDENCE_SCHEMA}: {why}")),
    }
}

/// Verify `evidence` against `policy` for the candidate commit `source_oid`.
pub fn verify_job_evidence(
    policy: &TrustPolicy,
    evidence: &JobEvidence,
    source_oid: &str,
    now: u64,
) -> Result<(), String> {
    if evidence.schema != JOB_EVIDENCE_SCHEMA {
        return Err(format!(
            "job evidence schema '{}' is not supported (this gate verifies {JOB_EVIDENCE_SCHEMA})",
            evidence.schema
        ));
    }
    if evidence.source_oid != source_oid {
        return refuse(None, "evidence is bound to a different commit");
    }
    let computed = evidence.compute_digest()?;
    if computed != evidence.graph_digest {
        return refuse(
            None,
            format!(
                "graph digest {} does not match its graph (computed {computed})",
                evidence.graph_digest
            ),
        );
    }
    if let Some(pinned) = policy.pinned_manifest() {
        if evidence.manifest_digest != pinned {
            return refuse(None, "manifest digest is not the pinned manifest");
        }
    }
    let mut specs = BTreeSet::new();
    for s in &evidence.graph {
        if !specs.insert(s.job.as_str()) {
            return refuse(Some(&s.job), "listed twice in the graph");
        }
    }
    let mut seen = BTreeSet::new();
    for e in &evidence.jobs {
        if !specs.contains(e.job.as_str()) {
            return refuse(Some(&e.job), "is not a job of the graph (substituted job)");
        }
        if !seen.insert(e.job.as_str()) {
            return refuse(Some(&e.job), "has more than one evidence entry");
        }
    }
    for spec in &evidence.graph {
        let entry = evidence.jobs.iter().find(|e| e.job == spec.job);
        let Some(entry) = entry else {
            if spec.required {
                return refuse(Some(&spec.job), "required job has no evidence");
            }
            continue;
        };
        verify_entry(policy, evidence, spec, entry, source_oid, now)?;
    }
    Ok(())
}

fn verify_entry(
    policy: &TrustPolicy,
    evidence: &JobEvidence,
    spec: &EvidenceJobSpec,
    entry: &JobEvidenceEntry,
    source_oid: &str,
    now: u64,
) -> Result<(), String> {
    let job = Some(spec.job.as_str());
    match entry.outcome {
        JobOutcome::Skipped => {
            if spec.required && !policy.job_evidence.allow_skipped.contains(&spec.job) {
                return refuse(
                    job,
                    "required job was skipped and the policy does not permit it",
                );
            }
            return Ok(());
        }
        JobOutcome::Failed | JobOutcome::Cancelled => {
            if spec.required {
                return refuse(job, format!("required job ended {:?}", entry.outcome));
            }
            return Ok(());
        }
        JobOutcome::Succeeded => {}
    }
    let mut numbers = BTreeSet::new();
    for a in &entry.attempts {
        if !numbers.insert(a.attempt) {
            return refuse(job, format!("attempt {} is recorded twice", a.attempt));
        }
    }
    let Some(n) = entry.selected_attempt else {
        return refuse(job, "no attempt is selected");
    };
    let Some(attempt) = entry.attempts.iter().find(|a| a.attempt == n) else {
        return refuse(job, format!("selected attempt {n} is not recorded"));
    };
    if attempt.outcome != JobOutcome::Succeeded || !attempt.complete {
        return refuse(
            job,
            format!("selected attempt {n} is not a successful complete attempt"),
        );
    }
    let outputs: BTreeSet<&str> = spec.outputs.iter().map(String::as_str).collect();
    let recorded: BTreeSet<&str> = attempt
        .producer_digests
        .keys()
        .map(String::as_str)
        .collect();
    if outputs != recorded {
        return refuse(
            job,
            format!("producer digests name {recorded:?}, the job declares {outputs:?}"),
        );
    }
    if let Some((name, _)) = attempt
        .producer_digests
        .iter()
        .find(|(_, d)| !is_valid_digest(d))
    {
        return refuse(job, format!("producer digest of '{name}' is not sha256"));
    }
    let Some(receipt) = &attempt.receipt else {
        return refuse(job, format!("selected attempt {n} has no receipt"));
    };
    let signed_under = match &entry.reused {
        None => evidence.graph_digest.as_str(),
        Some(reuse) => {
            let rules = &policy.job_evidence;
            if !rules.allow_cache_reuse || rules.cache_max_age_secs == 0 {
                return refuse(
                    job,
                    "reuse of a prior success requires an explicit validated cache policy",
                );
            }
            if reuse.from_graph_digest == evidence.graph_digest {
                return refuse(job, "reused success names this same graph execution");
            }
            if receipt
                .payload
                .finished_at
                .saturating_add(rules.cache_max_age_secs)
                < now
            {
                return refuse(job, "reused receipt is older than the cache policy allows");
            }
            reuse.from_graph_digest.as_str()
        }
    };
    let step = evidence_step_id(signed_under, &spec.job, n);
    crate::executor_trust::verify(policy, receipt, source_oid, &step, now)
        .or_else(|why| refuse(job, format!("receipt refused: {why}")))?;
    if receipt.payload.manifest_digest != evidence.manifest_digest {
        return refuse(
            job,
            "receipt carries a different manifest than the evidence",
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "job_evidence_gate_tests.rs"]
mod job_evidence_gate_tests;
