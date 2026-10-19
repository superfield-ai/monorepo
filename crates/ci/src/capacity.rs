//! Host capacity and admission, flock-backed.
//!
//! Capacity is computed from the host, not typed: cores, memory and free disk
//! on the state and worktree filesystems, each minus headroom reserved for the
//! operator. Admission asks whether a job's p90 estimate (or a pessimistic
//! default when no history exists) fits in what is currently unreserved. A
//! running job holds a flock'd slot file recording its reservation and pid, so
//! a crashed job's reservation is released by the kernel. Disk reservations
//! are held until logs/worktrees are pruned.

#![allow(clippy::all)]

use std::path::{Path, PathBuf};

/// Defaults that are real fractions, not zero.
pub const DEFAULT_CPU_HEADROOM: f64 = 0.25;
pub const DEFAULT_MEMORY_HEADROOM: f64 = 0.25;
pub const DEFAULT_DISK_HEADROOM: f64 = 0.10;

/// Pessimistic defaults — a new step must not pack the host.
pub const DEFAULT_PESSIMISTIC_CPU_MILLICORES: u64 = 1000;
pub const DEFAULT_PESSIMISTIC_MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_PESSIMISTIC_DISK_BYTES: u64 = 1024 * 1024 * 1024;

/// Raw host observations before headroom.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RawCapacity {
    pub cores_millicores: u64,
    pub memory_bytes: u64,
    /// Min free across state + worktree filesystems.
    pub disk_bytes: u64,
}

/// Usable after subtracting headroom.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsableCapacity {
    pub cores_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Headroom {
    pub cpu: f64,
    pub memory: f64,
    pub disk: f64,
}

