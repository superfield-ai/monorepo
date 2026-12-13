//! A real melt-quic call, with mutual TLS and trace context, across fastenv's relay datagram class (feature
//! `fastenv-relay-quic-datagram-path`, the owner decision of 5 November 2026: a scaled native worker in its own
//! job reaches the API server's QUIC queue API).
//!
//! Canonical docs: crates/fastenv/docs/service-seam.md, "The datagram class, as implemented" and
//! `DATAGRAM_FOLLOW_ONS`; melt/docs/decisions.md 2026-10-01 (melt keeps QUIC as its internal transport).
//!
//! What is real: a melt-quic `BlockingServer` requiring client certificates, a `BlockingClient` presenting one,
//! both from a test authority made here; fastenv's relay with its setup-time socketpairs and its datagram class;
//! the relay agent forked as its own process holding the job's end and nothing else. The client speaks to the
//! agent's declared loopback UDP port and never learns the server's address.
//!
//! `a_mutual_tls_quic_call_crosses_the_datagram_class_traced` runs in the host's network namespace, so it proves
//! the path and not containment. `grant_host_quic_crosses_the_datagram_class_from_a_job_in_its_own_network_namespace`
//! is the grant-tier run: the client is this test binary exec'd inside a fastenv-ns job with a loopback-only
//! namespace. It needs named prerequisites (`ci/not-run-in-ci.tsv`) and reports itself not run without them.
//!
//! Defeat run: `defeat_run_a_tcp_only_relay_for_the_quic_need_is_refused` offers the TCP relay for the QUIC
//! need. No handshake completes, and the TCP reachability it does have is refused by fastenv's judge.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::journal::{Clock, SystemClock};
use fastenv::protocol_compat::{judge, Disposition, Evidence, Need, Protocol, TCP_IS_NOT_DATAGRAM};
use fastenv::relay::{
    self, AgentSpec, Class, Declarations, Declared, FixedResolver, Pairs, Setup, Target,
    RELAY_FD_BASE,
};
use melt_quic::{BlockingClient, BlockingServer, Identity, Peer, RequestHead, TraceContext, Trust};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use sha2::{Digest, Sha256};

/// The need this feature exists for. It is not a row of fastenv's inventory: the inventory records what
/// Platform needs today, and this is the scaled-worker topology the owner decided to support.
fn scaled_worker_need() -> Need {
    Need {
        workload: "melt-scaled-worker-queue-api",
        protocol: Protocol::Quic,
        endpoint: "the API server's QUIC queue API, reached from a worker in its own job",
        user: "a scaled native melt worker",
        source: "crates/fastenv/docs/service-seam.md (the datagram class); owner decision 5 November 2026",
        topology: None,
    }
}

// ---- the test authority --------------------------------------------------------

struct Pem {
    cert: String,
    key: String,
}

struct Pki {
    ca: String,
    server: Pem,
    client: Pem,
}

fn leaf(issuer: &Issuer<'_, KeyPair>, cn: &str) -> Pem {
    let key = KeyPair::generate().expect("a leaf key");
    let mut p = CertificateParams::new(vec!["localhost".to_owned()]).expect("leaf params");
    p.distinguished_name.push(DnType::CommonName, cn);
    p.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let cert = p.signed_by(&key, issuer).expect("a leaf");
    Pem {
        cert: cert.pem(),
        key: key.serialize_pem(),
    }
}

fn pki() -> Pki {
    let ca_key = KeyPair::generate().expect("a CA key");
    let mut ca = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.distinguished_name
        .push(DnType::CommonName, "relay-datagram-test-ca");
    let ca_cert = ca.self_signed(&ca_key).expect("the CA");
    let issuer = Issuer::new(ca, ca_key);
    Pki {
        ca: ca_cert.pem(),
        server: leaf(&issuer, "queue-api"),
        client: leaf(&issuer, "scaled-worker"),
    }
}

fn identity(p: &Pem) -> Identity {
    Identity::from_pem(p.cert.as_bytes(), p.key.as_bytes()).expect("an identity")
}

fn trust(pki: &Pki) -> Trust {
    Trust::from_ca_pem(pki.ca.as_bytes()).expect("the trust")
}

/// What the queue API saw: the caller's certificate fingerprint, the trace id and the operation.
type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

