//! `runtime_storage_quota.rs` — Conformance and integration tests for
//! `fastenv-runtime-storage-quota`.
//!
//! Canonical docs:
//!   - crates/fastenv/docs/prd.md section 0.1 (RL-1 through RL-9), section 0.3
//!   - docs/technical/runtime-architecture/04-fastenv-service.md
//!   - crates/fastenv/docs/service-seam.md
//!   - crates/fastenv/docs/scout/storage-bound-feasibility.md
//!
//! Test Plan:
//!   - Write aggressively beyond byte/inode limits while an unrelated small job
//!     and control-plane stop/inspect continue; repeat after restart and volume reattachment.
//!   - Defeat run: Disable the hard-bound mechanism while leaving the advertised
//!     capability enabled and show the hostile-writer conformance case fails rather
//!     than passes via observed usage.
//!   - Account for writable layers, persistent volumes, and capture spools; verify
//!     that a host without the proven bound refuses hostile-writer profiles
//!     instead of substituting polling.
//!   - Run repository-required fast gates and the applicable feature/profile CI.

// The two version 0 service tests below need the `redesign-pending` feature (service::v0, registry, du).
#[cfg(feature = "redesign-pending")]
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

#[cfg(feature = "redesign-pending")]
use fastenv::du;
#[cfg(feature = "redesign-pending")]
use fastenv::quota::admission::{AdmissionError, StorageCapability};
use fastenv::quota::bounded_scratch::{
    storage_capability_matrix, AuthorityLevel, BoundKind, BoundedScratch, EnforcementMode,
    HeadroomTestBench, StorageDomainHeadroom, StorageMechanism,
};
#[cfg(feature = "redesign-pending")]
use fastenv::quota::{check_hostile_writer_admission, is_hostile_writer_profile};
use fastenv::quota::{measure_partition, operator_prerequisites};
#[cfg(feature = "redesign-pending")]
use fastenv::registry::{ForkEntry, QuotaMode, Registry};
#[cfg(feature = "redesign-pending")]
use fastenv::service::{self, Request, Response, TaskLimits};

fn tmp() -> TempDir {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    let base = Path::new(&home).join("tmp");
    let _ = fs::create_dir_all(&base);
    tempfile::tempdir_in(base).unwrap()
}

#[test]
fn operator_prerequisites_and_capability_matrix_are_explicit() {
    let prereqs = operator_prerequisites();
    assert!(prereqs.contains("fastenv-ns"));
    assert!(prereqs.contains("prjquota"));
    assert!(prereqs.contains("fastenv-ext-quota"));

    let matrix = storage_capability_matrix();
    let tmpfs = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::RootlessTmpfs)
        .unwrap();
    assert_eq!(tmpfs.authority, AuthorityLevel::RootlessNative);
    assert_eq!(tmpfs.byte_bound, BoundKind::Hard);
    assert_eq!(tmpfs.inode_bound, BoundKind::Hard);
    assert!(tmpfs.supported_under_rl1_to_rl9);

    let prj = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::ProjectQuota)
        .unwrap();
    assert_eq!(prj.authority, AuthorityLevel::ExistingProvisioning);
    assert!(prj.supported_under_rl1_to_rl9);

    let fuse = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::Fuse)
        .unwrap();
    assert!(!fuse.supported_under_rl1_to_rl9);
    assert!(fuse.rejection_reason.unwrap().contains("/dev/fuse"));

    let loopdev = matrix
        .iter()
        .find(|m| m.mechanism == StorageMechanism::LoopDevice)
        .unwrap();
    assert!(!loopdev.supported_under_rl1_to_rl9);
}

#[test]
fn aggressive_hostile_write_confinement_headroom_and_small_jobs() {
    let d = tmp();
    // 8 MiB total, 2 MiB CP reserve, 2 MiB cleanup, 4 MiB workload
    let headroom = StorageDomainHeadroom::new(
        8 * 1024 * 1024,
        150,
        2 * 1024 * 1024,
        40,
        2 * 1024 * 1024,
        40,
    )
    .unwrap();
    assert_eq!(headroom.max_workload_bytes(), 4 * 1024 * 1024);
    assert_eq!(headroom.max_workload_inodes(), 70);

    let bench = HeadroomTestBench::new(headroom);
    let result = bench
        .run_scenario(d.path(), EnforcementMode::HardBound)
        .expect("scenario execution must succeed");

    assert_eq!(result.mode, EnforcementMode::HardBound);
    assert!(result.byte_exhaustion_detected);
    assert!(result.bytes_written <= 4 * 1024 * 1024);
    assert!(result.inodes_written <= 70);
    assert!(result.control_plane_reserve_intact);
    assert!(result.unrelated_work_succeeded);
    assert!(result.cleanup_succeeded);
}

