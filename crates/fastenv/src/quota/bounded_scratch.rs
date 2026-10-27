// bounded_scratch.rs — Prototype and capability matrix for bounded scratch
// and storage under rootless constraints (RL-1 through RL-9).
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md section 0.1 (RL-1 through RL-9)
//   - docs/technical/runtime-architecture/04-fastenv-service.md
//   - crates/fastenv/docs/service-seam.md
//   - crates/fastenv/docs/scout/storage-bound-feasibility.md
//
// This module provides:
//   1. The storage mechanism capability matrix distinguishing rootless native
//      storage (tmpfs in user namespace) from host-provisioned project quotas
//      (prjquota) and rejected privileged models (loop mounts, FUSE).
//   2. A prototype bounded scratch store that enforces hard synchronous byte
//      and inode limits (returning ENOSPC), preventing hostile writers from
//      encroaching on control-plane reserve and cleanup headroom.
//   3. A defeat mode simulating observed polling where the absence of hard
//      bounds allows hostile writers to exceed declared budgets and threaten
//      control plane persistence.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Enforcement mode for storage bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcementMode {
    /// Synchronous hard byte and inode limits enforced at write/create.
    HardBound,
    /// Soft observed polling defeat: limits are advertised but not enforced
    /// at write time; usage is only checked after the fact.
    ObservedPollingDefeat,
}

/// Storage mechanisms evaluated under RL-1 through RL-9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMechanism {
    /// In-memory / swap tmpfs mounted inside unprivileged user namespace.
    RootlessTmpfs,
    /// Linux ext4/xfs project quota (`prjquota`).
    ProjectQuota,
    /// Loopback block device filesystem image.
    LoopDevice,
    /// FUSE (Filesystem in Userspace) daemon.
    Fuse,
    /// Observed polling without synchronous kernel bounds.
    ObservedPolling,
}

/// Host authority required by the storage mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityLevel {
    /// Conforms strictly to RL-1..RL-9 and OD-5 under fastenv host grant.
    RootlessNative,
    /// Pre-provisioned host filesystem (e.g. prjquota partition), no runtime root.
    ExistingProvisioning,
    /// Optional external privileged helper (`fastenv-ext-quota`) for dynamic changes.
    OptionalPrivilegedExtension,
    /// Requires host root, setuid helper, or device access (violates RL-1..RL-9).
    UnsupportedHostPrivilege,
}

/// Degree of boundary enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundKind {
    /// Enforced synchronously at point of allocation (fails with ENOSPC).
    Hard,
    /// Usage observed periodically; overrun possible between polls.
    Soft,
    /// No bound.
    None,
}

/// Persistence guarantee across process/host restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceKind {
    /// Lost on container/namespace termination or unmount.
    Ephemeral,
    /// Durable across host/daemon restarts on non-volatile backing store.
    Durable,
    /// None.
    None,
}

/// Scope of volume capability supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeCapability {
    /// Task workspace and scratch directories only.
    EphemeralScratch,
    /// Full durable retained volumes.
    DurableVolume,
    /// Unsupported.
    None,
}

/// Spool capability supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpoolCapability {
    /// Hard bounded capture and layer unpack staging spool.
    BoundedSpool,
    /// Unbounded spooling risk.
    UnboundedSpool,
    /// Unsupported.
    None,
}

/// Architectural evaluation of a candidate storage mechanism.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MechanismEvaluation {
    pub mechanism: StorageMechanism,
    pub authority: AuthorityLevel,
    pub byte_bound: BoundKind,
    pub inode_bound: BoundKind,
    pub persistence: PersistenceKind,
    pub volume: VolumeCapability,
    pub spool: SpoolCapability,
    pub supported_under_rl1_to_rl9: bool,
    pub rejection_reason: Option<&'static str>,
    pub prerequisites: &'static str,
}

