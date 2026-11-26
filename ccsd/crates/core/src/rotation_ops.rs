//! Manual rotation job (ADR 0007), the library half of the M4 workflow.
//!
//! One durable job per secret path: `requested -> staged -> canary_passed ->
//! active -> retiring -> complete`, plus `failed` and `outcome_unknown`.
//!
//! * Core owns the state, never the secret. A provider effect (stage, canary,
//!   retire) runs in the broker. Core journals the intent first
//!   ([`Runtime::rotation_advance`]), the broker calls its
//!   [`ProviderAdapter`], and the broker reports a secret-free
//!   [`RotationReport`] that core checks against the intent
//!   ([`Runtime::rotation_report`]). Core holds a digest of the candidate's
//!   handle, never the handle.
//! * Every transition is one fsynced journal record with its signed audit
//!   record: operation id, old and new version, policy epoch, actor, deadline
//!   and the provider status. The audit `detail` binds the job, both versions,
//!   the new state and the deadline.
//! * Only an administrator, under a typed policy rule that allows action
//!   `Rotate` for that UID and that exact path, starts, advances or aborts a
//!   job. Tier 2 is refused until the ceremony is configured, and then it
//!   needs a quorum bundle per step (`rotation_quorum.rs`). A provider the
//!   operator did not list in `Config::rotation_providers` is refused at
//!   start. A second job for a path that has a job in flight is refused.
//! * A crash between an effect's intent and its settlement leaves the job in
//!   `outcome_unknown` after restart. Nothing retries it. A report that
//!   arrives after its deadline is also recorded as `outcome_unknown`. A human
//!   either aborts it (`failed`, before activation) or reconciles it
//!   (`rotation_reconcile.rs`): core journals an `inspect` intent, the broker
//!   asks the provider what the effect's operation id left
//!   (`ProviderAdapter::inspect`, the lookup ADR 0002 added for a mint), and
//!   core moves the job to the state the answer proves.
//! * A failed canary leaves the old version active (`activated` stays false)
//!   and the job `failed`. The broker then retires the candidate, and the
//!   result is recorded with [`Runtime::rotation_record_cleanup`].
//!
//! * The candidate's bytes reach core once, in the broker's stage report
//!   ([`Runtime::rotation_report_candidate`], wire type 111), as a redacted
//!   `SecretBytes`. Core accepts them only from the job's provider broker UID
//!   while a stage effect is in flight. The same journal record that settles
//!   the job `staged` carries the vault commit that seals them as a
//!   non-issuing candidate (`rotation_vault.rs`). Activation is one record
//!   that flips the vault and the job together. The old version is erased
//!   only after the provider confirms its retirement, and a candidate is
//!   erased when its job fails or is aborted.
//!
//! The wire (types 102 to 111) is `rotation_wire.rs`, `rotation_client.rs`
//! and `ccsd-ctl rotation`. The overlap cap is `rotation_retire.rs`
//! (`overlap_shortfall`): a start carries it, activation refuses a lease
//! that outlives it, and core never retires on a timer. Not implemented: the Tier 2 quorum's wire and ctl commands, and any
//! real provider adapter.

use ccsd_protocol::SecretBytes;
use sha2::{Digest, Sha256};

use super::*;
use crate::journal::{
    REVOKE_CONFIRMED, REVOKE_FAILED, REVOKE_PENDING, REVOKE_RESIDUAL, REVOKE_UNSUPPORTED,
};
use crate::policy::DeliveryMode;
use crate::provider::{
    CanaryOutcome, ProviderAdapter, RetireTarget, RevokeOutcome, RotationCall, StageOutcome,
};

/// Most jobs the runtime keeps.
pub const MAX_ROTATION_JOBS: usize = 4096;
/// Retire attempts one job may make. A sixth is refused. The fifth that does
/// not finish ends the job `retire_exhausted`, which an operator clears.
pub const MAX_RETIRE_ATTEMPTS: u8 = 5;
/// Seconds a broker has to settle one provider effect.
pub const ROTATION_STEP_DEADLINE_SECS: u64 = 30;
/// Longest a job may run from start to its last step.
pub const MAX_ROTATION_JOB_SECS: u64 = 30 * 86_400;

/// Why a rotation call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationFault {
    /// The secret's provider has no rotation adapter configured.
    Unsupported,
    /// Another job for this secret is in flight.
    ConcurrentRotation,
    UnknownJob,
    /// The lease is not on the rotation queue.
    UnknownLease,
    /// The job's state does not allow this step.
    BadState,
    /// A provider effect of this job is still in flight.
    StepPending,
    /// The report does not answer the effect that is in flight.
    UnexpectedReport,
    /// Tier 2 needs a quorum and its unseal ceremony (ADR 0007).
    TierNotSupported,
    /// A job deadline of zero or beyond [`MAX_ROTATION_JOB_SECS`].
    BadDeadline,
    TooManyJobs,
    /// The report came after the deadline. The job is `outcome_unknown`.
    Late,
    /// An activated job is never aborted: the new version is live.
    NotAbortable,
    /// A stage report without the candidate's bytes, or with empty ones.
    NoCandidate,
    /// The vault holds no candidate for this job, so core will not activate.
    CandidateMissing,
    /// A lease or token of the old version is still outstanding, so the job
    /// is not complete. It stays `retiring` (`rotation_retire.rs`).
    LeasesOutstanding,
    /// The retire was asked [`MAX_RETIRE_ATTEMPTS`] times already.
    RetryExhausted,
    /// A retire of an `outcome_unknown` job: a human reconciles it first.
    RetryForbidden,
    /// The approval bundle is for another rotation step than the one asked.
    WrongStep,
    /// A quorum rotation was asked for a secret that is not Tier 2.
    NotTier2,
    /// A start with no overlap cap (zero seconds).
    OverlapCapMissing,
    /// A start whose overlap cap is over the configured maximum or the
    /// `Rotate` rule's smaller one.
    OverlapCapTooLarge,
}

/// The ADR 0007 job states. The numbers are the journal's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RotationState {
    Requested = 1,
    Staged = 2,
    CanaryPassed = 3,
    Active = 4,
    Retiring = 5,
    Complete = 6,
    Failed = 7,
    OutcomeUnknown = 8,
    /// The fifth retire attempt did not finish. Terminal: no further retire is
    /// asked, the old version stays `retiring` in the vault, and an operator
    /// lists the job and clears it (`rotation_abort`, ADR 0007).
    RetireExhausted = 9,
    /// An operator cleared a `RetireExhausted` job. Terminal.
    RetireCleared = 10,
}

impl RotationState {
    fn from_code(c: u8) -> Option<RotationState> {
        Some(match c {
            1 => RotationState::Requested,
            2 => RotationState::Staged,
            3 => RotationState::CanaryPassed,
            4 => RotationState::Active,
            5 => RotationState::Retiring,
            6 => RotationState::Complete,
            7 => RotationState::Failed,
            8 => RotationState::OutcomeUnknown,
            9 => RotationState::RetireExhausted,
            10 => RotationState::RetireCleared,
            _ => return None,
        })
    }

    fn terminal(self) -> bool {
        matches!(
            self,
            RotationState::Complete
                | RotationState::Failed
                | RotationState::RetireExhausted
                | RotationState::RetireCleared
        )
    }
}

