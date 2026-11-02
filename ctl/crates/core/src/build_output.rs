//! `build-output-refcount-release` (RM-5): a build output dir is freed when
//! nothing references it, never by age.
//!
//! Every build output dir made for a feature is registered in a ledger file
//! under the worktrees root (`<root>/<repo>/build-outputs.jsonl`), one JSON
//! record per line: the feature id, the owner (a worktree path or a CI user),
//! and the creation time. [`release`] frees a registered dir only when its
//! feature is merged or abandoned (wontfix) in the plan and no process has a
//! file open under it. A dir with no record is never touched: it is reported
//! as unowned. A feature missing from the plan is not "merged", so it is kept.
//!
//! forge-core spawns no processes: the open-file check reads `/proc`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The ledger file name, inside `<worktrees root>/<repo>/`.
pub const LEDGER_FILE: &str = "build-outputs.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerRecord {
    pub feature: String,
    pub dir: PathBuf,
    /// A worktree path, or `ci-user:<name>`.
    pub owner: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
}

/// The plan's answer for a feature id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureState {
    /// Merged or abandoned: its outputs are no longer referenced by the plan.
    Finished,
    /// Still a live feature.
    Active,
    /// Not in the plan.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Freed,
    /// The feature is not merged or abandoned.
    KeptActive,
    /// The feature is not in the plan.
    KeptUnknownFeature,
    /// A process has a file open under the dir.
    KeptInUse,
    /// The dir has no ledger record. Never touched.
    Unowned,
    /// The record named a dir that no longer exists. The record is dropped.
    AlreadyGone,
    /// The path is not safe to free (relative, or holds `$HOME`).
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub dir: PathBuf,
    pub feature: Option<String>,
    pub outcome: Outcome,
}

/// Read the ledger. A missing file is an empty ledger. A malformed line is an error.
pub fn read_ledger(path: &Path) -> Result<Vec<OwnerRecord>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read the ledger {}: {e}", path.display())),
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).map_err(|e| format!("{} line {}: {e}", path.display(), i + 1))
        })
        .collect()
}

fn write_ledger(path: &Path, records: &[OwnerRecord]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut text = String::new();
    for r in records {
        text.push_str(&serde_json::to_string(r).map_err(|e| e.to_string())?);
        text.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Register a dir for a feature. Registering the same dir again replaces its record.
pub fn register(ledger: &Path, record: OwnerRecord) -> Result<(), String> {
    if !record.dir.is_absolute() {
        return Err(format!("{} is not an absolute path", record.dir.display()));
    }
    let mut records = read_ledger(ledger)?;
    records.retain(|r| r.dir != record.dir);
    records.push(record);
    write_ledger(ledger, &records)
}

/// Whether any process has a file, cwd or root open under `dir`, read from `/proc`.
pub fn dir_in_use(dir: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        // Cannot see processes: assume in use, never free blind.
        return true;
    };
    for p in procs.flatten() {
        let name = p.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let base = p.path();
        for link in ["cwd", "root", "exe"] {
            if let Ok(t) = std::fs::read_link(base.join(link)) {
                if t.starts_with(dir) {
                    return true;
                }
            }
        }
        if let Ok(fds) = std::fs::read_dir(base.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(t) = std::fs::read_link(fd.path()) {
                    if t.starts_with(dir) {
                        return true;
                    }
                }
            }
        }
        if let Ok(maps) = std::fs::read_to_string(base.join("maps")) {
            let needle = dir.to_string_lossy();
            if maps.lines().any(|l| {
                l.split_once('/')
                    .is_some_and(|(_, rest)| format!("/{rest}").starts_with(needle.as_ref()))
            }) {
                return true;
            }
        }
    }
    false
}

fn unsafe_path(dir: &Path, home: Option<&Path>) -> Option<String> {
    if !dir.is_absolute() || dir.parent().is_none() {
        return Some(format!("{} is not a safe absolute path", dir.display()));
    }
    if let Some(h) = home {
        if h.starts_with(dir) {
            return Some(format!("{} holds the home directory", dir.display()));
        }
    }
    None
}

/// Release the outputs of `feature` (or of every feature, when `None`), and
/// report each of `also_check` that has no record as unowned.
///
/// `state` answers the plan's view of a feature. `in_use` answers whether a
/// process has a file open under a dir ([`dir_in_use`] in production).
/// `dry_run` reports what would be freed and changes nothing.
pub fn release(
    ledger: &Path,
    feature: Option<&str>,
    also_check: &[PathBuf],
    state: &dyn Fn(&str) -> FeatureState,
    in_use: &dyn Fn(&Path) -> bool,
    dry_run: bool,
) -> Result<Vec<Line>, String> {
    let records = read_ledger(ledger)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut lines = Vec::new();
    let mut keep = Vec::new();
    let mut known: BTreeSet<PathBuf> = BTreeSet::new();
    for r in records {
        known.insert(r.dir.clone());
        if feature.is_some_and(|f| f != r.feature) {
            keep.push(r);
            continue;
        }
        let mut line = |outcome| {
            lines.push(Line {
                dir: r.dir.clone(),
                feature: Some(r.feature.clone()),
                outcome,
            })
        };
        if let Some(why) = unsafe_path(&r.dir, home.as_deref()) {
            line(Outcome::Refused(why));
            keep.push(r.clone());
            continue;
        }
        match state(&r.feature) {
            FeatureState::Active => {
                line(Outcome::KeptActive);
                keep.push(r.clone());
                continue;
            }
            FeatureState::Unknown => {
                line(Outcome::KeptUnknownFeature);
                keep.push(r.clone());
                continue;
            }
            FeatureState::Finished => {}
        }
        if !r.dir.exists() {
            line(Outcome::AlreadyGone);
            if dry_run {
                keep.push(r.clone());
            }
            continue;
        }
        if in_use(&r.dir) {
            line(Outcome::KeptInUse);
            keep.push(r.clone());
            continue;
        }
        if dry_run {
            line(Outcome::Freed);
            keep.push(r.clone());
            continue;
        }
        match std::fs::remove_dir_all(&r.dir) {
            Ok(()) => line(Outcome::Freed),
            Err(e) => {
                line(Outcome::Refused(format!("remove failed: {e}")));
                keep.push(r.clone());
            }
        }
    }
    for d in also_check {
        if !known.contains(d) {
            lines.push(Line {
                dir: d.clone(),
                feature: None,
                outcome: Outcome::Unowned,
            });
        }
    }
    if !dry_run {
        write_ledger(ledger, &keep)?;
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    include!("build_output_tests.rs");
}
