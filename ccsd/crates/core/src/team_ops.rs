//! Team authorization at runtime (ADR 0001, ADR 0004; milestone M3).
//!
//! The runtime half of [`crate::approval`]: it creates a pending request that
//! binds an operation to the exact state it was reviewed against, and it
//! executes a bundle of M-of-N approver signatures.
//!
//! * [`Runtime::approval_request`] fixes the operation ID, the nonce, the
//!   store incarnation, the target version and the state hash, and returns the
//!   canonical request bytes. The request is journaled first (`TeamRequested`,
//!   journal type 27, the canonical bytes), then held with a monotonic
//!   deadline. A restart rebuilds every still-valid pending request from the
//!   journal. A rebuilt request has no monotonic deadline, so it expires on
//!   the wall clock (`expires_at`), and `Inner::now` already refuses a clock
//!   that ran backwards past the journal's newest record (ADR 0001 blocks
//!   pending approvals until the clock is healthy). An expired request, one
//!   for another incarnation (a restore starts a new journal, so it carries
//!   none) and one whose state moved on are refused as before.
//! * [`Runtime::approval_execute`] verifies the bundle, rechecks the
//!   incarnation, both epochs, the target version and the state hash, and then
//!   consumes the operation and applies the result in ONE fsynced journal
//!   record (`TeamApproval`) with its signed audit record. A bundle that no
//!   longer matches the current state is `StalePrecondition`: nothing is
//!   consumed and nothing is applied. A retry of an executed bundle (the reply
//!   was lost) returns the RECORDED outcome with `recorded` set and applies
//!   nothing a second time. A different request that reuses the operation ID
//!   is `Replayed`. After a restart the recorded outcome is rebuilt from the
//!   journal: its signer names are not journaled, so `signers` is empty and
//!   `signer_count` holds the number. Two approved changes of one base
//!   serialize through the single state lock, so exactly one applies.
//! * Three actions execute: a team policy apply, a roster change (the first
//!   roster needs every approver to sign, a later one needs the current
//!   quorum and a possession proof from each new or re-keyed approver), and
//!   the Tier 2 export ceremony. The ceremony authorizes and records: the
//!   export result for the recipient key is NOT produced, because the vault
//!   holds no Tier 2 entry (`UnsupportedTier`). A bundle signed only by
//!   software approvers is recorded as software, in the journal event and as
//!   the audit outcome [`OUTCOME_ALLOWED_SOFTWARE_APPROVERS`].
//! * Once a team policy governs, [`Runtime::apply_policy`] refuses every
//!   change with `QuorumRequired`: the bundle is the only path.
//!
//! * A restore keeps team mode. The roster and a governing team policy ride in
//!   the sealed vault manifest ([`crate::vault::TeamAnchor`]). A roster or
//!   team policy change commits a vault with the new anchor before its
//!   `TeamApproval` record, and `init_vault` stamps the current roster. A
//!   restore journals the carried state (`TeamCarried`) in the new
//!   incarnation, so replay rebuilds it and `apply_policy` stays
//!   `QuorumRequired`.
//!
//! Not proven: a real process kill or power cut (a restart here is a dropped
//! runtime over the same journal), the ADR's clock-health wait beyond the
//! rollback refusal, any hardware approver, approvers on separate devices (every key
//! in the tests is a file one process reads on one host UID), and a KEK holder
//! who re-seals a vault without its anchor (the software seal's limit).

use std::time::{Duration, Instant};

use super::*;
use crate::approval::{
    self, ApprovalAction, ApprovalFault, ApprovalRequest, ApproverTier, Bundle, Roster,
    VerifyOptions, MAX_APPROVAL_PAYLOAD, MAX_VALIDITY_SECS,
};
use crate::audit::OUTCOME_ALLOWED_SOFTWARE_APPROVERS;
use crate::vault::{Entry, TeamAnchor};