/// A step a human asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RotationStep {
    /// Provider effect: create the candidate.
    Stage = 1,
    /// Provider effect: check the candidate.
    Canary = 2,
    /// Core only: direct new issuance to the candidate.
    Activate = 3,
    /// Provider effect: retire the old version.
    Retire = 4,
    /// Provider lookup only, never an advance: what an unknown effect left.
    /// Read-only at the provider, so it is safe to repeat.
    Inspect = 5,
}

impl RotationStep {
    fn from_code(c: u8) -> Option<RotationStep> {
        Some(match c {
            1 => RotationStep::Stage,
            2 => RotationStep::Canary,
            4 => RotationStep::Retire,
            5 => RotationStep::Inspect,
            _ => return None,
        })
    }
}

/// What the broker reports for the effect in flight. Holds no secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationReport {
    Staged {
        candidate: [u8; 32],
    },
    CanaryPassed,
    CanaryFailed,
    Retired(RevokeOutcome),
    /// The adapter does not implement the operation.
    Unsupported,
    /// Definitely not done.
    Failed,
    /// A timeout or a cut connection.
    Ambiguous,
    /// An inspect found the unknown effect took effect. `candidate` is the
    /// digest of a found candidate's handle for a stage, zeros otherwise.
    InspectFound {
        candidate: [u8; 32],
    },
    /// An inspect found the unknown effect did not take effect.
    InspectNotFound,
    /// The inspect failed, timed out or is unsupported: nothing was learned.
    InspectUnknown,
}

/// One provider effect for the broker to carry out. For an
/// [`RotationStep::Inspect`] order, `inspect_of` is the unknown effect and
/// `call.operation_id` its operation id. For
/// [`RetireTarget::Candidate`] the step is `Retire` and the broker reports it
/// as the cleanup of a failed job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationOrder {
    pub step: RotationStep,
    pub call: RotationCall,
    /// Set only for an [`RotationStep::Inspect`] order.
    pub inspect_of: Option<RotationStep>,
}

/// What [`Runtime::rotation_advance`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationAdvance {
    /// The broker must carry this out and report.
    Order(RotationCall),
    /// Core activated the candidate. No provider call.
    Activated,
}

/// Read-only view of one job. No secret and no handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationJobView {
    pub job_id: [u8; 16],
    pub path: String,
    pub identity: String,
    /// The incident lease that put the secret on the rotation queue.
    pub lease: Option<[u8; 16]>,
    pub state: RotationState,
    pub old_version: u64,
    pub new_version: u64,
    /// True once the candidate became the version issued from. A job that
    /// failed before then leaves the old version active.
    pub activated: bool,
    /// True only when the whole workflow finished at the provider.
    pub rotated: bool,
    pub candidate: [u8; 32],
    /// The version the vault issues from for this path: the new version only
    /// after activation. Separate from `state`.
    pub issued_version: u64,
    /// The old version is kept, not issued, until the provider confirms its
    /// retirement: true from activation until the job is `complete`.
    pub old_retiring: bool,
    /// The provider status of the last retirement, as a `REVOKE_*` code.
    pub provider_status: u8,
    /// A candidate exists and its retirement is not confirmed.
    pub cleanup_unconfirmed: bool,
    /// What the retirement of the old version came to at the provider, on its
    /// own. Separate from `state` (the local job) and from `old_retiring`
    /// (the local key): a retire that failed or is unsupported never reads as
    /// retired, and a provider `Confirmed` with leases outstanding reads
    /// `BlockedByLeases`.
    pub retire_status: RetireStatus,
    /// Retire effects ordered so far, at most [`MAX_RETIRE_ATTEMPTS`].
    pub retire_attempts: u8,
    pub in_flight: Option<RotationStep>,
    pub failed_from: Option<RotationState>,
    pub actor_uid: u32,
    pub policy_epoch: u64,
    pub started: u64,
    pub deadline: u64,
    /// The overlap cap of ADR 0007 in seconds. Zero for a job journaled before it.
    pub overlap_secs: u64,
}

/// The provider's side of the old version's retirement, as the job reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireStatus {
    /// No retire has settled.
    NotAttempted,
    /// The provider confirmed and the job is `complete`.
    Retired,
    /// The provider confirmed, and a lease of the old version is still
    /// outstanding, so the job is not complete.
    BlockedByLeases,
    Pending,
    Failed,
    Unsupported,
    /// The old credential is denied and its sessions remain open, so the job
    /// is not complete.
    Residual,
}

/// The journaled content of one step, shared by live calls and replay.
#[derive(Debug, Clone)]
pub(super) struct StepRec {
    pub(super) time: u64,
    pub(super) job_id: [u8; 16],
    pub(super) operation_id: [u8; 16],
    pub(super) identity: String,
    pub(super) path: String,
    pub(super) actor_uid: u32,
    pub(super) intent: u8,
    pub(super) state: u8,
    pub(super) old_version: u64,
    pub(super) new_version: u64,
    pub(super) policy_epoch: u64,
    pub(super) deadline: u64,
    pub(super) provider_status: u8,
    pub(super) lease: [u8; 16],
    pub(super) candidate: [u8; 32],
    /// The vault commit in this record: kind, counter, manifest hash.
    pub(super) vault: Option<(u8, u64, [u8; 32])>,
    /// The job's overlap cap in seconds. Zero for a job journaled before the cap.
    pub(super) overlap_secs: u64,
}

impl StepRec {
    fn event(&self) -> Event {
        Event::RotationStep {
            time: self.time,
            job_id: self.job_id,
            operation_id: self.operation_id,
            identity: self.identity.clone(),
            path: self.path.clone(),
            actor_uid: self.actor_uid,
            intent: self.intent,
            state: self.state,
            old_version: self.old_version,
            new_version: self.new_version,
            policy_epoch: self.policy_epoch,
            deadline: self.deadline,
            provider_status: self.provider_status,
            lease: self.lease,
            candidate: self.candidate,
            vault: self.vault,
            overlap_secs: self.overlap_secs,
        }
    }

    /// Binds the job, the operation, both versions, the new state and the
    /// deadline into the signed audit record.
    fn detail(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"ccsd/rotation-step/v1\0");
        h.update(self.job_id);
        h.update(self.operation_id);
        h.update([self.intent, self.state]);
        h.update(self.old_version.to_be_bytes());
        h.update(self.new_version.to_be_bytes());
        h.update(self.deadline.to_be_bytes());
        if let Some((kind, counter, hash)) = self.vault {
            h.update([kind]);
            h.update(counter.to_be_bytes());
            h.update(hash);
        }
        // The cap is in the digest only when one was set, so a record
        // journaled before it keeps its digest.
        if self.overlap_secs != 0 {
            h.update(b"overlap\0");
            h.update(self.overlap_secs.to_be_bytes());
        }
        h.finalize().into()
    }
}

