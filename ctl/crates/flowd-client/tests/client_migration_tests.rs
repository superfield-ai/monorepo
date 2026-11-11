// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd::execution::{AttemptEngine, AttemptStepRuntime, StepRun};
use forge_flowd_client::{
    BeginExecutionOptions, ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_proto_grpc::{FlowdAdminService, FlowdService, SessionStore};
use forge_flowd_protocol::{
    BearerToken, Endpoint, ExecutionSpec, GateAction, ManifestDefaults, OperationId, ProtocolError,
    RegisteredProject,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// `flowd-client-tests-deadline-under-load`: these tests check what flowd
/// answers, not how fast. BeginExecution prepares a real git checkout, and
/// a fixed 10 s deadline turned two correct runs red in CI on 2026-10-18
/// while the host was busy building. The deadline is a bound the test
/// controls; `a_reply_slower_than_the_deadline_still_fails` proves it still
/// bites.
const BEHAVIOUR_DEADLINE: Duration = Duration::from_secs(120);

fn make_client_config(
    port: u16,
    installation: &str,
    token: BearerToken,
    request_timeout: Duration,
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
        bearer_token: Some(token),
        request_timeout,
        stream_idle_timeout: Duration::from_secs(60),
        tls_config: None,
    }
}

#[derive(Default)]
struct TestRunner {
    pub last_command: Mutex<Option<String>>,
}

impl AttemptStepRuntime for TestRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        _sandbox: &forge_core::SandboxConfig,
        env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        *self.last_command.lock().unwrap() = Some(command.to_string());
        let out = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(workspace)
            .envs(env.iter().cloned())
            .output()
            .map_err(|e| format!("spawn sh: {e}"))?;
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

struct TestHarness {
    #[allow(dead_code)]
    pub port: u16,
    #[allow(dead_code)]
    pub installation: String,
    pub client: GrpcFlowdClient,
    #[allow(dead_code)]
    pub session_token: BearerToken,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("git {:?} in {}: {}", args, dir.display(), e));
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-migration-test-{}-{}-{}",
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
const GATE_STEPS: &[(&str, &str)] = &[("step1", "echo step1-ran"), ("step2", "echo step2-ran")];
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

fn gate_flow() -> (String, forge_flowd_protocol::GateFlowPin) {
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, GATE_STEPS)
}

fn init_repo(root: &Path) -> (PathBuf, String) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@flowd"]);
    git(&repo, &["config", "user.name", "flowd test"]);
    std::fs::write(repo.join("file.txt"), "hello world\n").unwrap();
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(GATE_FLOW_PATH), gate_flow().0).unwrap();
    git(&repo, &["add", "file.txt", GATE_FLOW_PATH]);
    git(&repo, &["commit", "-m", "init"]);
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

async fn start_harness(name: &str) -> (TestHarness, String, PathBuf) {
    let root = scratch_root(name);
    let (repo, oid) = init_repo(&root);
    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "test-inst",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );

    let mut projects = HashMap::new();
    projects.insert(
        "test-proj".to_string(),
        registered_project("test-proj", repo.to_str().unwrap()),
    );

    let runner = Arc::new(TestRunner::default());
    let engine = Arc::new(
        AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
            .with_step_runner(runner as Arc<dyn AttemptStepRuntime>),
    );

    let session_store = SessionStore::new("test-inst");
    let (_info, _cred_id, admin_token) = session_store.bootstrap_operator("root-admin");

    let cert = std::fs::read_to_string(fixtures_dir().join("server.crt")).expect("read cert");
    let key = std::fs::read_to_string(fixtures_dir().join("server.key")).expect("read key");
    let identity = Identity::from_pem(cert, key);

    // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: DummyGate takes the new session argument
    // and counts its calls, so the replay test below can assert the gate ran once.
    struct DummyGate;
    impl forge_flowd_protocol::GateBackend for DummyGate {
        fn perform_gate(
            &self,
            _action: &forge_flowd_protocol::GateAction,
        ) -> Result<serde_json::Value, forge_flowd_protocol::ProtocolError> {
            Ok(serde_json::json!({}))
        }
    }
    let svc = FlowdService::new_with_session_store("test-inst", session_store.clone())
        .with_execution_backend(engine)
        .with_gate_backend(std::sync::Arc::new(DummyGate));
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

    let config = make_client_config(port, "test-inst", admin_token.clone(), BEHAVIOUR_DEADLINE);
    let client = GrpcFlowdClient::connect(&config)
        .await
        .expect("client connect");

    (
        TestHarness {
            port,
            installation: "test-inst".to_string(),
            client,
            session_token: admin_token,
            _shutdown: shutdown_tx,
        },
        oid,
        repo,
    )
}

