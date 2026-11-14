// Application graph workflow registration (`flowd-register-application-graph-workflows`,
// `docs/flowd-transports.md` 7.1.1).
//
// A real `AttemptEngine` and a real `FlowdService` are served over a loopback
// gRPC listener inside this test (temp state, a test session token, an
// in-memory durable store, never the node's flowd or keys). The client side
// sends the exact frames the Melt graph runner's `GrpcFlowdPeer` sends:
// `BeginExecution` with project, expected digest, source object and profile
// only, then `SubmitRun` with no spec, an execution id, a step id and an
// idempotency key. Steps run for real through `ScriptStepRunner` (`sh -c`).
// No ctl crate depends on Melt and Melt is not linked here.
//
// Evidence under the developer uid is advisory: the confined Docker runner,
// the TLS carrier and the watchdog process are not exercised.

use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::{FlowdService, SessionStore};

const APP_TOKEN: &str = "app-graph-token";

struct AppHarness {
    engine: Arc<AttemptEngine>,
    runner: Arc<ScriptStepRunner>,
    client: pb::flowd_client::FlowdClient<tonic::transport::Channel>,
    root: PathBuf,
    oid: String,
    other_oid: String,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn app_project(repo: &Path, root: &Path, oids: &[&str]) -> RegisteredProject {
    let marker = root.join("marker.txt");
    // `project` commits the gate flow file to the repository's trunk. An
    // application attempt reads it at the registered source object, so the
    // registered objects must be commits that hold the file.
    let mut p = project(
        "melt-agent-graph",
        repo.to_str().unwrap(),
        vec![manifest_step(
            "run",
            &format!("printf ran > {}", marker.display()),
        )],
    );
    p.application = Some(forge_flowd_protocol::ApplicationWorkflowRegistration {
        application: "melt".to_string(),
        source_oids: oids.iter().map(|o| o.to_string()).collect(),
    });
    p
}

async fn app_harness(name: &str) -> AppHarness {
    let root = scratch_root(name);
    let (repo, _initial) = init_repo(&root, "melt-app");
    // The project commits its gate file; that commit is the registered source.
    let mut registered = app_project(&repo, &root, &[]);
    let oid = git(&repo, &["rev-parse", "HEAD"]);
    registered.application.as_mut().unwrap().source_oids = vec![oid.clone()];
    std::fs::write(repo.join("other.txt"), "other\n").unwrap();
    git(&repo, &["add", "other.txt"]);
    git(&repo, &["commit", "-m", "second"]);
    let other_oid = git(&repo, &["rev-parse", "HEAD"]);
    let mut projects = HashMap::new();
    projects.insert("melt-agent-graph".to_string(), registered);
    let projects_for_policy = projects.clone();
    let store = Arc::new(
        DurableStore::new_in_memory(
            "app-graph",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let key = crate::receipt::ReceiptKey::generate("app-key", "flowd-test-node").unwrap();
    let engine = Arc::new(
        AttemptEngine::new(
            projects,
            Arc::clone(&store),
            root.join("repos"),
            root.join("runs"),
        )
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_runtime_supervisor(
            Arc::new(FakeSupervisor::new()) as Arc<dyn crate::attempt_state::RuntimeSupervisor>
        )
        .with_docker_probe(Arc::new(|| true))
        .with_receipt_key(Arc::new(key)),
    );
    // A cancel hands workspace teardown to a background thread, as flowd does.
    engine.arm_background_cancel();
    store.set_request_policy(application_request_policy(
        &projects_for_policy,
        store.request_policy(),
    ));
    let sessions = SessionStore::with_durable(Arc::clone(&store));
    sessions.register_simple_session(
        APP_TOKEN,
        "s-app",
        vec![
            "run.submit".to_string(),
            "operation.read".to_string(),
            "operation.cancel".to_string(),
        ],
        u64::MAX,
    );
    let svc = FlowdService::new_with_session_store("app-graph", sessions)
        .with_execution_backend(Arc::clone(&engine) as Arc<dyn ExecutionBackend>);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(svc.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = rx.await;
                },
            )
            .await;
    });
    let client = pb::flowd_client::FlowdClient::connect(format!("http://127.0.0.1:{port}"))
        .await
        .unwrap();
    AppHarness {
        engine,
        runner,
        client,
        root,
        oid,
        other_oid,
        _shutdown: tx,
    }
}

