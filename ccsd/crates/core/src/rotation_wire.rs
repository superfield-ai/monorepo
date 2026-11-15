//! Rotation wire mapping (ADR 0007): the conversions between the typed
//! rotation job library and the `ccsd-protocol` rotation messages (types 102
//! to 111), and the daemon's one dispatch of them.
//!
//! Core decides every caller from the connection's kernel peer UID, which the
//! daemon passes as `uid`. No body names a caller. An administrator under a
//! typed `Rotate` rule starts, advances or aborts a job
//! ([`Runtime::rotation_start`] and the calls beside it). Only the job's
//! provider broker UID polls orders or reports ([`Runtime::rotation_orders`],
//! [`Runtime::rotation_report`]). Only type 111 carries a secret: the new
//! root's bytes in a redacted `SecretBytes`, from the job's provider broker
//! ([`Runtime::rotation_report_candidate`]). No message carries a provider
//! handle. An unknown step or report kind is refused, never mapped to a
//! default.

use ccsd_protocol as p;
use ccsd_protocol::rotation_wire as w;

use crate::provider::RetireTarget;
use crate::provider_wire::revoke_from_wire;
use crate::runtime::{
    ProviderFault, Refusal, RotationAdvance, RotationJobView, RotationOrder, RotationReport,
    RotationState, RotationStep, Runtime, ScheduleView,
};

fn bad() -> Refusal {
    Refusal::Provider(ProviderFault::BadRequest)
}

pub fn job_to_wire(v: &RotationJobView) -> w::RotationJobWire {
    w::RotationJobWire {
        job_id: v.job_id,
        path: v.path.clone(),
        identity: v.identity.clone(),
        lease: v.lease,
        state: v.state as u8,
        old_version: v.old_version,
        new_version: v.new_version,
        activated: v.activated,
        rotated: v.rotated,
        candidate: v.candidate,
        provider_status: v.provider_status,
        cleanup_unconfirmed: v.cleanup_unconfirmed,
        in_flight: v.in_flight.map_or(0, |s| s as u8),
        failed_from: v.failed_from.map_or(0, |s: RotationState| s as u8),
        actor_uid: v.actor_uid,
        policy_epoch: v.policy_epoch,
        started: v.started,
        deadline: v.deadline,
        issued_version: v.issued_version,
        old_retiring: v.old_retiring,
    }
}

/// One schedule view as the wire carries it.
pub fn schedule_to_wire(v: &ScheduleView) -> w::RotationScheduleWire {
    let (last_result, last_job, refusal) = match &v.last {
        None => (String::new(), [0; 16], 0),
        Some(Ok(a)) => (a.name(), a.job().unwrap_or([0; 16]), 0),
        Some(Err(r)) => ("refused".to_string(), [0; 16], r.code()),
    };
    w::RotationScheduleWire {
        id: v.id.clone(),
        path: v.path.clone(),
        actor_uid: v.actor_uid,
        interval_secs: v.interval_secs,
        window_secs: v.window_secs,
        next_due: v.next_due,
        last_tick: v.last_tick,
        last_result,
        last_job,
        refusal,
    }
}

pub fn step_from_wire(code: u8) -> Result<RotationStep, Refusal> {
    match code {
        w::ROTATION_STEP_STAGE => Ok(RotationStep::Stage),
        w::ROTATION_STEP_CANARY => Ok(RotationStep::Canary),
        w::ROTATION_STEP_ACTIVATE => Ok(RotationStep::Activate),
        w::ROTATION_STEP_RETIRE => Ok(RotationStep::Retire),
        _ => Err(bad()),
    }
}

pub fn order_to_wire(o: &RotationOrder) -> w::RotationOrderWire {
    w::RotationOrderWire {
        job_id: o.call.job_id,
        operation_id: o.call.operation_id,
        step: o.step as u8,
        // An inspect order's `target` is the unknown effect's step code.
        target: match (o.step, o.inspect_of, o.call.target) {
            (RotationStep::Inspect, Some(effect), _) => effect as u8,
            (_, _, RetireTarget::Old) => w::ROTATION_TARGET_OLD,
            (_, _, RetireTarget::Candidate) => w::ROTATION_TARGET_CANDIDATE,
        },
        identity: o.call.identity.clone(),
        path: o.call.path.clone(),
        old_version: o.call.old_version,
        new_version: o.call.new_version,
        candidate: o.call.candidate,
        deadline: o.call.deadline,
    }
}