#[derive(Debug, Clone)]
pub(super) struct Job {
    identity: String,
    path: String,
    lease: Option<[u8; 16]>,
    actor: u32,
    started: u64,
    state: RotationState,
    old_version: u64,
    new_version: u64,
    policy_epoch: u64,
    deadline: u64,
    candidate: [u8; 32],
    provider_status: u8,
    /// An effect whose intent is journaled and whose outcome is not.
    pending: Option<(RotationStep, [u8; 16], u64)>,
    failed_from: Option<RotationState>,
    activated: bool,
    /// The effect and operation id whose outcome nobody knows. Set when an
    /// effect settles `outcome_unknown`, cleared when an inspect settles it.
    unknown: Option<(RotationStep, [u8; 16])>,
    /// When the candidate became the issued version. Leases minted up to then
    /// drew on the old version.
    activated_at: u64,
    /// Retire effects ordered, counted from the journaled intents.
    retire_attempts: u8,
    /// The overlap cap in seconds, from the start record (ADR 0007).
    overlap_secs: u64,
}

const BAD: &str = "illegal rotation transition";

impl Job {
    fn live(&self) -> bool {
        !self.state.terminal()
    }

    fn abortable(&self) -> bool {
        matches!(
            self.state,
            RotationState::Requested
                | RotationState::Staged
                | RotationState::CanaryPassed
                | RotationState::OutcomeUnknown
        )
    }

    /// Applies one journaled step. The one transition table: live calls
    /// validate with it before they write, replay refuses a journal that
    /// breaks it.
    fn apply(&mut self, r: &StepRec) -> Result<(), &'static str> {
        let to = RotationState::from_code(r.state).ok_or(BAD)?;
        // A restart settles an effect whose outcome nobody journaled as
        // unknown, in memory only. The inspect that follows names that same
        // operation id, so replay does what the restart did.
        if r.intent == RotationStep::Inspect as u8 {
            if let Some((effect, op, _)) = self.pending {
                if op == r.operation_id {
                    if effect != RotationStep::Inspect {
                        self.unknown = Some((effect, op));
                    }
                    self.pending = None;
                    self.state = RotationState::OutcomeUnknown;
                }
            }
        }
        let from = self.state;
        if r.intent != 0 {
            let effect = RotationStep::from_code(r.intent).ok_or(BAD)?;
            if self.pending.is_some() {
                return Err(BAD);
            }
            let ok = match effect {
                RotationStep::Stage => from == RotationState::Requested && to == from,
                RotationStep::Canary => from == RotationState::Staged && to == from,
                RotationStep::Retire => {
                    matches!(from, RotationState::Active | RotationState::Retiring)
                        && to == RotationState::Retiring
                }
                RotationStep::Inspect => {
                    from == RotationState::OutcomeUnknown
                        && to == from
                        && self.unknown.is_some_and(|u| u.1 == r.operation_id)
                }
                RotationStep::Activate => false,
            };
            if !ok {
                return Err(BAD);
            }
            if effect == RotationStep::Retire {
                self.retire_attempts = self.retire_attempts.saturating_add(1);
            }
            self.pending = Some((effect, r.operation_id, r.deadline));
            self.state = to;
            self.deadline = r.deadline;
            return Ok(());
        }
        match self.pending {
            Some((effect, op, _)) => {
                if op != r.operation_id {
                    return Err(BAD);
                }
                let ok = match effect {
                    RotationStep::Stage => matches!(
                        to,
                        RotationState::Staged
                            | RotationState::Failed
                            | RotationState::OutcomeUnknown
                    ),
                    RotationStep::Canary => matches!(
                        to,
                        RotationState::CanaryPassed
                            | RotationState::Failed
                            | RotationState::OutcomeUnknown
                    ),
                    // A retire that failed or is unsupported stays `retiring`:
                    // the old version is not retired and nothing ends the job.
                    RotationStep::Retire => matches!(
                        to,
                        RotationState::Complete
                            | RotationState::Retiring
                            | RotationState::RetireExhausted
                            | RotationState::OutcomeUnknown
                    ),
                    RotationStep::Inspect => match self.unknown.map(|u| u.0) {
                        Some(RotationStep::Stage) => matches!(
                            to,
                            RotationState::Staged
                                | RotationState::Failed
                                | RotationState::OutcomeUnknown
                        ),
                        Some(RotationStep::Canary) => {
                            matches!(to, RotationState::Staged | RotationState::OutcomeUnknown)
                        }
                        Some(RotationStep::Retire) => matches!(
                            to,
                            RotationState::Complete
                                | RotationState::Retiring
                                | RotationState::RetireExhausted
                                | RotationState::OutcomeUnknown
                        ),
                        _ => false,
                    },
                    RotationStep::Activate => false,
                };
                if !ok || (to == RotationState::Staged && r.candidate == [0; 32]) {
                    return Err(BAD);
                }
                self.pending = None;
                if effect != RotationStep::Inspect {
                    if to == RotationState::OutcomeUnknown {
                        self.unknown = Some((effect, op));
                    }
                } else if to != RotationState::OutcomeUnknown {
                    // The inspect settled it. A found candidate that core
                    // never received the bytes of is recorded by its digest
                    // so the broker can retire it.
                    if to == RotationState::Failed && r.candidate != [0; 32] {
                        self.candidate = r.candidate;
                    }
                    self.unknown = None;
                }
            }
            None => {
                let ok = match (from, to) {
                    (RotationState::CanaryPassed, RotationState::Active) => {
                        self.activated = true;
                        self.activated_at = r.time;
                        true
                    }
                    // A human abort, or a restart's settled unknown.
                    (f, RotationState::Failed) if self.abortable_state(f) => true,
                    // An operator clears a job whose retire attempts ran out.
                    (RotationState::RetireExhausted, RotationState::RetireCleared) => true,
                    // The recorded retirement of a failed job's candidate.
                    (RotationState::Failed, RotationState::Failed) => true,
                    _ => false,
                };
                if !ok {
                    return Err(BAD);
                }
            }
        }
        if to == RotationState::Failed && from != RotationState::Failed {
            self.failed_from = Some(from);
        }
        if to == RotationState::Staged {
            self.candidate = r.candidate;
        }
        if r.provider_status != 0 {
            self.provider_status = r.provider_status;
        }
        self.state = to;
        self.deadline = r.deadline;
        self.policy_epoch = r.policy_epoch;
        Ok(())
    }

    fn retire_status(&self) -> RetireStatus {
        if !self.activated {
            return RetireStatus::NotAttempted;
        }
        match self.provider_status {
            REVOKE_CONFIRMED if self.state == RotationState::Complete => RetireStatus::Retired,
            REVOKE_CONFIRMED => RetireStatus::BlockedByLeases,
            REVOKE_PENDING => RetireStatus::Pending,
            REVOKE_FAILED => RetireStatus::Failed,
            REVOKE_UNSUPPORTED => RetireStatus::Unsupported,
            REVOKE_RESIDUAL => RetireStatus::Residual,
            _ => RetireStatus::NotAttempted,
        }
    }

    fn abortable_state(&self, f: RotationState) -> bool {
        matches!(
            f,
            RotationState::Requested
                | RotationState::Staged
                | RotationState::CanaryPassed
                | RotationState::OutcomeUnknown
        )
    }

    fn view(&self, id: [u8; 16]) -> RotationJobView {
        RotationJobView {
            job_id: id,
            path: self.path.clone(),
            identity: self.identity.clone(),
            lease: self.lease,
            state: self.state,
            old_version: self.old_version,
            new_version: self.new_version,
            activated: self.activated,
            rotated: self.state == RotationState::Complete,
            candidate: self.candidate,
            issued_version: if self.activated {
                self.new_version
            } else {
                self.old_version
            },
            old_retiring: self.activated && self.state != RotationState::Complete,
            provider_status: self.provider_status,
            cleanup_unconfirmed: !self.activated
                && (self.candidate != [0; 32]
                    || self.unknown.is_some_and(|u| u.0 == RotationStep::Stage))
                && matches!(
                    self.state,
                    RotationState::Failed | RotationState::OutcomeUnknown
                )
                && self.provider_status != REVOKE_CONFIRMED,
            retire_status: self.retire_status(),
            retire_attempts: self.retire_attempts,
            in_flight: self.pending.map(|p| p.0),
            failed_from: self.failed_from,
            actor_uid: self.actor,
            policy_epoch: self.policy_epoch,
            started: self.started,
            deadline: self.deadline,
            overlap_secs: self.overlap_secs,
        }
    }
}