fn authed<T>(body: T) -> tonic::Request<T> {
    let mut r = tonic::Request::new(body);
    r.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {APP_TOKEN}")).unwrap(),
    );
    r
}

/// The `BeginExecution` frame `GrpcFlowdPeer::begin_execution` sends.
fn melt_begin(project_id: &str, digest: &str, oid: &str, key: &str) -> pb::BeginExecutionRequest {
    pb::BeginExecutionRequest {
        spec: Some(pb::ExecutionSpec {
            project_id: project_id.to_string(),
            workflow_digest: digest.to_string(),
            source_oid: oid.to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            ..Default::default()
        }),
        idempotency_key: key.to_string(),
        ..Default::default()
    }
}

/// The `SubmitRun` frame `GrpcFlowdPeer::submit_step` sends: no spec.
fn melt_step(execution_id: &str, step_id: &str, key: &str) -> pb::SubmitRunRequest {
    pb::SubmitRunRequest {
        spec: None,
        idempotency_key: key.to_string(),
        execution_id: Some(pb::OperationId {
            value: execution_id.to_string(),
        }),
        step_id: step_id.to_string(),
    }
}

/// Begin once to learn the digest the authority resolves (the pin an operator
/// publishes for the graph deployment), then cancel that probe attempt.
async fn learn_pin(h: &mut AppHarness) -> String {
    let resp = h
        .client
        .begin_execution(authed(melt_begin("melt-agent-graph", "", &h.oid, "probe")))
        .await
        .expect("probe begin")
        .into_inner();
    let id = resp.execution_id.clone().unwrap();
    h.client
        .cancel_execution(authed(pb::CancelExecutionRequest {
            execution_id: Some(id),
        }))
        .await
        .expect("probe cancel");
    // The cancel answers STOPPING: the workspace is removed in the
    // background and the slot frees once the attempt settles `Cancelled`.
    let execution_id: OperationId = resp.execution_id.clone().unwrap().into();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while h.engine.get_attempt(execution_id).unwrap().status != AttemptStatus::Cancelled {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out after 120s waiting for the probe attempt to settle Cancelled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // `stop` frees the slot while it holds the attempt lock, after it
    // settles: taking the lock waits for that.
    drop(h.engine.attempt_lock(execution_id).lock().unwrap());
    resp.resolved_manifest_digest
}

#[tokio::test(flavor = "multi_thread")]
async fn melt_graph_step_resolves_runs_and_receipts_through_the_wire() {
    let mut h = app_harness("app-roundtrip").await;
    let pin = learn_pin(&mut h).await;
    assert!(pin.starts_with("sha256:"), "{pin}");

    let begun = h
        .client
        .begin_execution(authed(melt_begin("melt-agent-graph", &pin, &h.oid, "g1/n1/1/begin")))
        .await
        .expect("a registered application workflow with the pinned digest is admitted")
        .into_inner();
    assert_eq!(begun.resolved_manifest_digest, pin, "the pin is stable");
    assert_eq!(begun.required_step_ids, vec!["run".to_string()]);
    let id = begun.execution_id.unwrap().value;

    let done = h
        .client
        .submit_run(authed(melt_step(&id, "run", "g1/n1/1/step")))
        .await
        .expect("a spec-less per-step SubmitRun is accepted")
        .into_inner();
    assert_eq!(done.step_exit_code, 0);
    assert!(done.attempt_terminal);
    assert_eq!(done.attempt_status, "succeeded");
    assert_eq!(
        std::fs::read_to_string(h.root.join("marker.txt")).unwrap(),
        "ran",
        "the registered command really ran"
    );
    assert_eq!(h.runner.calls().len(), 1, "exactly the registered step ran");

    let opid = OperationId(id.parse().expect("operation id"));
    let record = h.engine.get_attempt(opid).unwrap();
    assert_eq!(record.manifest.application, "melt");
    assert!(!record.manifest.gate_eligible, "never a protected gate input");
    assert_eq!(record.manifest.source_oid, h.oid);
    assert_eq!(record.manifest_digest, pin);
    let receipt = record.receipt.expect("a signed receipt is attached");
    assert_eq!(receipt.payload.outcome, "succeeded");
    assert_eq!(receipt.payload.manifest_digest, pin);
    assert!(
        !receipt.manifest.as_ref().unwrap().gate_eligible,
        "the receipt carries the non-gating manifest, so gate verification refuses it"
    );
    assert!(
        !Path::new(&record.workspace).exists(),
        "flowd removed the workspace it created"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn caller_asserted_scope_is_refused_and_nothing_runs() {
    let mut h = app_harness("app-scope").await;
    let pin = learn_pin(&mut h).await;
    type Mutate = fn(&mut pb::BeginExecutionRequest);
    let cases: Vec<(&str, Mutate)> = vec![
        ("spec.commands", |r| {
            r.spec.as_mut().unwrap().commands = vec!["id".to_string()]
        }),
        ("spec.capabilities", |r| {
            r.spec.as_mut().unwrap().capabilities = vec!["network".to_string()]
        }),
        ("spec.secrets", |r| {
            r.spec.as_mut().unwrap().secrets = vec!["TOKEN".to_string()]
        }),
        ("spec.max_runtime_seconds", |r| {
            r.spec.as_mut().unwrap().max_runtime_seconds = 3600
        }),
        ("workspace", |r| r.workspace = "handle".to_string()),
    ];
    for (i, (field, mutate)) in cases.into_iter().enumerate() {
        let mut req = melt_begin("melt-agent-graph", &pin, &h.oid, &format!("scope-{i}"));
        mutate(&mut req);
        let err = h
            .client
            .begin_execution(authed(req))
            .await
            .expect_err(field);
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{field}: {err:?}");
        assert!(
            err.message().contains("caller-asserted scope refused")
                && err.message().contains(field),
            "{field}: {}",
            err.message()
        );
    }
    assert!(h.runner.calls().is_empty(), "no refused request ran anything");
}

#[tokio::test(flavor = "multi_thread")]
async fn unregistered_workflow_source_or_different_manifest_is_refused() {
    let mut h = app_harness("app-unregistered").await;
    let pin = learn_pin(&mut h).await;

    // An unregistered project.
    let err = h
        .client
        .begin_execution(authed(melt_begin("melt-unknown", &pin, &h.oid, "u1")))
        .await
        .expect_err("unregistered project");
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
    assert!(err.message().contains("no resolved workflow digest"), "{err:?}");
    let err = h
        .client
        .begin_execution(authed(melt_begin("melt-unknown", "", &h.oid, "u1b")))
        .await
        .expect_err("unregistered project, no digest");
    assert!(err.message().contains("project not registered"), "{err:?}");

    // A real commit in the registered repository that was not registered.
    let other = h.other_oid.clone();
    let err = h
        .client
        .begin_execution(authed(melt_begin("melt-agent-graph", &pin, &other, "u2")))
        .await
        .expect_err("unregistered source object");
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(err.message().contains("is not registered"), "{err:?}");

    // A digest that is not what the authority resolves.
    let err = h
        .client
        .begin_execution(authed(melt_begin(
            "melt-agent-graph",
            &format!("sha256:{}", "0".repeat(64)),
            &h.oid,
            "u3",
        )))
        .await
        .expect_err("different manifest");
    assert!(err.message().contains("expectation, not a fact"), "{err:?}");

    // A profile other than the registered one.
    let mut req = melt_begin("melt-agent-graph", &pin, &h.oid, "u4");
    req.spec.as_mut().unwrap().execution_profile = "privileged".to_string();
    let err = h.client.begin_execution(authed(req)).await.expect_err("profile");
    assert!(err.message().contains("execution_profile"), "{err:?}");
    assert!(h.runner.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_the_manifest_does_not_require_is_refused() {
    let mut h = app_harness("app-missing-step").await;
    let pin = learn_pin(&mut h).await;
    let begun = h
        .client
        .begin_execution(authed(melt_begin("melt-agent-graph", &pin, &h.oid, "m1")))
        .await
        .unwrap()
        .into_inner();
    let id = begun.execution_id.unwrap().value;
    let err = h
        .client
        .submit_run(authed(melt_step(&id, "not-registered", "m1/step")))
        .await
        .expect_err("a step outside the manifest");
    assert_ne!(err.code(), tonic::Code::Ok, "{err:?}");
    assert!(h.runner.calls().is_empty(), "the unknown step never ran");
}

#[test]
fn application_registration_validates_and_never_looks_like_a_gate() {
    let yaml = |extra: &str| {
        format!(
            r#"
projects:
  - project_id: melt-agent-graph
    repository: /srv/git/melt.git
    protected_destination: ""
    gate_flow:
      name: agent-graph
      path: .forgectl/gate.yaml
      digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
    image: "ci:1"
    builder_image: "docker:27"
    policy_version: "1"
    application:
      application: melt
      source_oids: [{}]
{extra}
"#,
            "a".repeat(40)
        )
    };
    let parse = |y: String| -> Result<_, String> {
        let c: crate::config::PolicyConfig = serde_saphyr::from_str(&y).map_err(|e| e.to_string())?;
        validate_registered_projects(&c.projects)
    };
    let ok = parse(yaml("")).expect("valid application registration");
    let app = ok["melt-agent-graph"].application.as_ref().unwrap();
    assert_eq!(app.application, "melt");
    assert_eq!(app.source_oids, vec!["a".repeat(40)]);

    let none = yaml("").replace(&"a".repeat(40), "zz");
    assert!(parse(none).unwrap_err().contains("not a full git object id"));
    let empty = yaml("").replace(&format!("[{}]", "a".repeat(40)), "[]");
    assert!(parse(empty).unwrap_err().contains("registers no source objects"));
    // Policy adoption is retired: the key is refused by name when the file loads.
    let adopt = yaml("    policy_adoption:\n      adopt_source_workflow: true\n");
    let path = root_for_policy_file("app-adopt");
    std::fs::write(&path, adopt).unwrap();
    let err = crate::config::load_policy_config(&path).unwrap_err();
    assert!(err.contains("policy_adoption"), "{err}");
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
}

fn root_for_policy_file(name: &str) -> PathBuf {
    scratch_root(name).join("policy.yaml")
}

#[test]
fn only_application_projects_defer_the_digest_check_to_the_engine() {
    let root = scratch_root("app-policy");
    let (repo, _initial) = init_repo(&root, "melt-app");
    let mut projects = HashMap::new();
    projects.insert(
        "melt-agent-graph".to_string(),
        app_project(&repo, &root, &[]),
    );
    projects.insert(
        "a-gate".to_string(),
        project("a-gate", repo.to_str().unwrap(), vec![manifest_step("t", "true")]),
    );
    let policy = application_request_policy(&projects, Default::default());
    assert!(policy.engine_resolved_digests.contains("melt-agent-graph"));
    assert!(
        !policy.engine_resolved_digests.contains("a-gate"),
        "a gate keeps the deny-by-default digest rule"
    );
}
