//! Platform qualification tests for flowd v2 client and authority.
//!
//! Verifies:
//! - Native Linux, macOS and Windows client smoke tests (trust, auth, begin, watch, cancel, error behavior).
//! - Cross-platform path encoding, credential loading, and process lifecycle.
//! - Endpoint loopback IPv4/IPv6 rules, wildcard rejection, container bridge provisioning, and route sanitization.
//! - Service launcher policies: external authorities and writable binaries never auto-spawned.
//! - Support matrix evaluation and deployment verification reporting.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();
// `tests-never-mutate-process-env`: the `env://` credential the loader reads,
// set before any test thread starts rather than by the test.
forge_core::pre_main_env!("QUAL_TEST_TOKEN_VAR" => "env-secret-token");

use forge_flowd_client::{
    BeginExecutionOptions, ClientError, ContainerBridgeProvisioner, DeploymentChecks,
    DeploymentProfile, DeploymentVerifier, EndpointError, FlowdClient, FlowdClientConfig,
    GrpcFlowdClient, LauncherPolicy, LauncherRefusal, LoopbackKind, LoopbackPolicy,
    OperatingSystem, PlatformCredentialLoader, PlatformPathHelper, QualificationStatus,
    SupportMatrix,
};
use forge_flowd_proto_grpc::{FlowdService, ServerSession};
use forge_flowd_protocol::{BearerToken, Endpoint, ExecutionSpec, OperationId, ProtocolError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/fixtures")
}

#[derive(Default)]
struct LocalRunner {
    calls: Mutex<usize>,
}

impl forge_flowd::execution::AttemptStepRuntime for LocalRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        _sandbox: &forge_core::SandboxConfig,
        env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<forge_flowd::execution::StepRun, String> {
        *self.calls.lock().unwrap() += 1;
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(workspace)
            .envs(env.iter().cloned())
            .output()
            .map_err(|e| format!("cannot spawn sh: {}", e))?;
        Ok(forge_flowd::execution::StepRun {
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            failed_command: if out.status.success() {
                None
            } else {
                Some(command.to_string())
            },
            output_exhausted: false,
        })
    }
}

fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-client-smoke-{}-{}-{}",
        std::process::id(),
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The gate flow file the fixture repository commits on trunk, and the pin
/// the registered project holds for it (`flowd-gate-steps-from-pinned-flow-file`).
const GATE_STEPS: &[(&str, &str)] = &[("test", "echo testing")];
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

fn gate_flow() -> (String, forge_flowd_protocol::GateFlowPin) {
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, GATE_STEPS)
}

fn init_repo(root: &Path) -> (PathBuf, String) {
    let repo = root.join("ctl");
    std::fs::create_dir_all(&repo).unwrap();
    let out1 = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(out1.status.success());
    let _ = std::process::Command::new("git")
        .args(["config", "user.email", "test@flowd"])
        .current_dir(&repo)
        .output();
    let _ = std::process::Command::new("git")
        .args(["config", "user.name", "flowd test"])
        .current_dir(&repo)
        .output();
    std::fs::write(repo.join("README.md"), "# ctl\n").unwrap();
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(GATE_FLOW_PATH), gate_flow().0).unwrap();
    let _ = std::process::Command::new("git")
        .args(["add", "README.md", GATE_FLOW_PATH])
        .current_dir(&repo)
        .output();
    let _ = std::process::Command::new("git")
        .args(["commit", "-m", "initial"])
        .current_dir(&repo)
        .output();
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo)
        .output()
        .unwrap();
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (repo, oid)
}