#[tokio::test]
async fn test_all_12_bounded_methods_on_v2_flowd_client() {
    let (harness, oid, _repo) = start_harness("bounded-methods").await;
    let client = &harness.client;

    // 1. GetServerInfo
    let server_info = client.get_server_info().await.expect("GetServerInfo");
    assert_eq!(server_info.installation, "test-inst");
    assert_eq!(server_info.protocol_version, 2);

    // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: steps 2, 7, 8, 10 and 11 of this test only
    // assert "unsupported" for the deleted RPCs; remove them and rename the test for the methods that remain.
    // 2. PreviewRun
    let spec = ExecutionSpec {
        project_id: "test-proj".to_string(),
        source_oid: oid.clone(),
        ..ExecutionSpec::default()
    };
    let err = client
        .preview_run(spec.clone())
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("unsupported"));

    // 3. BeginExecution
    let begin_key = "idemp-key-begin-1".to_string();
    let (exec_id, prep_id, manifest_digest, steps) = client
        .begin_execution(
            spec.clone(),
            begin_key.clone(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("BeginExecution");
    assert_ne!(exec_id, OperationId::default());
    assert_ne!(prep_id, OperationId::default());
    assert!(!manifest_digest.is_empty());
    assert_eq!(steps, vec!["step1", "step2"]);

    // 4. SubmitRun (submit_step)
    let step_key = "idemp-key-step-1".to_string();
    let res = client
        .submit_step(spec.clone(), step_key.clone(), exec_id, "step1".to_string())
        .await
        .expect("SubmitRun");
    assert_eq!(
        res.attempt_status,
        Some(forge_flowd_protocol::AttemptStatus::Ready)
    );

    // 5. GetExecution
    let exec_state = client.get_execution(exec_id).await.expect("GetExecution");
    assert_eq!(exec_state.execution_id, exec_id);

    // 6. PerformGate
    let gate_res = client
        .perform_gate(
            GateAction::SetCi {
                feature_id: "feat-123".to_string(),
                config: serde_json::json!({"conclusion": "success"}),
            },
            "idemp-gate-1".to_string(),
        )
        .await
        .expect("PerformGate");
    assert!(gate_res.is_object());

    // 7. GetOperation
    let err = client
        .get_operation(exec_id)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("unsupported"));

    // 8. LookupRequest
    let err = client
        .lookup_request(String::new(), begin_key)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("unsupported"));

    // 9. WatchOperation (implemented by `control-plane-budgets`: the stream
    //    opens under `control_plane.max_watchers_per_session`).
    client
        .watch_operation(exec_id, 0)
        .await
        .map(|_| ())
        .expect("watch opens for the admitting session");

    // 10. RenewExecutionLease / RenewOperationLease
    let err = client
        .renew_execution_lease(exec_id)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("unsupported"));

    // 11. CancelOperation
    let err = client
        .cancel_operation(exec_id)
        .await
        .expect_err("expected an error");
    assert!(err.to_string().contains("unsupported"));

    // 12. CancelExecution
    let cancel_exec_res = client
        .cancel_execution(exec_id)
        .await
        .expect("CancelExecution");
    assert_ne!(
        cancel_exec_res.result,
        forge_flowd_protocol::CancellationResult::NotFound
    );
}

#[tokio::test]
async fn test_sequential_workflow_holds_slot_and_opaque_ci_commands() {
    let (harness, oid, _repo) = start_harness("seq-workflow").await;
    let client = &harness.client;

    let spec = ExecutionSpec {
        project_id: "test-proj".to_string(),
        source_oid: oid.clone(),
        ..ExecutionSpec::default()
    };

    let (exec_id, _, _, _) = client
        .begin_execution(
            spec.clone(),
            "key-seq-1".to_string(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("begin");

    // Second begin for the same project while attempt is active MUST be RESOURCE_EXHAUSTED (slot held by flowd)
    let second_begin = client
        .begin_execution(
            spec.clone(),
            "key-seq-2".to_string(),
            BeginExecutionOptions::default(),
        )
        .await;
    match second_begin {
        Err(ClientError::Protocol(ProtocolError::ResourceExhausted(_))) => {}
        other => panic!("expected ResourceExhausted, got {:?}", other),
    }

    // Step 1 runs successfully now
    client
        .submit_step(
            spec.clone(),
            "step1-key".to_string(),
            exec_id,
            "step1".to_string(),
        )
        .await
        .expect("submit_step");
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: replace with
// `fn a_replayed_gate_request_returns_the_first_result_and_runs_the_gate_once()`: the same idempotency key twice
// returns the first output and DummyGate's call count is 1 (today the handler ignores `recovered` and runs it twice).
#[tokio::test]
async fn test_timeout_recovery_uses_lookup_request_with_same_key() {
    let (harness, _oid, _repo) = start_harness("recovery").await;
    let client = &harness.client;

    let gate_action = GateAction::SetCi {
        feature_id: "feat-recovery".to_string(),
        config: serde_json::json!({"conclusion": "success"}),
    };
    let key = "recovery-idemp-key-1".to_string();

    // Call with recovery
    let res = client
        .perform_gate_with_recovery("session-1", gate_action.clone(), key.clone())
        .await
        .expect("perform_gate_with_recovery");
    assert!(res.is_object());

    // Call again with same key: should recover existing record
    let res2 = client
        .perform_gate_with_recovery("session-1", gate_action, key)
        .await
        .expect("perform_gate_with_recovery duplicate");
    assert!(res2.is_object());
}

/// Defeat run for [`BEHAVIOUR_DEADLINE`]: the deadline is still enforced. A
/// client whose deadline is shorter than flowd's reply gets BudgetExceeded,
/// not a hang and not a success.
#[tokio::test]
async fn a_reply_slower_than_the_deadline_still_fails() {
    let (harness, oid, _repo) = start_harness("deadline-bites").await;
    let config = make_client_config(
        harness.port,
        "test-inst",
        harness.session_token.clone(),
        Duration::from_millis(1),
    );
    let client = GrpcFlowdClient::connect(&config)
        .await
        .expect("client connect");
    let spec = ExecutionSpec {
        project_id: "test-proj".to_string(),
        source_oid: oid,
        ..ExecutionSpec::default()
    };
    let err = client
        .begin_execution(
            spec,
            "idemp-deadline".to_string(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect_err("a 1 ms deadline must not be met by a real checkout");
    assert!(matches!(err, ClientError::BudgetExceeded(_)), "{err:?}");
}
