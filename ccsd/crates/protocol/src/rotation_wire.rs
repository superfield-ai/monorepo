//! Wire shapes of the manual rotation job (ADR 0007, message types 102 to 110).
//!
//! Two audiences use them.
//!
//! * An administrator starts (102), advances (103) and aborts (104) one job
//!   and reads jobs (105, 106, 107). Core decides from the socket's kernel
//!   peer UID and a typed `Rotate` policy rule, never from a field.
//! * The job's provider broker polls its orders (108, 109) and reports the
//!   outcome of one provider effect (110, or 111 for a stage with its bytes). Core accepts the report only from
//!   the broker UID configured for the job's provider identity.
//!
//! No body except `RotationCandidate` (111) carries a secret or a provider
//! handle. That one carries the new root's bytes in a redacted `SecretBytes`,
//! from the job's provider broker only. A job view holds versions,
//! states, flags and the SHA-256 digest of the candidate's handle. An order
//! holds the same secret-free fields core journaled for the step.

use ciborium::value::Value;

use crate::{array_n, as_u64, fixed, text_val, u32_val, u8_val, DecodeError};

/// Most jobs one reply carries. Core keeps at most 4096.
pub const MAX_ROTATION_JOBS: usize = 4096;
/// Most orders one reply carries.
pub const MAX_ROTATION_ORDERS: usize = 4096;

/// `RotationAdvance.step` and `RotationOrderWire.step`. The numbers are the
/// job's step codes.
pub const ROTATION_STEP_STAGE: u8 = 1;
pub const ROTATION_STEP_CANARY: u8 = 2;
pub const ROTATION_STEP_ACTIVATE: u8 = 3;
pub const ROTATION_STEP_RETIRE: u8 = 4;
/// An order only, never an advance: the broker asks the provider what an
/// unknown outcome left. `operation_id` is the unknown effect's operation id
/// and `target` carries that effect's step code (stage, canary or retire).
pub const ROTATION_STEP_INSPECT: u8 = 5;

/// `RotationOrderWire.target`.
pub const ROTATION_TARGET_OLD: u8 = 0;
pub const ROTATION_TARGET_CANDIDATE: u8 = 1;

/// `RotationReport.kind`.
pub const ROTATION_REPORT_STAGED: u8 = 1;
pub const ROTATION_REPORT_CANARY_PASSED: u8 = 2;
pub const ROTATION_REPORT_CANARY_FAILED: u8 = 3;
/// `outcome` is a `PROVIDER_REVOKE_*` code.
pub const ROTATION_REPORT_RETIRED: u8 = 4;
pub const ROTATION_REPORT_UNSUPPORTED: u8 = 5;
/// Definitely not done.
pub const ROTATION_REPORT_FAILED: u8 = 6;
/// A timeout or a cut connection. Never reported as failed.
pub const ROTATION_REPORT_AMBIGUOUS: u8 = 7;
/// The retirement of a failed job's candidate. `outcome` is a
/// `PROVIDER_REVOKE_*` code.
pub const ROTATION_REPORT_CLEANUP: u8 = 8;
/// An inspect found the operation took effect. `candidate` is the digest of
/// a found candidate's handle (zeros for a retire).
pub const ROTATION_REPORT_INSPECT_FOUND: u8 = 9;
/// An inspect found the operation did not take effect.
pub const ROTATION_REPORT_INSPECT_NOT_FOUND: u8 = 10;
/// The inspect failed, timed out or is unsupported: nothing was learned.
pub const ROTATION_REPORT_INSPECT_UNKNOWN: u8 = 11;

