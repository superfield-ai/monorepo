//! The seal service's own KEK rotation (ADR 0037, ADR 0026, ADR 0029).
//!
//! A child of `operator_seal`, so it reaches the service's private state.
//!
//! The steps, in order, with who runs each:
//!
//! 1. `stage` (operator): the service makes `software.kek.next`, epoch one
//!    above the current KEK. From then on the service opens both. Nothing
//!    that was sealed changes, and core keeps serving under the current KEK.
//! 2. `seal rotate-kek` on each registered core (the ADR 0026 path, now on a
//!    service-sealed store): core rewraps its vault to the staged KEK inside
//!    `Vault::resealed`, journals the commit, installs the file, then sends
//!    `mark` for its instance.
//! 3. `promote` (operator): refused (`RotationIncomplete`) while any
//!    unrevoked instance is not marked. Then `software.kek` becomes
//!    `software.kek.retired` and the staged file becomes `software.kek`.
//! 4. `erase-retired` (operator): the retired KEK is overwritten and removed.
//!    Until then a second `stage` is refused.
//!
//! Crash rule. A start of the service reads the files. A promote cut between
//! its two renames (no `software.kek`, a staged and a retired file) is
//! finished. A staged file of the wrong size was cut inside `stage`, no mark
//! can name it, and it is discarded. Marks are in the registry, saved with a
//! write, fsync and rename like every registry change. A core that committed
//! its vault under the staged KEK and was killed before its `mark` repeats
//! the mark at its next start (`custody::open_seal`), so the promote waits for
//! it. A core that never committed has an old vault, no mark, and blocks the
//! promote.
//!
//! One UID. Every operator step is authorized by the socket's peer UID like
//! every other service request. A registered core's instance identity is not
//! a secret, so a process on the allowed UID can stage, mark or promote.
//! Advisory, local profile.

use std::fs;

use super::*;
use crate::seal::{KEK_FILE, KEK_NEXT_FILE, KEK_RETIRED_FILE};

/// Test-only: SIGKILL this process when `CCSD_TEST_KILL_AT` names `point`, so
/// a process test kills the service or core at an exact step. Compiled only
/// with the `test-kill-at-step` feature. No default build has it.
#[cfg(feature = "test-kill-at-step")]
pub fn kill_point(point: &str) {
    if std::env::var("CCSD_TEST_KILL_AT").is_ok_and(|v| v == point) {
        // SAFETY: kill on our own pid with SIGKILL has no preconditions.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
    }
}

#[cfg(not(feature = "test-kill-at-step"))]
fn kill_point(_point: &str) {}

/// Finishes or cleans up what a crash left in the service directory. Called
/// before the KEK is opened, because a promote cut between its renames leaves
/// no `software.kek`, and a missing KEK would otherwise be created fresh.
pub(super) fn recover(dir: &Path) -> Result<(), SealError> {
    let (kek, next, retired) = (
        dir.join(KEK_FILE),
        dir.join(KEK_NEXT_FILE),
        dir.join(KEK_RETIRED_FILE),
    );
    if !kek.exists() && next.exists() && retired.exists() && !SoftwareSeal::next_is_partial(dir) {
        fs::rename(&next, &kek).map_err(|_| SealError::Unavailable)?;
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)?;
    }
    if SoftwareSeal::next_is_partial(dir) {
        SoftwareSeal::discard_next(dir);
    }
    Ok(())
}

impl SealService {
    /// Stages the next KEK. Idempotent while staged. Refused while a retired
    /// KEK waits for its erase.
    pub(super) fn stage(&self) -> Result<Vec<Value>, SealError> {
        let _reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let mut keys = self.keys.write().map_err(|_| SealError::Unavailable)?;
        if let Some(n) = &keys.next {
            return Ok(vec![codec::uint(n.epoch())]);
        }
        if SoftwareSeal::has_retired(&self.dir) {
            return Err(SealError::RotationState);
        }
        kill_point("svc_stage_before");
        let next = keys.current.create_next()?;
        kill_point("svc_stage_after_create");
        let epoch = next.epoch();
        keys.next = Some(next);
        Ok(vec![codec::uint(epoch)])
    }

