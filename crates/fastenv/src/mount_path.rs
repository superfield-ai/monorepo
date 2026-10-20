// mount_path.rs — `fastenv mount-path <fork-id>` and `fastenv unmount <fork-id>` implementation.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md (G-3, I-1)
//   - crates/fastenv/docs/prd.md section 0.1 (N-3)
//
// These commands once bind-mounted a fork's overlay view on the host for
// virtiofsd. fastenv never mounts or unmounts in the host mount namespace
// (N-3), so neither command makes a mount call now.
//
// mount-path pipeline
// -------------------
//  1. Validate fork_key exists in registry (NotFound → non-zero exit).
//  2. If merged_path is already a host mount (pre-redesign), print it.
//  3. An overlay-userns fork has no host view: its overlay exists only inside
//     fastenv-ns's mount namespace. Refuse by name.
//  4. A directory fork's merged/ is the root itself: record and print it.
//
// unmount pipeline
// ----------------
//  1. Validate fork_key exists in registry (NotFound → non-zero exit).
//  2. If merged_path is absent or not currently mounted, exit non-zero.
//  3. A host mount is refused by name: only an operator can unmount it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::fork::ForkStrategy;
use crate::registry::{Registry, RegistryError};

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Domain errors for the mount-path / unmount commands.
#[derive(Debug, thiserror::Error)]
pub enum MountPathError {
    /// The named fork does not exist in the registry.
    #[error("fork not found: {0}")]
    NotFound(String),
    /// unmount called on a fork that has no active merged mount.
    #[error("fork '{0}' has no active merged mount")]
    NotMounted(String),
    /// An overlay fork has no merged view on the host.
    #[error(
        "fork '{0}' is an overlay-userns fork: its merged view exists only inside \
         fastenv-ns's mount namespace while a job runs, and fastenv never mounts in \
         the host mount namespace (prd.md N-3). Use `fastenv diff` or \
         `fastenv export-patch` to read its changes"
    )]
    NoHostView(String),
    /// unmount called on a fork whose merged path is a host mount.
    #[error(
        "fork '{0}' has a host mount at '{1}', made by a fastenv before the redesign. \
         fastenv never unmounts in the host mount namespace (prd.md N-3): an operator \
         must unmount it"
    )]
    HostMount(String, PathBuf),
}

// ---------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct MountPathOutput<'a> {
    fork_id: &'a str,
    mount_path: String,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Execute the `mount-path` pipeline.
///
/// * `fork_key` — identifier of the fork.
/// * `root`     — fastenv data root.
///
/// Prints JSON containing `fork_id` and `mount_path` on success. Refuses an
/// overlay-userns fork, which has no host view. Makes no mount call.
#[deprecated(note = "Use boundary::GuestRuntime::mount_path instead.")]
pub fn mount_path(fork_key: &str, root: &Path) -> Result<()> {
    let registry = Registry::open(root)?;

    // ── 1. Validate fork exists ──────────────────────────────────────────────
    let entry = registry.get_fork(fork_key).map_err(|e| match e {
        RegistryError::NotFound(_) => {
            anyhow::anyhow!("{}", MountPathError::NotFound(fork_key.to_owned()))
        }
        other => anyhow::anyhow!("{}", other),
    })?;

    // ── 2. A pre-redesign host mount is reported as it is ────────────────────
    if let Some(ref existing) = entry.merged_path {
        if is_mounted(existing)? {
            print_path(fork_key, existing)?;
            return Ok(());
        }
    }

    // ── 3. An overlay fork has no host view ──────────────────────────────────
    if ForkStrategy::of(&entry) == ForkStrategy::OverlayUserns {
        bail!("{}", MountPathError::NoHostView(fork_key.to_owned()));
    }

    // ── 4. A directory fork's merged/ is its root ────────────────────────────
    let merged_path = entry
        .merged_path
        .clone()
        .unwrap_or_else(|| root.join("forks").join(fork_key).join("merged"));
    if !merged_path.is_dir() {
        bail!(
            "fork '{}' has no root directory at '{}'",
            fork_key,
            merged_path.display()
        );
    }
    if entry.merged_path.as_ref() != Some(&merged_path) {
        let mut updated_entry = entry;
        updated_entry.merged_path = Some(merged_path.clone());
        registry.insert_fork(fork_key, updated_entry)?;
    }
    print_path(fork_key, &merged_path)
}

fn print_path(fork_key: &str, path: &Path) -> Result<()> {
    let out = MountPathOutput {
        fork_id: fork_key,
        mount_path: path.display().to_string(),
    };
    println!("{}", serde_json::to_string(&out)?);
    tracing::info!(
        command = "mount-path",
        fork_id = fork_key,
        mount_path = %path.display(),
        "fork root path"
    );
    Ok(())
}

