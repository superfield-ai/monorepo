//! The send timeout on real loopback sockets: a client that stops taking a response is cut off and
//! the slot its body holds is freed, while a slow client and a slow body are left alone.

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Empty};
use hyper::body::{Body as HttpBody, Frame, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use melt_http::{
    BoxError, Bytes, Router, Server, StatusCode, TlsConfig, DEFAULT_H2_SEND_TIMEOUT,
    DEFAULT_SEND_TIMEOUT,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;

use common::{make_certs, start, Running};

const TIMEOUT: Duration = Duration::from_millis(700);
/// The longest a cut may take here: filling the kernel's buffers, then at most two timeouts, with
/// room for a loaded host.
const CUT_WITHIN: Duration = Duration::from_secs(8);
const MIB: usize = 1024 * 1024;

/// A download: `frames` copies of `frame`, holding one slot until the body is dropped.
#[derive(Clone)]
struct File {
    frame: Bytes,
    frames: usize,
    /// How long the producer takes before each frame.
    pause: Duration,
}

impl File {
    fn of(frame: usize, frames: usize) -> File {
        File {
            frame: Bytes::from(vec![b'x'; frame]),
            frames,
            pause: Duration::ZERO,
        }
    }
    fn len(&self) -> usize {
        self.frame.len() * self.frames
    }
}

struct Download {
    file: File,
    wait: Option<Pin<Box<Sleep>>>,
    _slot: OwnedSemaphorePermit,
}

impl HttpBody for Download {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.file.frames == 0 {
            return Poll::Ready(None);
        }
        if !self.file.pause.is_zero() {
            let pause = self.file.pause;
            let wait = self
                .wait
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(pause)));
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.wait = None;
        }
        self.file.frames -= 1;
        Poll::Ready(Some(Ok(Frame::data(self.file.frame.clone()))))
    }

    fn is_end_stream(&self) -> bool {
        self.file.frames == 0
    }
}

/// A server with one download slot at `/file`. A second download while it is held gets 503.
fn one_slot(file: File) -> (Router, Arc<Semaphore>) {
    let slots = Arc::new(Semaphore::new(1));
    let held = slots.clone();
    let router = Router::new().get("/file", move |_req| {
        let (slots, file) = (held.clone(), file.clone());
        async move {
            let Ok(slot) = slots.try_acquire_owned() else {
                let mut busy = http::Response::new(melt_http::empty());
                *busy.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                return busy;
            };
            let body = Download {
                file,
                wait: None,
                _slot: slot,
            };
            http::Response::new(body.boxed())
        }
    });
    (router, slots)
}

/// How long until the slot is free again, or `None` if it stays held for `limit`.
async fn freed_within(slots: &Semaphore, limit: Duration) -> Option<Duration> {
    let t = Instant::now();
    let free = tokio::time::timeout(limit, slots.acquire()).await;
    free.ok().map(|slot| {
        drop(slot.unwrap());
        t.elapsed()
    })
}

fn assert_cut(freed: Option<Duration>) {
    let took = freed.expect("the stalled send is cut off and its slot is freed");
    assert!(
        took >= TIMEOUT - Duration::from_millis(50),
        "cut before the send timeout: {took:?}"
    );
}

const GET: &[u8] = b"GET /file HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n";

/// Send the request and read only the first bytes of the answer.
async fn ask<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) {
    s.write_all(GET).await.unwrap();
    let mut first = [0u8; 12];
    s.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");
}

/// Read to the end, however it ends. Returns the bytes that arrived.
async fn drain<S: AsyncRead + Unpin>(s: &mut S) -> usize {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0;
    let all = async {
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                break;
            }
            total += n;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), all)
        .await
        .expect("the connection ends");
    total
}

async fn tls(
    addr: SocketAddr,
    ca: &[u8],
    alpn: &[u8],
) -> tokio_rustls::client::TlsStream<TcpStream> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(ca) {
        roots.add(c.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(name, tcp)
        .await
        .expect("handshake")
}

type H2 = hyper::client::conn::http2::SendRequest<Empty<Bytes>>;

async fn h2_over<S>(io: S) -> H2
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(io))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    send
}

async fn h2_get(send: &mut H2) -> http::Response<Incoming> {
    send.ready().await.unwrap();
    let req = http::Request::get("http://t/file")
        .body(Empty::new())
        .unwrap();
    send.send_request(req).await.unwrap()
}

/// Read a whole HTTP/2 body, waiting `pause` after each frame.
async fn read_h2(mut body: Incoming, pause: Duration) -> Result<usize, hyper::Error> {
    let mut total = 0;
    while let Some(frame) = body.frame().await {
        if let Some(data) = frame?.data_ref() {
            total += data.len();
        }
        tokio::time::sleep(pause).await;
    }
    Ok(total)
}