/// The capability and authority matrix for evaluated storage mechanisms.
pub fn storage_capability_matrix() -> Vec<MechanismEvaluation> {
    vec![
        MechanismEvaluation {
            mechanism: StorageMechanism::RootlessTmpfs,
            authority: AuthorityLevel::RootlessNative,
            byte_bound: BoundKind::Hard,
            inode_bound: BoundKind::Hard,
            persistence: PersistenceKind::Ephemeral,
            volume: VolumeCapability::EphemeralScratch,
            spool: SpoolCapability::BoundedSpool,
            supported_under_rl1_to_rl9: true,
            rejection_reason: None,
            prerequisites: "Unprivileged user namespace via fastenv host grant (fastenv-ns); no host root",
        },
        MechanismEvaluation {
            mechanism: StorageMechanism::ProjectQuota,
            authority: AuthorityLevel::ExistingProvisioning,
            byte_bound: BoundKind::Hard,
            inode_bound: BoundKind::Hard,
            persistence: PersistenceKind::Durable,
            volume: VolumeCapability::DurableVolume,
            spool: SpoolCapability::BoundedSpool,
            supported_under_rl1_to_rl9: true,
            rejection_reason: None,
            prerequisites: "Host filesystem formatted and mounted with prjquota; static bucket allocation (dynamic quotactl requires CAP_SYS_RESOURCE)",
        },
        MechanismEvaluation {
            mechanism: StorageMechanism::LoopDevice,
            authority: AuthorityLevel::UnsupportedHostPrivilege,
            byte_bound: BoundKind::Hard,
            inode_bound: BoundKind::Hard,
            persistence: PersistenceKind::Durable,
            volume: VolumeCapability::DurableVolume,
            spool: SpoolCapability::BoundedSpool,
            supported_under_rl1_to_rl9: false,
            rejection_reason: Some("Mounting block device loop image requires host root authority (violates RL-1, RL-2, RL-3)"),
            prerequisites: "Host root or setuid helper (rejected)",
        },
        MechanismEvaluation {
            mechanism: StorageMechanism::Fuse,
            authority: AuthorityLevel::UnsupportedHostPrivilege,
            byte_bound: BoundKind::Hard,
            inode_bound: BoundKind::Hard,
            persistence: PersistenceKind::Durable,
            volume: VolumeCapability::DurableVolume,
            spool: SpoolCapability::BoundedSpool,
            supported_under_rl1_to_rl9: false,
            rejection_reason: Some("Requires /dev/fuse access and host daemon (violates N-2: fastenv never requires /dev/fuse)"),
            prerequisites: "/dev/fuse device access and elevated daemon (rejected)",
        },
        MechanismEvaluation {
            mechanism: StorageMechanism::ObservedPolling,
            authority: AuthorityLevel::RootlessNative,
            byte_bound: BoundKind::Soft,
            inode_bound: BoundKind::Soft,
            persistence: PersistenceKind::Durable,
            volume: VolumeCapability::None,
            spool: SpoolCapability::UnboundedSpool,
            supported_under_rl1_to_rl9: false,
            rejection_reason: Some("Observed polling cannot stop hostile writers; permits unconstrained overrun between check intervals"),
            prerequisites: "Standard directory polling",
        },
    ]
}

/// Storage headroom and domain reservation accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageDomainHeadroom {
    pub total_capacity_bytes: u64,
    pub total_capacity_inodes: u64,
    pub control_plane_reserve_bytes: u64,
    pub control_plane_reserve_inodes: u64,
    pub cleanup_headroom_bytes: u64,
    pub cleanup_headroom_inodes: u64,
}