fn queue_api(pki: &Pki) -> (BlockingServer, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    let server = BlockingServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        &identity(&pki.server),
        &trust(pki),
        move |peer: Peer, head: RequestHead, body: Vec<u8>| {
            s.lock().unwrap().push((
                peer.fingerprint,
                head.trace.trace_id.clone(),
                head.op.clone(),
            ));
            let mut out = b"claimed:".to_vec();
            out.extend_from_slice(&body);
            (200, out)
        },
    )
    .expect("the queue API");
    (server, seen)
}

// ---- the relay -----------------------------------------------------------------

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn datagram_decl(server: SocketAddr, listen: u16) -> Declared {
    Declared {
        name: "queue-quic".to_owned(),
        class: Class::Datagram,
        protocol: "quic".to_owned(),
        listen_port: Some(listen),
        to: Target::Datagram {
            addr: server.ip(),
            port: server.port(),
            max_packet_bytes: 1_500,
            max_packets: 100_000,
            idle_timeout_ms: 60_000,
        },
        slots: 1,
        max_connections: None,
        max_buffer_bytes: 64 << 10,
        health_paths: vec![],
    }
}

fn open_relay(tag: &str, decl: Declared) -> Pairs {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let name = decl.name.clone();
    let pairs = Setup {
        incarnation: format!("inc-rdq-{tag}"),
        declarations: Arc::new(Declarations::load(vec![decl]).expect("the table")),
        granted: vec![name],
        health: None,
        expires_unix_ms: clock.now_ms() + 120_000,
        clock,
        resolver: Arc::new(FixedResolver::new()),
        ledger: None,
        defeat: relay::Defeat::None,
    }
    .open()
    .expect("setup");
    pairs.relay.start().expect("serve");
    pairs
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

/// True once `/proc/net/<table>` lists a socket bound to 127.0.0.1:port (`state` empty means any).
fn bound(table: &str, port: u16, state: &str) -> bool {
    let want = format!("0100007F:{port:04X}");
    std::fs::read_to_string(format!("/proc/net/{table}"))
        .unwrap_or_default()
        .lines()
        .skip(1)
        .any(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.len() > 3 && f[1] == want && (state.is_empty() || f[3] == state)
        })
}

