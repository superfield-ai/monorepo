//! Fence wire mapping (ADR 0027): the conversions between the writer fence and
//! the `ccsd-protocol` fence messages (types 176 to 178), and the daemon's one
//! dispatch of them.
//!
//! Core decides the caller from the connection's kernel peer UID, which the
//! daemon passes as `uid`. Only an administrator reads the fence or submits to
//! it. No body carries a key. An unknown submit kind or evidence that does not
//! decode is refused, never mapped to a default.

use ccsd_protocol as p;
use ccsd_protocol::fence_wire as w;

use crate::fencing::{Blocker, EvidenceKind, FenceState, Item1Part};
use crate::fencing_wire as codec;
use crate::runtime::{FenceFault, FenceStep, FenceView, Refusal, Runtime};

fn bad() -> Refusal {
    Refusal::Fence(FenceFault::BadEvidence)
}

pub fn view_to_wire(v: &FenceView) -> w::FenceStatusWire {
    let part = |p: Item1Part| match p {
        Item1Part::SealRevoked => 1,
        Item1Part::ProvidersDisabled => 2,
        Item1Part::GatewayRemoved => 3,
        Item1Part::IncarnationRecorded => 4,
    };
    w::FenceStatusWire {
        state: match v.state {
            FenceState::Requested => w::FENCE_STATE_REQUESTED,
            FenceState::Fenced => w::FENCE_STATE_FENCED,
            FenceState::Verified => w::FENCE_STATE_VERIFIED,
            FenceState::Activated => w::FENCE_STATE_ACTIVATED,
        },
        missing: v
            .missing
            .iter()
            .map(|b| match b {
                Blocker::Item1(p) => part(*p),
                Blocker::Item2 => w::FENCE_MISSING_ITEM2,
                Blocker::State(_) => w::FENCE_MISSING_STATE,
            })
            .collect(),
        item2: v.item2.map_or(0, |k| match k {
            EvidenceKind::InfrastructureRecord => 1,
            EvidenceKind::ManualAttestation => 2,
            EvidenceKind::ExpiryWait => 3,
        }),
        store_id: v.request.store_id,
        old_instance: v.request.old_instance,
        new_instance: v.request.new_instance,
        new_incarnation: v.request.new_incarnation,
        nonce: v.request.nonce,
        unfenced_end_condition: v.unfenced_end_condition.clone().unwrap_or_default(),
    }
}

/// Serves one fence message for the caller `uid`.
pub fn serve(rt: &Runtime, uid: u32, m: p::Message) -> Result<p::Message, Refusal> {
    use p::Message as M;
    let view = match m {
        M::FenceStatusRequest => rt.fence_view(uid)?,
        M::FenceSubmit { kind, evidence } => match kind {
            w::FENCE_SUBMIT_ITEM1 => rt.fence_submit(uid, FenceStep::Item1)?,
            w::FENCE_SUBMIT_INFRASTRUCTURE => {
                let r = codec::decode_termination(&evidence).map_err(|_| bad())?;
                rt.fence_submit(uid, FenceStep::Infrastructure(&r))?
            }
            w::FENCE_SUBMIT_MANUAL => {
                let r = codec::decode_attestation(&evidence).map_err(|_| bad())?;
                rt.fence_submit(uid, FenceStep::Manual(&r))?
            }
            w::FENCE_SUBMIT_EXPIRY_WAIT => rt.fence_submit(uid, FenceStep::ExpiryWait)?,
            w::FENCE_SUBMIT_UNFENCED => {
                let r = codec::decode_exception(&evidence).map_err(|_| bad())?;
                rt.fence_submit(uid, FenceStep::Unfenced(&r))?
            }
            w::FENCE_SUBMIT_ACTIVATE => rt.fence_submit(uid, FenceStep::Activate)?,
            _ => return Err(bad()),
        },
        _ => return Err(Refusal::Unavailable),
    };
    Ok(M::FenceStatus {
        status: view_to_wire(&view),
    })
}
