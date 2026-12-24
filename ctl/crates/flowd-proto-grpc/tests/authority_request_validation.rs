//! Authority request validation over the in-process gRPC service
//! (`authority-request-validation`): a client cannot influence privileged
//! mounts, docker arguments, environment forwarding, success reporting or
//! the resolved manifest. Each refusal names the field, is audited under the
//! mutation lock, and a clean request still admits. A boundary test keeps
//! every authorization decision out of the tonic adapter.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb::flowd_client::FlowdClient;
use forge_flowd_proto_grpc::pb::{self, BeginExecutionRequest, SubmitRunRequest};
use forge_flowd_proto_grpc::{
    DurableConfig, DurableStore, FlowdService, RequestPolicy, SessionStore,
};
use forge_flowd_protocol::{
    AttemptRecord, AttemptStatus, AttemptStepStatus, BeginExecutionIntent, BeginExecutionOutcome,
    CacheMount, CandidateBinding, CandidateRequest, ExecutionBackend, OperationId, ProtocolError,
    StepSubmissionOutcome, SubmitStepIntent,
};
use std::sync::Arc;
use tonic::transport::{Channel, Server};
use tonic::Code;

const TOKEN: &str = "run-token";

/// A backend that admits every intent it is handed. It never sees a refused
/// request: the authority refuses before admission.
struct AcceptingBackend;

impl ExecutionBackend for AcceptingBackend {
    fn begin(
        &self,
        _intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        Ok(BeginExecutionOutcome {
            execution_id,
            preparation_operation_id,
            manifest_digest: "sha256:resolved".to_string(),
            required_step_ids: vec!["build".to_string()],
            workspace: "ws".to_string(),
            gate_eligible: true,
        })
    }

    fn submit_step(
        &self,
        intent: &SubmitStepIntent,
    ) -> Result<StepSubmissionOutcome, ProtocolError> {
        Ok(StepSubmissionOutcome {
            step_id: intent.step_id.clone(),
            exit_code: Some(0),
            step_status: AttemptStepStatus::Succeeded,
            attempt_status: AttemptStatus::Succeeded,
            remaining_step_ids: Vec::new(),
        })
    }

    fn get_attempt(&self, _execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
        Err(ProtocolError::InvalidRequest(
            "execution not found".to_string(),
        ))
    }

    fn cancel_attempt(&self, _execution_id: OperationId) -> Result<AttemptStatus, ProtocolError> {
        Err(ProtocolError::InvalidRequest(
            "execution not found".to_string(),
        ))
    }

    fn verify_candidate(
        &self,
        _request: &CandidateRequest,
    ) -> Result<CandidateBinding, ProtocolError> {
        Err(ProtocolError::InvalidRequest("unsupported".to_string()))
    }
}

struct Harness {
    store: Arc<DurableStore>,
    client: FlowdClient<Channel>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn start(policy: RequestPolicy) -> Harness {
    let store = Arc::new(
        DurableStore::new_in_memory("authority-validation", DurableConfig::default()).unwrap(),
    );
    store.set_request_policy(policy);
    let sessions = SessionStore::with_durable(Arc::clone(&store));
    sessions.register_simple_session(TOKEN, "s-run", vec!["run.submit".to_string()], u64::MAX);
    let svc = FlowdService::new_with_session_store("authority-validation", sessions)
        .with_execution_backend(Arc::new(AcceptingBackend));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(svc.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
    });
    let client = FlowdClient::connect(format!("http://127.0.0.1:{port}"))
        .await
        .unwrap();
    Harness {
        store,
        client,
        _shutdown: shutdown_tx,
    }
}

fn spec() -> pb::ExecutionSpec {
    pb::ExecutionSpec {
        project_id: "ctl".to_string(),
        source_oid: "a".repeat(40),
        execution_profile: "ci-unprivileged".to_string(),
        ..Default::default()
    }
}

fn begin_request(spec: pb::ExecutionSpec, key: &str) -> tonic::Request<BeginExecutionRequest> {
    authorized(BeginExecutionRequest {
        spec: Some(spec),
        idempotency_key: key.to_string(),
        ..Default::default()
    })
}

fn authorized<T>(body: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(body);
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {TOKEN}")).unwrap(),
    );
    req
}

/// Assert a `PERMISSION_DENIED` naming `field`, with exactly one matching
/// audit record and no admission.
fn assert_refused(store: &DurableStore, status: tonic::Status, rule: &str, field: &str) {
    assert_eq!(status.code(), Code::PermissionDenied, "{status:?}");
    assert!(
        status.message().contains(&format!("field `{field}`")),
        "refusal must name the field: {}",
        status.message()
    );
    assert!(
        status.message().contains(&format!("({rule})")),
        "refusal must name the rule: {}",
        status.message()
    );
    let outcome = format!("refused:{rule}:{field}");
    let audits = store.project_audit_records().unwrap();
    let matching: Vec<_> = audits.iter().filter(|a| a.outcome == outcome).collect();
    assert_eq!(
        matching.len(),
        1,
        "one audit record for {outcome}: {audits:?}"
    );
    assert_eq!(matching[0].session_id, "s-run");
    assert_eq!(matching[0].method, "run.submit");
    assert!(
        audits.iter().all(|a| a.outcome != "accepted"),
        "a refused request must not be admitted: {audits:?}"
    );
    let on_disk = std::fs::read_to_string(store.audit_path()).unwrap();
    assert!(on_disk.contains(&outcome), "audit line must be on disk");
}

#[tokio::test]
async fn host_path_workspace_is_refused_by_name() {
    let mut h = start(RequestPolicy::default()).await;
    let mut req = BeginExecutionRequest {
        spec: Some(spec()),
        idempotency_key: "k-host".to_string(),
        ..Default::default()
    };
    req.workspace = "/var/run/docker.sock".to_string();
    let err = h.client.begin_execution(authorized(req)).await.unwrap_err();
    assert_refused(&h.store, err, "host_path", "workspace");
}

