//! Shared by melt-http's `tests/outside_egress.rs` and melt-etl's `tests/fetch_redirect.rs` (through `#[path]`): a
//! test authority, TLS servers that stand for outside hosts and record what each saw, and fastenv's real relay with
//! one `outside` endpoint per host and its agent forked as its own process, as melt-quic's `tests/relay_datagram.rs`
//! does (crates/fastenv/docs/service-seam.md, "The outside endpoint class, as implemented").
//!
//! Each `.test` host is declared as an outside endpoint `host:<server port>`. The relay's fixture resolver routes the
//! name to the server's loopback address, and the agent listens on the endpoint's own loopback `listen_port`. A
//! client reaches a server only through that port: `.test` never resolves (RFC 6761), so nothing goes direct.
//!
//! The client in a child run reads `MELT_OUTSIDE_EGRESS` from its environment. [`run_child`] re-runs the test binary
//! for one named test with the variables given, and the child's test reads them back with [`child_var`].
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::journal::{Clock, SystemClock};
use fastenv::relay::{
    self, AgentSpec, Class, Declarations, Declared, FixedResolver, Pairs, Resolve, Setup, Target,
    RELAY_FD_BASE,
};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

// ---- the test authority --------------------------------------------------------

/// A certificate authority made for one test.
pub struct Pki {
    pub ca_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

/// A leaf certificate and its key, as PEM.
pub struct Leaf {
    pub cert: String,
    pub key: String,
}

impl Pki {
    pub fn new(cn: &str) -> Pki {
        let key = KeyPair::generate().expect("a CA key");
        let mut ca = CertificateParams::new(Vec::<String>::new()).expect("CA params");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca.distinguished_name.push(DnType::CommonName, cn);
        let cert = ca.self_signed(&key).expect("the CA");
        Pki {
            ca_pem: cert.pem(),
            issuer: Issuer::new(ca, key),
        }
    }

    /// A server leaf for one DNS name.
    pub fn leaf(&self, dns: &str) -> Leaf {
        let key = KeyPair::generate().expect("a leaf key");
        let mut p = CertificateParams::new(vec![dns.to_owned()]).expect("leaf params");
        p.distinguished_name.push(DnType::CommonName, dns);
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let cert = p.signed_by(&key, &self.issuer).expect("a leaf");
        Leaf {
            cert: cert.pem(),
            key: key.serialize_pem(),
        }
    }
}

// ---- the servers ---------------------------------------------------------------

/// One request a server read, after its TLS handshake when it has one.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The server name the client sent in its TLS hello.
    pub sni: Option<String>,
    /// The `Host` header.
    pub host: Option<String>,
    /// The request target: path and query.
    pub path: String,
    /// The `Authorization` header.
    pub auth: Option<String>,
    pub body: Vec<u8>,
}

/// What a server answers.
#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Reply {
        Reply {
            status: 200,
            headers: vec![],
            body: body.into(),
        }
    }

    pub fn json(body: &str) -> Reply {
        Reply {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn redirect(status: u16, location: &str) -> Reply {
        Reply {
            status,
            headers: vec![("location".into(), location.into())],
            body: vec![],
        }
    }
}

pub type Handler = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

/// A server on a loopback port that counts every TCP accept and records every request it read.
pub struct Server {
    pub addr: SocketAddr,
    accepts: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    /// A TLS server presenting `leaf`.
    pub fn tls(leaf: &Leaf, handler: Handler) -> Server {
        let cert = CertificateDer::from_pem_slice(leaf.cert.as_bytes()).expect("leaf cert");
        let key = PrivateKeyDer::from_pem_slice(leaf.key.as_bytes()).expect("leaf key");
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("server config");
        Server::start(Some(Arc::new(cfg)), handler)
    }

    /// A plain HTTP server.
    pub fn plain(handler: Handler) -> Server {
        Server::start(None, handler)
    }

    fn start(tls: Option<Arc<rustls::ServerConfig>>, handler: Handler) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (a, s) = (accepts.clone(), seen.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                a.fetch_add(1, Ordering::SeqCst);
                let (s, h, tls) = (s.clone(), handler.clone(), tls.clone());
                std::thread::spawn(move || serve(conn, tls, s, h));
            }
        });
        Server {
            addr,
            accepts,
            seen,
        }
    }

    /// TCP connections accepted, whether or not a handshake or a request followed.
    pub fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    /// Requests read: after a completed handshake on a TLS server.
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

