//! The quorum clear of `TooManyIncidents` blocks in team mode (ADR 0010,
//! ADR 0004, ADR 0001). It works as the seal steps do (ADR 0029).
//!
//! * The request ([`Runtime::incident_clear_request`]) binds action 12, the
//!   target `incident-blocks`, the newest saved block's latch sequence as the
//!   target version, and the payload: every saved block with its source name
//!   where policy or configuration still names it. The base hash is the
//!   payload hash.
//! * [`Runtime::clear_incident_blocks_approved`] verifies the bundle against
//!   the roster and refuses one whose blocks are no longer the saved ones
//!   (`StalePrecondition`). The consumption is journaled (`TeamApproval`)
//!   BEFORE the clear, so a crash between them leaves the blocks in place and
//!   the approvers sign a new request.

use std::time::{Duration, Instant};

use super::*;
use crate::approval::{
    self, ApprovalAction, ApprovalFault, ApprovalRequest, Bundle, VerifyOptions, MAX_VALIDITY_SECS,
};
use crate::audit::OUTCOME_ALLOWED_SOFTWARE_APPROVERS;
use crate::codec::{self, array, bytes, text, uint, Fields};
use crate::latch::{source_scope, Scope, SLOTS};
use crate::runtime::team_ops::{Consumed, Pending, MAX_PENDING_APPROVALS};

const PAYLOAD_DOMAIN: &str = "ccsd-incident-clear-quorum-v1";
const TARGET: &str = "incident-blocks";
/// Longest source name a payload entry shows. A longer one is left out.
const MAX_NAME: usize = 128;