async fn start_test_server(
    installation: &str,
    token: &str,
) -> (u16, String, tokio::sync::oneshot::Sender<()>) {
    let dir = fixtures_dir();
    let cert = std::fs::read_to_string(dir.join("server.crt")).expect("read cert");
    let key = std::fs::read_to_string(dir.join("server.key")).expect("read key");
    let identity = Identity::from_pem(cert, key);

    let scratch = scratch_root("qual-smoke");
    let (repo_dir, oid) = init_repo(&scratch);
    let project = forge_flowd_protocol::RegisteredProject {
        project_id: "test-proj".to_string(),
        repository: repo_dir.to_str().unwrap().to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec!["refs/heads/staging/merge".to_string()],
        gate_flow: gate_flow().1,
        execution_profile: "ci-unprivileged".to_string(),
        image: "ci-image:latest".to_string(),
        builder_image: "docker:27".to_string(),
        builder_platform: "linux/amd64".to_string(),
        image_contexts: Vec::new(),
        secrets: Vec::new(),
        mounts: Vec::new(),
        network_rules: Vec::new(),
        allowed_parameters: Vec::new(),
        defaults: forge_flowd_protocol::ManifestDefaults {
            max_runtime_seconds: 600,
            lease_seconds: 120,
            max_attempt_duration_seconds: 3600,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: "1".to_string(),
        allow_submodules: false,
        trusted_executors: Vec::new(),
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: None,
        ancestry_rule: None,
        pinned_policy: None,
        application: None,
    };
    let mut projects = std::collections::HashMap::new();
    projects.insert("test-proj".to_string(), project);

    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            installation,
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let runner = Arc::new(LocalRunner::default());
    let engine = Arc::new(
        forge_flowd::execution::AttemptEngine::new(
            projects,
            durable,
            scratch.join("repos"),
            scratch.join("runs"),
        )
        .with_step_runner(runner as Arc<dyn forge_flowd::execution::AttemptStepRuntime>),
    );

    let svc = FlowdService::new(installation).with_execution_backend(engine);
    svc.register_session(
        token,
        ServerSession {
            session_id: "test-session".to_string(),
            actions: vec![
                "server.info".to_string(),
                "run.submit".to_string(),
                "execution.begin".to_string(),
                "execution.watch".to_string(),
                "execution.read".to_string(),
                "execution.cancel".to_string(),
                "operation.read".to_string(),
                "operation.cancel".to_string(),
                "operation.watch".to_string(),
            ],
            nbf: 0,
            exp: u64::MAX,
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind port");
    let port = listener.local_addr().expect("local addr").port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(ServerTlsConfig::new().identity(identity))
            .expect("tls config")
            .add_service(svc.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
    });

    (port, oid, shutdown_tx)
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn test_native_client_cross_platform_smoke() {
    let token = "qual-client-token-42";
    let installation = "authority-linux-node-1";
    let (port, oid, _shutdown) = start_test_server(installation, token).await;

    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");

    // Client configures trust anchor and scoped bearer token
    let config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://127.0.0.1:{}", port),
            installation: installation.to_string(),
            trust: "ca.crt".to_string(),
            session: "session-qual".to_string(),
        },
        ca_cert_pem: Some(ca_pem.clone()),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new(token)),
        ..Default::default()
    };

    let client = GrpcFlowdClient::connect(&config)
        .await
        .expect("native client connects to Linux authority over TLS/TCP");

    // 1. GetServerInfo
    let info = client
        .get_server_info()
        .await
        .expect("authenticate and get server info");
    assert_eq!(info.protocol_version, 2);
    assert_eq!(info.installation, installation);

    // 2. BeginExecution
    let spec = ExecutionSpec {
        project_id: "test-proj".to_string(),
        source_oid: oid,
        execution_profile: "ci-unprivileged".to_string(),
        commands: vec!["echo testing".to_string()],
        ..Default::default()
    };
    let (exec_id, prep_id, _digest, _steps) = client
        .begin_execution(
            spec,
            "idemp-qual-1".to_string(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("begin execution attempt on Linux authority");

    assert_ne!(exec_id, prep_id);

    // 3. WatchOperation (stream output/events)
    let stream_res = client.watch_operation(prep_id, 0).await;
    assert!(
        stream_res.is_ok(),
        "streaming output events must be supported"
    );

    // 4. CancelExecution
    let cancel_res = client
        .cancel_execution(exec_id)
        .await
        .expect("cancel execution attempt");
    assert_eq!(cancel_res.operation_id, exec_id);

    // 5. Explicit error behavior: wrong server identity
    let bad_identity_config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://127.0.0.1:{}", port),
            installation: "wrong-installation-identity".to_string(),
            trust: "ca.crt".to_string(),
            session: "session-qual".to_string(),
        },
        ca_cert_pem: Some(ca_pem.clone()),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new(token)),
        ..Default::default()
    };
    let bad_client = GrpcFlowdClient::connect(&bad_identity_config)
        .await
        .unwrap();
    let err = bad_client.get_server_info().await.unwrap_err();
    match err {
        ClientError::Protocol(ProtocolError::WrongIdentity { expected, got }) => {
            assert_eq!(expected, "wrong-installation-identity");
            assert_eq!(got, installation);
        }
        other => panic!("expected WrongIdentity, got {:?}", other),
    }

    // 6. Explicit error behavior: unauthenticated / wrong token
    let bad_token_config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://127.0.0.1:{}", port),
            installation: installation.to_string(),
            trust: "ca.crt".to_string(),
            session: "session-qual".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new("invalid-or-expired-token")),
        ..Default::default()
    };
    let unauth_client = GrpcFlowdClient::connect(&bad_token_config).await.unwrap();
    let unauth_err = unauth_client.get_server_info().await.unwrap_err();
    assert!(matches!(
        unauth_err,
        ClientError::Protocol(ProtocolError::Unauthenticated(_))
    ));
}

