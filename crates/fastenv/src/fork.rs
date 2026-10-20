// fork.rs — `fastenv fork --base <key> --name <fork-id>` implementation.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md (G-3, I-1)
//   - crates/fastenv/docs/prd.md section 0.1 (RL-1, RL-2, N-3)
//
// A fork is an overlay that nothing mounts on the host. fork only lays out
// the directories and records the layers. exec hands the layers to
// fastenv-ns, which mounts overlayfs at the fork root inside its own user and
// mount namespace and pivots into it (`ns::Overlay`). So fork needs no grant
// and no capability, and runs as the invoking user (N-3: fastenv never mounts
// in the host mount namespace).
//
// Pipeline
// --------
//  1. Validate base_key exists in registry (NotFound → non-zero exit).
//  2. Validate fork_key is not already registered (AlreadyExists → non-zero exit).
//  3. Check every lower layer is a directory whose path overlayfs mount data
//     can carry (no `,` `:` `\`).
//  4. mkdir forks/<fork-key>/{upper,work,merged}/. merged/ is the mount point
//     fastenv-ns uses inside its namespace; on the host it stays empty.
//  5. Quota mode, then registry.insert_fork with the strategy label.
//  6. Structured JSON log line: fork_id, base_key, strategy,
//     creation_latency_ms, quota_mode.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::ns::{overlay_path_ok, Overlay};
use crate::quota::{alloc_project_id, assign_project_quota, has_prjquota};
use crate::registry::{BaseEntry, ForkEntry, QuotaMode, Registry, RegistryError};

/// The fork label that records how the fork's root is built.
pub const STRATEGY_LABEL: &str = "fastenv.fork/strategy";

/// How a fork's root is built when a job runs in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkStrategy {
    /// overlayfs over the base's layers, mounted by fastenv-ns inside its
    /// user namespace. Every fork `fork_base` makes uses it.
    OverlayUserns,
    /// merged/ is a plain directory used as the root as is. A fork entry with
    /// no strategy label has it.
    Directory,
}

impl ForkStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            ForkStrategy::OverlayUserns => "overlay-userns",
            ForkStrategy::Directory => "directory",
        }
    }

    /// The strategy a fork entry records.
    pub fn of(entry: &ForkEntry) -> ForkStrategy {
        match entry.labels.get(STRATEGY_LABEL).map(String::as_str) {
            Some("overlay-userns") => ForkStrategy::OverlayUserns,
            _ => ForkStrategy::Directory,
        }
    }
}

/// The overlay layers of a fork: the base's lower dir, then its cache
/// layers, over the fork's upper and work dirs. `None` for a directory fork.
pub fn overlay_of(registry: &Registry, entry: &ForkEntry) -> Result<Option<Overlay>> {
    if ForkStrategy::of(entry) != ForkStrategy::OverlayUserns {
        return Ok(None);
    }
    let base = registry.get_base(&entry.base_key).map_err(|e| {
        anyhow::anyhow!(
            "cannot load base '{}' of an overlay fork: {}",
            entry.base_key,
            e
        )
    })?;
    Ok(Some(Overlay {
        lowers: lower_layers(&base),
        upper: entry.upper_path.clone(),
        work: entry.work_path.clone(),
    }))
}

