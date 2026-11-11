// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_client::{
    build_tls_config, ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_proto_grpc::{FlowdService, ServerSession};
use forge_flowd_protocol::{BearerToken, Endpoint, ProtocolError, SessionContext};
use std::path::PathBuf;
use tonic::transport::{Identity, Server, ServerTlsConfig};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

async fn start_test_server(
    cert_file: &str,
    key_file: &str,
    session: Option<(&str, ServerSession)>,
) -> (u16, tokio::sync::oneshot::Sender<()>) {
    let dir = fixtures_dir();
    let cert = std::fs::read_to_string(dir.join(cert_file)).expect("read cert");
    let key = std::fs::read_to_string(dir.join(key_file)).expect("read key");
    let identity = Identity::from_pem(cert, key);

    let svc = FlowdService::new("test-installation");
    if let Some((token, sess)) = session {
        svc.register_session(token, sess);
    }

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
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
    });

    (port, shutdown_tx)
}

#[tokio::test]
async fn test_server_authenticated_tls_accepts_valid_server_without_client_cert() {
    let (port, _shutdown) = start_test_server(
        "server.crt",
        "server.key",
        Some((
            "secret-token-123",
            ServerSession {
                session_id: "session-1".to_string(),
                actions: vec!["server.info".to_string()],
                nbf: 0,
                exp: u64::MAX,
            },
        )),
    )
    .await;

    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");

    // Client provides ONLY the server trust anchor (CA certificate).
    // NO client certificates or keys are configured.
    let config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://localhost:{}", port),
            installation: "test-installation".to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new("secret-token-123")),
        ..Default::default()
    };

    let client = GrpcFlowdClient::connect(&config)
        .await
        .expect("connection with server-authenticated TLS must succeed");

    let info = client.get_server_info().await.expect("RPC must succeed");
    assert_eq!(info.protocol_version, 2);
    assert_eq!(info.installation, "test-installation");
}

#[tokio::test]
async fn test_server_authenticated_tls_rejects_impostor_server() {
    // Start an impostor server whose certificate is signed by Impostor CA
    let (port, _shutdown) = start_test_server(
        "impostor_server.crt",
        "impostor_server.key",
        Some((
            "secret-token-123",
            ServerSession {
                session_id: "session-1".to_string(),
                actions: vec!["server.info".to_string()],
                nbf: 0,
                exp: u64::MAX,
            },
        )),
    )
    .await;

    // Client trusts ONLY the legitimate CA, NOT the Impostor CA
    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");

    let config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://localhost:{}", port),
            installation: "test-installation".to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new("secret-token-123")),
        request_timeout: std::time::Duration::from_secs(3),
        ..Default::default()
    };

    // Connecting to impostor server MUST fail at TLS handshake
    let result = GrpcFlowdClient::connect(&config).await;
    match result {
        Err(ClientError::Tls(err_msg)) => {
            // Rejection is classified distinctly as a TLS verification failure
            assert!(
                err_msg.contains("invalid peer certificate")
                    || err_msg.contains("UnknownIssuer")
                    || err_msg.contains("Certificate")
                    || err_msg.contains("handshake"),
                "Expected TLS certificate validation failure, got: {}",
                err_msg
            );
        }
        Err(other) => {
            panic!("Expected ClientError::Tls, got: {:?}", other);
        }
        Ok(_) => {
            panic!("Connection to impostor server must NOT succeed");
        }
    }
}

