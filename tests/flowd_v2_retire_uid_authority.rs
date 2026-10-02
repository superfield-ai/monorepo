mod support;

use forge_core::bound::wire::{self, GateRequest, GateResponse, RunStepRequest, RunStepResponse};
use forge_core::config::DEFAULT_FLOWD_INSTALLATION;
use forge_flowd::config::{validate_flowd_config, FlowdConfig, LegacyListenerMode, PushConfig};
use forge_flowd::gate::GateContext;
use forge_flowd::peercred::{OsAdmissionAudit, PeerCred};
use forge_flowd::proto_grpc::{FlowdService, SessionStore};
use forge_flowd::server::{self, NodeGrants, ServerRoots};
use forge_flowd::tonic;
use forge_flowd_client::{
    ClientError, DeploymentProfile, DeploymentVerifier, DowngradeMatrix, DowngradeScenario,
    FallbackPolicy,
};
use forge_flowd_protocol::{Endpoint, ProtocolError};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn make_scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-test-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_downgrade_matrix_forbids_downgrade_retry_and_fallback() {
    // 1. Every scenario in the canonical downgrade matrix must forbid downgrade, v1 retry,
    // and local daemon fallback.
    for &scenario in DowngradeMatrix::all_scenarios() {
        let decision = DowngradeMatrix::evaluate(scenario);
        assert_eq!(decision.scenario, scenario);
        assert!(
            !decision.downgrade_permitted,
            "downgrade must be forbidden for {:?}",
            scenario
        );
        assert!(
            !decision.v1_retry_permitted,
            "v1 retry must be forbidden for {:?}",
            scenario
        );
        assert!(
            !decision.local_daemon_fallback_permitted,
            "local daemon fallback must be forbidden for {:?}",
            scenario
        );
        assert!(
            !decision.rationale.is_empty(),
            "rationale must be provided for {:?}",
            scenario
        );
    }

    // 2. Client error classification into downgrade scenarios.
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::WrongIdentity {
                expected: "prod".into(),
                got: "dev".into()
            }
        )),
        Some(DowngradeScenario::WrongServerIdentity)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::Unauthenticated("missing credential".into())
        )),
        Some(DowngradeScenario::MissingCredential)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::Unauthenticated("token expired".into())
        )),
        Some(DowngradeScenario::ExpiredCredential)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::Unauthenticated("session revoked".into())
        )),
        Some(DowngradeScenario::RevokedSession)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::Unauthenticated("unknown token".into())
        )),
        Some(DowngradeScenario::UnknownCredential)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(ProtocolError::Unavailable(
            "service offline".into()
        ))),
        Some(DowngradeScenario::UnavailableEndpoint)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Transport(
            "connection refused".into()
        )),
        Some(DowngradeScenario::UnavailableEndpoint)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::UnsupportedProtocol("version 99".into())
        )),
        Some(DowngradeScenario::UnsupportedVersion)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::InvalidRequest("unknown required capability".into())
        )),
        Some(DowngradeScenario::UnknownRequiredCapability)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Protocol(
            ProtocolError::PolicyDenied("action rejected".into())
        )),
        Some(DowngradeScenario::PolicyDenied)
    );
    assert_eq!(
        DowngradeMatrix::classify_client_error(&ClientError::Tls("bad certificate".into())),
        Some(DowngradeScenario::WrongServerIdentity)
    );

    // 3. Fallback policy: Unavailable external authority NEVER falls back to local developer daemon.
    let ep = Endpoint {
        address: "https://auth.internal:7443".to_string(),
        installation: "inst-prod".to_string(),
        trust: "trust.pem".to_string(),
        session: "token".to_string(),
    };
    let err = ClientError::Protocol(ProtocolError::Unavailable("authority unreachable".into()));
    assert!(!FallbackPolicy::allows_fallback_from_external_to_local(
        &ep, &err
    ));
}