fn rf(f: RotationFault) -> Refusal {
    Refusal::Rotation(f)
}

fn status_code(o: RevokeOutcome) -> u8 {
    match o {
        RevokeOutcome::Confirmed => REVOKE_CONFIRMED,
        RevokeOutcome::Pending => REVOKE_PENDING,
        RevokeOutcome::Unsupported => REVOKE_UNSUPPORTED,
        RevokeOutcome::Failed => REVOKE_FAILED,
        RevokeOutcome::Residual => REVOKE_RESIDUAL,
    }
}

impl Replay {
    pub(super) fn apply_rotation(&mut self, event: &Event) -> Result<(), JournalError> {
        let Event::RotationStep {
            time,
            job_id,
            operation_id,
            identity,
            path,
            actor_uid,
            intent,
            state,
            old_version,
            new_version,
            policy_epoch,
            deadline,
            provider_status,
            lease,
            candidate,
            vault,
            overlap_secs,
        } = event
        else {
            return Ok(());
        };
        if let Some((kind, counter, hash)) = vault {
            let ok = matches!(
                (*kind, self.vault),
                (
                    journal::VAULT_ROTATION_STAGE
                        | journal::VAULT_ROTATION_ACTIVATE
                        | journal::VAULT_ROTATION_ERASE,
                    Some((prev, _))
                ) if *counter == prev + 1
            );
            if !ok {
                return Err(corrupt("rotation vault commit out of order"));
            }
            self.vault = Some((*counter, *hash));
        }
        let rec = StepRec {
            time: *time,
            job_id: *job_id,
            operation_id: *operation_id,
            identity: identity.clone(),
            path: path.clone(),
            actor_uid: *actor_uid,
            intent: *intent,
            state: *state,
            old_version: *old_version,
            new_version: *new_version,
            policy_epoch: *policy_epoch,
            deadline: *deadline,
            provider_status: *provider_status,
            lease: *lease,
            candidate: *candidate,
            vault: *vault,
            overlap_secs: *overlap_secs,
        };
        match self.rotations.get_mut(job_id) {
            Some(job) => job.apply(&rec).map_err(corrupt)?,
            None => {
                if *intent != 0 || *state != RotationState::Requested as u8 {
                    return Err(corrupt("rotation step for unknown job"));
                }
                if self.rotations.len() >= MAX_ROTATION_JOBS {
                    return Err(corrupt("too many rotation jobs"));
                }
                if self.rotations.values().any(|j| j.path == *path && j.live()) {
                    return Err(corrupt("two rotation jobs in flight for one secret"));
                }
                self.rotations.insert(*job_id, new_job(&rec));
            }
        }
        Ok(())
    }

    /// An effect whose intent has no settling record at the end of the
    /// journal is an outcome nobody knows. Nothing retries it.
    pub(super) fn settle_rotations(&mut self) {
        for j in self.rotations.values_mut() {
            if let Some((effect, op, _)) = j.pending.take() {
                j.state = RotationState::OutcomeUnknown;
                // A lost inspect leaves the effect it asked about unknown.
                if effect != RotationStep::Inspect {
                    j.unknown = Some((effect, op));
                }
            }
        }
    }
}

fn new_job(r: &StepRec) -> Job {
    Job {
        identity: r.identity.clone(),
        path: r.path.clone(),
        lease: (r.lease != [0; 16]).then_some(r.lease),
        actor: r.actor_uid,
        started: r.time,
        state: RotationState::Requested,
        old_version: r.old_version,
        new_version: r.new_version,
        policy_epoch: r.policy_epoch,
        deadline: r.deadline,
        candidate: [0; 32],
        provider_status: 0,
        pending: None,
        failed_from: None,
        activated: false,
        unknown: None,
        activated_at: 0,
        retire_attempts: 0,
        overlap_secs: r.overlap_secs,
    }
}

impl Inner {
    #[cfg(test)]
    fn defeat_rotation_journal(&self) -> bool {
        self.cfg.defeat_rotation_journal
    }

    #[cfg(not(test))]
    fn defeat_rotation_journal(&self) -> bool {
        false
    }

    /// Test-only: `rotation_start` skips the administrator and `Rotate`
    /// policy check, for the defeat run of `tests/rotation_process.rs`.
    #[cfg(any(test, feature = "test-defeat-rotation-policy"))]
    fn defeat_rotation_policy(&self) -> bool {
        self.cfg.defeat_rotation_policy
    }

