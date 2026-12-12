//! Seal migration wire mapping (ADR 0029; message types 180 to 183): the
//! conversions between the seal library ([`crate::seal_migration`]) and the
//! `ccsd-protocol` seal messages, and the daemon's one dispatch of them.
//!
//! Core decides the caller from the connection's kernel peer UID, which the
//! daemon passes as `uid`. Only an administrator runs or requests a step. An
//! unknown op or target is refused, never mapped to a default. A plain call
//! with no bundle is `QuorumRequired` in team mode, and a bundle runs the
//! approved path. A socket path that is empty for an operator target is
//! refused.

use std::path::PathBuf;

use ccsd_protocol as p;
use ccsd_protocol::seal_wire as w;

use crate::runtime::{Refusal, Runtime, SealMigrationReport, SealTarget};

fn bad() -> Refusal {
    Refusal::Unavailable
}

/// The library target a wire target names.
pub fn target_of(target: u8, socket: &str) -> Result<SealTarget, Refusal> {
    match target {
        w::SEAL_TARGET_ROTATE_KEK if socket.is_empty() => Ok(SealTarget::RotateKek),
        w::SEAL_TARGET_OPERATOR if !socket.is_empty() => Ok(SealTarget::Operator {
            socket: PathBuf::from(socket),
        }),
        _ => Err(bad()),
    }
}

fn report_to_wire(r: &SealMigrationReport) -> w::SealResultWire {
    w::SealResultWire {
        op: w::SEAL_OP_MIGRATE,
        entries_rewrapped: r.entries_rewrapped as u64,
        from_profile: r.from_profile.to_string(),
        to_profile: r.to_profile.to_string(),
        from_epoch: r.from_epoch,
        to_epoch: r.to_epoch,
        vault_counter: r.vault_counter,
        manifest_hash: r.manifest_hash,
    }
}

fn erased() -> w::SealResultWire {
    w::SealResultWire {
        op: w::SEAL_OP_ERASE_RETIRED,
        entries_rewrapped: 0,
        from_profile: String::new(),
        to_profile: String::new(),
        from_epoch: 0,
        to_epoch: 0,
        vault_counter: 0,
        manifest_hash: [0; 32],
    }
}

/// Whether a store opened by `ccsd --migrate-from-software-kek` answers `m`
/// (feature `ccsd-software-seal-retired`). It answers `Ping`, the responder's
/// `ConfirmReconcile`, and the two seal steps of its move: a migration to the
/// operator seal service and the erase of the retired software KEK, each as a
/// run or as the request its approvers sign. A KEK rotation is not one of them.
pub fn migrate_only_admits(m: &p::Message) -> bool {
    use p::Message as M;
    let step = |op: u8, target: u8| match op {
        w::SEAL_OP_MIGRATE => target == w::SEAL_TARGET_OPERATOR,
        w::SEAL_OP_ERASE_RETIRED => target == 0,
        _ => false,
    };
    match m {
        M::Ping(_) | M::ConfirmReconcile => true,
        M::SealRun { run } => step(run.op, run.target),
        M::SealQuorumRequest { request } => step(request.op, request.target),
        _ => false,
    }
}

/// Serves one seal message for the caller `uid`.
pub fn serve(rt: &Runtime, uid: u32, m: p::Message) -> Result<p::Message, Refusal> {
    use p::Message as M;
    match m {
        M::SealRun { run } => {
            let result = match run.op {
                w::SEAL_OP_MIGRATE => {
                    let target = target_of(run.target, &run.socket)?;
                    let r = if run.bundle.is_empty() {
                        rt.seal_migrate(uid, &target)?
                    } else {
                        rt.seal_migrate_approved(uid, &run.bundle, &target)?
                    };
                    report_to_wire(&r)
                }
                w::SEAL_OP_ERASE_RETIRED if run.target == 0 && run.socket.is_empty() => {
                    if run.bundle.is_empty() {
                        rt.erase_retired_seal(uid)?;
                    } else {
                        rt.erase_retired_seal_approved(uid, &run.bundle)?;
                    }
                    erased()
                }
                _ => return Err(bad()),
            };
            Ok(M::SealResult { result })
        }
        M::SealQuorumRequest { request } => {
            let pending = match request.op {
                w::SEAL_OP_MIGRATE => {
                    let target = target_of(request.target, &request.socket)?;
                    rt.seal_migration_request(uid, &target, request.validity_secs)?
                }
                w::SEAL_OP_ERASE_RETIRED if request.target == 0 && request.socket.is_empty() => {
                    rt.seal_retire_request(uid, request.validity_secs)?
                }
                _ => return Err(bad()),
            };
            Ok(M::SealQuorumReply {
                request: pending.request,
                payload: pending.payload,
            })
        }
        // The daemon routes only the two requests here.
        _ => Err(Refusal::Unavailable),
    }
}
