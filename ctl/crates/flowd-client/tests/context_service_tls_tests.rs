//! `ctx-flowd-service` over the real authenticated TLS carrier: the context
//! service is added to the same server builder `flowd` uses, with the
//! server-authenticated TLS identity, and is reached by a client that trusts
//! only the legitimate CA and presents a bearer credential.

#![allow(clippy::result_large_err)]

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd::context_host::ContextHost;
use forge_flowd::context_service::ContextGrpc;
use forge_flowd_proto_grpc::pb::context_service_client::ContextServiceClient;
use forge_flowd_proto_grpc::pb::{
    ContextHandshakeRequest, PublishSourceRequest, ReadEvidenceRequest,
};
use forge_flowd_proto_grpc::{ControlPlaneBudgets, FlowdService, SessionStore};
use forge_flowd_protocol::{InstallProfile, SessionConstraints};
use std::path::PathBuf;
use std::sync::Arc;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, Server, ServerTlsConfig};
use tonic::Code;

fn fixtures() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/fixtures")
}

struct Served {
    port: u16,
    token: String,
    dir: PathBuf,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn serve(cert: &str, key: &str) -> Served {
    // The process-level provider the TLS stack needs; `flowd` chooses it in
    // `main`, and a test binary must too.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = std::env::temp_dir().join(format!(
        "flowd-context-tls-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let identity = Identity::from_pem(
        std::fs::read_to_string(fixtures().join(cert)).unwrap(),
        std::fs::read_to_string(fixtures().join(key)).unwrap(),
    );
    let sessions = SessionStore::new("test-installation");
    let (_, _, admin) = sessions.bootstrap_operator("op-root");
    let (_, _, token) = sessions
        .enroll_controller(
            admin.as_str(),
            "writer",
            ["server.info", "context.publish", "context.read"]
                .iter()
                .map(|a| a.to_string())
                .collect(),
            Some("alpha".to_string()),
            SessionConstraints::default(),
            false,
            3600,
            3600,
        )
        .unwrap();
    let host = Arc::new(
        ContextHost::open(
            &dir,
            ControlPlaneBudgets::default(),
            InstallProfile::Developer,
        )
        .unwrap(),
    );
    let flowd = FlowdService::new_with_session_store("test-installation", sessions.clone());
    let context = ContextGrpc::new(host, sessions);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(ServerTlsConfig::new().identity(identity))
            .unwrap()
            .add_service(flowd.create_server())
            .add_service(context.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = rx.await;
                },
            )
            .await;
    });
    Served {
        port,
        token: token.as_str().to_string(),
        dir,
        _shutdown: tx,
    }
}

async fn connect(port: u16) -> Result<tonic::transport::Channel, tonic::transport::Error> {
    let ca = std::fs::read(fixtures().join("ca.crt")).unwrap();
    Endpoint::from_shared(format!("https://localhost:{port}"))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(ca))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
}

fn bearer(
    token: String,
) -> impl FnMut(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
    move |mut req| {
        req.metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        Ok(req)
    }
}

#[tokio::test]
async fn the_context_service_rides_the_authenticated_tls_carrier_beside_flowd() {
    let served = serve("server.crt", "server.key").await;
    let channel = connect(served.port)
        .await
        .expect("TLS handshake with the real CA succeeds");
    let mut client = ContextServiceClient::with_interceptor(channel, bearer(served.token.clone()));
    let h = client
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec!["publish_source/1".into(), "evidence_read/1".into()],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(h.capabilities.len(), 2);
    let published = client
        .publish_source(PublishSourceRequest {
            namespace: "alpha".into(),
            source_id: "notes".into(),
            content: b"over tls".to_vec(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let read = client
        .read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:notes".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.content, b"over tls");
    assert_eq!(read.revision, published.revision);

    // Without the credential the same channel gets nothing.
    let mut anonymous = ContextServiceClient::new(connect(served.port).await.unwrap());
    let err = anonymous
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    let _ = std::fs::remove_dir_all(&served.dir);
}

#[tokio::test]
async fn a_client_that_trusts_only_the_real_ca_rejects_an_impostor_context_server() {
    let served = serve("impostor_server.crt", "impostor_server.key").await;
    // The handshake fails at TLS, so no credential is ever sent to the impostor.
    let result = connect(served.port).await;
    assert!(
        result.is_err(),
        "the impostor's certificate must not be trusted"
    );
    let _ = std::fs::remove_dir_all(&served.dir);
}
