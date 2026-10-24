//! Slot custody: flowd's own hold on a CI slot for as long as a step's
//! container lives (`flowd-orphaned-steps-counted`).
//!
//! A node's slots are flock'd files that the *client* holds
//! (`forge_ci::slots`), so a client that dies frees its slot the moment the
//! kernel closes its files. The step it submitted does not die with it: the
//! container is flowd's child, and flowd keeps running it to the end. Before
//! custody, that step then ran uncounted: on 2026-10-14 six CI containers ran
//! at once on a node whose `peer-status` reported 3/3 slots.
//!
//! So flowd takes custody of the slot as it starts a container: it writes one
//! record per step into `<slot_dir>/custody/` and holds an exclusive flock on
//! it until the container has exited and the run's ledger line is written.
//! Readers then treat a slot as held when its file is locked **or** a live
//! custody record names it. While the client is alive the two coincide and
//! the slot counts once. When the client is gone, the record alone holds the
//! slot and carries the step's reservation, and that step is *orphaned*.
//!
//! The lock is what decides, as with slot files: a record whose lock nobody
//! holds is left over from a flowd that died, and counts for nothing.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The directory beside a slot directory's `slot-<n>` files that custody
/// records live in.
pub fn custody_dir(slot_dir: &Path) -> PathBuf {
    slot_dir.join("custody")
}

/// The request key a client uses to name the slot this run holds
/// (`flowd-custody-workflow-release`). Read by flowd from the same frame as
/// the `run_step` request, beside it rather than inside its struct.
pub const SLOT_CLAIM_KEY: &str = "slot_claim";

std::thread_local! {
    static HELD_ON_THIS_THREAD: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record that this thread now holds the slot file at `path`. Called by
/// `forge_ci::slots` on acquire. Per thread on purpose: the process may
/// hold the slots of many runs at once (an in-process test flowd beside
/// parallel tests, parallel jobs), and only the thread that took a slot is
/// running that slot's steps.
pub fn note_held(path: &Path) {
    HELD_ON_THIS_THREAD.with(|h| h.borrow_mut().push(path.to_path_buf()));
}

/// Undo [`note_held`] for `path`, on the slot's release.
pub fn note_released(path: &Path) {
    HELD_ON_THIS_THREAD.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(i) = h.iter().rposition(|p| p == path) {
            h.remove(i);
        }
    });
}

/// The slot this thread's run holds, if exactly one: the claim a client
/// sends with a `run_step`. `None` when the thread holds none, or several
/// and cannot say which is this step's.
pub fn claim_for_this_thread() -> Option<PathBuf> {
    HELD_ON_THIS_THREAD.with(|h| match h.borrow().as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// What flowd writes for one step it holds a slot for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodyRecord {
    /// The `slot-<n>` index this step's client took.
    pub slot: usize,
    pub run_id: String,
    pub step_id: String,
    pub sha: String,
    /// The submitting client's pid, as flowd saw it on the socket.
    pub client_pid: u32,
    /// Unix seconds when flowd took custody (the container start).
    pub started_at: u64,
    /// The reservation the client's slot file carried, copied so an orphan
    /// keeps reserving it after the slot file's lock is gone.
    #[serde(default)]
    pub cpu_millicores: u64,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub disk_bytes: u64,
}

/// A held custody record. Dropping it removes the record and releases the
/// lock, which is the slot's release.
#[derive(Debug)]
pub struct Custody {
    path: PathBuf,
    file: File,
}

impl Custody {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Custody {
    fn drop(&mut self) {
        // Unlink first, then unlock: a reader that opens the path after the
        // unlink never sees it, and one that opened it before sees the lock
        // until the very end.
        let _ = std::fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Take custody of `record.slot` in `slot_dir`, writing and locking its
/// record. Fails only when the record cannot be written.
pub fn take(slot_dir: &Path, record: &CustodyRecord) -> Result<Custody, String> {
    let dir = custody_dir(slot_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(format!(
        "slot-{}.{}.{}",
        record.slot,
        sanitize(&record.run_id),
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    let body = serde_json::to_string(record).map_err(|e| e.to_string())?;
    writeln!(file, "{body}").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    file.flush().map_err(|e| e.to_string())?;
    Ok(Custody { path, file })
}

/// Every custody record in `slot_dir` whose lock is held right now. A
/// record nobody holds is left over from a dead flowd: it is removed, best
/// effort, and not returned.
pub fn live(slot_dir: &Path) -> Vec<CustodyRecord> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(custody_dir(slot_dir)) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file) = File::open(&path) else {
            continue;
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = std::fs::remove_file(&path);
                let _ = file.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                if let Ok(record) = serde_json::from_str::<CustodyRecord>(text.trim()) {
                    out.push(record);
                }
            }
            Err(_) => continue,
        }
    }
    out.sort_by(|a, b| a.slot.cmp(&b.slot).then(a.run_id.cmp(&b.run_id)));
    out
}

/// Whether the `slot-<index>` file in `slot_dir` is locked by anyone now.
pub fn slot_file_locked(slot_dir: &Path, index: usize) -> bool {
    let path = slot_dir.join(format!("slot-{index}"));
    let Ok(file) = File::open(&path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

/// The live records whose client has gone: the slot file they name is no
/// longer locked, so the record alone holds that slot.
pub fn orphaned(slot_dir: &Path) -> Vec<CustodyRecord> {
    live(slot_dir)
        .into_iter()
        .filter(|r| !slot_file_locked(slot_dir, r.slot))
        .collect()
}

/// One line naming an orphaned step for an operator: run id, sha, age.
pub fn describe_orphan(record: &CustodyRecord, now: u64) -> String {
    let short = &record.sha[..record.sha.len().min(12)];
    format!(
        "slot-{}: orphaned step {} run {} sha {} age {}s (client pid {} gone)",
        record.slot,
        record.step_id,
        record.run_id,
        short,
        now.saturating_sub(record.started_at),
        record.client_pid
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-slot-custody-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(slot: usize) -> CustodyRecord {
        CustodyRecord {
            slot,
            run_id: "run-1".into(),
            step_id: "gates".into(),
            sha: "0123456789abcdef".into(),
            client_pid: 42,
            started_at: 100,
            cpu_millicores: 1000,
            memory_bytes: 1,
            disk_bytes: 2,
        }
    }

    #[test]
    fn a_held_record_is_live_and_orphaned_when_its_slot_is_free_and_gone_on_drop() {
        let dir = scratch("live");
        let held = take(&dir, &record(0)).unwrap();
        assert_eq!(live(&dir), vec![record(0)]);
        assert_eq!(orphaned(&dir), vec![record(0)]);
        let line = describe_orphan(&record(0), 160);
        assert!(line.contains("run-1") && line.contains("0123456789ab") && line.contains("60s"));
        drop(held);
        assert!(live(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_whose_slot_is_still_locked_is_not_orphaned() {
        let dir = scratch("paired");
        let slot = File::create(dir.join("slot-0")).unwrap();
        slot.lock().unwrap();
        let _held = take(&dir, &record(0)).unwrap();
        assert_eq!(live(&dir).len(), 1);
        assert!(orphaned(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unlocked_leftover_record_counts_for_nothing() {
        let dir = scratch("stale");
        std::fs::create_dir_all(custody_dir(&dir)).unwrap();
        std::fs::write(
            custody_dir(&dir).join("slot-0.run.1"),
            serde_json::to_string(&record(0)).unwrap(),
        )
        .unwrap();
        assert!(live(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
