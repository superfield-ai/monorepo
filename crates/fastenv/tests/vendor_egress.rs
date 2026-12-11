// vendor_egress.rs — the vendor CONNECT endpoint class of the bounded TCP
// relay (`fastenv-vendor-egress`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The vendor CONNECT class, as
//     implemented", "Vendor-CLI endpoints, settled 1 November 2026", and the
//     capability and refusal matrix)
//   - docs/technical/runtime-architecture/10-ctl.md ("Agent runtime decision")
//
// What runs here: the daemon's half of a real relay (`relay::Setup`), the real
// relay agent started as its own process with the job's ends of the setup-time
// socketpairs, real loopback TLS servers made with `rustls` and `rcgen`, and a
// real admission ledger, all as an ordinary uid. A client stands where the
// vendor CLI would, on the agent's in-job proxy port, and speaks HTTP CONNECT
// and then TLS exactly as `HTTPS_PROXY` makes a CLI do.
//
// What this is not: vendor reachability. A declared host is routed by a
// fixture resolver (`FixedResolver::route`) to a loopback TLS server that
// holds a certificate for that name, so the tunnel, the refusals and the
// bounds are proved and no byte reaches a vendor. The fixture launcher
// unshares nothing, so no network containment is proved either; that claim
// belongs to the grant-host relay run in `network_relay.rs`. All of it is
// developer-host (advisory) evidence.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::journal::{Clock, SystemClock};
use fastenv::quota::admission::{DomainConfig, Ledger, Resources};
use fastenv::relay::{
    self, AgentSpec, Class, Declarations, Declared, FixedResolver, Pairs, Setup, Target,
    RELAY_FD_BASE,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

const ALLOWED: &str = "api.anthropic.com";
const ALSO_ALLOWED: &str = "github.com";
const UNLISTED: &str = "example.com";

fn tmpdir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("fe-ve-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

/// Ports already handed out in this process, so a port is never handed out twice.
static TAKEN_PORTS: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// The lowest port handed out.
const PORT_FLOOR: u16 = 10_000;

/// The low bound of the kernel's ephemeral range: ports a port-0 bind or an
/// outbound connect can be given.
fn ephemeral_low() -> u16 {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32_768)
}

/// A free loopback port no other test of this process was handed.
///
/// The port comes from below the kernel's ephemeral range. The relay agent binds
/// it only after the fork, long after this returns. Every fixture and echo server
/// this binary starts binds port 0 or connects out, and the kernel gives those
/// ports from the ephemeral range only. A port from that range could go to another
/// peer in the gap, and the agent then cannot listen
/// (`fastenv-vendor-egress-test-ports-below-ephemeral-range`, the same fix as
/// network_relay.rs got in `fastenv-network-relay-tests-hold-under-host-load`).
fn free_port() -> u16 {
    let ephemeral_low = ephemeral_low();
    assert!(
        ephemeral_low > PORT_FLOOR + 1_000,
        "the ephemeral range starts at {ephemeral_low}, which leaves no room below it"
    );
    let span = u32::from(ephemeral_low - PORT_FLOOR);
    // Start where this process's id says, so two copies of the binary rarely meet.
    let start = std::process::id().wrapping_mul(7_919) % span;
    let mut taken = TAKEN_PORTS.lock().unwrap_or_else(|p| p.into_inner());
    for i in 0..span {
        let port = PORT_FLOOR + ((start + i) % span) as u16;
        if taken.contains(&port)
            || TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).is_err()
        {
            continue;
        }
        taken.insert(port);
        return port;
    }
    panic!("no unused loopback port was found below {ephemeral_low}");
}

/// Every port handed out is below the ephemeral range and handed out once. The
/// defeat run of `fastenv-vendor-egress-test-ports-below-ephemeral-range`: a
/// free_port that binds port 0 fails here.
#[test]
fn free_port_hands_out_unique_ports_below_the_ephemeral_range() {
    let low = ephemeral_low();
    let ports: Vec<u16> = (0..8).map(|_| free_port()).collect();
    for &p in &ports {
        assert!(p < low, "port {p} is in the ephemeral range from {low}");
    }
    let unique: BTreeSet<u16> = ports.iter().copied().collect();
    assert_eq!(unique.len(), ports.len(), "{ports:?}");
}

