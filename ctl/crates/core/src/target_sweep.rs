//! Sweeping inside cargo target directories (`ci-cache-target-sweep`).
//!
//! The budget in [`crate::cache_budget`] evicts whole entries. A persistent
//! cargo target is one entry of tens of gigabytes, so evicting it means a
//! cold build and leaving it means the budget frees nothing. Before a run is
//! refused over budget, [`sweep`] removes, cargo-sweep style, the build units
//! inside each target that are both:
//!
//! - unused for `idle_days` days (`ci.cache_sweep_idle_days`), and
//! - used by none of the last `keep_runs` runs that took that mount
//!   (`ci.cache_sweep_keep_runs`).
//!
//! A unit is the `<name>-<hash>` stem cargo files one compilation under:
//! `deps/lib<name>-<hash>.{rlib,rmeta,d,so}`, `deps/<name>-<hash>` (a test
//! binary), `.fingerprint/<name>-<hash>/`, `build/<name>-<hash>/` and
//! `incremental/<name>-<hash>/`. A unit goes whole or not at all.
//!
//! How "used by a run" is recorded: by file times, not a per-run list. A
//! unit's last use is the newest access or modification time of any file in
//! it (cargo reads the fingerprint and the rlib of every fresh unit it
//! links, which moves atime under `relatime` at least once a day; rebuilt
//! units move mtime). Every run that takes a persistent mount writes a run
//! stamp, `.forge-runs/<unix secs>-<pid>-<n>`, into the mount's directory
//! (see [`stamp_run`]); the last `keep_runs` stamps name when those runs
//! started, and a unit last used at or after the oldest of them was used by
//! one of them. A filesystem mounted `noatime` leaves only mtime, so a fresh
//! unit can look idle: keep `keep_runs` and `idle_days` generous there.
//!
//! Custody: a run that takes a persistent mount also writes a holder file,
//! `.forge-hold-<pid>-<n>`, holding its owner token
//! ([`crate::cache::current_owner_token`]); the caller removes it when the
//! run ends ([`crate::cache::EphemeralDirs`]). A target under a directory with
//! a live holder younger than [`HOLD_MAX_SECS`], or under a live per-run
//! directory ([`crate::cache::RUN_MARKER`]), is never swept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_IDLE_DAYS: u64 = 7;
pub const DEFAULT_KEEP_RUNS: usize = 3;
/// A holder older than this is a leak (no run lasts a day), not custody.
pub const HOLD_MAX_SECS: u64 = 24 * 3600;
/// Run stamps kept per mount directory.
const STAMPS_KEPT: usize = 32;

pub const RUNS_DIR: &str = ".forge-runs";
pub const HOLD_PREFIX: &str = ".forge-hold-";

/// The two knobs, as resolved from `ci.cache_sweep_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub idle_days: u64,
    pub keep_runs: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            idle_days: DEFAULT_IDLE_DAYS,
            keep_runs: DEFAULT_KEEP_RUNS,
        }
    }
}

/// One unit removed by a sweep.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Swept {
    /// The profile directory (`.../debug`) the unit was in.
    pub target: PathBuf,
    pub unit: String,
    pub bytes: u64,
    pub idle_secs: u64,
}

fn secs(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn file_use_and_bytes(meta: &std::fs::Metadata) -> (u64, u64) {
    let used = secs(meta.accessed()).max(secs(meta.modified()));
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    };
    #[cfg(not(unix))]
    let bytes = meta.len();
    (used, bytes)
}

/// Newest use and allocated bytes of a file or a whole directory.
fn use_and_bytes(p: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return (0, 0);
    };
    if !meta.is_dir() {
        return file_use_and_bytes(&meta);
    }
    let (mut used, mut bytes) = (0, 0);
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                let (u, b) = file_use_and_bytes(&m);
                used = used.max(u);
                bytes += b;
            }
        }
    }
    (used, bytes)
}

/// The unit a `deps/` file belongs to: `libfoo-0a1b.rlib` -> `foo-0a1b`.
/// `None` for anything that does not end in a `-<hex>` hash.
fn unit_of(file_name: &str) -> Option<String> {
    let stem = file_name.split('.').next()?;
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    let (_, hash) = stem.rsplit_once('-')?;
    (hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| stem.to_string())
}

/// Every cargo profile directory (one holding `.fingerprint/` and `deps/`)
/// under `root`, not descending into one.
pub fn profile_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.join(".fingerprint").is_dir() && dir.join("deps").is_dir() {
            out.push(dir);
            continue;
        }
        if depth < 12 {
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
    out.sort();
    out
}