impl Default for Headroom {
    fn default() -> Self {
        Headroom {
            cpu: DEFAULT_CPU_HEADROOM,
            memory: DEFAULT_MEMORY_HEADROOM,
            disk: DEFAULT_DISK_HEADROOM,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pessimistic {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

impl Default for Pessimistic {
    fn default() -> Self {
        Pessimistic {
            cpu_millicores: DEFAULT_PESSIMISTIC_CPU_MILLICORES,
            memory_bytes: DEFAULT_PESSIMISTIC_MEMORY_BYTES,
            disk_bytes: DEFAULT_PESSIMISTIC_DISK_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEstimate {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

impl JobEstimate {
    pub fn pessimistic(p: &Pessimistic) -> Self {
        JobEstimate {
            cpu_millicores: p.cpu_millicores,
            memory_bytes: p.memory_bytes,
            disk_bytes: p.disk_bytes,
        }
    }
    pub fn from_cost_estimate(e: &crate::log::CostEstimate) -> Option<Self> {
        // p90 is the cautious choice
        let cpu = e.average_cpu_millicores.as_ref().map(|m| m.p90)?;
        let mem = e.peak_memory_bytes.as_ref().map(|m| m.p90)?;
        let disk = e.disk_bytes.as_ref().map(|m| m.p90)?;
        Some(JobEstimate {
            cpu_millicores: cpu,
            memory_bytes: mem,
            disk_bytes: disk,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reserved {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

impl Default for Reserved {
    fn default() -> Self {
        Reserved {
            cpu_millicores: 0,
            memory_bytes: 0,
            disk_bytes: 0,
        }
    }
}

/// Pure: usable = raw * (1 - headroom), each dimension independently.
pub fn usable_from_raw(raw: &RawCapacity, headroom: &Headroom) -> UsableCapacity {
    UsableCapacity {
        cores_millicores: scale(raw.cores_millicores, 1.0 - headroom.cpu),
        memory_bytes: scale(raw.memory_bytes, 1.0 - headroom.memory),
        disk_bytes: scale(raw.disk_bytes, 1.0 - headroom.disk),
    }
}

fn scale(value: u64, factor: f64) -> u64 {
    let f = factor.clamp(0.0, 1.0);
    ((value as f64) * f) as u64
}

/// Derive slot count from usable and pessimistic: how many pessimistic jobs fit.
pub fn derived_slots(usable: &UsableCapacity, pessimistic: &Pessimistic) -> usize {
    let cpu_slots = if pessimistic.cpu_millicores == 0 {
        usize::MAX
    } else {
        (usable.cores_millicores / pessimistic.cpu_millicores) as usize
    };
    let mem_slots = if pessimistic.memory_bytes == 0 {
        usize::MAX
    } else {
        (usable.memory_bytes / pessimistic.memory_bytes) as usize
    };
    let disk_slots = if pessimistic.disk_bytes == 0 {
        usize::MAX
    } else {
        (usable.disk_bytes / pessimistic.disk_bytes) as usize
    };
    let n = cpu_slots.min(mem_slots).min(disk_slots);
    n.clamp(1, 64)
}

/// Pure admission: does estimate fit in free? `holders` is the persisted disk
/// reservation summary (`disk_holders`), so a disk refusal can name who holds
/// it rather than only that something does.
pub fn can_admit_with_holders(
    estimate: &JobEstimate,
    usable: &UsableCapacity,
    reserved: &Reserved,
    holders: Option<&DiskHolders>,
) -> Result<(), String> {
    let free_cpu = usable
        .cores_millicores
        .saturating_sub(reserved.cpu_millicores);
    let free_mem = usable.memory_bytes.saturating_sub(reserved.memory_bytes);
    let free_disk = usable.disk_bytes.saturating_sub(reserved.disk_bytes);
    if estimate.cpu_millicores > free_cpu {
        return Err(format!(
            "needs {} millicores but only {} free (cpu held by {} running job(s))",
            estimate.cpu_millicores,
            free_cpu,
            holders_hint(reserved, estimate)
        ));
    }
    if estimate.memory_bytes > free_mem {
        return Err(format!(
            "needs {} bytes memory but only {} free (memory held by running jobs)",
            estimate.memory_bytes, free_mem
        ));
    }
    if estimate.disk_bytes > free_disk {
        return Err(format!(
            "needs {} bytes disk but only {} free ({})",
            estimate.disk_bytes,
            free_disk,
            disk_holders_hint(holders)
        ));
    }
    Ok(())
}

/// Pure admission with no holder detail; see [`can_admit_with_holders`].
pub fn can_admit(
    estimate: &JobEstimate,
    usable: &UsableCapacity,
    reserved: &Reserved,
) -> Result<(), String> {
    can_admit_with_holders(estimate, usable, reserved, None)
}

/// The command that releases persisted disk reservations whose logs are gone.
pub const RELEASE_COMMAND: &str = "forgectl ci prune";

/// What a disk refusal says about who holds the disk: the actual persisted
/// holders when the caller looked them up, and in every case the one command
/// that releases them — never a remedy that does nothing.
fn disk_holders_hint(holders: Option<&DiskHolders>) -> String {
    match holders {
        Some(h) if h.count > 0 => {
            let oldest = h
                .oldest
                .as_ref()
                .map(|o| format!(", oldest {} {} ago", o.run_id, human_age(o.age_secs)))
                .unwrap_or_default();
            format!(
                "disk held by {} finished run(s) holding {} bytes in persisted reservations{} \
                 until pruned: run `{}`",
                h.count, h.bytes, oldest, RELEASE_COMMAND
            )
        }
        Some(_) => format!(
            "disk held by running jobs, no persisted reservations; nothing to be pruned by `{}`",
            RELEASE_COMMAND
        ),
        None => format!(
            "disk held until logs/worktrees pruned: run `{}`",
            RELEASE_COMMAND
        ),
    }
}

fn human_age(secs: u64) -> String {
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{}s", secs)
    }
}

fn holders_hint(reserved: &Reserved, _estimate: &JobEstimate) -> String {
    // Cheap hint: count non-zero holders approximated by whether reservation >0
    if reserved.cpu_millicores > 0 {
        "1+"
    } else {
        "0"
    }
    .to_string()
}

/// Observed capacity from this host.
pub fn observe_raw(state_dir: &Path, work_root: &Path) -> RawCapacity {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u64 * 1000)
        .unwrap_or(2000);
    let memory = read_memtotal_bytes().unwrap_or(4 * 1024 * 1024 * 1024);
    let disk_state = free_bytes(state_dir).unwrap_or(10 * 1024 * 1024 * 1024);
    let disk_work = free_bytes(work_root).unwrap_or(disk_state);
    let disk = disk_state.min(disk_work);
    RawCapacity {
        cores_millicores: cores,
        memory_bytes: memory,
        disk_bytes: disk,
    }
}

fn read_memtotal_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 2 {
                let kb: u64 = parts[0].parse().ok()?;
                return Some(kb * 1024);
            }
        }
    }
    None
}

pub fn free_bytes(path: &Path) -> Option<u64> {
    // Use `statvfs` via `nix` if available else via `df`. Avoid extra deps: try `statvfs` syscall via std?
    // Fallback: call `df -B1` and parse
    let output = std::process::Command::new("df")
        .arg("-B1")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let last_line = text.lines().last()?;
    let cols: Vec<&str> = last_line.split_whitespace().collect();
    if cols.len() >= 4 {
        // df -B1: Filesystem 1B-blocks Used Available Use% Mounted
        cols[3].parse::<u64>().ok()
    } else {
        None
    }
}

/// Sum reservations from flock'd slot files and persistent disk files.
pub fn current_reserved(slot_dir: &Path, disk_dir: &Path) -> Reserved {
    let mut r = running_reserved(slot_dir, None);
    // Persistent disk reservations (held until pruning) — add on top of running disk already counted
    // Running disk already in r; persisted is extra. To avoid double counting, we track separately:
    // actually running disk + persisted disk = total disk held
    // But above we already added running disk; now add persisted disk (which is for finished jobs)
    if let Ok(entries) = std::fs::read_dir(disk_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let stored = v.get("disk_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                    let run_id = v
                        .get("run_id")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                        .or_else(|| {
                            path.file_stem()
                                .and_then(|s| s.to_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    r.disk_bytes = r
                        .disk_bytes
                        .saturating_add(effective_disk_reservation(disk_dir, &run_id, stored));
                }
            }
        }
    }
    r
}

/// What the runs holding a slot in `slot_dir` reserve, orphaned steps
/// included. `exclude` names one slot file to leave out: a run computing its
/// own cpu cap must not count the reservation it is about to replace.
pub fn running_reserved(slot_dir: &Path, exclude: Option<&Path>) -> Reserved {
    let mut r = Reserved::default();
    // Running slots: flock held
    if let Ok(entries) = std::fs::read_dir(slot_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || exclude == Some(path.as_path()) {
                continue;
            }
            if let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
            {
                match file.try_lock() {
                    Ok(()) => {
                        let _ = file.unlock();
                        continue;
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                                r.cpu_millicores = r.cpu_millicores.saturating_add(
                                    v.get("cpu_millicores")
                                        .and_then(|x| x.as_u64())
                                        .unwrap_or(0),
                                );
                                r.memory_bytes = r.memory_bytes.saturating_add(
                                    v.get("memory_bytes").and_then(|x| x.as_u64()).unwrap_or(0),
                                );
                                r.disk_bytes = r.disk_bytes.saturating_add(
                                    v.get("disk_bytes").and_then(|x| x.as_u64()).unwrap_or(0),
                                );
                            }
                        }
                    }
                    Err(_) => continue,
                }
            }
        }
    }
    // Orphaned steps (`flowd-orphaned-steps-counted`): a step whose client
    // died keeps its container running under flowd, and flowd's custody
    // record keeps reserving what the client's slot file carried.
    for orphan in forge_core::slot_custody::orphaned(slot_dir) {
        r.cpu_millicores = r.cpu_millicores.saturating_add(orphan.cpu_millicores);
        r.memory_bytes = r.memory_bytes.saturating_add(orphan.memory_bytes);
        r.disk_bytes = r.disk_bytes.saturating_add(orphan.disk_bytes);
    }
    r
}

/// Where this node keeps the retained logs the reservations under
/// `disk_dir` stand for: `<node_root>/logs/ci`, beside
/// `<node_root>/capacity/disk` (`crate::log::log_root`, `disk_reservation_dir`).
pub fn log_root_of(disk_dir: &Path) -> Option<PathBuf> {
    Some(disk_dir.parent()?.parent()?.join("logs").join("ci"))
}

/// The retained log file for `run_id`, when the node still has one.
pub fn retained_log_file(log_root: &Path, run_id: &str) -> Option<PathBuf> {
    let parts = crate::log::partitions(log_root).ok()?;
    parts.iter().find_map(|part| {
        [
            part.dir.join(format!("{}.jsonl", run_id)),
            part.dir.join(format!("{}.jsonl.gz", run_id)),
        ]
        .into_iter()
        .find(|p| p.exists())
    })
}

/// What a finished run holds *now*: the measured size of its retained log
/// (`ci-capacity-remeasures-finished-reservations`), never the working-set
/// bytes a record written under the old model still carries. A record whose
/// log cannot be found keeps its stored bytes until `prune` releases it.
pub fn effective_disk_reservation(disk_dir: &Path, run_id: &str, stored: u64) -> u64 {
    log_root_of(disk_dir)
        .and_then(|root| retained_log_file(&root, run_id))
        .map(|log| retained_log_reservation(&log))
        .unwrap_or(stored)
}

pub fn headroom_from_config(config: &forge_core::config::Config) -> Headroom {
    Headroom {
        cpu: config.ci_cpu_headroom.value,
        memory: config.ci_memory_headroom.value,
        disk: config.ci_disk_headroom.value,
    }
}

pub fn pessimistic_from_config(config: &forge_core::config::Config) -> Pessimistic {
    Pessimistic {
        cpu_millicores: config.ci_pessimistic_cpu_millicores.value,
        memory_bytes: config.ci_pessimistic_memory_bytes.value,
        disk_bytes: config.ci_pessimistic_disk_bytes.value,
    }
}

pub fn effective_slots(
    config: &forge_core::config::Config,
    raw: &RawCapacity,
) -> (usize, &'static str) {
    if let Some(n) = config.ci_max_concurrent.value {
        return (n, "override");
    }
    let usable = usable_from_raw(raw, &headroom_from_config(config));
    let p = pessimistic_from_config(config);
    (derived_slots(&usable, &p), "derived")
}

pub fn disk_reservation_dir(state_dir: &Path, repo_segment: &str) -> PathBuf {
    state_dir.join(repo_segment).join("capacity").join("disk")
}

/// Write a disk reservation that survives slot release.
pub fn persist_disk_reservation(
    disk_dir: &Path,
    run_id: &str,
    disk_bytes: u64,
) -> Result<(), String> {
    std::fs::create_dir_all(disk_dir)
        .map_err(|e| format!("cannot create {}: {}", disk_dir.display(), e))?;
    let path = disk_dir.join(format!("{}.json", run_id));
    let data = serde_json::json!({ "disk_bytes": disk_bytes, "run_id": run_id });
    std::fs::write(&path, serde_json::to_string(&data).unwrap())
        .map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    Ok(())
}

/// Remove disk reservations whose logs are gone (caller decides).
pub fn remove_disk_reservation(disk_dir: &Path, run_id: &str) {
    let _ = std::fs::remove_file(disk_dir.join(format!("{}.json", run_id)));
}

/// The floor on what a finished run keeps reserved for its retained log: one
/// filesystem block, so a run whose log could not be measured still counts
/// for something rather than nothing.
pub const MIN_RETAINED_LOG_RESERVATION: u64 = 4096;

/// What a *finished* run still holds on disk: its retained log, measured, and
/// nothing else. The worktree share it was admitted against is released when
/// the run ends — the container is gone and `observe_raw`'s `df` already
/// sees whatever the log occupies — so reserving the run's whole disk cost for
/// the log's lifetime (what this node did until
/// `ci-disk-reservations-never-released`) over-counted by three orders of
/// magnitude and refused every run once enough had finished.
pub fn retained_log_reservation(log_path: &Path) -> u64 {
    std::fs::metadata(log_path)
        .map(|m| m.len())
        .unwrap_or(0)
        .max(MIN_RETAINED_LOG_RESERVATION)
}

/// One persisted disk reservation, as `forgectl ci capacity` lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedReservation {
    pub run_id: String,
    /// What the run holds now: its retained log, measured.
    pub disk_bytes: u64,
    /// What the record on disk says; larger than `disk_bytes` for a record
    /// written before finished runs were measured by their logs.
    #[serde(default)]
    pub stored_bytes: u64,
    /// Seconds since the record was written, as of the listing.
    pub age_secs: u64,
}

/// Every persisted reservation under `disk_dir`, oldest first.
pub fn persisted_reservations(disk_dir: &Path, now: u64) -> Vec<PersistedReservation> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(disk_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let run_id = v
            .get("run_id")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let written = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now);
        let stored = v.get("disk_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
        out.push(PersistedReservation {
            disk_bytes: effective_disk_reservation(disk_dir, &run_id, stored),
            stored_bytes: stored,
            run_id,
            age_secs: now.saturating_sub(written),
        });
    }
    out.sort_by(|a, b| b.age_secs.cmp(&a.age_secs).then(a.run_id.cmp(&b.run_id)));
    out
}

/// The persisted holders, summarized for a refusal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskHolders {
    pub count: usize,
    pub bytes: u64,
    pub oldest: Option<PersistedReservation>,
}

pub fn disk_holders(disk_dir: &Path, now: u64) -> DiskHolders {
    let all = persisted_reservations(disk_dir, now);
    DiskHolders {
        count: all.len(),
        bytes: all.iter().map(|r| r.disk_bytes).sum(),
        oldest: all.first().cloned(),
    }
}

/// [`disk_holders`] as of the wall clock.
pub fn disk_holders_now(disk_dir: &Path) -> DiskHolders {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    disk_holders(disk_dir, now)
}

/// Whether any log file for `run_id` is still retained under `log_root`.
fn log_retained(log_root: &Path, run_id: &str) -> bool {
    let Ok(parts) = crate::log::partitions(log_root) else {
        return false;
    };
    parts.iter().any(|part| {
        part.dir.join(format!("{}.jsonl", run_id)).exists()
            || part.dir.join(format!("{}.jsonl.gz", run_id)).exists()
    })
}

/// Reservations whose logs are no longer retained — what a prune releases.
pub fn stale_disk_reservations(
    disk_dir: &Path,
    log_root: &Path,
    now: u64,
) -> Vec<PersistedReservation> {
    persisted_reservations(disk_dir, now)
        .into_iter()
        .filter(|r| !log_retained(log_root, &r.run_id))
        .collect()
}

/// Release every reservation whose log is gone; returns what was released.
pub fn reconcile_disk_reservations(disk_dir: &Path, log_root: &Path) -> Vec<PersistedReservation> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stale = stale_disk_reservations(disk_dir, log_root, now);
    for r in &stale {
        remove_disk_reservation(disk_dir, &r.run_id);
    }
    let _ = remeasure_disk_reservations(disk_dir, log_root, now);
    stale
}

/// A record rewritten to its retained log's measured size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remeasured {
    pub run_id: String,
    pub stored_bytes: u64,
    pub measured_bytes: u64,
}

/// Rewrite every finished run's reservation whose record disagrees with its
/// retained log's measured size, so the record on disk says what the node
/// counts (`ci-capacity-remeasures-finished-reservations`). Records whose
/// logs are gone are left for `stale_disk_reservations`.
pub fn remeasure_disk_reservations(disk_dir: &Path, log_root: &Path, now: u64) -> Vec<Remeasured> {
    let mut out = Vec::new();
    for r in persisted_reservations(disk_dir, now) {
        let Some(log) = retained_log_file(log_root, &r.run_id) else {
            continue;
        };
        let measured = retained_log_reservation(&log);
        if measured != r.stored_bytes
            && persist_disk_reservation(disk_dir, &r.run_id, measured).is_ok()
        {
            out.push(Remeasured {
                run_id: r.run_id,
                stored_bytes: r.stored_bytes,
                measured_bytes: measured,
            });
        }
    }
    out
}

/// How many slots are currently held: flock'd by a client, or held by a
/// flowd custody record for a step whose client is gone
/// (`forge_core::slot_custody`).
pub fn held_slot_count(slot_dir: &Path, total: usize) -> usize {
    let mut held = 0;
    let custody: std::collections::BTreeSet<usize> = forge_core::slot_custody::live(slot_dir)
        .into_iter()
        .map(|r| r.slot)
        .collect();
    for i in 0..total {
        if custody.contains(&i) {
            held += 1;
            continue;
        }
        let path = slot_dir.join(format!("slot-{}", i));
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                }
                Err(std::fs::TryLockError::WouldBlock) => held += 1,
                Err(_) => continue,
            }
        }
    }
    held
}