/// Most pending requests the runtime keeps.
pub const MAX_PENDING_APPROVALS: usize = 256;

/// The roster, the consumed operations and the pending requests.
#[derive(Default)]
pub(super) struct TeamState {
    pub(super) roster: Option<Roster>,
    /// Operation ID to its request hash and recorded outcome. Journaled, so
    /// it survives a restart.
    pub(super) consumed: HashMap<[u8; 16], Consumed>,
    /// Journaled (`TeamRequested`): a restart rebuilds the still-valid ones.
    pub(super) pending: HashMap<[u8; 16], Pending>,
    /// Tier 2 rotation job to the approver tier of the bundle that started
    /// it. A restart rebuilds it from the journaled start approval.
    pub(super) rotation_tiers: HashMap<[u8; 16], ApproverTier>,
}

impl TeamState {
    /// Installs the roster a restore carried in.
    pub(super) fn set_carried(&mut self, roster: Roster) {
        self.roster = Some(roster);
    }
}

pub(super) struct Pending {
    pub(super) request_hash: [u8; 32],
    /// The request's wall-clock expiry.
    pub(super) expires_at: u64,
    /// The monotonic deadline of a request made in this process. A request
    /// rebuilt from the journal has none and expires on `expires_at`.
    pub(super) deadline: Option<Instant>,
    pub(super) target: String,
    /// The canonical request bytes, for the approvers' list.
    pub(super) request: Vec<u8>,
    /// The payload the request was made with. Memory only: a request rebuilt
    /// from the journal has none, and the requester supplies it again.
    pub(super) payload: Vec<u8>,
}

impl Pending {
    pub(super) fn expired(&self, now: u64) -> bool {
        match self.deadline {
            Some(d) => d <= Instant::now() || now >= self.expires_at,
            None => now >= self.expires_at,
        }
    }
}

pub(super) struct Consumed {
    pub(super) request_hash: [u8; 32],
    pub(super) outcome: ApprovalOutcome,
}

/// The requester id core binds into a request: the kernel UID of the peer that
/// asked, as `uid:<N>`. An approver enrolled under that id cannot approve it.
pub fn requester_of(uid: u32) -> String {
    format!("uid:{uid}")
}

/// What an operator asks core to put in front of the approvers.
#[derive(Debug, Clone)]
///
/// There is no requester field. Core derives the requester from the
/// authenticated peer's kernel UID ([`requester_of`]), so the rule that a
/// requester cannot approve its own request does not rest on a string the
/// caller chose (crypto review finding 3).
pub struct TeamRequestSpec {
    pub action: ApprovalAction,
    /// The secret path for an export. Fixed for a policy or roster change.
    pub target: String,
    /// The new canonical policy or roster. Empty for an export.
    pub payload: Vec<u8>,
    /// Mandatory for an export, none otherwise.
    pub recipient_key_hash: Option<[u8; 32]>,
    /// Seconds the request stays valid, 1 to [`MAX_VALIDITY_SECS`].
    pub validity_secs: u64,
}

/// One pending request as the approvers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub request: Vec<u8>,
    pub payload: Vec<u8>,
}

/// What an authorized export ceremony records. No ciphertext: see the module
/// doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportGrant {
    pub path: String,
    pub version: u64,
    pub recipient_key_hash: [u8; 32],
}

/// The result of an executed bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalOutcome {
    pub operation_id: [u8; 16],
    pub action: ApprovalAction,
    /// The policy epoch and roster epoch after the operation.
    pub policy_epoch: u64,
    pub roster_epoch: u64,
    /// Always [`ApproverTier::Software`] here.
    pub tier: ApproverTier,
    /// The approvers that signed. Empty for an outcome rebuilt after a
    /// restart: the journal keeps the count only.
    pub signers: Vec<String>,
    pub signer_count: usize,
    pub export: Option<ExportGrant>,
    /// True when this is the recorded outcome of a bundle executed earlier
    /// (a retry after a lost reply). Nothing was applied by this call.
    pub recorded: bool,
}

