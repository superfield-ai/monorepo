// quota.rs — Per-fork disk quota management.
//
// Canonical docs:
//   - crates/fastenv/docs/architecture.md
//   - docs/implementation-plan.md
//   - docs/quota-prerequisites.md
//
// This module handles:
//   1. Probing /proc/mounts to determine whether the fastenv data root
//      is on a filesystem mounted with `prjquota` (→ hard mode).
//   2. Assigning a kernel project ID to the fork's upper/ directory via
//      FS_IOC_FSSETXATTR when hard quota is available.
//   3. Parsing human-readable quota sizes (e.g. "10MiB", "2GiB").
//
// If `prjquota` is absent, or if FS_IOC_FSSETXATTR returns EOPNOTSUPP, the
// function falls back gracefully to soft quota mode and logs a warning.

// Admission, volumes, bounded storage feasibility and durable store live under
// src/quota/. They are reached as `quota::admission`, `quota::volume`,
// `quota::bounded_scratch` and `quota::durable`.
pub mod admission;
pub mod bounded_scratch;
pub mod durable;
pub mod projects;
pub mod volume;

pub use bounded_scratch::{
    storage_capability_matrix, AuthorityLevel, BoundKind, BoundedScratch, EnforcementMode,
    HeadroomTestBench, HostileWriterResult, MechanismEvaluation, PersistenceKind, SpoolCapability,
    StorageBoundError, StorageDomainHeadroom, StorageMechanism, StorageUsage, VolumeCapability,
};

use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::IntoRawFd;
use std::path::Path;

use anyhow::{Context, Result};
use linux_raw_sys::general::{fsxattr, FS_XFLAG_PROJINHERIT};
use linux_raw_sys::ioctl::{FS_IOC_FSGETXATTR, FS_IOC_FSSETXATTR};
use rustix::fd::{FromRawFd, OwnedFd};
use rustix::ioctl::{Getter, Opcode, Setter};
use serde::{Deserialize, Serialize};

// Quota enforcement mode for a fork, and the upper-layer walk. Both moved here from the
// `redesign-pending` modules registry and du, which re-export them, so the default build's storage
// accounting imports no gated module (crates/fastenv/docs/architecture.md, "The redesign-pending
// feature").
/// Quota enforcement mode for a fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaMode {
    Soft,
    Hard,
}

// ---------------------------------------------------------------------------
// Three-domain storage partition accounting
// ---------------------------------------------------------------------------

/// Unified accounting across the three storage domains:
/// 1. Writable layer (overlay upper directory)
/// 2. Persistent volumes (durable volumes)
/// 3. Capture spools (staging / logs / output spools)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoragePartition {
    pub writable_layer_bytes: u64,
    pub writable_layer_inodes: u64,
    pub volume_bytes: u64,
    pub volume_inodes: u64,
    pub spool_bytes: u64,
    pub spool_inodes: u64,
}

