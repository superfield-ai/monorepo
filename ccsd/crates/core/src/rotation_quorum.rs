//! Tier 2 rotation under a quorum (ADR 0007, ADR 0001, ADR 0005).
//!
//! A Tier 2 secret is rotated only with a quorum. The start, the activation
//! and the retirement of its job each need one approval bundle of the roster's
//! M-of-N approvers. Core verifies the bundle ([`approval::verify_bundle`]),
//! and a single administrator, a replayed bundle and a bundle for another
//! step are refused by name (`QuorumRequired`, `Replayed`, `WrongStep`).
//! Staging and the canary are provider effects with no quorum: they only
//! create or test a candidate that nothing issues.
//!
//! * The request ([`Runtime::rotation_approval_request`]) binds the step as
//!   the action (6 activate, 7 retire, 9 start), the path as the target, the
//!   old version as the target version, and the payload hash. The payload is
//!   the canonical array `[job id, path, old version, new version, step]`.
//!   The base hash binds the job id, path, both versions, the job state, the
//!   candidate digest and the id of the active vault entry. A bundle for a
//!   job that moved on is `StalePrecondition`.
//! * The job id of a start is chosen by core when it makes the request and
//!   signed inside the payload, so the approvers sign the job they start.
//! * A bundle executes once. Core journals the consumption (`TeamApproval`,
//!   the same record the team actions use) BEFORE the rotation step, so a
//!   crash between them loses the step and never leaves a reusable bundle:
//!   the approvers sign a new request. A restart rebuilds the consumed set
//!   and the approver tier of every started job from the journal.
//! * Tier 2 candidate custody ([`crate::vault::QuorumKey`]): the candidate is
//!   sealed to the quorum key, never to the software KEK, and its entry is
//!   labelled with the approver tier of the bundle that started the job
//!   (software, and never hardware when software approvers signed).
//! * The ceremony is configured when the store has a roster and
//!   `Config::tier2_quorum_key`. Until both exist every Tier 2 path is
//!   refused with `TierNotSupported`.
//!
//! Not built: wire messages and `ccsd-ctl` and `ccsd-approver` commands for
//! these requests (the library API is the surface), a hardware approver, and
//! any sharing of the quorum key's private half among the approvers.

use super::*;
use crate::approval::{
    self, ApprovalAction, ApprovalFault, ApprovalRequest, Bundle, VerifyOptions, MAX_VALIDITY_SECS,
};
use crate::audit::OUTCOME_ALLOWED_SOFTWARE_APPROVERS;
use crate::codec::{self, array, bytes, text, uint, Fields};
use crate::runtime::team_ops::{Consumed, Pending};
use crate::vault::QuorumKey;

const BASE_DOMAIN: &str = "ccsd-rotation-quorum-base-v1";

/// The rotation step a quorum bundle authorizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuorumStep {
    Start,
    Activate,
    Retire,
}

impl QuorumStep {
    fn action(self) -> ApprovalAction {
        match self {
            QuorumStep::Start => ApprovalAction::RotationStart,
            QuorumStep::Activate => ApprovalAction::RotationActivate,
            QuorumStep::Retire => ApprovalAction::RotationRetire,
        }
    }

    fn from_action(a: ApprovalAction) -> Option<QuorumStep> {
        match a {
            ApprovalAction::RotationStart => Some(QuorumStep::Start),
            ApprovalAction::RotationActivate => Some(QuorumStep::Activate),
            ApprovalAction::RotationRetire => Some(QuorumStep::Retire),
            _ => None,
        }
    }
}

/// What an administrator asks core to put in front of the approvers.
#[derive(Debug, Clone)]
pub struct RotationApprovalSpec {
    pub step: QuorumStep,
    /// The secret path of a start. Ignored for the other steps.
    pub path: String,
    /// The job of an activation or a retirement. Ignored for a start: core
    /// chooses the job id.
    pub job_id: [u8; 16],
    /// Seconds the request stays valid, 1 to [`MAX_VALIDITY_SECS`].
    pub validity_secs: u64,
}

