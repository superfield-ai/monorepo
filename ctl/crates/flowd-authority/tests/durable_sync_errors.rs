// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::durable::{arm_fault, disarm_faults, FaultKind, FaultPoint};
use flowd_authority::{DurableConfig, DurableStore};

/// Admit with a fixed key; errors collapse to (code, message) to keep the
/// Result small for clippy.
fn admit(
    store: &DurableStore,
    token: &str,
) -> Result<(String, bool), (flowd_authority::Code, String)> {
    store
        .admit_operation(
            token,
            "operation.read",
            None,
            "sync-fault-key",
            "digest-a",
            "read",
            "{}",
            false,
        )
        .map(|(id, recovered, _)| (id.to_string(), recovered))
        .map_err(|s| (s.code(), s.message().to_string()))
}

/// A post-rename directory sync failure is an ambiguous commit: the store
/// refuses the admission and publishes nothing. Full recovery semantics are
/// covered in `commit_recovery_mode.rs`.
#[test]
fn failed_parent_sync_rejects_admission_and_publishes_no_index_entry() {
    let store = DurableStore::new_in_memory("sync-fault", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-sync").unwrap();
    let token = token.as_str().to_string();

    arm_fault(FaultPoint::AdmissionRecordBefore, FaultKind::DirectorySync);
    let (code, message) =
        admit(&store, &token).expect_err("admission must fail when directory sync fails");
    assert_eq!(disarm_faults().len(), 1);

    assert_eq!(code, flowd_authority::Code::Unavailable);
    assert!(message.contains("sync"), "unexpected message: {}", message);
    assert!(
        message.contains("recovery required"),
        "unexpected message: {}",
        message
    );

    // Nothing was published for the ambiguous write: no idempotency entry,
    // no operation, no accepted audit line.
    assert!(store.lookup_request("op-sync", "sync-fault-key").is_err());
    let accepted = store
        .project_audit_records()
        .unwrap()
        .into_iter()
        .filter(|r| r.outcome == "accepted")
        .count();
    assert_eq!(accepted, 0);
}

#[test]
fn failed_parent_sync_rejects_credential_rotation() {
    let store = DurableStore::new_in_memory("sync-fault-sess", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-sync").unwrap();

    arm_fault(FaultPoint::SessionRecordBefore, FaultKind::DirectorySync);
    let code = store
        .rotate_credential(token.as_str(), 0)
        .unwrap_err()
        .code();
    assert_eq!(disarm_faults().len(), 1);

    assert_eq!(code, flowd_authority::Code::Internal);
    // The old credential must still resolve: nothing was rotated in memory.
    store.rotate_credential(token.as_str(), 0).unwrap();
}
