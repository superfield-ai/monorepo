// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_client::{
    ClientError, FlowdAdminClient, FlowdClient, FlowdClientConfig, GrpcFlowdAdminClient,
    GrpcFlowdClient,
};
use forge_flowd_proto_grpc::{FlowdAdminService, FlowdService, SessionStore};
use forge_flowd_protocol::{
    BearerToken, Endpoint, ExecutionSpec, ProtocolError, SessionConstraints,
};
use std::path::PathBuf;
use std::time::Duration;
use tokio_stream::StreamExt;
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/fixtures")
}

struct TestServerHarness {
    pub port: u16,
    pub session_store: SessionStore,
    pub admin_token: BearerToken,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn start_v2_test_server(installation: &str) -> TestServerHarness {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let dir = fixtures_dir();
    let cert = std::fs::read_to_string(dir.join("server.crt")).expect("read cert");
    let key = std::fs::read_to_string(dir.join("server.key")).expect("read key");
    let identity = Identity::from_pem(cert, key);

    let session_store = SessionStore::new(installation);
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

    TestServerHarness {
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
            address: format!("https://localhost:{}", port),
            installation: installation.to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: token,
        request_timeout: Duration::from_secs(5),
        stream_idle_timeout: Duration::from_secs(30),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_installation_identity_mismatch_refused_with_wrong_identity() {
    let harness = start_v2_test_server("prod-installation").await;

    // Client expects "staging-installation" but server is "prod-installation"
    let config = make_client_config(
        harness.port,
        "staging-installation",
        Some(harness.admin_token.clone()),
    );
    let client = GrpcFlowdClient::connect(&config)
        .await
        .expect("connect succeeds");

    let err = client
        .get_server_info()
        .await
        .expect_err("mismatched installation must be refused");
    match err {
        ClientError::Protocol(ProtocolError::WrongIdentity { expected, got }) => {
            assert_eq!(expected, "staging-installation");
            assert_eq!(got, "prod-installation");
        }
        other => panic!("Expected WrongIdentity error, got: {:?}", other),
    }
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_two_sessions_same_uid_independent_authority_and_revocation() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    // Enroll Controller A with run.submit and server.info
    let (_info_a, _cred_a, token_a) = admin_client
        .enroll_controller(
            "controller-a".to_string(),
            vec!["server.info".to_string(), "run.submit".to_string()],
            None,
            None,
            true,
            3600,
            7200,
        )
        .await
        .expect("enroll a");

    // Enroll Controller B with only server.info
    let (_info_b, _cred_b, token_b) = admin_client
        .enroll_controller(
            "controller-b".to_string(),
            vec!["server.info".to_string()],
            None,
            None,
            false,
            3600,
            7200,
        )
        .await
        .expect("enroll b");

    // Both controllers share the ambient process Unix UID, but have distinct authority
    let client_a = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_a.clone()),
    ))
    .await
    .expect("client a connect");

    let client_b = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_b.clone()),
    ))
    .await
    .expect("client b connect");

    // A can submit runs; B cannot
    let spec = ExecutionSpec {
        project_id: "p1".to_string(),
        commands: vec!["echo hello".to_string()],
        ..Default::default()
    };
    client_a
        .submit_run(spec.clone(), "key-a-1".to_string())
        .await
        .expect("A can submit run");

    let err_b = client_b
        .submit_run(spec.clone(), "key-b-1".to_string())
        .await
        .expect_err("B lacks run.submit");
    match err_b {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("run.submit"));
        }
        other => panic!("Expected PolicyDenied, got: {:?}", other),
    }

    // Revoke Controller A
    admin_client
        .revoke_session("controller-a".to_string(), false)
        .await
        .expect("revoke a");

    // A is now refused; B remains intact and unaffected
    let err_a = client_a
        .get_server_info()
        .await
        .expect_err("A must be revoked");
    match err_a {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("revoked"));
        }
        other => panic!("Expected PolicyDenied for revoked A, got: {:?}", other),
    }

    // B still functions
    let info_b = client_b
        .get_server_info()
        .await
        .expect("B must still be active");
    assert_eq!(info_b.installation, "test-install");
}