fn serve(
    conn: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    seen: Arc<Mutex<Vec<Seen>>>,
    handler: Handler,
) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    match tls {
        None => {
            let mut io = conn;
            exchange(&mut io, None, &seen, &handler);
        }
        Some(cfg) => {
            let Ok(sc) = rustls::ServerConnection::new(cfg) else {
                return;
            };
            let mut io = rustls::StreamOwned::new(sc, conn);
            // The first read drives the handshake. A client that refuses the certificate ends it there, so no
            // request is recorded.
            let Some((head, body)) = read_request(&mut io) else {
                return;
            };
            let sni = io.conn.server_name().map(str::to_owned);
            respond(&mut io, sni, &head, body, &seen, &handler);
            io.conn.send_close_notify();
            let _ = io.flush();
        }
    }
}

fn exchange(
    io: &mut (impl Read + Write),
    sni: Option<String>,
    seen: &Mutex<Vec<Seen>>,
    handler: &Handler,
) {
    if let Some((head, body)) = read_request(io) {
        respond(io, sni, &head, body, seen, handler);
    }
}

fn read_request(io: &mut impl Read) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match io.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let len = header(&head, "content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    io.read_exact(&mut body).ok()?;
    Some((head, body))
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_owned())
    })
}

fn respond(
    io: &mut impl Write,
    sni: Option<String>,
    head: &str,
    body: Vec<u8>,
    seen: &Mutex<Vec<Seen>>,
    handler: &Handler,
) {
    let s = Seen {
        sni,
        host: header(head, "host"),
        path: head
            .lines()
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .unwrap_or_default()
            .to_owned(),
        auth: header(head, "authorization"),
        body,
    };
    let reply = handler(&s);
    seen.lock().unwrap().push(s);
    let mut out = format!("HTTP/1.1 {} X\r\n", reply.status);
    for (k, v) in &reply.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        reply.body.len()
    ));
    let _ = io.write_all(out.as_bytes());
    let _ = io.write_all(&reply.body);
    let _ = io.flush();
}

// ---- the relay -----------------------------------------------------------------

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn outside(host: &str, port: u16, listen: u16) -> Declared {
    Declared {
        name: format!("{host}:{port}"),
        class: Class::Outside,
        protocol: "tcp".to_owned(),
        listen_port: Some(listen),
        to: Target::Outside {
            host: host.to_owned(),
            port,
        },
        slots: 4,
        max_connections: None,
        max_buffer_bytes: 64 << 10,
        health_paths: vec![],
    }
}

/// fastenv's relay with one outside endpoint per host, its agent forked as its own process.
pub struct Relay {
    pairs: Pairs,
    agent: i32,
    /// `host:port` to the agent's loopback listen port, for each declared endpoint.
    pub listen: BTreeMap<String, u16>,
}

impl Relay {
    /// Declare `host:<addr port>` for each `(host, addr)` and route the host to `addr` in the fixture resolver.
    /// `routed_only` names are routed too, but declared nowhere: no endpoint reaches them.
    ///
    /// A listen port is a free port picked before the agent binds it, so another socket of the host may take it
    /// first. The agent then exits, and the relay is set up again with fresh ports, up to `ATTEMPTS` times.
    pub fn start(
        tag: &str,
        hosts: &[(&str, SocketAddr)],
        routed_only: &[(&str, SocketAddr)],
    ) -> Relay {
        const ATTEMPTS: usize = 5;
        for _ in 1..ATTEMPTS {
            if let Some(r) = Relay::try_start(tag, hosts, routed_only) {
                return r;
            }
        }
        Relay::try_start(tag, hosts, routed_only)
            .unwrap_or_else(|| panic!("the agent exited before it listened, {ATTEMPTS} times"))
    }

    /// One setup: `None` when the agent exited before it listened on every port.
    fn try_start(
        tag: &str,
        hosts: &[(&str, SocketAddr)],
        routed_only: &[(&str, SocketAddr)],
    ) -> Option<Relay> {
        let resolver = Arc::new(FixedResolver::new());
        let mut decls = Vec::new();
        let mut listen = BTreeMap::new();
        for (host, addr) in hosts {
            resolver.route(host, vec![*addr]);
            let l = free_tcp_port();
            decls.push(outside(host, addr.port(), l));
            listen.insert(format!("{host}:{}", addr.port()), l);
        }
        for (host, addr) in routed_only {
            resolver.route(host, vec![*addr]);
        }
        let granted = decls.iter().map(|d| d.name.clone()).collect();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut pairs = Setup {
            incarnation: format!("inc-oe-{tag}"),
            declarations: Arc::new(Declarations::load(decls).expect("the relay table")),
            granted,
            health: None,
            expires_unix_ms: clock.now_ms() + 300_000,
            clock,
            resolver: resolver as Arc<dyn Resolve>,
            ledger: None,
            defeat: relay::Defeat::None,
        }
        .open()
        .expect("relay setup");
        pairs.relay.start().expect("relay serve");
        let ends = std::mem::take(&mut pairs.job_ends);
        let agent = fork_relay_agent(&ends, &pairs.agent);
        drop(ends);
        let relay = Relay {
            pairs,
            agent,
            listen,
        };
        let ports: Vec<u16> = relay.listen.values().copied().collect();
        // On a lost port the drop kills nothing alive, reaps the exited agent and closes the relay.
        ports
            .into_iter()
            .all(|l| wait_listening(agent, l))
            .then_some(relay)
    }

