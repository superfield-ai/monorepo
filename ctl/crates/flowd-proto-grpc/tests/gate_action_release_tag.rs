//! `product-release-tags-sender`: `GateAction::ReleaseTag` crosses the gRPC
//! boundary as a real enum value, and a value this build does not know never
//! crashes the service.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::{FlowdService, SessionStore};
use forge_flowd_protocol::{GateAction, GateBackend, GateSession, ProtocolError};
use pb::flowd_server::Flowd;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "release-token";

#[test]
fn release_tag_round_trips_through_the_proto_with_its_own_enum_value() {
    let action = GateAction::ReleaseTag {
        feature_id: "web".to_string(),
        args: serde_json::json!({"group": "web", "version": "3.0.0", "trunk": "main"}),
    };
    let wire: pb::GateAction = action.clone().into();
    assert_eq!(wire.r#type, pb::GateActionType::ReleaseTag as i32);
    assert_eq!(pb::GateActionType::ReleaseTag as i32, 6);
    let back: GateAction = wire.try_into().unwrap();
    assert_eq!(back, action);
}

#[derive(Default)]
struct Recorder(Mutex<Vec<GateAction>>);

impl GateBackend for Recorder {
    fn perform_gate(
        &self,
        _session: &GateSession,
        action: &GateAction,
    ) -> Result<serde_json::Value, ProtocolError> {
        self.0.lock().unwrap().push(action.clone());
        Ok(serde_json::json!({"output": "recorded"}))
    }
}

async fn call(svc: &FlowdService, action: pb::GateAction, key: &str) {
    let mut req = tonic::Request::new(pb::PerformGateRequest {
        action: Some(action),
        idempotency_key: key.to_string(),
    });
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {TOKEN}")).unwrap(),
    );
    let _ = svc.perform_gate(req).await;
}

#[tokio::test]
async fn the_service_hands_a_release_tag_action_to_the_gate_backend() {
    let sessions = SessionStore::new("rt");
    sessions.register_simple_session(TOKEN, "s-rt", vec!["gate.perform".to_string()], u64::MAX);
    let recorder = Arc::new(Recorder::default());
    let svc =
        FlowdService::new_with_session_store("rt", sessions).with_gate_backend(recorder.clone());
    let action = GateAction::ReleaseTag {
        feature_id: "web".to_string(),
        args: serde_json::json!({"group": "web", "version": "3.0.0"}),
    };
    call(&svc, action.clone().into(), "k1").await;
    // A value from a newer peer is not a crash.
    call(
        &svc,
        pb::GateAction {
            r#type: 99,
            ..Default::default()
        },
        "k2",
    )
    .await;
    assert_eq!(recorder.0.lock().unwrap()[0], action);
}

/// `forgectl-force-close-unattested`: `force-close` has its own wire value
/// too, so a v2 daemon's policy decides it by its own name. Moved here when
/// `gate_action_adopt_merged.rs` went with `adopt-merged`
/// (`forgectl-adopt-merged-removed`).
#[test]
fn force_close_round_trips_through_the_proto_with_its_own_enum_value() {
    let action = GateAction::ForceClose {
        feature_id: "x".to_string(),
        args: serde_json::json!({
            "project": "ctl",
            "kind": "force-wontfix",
            "caller": "owner",
            "reason": "plan cleanup",
        }),
    };
    let wire: pb::GateAction = action.clone().into();
    assert_eq!(wire.r#type, pb::GateActionType::ForceClose as i32);
    assert_eq!(pb::GateActionType::ForceClose as i32, 8);
    let back: GateAction = wire.try_into().unwrap();
    assert_eq!(back, action);
}
