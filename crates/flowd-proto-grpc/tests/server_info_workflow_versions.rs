//! `workflow-version-envelope-wiring`: GetServerInfo advertises the executor's
//! workflow format versions, and the field is optional on the wire.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::{FlowdService, SessionStore};
use forge_flowd_protocol::{ExecutorCapabilities, ServerInfo};
use pb::flowd_server::Flowd;

const TOKEN: &str = "info-token";

#[tokio::test]
async fn get_server_info_returns_current_workflow_format_versions() {
    let sessions = SessionStore::new("wvw");
    sessions.register_simple_session(TOKEN, "s-info", vec!["server.info".to_string()], u64::MAX);
    let svc = FlowdService::new_with_session_store("wvw", sessions);
    let mut req = tonic::Request::new(pb::GetServerInfoRequest {});
    req.metadata_mut().insert(
        "authorization",
        tonic::metadata::MetadataValue::try_from(format!("Bearer {TOKEN}")).unwrap(),
    );
    let info = svc
        .get_server_info(req)
        .await
        .unwrap()
        .into_inner()
        .info
        .unwrap();
    assert_eq!(info.workflow_format_versions, vec![1]);
    assert_eq!(
        info.workflow_format_versions,
        ExecutorCapabilities::current().workflow_format_versions
    );
}

fn info(versions: Vec<u32>) -> ServerInfo {
    ServerInfo {
        protocol_version: 2,
        build_version: "t".to_string(),
        installation: "i".to_string(),
        profiles: vec![],
        profile: Default::default(),
        workflow_format_versions: versions,
        build_commit: String::new(),
    }
}

#[test]
fn conversion_round_trips_the_field_including_absent() {
    let wire: pb::ServerInfo = info(vec![1, 2]).into();
    assert_eq!(wire.workflow_format_versions, vec![1, 2]);
    let back: ServerInfo = wire.into();
    assert_eq!(back.workflow_format_versions, vec![1, 2]);

    // An older peer never sets the field: it reads as legacy grammar only.
    let old = pb::ServerInfo::default();
    let back: ServerInfo = old.into();
    assert!(back.workflow_format_versions.is_empty());
    assert!(ExecutorCapabilities {
        workflow_format_versions: back.workflow_format_versions
    }
    .supports_workflow_version(None));
}
