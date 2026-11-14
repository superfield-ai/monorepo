//! The client against melt-http's own server on loopback sockets: plain HTTP, TLS with one
//! given authority, trace context and request id propagation, bearer tokens, and deadlines.

mod common;

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::body::Frame;
use melt_auth::authenticator::{Authenticator, RevocationStore};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_http::{
    bearer_auth, request, stream, text, BoxError, Bytes, Client, ClientError, Method, Router,
    Server, Span, StatusCode, TlsConfig,
};

use common::{make_certs, start};

/// The one bearer check needs an Authenticator. These tests are not about revocation, so it has no database
/// (`RevocationStore::without_database`); `session_cookie.rs` drives revocation against Postgres.
fn authenticator(issuer: &Issuer) -> Arc<Authenticator> {
    Arc::new(Authenticator::new(
        Verifier::new(vec![("k1".into(), issuer.verifying_key())]),
        RevocationStore::without_database(),
    ))
}

/// A body that sends one chunk and then never ends.
struct Hang(bool);

impl hyper::body::Body for Hang {
    type Data = Bytes;
    type Error = BoxError;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.0 {
            Poll::Pending
        } else {
            self.0 = true;
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"first")))))
        }
    }
}

fn app() -> Router {
    Router::new()
        .get("/hello", |_| async { text(StatusCode::OK, "hi") })
        .post("/echo", |req| async move {
            let mut res = http::Response::new(stream(req.body));
            *res.status_mut() = StatusCode::OK;
            res
        })
        .get("/slow", |_| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            text(StatusCode::OK, "late")
        })
        .get("/hang", |_| async {
            http::Response::new(Hang(false).boxed())
        })
}

/// The client's pool keeps idle connections open, so a test server drains for a short time.
fn server(router: Router) -> Server {
    Server::new(router).drain_timeout(Duration::from_millis(100))
}

fn recorder() -> (Arc<Mutex<Vec<Span>>>, melt_http::SpanObserver) {
    let spans: Arc<Mutex<Vec<Span>>> = Arc::default();
    let sink = spans.clone();
    (
        spans,
        Arc::new(move |s: &Span| sink.lock().unwrap().push(s.clone())),
    )
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn plain_http_get_and_streamed_post() {
    let srv = start(server(app())).await;
    let client = Client::builder().build();
    let base = format!("http://{}", srv.addr);

    let r = client.get(&format!("{base}/hello"), None).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.response.version(), http::Version::HTTP_11);
    assert_eq!(r.bytes(1024).await.unwrap(), Bytes::from_static(b"hi"));

    let big = vec![0x5Au8; 4 * 1024 * 1024];
    let r = client
        .post(&format!("{base}/echo"), big.clone(), None)
        .await
        .unwrap();
    assert_eq!(r.bytes(big.len()).await.unwrap(), Bytes::from(big.clone()));

    let r = client
        .post(&format!("{base}/echo"), big, None)
        .await
        .unwrap();
    assert!(matches!(r.bytes(1024).await, Err(ClientError::TooLarge)));
    srv.stop().await;
}

#[tokio::test]
async fn a_call_made_inside_a_handler_joins_the_callers_trace() {
    let (down_spans, down_obs) = recorder();
    let down = start(server(app()).on_span(down_obs)).await;
    let down_url = format!("http://{}/hello", down.addr);

    let client = Client::builder().build();
    let inner = client.clone();
    let up_app = Router::new().get("/up", move |req| {
        let (client, url) = (inner.clone(), down_url.clone());
        async move {
            let r = client.get(&url, Some(&req.ctx)).await.unwrap();
            let mut res = text(r.status(), "relayed");
            let h = res.headers_mut();
            h.insert("x-inner-span", r.trace.span_id.parse().unwrap());
            h.insert(
                "x-inner-parent",
                r.trace.parent_span_id.clone().unwrap().parse().unwrap(),
            );
            res
        }
    });
    let (up_spans, up_obs) = recorder();
    let up = start(server(up_app).on_span(up_obs)).await;

    // The caller's own traceparent and request id are replaced by the client layer.
    let mut req = request(
        Method::GET,
        &format!("http://{}/up", up.addr),
        melt_http::empty(),
    )
    .unwrap();
    req.headers_mut().insert(
        "traceparent",
        "00-11111111111111111111111111111111-2222222222222222-01"
            .parse()
            .unwrap(),
    );
    req.headers_mut()
        .insert("x-request-id", "forged".parse().unwrap());
    let r = client.send(req, None).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let root = r.trace.clone();
    assert_eq!(root.parent_span_id, None, "no ctx starts a new trace");
    assert_ne!(root.trace_id, "11111111111111111111111111111111");
    assert_eq!(root.traceparent().len(), 55);
    let inner_span = r.header("x-inner-span").unwrap().to_string();
    let inner_parent = r.header("x-inner-parent").unwrap().to_string();

    let up_span = up_spans.lock().unwrap()[0].clone();
    assert_eq!(up_span.trace.trace_id, root.trace_id);
    assert_eq!(
        up_span.trace.parent_span_id.as_deref(),
        Some(root.span_id.as_str())
    );
    assert_eq!(up_span.request_id, r.request_id);
    assert_ne!(r.request_id, "forged");

    let down_span = down_spans.lock().unwrap()[0].clone();
    assert_eq!(
        down_span.trace.trace_id, root.trace_id,
        "one trace end to end"
    );
    assert_eq!(
        inner_parent, up_span.trace.span_id,
        "the call is a child of the handler's span"
    );
    assert_eq!(
        down_span.trace.parent_span_id.as_deref(),
        Some(inner_span.as_str())
    );
    assert_eq!(
        down_span.request_id, r.request_id,
        "the request id is carried through"
    );
    assert!(down_span.trace.sampled);
    up.stop().await;
    down.stop().await;
}

