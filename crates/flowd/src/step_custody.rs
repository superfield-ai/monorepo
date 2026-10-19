//! flowd's side of slot custody (`flowd-orphaned-steps-counted`,
//! `forge_core::slot_custody`).
//!
//! The client that submits a `run_step` holds a flock'd `slot-<n>` file for
//! the step. flowd finds that file among the client's open descriptors
//! (`/proc/<pid>/fd`, readable for a same-uid peer) and writes a locked
//! custody record beside it for the life of the container. When the client
//! dies its lock goes with it, but the record keeps the slot and its
//! reservation counted until flowd drops the returned guard — after the
//! container exits and the ledger line is written.
//!
//! Best effort by design: a client that holds no slot file (a direct
//! `run_step` caller, a test fixture) or whose descriptors flowd cannot read
//! is run exactly as before, uncounted by custody, and the reason is logged.

use forge_core::bound::wire::RunStepRequest;
use forge_core::slot_custody::{self, Custody, CustodyRecord};
use std::path::{Path, PathBuf};

/// The `slot-<n>` files `pid` has open and holds locked, as `(slot_dir, n)`.
pub fn client_slots(pid: u32) -> Vec<(PathBuf, usize)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let Some(index) = slot_index(&target) else {
            continue;
        };
        let Some(dir) = target.parent() else {
            continue;
        };
        // Open is not hold: only a slot whose lock is taken is the client's.
        if slot_custody::slot_file_locked(dir, index) {
            let pair = (dir.to_path_buf(), index);
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out.sort();
    out
}

fn slot_index(path: &Path) -> Option<usize> {
    path.file_name()?
        .to_str()?
        .strip_prefix("slot-")?
        .parse::<usize>()
        .ok()
}

fn reservation(slot_file: &Path) -> (u64, u64, u64) {
    let text = std::fs::read_to_string(slot_file).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap_or_default();
    let get = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    (
        get("cpu_millicores"),
        get("memory_bytes"),
        get("disk_bytes"),
    )
}