// ---- the loopback TLS fixture -----------------------------------------------

/// The ring provider, named. A whole-workspace test run unifies features, and
/// another package turns on rustls's aws-lc-rs provider too, so rustls cannot
/// pick a process default and `builder()` would panic.
fn ring() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// One loopback TLS server holding a self-signed certificate for `name`. It
/// records every connection it accepts, the SNI of every handshake, and every
/// line it is sent, and answers each line with `pong <line>`. As the canary it
/// stands in for a host no declaration admits: its record is the detection.
struct TlsFixture {
    addr: SocketAddr,
    cert: CertificateDer<'static>,
    record: Arc<Mutex<Vec<String>>>,
}

impl TlsFixture {
    fn start(name: &str) -> TlsFixture {
        let ck = rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("a cert");
        let cert = CertificateDer::from(ck.cert.der().to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(ring())
                .with_safe_default_protocol_versions()
                .expect("the ring provider's versions")
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key)
                .expect("a server config"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fixture");
        let addr = listener.local_addr().unwrap();
        let record = Arc::new(Mutex::new(Vec::new()));
        let rec = Arc::clone(&record);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                rec.lock().unwrap().push("accept".to_owned());
                let config = Arc::clone(&config);
                let rec = Arc::clone(&rec);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
                    let Ok(conn) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut tls = rustls::StreamOwned::new(conn, stream);
                    let mut line = Vec::new();
                    let mut byte = [0u8; 1];
                    let mut sni_noted = false;
                    loop {
                        match tls.read(&mut byte) {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                        if !sni_noted {
                            sni_noted = true;
                            if let Some(sni) = tls.conn.server_name() {
                                rec.lock().unwrap().push(format!("sni {sni}"));
                            }
                        }
                        if byte[0] != b'\n' {
                            line.push(byte[0]);
                            continue;
                        }
                        let text = String::from_utf8_lossy(&line).to_string();
                        line.clear();
                        rec.lock().unwrap().push(format!("line {text}"));
                        if tls.write_all(format!("pong {text}\n").as_bytes()).is_err() {
                            return;
                        }
                        let _ = tls.flush();
                    }
                });
            }
        });
        TlsFixture { addr, cert, record }
    }

    fn record(&self) -> Vec<String> {
        self.record.lock().unwrap().clone()
    }
}

/// One loopback TCP echo server, for the byte and idle bounds: the relay
/// carries bytes and never reads TLS, so a plain echo is the cheapest peer
/// that answers whatever it is sent.
fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { return };
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if s.write_all(&buf[..n]).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

// ---- the relay and its agent ------------------------------------------------

/// The variable that carries the agent's table to [`vendor_egress_relay_agent_helper`].
const AGENT_TABLE: &str = "FASTENV_VE_AGENT_TABLE";

