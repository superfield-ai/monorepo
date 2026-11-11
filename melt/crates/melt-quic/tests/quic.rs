//! Loopback tests over real QUIC sockets: round trip, trace propagation, streaming, refusal.

use std::process::Command;
use std::time::Duration;

use melt_quic::{
    BlockingClient, BlockingServer, BodyStream, Client, Identity, Peer, RequestHead, Server,
    TraceContext, Trust, DEFAULT_MAX_BODY, STREAM_CHUNK,
};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

/// Resident memory is counted per process, and the harness runs these tests as threads of one process, so
/// another test's buffers count against the bounded-memory test. That test holds this gate alone while it
/// measures, and every other test shares it.
/// An async test shares it with `RESIDENT.read().await`, so no guard of a blocking lock is held across
/// an await.
static RESIDENT: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn shares_resident_memory() -> tokio::sync::RwLockReadGuard<'static, ()> {
    RESIDENT.blocking_read()
}

fn measures_resident_memory_alone() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    RESIDENT.blocking_write()
}

struct Dir(std::path::PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Pki {
    _dir: Dir,
    ca: Vec<u8>,
    cert: Vec<u8>,
    key: Vec<u8>,
}

fn openssl(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real authority and one leaf for 127.0.0.1 and localhost, usable as a server or a client.
fn pki() -> Pki {
    let p = std::env::temp_dir().join(format!("melt-quic-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    let dir = Dir(p.clone());
    openssl(
        &p,
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-quic-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    );
    openssl(
        &p,
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "leaf.key",
            "-out",
            "leaf.csr",
            "-subj",
            "/CN=localhost",
        ],
    );
    std::fs::write(
        p.join("ext.cnf"),
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    openssl(
        &p,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "leaf.pem",
            "-days",
            "2",
            "-extfile",
            "ext.cnf",
        ],
    );
    let read = |n: &str| std::fs::read(p.join(n)).unwrap();
    Pki {
        ca: read("ca.pem"),
        cert: read("leaf.pem"),
        key: read("leaf.key"),
        _dir: dir,
    }
}

impl Pki {
    fn identity(&self) -> Identity {
        Identity::from_pem(&self.cert, &self.key).unwrap()
    }
    fn trust(&self) -> Trust {
        Trust::from_ca_pem(&self.ca).unwrap()
    }
}

/// An echo server: replies with the op, the trace id it saw, and the peer fingerprint it proved.
async fn start(
    pki: &Pki,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let server = Server::bind(
        "127.0.0.1:0".parse().unwrap(),
        &pki.identity(),
        &pki.trust(),
    )
    .unwrap();
    let addr = server.local_addr();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve(
                |mut call| async move {
                    match call.head.op.as_str() {
                        "echo" => {
                            let body = call.read_body(1 << 20).await.unwrap();
                            let line = format!(
                                "{}|{}|{}|",
                                call.head.op, call.head.trace.trace_id, call.peer.fingerprint
                            );
                            let mut out = line.into_bytes();
                            out.extend_from_slice(&body);
                            let _ = call.respond(200, &out).await;
                        }
                        "stream" => {
                            // Stream the request body straight back, never holding it all.
                            let mut w_call = call;
                            let mut buf = vec![0u8; 64 * 1024];
                            let mut collected = 0usize;
                            let mut chunks = Vec::new();
                            loop {
                                let Some(n) = w_call.body().read(&mut buf).await.unwrap() else {
                                    break;
                                };
                                collected += n;
                                chunks.push(buf[..n].iter().fold(0u8, |a, b| a ^ b));
                            }
                            let msg =
                                format!("{collected}:{}", chunks.iter().fold(0u8, |a, b| a ^ b));
                            let _ = w_call.respond(201, msg.as_bytes()).await;
                        }
                        _ => {
                            let _ = call.respond(404, b"unknown op").await;
                        }
                    }
                },
                async {
                    let _ = rx.await;
                },
            )
            .await;
    });
    (addr, tx, task)
}

#[tokio::test]
async fn round_trip_carries_trace_and_proves_peer_identity() {
    let _resident = RESIDENT.read().await;
    let pki = pki();
    let (addr, stop, task) = start(&pki).await;
    let client = Client::new(&pki.identity(), &pki.trust()).unwrap();
    let conn = client.connect(addr, "localhost").await.unwrap();
    let trace = TraceContext::new_root();
    let reply = conn.call("echo", &trace, b"payload").await.unwrap();
    assert_eq!(reply.status, 200);
    let text = String::from_utf8(reply.body).unwrap();
    let parts: Vec<&str> = text.splitn(4, '|').collect();
    assert_eq!(parts[0], "echo");
    assert_eq!(parts[1], trace.trace_id, "the trace id crosses the stream");
    assert_eq!(
        parts[2].len(),
        64,
        "a sha256 fingerprint of the client certificate"
    );
    assert_eq!(parts[3], "payload");

    // Many calls share one connection.
    for i in 0..5 {
        let r = conn
            .call("echo", &trace, format!("n{i}").as_bytes())
            .await
            .unwrap();
        assert!(String::from_utf8(r.body)
            .unwrap()
            .ends_with(&format!("n{i}")));
    }
    assert_eq!(conn.call("nope", &trace, b"").await.unwrap().status, 404);
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn large_request_bodies_stream() {
    let _resident = RESIDENT.read().await;
    let pki = pki();
    let (addr, stop, task) = start(&pki).await;
    let client = Client::new(&pki.identity(), &pki.trust()).unwrap();
    let conn = client.connect(addr, "localhost").await.unwrap();
    let mut call = conn
        .start("stream", &TraceContext::new_root())
        .await
        .unwrap();
    let total = 16 * 1024 * 1024usize;
    let block = vec![0x5Au8; 64 * 1024];
    for _ in 0..(total / block.len()) {
        call.request().write_all(&block).await.unwrap();
    }
    call.finish_request().unwrap();
    assert_eq!(call.status().await.unwrap(), 201);
    let mut body = String::new();
    call.response().read_to_string(&mut body).await.unwrap();
    assert!(body.starts_with(&format!("{total}:")), "{body}");
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn a_peer_with_a_certificate_from_another_authority_is_refused() {
    let _resident = RESIDENT.read().await;
    let server_pki = pki();
    let stranger = pki();
    let (addr, stop, task) = start(&server_pki).await;
    // The stranger trusts the server's authority, so only the server can refuse it.
    let client = Client::new(&stranger.identity(), &server_pki.trust()).unwrap();
    let outcome = async {
        let conn = client.connect(addr, "localhost").await?;
        conn.call("echo", &TraceContext::new_root(), b"let me in")
            .await
    };
    let result = tokio::time::timeout(Duration::from_secs(10), outcome)
        .await
        .expect("refused promptly");
    assert!(
        result.is_err(),
        "an unauthenticated peer must not get a reply"
    );
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

// SCOUT(melt-quic-bounded-handshake-and-preauth-buffer) TEST: add `a_stalled_handshake_delays_no_other_connection`:
// hold one QUIC handshake open (Initial with a ClientHello, never finished) and show a second client connects and gets
// a reply within the deadline. Defeat run: restore the inline handshake await and this test times out.
// SCOUT(melt-quic-bounded-handshake-and-preauth-buffer) TEST: add
// `an_unenrolled_fingerprint_with_a_valid_chain_is_refused_before_its_body_is_read`: a peer signed by the trusted
// authority but outside the `admit` set is closed before any byte of its call body is buffered.
#[tokio::test]
async fn a_server_with_an_untrusted_certificate_is_refused_by_the_client() {
    let _resident = RESIDENT.read().await;
    let server_pki = pki();
    let other = pki();
    let (addr, stop, task) = start(&server_pki).await;
    // This client trusts a different authority, so the server's certificate does not verify.
    let client = Client::new(&server_pki.identity(), &other.trust()).unwrap();
    assert!(client.connect(addr, "localhost").await.is_err());
    // A name that is not on the certificate fails too.
    let good = Client::new(&server_pki.identity(), &server_pki.trust()).unwrap();
    assert!(good.connect(addr, "wrong.example").await.is_err());
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[test]
fn bad_pem_is_a_config_error() {
    let _resident = shares_resident_memory();
    assert!(Identity::from_pem(b"", b"").is_err());
    assert!(Trust::from_ca_pem(b"nothing here").is_err());
}

#[test]
fn blocking_client_and_server_verify_fingerprint_and_reconnect_after_peer_close() {
    let _resident = shares_resident_memory();
    let pki = pki();
    let id = pki.identity();
    let expected_fp = id.fingerprint();
    assert_eq!(expected_fp.len(), 64);

    let mut server = BlockingServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        &id,
        &pki.trust(),
        |peer, head, body| {
            let mut out = format!("{}|{}|", head.op, peer.fingerprint).into_bytes();
            out.extend_from_slice(&body);
            (200, out)
        },
    )
    .unwrap();

    let client = BlockingClient::new(server.local_addr(), "localhost", &id, &pki.trust()).unwrap();
    let trace = TraceContext::new_root();

    let first = client.call("ping", &trace, b"one").unwrap();
    assert_eq!(first.status, 200);
    assert!(first.reconnected, "first call opens the connection");
    assert_eq!(
        String::from_utf8(first.body).unwrap(),
        format!("ping|{expected_fp}|one")
    );

    let second = client.call("ping", &trace, b"two").unwrap();
    assert_eq!(second.status, 200);
    assert!(!second.reconnected, "second call reuses the connection");

    // Server closes the peer's connection; client detects it and reconnects.
    assert!(server.close_peer_connections(&expected_fp) >= 1);
    std::thread::sleep(Duration::from_millis(50));
    let recovered = client.call_retrying("ping", &trace, b"three").unwrap();
    assert_eq!(recovered.status, 200);
    assert!(recovered.reconnected, "call after peer reset reconnected");
    server.shutdown();
}

/// A body of `len` bytes made on the fly, so the test never holds it whole.
struct Pattern {
    len: u64,
    pos: u64,
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = (self.len - self.pos).min(buf.len() as u64) as usize;
        for (i, b) in buf[..n].iter_mut().enumerate() {
            let at = self.pos + i as u64;
            *b = (at.wrapping_mul(2_654_435_761) >> 13) as u8;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

fn resident_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Samples resident memory until stopped and keeps the highest value.
struct RssPeak {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RssPeak {
    fn start() -> RssPeak {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(resident_kib()));
        let (s, p) = (Arc::clone(&stop), Arc::clone(&peak));
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                p.fetch_max(resident_kib(), Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        RssPeak {
            stop,
            peak,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.peak.load(Ordering::SeqCst)
    }
}

#[test]
fn streamed_body_over_default_cap_reaches_handler_in_bounded_memory() {
    let _resident = measures_resident_memory_alone();
    const LEN: u64 = 24 * 1024 * 1024;
    assert!(LEN as usize > DEFAULT_MAX_BODY);
    let pki = pki();
    let id = pki.identity();
    let largest = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicU64::new(0));
    let chunks = Arc::new(AtomicU64::new(0));
    let (l, t, c) = (
        Arc::clone(&largest),
        Arc::clone(&total),
        Arc::clone(&chunks),
    );
    let mut server = BlockingServer::bind_streaming(
        "127.0.0.1:0".parse().unwrap(),
        &id,
        &pki.trust(),
        |_: Peer, _: RequestHead, _: Vec<u8>| (500, b"buffered path".to_vec()),
        |op: &str| op == "blob.put",
        move |_: Peer, head: RequestHead, body: &mut BodyStream| {
            assert_eq!(head.op, "blob.put");
            // A buffer larger than the chunk size: the stream still never hands over more than one chunk.
            let mut buf = vec![0u8; STREAM_CHUNK * 4];
            let mut check = Pattern { len: LEN, pos: 0 };
            let mut expect = vec![0u8; STREAM_CHUNK * 4];
            loop {
                let n = match body.read_chunk(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => return (499, Vec::new()),
                };
                l.fetch_max(n, Ordering::SeqCst);
                c.fetch_add(1, Ordering::SeqCst);
                t.fetch_add(n as u64, Ordering::SeqCst);
                check.read_exact(&mut expect[..n]).unwrap();
                if buf[..n] != expect[..n] {
                    return (422, b"corrupt".to_vec());
                }
            }
            (200, t.load(Ordering::SeqCst).to_string().into_bytes())
        },
    )
    .unwrap();
    let client = BlockingClient::new(server.local_addr(), "localhost", &id, &pki.trust()).unwrap();

    let before = resident_kib();
    let sampler = RssPeak::start();
    let reply = client
        .call_streaming(
            "blob.put",
            &TraceContext::new_root(),
            b"",
            &mut Pattern { len: LEN, pos: 0 },
        )
        .unwrap();
    let peak = sampler.finish();

    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(String::from_utf8(reply.body).unwrap(), LEN.to_string());
    assert_eq!(total.load(Ordering::SeqCst), LEN);
    let largest = largest.load(Ordering::SeqCst);
    assert!(
        largest <= STREAM_CHUNK,
        "the handler saw a {largest} byte piece, over the {STREAM_CHUNK} byte chunk"
    );
    assert!(chunks.load(Ordering::SeqCst) >= LEN / STREAM_CHUNK as u64);
    let growth_kib = peak.saturating_sub(before);
    assert!(
        growth_kib < 8 * 1024,
        "resident memory grew {growth_kib} KiB while streaming 24 MiB"
    );

    // The buffered path is unchanged next to the streamed one: an ordinary call over the cap is still refused.
    let oversized = vec![7u8; DEFAULT_MAX_BODY + 1];
    let refused = client.call("ordinary.put", &TraceContext::new_root(), &oversized);
    assert!(
        refused.is_err() || refused.as_ref().unwrap().status != 500,
        "an ordinary call over the cap never reaches the handler"
    );
    let ok = client
        .call_retrying("ordinary.put", &TraceContext::new_root(), b"small")
        .unwrap();
    assert_eq!(
        ok.status, 500,
        "a small ordinary call takes the buffered path"
    );
    server.shutdown();
}

#[test]
fn a_streamed_call_the_server_refuses_early_still_gets_its_reply() {
    let _resident = shares_resident_memory();
    let pki = pki();
    let id = pki.identity();
    let read = Arc::new(AtomicU64::new(0));
    let r = Arc::clone(&read);
    let mut server = BlockingServer::bind_streaming(
        "127.0.0.1:0".parse().unwrap(),
        &id,
        &pki.trust(),
        |_: Peer, _: RequestHead, _: Vec<u8>| (500, Vec::new()),
        |op: &str| op == "blob.put",
        move |_: Peer, _: RequestHead, body: &mut BodyStream| {
            let mut head = [0u8; 4];
            body.read_exact(&mut head).unwrap();
            r.store(4, Ordering::SeqCst);
            (413, b"too large".to_vec())
        },
    )
    .unwrap();
    let client = BlockingClient::new(server.local_addr(), "localhost", &id, &pki.trust()).unwrap();
    let reply = client
        .call_streaming(
            "blob.put",
            &TraceContext::new_root(),
            b"HEAD",
            &mut Pattern {
                len: 32 * 1024 * 1024,
                pos: 0,
            },
        )
        .unwrap();
    assert_eq!(reply.status, 413);
    assert_eq!(reply.body, b"too large");
    assert_eq!(read.load(Ordering::SeqCst), 4);
    // The connection is still usable after the refused stream.
    let next = client
        .call("ordinary.put", &TraceContext::new_root(), b"x")
        .unwrap();
    assert_eq!(next.status, 500);
    server.shutdown();
}