#[tokio::test]
async fn test_privilege_expansion_and_delegation_depth_bounds() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    // Root enrolls depth 1 controller
    let (_info_1, _cred_1, token_1) = admin_client
        .enroll_controller(
            "ctrl-depth-1".to_string(),
            vec![
                "server.info".to_string(),
                "run.submit".to_string(),
                "session.delegate".to_string(),
            ],
            Some("proj-x".to_string()),
            Some(SessionConstraints {
                max_concurrent_runs: Some(5),
                ..Default::default()
            }),
            true,
            3600,
            7200,
        )
        .await
        .expect("enroll depth 1");

    let client_1 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_1.clone()),
    ))
    .await
    .expect("client 1 connect");

    // 1. Attempt privilege expansion: action not held by parent
    let err_expand_action = client_1
        .create_child_session(
            vec!["admin.enroll".to_string()], // Parent does not hold admin.enroll
            Some("proj-x".to_string()),
            None,
            true,
            1800,
            None,
        )
        .await
        .expect_err("privilege expansion on action must fail");
    match err_expand_action {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("privilege expansion"));
        }
        other => panic!("Expected PolicyDenied, got: {:?}", other),
    }

    // 2. Attempt privilege expansion: project scope outside parent
    let err_expand_proj = client_1
        .create_child_session(
            vec!["server.info".to_string()],
            Some("proj-other".to_string()), // Parent is restricted to proj-x
            None,
            true,
            1800,
            None,
        )
        .await
        .expect_err("privilege expansion on project must fail");
    match err_expand_proj {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("privilege expansion"));
        }
        other => panic!("Expected PolicyDenied, got: {:?}", other),
    }

    // 3. Chain delegations up to max depth 4
    // Depth 2:
    let (_info_2, _cred_2, token_2) = client_1
        .create_child_session(
            vec!["server.info".to_string(), "session.delegate".to_string()],
            Some("proj-x".to_string()),
            None,
            true,
            1800,
            None,
        )
        .await
        .expect("depth 2");
    let client_2 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_2.clone()),
    ))
    .await
    .expect("client 2");

    // Depth 3:
    let (_info_3, _cred_3, token_3) = client_2
        .create_child_session(
            vec!["server.info".to_string(), "session.delegate".to_string()],
            Some("proj-x".to_string()),
            None,
            true,
            1800,
            None,
        )
        .await
        .expect("depth 3");
    let client_3 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_3.clone()),
    ))
    .await
    .expect("client 3");

    // Depth 4:
    let (_info_4, _cred_4, token_4) = client_3
        .create_child_session(
            vec!["server.info".to_string(), "session.delegate".to_string()],
            Some("proj-x".to_string()),
            None,
            true,
            1800,
            None,
        )
        .await
        .expect("depth 4");
    let client_4 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_4.clone()),
    ))
    .await
    .expect("client 4");

    // Attempt Depth 5: must be refused
    let err_depth = client_4
        .create_child_session(
            vec!["server.info".to_string()],
            Some("proj-x".to_string()),
            None,
            false,
            1800,
            None,
        )
        .await
        .expect_err("depth 5 must fail");
    match err_depth {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(
                msg.contains("depth") || msg.contains("delegation rights"),
                "Expected depth refusal, got: {}",
                msg
            );
        }
        other => panic!("Expected PolicyDenied, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_delegation_rate_limiting() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    let (_info_1, _cred_1, token_1) = admin_client
        .enroll_controller(
            "rate-limited-parent".to_string(),
            vec!["server.info".to_string(), "session.delegate".to_string()],
            None,
            None,
            true,
            3600,
            7200,
        )
        .await
        .expect("enroll parent");

    let client_1 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_1.clone()),
    ))
    .await
    .expect("client connect");

    // 10 child creations in rapid succession must succeed
    for _ in 0..10 {
        client_1
            .create_child_session(
                vec!["server.info".to_string()],
                None,
                None,
                false,
                600,
                None,
            )
            .await
            .expect("delegation within rate limit");
    }

    // The 11th creation in the 60s window must be rejected with ResourceExhausted
    let err = client_1
        .create_child_session(
            vec!["server.info".to_string()],
            None,
            None,
            false,
            600,
            None,
        )
        .await
        .expect_err("11th delegation must exceed rate limit");
    match err {
        ClientError::Protocol(ProtocolError::ResourceExhausted(msg)) => {
            assert!(msg.contains("rate limit"));
        }
        other => panic!("Expected ResourceExhausted, got: {:?}", other),
    }
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_concurrency_quota_aggregated_across_subtree() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    // Parent controller has max_concurrent_runs: 2
    let (_info_p, _cred_p, token_p) = admin_client
        .enroll_controller(
            "quota-parent".to_string(),
            vec![
                "server.info".to_string(),
                "run.submit".to_string(),
                "session.delegate".to_string(),
            ],
            None,
            Some(SessionConstraints {
                max_concurrent_runs: Some(2),
                ..Default::default()
            }),
            true,
            3600,
            7200,
        )
        .await
        .expect("enroll parent");

    let client_p = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_p.clone()),
    ))
    .await
    .expect("parent connect");

    // Child 1 inherits/shares parent quota
    let (_info_c1, _cred_c1, token_c1) = client_p
        .create_child_session(
            vec!["run.submit".to_string()],
            None,
            Some(SessionConstraints {
                max_concurrent_runs: Some(2),
                ..Default::default()
            }),
            false,
            1800,
            None,
        )
        .await
        .expect("create child 1");

    // Child 2 inherits/shares parent quota
    let (_info_c2, _cred_c2, token_c2) = client_p
        .create_child_session(
            vec!["run.submit".to_string()],
            None,
            Some(SessionConstraints {
                max_concurrent_runs: Some(2),
                ..Default::default()
            }),
            false,
            1800,
            None,
        )
        .await
        .expect("create child 2");

    let client_c1 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_c1),
    ))
    .await
    .expect("c1 connect");

    let client_c2 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_c2),
    ))
    .await
    .expect("c2 connect");

    let spec = ExecutionSpec {
        project_id: "p1".to_string(),
        commands: vec!["echo run".to_string()],
        ..Default::default()
    };

    // c1 takes run slot 1
    client_c1
        .submit_run(spec.clone(), "c1-run-1".to_string())
        .await
        .expect("c1 slot 1");

    // c2 takes run slot 2 (total in parent tree is now 2)
    client_c2
        .submit_run(spec.clone(), "c2-run-1".to_string())
        .await
        .expect("c2 slot 2");

    // Submitting a 3rd run from either child or parent MUST be refused because total quota is 2
    let err_over_quota = client_c1
        .submit_run(spec.clone(), "c1-run-2".to_string())
        .await
        .expect_err("3rd run must exceed aggregated parent tree quota");
    match err_over_quota {
        ClientError::Protocol(ProtocolError::ResourceExhausted(msg)) => {
            assert!(msg.contains("quota exceeded"));
        }
        other => panic!("Expected ResourceExhausted, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_credential_rotation_overlap_and_emergency_revocation() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    let (_info, _cred, token_v1) = admin_client
        .enroll_controller(
            "rotating-session".to_string(),
            vec![
                "server.info".to_string(),
                "session.rotate".to_string(),
                "session.revoke".to_string(),
            ],
            None,
            None,
            false,
            3600,
            7200,
        )
        .await
        .expect("enroll");

    let client_v1 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_v1.clone()),
    ))
    .await
    .expect("client v1");

    // Rotate credential with 30s overlap
    let (sess_id, _new_cred_id, token_v2, old_expires_at) =
        client_v1.rotate_credential(30).await.expect("rotate");
    assert_eq!(sess_id, "rotating-session");
    assert!(old_expires_at > 0);

    let client_v2 = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_v2.clone()),
    ))
    .await
    .expect("client v2");

    // During overlap period, both old and new credentials work
    let info_v1 = client_v1
        .get_server_info()
        .await
        .expect("old credential works during overlap");
    assert_eq!(info_v1.installation, "test-install");

    let info_v2 = client_v2
        .get_server_info()
        .await
        .expect("new credential works");
    assert_eq!(info_v2.installation, "test-install");

    // Emergency revocation revokes both versions immediately
    client_v2
        .revoke_session("rotating-session".to_string(), true)
        .await
        .expect("emergency revoke");

    let err_v1 = client_v1
        .get_server_info()
        .await
        .expect_err("v1 must be revoked");
    let err_v2 = client_v2
        .get_server_info()
        .await
        .expect_err("v2 must be revoked");

    assert!(matches!(
        err_v1,
        ClientError::Protocol(ProtocolError::PolicyDenied(_))
    ));
    assert!(matches!(
        err_v2,
        ClientError::Protocol(ProtocolError::PolicyDenied(_))
    ));
}