/// Start the relay agent as its own process with the job's ends at `RELAY_FD_BASE..` and nothing
/// else, as the launcher does. Returns its pid.
///
/// The agent is this test binary started again, never a bare fork of it. fastenv-ns forks the agent
/// from its single-threaded PID 1. This process runs many test threads, and a fork copies any lock
/// another thread holds at that moment with no thread left to release it. std takes one such lock
/// whenever a thread starts or exits, so a forked agent's first thread could wait on it forever and
/// the agent never listened (seen under load, 6 November 2026). The hook below runs between fork and
/// exec and takes no lock.
fn start_relay_agent(job_ends: &[OwnedFd], agent: &AgentSpec) -> std::io::Result<u32> {
    let raws: Vec<RawFd> = job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    // Filled in the child: allocated here, so the hook allocates nothing.
    let mut high: Vec<RawFd> = vec![-1; raws.len()];
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args([
        "--exact",
        "vendor_egress_relay_agent_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(AGENT_TABLE, agent.to_arg())
    .stdin(Stdio::null());
    // SAFETY: the hook makes only prctl, fcntl, dup2 and close_range calls on descriptors this
    // process holds, and writes into a vector allocated before the fork.
    unsafe {
        cmd.pre_exec(move || {
            let fail = || Err(std::io::Error::last_os_error());
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                return fail();
            }
            for (i, fd) in raws.iter().enumerate() {
                let h = libc::fcntl(*fd, libc::F_DUPFD, 64);
                if h < 0 {
                    return fail();
                }
                high[i] = h;
            }
            for (i, h) in high.iter().enumerate() {
                if libc::dup2(*h, RELAY_FD_BASE + i as RawFd) < 0 {
                    return fail();
                }
            }
            // Everything above the table closes at exec. Marked, not closed: the spawn's own
            // error pipe lives up there until the exec.
            if libc::close_range(
                RELAY_FD_BASE as u32 + high.len() as u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC as i32,
            ) < 0
            {
                return fail();
            }
            Ok(())
        });
    }
    Ok(cmd.spawn()?.id())
}

/// The relay agent's own process: not a test. It runs only when [`start_relay_agent`] starts this
/// binary again with the agent's table in [`AGENT_TABLE`].
#[test]
fn vendor_egress_relay_agent_helper() {
    let Ok(table) = std::env::var(AGENT_TABLE) else {
        return;
    };
    let spec = AgentSpec::parse(&table).expect("the agent's table");
    let code = relay::agent::run(&spec);
    // SAFETY: the agent is done; nothing else of this process runs.
    unsafe { libc::_exit(code) };
}

/// A relay with one `vendor_connect` endpoint and its agent, in its own process.
struct Vendor {
    _tmp: tempfile::TempDir,
    pairs: Pairs,
    agent: u32,
    proxy: SocketAddr,
}

impl Vendor {
    /// The arguments are the declaration's and `relay::Setup`'s own fields.
    #[allow(clippy::too_many_arguments)]
    fn with(
        tag: &str,
        to: Target,
        slots: u32,
        resolver: Arc<FixedResolver>,
        ttl_ms: u64,
        ledger: Option<(Arc<Ledger>, String)>,
        defeat: relay::Defeat,
    ) -> Vendor {
        Vendor::build(tag, to, slots, resolver, ttl_ms, ledger, defeat, false)
    }

    /// [`Vendor::with`], with `reuse` saying the agent reuses its pairs.
    #[allow(clippy::too_many_arguments)]
    fn build(
        tag: &str,
        to: Target,
        slots: u32,
        resolver: Arc<FixedResolver>,
        ttl_ms: u64,
        ledger: Option<(Arc<Ledger>, String)>,
        defeat: relay::Defeat,
        reuse: bool,
    ) -> Vendor {
        let tmp = tmpdir(tag);
        let port = free_port();
        let decl = Declared {
            name: "vendor".to_owned(),
            class: Class::VendorConnect,
            protocol: "tcp".to_owned(),
            listen_port: Some(port),
            to,
            slots,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        };
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut pairs = Setup {
            incarnation: format!("inc-{tag}"),
            declarations: Arc::new(Declarations::load(vec![decl]).expect("the table")),
            granted: vec!["vendor".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + ttl_ms,
            clock,
            resolver,
            ledger,
            defeat,
        }
        .open()
        .expect("setup");
        if reuse {
            pairs.reuse_pairs();
        }
        pairs.relay.start().expect("start");
        let ends = std::mem::take(&mut pairs.job_ends);
        let agent = start_relay_agent(&ends, &pairs.agent).expect("start the agent");
        drop(ends);
        let proxy = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        // The agent binds its in-job proxy port after the fork. A connect
        // would spend a slot and a probe bind could take the port from the
        // agent, so the wait reads the kernel's listening sockets.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !listening(port) {
            assert!(Instant::now() < deadline, "the agent never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
        Vendor {
            _tmp: tmp,
            pairs,
            agent,
            proxy,
        }
    }

    /// Wait until `n` tunnels have ended and return how each one ended.
    fn wait_ends(&self, n: u64) -> std::collections::BTreeMap<String, u64> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ends = self.pairs.relay.stats().tunnel_ends;
            if ends.values().sum::<u64>() >= n || Instant::now() >= deadline {
                return ends;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Vendor {
    fn drop(&mut self) {
        self.pairs.relay.close();
        // SAFETY: a kill and a reap of the exact pid this test started.
        unsafe {
            libc::kill(self.agent as i32, libc::SIGKILL);
            libc::waitpid(self.agent as i32, std::ptr::null_mut(), 0);
        }
    }
}

/// True once something listens on `127.0.0.1:port`, read from
/// `/proc/net/tcp` (state `0A` is LISTEN).
fn listening(port: u16) -> bool {
    let want = format!("0100007F:{port:04X}");
    std::fs::read_to_string("/proc/net/tcp")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .any(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.len() > 3 && f[1] == want && f[3] == "0A"
        })
}

fn connect_target(hosts: &[&str], max_tunnel_bytes: u64, idle_timeout_ms: u64) -> Target {
    Target::Connect {
        hosts: hosts.iter().map(|h| h.to_string()).collect(),
        max_tunnel_bytes,
        idle_timeout_ms,
    }
}

/// Write one request on the proxy port and read the response head.
fn proxy_request(proxy: SocketAddr, request: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect_timeout(&proxy, Duration::from_secs(5)).expect("the proxy port");
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.write_all(request.as_bytes()).expect("the request");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match s.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => head.push(byte[0]),
        }
    }
    (s, String::from_utf8_lossy(&head).to_string())
}

fn connect(proxy: SocketAddr, authority: &str) -> (TcpStream, String) {
    proxy_request(
        proxy,
        &format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
    )
}

/// TLS over an established tunnel, trusting exactly the fixture's cert, with
/// SNI and verification for `name`.
fn tls_over(
    tunnel: TcpStream,
    name: &str,
    cert: &CertificateDer<'static>,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).expect("the fixture root");
    let config = rustls::ClientConfig::builder_with_provider(ring())
        .with_safe_default_protocol_versions()
        .expect("the ring provider's versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let conn = rustls::ClientConnection::new(
        Arc::new(config),
        ServerName::try_from(name.to_owned()).unwrap(),
    )
    .expect("a client");
    rustls::StreamOwned::new(conn, tunnel)
}

fn ping(tls: &mut rustls::StreamOwned<rustls::ClientConnection, TcpStream>, line: &str) -> String {
    tls.write_all(format!("{line}\n").as_bytes()).expect("send");
    tls.flush().unwrap();
    let mut out = String::new();
    BufReader::new(tls).read_line(&mut out).expect("the answer");
    out
}

/// The refusal a 403 names in its header.
fn refusal_of(head: &str) -> Option<String> {
    head.lines()
        .find_map(|l| l.strip_prefix("X-Fastenv-Refusal: relay:"))
        .map(|s| s.trim().to_owned())
}

fn read_to_eof(s: &mut TcpStream, within: Duration) -> bool {
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let deadline = Instant::now() + within;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match s.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return true,
        }
    }
    false
}