/// Wait until the agent `pid` has bound 127.0.0.1:port in `/proc/net/<table>`: true. False once the agent has
/// exited without it, which is a lost port (another socket bound it first). A live agent that has not bound yet is
/// only a loaded host, so that wait is long.
fn wait_bound(pid: i32, table: &str, port: u16, state: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !bound(table, port, state) {
        if exited(pid) {
            return false;
        }
        assert!(
            Instant::now() < deadline,
            "the agent {pid} runs and never bound {table} {port}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    true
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

/// Open the relay for `decl(listen)` on a free port `pick` gives, fork its agent and wait until it has bound that
/// port in `table`. The port is picked before the agent binds it, so another socket of the host may take it first:
/// the agent then exits, and the relay is opened again on a fresh port, up to 5 times.
fn start_relay(
    tag: &str,
    table: &str,
    state: &str,
    pick: fn() -> u16,
    decl: impl Fn(u16) -> Declared,
) -> (Pairs, i32, u16) {
    for _ in 0..5 {
        let listen = pick();
        let mut pairs = open_relay(tag, decl(listen));
        let ends = std::mem::take(&mut pairs.job_ends);
        let agent = fork_relay_agent(&ends, &pairs.agent);
        drop(ends);
        if wait_bound(agent, table, listen, state) {
            return (pairs, agent, listen);
        }
        pairs.relay.close();
        reap(agent);
    }
    panic!("the agent exited before it bound {table}, 5 times");
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The trace of one relayed call: the trace id the server saw, the caller's fingerprint, and the relay's own
/// counts, digested in a fixed form.
fn trace_digest(trace_id: &str, fingerprint: &str, st: &relay::Stats) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(trace_id.as_bytes());
    h.update([0]);
    h.update(fingerprint.as_bytes());
    h.update([0]);
    h.update(
        format!(
            "{}:{}:{:?}",
            st.packets_to_destination, st.packets_to_job, st.connected
        )
        .as_bytes(),
    );
    h.finalize().into()
}

// ---- the cases -------------------------------------------------------------------

/// A worker-side melt-quic client calls the queue API through the agent's declared loopback UDP port. The
/// handshake is mutual TLS: the server saw the client's own certificate. The trace id the client sent is the one
/// the server saw. The relay's counters show packets both ways to the declared peer and nothing dropped for size,
/// and fastenv's judge accepts the relayed flow for the QUIC need.
#[test]
fn a_mutual_tls_quic_call_crosses_the_datagram_class_traced() {
    let pki = pki();
    let (server, seen) = queue_api(&pki);
    let (pairs, agent, listen) = start_relay("call", "udp", "", free_udp_port, |listen| {
        datagram_decl(server.local_addr(), listen)
    });

    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen);
    let client_id = identity(&pki.client);
    let client =
        BlockingClient::new(to, "localhost", &client_id, &trust(&pki)).expect("the client");
    let trace = TraceContext::new_root();
    let reply = client
        .call("queue.claim", &trace, b"job-7")
        .expect("the call across the relay");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, b"claimed:job-7");
    assert!(reply.reconnected, "the first call made the handshake");
    // A second call rides the same connection, so the same flow.
    let again = client
        .call("queue.claim", &trace.child(), b"job-8")
        .expect("a second call");
    assert_eq!(again.body, b"claimed:job-8");
    assert!(!again.reconnected);

    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].0,
        client_id.fingerprint(),
        "mutual TLS: the server saw the worker's certificate"
    );
    assert_eq!(calls[0].1, trace.trace_id, "the trace context crossed");
    assert_eq!(calls[0].2, "queue.claim");

    let st = pairs.relay.stats();
    assert!(
        st.packets_to_destination > 0 && st.packets_to_job > 0,
        "{st:?}"
    );
    assert!(
        st.connected
            .contains(&format!("udp:{}", server.local_addr())),
        "{st:?}"
    );
    assert_eq!(st.flow_ends.len(), 0, "the flow is still live: {st:?}");
    let digest = trace_digest(&trace.trace_id, &calls[0].0, &st);
    eprintln!(
        "trace: relay-datagram quic call trace_id={} client={} packets_to_destination={} packets_to_job={} \
         dropped={:?} digest={}",
        trace.trace_id,
        calls[0].0,
        st.packets_to_destination,
        st.packets_to_job,
        st.packets_dropped,
        digest.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let evidence = Evidence::RelayedDatagram {
        protocol: "quic".to_owned(),
        handshake: true,
        packets_to_destination: st.packets_to_destination,
        packets_to_job: st.packets_to_job,
        trace_digest: digest,
    };
    assert!(
        matches!(
            judge(&scaled_worker_need(), &evidence),
            Disposition::SupportedByRelay { .. }
        ),
        "{:?}",
        judge(&scaled_worker_need(), &evidence)
    );

    // Revocation ends the flow: the next call over the same connection does not complete.
    pairs.relay.revoke();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pairs
        .relay
        .stats()
        .flow_ends
        .contains_key(relay::FLOW_REVOKED)
    {
        assert!(
            Instant::now() < deadline,
            "the flow did not end on revocation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = pairs.relay.stats().packets_to_destination;
    let late =
        std::thread::spawn(move || client.call("queue.claim", &TraceContext::new_root(), b"job-9"));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        pairs.relay.stats().packets_to_destination,
        before,
        "a packet crossed after revocation"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "the queue API saw a call after revocation"
    );
    pairs.relay.close();
    reap(agent);
    drop(late);
}

/// The defeat run: the TCP relay offered for the QUIC need. Declaring QUIC on a stream class is refused at load.
/// A `queue` endpoint over TCP to the same server port carries no QUIC handshake: the client's datagrams meet a
/// TCP listener and the server sees nothing. The TCP connect to that listener does succeed, and fastenv's judge
/// refuses that reachability as QUIC evidence.
#[test]
fn defeat_run_a_tcp_only_relay_for_the_quic_need_is_refused() {
    let pki = pki();
    let (server, seen) = queue_api(&pki);

    let mut quic_on_queue = datagram_decl(server.local_addr(), free_udp_port());
    quic_on_queue.class = Class::Queue;
    quic_on_queue.to = Target::Addr {
        addr: server.local_addr().ip(),
        port: server.local_addr().port(),
    };
    let r = Declarations::load(vec![quic_on_queue]).expect_err("quic on a stream class");
    assert_eq!(relay::reason_of(&r), Some(relay::PROTOCOL_UNSUPPORTED));

    let (pairs, agent, listen) =
        start_relay("tcp-only", "tcp", "0A", free_tcp_port, |listen| Declared {
            name: "queue-tcp".to_owned(),
            class: Class::Queue,
            protocol: "tcp".to_owned(),
            listen_port: Some(listen),
            to: Target::Addr {
                addr: server.local_addr().ip(),
                port: server.local_addr().port(),
            },
            slots: 4,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        });

    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen);
    let client_id = identity(&pki.client);
    let t = trust(&pki);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let client = BlockingClient::new(to, "localhost", &client_id, &t).expect("the client");
        let _ = tx.send(
            client
                .call("queue.claim", &TraceContext::new_root(), b"job-7")
                .is_ok(),
        );
    });
    let completed = rx.recv_timeout(Duration::from_secs(4)).unwrap_or(false);
    assert!(!completed, "a QUIC call completed over the TCP relay");
    assert!(seen.lock().unwrap().is_empty(), "the queue API saw a call");

    // What the TCP-only run does have is reachability, and it is not a datagram exchange.
    let reach = TcpStream::connect_timeout(&to, Duration::from_secs(2)).is_ok();
    assert!(reach, "the TCP relay's listener is reachable");
    assert_eq!(
        judge(
            &scaled_worker_need(),
            &Evidence::TcpConnect { port: listen }
        ),
        Disposition::Refused {
            reason: TCP_IS_NOT_DATAGRAM.to_owned()
        }
    );
    assert_eq!(pairs.relay.stats().packets_to_destination, 0);
    pairs.relay.close();
    reap(agent);
}