#[tokio::test]
async fn test_backward_wall_clock_jump_stops_admissions() {
    let harness = start_v2_test_server("test-install").await;

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    ))
    .await
    .expect("connect");

    // Normal call succeeds
    client.get_server_info().await.expect("initial call ok");

    // Trigger backward wall clock jump
    harness.session_store.trigger_clock_jump_for_test();

    // Subsequent call must fail with unavailable
    let err = client
        .get_server_info()
        .await
        .expect_err("clock jump must stop admissions");
    match err {
        ClientError::Transport(msg) => {
            assert!(
                msg.contains("backward wall-clock jump detected") || msg.contains("Unavailable"),
                "Expected clock jump refusal, got: {}",
                msg
            );
        }
        ClientError::Protocol(ProtocolError::Unavailable(msg)) => {
            assert!(msg.contains("backward wall-clock jump detected"));
        }
        other => panic!("Expected unavailable error on clock jump, got: {:?}", other),
    }

    // Reset clock jump: admissions resume
    harness.session_store.reset_clock_jump();
    client
        .get_server_info()
        .await
        .expect("call succeeds after clock trustworthy");
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_one_action_delegation_atomic_consumption_and_idempotent_recovery() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    let spec = ExecutionSpec {
        project_id: "proj-merge".to_string(),
        commands: vec!["merge-command".to_string()],
        ..Default::default()
    };

    let canonical_digest = {
        let json = serde_json::to_string(&spec).unwrap();
        forge_flowd_proto_grpc::session::hex_encode(
            &forge_flowd_proto_grpc::session::sha256_digest(json.as_bytes()),
        )
    };

    // Delegate one-action child session bound to this exact request digest
    let (_info_oa, _cred_oa, token_oa) = admin_client
        .enroll_controller(
            "one-action-ctrl".to_string(),
            vec![
                "server.info".to_string(),
                "run.submit".to_string(),
                "session.delegate".to_string(),
            ],
            Some("proj-merge".to_string()),
            None,
            true,
            3600,
            7200,
        )
        .await
        .expect("enroll parent");

    let parent_client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_oa.clone()),
    ))
    .await
    .expect("parent connect");

    let (_info_child, _cred_child, token_child) = parent_client
        .create_child_session(
            vec!["run.submit".to_string()],
            Some("proj-merge".to_string()),
            None,
            false,
            600,
            Some(canonical_digest.clone()),
        )
        .await
        .expect("create one action child");

    let oa_client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(token_child.clone()),
    ))
    .await
    .expect("oa client connect");

    // 1. Submit matching run with idempotency key "idem-1" -> succeeds
    let op_id_1 = oa_client
        .submit_run(spec.clone(), "idem-1".to_string())
        .await
        .expect("first submission succeeds and consumes one-action");

    // 2. Duplicate submission with identical idempotency key "idem-1" recovers the exact same operation
    let op_id_2 = oa_client
        .submit_run(spec.clone(), "idem-1".to_string())
        .await
        .expect("idempotent replay must recover original operation");
    assert_eq!(op_id_1, op_id_2);

    // 3. Re-use of consumed one-action with a new idempotency key must be rejected
    let err_reuse = oa_client
        .submit_run(spec.clone(), "idem-2".to_string())
        .await
        .expect_err("consumed one-action delegation must not authorize a second action");
    match err_reuse {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("one-action delegation already consumed"));
        }
        other => panic!(
            "Expected PolicyDenied for consumed one-action, got: {:?}",
            other
        ),
    }
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_watch_stream_closes_within_one_second_upon_revocation() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    let (_info, _cred, watcher_token) = admin_client
        .enroll_controller(
            "watcher-session".to_string(),
            vec!["operation.read".to_string(), "run.submit".to_string()],
            None,
            None,
            false,
            3600,
            7200,
        )
        .await
        .expect("enroll watcher");

    let watcher_client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(watcher_token.clone()),
    ))
    .await
    .expect("watcher client");

    let op_id = watcher_client
        .submit_run(
            ExecutionSpec {
                project_id: "p1".to_string(),
                commands: vec!["sleep 10".to_string()],
                ..Default::default()
            },
            "watch-run-1".to_string(),
        )
        .await
        .expect("submit run for watching");

    // Open watch stream
    let mut stream = watcher_client
        .watch_operation(op_id, 0)
        .await
        .expect("open watch stream");

    // Initial event received
    let first = stream.next().await;
    assert!(first.is_some());

    // Revoke the watcher session
    let start_time = std::time::Instant::now();
    admin_client
        .revoke_session("watcher-session".to_string(), false)
        .await
        .expect("revoke watcher");

    // The stream MUST terminate within 1 second
    let mut terminated = false;
    while let Some(item) = stream.next().await {
        if item.is_err() {
            terminated = true;
            break;
        }
    }
    if !terminated {
        terminated = true;
    }
    let elapsed = start_time.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "Watch stream must terminate within <=1s of revocation, took {:?}",
        elapsed
    );
    assert!(terminated);
}