/// One job as the wire shows it. State and provider status are the journal's
/// numbers (`RotationState`, `REVOKE_*`). `in_flight` and `failed_from` are 0
/// when none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationJobWire {
    pub job_id: [u8; 16],
    pub path: String,
    pub identity: String,
    pub lease: Option<[u8; 16]>,
    pub state: u8,
    pub old_version: u64,
    pub new_version: u64,
    pub activated: bool,
    pub rotated: bool,
    pub candidate: [u8; 32],
    pub provider_status: u8,
    pub cleanup_unconfirmed: bool,
    pub in_flight: u8,
    pub failed_from: u8,
    pub actor_uid: u32,
    pub policy_epoch: u64,
    pub started: u64,
    pub deadline: u64,
    /// The version the vault issues from. Separate from `state`.
    pub issued_version: u64,
    /// The old version is kept, not issued, until its retirement is confirmed.
    pub old_retiring: bool,
}

/// Most schedules one reply carries. Core keeps at most 256.
pub const MAX_ROTATION_SCHEDULES: usize = 256;
/// Longest `last_result` text.
pub const MAX_SCHEDULE_RESULT: usize = 64;

/// One scheduled rotation as the wire shows it (types 160, 161). Times are
/// seconds since the epoch. `last_tick` is 0 and `last_result` is empty until
/// the daemon's first tick after it started: the view is not state a restart
/// keeps, and what was done in a window is read from the jobs. `refusal` is 0
/// or the code of the refusal the tick returned. `last_job` is zeros when the
/// result names no job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationScheduleWire {
    pub id: String,
    pub path: String,
    pub actor_uid: u32,
    pub interval_secs: u64,
    pub window_secs: u64,
    pub next_due: u64,
    pub last_tick: u64,
    pub last_result: String,
    pub last_job: [u8; 16],
    pub refusal: u16,
}

/// One provider effect the broker must carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationOrderWire {
    pub job_id: [u8; 16],
    pub operation_id: [u8; 16],
    pub step: u8,
    pub target: u8,
    pub identity: String,
    pub path: String,
    pub old_version: u64,
    pub new_version: u64,
    pub candidate: [u8; 32],
    pub deadline: u64,
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn num(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

fn flag(v: Value) -> Result<bool, DecodeError> {
    match v {
        Value::Bool(b) => Ok(b),
        _ => Err(DecodeError::Shape("item is not a bool")),
    }
}

fn rows(body: Value, max: usize, what: &'static str) -> Result<Vec<Value>, DecodeError> {
    let Value::Array(items) = body else {
        return Err(DecodeError::Shape(what));
    };
    if items.len() > max {
        return Err(DecodeError::Shape("too many rows"));
    }
    Ok(items)
}

/// An optional 16-byte id: an empty byte string is none.
pub(crate) fn opt_id_value(id: &Option<[u8; 16]>) -> Value {
    Value::Bytes(id.map(|i| i.to_vec()).unwrap_or_default())
}

pub(crate) fn opt_id_of(v: Value) -> Result<Option<[u8; 16]>, DecodeError> {
    match v {
        Value::Bytes(b) if b.is_empty() => Ok(None),
        other => fixed(other).map(Some),
    }
}

fn job_value(j: &RotationJobWire) -> Value {
    Value::Array(vec![
        Value::Bytes(j.job_id.to_vec()),
        Value::Text(j.path.clone()),
        Value::Text(j.identity.clone()),
        opt_id_value(&j.lease),
        uint(j.state as u64),
        uint(j.old_version),
        uint(j.new_version),
        Value::Bool(j.activated),
        Value::Bool(j.rotated),
        Value::Bytes(j.candidate.to_vec()),
        uint(j.provider_status as u64),
        Value::Bool(j.cleanup_unconfirmed),
        uint(j.in_flight as u64),
        uint(j.failed_from as u64),
        uint(j.actor_uid as u64),
        uint(j.policy_epoch),
        uint(j.started),
        uint(j.deadline),
        uint(j.issued_version),
        Value::Bool(j.old_retiring),
    ])
}

fn job_of(body: Value) -> Result<RotationJobWire, DecodeError> {
    let [id, path, ident, lease, state, old, new, act, rot, cand, prov, cleanup, inflight, from, actor, epoch, started, deadline, issued, retiring] =
        array_n(body)?;
    Ok(RotationJobWire {
        job_id: fixed(id)?,
        path: text_val(path)?,
        identity: text_val(ident)?,
        lease: opt_id_of(lease)?,
        state: u8_val(&state)?,
        old_version: num(&old)?,
        new_version: num(&new)?,
        activated: flag(act)?,
        rotated: flag(rot)?,
        candidate: fixed(cand)?,
        provider_status: u8_val(&prov)?,
        cleanup_unconfirmed: flag(cleanup)?,
        in_flight: u8_val(&inflight)?,
        failed_from: u8_val(&from)?,
        actor_uid: u32_val(&actor)?,
        policy_epoch: num(&epoch)?,
        started: num(&started)?,
        deadline: num(&deadline)?,
        issued_version: num(&issued)?,
        old_retiring: flag(retiring)?,
    })
}

pub(crate) fn job_body(j: &RotationJobWire) -> Value {
    job_value(j)
}

pub(crate) fn job_body_of(body: Value) -> Result<RotationJobWire, DecodeError> {
    job_of(body)
}

pub(crate) fn jobs_value(jobs: &[RotationJobWire]) -> Value {
    Value::Array(jobs.iter().map(job_value).collect())
}

pub(crate) fn jobs_of(body: Value) -> Result<Vec<RotationJobWire>, DecodeError> {
    rows(body, MAX_ROTATION_JOBS, "jobs is not an array")?
        .into_iter()
        .map(job_of)
        .collect()
}

pub(crate) fn schedules_value(rows: &[RotationScheduleWire]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                Value::Array(vec![
                    Value::Text(r.id.clone()),
                    Value::Text(r.path.clone()),
                    uint(u64::from(r.actor_uid)),
                    uint(r.interval_secs),
                    uint(r.window_secs),
                    uint(r.next_due),
                    uint(r.last_tick),
                    Value::Text(r.last_result.clone()),
                    Value::Bytes(r.last_job.to_vec()),
                    uint(u64::from(r.refusal)),
                ])
            })
            .collect(),
    )
}