// ---- the grant-tier run ----------------------------------------------------------

const CLIENT_ENV: &str = "FASTENV_RDQ_CLIENT";

/// The client half of the grant-tier run, as this test binary exec'd inside the job. A no-op anywhere else.
#[test]
fn relay_datagram_job_client_helper() {
    if std::env::var(CLIENT_ENV).as_deref() != Ok("1") {
        return;
    }
    let dir = Path::new("/workspace");
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let listen: u16 = read("listen").trim().parse().expect("the declared port");
    let server: SocketAddr = read("server").trim().parse().expect("the server address");
    let id =
        Identity::from_pem(read("client.pem").as_bytes(), read("client.key").as_bytes()).unwrap();
    let trust = Trust::from_ca_pem(read("ca.pem").as_bytes()).unwrap();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen);
    let trace = TraceContext::new_root();
    let via = BlockingClient::new(to, "localhost", &id, &trust)
        .and_then(|c| c.call("queue.claim", &trace, b"from-the-namespace"));
    let relayed = match via {
        Ok(r) => format!("{} {}", r.status, String::from_utf8_lossy(&r.body)),
        Err(e) => format!("failed {e}"),
    };
    // The server's own address, straight from the job: the namespace has only its own loopback.
    let (tx, rx) = std::sync::mpsc::channel();
    let (i2, t2) = (id, trust);
    std::thread::spawn(move || {
        let r = BlockingClient::new(server, "localhost", &i2, &t2)
            .and_then(|c| c.call("queue.claim", &TraceContext::new_root(), b"direct"));
        let _ = tx.send(r.is_ok());
    });
    let direct = match rx.recv_timeout(Duration::from_secs(4)) {
        Ok(true) => "direct-reached",
        _ => "direct-refused",
    };
    let resolver = if Path::new("/etc/resolv.conf").exists() {
        "resolver-present"
    } else {
        "no-resolver"
    };
    std::fs::write(
        dir.join("out"),
        format!("{relayed}\n{}\n{direct}\n{resolver}\n", trace.trace_id),
    )
    .unwrap();
}

const GRANT_PATH: &str = fastenv::grant::GRANT_PATH;

fn grant_prerequisites(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: needs named prerequisites: fastenv-ns at {GRANT_PATH} with its AppArmor userns \
             profile, owned by the protected runner grant profile; set FASTENV_HOST_GRANT=1 on a grant host"));
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let out = Command::new(GRANT_PATH).arg("features").output().unwrap();
    let speaks = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .any(|f| f == "relay-datagram");
    if !speaks {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: needs named prerequisites: the fastenv-ns installed at {GRANT_PATH} predates the \
             `relay-datagram` launcher protocol; an operator must reinstall it from this commit \
             (scripts/build-fastenv-ns.sh and the host grant install) before this grant-host proof can run"));
    }
    speaks
}

fn short_dir(tag: &str) -> tempfile_dir::Dir {
    tempfile_dir::Dir::new(tag)
}

mod tempfile_dir {
    use std::path::PathBuf;

    /// A scratch directory under `$HOME/tmp`, removed on drop.
    pub struct Dir(pub PathBuf);

