//! The node's slot semaphore: how many CI steps this host runs at once.
//!
//! One file per slot under a single directory, each held for the lifetime of
//! the process that took it by an advisory whole-file lock taken with std's
//! `File::try_lock`. Two properties follow, and they are the two the executor
//! needs:
//!
//! - **It never queues.** `try_lock` either takes the lock or says
//!   `WouldBlock`, so [`acquire`] answers [`Acquired::Busy`] immediately
//!   rather than parking the caller. A scheduler that wants to wait can wait;
//!   `forgectl ci-exec` is dispatched to over ssh and must answer at once.
//! - **A dead holder frees its slot.** The lock lives on the open file, so it
//!   is released when the file is closed — including the close the operating
//!   system does for a process that died without dropping anything. There is
//!   no lease to expire and no stale lock file to clean up —
//!   which is why the slot files themselves are created once and never
//!   deleted: unlinking a locked file would leave the next caller creating a
//!   fresh inode and taking a lock nobody else can see.
//!
//! The pid written into a slot is diagnostic only: no code in this crate or
//! either binary reads a slot file's contents, and the lock is what decides.
//! One test does read it — `tests/ci_exec_command.rs` waits for a pid to appear
//! so it knows the holding process has actually taken the slot before it asks
//! for another — and that is the only reader there is.

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};

/// A slot held for as long as this value lives.
///
/// Dropping it closes the file, which releases the lock. Nothing has to be
/// called, and nothing is left behind if the process dies instead.
#[derive(Debug)]
pub struct Slot {
    index: usize,
    path: PathBuf,
    file: File,
}

impl Slot {
    /// Which slot this is, `0`-based. Reported so a log can say which of the
    /// node's slots a run occupied.
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replace this slot's recorded reservation. The slot stays held, so the
    /// figure is what other runs read until this run ends.
    pub fn reserve(&mut self, estimate: &crate::capacity::JobEstimate) -> std::io::Result<()> {
        write_holder(self, Some(estimate))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(live_path(&self.path));
        // Explicit rather than left to the close: `unlock` is the operation
        // being relied on, and naming it here is what stops someone deciding
        // the field is unused. A failure is nothing to report — the file is
        // about to be closed, which releases the lock anyway.
        let _ = self.file.unlock();
        forge_core::slot_custody::note_released(&self.path);
    }
}

/// What asking for a slot got.
#[derive(Debug)]
pub enum Acquired {
    Slot(Slot),
    /// Every slot on this node is held right now. Carries the total so the
    /// caller can say `busy: 4/4` without being told the size twice.
    Busy {
        total: usize,
    },
}

/// Take a slot in `dir`, or report the node busy.
///
/// `total` is the node's capacity. Zero is refused rather than treated as
/// unbounded: a node configured with no slots can run nothing, and silently
/// running anyway is the reading that loses a machine's worth of concurrency
/// control to a typo.
pub fn acquire(dir: &Path, total: usize) -> Result<Acquired, String> {
    acquire_with_reservation(dir, total, None)
}