fn empty_hash() -> [u8; 32] {
    approval::hash(&[])
}

fn export_state_hash(e: &Entry) -> [u8; 32] {
    use crate::codec::{self, array, text, uint};
    approval::hash(&codec::encode(&array(vec![
        text(&e.path),
        uint(e.version),
        uint(u64::from(e.tier)),
        uint(u64::from(e.owner_uid)),
        text(&e.provider),
        uint(e.state as u64),
        uint(e.created),
    ])))
}

impl Replay {
    /// Rebuilds the roster and the consumed set from a journaled approval.
    pub(super) fn apply_team(&mut self, event: &Event) -> Result<(), JournalError> {
        if let Event::TeamRequested { time, request, .. } = event {
            let r = ApprovalRequest::decode(request)
                .map_err(|_| corrupt("journaled approval request invalid"))?;
            if Some(r.store_id) != self.store_id || r.store_incarnation != self.incarnation {
                return Err(corrupt("approval request for another incarnation"));
            }
            // A request that expired before this record is gone, so the set
            // stays as small as the live one.
            self.team.pending.retain(|_, p| p.expires_at > *time);
            if self.team.consumed.contains_key(&r.operation_id)
                || self.team.pending.contains_key(&r.operation_id)
            {
                return Err(corrupt("approval request journaled twice"));
            }
            self.team.pending.insert(
                r.operation_id,
                Pending {
                    request_hash: approval::hash(request),
                    expires_at: r.expires_at,
                    deadline: None,
                    target: r.target,
                    request: request.clone(),
                    payload: Vec::new(),
                },
            );
            return Ok(());
        }
        if let Event::TeamCarried { roster, policy, .. } = event {
            // Only the first team record of a restored incarnation may carry
            // state in, and never over a roster or a policy already held.
            let r = Roster::decode(roster).map_err(|_| corrupt("carried roster invalid"))?;
            if self.team.roster.is_some()
                || self.policy.is_some()
                || !self.team.consumed.is_empty()
                || Some(r.store_id) != self.store_id
            {
                return Err(corrupt("team state carried over existing state"));
            }
            if !policy.is_empty() {
                let p = Policy::decode(policy).map_err(|_| corrupt("carried policy invalid"))?;
                if Some(p.store_id) != self.store_id
                    || p.mode != Mode::Team
                    || p.roster_epoch != r.epoch
                {
                    return Err(corrupt("carried policy does not fit its roster"));
                }
                self.policy = Some(p);
            }
            self.team.roster = Some(r);
            return Ok(());
        }
        let Event::TeamApproval {
            kind,
            operation_id,
            request_hash,
            target_version,
            payload,
            policy_epoch: event_policy_epoch,
            roster_epoch: event_roster_epoch,
            tier,
            signers,
            recipient,
            ..
        } = event
        else {
            return Ok(());
        };
        if self.team.consumed.contains_key(operation_id) {
            return Err(corrupt("approval consumed twice"));
        }
        // The journaled request, when there is one, names the export path.
        let target = match self.team.pending.remove(operation_id) {
            Some(p) if p.request_hash != *request_hash => {
                return Err(corrupt("approval consumed another request"))
            }
            Some(p) => p.target,
            None => String::new(),
        };
        let mut outcome = ApprovalOutcome {
            operation_id: *operation_id,
            action: ApprovalAction::from_u8(*kind).unwrap_or(ApprovalAction::Export),
            policy_epoch: *event_policy_epoch,
            roster_epoch: *event_roster_epoch,
            tier: if *tier == ApproverTier::Hardware as u8 {
                ApproverTier::Hardware
            } else {
                ApproverTier::Software
            },
            signers: Vec::new(),
            signer_count: usize::from(*signers),
            export: None,
            recorded: true,
        };
        match ApprovalAction::from_u8(*kind) {
            Some(ApprovalAction::PolicyApply) => {
                let p = Policy::decode(payload).map_err(|_| corrupt("stored policy invalid"))?;
                let cur = self.policy.as_ref().map_or(0, |c| c.policy_epoch);
                let roster_ok = self
                    .team
                    .roster
                    .as_ref()
                    .is_some_and(|r| r.epoch == p.roster_epoch);
                if Some(p.store_id) != self.store_id
                    || p.mode != Mode::Team
                    || p.policy_epoch <= cur
                    || cur != *target_version
                    || !roster_ok
                {
                    return Err(corrupt("approved policy does not fit its base"));
                }
                outcome.policy_epoch = p.policy_epoch;
                self.policy = Some(p);
            }
            Some(ApprovalAction::RosterChange) => {
                let r = Roster::decode(payload).map_err(|_| corrupt("stored roster invalid"))?;
                let cur = self.team.roster.as_ref().map_or(0, |c| c.epoch);
                if Some(r.store_id) != self.store_id || r.epoch != cur + 1 || cur != *target_version
                {
                    return Err(corrupt("approved roster does not fit its base"));
                }
                outcome.roster_epoch = r.epoch;
                self.team.roster = Some(r);
            }
            Some(ApprovalAction::Export) => {
                outcome.export = Some(ExportGrant {
                    path: target,
                    version: *target_version,
                    recipient_key_hash: *recipient,
                });
            }
            // A rotation approval only consumes the operation. The rotation
            // step it authorized is its own journal record. A start names the
            // job, whose candidate custody carries this approver tier.
            Some(
                ApprovalAction::RotationStart
                | ApprovalAction::RotationActivate
                | ApprovalAction::RotationRetire,
            ) => {
                if *kind == ApprovalAction::RotationStart as u8 {
                    let job = super::rotation_ops::quorum_payload_job(payload)
                        .ok_or_else(|| corrupt("stored rotation approval invalid"))?;
                    self.team.rotation_tiers.insert(job, outcome.tier);
                }
            }
            // A seal migration approval only consumes the operation. The
            // migration is its own vault commit record (ADR 0026). The erase of the
            // retired seal (ADR 0029) is its own audit record.
            // The clear of incident blocks is its own journal record too
            // (ADR 0010).
            Some(
                ApprovalAction::SealMigrate
                | ApprovalAction::SealRetire
                | ApprovalAction::IncidentClear,
            ) => {}
            _ => return Err(corrupt("unknown approval action")),
        }
        self.team.consumed.insert(
            *operation_id,
            Consumed {
                request_hash: *request_hash,
                outcome,
            },
        );
        Ok(())
    }
}