fn lower_layers(base: &BaseEntry) -> Vec<PathBuf> {
    std::iter::once(&base.lower_path)
        .chain(&base.cache_lower_paths)
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Domain errors for the fork command.
#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    /// The named base snapshot does not exist in the registry.
    #[error("base not found: {0}")]
    NotFound(String),
    /// A fork with this key already exists in the registry.
    #[error("fork already exists: {0}")]
    AlreadyExists(String),
    /// A layer path cannot be carried in overlayfs mount data.
    #[error(
        "fork path '{0}' cannot be an overlay layer: it holds a ',', ':' or '\\', \
         or is not an absolute UTF-8 path"
    )]
    BadLayerPath(PathBuf),
    /// A lower layer of the base is missing on disk.
    #[error("base layer '{0}' is not a directory")]
    MissingLayer(PathBuf),
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Execute the `fork` pipeline.
///
/// * `base_key`    — key of an existing base snapshot in the registry.
/// * `fork_key`    — unique identifier for the new fork workspace.
/// * `root`        — fastenv data root (e.g. `$XDG_DATA_HOME/fastenv`).
/// * `quota_bytes` — optional quota limit in bytes; if `Some`, quota probing
///   and project ID assignment are attempted.
///
/// Quota mode selection:
///   - No `--quota` flag: `quota_mode=soft`, no ioctl called.
///   - `--quota` on prjquota filesystem: attempts hard quota via ioctl.
///   - `--quota` on non-prjquota filesystem: `quota_mode=soft`, warning logged.
///
/// Needs no capability and makes no mount: the overlay is mounted later, by
/// fastenv-ns inside its own namespaces.
pub fn fork_base(
    base_key: &str,
    fork_key: &str,
    root: &Path,
    quota_bytes: Option<u64>,
) -> Result<()> {
    let started_at = Instant::now();

    let registry = Registry::open(root)?;

    // ── 1. Validate base exists ──────────────────────────────────────────────
    let base_entry = registry.get_base(base_key).map_err(|e| match e {
        RegistryError::NotFound(_) => {
            anyhow::anyhow!("{}", ForkError::NotFound(base_key.to_owned()))
        }
        other => anyhow::anyhow!("{}", other),
    })?;

    // ── 2. Validate fork key is unique ───────────────────────────────────────
    match registry.get_fork(fork_key) {
        Ok(_) => bail!("{}", ForkError::AlreadyExists(fork_key.to_owned())),
        Err(RegistryError::NotFound(_)) => {} // expected — proceed
        Err(other) => return Err(anyhow::anyhow!("{}", other)),
    }

    // ── 3. Check the layers before anything is created ───────────────────────
    let fork_dir = root.join("forks").join(fork_key);
    let upper_path = fork_dir.join("upper");
    let work_path = fork_dir.join("work");
    let merged_path = fork_dir.join("merged");

    let lowers = lower_layers(&base_entry);
    for p in lowers.iter().chain([&upper_path, &work_path]) {
        if !overlay_path_ok(p) {
            bail!("{}", ForkError::BadLayerPath(p.clone()));
        }
    }
    if let Some(missing) = lowers.iter().find(|p| !p.is_dir()) {
        bail!("{}", ForkError::MissingLayer(missing.clone()));
    }

    // ── 4. Create upper/, work/ and merged/ ──────────────────────────────────
    fs::create_dir_all(&upper_path)
        .with_context(|| format!("cannot create upper dir: {}", upper_path.display()))?;
    fs::create_dir_all(&work_path)
        .with_context(|| format!("cannot create work dir: {}", work_path.display()))?;
    fs::create_dir_all(&merged_path)
        .with_context(|| format!("cannot create merged dir: {}", merged_path.display()))?;

    let strategy = ForkStrategy::OverlayUserns;
    let creation_latency_ms = started_at.elapsed().as_millis();

    // ── 5. Determine quota mode ──────────────────────────────────────────────
    // If --quota was not specified, skip all quota logic (soft, no ioctl).
    // If --quota was specified:
    //   - Probe /proc/mounts for prjquota on the fastenv root device.
    //   - If prjquota present: attempt FS_IOC_FSSETXATTR (hard quota).
    //   - If absent or ioctl fails: log warning, use soft mode.
    let quota_mode = if let Some(qb) = quota_bytes {
        if has_prjquota(root) {
            let project_id = alloc_project_id(fork_key);
            let mode = assign_project_quota(&upper_path, project_id, qb)?;
            if matches!(mode, QuotaMode::Soft) {
                tracing::warn!(
                    fork_id = fork_key,
                    quota_bytes = qb,
                    "FS_IOC_FSSETXATTR unavailable; using soft quota mode"
                );
            }
            mode
        } else {
            tracing::warn!(
                fork_id = fork_key,
                quota_bytes = qb,
                "prjquota not detected on fastenv root filesystem; using soft quota mode"
            );
            QuotaMode::Soft
        }
    } else {
        QuotaMode::Soft
    };

    let quota_mode_str = match quota_mode {
        QuotaMode::Hard => "hard",
        QuotaMode::Soft => "soft",
    };

    // ── 5b. Register fork ────────────────────────────────────────────────────
    let created_at = rfc3339_now();
    registry.insert_fork(
        fork_key,
        ForkEntry {
            base_key: base_key.to_owned(),
            upper_path: upper_path.clone(),
            work_path: work_path.clone(),
            merged_path: Some(merged_path),
            quota_bytes,
            quota_mode,
            created_at: created_at.clone(),
            labels: HashMap::from([(STRATEGY_LABEL.to_owned(), strategy.as_str().to_owned())]),
        },
    )?;

    // ── 6. Structured JSON log ───────────────────────────────────────────────
    tracing::info!(
        command = "fork",
        fork_id = fork_key,
        base_key = base_key,
        strategy = strategy.as_str(),
        creation_latency_ms = creation_latency_ms,
        quota_mode = quota_mode_str,
        quota_bytes = quota_bytes,
        cache_lower_count = base_entry.cache_lower_paths.len(),
        "fork created"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Return the current UTC time as an RFC 3339 string (second precision).
fn rfc3339_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // -----------------------------------------------------------------------
    // Unit-level registry validation tests (no mount — no CAP_SYS_ADMIN)
    // -----------------------------------------------------------------------

    /// Forking with an unknown base key returns NotFound and exits non-zero.
    #[test]
    fn fork_unknown_base_returns_not_found() {
        let root = TempDir::new().unwrap();
        let err = fork_base("nonexistent-base", "agent-1", root.path(), None)
            .expect_err("expected an error for unknown base");
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("nonexistent-base"),
            "unexpected error message: {msg}"
        );
    }

    /// Forking the same key twice returns AlreadyExists on the second call.
    /// This test injects a fork entry directly into the registry to avoid
    /// needing CAP_SYS_ADMIN for an actual overlayfs mount.
    #[test]
    fn fork_duplicate_key_returns_already_exists() {
        use crate::registry::{ForkEntry, QuotaMode};
        use std::collections::HashMap;

        let root = TempDir::new().unwrap();
        let registry = Registry::open(root.path()).unwrap();

        // Pre-insert the fork entry to simulate a previous successful fork.
        let fork_dir = root.path().join("forks").join("agent-1");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();
        registry
            .insert_fork(
                "agent-1",
                ForkEntry {
                    base_key: "mybase".to_owned(),
                    upper_path: upper,
                    work_path: work,
                    merged_path: None,
                    quota_bytes: None,
                    quota_mode: QuotaMode::Soft,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    labels: HashMap::new(),
                },
            )
            .unwrap();

        // Now try to fork with the same key — should fail with AlreadyExists.
        // We also need a base entry for the check to reach the duplicate guard.
        registry
            .insert_base(
                "mybase",
                crate::registry::BaseEntry {
                    lower_path: root.path().join("bases/mybase/lower"),
                    meta_path: root.path().join("bases/mybase/meta.json"),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    cache_lower_paths: vec![],
                },
            )
            .unwrap();

        let err = fork_base("mybase", "agent-1", root.path(), None)
            .expect_err("expected AlreadyExists error");
        let msg = err.to_string();
        assert!(
            msg.contains("already exists") || msg.contains("agent-1"),
            "unexpected error message: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // Registry: quota_bytes absent when --quota not specified
    // -----------------------------------------------------------------------

    /// A fork entry created without --quota must have quota_bytes=None in the
    /// registry (i.e. serialised JSON omits the field).
    #[test]
    fn registry_fork_entry_no_quota_omits_quota_bytes() {
        let dir = TempDir::new().unwrap();
        let registry = Registry::open(dir.path()).unwrap();

        let fork_dir = dir.path().join("forks").join("no-quota-fork");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();

        registry
            .insert_fork(
                "no-quota-fork",
                ForkEntry {
                    base_key: "base".to_owned(),
                    upper_path: upper,
                    work_path: work,
                    merged_path: None,
                    quota_bytes: None, // no --quota flag
                    quota_mode: QuotaMode::Soft,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    labels: HashMap::new(),
                },
            )
            .unwrap();

        let entry = registry.get_fork("no-quota-fork").unwrap();
        assert!(
            entry.quota_bytes.is_none(),
            "quota_bytes must be absent when --quota was not specified"
        );
    }

    // -----------------------------------------------------------------------
    // Registry: quota_bytes stored when --quota specified
    // -----------------------------------------------------------------------

    /// A fork entry created with --quota must have quota_bytes set and
    /// quota_mode recorded in the registry.
    #[test]
    fn registry_fork_entry_with_quota_stores_quota_bytes() {
        let dir = TempDir::new().unwrap();
        let registry = Registry::open(dir.path()).unwrap();

        let quota = 10 * 1024 * 1024u64; // 10 MiB

        let fork_dir = dir.path().join("forks").join("quota-fork");
        let upper = fork_dir.join("upper");
        let work = fork_dir.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();

        // On a non-prjquota filesystem the ioctl returns EOPNOTSUPP and we
        // fall back to soft mode — simulate that outcome here.
        registry
            .insert_fork(
                "quota-fork",
                ForkEntry {
                    base_key: "base".to_owned(),
                    upper_path: upper,
                    work_path: work,
                    merged_path: None,
                    quota_bytes: Some(quota),
                    quota_mode: QuotaMode::Soft,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    labels: HashMap::new(),
                },
            )
            .unwrap();

        let entry = registry.get_fork("quota-fork").unwrap();
        assert_eq!(
            entry.quota_bytes,
            Some(quota),
            "quota_bytes must match the value passed to --quota"
        );
        // On a non-prjquota host, mode must be soft.
        assert!(
            matches!(entry.quota_mode, QuotaMode::Soft),
            "quota_mode must be soft when prjquota is not available"
        );
    }

    // -----------------------------------------------------------------------
    // QuotaMode serialisation
    // -----------------------------------------------------------------------

    /// QuotaMode serialises as lowercase "soft" / "hard".
    #[test]
    fn quota_mode_serialises_lowercase() {
        let soft = serde_json::to_string(&QuotaMode::Soft).unwrap();
        assert_eq!(soft, "\"soft\"");

        let hard = serde_json::to_string(&QuotaMode::Hard).unwrap();
        assert_eq!(hard, "\"hard\"");
    }

    // -----------------------------------------------------------------------
    // Rootless fork: layout, strategy, no host mount
    // -----------------------------------------------------------------------

    /// A base with a lower dir and one cache layer, on disk and registered.
    fn base_with_cache(root: &Path) -> (PathBuf, PathBuf) {
        let lower = root.join("bases/mybase/lower");
        let npm = root.join("bases/mybase/cache/npm");
        fs::create_dir_all(&lower).unwrap();
        fs::create_dir_all(&npm).unwrap();
        Registry::open(root)
            .unwrap()
            .insert_base(
                "mybase",
                crate::registry::BaseEntry {
                    lower_path: lower.clone(),
                    meta_path: root.join("bases/mybase/meta.json"),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    cache_lower_paths: vec![npm.clone()],
                },
            )
            .unwrap();
        (lower, npm)
    }

    /// The mount points of this process's mount namespace.
    fn mount_points() -> Vec<String> {
        fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .filter_map(|l| l.split(' ').nth(4).map(str::to_owned))
            .collect()
    }

    /// The CapEff line of /proc/self/status, as a number.
    fn cap_eff() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let hex = status
            .lines()
            .find_map(|l| l.strip_prefix("CapEff:"))
            .unwrap()
            .trim();
        u64::from_str_radix(hex, 16).unwrap()
    }

    /// fork runs as the invoking non-root user with empty CapEff, records the
    /// overlay-userns strategy, lays out upper/work/merged, and adds no mount
    /// to the host mount namespace (N-3).
    #[test]
    fn fork_as_an_unprivileged_user_records_overlay_userns_and_mounts_nothing() {
        // SAFETY: getuid cannot fail.
        assert_ne!(
            unsafe { libc::getuid() },
            0,
            "run the tests as a user, never root"
        );
        assert_eq!(cap_eff(), 0, "the test process must hold no capability");

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (lower, npm) = base_with_cache(root);
        let before = mount_points();

        fork_base("mybase", "agent-1", root, None).unwrap();

        assert_eq!(mount_points(), before, "fork must not mount anything");
        let registry = Registry::open(root).unwrap();
        let entry = registry.get_fork("agent-1").unwrap();
        assert_eq!(ForkStrategy::of(&entry), ForkStrategy::OverlayUserns);
        assert_eq!(entry.labels[STRATEGY_LABEL], "overlay-userns");
        let merged = entry.merged_path.clone().unwrap();
        for d in [&entry.upper_path, &entry.work_path, &merged] {
            assert!(d.is_dir(), "{} must exist", d.display());
        }
        assert!(
            fs::read_dir(&merged).unwrap().next().is_none(),
            "merged/ stays an empty mount point on the host"
        );

        let overlay = overlay_of(&registry, &entry).unwrap().unwrap();
        assert_eq!(overlay.lowers, vec![lower, npm]);
        assert_eq!(overlay.upper, entry.upper_path);
        assert_eq!(overlay.work, entry.work_path);
    }

    /// A fork entry with no strategy label is a directory fork: no overlay.
    #[test]
    fn an_unlabelled_fork_is_a_directory_fork() {
        let dir = TempDir::new().unwrap();
        let registry = Registry::open(dir.path()).unwrap();
        let entry = ForkEntry {
            base_key: "absent".to_owned(),
            upper_path: dir.path().join("u"),
            work_path: dir.path().join("w"),
            merged_path: Some(dir.path().join("m")),
            quota_bytes: None,
            quota_mode: QuotaMode::Soft,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            labels: HashMap::new(),
        };
        assert_eq!(ForkStrategy::of(&entry), ForkStrategy::Directory);
        assert!(overlay_of(&registry, &entry).unwrap().is_none());
    }

    /// A lower layer whose path holds an overlayfs option separator is
    /// refused before any fork directory exists.
    #[test]
    fn fork_refuses_a_layer_path_with_an_option_separator() {
        for bad in ["lower,upperdir=x", "lo:wer"] {
            let dir = TempDir::new().unwrap();
            let root = dir.path();
            let lower = root.join(bad);
            fs::create_dir_all(&lower).unwrap();
            Registry::open(root)
                .unwrap()
                .insert_base(
                    "b",
                    crate::registry::BaseEntry {
                        lower_path: lower,
                        meta_path: root.join("meta.json"),
                        created_at: "2026-01-01T00:00:00Z".to_owned(),
                        cache_lower_paths: vec![],
                    },
                )
                .unwrap();
            let err = fork_base("b", "f", root, None).unwrap_err().to_string();
            assert!(err.contains("cannot be an overlay layer"), "{bad}: {err}");
            assert!(!root.join("forks/f").exists());
            assert!(Registry::open(root).unwrap().get_fork("f").is_err());
        }
    }

    /// A base whose cache layer is gone from disk is refused by name.
    #[test]
    fn fork_refuses_a_missing_lower_layer() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (_, npm) = base_with_cache(root);
        fs::remove_dir(&npm).unwrap();
        let err = fork_base("mybase", "f", root, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a directory"), "{err}");
        assert!(!root.join("forks/f").exists());
    }

    /// fork_base returns NotFound when base has cache_lower_paths but is absent
    /// from registry — cache paths do not bypass validation.
    #[test]
    fn fork_with_cache_base_unknown_returns_not_found() {
        let root = TempDir::new().unwrap();
        let err = fork_base("no-such-base-with-cache", "fork-1", root.path(), None)
            .expect_err("expected NotFound");
        let msg = err.to_string();
        assert!(
            msg.contains("not found") || msg.contains("no-such-base-with-cache"),
            "unexpected error: {msg}"
        );
    }
}