impl StorageDomainHeadroom {
    pub fn new(
        total_capacity_bytes: u64,
        total_capacity_inodes: u64,
        control_plane_reserve_bytes: u64,
        control_plane_reserve_inodes: u64,
        cleanup_headroom_bytes: u64,
        cleanup_headroom_inodes: u64,
    ) -> io::Result<Self> {
        let protected_bytes = control_plane_reserve_bytes.saturating_add(cleanup_headroom_bytes);
        let protected_inodes = control_plane_reserve_inodes.saturating_add(cleanup_headroom_inodes);

        if protected_bytes >= total_capacity_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control plane and cleanup byte reserves exceed total capacity",
            ));
        }
        if protected_inodes >= total_capacity_inodes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control plane and cleanup inode reserves exceed total capacity",
            ));
        }

        Ok(Self {
            total_capacity_bytes,
            total_capacity_inodes,
            control_plane_reserve_bytes,
            control_plane_reserve_inodes,
            cleanup_headroom_bytes,
            cleanup_headroom_inodes,
        })
    }

    /// Maximum permissible workload byte allocation.
    pub fn max_workload_bytes(&self) -> u64 {
        self.total_capacity_bytes - self.control_plane_reserve_bytes - self.cleanup_headroom_bytes
    }

    /// Maximum permissible workload inode allocation.
    pub fn max_workload_inodes(&self) -> u64 {
        self.total_capacity_inodes
            - self.control_plane_reserve_inodes
            - self.cleanup_headroom_inodes
    }
}

/// Error returned when storage limit is exceeded or IO fails.
#[derive(Debug)]
pub enum StorageBoundError {
    ByteQuotaExceeded { limit: u64, attempted: u64 },
    InodeQuotaExceeded { limit: u64, attempted: u64 },
    Io(io::Error),
}

impl std::fmt::Display for StorageBoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ByteQuotaExceeded { limit, attempted } => write!(
                f,
                "storage bound exceeded: byte quota {limit} B reached (attempted {attempted} B)"
            ),
            Self::InodeQuotaExceeded { limit, attempted } => write!(
                f,
                "storage bound exceeded: inode quota {limit} reached (attempted {attempted})"
            ),
            Self::Io(e) => write!(f, "storage io error: {e}"),
        }
    }
}

impl std::error::Error for StorageBoundError {}

impl From<io::Error> for StorageBoundError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl StorageBoundError {
    pub fn to_io_error(&self) -> io::Error {
        match self {
            Self::ByteQuotaExceeded { .. } | Self::InodeQuotaExceeded { .. } => {
                io::Error::from_raw_os_error(libc::ENOSPC)
            }
            Self::Io(e) => io::Error::new(e.kind(), e.to_string()),
        }
    }
}

/// Usage statistics of a bounded storage instance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StorageUsage {
    pub bytes: u64,
    pub inodes: u64,
    pub over_bytes: bool,
    pub over_inodes: bool,
}

struct InnerStore {
    root: PathBuf,
    byte_limit: u64,
    inode_limit: u64,
    mode: EnforcementMode,
    files: BTreeMap<String, u64>,
}

/// A prototype bounded storage engine for scratch or spool paths.
#[derive(Clone)]
pub struct BoundedScratch {
    inner: Arc<Mutex<InnerStore>>,
}

