//! Loopback tests over real QUIC sockets: round trip, trace propagation, streaming, refusal.

use std::process::Command;
use std::time::Duration;

use melt_quic::{
    read_status, BlockingClient, BlockingServer, BodyStream, Client, Identity, Peer, RequestHead,
    Routes, Server, TraceContext, Trust, DEFAULT_MAX_BODY, STREAM_CHUNK,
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

    /// Another leaf signed by the same authority: a valid chain with a different fingerprint.
    fn sibling_identity(&self, name: &str) -> Identity {
        let p = &self._dir.0;
        let (key, csr, pem) = (
            format!("{name}.key"),
            format!("{name}.csr"),
            format!("{name}.pem"),
        );
        openssl(
            p,
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                &key,
                "-out",
                &csr,
                "-subj",
                "/CN=localhost",
            ],
        );
        openssl(
            p,
            &[
                "x509",
                "-req",
                "-in",
                &csr,
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                &pem,
                "-days",
                "2",
                "-extfile",
                "ext.cnf",
            ],
        );
        Identity::from_pem(
            &std::fs::read(p.join(&pem)).unwrap(),
            &std::fs::read(p.join(&key)).unwrap(),
        )
        .unwrap()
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

/// A client certificate resolver that does not answer until released. The client's handshake stops after the
/// server's flight, so the server waits for a certificate that does not come.
#[derive(Debug)]
struct StalledCert {
    entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl rustls::client::ResolvesClientCert for StalledCert {
    fn resolve(
        &self,
        _: &[&[u8]],
        _: &[rustls::SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let _ = self.entered.lock().unwrap().send(());
        let _ = self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(60));
        None
    }
    fn has_certs(&self) -> bool {
        true
    }
}

/// Start a handshake with `addr` that never finishes until the returned sender is dropped. Returns once the server
/// has answered the ClientHello, so the server holds the stalled handshake open from then on.
fn stall_a_handshake(
    addr: std::net::SocketAddr,
    ca_pem: &[u8],
) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let mut roots = rustls::RootCertStore::empty();
    use rustls::pki_types::pem::PemObject;
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(c.unwrap()).unwrap();
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let resolver = Arc::new(StalledCert {
        entered: std::sync::Mutex::new(entered_tx),
        release: std::sync::Mutex::new(release_rx),
    });
    let thread = std::thread::spawn(move || {
        // Its own runtime: the stalled resolver blocks this thread, never the test's.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_client_cert_resolver(resolver);
            tls.alpn_protocols = vec![melt_quic::ALPN.to_vec()];
            let quic = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls)).unwrap();
            let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic)));
            let connecting = endpoint.connect(addr, "localhost").unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(60), connecting).await;
        });
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the server answered the stalled ClientHello");
    (release_tx, thread)
}

/// Defeat run: put back the inline `incoming.await` in `Server::accept` and this test times out, because the
/// server waits on the stalled handshake before it takes the second client.
#[tokio::test]
async fn a_stalled_handshake_delays_no_other_connection() {
    let _resident = RESIDENT.read().await;
    let pki = pki();
    let (addr, stop, task) = start(&pki).await;
    let ca = pki.ca.clone();
    // Off the test runtime: it also runs the server, which must answer the ClientHello meanwhile.
    let (release, stalled) = tokio::task::spawn_blocking(move || stall_a_handshake(addr, &ca))
        .await
        .unwrap();

    // The deadline for the second client is half the handshake deadline, so only concurrent handshakes meet it.
    let client = Client::new(&pki.identity(), &pki.trust()).unwrap();
    let second = async {
        let conn = client.connect(addr, "localhost").await?;
        conn.call("echo", &TraceContext::new_root(), b"next").await
    };
    let reply = tokio::time::timeout(melt_quic::HANDSHAKE_TIMEOUT / 2, second)
        .await
        .expect("a stalled handshake must not delay the second client")
        .expect("the second client gets a reply");
    assert_eq!(reply.status, 200);
    assert!(reply.body.ends_with(b"|next"));

    drop(release);
    tokio::task::spawn_blocking(move || stalled.join().unwrap())
        .await
        .unwrap();
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

/// A peer whose chain is valid but whose fingerprint the admit check does not allow is refused before the server
/// reads its body. Flow control then holds the rest of its body at the client: it can send no more than the
/// stream's receive window, far less than the body. An allowed peer on the same server is served.
#[test]
fn a_peer_with_a_valid_chain_but_not_enrolled_is_refused_before_its_body_is_read() {
    let _resident = shares_resident_memory();
    let pki = pki();
    let enrolled = pki.identity();
    let stranger = pki.sibling_identity("stranger");
    assert_ne!(enrolled.fingerprint(), stranger.fingerprint());
    let allowed = enrolled.fingerprint();
    let handled = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&handled);
    let routes = Routes::new(move |_: Peer, _: RequestHead, body: Vec<u8>| {
        seen.fetch_add(1, Ordering::SeqCst);
        (200, body.len().to_string().into_bytes())
    })
    .admit(move |peer: &Peer, _: &RequestHead| {
        if peer.fingerprint == allowed {
            Ok(())
        } else {
            Err((401, b"not enrolled".to_vec()))
        }
    });
    let mut server = BlockingServer::bind_routes(
        "127.0.0.1:0".parse().unwrap(),
        &pki.identity(),
        &pki.trust(),
        routes,
    )
    .unwrap();
    let addr = server.local_addr();

    const BODY: u64 = 64 * 1024 * 1024;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client = Client::new(&stranger, &pki.trust()).unwrap();
        let conn = client.connect(addr, "localhost").await.unwrap();
        let (mut send, mut recv) = conn
            .start("ping", &TraceContext::new_root())
            .await
            .unwrap()
            .into_streams();
        let sent = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&sent);
        let writer = tokio::spawn(async move {
            let chunk = vec![7u8; STREAM_CHUNK];
            while counted.load(Ordering::SeqCst) < BODY {
                if send.write_all(&chunk).await.is_err() {
                    return;
                }
                counted.fetch_add(chunk.len() as u64, Ordering::SeqCst);
            }
            let _ = send.finish();
        });
        let status = tokio::time::timeout(Duration::from_secs(10), read_status(&mut recv))
            .await
            .expect("the refusal arrives while the body is still unsent")
            .unwrap();
        assert_eq!(status, 401);

        let reason = recv.read_to_end(1024).await.unwrap();
        assert_eq!(reason, b"not enrolled");
        tokio::time::timeout(Duration::from_secs(15), writer)
            .await
            .expect("the server stops the refused body")
            .unwrap();
        let at_most = sent.load(Ordering::SeqCst);
        assert!(
            at_most < 4 * 1024 * 1024,
            "the refused peer sent {at_most} of {BODY} bytes: the server must not read a refused body"
        );

        let ok = Client::new(&enrolled, &pki.trust()).unwrap();
        let conn = ok.connect(addr, "localhost").await.unwrap();
        let reply = conn
            .call("ping", &TraceContext::new_root(), b"hello")
            .await
            .unwrap();
        assert_eq!((reply.status, reply.body), (200, b"5".to_vec()));
    });
    assert_eq!(
        handled.load(Ordering::SeqCst),
        1,
        "only the enrolled peer's call reached the handler"
    );
    server.shutdown();
}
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