impl Inner {
    /// The team state a vault carries: the roster and, while a team policy
    /// governs, that policy. `None` when the store has no roster.
    pub(super) fn team_anchor(&self) -> Option<TeamAnchor> {
        self.team_anchor_with(None, None)
    }

    /// As [`Self::team_anchor`], for the state after a pending change.
    fn team_anchor_with(
        &self,
        roster: Option<&Roster>,
        policy: Option<&Policy>,
    ) -> Option<TeamAnchor> {
        let roster = roster.or(self.team.roster.as_ref())?;
        let policy = policy
            .or(self.policy.as_ref())
            .filter(|p| p.mode == Mode::Team);
        Some(TeamAnchor {
            roster: roster.encode(),
            policy: policy.map(Policy::encode),
        })
    }

    /// The current version and state hash of what `action` targets, or `None`
    /// when the target does not exist.
    fn team_base(&self, action: ApprovalAction, target: &str) -> Option<(u64, [u8; 32])> {
        match action {
            ApprovalAction::PolicyApply => Some(match &self.policy {
                Some(p) => (p.policy_epoch, approval::hash(&p.encode())),
                None => (0, empty_hash()),
            }),
            ApprovalAction::RosterChange => Some(match &self.team.roster {
                Some(r) => (r.epoch, r.hash()),
                None => (0, empty_hash()),
            }),
            ApprovalAction::Export => self
                .vault
                .as_ref()
                .and_then(|v| v.latest_active(target))
                .map(|e| (e.version, export_state_hash(e))),
            _ => None,
        }
    }

