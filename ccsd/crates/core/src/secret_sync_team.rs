//! Team-mode approval of a sync export (ADR 0041, ADR 0001 action `Export`).
//! A child of [`crate::runtime`], beside `secret_sync.rs`.
//!
//! A team-mode source exports only under an `Export` bundle whose request
//! names the prefix as its target, the offer's recipient key hash, and whose
//! payload is the canonical (target store ID, target incarnation, exact
//! (path, version) list) the source would export now. The bundle is checked
//! against that before it is executed, so a mismatched bundle is not consumed.
//! Executing it consumes it in one journal record, so it is refused on a
//! second export, also after a restart.

use ccsd_protocol::sync_wire::SyncApprovalRequestWire;

use super::secret_sync::{sf, SyncFault, SYNC_OFFER_TTL_SECS};
use super::team_ops::TeamRequestSpec;
use super::*;
use crate::approval::{ApprovalAction, ApprovalFault, ApprovalRequest, Bundle};

impl Inner {
    /// Team mode: the approval request of a sync export, valid for as long
    /// as the target keeps its offer.
    pub(super) fn sync_approval_request(
        &mut self,
        uid: u32,
        prefix: &str,
        key_hash: [u8; 32],
        payload: &[u8],
    ) -> Result<SyncApprovalRequestWire, Refusal> {
        let spec = TeamRequestSpec {
            action: ApprovalAction::Export,
            target: prefix.to_string(),
            payload: payload.to_vec(),
            recipient_key_hash: Some(key_hash),
            validity_secs: SYNC_OFFER_TTL_SECS,
        };
        let request = self.team_request(uid, &spec)?;
        Ok(SyncApprovalRequestWire {
            request,
            payload: payload.to_vec(),
            key_hash,
        })
    }

    /// Team mode: checks the Export bundle against this exact run, then
    /// executes it, which consumes it.
    pub(super) fn sync_consume_approval(
        &mut self,
        uid: u32,
        prefix: &str,
        key_hash: [u8; 32],
        payload: &[u8],
        bundle: &[u8],
    ) -> Result<(), Refusal> {
        let mismatch = || sf(SyncFault::ExportApprovalMismatch);
        let b = Bundle::decode(bundle).map_err(|_| mismatch())?;
        let req = ApprovalRequest::decode(&b.request).map_err(|_| mismatch())?;
        // A consumed bundle is refused as such before anything else, also
        // after a restart (the consumed set is rebuilt from the journal).
        if self.team.consumed.contains_key(&req.operation_id) {
            return Err(Refusal::Approval(ApprovalFault::Replayed));
        }
        if req.action != ApprovalAction::Export
            || req.target != prefix
            || req.recipient_key_hash != Some(key_hash)
            || b.payload != payload
        {
            return Err(mismatch());
        }
        let outcome = self.team_execute(uid, bundle)?;
        if outcome.recorded {
            return Err(Refusal::Approval(ApprovalFault::Replayed));
        }
        Ok(())
    }
}