/// What the approvers sign: the job, the secret, both versions and the step.
struct QuorumPayload {
    job_id: [u8; 16],
    path: String,
    old_version: u64,
    new_version: u64,
    step: u8,
}

impl QuorumPayload {
    fn encode(&self) -> Vec<u8> {
        codec::encode(&array(vec![
            bytes(&self.job_id),
            text(&self.path),
            uint(self.old_version),
            uint(self.new_version),
            uint(u64::from(self.step)),
        ]))
    }

    fn decode(raw: &[u8]) -> Option<QuorumPayload> {
        let value = codec::decode_canonical(raw, 4096).ok()?;
        let mut f = Fields::new(&value).ok()?;
        let p = QuorumPayload {
            job_id: f.fixed().ok()?,
            path: f.text(1024).ok()?.to_string(),
            old_version: f.u64().ok()?,
            new_version: f.u64().ok()?,
            step: f.u8().ok()?,
        };
        f.finish().ok()?;
        Some(p)
    }
}

/// The job id a start's payload names, for replay.
pub(in crate::runtime) fn quorum_payload_job(payload: &[u8]) -> Option<[u8; 16]> {
    QuorumPayload::decode(payload).map(|p| p.job_id)
}

fn base_hash(
    p: &QuorumPayload,
    state: u8,
    candidate: &[u8; 32],
    activated: bool,
    entry_id: &[u8; 16],
) -> [u8; 32] {
    approval::hash(&codec::encode(&array(vec![
        text(BASE_DOMAIN),
        bytes(&p.job_id),
        text(&p.path),
        uint(p.old_version),
        uint(p.new_version),
        uint(u64::from(state)),
        bytes(candidate),
        uint(u64::from(activated)),
        bytes(entry_id),
    ])))
}

fn a(f: ApprovalFault) -> Refusal {
    Refusal::Approval(f)
}

impl Inner {
    /// Test-only: a Tier 2 step needs one administrator, not a quorum.
    #[cfg(test)]
    pub(super) fn defeat_tier2_single_admin(&self) -> bool {
        self.cfg.defeat_tier2_single_admin
    }