#[test]
fn restart_recovery_and_volume_reattachment_confinement() {
    let d = tmp();
    // 4 MiB total, 1 MiB CP reserve, 1 MiB cleanup, 2 MiB workload
    let headroom =
        StorageDomainHeadroom::new(4 * 1024 * 1024, 80, 1024 * 1024, 20, 1024 * 1024, 20).unwrap();
    assert_eq!(headroom.max_workload_bytes(), 2 * 1024 * 1024);
    assert_eq!(headroom.max_workload_inodes(), 40);

    let bench = HeadroomTestBench::new(headroom);
    let result = bench
        .run_reattachment_scenario(d.path(), EnforcementMode::HardBound)
        .expect("reattachment scenario must succeed");

    assert_eq!(result.mode, EnforcementMode::HardBound);
    assert!(result.byte_exhaustion_detected);
    assert!(
        result.bytes_written <= 2 * 1024 * 1024,
        "bytes written ({}) exceeded limit (2 MiB)",
        result.bytes_written
    );
    assert!(result.inodes_written <= 40);
    assert!(result.control_plane_reserve_intact);
    assert!(result.unrelated_work_succeeded);
    assert!(result.cleanup_succeeded);
}

#[test]
fn defeat_run_disabling_hard_bound_fails_hostile_writer_conformance() {
    let d = tmp();
    let headroom =
        StorageDomainHeadroom::new(2 * 1024 * 1024, 100, 512 * 1024, 20, 512 * 1024, 20).unwrap();
    let limit_bytes = headroom.max_workload_bytes();
    let limit_inodes = headroom.max_workload_inodes();

    let bench = HeadroomTestBench::new(headroom);

    // Defeat run: hard bound removed while still advertising hard storage
    let result = bench
        .run_scenario(d.path(), EnforcementMode::ObservedPollingDefeat)
        .expect("scenario must run");

    assert_eq!(result.mode, EnforcementMode::ObservedPollingDefeat);
    assert!(
        !result.byte_exhaustion_detected,
        "in defeat mode without hard bound, no ENOSPC is raised"
    );
    assert!(
        result.bytes_written > limit_bytes,
        "hostile writer exceeded declared byte budget (wrote {} B vs limit {} B)",
        result.bytes_written,
        limit_bytes
    );
    assert!(
        result.inodes_written > limit_inodes,
        "hostile writer exceeded declared inode budget (wrote {} vs limit {})",
        result.inodes_written,
        limit_inodes
    );

    // Conformance verdict: observed polling permits budget overrun and cannot pass
    let scratch_dir = d.path().join("defeat_probe");
    let scratch = BoundedScratch::open(
        &scratch_dir,
        limit_bytes,
        limit_inodes,
        EnforcementMode::ObservedPollingDefeat,
    )
    .unwrap();
    scratch
        .write_file(
            "probe_overrun.bin",
            &vec![0x77; (limit_bytes + 1024) as usize],
        )
        .unwrap();
    let usage = scratch.usage();
    assert!(usage.over_bytes);
}

#[test]
fn three_domain_storage_partition_accounting() {
    let d = tmp();
    let root = d.path();
    let fork_dir = root.join("forks").join("agent-partition");
    let upper = fork_dir.join("upper");
    let ws = fork_dir.join("workspace");
    let spool = fork_dir.join("spool");

    fs::create_dir_all(&upper).unwrap();
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&spool).unwrap();

    fs::write(upper.join("layer.dat"), vec![0xaa; 1000]).unwrap();
    fs::write(ws.join("volume.dat"), vec![0xbb; 2000]).unwrap();
    fs::write(spool.join("capture.log"), vec![0xcc; 500]).unwrap();

    let part = measure_partition(root, "agent-partition").unwrap();
    assert_eq!(part.writable_layer_bytes, 1000);
    assert_eq!(part.writable_layer_inodes, 1);
    assert_eq!(part.volume_bytes, 2000);
    assert_eq!(part.volume_inodes, 1);
    assert_eq!(part.spool_bytes, 500);
    assert_eq!(part.spool_inodes, 1);
    assert_eq!(part.total_bytes(), 3500);
    assert_eq!(part.total_inodes(), 3);

    // Check bounds
    assert!(part.check_limits(5000, 10).is_ok());
    assert!(part.check_limits(3000, 10).is_err());
    assert!(part.check_limits(5000, 2).is_err());
}

