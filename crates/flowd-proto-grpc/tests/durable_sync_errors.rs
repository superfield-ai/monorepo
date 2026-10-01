use forge_flowd_proto_grpc::durable::set_parent_sync_fault;
use forge_flowd_proto_grpc::{DurableConfig, DurableStore};

/// Admit with a fixed key; errors collapse to (code, message) to keep the
/// Result small for clippy.
fn admit(store: &DurableStore, token: &str) -> Result<(String, bool), (tonic::Code, String)> {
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

#[test]
fn failed_parent_sync_rejects_admission_and_publishes_no_index_entry() {
    let store = DurableStore::new_in_memory("sync-fault", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-sync").unwrap();
    let token = token.as_str().to_string();

    set_parent_sync_fault(true);
    let (code, message) =
        admit(&store, &token).expect_err("admission must fail when directory sync fails");
    set_parent_sync_fault(false);

    assert_eq!(code, tonic::Code::Internal);
    assert!(message.contains("sync"), "unexpected message: {}", message);

    // The same key must now admit fresh: no idempotency or operation entry
    // was published for the failed write.
    let (op_id, recovered) = admit(&store, &token).expect("admission succeeds once sync works");
    assert!(!recovered, "failed admission must not leave an index entry");

    // Only the successful admission reached the audit log.
    let accepted: Vec<_> = store
        .project_audit_records()
        .unwrap()
        .into_iter()
        .filter(|r| r.outcome == "accepted")
        .collect();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].operation_id, op_id);
}

#[test]
fn failed_parent_sync_rejects_credential_rotation() {
    let store = DurableStore::new_in_memory("sync-fault-sess", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-sync").unwrap();

    set_parent_sync_fault(true);
    let code = store
        .rotate_credential(token.as_str(), 0)
        .unwrap_err()
        .code();
    set_parent_sync_fault(false);

    assert_eq!(code, tonic::Code::Internal);
    // The old credential must still resolve: nothing was rotated in memory.
    store.rotate_credential(token.as_str(), 0).unwrap();
}
