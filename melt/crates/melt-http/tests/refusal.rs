//! A handler that refuses a request without reading its body must still get its answer to the
//! client. The server lingers on the connection after the response, so the client is not reset.

mod common;

use std::time::{Duration, Instant};

use melt_http::{text, Router, Server, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::start;

const BODY: usize = 16 * 1024 * 1024;

fn app() -> Router {
    Router::new()
        .post("/upload", |req| async move {
            let len: usize = req
                .header("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if len > 1024 * 1024 {
                return text(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
            }
            text(StatusCode::OK, "stored")
        })
        .get("/hello", |_req| async { text(StatusCode::OK, "hi") })
}

fn head(len: usize) -> String {
    format!(
        "POST /upload HTTP/1.1\r\nHost: t\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
}

/// Send `len` body bytes in `chunk`-sized writes, pausing briefly every few chunks. Returns the
/// reply, or the write error the client saw.
async fn send(addr: std::net::SocketAddr, len: usize) -> Result<String, std::io::Error> {
    let mut s = TcpStream::connect(addr).await?;
    s.write_all(head(len).as_bytes()).await?;
    let chunk = vec![b'x'; 256 * 1024];
    let mut sent = 0;
    let mut n = 0;
    while sent < len {
        let take = chunk.len().min(len - sent);
        s.write_all(&chunk[..take]).await?;
        sent += take;
        n += 1;
        if n % 8 == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_16_mib_body_gets_the_typed_413_100_times_with_no_broken_pipe() {
    let srv = start(Server::new(app())).await;
    let started = Instant::now();
    let mut failures = Vec::new();
    for _ in 0..5 {
        let tasks: Vec<_> = (0..20)
            .map(|_| tokio::spawn(send(srv.addr, BODY)))
            .collect();
        for t in tasks {
            match t.await.unwrap() {
                Ok(r) if r.starts_with("HTTP/1.1 413") && r.ends_with("body too large") => {}
                Ok(r) => failures.push(format!("wrong reply: {r:?}")),
                Err(e) => failures.push(format!("io error: {e}")),
            }
        }
    }
    eprintln!("100 sends took {:?}", started.elapsed());
    assert!(
        failures.is_empty(),
        "{} failed: {:?}",
        failures.len(),
        &failures[..failures.len().min(3)]
    );
    srv.stop().await;
}

#[tokio::test]
async fn a_client_that_never_stops_sending_is_cut_off_at_the_byte_bound() {
    let srv = start(Server::new(app()).linger(1024 * 1024, Duration::from_secs(30))).await;
    let mut s = TcpStream::connect(srv.addr).await.unwrap();
    s.write_all(head(1 << 40).as_bytes()).await.unwrap();
    let chunk = vec![b'x'; 64 * 1024];
    let t = Instant::now();
    let mut sent: u64 = 0;
    let cut = loop {
        match tokio::time::timeout(Duration::from_secs(10), s.write_all(&chunk)).await {
            Ok(Ok(())) => sent += chunk.len() as u64,
            Ok(Err(_)) => break true,
            Err(_) => break false,
        }
        assert!(sent < 512 * 1024 * 1024, "never cut off");
    };
    assert!(
        cut,
        "the server held the connection open past the byte bound"
    );
    assert!(t.elapsed() < Duration::from_secs(10));
    srv.stop().await;
}

#[tokio::test]
async fn a_client_that_trickles_forever_is_cut_off_at_the_deadline() {
    let srv = start(Server::new(app()).linger(u64::MAX, Duration::from_millis(500))).await;
    let mut s = TcpStream::connect(srv.addr).await.unwrap();
    s.write_all(head(1 << 40).as_bytes()).await.unwrap();
    let t = Instant::now();
    let cut = loop {
        if s.write_all(b"x").await.is_err() {
            break true;
        }
        if t.elapsed() > Duration::from_secs(10) {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(cut, "the server held the connection past the deadline");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    srv.stop().await;
}

#[tokio::test]
async fn normal_requests_are_unaffected() {
    let srv = start(Server::new(app())).await;
    let t = Instant::now();
    let r = send(srv.addr, 100).await.unwrap();
    assert!(
        r.starts_with("HTTP/1.1 200") && r.ends_with("stored"),
        "{r:?}"
    );
    let mut s = TcpStream::connect(srv.addr).await.unwrap();
    s.write_all(b"GET /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 200") && raw.ends_with("hi"));
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "close was delayed: {:?}",
        t.elapsed()
    );
    srv.stop().await;
}

/// Upload 1 MiB over the limit, then half-close the write side, and read the answer. Without
/// `half_close`, hyper takes the client's EOF for a closed connection and drops the handler
/// before it answers.
async fn upload_then_half_close(addr: std::net::SocketAddr) -> Result<String, std::io::Error> {
    let len = 2 * 1024 * 1024;
    let mut s = TcpStream::connect(addr).await?;
    s.write_all(head(len).as_bytes()).await?;
    s.write_all(&vec![b'x'; len]).await?;
    s.shutdown().await?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_half_closes_after_its_upload_still_gets_the_typed_413() {
    // A slow handler makes the race certain: the EOF arrives while the handler still runs.
    let app = Router::new().post("/upload", |req| async move {
        // Read the whole upload, as a bounded body reader does, then take time to answer.
        let _ = http_body_util::BodyExt::collect(req.body).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        text(StatusCode::PAYLOAD_TOO_LARGE, "body too large")
    });
    let srv = start(Server::new(app)).await;
    for i in 0..60 {
        let r = upload_then_half_close(srv.addr).await;
        match r {
            Ok(r) if r.starts_with("HTTP/1.1 413") && r.ends_with("body too large") => {}
            other => panic!("iteration {i}: {other:?}"),
        }
    }
    srv.stop().await;
}