impl StoragePartition {
    pub fn new(
        writable_layer_bytes: u64,
        writable_layer_inodes: u64,
        volume_bytes: u64,
        volume_inodes: u64,
        spool_bytes: u64,
        spool_inodes: u64,
    ) -> Self {
        Self {
            writable_layer_bytes,
            writable_layer_inodes,
            volume_bytes,
            volume_inodes,
            spool_bytes,
            spool_inodes,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.writable_layer_bytes
            .saturating_add(self.volume_bytes)
            .saturating_add(self.spool_bytes)
    }

    pub fn total_inodes(&self) -> u64 {
        self.writable_layer_inodes
            .saturating_add(self.volume_inodes)
            .saturating_add(self.spool_inodes)
    }

    pub fn check_limits(&self, byte_limit: u64, inode_limit: u64) -> Result<(), StorageBoundError> {
        let tb = self.total_bytes();
        let ti = self.total_inodes();
        if tb > byte_limit {
            return Err(StorageBoundError::ByteQuotaExceeded {
                limit: byte_limit,
                attempted: tb,
            });
        }
        if ti > inode_limit {
            return Err(StorageBoundError::InodeQuotaExceeded {
                limit: inode_limit,
                attempted: ti,
            });
        }
        Ok(())
    }
}

/// Identifies whether `profile` is a hostile-writer profile requiring hard storage bounds.
pub fn is_hostile_writer_profile(profile: &str) -> bool {
    profile == "native-agent-proxy" || profile == "ci-isolated"
}

/// Check admission for a profile against proven storage capability.
/// Refuses hostile-writer profiles unless hard storage bounds are proven.
pub fn check_hostile_writer_admission(
    profile: &str,
    capability: admission::StorageCapability,
) -> Result<(), admission::AdmissionError> {
    if is_hostile_writer_profile(profile) && !capability.is_hard() {
        return Err(admission::AdmissionError::UnsupportedDiskGuarantee);
    }
    Ok(())
}

/// Determine whether a fork has verified hard storage bounds.
pub fn has_hard_storage_bound(root: &Path, fork_id: &str) -> bool {
    let fork_dir = root.join("forks").join(fork_id);
    if fork_dir.join(".hard_storage_bound").exists() {
        return true;
    }
    has_prjquota(&fork_dir)
}

/// Mark a fork as using hard storage bounds.
pub fn mark_hard_storage_bound(root: &Path, fork_id: &str) -> std::io::Result<()> {
    let fork_dir = root.join("forks").join(fork_id);
    std::fs::create_dir_all(&fork_dir)?;
    std::fs::write(fork_dir.join(".hard_storage_bound"), b"1")
}

/// Measure the storage partition (writable layer, workspace volumes, capture spools) for a fork.
pub fn measure_partition(root: &Path, fork_id: &str) -> std::io::Result<StoragePartition> {
    let fork_dir = root.join("forks").join(fork_id);
    let upper = fork_dir.join("upper");
    let ws = fork_dir.join("workspace");
    let spool = fork_dir.join("spool");

    let (up_b, up_i) = walk_upper_stats(&upper).unwrap_or((0, 0));
    let (ws_b, ws_i) = walk_upper_stats(&ws).unwrap_or((0, 0));
    let (sp_b, sp_i) = walk_upper_stats(&spool).unwrap_or((0, 0));

    Ok(StoragePartition::new(up_b, up_i, ws_b, ws_i, sp_b, sp_i))
}

/// Recursively walk `upper_dir` and return the total size of all regular
/// files in bytes. Symlinks and directories are not counted. If `upper_dir`
/// does not exist, 0 is returned (a fork with no writes has an empty or
/// absent upper/).
pub fn walk_upper_bytes(upper_dir: &Path) -> Result<u64> {
    let (bytes, _) = walk_upper_stats(upper_dir)?;
    Ok(bytes)
}

/// Recursively walk `upper_dir` and return (bytes, inodes) of all regular files.
pub fn walk_upper_stats(upper_dir: &Path) -> Result<(u64, u64)> {
    // Only an absent directory is empty. Any other failure to look (a parent made unreadable) is an error,
    // never zero: the disk limit counts it as over (exec.rs `Watch::over`).
    match std::fs::metadata(upper_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e).with_context(|| format!("stat: {}", upper_dir.display())),
        Ok(_) => {}
    }

    let mut bytes: u64 = 0;
    let mut inodes: u64 = 0;
    walk_dir_stats_inner(upper_dir, &mut bytes, &mut inodes)?;
    Ok((bytes, inodes))
}