    #[cfg(not(test))]
    pub(super) fn defeat_tier2_single_admin(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn defeat_tier2_replay(&self) -> bool {
        self.cfg.defeat_tier2_replay
    }

    #[cfg(not(test))]
    fn defeat_tier2_replay(&self) -> bool {
        false
    }

    /// The quorum key, once the ceremony is configured: a roster and a key.
    pub(in crate::runtime) fn tier2_quorum(&self) -> Option<QuorumKey> {
        self.team.roster.as_ref()?;
        self.cfg.tier2_quorum_key
    }

    /// The key a Tier 2 candidate of `job` is sealed to. Its label is the
    /// lower of the configured tier and the tier of the start bundle, so a
    /// software quorum is never labelled hardware.
    pub(in crate::runtime) fn candidate_quorum_key(
        &self,
        job: &[u8; 16],
    ) -> Result<QuorumKey, Refusal> {
        let cfg = self
            .tier2_quorum()
            .ok_or(rf(RotationFault::TierNotSupported))?;
        let signed = self
            .team
            .rotation_tiers
            .get(job)
            .ok_or(Refusal::QuorumRequired)?;
        Ok(QuorumKey {
            approver_tier: cfg.approver_tier.min(*signed as u8),
            ..cfg
        })
    }

    fn entry_of_path(&self, path: &str) -> Option<(u8, u64, [u8; 16], String)> {
        self.vault
            .as_ref()?
            .latest_active(path)
            .map(|e| (e.tier, e.version, e.id, e.provider.clone()))
    }

    fn quorum_request(
        &mut self,
        uid: u32,
        spec: &RotationApprovalSpec,
    ) -> Result<PendingRequest, Refusal> {
        if !self.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        self.require_normal()?;
        self.vault_ready()?;
        let now = self.now()?;
        if spec.validity_secs == 0 || spec.validity_secs > MAX_VALIDITY_SECS {
            return Err(a(ApprovalFault::BadWindow));
        }
        let (job_id, path) = match spec.step {
            QuorumStep::Start => (random16()?, spec.path.clone()),
            _ => match self.rotations.get(&spec.job_id) {
                Some(j) => (spec.job_id, j.path.clone()),
                None => return Err(rf(RotationFault::UnknownJob)),
            },
        };
        let Some((tier, version, entry_id, identity)) = self.entry_of_path(&path) else {
            return Err(Refusal::Vault(VaultFault::NoSuchSecret));
        };
        if tier < 2 {
            return Err(rf(RotationFault::NotTier2));
        }
        self.authorize_rotation(uid, job_id, &path, tier)?;
        let payload = match spec.step {
            QuorumStep::Start => {
                if !self.cfg.rotation_providers.contains(&identity) {
                    return Err(rf(RotationFault::Unsupported));
                }
                if self.rotations.values().any(|j| j.path == path && j.live()) {
                    return Err(rf(RotationFault::ConcurrentRotation));
                }
                QuorumPayload {
                    job_id,
                    path: path.clone(),
                    old_version: version,
                    new_version: version + 1,
                    step: ApprovalAction::RotationStart as u8,
                }
            }
            step => {
                let j = &self.rotations[&job_id];
                if !step_allowed(step, j) {
                    return Err(rf(RotationFault::BadState));
                }
                QuorumPayload {
                    job_id,
                    path: path.clone(),
                    old_version: j.old_version,
                    new_version: j.new_version,
                    step: step.action() as u8,
                }
            }
        };
        let base = self.base_of(spec.step, &payload, &entry_id);
        self.drop_expired_pending(now);
        if self.team.pending.len() >= crate::runtime::team_ops::MAX_PENDING_APPROVALS {
            return Err(Refusal::Unavailable);
        }
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| Refusal::Unavailable)?;
        let payload_bytes = payload.encode();
        let request = ApprovalRequest {
            store_id: self.cfg.store_id,
            store_incarnation: self.incarnation,
            operation_id: random16()?,
            nonce,
            action: spec.step.action(),
            target: path.clone(),
            target_version: payload.old_version,
            expected_base_hash: base,
            payload_hash: approval::hash(&payload_bytes),
            requester_id: requester_of(uid),
            requester_assurance: 0,
            policy_epoch: self.policy.as_ref().map_or(0, |p| p.policy_epoch),
            roster_epoch: self.team.roster.as_ref().map_or(0, |r| r.epoch),
            issued_at: now,
            expires_at: now + spec.validity_secs,
            recipient_key_hash: None,
        };
        let raw = request.encode();
        self.commit(
            Event::TeamRequested {
                time: now,
                actor_uid: uid,
                request: raw.clone(),
            },
            None,
        )?;
        self.team.pending.insert(
            request.operation_id,
            Pending {
                request_hash: approval::hash(&raw),
                expires_at: request.expires_at,
                deadline: Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(spec.validity_secs),
                ),
                target: path,
                request: raw.clone(),
                payload: payload_bytes.clone(),
            },
        );
        Ok(PendingRequest {
            request: raw,
            payload: payload_bytes,
        })
    }

    /// The base hash a step binds, from the live job (none for a start).
    fn base_of(&self, step: QuorumStep, p: &QuorumPayload, entry_id: &[u8; 16]) -> [u8; 32] {
        match (step, self.rotations.get(&p.job_id)) {
            (QuorumStep::Start, _) | (_, None) => base_hash(p, 0, &[0; 32], false, entry_id),
            (_, Some(j)) => base_hash(p, j.state as u8, &j.candidate, j.activated, entry_id),
        }
    }

    /// Verifies and consumes a bundle for `want`. On success the operation is
    /// journaled as consumed and the caller runs the step it authorizes.
    fn quorum_consume(
        &mut self,
        uid: u32,
        bundle_bytes: &[u8],
        want: QuorumStep,
    ) -> Result<([u8; 16], QuorumPayload), Refusal> {
        if !self.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        self.require_normal()?;
        self.vault_ready()?;
        let now = self.now()?;
        if self.tier2_quorum().is_none() {
            return Err(rf(RotationFault::TierNotSupported));
        }
        let bundle = Bundle::decode(bundle_bytes).map_err(a)?;
        let req = ApprovalRequest::decode(&bundle.request).map_err(a)?;
        if req.store_id != self.cfg.store_id {
            return Err(Refusal::WrongStore);
        }
        self.admit_incarnation(
            uid,
            crate::fencing::Carrier::Approval,
            req.store_incarnation,
        )?;
        if req.store_incarnation != self.incarnation {
            return Err(Refusal::IncarnationMismatch);
        }
        let defeat = self.defeat_tier2_replay();
        if !defeat && QuorumStep::from_action(req.action) != Some(want) {
            return Err(rf(RotationFault::WrongStep));
        }
        let request_hash = approval::hash(&bundle.request);
        if !defeat && self.team.consumed.contains_key(&req.operation_id) {
            return Err(a(ApprovalFault::Replayed));
        }
        match self.team.pending.get(&req.operation_id) {
            Some(p) if p.request_hash == request_hash => {
                if p.expired(now) {
                    self.team.pending.remove(&req.operation_id);
                    return Err(a(ApprovalFault::Expired));
                }
            }
            _ if defeat => {}
            _ => return Err(a(ApprovalFault::NotPending)),
        }
        let roster = self.team.roster.clone().ok_or(a(ApprovalFault::NoRoster))?;
        let verified =
            approval::verify_bundle(&bundle, &roster, now, VerifyOptions::default()).map_err(a)?;
        let cur_policy = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        if req.policy_epoch != cur_policy || req.roster_epoch != roster.epoch {
            return Err(a(ApprovalFault::StalePrecondition));
        }
        let payload = QuorumPayload::decode(&bundle.payload).ok_or(a(ApprovalFault::BadPayload))?;
        let step_code = QuorumStep::from_action(req.action).ok_or(rf(RotationFault::WrongStep))?;
        if payload.step != req.action as u8
            || req.target != payload.path
            || req.target_version != payload.old_version
            || payload.new_version != payload.old_version + 1
        {
            return Err(a(ApprovalFault::BadPayload));
        }
        let Some((tier, version, entry_id, identity)) = self.entry_of_path(&payload.path) else {
            return Err(a(ApprovalFault::StalePrecondition));
        };
        if tier < 2 {
            return Err(rf(RotationFault::NotTier2));
        }
        let stale = a(ApprovalFault::StalePrecondition);
        match step_code {
            QuorumStep::Start => {
                if version != payload.old_version
                    || self.rotations.contains_key(&payload.job_id)
                    || self
                        .rotations
                        .values()
                        .any(|j| j.path == payload.path && j.live())
                    || !self.cfg.rotation_providers.contains(&identity)
                {
                    return Err(stale);
                }
            }
            step => {
                let Some(j) = self.rotations.get(&payload.job_id) else {
                    return Err(stale);
                };
                if j.path != payload.path
                    || j.old_version != payload.old_version
                    || j.new_version != payload.new_version
                    || !step_allowed(step, j)
                {
                    return Err(stale);
                }
            }
        }
        if req.expected_base_hash != self.base_of(step_code, &payload, &entry_id) {
            return Err(stale);
        }
        // The policy still lets this administrator rotate this path.
        self.authorize_rotation(uid, payload.job_id, &payload.path, tier)?;
        let meta = Meta::new(
            uid,
            AuditAction::TeamApproval,
            req.operation_id,
            req.policy_epoch,
            OUTCOME_ALLOWED_SOFTWARE_APPROVERS,
        )
        .with_detail(request_hash);
        self.commit(
            Event::TeamApproval {
                time: now,
                actor_uid: uid,
                kind: req.action as u8,
                operation_id: req.operation_id,
                request_hash,
                target_version: req.target_version,
                expected_base_hash: req.expected_base_hash,
                policy_epoch: req.policy_epoch,
                roster_epoch: req.roster_epoch,
                tier: verified.tier as u8,
                signers: u8::try_from(verified.signers.len()).unwrap_or(u8::MAX),
                recipient: [0; 32],
                payload: bundle.payload.clone(),
            },
            Some(meta),
        )?;
        self.team.pending.remove(&req.operation_id);
        if step_code == QuorumStep::Start {
            self.team
                .rotation_tiers
                .insert(payload.job_id, verified.tier);
        }
        self.team.consumed.insert(
            req.operation_id,
            Consumed {
                request_hash,
                outcome: ApprovalOutcome {
                    operation_id: req.operation_id,
                    action: req.action,
                    policy_epoch: req.policy_epoch,
                    roster_epoch: req.roster_epoch,
                    tier: verified.tier,
                    signer_count: verified.signers.len(),
                    signers: verified.signers,
                    export: None,
                    recorded: false,
                },
            },
        );
        Ok((req.operation_id, payload))
    }
}

