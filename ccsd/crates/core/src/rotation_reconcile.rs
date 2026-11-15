//! Reconciling an unknown rotation outcome with the provider (ADR 0007,
//! ADR 0002).
//!
//! A job that ended `outcome_unknown` after a stage, canary or retire effect
//! has a provider that may or may not have acted. An administrator orders the
//! reconcile ([`Runtime::rotation_reconcile`], wire type 112, `ccsd-ctl
//! rotation reconcile JOB`). Core journals an `inspect` intent for the unknown
//! effect's operation id and shows it to the job's provider broker as an
//! order. The broker asks the provider with the same
//! [`ProviderAdapter::inspect`] a mint uses (the operation id is the key) and
//! reports a secret-free answer. Core then moves the job to the state the
//! answer proves, in one journal record with its signed audit record:
//!
//! | unknown effect | provider answer | job state |
//! | --- | --- | --- |
//! | stage | found, bytes recovered | `staged`, candidate sealed in the vault |
//! | stage | found, no bytes | `failed`, candidate digest kept, broker retires it |
//! | stage | not found | `failed`, nothing to clean up |
//! | canary | found or not found | `staged`, a human runs the canary again |
//! | retire | found | `complete`, old version erased |
//! | retire | not found | `retiring`, a human retires again |
//! | any | the inspect failed, timed out or is unsupported | `outcome_unknown` |
//!
//! An inspect only reads at the provider, so it may be repeated. No answer
//! makes core or the broker repeat a stage, canary or retire: the human does,
//! with `rotation advance`. An inspect that is unanswered past its deadline
//! leaves the job `outcome_unknown` and the next reconcile asks again.

use super::*;

impl Runtime {
    /// Orders the inspect of the effect that left `job_id` `outcome_unknown`.
    /// Only an administrator under a `Rotate` rule. The intent is durable
    /// before this returns. An inspect already in flight is refused until its
    /// deadline passes, then it is settled unknown and asked again.
    pub fn rotation_reconcile(
        &self,
        actor_uid: u32,
        job_id: [u8; 16],
    ) -> Result<RotationJobView, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let now = g.now()?;
        let action = AuditAction::RotationStep;
        let Some(job) = g.rotations.get(&job_id).cloned() else {
            if !g.cfg.admins.contains(&actor_uid) {
                return g.refuse(actor_uid, action, job_id, Refusal::Unauthorized);
            }
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::UnknownJob));
        };
        let tier = g
            .vault
            .as_ref()
            .and_then(|v| v.latest_active(&job.path).map(|e| e.tier))
            .unwrap_or(1);
        let epoch = g.authorize_rotation(actor_uid, job_id, &job.path, tier)?;
        let mut job = job;
        if let Some((effect, op, step_deadline)) = job.pending {
            if effect != RotationStep::Inspect || now <= step_deadline {
                return g.refuse(actor_uid, action, job_id, rf(RotationFault::StepPending));
            }
            // The last inspect was never answered: settle it unknown first.
            let mut rec = g.reconcile_rec(job_id, &job, actor_uid, epoch, now);
            rec.operation_id = op;
            rec.state = RotationState::OutcomeUnknown as u8;
            job = g.commit_rotation(actor_uid, rec, Some(job))?;
        }
        let Some((_, op)) = job.unknown else {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::BadState));
        };
        if job.state != RotationState::OutcomeUnknown {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::BadState));
        }
        let mut rec = g.reconcile_rec(job_id, &job, actor_uid, epoch, now);
        rec.operation_id = op;
        rec.intent = RotationStep::Inspect as u8;
        rec.deadline = now + ROTATION_STEP_DEADLINE_SECS;
        let next = g.commit_rotation(actor_uid, rec, Some(job))?;
        Ok(next.view(job_id))
    }
}

impl Inner {
    fn reconcile_rec(
        &self,
        job_id: [u8; 16],
        job: &Job,
        actor_uid: u32,
        epoch: u64,
        now: u64,
    ) -> StepRec {
        StepRec {
            time: now,
            job_id,
            operation_id: [0; 16],
            identity: job.identity.clone(),
            path: job.path.clone(),
            actor_uid,
            intent: 0,
            state: job.state as u8,
            old_version: job.old_version,
            new_version: job.new_version,
            policy_epoch: epoch,
            deadline: job.deadline,
            provider_status: 0,
            lease: job.lease.unwrap_or([0; 16]),
            candidate: job.candidate,
            vault: None,
            overlap_secs: job.overlap_secs,
        }
    }
}

/// Broker-side stand-in for one reconcile: core orders the inspect, the
/// adapter answers, the broker reports. Never calls a stage, canary or
/// retire. A stage the provider created has its bytes recovered with
/// [`ProviderAdapter::candidate_secret`], and the job is `staged` only when
/// the adapter returns them.
pub fn reconcile_with_adapter(
    rt: &Runtime,
    adapter: &dyn ProviderAdapter,
    actor_uid: u32,
    broker_uid: u32,
    job_id: [u8; 16],
) -> Result<RotationJobView, Refusal> {
    rt.rotation_reconcile(actor_uid, job_id)?;
    let order = rt
        .rotation_orders(broker_uid)?
        .into_iter()
        .find(|o| o.step == RotationStep::Inspect && o.call.job_id == job_id)
        .ok_or(rf(RotationFault::UnexpectedReport))?;
    match inspect_report(adapter, &order) {
        InspectAnswer::Candidate { digest, secret } => {
            rt.rotation_report_candidate(broker_uid, job_id, digest, secret)
        }
        InspectAnswer::Report(r) => rt.rotation_report(broker_uid, job_id, r),
    }
}

/// What the broker reports for one inspect order.
pub enum InspectAnswer {
    /// A stage the provider created, with its recovered bytes (wire type 111).
    Candidate {
        digest: [u8; 32],
        secret: SecretBytes,
    },
    Report(RotationReport),
}

/// Asks the provider, with the adapter's own `inspect` keyed by the unknown
/// effect's operation id, and turns the answer into a secret-free report.
pub fn inspect_report(adapter: &dyn ProviderAdapter, order: &RotationOrder) -> InspectAnswer {
    use crate::provider::{InspectOutcome, InspectReport};
    let found = adapter.inspect(&order.call.operation_id);
    let digest = match found.report() {
        Some(InspectReport::Issued { handle_digest, .. }) => handle_digest,
        Some(InspectReport::NotIssued) => {
            return InspectAnswer::Report(RotationReport::InspectNotFound)
        }
        Some(InspectReport::Unknown) | None => {
            return InspectAnswer::Report(RotationReport::InspectUnknown)
        }
    };
    if order.inspect_of != Some(RotationStep::Stage) {
        return InspectAnswer::Report(RotationReport::InspectFound { candidate: [0; 32] });
    }
    if let InspectOutcome::Issued { handle, .. } = &found {
        if let Some(secret) = adapter.candidate_secret(&order.call, handle) {
            if !secret.is_empty() {
                return InspectAnswer::Candidate { digest, secret };
            }
        }
    }
    InspectAnswer::Report(RotationReport::InspectFound { candidate: digest })
}