/// Whether a live run holds `dir`: a holder file or a live per-run marker in
/// `dir` or any ancestor up to `root`.
pub fn held(root: &Path, dir: &Path, now: u64) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let name = e.file_name();
                if !name.to_string_lossy().starts_with(HOLD_PREFIX) {
                    continue;
                }
                let fresh = e
                    .metadata()
                    .map(|m| now.saturating_sub(secs(m.modified())) < HOLD_MAX_SECS)
                    .unwrap_or(false);
                let alive = std::fs::read_to_string(e.path())
                    .is_ok_and(|t| crate::cache::owner_token_alive(&t));
                if fresh && alive {
                    return true;
                }
            }
        }
        if crate::cache::run_marker_live(d) {
            return true;
        }
        if d == root {
            break;
        }
        cur = d.parent().filter(|p| p.starts_with(root));
    }
    false
}

/// Start times of the run stamps found in `dir` or its ancestors up to
/// `root` (the mount directory may sit a level or two above the profile).
fn run_starts(root: &Path, dir: &Path) -> Vec<u64> {
    let mut starts = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if let Ok(rd) = std::fs::read_dir(d.join(RUNS_DIR)) {
            for e in rd.flatten() {
                if let Some(s) = e
                    .file_name()
                    .to_str()
                    .and_then(|n| n.split('-').next())
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    starts.push(s);
                }
            }
        }
        if d == root {
            break;
        }
        cur = d.parent().filter(|p| p.starts_with(root));
    }
    starts.sort_unstable_by(|a, b| b.cmp(a));
    starts
}

/// Record that a run is taking the mount at `mount_dir`, started at `now`.
/// Keeps the newest [`STAMPS_KEPT`] stamps.
pub fn stamp_run(mount_dir: &Path, now: u64) -> std::io::Result<()> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = mount_dir.join(RUNS_DIR);
    std::fs::create_dir_all(&dir)?;
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::fs::write(dir.join(format!("{now}-{}-{n}", std::process::id())), "")?;
    let mut all: Vec<(u64, PathBuf)> = std::fs::read_dir(&dir)?
        .flatten()
        .filter_map(|e| {
            let s = e.file_name().to_str()?.split('-').next()?.parse().ok()?;
            Some((s, e.path()))
        })
        .collect();
    all.sort_by(|a, b| b.cmp(a));
    for (_, p) in all.into_iter().skip(STAMPS_KEPT) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// Write this process's holder file into `mount_dir`; the caller removes the
/// returned path when the run ends.
pub fn hold(mount_dir: &Path) -> std::io::Result<PathBuf> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = mount_dir.join(format!("{HOLD_PREFIX}{}-{n}", std::process::id()));
    std::fs::write(&p, crate::cache::current_owner_token())?;
    Ok(p)
}

/// Sweep one profile directory. The unit's newest use across every place it
/// lives decides; both rules must say stale.
pub fn sweep_profile(profile: &Path, root: &Path, now: u64, policy: Policy) -> Vec<Swept> {
    let idle_cutoff = now.saturating_sub(policy.idle_days * 86_400);
    let starts = run_starts(root, profile);
    // A unit last used at or after this was used by one of the last K runs.
    // With fewer than K stamps every recorded run counts; with none (or
    // `keep_runs: 0`) nothing is known, and the idle rule alone decides.
    let run_cutoff = if policy.keep_runs == 0 {
        u64::MAX
    } else if starts.len() >= policy.keep_runs {
        starts[policy.keep_runs - 1]
    } else {
        starts.last().copied().unwrap_or(u64::MAX)
    };
    let mut units: BTreeMap<String, (u64, Vec<PathBuf>)> = BTreeMap::new();
    let mut add = |unit: String, p: PathBuf| {
        let (used, _) = use_and_bytes(&p);
        let e = units.entry(unit).or_insert((0, Vec::new()));
        e.0 = e.0.max(used);
        e.1.push(p);
    };
    if let Ok(rd) = std::fs::read_dir(profile.join("deps")) {
        for e in rd.flatten() {
            if let Some(u) = e.file_name().to_str().and_then(unit_of) {
                add(u, e.path());
            }
        }
    }
    for sub in [".fingerprint", "build", "incremental"] {
        if let Ok(rd) = std::fs::read_dir(profile.join(sub)) {
            for e in rd.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if unit_of(name).is_some() {
                        add(name.to_string(), e.path());
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (unit, (used, paths)) in units {
        if used >= idle_cutoff || used >= run_cutoff {
            continue;
        }
        let mut bytes = 0;
        for p in &paths {
            let (_, b) = use_and_bytes(p);
            let gone = if p.is_dir() && !p.is_symlink() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            };
            if gone.is_ok() {
                bytes += b;
            }
        }
        if bytes > 0 {
            out.push(Swept {
                target: profile.to_path_buf(),
                unit,
                bytes,
                idle_secs: now.saturating_sub(used),
            });
        }
    }
    out
}

/// Sweep every cargo target under `cache_root` that no live run holds.
pub fn sweep(cache_root: &Path, now: u64, policy: Policy) -> Vec<Swept> {
    profile_dirs(cache_root)
        .into_iter()
        .filter(|p| !held(cache_root, p, now))
        .flat_map(|p| sweep_profile(&p, cache_root, now, policy))
        .collect()
}

#[cfg(test)]
#[path = "target_sweep_tests.rs"]
mod tests;