    /// The `MELT_OUTSIDE_EGRESS` text for every declared endpoint.
    pub fn map_text(&self) -> String {
        self.listen
            .iter()
            .map(|(k, l)| format!("{k}={l}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn stats(&self) -> relay::Stats {
        self.pairs.relay.stats()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        reap(self.agent);
        self.pairs.relay.close();
    }
}

/// Fork the relay agent with the job's ends at `RELAY_FD_BASE..` and nothing else, as the launcher does.
fn fork_relay_agent(job_ends: &[OwnedFd], agent: &AgentSpec) -> i32 {
    let raws: Vec<RawFd> = job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    let spec = agent.clone();
    // SAFETY: the child duplicates the descriptors prepared above, closes the rest and serves the table.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork");
    if pid == 0 {
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            let mut high = Vec::with_capacity(raws.len());
            for fd in &raws {
                let h = libc::fcntl(*fd, libc::F_DUPFD, 256);
                if h < 0 {
                    libc::_exit(fastenv::ns::SETUP_FAILED);
                }
                high.push(h);
            }
            for (i, h) in high.iter().enumerate() {
                if libc::dup2(*h, RELAY_FD_BASE + i as RawFd) < 0 {
                    libc::_exit(fastenv::ns::SETUP_FAILED);
                }
            }
            libc::close_range(RELAY_FD_BASE as u32 + high.len() as u32, u32::MAX, 0);
            libc::close_range(3, RELAY_FD_BASE as u32 - 1, 0);
        }
        let code = relay::agent::run(&spec);
        // SAFETY: the agent is done.
        unsafe { libc::_exit(code) };
    }
    pid
}

fn reap(pid: i32) {
    // SAFETY: a kill and a reap of the exact pid this test forked.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
}

/// Wait until `/proc/net/tcp` lists a socket listening (state 0A) on 127.0.0.1:port: true. False once the agent
/// `pid` has exited without it, which is a lost port (another socket bound it first). The agent is a live process
/// that has not listened yet only on a loaded host, so that wait is long.
fn wait_listening(pid: i32, port: u16) -> bool {
    let want = format!("0100007F:{port:04X}");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let found = std::fs::read_to_string("/proc/net/tcp")
            .unwrap_or_default()
            .lines()
            .skip(1)
            .any(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                f.len() > 3 && f[1] == want && f[3] == "0A"
            });
        if found {
            return true;
        }
        if exited(pid) {
            return false;
        }
        assert!(
            Instant::now() < deadline,
            "the agent {pid} runs and never listened on {port}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the forked agent `pid` has exited. It stays a zombie until `reap`, so `kill(pid, 0)` cannot tell; a
/// zombie's `/proc/<pid>/stat` state is `Z`.
fn exited(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
        s.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X")
    })
}

// ---- child runs ----------------------------------------------------------------

/// The variable that marks a child run, set to the test it runs.
pub const CHILD: &str = "MELT_OUTSIDE_EGRESS_TEST_CHILD";

/// The marker a child prints once its checks passed, so the parent knows the test ran and did not just filter out.
pub const CHILD_PASSED: &str = "outside-egress-child-passed";

/// Re-run this test binary for exactly `test`, with `vars` set and `MELT_OUTSIDE_EGRESS` taken from `vars` alone.
/// Panics with the child's output unless it ran that one test and it passed.
pub fn run_child(test: &str, vars: &[(&str, String)]) -> String {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("the test binary"));
    cmd.args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env_remove("MELT_OUTSIDE_EGRESS")
        .env(CHILD, test);
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("the child runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "the child {test} failed:\n{text}");
    assert!(
        text.contains(CHILD_PASSED) && text.contains("1 passed"),
        "the child {test} did not run its checks:\n{text}"
    );
    text
}

/// True in a child run of `test`.
pub fn is_child(test: &str) -> bool {
    std::env::var(CHILD).is_ok_and(|t| t == test)
}

/// A variable the parent gave the child.
pub fn child_var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("the parent sets {name}"))
}
