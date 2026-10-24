//! A bound on what CI keeps (`ci-build-footprint-budget`).
//!
//! Everything persistent under a project's cache root counts against one
//! number the operator sets (`ci.cache_budget_bytes`): the content-addressed
//! compile store, per-checkout partitions written by earlier versions, the
//! registry and git caches. Before a run takes its mounts, [`enforce`] evicts
//! the least recently used evictable entries until the total fits and the
//! disk has the free space the operator asked for (`ci.min_free_disk_bytes`),
//! or refuses the run by name with the numbers. Nothing in use is touched: a
//! live run's build directory is not counted or evicted, and anything used
//! within the guard window is protected. The registry and git caches are
//! counted but never evicted here (cargo ages them out itself).
//!
//! Eviction order: orphaned run directories first (nothing owns them), then
//! legacy per-checkout partitions, then compile-store entries, each oldest
//! use first. A store entry's last use is the modification time of its
//! `meta.json`, which the wrapper refreshes on every hit.

use crate::cache::{
    checkout_partitions, dir_bytes, newest_mtime_secs, orphaned_run_dirs, remove_partition,
    remove_partition_dir, run_dirs, same_checkout, unmarked_partitions,
};
use std::path::{Path, PathBuf};

pub const DEFAULT_BUDGET_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub const DEFAULT_MIN_FREE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// Anything used within this many seconds is treated as in use.
pub const IN_USE_GUARD_SECS: u64 = 15 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    OrphanRunDir,
    CheckoutPartition,
    /// `cache-reclaim-never-strips-marker`: a per-checkout partition with
    /// `p0` and no marker. Its checkout is unknown, so it is never reclaimed
    /// as dead, but it still counts against the budget and may be evicted
    /// when idle like any other partition.
    UnmarkedPartition,
    StoreEntry,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::OrphanRunDir => "orphaned run directory",
            Kind::CheckoutPartition => "per-checkout partition",
            Kind::UnmarkedPartition => "unmarked per-checkout partition",
            Kind::StoreEntry => "compile-store entry",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub kind: Kind,
    pub bytes: u64,
    pub idle_secs: u64,
    /// Used within the guard window: not evictable.
    pub protected: bool,
}

/// Bytes by category under a cache root.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Breakdown {
    pub store_entries: u64,
    pub store_entry_count: u64,
    pub checkout_partitions: u64,
    pub registry: u64,
    pub git: u64,
    pub live_run_dirs: u64,
    pub orphaned_run_dirs: u64,
    pub other: u64,
    pub total_persistent: u64,
}

fn mtime_secs(p: &Path) -> Option<u64> {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

/// Every `rustc-store/<key>/p0/entries/<aa>/<entry>` directory with a
/// `meta.json`, as `(entry dir, last use)`.
fn store_entries(cache_root: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![(cache_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.file_name().is_some_and(|n| n == "entries")
            && dir.parent().is_some_and(|p| p.ends_with("p0"))
        {
            if let Ok(shards) = std::fs::read_dir(&dir) {
                for shard in shards.flatten() {
                    if let Ok(entries) = std::fs::read_dir(shard.path()) {
                        for e in entries.flatten() {
                            let meta = e.path().join("meta.json");
                            if let Some(t) = mtime_secs(&meta) {
                                out.push((e.path(), t));
                            }
                        }
                    }
                }
            }
            continue;
        }
        if depth < 9 {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && !p.is_symlink() {
                        stack.push((p, depth + 1));
                    }
                }
            }
        }
    }
    out
}

/// Bytes under directories named `name` (depth-limited), not descending
/// into a match.
fn named_bytes(cache_root: &Path, name: &str) -> u64 {
    let mut total = 0;
    let mut stack = vec![(cache_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.file_name().is_some_and(|n| n == name) {
            total += dir_bytes(&dir);
            continue;
        }
        if depth < 6 {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && !p.is_symlink() {
                        stack.push((p, depth + 1));
                    }
                }
            }
        }
    }
    total
}