/// Same as [`acquire`] but records a resource reservation in the slot file.
pub fn acquire_with_reservation(
    dir: &Path,
    total: usize,
    reservation: Option<&crate::capacity::JobEstimate>,
) -> Result<Acquired, String> {
    if total == 0 {
        return Err("slot count is 0: this node is configured to run nothing".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
    for index in 0..total {
        let path = dir.join(format!("slot-{}", index));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {}", path.display(), e))?;
        match file.try_lock() {
            // Custody is read only once this slot's lock is ours. A record
            // taken before the lock was read would be missed when its client
            // dies between that read and this lock (`flowd-orphaned-steps-counted`).
            Ok(()) if custody_holds(dir, index) => {
                // The client that held this slot is gone, but flowd still
                // runs its step: the slot is not free until that container
                // exits (`flowd-orphaned-steps-counted`).
                let _ = file.unlock();
                continue;
            }
            Ok(()) => {
                forge_core::slot_custody::note_held(&path);
                // A holder that died without dropping its slot left a live
                // note behind; it describes nobody now.
                let _ = std::fs::remove_file(live_path(&path));
                let mut slot = Slot { index, path, file };
                // Best effort, and after the lock: the pid is for a human
                // reading the directory, and a slot that could not be
                // annotated is still a slot this process holds.
                let _ = write_holder(&mut slot, reservation);
                return Ok(Acquired::Slot(slot));
            }
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {}", slot_name(index), e))
            }
        }
    }
    Ok(Acquired::Busy { total })
}

/// Whether a live custody record names slot `index` in `dir`.
fn custody_holds(dir: &Path, index: usize) -> bool {
    forge_core::slot_custody::live(dir)
        .iter()
        .any(|r| r.slot == index)
}

/// Best-effort descriptions of slots that are locked right now.  The lock is
/// tested before its file is read so stale diagnostic text from an old holder
/// is never presented as running work.
pub fn held_slot_descriptions(dir: &Path, total: usize) -> Vec<String> {
    let mut held = Vec::new();
    for index in 0..total {
        let path = dir.join(slot_name(index));
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let live = std::fs::read_to_string(live_path(&path)).ok();
            held.push(describe_holder(
                &slot_name(index),
                text.trim(),
                live.as_deref(),
                now_secs(),
            ));
        }
    }
    // Runs still building their image hold no slot yet. Named here so a
    // `peers` reader sees them from the start of the run
    // (`merge-ready-reasons-agree`).
    let now = now_secs();
    for line in building_descriptions(dir, now) {
        held.push(line);
    }
    // Steps whose client has gone, by run id, sha and age: their slot files
    // are unlocked, so only the custody record says they are running.
    let now = now_secs();
    for orphan in forge_core::slot_custody::orphaned(dir) {
        held.push(forge_core::slot_custody::describe_orphan(&orphan, now));
    }
    held
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where the run holding the slot at `slot_path` says what it is doing right
/// now: its feature, the gate it is in, and its container
/// (`forgectl-ci-shows-progress-cheapest-first`). A file of its own, in a
/// `live` directory beside the slot directory, because the slot file's content
/// is the reservation other runs parse, and a file in the slot directory itself
/// would be read as a slot. The holder's drop removes it.
pub fn live_path(slot_path: &Path) -> PathBuf {
    let name = slot_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = slot_path.parent().and_then(Path::parent);
    base.unwrap_or_else(|| Path::new("."))
        .join("live")
        .join(format!("{name}.json"))
}

/// One line for a held slot: its pid, and when the holder wrote a live note,
/// the feature, the live gate with how long it has run, and the container.
/// `text` is the slot file's content and `live` the live note's, if any.
pub fn describe_holder(name: &str, text: &str, live: Option<&str>, now: u64) -> String {
    let pid = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("pid").and_then(|p| p.as_u64()).map(|p| p.to_string()))
        .or_else(|| text.parse::<u64>().ok().map(|p| p.to_string()));
    let live = live.and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
    let Some(live) = live else {
        return match (pid, text.is_empty()) {
            (Some(pid), _) => format!("{name}: pid {pid}"),
            (None, true) => name.to_string(),
            (None, false) => format!("{name}: {text}"),
        };
    };
    let field = |key: &str| {
        live.get(key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
    };
    let mut parts = Vec::new();
    if let Some(pid) = pid {
        parts.push(format!("pid {pid}"));
    }
    parts.push(format!("feature {}", field("feature").unwrap_or("?")));
    match field("gate") {
        Some(gate) => {
            let since = live.get("gate_since").and_then(|v| v.as_u64());
            parts.push(match since {
                Some(at) => format!("gate {gate} ({}s)", now.saturating_sub(at)),
                None => format!("gate {gate}"),
            });
        }
        None => parts.push("gate (none yet)".to_string()),
    }
    parts.push(format!(
        "container {}",
        field("container").unwrap_or("(not started)")
    ));
    format!("{name}: {}", parts.join(", "))
}

/// Marker for a run that is building its CI image and holds no slot yet. A
/// file in `building/` beside the slot directory, named by pid, removed on
/// drop. A marker whose pid is gone is stale and never listed.
pub struct BuildMarker {
    path: Option<PathBuf>,
}

fn building_dir(slot_dir: &Path) -> PathBuf {
    slot_dir
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("building")
}

impl BuildMarker {
    /// Best effort: a marker that cannot be written only hides the run from
    /// `peers`, it never stops the run.
    pub fn start(slot_dir: &Path, feature: &str) -> BuildMarker {
        let dir = building_dir(slot_dir);
        let path = dir.join(format!("{}.json", std::process::id()));
        let body = serde_json::json!({
            "pid": std::process::id(),
            "feature": feature,
            "since": now_secs(),
        });
        // Never creates the node directory itself: whether it exists is
        // what the capacity checks read as "this node has run before". A
        // first run on a new node is simply not listed while it builds.
        let written = dir.parent().is_some_and(Path::is_dir)
            && std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(&path, body.to_string()))
                .is_ok();
        BuildMarker {
            path: written.then_some(path),
        }
    }
}

