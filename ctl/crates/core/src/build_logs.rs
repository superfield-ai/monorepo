//! `adopt-merged-keeps-build-logs`: the logs of a build output dir outlive it.
//!
//! [`keep`] moves a dir's logs to `<logs root>/<feature>/<dir name>/`, keeping
//! each file's relative path, and then holds the whole logs root under a size
//! cap by deleting the oldest files first (oldest modification time).
//!
//! What counts as a log, looked for in the build dir and in its `target/`:
//!
//! - a file directly there with one of [`LOG_EXTENSIONS`] (hidden files are
//!   cargo's own state and are left);
//! - every file under a directory there named in [`LOG_DIRS`].
//!
//! Nothing else is read: build artefacts, compile stores and the databases a
//! test run leaves behind are deleted with the dir. Symlinks are never
//! followed, moved or deleted here. A symlink at the logs root or below it, on
//! a path a log would be moved to, is an error: the file would land where the
//! cap does not count it.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The size cap of the logs root, over all features together.
pub const LOG_CAP_BYTES: u64 = 512 * 1024 * 1024;

/// Extensions of a loose log or test report file.
pub const LOG_EXTENSIONS: &[&str] = &["log", "out", "txt", "md", "json", "jsonl", "tsv", "xml"];

/// Directories whose every file is a log or a test report: a hand run's
/// `logs/`, the CCSD evidence records, and nextest's reports.
pub const LOG_DIRS: &[&str] = &["logs", "ccsd-evidence", "nextest"];

/// What one [`keep`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kept {
    /// Where this feature's logs are: `<logs root>/<feature>`.
    pub dir: PathBuf,
    /// Files and bytes moved out of the build dir.
    pub files: u64,
    pub bytes: u64,
    /// Files of the build dir larger than the cap: they can never fit, so they
    /// are not moved.
    pub too_large: Vec<PathBuf>,
    /// Files deleted from the logs root to get under the cap, oldest first.
    pub dropped: Vec<PathBuf>,
}

/// The log directory of `feature` under `logs_root`. The id must be one plain
/// path component.
pub fn feature_dir(logs_root: &Path, feature: &str) -> Result<PathBuf, String> {
    if feature.is_empty() || feature == "." || feature == ".." || feature.contains(['/', '\0']) {
        return Err(format!("{feature:?} is not usable as a directory name"));
    }
    if !logs_root.is_absolute() {
        return Err(format!("{} is not an absolute path", logs_root.display()));
    }
    Ok(logs_root.join(feature))
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Every regular file under `dir`, with its metadata. A directory that cannot
/// be listed is an error: its files would be lost unseen.
fn files_under(dir: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for (path, meta) in entries(&d)? {
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                out.push((path, meta));
            }
        }
    }
    Ok(out)
}

/// The entries of `dir`, never following a symlink.
fn entries(dir: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>, String> {
    let fail = |e: std::io::Error| format!("cannot list {}: {e}", dir.display());
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(fail)? {
        let path = entry.map_err(fail)?.path();
        let meta = std::fs::symlink_metadata(&path).map_err(fail)?;
        out.push((path, meta));
    }
    Ok(out)
}

/// The logs of `build_dir`, sorted by path.
fn logs_of(build_dir: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>, String> {
    let mut out = Vec::new();
    for base in [build_dir.to_path_buf(), build_dir.join("target")] {
        if !is_real_dir(&base) {
            continue;
        }
        for (path, meta) in entries(&base)? {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if meta.is_dir() && LOG_DIRS.contains(&name.as_str()) {
                out.extend(files_under(&path)?);
            } else if meta.is_file()
                && !name.starts_with('.')
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| LOG_EXTENSIONS.contains(&e))
            {
                out.push((path, meta));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// `path`, or `path.<n>` for the first `n` that names nothing yet.
fn unused(path: PathBuf) -> PathBuf {
    let mut candidate = path.clone();
    let mut n = 0u32;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        n += 1;
        let mut name = path.clone().into_os_string();
        name.push(format!(".{n}"));
        candidate = PathBuf::from(name);
    }
    candidate
}

/// Copy `from` to the new file `to`, keeping the modification time. For a logs
/// root on another file system than the build dir, where a rename cannot work.
fn copy_keeping_time(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let modified = source.metadata()?.modified()?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let copied = std::io::copy(&mut source, &mut target)
        .and_then(|_| target.set_modified(modified))
        .and_then(|()| target.sync_all());
    if copied.is_err() {
        let _ = std::fs::remove_file(to);
    }
    copied
}

/// Move the logs of `build_dir` (a canonical path the caller has checked) to
/// `feature`'s log directory, then bring `logs_root` under `cap` bytes. On an
/// error the caller must keep the build dir: some logs are still only there.
pub fn keep(build_dir: &Path, logs_root: &Path, feature: &str, cap: u64) -> Result<Kept, String> {
    let dir = feature_dir(logs_root, feature)?;
    let mut kept = Kept {
        dir: dir.clone(),
        ..Kept::default()
    };
    if std::fs::symlink_metadata(logs_root).is_ok_and(|m| m.is_symlink()) {
        return Err(format!("{} is a symlink", logs_root.display()));
    }
    let logs = logs_of(build_dir)?;
    if !logs.is_empty() {
        let name = build_dir
            .file_name()
            .ok_or_else(|| format!("{} has no name", build_dir.display()))?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let root = real_path(logs_root)?;
        if real_path(&dir)?.starts_with(build_dir) {
            return Err(format!(
                "the log directory {} is inside the build dir",
                dir.display()
            ));
        }
        for (from, meta) in logs {
            if meta.len() > cap {
                kept.too_large.push(from);
                continue;
            }
            let relative = from.strip_prefix(build_dir).map_err(|e| e.to_string())?;
            let to = dir.join(name).join(relative);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
                let below = parent.strip_prefix(logs_root).map_err(|e| e.to_string())?;
                if real_path(parent)? != root.join(below) {
                    return Err(format!("{} goes through a symlink", parent.display()));
                }
            }
            let to = unused(to);
            if std::fs::rename(&from, &to).is_err() {
                copy_keeping_time(&from, &to)
                    .map_err(|e| format!("{} to {}: {e}", from.display(), to.display()))?;
            }
            kept.files += 1;
            kept.bytes += meta.len();
        }
    }
    if is_real_dir(logs_root) {
        kept.dropped = enforce_cap(logs_root, cap)?;
    }
    Ok(kept)
}

fn real_path(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Delete the oldest files under `logs_root` until what is left is at most
/// `cap` bytes, and remove the directories that empties. Returns what it
/// deleted, oldest first.
pub fn enforce_cap(logs_root: &Path, cap: u64) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<(SystemTime, PathBuf, u64)> = files_under(logs_root)?
        .into_iter()
        .map(|(path, meta)| {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path, meta.len())
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    let mut dropped = Vec::new();
    for (_, path, len) in files {
        if total <= cap {
            break;
        }
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        total -= len;
        // `remove_dir` refuses a directory that still holds something.
        let mut parent = path.parent();
        while let Some(p) = parent.filter(|p| *p != logs_root) {
            if std::fs::remove_dir(p).is_err() {
                break;
            }
            parent = p.parent();
        }
        dropped.push(path);
    }
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    include!("build_logs_tests.rs");
}
