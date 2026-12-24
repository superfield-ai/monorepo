#[tokio::test]
async fn gate_rpc_without_backend_fails() {
    let store = SessionStore::new("test");
    let svc = FlowdService::new_with_session_store("test", store.clone());
    let token = "test-token";
    store.register_simple_session(token, "s-1", vec!["gate.perform".to_string()], 9999999999);
    let mut req = tonic::Request::new(pb::PerformGateRequest {
        action: Some(pb::GateAction {
            r#type: pb::GateActionType::MergeFeature as i32,
            feature_id: "f1".to_string(),
            ..Default::default()
        }),
        idempotency_key: "idempotency_key".to_string(),
    });
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {}", token)).unwrap(),
    );
    let resp = svc.perform_gate(req).await;
    assert!(resp.is_err());
    assert_eq!(resp.unwrap_err().code(), tonic::Code::Unimplemented);
}
use super::*;

#[test]
fn execution_intent_digest_binds_candidate_and_workspace_fields() {
    let spec = ExecutionSpec {
        project_id: "ctl".to_string(),
        source_oid: "a".repeat(40),
        ..ExecutionSpec::default()
    };
    let digest = FlowdService::intent_canonical_digest(
        &spec,
        "",
        "refs/heads/main",
        "refs/heads/staging/one",
        &"a".repeat(40),
    )
    .unwrap();
    assert_ne!(
        digest,
        FlowdService::intent_canonical_digest(
            &spec,
            "",
            "refs/heads/main",
            "refs/heads/staging/two",
            &"a".repeat(40),
        )
        .unwrap()
    );
    assert_ne!(
        digest,
        FlowdService::intent_canonical_digest(
            &spec,
            "workspace-123",
            "refs/heads/main",
            "refs/heads/staging/one",
            &"a".repeat(40),
        )
        .unwrap()
    );
}

#[test]
fn session_context_conversion_roundtrip() {
    let sc = SessionContext {
        session_id: "sess-12345".to_string(),
    };
    let pb_sc: pb::SessionContext = sc.clone().into();
    assert_eq!(pb_sc.session_id, "sess-12345");
    let back: SessionContext = pb_sc.into();
    assert_eq!(back, sc);
}

#[test]
fn convert_error_unauthenticated() {
    let err = ProtocolError::Unauthenticated("missing token".to_string());
    let pb_err = FlowdService::convert_error(err);
    assert_eq!(pb_err.code, pb::ProtocolErrorCode::Unauthenticated as i32);
    assert_eq!(pb_err.message, "missing token");
}