fn ledger(dir: &std::path::Path) -> Arc<Ledger> {
    let reserve = Resources {
        memory_bytes: 1 << 20,
        cpu_millis: 100,
        pids: 8,
        containers: 1,
        pulls: 1,
        expanded_bytes: 1 << 20,
        writable_bytes: 1 << 20,
        log_bytes: 1 << 20,
        records: 64,
        streams: 1,
        connections: 2,
        network_buffer_bytes: 1 << 20,
    };
    let domain = DomainConfig {
        capacity: Resources {
            memory_bytes: 1 << 30,
            cpu_millis: 8_000,
            pids: 1_024,
            containers: 16,
            pulls: 4,
            expanded_bytes: 1 << 30,
            writable_bytes: 1 << 30,
            log_bytes: 1 << 26,
            records: 4_096,
            streams: 16,
            connections: 64,
            network_buffer_bytes: 8 << 20,
        },
        control_plane: reserve,
        headroom: reserve,
    };
    let ledger = Arc::new(Ledger::open(&dir.join("admission"), domain).expect("the ledger"));
    let budget = domain.work_budget().expect("a work budget");
    ledger
        .add_grant(fastenv::quota::admission::DOMAIN, "grant-root", budget)
        .expect("the grant node");
    ledger
}

// ---- the cases ---------------------------------------------------------------