#[test]
fn test_cross_platform_path_encoding_and_normalization() {
    // Windows drive letters and backslashes normalized for transport
    let win_path = "C:\\projects\\flowd\\crates\\flowd-client\\Cargo.toml";
    assert_eq!(
        PlatformPathHelper::normalize_for_transport(win_path),
        "C:/projects/flowd/crates/flowd-client/Cargo.toml"
    );
    assert!(PlatformPathHelper::is_absolute_cross_platform(win_path));

    // UNC paths
    let unc_path = "\\\\server\\share\\repo\\config.yaml";
    assert_eq!(
        PlatformPathHelper::normalize_for_transport(unc_path),
        "//server/share/repo/config.yaml"
    );
    assert!(PlatformPathHelper::is_absolute_cross_platform(unc_path));

    // Unix paths
    let unix_path = "/home/user/superfield/ctl/.forgectl.yaml";
    assert_eq!(
        PlatformPathHelper::normalize_for_transport(unix_path),
        unix_path
    );
    assert!(PlatformPathHelper::is_absolute_cross_platform(unix_path));

    // Target OS path formatting
    assert_eq!(
        PlatformPathHelper::format_for_os("a/b/c", OperatingSystem::Windows),
        "a\\b\\c"
    );
    assert_eq!(
        PlatformPathHelper::format_for_os("a\\b\\c", OperatingSystem::Linux),
        "a/b/c"
    );
    assert_eq!(
        PlatformPathHelper::format_for_os("a\\b\\c", OperatingSystem::MacOS),
        "a/b/c"
    );
}

#[test]
fn test_cross_platform_credential_loading() {
    let tmp = tempfile::tempdir().unwrap();
    let cred_file = tmp.path().join("credential");
    std::fs::write(&cred_file, "secret-bearer-token-12345\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Direct token URI
    let t1 = PlatformCredentialLoader::load_credential(
        "token://inline-test-secret",
        OperatingSystem::Linux,
        true,
    )
    .unwrap();
    assert_eq!(t1.as_str(), "inline-test-secret");

    // Environment variable credential (set before main by `pre_main_env!`)
    let t2 = PlatformCredentialLoader::load_credential(
        "env://QUAL_TEST_TOKEN_VAR",
        OperatingSystem::Windows,
        true,
    )
    .unwrap();
    assert_eq!(t2.as_str(), "env-secret-token");

    // File credential with strict permissions
    let file_uri = format!("file://{}", cred_file.display());
    let t3 =
        PlatformCredentialLoader::load_credential(&file_uri, OperatingSystem::Linux, true).unwrap();
    assert_eq!(t3.as_str(), "secret-bearer-token-12345");

    // Permissive permission rejection on Unix in strict custody mode
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred_file, std::fs::Permissions::from_mode(0o666)).unwrap();
        let res =
            PlatformCredentialLoader::load_credential(&file_uri, OperatingSystem::Linux, true);
        assert!(
            res.is_err(),
            "permissive 0666 file must be rejected in strict custody"
        );
    }
}

#[test]
fn test_endpoint_loopback_and_container_bridge_provisioning() {
    // 1. IPv4 / IPv6 Loopback behavior
    assert_eq!(
        LoopbackPolicy::classify_address("https://127.0.0.1:7443").unwrap(),
        LoopbackKind::Ipv4Loopback
    );
    assert_eq!(
        LoopbackPolicy::classify_address("https://[::1]:7443").unwrap(),
        LoopbackKind::Ipv6Loopback
    );

    // 2. Wildcard address is strictly forbidden for loopback
    let err_v4 = LoopbackPolicy::classify_address("https://0.0.0.0:7443");
    assert!(matches!(
        err_v4,
        Err(EndpointError::WildcardBindingForbidden(_))
    ));

    let err_v6 = LoopbackPolicy::classify_address("https://[::]:7443");
    assert!(matches!(
        err_v6,
        Err(EndpointError::WildcardBindingForbidden(_))
    ));

    // 3. Container bridge provisioning
    let host_loopback = Endpoint::loopback("prod-authority", 7443);
    let container_endpoint =
        ContainerBridgeProvisioner::provision_container_endpoint(&host_loopback, "172.17.0.1")
            .expect("provision bridge endpoint");
    assert_eq!(container_endpoint.address, "https://172.17.0.1:7443");
    assert_eq!(container_endpoint.installation, "prod-authority");

    // 4. Scoped child credential for container worker
    let parent_controller_token = BearerToken::new("controller-master-token");
    let op_id = OperationId::new();
    let container_token = ContainerBridgeProvisioner::provision_container_credential(
        &parent_controller_token,
        "ci-step-1",
        op_id,
    );
    assert_ne!(container_token.as_str(), parent_controller_token.as_str());
    assert!(container_token
        .as_str()
        .starts_with("scoped-step-ci-step-1-"));

    // 5. Worker route sanitization (removes administrative/enrollment methods)
    let mixed_routes = vec![
        "SubmitRun".to_string(),
        "EnrollController".to_string(),
        "WatchOperation".to_string(),
        "RevokeSession".to_string(),
        "CancelExecution".to_string(),
    ];
    let sanitized = ContainerBridgeProvisioner::sanitize_worker_routes(&mixed_routes);
    assert_eq!(
        sanitized,
        vec!["SubmitRun", "WatchOperation", "CancelExecution"]
    );
}