async fn serve(file: File, timeout: Duration) -> (Running, Arc<Semaphore>) {
    let (router, slots) = one_slot(file);
    let srv = start(
        Server::new(router)
            .send_timeout(timeout)
            .h2_send_timeout(timeout),
    )
    .await;
    (srv, slots)
}

#[test]
fn the_default_send_timeouts() {
    assert_eq!(DEFAULT_SEND_TIMEOUT, Duration::from_secs(30));
    assert_eq!(DEFAULT_H2_SEND_TIMEOUT, Duration::from_secs(180));
}

#[tokio::test]
async fn a_client_that_stops_reading_is_cut_off_and_its_slot_is_freed() {
    let file = File::of(64 * 1024, 4096);
    let (srv, slots) = serve(file.clone(), TIMEOUT).await;

    let mut stalled = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut stalled).await;
    // The one slot is held, so a second download is refused.
    let mut second = TcpStream::connect(srv.addr).await.unwrap();
    second.write_all(GET).await.unwrap();
    let mut status = [0u8; 12];
    second.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 503");

    assert_cut(freed_within(&slots, CUT_WITHIN).await);
    // The slot serves the next caller.
    let mut next = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut next).await;
    assert!(drain(&mut next).await > file.len());
    // The stalled connection is closed, short of the whole file.
    assert!(drain(&mut stalled).await < file.len());
    srv.stop().await;
}

#[tokio::test]
async fn a_tls_client_that_stops_reading_is_cut_off() {
    let (_dir, leaf, key, ca) = make_certs();
    let file = File::of(64 * 1024, 4096);
    let (router, slots) = one_slot(file.clone());
    let srv = start(
        Server::new(router)
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .send_timeout(TIMEOUT),
    )
    .await;
    let mut stalled = tls(srv.addr, &ca, b"http/1.1").await;
    ask(&mut stalled).await;
    assert_cut(freed_within(&slots, CUT_WITHIN).await);
    assert!(drain(&mut stalled).await < file.len());
    srv.stop().await;
}

/// The client reads the connection, but never takes the stream's body.
#[tokio::test]
async fn an_h2_client_that_stops_reading_a_stream_is_cut_off_and_the_connection_serves_on() {
    // One frame far past the flow-control window, as a handler that holds the file would send it.
    for file in [File::of(64 * 1024, 1024), File::of(8 * MIB, 1)] {
        let (srv, slots) = serve(file.clone(), TIMEOUT).await;
        let mut send = h2_over(TcpStream::connect(srv.addr).await.unwrap()).await;
        let stalled = h2_get(&mut send).await;
        assert_eq!(stalled.status(), StatusCode::OK);
        assert_cut(freed_within(&slots, CUT_WITHIN).await);
        // The same connection takes the slot again, so only the stalled stream ended.
        let next = h2_get(&mut send).await;
        assert_eq!(next.status(), StatusCode::OK);
        // The stalled stream still holds its part of the connection window until it is read.
        let cut = read_h2(stalled.into_body(), Duration::ZERO).await;
        assert!(cut.is_err(), "the stalled stream is reset: {cut:?}");
        let got = read_h2(next.into_body(), Duration::ZERO).await.unwrap();
        assert_eq!(got, file.len());
        srv.stop().await;
    }
}

#[tokio::test]
async fn an_h2_client_over_tls_that_stops_reading_a_stream_is_cut_off() {
    let (_dir, leaf, key, ca) = make_certs();
    let (router, slots) = one_slot(File::of(64 * 1024, 1024));
    let srv = start(
        Server::new(router)
            .tls(TlsConfig::from_pem(&leaf, &key).unwrap())
            .h2_send_timeout(TIMEOUT),
    )
    .await;
    let mut send = h2_over(tls(srv.addr, &ca, b"h2").await).await;
    let stalled = h2_get(&mut send).await;
    assert_cut(freed_within(&slots, CUT_WITHIN).await);
    assert!(read_h2(stalled.into_body(), Duration::ZERO).await.is_err());
    srv.stop().await;
}

/// One HTTP/2 frame: its length, type, flags and stream, then the payload.
fn h2_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_be_bytes()[1..].to_vec();
    out.extend([kind, flags]);
    out.extend(stream.to_be_bytes());
    out.extend(payload);
    out
}

