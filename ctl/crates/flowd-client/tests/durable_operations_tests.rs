// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_client::{ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient};
use forge_flowd_proto_grpc::{
    durable::{DurableConfig, DurableError},
    FlowdAdminService, FlowdService, SessionStore,
};
use forge_flowd_protocol::{
    BearerToken, Endpoint, EventKind, ExecutionSpec, OperationStatus, ProtocolError,
    SessionConstraints,
};
use std::path::PathBuf;
use std::time::Duration;
use tokio_stream::StreamExt;
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

struct TestHarness {
    pub port: u16,
    pub session_store: SessionStore,
    pub admin_token: BearerToken,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn start_durable_test_server(session_store: SessionStore, installation: &str) -> TestHarness {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let dir = fixtures_dir();
    let cert = std::fs::read_to_string(dir.join("server.crt")).expect("read cert");
    let key = std::fs::read_to_string(dir.join("server.key")).expect("read key");
    let identity = Identity::from_pem(cert, key);

    let (_info, _cred_id, admin_token) = session_store.bootstrap_operator("root-admin");

    let svc = FlowdService::new_with_session_store(installation, session_store.clone());
    let admin_svc = FlowdAdminService::new(session_store.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind port");
    let addr = listener.local_addr().expect("local addr");
    let port = addr.port();

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(ServerTlsConfig::new().identity(identity))
            .expect("tls config")
            .add_service(svc.create_server())
            .add_service(admin_svc.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
    });

    TestHarness {
        port,
        session_store,
        admin_token,
        _shutdown: shutdown_tx,
    }
}

fn make_client_config(
    port: u16,
    installation: &str,
    token: Option<BearerToken>,
) -> FlowdClientConfig {
    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");
    FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://127.0.0.1:{}", port),
            installation: installation.to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: token,
        request_timeout: Duration::from_secs(5),
        stream_idle_timeout: Duration::from_secs(60),
        tls_config: None,
    }
}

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

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: ignored test that calls the deleted
// CancelOperation through the client; delete it, or move its capacity checks onto the durable store directly.
#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_admit_or_busy_capacity_and_control_reservation() {
    let installation = "install-capacity";
    let config = DurableConfig {
        max_concurrent_operations: 3,
        control_reserved_slots: 1,
        ..Default::default()
    };

    let store = SessionStore::with_config(installation, config).expect("store");
    let harness = start_durable_test_server(store, installation).await;

    let (_info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec![
                "run.submit".to_string(),
                "operation.read".to_string(),
                "operation.cancel".to_string(),
            ],
            Some("p1".to_string()),
            SessionConstraints {
                max_concurrent_runs: Some(10),
                ..Default::default()
            },
            false,
            3600,
            None,
        )
        .expect("child session");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(user_token.clone()),
    ))
    .await
    .expect("client");

    // Admit 1st operation (occupies 1 work slot out of 2 total)
    let op1 = client
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["sleep 1".to_string()],
                ..Default::default()
            },
            "cap-key-1".to_string(),
        )
        .await
        .expect("submit op1");

    // Admit 2nd operation (occupies 2nd work slot; work capacity is now 2/2 full)
    let op2 = client
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["sleep 1".to_string()],
                ..Default::default()
            },
            "cap-key-2".to_string(),
        )
        .await
        .expect("submit op2");

    // Admit 3rd work operation: MUST receive ResourceExhausted immediately (admit-or-busy, no queue!)
    let op3_res = client
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["sleep 1".to_string()],
                ..Default::default()
            },
            "cap-key-3".to_string(),
        )
        .await;

    assert!(
        op3_res.is_err(),
        "Must be rejected when work capacity is full"
    );
    match op3_res.unwrap_err() {
        ClientError::Protocol(ProtocolError::ResourceExhausted(_)) => {}
        other => panic!("Expected ResourceExhausted, got {:?}", other),
    }

    // Now test control reservation: cancel_operation MUST succeed even though work capacity is full!
    let cancel_res = client.cancel_operation(op1).await.expect("cancel op1");
    assert_eq!(cancel_res.operation_id, op1);

    // Cancel op2 as well
    let cancel_res2 = client.cancel_operation(op2).await.expect("cancel op2");
    assert_eq!(cancel_res2.operation_id, op2);
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: ignored test that calls the deleted
// LookupRequest through the client; delete it, or move it onto the durable store directly.
#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_idempotency_recovery_conflict_and_retention_expiry() {
    let installation = "install-idemp";
    let config = DurableConfig {
        max_concurrent_operations: 10,
        control_reserved_slots: 2,
        result_retention_seconds: 1, // Short retention for testing expiry
        ..Default::default()
    };

    let store = SessionStore::with_config(installation, config).expect("store");
    let harness = start_durable_test_server(store, installation).await;

    let (_info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("p1".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child session");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(user_token.clone()),
    ))
    .await
    .expect("client");

    let spec = ExecutionSpec {
        project_id: "p1".to_string(),
        commands: vec!["echo hello".to_string()],
        ..Default::default()
    };

    // 1. First submission
    let op_id1 = client
        .submit_run(spec.clone(), "idemp-key-1".to_string())
        .await
        .expect("first submit");

    // 2. Identical replay: returns existing operation without error
    let op_id2 = client
        .submit_run(spec.clone(), "idemp-key-1".to_string())
        .await
        .expect("replay submit");
    assert_eq!(
        op_id1, op_id2,
        "Identical replay must return identical operation ID"
    );

    // 3. Lookup request returns the state
    let state = client
        .lookup_request("".to_string(), "idemp-key-1".to_string())
        .await
        .expect("lookup request");
    assert_eq!(state.operation_id, op_id1);

    // 4. Conflict: same idempotency key, different payload
    let different_spec = ExecutionSpec {
        project_id: "p1".to_string(),
        commands: vec!["echo completely different command".to_string()],
        ..Default::default()
    };
    let conflict_res = client
        .submit_run(different_spec, "idemp-key-1".to_string())
        .await;
    assert!(conflict_res.is_err(), "Payload mismatch must conflict");
    match conflict_res.unwrap_err() {
        ClientError::Protocol(ProtocolError::InvalidRequest(_)) => {}
        other => panic!("Expected InvalidRequest (conflict), got {:?}", other),
    }

    // 5. One-action delegation test:
    // Create a child session bound to a one-action digest
    let target_spec = ExecutionSpec {
        project_id: "p1".to_string(),
        commands: vec!["echo one-action-exec".to_string()],
        ..Default::default()
    };
    let canonical_digest = {
        let json = serde_json::to_string(&target_spec).unwrap();
        forge_flowd_proto_grpc::durable::hex_encode(
            &forge_flowd_proto_grpc::durable::sha256_digest(json.as_bytes()),
        )
    };

    let (_one_info, _one_cred, one_action_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("p1".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            Some(canonical_digest.clone()),
        )
        .expect("one action child");

    let one_action_client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(one_action_token.clone()),
    ))
    .await
    .expect("one action client");

    // First submit on one-action: succeeds and consumes the delegation
    let one_op_id = one_action_client
        .submit_run(target_spec.clone(), "one-action-key-1".to_string())
        .await
        .expect("first submit on one-action delegation");

    // Identical replay on one-action: recovers original operation without consuming quota or failing
    let replay_one_op_id = one_action_client
        .submit_run(target_spec.clone(), "one-action-key-1".to_string())
        .await
        .expect("identical replay on one-action delegation");
    assert_eq!(one_op_id, replay_one_op_id);

    // Attempting a second NEW effect on the consumed delegation: rejected!
    let second_submit_res = one_action_client
        .submit_run(target_spec.clone(), "one-action-key-2".to_string())
        .await;
    assert!(
        second_submit_res.is_err(),
        "Consumed one-action delegation must reject new operations"
    );
    match second_submit_res.unwrap_err() {
        ClientError::Protocol(ProtocolError::PolicyDenied(_)) => {}
        other => panic!(
            "Expected PolicyDenied for consumed one-action retry, got {:?}",
            other
        ),
    }

    // 6. Retention expiry: wait for retention (1s) to elapse
    tokio::time::sleep(Duration::from_millis(2100)).await;

    let expired_lookup = client
        .lookup_request("".to_string(), "idemp-key-1".to_string())
        .await;
    assert!(
        expired_lookup.is_err(),
        "Must be expired after retention period"
    );
    match expired_lookup.unwrap_err() {
        ClientError::Protocol(ProtocolError::ResultExpired(_)) => {}
        other => panic!("Expected ResultExpired, got {:?}", other),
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

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: ignored test that calls the deleted
// GetOperation and LookupRequest through the client; delete it, or move it onto the durable store directly.
#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_read_scope_isolation_for_operations() {
    let installation = "install-read-scope";
    let store = SessionStore::new(installation);
    let harness = start_durable_test_server(store, installation).await;

    // Create child session A and child session B (peers)
    let (_info_a, _cred_a, token_a) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("p1".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child a");

    let (_info_b, _cred_b, token_b) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("p1".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child b");

    let client_a = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(token_a),
    ))
    .await
    .expect("client a");

    let client_b = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(token_b),
    ))
    .await
    .expect("client b");

    let client_admin = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(harness.admin_token.clone()),
    ))
    .await
    .expect("admin client");

    // Client A submits an operation
    let op_id = client_a
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["echo hello".to_string()],
                ..Default::default()
            },
            "key-scope-1".to_string(),
        )
        .await
        .expect("submit op");

    // 1. Client A can read it
    let op_a = client_a
        .get_operation(op_id)
        .await
        .expect("client a can read");
    assert_eq!(op_a.operation_id, op_id);

    // 2. Admin (ancestor) can read it
    let op_admin = client_admin
        .get_operation(op_id)
        .await
        .expect("admin can read");
    assert_eq!(op_admin.operation_id, op_id);

    // 3. Client B (unrelated peer) CANNOT read it: PolicyDenied
    let op_b_res = client_b.get_operation(op_id).await;
    assert!(op_b_res.is_err(), "Peer must not be able to read op");
    match op_b_res.unwrap_err() {
        ClientError::Protocol(ProtocolError::PolicyDenied(_)) => {}
        other => panic!("Expected PolicyDenied, got {:?}", other),
    }

    // 4. Client B CANNOT lookup request of Client A
    let lookup_b_res = client_b
        .lookup_request(_info_a.session_id.clone(), "key-scope-1".to_string())
        .await;
    assert!(lookup_b_res.is_err(), "Peer must not be able to lookup op");
    match lookup_b_res.unwrap_err() {
        ClientError::Protocol(ProtocolError::PolicyDenied(_)) => {}
        other => panic!("Expected PolicyDenied, got {:?}", other),
    }
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: ignored test that calls the deleted
// GetOperation through the client; delete it, or check the final state through WatchOperation instead.
#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_watch_sequence_resumption_and_disconnect_survival() {
    let installation = "install-watch";
    let store = SessionStore::new(installation);
    let harness = start_durable_test_server(store, installation).await;

    let (_info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            Some("p1".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        installation,
        Some(user_token),
    ))
    .await
    .expect("client");

    let op_id = client
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["echo hello".to_string()],
                ..Default::default()
            },
            "watch-key-1".to_string(),
        )
        .await
        .expect("submit");

    // 1. Connect watch stream, collect first event, then disconnect (drop stream)
    {
        let mut stream = client.watch_operation(op_id, 0).await.expect("watch 1");
        let first = stream.next().await;
        assert!(first.is_some(), "Must receive initial event");
        // Drop stream right here! Disconnect survival: the operation must continue running!
    }

    // Wait for the background worker to finish executing the operation
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Operation must have finished successfully despite the watcher disconnect!
    let op = client.get_operation(op_id).await.expect("get operation");
    assert_eq!(op.status, OperationStatus::Succeeded);
    assert!(!op.events.is_empty(), "Events were persisted");

    // 2. Sequence resumption: reconnect with from_sequence = 2
    let mut resume_stream = client
        .watch_operation(op_id, 2)
        .await
        .expect("resume stream");
    let mut received_sequences = Vec::new();
    while let Some(res) = resume_stream.next().await {
        let ev = res.expect("event ok");
        received_sequences.push(ev.sequence);
    }
    assert!(
        received_sequences.iter().all(|&seq| seq >= 2 || seq == 0),
        "All resumed events must have sequence >= 2 (or 0 for progress/gap), got {:?}",
        received_sequences
    );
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