fn walk_dir_stats_inner(dir: &Path, bytes: &mut u64, inodes: &mut u64) -> Result<()> {
    // An unreadable directory returns Err. The disk limit (exec.rs `Watch::over`) counts that as over the
    // limit, never as zero. Callers that only report usage (service.rs du, ci_executor, gc) read it as 0.
    //
    // An entry that is gone by the time it is looked at holds no bytes, so it is skipped and is no error. A build
    // makes and removes files all the time: on the forge demo, 24 December 2026, a `cargo test` step was ended as
    // over its disk limit after half a second, with "the run's disk use could not be measured". Only "not found"
    // is skipped. A directory that cannot be read still counts as over. Compile only: ran on the demo, no test.
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if gone(&e) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read_dir: {}", dir.display())),
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if gone(&e) => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("read dir entry in {}", dir.display()))
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e).with_context(|| format!("file_type: {}", path.display())),
        };

        if file_type.is_dir() {
            walk_dir_stats_inner(&path, bytes, inodes)?;
        } else if file_type.is_file() {
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e).with_context(|| format!("metadata: {}", path.display())),
            };
            *bytes += meta.len();
            *inodes += 1;
        }
    }

    Ok(())
}

/// Explicit documentation of operator prerequisites for bounded storage.
pub fn operator_prerequisites() -> &'static str {
    "Rootless tmpfs: fastenv host grant (fastenv-ns at /usr/local/libexec/fastenv/fastenv-ns \
     with AppArmor userns profile). No host root or setuid helper at runtime. \
     Static project quota: Host filesystem (ext4/xfs) formatted and mounted with prjquota \
     mount option. Dynamic quotactl(Q_SETPQUOTA) requires CAP_SYS_RESOURCE and is isolated \
     in fastenv-ext-quota."
}

// ---------------------------------------------------------------------------
// Human-readable size parser
// ---------------------------------------------------------------------------

/// Parse a human-readable size string into bytes.
///
/// Accepted suffixes (case-insensitive): B, KiB, MiB, GiB, TiB, K, M, G, T.
/// A bare number is interpreted as bytes.
///
/// Examples:
/// - `"1024"`   → `Ok(1024)`
/// - `"1MiB"`   → `Ok(1_048_576)`
/// - `"10MiB"`  → `Ok(10_485_760)`
/// - `"2GiB"`   → `Ok(2_147_483_648)`
/// - `"1KiB"`   → `Ok(1024)`
/// - `"512B"`   → `Ok(512)`
pub fn parse_quota_size(s: &str) -> Result<u64> {
    let s = s.trim();
    // Try to split into numeric prefix and optional suffix.
    let split_pos = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_str, suffix) = s.split_at(split_pos);
    let suffix = suffix.trim();

    if num_str.is_empty() {
        anyhow::bail!("invalid quota size '{}': no numeric prefix", s);
    }

    // Parse as f64 to support decimal fractions like "1.5GiB".
    let value: f64 = num_str.parse().with_context(|| {
        format!(
            "invalid quota size '{}': cannot parse number '{}'",
            s, num_str
        )
    })?;

    let multiplier: u64 = match suffix.to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KIB" => 1 << 10,
        "M" | "MIB" => 1 << 20,
        "G" | "GIB" => 1 << 30,
        "T" | "TIB" => 1 << 40,
        // Also accept KB, MB, GB (decimal, treated same as KiB etc. for simplicity)
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        other => anyhow::bail!("invalid quota size '{}': unknown suffix '{}'", s, other),
    };

    let bytes = (value * multiplier as f64).round() as u64;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// /proc/mounts probe
// ---------------------------------------------------------------------------

/// Check whether the filesystem hosting `fastenv_root` is mounted with the
/// `prjquota` mount option.
///
/// Algorithm:
///   1. Read /proc/mounts line-by-line.
///   2. Find the mount entry whose mount-point is the longest prefix of
///      `fastenv_root` (i.e. the most-specific mount covering the path).
///   3. Return `true` if that entry's mount options contain `prjquota`.
///
/// Returns `false` if /proc/mounts cannot be read, or if no covering mount
/// is found.
pub fn has_prjquota(fastenv_root: &Path) -> bool {
    let contents = match fs::read_to_string("/proc/mounts") {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "cannot read /proc/mounts; assuming no prjquota");
            return false;
        }
    };

    parse_proc_mounts_has_prjquota(&contents, fastenv_root)
}

