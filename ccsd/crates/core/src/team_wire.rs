//! Team authorization wire mapping (ADR 0001; message types 113 to 120): the
//! conversions between the typed team library ([`crate::team_ops`]) and the
//! `ccsd-protocol` team messages, and the daemon's one dispatch of them.
//!
//! Core decides every caller from the connection's kernel peer UID, which the
//! daemon passes as `uid`. No body names a caller, and the request message has
//! no requester field: [`Runtime::approval_request`] binds `uid:<UID>` as the
//! requester ([`crate::runtime::requester_of`]), so a requester cannot be
//! named by the message. Only a configured administrator may use any of the
//! four calls. An unknown action code is refused `UnsupportedAction`, never
//! mapped to a default.
//!
//! Not proven by the wire alone: it carries the request and the bundle as
//! opaque bytes that the library checks. The approver keys are software keys
//! and the approver process need not run on the daemon host.

use ccsd_protocol as p;
use ccsd_protocol::team_wire as w;

use crate::approval::{ApprovalAction, ApprovalFault, ApproverTier};
use crate::runtime::{ApprovalOutcome, Refusal, Runtime, TeamRequestSpec};

/// Most bytes of pending requests and payloads one reply carries: under the
/// frame limit, with room.
const MAX_PENDING_REPLY_BYTES: usize = 512 * 1024;

pub fn outcome_to_wire(o: &ApprovalOutcome) -> w::TeamOutcomeWire {
    w::TeamOutcomeWire {
        operation_id: o.operation_id,
        action: o.action as u8,
        policy_epoch: o.policy_epoch,
        roster_epoch: o.roster_epoch,
        tier: o.tier as u8,
        signers: o.signers.clone(),
        signer_count: o.signer_count as u64,
        export: o.export.as_ref().map(|e| w::TeamExportWire {
            path: e.path.clone(),
            version: e.version,
            recipient_key_hash: e.recipient_key_hash,
        }),
        recorded: o.recorded,
    }
}

/// The library's spec from a wire request. The requester is never in it.
pub fn spec_from_wire(r: w::TeamRequestWire) -> Result<TeamRequestSpec, Refusal> {
    let action = ApprovalAction::from_u8(r.action)
        .ok_or(Refusal::Approval(ApprovalFault::UnsupportedAction))?;
    Ok(TeamRequestSpec {
        action,
        target: r.target,
        payload: r.payload,
        recipient_key_hash: r.recipient_key_hash,
        validity_secs: r.validity_secs,
    })
}

/// Answers one team request from the peer at `uid`.
pub fn serve(rt: &Runtime, uid: u32, m: p::Message) -> Result<p::Message, Refusal> {
    use p::Message as M;
    match m {
        M::TeamRequest { request } => {
            let spec = spec_from_wire(request)?;
            rt.approval_request(uid, &spec)
                .map(|request| M::TeamRequestReply { request })
        }
        M::TeamExecute { bundle } => rt.approval_execute(uid, &bundle).map(|o| {
            debug_assert_eq!(o.tier, ApproverTier::Software);
            M::TeamOutcome {
                outcome: outcome_to_wire(&o),
            }
        }),
        M::TeamRosterRequest => rt.roster_for(uid).map(|r| M::TeamRoster {
            roster: r.map(|r| r.encode()).unwrap_or_default(),
        }),
        M::TeamPendingRequest => rt.approval_pending(uid).map(|all| {
            let mut used = 0usize;
            let mut items = Vec::new();
            for r in all {
                used += r.request.len() + r.payload.len();
                if used > MAX_PENDING_REPLY_BYTES {
                    break;
                }
                items.push(w::TeamPendingWire {
                    request: r.request,
                    payload: r.payload,
                });
            }
            M::TeamPending { items }
        }),
        // The daemon routes only the four requests here.
        _ => Err(Refusal::Unavailable),
    }
}