    #[cfg(not(any(test, feature = "test-defeat-rotation-policy")))]
    fn defeat_rotation_policy(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn defeat_rotation_canary(&self) -> bool {
        self.cfg.defeat_rotation_canary
    }

    fn commit_rotation(
        &mut self,
        uid: u32,
        rec: StepRec,
        job: Option<Job>,
    ) -> Result<Job, Refusal> {
        self.commit_rotation_with(uid, rec, job, None)
    }

    /// An administrator, undenied, whom typed policy lets rotate `path`.
    /// Returns the policy epoch. The refusal is audited.
    fn rotation_request(uid: u32, path: &str, tier: u8) -> policy::Request {
        policy::Request {
            action: policy::Action::Rotate,
            uid,
            path: path.to_string(),
            tier,
            assurance: 0,
            local_lifetime_secs: 1,
            upstream_lifetime_secs: None,
            scopes: Default::default(),
            destination: None,
            delivery_mode: DeliveryMode::CcsdProxy,
        }
    }

    /// The longest overlap cap a start for `path` may carry: the operator's
    /// maximum, or the smaller cap a `Rotate` rule sets.
    fn overlap_bound(&self, uid: u32, path: &str, tier: u8) -> u64 {
        let rule = self
            .policy
            .as_ref()
            .and_then(|p| p.rotation_overlap_cap(&Self::rotation_request(uid, path, tier)));
        rule.map_or(self.cfg.max_rotation_overlap_secs, |r| {
            r.min(self.cfg.max_rotation_overlap_secs)
        })
    }

    fn authorize_rotation(
        &mut self,
        uid: u32,
        job: [u8; 16],
        path: &str,
        tier: u8,
    ) -> Result<u64, Refusal> {
        let action = AuditAction::RotationStep;
        if !self.cfg.admins.contains(&uid) {
            return self.refuse(uid, action, job, Refusal::Unauthorized);
        }
        if self.is_denied(&Scope::Principal(uid)) || self.is_denied(&Scope::Store) {
            return self.refuse(uid, action, job, Refusal::Denied);
        }
        // Tier 2 needs the ceremony: the roster and the quorum key. Until
        // both are configured every Tier 2 path is refused by name.
        if tier >= 2 && self.tier2_quorum().is_none() {
            return self.refuse(uid, action, job, rf(RotationFault::TierNotSupported));
        }
        let Some(policy) = self.policy.as_ref() else {
            return self.refuse(uid, action, job, Refusal::NoPolicy);
        };
        let request = Self::rotation_request(uid, path, tier);
        let epoch = policy.policy_epoch;
        if let Err(d) = policy.evaluate(&request) {
            return self.refuse(uid, action, job, Refusal::Policy(d));
        }
        Ok(epoch)
    }
}

impl Runtime {
    /// Starts the rotation job of the secret at `path`. `lease` names the
    /// incident lease the job answers, which must be on the rotation queue.
    /// `deadline_secs` bounds the whole job. `overlap_secs` is the overlap cap
    /// (ADR 0007): at most `Config::max_rotation_overlap_secs`, and at most the
    /// smaller cap a `Rotate` rule sets. Zero or over the bound is refused.
    pub fn rotation_start(
        &self,
        actor_uid: u32,
        path: &str,
        lease: Option<[u8; 16]>,
        deadline_secs: u64,
        overlap_secs: u64,
    ) -> Result<RotationJobView, Refusal> {
        let mut g = self.guard()?;
        let job_id = random16()?;
        g.start_locked(
            actor_uid,
            path,
            lease,
            deadline_secs,
            overlap_secs,
            job_id,
            false,
        )
    }
}

impl Inner {
    /// The body of `rotation_start`. `quorum_ok` is set only by a verified
    /// quorum bundle for this start (`rotation_quorum.rs`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_locked(
        &mut self,
        actor_uid: u32,
        path: &str,
        lease: Option<[u8; 16]>,
        deadline_secs: u64,
        overlap_secs: u64,
        job_id: [u8; 16],
        quorum_ok: bool,
    ) -> Result<RotationJobView, Refusal> {
        let g = self;
        g.require_normal()?;
        g.vault_ready()?;
        let now = g.now()?;
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .map(|e| (e.tier, e.version, e.provider.clone()));
        let Some((tier, version, identity)) = found else {
            let r = Refusal::Vault(VaultFault::NoSuchSecret);
            // Not an administrator: do not say whether the secret exists.
            if !g.cfg.admins.contains(&actor_uid) {
                return g.refuse(
                    actor_uid,
                    AuditAction::RotationStep,
                    job_id,
                    Refusal::Unauthorized,
                );
            }
            return g.refuse(actor_uid, AuditAction::RotationStep, job_id, r);
        };
        let epoch = if g.defeat_rotation_policy() {
            g.policy.as_ref().map_or(0, |p| p.policy_epoch)
        } else {
            g.authorize_rotation(actor_uid, job_id, path, tier)?
        };
        // A Tier 2 job starts only with a quorum bundle for this start.
        if tier >= 2 && !quorum_ok && !g.defeat_tier2_single_admin() {
            return g.refuse(
                actor_uid,
                AuditAction::RotationStep,
                job_id,
                Refusal::QuorumRequired,
            );
        }
        let action = AuditAction::RotationStep;
        if !g.cfg.rotation_providers.contains(&identity) {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::Unsupported));
        }
        if deadline_secs == 0 || deadline_secs > MAX_ROTATION_JOB_SECS {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::BadDeadline));
        }
        if overlap_secs == 0 {
            return g.refuse(
                actor_uid,
                action,
                job_id,
                rf(RotationFault::OverlapCapMissing),
            );
        }
        if overlap_secs > g.overlap_bound(actor_uid, path, tier) {
            return g.refuse(
                actor_uid,
                action,
                job_id,
                rf(RotationFault::OverlapCapTooLarge),
            );
        }
        if let Some(l) = lease {
            if !g.incidents.values().any(|i| i.lease == Some(l)) {
                return g.refuse(actor_uid, action, job_id, rf(RotationFault::UnknownLease));
            }
        }
        if g.rotations.values().any(|j| j.path == path && j.live()) {
            return g.refuse(
                actor_uid,
                action,
                job_id,
                rf(RotationFault::ConcurrentRotation),
            );
        }
        if g.rotations.len() >= MAX_ROTATION_JOBS {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::TooManyJobs));
        }
        let rec = StepRec {
            time: now,
            job_id,
            operation_id: [0; 16],
            identity,
            path: path.to_string(),
            actor_uid,
            intent: 0,
            state: RotationState::Requested as u8,
            old_version: version,
            new_version: version + 1,
            policy_epoch: epoch,
            deadline: now.saturating_add(deadline_secs),
            provider_status: 0,
            lease: lease.unwrap_or([0; 16]),
            candidate: [0; 32],
            vault: None,
            overlap_secs,
        };
        let job = g.commit_rotation(actor_uid, rec, None)?;
        Ok(job.view(job_id))
    }
}

impl Runtime {
    /// A human asks for the next step. A provider effect returns the order the
    /// broker carries out, and its intent is durable before this returns.
    pub fn rotation_advance(
        &self,
        actor_uid: u32,
        job_id: [u8; 16],
        step: RotationStep,
    ) -> Result<RotationAdvance, Refusal> {
        let mut g = self.guard()?;
        g.advance_locked(actor_uid, job_id, step, false)
    }
}