/// A report as the wire carries it. `Cleanup` is the retirement of a failed
/// job's candidate, which never changes the job's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireReport {
    Step(RotationReport),
    Cleanup(crate::provider::RevokeOutcome),
}

pub fn report_from_wire(kind: u8, candidate: [u8; 32], outcome: u8) -> Result<WireReport, Refusal> {
    Ok(match kind {
        w::ROTATION_REPORT_STAGED => WireReport::Step(RotationReport::Staged { candidate }),
        w::ROTATION_REPORT_CANARY_PASSED => WireReport::Step(RotationReport::CanaryPassed),
        w::ROTATION_REPORT_CANARY_FAILED => WireReport::Step(RotationReport::CanaryFailed),
        w::ROTATION_REPORT_RETIRED => {
            WireReport::Step(RotationReport::Retired(revoke_from_wire(outcome)?))
        }
        w::ROTATION_REPORT_UNSUPPORTED => WireReport::Step(RotationReport::Unsupported),
        w::ROTATION_REPORT_FAILED => WireReport::Step(RotationReport::Failed),
        w::ROTATION_REPORT_AMBIGUOUS => WireReport::Step(RotationReport::Ambiguous),
        w::ROTATION_REPORT_CLEANUP => WireReport::Cleanup(revoke_from_wire(outcome)?),
        w::ROTATION_REPORT_INSPECT_FOUND => {
            WireReport::Step(RotationReport::InspectFound { candidate })
        }
        w::ROTATION_REPORT_INSPECT_NOT_FOUND => WireReport::Step(RotationReport::InspectNotFound),
        w::ROTATION_REPORT_INSPECT_UNKNOWN => WireReport::Step(RotationReport::InspectUnknown),
        _ => return Err(bad()),
    })
}

/// Answers one rotation request from the peer at `uid`.
pub fn serve(rt: &Runtime, uid: u32, m: p::Message) -> Result<p::Message, Refusal> {
    use p::Message as M;
    let one = |v: RotationJobView| M::RotationJob {
        job: job_to_wire(&v),
    };
    match m {
        M::RotationStart {
            path,
            lease,
            deadline_secs,
            overlap_secs,
        } => rt
            .rotation_start(uid, &path, lease, deadline_secs, overlap_secs)
            .map(one),
        M::RotationAdvance { job_id, step } => {
            let step = step_from_wire(step)?;
            match rt.rotation_advance(uid, job_id, step)? {
                RotationAdvance::Order(_) | RotationAdvance::Activated => {
                    rt.rotation_job(uid, job_id).map(one)
                }
            }
        }
        M::RotationAbort { job_id } => rt.rotation_abort(uid, job_id).map(one),
        M::RotationReconcile { job_id } => rt.rotation_reconcile(uid, job_id).map(one),
        M::RotationJobsRequest { job: None } => rt.rotation_jobs(uid).map(|v| M::RotationJobs {
            jobs: v.iter().map(job_to_wire).collect(),
        }),
        M::RotationJobsRequest { job: Some(id) } => {
            rt.rotation_job(uid, id).map(|v| M::RotationJobs {
                jobs: vec![job_to_wire(&v)],
            })
        }
        M::RotationSchedulesRequest => rt.rotation_schedules(uid).map(|v| M::RotationSchedules {
            schedules: v.iter().map(schedule_to_wire).collect(),
        }),
        M::RotationOrdersRequest => rt.rotation_orders(uid).map(|o| M::RotationOrders {
            orders: o
                .iter()
                .take(w::MAX_ROTATION_ORDERS)
                .map(order_to_wire)
                .collect(),
        }),
        M::RotationCandidate {
            job_id,
            handle,
            secret,
        } => rt
            .rotation_report_candidate(uid, job_id, handle, secret)
            .map(one),
        M::RotationReport {
            job_id,
            kind,
            candidate,
            outcome,
        } => match report_from_wire(kind, candidate, outcome)? {
            WireReport::Step(r) => rt.rotation_report(uid, job_id, r).map(one),
            WireReport::Cleanup(o) => rt.rotation_record_cleanup(uid, job_id, o).map(one),
        },
        _ => Err(bad()),
    }
}