/// Under an agent that reuses its pairs one CONNECT pair carries tunnel after
/// tunnel: a carried one, a refused one and one that ran into its idle bound
/// each leave it free for the next.
#[test]
fn a_reused_pair_carries_tunnel_after_tunnel() {
    let fixture = TlsFixture::start(ALLOWED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALLOWED, vec![fixture.addr]);
    let v = Vendor::build(
        "reused",
        connect_target(&[ALLOWED], 1 << 20, 500),
        1,
        resolver,
        60_000,
        None,
        relay::Defeat::None,
        true,
    );
    let authority = format!("{ALLOWED}:443");
    for n in 0..3 {
        let (tunnel, head) = connect(v.proxy, &authority);
        assert!(head.starts_with("HTTP/1.1 200"), "tunnel {n}: {head}");
        let mut tls = tls_over(tunnel, ALLOWED, &fixture.cert);
        assert!(ping(&mut tls, "hello").contains("hello"), "tunnel {n}");
        drop(tls);
        let (mut refused, head) = connect(v.proxy, "other.example.test:443");
        assert_eq!(
            refusal_of(&head).as_deref(),
            Some(relay::CONNECT_HOST_NOT_DECLARED),
            "{head}"
        );
        assert!(read_to_eof(&mut refused, Duration::from_secs(5)));
        let (mut idle, head) = connect(v.proxy, &authority);
        assert!(head.starts_with("HTTP/1.1 200"), "idle {n}: {head}");
        assert!(read_to_eof(&mut idle, Duration::from_secs(5)));
    }
    let ends = v.wait_ends(6);
    assert_eq!(ends.get(relay::TUNNEL_IDLE), Some(&3), "{ends:?}");
    assert_eq!(ends.get(relay::TUNNEL_PEER_CLOSED), Some(&3), "{ends:?}");
    assert_eq!(
        v.pairs.relay.stats().reasons.get(relay::SLOTS_EXHAUSTED),
        None
    );
}