    /// Records that `instance`'s vault is committed under the staged KEK.
    pub(super) fn mark(&self, instance: &[u8; 16], epoch: u64) -> Result<Vec<Value>, SealError> {
        let mut reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let keys = self.keys.read().map_err(|_| SealError::Unavailable)?;
        if keys.next.as_ref().map(|n| n.epoch()) != Some(epoch) {
            return Err(SealError::InvalidBinding);
        }
        let Some(r) = reg.get_mut(instance) else {
            return Err(SealError::AuthorizationDenied);
        };
        if r.revoked {
            return Err(SealError::AuthorizationDenied);
        }
        let before = *r;
        r.marked = epoch;
        kill_point("svc_mark_before_save");
        if let Err(e) = self.save(&reg) {
            reg.insert(*instance, before);
            return Err(e);
        }
        kill_point("svc_mark_after_save");
        Ok(vec![])
    }

    /// Makes the staged KEK the KEK when every unrevoked instance is marked.
    /// Idempotent: a repeat after the rename answers success.
    pub(super) fn promote(&self, epoch: u64) -> Result<Vec<Value>, SealError> {
        let reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let mut keys = self.keys.write().map_err(|_| SealError::Unavailable)?;
        let Some(next) = &keys.next else {
            return if keys.current.epoch() == epoch && epoch > 1 {
                Ok(vec![])
            } else {
                Err(SealError::RotationState)
            };
        };
        if next.epoch() != epoch {
            return Err(SealError::RotationState);
        }
        if !self.defeat_wait() && reg.values().any(|r| !r.revoked && r.marked != epoch) {
            return Err(SealError::RotationIncomplete);
        }
        kill_point("svc_promote_before_rename");
        let (kek, nextp, retired) = (
            self.dir.join(KEK_FILE),
            self.dir.join(KEK_NEXT_FILE),
            self.dir.join(KEK_RETIRED_FILE),
        );
        if retired.exists() {
            return Err(SealError::RotationState);
        }
        fs::rename(&kek, &retired).map_err(|_| SealError::Unavailable)?;
        kill_point("svc_promote_between_renames");
        fs::rename(&nextp, &kek).map_err(|_| SealError::Unavailable)?;
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)?;
        kill_point("svc_promote_after_rename");
        keys.current = SoftwareSeal::open(&self.dir)?;
        keys.next = None;
        Ok(vec![])
    }

    fn defeat_wait(&self) -> bool {
        #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
        {
            self.defeat_rotation_wait
        }
        #[cfg(not(feature = "test-defeat-seal-service-rotation-wait"))]
        {
            false
        }
    }

    /// Overwrites and removes the retired KEK. The explicit last step.
    /// Answers whether a file was erased.
    pub(super) fn erase_retired(&self) -> Result<Vec<Value>, SealError> {
        let _reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let keys = self.keys.read().map_err(|_| SealError::Unavailable)?;
        if keys.next.is_some() {
            return Err(SealError::RotationState);
        }
        let had = SoftwareSeal::has_retired(&self.dir);
        kill_point("svc_erase_before");
        SoftwareSeal::erase_retired(&self.dir)?;
        kill_point("svc_erase_after");
        Ok(vec![codec::uint(u64::from(had))])
    }

    /// The rotation's state: current epoch, staged epoch or 0, whether a
    /// retired KEK waits, unrevoked instances, and how many of them have not
    /// rewrapped to the staged KEK.
    pub(super) fn status(&self) -> Result<Vec<Value>, SealError> {
        let reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let keys = self.keys.read().map_err(|_| SealError::Unavailable)?;
        let staged = keys.next.as_ref().map_or(0, |n| n.epoch());
        let unrevoked = reg.values().filter(|r| !r.revoked).count() as u64;
        let waiting = if staged == 0 {
            0
        } else {
            reg.values()
                .filter(|r| !r.revoked && r.marked != staged)
                .count() as u64
        };
        Ok(vec![
            codec::uint(keys.current.epoch()),
            codec::uint(staged),
            codec::uint(u64::from(SoftwareSeal::has_retired(&self.dir))),
            codec::uint(unrevoked),
            codec::uint(waiting),
        ])
    }
}