impl Inner {
    /// The body of `rotation_advance`. `quorum_ok` is set only by a verified
    /// quorum bundle for this step (`rotation_quorum.rs`).
    pub(super) fn advance_locked(
        &mut self,
        actor_uid: u32,
        job_id: [u8; 16],
        step: RotationStep,
        quorum_ok: bool,
    ) -> Result<RotationAdvance, Refusal> {
        let g = self;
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
        // A Tier 2 activation and retirement need a quorum bundle each.
        if tier >= 2
            && matches!(step, RotationStep::Activate | RotationStep::Retire)
            && !quorum_ok
            && !g.defeat_tier2_single_admin()
        {
            return g.refuse(actor_uid, action, job_id, Refusal::QuorumRequired);
        }
        if job.pending.is_some() {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::StepPending));
        }
        let ok = match step {
            RotationStep::Stage => job.state == RotationState::Requested,
            RotationStep::Canary => job.state == RotationState::Staged,
            RotationStep::Activate => job.state == RotationState::CanaryPassed,
            RotationStep::Retire => {
                matches!(job.state, RotationState::Active | RotationState::Retiring)
            }
            // Reconcile is its own call: an advance never inspects.
            RotationStep::Inspect => false,
        };
        if step == RotationStep::Retire && job.state == RotationState::OutcomeUnknown {
            // Never an automatic retry of an effect nobody knows the outcome
            // of: reconcile asks the provider first.
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::RetryForbidden));
        }
        if !ok {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::BadState));
        }
        if step == RotationStep::Retire && job.retire_attempts >= MAX_RETIRE_ATTEMPTS {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::RetryExhausted));
        }
        if now > job.deadline && step != RotationStep::Retire {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::Late));
        }
        let mut rec = StepRec {
            time: now,
            job_id,
            operation_id: random16()?,
            identity: job.identity.clone(),
            path: job.path.clone(),
            actor_uid,
            intent: step as u8,
            state: job.state as u8,
            old_version: job.old_version,
            new_version: job.new_version,
            policy_epoch: epoch,
            deadline: now + ROTATION_STEP_DEADLINE_SECS,
            provider_status: 0,
            lease: job.lease.unwrap_or([0; 16]),
            candidate: job.candidate,
            vault: None,
            overlap_secs: job.overlap_secs,
        };
        if step == RotationStep::Activate {
            if let Some(short) = g.overlap_shortfall(&job, now) {
                return g.refuse(actor_uid, action, job_id, Refusal::OverlapShort(short));
            }
            rec.intent = 0;
            rec.operation_id = [0; 16];
            rec.state = RotationState::Active as u8;
            rec.deadline = job.deadline;
            g.commit_rotation(actor_uid, rec, Some(job))?;
            return Ok(RotationAdvance::Activated);
        }
        if step == RotationStep::Retire {
            rec.state = RotationState::Retiring as u8;
        }
        let call = RotationCall {
            job_id,
            operation_id: rec.operation_id,
            identity: job.identity.clone(),
            path: job.path.clone(),
            old_version: job.old_version,
            new_version: job.new_version,
            candidate: job.candidate,
            target: RetireTarget::Old,
            deadline: rec.deadline,
        };
        g.commit_rotation(actor_uid, rec, Some(job))?;
        Ok(RotationAdvance::Order(call))
    }
}

impl Runtime {
    /// The broker's secret-free account of the effect in flight. Only the
    /// broker configured for the job's provider may report. A report after
    /// the effect's deadline is recorded as `outcome_unknown` and refused.
    pub fn rotation_report(
        &self,
        broker_uid: u32,
        job_id: [u8; 16],
        report: RotationReport,
    ) -> Result<RotationJobView, Refusal> {
        self.report_inner(broker_uid, job_id, report, None)
    }

    /// The broker's stage report with the candidate's bytes. Core seals them
    /// as a non-issuing vault candidate in the same journal record that
    /// settles the job `staged`. Only the job's provider broker may send it,
    /// and only while its stage effect is in flight. A late or ambiguous
    /// report drops the bytes. `handle` is the digest of the provider handle.
    pub fn rotation_report_candidate(
        &self,
        broker_uid: u32,
        job_id: [u8; 16],
        handle: [u8; 32],
        secret: SecretBytes,
    ) -> Result<RotationJobView, Refusal> {
        self.report_inner(
            broker_uid,
            job_id,
            RotationReport::Staged { candidate: handle },
            Some(secret),
        )
    }