#[tokio::test]
async fn bearer_token_is_attached_and_can_be_replaced() {
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let verifier = authenticator(&issuer);
    let (spans, obs) = recorder();
    let srv = start(
        server(app())
            .layer(bearer_auth(verifier, None))
            .on_span(obs),
    )
    .await;
    let url = format!("http://{}/hello", srv.addr);

    let anon = Client::builder().build();
    assert_eq!(
        anon.get(&url, None).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let (tok, _) = issuer
        .issue(&IssueRequest::new(TokenKind::User, "alice", 600, now()))
        .unwrap();
    let authed = Client::builder().bearer(tok.clone()).build();
    assert_eq!(
        authed.get(&url, None).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        spans.lock().unwrap().last().unwrap().sub.as_deref(),
        Some("alice")
    );
    assert!(
        !format!("{authed:?}").contains(&tok),
        "Debug never shows the token"
    );

    let swapped = authed.with_bearer("abc.def.ghi");
    assert_eq!(
        swapped.get(&url, None).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    srv.stop().await;
}

#[tokio::test]
async fn tls_trusts_only_the_given_authority_and_negotiates_h2() {
    let (_dir, leaf, key, ca) = make_certs();
    let srv = start(server(app()).tls(TlsConfig::from_pem(&leaf, &key).unwrap())).await;
    let url = format!("https://127.0.0.1:{}/hello", srv.addr.port());

    let client = Client::builder().trust_pem(&ca).unwrap().build();
    let r = client.get(&url, None).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.response.version(), http::Version::HTTP_2);
    assert!(r.header("traceparent").unwrap().contains(&r.trace.trace_id));
    assert_eq!(r.bytes(1024).await.unwrap(), Bytes::from_static(b"hi"));

    let (_d2, _l2, _k2, other_ca) = make_certs();
    let stranger = Client::builder().trust_pem(&other_ca).unwrap().build();
    match stranger.get(&url, None).await {
        Err(ClientError::Transport(m)) => assert!(m.contains("certificate"), "{m}"),
        other => panic!(
            "another authority must fail the handshake: {:?}",
            other.err()
        ),
    }

    let untrusted = Client::builder().build();
    assert!(matches!(
        untrusted.get(&url, None).await,
        Err(ClientError::NoTrust)
    ));

    // Plain text to the TLS port is no fallback: it fails.
    let plain = format!("http://{}/hello", srv.addr);
    assert!(client.get(&plain, None).await.is_err());
    srv.stop().await;
}

/// Public roots are opt-in and do not trust a private authority: against a server whose leaf a test authority
/// signed, no trust is refused before connecting, the caller's PEM is accepted, and the public roots fail the
/// handshake with a certificate error, so verification stays on. No call leaves 127.0.0.1.
#[tokio::test]
async fn public_roots_are_opt_in_and_refuse_a_private_authority() {
    let (_dir, leaf, key, ca) = make_certs();
    let srv = start(server(app()).tls(TlsConfig::from_pem(&leaf, &key).unwrap())).await;
    let url = format!("https://127.0.0.1:{}/hello", srv.addr.port());

    let untrusted = Client::builder().build();
    assert!(matches!(
        untrusted.get(&url, None).await,
        Err(ClientError::NoTrust)
    ));

    let pem = Client::builder().trust_pem(&ca).unwrap().build();
    assert_eq!(pem.get(&url, None).await.unwrap().status(), StatusCode::OK);

    let public = Client::builder().trust_public_roots().unwrap().build();
    match public.get(&url, None).await {
        Err(ClientError::Transport(m)) => assert!(m.contains("certificate"), "{m}"),
        other => panic!(
            "the public roots must not trust the test authority: {:?}",
            other.map(|r| r.status())
        ),
    }
    srv.stop().await;
}

#[tokio::test]
async fn the_deadline_bounds_the_head_and_the_body() {
    let srv = start(server(app())).await;
    let client = Client::builder()
        .timeout(Duration::from_millis(300))
        .build();

    let t = Instant::now();
    let r = client.get(&format!("http://{}/slow", srv.addr), None).await;
    assert!(matches!(r, Err(ClientError::Timeout)), "{:?}", r.err());
    assert!(t.elapsed() < Duration::from_secs(2));

    let t = Instant::now();
    let r = client
        .get(&format!("http://{}/hang", srv.addr), None)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(matches!(r.bytes(1 << 20).await, Err(ClientError::Timeout)));
    assert!(t.elapsed() < Duration::from_secs(2));

    // A port with nothing listening fails fast with a transport error, not a hang.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    assert!(matches!(
        client.get(&format!("http://127.0.0.1:{port}/"), None).await,
        Err(ClientError::Transport(_))
    ));
    srv.stop().await;
}

#[test]
fn bad_trust_and_bad_urls_are_refused() {
    assert!(matches!(
        Client::builder().trust_pem(b"not pem"),
        Err(ClientError::BadTrust(_))
    ));
    assert!(matches!(
        Client::builder().trust_pem(b""),
        Err(ClientError::BadTrust(_))
    ));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = rt.block_on(async { Client::builder().build() });
    for url in ["ftp://127.0.0.1/x", "/relative", "not a url"] {
        let r = rt.block_on(client.get(url, None));
        assert!(matches!(r, Err(ClientError::BadRequest(_))), "{url}");
    }
}