/// Pure function to parse /proc/mounts content and determine if the
/// most-specific mount covering `fastenv_root` has `prjquota`.
///
/// Exported for unit testing without filesystem access.
pub fn parse_proc_mounts_has_prjquota(proc_mounts: &str, fastenv_root: &Path) -> bool {
    // Each line: <device> <mountpoint> <fstype> <options> <dump> <pass>
    let mut best_mount: Option<(&str, bool)> = None; // (mountpoint, has_prjquota)
    let mut best_len = 0usize;

    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _device = fields.next();
        let mountpoint = match fields.next() {
            Some(m) => m,
            None => continue,
        };
        let _fstype = fields.next();
        let options = match fields.next() {
            Some(o) => o,
            None => continue,
        };

        // Check if fastenv_root starts with this mountpoint.
        let mountpoint_path = Path::new(mountpoint);
        if fastenv_root.starts_with(mountpoint_path) {
            let mlen = mountpoint.len();
            if mlen >= best_len {
                best_len = mlen;
                let has_prj = options.split(',').any(|opt| opt == "prjquota");
                best_mount = Some((mountpoint, has_prj));
            }
        }
    }

    best_mount.map(|(_, has_prj)| has_prj).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Project quota assignment
// ---------------------------------------------------------------------------

/// Attempt to assign a project ID and hard quota limit to `upper_dir`.
///
/// Returns `QuotaMode::Hard` if the project ID was successfully assigned via
/// `FS_IOC_FSSETXATTR`, `QuotaMode::Soft` otherwise (with a tracing warning).
///
/// The caller should verify `has_prjquota()` before calling this function;
/// if `prjquota` is absent, the ioctl will return `EOPNOTSUPP` and this
/// function will fall back to soft mode gracefully.
///
/// `project_id` must be unique across all active forks on this filesystem.
/// The caller is responsible for allocating unique IDs (see `alloc_project_id`).
pub fn assign_project_quota(
    upper_dir: &Path,
    project_id: u32,
    _quota_bytes: u64,
) -> Result<QuotaMode> {
    // Open the upper directory.
    // O_DIRECTORY ensures the path is a directory; O_CLOEXEC for safety.
    // libc constants: O_DIRECTORY=0o200000, O_CLOEXEC=0o2000000 on Linux x86_64.
    const O_DIRECTORY: i32 = 0o200000;
    const O_CLOEXEC: i32 = 0o2000000;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_CLOEXEC)
        .open(upper_dir)
        .with_context(|| format!("open upper dir for ioctl: {}", upper_dir.display()))?;

    let owned_fd: OwnedFd = {
        let raw = file.into_raw_fd();
        // SAFETY: we own this fd (just opened above)
        unsafe { OwnedFd::from_raw_fd(raw) }
    };

    // First read existing xattr to preserve any existing flags.
    let existing = fsgetxattr(&owned_fd);
    let base_xflags = match existing {
        Ok(xa) => xa.fsx_xflags,
        Err(_) => 0,
    };

    // Build the fsxattr to set: enable FS_XFLAG_PROJINHERIT and set projid.
    let new_xattr = fsxattr {
        fsx_xflags: base_xflags | FS_XFLAG_PROJINHERIT,
        fsx_extsize: 0,
        fsx_nextents: 0,
        fsx_projid: project_id,
        fsx_cowextsize: 0,
        fsx_pad: [0u8; 8],
    };

    match fssetxattr(&owned_fd, new_xattr) {
        Ok(()) => {
            tracing::info!(
                upper_dir = %upper_dir.display(),
                project_id,
                "assigned project quota (hard mode)"
            );
            Ok(QuotaMode::Hard)
        }
        Err(e) => {
            // EOPNOTSUPP (95) means no prjquota; EPERM means no privilege.
            // Both are non-fatal: fall back to soft mode.
            let raw_err = e.raw_os_error();
            tracing::warn!(
                upper_dir = %upper_dir.display(),
                project_id,
                errno = raw_err,
                "FS_IOC_FSSETXATTR failed; falling back to soft quota mode"
            );
            Ok(QuotaMode::Soft)
        }
    }
}

