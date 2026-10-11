use crate::support;
use support::lib_helpers::*;

use forge_core::config::{
    Config, Layer, Resolved, DEFAULT_FLOWD_ENDPOINT, DEFAULT_FLOWD_INSTALLATION,
};
use forge_flowd_client::ClientError;
use forge_flowd_protocol::ProtocolError;
use forgectl::GateFailure;
use std::path::PathBuf;

#[test]
fn test_cli_golden_error_families_never_report_flowd_not_running() {
    // 1. WrongIdentity: Must report server identity mismatch and NEVER "flowd is not running"
    let err = ClientError::Protocol(ProtocolError::WrongIdentity {
        expected: "installation-prod".to_string(),
        got: "installation-dev".to_string(),
    });
    let failure = GateFailure::from_client_error(err);
    assert_eq!(failure.exit_code(), 6);
    assert!(failure.message().contains("server identity mismatch"));
    assert!(!failure.message().contains("flowd is not running"));

    // 2. TLS error: Must report TLS error and NEVER "flowd is not running"
    let err_tls = ClientError::Tls("invalid peer certificate: UnknownIssuer".to_string());
    let failure_tls = GateFailure::from_client_error(err_tls);
    assert_eq!(failure_tls.exit_code(), 1);
    assert!(failure_tls.message().contains("TLS error"));
    assert!(!failure_tls.message().contains("flowd is not running"));

    // 3. UnsupportedProtocol: Must report unsupported protocol
    let err_proto = ClientError::Protocol(ProtocolError::UnsupportedProtocol(
        "version 99 not supported".to_string(),
    ));
    let failure_proto = GateFailure::from_client_error(err_proto);
    assert_eq!(failure_proto.exit_code(), 1);
    assert!(failure_proto.message().contains("unsupported protocol"));
    assert!(!failure_proto.message().contains("flowd is not running"));

    // 4. PolicyDenied: Exit code 3, flowd policy denial
    let err_pol =
        ClientError::Protocol(ProtocolError::PolicyDenied("no push authority".to_string()));
    let failure_pol = GateFailure::from_client_error(err_pol);
    assert_eq!(failure_pol.exit_code(), 3);
    assert!(failure_pol.message().contains("flowd policy denial"));
    assert!(!failure_pol.message().contains("flowd is not running"));

    // 5. Unauthenticated: Exit code 3, flowd authentication failed
    let err_auth = ClientError::Protocol(ProtocolError::Unauthenticated(
        "bearer token expired".to_string(),
    ));
    let failure_auth = GateFailure::from_client_error(err_auth);
    assert_eq!(failure_auth.exit_code(), 3);
    assert!(failure_auth
        .message()
        .contains("flowd authentication failed"));
    assert!(!failure_auth.message().contains("flowd is not running"));

    // 6. InvalidRequest: Exit code 2, invalid request
    let err_req = ClientError::Protocol(ProtocolError::InvalidRequest(
        "missing project_id".to_string(),
    ));
    let failure_req = GateFailure::from_client_error(err_req);
    assert_eq!(failure_req.exit_code(), 2);
    assert!(failure_req.message().contains("invalid request"));

    // 7. ResourceExhausted: Exit code 6, resource exhausted
    let err_res = ClientError::Protocol(ProtocolError::ResourceExhausted(
        "all slots full".to_string(),
    ));
    let failure_res = GateFailure::from_client_error(err_res);
    assert_eq!(failure_res.exit_code(), 6);
    assert!(failure_res.message().contains("resource exhausted"));

    // 8. StalePrecondition: Exit code 6, stale precondition
    let err_stale = ClientError::Protocol(ProtocolError::StalePrecondition(
        "expected old ref mismatch".to_string(),
    ));
    let failure_stale = GateFailure::from_client_error(err_stale);
    assert_eq!(failure_stale.exit_code(), 6);
    assert!(failure_stale.message().contains("stale precondition"));

    // 9. Cancelling: Exit code 1
    let err_cancelling = ClientError::Protocol(ProtocolError::Cancelling(
        "attempt is terminating".to_string(),
    ));
    let failure_cancelling = GateFailure::from_client_error(err_cancelling);
    assert_eq!(failure_cancelling.exit_code(), 1);
    assert!(failure_cancelling.message().contains("cancelling"));

    // 10. Cancelled: Exit code 1
    let err_cancelled =
        ClientError::Protocol(ProtocolError::Cancelled("aborted by operator".to_string()));
    let failure_cancelled = GateFailure::from_client_error(err_cancelled);
    assert_eq!(failure_cancelled.exit_code(), 1);
    assert!(failure_cancelled.message().contains("cancelled"));

    // 11. ResultExpired: Exit code 1
    let err_expired =
        ClientError::Protocol(ProtocolError::ResultExpired("result purged".to_string()));
    let failure_expired = GateFailure::from_client_error(err_expired);
    assert_eq!(failure_expired.exit_code(), 1);
    assert!(failure_expired.message().contains("result expired"));

    // 12. ExecutionFailed: Exit code 1
    let err_exec = ClientError::Protocol(ProtocolError::ExecutionFailed(
        "container crashed".to_string(),
    ));
    let failure_exec = GateFailure::from_client_error(err_exec);
    assert_eq!(failure_exec.exit_code(), 1);
    assert!(failure_exec.message().contains("execution failure"));

    // 13. Unavailable: Exit code 6, reports flowd is not running
    let err_unavail =
        ClientError::Protocol(ProtocolError::Unavailable("connection refused".to_string()));
    let failure_unavail = GateFailure::from_client_error(err_unavail);
    assert_eq!(failure_unavail.exit_code(), 6);
    assert!(failure_unavail.message().contains("flowd is not running"));

    // 14. Transport error with Connection Refused: Exit code 6, reports flowd is not running
    let err_transport_refused =
        ClientError::Transport("connection refused (os error 111)".to_string());
    let failure_transport = GateFailure::from_client_error(err_transport_refused);
    assert_eq!(failure_transport.exit_code(), 6);
    assert!(failure_transport.message().contains("flowd is not running"));
}