/// Everything evictable, in the order it would go, with protection marked.
pub fn candidates(cache_root: &Path, now: u64, guard_secs: u64) -> Vec<Candidate> {
    let mut out = Vec::new();
    let runs = run_dirs(cache_root, now);
    for d in orphaned_run_dirs(&runs) {
        out.push(Candidate {
            path: d.path.clone(),
            kind: Kind::OrphanRunDir,
            bytes: d.bytes,
            idle_secs: d.age_secs,
            protected: false,
        });
    }
    for p in checkout_partitions(cache_root, now) {
        out.push(Candidate {
            protected: p.idle_secs < guard_secs,
            path: p.path,
            kind: Kind::CheckoutPartition,
            bytes: p.bytes,
            idle_secs: p.idle_secs,
        });
    }
    for p in unmarked_partitions(cache_root) {
        let idle = newest_mtime_secs(&p.path)
            .map(|t| now.saturating_sub(t))
            .unwrap_or(0);
        out.push(Candidate {
            protected: idle < guard_secs,
            path: p.path,
            kind: Kind::UnmarkedPartition,
            bytes: p.bytes,
            idle_secs: idle,
        });
    }
    for (path, used) in store_entries(cache_root) {
        let idle = now.saturating_sub(used);
        out.push(Candidate {
            bytes: dir_bytes(&path),
            protected: idle < guard_secs,
            path,
            kind: Kind::StoreEntry,
            idle_secs: idle,
        });
    }
    out.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then(b.idle_secs.cmp(&a.idle_secs))
            .then(a.path.cmp(&b.path))
    });
    out
}