    pub(super) fn drop_expired_pending(&mut self, now: u64) {
        self.team.pending.retain(|_, p| !p.expired(now));
    }

    pub(super) fn team_request(
        &mut self,
        uid: u32,
        spec: &TeamRequestSpec,
    ) -> Result<Vec<u8>, Refusal> {
        use Refusal::Approval as A;
        if !self.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        self.require_normal()?;
        let now = self.now()?;
        if spec.payload.len() > MAX_APPROVAL_PAYLOAD {
            return Err(A(ApprovalFault::BadPayload));
        }
        if spec.validity_secs == 0 || spec.validity_secs > MAX_VALIDITY_SECS {
            return Err(A(ApprovalFault::BadWindow));
        }
        let target = match spec.action {
            ApprovalAction::PolicyApply => "policy".to_string(),
            ApprovalAction::RosterChange => "roster".to_string(),
            ApprovalAction::Export => spec.target.clone(),
            _ => return Err(A(ApprovalFault::UnsupportedAction)),
        };
        if (spec.action == ApprovalAction::Export) != spec.recipient_key_hash.is_some() {
            return Err(A(ApprovalFault::BadPayload));
        }
        // An Export with a payload is a sync export (ADR 0041): the payload is
        // the target store, its incarnation and the exact (path, version)
        // list, and the target is the prefix.
        let sync_export = spec.action == ApprovalAction::Export && !spec.payload.is_empty();
        if sync_export
            && (super::secret_sync::decode_approval_payload(&spec.payload).is_none()
                || super::secret_sync::check_prefix(&spec.target).is_err())
        {
            return Err(A(ApprovalFault::BadPayload));
        }
        if spec.action == ApprovalAction::PolicyApply && Policy::decode(&spec.payload).is_err() {
            return Err(A(ApprovalFault::BadPayload));
        }
        if spec.action == ApprovalAction::RosterChange {
            Roster::decode(&spec.payload).map_err(A)?;
        }
        if spec.action != ApprovalAction::RosterChange && self.team.roster.is_none() {
            return Err(A(ApprovalFault::NoRoster));
        }
        let (target_version, expected_base_hash) = if sync_export {
            (0, approval::hash(&spec.payload))
        } else {
            self.team_base(spec.action, &target)
                .ok_or(A(ApprovalFault::BadPayload))?
        };
        self.drop_expired_pending(now);
        if self.team.pending.len() >= MAX_PENDING_APPROVALS {
            return Err(Refusal::Unavailable);
        }
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| Refusal::Unavailable)?;
        let request = ApprovalRequest {
            store_id: self.cfg.store_id,
            store_incarnation: self.incarnation,
            operation_id: random16()?,
            nonce,
            action: spec.action,
            target,
            target_version,
            expected_base_hash,
            payload_hash: approval::hash(&spec.payload),
            requester_id: requester_of(uid),
            requester_assurance: 0,
            policy_epoch: self.policy.as_ref().map_or(0, |p| p.policy_epoch),
            roster_epoch: self.team.roster.as_ref().map_or(0, |r| r.epoch),
            issued_at: now,
            expires_at: now + spec.validity_secs,
            recipient_key_hash: spec.recipient_key_hash,
        };
        let bytes = request.encode();
        // Journaled before it is kept or returned: a request the approvers
        // can see is a request a restart rebuilds.
        if !self.defeat_pending_journal() {
            self.commit(
                Event::TeamRequested {
                    time: now,
                    actor_uid: uid,
                    request: bytes.clone(),
                },
                None,
            )?;
        }
        self.team.pending.insert(
            request.operation_id,
            Pending {
                request_hash: approval::hash(&bytes),
                expires_at: request.expires_at,
                deadline: Some(Instant::now() + Duration::from_secs(spec.validity_secs)),
                target: request.target.clone(),
                request: bytes.clone(),
                payload: spec.payload.clone(),
            },
        );
        Ok(bytes)
    }

    #[cfg(test)]
    fn defeat_quorum(&self) -> bool {
        self.cfg.defeat_approval_quorum
    }

    #[cfg(test)]
    fn defeat_pending_journal(&self) -> bool {
        self.cfg.defeat_pending_journal
    }
    #[cfg(not(test))]
    fn defeat_pending_journal(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn defeat_stale_check(&self) -> bool {
        self.cfg.defeat_approval_stale_check
    }
    #[cfg(not(test))]
    fn defeat_stale_check(&self) -> bool {
        false
    }

    pub(super) fn team_execute(
        &mut self,
        uid: u32,
        bundle_bytes: &[u8],
    ) -> Result<ApprovalOutcome, Refusal> {
        use Refusal::Approval as A;
        if !self.cfg.admins.contains(&uid) {
            return Err(Refusal::Unauthorized);
        }
        self.require_normal()?;
        let now = self.now()?;
        let bundle = Bundle::decode(bundle_bytes).map_err(A)?;
        let req = ApprovalRequest::decode(&bundle.request).map_err(A)?;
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
        let request_hash = approval::hash(&bundle.request);
        if let Some(done) = self.team.consumed.get(&req.operation_id) {
            // The same request again: the reply was lost. Return what was
            // recorded and apply nothing. Another request on this ID replays.
            if done.request_hash == request_hash {
                return Ok(ApprovalOutcome {
                    recorded: true,
                    ..done.outcome.clone()
                });
            }
            return Err(A(ApprovalFault::Replayed));
        }
        match self.team.pending.get(&req.operation_id) {
            Some(p) if p.request_hash == request_hash => {
                if p.expired(now) {
                    self.team.pending.remove(&req.operation_id);
                    return Err(A(ApprovalFault::Expired));
                }
            }
            _ => return Err(A(ApprovalFault::NotPending)),
        }
        // Which roster signs, and which proposes.
        let proposed = match req.action {
            ApprovalAction::RosterChange => Some(Roster::decode(&bundle.payload).map_err(A)?),
            _ => None,
        };
        let defeat = VerifyOptions::default();
        #[cfg(test)]
        let defeat = VerifyOptions {
            defeat_quorum: self.defeat_quorum(),
            ..defeat
        };
        let verified = match (&self.team.roster, &proposed) {
            (None, Some(new)) if req.action == ApprovalAction::RosterChange => {
                approval::verify_bundle(
                    &bundle,
                    new,
                    now,
                    VerifyOptions {
                        bootstrap: true,
                        ..defeat
                    },
                )
            }
            (Some(cur), _) => approval::verify_bundle(
                &bundle,
                cur,
                now,
                VerifyOptions {
                    proof_roster: proposed.as_ref(),
                    ..defeat
                },
            ),
            (None, _) => return Err(A(ApprovalFault::NoRoster)),
        }
        .map_err(A)?;
        if !self.defeat_stale_check() {
            let want_target = match req.action {
                ApprovalAction::PolicyApply => "policy",
                ApprovalAction::RosterChange => "roster",
                _ => req.target.as_str(),
            };
            if req.target != want_target {
                return Err(A(ApprovalFault::BadPayload));
            }
            let cur_policy = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let cur_roster = self.team.roster.as_ref().map_or(0, |r| r.epoch);
            if req.policy_epoch != cur_policy
                || (req.action != ApprovalAction::RosterChange && req.roster_epoch != cur_roster)
            {
                return Err(A(ApprovalFault::StalePrecondition));
            }
            // A sync export binds its exact versions in the payload, which the
            // source checks against what it would export (ADR 0041).
            let base = if req.action == ApprovalAction::Export && !bundle.payload.is_empty() {
                Some((0, approval::hash(&bundle.payload)))
            } else {
                self.team_base(req.action, &req.target)
            };
            match base {
                Some((v, h)) if v == req.target_version && h == req.expected_base_hash => {}
                _ => return Err(A(ApprovalFault::StalePrecondition)),
            }
        }
        let mut export = None;
        let mut new_policy = None;
        let mut new_roster = None;
        match req.action {
            ApprovalAction::PolicyApply => {
                let p = Policy::decode(&bundle.payload).map_err(Refusal::BadPolicy)?;
                if p.store_id != self.cfg.store_id {
                    return Err(Refusal::WrongStore);
                }
                if p.mode != Mode::Team {
                    return Err(A(ApprovalFault::BadPayload));
                }
                let roster_epoch = self.team.roster.as_ref().map_or(0, |r| r.epoch);
                if p.roster_epoch != roster_epoch {
                    return Err(A(ApprovalFault::BadPayload));
                }
                if p.policy_epoch <= self.policy.as_ref().map_or(0, |c| c.policy_epoch) {
                    return Err(Refusal::PolicyRegression);
                }
                new_policy = Some(p);
            }
            ApprovalAction::RosterChange => {
                let new = proposed.expect("a roster change decoded its payload");
                let cur_epoch = self.team.roster.as_ref().map_or(0, |r| r.epoch);
                if new.store_id != self.cfg.store_id || new.epoch != cur_epoch + 1 {
                    return Err(A(ApprovalFault::BadRoster));
                }
                if let Some(old) = &self.team.roster {
                    for e in new.entries.iter().filter(|e| !e.revoked) {
                        let unchanged = old
                            .entries
                            .iter()
                            .any(|o| o.id == e.id && o.public_key == e.public_key && !o.revoked);
                        // A new or re-keyed approver proves possession of the
                        // NEW key. A signature with the old key does not.
                        if !unchanged && !verified.proven.contains(&e.id) {
                            return Err(A(ApprovalFault::PossessionMissing));
                        }
                    }
                }
                new_roster = Some(new);
            }
            ApprovalAction::Export => {
                if !bundle.payload.is_empty()
                    && super::secret_sync::decode_approval_payload(&bundle.payload).is_none()
                {
                    return Err(A(ApprovalFault::BadPayload));
                }
                let recipient = req.recipient_key_hash.ok_or(A(ApprovalFault::BadPayload))?;
                export = Some(ExportGrant {
                    path: req.target.clone(),
                    version: req.target_version,
                    recipient_key_hash: recipient,
                });
            }
            _ => return Err(A(ApprovalFault::UnsupportedAction)),
        }
        let policy_epoch = new_policy
            .as_ref()
            .map_or(req.policy_epoch, |p| p.policy_epoch);
        let roster_epoch = new_roster.as_ref().map_or_else(
            || self.team.roster.as_ref().map_or(0, |r| r.epoch),
            |r| r.epoch,
        );
        let meta = Meta::new(
            uid,
            AuditAction::TeamApproval,
            req.operation_id,
            policy_epoch,
            OUTCOME_ALLOWED_SOFTWARE_APPROVERS,
        )
        .with_detail(request_hash);
        // A change to the roster or the team policy is stamped into the vault
        // FIRST, so a backup taken after it can only restore into team mode.
        // A crash between the two records leaves the vault one step ahead of
        // the journal, which restores stricter or equal, never looser.
        if new_policy.is_some() || new_roster.is_some() {
            if let (Some(cur), true) = (&self.vault, self.seal.is_some()) {
                let mut next = cur.clone();
                next.counter += 1;
                next.team = self.team_anchor_with(new_roster.as_ref(), new_policy.as_ref());
                let meta_outcome = OUTCOME_ALLOWED_SOFTWARE_APPROVERS;
                self.commit_vault_detail(
                    next,
                    journal::VAULT_TEAM,
                    AuditAction::TeamApproval,
                    uid,
                    meta_outcome,
                    now,
                    request_hash,
                )?;
            }
        }
        // One record consumes the operation and applies it.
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
                recipient: req.recipient_key_hash.unwrap_or([0; 32]),
                payload: bundle.payload.clone(),
            },
            Some(meta),
        )?;
        self.team.pending.remove(&req.operation_id);
        if let Some(p) = new_policy {
            self.policy = Some(p);
        }
        if let Some(r) = new_roster {
            self.team.roster = Some(r);
        }
        let outcome = ApprovalOutcome {
            operation_id: req.operation_id,
            action: req.action,
            policy_epoch,
            roster_epoch,
            tier: verified.tier,
            signer_count: verified.signers.len(),
            signers: verified.signers,
            export,
            recorded: false,
        };
        self.team.consumed.insert(
            req.operation_id,
            Consumed {
                request_hash,
                outcome: outcome.clone(),
            },
        );
        Ok(outcome)
    }
}

