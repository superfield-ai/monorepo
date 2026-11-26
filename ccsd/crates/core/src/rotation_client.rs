//! The clients of core's rotation messages (ADR 0007, wire types 102 to 110).
//!
//! Two callers use them.
//!
//! * `ccsd-ctl rotation ...` is the administrator's command. It sends
//!   [`ProviderClient::rotation_start`] and the calls beside it as the
//!   caller's own kernel UID, and prints [`display_job`].
//! * The provider broker polls its orders and reports with
//!   [`RotationCarrier::carry_out`]. The broker calls the adapter's
//!   `stage_rotation`, `canary` or `retire` and sends a secret-free
//!   [`p::Message::RotationReport`]. A staged candidate goes in
//!   [`p::Message::RotationCandidate`], the one message that carries the new
//!   root's bytes (redacted `SecretBytes`). A cut connection or a timeout at the
//!   provider is an `Ambiguous` outcome, never `Failed`: the adapter's own
//!   answer is carried as it is, and a broker that cannot reach core reports
//!   nothing, so core settles the job `outcome_unknown` at its deadline.
//!
//! Nothing here holds a secret or a provider handle. A candidate is shown as
//! a short digest prefix and never in full.

use ccsd_protocol::{self as p, rotation_wire as w, Message};

use crate::provider::{
    CanaryOutcome, ProviderAdapter, RetireTarget, RevokeOutcome, RotationCall, StageOutcome,
};
use crate::provider_client::{ProviderClient, WireError};

fn revoke_code(o: RevokeOutcome) -> u8 {
    match o {
        RevokeOutcome::Confirmed => p::PROVIDER_REVOKE_CONFIRMED,
        RevokeOutcome::Pending => p::PROVIDER_REVOKE_PENDING,
        RevokeOutcome::Unsupported => p::PROVIDER_REVOKE_UNSUPPORTED,
        RevokeOutcome::Failed => p::PROVIDER_REVOKE_FAILED,
        RevokeOutcome::Residual => p::PROVIDER_REVOKE_RESIDUAL,
    }
}

fn job_of(reply: Message) -> Result<w::RotationJobWire, WireError> {
    match reply {
        Message::RotationJob { job } => Ok(job),
        _ => Err(WireError::Unexpected),
    }
}

/// The administrator's calls. Core decides from the socket's kernel peer UID.
impl ProviderClient {
    pub fn rotation_start(
        &self,
        path: &str,
        lease: Option<[u8; 16]>,
        deadline_secs: u64,
        overlap_secs: u64,
    ) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationStart {
            path: path.to_string(),
            lease,
            deadline_secs,
            overlap_secs,
        })?)
    }

    pub fn rotation_advance(
        &self,
        job_id: [u8; 16],
        step: u8,
    ) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationAdvance { job_id, step })?)
    }

    pub fn rotation_abort(&self, job_id: [u8; 16]) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationAbort { job_id })?)
    }

    /// Orders the broker to inspect the provider for the effect that left the
    /// job `outcome_unknown`. The job stays `outcome_unknown` with `in_flight
    /// inspect` until the broker's report moves it.
    pub fn rotation_reconcile(&self, job_id: [u8; 16]) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationReconcile { job_id })?)
    }

    /// One job, or every job when `job` is none.
    pub fn rotation_jobs(
        &self,
        job: Option<[u8; 16]>,
    ) -> Result<Vec<w::RotationJobWire>, WireError> {
        match self.call(Message::RotationJobsRequest { job })? {
            Message::RotationJobs { jobs } => Ok(jobs),
            _ => Err(WireError::Unexpected),
        }
    }

    /// Every scheduled rotation with its next due time and last tick result.
    pub fn rotation_schedules(&self) -> Result<Vec<w::RotationScheduleWire>, WireError> {
        match self.call(Message::RotationSchedulesRequest)? {
            Message::RotationSchedules { schedules } => Ok(schedules),
            _ => Err(WireError::Unexpected),
        }
    }

    /// The broker's orders.
    pub fn rotation_orders(&self) -> Result<Vec<w::RotationOrderWire>, WireError> {
        match self.call(Message::RotationOrdersRequest)? {
            Message::RotationOrders { orders } => Ok(orders),
            _ => Err(WireError::Unexpected),
        }
    }

    /// The stage report with the candidate's bytes.
    pub fn rotation_candidate(
        &self,
        job_id: [u8; 16],
        handle: [u8; 32],
        secret: p::SecretBytes,
    ) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationCandidate {
            job_id,
            handle,
            secret,
        })?)
    }

    pub fn rotation_report(
        &self,
        job_id: [u8; 16],
        kind: u8,
        candidate: [u8; 32],
        outcome: u8,
    ) -> Result<w::RotationJobWire, WireError> {
        job_of(self.call(Message::RotationReport {
            job_id,
            kind,
            candidate,
            outcome,
        })?)
    }
}

