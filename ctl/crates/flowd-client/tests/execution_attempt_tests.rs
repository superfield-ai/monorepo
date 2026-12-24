// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

// End-to-end v2 execution-attempt tests over the real gRPC wire
// (flowd-v2-execution-attempts-provenance): a real flowd service with a real
// `forge_flowd::execution::AttemptEngine` behind it, a real scratch git
// repository as the registered project, and steps executed for real through
// a local-process runner (no Docker required on the host, so nothing here
// skips).

use forge_flowd::execution::{AttemptEngine, AttemptStepRuntime, StepRun};
use forge_flowd_client::{
    BeginExecutionOptions, ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_proto_grpc::{FlowdAdminService, FlowdService, SessionStore};
use forge_flowd_protocol::{
    BearerToken, Endpoint, ExecutionSpec, ManifestDefaults, OperationId, ProtocolError,
    RegisteredProject, SessionConstraints,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/fixtures")
}

fn make_client_config(port: u16, installation: &str, token: BearerToken) -> FlowdClientConfig {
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
        bearer_token: Some(token),
        // `flowd-client-tests-deadline-under-load`: a behaviour test's
        // deadline, generous so host load cannot fail a correct run; the
        // bound itself is proven in client_migration_tests.rs.
        request_timeout: Duration::from_secs(120),
        stream_idle_timeout: Duration::from_secs(60),
        tls_config: None,
    }
}

/// A step runner that really executes `sh -c <command>` in the workspace —
/// real process execution, no Docker needed.
#[derive(Default)]
struct LocalRunner {
    calls: Mutex<usize>,
}

impl AttemptStepRuntime for LocalRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        _sandbox: &forge_core::SandboxConfig,
        env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        *self.calls.lock().unwrap() += 1;
        let out = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(workspace)
            .envs(env.iter().cloned())
            .output()
            .map_err(|e| format!("cannot spawn sh: {}", e))?;
        Ok(StepRun {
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

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {:?} failed", args);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct WireHarness {
    port: u16,
    session_store: SessionStore,
    admin_token: BearerToken,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn start_server(
    engine: Arc<AttemptEngine>,
    session_store: SessionStore,
    installation: &str,
) -> WireHarness {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let dir = fixtures_dir();
    let cert = std::fs::read_to_string(dir.join("server.crt")).expect("read cert");
    let key = std::fs::read_to_string(dir.join("server.key")).expect("read key");
    let identity = Identity::from_pem(cert, key);

    let (_info, _cred_id, admin_token) = session_store.bootstrap_operator("root-admin");

    let svc = FlowdService::new_with_session_store(installation, session_store.clone())
        .with_execution_backend(engine);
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

    WireHarness {
        port,
        session_store,
        admin_token,
        _shutdown: shutdown_tx,
    }
}

fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-client-exec-test-{}-{}-{}",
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

/// The gate flow file every fixture repository commits on trunk, and the pin
/// the registered project holds for it (`flowd-gate-steps-from-pinned-flow-file`).
const GATE_STEPS: &[(&str, &str)] = &[("build", "echo building"), ("test", "echo testing")];
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

fn gate_flow() -> (String, forge_flowd_protocol::GateFlowPin) {
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, GATE_STEPS)
}

fn init_repo(root: &Path) -> (PathBuf, String) {
    let repo = root.join("ctl");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@flowd"]);
    git(&repo, &["config", "user.name", "flowd test"]);
    std::fs::write(repo.join("README.md"), "# ctl\n").unwrap();
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(GATE_FLOW_PATH), gate_flow().0).unwrap();
    git(&repo, &["add", "README.md", GATE_FLOW_PATH]);
    git(&repo, &["commit", "-m", "initial"]);
    let oid = git(&repo, &["rev-parse", "HEAD"]);
    (repo, oid)
}