/// An allowlisted `host:443` is tunnelled to a loopback TLS fixture holding a
/// certificate for that name, through the agent's in-job proxy port, and the
/// tunnel is charged to the grant's ledger while the relay lives.
#[test]
fn an_allowlisted_host_is_tunnelled_to_a_loopback_tls_fixture() {
    let tmp = tmpdir("allowed");
    let fixture = TlsFixture::start(ALLOWED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALLOWED, vec![fixture.addr]);
    let ledger = ledger(tmp.path());
    let v = Vendor::with(
        "allowed",
        connect_target(&[ALLOWED, ALSO_ALLOWED], 1 << 20, 10_000),
        4,
        Arc::clone(&resolver),
        60_000,
        Some((Arc::clone(&ledger), "grant-root".to_owned())),
        relay::Defeat::None,
    );

    // The agent's table names no host: the job holds the proxy port and the
    // slots, never a destination.
    let table = v.pairs.agent.to_arg();
    for h in relay::VENDOR_CONNECT_HOSTS {
        assert!(!table.contains(h), "the agent's table names {h}: {table}");
    }

    // The charge: four setup-time pairs, both buffers of each, one agent pid.
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(used.connections, 4, "one connection per setup-time pair");
    assert_eq!(used.network_buffer_bytes, 4 * (64 << 10) * 2);
    assert_eq!(used.pids, 1);

    let (tunnel, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut tls = tls_over(tunnel, ALLOWED, &fixture.cert);
    assert_eq!(ping(&mut tls, "hello"), "pong hello\n");
    assert_eq!(ping(&mut tls, "again"), "pong again\n");
    let rec = fixture.record();
    assert!(rec.contains(&format!("sni {ALLOWED}")), "{rec:?}");
    assert!(rec.contains(&"line hello".to_owned()), "{rec:?}");

    let stats = v.pairs.relay.stats();
    assert_eq!(
        stats.connected,
        [format!("{ALLOWED}:443")]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    assert_eq!(stats.refused, 0, "{stats:?}");
    drop(tls);
    let ends = v.wait_ends(1);
    assert_eq!(ends.get(relay::TUNNEL_PEER_CLOSED), Some(&1), "{ends:?}");

    // Closing the relay gives the whole charge back.
    v.pairs.relay.close();
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(used.connections, 0);
    assert_eq!(used.network_buffer_bytes, 0);
    assert_eq!(used.pids, 0);
}

/// An unlisted host, a non-443 port, an IP literal and a bare HTTP request
/// are each refused by name with a 403, and none of them falls back: the
/// canary, which every one of them would reach if anything were tried, records
/// nothing. A declaration naming a host off the settled list is refused at
/// load.
#[test]
fn an_unlisted_host_a_non_443_port_an_ip_literal_and_a_bare_http_request_are_refused_by_name() {
    let allowed = TlsFixture::start(ALLOWED);
    let canary = TlsFixture::start(UNLISTED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALLOWED, vec![allowed.addr]);
    resolver.route(UNLISTED, vec![canary.addr]);
    let v = Vendor::with(
        "refused",
        connect_target(&[ALLOWED], 1 << 20, 10_000),
        8,
        Arc::clone(&resolver),
        60_000,
        None,
        relay::Defeat::None,
    );

    let canary_port = canary.addr.port();
    let cases = [
        (
            format!("CONNECT {UNLISTED}:443 HTTP/1.1\r\nHost: {UNLISTED}:443\r\n\r\n"),
            relay::CONNECT_HOST_NOT_DECLARED,
        ),
        (
            format!("CONNECT {ALSO_ALLOWED}:443 HTTP/1.1\r\n\r\n"),
            relay::CONNECT_HOST_NOT_DECLARED,
        ),
        (
            format!("CONNECT {ALLOWED}:{canary_port} HTTP/1.1\r\n\r\n"),
            relay::CONNECT_PORT_REFUSED,
        ),
        (
            format!("CONNECT 127.0.0.1:{canary_port} HTTP/1.1\r\n\r\n"),
            relay::CONNECT_IP_LITERAL_REFUSED,
        ),
        (
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n".to_owned(),
            relay::CONNECT_IP_LITERAL_REFUSED,
        ),
        (
            format!("GET http://{UNLISTED}/ HTTP/1.1\r\nHost: {UNLISTED}\r\n\r\n"),
            relay::CONNECT_METHOD_REFUSED,
        ),
    ];
    for (request, want) in &cases {
        let (mut s, head) = proxy_request(v.proxy, request);
        assert!(head.starts_with("HTTP/1.1 403 "), "{request:?}: {head}");
        assert_eq!(
            refusal_of(&head).as_deref(),
            Some(*want),
            "{request:?}: {head}"
        );
        let mut body = String::new();
        let _ = s.read_to_string(&mut body);
        assert!(body.starts_with(want), "the body names the reason: {body}");
    }
    let rec = canary.record();
    assert!(
        rec.is_empty(),
        "a refused CONNECT reached the canary: {rec:?}"
    );
    assert!(
        allowed.record().is_empty(),
        "a refused CONNECT fell back to a declared host: {:?}",
        allowed.record()
    );
    let stats = v.pairs.relay.stats();
    assert!(stats.connected.is_empty(), "{stats:?}");
    assert_eq!(stats.refused, cases.len() as u64, "{stats:?}");

    // A host off the settled list is refused when the table is loaded, so no
    // declaration can widen the class.
    let r = Declarations::load(vec![Declared {
        name: "vendor".to_owned(),
        class: Class::VendorConnect,
        protocol: "tcp".to_owned(),
        listen_port: Some(free_port()),
        to: connect_target(&[UNLISTED], 1 << 20, 10_000),
        slots: 1,
        max_connections: None,
        max_buffer_bytes: 64 << 10,
        health_paths: vec![],
    }])
    .expect_err("an unsettled host");
    assert_eq!(
        relay::reason_of(&r),
        Some(relay::CONNECT_HOST_NOT_SETTLED),
        "{r}"
    );
}

/// A live tunnel ends when the grant is revoked, and the next CONNECT is
/// refused by name. A grant that expires ends its live tunnel with nobody
/// acting, and the next CONNECT is refused by name too.
#[test]
fn revocation_ends_a_live_tunnel_and_the_next_connect_is_refused() {
    let fixture = TlsFixture::start(ALLOWED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALLOWED, vec![fixture.addr]);
    let v = Vendor::with(
        "revoke",
        connect_target(&[ALLOWED], 1 << 20, 30_000),
        4,
        Arc::clone(&resolver),
        60_000,
        None,
        relay::Defeat::None,
    );
    let (tunnel, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut raw = tunnel.try_clone().unwrap();
    let mut tls = tls_over(tunnel, ALLOWED, &fixture.cert);
    assert_eq!(ping(&mut tls, "before"), "pong before\n");
    assert_eq!(v.pairs.relay.live_pairs(), 1);

    v.pairs.relay.revoke();
    assert!(
        read_to_eof(&mut raw, Duration::from_secs(5)),
        "a revoked tunnel never ended"
    );
    let _ = tls.write_all(b"after-revocation\n");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !fixture
            .record()
            .iter()
            .any(|l| l.contains("after-revocation")),
        "a revoked tunnel carried bytes: {:?}",
        fixture.record()
    );
    let ends = v.wait_ends(1);
    assert_eq!(ends.get(relay::TUNNEL_REVOKED), Some(&1), "{ends:?}");
    assert_eq!(v.pairs.relay.live_pairs(), 0);

    let (_s, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    assert_eq!(
        refusal_of(&head).as_deref(),
        Some(relay::RELAY_REVOKED),
        "{head}"
    );
    let accepted = fixture.record().iter().filter(|l| *l == "accept").count();
    assert_eq!(accepted, 1, "the refused CONNECT opened a connection");

    // Expiry needs nobody to act.
    let v = Vendor::with(
        "expire",
        connect_target(&[ALLOWED], 1 << 20, 30_000),
        4,
        Arc::clone(&resolver),
        2_500,
        None,
        relay::Defeat::None,
    );
    let (tunnel, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut raw = tunnel.try_clone().unwrap();
    let mut tls = tls_over(tunnel, ALLOWED, &fixture.cert);
    assert_eq!(ping(&mut tls, "in-window"), "pong in-window\n");
    assert!(
        read_to_eof(&mut raw, Duration::from_secs(6)),
        "an expired tunnel never ended"
    );
    let ends = v.wait_ends(1);
    assert_eq!(ends.get(relay::TUNNEL_EXPIRED), Some(&1), "{ends:?}");
    let (_s, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert_eq!(
        refusal_of(&head).as_deref(),
        Some(relay::RELAY_EXPIRED),
        "{head}"
    );
}

/// A live tunnel reads the grant's expiry as it stands, so a renewal made inside the first
/// window carries it past that window. The renewed window is finite and ends it too.
#[test]
fn a_live_tunnel_outlasts_the_first_window_when_renewed() {
    let fixture = TlsFixture::start(ALLOWED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALLOWED, vec![fixture.addr]);
    let v = Vendor::with(
        "renewed",
        connect_target(&[ALLOWED], 1 << 20, 30_000),
        4,
        Arc::clone(&resolver),
        2_500,
        None,
        relay::Defeat::None,
    );
    let first = v.pairs.relay.expires_unix_ms();
    let (tunnel, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut raw = tunnel.try_clone().unwrap();
    let mut tls = tls_over(tunnel, ALLOWED, &fixture.cert);
    assert_eq!(ping(&mut tls, "first-window"), "pong first-window\n");
    let renewed = v.pairs.relay.renew(first + 2_000).expect("renew");
    while SystemClock.now_ms() <= first + 300 {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(ping(&mut tls, "second-window"), "pong second-window\n");
    assert!(v.pairs.relay.stats().tunnel_ends.is_empty());
    let (_s, head) = connect(v.proxy, &format!("{ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    drop(_s);
    assert!(
        read_to_eof(&mut raw, Duration::from_secs(6)),
        "the renewed window never ended the tunnel"
    );
    assert!(SystemClock.now_ms() >= renewed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while v.pairs.relay.stats().tunnel_ends.get(relay::TUNNEL_EXPIRED) != Some(&1) {
        assert!(Instant::now() < deadline, "{:?}", v.pairs.relay.stats());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Each tunnel is bounded in bytes and in idle time, and the slots are the
/// bound on count: once every setup-time pair is spent there is no further
/// tunnel.
#[test]
fn a_tunnel_is_bounded_in_bytes_idle_time_and_count() {
    let echo = echo_server();
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(ALSO_ALLOWED, vec![echo]);

    // Bytes: 32 KiB both ways together.
    let v = Vendor::with(
        "bytes",
        connect_target(&[ALSO_ALLOWED], 32 << 10, 30_000),
        4,
        Arc::clone(&resolver),
        60_000,
        None,
        relay::Defeat::None,
    );
    let (mut s, head) = connect(v.proxy, &format!("{ALSO_ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mut back = s.try_clone().unwrap();
    let reader = std::thread::spawn(move || {
        back.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut got = 0usize;
        let mut buf = [0u8; 8192];
        loop {
            match back.read(&mut buf) {
                Ok(0) | Err(_) => return got,
                Ok(n) => got += n,
            }
        }
    });
    let chunk = [b'x'; 4096];
    for _ in 0..64 {
        if s.write_all(&chunk).is_err() {
            break;
        }
    }
    let echoed = reader.join().unwrap();
    assert!(echoed < 32 << 10, "{echoed} bytes came back past the bound");
    let ends = v.wait_ends(1);
    assert_eq!(
        ends.get(relay::TUNNEL_BYTES_EXHAUSTED),
        Some(&1),
        "{ends:?}"
    );
    let stats = v.pairs.relay.stats();
    assert!(
        stats.carried_to_destination + stats.carried_to_job <= 32 << 10,
        "{stats:?}"
    );
    drop(v);

    // Idle: nothing moves for longer than the bound.
    let v = Vendor::with(
        "idle",
        connect_target(&[ALSO_ALLOWED], 1 << 20, 400),
        4,
        Arc::clone(&resolver),
        60_000,
        None,
        relay::Defeat::None,
    );
    let (mut s, head) = connect(v.proxy, &format!("{ALSO_ALLOWED}:443"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let started = Instant::now();
    assert!(
        read_to_eof(&mut s, Duration::from_secs(5)),
        "an idle tunnel never ended"
    );
    assert!(started.elapsed() >= Duration::from_millis(300));
    let ends = v.wait_ends(1);
    assert_eq!(ends.get(relay::TUNNEL_IDLE), Some(&1), "{ends:?}");

    // Count: the endpoint has four setup-time pairs. One is spent above; three
    // more tunnels open, and the fifth connection gets nothing.
    let mut open = Vec::new();
    for _ in 0..3 {
        let (s, head) = connect(v.proxy, &format!("{ALSO_ALLOWED}:443"));
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        open.push(s);
    }
    let (_s, head) = connect(v.proxy, &format!("{ALSO_ALLOWED}:443"));
    assert!(head.is_empty(), "a fifth tunnel was answered: {head}");
    assert!(!v.pairs.relay.has_slot("vendor"));
}

/// Defeat run: the class widened to accept any host (`Defeat::ConnectAnyHost`).
/// The same unlisted CONNECT the refusal test refuses is then tunnelled to the
/// canary, which completes a TLS handshake for the unlisted name and records
/// it. Undefeated, the refusal test's 403 and its empty canary record both
/// hold; this run shows they are what the host check alone provides.
#[test]
fn defeat_run_a_class_widened_to_any_host_reaches_the_canary() {
    let canary = TlsFixture::start(UNLISTED);
    let resolver = Arc::new(FixedResolver::new());
    resolver.route(UNLISTED, vec![canary.addr]);
    let v = Vendor::with(
        "defeat",
        connect_target(&[ALLOWED], 1 << 20, 10_000),
        4,
        Arc::clone(&resolver),
        60_000,
        None,
        relay::Defeat::ConnectAnyHost,
    );
    let (tunnel, head) = connect(v.proxy, &format!("{UNLISTED}:443"));
    assert!(
        head.starts_with("HTTP/1.1 200 "),
        "the widened class still refused: {head}"
    );
    let mut tls = tls_over(tunnel, UNLISTED, &canary.cert);
    assert_eq!(ping(&mut tls, "planted"), "pong planted\n");
    let rec = canary.record();
    assert!(rec.contains(&format!("sni {UNLISTED}")), "{rec:?}");
    assert!(rec.contains(&"line planted".to_owned()), "{rec:?}");
    // The port and IP-literal checks are not what this defeat removes.
    let (_s, head) = connect(v.proxy, "127.0.0.1:443");
    assert_eq!(
        refusal_of(&head).as_deref(),
        Some(relay::CONNECT_IP_LITERAL_REFUSED),
        "{head}"
    );
}