/// What the broker reports for one order: the report kind, the candidate
/// digest and the revoke code. A staged candidate also carries its bytes.
type Verdict = (u8, [u8; 32], u8, Option<p::SecretBytes>);

/// Polls core for the broker's rotation orders and carries each out.
pub struct RotationCarrier<'a> {
    pub client: &'a ProviderClient,
    pub adapter: &'a dyn ProviderAdapter,
    /// Test-only: report a lost connection as `Failed`, to show the
    /// ambiguous-outcome test detects it. Feature `test-defeat-ambiguous-report`.
    #[cfg(any(test, feature = "test-defeat-ambiguous-report"))]
    pub defeat_ambiguous_as_failed: bool,
    /// Test-only: 1 skips the inspect call and reports nothing learned, 2
    /// repeats the unknown stage instead of inspecting. Feature
    /// `test-defeat-rotation-reconcile`.
    #[cfg(any(test, feature = "test-defeat-rotation-reconcile"))]
    pub defeat_reconcile: u8,
}

impl<'a> RotationCarrier<'a> {
    pub fn new(client: &'a ProviderClient, adapter: &'a dyn ProviderAdapter) -> Self {
        Self {
            client,
            adapter,
            #[cfg(any(test, feature = "test-defeat-ambiguous-report"))]
            defeat_ambiguous_as_failed: false,
            #[cfg(any(test, feature = "test-defeat-rotation-reconcile"))]
            defeat_reconcile: 0,
        }
    }

    fn call_of(o: &w::RotationOrderWire) -> RotationCall {
        RotationCall {
            job_id: o.job_id,
            operation_id: o.operation_id,
            identity: o.identity.clone(),
            path: o.path.clone(),
            old_version: o.old_version,
            new_version: o.new_version,
            candidate: o.candidate,
            target: if o.target == w::ROTATION_TARGET_CANDIDATE {
                RetireTarget::Candidate
            } else {
                RetireTarget::Old
            },
            deadline: o.deadline,
        }
    }

    /// The verdict for one order, from the adapter's own answer.
    fn verdict(&self, o: &w::RotationOrderWire) -> Verdict {
        let call = Self::call_of(o);
        let none = [0u8; 32];
        let ambiguous = (w::ROTATION_REPORT_AMBIGUOUS, none, 0, None);
        let v: Verdict = match (o.step, call.target) {
            (w::ROTATION_STEP_INSPECT, _) => return self.inspect_verdict(o, &call),
            (w::ROTATION_STEP_STAGE, _) => match self.adapter.stage_rotation(&call) {
                StageOutcome::Staged { candidate, secret } => {
                    (w::ROTATION_REPORT_STAGED, candidate, 0, Some(secret))
                }
                StageOutcome::Unsupported => (w::ROTATION_REPORT_UNSUPPORTED, none, 0, None),
                StageOutcome::Failed => (w::ROTATION_REPORT_FAILED, none, 0, None),
                StageOutcome::Ambiguous => ambiguous,
            },
            (w::ROTATION_STEP_CANARY, _) => match self.adapter.canary(&call) {
                CanaryOutcome::Passed => (w::ROTATION_REPORT_CANARY_PASSED, none, 0, None),
                CanaryOutcome::Failed => (w::ROTATION_REPORT_CANARY_FAILED, none, 0, None),
                CanaryOutcome::Unsupported => (w::ROTATION_REPORT_UNSUPPORTED, none, 0, None),
                CanaryOutcome::Ambiguous => ambiguous,
            },
            (w::ROTATION_STEP_RETIRE, RetireTarget::Candidate) => (
                w::ROTATION_REPORT_CLEANUP,
                none,
                revoke_code(self.adapter.retire(&call)),
                None,
            ),
            (w::ROTATION_STEP_RETIRE, RetireTarget::Old) => (
                w::ROTATION_REPORT_RETIRED,
                none,
                revoke_code(self.adapter.retire(&call)),
                None,
            ),
            // Activation has no provider call, so core never orders it.
            _ => (w::ROTATION_REPORT_UNSUPPORTED, none, 0, None),
        };
        #[cfg(any(test, feature = "test-defeat-ambiguous-report"))]
        if self.defeat_ambiguous_as_failed && v.0 == w::ROTATION_REPORT_AMBIGUOUS {
            return (w::ROTATION_REPORT_FAILED, none, 0, None);
        }
        v
    }