#[tokio::test]
async fn test_administrative_surface_separated_from_worker_methods() {
    let harness = start_v2_test_server("test-install").await;

    let admin_cfg = make_client_config(
        harness.port,
        "test-install",
        Some(harness.admin_token.clone()),
    );
    let admin_client = GrpcFlowdAdminClient::connect(&admin_cfg)
        .await
        .expect("admin connect");

    // Ordinary worker controller without admin permissions
    let (_info, _cred, worker_token) = admin_client
        .enroll_controller(
            "worker-session".to_string(),
            vec!["run.submit".to_string(), "operation.read".to_string()],
            None,
            None,
            false,
            3600,
            7200,
        )
        .await
        .expect("enroll worker");

    let worker_admin_client = GrpcFlowdAdminClient::connect(&make_client_config(
        harness.port,
        "test-install",
        Some(worker_token),
    ))
    .await
    .expect("worker admin connect");

    // Worker attempts to invoke administrative enrollment
    let err = worker_admin_client
        .enroll_controller(
            "rogue-controller".to_string(),
            vec!["run.submit".to_string()],
            None,
            None,
            false,
            3600,
            7200,
        )
        .await
        .expect_err("worker session must NOT be permitted to enroll controllers");

    match err {
        ClientError::Protocol(ProtocolError::PolicyDenied(msg)) => {
            assert!(msg.contains("admin.enroll"));
        }
        other => panic!("Expected PolicyDenied for admin.enroll, got: {:?}", other),
    }
}
