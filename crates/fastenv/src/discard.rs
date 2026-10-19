// discard.rs — `fastenv discard <fork-id>` implementation.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md (G-3)
//   - crates/fastenv/docs/prd.md section 0.1 (N-3)
//
// A fork's overlay lives only inside fastenv-ns's mount namespace, which dies
// with the job, so discard has nothing to unmount. It never unmounts on the
// host (N-3).
//
// Pipeline
// --------
//  1. Validate fork_key exists in registry (NotFound → non-zero exit).
//  2. If merged_path is still a host mount (left by a pre-redesign fastenv),
//     refuse by name and remove nothing: only an operator can unmount it.
//  3. Make the overlay work dir traversable (the kernel creates work/work
//     mode 000), then remove_dir_all on upper/ and work/.
//  4. registry.remove_fork.
//  5. Structured JSON log line: fork_id, outcome=discarded.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::registry::{Registry, RegistryError};

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Domain errors for the discard command.
#[derive(Debug, thiserror::Error)]
pub enum DiscardError {
    /// The named fork does not exist in the registry.
    #[error("fork not found: {0}")]
    NotFound(String),
    /// The fork's merged path is a mount in the host mount namespace.
    #[error(
        "fork '{0}' still has a host mount at '{1}', made by a fastenv before the \
         redesign. fastenv never unmounts in the host mount namespace (prd.md N-3): \
         an operator must unmount it, then run discard again"
    )]
    HostMount(String, PathBuf),
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Execute the `discard` pipeline.
///
/// * `fork_key` — identifier of the fork to discard.
/// * `root`     — fastenv data root (e.g. `/var/lib/fastenv`).
///
/// On success the fork's upper/, work/ and merged/ directories are removed
/// and the registry entry is deleted. Exits non-zero on unknown fork-id via
/// anyhow error propagation. Makes no mount or umount call.
pub fn discard_fork(fork_key: &str, root: &Path) -> Result<()> {
    let registry = Registry::open(root)?;

    // ── 1. Validate fork exists ──────────────────────────────────────────────
    let entry = registry.get_fork(fork_key).map_err(|e| match e {
        RegistryError::NotFound(_) => {
            anyhow::anyhow!("{}", DiscardError::NotFound(fork_key.to_owned()))
        }
        other => anyhow::anyhow!("{}", other),
    })?;

    // ── 2. Refuse a host mount; never unmount it ─────────────────────────────
    if let Some(ref merged_path) = entry.merged_path {
        if is_mounted(merged_path)? {
            bail!(
                "{}",
                DiscardError::HostMount(fork_key.to_owned(), merged_path.clone())
            );
        }
    }

    // ── 3. Remove upper/ and work/ directories ───────────────────────────────
    let fork_dir = root.join("forks").join(fork_key);

    let upper_path = &entry.upper_path;
    if upper_path.exists() {
        fs::remove_dir_all(upper_path).with_context(|| {
            format!(
                "cannot remove upper dir '{}' for fork '{}'",
                upper_path.display(),
                fork_key
            )
        })?;
    }

    let work_path = &entry.work_path;
    if work_path.exists() {
        make_traversable(work_path).with_context(|| {
            format!(
                "cannot open work dir '{}' for fork '{}'",
                work_path.display(),
                fork_key
            )
        })?;
        fs::remove_dir_all(work_path).with_context(|| {
            format!(
                "cannot remove work dir '{}' for fork '{}'",
                work_path.display(),
                fork_key
            )
        })?;
    }

    // Remove the merged/ dir if it still exists (e.g. was not a mount point,
    // or after successful unmount the empty directory remains).
    if let Some(ref merged_path) = entry.merged_path {
        if merged_path.exists() {
            fs::remove_dir(merged_path).ok(); // best-effort; directory may be non-empty on error
        }
    }

    // Remove the fork directory itself if now empty.
    if fork_dir.exists() {
        fs::remove_dir(&fork_dir).ok(); // best-effort
    }

    // ── 4. Remove registry entry ─────────────────────────────────────────────
    registry.remove_fork(fork_key).map_err(|e| {
        anyhow::anyhow!(
            "failed to remove registry entry for fork '{}': {}",
            fork_key,
            e
        )
    })?;

    // ── 5. Structured JSON log ───────────────────────────────────────────────
    tracing::info!(
        command = "discard",
        fork_id = fork_key,
        outcome = "discarded",
        "fork discarded"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Give the owner rwx on every directory under `dir` (symlinks are not
/// followed). overlayfs creates `work/work` mode 000, which `remove_dir_all`
/// cannot list. The user owns it: the overlay was mounted under their own
/// uid, mapped one to one.
fn make_traversable(dir: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
    }
    for child in fs::read_dir(dir)? {
        make_traversable(&child?.path())?;
    }
    Ok(())
}

/// Return true if `path` appears as a mount target in `/proc/mounts`.
fn is_mounted(path: &Path) -> Result<bool> {
    let path_str = path
        .to_str()
        .with_context(|| format!("mount path is not valid UTF-8: {}", path.display()))?;
    let mounts = fs::read_to_string("/proc/mounts").context("cannot read /proc/mounts")?;
    Ok(mounts.lines().any(|line| {
        // Each line: device mountpoint fs options dump pass
        let mut fields = line.split_whitespace();
        let _device = fields.next();
        matches!(fields.next(), Some(mp) if mp == path_str)
    }))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    use crate::registry::{BaseEntry, ForkEntry, QuotaMode, Registry};

    fn make_fork_entry(
        base_key: &str,
        upper: std::path::PathBuf,
        work: std::path::PathBuf,
    ) -> ForkEntry {
        ForkEntry {
            base_key: base_key.to_owned(),
            upper_path: upper,
            work_path: work,
            merged_path: None,
            quota_bytes: None,
            quota_mode: QuotaMode::Soft,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            labels: HashMap::new(),
        }
    }

    // -----------------------------------------------------------------------
    // NotFound on unknown fork-id
    // -----------------------------------------------------------------------

    /// Discarding an unknown fork-id returns an error containing "not found".
    #[test]
    fn discard_unknown_fork_returns_not_found() {
        let root = TempDir::new().unwrap();
        let err = discard_fork("ghost-fork", root.path())
            .expect_err("expected an error for unknown fork");
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("ghost-fork"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // Successful discard (no actual overlayfs mount — no CAP_SYS_ADMIN needed)
    // -----------------------------------------------------------------------

    /// Create a fork entry with real upper/ and work/ directories on disk,
    /// then discard it; assert dirs are gone and registry is empty.
    #[test]
    fn discard_removes_dirs_and_registry_entry() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        // Create on-disk dirs to simulate a real fork.
        let fork_dir = root.path().join("forks").join("agent-1");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();

        // Register base and fork.
        registry
            .insert_base(
                "mybase",
                BaseEntry {
                    lower_path: root.path().join("bases/mybase/lower"),
                    meta_path: root.path().join("bases/mybase/meta.json"),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    cache_lower_paths: vec![],
                },
            )
            .unwrap();
        registry
            .insert_fork(
                "agent-1",
                make_fork_entry("mybase", upper.clone(), work.clone()),
            )
            .unwrap();

        // Discard.
        discard_fork("agent-1", root.path()).unwrap();

        // Assert directories are gone.
        assert!(!upper.exists(), "upper/ should be removed after discard");
        assert!(!work.exists(), "work/ should be removed after discard");

        // Assert registry entry is gone.
        let forks = registry.list_forks().unwrap();
        assert!(
            !forks.contains_key("agent-1"),
            "registry should not contain agent-1 after discard"
        );
    }

    // -----------------------------------------------------------------------
    // Base is untouched after fork discard
    // -----------------------------------------------------------------------

    /// After discarding a fork, the base's lower/ directory is not removed.
    #[test]
    fn discard_does_not_remove_base() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        let lower = root.path().join("bases/mybase/lower");
        fs::create_dir_all(&lower).unwrap();
        // Create a sentinel file inside lower/ to verify it is preserved.
        fs::write(lower.join("sentinel.txt"), b"keep me").unwrap();

        registry
            .insert_base(
                "mybase",
                BaseEntry {
                    lower_path: lower.clone(),
                    meta_path: root.path().join("bases/mybase/meta.json"),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    cache_lower_paths: vec![],
                },
            )
            .unwrap();

        let fork_dir = root.path().join("forks").join("agent-2");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();
        registry
            .insert_fork("agent-2", make_fork_entry("mybase", upper, work))
            .unwrap();

        discard_fork("agent-2", root.path()).unwrap();

        assert!(lower.exists(), "base lower/ must survive fork discard");
        assert!(
            lower.join("sentinel.txt").exists(),
            "sentinel file in base lower/ must survive fork discard"
        );
    }

    // -----------------------------------------------------------------------
    // list_forks returns empty after discarding the only fork
    // -----------------------------------------------------------------------

    #[test]
    fn list_forks_empty_after_discard() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        let fork_dir = root.path().join("forks").join("only-fork");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();

        registry
            .insert_fork("only-fork", make_fork_entry("some-base", upper, work))
            .unwrap();

        discard_fork("only-fork", root.path()).unwrap();

        let forks = registry.list_forks().unwrap();
        assert!(
            forks.is_empty(),
            "list_forks must return empty after discarding the only fork"
        );
    }

    // -----------------------------------------------------------------------
    // Rootless discard: overlay work dir, host mount refusal
    // -----------------------------------------------------------------------

    /// overlayfs leaves `work/work` mode 000 after an in-namespace mount.
    /// discard still removes it, as the invoking user.
    #[test]
    fn discard_removes_a_mode_000_overlay_work_dir() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let fork_dir = root.path().join("forks").join("ov");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        let index = work.join("index").join("deep");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&index).unwrap();
        fs::create_dir_all(work.join("work")).unwrap();
        fs::write(index.join("f"), b"x").unwrap();
        for d in [work.join("work"), work.join("index")] {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
        }
        registry
            .insert_fork("ov", make_fork_entry("b", upper.clone(), work.clone()))
            .unwrap();

        discard_fork("ov", root.path()).unwrap();

        assert!(!work.exists(), "work/ must be removed");
        assert!(!fork_dir.exists(), "the fork dir must be removed");
        assert!(registry.get_fork("ov").is_err());
    }

    /// A fork whose merged path is a host mount is refused by name, and
    /// discard removes nothing and unmounts nothing.
    #[test]
    fn discard_refuses_a_fork_whose_merged_path_is_a_host_mount() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let fork_dir = root.path().join("forks").join("legacy");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();
        let mut entry = make_fork_entry("b", upper.clone(), work.clone());
        // /proc is a mount point in every test environment.
        entry.merged_path = Some(std::path::PathBuf::from("/proc"));
        registry.insert_fork("legacy", entry).unwrap();

        let err = discard_fork("legacy", root.path()).unwrap_err().to_string();
        assert!(err.contains("still has a host mount"), "{err}");
        assert!(err.contains("N-3"), "{err}");
        assert!(upper.exists() && work.exists(), "nothing is removed");
        assert!(registry.get_fork("legacy").is_ok(), "the entry stays");
        assert!(
            std::path::Path::new("/proc/self").exists(),
            "/proc stays mounted"
        );
    }
}