    /// The verdict for an inspect order: the adapter's `inspect` keyed by the
    /// unknown effect's operation id, never a repeat of that effect.
    fn inspect_verdict(&self, o: &w::RotationOrderWire, call: &RotationCall) -> Verdict {
        let none = [0u8; 32];
        #[cfg(any(test, feature = "test-defeat-rotation-reconcile"))]
        match self.defeat_reconcile {
            // The inspect call is disabled: nothing is learned.
            1 => return (w::ROTATION_REPORT_INSPECT_UNKNOWN, none, 0, None),
            // A reconcile that retries the stage instead of asking.
            2 if o.target == w::ROTATION_STEP_STAGE => {
                if let StageOutcome::Staged { candidate, secret } =
                    self.adapter.stage_rotation(call)
                {
                    return (w::ROTATION_REPORT_STAGED, candidate, 0, Some(secret));
                }
                return (w::ROTATION_REPORT_INSPECT_UNKNOWN, none, 0, None);
            }
            _ => {}
        }
        let order = crate::runtime::RotationOrder {
            step: crate::runtime::RotationStep::Inspect,
            call: call.clone(),
            inspect_of: match o.target {
                w::ROTATION_STEP_STAGE => Some(crate::runtime::RotationStep::Stage),
                w::ROTATION_STEP_CANARY => Some(crate::runtime::RotationStep::Canary),
                w::ROTATION_STEP_RETIRE => Some(crate::runtime::RotationStep::Retire),
                _ => None,
            },
        };
        use crate::runtime::{InspectAnswer, RotationReport as R};
        match crate::runtime::inspect_report(self.adapter, &order) {
            InspectAnswer::Candidate { digest, secret } => {
                (w::ROTATION_REPORT_STAGED, digest, 0, Some(secret))
            }
            InspectAnswer::Report(R::InspectFound { candidate }) => {
                (w::ROTATION_REPORT_INSPECT_FOUND, candidate, 0, None)
            }
            InspectAnswer::Report(R::InspectNotFound) => {
                (w::ROTATION_REPORT_INSPECT_NOT_FOUND, none, 0, None)
            }
            InspectAnswer::Report(_) => (w::ROTATION_REPORT_INSPECT_UNKNOWN, none, 0, None),
        }
    }

    /// Asks core for this broker's orders, carries out each and reports it.
    /// Returns how many orders it reported. A refusal of one report (a late
    /// report, say) does not stop the others.
    pub fn carry_out(&self) -> Result<usize, WireError> {
        let mut done = 0;
        for o in self.client.rotation_orders()? {
            let (kind, candidate, outcome, secret) = self.verdict(&o);
            let sent = match secret {
                Some(s) => self.client.rotation_candidate(o.job_id, candidate, s),
                None => self
                    .client
                    .rotation_report(o.job_id, kind, candidate, outcome),
            };
            match sent {
                Ok(_) | Err(WireError::Refused(_)) => done += 1,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
}

// ---- what the operator reads --------------------------------------------------

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The job's state as the ADR names it.
pub fn state_name(code: u8) -> &'static str {
    match code {
        1 => "requested",
        2 => "staged",
        3 => "canary_passed",
        4 => "active",
        5 => "retiring",
        6 => "complete",
        7 => "failed",
        8 => "outcome_unknown",
        9 => "retire_exhausted",
        10 => "retire_cleared",
        _ => "?",
    }
}

fn step_name(code: u8) -> &'static str {
    match code {
        0 => "none",
        w::ROTATION_STEP_STAGE => "stage",
        w::ROTATION_STEP_CANARY => "canary",
        w::ROTATION_STEP_ACTIVATE => "activate",
        w::ROTATION_STEP_RETIRE => "retire",
        w::ROTATION_STEP_INSPECT => "inspect",
        _ => "?",
    }
}

fn provider_status_name(code: u8) -> &'static str {
    match code {
        0 => "none",
        1 => "confirmed",
        2 => "pending",
        3 => "unsupported",
        4 => "failed",
        5 => "residual",
        _ => "?",
    }
}

/// The candidate digest as an operator reads it: eight hex digits, never the
/// whole digest. All zeros is `none`.
pub fn short_digest(d: &[u8; 32]) -> String {
    if *d == [0; 32] {
        "none".into()
    } else {
        format!("{}...", hex(&d[..4]))
    }
}