/// Bytes by category. `total_persistent` excludes live run directories.
pub fn breakdown(cache_root: &Path, now: u64, guard_secs: u64) -> Breakdown {
    let runs = run_dirs(cache_root, now);
    let live: u64 = runs.iter().filter(|r| r.owner_alive).map(|r| r.bytes).sum();
    let orphan: u64 = runs
        .iter()
        .filter(|r| !r.owner_alive)
        .map(|r| r.bytes)
        .sum();
    let cands = candidates(cache_root, now, guard_secs);
    let store: u64 = cands
        .iter()
        .filter(|c| c.kind == Kind::StoreEntry)
        .map(|c| c.bytes)
        .sum();
    let count = cands.iter().filter(|c| c.kind == Kind::StoreEntry).count() as u64;
    let parts: u64 = cands
        .iter()
        .filter(|c| c.kind == Kind::CheckoutPartition)
        .map(|c| c.bytes)
        .sum();
    let registry = named_bytes(cache_root, "cargo-registry");
    let git = named_bytes(cache_root, "cargo-git");
    let whole = dir_bytes(cache_root);
    let persistent = whole.saturating_sub(live);
    let accounted = store + parts + registry + git + orphan;
    Breakdown {
        store_entries: store,
        store_entry_count: count,
        checkout_partitions: parts,
        registry,
        git,
        live_run_dirs: live,
        orphaned_run_dirs: orphan,
        other: persistent.saturating_sub(accounted),
        total_persistent: persistent,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Evicted {
    pub path: PathBuf,
    pub kind: Kind,
    pub bytes: u64,
    pub idle_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize)]
pub struct Outcome {
    pub budget: u64,
    pub used_before: u64,
    pub used_after: u64,
    pub floor: u64,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub evicted: Vec<Evicted>,
    /// `ci-cache-target-sweep`: units swept inside cargo targets before the
    /// budget was enforced, and their total.
    pub swept: Vec<crate::target_sweep::Swept>,
    pub swept_bytes: u64,
}

impl Outcome {
    pub fn evicted_bytes(&self) -> u64 {
        self.evicted.iter().map(|e| e.bytes).sum()
    }

    /// One line per fact, for the run log and the terminal.
    pub fn lines(&self) -> Vec<String> {
        let mut v = vec![format!(
            "cache budget: {} of {} bytes used{}",
            self.used_after,
            self.budget,
            match (self.free_before, self.free_after) {
                (_, Some(f)) => format!("; {f} bytes free (floor {})", self.floor),
                _ => String::new(),
            }
        )];
        if !self.swept.is_empty() {
            v.push(format!(
                "  swept {} stale build units from cargo targets ({} bytes)",
                self.swept.len(),
                self.swept_bytes
            ));
        }
        for e in &self.evicted {
            v.push(format!(
                "  evicted {} {} ({} bytes, unused {}s)",
                e.kind.label(),
                e.path.display(),
                e.bytes,
                e.idle_secs
            ));
        }
        v
    }
}

fn remove_tree(p: &Path) -> std::io::Result<()> {
    // Store files are read-only; the directory permission is what matters.
    std::fs::remove_dir_all(p)
}

/// `ci-cache-auto-reclaim`: remove every per-checkout partition whose checkout
/// no longer exists or whose branch is merged into trunk, without waiting for the budget to be exceeded. A partition
/// used within `guard_secs` is left (a run for a checkout deleted under it may
/// still be live) unless it serves `released`, the checkout the caller has just
/// finished with and removed. A partition without a marker is never listed
/// here, so it is never touched. Returns what went and what could not.
pub fn reclaim_dead(
    cache_root: &Path,
    now: u64,
    guard_secs: u64,
    released: Option<&Path>,
    merged: &dyn Fn(&Path) -> bool,
) -> (Vec<Evicted>, Vec<String>) {
    let (mut gone, mut failed) = (Vec::new(), Vec::new());
    for part in crate::cache::mark_merged(checkout_partitions(cache_root, now), merged) {
        // `superfield-build-cleanup`: a checkout whose branch is merged is
        // finished work as much as a removed one.
        if !crate::cache::partition_is_dead(&part) {
            continue;
        }
        let just_released = released.is_some_and(|r| same_checkout(r, &part.checkout));
        if part.idle_secs < guard_secs && !just_released {
            continue;
        }
        match remove_partition(&part) {
            Ok(bytes) => gone.push(Evicted {
                path: part.path,
                kind: Kind::CheckoutPartition,
                bytes,
                idle_secs: part.idle_secs,
            }),
            Err(e) => failed.push(e),
        }
    }
    (gone, failed)
}

/// What a CI run does before it takes a slot: reclaim the partitions of
/// checkouts that no longer exist; then, if still over the budget or under
/// the floor, sweep stale build units inside cargo targets
/// ([`crate::target_sweep`], `ci-cache-target-sweep`); then [`enforce`] the
/// budget and the free-disk floor. The reclaimed partitions head the
/// outcome's `evicted` list and the sweep is in `swept`, so the refusal and
/// the log both say what was freed first.
// The outcome rides with the refusal so the log says what went first.
#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub fn make_room(
    cache_root: &Path,
    budget: u64,
    floor: u64,
    free: &dyn Fn() -> Option<u64>,
    now: u64,
    guard_secs: u64,
    merged: &dyn Fn(&Path) -> bool,
    sweep: crate::target_sweep::Policy,
) -> Result<Outcome, (String, Outcome)> {
    let (dead, failed) = reclaim_dead(cache_root, now, guard_secs, None, merged);
    for why in &failed {
        eprintln!("{why}");
    }
    let used = breakdown(cache_root, now, guard_secs).total_persistent;
    let short = used > budget || free().is_some_and(|f| f < floor);
    let swept = if short {
        crate::target_sweep::sweep(cache_root, now, sweep)
    } else {
        Vec::new()
    };
    let mut result = enforce(cache_root, budget, floor, free, now, guard_secs);
    let outcome = match &mut result {
        Ok(o) => o,
        Err((_, o)) => o,
    };
    outcome.evicted.splice(0..0, dead);
    outcome.swept_bytes = swept.iter().map(|s| s.bytes).sum();
    outcome.used_before = outcome.used_before.max(used);
    outcome.swept = swept;
    if let Err((why, o)) = &mut result {
        if o.swept.is_empty() {
            *why = format!("{why}; no stale build units to sweep inside cargo targets");
        } else {
            *why = format!(
                "{why}; swept {} stale build units ({} bytes) inside cargo targets first",
                o.swept.len(),
                o.swept_bytes
            );
        }
    }
    result
}

