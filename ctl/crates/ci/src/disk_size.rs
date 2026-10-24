//! Disk accounting for one CI run: the bytes a worktree or cache path holds.

use std::path::{Path, PathBuf};

/// Allocated bytes below `path`, without following symlinks. This is the
/// worktree half of disk-left-behind; cgroup accounting has no filesystem
/// counter, and the bind mount is the only persistent filesystem a confined
/// command can change.
pub(crate) fn allocated_size(path: &Path, excluded_paths: &[PathBuf]) -> Option<u64> {
    fn visit(path: &Path, excluded_paths: &[PathBuf], total: &mut u64) -> std::io::Result<()> {
        if excluded_paths.iter().any(|excluded| excluded == path) {
            return Ok(());
        }
        let metadata = std::fs::symlink_metadata(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            *total = total.saturating_add(metadata.blocks().saturating_mul(512));
        }
        #[cfg(not(unix))]
        {
            *total = total.saturating_add(metadata.len());
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                visit(&entry.path(), excluded_paths, total)?;
            }
        }
        Ok(())
    }

    let mut total = 0_u64;
    visit(path, excluded_paths, &mut total).ok()?;
    Some(total)
}