// ---------------------------------------------------------------------------
// FS_IOC_FSGETXATTR / FS_IOC_FSSETXATTR via rustix
// ---------------------------------------------------------------------------

/// Read the fsxattr for an open directory fd.
fn fsgetxattr(fd: &OwnedFd) -> rustix::io::Result<fsxattr> {
    // SAFETY: FS_IOC_FSGETXATTR is a valid opcode for this type, and
    // `fsxattr` is the correct output type defined by the Linux kernel ABI.
    let getter: Getter<{ FS_IOC_FSGETXATTR as Opcode }, fsxattr> = unsafe { Getter::new() };
    unsafe { rustix::ioctl::ioctl(fd, getter) }
}

/// Write fsxattr for an open directory fd.
fn fssetxattr(fd: &OwnedFd, xattr: fsxattr) -> rustix::io::Result<()> {
    // SAFETY: FS_IOC_FSSETXATTR is a valid opcode for this type, and
    // `fsxattr` is the correct input type defined by the Linux kernel ABI.
    let setter: Setter<{ FS_IOC_FSSETXATTR as Opcode }, fsxattr> = unsafe { Setter::new(xattr) };
    unsafe { rustix::ioctl::ioctl(fd, setter) }
}

// ---------------------------------------------------------------------------
// Project ID allocator
// ---------------------------------------------------------------------------

