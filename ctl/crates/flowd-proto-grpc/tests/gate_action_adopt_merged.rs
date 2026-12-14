//! `adopt-merged-external-evidence`: `GateAction::AdoptMerged` crosses the
//! gRPC boundary as its own enum value rather than decaying to another action.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb;
use forge_flowd_protocol::GateAction;

#[test]
fn adopt_merged_round_trips_through_the_proto_with_its_own_enum_value() {
    let action = GateAction::AdoptMerged {
        feature_id: "ext".to_string(),
        args: serde_json::json!({"project": "ctl", "commit": "c28b560", "ci_exit": 1}),
    };
    let wire: pb::GateAction = action.clone().into();
    assert_eq!(wire.r#type, pb::GateActionType::AdoptMerged as i32);
    assert_eq!(pb::GateActionType::AdoptMerged as i32, 7);
    let back: GateAction = wire.try_into().unwrap();
    assert_eq!(back, action);
}

/// `forgectl-force-close-unattested`: `force-close` has its own wire value
/// too, so a v2 daemon's policy decides it by its own name.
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