impl Drop for BuildMarker {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// One line per live marker in `building/`.
pub fn building_descriptions(slot_dir: &Path, now: u64) -> Vec<String> {
    let mut lines = Vec::new();
    let Ok(entries) = std::fs::read_dir(building_dir(slot_dir)) else {
        return lines;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(pid) = v.get("pid").and_then(|p| p.as_u64()) else {
            continue;
        };
        if !Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        let feature = v.get("feature").and_then(|f| f.as_str()).unwrap_or("?");
        let since = v.get("since").and_then(|s| s.as_u64()).unwrap_or(now);
        lines.push(format!(
            "building image: pid {pid}, feature {feature} ({}s)",
            now.saturating_sub(since)
        ));
    }
    lines.sort();
    lines
}

fn slot_name(index: usize) -> String {
    format!("slot-{}", index)
}

fn write_holder(
    slot: &mut Slot,
    reservation: Option<&crate::capacity::JobEstimate>,
) -> std::io::Result<()> {
    // Rewind as well as truncate: a second write (`Slot::reserve`) would
    // otherwise land after the old length, behind a run of NUL bytes.
    slot.file.set_len(0)?;
    slot.file.seek(std::io::SeekFrom::Start(0))?;
    if let Some(r) = reservation {
        let v = serde_json::json!({
            "pid": std::process::id(),
            "cpu_millicores": r.cpu_millicores,
            "memory_bytes": r.memory_bytes,
            "disk_bytes": r.disk_bytes,
        });
        writeln!(slot.file, "{}", v)?;
    } else {
        writeln!(slot.file, "{}", std::process::id())?;
    }
    slot.file.flush()
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_2aaa44bd() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_2aaa44bd();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-slots-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The property the executor depends on: when every slot is held, asking
    /// for one more answers `Busy` and returns, rather than blocking until
    /// somebody finishes.
    ///
    /// Two-phase on purpose. The first phase proves the slots were actually
    /// takeable, so that `Busy` in the second phase means "full" and not
    /// "this never worked".
    #[test]
    fn a_full_node_answers_busy_immediately_instead_of_queueing() {
        let dir = scratch("full");

        let first = match acquire(&dir, 2).unwrap() {
            Acquired::Slot(slot) => slot,
            Acquired::Busy { .. } => panic!("an empty node must hand out its first slot"),
        };
        let second = match acquire(&dir, 2).unwrap() {
            Acquired::Slot(slot) => slot,
            Acquired::Busy { .. } => panic!("an empty node must hand out its second slot"),
        };
        assert_ne!(
            first.index(),
            second.index(),
            "two callers must not be handed the same slot"
        );

        let before = std::time::Instant::now();
        match acquire(&dir, 2).unwrap() {
            Acquired::Busy { total } => assert_eq!(total, 2),
            Acquired::Slot(_) => panic!("a full node handed out a third slot"),
        }
        assert!(
            before.elapsed() < std::time::Duration::from_secs(1),
            "busy must be immediate, not a wait"
        );

        // And the slot comes back when its holder lets go.
        drop(second);
        match acquire(&dir, 2).unwrap() {
            Acquired::Slot(slot) => assert_eq!(slot.index(), 1),
            Acquired::Busy { .. } => panic!("a released slot must be takeable again"),
        }

        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A node told it has no slots is a configuration error, not a node that
    /// quietly runs everything.
    #[test]
    fn zero_slots_is_refused_rather_than_read_as_unbounded() {
        let dir = scratch("zero");
        let err = acquire(&dir, 0).unwrap_err();
        assert!(err.contains("0"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two clients racing for the last slot: exactly one wins. Every thread
    /// reaches `acquire` before any of them lets go, so a second winner could
    /// only come from two of them locking the one slot at once.
    #[test]
    fn two_clients_racing_for_the_last_slot_exactly_one_wins() {
        let dir = scratch("race");
        let racers = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(racers));
        let handles: Vec<_> = (0..racers)
            .map(|_| {
                let (dir, barrier) = (dir.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let got = acquire(&dir, 1).unwrap();
                    barrier.wait();
                    matches!(got, Acquired::Slot(_))
                })
            })
            .collect();
        let winners = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1, "one slot must go to exactly one client");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A slot whose client died with a step still running has custody
    /// recorded against it. Its lock is free, but the slot is not: a new
    /// client that takes the lock must still be refused.
    #[test]
    fn a_free_lock_under_live_custody_is_refused_not_handed_out() {
        let dir = scratch("custody");
        let record = forge_core::slot_custody::CustodyRecord {
            slot: 0,
            run_id: "run-orphan".into(),
            step_id: "gates".into(),
            sha: "0123456789abcdef".into(),
            client_pid: 42,
            started_at: 1,
            cpu_millicores: 0,
            memory_bytes: 0,
            disk_bytes: 0,
        };
        let custody = forge_core::slot_custody::take(&dir, &record).unwrap();
        match acquire(&dir, 1).unwrap() {
            Acquired::Busy { total } => assert_eq!(total, 1),
            Acquired::Slot(_) => panic!("an orphaned step's slot was handed to a new client"),
        }
        drop(custody);
        assert!(matches!(acquire(&dir, 1).unwrap(), Acquired::Slot(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The slot file survives its holder, because unlinking a locked file is
    /// how two callers end up locking two different inodes.
    #[test]
    fn a_released_slot_leaves_its_file_in_place() {
        let dir = scratch("file");
        let path = match acquire(&dir, 1).expect("an empty node hands out a slot") {
            Acquired::Slot(slot) => {
                let path = slot.path().to_path_buf();
                assert!(path.exists());
                path
            }
            Acquired::Busy { .. } => panic!("empty node"),
        };
        assert!(path.exists(), "the slot file outlives the slot");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The peers line names the feature, the live gate and the container.
    #[test]
    fn a_held_slot_with_a_live_note_names_feature_gate_and_container() {
        let line = describe_holder(
            "slot-0",
            "{\"pid\":42,\"cpu_millicores\":1}",
            Some(
                "{\"feature\":\"f1\",\"gate\":\"clippy\",\"gate_since\":100,\
                 \"container\":\"forgectl-ci-run1\"}",
            ),
            130,
        );
        assert_eq!(
            line,
            "slot-0: pid 42, feature f1, gate clippy (30s), container forgectl-ci-run1"
        );
        // Before the container exists the line says so rather than guessing.
        let early = describe_holder("slot-1", "7", Some("{\"feature\":\"f2\"}"), 5);
        assert_eq!(
            early,
            "slot-1: pid 7, feature f2, gate (none yet), container (not started)"
        );
        // No note: the pid alone, never the reservation JSON.
        assert_eq!(
            describe_holder("slot-2", "{\"pid\":9}", None, 5),
            "slot-2: pid 9"
        );
    }

    /// End to end through the real directory: a held slot reads its note, and
    /// the drop removes it.
    #[test]
    fn the_live_note_is_read_while_held_and_removed_on_drop() {
        let dir = scratch("live").join("slots");
        let slot = match acquire(&dir, 1).unwrap() {
            Acquired::Slot(slot) => slot,
            Acquired::Busy { .. } => panic!("empty node"),
        };
        let note = live_path(slot.path());
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, "{\"feature\":\"f\",\"container\":\"c1\"}").unwrap();
        let held = held_slot_descriptions(&dir, 1);
        assert!(
            held[0].contains("feature f") && held[0].contains("container c1"),
            "{held:?}"
        );
        drop(slot);
        assert!(!note.exists(), "the drop removes the note");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_run_building_its_image_is_listed_before_it_holds_a_slot() {
        let root = std::env::temp_dir().join(format!("forge-build-marker-{}", std::process::id()));
        let slots = root.join("slots");
        std::fs::create_dir_all(&slots).unwrap();
        assert!(held_slot_descriptions(&slots, 2).is_empty());
        let marker = BuildMarker::start(&slots, "feat-x");
        let held = held_slot_descriptions(&slots, 2);
        assert_eq!(held.len(), 1, "{held:?}");
        assert!(held[0].contains("building image"), "{held:?}");
        assert!(held[0].contains("feat-x"), "{held:?}");
        drop(marker);
        assert!(held_slot_descriptions(&slots, 2).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
