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
        egress: None,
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
            group: String::new(),
            dry_run: false,
            session_token: None,
            traceparent: None,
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
            group: String::new(),
            dry_run: false,
            session_token: Some("invalid-or-fake-token".into()),
            traceparent: None,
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
            admitted_session_id: None,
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
            admitted_session_id: None,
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
                // Command resolution refuses an unknown gate command by name
                // (`forgectl-adopt-merged-removed`), after the session check passed.
                assert!(
                    reason.starts_with("unknown-command:")
                        && reason.contains("'unknown-subcommand'"),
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
        step_runtime: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        build_contexts: Default::default(),
        // `ctl-unprivileged-by-default`: fixture paths live under the test
        // home, never a fixed root path.
        socket: crate::support::scratch_home().join("runtime/flowd.sock"),
        egress_network: "forgectl-egress".to_string(),
        cache_root: crate::support::scratch_home().join("cache/flowd"),
        run_root: crate::support::scratch_home().join("runtime/flowd/runs"),
        log_root: crate::support::scratch_home().join("state/flowd/log"),
        context_root: crate::support::scratch_home().join("state/flowd/context"),
        idle_timeout_secs: 0,
        revocation_listen: None,
        revocation_key_file: None,
        capability_grants: vec![],
        network_grants: vec![],
        secret_grants: vec![],
        push: None,
        repos_root: crate::support::scratch_home().join("state/flowd/repos"),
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
        closed_account: None,
        execution_profiles: vec![],
        authority_reserve: Default::default(),
        control_plane: Default::default(),
        trust: Default::default(),
        egress_enforcement: Default::default(),
    };

    let dummy_path = &crate::support::scratch_home().join("config/flowd/config.yaml");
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

// --- retire-v1-uid-authority-wiring: the v1 gate path and the broken-TLS fixture ---

use forge_core::config::{Env, GlobalConfig, Overrides, ProjectConfig};
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const FAR_FUTURE: u64 = 4_102_444_800;