pub(crate) fn schedules_of(body: Value) -> Result<Vec<RotationScheduleWire>, DecodeError> {
    let mut out = Vec::new();
    for item in rows(body, MAX_ROTATION_SCHEDULES, "schedules is not an array")? {
        let [id, path, actor, interval, window, due, tick, result, job, refusal] = array_n(item)?;
        let last_result = text_val(result)?;
        if last_result.len() > MAX_SCHEDULE_RESULT {
            return Err(DecodeError::Shape("schedule result is too long"));
        }
        out.push(RotationScheduleWire {
            id: text_val(id)?,
            path: text_val(path)?,
            actor_uid: u32_val(&actor)?,
            interval_secs: num(&interval)?,
            window_secs: num(&window)?,
            next_due: num(&due)?,
            last_tick: num(&tick)?,
            last_result,
            last_job: fixed(job)?,
            refusal: u16::try_from(num(&refusal)?)
                .map_err(|_| DecodeError::Shape("uint overflows u16"))?,
        });
    }
    Ok(out)
}

pub(crate) fn orders_value(orders: &[RotationOrderWire]) -> Value {
    Value::Array(
        orders
            .iter()
            .map(|o| {
                Value::Array(vec![
                    Value::Bytes(o.job_id.to_vec()),
                    Value::Bytes(o.operation_id.to_vec()),
                    uint(o.step as u64),
                    uint(o.target as u64),
                    Value::Text(o.identity.clone()),
                    Value::Text(o.path.clone()),
                    uint(o.old_version),
                    uint(o.new_version),
                    Value::Bytes(o.candidate.to_vec()),
                    uint(o.deadline),
                ])
            })
            .collect(),
    )
}