/// Allocate a unique project ID for a new fork by hashing the fork key.
///
/// Uses a simple FNV-1a hash to map the fork key to a 32-bit project ID.
/// IDs 0 and 1 are reserved (0 = no project, 1 = root); the result is
/// clamped to [2, u32::MAX].
///
/// This is best-effort: collisions are theoretically possible for very large
/// numbers of forks. For production use, a persistent counter in the registry
/// would be more robust, but that is out of scope for this issue.
pub fn alloc_project_id(fork_key: &str) -> u32 {
    // FNV-1a 32-bit hash
    let mut hash: u32 = 2_166_136_261u32;
    for byte in fork_key.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619u32);
    }
    // Clamp to [2, u32::MAX] to avoid reserved IDs 0 and 1.
    hash.max(2)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // parse_quota_size
    // -----------------------------------------------------------------------

    #[test]
    fn parse_quota_size_bytes() {
        assert_eq!(parse_quota_size("1024").unwrap(), 1024);
    }

    #[test]
    fn parse_quota_size_b_suffix() {
        assert_eq!(parse_quota_size("512B").unwrap(), 512);
    }

    #[test]
    fn parse_quota_size_kib() {
        assert_eq!(parse_quota_size("1KiB").unwrap(), 1024);
    }

    #[test]
    fn parse_quota_size_mib() {
        assert_eq!(parse_quota_size("10MiB").unwrap(), 10 * 1024 * 1024);
    }

    #[test]
    fn parse_quota_size_gib() {
        assert_eq!(parse_quota_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_quota_size_case_insensitive_mib() {
        assert_eq!(parse_quota_size("5mib").unwrap(), 5 * 1024 * 1024);
    }

    #[test]
    fn parse_quota_size_fractional_gib() {
        // 1.5 GiB
        let expected = (1.5f64 * (1u64 << 30) as f64).round() as u64;
        assert_eq!(parse_quota_size("1.5GiB").unwrap(), expected);
    }

    #[test]
    fn parse_quota_size_plain_m() {
        assert_eq!(parse_quota_size("3M").unwrap(), 3 * 1024 * 1024);
    }

    #[test]
    fn parse_quota_size_invalid() {
        assert!(parse_quota_size("abc").is_err());
    }

    #[test]
    fn parse_quota_size_unknown_suffix() {
        assert!(parse_quota_size("1PiB").is_err());
    }

    // -----------------------------------------------------------------------
    // parse_proc_mounts_has_prjquota
    // -----------------------------------------------------------------------

    const PROC_MOUNTS_NO_PRJQUOTA: &str = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
/dev/md0 / ext4 rw,relatime 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev 0 0
";

    const PROC_MOUNTS_WITH_PRJQUOTA: &str = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
/dev/sdb1 / ext4 rw,relatime,prjquota 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev 0 0
";

    const PROC_MOUNTS_PRJQUOTA_ON_SUBDIR: &str = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/md0 / ext4 rw,relatime 0 0
/dev/sdb1 /var/lib ext4 rw,relatime,prjquota 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev 0 0
";

    #[test]
    fn proc_mounts_no_prjquota_returns_false() {
        let root = Path::new("/var/lib/fastenv");
        assert!(!parse_proc_mounts_has_prjquota(
            PROC_MOUNTS_NO_PRJQUOTA,
            root
        ));
    }

    #[test]
    fn proc_mounts_with_prjquota_on_root_returns_true() {
        let root = Path::new("/var/lib/fastenv");
        assert!(parse_proc_mounts_has_prjquota(
            PROC_MOUNTS_WITH_PRJQUOTA,
            root
        ));
    }

    #[test]
    fn proc_mounts_prjquota_on_subdir_beats_root() {
        // /var/lib is mounted with prjquota; /var/lib/fastenv is under it
        let root = Path::new("/var/lib/fastenv");
        assert!(parse_proc_mounts_has_prjquota(
            PROC_MOUNTS_PRJQUOTA_ON_SUBDIR,
            root
        ));
    }

    #[test]
    fn proc_mounts_prjquota_subdir_does_not_affect_different_path() {
        // /var/lib has prjquota but we're asking about /tmp/fastenv
        let root = Path::new("/tmp/fastenv");
        assert!(!parse_proc_mounts_has_prjquota(
            PROC_MOUNTS_PRJQUOTA_ON_SUBDIR,
            root
        ));
    }

    #[test]
    fn proc_mounts_empty_input_returns_false() {
        let root = Path::new("/var/lib/fastenv");
        assert!(!parse_proc_mounts_has_prjquota("", root));
    }

    // -----------------------------------------------------------------------
    // alloc_project_id
    // -----------------------------------------------------------------------

    #[test]
    fn alloc_project_id_nonzero_and_ge2() {
        let id = alloc_project_id("agent-1");
        assert!(id >= 2, "project ID must be >= 2, got {}", id);
    }

    #[test]
    fn alloc_project_id_different_keys_likely_different() {
        let a = alloc_project_id("agent-1");
        let b = alloc_project_id("agent-2");
        // With FNV-1a, these happen to differ. We don't assert they must
        // differ in general (hash collisions are valid), but these specific
        // strings should differ.
        assert_ne!(
            a, b,
            "agent-1 and agent-2 should have different project IDs"
        );
    }

    #[test]
    fn alloc_project_id_deterministic() {
        let id1 = alloc_project_id("my-fork");
        let id2 = alloc_project_id("my-fork");
        assert_eq!(id1, id2, "same key must yield same project ID");
    }

    #[test]
    fn storage_partition_sums_and_limits() {
        let p = StoragePartition::new(100, 2, 200, 3, 50, 1);
        assert_eq!(p.total_bytes(), 350);
        assert_eq!(p.total_inodes(), 6);
        assert!(p.check_limits(400, 10).is_ok());
        assert!(p.check_limits(300, 10).is_err());
        assert!(p.check_limits(400, 5).is_err());
    }

    #[test]
    fn hostile_writer_profile_detection() {
        assert!(is_hostile_writer_profile("native-agent-proxy"));
        assert!(is_hostile_writer_profile("ci-isolated"));
        assert!(!is_hostile_writer_profile("native-worker"));
        assert!(!is_hostile_writer_profile("local-app"));
    }

    #[test]
    fn hostile_writer_admission_checks() {
        assert!(check_hostile_writer_admission(
            "native-agent-proxy",
            admission::StorageCapability::Observed
        )
        .is_err());
        assert!(check_hostile_writer_admission(
            "native-agent-proxy",
            admission::StorageCapability::Hard
        )
        .is_ok());
        assert!(check_hostile_writer_admission(
            "native-worker",
            admission::StorageCapability::Observed
        )
        .is_ok());
    }
}