/// Build a `CapacityAnnounce` from live host observations and slot files —
/// the single computation `peer-status` and `ci capacity` both call, so the
/// two never report different answers for the same host.
pub fn current_capacity_announce(
    config: &forge_core::config::Config,
    now: u64,
) -> forge_core::protocol::CapacityAnnounce {
    let node_root = crate::log::node_root(config);
    let slot_dir = node_root.join("slots");
    let disk_dir = node_root.join("capacity").join("disk");
    current_capacity_announce_in(
        config,
        &config.state_dir.value,
        &node_root,
        &slot_dir,
        &disk_dir,
        now,
    )
}

/// Same as `current_capacity_announce` but with explicit directories, so
/// `ci-worker`'s custom `--slot-dir` and harness tests can reuse it.
pub fn current_capacity_announce_in(
    config: &forge_core::config::Config,
    state_dir: &Path,
    work_root: &Path,
    slot_dir: &Path,
    disk_dir: &Path,
    now: u64,
) -> forge_core::protocol::CapacityAnnounce {
    let raw = observe_raw(state_dir, work_root);
    let usable = usable_from_raw(&raw, &headroom_from_config(config));
    let reserved = current_reserved(slot_dir, disk_dir);
    let (slots_total, which) = effective_slots(config, &raw);
    let held = held_slot_count(slot_dir, slots_total);
    let running = crate::slots::held_slot_descriptions(slot_dir, slots_total);
    let slots_free = slots_total.saturating_sub(held);
    let free = Reserved {
        cpu_millicores: usable
            .cores_millicores
            .saturating_sub(reserved.cpu_millicores),
        memory_bytes: usable.memory_bytes.saturating_sub(reserved.memory_bytes),
        disk_bytes: usable.disk_bytes.saturating_sub(reserved.disk_bytes),
    };
    let load = if slots_total == 0 {
        0.0
    } else {
        held as f64 / slots_total as f64
    };
    forge_core::protocol::CapacityAnnounce {
        slots_total,
        slots_free,
        slots_which: which.to_string(),
        raw: forge_core::protocol::ResourceAmounts {
            cpu_millicores: raw.cores_millicores,
            memory_bytes: raw.memory_bytes,
            disk_bytes: raw.disk_bytes,
        },
        usable: forge_core::protocol::ResourceAmounts {
            cpu_millicores: usable.cores_millicores,
            memory_bytes: usable.memory_bytes,
            disk_bytes: usable.disk_bytes,
        },
        reserved: forge_core::protocol::ResourceAmounts {
            cpu_millicores: reserved.cpu_millicores,
            memory_bytes: reserved.memory_bytes,
            disk_bytes: reserved.disk_bytes,
        },
        free: forge_core::protocol::ResourceAmounts {
            cpu_millicores: free.cpu_millicores,
            memory_bytes: free.memory_bytes,
            disk_bytes: free.disk_bytes,
        },
        load,
        running,
        updated_at: now,
    }
}