#[tokio::test]
async fn unregistered_bind_mount_is_refused_by_name() {
    let mut h = start(RequestPolicy::default()).await;
    let mut s = spec();
    s.cache.push(pb::CacheMount {
        name: "host".to_string(),
        path: "/:/host".to_string(),
    });
    let err = h
        .client
        .begin_execution(begin_request(s, "k-mount"))
        .await
        .unwrap_err();
    assert_refused(&h.store, err, "host_path", "spec.cache[0].path");
}

#[tokio::test]
async fn docker_argument_is_refused_by_name() {
    let mut h = start(RequestPolicy::default()).await;
    let mut s = spec();
    s.capabilities = vec!["network".to_string(), "--privileged".to_string()];
    let err = h
        .client
        .begin_execution(begin_request(s, "k-docker"))
        .await
        .unwrap_err();
    assert_refused(&h.store, err, "docker_argument", "spec.capabilities[1]");
}

#[tokio::test]
async fn environment_forwarding_outside_allowlist_is_refused_by_name() {
    let policy = RequestPolicy::default().allow_env("ci-unprivileged", &["CARGO_TERM_COLOR"]);
    let mut h = start(policy).await;
    let mut s = spec();
    s.env
        .insert("CARGO_TERM_COLOR".to_string(), "always".to_string());
    s.env
        .insert("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string());
    let err = h
        .client
        .begin_execution(begin_request(s, "k-env"))
        .await
        .unwrap_err();
    assert_refused(
        &h.store,
        err,
        "environment_forwarding",
        "spec.env.LD_PRELOAD",
    );
}

#[tokio::test]
async fn caller_supplied_success_is_refused_by_name() {
    let mut h = start(RequestPolicy::default()).await;
    let mut s = spec();
    s.env
        .insert("FLOWD_STEP_EXIT_CODE".to_string(), "0".to_string());
    let err = h
        .client
        .begin_execution(begin_request(s, "k-success"))
        .await
        .unwrap_err();
    assert_refused(
        &h.store,
        err,
        "caller_supplied_success",
        "spec.env.FLOWD_STEP_EXIT_CODE",
    );
}

#[tokio::test]
async fn altered_manifest_digest_is_refused_by_name() {
    let policy = RequestPolicy::default().resolve_workflow_digest("ctl", "sha256:resolved");
    let mut h = start(policy).await;
    let mut s = spec();
    s.workflow_digest = "sha256:altered".to_string();
    let err = h
        .client
        .begin_execution(begin_request(s, "k-digest"))
        .await
        .unwrap_err();
    assert_refused(&h.store, err, "manifest_mismatch", "spec.workflow_digest");
}

#[tokio::test]
async fn step_request_passes_the_same_validation() {
    let mut h = start(RequestPolicy::default()).await;
    let mut s = spec();
    s.env.insert("SUCCESS".to_string(), "true".to_string());
    let req = authorized(SubmitRunRequest {
        spec: Some(s),
        idempotency_key: "k-step".to_string(),
        execution_id: Some(OperationId::new().into()),
        step_id: "build".to_string(),
    });
    let err = h.client.submit_run(req).await.unwrap_err();
    assert_refused(&h.store, err, "caller_supplied_success", "spec.env.SUCCESS");
}

#[tokio::test]
async fn clean_request_still_admits() {
    let policy = RequestPolicy::default()
        .resolve_workflow_digest("ctl", "sha256:resolved")
        .register_mount(
            "ctl",
            CacheMount {
                name: "cargo".to_string(),
                path: "/cache/cargo".to_string(),
            },
        );
    let mut h = start(policy).await;
    let mut s = spec();
    s.workflow_digest = "sha256:resolved".to_string();
    s.capabilities = vec!["network".to_string()];
    s.cache.push(pb::CacheMount {
        name: "cargo".to_string(),
        path: "/cache/cargo".to_string(),
    });
    let resp = h
        .client
        .begin_execution(begin_request(s, "k-clean"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.resolved_manifest_digest, "sha256:resolved");
    assert_eq!(resp.required_step_ids, vec!["build".to_string()]);
    let audits = h.store.project_audit_records().unwrap();
    assert!(audits.iter().any(|a| a.outcome == "accepted"));
    assert!(audits.iter().all(|a| !a.outcome.starts_with("refused:")));
}

/// The tonic adapter decodes, calls the domain and maps errors. Every
/// authorization decision point is forbidden in `lib.rs`.
#[test]
fn grpc_adapter_owns_no_authorization_rule() {
    let lib = std::fs::read_to_string(
        std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("src/lib.rs"),
    )
    .unwrap();
    let forbidden = [
        "return Err(Status::permission_denied(",
        "spec.env",
        "spec.cache",
        "spec.capabilities",
        "spec.workflow_digest",
        "spec.commands",
        "docker",
        "allowlist",
        "starts_with(\"/\")",
        "session.actions.contains",
        "record.session_id !=",
        "ValidatedRequest {",
    ];
    let hits: Vec<String> = lib
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .flat_map(|(n, line)| {
            forbidden
                .iter()
                .filter(move |needle| line.contains(*needle))
                .map(move |needle| format!("line {}: `{needle}`", n + 1))
        })
        .collect();
    assert!(
        hits.is_empty(),
        "authorization decisions must live in durable/validate.rs, not the adapter:\n{}",
        hits.join("\n")
    );
    // Type-level guard: the adapter admits intents only through the domain.
    assert!(lib.contains(".admit_run_request("));
    assert!(lib.contains("validated.into_request()"));
}