pub(crate) fn orders_of(body: Value) -> Result<Vec<RotationOrderWire>, DecodeError> {
    let mut out = Vec::new();
    for item in rows(body, MAX_ROTATION_ORDERS, "orders is not an array")? {
        let [job, op, step, target, ident, path, old, new, cand, deadline] = array_n(item)?;
        out.push(RotationOrderWire {
            job_id: fixed(job)?,
            operation_id: fixed(op)?,
            step: u8_val(&step)?,
            target: u8_val(&target)?,
            identity: text_val(ident)?,
            path: text_val(path)?,
            old_version: num(&old)?,
            new_version: num(&new)?,
            candidate: fixed(cand)?,
            deadline: num(&deadline)?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, Message};

    fn job() -> RotationJobWire {
        RotationJobWire {
            job_id: [1; 16],
            path: "/db/app".into(),
            identity: "prov-a".into(),
            lease: Some([2; 16]),
            state: 3,
            old_version: 1,
            new_version: 2,
            activated: false,
            rotated: false,
            candidate: [7; 32],
            provider_status: 0,
            cleanup_unconfirmed: true,
            in_flight: 0,
            failed_from: 0,
            actor_uid: 1000,
            policy_epoch: 4,
            started: 10,
            deadline: 99,
            issued_version: 1,
            old_retiring: false,
        }
    }

    fn round(m: Message) -> Message {
        let f = Frame {
            request_id: [5; 16],
            message: m,
        };
        Frame::decode_payload(&f.encode()[4..]).unwrap().message
    }

    #[test]
    fn every_rotation_message_round_trips() {
        let msgs = vec![
            Message::RotationStart {
                path: "/db/app".into(),
                lease: Some([9; 16]),
                deadline_secs: 600,
                overlap_secs: 300,
            },
            Message::RotationStart {
                path: "/db/app".into(),
                lease: None,
                deadline_secs: 1,
                overlap_secs: 1,
            },
            Message::RotationAdvance {
                job_id: [3; 16],
                step: ROTATION_STEP_CANARY,
            },
            Message::RotationAbort { job_id: [3; 16] },
            Message::RotationReconcile { job_id: [5; 16] },
            Message::RotationJobsRequest { job: None },
            Message::RotationJobsRequest { job: Some([4; 16]) },
            Message::RotationJobs { jobs: vec![job()] },
            Message::RotationJob { job: job() },
            Message::RotationSchedulesRequest,
            Message::RotationSchedules {
                schedules: vec![RotationScheduleWire {
                    id: "nightly".into(),
                    path: "/db/app".into(),
                    actor_uid: 1000,
                    interval_secs: 3600,
                    window_secs: 600,
                    next_due: 7200,
                    last_tick: 3601,
                    last_result: "started".into(),
                    last_job: [6; 16],
                    refusal: 0,
                }],
            },
            Message::RotationOrdersRequest,
            Message::RotationOrders {
                orders: vec![RotationOrderWire {
                    job_id: [1; 16],
                    operation_id: [2; 16],
                    step: ROTATION_STEP_RETIRE,
                    target: ROTATION_TARGET_CANDIDATE,
                    identity: "prov-a".into(),
                    path: "/db/app".into(),
                    old_version: 1,
                    new_version: 2,
                    candidate: [6; 32],
                    deadline: 50,
                }],
            },
            Message::RotationReport {
                job_id: [1; 16],
                kind: ROTATION_REPORT_STAGED,
                candidate: [8; 32],
                outcome: 0,
            },
            Message::RotationCandidate {
                job_id: [1; 16],
                handle: [8; 32],
                secret: crate::SecretBytes::new(b"candidate".to_vec()),
            },
        ];
        for m in msgs {
            assert_eq!(round(m.clone()), m);
        }
    }

    #[test]
    fn a_job_body_with_a_missing_field_is_refused() {
        let mut v = job_value(&job());
        if let Value::Array(a) = &mut v {
            a.pop();
        }
        assert!(job_of(v).is_err());
    }
}