/// Take custody of the slot the client names in its request (`claim`).
/// `None` when there is nothing to take (pid 0, no claim), when the client
/// does not actually hold the slot it names, or when the record could not
/// be written.
///
/// The claim is required (`flowd-custody-workflow-release`). Guessing from
/// the pid's open slots was wrong even with exactly one: a process holds the
/// slots of several runs (an in-process test flowd beside parallel tests),
/// and a run that held no slot of its own had custody put on another run's
/// slot. That run, a multi-step workflow, returned, dropped its slot, and
/// the next workflow on the 1-slot node was refused busy while the stranger's
/// step still ran.
///
/// Custody is written while the client still holds the slot's lock, and is
/// confirmed so after the write. A client that died between the check and the
/// write lets a new client take the free lock; that client may have read the
/// records before this one existed. Refused then, rather than run beside it.
pub fn take_for_client(
    client_pid: u32,
    claim: Option<&Path>,
    request: &RunStepRequest,
) -> Result<Option<Custody>, String> {
    if client_pid == 0 {
        return Ok(None);
    }
    let Some(claim) = claim else {
        return Ok(None);
    };
    let Some(index) = slot_index(claim) else {
        return Ok(None);
    };
    let Some(dir) = claim.parent().map(Path::to_path_buf) else {
        return Ok(None);
    };
    // Verified, not trusted: the client must hold that slot's lock now.
    if !client_slots(client_pid).contains(&(dir.clone(), index)) {
        return Ok(None);
    }
    let (cpu_millicores, memory_bytes, disk_bytes) =
        reservation(&dir.join(format!("slot-{index}")));
    let record = CustodyRecord {
        slot: index,
        run_id: request.run_id.clone(),
        step_id: request.step_id.clone(),
        sha: request.sha.clone(),
        client_pid,
        started_at: crate::ledger::now_ts().parse::<u64>().unwrap_or(0),
        cpu_millicores,
        memory_bytes,
        disk_bytes,
    };
    let custody = slot_custody::take(&dir, &record).map_err(|why| {
        format!(
            "refused: run {} cannot take custody of its slot: {why}",
            request.run_id
        )
    })?;
    // Still held after the write, so the client was alive when the record
    // landed: any later client reads it under the lock. Gone, and the slot
    // may already belong to a client that read the records before it.
    if !client_slots(client_pid).contains(&(dir.clone(), index)) {
        drop(custody);
        return Err(format!(
            "refused: run {} lost slot {index} while its custody was being taken; \
             the client that held it has gone and another run may hold it",
            request.run_id
        ));
    }
    Ok(Some(custody))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test here reads this process's own open slot files, so they
    /// run one at a time: one test's slots must not change another's count.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_locked_slot_file_this_process_holds_is_found_and_an_open_unlocked_one_is_not() {
        let _serial = serial();
        let dir = std::env::temp_dir().join(format!(
            "flowd-step-custody-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let held = std::fs::File::create(dir.join("slot-3")).unwrap();
        held.lock().unwrap();
        let _open_only = std::fs::File::create(dir.join("slot-4")).unwrap();
        let found = client_slots(std::process::id());
        assert!(found.contains(&(dir.clone(), 3)), "{found:?}");
        assert!(!found.contains(&(dir.clone(), 4)), "{found:?}");
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn request() -> RunStepRequest {
        serde_json::from_value(serde_json::json!({
            "protocol": 1, "kind": "run_step", "step_id": "gates",
            "capabilities": [], "sandbox": null, "commands": [], "workdir": "",
            "env": [], "run_id": "run-a", "sha": "abc"
        }))
        .unwrap()
    }

    /// `flowd-custody-release-before-reply`: one process holding the slots
    /// of two runs (the in-process test flowd beside parallel tests) must
    /// not have custody put on the other run's slot, or that run, once its
    /// own step has returned and its slot is dropped, is refused busy on a
    /// 1-slot node. Deterministic: no container, no wait, no sleep.
    #[test]
    fn a_client_holding_two_slots_takes_no_custody_so_the_other_run_is_never_refused() {
        let _serial = serial();
        let base = std::env::temp_dir().join(format!(
            "flowd-step-custody-two-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        // Sorted first, so a guess would pick it.
        let other = base.join("a-other-run");
        let mine = base.join("b-this-run");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        let other_slot = std::fs::File::create(other.join("slot-0")).unwrap();
        other_slot.lock().unwrap();
        let my_slot = std::fs::File::create(mine.join("slot-0")).unwrap();
        my_slot.lock().unwrap();

        let custody = take_for_client(std::process::id(), None, &request()).unwrap();
        // The other run finishes and lets its slot go, while this run's
        // step is still in flight.
        drop(other_slot);
        let other_live = slot_custody::live(&other);
        drop(custody);
        drop(my_slot);
        assert!(
            other_live.is_empty(),
            "custody landed on another run's slot, which would refuse its next run: {other_live:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `flowd-custody-workflow-release`, deterministic: this process holds
    /// exactly one slot, a workflow's, between its steps. Another run's
    /// `run_step` arrives with no claim. Custody must not land on the
    /// workflow's slot, or the next workflow is refused busy once the first
    /// returns. A run that names its slot gets custody of exactly that slot.
    #[test]
    fn a_run_that_names_no_slot_never_takes_custody_of_another_runs_only_slot() {
        let _serial = serial();
        let dir = std::env::temp_dir().join(format!(
            "flowd-step-custody-claim-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let workflow_slot = std::fs::File::create(dir.join("slot-0")).unwrap();
        workflow_slot.lock().unwrap();

        let stranger = take_for_client(std::process::id(), None, &request()).unwrap();
        let stranger_live = slot_custody::live(&dir);
        drop(stranger);
        assert!(
            stranger_live.is_empty(),
            "custody landed on the workflow's slot for a run that did not claim it: {stranger_live:?}"
        );

        let claim = dir.join("slot-0");
        let mine = take_for_client(std::process::id(), Some(&claim), &request()).unwrap();
        assert_eq!(slot_custody::live(&dir).len(), 1);
        drop(mine);
        assert!(slot_custody::live(&dir).is_empty());
        // A claim the client does not hold is refused.
        drop(workflow_slot);
        assert!(
            take_for_client(std::process::id(), Some(&claim), &request())
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