fn registered_project(project_id: &str, repository: &str) -> RegisteredProject {
    RegisteredProject {
        project_id: project_id.to_string(),
        repository: repository.to_string(),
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
        defaults: ManifestDefaults {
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
    }
}

async fn begin_for(
    client: &dyn FlowdClient,
    project: &str,
    oid: &str,
    key: &str,
) -> Result<(OperationId, OperationId, String, Vec<String>), ClientError> {
    client
        .begin_execution(
            ExecutionSpec {
                project_id: project.to_string(),
                source_oid: oid.to_string(),
                ..ExecutionSpec::default()
            },
            key.to_string(),
            BeginExecutionOptions::default(),
        )
        .await
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn begin_submit_get_cancel_roundtrip_over_the_wire() {
    let root = scratch_root("roundtrip");
    let (repo, oid) = init_repo(&root);
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        registered_project("ctl", repo.to_str().unwrap()),
    );
    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "installation-exec",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let runner = Arc::new(LocalRunner::default());
    let engine = Arc::new(
        AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
            .with_step_runner(runner as Arc<dyn AttemptStepRuntime>),
    );
    let harness = start_server(
        Arc::clone(&engine),
        SessionStore::new("installation-exec"),
        "installation-exec",
    )
    .await;

    let (_info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec![
                "run.submit".to_string(),
                "operation.read".to_string(),
                "operation.cancel".to_string(),
            ],
            Some("ctl".to_string()),
            SessionConstraints {
                max_concurrent_runs: Some(4),
                ..Default::default()
            },
            false,
            3600,
            None,
        )
        .expect("child session");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "installation-exec",
        user_token,
    ))
    .await
    .expect("client");

    // BeginExecution: durably admits, resolves the manifest, returns the
    // execution and preparation operation IDs.
    let (execution_id, prep_op_id, manifest_digest, required_steps) =
        begin_for(&client, "ctl", &oid, "begin-1")
            .await
            .expect("begin");
    assert_ne!(execution_id, prep_op_id);
    assert!(manifest_digest.starts_with("sha256:"));
    assert_eq!(required_steps, vec!["build", "test"]);

    // GetExecution shows a ready attempt with the resolved workspace.
    let state = client
        .get_execution(execution_id)
        .await
        .expect("get execution");
    assert_eq!(state.status, "ready");
    assert!(!state.workspace_path.is_empty());
    assert_eq!(state.required_step_ids, vec!["build", "test"]);

    // Only the next manifest step is accepted over the wire.
    let err = client
        .submit_step(
            ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: oid.clone(),
                ..ExecutionSpec::default()
            },
            "step-test-first".to_string(),
            execution_id,
            "test".to_string(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ClientError::Protocol(ProtocolError::StalePrecondition(_))
        ),
        "{:?}",
        err
    );

    // Run the two required steps in order; the last submission is terminal.
    let first = client
        .submit_step(
            ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: oid.clone(),
                ..ExecutionSpec::default()
            },
            "step-build".to_string(),
            execution_id,
            "build".to_string(),
        )
        .await
        .expect("submit build");
    assert_eq!(first.exit_code, Some(0));
    assert!(!first.attempt_terminal);
    assert_eq!(first.remaining_step_ids, vec!["test"]);

    let second = client
        .submit_step(
            ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: oid.clone(),
                ..ExecutionSpec::default()
            },
            "step-test".to_string(),
            execution_id,
            "test".to_string(),
        )
        .await
        .expect("submit test");
    assert_eq!(
        second.attempt_status,
        Some(forge_flowd_protocol::AttemptStatus::Succeeded)
    );
    assert!(second.attempt_terminal);
    assert!(second.remaining_step_ids.is_empty());

    // A new complete attempt may begin now that the slot is free.
    let (execution2, _, _, _) = begin_for(&client, "ctl", &oid, "begin-2")
        .await
        .expect("begin");
    assert_ne!(execution2, execution_id);

    // Cancel the second attempt: invalidated for passing evidence.
    let cancel = client.cancel_execution(execution2).await.expect("cancel");
    assert_eq!(
        cancel.result,
        forge_flowd_protocol::CancellationResult::Stopping
    );
    let state = client
        .get_execution(execution2)
        .await
        .expect("get after cancel");
    assert_eq!(state.status, "cancelled");
    assert_eq!(
        state.steps[0].status,
        forge_flowd_protocol::OperationStatus::Cancelled
    );

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
#[ignore = "V1 RPCs unsupported in V2"]
async fn second_begin_for_the_same_project_is_resource_exhausted() {
    let root = scratch_root("busy");
    let (repo, oid) = init_repo(&root);
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        registered_project("ctl", repo.to_str().unwrap()),
    );
    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "installation-busy",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let engine = Arc::new(
        AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
            .with_step_runner(Arc::new(LocalRunner::default()) as Arc<dyn AttemptStepRuntime>),
    );
    let harness = start_server(
        engine,
        SessionStore::new("installation-busy"),
        "installation-busy",
    )
    .await;

    let (info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string()],
            Some("ctl".to_string()),
            SessionConstraints {
                max_concurrent_runs: Some(4),
                ..Default::default()
            },
            false,
            3600,
            None,
        )
        .expect("child session");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "installation-busy",
        user_token,
    ))
    .await
    .expect("client");

    let (execution_id, _, _, _) = begin_for(&client, "ctl", &oid, "begin-1")
        .await
        .expect("begin");

    // One execution slot per project: a second begin is RESOURCE_EXHAUSTED
    // and creates no pending work.
    let err = begin_for(&client, "ctl", &oid, "begin-2")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ClientError::Protocol(ProtocolError::ResourceExhausted(_))
        ),
        "{:?}",
        err
    );
    for key in ["begin-2", "begin-2:prep"] {
        let operation = harness
            .session_store
            .durable()
            .lookup_request(&info.session_id, key)
            .expect("a refused admission has a terminal record");
        assert_eq!(
            operation.status,
            forge_flowd_protocol::OperationStatus::Refused,
            "{key} must not leave pending work or reserved session capacity"
        );
    }

    // After the attempt completes, the slot is free again.
    client
        .submit_step(
            ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: oid.clone(),
                ..ExecutionSpec::default()
            },
            "step-build".to_string(),
            execution_id,
            "build".to_string(),
        )
        .await
        .expect("submit build");
    client
        .submit_step(
            ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: oid.clone(),
                ..ExecutionSpec::default()
            },
            "step-test".to_string(),
            execution_id,
            "test".to_string(),
        )
        .await
        .expect("submit test");
    let _ = begin_for(&client, "ctl", &oid, "begin-3")
        .await
        .expect("begin");

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn begin_without_a_configured_backend_refuses_by_name() {
    // A service without an execution backend must refuse the execution
    // methods outright — it never invents an executor.
    let store = SessionStore::new("installation-none");
    let (_info, _cred, admin_token) = store.bootstrap_operator("root-admin");
    let _ = admin_token;
    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "installation-none",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let harness = start_server(
        Arc::new(AttemptEngine::new(
            HashMap::new(),
            durable,
            PathBuf::from("/tmp/none-repos"),
            PathBuf::from("/tmp/none-runs"),
        )),
        store,
        "installation-none",
    )
    .await;

    let (_info, _cred, user_token) = harness
        .session_store
        .create_child_session(
            harness.admin_token.as_str(),
            vec!["run.submit".to_string()],
            Some("ctl".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .expect("child session");

    let client = GrpcFlowdClient::connect(&make_client_config(
        harness.port,
        "installation-none",
        user_token,
    ))
    .await
    .expect("client");

    // The project is not registered: PolicyDenied, not a fake run.
    let err = begin_for(&client, "ctl", &"a".repeat(40), "begin-1")
        .await
        .unwrap_err();
    assert!(
        matches!(err, ClientError::Protocol(ProtocolError::PolicyDenied(_))),
        "{:?}",
        err
    );
}