#[tokio::test]
async fn test_rpc_bearer_auth_missing_and_invalid_distinction() {
    let (port, _shutdown) = start_test_server(
        "server.crt",
        "server.key",
        Some((
            "valid-production-token",
            ServerSession {
                session_id: "session-auth-check".to_string(),
                actions: vec!["server.info".to_string()],
                nbf: 0,
                exp: u64::MAX,
            },
        )),
    )
    .await;

    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");

    // Case 1: Missing bearer credential
    let missing_auth_config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://localhost:{}", port),
            installation: "test-installation".to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem.clone()),
        tls_domain: Some("localhost".to_string()),
        bearer_token: None, // No token presented
        ..Default::default()
    };

    let client_no_auth = GrpcFlowdClient::connect(&missing_auth_config)
        .await
        .expect("TLS connection succeeds without client cert");

    let err_missing = client_no_auth
        .get_server_info()
        .await
        .expect_err("Missing bearer credential must be rejected");

    match err_missing {
        ClientError::Protocol(ProtocolError::Unauthenticated(msg)) => {
            assert!(
                msg.contains("missing bearer credential"),
                "Expected missing bearer credential message, got: {}",
                msg
            );
        }
        other => panic!("Expected ProtocolError::Unauthenticated, got: {:?}", other),
    }

    // Case 2: Invalid bearer credential
    let invalid_auth_config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://localhost:{}", port),
            installation: "test-installation".to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem.clone()),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new("attacker-bogus-token")),
        ..Default::default()
    };

    let client_invalid_auth = GrpcFlowdClient::connect(&invalid_auth_config)
        .await
        .expect("TLS connection succeeds without client cert");

    let err_invalid = client_invalid_auth
        .get_server_info()
        .await
        .expect_err("Invalid bearer credential must be rejected");

    match err_invalid {
        ClientError::Protocol(ProtocolError::Unauthenticated(msg)) => {
            assert!(
                msg.contains("invalid or unknown bearer credential"),
                "Expected invalid/unknown bearer credential message, got: {}",
                msg
            );
        }
        other => panic!("Expected ProtocolError::Unauthenticated, got: {:?}", other),
    }

    // Case 3: Valid bearer credential succeeds
    let valid_auth_config = FlowdClientConfig {
        endpoint: Endpoint {
            address: format!("https://localhost:{}", port),
            installation: "test-installation".to_string(),
            trust: "trust-anchor".to_string(),
            session: "session-ref".to_string(),
        },
        ca_cert_pem: Some(ca_pem),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new("valid-production-token")),
        ..Default::default()
    };

    let client_valid = GrpcFlowdClient::connect(&valid_auth_config)
        .await
        .expect("TLS connection succeeds");

    let info = client_valid
        .get_server_info()
        .await
        .expect("Valid bearer token must authenticate successfully");
    assert_eq!(info.installation, "test-installation");
}

#[test]
fn test_wire_serialization_correlation_only() {
    let ctx = SessionContext {
        session_id: "corr-session-99".to_string(),
    };

    // Serialize to JSON: must only have session_id
    let json_val = serde_json::to_value(&ctx).expect("serialize");
    let map = json_val.as_object().expect("object");
    assert_eq!(map.len(), 1);
    assert_eq!(
        map.get("session_id").and_then(|v| v.as_str()),
        Some("corr-session-99")
    );

    // Incoming caller JSON attempting to assert authority:
    let hostile_json = r#"{
        "session_id": "corr-session-99",
        "actions": ["*"],
        "grant_id": "admin-grant",
        "constraints": {"max_cpu": 9999},
        "exp": 9999999999
    }"#;
    let parsed: SessionContext = serde_json::from_str(hostile_json).expect("parse");
    assert_eq!(parsed.session_id, "corr-session-99");

    // Redacted bearer token representation
    let token = BearerToken::new("super-secret-capability-token-xyz");
    let debug_rep = format!("{:?}", token);
    let display_rep = format!("{}", token);
    assert_eq!(debug_rep, "BearerToken([REDACTED])");
    assert_eq!(display_rep, "[REDACTED]");
    assert!(!debug_rep.contains("super-secret"));
    assert!(!display_rep.contains("super-secret"));
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: drop the `forge-flowd-proto-http` absence
// assert in this test once the crate is deleted; keep the gRPC presence check.
#[test]
fn test_dependency_packaging_single_production_carrier() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root_dir = manifest_dir.parent().unwrap().parent().unwrap();

    let output = std::process::Command::new("cargo")
        .args(["tree", "-p", "forge-flowd-client"])
        .current_dir(root_dir)
        .output()
        .expect("run cargo tree");

    assert!(output.status.success(), "cargo tree failed");
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Must include gRPC production carrier
    assert!(
        stdout.contains("forge-flowd-proto-grpc"),
        "forge-flowd-client must depend on forge-flowd-proto-grpc"
    );

    // Must NOT include HTTP/JSON prototype carrier
    assert!(
        !stdout.contains("forge-flowd-proto-http"),
        "forge-flowd-client must NOT depend on forge-flowd-proto-http"
    );
}

#[test]
fn test_build_tls_config_server_auth() {
    let ca_pem = std::fs::read(fixtures_dir().join("ca.crt")).expect("read ca.crt");
    let config = build_tls_config(&ca_pem).expect("build tls config");
    assert!(!config.client_auth_cert_resolver.has_certs());
}
