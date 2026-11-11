//! `flowd-unknown-gate-action-refused`: a gate action value this build does
//! not know is refused by name. It never decays to `Import`, so a newer
//! client's action is never checked against another action's policy.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::{FlowdService, SessionStore, UnknownGateAction};
use forge_flowd_protocol::{GateAction, GateBackend, ProtocolError};
use pb::flowd_server::Flowd;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "unknown-token";

#[test]
fn an_unknown_action_value_is_refused_not_mapped_to_import() {
    for value in [0, 8, 99, -1] {
        let wire = pb::GateAction {
            r#type: value,
            data_json: "{\"features\":[]}".to_string(),
            ..Default::default()
        };
        let got: Result<GateAction, UnknownGateAction> = wire.try_into();
        let err = got.expect_err("an unknown action must be refused");
        assert_eq!(err.value, value);
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("unknown gate action {value}")),
            "{msg}"
        );
        assert!(msg.contains("older than the client"), "{msg}");
        assert!(msg.contains(env!("CARGO_PKG_VERSION")), "{msg}");
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<GateAction>>);

impl GateBackend for Recorder {
    // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: this double takes the new session argument.
    fn perform_gate(&self, action: &GateAction) -> Result<serde_json::Value, ProtocolError> {
        self.0.lock().unwrap().push(action.clone());
        Ok(serde_json::json!({"output": "recorded"}))
    }
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: add
// `async fn a_replayed_gate_request_returns_the_first_result_and_runs_nothing()`: call svc.perform_gate twice
// with a known action and the same idempotency_key, using a counting GateBackend double like Recorder above.
// Assert the backend ran once and the second PerformGateResponse equals the first.
#[tokio::test]
async fn the_service_refuses_an_unknown_action_before_the_gate_backend() {
    let sessions = SessionStore::new("ua");
    sessions.register_simple_session(TOKEN, "s-ua", vec!["gate.perform".to_string()], u64::MAX);
    let recorder = Arc::new(Recorder::default());
    let svc = FlowdService::new_with_session_store("ua", sessions)
        .with_build_commit("abc1234")
        .with_gate_backend(recorder.clone());
    let mut req = tonic::Request::new(pb::PerformGateRequest {
        action: Some(pb::GateAction {
            r#type: 99,
            ..Default::default()
        }),
        idempotency_key: "k1".to_string(),
    });
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {TOKEN}")).unwrap(),
    );
    let status = svc.perform_gate(req).await.expect_err("must refuse");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("unknown gate action 99"));
    assert!(status.message().contains("abc1234"));
    assert!(recorder.0.lock().unwrap().is_empty());
}