impl Runtime {
    /// Creates a pending request and returns its canonical bytes for the
    /// approvers. Only a configured administrator.
    pub fn approval_request(&self, uid: u32, spec: &TeamRequestSpec) -> Result<Vec<u8>, Refusal> {
        let mut g = self.guard()?;
        match g.team_request(uid, spec) {
            Ok(b) => Ok(b),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, [0; 16], e),
        }
    }

    /// Executes a bundle of approver signatures. See the module doc.
    pub fn approval_execute(&self, uid: u32, bundle: &[u8]) -> Result<ApprovalOutcome, Refusal> {
        let mut g = self.guard()?;
        let op = Bundle::decode(bundle)
            .ok()
            .and_then(|b| ApprovalRequest::decode(&b.request).ok())
            .map_or([0; 16], |r| r.operation_id);
        match g.team_execute(uid, bundle) {
            Ok(o) => Ok(o),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, op, e),
        }
    }

    /// The still-valid pending requests, oldest first, each with the payload
    /// it was made with (empty for one rebuilt after a restart). Only a
    /// configured administrator: the approver reads it to review and sign.
    pub fn approval_pending(&self, uid: u32) -> Result<Vec<PendingRequest>, Refusal> {
        let mut g = self.guard()?;
        if !g.cfg.admins.contains(&uid) {
            return g.refuse(
                uid,
                AuditAction::TeamApproval,
                [0; 16],
                Refusal::Unauthorized,
            );
        }
        let now = g.now()?;
        g.drop_expired_pending(now);
        let mut out: Vec<(u64, PendingRequest)> = g
            .team
            .pending
            .values()
            .filter_map(|p| {
                let r = ApprovalRequest::decode(&p.request).ok()?;
                Some((
                    r.issued_at,
                    PendingRequest {
                        request: p.request.clone(),
                        payload: p.payload.clone(),
                    },
                ))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.request.cmp(&b.1.request)));
        Ok(out.into_iter().map(|(_, r)| r).collect())
    }

    /// The roster for the peer at `uid`: only a configured administrator.
    pub fn roster_for(&self, uid: u32) -> Result<Option<Roster>, Refusal> {
        let mut g = self.guard()?;
        if !g.cfg.admins.contains(&uid) {
            return g.refuse(
                uid,
                AuditAction::TeamApproval,
                [0; 16],
                Refusal::Unauthorized,
            );
        }
        Ok(g.team.roster.clone())
    }

    /// The enrolled roster, if any. No caller check: library use only.
    pub fn roster(&self) -> Result<Option<Roster>, Refusal> {
        Ok(self.guard()?.team.roster.clone())
    }
}

#[cfg(test)]
#[path = "team_tests.rs"]
mod tests;