#[test]
fn test_local_commands_succeed_with_flowd_unavailable() {
    let mut db = plan_fixture();
    set_flowd_socket(
        &mut db,
        &PathBuf::from("/nonexistent/flowd.sock"),
        "offline-proj",
    );

    // 1. show-plan / DAG inspection is purely local
    let roots = ordered_root_groups(&db);
    assert!(
        roots.is_ok(),
        "ordered_root_groups must succeed with flowd unavailable"
    );

    // 2. status / features inspection is purely local
    let ordered = db.ready_ordered(None, 0);
    assert!(!ordered.is_empty(), "ready_ordered must succeed locally");

    // 3. selection from cached facts is purely local
    let next = db.select_next(None, 0);
    assert!(
        next.is_some(),
        "select_next must succeed with flowd unavailable"
    );
}

#[test]
fn test_explicit_v1_versus_v2_configuration_resolution() {
    let mut cfg = Config::default();
    assert!(!cfg.flowd_socket.is_set());
    assert!(!cfg.flowd_endpoint.is_set());
    // Default does not explicitly configure v1
    assert!(!cfg.is_flowd_v1());

    // Explicit v1: socket set in global layer, endpoint unset
    cfg.flowd_socket = Resolved {
        value: PathBuf::from("/run/flowd/custom.sock"),
        layer: Layer::Global,
    };
    assert!(cfg.is_flowd_v1());

    // Configuring endpoint explicitly selects v2
    cfg.flowd_endpoint = Resolved {
        value: "https://flowd.internal:7443".to_string(),
        layer: Layer::Global,
    };
    assert!(!cfg.is_flowd_v1());

    // Endpoint spec carries transport-aware fields
    cfg.flowd_installation = Resolved {
        value: "cluster-alpha".to_string(),
        layer: Layer::Global,
    };
    cfg.flowd_trust_file = Resolved {
        value: Some(PathBuf::from("/etc/flowd/ca.pem")),
        layer: Layer::Global,
    };
    cfg.flowd_credential_file = Resolved {
        value: Some(PathBuf::from("/var/run/flowd/token")),
        layer: Layer::Global,
    };

    let spec = cfg.flowd_endpoint_spec();
    assert_eq!(spec.address, "https://flowd.internal:7443");
    assert_eq!(spec.installation, "cluster-alpha");
    assert_eq!(spec.trust, "/etc/flowd/ca.pem");
    assert_eq!(spec.session, "/var/run/flowd/token");
}

#[test]
fn test_default_endpoint_spec_uses_loopback_and_default_identity() {
    let cfg = Config::default();
    let spec = cfg.flowd_endpoint_spec();
    assert_eq!(spec.address, DEFAULT_FLOWD_ENDPOINT);
    assert_eq!(spec.installation, DEFAULT_FLOWD_INSTALLATION);
    assert_eq!(
        spec.trust,
        format!(
            "platform-config://flowd/{}/trust",
            DEFAULT_FLOWD_INSTALLATION
        )
    );
    assert_eq!(spec.session, "runtime-credential://flowd/current-session");
}

#[test]
fn test_cli_merge_uses_session_routing_via_grpc_instead_of_unix_socket() {
    let _guard = lock_cwd();
    let (repo, mut _db) = repo_with_ready_feature("v2-merge", "a");
    let mut cfg = _db.config().clone();
    cfg.flowd_endpoint.value = "https://127.0.0.1:9999".to_string();
    cfg.flowd_endpoint.layer = forge_core::config::Layer::Global;
    cfg.flowd_socket.value = std::path::PathBuf::from("/nonexistent");
    _db.set_config(cfg);
    let db_path = repo.join("test.plan");
    _db.save(&db_path).unwrap();
    let f = _db.features.get("a").unwrap();
    let real_sha = f.branch_sha.clone().unwrap();
    seed_passing_run(&repo, "v2-merge", &real_sha, "b87bdd5ab675c914");

    std::fs::create_dir_all(repo.join(".forge")).unwrap();
    std::fs::write(
        repo.join(".forge/config.yaml"),
        "flowd:
  endpoint: https://127.0.0.1:9999
",
    )
    .unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(&repo)
        .env("XDG_CONFIG_HOME", repo.join("xdg"))
        .args(["--db", db_path.to_str().unwrap()])
        .args(["merge-feature", "a"])
        .output()
        .unwrap();

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("transport error")
            || stderr.contains("connection error")
            || stderr.contains("invalid URL")
            || stderr.contains("error trying to connect"),
        "expected gRPC connection error, got: {}",
        stderr
    );
    assert!(
        !stderr.contains("No such file or directory"),
        "should not attempt unix socket connection, got: {}",
        stderr
    );
}