/// The client opens huge windows, asks for the file, and then reads nothing more from its socket.
/// The bytes are written by hand, because a client library reads its socket on its own.
#[tokio::test]
async fn an_h2_client_that_stops_reading_the_socket_is_cut_off() {
    let file = File::of(64 * 1024, 4096);
    let (srv, slots) = serve(file.clone(), TIMEOUT).await;
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    let max: u32 = (1 << 31) - 1;
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    // SETTINGS_INITIAL_WINDOW_SIZE, then a WINDOW_UPDATE for the connection.
    let mut window = 4u16.to_be_bytes().to_vec();
    window.extend(max.to_be_bytes());
    hello.extend(h2_frame(4, 0, 0, &window));
    hello.extend(h2_frame(8, 0, 0, &(max - 65_535).to_be_bytes()));
    // HEADERS, ending the stream: GET, http, /file, from HPACK's static table.
    hello.extend(h2_frame(1, 5, 1, b"\x82\x86\x04\x05/file\x01\x01t"));
    tcp.write_all(&hello).await.unwrap();
    let mut first = [0u8; 9];
    tcp.read_exact(&mut first).await.unwrap();

    assert_cut(freed_within(&slots, CUT_WITHIN).await);
    // Only what was already on its way arrives: read until the connection ends or falls quiet.
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0;
    while let Ok(Ok(n @ 1..)) = tokio::time::timeout(TIMEOUT * 3, tcp.read(&mut buf)).await {
        total += n;
    }
    assert!(total < file.len(), "{total}");
    srv.stop().await;
}

/// A client reading 16 KiB every 20 ms drains far less of the send buffer in one timeout than the
/// runtime needs before it calls the socket writable.
#[tokio::test]
async fn a_slow_client_that_keeps_reading_is_not_cut_off() {
    let file = File::of(64 * 1024, 256);
    let (srv, slots) = serve(file.clone(), Duration::from_millis(500)).await;
    let mut slow = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut slow).await;
    let mut buf = vec![0u8; 16 * 1024];
    let mut total = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        let n = slow.read(&mut buf).await.expect("not cut off");
        assert!(n > 0, "cut off after {:?} and {total} bytes", t.elapsed());
        total += n;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        slots.available_permits(),
        0,
        "the download is still running"
    );
    total += drain(&mut slow).await;
    assert!(total > file.len(), "the whole file arrives: {total}");
    srv.stop().await;
}

/// Each frame is many times what the client reads in one timeout. The client's window is small, so
/// it grants room often.
#[tokio::test]
async fn a_slow_h2_client_that_keeps_reading_is_not_cut_off() {
    let file = File::of(MIB, 3);
    let (srv, _slots) = serve(file.clone(), Duration::from_millis(500)).await;
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(64 * 1024)
        .initial_connection_window_size(64 * 1024)
        .handshake::<_, Empty<Bytes>>(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn);
    let res = h2_get(&mut send).await;
    let t = Instant::now();
    let got = read_h2(res.into_body(), Duration::from_millis(20))
        .await
        .expect("not cut off");
    assert_eq!(got, file.len());
    assert!(t.elapsed() > Duration::from_secs(2), "{:?}", t.elapsed());
    srv.stop().await;
}

/// A body that waits longer than the timeout for each frame is the handler's pace, not a stall.
#[tokio::test]
async fn a_body_that_is_slow_to_produce_a_frame_is_not_cut_off() {
    let mut file = File::of(1024, 3);
    file.pause = TIMEOUT * 2;
    let (srv, _slots) = serve(file.clone(), TIMEOUT).await;

    let mut h1 = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut h1).await;
    assert!(drain(&mut h1).await > file.len());

    let mut send = h2_over(TcpStream::connect(srv.addr).await.unwrap()).await;
    let res = h2_get(&mut send).await;
    let got = read_h2(res.into_body(), Duration::ZERO).await.unwrap();
    assert_eq!(got, file.len());
    srv.stop().await;
}

#[tokio::test]
async fn a_zero_send_timeout_leaves_a_stalled_client_alone() {
    let (srv, slots) = serve(File::of(64 * 1024, 4096), Duration::ZERO).await;
    let mut h1 = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut h1).await;
    assert!(freed_within(&slots, TIMEOUT * 4).await.is_none());
    drop(h1);
    assert!(freed_within(&slots, CUT_WITHIN).await.is_some());

    let mut send = h2_over(TcpStream::connect(srv.addr).await.unwrap()).await;
    let _stalled = h2_get(&mut send).await;
    assert!(freed_within(&slots, TIMEOUT * 4).await.is_none());
    srv.stop().await;
}

/// The longest timeouts a caller can name must not overflow a clock.
#[tokio::test]
async fn the_longest_send_timeouts_leave_a_stalled_client_alone() {
    let (srv, slots) = serve(File::of(64 * 1024, 4096), Duration::MAX).await;
    let mut h1 = TcpStream::connect(srv.addr).await.unwrap();
    ask(&mut h1).await;
    assert!(freed_within(&slots, TIMEOUT * 2).await.is_none());
    drop(h1);
    assert!(freed_within(&slots, CUT_WITHIN).await.is_some());

    let mut send = h2_over(TcpStream::connect(srv.addr).await.unwrap()).await;
    let _stalled = h2_get(&mut send).await;
    assert!(freed_within(&slots, TIMEOUT * 2).await.is_none());
    srv.stop().await;
}
