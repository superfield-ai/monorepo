// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::{durable::DurableError, SessionStore};
use forge_flowd_protocol::{EventKind, OperationStatus, SessionConstraints};

#[tokio::test]
async fn test_storage_persistence_and_crash_recovery() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage_dir = tmp.path().join("flowd_storage");
    let installation = "install-storage-test";

    let op_id_admitted;
    // 1. Create store, populate session, admit op, transition to Running
    {
        let store = SessionStore::create_or_open(&storage_dir, installation).expect("create store");
        let durable = store.durable();

        store.register_simple_session(
            "test-token",
            "session-pers-1",
            vec!["run.submit".to_string(), "operation.read".to_string()],
            u64::MAX,
        );

        let (op_id, recovered, _) = store
            .admit_operation(
                "test-token",
                "run.submit",
                Some("proj-1"),
                "idemp-pers-1",
                "digest-pers-1",
                true,
            )
            .expect("admit op");
        assert!(!recovered);
        op_id_admitted = op_id;

        // Transition to Running
        durable
            .transition_operation_status(&op_id, OperationStatus::Running)
            .expect("transition running");

        // Verify physical file-per-object directory layout on disk
        let op_file = storage_dir
            .join("operations")
            .join(format!("{}.json", op_id));
        assert!(
            op_file.exists(),
            "Operation file must exist at {}",
            op_file.display()
        );
        let op_content = std::fs::read_to_string(&op_file).expect("read op file");
        assert!(
            op_content.contains("\"running\""),
            "Operation status must be recorded as running"
        );

        // The canonical admission record is the commit point; the
        // idempotency table is rebuilt from it on open.
        let admission_file = storage_dir
            .join("admissions")
            .join(format!("{}.json", op_id));
        assert!(
            admission_file.exists(),
            "Admission record must exist at {}",
            admission_file.display()
        );

        let sess_file = storage_dir.join("sessions").join("session-pers-1.json");
        assert!(
            sess_file.exists(),
            "Session file must exist at {}",
            sess_file.display()
        );
    }

    // 2. Reopen store on existing directory: verify data survived & Running transitions to Reconciling
    {
        let reopened_store = SessionStore::open(&storage_dir, installation).expect("reopen store");
        let durable = reopened_store.durable();

        let session = durable
            .get_session("session-pers-1")
            .unwrap()
            .expect("session survived");
        assert_eq!(session.session_id, "session-pers-1");

        // Operation must have transitioned from Running to Reconciling per crash recovery!
        let op = durable
            .get_operation(&op_id_admitted)
            .unwrap()
            .expect("op survived");
        assert_eq!(
            op.status,
            OperationStatus::Reconciling,
            "Running op must become Reconciling on crash recovery"
        );

        // Idempotency lookup must recover the reconciled state
        let state = durable
            .lookup_request("session-pers-1", "idemp-pers-1")
            .expect("lookup survived");
        assert_eq!(state.status, OperationStatus::Reconciling);
    }

    // 3. Refuse silent recreation when opening a nonexistent storage directory
    let missing_path = tmp.path().join("nonexistent_storage");
    let open_err = SessionStore::open(&missing_path, installation);
    assert!(open_err.is_err(), "Must refuse missing storage directory");
    match open_err.unwrap_err() {
        DurableError::MissingDatabase(_) => {}
        other => panic!("Expected MissingDatabase error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_orphaned_temp_file_sweep_on_startup() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage_dir = tmp.path().join("flowd_sweep_test");
    let installation = "install-sweep-test";

    // 1. Create store and plant some orphaned temp files
    {
        let _store =
            SessionStore::create_or_open(&storage_dir, installation).expect("create store");
        let orphan1 = storage_dir.join("operations").join("op1.json.tmp.1234_1");
        let orphan2 = storage_dir
            .join("idempotency")
            .join("sess__key.json.tmp.5678_2");
        let orphan3 = storage_dir.join("sessions").join("sess.json.tmp.9999_3");

        std::fs::write(&orphan1, b"partial temp data 1").expect("write orphan1");
        std::fs::write(&orphan2, b"partial temp data 2").expect("write orphan2");
        std::fs::write(&orphan3, b"partial temp data 3").expect("write orphan3");

        assert!(orphan1.exists());
        assert!(orphan2.exists());
        assert!(orphan3.exists());
    }

    // 2. Re-open store: startup sweep must delete orphaned temp files
    {
        let _store = SessionStore::open(&storage_dir, installation).expect("open store");

        let orphan1 = storage_dir.join("operations").join("op1.json.tmp.1234_1");
        let orphan2 = storage_dir
            .join("idempotency")
            .join("sess__key.json.tmp.5678_2");
        let orphan3 = storage_dir.join("sessions").join("sess.json.tmp.9999_3");

        assert!(
            !orphan1.exists(),
            "Orphaned temp file 1 must be swept on startup"
        );
        assert!(
            !orphan2.exists(),
            "Orphaned temp file 2 must be swept on startup"
        );
        assert!(
            !orphan3.exists(),
            "Orphaned temp file 3 must be swept on startup"
        );
    }
}

#[tokio::test]
async fn test_state_machine_transitions_and_crash_recovery() {
    let installation = "install-fsm";
    let store = SessionStore::new(installation);
    let durable = store.durable();

    store.register_simple_session(
        "token-fsm",
        "session-fsm",
        vec!["run.submit".to_string()],
        u64::MAX,
    );

    let (op_id, _, _) = store
        .admit_operation(
            "token-fsm",
            "run.submit",
            None,
            "fsm-key-1",
            "fsm-digest-1",
            true,
        )
        .expect("admit op");

    // Accepted -> Running: valid
    assert!(durable
        .transition_operation_status(&op_id, OperationStatus::Running)
        .is_ok());

    // Running -> Succeeded: valid
    assert!(durable
        .transition_operation_status(&op_id, OperationStatus::Succeeded)
        .is_ok());

    // Succeeded -> Running: invalid (terminal state!)
    let invalid = durable.transition_operation_status(&op_id, OperationStatus::Running);
    assert!(invalid.is_err(), "Terminal state transition must fail");
    match invalid.unwrap_err() {
        DurableError::InvalidTransition { from, to } => {
            assert_eq!(from, OperationStatus::Succeeded);
            assert_eq!(to, OperationStatus::Running);
        }
        other => panic!("Expected InvalidTransition, got {:?}", other),
    }

    // Crash recovery: uncompleted operations in Accepted / Running / Cancelling -> Reconciling
    let (op2, _, _) = store
        .admit_operation(
            "token-fsm",
            "run.submit",
            None,
            "fsm-key-2",
            "fsm-digest-2",
            true,
        )
        .expect("admit op2");
    let (op3, _, _) = store
        .admit_operation(
            "token-fsm",
            "run.submit",
            None,
            "fsm-key-3",
            "fsm-digest-3",
            true,
        )
        .expect("admit op3");
    let _ = durable.transition_operation_status(&op3, OperationStatus::Running);

    let reconciled = durable.reconcile_crash_recovery().expect("reconcile");
    assert!(reconciled.contains(&op2));
    assert!(reconciled.contains(&op3));

    let state2 = durable.get_operation(&op2).unwrap().unwrap();
    let state3 = durable.get_operation(&op3).unwrap().unwrap();
    assert_eq!(state2.status, OperationStatus::Reconciling);
    assert_eq!(state3.status, OperationStatus::Reconciling);

    // Reconciling -> Running or Cancelled is valid
    assert!(durable
        .transition_operation_status(&op2, OperationStatus::Running)
        .is_ok());
    assert!(durable
        .transition_operation_status(&op3, OperationStatus::Cancelled)
        .is_ok());
}

#[tokio::test]
async fn test_audit_projection_jsonl_no_credentials_attribution() {
    let installation = "install-audit";
    let store = SessionStore::new(installation);
    let durable = store.durable();

    let (_info, _cred, admin_token) = store.bootstrap_operator("root-admin");

    // Create a child session
    let (_child_info, _child_cid, child_token) = store
        .create_child_session(
            admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("proj-audit".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child");

    // Admit an operation
    let (op_id, _, _) = store
        .admit_operation(
            child_token.as_str(),
            "run.submit",
            Some("proj-audit"),
            "audit-key-1",
            "audit-digest-1",
            true,
        )
        .expect("admit");

    // Transition status and append events
    let _ = durable.transition_operation_status(&op_id, OperationStatus::Running);
    let _ = durable.append_event(
        &op_id,
        EventKind::Stdout,
        serde_json::json!({"stdout": "hello audit"}),
    );
    let _ = durable.transition_operation_status(&op_id, OperationStatus::Succeeded);

    // Project audit records to JSONL
    let jsonl = durable.project_audit_jsonl().expect("audit jsonl");
    assert!(!jsonl.is_empty());

    // Verify every line is valid JSON and none contains secrets
    for line in jsonl.lines() {
        let parsed: serde_json::Value = serde_json::from_str(line).expect("valid json line");
        assert!(parsed.get("session_id").is_some());
        assert!(parsed.get("operation_id").is_some());
        assert!(parsed.get("method").is_some());
        assert!(parsed.get("timestamp").is_some());

        // Invariant: no raw bearer tokens or secret credential values in audit records!
        assert!(
            !line.contains(admin_token.as_str()),
            "Audit log leaked admin token!"
        );
        assert!(
            !line.contains(child_token.as_str()),
            "Audit log leaked child token!"
        );
    }

    // Verify caller-local write recording
    let records = durable.project_audit_records().expect("audit records");
    let methods: Vec<String> = records.into_iter().map(|r| r.method).collect();
    assert!(methods.contains(&"session.bootstrap".to_string()));
    assert!(methods.contains(&"session.create_child".to_string()));
    assert!(methods.contains(&"run.submit".to_string()));
}