/// Execute the `unmount` pipeline.
///
/// * `fork_key` — identifier of the fork to unmount.
/// * `root`     — fastenv data root.
///
/// Exits non-zero if the fork has no active merged mount, and refuses one
/// that has: fastenv never unmounts in the host mount namespace.
#[deprecated(note = "Use boundary::GuestRuntime::unmount_fork instead.")]
pub fn unmount_fork(fork_key: &str, root: &Path) -> Result<()> {
    let registry = Registry::open(root)?;

    // ── 1. Validate fork exists ──────────────────────────────────────────────
    let entry = registry.get_fork(fork_key).map_err(|e| match e {
        RegistryError::NotFound(_) => {
            anyhow::anyhow!("{}", MountPathError::NotFound(fork_key.to_owned()))
        }
        other => anyhow::anyhow!("{}", other),
    })?;

    // ── 2–3. Nothing mounted, or a host mount fastenv will not touch ─────────
    match &entry.merged_path {
        Some(p) if is_mounted(p)? => {
            bail!(
                "{}",
                MountPathError::HostMount(fork_key.to_owned(), p.clone())
            )
        }
        Some(_) | None => bail!("{}", MountPathError::NotMounted(fork_key.to_owned())),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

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
#[allow(deprecated)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    use crate::registry::{BaseEntry, ForkEntry, QuotaMode, Registry};

    fn make_fork_entry(
        base_key: &str,
        upper: PathBuf,
        work: PathBuf,
        merged: Option<PathBuf>,
    ) -> ForkEntry {
        ForkEntry {
            base_key: base_key.to_owned(),
            upper_path: upper,
            work_path: work,
            merged_path: merged,
            quota_bytes: None,
            quota_mode: QuotaMode::Soft,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            labels: HashMap::new(),
        }
    }

    // -----------------------------------------------------------------------
    // mount-path: NotFound on unknown fork-id
    // -----------------------------------------------------------------------

    /// mount-path on an unknown fork-id returns an error containing "not found".
    #[test]
    fn mount_path_unknown_fork_returns_not_found() {
        let root = TempDir::new().unwrap();
        let err =
            mount_path("ghost-fork", root.path()).expect_err("expected an error for unknown fork");
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("ghost-fork"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // unmount: NotFound on unknown fork-id
    // -----------------------------------------------------------------------

    /// unmount on an unknown fork-id returns an error containing "not found".
    #[test]
    fn unmount_unknown_fork_returns_not_found() {
        let root = TempDir::new().unwrap();
        let err = unmount_fork("ghost-fork", root.path())
            .expect_err("expected an error for unknown fork");
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("ghost-fork"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // unmount: NotMounted when merged_path is None
    // -----------------------------------------------------------------------

    /// unmount on a fork with no merged_path returns NotMounted error.
    #[test]
    fn unmount_fork_without_merged_path_returns_not_mounted() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        let fork_dir = root.path().join("forks").join("agent-1");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();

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
                make_fork_entry("mybase", upper.clone(), work.clone(), None),
            )
            .unwrap();

        let err = unmount_fork("agent-1", root.path())
            .expect_err("expected NotMounted error for fork without merged_path");
        let msg = err.to_string();
        assert!(
            msg.contains("no active merged mount") || msg.contains("agent-1"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // unmount: NotMounted when merged_path is set but directory is not mounted
    // -----------------------------------------------------------------------

    /// unmount on a fork with merged_path set but no actual mount returns NotMounted.
    #[test]
    fn unmount_fork_with_unmouted_merged_path_returns_not_mounted() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        let fork_dir = root.path().join("forks").join("agent-2");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        let merged = fork_dir.join("merged");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&merged).unwrap(); // directory exists but not mounted

        registry
            .insert_fork(
                "agent-2",
                make_fork_entry("mybase", upper, work, Some(merged.clone())),
            )
            .unwrap();

        let err = unmount_fork("agent-2", root.path())
            .expect_err("expected NotMounted error for unmounted merged dir");
        let msg = err.to_string();
        assert!(
            msg.contains("no active merged mount") || msg.contains("agent-2"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // Rootless: no host mount, refusals by name
    // -----------------------------------------------------------------------

    /// mount-path on an overlay-userns fork is refused by name, and mounts
    /// nothing.
    #[test]
    fn mount_path_refuses_an_overlay_fork() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let fork_dir = root.path().join("forks").join("ov");
        let merged = fork_dir.join("merged");
        fs::create_dir_all(&merged).unwrap();
        let mut entry = make_fork_entry(
            "b",
            fork_dir.join("upper"),
            fork_dir.join("work"),
            Some(merged),
        );
        entry.labels.insert(
            crate::fork::STRATEGY_LABEL.to_owned(),
            "overlay-userns".to_owned(),
        );
        registry.insert_fork("ov", entry).unwrap();

        let err = mount_path("ov", root.path()).unwrap_err().to_string();
        assert!(err.contains("overlay-userns fork"), "{err}");
        assert!(err.contains("N-3"), "{err}");
    }

    /// mount-path on a directory fork records its root, with no mount call.
    #[test]
    fn mount_path_records_a_directory_forks_root() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let fork_dir = root.path().join("forks").join("d");
        let merged = fork_dir.join("merged");
        fs::create_dir_all(&merged).unwrap();
        registry
            .insert_fork(
                "d",
                make_fork_entry("b", fork_dir.join("upper"), fork_dir.join("work"), None),
            )
            .unwrap();

        mount_path("d", root.path()).unwrap();
        let entry = registry.get_fork("d").unwrap();
        assert_eq!(entry.merged_path, Some(merged.clone()));
        assert!(!is_mounted(&merged).unwrap());
    }

    /// unmount of a fork whose merged path is a host mount is refused by
    /// name; fastenv never unmounts on the host.
    #[test]
    fn unmount_refuses_a_host_mount() {
        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();
        let fork_dir = root.path().join("forks").join("legacy");
        registry
            .insert_fork(
                "legacy",
                make_fork_entry(
                    "b",
                    fork_dir.join("upper"),
                    fork_dir.join("work"),
                    Some(PathBuf::from("/proc")),
                ),
            )
            .unwrap();
        let err = unmount_fork("legacy", root.path()).unwrap_err().to_string();
        assert!(err.contains("host mount"), "{err}");
        assert!(Path::new("/proc/self").exists());
        assert_eq!(
            registry.get_fork("legacy").unwrap().merged_path,
            Some(PathBuf::from("/proc"))
        );
    }
}