    impl Dir {
        pub fn new(tag: &str) -> Dir {
            let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
            let p = base.join(format!("rdq-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The grant-tier run: the worker's client is this test binary, exec'd by fastenv-ns inside a job with its own
/// loopback-only network namespace and the relay agent forked by its PID 1. It completes a mutual-TLS call to
/// the queue API on the host through the datagram class, and cannot reach the same server by its address.
#[test]
fn grant_host_quic_crosses_the_datagram_class_from_a_job_in_its_own_network_namespace() {
    let test = "grant_host_quic_crosses_the_datagram_class_from_a_job_in_its_own_network_namespace";
    if !grant_prerequisites(test) {
        return;
    }
    let pki = pki();
    let (server, seen) = queue_api(&pki);
    let tmp = short_dir("grant");
    let dir = &tmp.0;
    let root = dir.join("root");
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    // Inside the job's own namespace, so a fixed port is free.
    let listen = 17_443u16;
    let mut pairs = open_relay("grant", datagram_decl(server.local_addr(), listen));
    for (f, v) in [
        ("listen", listen.to_string()),
        ("server", server.local_addr().to_string()),
        ("client.pem", pki.client.cert.clone()),
        ("client.key", pki.client.key.clone()),
        ("ca.pem", pki.ca.clone()),
    ] {
        std::fs::write(workspace.join(f), v).unwrap();
    }

    let exe = std::env::current_exe().unwrap();
    let exe_dir = exe.parent().unwrap().to_path_buf();
    let exe_name = exe.file_name().unwrap().to_string_lossy().to_string();
    let mut binds = vec![fastenv::ns::Bind {
        source: "/usr".into(),
        target: "/usr".into(),
        read_only: true,
    }];
    for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
        let host = Path::new("/").join(top);
        match std::fs::read_link(&host) {
            Ok(to) => std::os::unix::fs::symlink(to, root.join(top)).unwrap(),
            Err(_) if host.is_dir() => binds.push(fastenv::ns::Bind {
                source: host.clone(),
                target: host,
                read_only: true,
            }),
            Err(_) => {}
        }
    }
    binds.push(fastenv::ns::Bind {
        source: exe_dir,
        target: "/testbin".into(),
        read_only: true,
    });
    binds.push(fastenv::ns::Bind {
        source: workspace.clone(),
        target: "/workspace".into(),
        read_only: false,
    });
    let spec = fastenv::ns::RunSpec {
        root: root.clone(),
        overlay: None,
        binds,
        cgroup: None,
        cwd: "/workspace".into(),
        command: vec![
            PathBuf::from("/testbin")
                .join(&exe_name)
                .to_string_lossy()
                .to_string(),
            "--exact".into(),
            "relay_datagram_job_client_helper".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        map_user: None,
        barrier: false,
        relay: Some(pairs.agent.clone()),
        pinned_root: false,
    };
    let mut cmd = Command::new(GRANT_PATH);
    cmd.args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp")
        .env(CLIENT_ENV, "1")
        .stdin(Stdio::null());
    let raws: Vec<RawFd> = pairs.job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    // SAFETY: the pre-exec hook only duplicates descriptors prepared above.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            let mut high = Vec::with_capacity(raws.len());
            for fd in &raws {
                let h = libc::fcntl(*fd, libc::F_DUPFD, 64);
                if h < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                high.push(h);
            }
            for (i, h) in high.iter().enumerate() {
                if libc::dup2(*h, RELAY_FD_BASE + i as RawFd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let out = cmd.output().expect("run the job under the grant");
    pairs.job_ends.clear();
    let verdict = std::fs::read_to_string(workspace.join("out")).unwrap_or_default();
    let lines: Vec<&str> = verdict.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("200 claimed:from-the-namespace"),
        "the job's call did not cross the relay: {verdict}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "the queue API saw exactly the relayed call: {seen:?}"
    );
    assert_eq!(seen[0].0, identity(&pki.client).fingerprint(), "mutual TLS");
    assert_eq!(
        Some(seen[0].1.as_str()),
        lines.get(1).copied(),
        "the trace crossed"
    );
    assert_eq!(
        lines.get(2).copied(),
        Some("direct-refused"),
        "the job reached the server by address"
    );
    assert_eq!(lines.get(3).copied(), Some("no-resolver"));
    let st = pairs.relay.stats();
    assert!(
        st.packets_to_destination > 0 && st.packets_to_job > 0,
        "{st:?}"
    );
    pairs.relay.close();
}