fn a(f: ApprovalFault) -> Refusal {
    Refusal::Approval(f)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What an approver reads of a clear's payload: every block it lifts. A
/// payload that is not core's schema, or that names a source the block is not
/// for, is `BadPayload`, so an approver key is never put to bytes the approver
/// cannot read.
pub fn describe_incident_clear_payload(payload: &[u8]) -> Result<String, ApprovalFault> {
    let bad = |_| ApprovalFault::BadPayload;
    let value = codec::decode_canonical(payload, approval::MAX_APPROVAL_PAYLOAD).map_err(bad)?;
    let mut f = Fields::new(&value).map_err(bad)?;
    if f.text(64).map_err(bad)? != PAYLOAD_DOMAIN {
        return Err(ApprovalFault::BadPayload);
    }
    let mut blocks = f.array(SLOTS).map_err(bad)?;
    f.finish().map_err(bad)?;
    if blocks.remaining() == 0 {
        return Err(ApprovalFault::BadPayload);
    }
    let mut out = format!("clears {} saved incident blocks\n", blocks.remaining());
    while blocks.remaining() > 0 {
        let mut b = blocks.array(4).map_err(bad)?;
        let seq = b.u64().map_err(bad)?;
        let kind = b.u8().map_err(bad)?;
        let id: [u8; 16] = b.fixed().map_err(bad)?;
        let name = b.text(MAX_NAME).map_err(bad)?;
        b.finish().map_err(bad)?;
        let line = match Scope::from_parts(kind, id) {
            Some(Scope::Lease(_)) if name.is_empty() => format!("lease {}", hex(&id)),
            Some(s @ Scope::Source(_)) if name.is_empty() => {
                format!("source digest {}", hex(&s.id_bytes()))
            }
            Some(s @ Scope::Source(_)) if source_scope(name) == s => {
                format!("source {}", name.escape_debug())
            }
            _ => return Err(ApprovalFault::BadPayload),
        };
        out.push_str(&format!("  block {seq} {line}\n"));
    }
    Ok(out)
}

impl Inner {
    /// Test-only: a team store clears on one administrator, with no bundle.
    pub(super) fn defeat_clear_quorum(&self) -> bool {
        #[cfg(test)]
        {
            self.cfg.defeat_clear_quorum
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn clear_payload(&self, blocks: &[(u64, Scope)]) -> Vec<u8> {
        let names = self.registered_sources();
        let entries = blocks
            .iter()
            .map(|(seq, scope)| {
                let name = names
                    .iter()
                    .find(|n| n.len() <= MAX_NAME && source_scope(n) == *scope)
                    .map_or("", String::as_str);
                array(vec![
                    uint(*seq),
                    uint(u64::from(scope.kind())),
                    bytes(&scope.id_bytes()),
                    text(name),
                ])
            })
            .collect();
        codec::encode(&array(vec![text(PAYLOAD_DOMAIN), array(entries)]))
    }

    fn incident_clear_pending(
        &mut self,
        uid: u32,
        validity_secs: u64,
    ) -> Result<PendingRequest, Refusal> {
        self.require_admin(uid)?;
        self.require_normal()?;
        let roster_epoch = self
            .team
            .roster
            .as_ref()
            .ok_or(a(ApprovalFault::NoRoster))?
            .epoch;
        if validity_secs == 0 || validity_secs > MAX_VALIDITY_SECS {
            return Err(a(ApprovalFault::BadWindow));
        }
        let now = self.now()?;
        let blocks = self.clearable_blocks()?;
        let payload = self.clear_payload(&blocks);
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
            action: ApprovalAction::IncidentClear,
            target: TARGET.to_string(),
            target_version: blocks.iter().map(|(seq, _)| *seq).max().unwrap_or(0),
            expected_base_hash: approval::hash(&payload),
            payload_hash: approval::hash(&payload),
            requester_id: requester_of(uid),
            requester_assurance: 0,
            policy_epoch: self.policy.as_ref().map_or(0, |p| p.policy_epoch),
            roster_epoch,
            issued_at: now,
            expires_at: now + validity_secs,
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
                deadline: Some(Instant::now() + Duration::from_secs(validity_secs)),
                target: request.target,
                request: raw.clone(),
                payload: payload.clone(),
            },
        );
        Ok(PendingRequest {
            request: raw,
            payload,
        })
    }

    /// Verifies and consumes a bundle for the saved blocks. Returns them with
    /// the time of the consumption.
    fn incident_clear_consume(
        &mut self,
        uid: u32,
        bundle_bytes: &[u8],
    ) -> Result<(Vec<(u64, Scope)>, u64), Refusal> {
        self.require_admin(uid)?;
        self.require_normal()?;
        let now = self.now()?;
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
        if req.action != ApprovalAction::IncidentClear || req.target != TARGET {
            return Err(a(ApprovalFault::BadPayload));
        }
        let request_hash = approval::hash(&bundle.request);
        if self.team.consumed.contains_key(&req.operation_id) {
            return Err(a(ApprovalFault::Replayed));
        }
        match self.team.pending.get(&req.operation_id) {
            Some(p) if p.request_hash == request_hash => {
                if p.expired(now) {
                    self.team.pending.remove(&req.operation_id);
                    return Err(a(ApprovalFault::Expired));
                }
            }
            _ => return Err(a(ApprovalFault::NotPending)),
        }
        let roster = self.team.roster.clone().ok_or(a(ApprovalFault::NoRoster))?;
        let verified =
            approval::verify_bundle(&bundle, &roster, now, VerifyOptions::default()).map_err(a)?;
        if req.policy_epoch != self.policy.as_ref().map_or(0, |p| p.policy_epoch)
            || req.roster_epoch != roster.epoch
        {
            return Err(a(ApprovalFault::StalePrecondition));
        }
        let blocks = self.clearable_blocks()?;
        // The approvers signed these blocks. A block saved since is not theirs.
        let expected = self.clear_payload(&blocks);
        if bundle.payload != expected || req.expected_base_hash != approval::hash(&expected) {
            return Err(a(ApprovalFault::StalePrecondition));
        }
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
        Ok((blocks, now))
    }
}

impl Runtime {
    /// Puts a clear of every saved block before the approvers: returns the
    /// canonical request and the payload they review and sign. Administrators
    /// only, in a store with a roster.
    pub fn incident_clear_request(
        &self,
        uid: u32,
        validity_secs: u64,
    ) -> Result<PendingRequest, Refusal> {
        let mut g = self.guard()?;
        match g.incident_clear_pending(uid, validity_secs) {
            Ok(r) => Ok(r),
            Err(e) => g.refuse(uid, AuditAction::TeamApproval, [0; 16], e),
        }
    }

    /// Clears the saved blocks a verified quorum bundle names. The bundle is
    /// spent even if the clear then fails: the approvers sign a new request. A
    /// refused bundle is audited as a refused clear.
    pub fn clear_incident_blocks_approved(
        &self,
        uid: u32,
        bundle: &[u8],
    ) -> Result<ClearedBlocks, Refusal> {
        let mut g = self.guard()?;
        let op = Bundle::decode(bundle)
            .ok()
            .and_then(|b| ApprovalRequest::decode(&b.request).ok())
            .map_or([0; 16], |r| r.operation_id);
        match g.incident_clear_consume(uid, bundle) {
            Ok((blocks, now)) => {
                g.lift_blocks(uid, blocks, now, OUTCOME_ALLOWED_SOFTWARE_APPROVERS)
            }
            Err(e) => g.refuse(uid, AuditAction::IncidentBlockClear, op, e),
        }
    }
}