/// Whether `job` is where `step` may run.
fn step_allowed(step: QuorumStep, j: &Job) -> bool {
    j.pending.is_none()
        && match step {
            QuorumStep::Start => false,
            QuorumStep::Activate => j.state == RotationState::CanaryPassed,
            QuorumStep::Retire => {
                matches!(j.state, RotationState::Active | RotationState::Retiring)
            }
        }
}

impl Runtime {
    /// Puts a Tier 2 rotation step in front of the approvers: returns the
    /// canonical request and the payload they review and sign. See the
    /// module doc.
    pub fn rotation_approval_request(
        &self,
        uid: u32,
        spec: &RotationApprovalSpec,
    ) -> Result<PendingRequest, Refusal> {
        let mut g = self.guard()?;
        match g.quorum_request(uid, spec) {
            Ok(r) => Ok(r),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, [0; 16], e),
        }
    }

    /// Starts the Tier 2 rotation job a verified quorum bundle names.
    pub fn rotation_start_approved(
        &self,
        uid: u32,
        bundle: &[u8],
        lease: Option<[u8; 16]>,
        deadline_secs: u64,
        overlap_secs: u64,
    ) -> Result<RotationJobView, Refusal> {
        let mut g = self.guard()?;
        let (_, p) = match g.quorum_consume(uid, bundle, QuorumStep::Start) {
            Ok(x) => x,
            Err(e) => {
                let op = op_of(bundle);
                return g.refuse(uid, AuditAction::TeamApproval, op, e);
            }
        };
        g.start_locked(
            uid,
            &p.path,
            lease,
            deadline_secs,
            overlap_secs,
            p.job_id,
            true,
        )
    }

    /// Runs the activation or the retirement a verified quorum bundle names.
    pub fn rotation_advance_approved(
        &self,
        uid: u32,
        bundle: &[u8],
        step: QuorumStep,
    ) -> Result<RotationAdvance, Refusal> {
        let want = match step {
            QuorumStep::Activate => RotationStep::Activate,
            QuorumStep::Retire => RotationStep::Retire,
            QuorumStep::Start => return Err(rf(RotationFault::WrongStep)),
        };
        let mut g = self.guard()?;
        let (_, p) = match g.quorum_consume(uid, bundle, step) {
            Ok(x) => x,
            Err(e) => {
                let op = op_of(bundle);
                return g.refuse(uid, AuditAction::TeamApproval, op, e);
            }
        };
        g.advance_locked(uid, p.job_id, want, true)
    }
}

fn op_of(bundle: &[u8]) -> [u8; 16] {
    Bundle::decode(bundle)
        .ok()
        .and_then(|b| ApprovalRequest::decode(&b.request).ok())
        .map_or([0; 16], |r| r.operation_id)
}