    fn report_inner(
        &self,
        broker_uid: u32,
        job_id: [u8; 16],
        report: RotationReport,
        secret: Option<SecretBytes>,
    ) -> Result<RotationJobView, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let now = g.now()?;
        let action = AuditAction::RotationStep;
        let Some(job) = g.rotations.get(&job_id).cloned() else {
            return g.refuse(broker_uid, action, job_id, Refusal::Unauthorized);
        };
        if g.cfg.brokers.get(&broker_uid) != Some(&job.identity) {
            return g.refuse(broker_uid, action, job_id, Refusal::Unauthorized);
        }
        let Some((effect, op, step_deadline)) = job.pending else {
            return g.refuse(
                broker_uid,
                action,
                job_id,
                rf(RotationFault::UnexpectedReport),
            );
        };
        let unknown_effect = job.unknown.map(|u| u.0);
        let matches_effect = matches!(
            (effect, report),
            (
                _,
                RotationReport::Unsupported | RotationReport::Failed | RotationReport::Ambiguous
            ) | (RotationStep::Stage, RotationReport::Staged { .. })
                | (
                    RotationStep::Canary,
                    RotationReport::CanaryPassed | RotationReport::CanaryFailed
                )
                | (RotationStep::Retire, RotationReport::Retired(_))
                | (
                    RotationStep::Inspect,
                    RotationReport::InspectFound { .. }
                        | RotationReport::InspectNotFound
                        | RotationReport::InspectUnknown
                )
        ) || (effect == RotationStep::Inspect
            && unknown_effect == Some(RotationStep::Stage)
            && matches!(report, RotationReport::Staged { .. }));
        if !matches_effect {
            return g.refuse(
                broker_uid,
                action,
                job_id,
                rf(RotationFault::UnexpectedReport),
            );
        }
        let late = now > step_deadline;
        #[cfg(test)]
        let report = if g.defeat_rotation_canary() && report == RotationReport::CanaryFailed {
            RotationReport::CanaryPassed
        } else {
            report
        };
        let mut provider_status = 0;
        let mut to = if late {
            RotationState::OutcomeUnknown
        } else {
            match (effect, report) {
                (RotationStep::Inspect, r) => {
                    let (to, status) = inspect_settles(unknown_effect, r);
                    provider_status = status;
                    to
                }
                (_, RotationReport::Ambiguous) => RotationState::OutcomeUnknown,
                // The old version is not retired: the job stays `retiring`.
                (RotationStep::Retire, RotationReport::Unsupported) => {
                    provider_status = REVOKE_UNSUPPORTED;
                    RotationState::Retiring
                }
                (RotationStep::Retire, RotationReport::Failed) => {
                    provider_status = REVOKE_FAILED;
                    RotationState::Retiring
                }
                (_, RotationReport::Unsupported | RotationReport::Failed) => RotationState::Failed,
                (RotationStep::Stage, RotationReport::Staged { candidate }) => {
                    // No handle digest: the candidate could never be matched
                    // or retired. Fail closed.
                    if candidate == [0; 32] {
                        RotationState::OutcomeUnknown
                    } else {
                        RotationState::Staged
                    }
                }
                (RotationStep::Canary, RotationReport::CanaryPassed) => RotationState::CanaryPassed,
                (RotationStep::Canary, RotationReport::CanaryFailed) => RotationState::Failed,
                (RotationStep::Retire, RotationReport::Retired(o)) => {
                    provider_status = status_code(o);
                    match o {
                        RevokeOutcome::Confirmed => RotationState::Complete,
                        RevokeOutcome::Pending => RotationState::Retiring,
                        RevokeOutcome::Unsupported
                        | RevokeOutcome::Failed
                        | RevokeOutcome::Residual => RotationState::Retiring,
                    }
                }
                _ => {
                    return g.refuse(
                        broker_uid,
                        action,
                        job_id,
                        rf(RotationFault::UnexpectedReport),
                    )
                }
            }
        };
        // The provider retired the old root, and a lease or token drawn on it
        // may still be live: the job is not complete until none is.
        let blocked = to == RotationState::Complete && g.old_version_leases_outstanding(&job, now);
        if blocked {
            to = RotationState::Retiring;
        }
        // The last attempt ended without a confirmed, complete retire: the job
        // ends in a named state an operator clears, never a sixth refusal.
        // `job.retire_attempts` already counts this effect's journaled intent.
        let retire_settled = effect == RotationStep::Retire
            || (effect == RotationStep::Inspect && unknown_effect == Some(RotationStep::Retire));
        if to == RotationState::Retiring
            && retire_settled
            && job.retire_attempts >= MAX_RETIRE_ATTEMPTS
        {
            to = RotationState::RetireExhausted;
        }
        let candidate = match report {
            RotationReport::Staged { candidate } => candidate,
            // Only a stage's found candidate has a digest to record.
            RotationReport::InspectFound { candidate }
                if unknown_effect == Some(RotationStep::Stage) =>
            {
                candidate
            }
            _ => job.candidate,
        };
        // A settled stage needs the bytes: without them the candidate could
        // never be issued, so no job may claim it is staged. A canary that an
        // inspect returns to `staged` already has its bytes in the vault.
        let bytes_needed = to == RotationState::Staged
            && !matches!(
                report,
                RotationReport::InspectFound { .. } | RotationReport::InspectNotFound
            );
        if bytes_needed && secret.as_ref().is_none_or(|s| s.is_empty()) {
            return g.refuse(broker_uid, action, job_id, rf(RotationFault::NoCandidate));
        }
        g.log_candidate_for_defeat(secret.as_ref());
        let rec = StepRec {
            time: now,
            job_id,
            operation_id: op,
            identity: job.identity.clone(),
            path: job.path.clone(),
            actor_uid: broker_uid,
            intent: 0,
            state: to as u8,
            old_version: job.old_version,
            new_version: job.new_version,
            policy_epoch: g
                .policy
                .as_ref()
                .map_or(job.policy_epoch, |p| p.policy_epoch),
            deadline: job.deadline,
            provider_status,
            lease: job.lease.unwrap_or([0; 16]),
            candidate,
            vault: None,
            overlap_secs: job.overlap_secs,
        };
        let next = g.commit_rotation_with(broker_uid, rec, Some(job), secret.as_ref())?;
        if late {
            return Err(rf(RotationFault::Late));
        }
        if blocked {
            return Err(rf(RotationFault::LeasesOutstanding));
        }
        Ok(next.view(job_id))
    }

    /// The broker's account of retiring a failed job's candidate. It never
    /// changes the state: the job stays `failed`.
    pub fn rotation_record_cleanup(
        &self,
        broker_uid: u32,
        job_id: [u8; 16],
        outcome: RevokeOutcome,
    ) -> Result<RotationJobView, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let now = g.now()?;
        let action = AuditAction::RotationStep;
        let Some(job) = g.rotations.get(&job_id).cloned() else {
            return g.refuse(broker_uid, action, job_id, Refusal::Unauthorized);
        };
        if g.cfg.brokers.get(&broker_uid) != Some(&job.identity) {
            return g.refuse(broker_uid, action, job_id, Refusal::Unauthorized);
        }
        if job.state != RotationState::Failed || job.candidate == [0; 32] || job.activated {
            return g.refuse(broker_uid, action, job_id, rf(RotationFault::BadState));
        }
        let rec = StepRec {
            time: now,
            job_id,
            operation_id: [0; 16],
            identity: job.identity.clone(),
            path: job.path.clone(),
            actor_uid: broker_uid,
            intent: 0,
            state: RotationState::Failed as u8,
            old_version: job.old_version,
            new_version: job.new_version,
            policy_epoch: job.policy_epoch,
            deadline: job.deadline,
            provider_status: status_code(outcome),
            lease: job.lease.unwrap_or([0; 16]),
            candidate: job.candidate,
            vault: None,
            overlap_secs: job.overlap_secs,
        };
        let next = g.commit_rotation(broker_uid, rec, Some(job))?;
        Ok(next.view(job_id))
    }

    /// A human aborts a job that has not activated the candidate. The
    /// candidate, if one exists, is not retired by this call: the view says
    /// `cleanup_unconfirmed` until the broker records its retirement.
    pub fn rotation_abort(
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
        if job.state == RotationState::RetireExhausted {
            // The operator's clear of an exhausted retire: one audited record.
            let rec = StepRec {
                time: now,
                job_id,
                operation_id: [0; 16],
                identity: job.identity.clone(),
                path: job.path.clone(),
                actor_uid,
                intent: 0,
                state: RotationState::RetireCleared as u8,
                old_version: job.old_version,
                new_version: job.new_version,
                policy_epoch: epoch,
                deadline: job.deadline,
                provider_status: 0,
                lease: job.lease.unwrap_or([0; 16]),
                candidate: job.candidate,
                vault: None,
                overlap_secs: job.overlap_secs,
            };
            let next = g.commit_rotation(actor_uid, rec, Some(job))?;
            return Ok(next.view(job_id));
        }
        if job.activated || job.state.terminal() {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::NotAbortable));
        }
        if let Some((_, _, step_deadline)) = job.pending {
            if now <= step_deadline {
                return g.refuse(actor_uid, action, job_id, rf(RotationFault::StepPending));
            }
        }
        if !job.abortable() && job.pending.is_none() {
            return g.refuse(actor_uid, action, job_id, rf(RotationFault::NotAbortable));
        }
        let op = job.pending.map_or([0; 16], |p| p.1);
        let rec = StepRec {
            time: now,
            job_id,
            operation_id: op,
            identity: job.identity.clone(),
            path: job.path.clone(),
            actor_uid,
            intent: 0,
            state: RotationState::Failed as u8,
            old_version: job.old_version,
            new_version: job.new_version,
            policy_epoch: epoch,
            deadline: job.deadline,
            provider_status: 0,
            lease: job.lease.unwrap_or([0; 16]),
            candidate: job.candidate,
            vault: None,
            overlap_secs: job.overlap_secs,
        };
        let next = g.commit_rotation(actor_uid, rec, Some(job))?;
        Ok(next.view(job_id))
    }

    /// Every job, for an administrator, a responder or a monitor.
    pub fn rotation_jobs(&self, uid: u32) -> Result<Vec<RotationJobView>, Refusal> {
        let g = self.guard()?;
        if !g.may_see_fingerprints(uid) && !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let mut out: Vec<RotationJobView> = g.rotations.iter().map(|(id, j)| j.view(*id)).collect();
        out.sort_by_key(|v| (v.started, v.job_id));
        Ok(out)
    }

    pub fn rotation_job(&self, uid: u32, job_id: [u8; 16]) -> Result<RotationJobView, Refusal> {
        #[allow(unused_mut)]
        let mut g = self.guard()?;
        if !g.may_see_fingerprints(uid) && !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        // Test-only defeat: the overlap ending retires the old version by
        // itself. Core has no such path outside tests: only an operator's
        // retire moves an active job on.
        #[cfg(test)]
        if g.cfg.defeat_rotation_auto_retire {
            let ended = g.rotations.get(&job_id).is_some_and(|j| {
                j.state == RotationState::Active
                    && g.now().is_ok_and(|n| n >= j.activated_at + j.overlap_secs)
            });
            if ended {
                let actor = g.rotations[&job_id].actor;
                let _ = g.advance_locked(actor, job_id, RotationStep::Retire, false);
            }
        }
        g.rotations
            .get(&job_id)
            .map(|j| j.view(job_id))
            .ok_or(rf(RotationFault::UnknownJob))
    }

    /// The provider effects the broker at `broker_uid` must carry out: every
    /// job of its provider identity with an effect whose intent is journaled
    /// and not settled, and every failed job whose candidate was never
    /// retired (the cleanup after a failed canary or an abort). Digests and
    /// versions only. A broker that is not the configured broker of any
    /// provider is refused.
    pub fn rotation_orders(&self, broker_uid: u32) -> Result<Vec<RotationOrder>, Refusal> {
        let g = self.guard()?;
        let Some(identity) = g.cfg.brokers.get(&broker_uid) else {
            return Err(Refusal::Unauthorized);
        };
        let mut out: Vec<(u64, RotationOrder)> = Vec::new();
        for (id, j) in g.rotations.iter().filter(|(_, j)| &j.identity == identity) {
            let call = |op: [u8; 16], deadline: u64, target: RetireTarget| RotationCall {
                job_id: *id,
                operation_id: op,
                identity: j.identity.clone(),
                path: j.path.clone(),
                old_version: j.old_version,
                new_version: j.new_version,
                candidate: j.candidate,
                target,
                deadline,
            };
            if let Some((step, op, deadline)) = j.pending {
                out.push((
                    j.started,
                    RotationOrder {
                        step,
                        call: call(op, deadline, RetireTarget::Old),
                        inspect_of: (step == RotationStep::Inspect)
                            .then(|| j.unknown.map(|u| u.0))
                            .flatten(),
                    },
                ));
            } else if j.state == RotationState::Failed
                && !j.activated
                && j.candidate != [0; 32]
                && j.provider_status == 0
            {
                out.push((
                    j.started,
                    RotationOrder {
                        step: RotationStep::Retire,
                        call: call([0; 16], j.deadline, RetireTarget::Candidate),
                        inspect_of: None,
                    },
                ));
            }
        }
        out.sort_by_key(|(t, o)| (*t, o.call.job_id));
        Ok(out.into_iter().map(|(_, o)| o).collect())
    }

    /// The job that answers `lease`, the newest if there were several.
    pub(super) fn job_for_lease(g: &Inner, lease: &[u8; 16]) -> Option<[u8; 16]> {
        g.rotations
            .iter()
            .filter(|(_, j)| j.lease.as_ref() == Some(lease))
            .max_by_key(|(id, j)| (j.started, **id))
            .map(|(id, _)| *id)
    }
}

