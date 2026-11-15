//! Retirement of the old version and its outstanding leases (ADR 0007).
//!
//! Two rules sit here, both for the step that retires the old root.
//!
//! * A retire that fails or is unsupported is a named outcome, not a
//!   completion and not a failure of the whole job. The job stays `retiring`
//!   (or `outcome_unknown` when nobody knows), the old key stays in the vault
//!   as `Retiring`, and the job view keeps the local job, the local key and
//!   the provider's answer in separate fields (`retire_status`,
//!   `old_retiring`, `provider_status`). Retire may be asked again by a human
//!   at most [`MAX_RETIRE_ATTEMPTS`] times. An `outcome_unknown` retire is
//!   never retried: reconcile asks the provider first (`RetryForbidden`).
//! * Disabling a root does not revoke what was minted from it. A lease or
//!   token drawn on the old version (same secret path, minted no later than
//!   the activation) is outstanding until the provider says it is confirmed
//!   revoked or its provider expiry has passed. While one is outstanding the
//!   job cannot become `complete`, even when the provider confirmed the
//!   retire: it stays `retiring`, the old key stays, and the report is
//!   refused with `LeasesOutstanding`. A provider that cannot revoke one
//!   credential (the AWS STS shape) leaves its leases outstanding until their
//!   provider expiry, and core never reports them revoked.

use super::super::provider_ops::Lease;
use super::*;

/// One lease or token of the old version that is still live at the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutstandingLease {
    pub operation_id: [u8; 16],
    pub session_id: [u8; 16],
    pub state: LeaseState,
    /// The provider's revocation state for this one credential, on its own.
    pub revoke: RevokeState,
    /// The latest the provider may still honor it. For a mint whose outcome
    /// is unknown, the latest possible.
    pub provider_expires_at: u64,
    /// True when the provider cannot revoke one credential: it stays valid
    /// until `provider_expires_at` whatever happens locally.
    pub non_revocable: bool,
    /// False when no handle is known (a mint in flight or unknown): a
    /// credential may exist that nobody holds.
    pub credential_known: bool,
}

/// What an activation refused for: the lease whose provider expiry outlives
/// the overlap cap by the most. Core only reads the expiry from the lease
/// record, it never shortens one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlapShortfall {
    /// The operation id of the lease or token.
    pub lease: [u8; 16],
    /// Seconds the provider may still honor it.
    pub residual_secs: u64,
    pub cap_secs: u64,
    pub shortfall_secs: u64,
    /// What the operator does next.
    pub advice: &'static str,
}

pub const OVERLAP_ADVICE: &str =
    "wait until the residual lifetime is within the overlap cap, or use the explicit emergency procedure";

impl Inner {
    /// The outstanding lease of the job's old version whose residual lifetime
    /// exceeds the job's overlap cap by the most, or `None` when every
    /// residual is within it.
    pub(super) fn overlap_shortfall(&self, job: &Job, now: u64) -> Option<OverlapShortfall> {
        #[cfg(test)]
        if self.cfg.defeat_rotation_overlap {
            return None;
        }
        self.leases
            .iter()
            .filter_map(|(op, l)| {
                let residual = self.lease_outstanding(job, l, now)?.saturating_sub(now);
                let shortfall = residual.checked_sub(job.overlap_secs).filter(|s| *s > 0)?;
                Some(OverlapShortfall {
                    lease: *op,
                    residual_secs: residual,
                    cap_secs: job.overlap_secs,
                    shortfall_secs: shortfall,
                    advice: OVERLAP_ADVICE,
                })
            })
            .max_by_key(|o| (o.shortfall_secs, std::cmp::Reverse(o.lease)))
    }

    /// Test-only: the outstanding-lease check is skipped.
    #[cfg(test)]
    fn defeat_rotation_outstanding(&self) -> bool {
        self.cfg.defeat_rotation_outstanding
    }

    #[cfg(not(test))]
    fn defeat_rotation_outstanding(&self) -> bool {
        false
    }

    fn lease_outstanding(&self, job: &Job, l: &Lease, now: u64) -> Option<u64> {
        if l.path != job.path || l.state == LeaseState::NotIssued {
            return None;
        }
        if job.activated && l.minted_at > job.activated_at {
            return None;
        }
        if l.revoke == RevokeState::Confirmed {
            return None;
        }
        let known = l.handle_digest != [0; 32];
        let expires = if l.state == LeaseState::Minting {
            l.deadline.saturating_add(l.requested_secs)
        } else if known || l.state == LeaseState::Unknown {
            l.provider_expires_at
        } else {
            return None;
        };
        (now < expires).then_some(expires)
    }

    pub(super) fn old_version_leases_outstanding(&self, job: &Job, now: u64) -> bool {
        if self.defeat_rotation_outstanding() {
            return false;
        }
        self.leases
            .values()
            .any(|l| self.lease_outstanding(job, l, now).is_some())
    }
}

impl Runtime {
    /// The leases and tokens of the job's old version that are still live at
    /// the provider, one row each, ordered by operation id. Empty means the
    /// job may complete once the provider confirms the retire.
    pub fn rotation_outstanding(
        &self,
        uid: u32,
        job_id: [u8; 16],
    ) -> Result<Vec<OutstandingLease>, Refusal> {
        let g = self.guard()?;
        if !g.may_see_fingerprints(uid) && !g.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        let now = g.now()?;
        let job = g
            .rotations
            .get(&job_id)
            .ok_or(rf(RotationFault::UnknownJob))?;
        let mut out: Vec<OutstandingLease> = g
            .leases
            .iter()
            .filter_map(|(op, l)| {
                let expires = g.lease_outstanding(job, l, now)?;
                let non_revocable = g.caps_for(l.broker_uid).is_some_and(|c| {
                    c.1.revocation == crate::provider::RevocationMode::Unsupported
                });
                Some(OutstandingLease {
                    operation_id: *op,
                    session_id: l.session_id,
                    state: l.state,
                    revoke: l.revoke,
                    provider_expires_at: expires,
                    non_revocable,
                    credential_known: l.handle_digest != [0; 32],
                })
            })
            .collect();
        out.sort_by_key(|o| o.operation_id);
        Ok(out)
    }
}