/// What the operator reads of the service's rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    pub current_epoch: u64,
    /// The staged epoch, or 0 when none is staged.
    pub staged_epoch: u64,
    pub retired_waiting: bool,
    pub unrevoked_instances: u64,
    /// Unrevoked instances that have not rewrapped to the staged KEK.
    pub waiting_instances: u64,
}

/// The operator's client of the rotation steps. It sends no key.
pub struct ServiceAdmin {
    transport: Box<dyn Transport>,
}

impl ServiceAdmin {
    /// Expects the service to run as the caller's own UID (the one-UID setup).
    pub fn unix(socket: &Path) -> ServiceAdmin {
        ServiceAdmin::unix_peer(socket, SealPeer::own())
    }

    /// Expects the service as `peer` says (ADR 0038).
    pub fn unix_peer(socket: &Path, peer: SealPeer) -> ServiceAdmin {
        ServiceAdmin {
            transport: Box::new(UnixTransport::new(socket, peer)),
        }
    }

    /// Test-only: the peer checks are skipped, to show what they prevent.
    #[cfg(feature = "test-defeat-seal-peer-check")]
    pub fn defeat_peer_check(socket: &Path, peer: SealPeer) -> ServiceAdmin {
        let mut t = UnixTransport::new(socket, peer);
        t.defeat_peer_check = true;
        ServiceAdmin {
            transport: Box::new(t),
        }
    }

    /// One request with no instance. Returns the numbers after the status.
    fn rpc(&self, op: u8, args: Vec<Value>) -> Result<Vec<u64>, SealError> {
        let mut req = vec![codec::uint(u64::from(op)), codec::bytes(&[0u8; 16])];
        req.extend(args);
        let body = self.transport.call(&codec::encode(&codec::array(req)))?;
        let value =
            codec::decode_canonical(&body, MAX_FRAME).map_err(|_| SealError::Unavailable)?;
        let bad = |_| SealError::Unavailable;
        let mut f = Fields::new(&value).map_err(bad)?;
        let status = f.u8().map_err(bad)?;
        if status != 0 {
            return Err(error_of(status));
        }
        let mut out = Vec::new();
        while f.remaining() > 0 {
            out.push(f.u64().map_err(bad)?);
        }
        Ok(out)
    }

    /// Stages the next KEK and returns its epoch. Idempotent while staged.
    pub fn stage(&self) -> Result<u64, SealError> {
        self.rpc(OP_STAGE, vec![])?
            .first()
            .copied()
            .ok_or(SealError::Unavailable)
    }

    /// Promotes the staged KEK of `epoch`. `RotationIncomplete` while an
    /// unrevoked instance has not rewrapped its vault.
    pub fn promote(&self, epoch: u64) -> Result<(), SealError> {
        self.rpc(OP_PROMOTE, vec![codec::uint(epoch)]).map(|_| ())
    }

    /// Erases the retired KEK. True when a file was erased.
    pub fn erase_retired(&self) -> Result<bool, SealError> {
        Ok(self.rpc(OP_ERASE_RETIRED, vec![])?.first() == Some(&1))
    }

    pub fn status(&self) -> Result<ServiceStatus, SealError> {
        let n = self.rpc(OP_STATUS, vec![])?;
        let [current_epoch, staged_epoch, retired, unrevoked_instances, waiting_instances] = n[..]
        else {
            return Err(SealError::Unavailable);
        };
        Ok(ServiceStatus {
            current_epoch,
            staged_epoch,
            retired_waiting: retired == 1,
            unrevoked_instances,
            waiting_instances,
        })
    }
}

#[cfg(test)]
#[path = "operator_seal_rotation_tests.rs"]
mod tests;