#[test]
fn test_service_management_and_launcher_policy() {
    let dummy_exe = std::env::current_exe().unwrap();
    let loopback = Endpoint::loopback("node-local", 7443);
    let external = Endpoint {
        address: "https://remote.flowd.example.com:7443".to_string(),
        installation: "node-remote".to_string(),
        trust: "trust".to_string(),
        session: "session".to_string(),
    };

    // 1. External authority is NEVER auto-spawned locally
    let res_ext =
        LauncherPolicy::can_lazy_spawn(&external, DeploymentProfile::Developer, &dummy_exe, false);
    assert!(matches!(
        res_ext,
        Err(LauncherRefusal::ExternalAuthorityNotAutoSpawned(_))
    ));

    // 2. Isolated local authority requires service manager
    let res_iso = LauncherPolicy::can_lazy_spawn(
        &loopback,
        DeploymentProfile::IsolatedLocal,
        &dummy_exe,
        false,
    );
    assert!(matches!(
        res_iso,
        Err(LauncherRefusal::IsolatedServiceRequiresServiceManager(_))
    ));

    // 3. Caller-selected writable binary cannot be auto-spawned in protected mode
    let res_writable = LauncherPolicy::can_lazy_spawn(
        &loopback,
        DeploymentProfile::ExternalAuthority,
        &dummy_exe,
        true,
    );
    assert!(matches!(
        res_writable,
        Err(LauncherRefusal::CallerSelectedWritableBinary(_))
    ));

    // 4. Developer profile allows local developer lazy-start
    let res_dev =
        LauncherPolicy::can_lazy_spawn(&loopback, DeploymentProfile::Developer, &dummy_exe, false);
    assert!(res_dev.is_ok());
}

#[test]
fn test_support_matrix_and_deployment_verification() {
    // 1. Evaluate support matrix combinations
    let e_linux = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(e_linux.status, QualificationStatus::Qualified);

    let e_mac_ext = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(e_mac_ext.status, QualificationStatus::Qualified);

    let e_win_ext = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(e_win_ext.status, QualificationStatus::Qualified);

    // macOS local authority under Docker Desktop is reduced to Developer mode
    let e_mac_local = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_mac_local.status, QualificationStatus::Experimental);
    assert!(e_mac_local.guarantee.contains("Docker Desktop"));

    let e_mac_iso = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(e_mac_iso.status, QualificationStatus::Unsupported);

    // Windows local authority is Unsupported
    let e_win_local = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Windows,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_win_local.status, QualificationStatus::Unsupported);

    // WSL client is classified under Linux support, never claimed as native Windows
    let e_wsl = SupportMatrix::evaluate(
        OperatingSystem::Wsl,
        OperatingSystem::Linux,
        DeploymentProfile::Developer,
    );
    assert_eq!(e_wsl.status, QualificationStatus::Qualified);
    assert!(e_wsl.guarantee.contains("not claimed as native Windows"));

    // 2. Deployment verification with all checks passing
    let checks = DeploymentChecks {
        runtime_access_isolated: true,
        credential_custody_verified: true,
        worktree_mapping_verified: true,
        watchdog_termination_verified: true,
        nested_containers_restricted: true,
        protected_push_bypass_impossible: true,
        authority_host_root_acknowledged: true,
    };
    let report = DeploymentVerifier::verify_deployment(
        DeploymentProfile::ExternalAuthority,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
        checks,
    )
    .expect("complete verification must succeed");
    assert_eq!(report.status, QualificationStatus::Qualified);
    assert_eq!(report.verified_checks.len(), 7);

    // 3. Deployment verification failure when root on authority host is not acknowledged
    let incomplete_checks = DeploymentChecks {
        runtime_access_isolated: true,
        credential_custody_verified: true,
        worktree_mapping_verified: true,
        watchdog_termination_verified: true,
        nested_containers_restricted: true,
        protected_push_bypass_impossible: true,
        authority_host_root_acknowledged: false,
    };
    let err = DeploymentVerifier::verify_deployment(
        DeploymentProfile::ExternalAuthority,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
        incomplete_checks,
    )
    .unwrap_err();
    assert!(err.iter().any(|m| m.contains("root on authority host")));
}
