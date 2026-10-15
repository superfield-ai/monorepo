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

/// Take custody of the slot `client_pid` holds for `request`. `None` when
/// there is nothing to take (pid 0, no slot file open) or it could not be
/// written, or when the client holds more than one slot and which is this
/// run's cannot be told.
pub fn take_for_client(client_pid: u32, request: &RunStepRequest) -> Option<Custody> {
    if client_pid == 0 {
        return None;
    }
    // Exact pairing or none. A process holding several slots (a test binary
    // running flowd in-process beside parallel tests, one process driving
    // parallel jobs) gives no way to tell which slot is this run's, and a
    // guess puts custody on another run's slot: that run then finds its own
    // slot held after it finished and is refused busy
    // (`flowd-custody-release-before-reply`). Such a step runs uncounted by
    // custody, as before custody existed.
    let slots = client_slots(client_pid);
    let [(dir, index)] = <[(PathBuf, usize); 1]>::try_from(slots).ok()?;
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
    match slot_custody::take(&dir, &record) {
        Ok(custody) => Some(custody),
        Err(why) => {
            eprintln!(
                "flowd: run {} runs without slot custody: {why}",
                request.run_id
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_slot_file_this_process_holds_is_found_and_an_open_unlocked_one_is_not() {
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

        let custody = take_for_client(std::process::id(), &request());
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
}