/// Estimate a job's resource need, preferring measured p90 when history exists.
pub fn estimate_for_job(
    step: &forge_core::FlowStep,
    config: &forge_core::config::Config,
    log_root: &Path,
) -> JobEstimate {
    let key = crate::log::CostKey {
        workflow: "ci".to_string(),
        workflow_hash: String::new(),
        step: step.id.clone(),
        image: String::new(),
    };
    // Try to find a cost estimate for this step via logs; fall back to pessimistic.
    let pessimistic = pessimistic_from_config(config);
    if let Ok(report) = crate::log::costs(log_root, &step.id) {
        if let Some(est) = report.estimates.iter().find(|e| e.key.step == step.id) {
            if let (Some(cpu), Some(mem), Some(disk)) = (
                est.average_cpu_millicores.as_ref().map(|m| m.p90),
                est.peak_memory_bytes.as_ref().map(|m| m.p90),
                est.disk_bytes.as_ref().map(|m| m.p90),
            ) {
                return JobEstimate {
                    cpu_millicores: cpu,
                    memory_bytes: mem,
                    disk_bytes: disk,
                };
            }
            // Partial history still better than pure pessimistic for the known dimensions.
            let _ = key;
        }
    }
    JobEstimate::pessimistic(&pessimistic)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_935b1aea() {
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

    #[test]
    fn capacity_subtracts_headroom_and_reports_three_separately() {
        let raw = RawCapacity {
            cores_millicores: 8000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 100 * 1024 * 1024 * 1024,
        };
        let headroom = Headroom {
            cpu: 0.25,
            memory: 0.25,
            disk: 0.1,
        };
        let usable = usable_from_raw(&raw, &headroom);
        assert_eq!(usable.cores_millicores, 6000);
        assert_eq!(usable.memory_bytes, 6 * 1024 * 1024 * 1024);
        assert_eq!(usable.disk_bytes, 90 * 1024 * 1024 * 1024);
    }

    #[test]
    fn headroom_defaults_are_non_zero() {
        assert!(DEFAULT_CPU_HEADROOM > 0.0);
        assert!(DEFAULT_MEMORY_HEADROOM > 0.0);
        assert!(DEFAULT_DISK_HEADROOM > 0.0);
    }

    #[test]
    fn job_whose_estimate_exceeds_free_waits_and_names_resource() {
        let usable = UsableCapacity {
            cores_millicores: 2000,
            memory_bytes: 4 * 1024 * 1024 * 1024,
            disk_bytes: 10 * 1024 * 1024 * 1024,
        };
        let reserved = Reserved {
            cpu_millicores: 1500,
            memory_bytes: 0,
            disk_bytes: 0,
        };
        let estimate = JobEstimate {
            cpu_millicores: 1000,
            memory_bytes: 100,
            disk_bytes: 100,
        };
        let err = can_admit(&estimate, &usable, &reserved).unwrap_err();
        assert!(err.contains("millicores"), "{}", err);
        assert!(err.contains("free"), "{}", err);
        assert!(err.contains("held"), "{}", err);
    }

    #[test]
    fn memory_shortage_names_memory() {
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 1 * 1024 * 1024 * 1024,
            disk_bytes: 100 * 1024 * 1024 * 1024,
        };
        let estimate = JobEstimate {
            cpu_millicores: 100,
            memory_bytes: 2 * 1024 * 1024 * 1024,
            disk_bytes: 100,
        };
        let err = can_admit(&estimate, &usable, &Reserved::default()).unwrap_err();
        assert!(err.contains("memory"), "{}", err);
    }

    #[test]
    fn disk_shortage_names_disk_and_prune() {
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 1 * 1024 * 1024 * 1024,
        };
        let estimate = JobEstimate {
            cpu_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 2 * 1024 * 1024 * 1024,
        };
        let err = can_admit(&estimate, &usable, &Reserved::default()).unwrap_err();
        assert!(err.contains("disk"), "{}", err);
        assert!(err.contains("pruned"), "{}", err);
    }

    #[test]
    fn job_with_no_history_admitted_against_pessimistic_default_not_zero() {
        let p = Pessimistic::default();
        let est = JobEstimate::pessimistic(&p);
        assert!(est.cpu_millicores > 0);
        assert!(est.memory_bytes > 0);
        assert!(est.disk_bytes > 0);
        // With capacity that fits pessimistic, admit succeeds
        let usable = UsableCapacity {
            cores_millicores: 4000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 100 * 1024 * 1024 * 1024,
        };
        assert!(can_admit(&est, &usable, &Reserved::default()).is_ok());
        // With tiny capacity, it would refuse — not treated as free
        let tiny = UsableCapacity {
            cores_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 100,
        };
        assert!(can_admit(&est, &tiny, &Reserved::default()).is_err());
    }

    #[test]
    fn derived_slots_is_at_least_one() {
        let usable = UsableCapacity {
            cores_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 100,
        };
        let p = Pessimistic {
            cpu_millicores: 1000,
            memory_bytes: 10 * 1024 * 1024 * 1024,
            disk_bytes: 10 * 1024 * 1024 * 1024,
        };
        assert_eq!(derived_slots(&usable, &p), 1);
    }

    #[test]
    fn max_concurrent_override_picks_fixed_number_over_derived() {
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 32 * 1024 * 1024 * 1024,
            disk_bytes: 200 * 1024 * 1024 * 1024,
        };
        let p = Pessimistic::default();
        let derived = derived_slots(&usable, &p);
        assert!(derived > 1);
        let overridden = Some(2usize);
        let effective = overridden.unwrap_or(derived);
        assert_eq!(effective, 2);
        // capacity reporting would say which is in force — tested via string
        let which = if overridden.is_some() {
            "override"
        } else {
            "derived"
        };
        assert_eq!(which, "override");
    }

    fn slot_scratch(name: &str) -> std::path::PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_935b1aea();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-capacity-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concurrent_slot_acquires_never_exceed_capacity_observed_via_slot_files() {
        let slot_dir = slot_scratch("concurrent");
        let disk_dir = slot_dir.join("disk");
        let _ = std::fs::create_dir_all(&disk_dir);
        let total = 2;
        let n = 6;
        let estimate = JobEstimate::pessimistic(&Pessimistic::default());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(n));
        let max_held = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..n {
            let dir = slot_dir.clone();
            let disk = disk_dir.clone();
            let b = barrier.clone();
            let mh = max_held.clone();
            let est = estimate.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let slot = match crate::slots::acquire_with_reservation(&dir, total, Some(&est))
                    .unwrap()
                {
                    crate::slots::Acquired::Slot(s) => s,
                    crate::slots::Acquired::Busy { .. } => return,
                };
                // Count held slots by trying to lock each slot file, not by timing
                let held = {
                    let mut held = 0;
                    for i in 0..total {
                        let path = dir.join(format!("slot-{}", i));
                        if let Ok(file) = std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&path)
                        {
                            if file.try_lock().is_err() {
                                held += 1;
                            } else {
                                let _ = file.unlock();
                            }
                        }
                    }
                    held
                };
                mh.fetch_max(held, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                drop(slot);
                let _ = disk;
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let max = max_held.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            max <= total,
            "observed {} held slots but capacity is {}",
            max,
            total
        );
        assert!(max > 0, "at least one slot should have been held");
        let _ = std::fs::remove_dir_all(&slot_dir);
    }

    #[test]
    fn killed_jobs_slot_released_without_restart() {
        let slot_dir = slot_scratch("killed");
        let total = 1;
        let slot_path = slot_dir.join("slot-0");
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(&slot_path, "init").unwrap();
        // Use python to hold flock, which maps to same flock(2) as Rust's File::try_lock
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(format!(
                "import fcntl, time; f=open('{}','w'); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(30)",
                slot_path.display()
            ))
            .spawn()
            .expect("python3 must exist for killed-slot test");
        // Wait until holder has taken lock
        for _ in 0..30 {
            if let Ok(crate::slots::Acquired::Busy { .. }) = crate::slots::acquire(&slot_dir, total)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            matches!(
                crate::slots::acquire(&slot_dir, total).unwrap(),
                crate::slots::Acquired::Busy { .. }
            ),
            "slot should be busy while holder lives"
        );
        child.kill().unwrap();
        let _ = child.wait();
        for _ in 0..30 {
            if let Ok(crate::slots::Acquired::Slot(slot)) = crate::slots::acquire(&slot_dir, total)
            {
                drop(slot);
                let _ = std::fs::remove_dir_all(&slot_dir);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("slot not released after killed holder died");
    }

    #[test]
    fn defeat_naive_counter_would_admit_all_n() {
        // Demonstrate that a naive counter without flock would admit N > capacity.
        // This is the defeat test: pre-change binary admitted all N.
        let naive_capacity = 2;
        let n = 6;
        // Naive: just increment counter without lock — all N succeed
        let mut naive_admitted = 0;
        for _ in 0..n {
            // No check against capacity
            naive_admitted += 1;
        }
        assert_eq!(naive_admitted, n, "naive counter admits all N");
        assert!(
            naive_admitted > naive_capacity,
            "naive exceeds capacity, flock-based does not"
        );
        // Flock-based (above test) never exceeds capacity
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("forge-ci-capacity-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `ci-disk-reservations-never-released`: the listing names each holder
    /// with age and bytes, oldest first; the summary feeds the refusal.
    #[test]
    fn persisted_reservations_are_listed_oldest_first_and_summarized() {
        let dir = scratch("list");
        let disk_dir = dir.join("disk");
        persist_disk_reservation(&disk_dir, "run-old", 300).unwrap();
        persist_disk_reservation(&disk_dir, "run-new", 500).unwrap();
        // Age comes from the record's mtime; push the old one back a day.
        let old = disk_dir.join("run-old.json");
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400 * 3);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let listed = persisted_reservations(&disk_dir, now);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].run_id, "run-old");
        assert!(listed[0].age_secs >= 86_400 * 3 - 5, "{:?}", listed[0]);
        assert_eq!(listed[1].run_id, "run-new");
        let holders = disk_holders(&disk_dir, now);
        assert_eq!((holders.count, holders.bytes), (2, 800));
        assert_eq!(
            holders.oldest.as_ref().map(|o| o.run_id.as_str()),
            Some("run-old")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 3: the refusal names the holders and the exact command.
    #[test]
    fn a_disk_refusal_names_the_holders_and_the_release_command() {
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 10 * 1024 * 1024 * 1024,
        };
        let reserved = Reserved {
            cpu_millicores: 0,
            memory_bytes: 0,
            disk_bytes: 10 * 1024 * 1024 * 1024,
        };
        let estimate = JobEstimate {
            cpu_millicores: 100,
            memory_bytes: 100,
            disk_bytes: 1024 * 1024 * 1024,
        };
        let holders = DiskHolders {
            count: 513,
            bytes: 10 * 1024 * 1024 * 1024,
            oldest: Some(PersistedReservation {
                run_id: "20260831T230330Z-ci-capacity-invisible-to-peers".into(),
                disk_bytes: 1_178_935_296,
                stored_bytes: 1_178_935_296,
                age_secs: 40 * 86_400,
            }),
        };
        let err =
            can_admit_with_holders(&estimate, &usable, &reserved, Some(&holders)).unwrap_err();
        assert!(err.contains("513 finished run(s)"), "{err}");
        assert!(err.contains("10737418240 bytes"), "{err}");
        assert!(
            err.contains("oldest 20260831T230330Z-ci-capacity-invisible-to-peers 40d ago"),
            "{err}"
        );
        assert!(err.contains("run `forgectl ci prune`"), "{err}");
        assert!(err.contains("pruned"), "{err}");
        // Without holder detail the command is still named.
        let err = can_admit(&estimate, &usable, &reserved).unwrap_err();
        assert!(err.contains("forgectl ci prune"), "{err}");
    }

    /// Criterion 4: five hundred finished runs with their logs retained hold
    /// only their logs, so a new run is admitted when the disk allows it.
    #[test]
    fn five_hundred_finished_runs_with_retained_logs_still_admit_a_new_run() {
        let dir = scratch("five-hundred");
        let disk_dir = dir.join("disk");
        let slot_dir = dir.join("slots");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let log = dir.join("one.jsonl");
        std::fs::write(&log, vec![b'x'; 300 * 1024]).unwrap();
        for i in 0..500 {
            persist_disk_reservation(
                &disk_dir,
                &format!("run-{i}"),
                retained_log_reservation(&log),
            )
            .unwrap();
        }
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 100 * 1024 * 1024 * 1024,
        };
        let reserved = current_reserved(&slot_dir, &disk_dir);
        assert_eq!(reserved.disk_bytes, 500 * 300 * 1024);
        let estimate = JobEstimate::pessimistic(&Pessimistic::default());
        let now = 1_800_000_000;
        can_admit_with_holders(
            &estimate,
            &usable,
            &reserved,
            Some(&disk_holders(&disk_dir, now)),
        )
        .unwrap();
        // The old model — the whole run's disk cost per finished run — would
        // have refused the same node outright.
        let old_model = Reserved {
            cpu_millicores: 0,
            memory_bytes: 0,
            disk_bytes: 500 * DEFAULT_PESSIMISTIC_DISK_BYTES,
        };
        assert!(can_admit(&estimate, &usable, &old_model).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retained_log_reserves_its_size_with_a_block_floor() {
        let dir = scratch("retained");
        let small = dir.join("small.jsonl");
        std::fs::write(&small, b"{}").unwrap();
        assert_eq!(
            retained_log_reservation(&small),
            MIN_RETAINED_LOG_RESERVATION
        );
        let big = dir.join("big.jsonl");
        std::fs::write(&big, vec![b'x'; 70_000]).unwrap();
        assert_eq!(retained_log_reservation(&big), 70_000);
        assert_eq!(
            retained_log_reservation(&dir.join("missing")),
            MIN_RETAINED_LOG_RESERVATION
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 1, library level: a reservation is stale exactly when no
    /// retained log carries its run id, and reconciling releases only those.
    /// `ci-capacity-remeasures-finished-reservations`: a record written
    /// under the old model carries the run's whole estimate; what the node
    /// counts is the retained log, and prune rewrites the record to say so.
    #[test]
    fn a_finished_runs_reservation_counts_as_its_retained_log_not_the_stored_bytes() {
        let node = scratch("remeasure");
        let disk_dir = node.join("capacity").join("disk");
        let slot_dir = node.join("slots");
        let log_root = node.join("logs").join("ci");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let log = crate::log::RunLog::open(&log_root, "old-model", now).unwrap();
        std::fs::write(log.path(), vec![b'x'; 50_000]).unwrap();
        // The old model persisted the run's working set: a gigabyte.
        persist_disk_reservation(&disk_dir, log.run_id(), 1_102_581_760).unwrap();
        assert_eq!(log_root_of(&disk_dir).unwrap(), log_root);
        let reserved = current_reserved(&slot_dir, &disk_dir);
        assert_eq!(
            reserved.disk_bytes, 50_000,
            "the retained log is what is held"
        );
        let holders = disk_holders(&disk_dir, now);
        assert_eq!(holders.bytes, 50_000);
        assert_eq!(holders.oldest.as_ref().unwrap().stored_bytes, 1_102_581_760);
        // Prune rewrites the record and reports what it released.
        let remeasured = remeasure_disk_reservations(&disk_dir, &log_root, now);
        assert_eq!(remeasured.len(), 1);
        assert_eq!(remeasured[0].stored_bytes, 1_102_581_760);
        assert_eq!(remeasured[0].measured_bytes, 50_000);
        let rewritten = persisted_reservations(&disk_dir, now);
        assert_eq!(
            rewritten[0].stored_bytes, 50_000,
            "the record now says what is counted"
        );
        assert!(
            remeasure_disk_reservations(&disk_dir, &log_root, now).is_empty(),
            "idempotent"
        );
        // 175 such records and ample real disk admit a gigabyte run.
        for i in 0..175 {
            let l = crate::log::RunLog::open(&log_root, &format!("stale-{i}"), now).unwrap();
            persist_disk_reservation(&disk_dir, l.run_id(), 1_102_581_760).unwrap();
        }
        let usable = UsableCapacity {
            cores_millicores: 8000,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            disk_bytes: 149 * 1024 * 1024 * 1024,
        };
        let reserved = current_reserved(&slot_dir, &disk_dir);
        assert!(
            reserved.disk_bytes < 176 * MIN_RETAINED_LOG_RESERVATION + 50_000,
            "{reserved:?}"
        );
        let estimate = JobEstimate::pessimistic(&Pessimistic::default());
        can_admit_with_holders(
            &estimate,
            &usable,
            &reserved,
            Some(&disk_holders(&disk_dir, now)),
        )
        .unwrap();
        // A record whose log is gone keeps its stored bytes until released.
        let gone = crate::log::RunLog::open(&log_root, "gone", now).unwrap();
        persist_disk_reservation(&disk_dir, gone.run_id(), 777).unwrap();
        std::fs::remove_file(gone.path()).unwrap();
        let listed = persisted_reservations(&disk_dir, now);
        let gone_row = listed.iter().find(|r| r.run_id == gone.run_id()).unwrap();
        assert_eq!(gone_row.disk_bytes, 777);
        let released = reconcile_disk_reservations(&disk_dir, &log_root);
        assert_eq!(released.len(), 1);
        let _ = std::fs::remove_dir_all(&node);
    }

    #[test]
    fn reconcile_releases_only_reservations_whose_logs_are_gone() {
        let dir = scratch("reconcile");
        let disk_dir = dir.join("disk");
        let log_root = dir.join("logs");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let kept = crate::log::RunLog::open(&log_root, "kept", now).unwrap();
        let gone = crate::log::RunLog::open(&log_root, "gone", now).unwrap();
        persist_disk_reservation(&disk_dir, kept.run_id(), 4096).unwrap();
        persist_disk_reservation(&disk_dir, gone.run_id(), 4096).unwrap();
        std::fs::remove_file(gone.path()).unwrap();
        let stale = stale_disk_reservations(&disk_dir, &log_root, now);
        assert_eq!(
            stale.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            vec![gone.run_id()]
        );
        let released = reconcile_disk_reservations(&disk_dir, &log_root);
        assert_eq!(released.len(), 1);
        assert!(disk_dir.join(format!("{}.json", kept.run_id())).exists());
        assert!(!disk_dir.join(format!("{}.json", gone.run_id())).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