#[cfg(feature = "redesign-pending")]
#[test]
fn hostile_writer_profile_refusal_without_proven_hard_bounds() {
    // 1. Admission ledger level
    assert!(is_hostile_writer_profile("native-agent-proxy"));
    assert!(is_hostile_writer_profile("ci-isolated"));
    assert!(!is_hostile_writer_profile("native-worker"));

    let err_proxy =
        check_hostile_writer_admission("native-agent-proxy", StorageCapability::Observed)
            .unwrap_err();
    assert_eq!(err_proxy, AdmissionError::UnsupportedDiskGuarantee);

    let err_ci =
        check_hostile_writer_admission("ci-isolated", StorageCapability::Observed).unwrap_err();
    assert_eq!(err_ci, AdmissionError::UnsupportedDiskGuarantee);

    assert!(check_hostile_writer_admission("native-agent-proxy", StorageCapability::Hard,).is_ok());
    assert!(check_hostile_writer_admission("ci-isolated", StorageCapability::Hard).is_ok());

    // 2. Service seam Exec refusal
    let d = tmp();
    let root = d.path();
    let registry = Registry::open(root).unwrap();
    let fork_dir = root.join("forks").join("f-unbounded");
    fs::create_dir_all(fork_dir.join("upper")).unwrap();
    fs::create_dir_all(fork_dir.join("work")).unwrap();
    registry
        .insert_fork(
            "f-unbounded",
            ForkEntry {
                base_key: "base".to_owned(),
                upper_path: fork_dir.join("upper"),
                work_path: fork_dir.join("work"),
                merged_path: None,
                quota_bytes: None,
                quota_mode: QuotaMode::Soft,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                labels: HashMap::new(),
            },
        )
        .unwrap();

    let limits = TaskLimits {
        memory_bytes: Some(1024 * 1024),
        cpu_seconds: Some(10),
        wall_clock_secs: Some(30),
        disk_bytes: Some(1024 * 1024),
        cpus: None,
        pids: None,
        profile: Some("native-agent-proxy".to_owned()),
        disk_inodes: None,
    };

    let resp = service::handle(
        root,
        Request::Exec {
            fork: "f-unbounded".to_owned(),
            command: vec!["/bin/echo".to_owned()],
            limits,
            trace: None,
        },
    );

    match resp {
        Response::Err { error, .. } => {
            assert_eq!(error.kind, "refused");
            assert!(error.message.contains("disk:hard missing"));
        }
        other => panic!("expected refused response, got {other:?}"),
    }
}

#[cfg(feature = "redesign-pending")]
#[test]
fn service_du_measures_writable_layers_volumes_and_spools() {
    let d = tmp();
    let root = d.path();
    let registry = Registry::open(root).unwrap();
    let fork_dir = root.join("forks").join("f-du-three");
    let upper = fork_dir.join("upper");
    let ws = fork_dir.join("workspace");
    let spool = fork_dir.join("spool");

    fs::create_dir_all(&upper).unwrap();
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&spool).unwrap();

    fs::write(upper.join("f1.bin"), vec![0x11; 4000]).unwrap();
    fs::write(ws.join("f2.bin"), vec![0x22; 6000]).unwrap();
    fs::write(spool.join("f3.bin"), vec![0x33; 2000]).unwrap();

    registry
        .insert_fork(
            "f-du-three",
            ForkEntry {
                base_key: "base".to_owned(),
                upper_path: upper.clone(),
                work_path: fork_dir.join("work"),
                merged_path: None,
                quota_bytes: Some(10000),
                quota_mode: QuotaMode::Soft,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                labels: HashMap::new(),
            },
        )
        .unwrap();

    let resp = service::handle(
        root,
        Request::Du {
            fork: "f-du-three".to_owned(),
        },
    );

    match resp {
        Response::Ok { result, .. } => {
            assert_eq!(result["fork_id"], "f-du-three");
            assert_eq!(result["usage_bytes"], 4000);
            assert_eq!(result["workspace_bytes"], 6000);
            assert_eq!(result["spool_bytes"], 2000);
            assert_eq!(result["total_bytes"], 12000);
            assert_eq!(result["total_inodes"], 3);
        }
        other => panic!("expected Ok response, got {other:?}"),
    }

    let b = du::du_storage_breakdown("f-du-three", root).unwrap();
    assert_eq!(b.writable_layer.bytes, 4000);
    assert_eq!(b.volumes.bytes, 6000);
    assert_eq!(b.spools.bytes, 2000);
    assert_eq!(b.total_bytes, 12000);
    assert_eq!(b.total_inodes, 3);
    assert_eq!(b.overage_bytes, Some(2000));
}
