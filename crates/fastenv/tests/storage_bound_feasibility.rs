//! `storage_bound_feasibility.rs` — Confinement and feasibility tests for
//! bounded scratch and storage under RL-1 through RL-9 constraints.
//!
//! Canonical docs:
//!   - crates/fastenv/docs/prd.md section 0.1 (RL-1 through RL-9)
//!   - docs/technical/runtime-architecture/04-fastenv-service.md
//!   - crates/fastenv/docs/service-seam.md
//!   - crates/fastenv/docs/scout/storage-bound-feasibility.md
//!
//! Test Plan execution:
//!   - Exercise candidate filesystem with simultaneous byte and inode exhaustion,
//!     cleanup, and unrelated small work.
//!   - Record host prerequisites and restart behavior.
//!   - Defeat run: remove the hard bound while advertising it and show that the
//!     hostile writer exceeds its declared budget; observed polling cannot pass.
//!   - Reject unsupported profiles (FUSE, root mode, unapproved extensions).

use std::fs;
use std::path::Path;
use tempfile::TempDir;

use fastenv::quota::bounded_scratch::{
    storage_capability_matrix, AuthorityLevel, BoundKind, BoundedScratch, EnforcementMode,
    HeadroomTestBench, PersistenceKind, SpoolCapability, StorageDomainHeadroom, StorageMechanism,
    VolumeCapability,
};

fn tmp() -> TempDir {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    let base = Path::new(&home).join("tmp");
    let _ = fs::create_dir_all(&base);
    tempfile::tempdir_in(base).unwrap()
}

#[test]
fn candidate_storage_mechanism_matrix_evaluates_rl_invariants() {
    let matrix = storage_capability_matrix();
    assert_eq!(matrix.len(), 5);

    // 1. Rootless Tmpfs
    let tmpfs = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::RootlessTmpfs)
        .expect("RootlessTmpfs must be evaluated");
    assert_eq!(tmpfs.authority, AuthorityLevel::RootlessNative);
    assert_eq!(tmpfs.byte_bound, BoundKind::Hard);
    assert_eq!(tmpfs.inode_bound, BoundKind::Hard);
    assert_eq!(tmpfs.persistence, PersistenceKind::Ephemeral);
    assert_eq!(tmpfs.volume, VolumeCapability::EphemeralScratch);
    assert_eq!(tmpfs.spool, SpoolCapability::BoundedSpool);
    assert!(tmpfs.supported_under_rl1_to_rl9);
    assert!(tmpfs.rejection_reason.is_none());

    // 2. Project Quota
    let prj = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::ProjectQuota)
        .expect("ProjectQuota must be evaluated");
    assert_eq!(prj.authority, AuthorityLevel::ExistingProvisioning);
    assert_eq!(prj.byte_bound, BoundKind::Hard);
    assert_eq!(prj.inode_bound, BoundKind::Hard);
    assert_eq!(prj.persistence, PersistenceKind::Durable);
    assert_eq!(prj.volume, VolumeCapability::DurableVolume);
    assert!(prj.supported_under_rl1_to_rl9);

    // 3. Loop Device (Rejected)
    let loopdev = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::LoopDevice)
        .expect("LoopDevice must be evaluated");
    assert_eq!(loopdev.authority, AuthorityLevel::UnsupportedHostPrivilege);
    assert!(!loopdev.supported_under_rl1_to_rl9);
    assert!(loopdev
        .rejection_reason
        .unwrap()
        .contains("host root authority"));

    // 4. FUSE (Rejected)
    let fuse = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::Fuse)
        .expect("Fuse must be evaluated");
    assert_eq!(fuse.authority, AuthorityLevel::UnsupportedHostPrivilege);
    assert!(!fuse.supported_under_rl1_to_rl9);
    assert!(fuse
        .rejection_reason
        .unwrap()
        .contains("requires /dev/fuse"));

    // 5. Observed Polling (Rejected as a hard bound)
    let polling = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::ObservedPolling)
        .expect("ObservedPolling must be evaluated");
    assert_eq!(polling.byte_bound, BoundKind::Soft);
    assert_eq!(polling.inode_bound, BoundKind::Soft);
    assert!(!polling.supported_under_rl1_to_rl9);
    assert!(polling
        .rejection_reason
        .unwrap()
        .contains("cannot stop hostile writers"));
}