#[test]
fn gate_action_conversion_roundtrip() {
    let action = GateAction::MergeFeature {
        feature_id: "feat-auth-1".to_string(),
        args: serde_json::json!({}),
    };
    let pb_action: pb::GateAction = action.clone().into();
    assert_eq!(pb_action.r#type, pb::GateActionType::MergeFeature as i32);
    let back: GateAction = pb_action.try_into().unwrap();
    assert_eq!(back, action);
}

#[test]
fn service_auth_checks() {
    let svc = FlowdService::new("test-inst").with_session(
        "valid-token-secret",
        ServerSession {
            session_id: "sess-1".to_string(),
            actions: vec!["server.info".to_string()],
            nbf: 0,
            exp: u64::MAX,
        },
    );

    // 1. Missing header
    let req1 = TonicRequest::new(GetServerInfoRequest {});
    let err1 = svc.authenticate(&req1, "server.info").unwrap_err();
    assert_eq!(err1.code(), tonic::Code::Unauthenticated);
    assert!(err1.message().contains("missing bearer credential"));

    // 2. Invalid scheme
    let mut req2 = TonicRequest::new(GetServerInfoRequest {});
    req2.metadata_mut()
        .insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
    let err2 = svc.authenticate(&req2, "server.info").unwrap_err();
    assert_eq!(err2.code(), tonic::Code::Unauthenticated);
    assert!(err2.message().contains("must use Bearer scheme"));

    // 3. Unknown token
    let mut req3 = TonicRequest::new(GetServerInfoRequest {});
    req3.metadata_mut()
        .insert("authorization", "Bearer wrong-token".parse().unwrap());
    let err3 = svc.authenticate(&req3, "server.info").unwrap_err();
    assert_eq!(err3.code(), tonic::Code::Unauthenticated);
    assert!(err3
        .message()
        .contains("invalid or unknown bearer credential"));

    // 4. Valid token, correct action
    let mut req4 = TonicRequest::new(GetServerInfoRequest {});
    req4.metadata_mut().insert(
        "authorization",
        "Bearer valid-token-secret".parse().unwrap(),
    );
    let session = svc.authenticate(&req4, "server.info").unwrap();
    assert_eq!(session.session_id, "sess-1");

    // 5. Valid token, missing action
    let mut req5 = TonicRequest::new(GetServerInfoRequest {});
    req5.metadata_mut().insert(
        "authorization",
        "Bearer valid-token-secret".parse().unwrap(),
    );
    let err5 = svc.authenticate(&req5, "run.submit").unwrap_err();
    assert_eq!(err5.code(), tonic::Code::PermissionDenied);
}

// ----------------------------------------------------------------------
// `control-plane-budgets`: the limits this adapter enforces.
// ----------------------------------------------------------------------

use forge_flowd_protocol::{
    AttemptRecord, AttemptStatus, BeginExecutionIntent, BeginExecutionOutcome, CandidateBinding,
    CandidateRequest, ExecutionBackend, ExecutionManifest,
};
use tokio_stream::StreamExt;

const SESSION: &str = "sess-budgets";
const TOKEN: &str = "budgets-token";

/// `get_attempt` takes `delay`; `cancel_attempt` acks at once.
struct StubBackend {
    delay: std::time::Duration,
}

impl ExecutionBackend for StubBackend {
    fn begin(
        &self,
        _: &BeginExecutionIntent,
        _: OperationId,
        _: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
    fn submit_step(
        &self,
        _: &forge_flowd_protocol::SubmitStepIntent,
    ) -> Result<forge_flowd_protocol::StepSubmissionOutcome, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
    fn get_attempt(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
        std::thread::sleep(self.delay);
        Ok(AttemptRecord {
            execution_id,
            preparation_operation_id: OperationId::new(),
            session_id: SESSION.to_string(),
            project_id: "ctl".to_string(),
            status: AttemptStatus::RunningStep,
            intent_digest: String::new(),
            manifest: ExecutionManifest::default(),
            manifest_digest: String::new(),
            workspace: String::new(),
            slot: 1,
            steps: Vec::new(),
            created_at: 0,
            updated_at: 0,
            started_at: None,
            finished_at: None,
            failure_reason: None,
            lease_until: None,
            absolute_deadline: None,
            active_watchdog_id: None,
            output_bytes: 0,
            degraded: false,
            receipt: None,
            profile: Default::default(),
            execution_profile: String::new(),
            stop_cause: None,
            lifecycle: None,
            lifecycle_history: Vec::new(),
            runtime_name: None,
            step_runs: Vec::new(),
            selection: None,
        })
    }
    fn cancel_attempt(&self, _: OperationId) -> Result<AttemptStatus, ProtocolError> {
        Ok(AttemptStatus::Cancelled)
    }
    fn verify_candidate(&self, _: &CandidateRequest) -> Result<CandidateBinding, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
}

fn service(budgets: ControlPlaneBudgets) -> (FlowdService, SessionStore) {
    let store = SessionStore::new("budgets");
    store.register_simple_session(
        TOKEN,
        SESSION,
        vec![
            "server.info".to_string(),
            "operation.read".to_string(),
            "operation.cancel".to_string(),
        ],
        u64::MAX,
    );
    let svc = FlowdService::new_with_session_store("budgets", store.clone())
        .with_execution_backend(Arc::new(StubBackend {
            delay: std::time::Duration::ZERO,
        }))
        .with_control_plane_budgets(budgets);
    (svc, store)
}

fn authed<T>(message: T) -> TonicRequest<T> {
    let mut request = TonicRequest::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    request
}

fn operation(store: &SessionStore, key: &str) -> OperationId {
    store
        .admit_operation(TOKEN, "operation.read", None, key, "digest", false)
        .unwrap()
        .0
}

/// `control_plane.max_request_body_bytes`: a body at the budget passes
/// this check, one byte over is refused by key.
#[tokio::test]
async fn request_body_is_accepted_at_the_limit_and_refused_by_name_past_it() {
    let (svc, _) = service(ControlPlaneBudgets {
        max_request_body_bytes: 64,
        max_output_event_bytes: 64,
        ..Default::default()
    });
    let body = |len: usize| pb::CreateChildSessionRequest {
        actions: vec!["x".repeat(len)],
        ..Default::default()
    };
    // field tag (1) + length prefix (1) + payload = 64 bytes.
    let at_limit = authed(body(62));
    assert_eq!(prost::Message::encoded_len(at_limit.get_ref()), 64);
    let err = svc.create_child_session(at_limit).await.unwrap_err();
    assert!(
        !err.message().contains("control_plane."),
        "{}",
        err.message()
    );

    let err = svc
        .create_child_session(authed(body(63)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .starts_with("control_plane.max_request_body_bytes exceeded: 65 bytes"),
        "{}",
        err.message()
    );
}

/// `control_plane.max_metadata_bytes`, counted as key + value bytes.
#[tokio::test]
async fn metadata_is_accepted_at_the_limit_and_refused_by_name_past_it() {
    let (svc, _) = service(ControlPlaneBudgets {
        max_metadata_bytes: 256,
        ..Default::default()
    });
    let with_header = |len: usize| {
        let mut request = authed(GetServerInfoRequest {});
        request
            .metadata_mut()
            .insert("x-pad", "p".repeat(len).parse().unwrap());
        request
    };
    let auth_bytes = "authorization".len() + format!("Bearer {TOKEN}").len();
    let pad_at_limit = 256 - auth_bytes - "x-pad".len();
    svc.get_server_info(with_header(pad_at_limit))
        .await
        .expect("metadata exactly at the budget is accepted");
    let err = svc
        .get_server_info(with_header(pad_at_limit + 1))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .starts_with("control_plane.max_metadata_bytes exceeded: 257 bytes"),
        "{}",
        err.message()
    );
}

/// `control_plane.max_watchers_per_session`: the second stream opens,
/// the third is refused by key, and closing a stream frees its slot.
#[tokio::test]
async fn watchers_per_session_are_accepted_at_the_limit_and_refused_by_name_past_it() {
    let (svc, store) = service(ControlPlaneBudgets::default());
    let op = operation(&store, "watch");
    let watch = || {
        authed(pb::WatchOperationRequest {
            operation_id: Some(op.into()),
            from_sequence: 0,
        })
    };
    let first = svc.watch_operation(watch()).await.unwrap().into_inner();
    let second = svc.watch_operation(watch()).await.unwrap().into_inner();
    assert_eq!(svc.watchers_for_session(SESSION), 2);
    let err = svc.watch_operation(watch()).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
    assert!(
        err.message()
            .starts_with("control_plane.max_watchers_per_session exceeded: 3 watchers"),
        "{}",
        err.message()
    );

    drop(first);
    drop(second);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while svc.watchers_for_session(SESSION) != 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(svc.watchers_for_session(SESSION), 0);
    svc.watch_operation(watch())
        .await
        .expect("a freed slot is reusable");
}

/// A watch delivers appended events live and ends on the terminal
/// state change.
#[tokio::test]
async fn watch_streams_events_until_terminal() {
    let (svc, store) = service(ControlPlaneBudgets::default());
    let op = operation(&store, "stream");
    let mut stream = svc
        .watch_operation(authed(pb::WatchOperationRequest {
            operation_id: Some(op.into()),
            from_sequence: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    store
        .durable()
        .append_event(
            &op,
            forge_flowd_protocol::EventKind::Stdout,
            serde_json::json!("hello"),
        )
        .unwrap();
    let batch = stream.next().await.unwrap().unwrap();
    assert_eq!(batch.events.len(), 1);
    assert!(batch.more);
    store
        .durable()
        .transition_operation_status(&op, OperationStatus::Running)
        .unwrap();
    store
        .durable()
        .transition_operation_status(&op, OperationStatus::Succeeded)
        .unwrap();
    let mut saw_terminal = false;
    while let Some(item) = stream.next().await {
        if !item.unwrap().more {
            saw_terminal = true;
            break;
        }
    }
    assert!(saw_terminal);
}

/// `control_plane.watch_authz_recheck_millis`: a session that expires
/// under an open watch ends the stream with the authority's refusal
/// within a couple of recheck ticks, not at the next event.
#[tokio::test]
async fn watch_rechecks_authorization_on_the_configured_interval() {
    let store = SessionStore::new("recheck");
    // The session is live when the watch opens, however slow the host
    // is: it expires only when the test expires it below, not when a
    // one-second wall-clock window happens to close.
    store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], u64::MAX);
    let svc = FlowdService::new_with_session_store("recheck", store.clone())
        .with_control_plane_budgets(ControlPlaneBudgets {
            watch_authz_recheck_millis: 100,
            ..Default::default()
        });
    let op = operation(&store, "expiring");
    let mut stream = svc
        .watch_operation(authed(pb::WatchOperationRequest {
            operation_id: Some(op.into()),
            from_sequence: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    // Expire the session under the open watch: re-register it with an
    // expiry long past.
    store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], 1);
    // Event awaited: the stream's refusal item. Replayed/live event
    // batches may precede it; the first error item is the recheck
    // firing. Ending the stream on the recheck rather than at the next
    // event (none ever comes here) is the property, so a bound stays:
    // 30 s is generous for 100 ms ticks on a loaded 16-cpu host, and a
    // watch that never rechecked would never end at all.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let err = loop {
        let item = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("timed out after 30s waiting for the watch to end with the expired session's refusal")
            .expect("stream must end with the refusal, not silently");
        if let Err(status) = item {
            break status;
        }
    };
    assert_eq!(
        err.code(),
        tonic::Code::PermissionDenied,
        "{}",
        err.message()
    );
}

/// `control_plane.control_rpc_deadline_secs`, server side: a control
/// handler that overruns is cut off by key.
#[tokio::test]
async fn control_deadline_is_enforced_by_name_on_the_server() {
    let store = SessionStore::new("deadline");
    store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], u64::MAX);
    let svc = FlowdService::new_with_session_store("deadline", store)
        .with_execution_backend(Arc::new(StubBackend {
            delay: std::time::Duration::from_secs(3),
        }))
        .with_control_plane_budgets(ControlPlaneBudgets {
            control_rpc_deadline_secs: 1,
            ..Default::default()
        });
    let started = std::time::Instant::now();
    let err = svc
        .get_execution(authed(pb::GetExecutionRequest {
            execution_id: Some(OperationId::new().into()),
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::DeadlineExceeded);
    assert!(
        err.message()
            .starts_with("control_plane.control_rpc_deadline_secs"),
        "{}",
        err.message()
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

/// Control concurrency and execution slots are independent counters:
/// a saturated build pool never refuses a control RPC, an exhausted
/// control pool never refuses by the control key on an execution RPC,
/// and a control RPC never moves the build count.
#[tokio::test]
async fn control_concurrency_and_execution_slots_are_independent() {
    let (svc, _) = service(ControlPlaneBudgets {
        max_concurrent_control: 1,
        ..Default::default()
    });
    let builds = Arc::clone(svc.build_semaphore());
    let held_builds = builds
        .acquire_many(MAX_CONCURRENT_BUILDS as u32)
        .await
        .unwrap();
    assert_eq!(builds.available_permits(), 0);
    svc.get_server_info(authed(GetServerInfoRequest {}))
        .await
        .expect("control admitted while every build slot is held");
    assert_eq!(builds.available_permits(), 0);
    svc.cancel_execution(authed(pb::CancelExecutionRequest {
        execution_id: Some(OperationId::new().into()),
    }))
    .await
    .expect("cancellation admitted while every build slot is held");
    drop(held_builds);
    assert_eq!(svc.control_semaphore().available_permits(), 1);

    let held_control = svc.control_semaphore().acquire().await.unwrap();
    let err = svc
        .get_server_info(authed(GetServerInfoRequest {}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
    assert!(
        err.message()
            .starts_with("control_plane.max_concurrent_control exceeded"),
        "{}",
        err.message()
    );
    let err = svc
        .begin_execution(authed(pb::BeginExecutionRequest::default()))
        .await
        .unwrap_err();
    assert!(
        !err.message().contains("max_concurrent_control"),
        "an execution RPC must not be admitted through the control counter: {}",
        err.message()
    );
    assert_eq!(builds.available_permits(), MAX_CONCURRENT_BUILDS);
    drop(held_control);
}