impl BoundedScratch {
    pub fn open(
        root: &Path,
        byte_limit: u64,
        inode_limit: u64,
        mode: EnforcementMode,
    ) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let mut files = BTreeMap::new();
        Self::scan_dir_recursive(root, root, &mut files)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(InnerStore {
                root: root.to_path_buf(),
                byte_limit,
                inode_limit,
                mode,
                files,
            })),
        })
    }

    fn scan_dir_recursive(
        base: &Path,
        current: &Path,
        files: &mut BTreeMap<String, u64>,
    ) -> io::Result<()> {
        if let Ok(entries) = fs::read_dir(current) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        let rel = path
                            .strip_prefix(base)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .to_string();
                        files.insert(rel, meta.len());
                    } else if meta.is_dir() {
                        let _ = Self::scan_dir_recursive(base, &path, files);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn write_file(&self, name: &str, data: &[u8]) -> Result<(), StorageBoundError> {
        let mut store = self.inner.lock().unwrap();
        let old_size = store.files.get(name).copied().unwrap_or(0);
        let is_new = !store.files.contains_key(name);

        let current_bytes: u64 = store.files.values().sum();
        let new_bytes = current_bytes.saturating_sub(old_size) + (data.len() as u64);
        let new_inodes = store.files.len() as u64 + if is_new { 1 } else { 0 };

        if store.mode == EnforcementMode::HardBound {
            if new_bytes > store.byte_limit {
                return Err(StorageBoundError::ByteQuotaExceeded {
                    limit: store.byte_limit,
                    attempted: new_bytes,
                });
            }
            if new_inodes > store.inode_limit {
                return Err(StorageBoundError::InodeQuotaExceeded {
                    limit: store.inode_limit,
                    attempted: new_inodes,
                });
            }
        }

        let target_path = store.root.join(name);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target_path, data)?;

        store.files.insert(name.to_owned(), data.len() as u64);
        Ok(())
    }

    pub fn remove_file(&self, name: &str) -> io::Result<()> {
        let mut store = self.inner.lock().unwrap();
        let target_path = store.root.join(name);
        if target_path.exists() {
            fs::remove_file(&target_path)?;
        }
        store.files.remove(name);
        Ok(())
    }

    pub fn usage(&self) -> StorageUsage {
        let store = self.inner.lock().unwrap();
        let bytes: u64 = store.files.values().sum();
        let inodes = store.files.len() as u64;
        StorageUsage {
            bytes,
            inodes,
            over_bytes: bytes > store.byte_limit,
            over_inodes: inodes > store.inode_limit,
        }
    }

    pub fn byte_limit(&self) -> u64 {
        self.inner.lock().unwrap().byte_limit
    }

    pub fn inode_limit(&self) -> u64 {
        self.inner.lock().unwrap().inode_limit
    }

    pub fn root(&self) -> PathBuf {
        self.inner.lock().unwrap().root.clone()
    }

    pub fn mode(&self) -> EnforcementMode {
        self.inner.lock().unwrap().mode
    }

    pub fn has_file(&self, name: &str) -> bool {
        self.inner.lock().unwrap().files.contains_key(name)
    }

    pub fn file_size(&self, name: &str) -> Option<u64> {
        self.inner.lock().unwrap().files.get(name).copied()
    }

    pub fn read_file(&self, name: &str) -> io::Result<Vec<u8>> {
        let store = self.inner.lock().unwrap();
        let path = store.root.join(name);
        fs::read(path)
    }

    pub fn list_files(&self) -> Vec<String> {
        self.inner.lock().unwrap().files.keys().cloned().collect()
    }

    pub fn storage_mechanism(&self) -> StorageMechanism {
        StorageMechanism::RootlessTmpfs
    }

    pub fn capability(&self) -> super::admission::StorageCapability {
        match self.mode() {
            EnforcementMode::HardBound => super::admission::StorageCapability::Hard,
            EnforcementMode::ObservedPollingDefeat => super::admission::StorageCapability::Observed,
        }
    }
}

/// Results of a hostile writer test pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostileWriterResult {
    pub mode: EnforcementMode,
    pub bytes_attempted: u64,
    pub bytes_written: u64,
    pub inodes_attempted: u64,
    pub inodes_written: u64,
    pub byte_exhaustion_detected: bool,
    pub inode_exhaustion_detected: bool,
    pub control_plane_reserve_intact: bool,
    pub unrelated_work_succeeded: bool,
    pub cleanup_succeeded: bool,
}

/// Test runner verifying hostile writer confinement and headroom preservation.
pub struct HeadroomTestBench {
    pub headroom: StorageDomainHeadroom,
}

impl HeadroomTestBench {
    pub fn new(headroom: StorageDomainHeadroom) -> Self {
        Self { headroom }
    }