/// A unix socket that counts connections and answers none of them.
struct CountingSocket {
    path: PathBuf,
    accepts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl CountingSocket {
    fn new(dir: &Path) -> Self {
        let path = dir.join("v1.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind v1 socket");
        listener.set_nonblocking(true).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (a, s) = (accepts.clone(), stop.clone());
        std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        a.fetch_add(1, Ordering::SeqCst);
                        drop(conn);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        CountingSocket {
            path,
            accepts,
            stop,
        }
    }

    fn accepts(&self) -> usize {
        // Give the accept loop a moment to observe a connection that was made.
        std::thread::sleep(Duration::from_millis(100));
        self.accepts.load(Ordering::SeqCst)
    }
}

impl Drop for CountingSocket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Run `forgectl force-close g --wontfix --reason test` (a gate-family
/// command that reaches flowd) under a scratch operator config. The feature
/// is added first, with no operator config, because force-close checks the
/// plan before it asks flowd.
fn run_gate(dir: &Path, global_yaml: &str) -> Output {
    let xdg = dir.join("xdg");
    let added = crate::support::forgectl()
        .arg("--db")
        .arg(dir.join("p.plan"))
        .args(["add-feature", "g", "a problem", "feature/g"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env_remove("FLOWD_SOCKET")
        .env_remove("FLOWD_ENDPOINT")
        .output()
        .expect("forgectl must run");
    assert!(added.status.success(), "{}", text(&added));
    std::fs::create_dir_all(xdg.join("forgectl")).unwrap();
    std::fs::write(xdg.join("forgectl/config.yaml"), global_yaml).unwrap();
    crate::support::forgectl()
        .arg("--db")
        .arg(dir.join("p.plan"))
        .args(["force-close", "g", "--wontfix", "--reason", "test"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env_remove("FLOWD_SOCKET")
        .env_remove("FLOWD_ENDPOINT")
        .output()
        .expect("forgectl must run")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn v1_gate_with_nothing_configured_is_unchanged_and_uses_the_socket() {
    let dir = make_scratch_dir("v1n");
    let v1 = CountingSocket::new(&dir);
    let out = run_gate(&dir, &format!("flowd:\n  socket: {}\n", v1.path.display()));
    let said = text(&out);
    assert!(
        !said.contains("v1_not_permitted") && !said.contains("v1_migration_expired"),
        "{said}"
    );
    assert_eq!(v1.accepts(), 1, "{said}");
}

#[test]
fn v1_gate_with_refuse_and_no_expiry_is_refused_and_never_connects() {
    let dir = make_scratch_dir("v1r");
    let v1 = CountingSocket::new(&dir);
    let out = run_gate(
        &dir,
        &format!(
            "flowd:\n  socket: {}\n  v1_downgrade: refuse\n",
            v1.path.display()
        ),
    );
    let said = text(&out);
    assert_eq!(out.status.code(), Some(6), "{said}");
    assert!(said.contains("v1_not_permitted"), "{said}");
    assert!(said.contains("flowd.v1_migration_expires_at"), "{said}");
    assert!(said.contains("flowd.v1_downgrade"), "{said}");
    assert_eq!(v1.accepts(), 0, "the v1 socket must never be opened");
}

#[test]
fn v1_gate_with_refuse_and_a_future_expiry_uses_the_socket() {
    let dir = make_scratch_dir("v1rf");
    let v1 = CountingSocket::new(&dir);
    let out = run_gate(
        &dir,
        &format!(
            "flowd:\n  socket: {}\n  v1_downgrade: refuse\n  v1_migration_expires_at: {FAR_FUTURE}\n",
            v1.path.display()
        ),
    );
    let said = text(&out);
    assert!(
        !said.contains("v1_not_permitted") && !said.contains("v1_migration_expired"),
        "{said}"
    );
    assert_eq!(v1.accepts(), 1, "{said}");
}

#[test]
fn v1_gate_with_a_past_migration_expiry_is_refused_and_never_connects() {
    let dir = make_scratch_dir("v1p");
    let v1 = CountingSocket::new(&dir);
    let out = run_gate(
        &dir,
        &format!(
            "flowd:\n  socket: {}\n  v1_migration_expires_at: 1000\n",
            v1.path.display()
        ),
    );
    let said = text(&out);
    assert_eq!(out.status.code(), Some(6), "{said}");
    assert!(said.contains("v1_migration_expired"), "{said}");
    assert!(said.contains("flowd.v1_migration_expires_at"), "{said}");
    assert_eq!(v1.accepts(), 0, "the v1 socket must never be opened");
}

#[test]
fn v1_gate_with_a_future_migration_expiry_still_uses_the_socket() {
    let dir = make_scratch_dir("v1f");
    let v1 = CountingSocket::new(&dir);
    let out = run_gate(
        &dir,
        &format!(
            "flowd:\n  socket: {}\n  v1_migration_expires_at: {FAR_FUTURE}\n",
            v1.path.display()
        ),
    );
    let said = text(&out);
    assert!(
        !said.contains("v1_not_permitted") && !said.contains("v1_migration_expired"),
        "{said}"
    );
    assert_eq!(v1.accepts(), 1, "{said}");
}

#[test]
fn broken_tls_endpoint_fails_closed_and_the_v1_socket_sees_nothing() {
    let dir = make_scratch_dir("tls");
    let fixtures = PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("crates/flowd-client/tests/fixtures");
    let cert = std::fs::read_to_string(fixtures.join("impostor_server.crt")).unwrap();
    let key = std::fs::read_to_string(fixtures.join("impostor_server.key")).unwrap();
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let port = std_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let svc = FlowdService::new(DEFAULT_FLOWD_INSTALLATION);
            let _ = tonic::transport::Server::builder()
                .tls_config(
                    tonic::transport::ServerTlsConfig::new()
                        .identity(tonic::transport::Identity::from_pem(cert, key)),
                )
                .unwrap()
                .add_service(svc.create_server())
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
        });
    });
    let v1 = CountingSocket::new(&dir);
    let trust = fixtures.join("ca.crt");
    let out = run_gate(
        &dir,
        &format!(
            "flowd:\n  socket: {}\n  v1_migration_expires_at: {FAR_FUTURE}\n  endpoint: https://localhost:{port}\n  tls_domain: localhost\n  trust_file: {}\n  token: t\n",
            v1.path.display(),
            trust.display()
        ),
    );
    let said = text(&out);
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("TLS") || said.to_lowercase().contains("certificate"),
        "{said}"
    );
    assert_eq!(
        v1.accepts(),
        0,
        "no fallback to v1 after a v2 TLS error: {said}"
    );
}

#[test]
fn migration_expiry_key_is_global_only_and_listed_when_mistyped() {
    let g = GlobalConfig::parse("flowd:\n  v1_migration_expires_at: 4102444800\n").unwrap();
    let cfg = forge_core::config::resolve(
        &Overrides::default(),
        &Env::from_pairs(&[]),
        None,
        Some(&g),
        None,
    )
    .unwrap();
    assert_eq!(cfg.flowd_v1_migration_expires_at.value, Some(FAR_FUTURE));
    let unset = forge_core::config::resolve(
        &Overrides::default(),
        &Env::from_pairs(&[]),
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(unset.flowd_v1_migration_expires_at.value, None);

    let r = GlobalConfig::parse("flowd:\n  v1_downgrade: refuse\n").unwrap();
    let cfg = forge_core::config::resolve(
        &Overrides::default(),
        &Env::from_pairs(&[]),
        None,
        Some(&r),
        None,
    )
    .unwrap();
    assert!(cfg.flowd_v1_refuse.value);
    assert!(!unset.flowd_v1_refuse.value);
    let err = GlobalConfig::parse("flowd:\n  v1_downgrade: maybe\n").unwrap_err();
    assert!(err.contains("v1_downgrade"), "{err}");
    let err = ProjectConfig::parse("flowd:\n  v1_downgrade: refuse\n").unwrap_err();
    assert!(err.contains("global-only"), "{err}");

    let err = ProjectConfig::parse("flowd:\n  v1_migration_expires_at: 1\n").unwrap_err();
    assert!(err.contains("global-only"), "{err}");

    let err = GlobalConfig::parse("flowd:\n  v1_migration_expiry: 1\n").unwrap_err();
    assert!(err.contains("v1_migration_expires_at"), "{err}");
}
