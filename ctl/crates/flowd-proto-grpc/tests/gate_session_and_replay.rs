//! `flowd-v2-gate-carries-session-and-drops-dead-transports`: the v2
//! `PerformGate` handler hands the gate backend the admitted session's uid
//! and project, refuses a project the session is not bound to, and answers a
//! replayed request with the first recorded result without running anything.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::{FlowdService, SessionConstraints, SessionStore};
use forge_flowd_protocol::{GateAction, GateBackend, GateSession, ProtocolError};
use pb::flowd_server::Flowd;
use std::sync::{Arc, Mutex};

/// A gate backend that counts its runs and remembers the session each run got.
struct Counting {
    runs: Mutex<Vec<(GateSession, GateAction)>>,
    refuse_with: Option<String>,
}

impl Counting {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(Vec::new()),
            refuse_with: None,
        })
    }

    fn refusing(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(Vec::new()),
            refuse_with: Some(reason.to_string()),
        })
    }

    fn run_count(&self) -> usize {
        self.runs.lock().unwrap().len()
    }
}

impl GateBackend for Counting {
    fn perform_gate(
        &self,
        session: &GateSession,
        action: &GateAction,
    ) -> Result<serde_json::Value, ProtocolError> {
        let mut runs = self.runs.lock().unwrap();
        runs.push((session.clone(), action.clone()));
        // Each run answers differently, so a replay that ran the backend
        // again could not return the first result by accident.
        let n = runs.len();
        match &self.refuse_with {
            None => Ok(serde_json::json!({ "output": "done", "run": n })),
            Some(reason) => Err(ProtocolError::PolicyDenied(format!("{reason} #{n}"))),
        }
    }
}

fn force_close(project: Option<&str>, feature: &str) -> GateAction {
    GateAction::ForceClose {
        feature_id: feature.to_string(),
        args: match project {
            Some(p) => serde_json::json!({"project": p, "kind": "force-wontfix", "reason": "r"}),
            None => serde_json::json!({"kind": "force-wontfix", "reason": "r"}),
        },
    }
}

// `tonic::Status` is the handler's own error type, so the test keeps it unboxed.
#[allow(clippy::result_large_err)]
async fn call(
    svc: &FlowdService,
    token: &str,
    action: GateAction,
    key: &str,
) -> Result<pb::PerformGateResponse, tonic::Status> {
    let mut req = tonic::Request::new(pb::PerformGateRequest {
        action: Some(action.into()),
        idempotency_key: key.to_string(),
    });
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
    );
    svc.perform_gate(req).await.map(|r| r.into_inner())
}

fn service(sessions: SessionStore, backend: Arc<Counting>) -> FlowdService {
    FlowdService::new_with_session_store("gs", sessions).with_gate_backend(backend)
}

#[tokio::test]
async fn a_replayed_gate_request_returns_the_first_result_and_runs_nothing() {
    let sessions = SessionStore::new("gs");
    sessions.register_simple_session("tok", "s1", vec!["gate.perform".to_string()], u64::MAX);
    let backend = Counting::ok();
    let svc = service(sessions, backend.clone());

    let first = call(&svc, "tok", force_close(None, "f1"), "key-1")
        .await
        .unwrap();
    let second = call(&svc, "tok", force_close(None, "f1"), "key-1")
        .await
        .unwrap();

    assert_eq!(backend.run_count(), 1, "the gate ran once");
    assert_eq!(second.output_json, first.output_json);
    assert!(
        first.output_json.contains("\"run\":1"),
        "{}",
        first.output_json
    );

    // A different key is a new request and runs.
    let third = call(&svc, "tok", force_close(None, "f1"), "key-2")
        .await
        .unwrap();
    assert_eq!(backend.run_count(), 2);
    assert!(
        third.output_json.contains("\"run\":2"),
        "{}",
        third.output_json
    );
}

#[tokio::test]
async fn a_replayed_refusal_is_the_first_refusal_and_runs_nothing() {
    let sessions = SessionStore::new("gs");
    sessions.register_simple_session("tok", "s1", vec!["gate.perform".to_string()], u64::MAX);
    let backend = Counting::refusing("no policy entry");
    let svc = service(sessions, backend.clone());

    let first = call(&svc, "tok", force_close(None, "f1"), "key-1")
        .await
        .unwrap_err();
    let second = call(&svc, "tok", force_close(None, "f1"), "key-1")
        .await
        .unwrap_err();

    assert_eq!(backend.run_count(), 1);
    assert_eq!(first.code(), tonic::Code::PermissionDenied);
    assert_eq!(second.code(), first.code());
    assert_eq!(second.message(), first.message());
    assert!(first.message().contains("#1"), "{}", first.message());
}

#[tokio::test]
async fn the_same_key_with_another_action_is_a_conflict_and_runs_nothing() {
    let sessions = SessionStore::new("gs");
    sessions.register_simple_session("tok", "s1", vec!["gate.perform".to_string()], u64::MAX);
    let backend = Counting::ok();
    let svc = service(sessions, backend.clone());

    call(&svc, "tok", force_close(None, "f1"), "key-1")
        .await
        .unwrap();
    let err = call(&svc, "tok", force_close(None, "f2"), "key-1")
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::AlreadyExists);
    assert_eq!(backend.run_count(), 1);
}

#[tokio::test]
async fn the_backend_gets_the_admitted_sessions_id_uid_and_project() {
    let sessions = SessionStore::new("gs");
    sessions.register_simple_session_with_uid(
        "tok",
        "s-uid",
        vec!["gate.perform".to_string()],
        u64::MAX,
        4242,
    );
    let backend = Counting::ok();
    let svc = service(sessions, backend.clone());

    call(&svc, "tok", force_close(Some("proj-a"), "f1"), "key-1")
        .await
        .unwrap();
    let runs = backend.runs.lock().unwrap();
    let (session, _) = &runs[0];
    assert_eq!(session.session_id, "s-uid");
    assert_eq!(session.uid, 4242, "the session's uid, not 0");
    assert_eq!(session.project, None, "an unbound session has no project");
}

fn bound_session(sessions: &SessionStore, project: &str) -> String {
    let (_, _, operator) = sessions.bootstrap_operator("op");
    let (_, _, token) = sessions
        .enroll_controller(
            operator.as_str(),
            &format!("ctrl-{project}"),
            vec!["gate.perform".to_string()],
            Some(project.to_string()),
            SessionConstraints::default(),
            false,
            3600,
            3600,
        )
        .expect("enroll a project-bound controller");
    token.as_str().to_string()
}

#[tokio::test]
async fn a_session_for_project_a_asking_for_project_b_is_refused_and_runs_nothing() {
    let sessions = SessionStore::new("gs");
    let token = bound_session(&sessions, "proj-a");
    let backend = Counting::ok();
    let svc = service(sessions, backend.clone());

    let err = call(&svc, &token, force_close(Some("proj-b"), "f1"), "key-1")
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert_eq!(backend.run_count(), 0);

    // Its own project goes through. So does an action that names no project:
    // the backend runs it as the session's project, from the session the
    // authority admitted.
    call(&svc, &token, force_close(Some("proj-a"), "f1"), "key-2")
        .await
        .unwrap();
    call(&svc, &token, force_close(None, "f1"), "key-3")
        .await
        .unwrap();
    let runs = backend.runs.lock().unwrap();
    assert_eq!(runs.len(), 2);
    for (session, _) in runs.iter() {
        assert_eq!(session.project.as_deref(), Some("proj-a"));
        assert_eq!(session.session_id, "ctrl-proj-a");
    }
}