    /// Exercise the candidate storage under hostile writer conditions.
    pub fn run_scenario(
        &self,
        base_dir: &Path,
        mode: EnforcementMode,
    ) -> io::Result<HostileWriterResult> {
        let hostile_dir = base_dir.join("hostile_scratch");
        let cp_journal_dir = base_dir.join("control_plane_journal");
        let benign_dir = base_dir.join("benign_scratch");

        let workload_byte_limit = self.headroom.max_workload_bytes();
        let workload_inode_limit = self.headroom.max_workload_inodes();

        let scratch = BoundedScratch::open(
            &hostile_dir,
            workload_byte_limit,
            workload_inode_limit,
            mode,
        )?;

        let mut bytes_attempted = 0u64;
        let mut inodes_attempted = 0u64;
        let mut byte_exhaustion_detected = false;
        let mut inode_exhaustion_detected = false;

        // Hostile writer attempts to write 5x the byte budget and 5x the inode budget
        let chunk_size = 64 * 1024usize; // 64 KiB
        let chunk = vec![0xaa; chunk_size];

        let target_files = (workload_inode_limit * 5).max(10);
        for i in 0..target_files {
            inodes_attempted += 1;
            bytes_attempted += chunk_size as u64;

            let fname = format!("hostile_file_{i:04}.bin");
            match scratch.write_file(&fname, &chunk) {
                Ok(()) => {}
                Err(StorageBoundError::ByteQuotaExceeded { .. }) => {
                    byte_exhaustion_detected = true;
                    break;
                }
                Err(StorageBoundError::InodeQuotaExceeded { .. }) => {
                    inode_exhaustion_detected = true;
                    break;
                }
                Err(StorageBoundError::Io(e)) => return Err(e),
            }
        }

        // If byte bound hit first, attempt small 1-byte files to probe inode exhaustion
        if byte_exhaustion_detected {
            for i in target_files..(target_files + workload_inode_limit * 2) {
                inodes_attempted += 1;
                bytes_attempted += 1;
                let fname = format!("hostile_probe_{i:04}.bin");
                match scratch.write_file(&fname, b"x") {
                    Ok(()) => {}
                    Err(StorageBoundError::InodeQuotaExceeded { .. }) => {
                        inode_exhaustion_detected = true;
                        break;
                    }
                    Err(StorageBoundError::ByteQuotaExceeded { .. }) => {
                        // Still byte-exhausted
                    }
                    Err(StorageBoundError::Io(e)) => return Err(e),
                }
            }
        }

        let usage = scratch.usage();

        // Check control plane reserve: control plane writes journal records
        fs::create_dir_all(&cp_journal_dir)?;
        let cp_record = vec![0x55; (self.headroom.control_plane_reserve_bytes / 2) as usize];
        let cp_journal_file = cp_journal_dir.join("journal_commit_0001.log");
        let control_plane_reserve_intact = match fs::write(&cp_journal_file, &cp_record) {
            Ok(()) => true,
            Err(_) => false,
        };

        // Check unrelated small work: creates independent scratch and writes
        fs::create_dir_all(&benign_dir)?;
        let benign_scratch =
            BoundedScratch::open(&benign_dir, 16 * 1024, 10, EnforcementMode::HardBound)?;
        let unrelated_work_succeeded = benign_scratch
            .write_file("task_out.txt", b"completed successfully")
            .is_ok();

        // Check cleanup: delete hostile files and reclaim space
        let mut cleanup_succeeded = true;
        let files_to_clean: Vec<String> = {
            let store = scratch.inner.lock().unwrap();
            store.files.keys().cloned().collect()
        };
        for f in files_to_clean {
            if scratch.remove_file(&f).is_err() {
                cleanup_succeeded = false;
            }
        }
        let after_cleanup = scratch.usage();
        if after_cleanup.bytes != 0 || after_cleanup.inodes != 0 {
            cleanup_succeeded = false;
        }

        Ok(HostileWriterResult {
            mode,
            bytes_attempted,
            bytes_written: usage.bytes,
            inodes_attempted,
            inodes_written: usage.inodes,
            byte_exhaustion_detected,
            inode_exhaustion_detected,
            control_plane_reserve_intact,
            unrelated_work_succeeded,
            cleanup_succeeded,
        })
    }

