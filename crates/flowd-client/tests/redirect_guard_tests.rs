//! `trust-rotation-wiring`: the client response path refuses a redirect on a
//! credentialed request and sends no second request. The server is local,
//! plaintext HTTP/2 on port 0, and counts what it sees.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd_client::{ClientError, FlowdClient, GrpcFlowdClient};
use forge_flowd_protocol::BearerToken;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use tonic::codegen::{http, Service};

#[derive(Clone)]
struct Redirecting {
    status: u16,
    seen: Arc<AtomicUsize>,
}

impl tonic::server::NamedService for Redirecting {
    const NAME: &'static str = "flowd.v2.Flowd";
}

impl Service<http::Request<tonic::body::BoxBody>> for Redirecting {
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: http::Request<tonic::body::BoxBody>) -> Self::Future {
        self.seen.fetch_add(1, Ordering::SeqCst);
        let resp = http::Response::builder()
            .status(self.status)
            .header("location", "http://elsewhere.invalid/rpc")
            .body(tonic::body::empty_body())
            .unwrap();
        std::future::ready(Ok(resp))
    }
}

async fn serve(status: u16) -> (u16, Arc<AtomicUsize>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let svc = Redirecting {
        status,
        seen: Arc::clone(&seen),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(svc)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    (port, seen)
}

fn client(port: u16, token: Option<&str>) -> GrpcFlowdClient {
    let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect_lazy();
    GrpcFlowdClient::new(channel, token.map(BearerToken::new))
}

#[tokio::test]
async fn every_redirect_status_on_a_credentialed_call_is_refused_after_one_request() {
    for status in [301u16, 302, 303, 307, 308] {
        let (port, seen) = serve(status).await;
        let err = client(port, Some("test-token-not-secret"))
            .get_server_info()
            .await
            .expect_err("a redirect must fail the call");
        match &err {
            ClientError::RedirectRefused(text) => {
                assert!(
                    text.contains(&format!("refusing HTTP {status} redirect")),
                    "{text}"
                );
                assert!(text.contains("http://elsewhere.invalid/rpc"), "{text}");
                assert!(!text.contains("test-token-not-secret"));
            }
            other => panic!("status {status}: expected RedirectRefused, got {other:?}"),
        }
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "no second request for {status}"
        );
    }
}

#[tokio::test]
async fn a_credential_free_call_is_not_refused_by_the_layer() {
    let (port, seen) = serve(307).await;
    let err = client(port, None)
        .get_server_info()
        .await
        .expect_err("a 307 is still not a valid gRPC reply");
    assert!(
        !matches!(err, ClientError::RedirectRefused(_)),
        "the layer must not refuse a credential-free request: {err:?}"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}
