//! Stalled clients on real loopback sockets: the handshake deadline, the first request head
//! deadline, and the cap on pending connections.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use melt_http::{text, Router, Server, StatusCode, TlsConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{make_certs, start};

fn app() -> Router {
    Router::new().get("/hello", |_req| async { text(StatusCode::OK, "hi") })
}

fn connector(ca_pem: &[u8]) -> tokio_rustls::TlsConnector {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(c.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

const GET: &[u8] = b"GET /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n";

/// A real TLS client: handshake, one request, and the whole answer, within five seconds.
async fn real_tls_get(addr: std::net::SocketAddr, ca: &[u8]) -> String {
    let fut = async {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let mut s = connector(ca).connect(name, tcp).await.expect("handshake");
        s.write_all(GET).await.unwrap();
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw).await;
        String::from_utf8_lossy(&raw).into_owned()
    };
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .expect("a real client is served while stalled clients wait")
}

/// Wait up to `limit` for the server to close `s`. Returns when it closed, or `None`.
async fn closed_within(s: &mut TcpStream, limit: Duration) -> Option<Duration> {
    let t = Instant::now();
    let mut buf = [0u8; 64];
    loop {
        match tokio::time::timeout(limit.saturating_sub(t.elapsed()), s.read(&mut buf)).await {
            Err(_) => return None,
            Ok(Ok(0)) | Ok(Err(_)) => return Some(t.elapsed()),
            // A TLS server may send an alert before it closes. Keep reading until the end.
            Ok(Ok(_)) => continue,
        }
    }
}

#[tokio::test]
async fn a_client_that_never_starts_the_handshake_is_dropped_while_a_real_client_is_served() {
    let (_dir, leaf, key, ca) = make_certs();
    let srv = start(
        Server::new(app())
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .handshake_timeout(Duration::from_millis(500))
            .header_read_timeout(Duration::from_secs(30)),
    )
    .await;

    let opened = Instant::now();
    let mut stalled = TcpStream::connect(srv.addr).await.unwrap();
    let reply = real_tls_get(srv.addr, &ca).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.ends_with("hi"), "{reply}");

    let closed = closed_within(&mut stalled, Duration::from_secs(5)).await;
    assert!(closed.is_some(), "the stalled client is dropped");
    assert!(
        opened.elapsed() >= Duration::from_millis(450),
        "dropped by the deadline, not at once: {:?}",
        opened.elapsed()
    );
    srv.stop().await;
}

#[tokio::test]
async fn a_client_that_stops_mid_handshake_is_dropped() {
    let (_dir, leaf, key, _ca) = make_certs();
    let srv = start(
        Server::new(app())
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .handshake_timeout(Duration::from_millis(500)),
    )
    .await;
    // The first bytes of a TLS record header, then nothing.
    let mut stalled = TcpStream::connect(srv.addr).await.unwrap();
    stalled.write_all(&[0x16, 0x03, 0x01]).await.unwrap();
    let closed = closed_within(&mut stalled, Duration::from_secs(5)).await;
    assert!(closed.is_some(), "a half-sent hello is dropped");
    srv.stop().await;
}

#[tokio::test]
async fn a_client_that_sends_no_request_after_the_handshake_is_dropped() {
    let (_dir, leaf, key, ca) = make_certs();
    let srv = start(
        Server::new(app())
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .header_read_timeout(Duration::from_millis(500)),
    )
    .await;
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut s = connector(&ca).connect(name, tcp).await.unwrap();
    let t = Instant::now();
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    assert!(read.is_ok(), "the idle TLS connection is closed");
    assert!(
        t.elapsed() >= Duration::from_millis(450),
        "{:?}",
        t.elapsed()
    );
    assert!(buf.is_empty(), "no HTTP answer");
    srv.stop().await;
}

#[tokio::test]
async fn plain_clients_that_send_nothing_or_half_a_head_are_dropped() {
    let srv = start(Server::new(app()).header_read_timeout(Duration::from_millis(500))).await;

    let mut silent = TcpStream::connect(srv.addr).await.unwrap();
    let mut half = TcpStream::connect(srv.addr).await.unwrap();
    half.write_all(b"GET /hello HTTP/1.1\r\nHost: t\r\n")
        .await
        .unwrap();
    // A real client on the same server is answered at once.
    let mut real = TcpStream::connect(srv.addr).await.unwrap();
    real.write_all(GET).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), real.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    assert!(raw.starts_with(b"HTTP/1.1 200"));

    for (name, s) in [("silent", &mut silent), ("half", &mut half)] {
        let closed = closed_within(s, Duration::from_secs(5)).await;
        assert!(closed.is_some(), "the {name} client is dropped");
    }
    srv.stop().await;
}

#[tokio::test]
async fn a_flood_of_stalled_clients_cannot_starve_a_real_one() {
    const CAP: usize = 8;
    const FLOOD: usize = 32;
    let (_dir, leaf, key, ca) = make_certs();
    // Deadlines far beyond the test, so only the cap can free a place.
    let srv = start(
        Server::new(app())
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .handshake_timeout(Duration::from_secs(60))
            .header_read_timeout(Duration::from_secs(60))
            .max_pending_handshakes(CAP),
    )
    .await;

    let mut flood = Vec::new();
    for _ in 0..FLOOD {
        flood.push(TcpStream::connect(srv.addr).await.unwrap());
    }
    // A real client arrives last, behind the whole flood, and is still served.
    let reply = real_tls_get(srv.addr, &ca).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");

    // The real client took one place, so the oldest FLOOD - CAP + 1 stalled clients were
    // evicted. The newest CAP - 1 still wait.
    let evicted = FLOOD - CAP + 1;
    for (i, s) in flood.iter_mut().enumerate() {
        let closed = if i < evicted {
            closed_within(s, Duration::from_secs(5)).await
        } else {
            closed_within(s, Duration::from_millis(100)).await
        };
        assert_eq!(
            closed.is_some(),
            i < evicted,
            "stalled client {i} of {FLOOD}: evicted only past the cap"
        );
    }
    // Close the waiting clients, so the server drains at once.
    drop(flood);
    srv.stop().await;
}

#[test]
fn the_defaults_are_safe() {
    assert_eq!(
        melt_http::DEFAULT_HANDSHAKE_TIMEOUT,
        Duration::from_secs(10)
    );
    assert_eq!(
        melt_http::DEFAULT_HEADER_READ_TIMEOUT,
        Duration::from_secs(10)
    );
    assert_eq!(melt_http::DEFAULT_MAX_PENDING_HANDSHAKES, 256);
}