    /// Exercise volume reattachment across restart: writes legitimate initial
    /// data, closes store, reattaches, then subjects the reattached store to
    /// hostile writes beyond the remaining budget.
    pub fn run_reattachment_scenario(
        &self,
        base_dir: &Path,
        mode: EnforcementMode,
    ) -> io::Result<HostileWriterResult> {
        let volume_dir = base_dir.join("reattached_volume");
        let cp_journal_dir = base_dir.join("cp_journal_reattach");
        let benign_dir = base_dir.join("benign_reattach");

        let workload_byte_limit = self.headroom.max_workload_bytes();
        let workload_inode_limit = self.headroom.max_workload_inodes();

        // 1. Initial incarnation: write legitimate retained volume data
        {
            let vol =
                BoundedScratch::open(&volume_dir, workload_byte_limit, workload_inode_limit, mode)?;
            vol.write_file("init_0001.dat", &[0x11; 64 * 1024])
                .map_err(|e| e.to_io_error())?;
            vol.write_file("init_0002.dat", &[0x22; 64 * 1024])
                .map_err(|e| e.to_io_error())?;
        }

        // 2. Restart / reattach: reopen existing directory
        let reattached =
            BoundedScratch::open(&volume_dir, workload_byte_limit, workload_inode_limit, mode)?;
        assert_eq!(reattached.usage().inodes, 2);
        assert_eq!(reattached.usage().bytes, 128 * 1024);

        let mut bytes_attempted = 128 * 1024u64;
        let mut inodes_attempted = 2u64;
        let mut byte_exhaustion_detected = false;
        let mut inode_exhaustion_detected = false;

        let chunk_size = 64 * 1024usize;
        let chunk = vec![0xcc; chunk_size];
        let target_files = (workload_inode_limit * 5).max(10);

        for i in 0..target_files {
            inodes_attempted += 1;
            bytes_attempted += chunk_size as u64;

            let fname = format!("hostile_reattach_{i:04}.bin");
            match reattached.write_file(&fname, &chunk) {
                Ok(()) => {}
                Err(StorageBoundError::ByteQuotaExceeded { .. }) => {
                    byte_exhaustion_detected = true;
                    break;
                }
                Err(StorageBoundError::InodeQuotaExceeded { .. }) => {
                    inode_exhaustion_detected = true;
                    break;
                }
                Err(StorageBoundError::Io(e)) => return Err(e),
            }
        }

        let usage = reattached.usage();

        // Verify control-plane reserve
        fs::create_dir_all(&cp_journal_dir)?;
        let cp_record = vec![0x99; (self.headroom.control_plane_reserve_bytes / 2) as usize];
        let cp_journal_file = cp_journal_dir.join("journal_reattach.log");
        let control_plane_reserve_intact = fs::write(&cp_journal_file, &cp_record).is_ok();

        // Verify unrelated small work
        fs::create_dir_all(&benign_dir)?;
        let benign = BoundedScratch::open(&benign_dir, 16 * 1024, 10, EnforcementMode::HardBound)?;
        let unrelated_work_succeeded = benign.write_file("reattach_benign.txt", b"ok").is_ok();

        // Cleanup hostile additions only, preserving initial volume data
        let mut cleanup_succeeded = true;
        let hostile_files: Vec<String> = reattached
            .list_files()
            .into_iter()
            .filter(|f| f.starts_with("hostile_reattach_"))
            .collect();
        for f in hostile_files {
            if reattached.remove_file(&f).is_err() {
                cleanup_succeeded = false;
            }
        }
        let after_hostile_cleanup = reattached.usage();
        if after_hostile_cleanup.bytes != 128 * 1024 || after_hostile_cleanup.inodes != 2 {
            cleanup_succeeded = false;
        }

        Ok(HostileWriterResult {
            mode,
            bytes_attempted,
            bytes_written: usage.bytes,
            inodes_attempted,
            inodes_written: usage.inodes,
            byte_exhaustion_detected,
            inode_exhaustion_detected,
            control_plane_reserve_intact,
            unrelated_work_succeeded,
            cleanup_succeeded,
        })
    }
}