/// Make room: evict until `used <= budget` and `free >= floor`, or refuse.
/// `Err` carries the refusal text and what had been evicted before giving up.
#[allow(clippy::result_large_err)]
pub fn enforce(
    cache_root: &Path,
    budget: u64,
    floor: u64,
    free: &dyn Fn() -> Option<u64>,
    now: u64,
    guard_secs: u64,
) -> Result<Outcome, (String, Outcome)> {
    let used_before = breakdown(cache_root, now, guard_secs).total_persistent;
    let free_before = free();
    let mut out = Outcome {
        budget,
        used_before,
        used_after: used_before,
        floor,
        free_before,
        free_after: free_before,
        evicted: Vec::new(),
        swept: Vec::new(),
        swept_bytes: 0,
    };
    let mut queue = candidates(cache_root, now, guard_secs).into_iter();
    // What could not be removed, by name, for the refusal.
    let mut stuck: Vec<String> = Vec::new();
    loop {
        let over_budget = out.used_after > budget;
        let low_disk = out.free_after.is_some_and(|f| f < floor);
        if !over_budget && !low_disk {
            return Ok(out);
        }
        let next = queue.by_ref().find(|c| !c.protected);
        let Some(c) = next else {
            let why = if over_budget && !stuck.is_empty() {
                format!(
                    "cache budget exceeded: {} of {} bytes used under {} after evicting {} entries \
                     ({} bytes); {} could not be removed: {}",
                    out.used_after,
                    budget,
                    cache_root.display(),
                    out.evicted.len(),
                    out.evicted_bytes(),
                    stuck.len(),
                    stuck.join("; ")
                )
            } else if over_budget {
                format!(
                    "cache budget exceeded: {} of {} bytes used under {} after evicting {} entries \
                     ({} bytes); everything left is in use or was used within the last {} minutes. \
                     Raise ci.cache_budget_bytes, or wait for running CI to finish",
                    out.used_after,
                    budget,
                    cache_root.display(),
                    out.evicted.len(),
                    out.evicted_bytes(),
                    guard_secs / 60
                )
            } else {
                format!(
                    "disk nearly full: {} bytes free under the state directory, below \
                     ci.min_free_disk_bytes ({floor}) after evicting {} cache entries ({} bytes); \
                     free space elsewhere or lower ci.min_free_disk_bytes",
                    out.free_after.unwrap_or(0),
                    out.evicted.len(),
                    out.evicted_bytes()
                )
            };
            return Err((why, out));
        };
        let removed = match c.kind {
            Kind::CheckoutPartition | Kind::UnmarkedPartition => remove_partition_dir(&c.path),
            _ => remove_tree(&c.path)
                .map_err(|e| format!("could not remove {}: {e}", c.path.display())),
        };
        if let Err(why) = removed {
            stuck.push(why);
            continue;
        }
        {
            out.used_after = out.used_after.saturating_sub(c.bytes);
            out.free_after = free();
            out.evicted.push(Evicted {
                path: c.path,
                kind: c.kind,
                bytes: c.bytes,
                idle_secs: c.idle_secs,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const GUARD: u64 = 900;

    fn root(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "forge-cache-budget-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn set_mtime(p: &Path, secs_ago: u64, now: std::time::SystemTime) {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(now - std::time::Duration::from_secs(secs_ago))
            .unwrap();
    }

    /// A store entry of `kb` KiB whose last use was `idle` seconds ago.
    fn entry(cache: &Path, key: &str, kb: usize, idle: u64, now: std::time::SystemTime) -> PathBuf {
        let dir = cache
            .join("proj/trust/ci/rustc-store/_/p0/entries")
            .join(&key[..2])
            .join(key);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libx.rlib.zst"), vec![7u8; kb * 1024]).unwrap();
        std::fs::write(dir.join("meta.json"), "{}").unwrap();
        set_mtime(&dir.join("meta.json"), idle, now);
        dir
    }

    fn now_pair() -> (u64, std::time::SystemTime) {
        let t = std::time::SystemTime::now();
        (
            t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            t,
        )
    }

    #[test]
    fn under_budget_nothing_is_evicted() {
        let cache = root("under");
        let (now, t) = now_pair();
        entry(&cache, "aa00", 64, 10_000, t);
        let out = enforce(&cache, 10 << 20, 0, &|| None, now, GUARD).unwrap();
        assert!(out.evicted.is_empty());
        assert_eq!(out.used_before, out.used_after);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn over_budget_evicts_orphans_then_partitions_then_oldest_store_entries_and_stops_when_it_fits()
    {
        let cache = root("order");
        let (now, t) = now_pair();
        let old = entry(&cache, "bb01", 200, 50_000, t);
        let mid = entry(&cache, "cc02", 200, 20_000, t);
        let new = entry(&cache, "dd03", 200, 10_000, t);
        let recent = entry(&cache, "ee04", 200, 60, t); // inside the guard: protected
                                                        // The registry is counted and never evicted.
        let reg = cache.join("proj/trust/ci/cargo-registry/_/p0");
        std::fs::create_dir_all(&reg).unwrap();
        std::fs::write(reg.join("crate.bin"), vec![1u8; 300 * 1024]).unwrap();
        // An orphaned run directory (owner pid cannot exist).
        let orphan = cache.join("proj/trust/ci/target/run/run-dead");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join(crate::cache::RUN_MARKER), "4194300\n1\n1\n").unwrap();
        std::fs::write(orphan.join("blob"), vec![2u8; 100 * 1024]).unwrap();
        // A live run directory: not counted, never evicted.
        let live = cache.join("proj/trust/ci/target/run/run-live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("blob"), vec![3u8; 500 * 1024]).unwrap();
        std::fs::write(
            live.join(crate::cache::RUN_MARKER),
            format!("{}\n{}\n1\n", std::process::id(), 0),
        )
        .unwrap();

        let before = breakdown(&cache, now, GUARD);
        assert!(before.live_run_dirs >= 500 * 1024, "{before:?}");
        assert!(before.orphaned_run_dirs >= 100 * 1024, "{before:?}");
        assert!(before.registry >= 300 * 1024, "{before:?}");
        assert_eq!(before.store_entry_count, 4);
        // The budget leaves room for exactly the registry and the protected
        // entry: every unprotected candidate has to go, no more.
        let evictable: u64 = candidates(&cache, now, GUARD)
            .iter()
            .filter(|c| !c.protected)
            .map(|c| c.bytes)
            .sum();
        let budget = before.total_persistent - evictable + 1024;
        let out = enforce(&cache, budget, 0, &|| None, now, GUARD).unwrap();
        let order: Vec<(Kind, String)> = out
            .evicted
            .iter()
            .map(|e| {
                (
                    e.kind,
                    e.path.file_name().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                (Kind::OrphanRunDir, "run-dead".to_string()),
                (Kind::StoreEntry, "bb01".to_string()),
                (Kind::StoreEntry, "cc02".to_string()),
                (Kind::StoreEntry, "dd03".to_string()),
            ],
            "{out:?}"
        );
        assert!(!old.exists() && !mid.exists() && !new.exists() && !orphan.exists());
        assert!(recent.exists(), "an entry used a minute ago is in use");
        assert!(
            reg.join("crate.bin").exists(),
            "the registry is never evicted here"
        );
        assert!(
            live.join("blob").exists(),
            "a live run's directory is never evicted"
        );
        assert!(out.used_after <= budget);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn when_everything_left_is_in_use_the_run_is_refused_with_the_numbers() {
        let cache = root("refuse");
        let (now, t) = now_pair();
        entry(&cache, "ff05", 400, 30, t);
        let err = enforce(&cache, 100 * 1024, 0, &|| None, now, GUARD).unwrap_err();
        assert!(err.0.contains("cache budget exceeded"), "{}", err.0);
        assert!(err.0.contains("102400"), "the budget is named: {}", err.0);
        assert!(err.0.contains("ci.cache_budget_bytes"), "{}", err.0);
        assert!(err.1.evicted.is_empty());
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn a_low_disk_evicts_until_the_floor_is_met_and_refuses_if_it_never_is() {
        let cache = root("floor");
        let (now, t) = now_pair();
        entry(&cache, "a001", 100, 40_000, t);
        entry(&cache, "a002", 100, 30_000, t);
        entry(&cache, "a003", 100, 20_000, t);
        // Free space rises by what is evicted, starting 150 KiB short of the floor.
        let removed = Cell::new(0u64);
        let floor = 1_000_000u64;
        let base = floor - 150 * 1024;
        let before = breakdown(&cache, now, GUARD).total_persistent;
        let free = || {
            Some(base + (before - breakdown(&cache, now, GUARD).total_persistent) + removed.get())
        };
        let out = enforce(&cache, u64::MAX, floor, &free, now, GUARD).unwrap();
        assert_eq!(
            out.evicted.len(),
            2,
            "two 100 KiB entries cover a 150 KiB shortfall: {out:?}"
        );
        assert!(out.free_after.unwrap() >= floor);
        // A disk that stays full whatever is evicted is refused, by name.
        let err = enforce(&cache, u64::MAX, floor, &|| Some(1), now, GUARD).unwrap_err();
        assert!(err.0.contains("disk nearly full"), "{}", err.0);
        assert!(err.0.contains("ci.min_free_disk_bytes"), "{}", err.0);
        let _ = std::fs::remove_dir_all(&cache);
    }

    /// The guarantee over time, with the arithmetic of ten runs that each add
    /// fresh compile-store entries: whatever the history, the persistent total
    /// stays under the budget after every run, what survives is the most
    /// recently used, and the entries of the run in progress are never taken.
    #[test]
    fn ten_consecutive_runs_that_each_add_entries_never_leave_the_cache_over_budget() {
        let cache = root("soak");
        let hour = 3600u64;
        let start = std::time::SystemTime::now();
        let start_secs = start
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Each run stores four ~100 KiB entries; the budget holds about ten of them.
        let budget = 10 * 104 * 1024;
        let mut last_total = 0;
        let mut newest_run_keys: Vec<String> = Vec::new();
        let mut first_run_keys: Vec<String> = Vec::new();
        for run in 0..10u64 {
            let now = start_secs + run * hour;
            let t = start + std::time::Duration::from_secs(run * hour);
            newest_run_keys.clear();
            for n in 0..4 {
                let key = format!("{:02x}{run:02}{n:02}", (run * 7 + n) % 200 + 16);
                // Used at the start of this run: inside the guard window.
                entry(&cache, &key, 100, 60, t);
                newest_run_keys.push(key);
            }
            if run == 0 {
                first_run_keys = newest_run_keys.clone();
            }
            let out = enforce(&cache, budget, 0, &|| None, now, GUARD).unwrap();
            assert!(
                out.used_after <= budget,
                "run {run}: {} over {}",
                out.used_after,
                budget
            );
            last_total = out.used_after;
            let survivors = candidates(&cache, now, GUARD);
            for key in &newest_run_keys {
                assert!(
                    survivors.iter().any(|c| c.path.ends_with(key)),
                    "run {run} lost its own entry {key}"
                );
            }
        }
        // Forty entries went in; only what fits remains, and it is the newest.
        let survivors = candidates(&cache, start_secs + 9 * hour, GUARD);
        assert!(
            survivors.len() < 40 && survivors.len() >= 8,
            "{}",
            survivors.len()
        );
        assert!(last_total <= budget);
        let present = |key: &str| survivors.iter().any(|c| c.path.ends_with(key));
        for key in &first_run_keys {
            assert!(
                !present(key),
                "the first run's entry {key} should have been evicted"
            );
        }
        for key in &newest_run_keys {
            assert!(present(key), "the last run's entry {key} must remain");
        }
        let _ = std::fs::remove_dir_all(&cache);
    }

    /// A marked per-checkout partition for `checkout`, last used `idle` ago.
    fn partition(
        cache: &Path,
        key: &str,
        checkout: &Path,
        kb: usize,
        idle: u64,
        now: std::time::SystemTime,
    ) -> PathBuf {
        let dir = cache.join("proj/trust/ci/target").join(key);
        std::fs::create_dir_all(dir.join("p0")).unwrap();
        std::fs::write(dir.join("p0/blob"), vec![1u8; kb * 1024]).unwrap();
        let marker = dir.join(crate::cache::CHECKOUT_MARKER);
        std::fs::write(&marker, format!("{}\n", checkout.display())).unwrap();
        set_mtime(&marker, idle, now);
        dir
    }

    #[test]
    fn dead_checkout_partitions_go_without_a_budget_to_exceed_and_live_ones_stay() {
        let (now, st) = now_pair();
        let cache = root("dead-reclaim");
        let alive = cache.join("alive-checkout");
        std::fs::create_dir_all(&alive).unwrap();
        let gone = cache.join("gone-checkout");
        let dead_old = partition(&cache, "per-a", &gone, 64, 4 * GUARD, st);
        let live = partition(&cache, "per-b", &alive, 64, 4 * GUARD, st);
        let (freed, failed) = reclaim_dead(&cache, now, GUARD, None, &|_| false);
        assert!(failed.is_empty());
        assert_eq!(freed.len(), 1, "{freed:?}");
        assert_eq!(freed[0].path, dead_old);
        assert!(freed[0].bytes >= 64 * 1024);
        assert!(!dead_old.exists(), "the dead partition must be gone");
        assert!(
            live.exists(),
            "a partition whose checkout exists is untouched"
        );
    }

    #[test]
    fn a_partition_used_within_the_guard_is_left_unless_its_checkout_was_just_released() {
        let (now, st) = now_pair();
        let cache = root("released");
        let gone = cache.join("just-merged");
        let other_gone = cache.join("other-gone");
        let recent_other = partition(&cache, "per-o", &other_gone, 8, 5, st);
        let recent_mine = partition(&cache, "per-m", &gone, 8, 5, st);
        let (freed, _) = reclaim_dead(&cache, now, GUARD, Some(&gone), &|_| false);
        assert_eq!(freed.len(), 1, "{freed:?}");
        assert!(
            !recent_mine.exists(),
            "the released checkout's partition goes at once"
        );
        assert!(
            recent_other.exists(),
            "another recent one may belong to a live run"
        );
    }

    #[test]
    fn a_partition_without_a_marker_is_never_reclaimed_and_is_listed_as_unknown() {
        let (now, _) = now_pair();
        let cache = root("unmarked");
        let old = cache.join("proj/trust/ci/target/per-checkout-0123456789abcdef");
        std::fs::create_dir_all(old.join("p0")).unwrap();
        std::fs::write(old.join("p0/blob"), vec![1u8; 32 * 1024]).unwrap();
        let shared = cache.join("proj/trust/ci/cargo-registry/_");
        std::fs::create_dir_all(shared.join("p0")).unwrap();
        let (freed, failed) = reclaim_dead(&cache, now, 0, None, &|_| false);
        assert!(freed.is_empty() && failed.is_empty());
        assert!(old.exists() && shared.exists());
        let unknown = crate::cache::unmarked_partitions(&cache);
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert_eq!(unknown[0].path, old);
        assert!(unknown[0].bytes >= 32 * 1024);
    }

    #[test]
    fn make_room_reclaims_dead_checkouts_even_under_budget_and_reports_them() {
        let (now, st) = now_pair();
        let cache = root("make-room-dead");
        let gone = cache.join("gone");
        let dead = partition(&cache, "per-x", &gone, 64, 4 * GUARD, st);
        let out = make_room(
            &cache,
            u64::MAX,
            0,
            &|| None,
            now,
            GUARD,
            &|_| false,
            Default::default(),
        )
        .unwrap();
        assert!(!dead.exists());
        assert_eq!(out.evicted.len(), 1);
        assert_eq!(out.evicted[0].kind, Kind::CheckoutPartition);
        assert!(out
            .lines()
            .iter()
            .any(|l| l.contains("per-checkout partition")));
    }

    #[test]
    fn a_disk_below_the_floor_after_the_reclaim_is_refused_naming_the_floor_and_what_went() {
        let (now, st) = now_pair();
        let cache = root("make-room-floor");
        let gone = cache.join("gone");
        let dead = partition(&cache, "per-y", &gone, 64, 4 * GUARD, st);
        // The disk never gets above the floor, whatever is removed.
        let (why, out) = make_room(
            &cache,
            u64::MAX,
            1 << 40,
            &|| Some(1024),
            now,
            GUARD,
            &|_| false,
            Default::default(),
        )
        .unwrap_err();
        assert!(why.contains("ci.min_free_disk_bytes"), "{why}");
        assert!(!dead.exists(), "the reclaim ran before the refusal");
        assert_eq!(out.evicted.len(), 1, "{out:?}");
    }

    /// A file this process cannot remove, the way a root-owned file in a
    /// nested-container build is: its directory is made read-only, and the
    /// file immutable when this process may set that (root, as in CI), since
    /// root ignores the mode but not the attribute
    /// (`ci-skipped-tests-run-in-ci`). `None`, by name, where neither holds.
    fn unremovable(dir: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.join("p0/locked");
        std::fs::create_dir_all(&locked).unwrap();
        let file = locked.join("rootish");
        std::fs::write(&file, vec![1u8; 8 * 1024]).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            if let Err(e) = set_immutable(&file, true) {
                forge_test_skip::skipping!(
                    "root removes any file, and the immutable attribute could not be set: {e}"
                );
                return None;
            }
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        Some(locked)
    }

    /// Set or clear `FS_IMMUTABLE_FL`, which no one, root included, can
    /// unlink through. Setting it needs `CAP_LINUX_IMMUTABLE`.
    fn set_immutable(path: &Path, on: bool) -> std::io::Result<()> {
        use std::os::unix::io::AsRawFd;
        const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
        const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;
        const FS_IMMUTABLE_FL: libc::c_int = 0x10;
        let f = std::fs::File::open(path)?;
        let mut flags: libc::c_int = 0;
        if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_GETFLAGS as _, &mut flags) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        flags = if on {
            flags | FS_IMMUTABLE_FL
        } else {
            flags & !FS_IMMUTABLE_FL
        };
        if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_SETFLAGS as _, &flags) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlock(locked: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755));
        let _ = set_immutable(&locked.join("rootish"), false);
    }

    #[test]
    fn a_failed_removal_keeps_the_marker_so_the_partition_stays_listed() {
        let (now, st) = now_pair();
        let cache = root("marker-kept");
        let gone = cache.join("no-such-checkout");
        let dir = partition(&cache, "per-checkout-aaaa", &gone, 16, 3600, st);
        let Some(locked) = unremovable(&dir) else {
            return;
        };

        let (freed, failed) = reclaim_dead(&cache, now, 0, None, &|_| false);
        assert!(freed.is_empty(), "{freed:?}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].contains("rootish") && failed[0].contains("owner uid"),
            "{}",
            failed[0]
        );
        assert!(failed[0].contains("its marker is kept"), "{}", failed[0]);
        assert!(dir.join(crate::cache::CHECKOUT_MARKER).is_file());
        assert_eq!(checkout_partitions(&cache, now).len(), 1, "still listed");

        // Defeat run: the old removal takes the marker before it fails.
        let marker_first = cache.join("marker-first");
        let old = partition(&marker_first, "per-checkout-bbbb", &gone, 16, 3600, st);
        let locked_old = unremovable(&old).unwrap();
        assert!(std::fs::remove_dir_all(&old).is_err());
        assert!(
            !old.join(crate::cache::CHECKOUT_MARKER).exists(),
            "remove_dir_all strips it"
        );
        assert!(
            checkout_partitions(&marker_first, now).is_empty(),
            "and the partition vanishes"
        );

        unlock(&locked);
        unlock(&locked_old);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn an_idle_unmarked_partition_is_evicted_under_budget_pressure() {
        let (now, st) = now_pair();
        let cache = root("unmarked-evicted");
        let old = cache.join("proj/trust/ci/target/per-checkout-0123456789abcdef");
        std::fs::create_dir_all(old.join("p0")).unwrap();
        let blob = old.join("p0/blob");
        std::fs::write(&blob, vec![1u8; 64 * 1024]).unwrap();
        set_mtime(&blob, 3600, st);
        for dir in [old.join("p0"), old.clone()] {
            std::fs::File::open(&dir)
                .unwrap()
                .set_modified(st - std::time::Duration::from_secs(3600))
                .unwrap();
        }

        let outcome = enforce(&cache, 1, 0, &|| None, now, GUARD).expect("fits after eviction");
        assert!(!old.exists(), "{:?}", outcome.evicted);
        assert_eq!(outcome.evicted[0].kind, Kind::UnmarkedPartition);
        let _ = std::fs::remove_dir_all(&cache);
    }

    /// Defeat run for the above: one used within the guard is in use.
    #[test]
    fn a_recently_used_unmarked_partition_is_not_evicted() {
        let (now, _) = now_pair();
        let cache = root("unmarked-recent");
        let fresh = cache.join("proj/trust/ci/target/per-checkout-fedcba9876543210");
        std::fs::create_dir_all(fresh.join("p0")).unwrap();
        std::fs::write(fresh.join("p0/blob"), vec![1u8; 64 * 1024]).unwrap();
        assert!(enforce(&cache, 1, 0, &|| None, now, GUARD).is_err());
        assert!(fresh.exists());
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn the_budget_refusal_names_what_it_could_not_remove() {
        let (now, st) = now_pair();
        let cache = root("refusal-names");
        let live = cache.join("still-here");
        std::fs::create_dir_all(&live).unwrap();
        let dir = partition(&cache, "per-checkout-cccc", &live, 32, 3600, st);
        let Some(locked) = unremovable(&dir) else {
            return;
        };
        let (why, _) = enforce(&cache, 1, 0, &|| None, now, GUARD).unwrap_err();
        assert!(why.contains("could not be removed"), "{why}");
        assert!(
            why.contains("per-checkout-cccc") && why.contains("rootish"),
            "{why}"
        );
        assert!(!why.contains("everything left is in use"), "{why}");
        unlock(&locked);
        let _ = std::fs::remove_dir_all(&cache);
    }
}