#[test]
fn test_legacy_listener_modes() {
    let temp_dir = make_scratch_dir("legacy-modes");
    let socket_path = temp_dir.join("flowd.sock");

    // Initialize session store with one valid session
    let store = SessionStore::new(DEFAULT_FLOWD_INSTALLATION);
    let valid_token = "valid-test-token";
    store.register_simple_session(
        valid_token,
        "test-session-1",
        vec!["run.submit".into(), "gate.perform".into()],
        u64::MAX,
    );

    let roots = ServerRoots {
        run_root: temp_dir.join("run"),
        cache_root: temp_dir.join("cache"),
        log_root: temp_dir.join("log"),
        default_proxy: None,
        profile: Default::default(),
    };
    std::fs::create_dir_all(&roots.cache_root).unwrap();
    std::fs::create_dir_all(&roots.run_root).unwrap();
    std::fs::create_dir_all(&roots.log_root).unwrap();

    let store_clone = store.clone();
    let gate_ctx = GateContext {
        legacy_listener_mode: Some(LegacyListenerMode::SessionRouted),
        session_store: Some(store_clone),
        ..GateContext::default()
    };

    let listener = server::bind(&socket_path).expect("bind socket");

    // Spawn server thread with Duration::ZERO (disabled idle exit so it doesn't process::exit)
    let socket_path_for_serve = socket_path.clone();
    let roots_clone = roots.clone();
    std::thread::spawn(move || {
        server::serve(
            listener,
            &socket_path_for_serve,
            Duration::ZERO,
            &roots_clone,
            NodeGrants::default,
            move || gate_ctx.clone(),
        );
    });

    std::thread::sleep(Duration::from_millis(50));

    // 1. Connect as same-UID peer without a session token -> refused
    {
        let mut stream = UnixStream::connect(&socket_path).expect("connect to socket");
        let req = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "step-1".to_string(),
            capabilities: vec![],
            secrets: vec![],
            sandbox: None,
            commands: vec!["true".to_string()],
            workdir: temp_dir.display().to_string(),
            env: vec![],
            cache: vec![],
            cache_root: None,
            run_id: "test-run-1".to_string(),
            project: String::new(),
            sha: String::new(),
            workflow_hash: String::new(),
            workflow_source: String::new(),
            dry_run: false,
            session_token: None,
        };
        let bytes = serde_json::to_vec(&req).unwrap();
        wire::write_frame(&mut stream, &bytes).expect("write frame");

        let resp_bytes = wire::read_frame(&mut stream).expect("read response");
        let resp: RunStepResponse = serde_json::from_slice(&resp_bytes).expect("parse response");
        match resp {
            RunStepResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("missing or invalid session token"),
                    "unexpected reason: {reason}"
                );
                assert!(
                    reason.contains("UID alone provides no authority"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    // 2. Connect as same-UID peer with an invalid session token -> refused
    {
        let mut stream = UnixStream::connect(&socket_path).expect("connect to socket");
        let req = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "step-2".to_string(),
            capabilities: vec![],
            secrets: vec![],
            sandbox: None,
            commands: vec!["true".to_string()],
            workdir: temp_dir.display().to_string(),
            env: vec![],
            cache: vec![],
            cache_root: None,
            run_id: "test-run-2".to_string(),
            project: String::new(),
            sha: String::new(),
            workflow_hash: String::new(),
            workflow_source: String::new(),
            dry_run: false,
            session_token: Some("invalid-or-fake-token".into()),
        };
        let bytes = serde_json::to_vec(&req).unwrap();
        wire::write_frame(&mut stream, &bytes).expect("write frame");

        let resp_bytes = wire::read_frame(&mut stream).expect("read response");
        let resp: RunStepResponse = serde_json::from_slice(&resp_bytes).expect("parse response");
        match resp {
            RunStepResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("missing or invalid session token"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    // 3. Connect for GateRequest without session token -> refused
    {
        let mut stream = UnixStream::connect(&socket_path).expect("connect to socket");
        let req = GateRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "gate".to_string(),
            command: "check-clean".to_string(),
            project: "ctl".to_string(),
            feature_id: "test-feature".to_string(),
            repo: temp_dir.display().to_string(),
            args: serde_json::Value::Null,
            session_token: None,
        };
        let bytes = serde_json::to_vec(&req).unwrap();
        wire::write_frame(&mut stream, &bytes).expect("write frame");

        let resp_bytes = wire::read_frame(&mut stream).expect("read response");
        let resp: GateResponse = serde_json::from_slice(&resp_bytes).expect("parse response");
        match resp {
            GateResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("missing or invalid session token"),
                    "unexpected reason: {reason}"
                );
                assert!(
                    reason.contains("UID alone provides no authority"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    // 4. Connect with valid session token -> passes session check (proceeds to command resolution)
    {
        let mut stream = UnixStream::connect(&socket_path).expect("connect to socket");
        let req = GateRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "gate".to_string(),
            command: "unknown-subcommand".to_string(),
            project: "ctl".to_string(),
            feature_id: "test-feature".to_string(),
            repo: temp_dir.display().to_string(),
            args: serde_json::Value::Null,
            session_token: Some(valid_token.to_string()),
        };
        let bytes = serde_json::to_vec(&req).unwrap();
        wire::write_frame(&mut stream, &bytes).expect("write frame");

        let resp_bytes = wire::read_frame(&mut stream).expect("read response");
        let resp: GateResponse = serde_json::from_slice(&resp_bytes).expect("parse response");
        match resp {
            GateResponse::Refused { reason, .. } => {
                // Should NOT refuse with missing/invalid session token!
                assert!(
                    !reason.contains("missing or invalid session token"),
                    "should have accepted valid token: {reason}"
                );
                assert!(
                    reason.contains("no /etc/flowd/policy.yaml entry allows")
                        || reason.contains("policy"),
                    "expected gate resolution refusal, got: {reason}"
                );
            }
            other => panic!("expected command Refused, got {other:?}"),
        }
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_os_identity_never_manufactures_v2_authority() {
    // 1. PeerCred and OsAdmissionAudit verify that OS identity is transport/audit metadata only.
    let cred = PeerCred {
        uid: 1000,
        gid: 1000,
        pid: 12345,
    };
    let audit = OsAdmissionAudit::from_peer_cred(&cred);
    assert_eq!(audit.uid, 1000);
    assert_eq!(audit.gid, 1000);
    assert_eq!(audit.pid, 12345);
    assert!(!audit.manufactures_session_authority());

    // 2. FlowdService rejects all operations from an OS caller without a valid session token
    let svc = FlowdService::new("test-installation");

    // Unauthenticated request without Authorization header
    let unauth_req = tonic::Request::new(());
    let err_info = svc.authenticate(&unauth_req, "server.info").unwrap_err();
    assert_eq!(err_info.code(), tonic::Code::Unauthenticated);
    assert!(err_info.message().contains("missing bearer credential"));

    // Request with invalid / forged Authorization header
    let mut req_invalid = tonic::Request::new(());
    req_invalid
        .metadata_mut()
        .insert("authorization", "Bearer nonexistent-token".parse().unwrap());
    let err_submit = svc.authenticate(&req_invalid, "run.submit").unwrap_err();
    assert_eq!(err_submit.code(), tonic::Code::Unauthenticated);
    assert!(err_submit
        .message()
        .contains("invalid or unknown bearer credential"));

    // Reads, watches, and cancels are equally denied
    let err_read = svc
        .authenticate(&req_invalid, "operation.read")
        .unwrap_err();
    assert_eq!(err_read.code(), tonic::Code::Unauthenticated);

    let err_cancel = svc
        .authenticate(&req_invalid, "operation.cancel")
        .unwrap_err();
    assert_eq!(err_cancel.code(), tonic::Code::Unauthenticated);
}

#[test]
fn test_configuration_and_deployment_isolation() {
    // 1. verify_isolated_v2_listener
    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::IsolatedLocal,
        Some("disabled"),
    )
    .is_ok());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::IsolatedLocal,
        Some("session_routed"),
    )
    .is_ok());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::IsolatedLocal,
        Some("legacy_uid"),
    )
    .is_err());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::ExternalAuthority,
        Some("legacy_uid"),
    )
    .is_err());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::Developer,
        Some("legacy_uid"),
    )
    .is_ok());

    // 2. verify_protected_credentials_not_inherited
    assert!(
        DeploymentVerifier::verify_protected_credentials_not_inherited(
            DeploymentProfile::Developer,
            false,
            true, // has external push key
            false,
        )
        .is_err()
    );

    assert!(
        DeploymentVerifier::verify_protected_credentials_not_inherited(
            DeploymentProfile::ExternalAuthority,
            true, // is legacy endpoint
            true,
            false,
        )
        .is_err()
    );

    assert!(
        DeploymentVerifier::verify_protected_credentials_not_inherited(
            DeploymentProfile::ExternalAuthority,
            false,
            true,
            true,
        )
        .is_ok()
    );

    // 3. validate_flowd_config
    let mut cfg = FlowdConfig {
        socket: PathBuf::from("/run/flowd.sock"),
        egress_network: "forgectl-egress".to_string(),
        cache_root: PathBuf::from("/var/cache/flowd"),
        run_root: PathBuf::from("/var/run/flowd"),
        log_root: PathBuf::from("/var/log/flowd"),
        idle_timeout_secs: 0,
        capability_grants: vec![],
        network_grants: vec![],
        secret_grants: vec![],
        push: None,
        repos_root: PathBuf::from("/var/lib/flowd/repos"),
        receipt_key: None,
        endpoint: Some("https://127.0.0.1:7443".to_string()),
        tls_cert: None,
        tls_key: None,
        installation: Some("test-inst".to_string()),
        durable_root: None,
        legacy_listener: Some(LegacyListenerMode::LegacyUid),
        legacy_migration: None,
        uid_authority: Default::default(),
        deployment_profile: Some("isolated_local".to_string()),
        profile: None,
        execution_profiles: vec![],
        authority_reserve: Default::default(),
        control_plane: Default::default(),
        trust: Default::default(),
    };

    let dummy_path = Path::new("/etc/flowd/config.yaml");
    // Isolated deployment rejects legacy_uid
    assert!(validate_flowd_config(&cfg, dummy_path).is_err());

    // Switching to session_routed or disabled succeeds
    cfg.legacy_listener = Some(LegacyListenerMode::SessionRouted);
    assert!(validate_flowd_config(&cfg, dummy_path).is_ok());

    cfg.legacy_listener = Some(LegacyListenerMode::Disabled);
    assert!(validate_flowd_config(&cfg, dummy_path).is_ok());

    // Developer profile rejecting external push authority keys
    cfg.deployment_profile = Some("developer".to_string());
    cfg.push = Some(PushConfig {
        remote: "https://external-authority.internal/repo.git".to_string(),
        key: PathBuf::from("/root/.ssh/id_ed25519"),
        git_identity: "flowd <flowd@test>".to_string(),
    });
    assert!(validate_flowd_config(&cfg, dummy_path).is_err());
}