#[path = "rotation_vault.rs"]
mod vault_step;

#[path = "rotation_quorum.rs"]
mod quorum_step;
pub(super) use quorum_step::quorum_payload_job;
pub use quorum_step::{QuorumStep, RotationApprovalSpec};

#[path = "rotation_reconcile.rs"]
mod reconcile_step;

#[path = "rotation_retire.rs"]
mod retire_step;
#[path = "rotation_schedule.rs"]
mod schedule_step;
pub use reconcile_step::{inspect_report, reconcile_with_adapter, InspectAnswer};
pub use retire_step::{OutstandingLease, OverlapShortfall};
pub(crate) use schedule_step::LastTick;
pub use schedule_step::{
    adapter_coverage, AdapterCoverage, RotationSchedule, ScheduleAction, ScheduleFault,
    ScheduleOutcome, ScheduleView, MAX_SCHEDULES, MAX_SCHEDULE_INTERVAL_SECS, MAX_SCHEDULE_RETRIES,
    MIN_SCHEDULE_INTERVAL_SECS,
};

/// The state an inspect's report proves, and the provider status to record.
/// Core never retries an effect: every answer but a definite one leaves the
/// job `outcome_unknown`.
fn inspect_settles(unknown: Option<RotationStep>, report: RotationReport) -> (RotationState, u8) {
    use RotationState as S;
    use RotationStep as E;
    let none = 0;
    match (unknown, report) {
        // The candidate exists and core holds its bytes: staged.
        (Some(E::Stage), RotationReport::Staged { candidate }) if candidate != [0; 32] => {
            (S::Staged, none)
        }
        // The candidate exists and core has no bytes for it: it can never be
        // issued, so the job fails and the broker retires it.
        (Some(E::Stage), RotationReport::InspectFound { candidate }) if candidate != [0; 32] => {
            (S::Failed, none)
        }
        (Some(E::Stage), RotationReport::InspectNotFound) => (S::Failed, none),
        // A canary is a non-destructive check and an inspect proves no pass:
        // whatever the provider answers, the candidate is staged again and a
        // human runs the canary again.
        (
            Some(E::Canary),
            RotationReport::InspectFound { .. } | RotationReport::InspectNotFound,
        ) => (S::Staged, none),
        (Some(E::Retire), RotationReport::InspectFound { .. }) => {
            (S::Complete, status_code(RevokeOutcome::Confirmed))
        }
        (Some(E::Retire), RotationReport::InspectNotFound) => (S::Retiring, none),
        _ => (S::OutcomeUnknown, none),
    }
}

/// Broker-side stand-in that runs one step against `adapter`: core orders it,
/// the adapter acts, the broker reports. Core never calls an adapter. After a
/// failed canary it retires the candidate and records the result.
pub fn rotate_step_with_adapter(
    rt: &Runtime,
    adapter: &dyn ProviderAdapter,
    actor_uid: u32,
    broker_uid: u32,
    job_id: [u8; 16],
    step: RotationStep,
) -> Result<RotationJobView, Refusal> {
    let call = match rt.rotation_advance(actor_uid, job_id, step)? {
        RotationAdvance::Activated => return rt.rotation_job(actor_uid, job_id),
        RotationAdvance::Order(c) => c,
    };
    let report = match step {
        RotationStep::Stage => match adapter.stage_rotation(&call) {
            StageOutcome::Staged { candidate, secret } => {
                // The one path the bytes take to core, as over the wire.
                return rt.rotation_report_candidate(broker_uid, job_id, candidate, secret);
            }
            StageOutcome::Unsupported => RotationReport::Unsupported,
            StageOutcome::Failed => RotationReport::Failed,
            StageOutcome::Ambiguous => RotationReport::Ambiguous,
        },
        RotationStep::Canary => match adapter.canary(&call) {
            CanaryOutcome::Passed => RotationReport::CanaryPassed,
            CanaryOutcome::Failed => RotationReport::CanaryFailed,
            CanaryOutcome::Unsupported => RotationReport::Unsupported,
            CanaryOutcome::Ambiguous => RotationReport::Ambiguous,
        },
        RotationStep::Retire => RotationReport::Retired(adapter.retire(&call)),
        RotationStep::Activate | RotationStep::Inspect => {
            unreachable!("not a provider effect an advance orders")
        }
    };
    let view = rt.rotation_report(broker_uid, job_id, report)?;
    if step == RotationStep::Canary
        && matches!(
            report,
            RotationReport::CanaryFailed | RotationReport::Failed
        )
        && view.state == RotationState::Failed
    {
        let mut c = call;
        c.target = RetireTarget::Candidate;
        c.candidate = view.candidate;
        let o = adapter.retire(&c);
        return rt.rotation_record_cleanup(broker_uid, job_id, o);
    }
    Ok(view)
}

#[cfg(test)]
#[path = "rotation_tests.rs"]
mod tests;