#[test]
fn simultaneous_byte_and_inode_exhaustion_is_strictly_confined() {
    let d = tmp();
    // Configure domain headroom: 10 MiB total, 2 MiB CP reserve, 2 MiB cleanup, 6 MiB workload
    let headroom = StorageDomainHeadroom::new(
        10 * 1024 * 1024,
        200,
        2 * 1024 * 1024,
        50,
        2 * 1024 * 1024,
        50,
    )
    .unwrap();
    assert_eq!(headroom.max_workload_bytes(), 6 * 1024 * 1024);
    assert_eq!(headroom.max_workload_inodes(), 100);

    let bench = HeadroomTestBench::new(headroom);
    let result = bench
        .run_scenario(d.path(), EnforcementMode::HardBound)
        .expect("scenario execution must succeed");

    assert_eq!(result.mode, EnforcementMode::HardBound);
    assert!(
        result.byte_exhaustion_detected,
        "byte exhaustion must be caught synchronously"
    );
    assert!(
        result.bytes_written <= 6 * 1024 * 1024,
        "bytes written ({}) must not exceed limit (6 MiB)",
        result.bytes_written
    );
    assert!(
        result.inodes_written <= 100,
        "inodes written ({}) must not exceed limit (100)",
        result.inodes_written
    );
    assert!(
        result.control_plane_reserve_intact,
        "control plane journal reserve must remain unaffected"
    );
    assert!(
        result.unrelated_work_succeeded,
        "unrelated benign task must succeed in independent scratch"
    );
    assert!(
        result.cleanup_succeeded,
        "cleanup must reclaim allocated space and restore 0 usage"
    );
}

#[test]
fn defeat_run_observed_polling_permits_hostile_overrun_and_cannot_pass() {
    let d = tmp();
    // Workload limit: 512 KiB, 10 inodes
    let headroom =
        StorageDomainHeadroom::new(2 * 1024 * 1024, 100, 512 * 1024, 20, 512 * 1024, 20).unwrap();
    let workload_limit_bytes = headroom.max_workload_bytes();
    let workload_limit_inodes = headroom.max_workload_inodes();
    assert_eq!(workload_limit_bytes, 1024 * 1024);
    assert_eq!(workload_limit_inodes, 60);

    let bench = HeadroomTestBench::new(headroom);

    // Run in defeat mode: hard bound removed while still advertising it
    let result = bench
        .run_scenario(d.path(), EnforcementMode::ObservedPollingDefeat)
        .expect("scenario execution must succeed");

    assert_eq!(result.mode, EnforcementMode::ObservedPollingDefeat);
    assert!(
        !result.byte_exhaustion_detected,
        "in defeat mode without hard bound, synchronous ENOSPC is not raised"
    );
    assert!(
        result.bytes_written > workload_limit_bytes,
        "hostile writer exceeded declared byte budget (wrote {} B vs limit {} B)",
        result.bytes_written,
        workload_limit_bytes
    );
    assert!(
        result.inodes_written > workload_limit_inodes,
        "hostile writer exceeded declared inode budget (wrote {} vs limit {})",
        result.inodes_written,
        workload_limit_inodes
    );

    // Polling after the fact discovers the overrun, but the damage is already done
    let defeat_dir = d.path().join("hostile_uncleaned_scratch");
    let scratch = BoundedScratch::open(
        &defeat_dir,
        workload_limit_bytes,
        workload_limit_inodes,
        EnforcementMode::ObservedPollingDefeat,
    )
    .unwrap();
    let chunk = vec![0xbb; 128 * 1024]; // 128 KiB
                                        // Write 12 * 128 KiB = 1.5 MiB, exceeding 1.0 MiB limit
    for i in 0..12 {
        scratch
            .write_file(&format!("defeat_{i}.bin"), &chunk)
            .unwrap();
    }
    let usage = scratch.usage();
    assert!(
        usage.bytes > workload_limit_bytes,
        "wrote 1.5 MiB against 1.0 MiB budget"
    );
    assert!(
        usage.over_bytes,
        "polling observes byte overshoot only post-facto"
    );
}

#[test]
fn restart_behavior_and_cleanup_preserves_clean_state() {
    let d = tmp();
    let scratch_root = d.path().join("ephemeral_scratch");

    // Incarnation 1 writes files
    {
        let scratch1 =
            BoundedScratch::open(&scratch_root, 1024 * 1024, 20, EnforcementMode::HardBound)
                .unwrap();
        scratch1.write_file("temp_data.bin", &[1u8; 1000]).unwrap();
        assert_eq!(scratch1.usage().bytes, 1000);
        assert_eq!(scratch1.usage().inodes, 1);
    }

    // Ephemeral scratch cleanup on lifecycle exit (unmount / wipe)
    fs::remove_dir_all(&scratch_root).unwrap();

    // Incarnation 2 opens fresh scratch after restart
    {
        let scratch2 =
            BoundedScratch::open(&scratch_root, 1024 * 1024, 20, EnforcementMode::HardBound)
                .unwrap();
        let u = scratch2.usage();
        assert_eq!(u.bytes, 0, "fresh scratch after restart must have 0 bytes");
        assert_eq!(
            u.inodes, 0,
            "fresh scratch after restart must have 0 inodes"
        );
        assert!(!u.over_bytes);
        assert!(!u.over_inodes);
        scratch2.write_file("new_task.bin", &[2u8; 500]).unwrap();
        assert_eq!(scratch2.usage().bytes, 500);
        assert_eq!(scratch2.usage().inodes, 1);
    }
}