/// One job as `name value` lines. State, versions, `activated`, `rotated`,
/// `cleanup_unconfirmed` and the provider's status are separate fields and
/// are never merged. No secret, handle or full candidate digest is in it.
pub fn display_job(j: &w::RotationJobWire) -> String {
    let lease = j.lease.map_or("none".to_string(), |l| hex(&l));
    let failed_from = if j.failed_from == 0 {
        "none"
    } else {
        state_name(j.failed_from)
    };
    format!(
        "job {}\npath {}\nprovider {}\nlease {lease}\nstate {}\nold_version {}\nnew_version {}\n\
         activated {}\nrotated {}\ncleanup_unconfirmed {}\nprovider_status {}\nin_flight {}\n\
         failed_from {failed_from}\ncandidate {}\ndeadline {}\nissued_version {}\nold_retiring {}",
        hex(&j.job_id),
        j.path,
        j.identity,
        state_name(j.state),
        j.old_version,
        j.new_version,
        j.activated,
        j.rotated,
        j.cleanup_unconfirmed,
        provider_status_name(j.provider_status),
        step_name(j.in_flight),
        short_digest(&j.candidate),
        j.deadline,
        j.issued_version,
        j.old_retiring,
    )
}

/// A refusal code as a word. The schedule codes (140 to 144) have names, any
/// other code is shown as its number.
pub fn refusal_word(code: u16) -> String {
    match code {
        0 => "none".into(),
        140 => "unsupported_adapter (140)".into(),
        141 => "no_retirement (141)".into(),
        142 => "tier2_needs_quorum (142)".into(),
        143 => "bad_schedule (143)".into(),
        144 => "no_such_secret (144)".into(),
        n => format!("code {n}"),
    }
}

/// One scheduled rotation for `ccsd-ctl rotation schedules`: next due time,
/// the last tick's result and the refusal it returned. Times are seconds
/// since the epoch. `last_tick 0` means no tick has run since the daemon
/// started. No secret or handle is in it.
pub fn display_schedule(r: &w::RotationScheduleWire) -> String {
    let result = if r.last_result.is_empty() {
        "none"
    } else {
        &r.last_result
    };
    let job = if r.last_job == [0; 16] {
        "none".to_string()
    } else {
        hex(&r.last_job)
    };
    format!(
        "schedule {}\npath {}\nactor_uid {}\ninterval_secs {}\nwindow_secs {}\nnext_due {}\n\
         last_tick {}\nlast_result {result}\nlast_job {job}\nrefusal {}",
        r.id,
        r.path,
        r.actor_uid,
        r.interval_secs,
        r.window_secs,
        r.next_due,
        r.last_tick,
        refusal_word(r.refusal),
    )
}

/// The step a `rotation advance` word names.
pub fn step_code(word: &str) -> Option<u8> {
    match word {
        "stage" => Some(w::ROTATION_STEP_STAGE),
        "canary" => Some(w::ROTATION_STEP_CANARY),
        "activate" => Some(w::ROTATION_STEP_ACTIVATE),
        "retire" => Some(w::ROTATION_STEP_RETIRE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> w::RotationJobWire {
        w::RotationJobWire {
            job_id: [0xab; 16],
            path: "/db/app".into(),
            identity: "prov-a".into(),
            lease: None,
            state: 7,
            old_version: 1,
            new_version: 2,
            activated: false,
            rotated: false,
            candidate: [0x5c; 32],
            provider_status: 0,
            cleanup_unconfirmed: true,
            in_flight: 0,
            failed_from: 2,
            actor_uid: 1,
            policy_epoch: 1,
            started: 1,
            deadline: 5,
            issued_version: 1,
            old_retiring: false,
        }
    }

    #[test]
    fn a_job_shows_separate_fields_and_never_the_whole_candidate_digest() {
        let text = display_job(&job());
        for field in [
            "state failed",
            "old_version 1",
            "new_version 2",
            "activated false",
            "rotated false",
            "cleanup_unconfirmed true",
            "provider_status none",
            "failed_from staged",
            "candidate 5c5c5c5c...",
            "issued_version 1",
            "old_retiring false",
        ] {
            assert!(text.contains(field), "{field} missing from {text}");
        }
        assert!(!text.contains(&hex(&[0x5c; 8])), "{text}");
    }

    #[test]
    fn the_step_words_are_the_four_steps() {
        assert_eq!(step_code("stage"), Some(1));
        assert_eq!(step_code("retire"), Some(4));
        assert_eq!(step_code("rotate"), None);
    }
}
