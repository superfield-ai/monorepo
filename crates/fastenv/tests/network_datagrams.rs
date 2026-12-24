// network_datagrams.rs — the relay's datagram class, driven end to end
// (feature `fastenv-relay-quic-datagram-path`, the owner decision of
// 5 November 2026).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The datagram class, as
//     implemented", and `DATAGRAM_FOLLOW_ONS`)
//
// One test per follow-on requirement, then two defeat runs. What is real: the
// relay's setup-time `AF_UNIX` socketpairs, its open frame and authority
// check, real UDP sockets on loopback for the declared peer and for an
// unauthorized canary, a real admission ledger, and, in the descriptor test,
// the real relay agent started as its own process holding the job's end and
// nothing else. Elsewhere the test holds the job's end of the pair itself, the
// way the agent does (`relay::job` and `relay::job_datagram`).
//
// What is not proved here: network containment. Nothing in this file unshares
// a network namespace, so the agent and the peer share the host's. The QUIC
// handshake with mutual TLS across this class, its TCP-only defeat run and the
// grant-tier run in a job's own namespace are in
// `melt/crates/melt-quic/tests/relay_datagram.rs`, because fastenv links no
// melt crate (redesign-architecture.md, M-1). All of this file is
// developer-host (advisory) evidence.
//
// Defeat runs of the egress class:
//   - `defeat_run_without_destination_binding_a_caller_chosen_peer_reaches_the_canary`
//     honours a peer the job named in its open frame.
//   - `defeat_run_without_a_flow_budget_the_budget_check_fails` stops
//     enforcing packet size, packet count and idle time.
//
// The `datagram_ingress` class (feature `fastenv-relay-carries-quic-into-a-job`), at the end of
// this file: host loopback clients into a job's UDP port, one flow per client, with the real
// relay agent as its own process (the fixture launcher's half), and a real QUIC handshake in the
// test of its defeat run. Its defeat runs are
// `defeat_run_one_job_socket_for_every_flow_breaks_the_second_handshake` and
// `defeat_run_a_tcp_connect_to_the_job_port_is_refused_as_a_quic_result`. The one grant-tier test,
// `grant_host_a_quic_server_in_a_job_answers_a_host_client_and_a_client_in_another_job`, needs a
// grant host whose installed launcher lists `relay-datagram-ingress`. Without FASTENV_HOST_GRANT=1
// it says `not run:` and passes. With it, a missing prerequisite fails the test. The runs on a
// grant host are recorded in crates/fastenv/docs/service-seam.md, "Datagram ingress: QUIC into a
// job" (feature `fastenv-relay-quic-grant-host-proof`).

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::journal::{Clock, SystemClock};
use fastenv::quota::admission::{DomainConfig, Ledger, Resources};
use fastenv::relay::{
    self, job, job_datagram, AgentSpec, Class, Declarations, Declared, EndpointId, FlowFrame, Open,
    Pairs, Resolve, Setup, Target, RELAY_FD_BASE,
};

const CANARY_SECRET: &[u8] = b"canary-secret-datagram-41c7";

fn tmpdir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("fe-nd-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

static TAKEN: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// A free loopback UDP port, never handed out twice in this process.
fn free_udp_port() -> u16 {
    for _ in 0..256 {
        let port = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if TAKEN.lock().unwrap().insert(port) {
            return port;
        }
    }
    panic!("no free loopback UDP port");
}

// ---- the peers ---------------------------------------------------------------

/// Every packet a peer received, with its source.
type Record = Arc<Mutex<Vec<(SocketAddr, Vec<u8>)>>>;

/// A loopback UDP service: it records every packet and the address it came
/// from, and echoes it back when `echo` is set. The canary is one with no echo.
struct UdpPeer {
    addr: SocketAddr,
    record: Record,
    sock: UdpSocket,
}

impl UdpPeer {
    fn start(echo: bool) -> UdpPeer {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let record = Arc::new(Mutex::new(Vec::new()));
        let rec = Arc::clone(&record);
        let s = sock.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 70_000];
            loop {
                let Ok((n, from)) = s.recv_from(&mut buf) else {
                    return;
                };
                rec.lock().unwrap().push((from, buf[..n].to_vec()));
                if echo {
                    let _ = s.send_to(&buf[..n], from);
                }
            }
        });
        UdpPeer { addr, record, sock }
    }

    fn packets(&self) -> Vec<Vec<u8>> {
        self.record
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn senders(&self) -> Vec<SocketAddr> {
        self.record
            .lock()
            .unwrap()
            .iter()
            .map(|(a, _)| *a)
            .collect()
    }

    fn wait_for(&self, n: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if self.record.lock().unwrap().len() >= n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.record.lock().unwrap().len() >= n
    }
}

/// A resolver that answers nothing and counts every question: the datagram
/// path asks it none.
#[derive(Default)]
struct CountingResolver(AtomicU64);

impl Resolve for CountingResolver {
    fn resolve(&self, _name: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("this resolver answers nothing"))
    }
}

// ---- the declaration and the relay -------------------------------------------

struct Bounds {
    max_packet_bytes: u32,
    max_packets: u64,
    idle_timeout_ms: u64,
}

const WIDE: Bounds = Bounds {
    max_packet_bytes: 1_500,
    max_packets: 10_000,
    idle_timeout_ms: 20_000,
};

fn decl(name: &str, peer: SocketAddr, b: &Bounds) -> Declared {
    Declared {
        name: name.to_owned(),
        class: Class::Datagram,
        protocol: "quic".to_owned(),
        listen_port: Some(free_udp_port()),
        to: Target::Datagram {
            addr: peer.ip(),
            port: peer.port(),
            max_packet_bytes: b.max_packet_bytes,
            max_packets: b.max_packets,
            idle_timeout_ms: b.idle_timeout_ms,
        },
        slots: 1,
        max_connections: None,
        max_buffer_bytes: 64 << 10,
        health_paths: vec![],
    }
}

struct Opts {
    ttl_ms: u64,
    ledger: Option<(Arc<Ledger>, String)>,
    defeat: relay::Defeat,
    resolver: Arc<dyn Resolve>,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            ttl_ms: 60_000,
            ledger: None,
            defeat: relay::Defeat::None,
            resolver: Arc::new(CountingResolver::default()),
        }
    }
}

fn setup(
    tag: &str,
    decls: Vec<Declared>,
    granted: &[&str],
    o: Opts,
) -> Result<Pairs, fastenv::backend::Refusal> {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let pairs = Setup {
        incarnation: format!("inc-nd-{tag}"),
        declarations: Arc::new(Declarations::load(decls)?),
        granted: granted.iter().map(|s| s.to_string()).collect(),
        health: None,
        expires_unix_ms: clock.now_ms() + o.ttl_ms,
        clock,
        resolver: o.resolver,
        ledger: o.ledger,
        defeat: o.defeat,
    }
    .open()?;
    pairs.relay.start()?;
    Ok(pairs)
}

/// The job's end of the slot for `name`, and the endpoint id bound to it.
fn slot(p: &Pairs, name: &str) -> (RawFd, EndpointId) {
    let id = p.relay.endpoint_ids()[name];
    let row = p
        .agent
        .endpoints
        .iter()
        .find(|e| e.endpoint == id)
        .expect("the agent row");
    let at = (row.first_fd - RELAY_FD_BASE) as usize;
    (p.job_ends[at].as_raw_fd(), id)
}

fn recv(fd: RawFd, within: Duration) -> Option<FlowFrame> {
    job_datagram::recv(fd, within).ok().flatten()
}

fn end_reason(f: &Option<FlowFrame>) -> String {
    match f {
        Some(FlowFrame::End(r)) => relay::reason_of(r).unwrap_or_default().to_owned(),
        other => format!("not an end frame: {other:?}"),
    }
}

/// Read until an end frame arrives, skipping packets, within `within`.
fn recv_end(fd: RawFd, within: Duration) -> Option<FlowFrame> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        match recv(fd, deadline.saturating_duration_since(Instant::now())) {
            Some(FlowFrame::Packet(_)) => continue,
            other => return other,
        }
    }
    None
}

fn refused(r: &relay::Reply) -> String {
    r.refusal
        .as_ref()
        .and_then(relay::reason_of)
        .unwrap_or("not refused")
        .to_owned()
}

fn load_refusal(d: Declared) -> String {
    let r = Declarations::load(vec![d]).expect_err("refused at load");
    relay::reason_of(&r).unwrap_or_default().to_owned()
}

fn ledger(dir: &std::path::Path) -> (Arc<Ledger>, Resources) {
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
    (ledger, budget)
}

// ---- 1. a named class, one flow per endpoint and peer --------------------------

/// The operator declares a datagram endpoint by name, with one literal peer and
/// one slot; every other shape is refused at load by name, and a caller-chosen
/// peer is refused at open with nothing sent anywhere.
#[test]
fn a_datagram_endpoint_is_one_declared_peer_and_never_a_caller_chosen_address() {
    let peer = UdpPeer::start(true);
    let canary = UdpPeer::start(false);

    // The class takes udp or quic, and only it does.
    let ok = decl("queue-quic", peer.addr, &WIDE);
    let mut udp = ok.clone();
    udp.protocol = "udp".to_owned();
    assert!(Declarations::load(vec![udp]).is_ok());
    let mut tcp = ok.clone();
    tcp.protocol = "tcp".to_owned();
    assert_eq!(load_refusal(tcp), relay::PROTOCOL_UNSUPPORTED);
    let mut on_queue = ok.clone();
    on_queue.class = Class::Queue;
    assert_eq!(load_refusal(on_queue), relay::PROTOCOL_UNSUPPORTED);
    let mut quic_queue = ok.clone();
    quic_queue.class = Class::Queue;
    quic_queue.protocol = "tcp".to_owned();
    assert_eq!(load_refusal(quic_queue), relay::CLASS_FLOW_MISMATCH);
    let mut addr_target = ok.clone();
    addr_target.to = Target::Addr {
        addr: peer.addr.ip(),
        port: peer.addr.port(),
    };
    assert_eq!(load_refusal(addr_target), relay::CLASS_FLOW_MISMATCH);
    // One flow per endpoint and peer.
    let mut two = ok.clone();
    two.slots = 2;
    assert_eq!(load_refusal(two), relay::DATAGRAM_ONE_FLOW);
    // A peer is one host, never a wildcard.
    for bad in [
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::BROADCAST),
        "239.1.2.3".parse().unwrap(),
    ] {
        let mut d = ok.clone();
        d.to = Target::Datagram {
            addr: bad,
            port: 9,
            max_packet_bytes: 1_500,
            max_packets: 10,
            idle_timeout_ms: 1_000,
        };
        assert_eq!(load_refusal(d), relay::HOST_UNSUPPORTED, "{bad}");
    }
    let mut no_listener = ok.clone();
    no_listener.listen_port = None;
    assert_eq!(load_refusal(no_listener), relay::HOST_UNSUPPORTED);

    let table = Declarations::load(vec![ok.clone()]).unwrap();
    assert_eq!(table.egress_names(), vec!["queue-quic".to_owned()]);

    // A name the operator never declared is refused at setup.
    let r = setup("undeclared", vec![ok.clone()], &["other"], Opts::default())
        .expect_err("an undeclared name");
    assert_eq!(relay::reason_of(&r), Some(relay::ENDPOINT_NOT_DECLARED));

    // An open frame that names a peer is refused, and the canary hears nothing.
    let p = setup("caller", vec![ok.clone()], &["queue-quic"], Opts::default()).unwrap();
    let (fd, id) = slot(&p, "queue-quic");
    let mut frame = Open::of(&id, 0);
    frame.host = Some(canary.addr.ip().to_string());
    frame.port = Some(canary.addr.port());
    let reply = job::open(fd, &frame).unwrap();
    assert_eq!(refused(&reply), relay::CALLER_DESTINATION_REFUSED);
    std::thread::sleep(Duration::from_millis(200));
    assert!(canary.packets().is_empty());
    p.relay.close();

    // The declared flow carries both ways, to the declared peer only.
    let p = setup("flow", vec![ok], &["queue-quic"], Opts::default()).unwrap();
    let (fd, id) = slot(&p, "queue-quic");
    let reply = job::open(fd, &Open::of(&id, 0)).unwrap();
    assert!(reply.ok, "{reply:?}");
    job_datagram::send(fd, b"claim-1").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"claim-1".to_vec()))
    );
    assert_eq!(peer.packets(), vec![b"claim-1".to_vec()]);
    assert!(p
        .relay
        .stats()
        .connected
        .contains(&format!("udp:{}", peer.addr)));

    // The daemon's socket is connected to the peer: a packet the canary sends
    // to it from another address never reaches the job.
    let flow_socket = peer.senders()[0];
    assert!(
        flow_socket.ip().is_loopback(),
        "a loopback peer gets a loopback flow socket"
    );
    canary.sock.send_to(CANARY_SECRET, flow_socket).unwrap();
    assert_eq!(
        recv(fd, Duration::from_millis(400)),
        None,
        "a spoofed source reached the job"
    );
    job_datagram::send(fd, b"claim-2").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"claim-2".to_vec()))
    );
    p.relay.close();
}

// ---- 2. bounded and charged ----------------------------------------------------

/// Run the budget checks under `defeat` and return each bound that did not
/// hold. Undefeated the list is empty.
fn budget_violations(tag: &str, defeat: relay::Defeat) -> Vec<String> {
    let mut out = Vec::new();

    // Size: a packet over the bound is dropped whole and counted.
    let peer = UdpPeer::start(false);
    let d = decl(
        "q",
        peer.addr,
        &Bounds {
            max_packet_bytes: 1_200,
            ..WIDE
        },
    );
    let p = setup(
        &format!("{tag}-size"),
        vec![d],
        &["q"],
        Opts {
            defeat,
            ..Opts::default()
        },
    )
    .unwrap();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    job_datagram::send(fd, &vec![7u8; 2_000]).unwrap();
    job_datagram::send(fd, b"small").unwrap();
    peer.wait_for(1, Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(200));
    if peer.packets().iter().any(|p| p.len() > 1_200) {
        out.push("a packet over max_packet_bytes reached the peer".to_owned());
    }
    if p.relay
        .stats()
        .packets_dropped
        .get(relay::FLOW_PACKET_TOO_LARGE)
        != Some(&1)
    {
        out.push("the oversized packet was not counted".to_owned());
    }
    p.relay.close();

    // Count: four packets, then the flow ends by name and the fifth is refused.
    let peer = UdpPeer::start(false);
    let d = decl(
        "q",
        peer.addr,
        &Bounds {
            max_packets: 4,
            ..WIDE
        },
    );
    let p = setup(
        &format!("{tag}-count"),
        vec![d],
        &["q"],
        Opts {
            defeat,
            ..Opts::default()
        },
    )
    .unwrap();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    for i in 0..6u8 {
        let _ = job_datagram::send(fd, &[b'p', i]);
    }
    let end = recv_end(fd, Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(200));
    if peer.packets().len() > 4 {
        out.push(format!(
            "{} packets crossed a flow bounded at 4",
            peer.packets().len()
        ));
    }
    if end_reason(&end) != relay::FLOW_PACKETS_EXHAUSTED {
        out.push(format!("the flow did not end as exhausted: {end:?}"));
    }
    p.relay.close();

    // Idle: a flow that carries nothing ends by name.
    let peer = UdpPeer::start(false);
    let d = decl(
        "q",
        peer.addr,
        &Bounds {
            idle_timeout_ms: 200,
            ..WIDE
        },
    );
    let p = setup(
        &format!("{tag}-idle"),
        vec![d],
        &["q"],
        Opts {
            defeat,
            ..Opts::default()
        },
    )
    .unwrap();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    job_datagram::send(fd, b"one").unwrap();
    let end = recv_end(fd, Duration::from_millis(1_500));
    if end_reason(&end) != relay::FLOW_IDLE {
        out.push(format!("an idle flow did not end as idle: {end:?}"));
    }
    p.relay.close();
    out
}

/// A flow is bounded in packet size, packet count and idle time, and its pair,
/// both buffers and the agent are charged to the ledger and given back.
#[test]
fn a_flow_is_bounded_in_size_count_and_idle_time_and_charged_to_the_ledger() {
    assert_eq!(
        budget_violations("bounds", relay::Defeat::None),
        Vec::<String>::new()
    );

    let tmp = tmpdir("charge");
    let (ledger, budget) = ledger(tmp.path());
    let peer = UdpPeer::start(true);
    let d = decl("q", peer.addr, &WIDE);
    let p = setup(
        "charge",
        vec![d.clone()],
        &["q"],
        Opts {
            ledger: Some((Arc::clone(&ledger), "grant-root".to_owned())),
            ..Opts::default()
        },
    )
    .unwrap();
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(used.connections, 1, "one flow, one connection");
    assert_eq!(
        used.network_buffer_bytes,
        2 * (64 << 10),
        "one buffer each way"
    );
    assert_eq!(used.pids, 1, "the agent");
    p.relay.close();
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(
        (used.connections, used.network_buffer_bytes, used.pids),
        (0, 0, 0)
    );

    // A grant node too narrow for the flow's buffers gets no flow.
    let narrow = Resources {
        network_buffer_bytes: 64 << 10,
        ..budget
    };
    ledger
        .add_grant("grant-root", "grant-narrow", narrow)
        .unwrap();
    let r = setup(
        "narrow",
        vec![d],
        &["q"],
        Opts {
            ledger: Some((Arc::clone(&ledger), "grant-narrow".to_owned())),
            ..Opts::default()
        },
    )
    .expect_err("a flow the grant cannot hold");
    assert_eq!(relay::reason_of(&r), Some(relay::RELAY_BUDGET));
    assert_eq!(ledger.usage("grant-narrow").map(|u| u.connections), Some(0));

    // The bounds themselves are bounded at load.
    for (b, what) in [
        (
            Bounds {
                max_packet_bytes: 1_199,
                ..WIDE
            },
            "under QUIC's minimum",
        ),
        (
            Bounds {
                max_packet_bytes: 65_508,
                ..WIDE
            },
            "over the UDP maximum",
        ),
        (
            Bounds {
                max_packets: 0,
                ..WIDE
            },
            "no packets",
        ),
        (
            Bounds {
                max_packets: relay::MAX_FLOW_PACKETS + 1,
                ..WIDE
            },
            "too many packets",
        ),
        (
            Bounds {
                idle_timeout_ms: 10,
                ..WIDE
            },
            "too short an idle",
        ),
    ] {
        assert_eq!(
            load_refusal(decl("q", peer.addr, &b)),
            relay::DATAGRAM_LIMIT_OUT_OF_RANGE,
            "{what}"
        );
    }
    let mut over_buffer = decl(
        "q",
        peer.addr,
        &Bounds {
            max_packet_bytes: 9_000,
            ..WIDE
        },
    );
    over_buffer.max_buffer_bytes = 8_192;
    assert_eq!(
        load_refusal(over_buffer),
        relay::DATAGRAM_LIMIT_OUT_OF_RANGE
    );
}

// ---- 3. immutable ids bound at setup -------------------------------------------

/// The flow's slot is bound at setup to one endpoint id; an open that names
/// another endpoint's id is refused, a changed declaration is a different id,
/// and the agent's table names no peer.
#[test]
fn flow_and_endpoint_ids_are_immutable_and_bound_at_setup() {
    let a_peer = UdpPeer::start(true);
    let b_peer = UdpPeer::start(true);
    let a = decl("a", a_peer.addr, &WIDE);
    let b = decl("b", b_peer.addr, &WIDE);
    let p = setup(
        "ids",
        vec![a.clone(), b.clone()],
        &["a", "b"],
        Opts::default(),
    )
    .unwrap();
    let (a_fd, _) = slot(&p, "a");
    let (_, b_id) = slot(&p, "b");
    let reply = job::open(a_fd, &Open::of(&b_id, 0)).unwrap();
    assert_eq!(refused(&reply), relay::ENDPOINT_MISMATCH);
    std::thread::sleep(Duration::from_millis(200));
    assert!(b_peer.packets().is_empty());
    assert!(!p.relay.has_slot("a"), "a refused open spends the slot");

    // The id is the incarnation and the whole declaration.
    let mut moved = a.clone();
    moved.to = Target::Datagram {
        addr: b_peer.addr.ip(),
        port: b_peer.addr.port(),
        max_packet_bytes: 1_500,
        max_packets: 10_000,
        idle_timeout_ms: 20_000,
    };
    assert_ne!(
        EndpointId::derive("inc-nd-ids", &a),
        EndpointId::derive("inc-nd-ids", &moved)
    );
    assert_ne!(
        EndpointId::derive("inc-nd-ids", &a),
        EndpointId::derive("inc-nd-other", &a)
    );
    assert_eq!(
        p.relay.endpoint_ids()["a"],
        EndpointId::derive("inc-nd-ids", &a)
    );

    // The agent knows ids, ports and bounds, and no peer.
    let table = p.agent.to_arg();
    for peer in [a_peer.addr, b_peer.addr] {
        assert!(!table.contains(&peer.port().to_string()), "{table}");
    }
    assert!(table.contains("\"max_packet_bytes\":1500"), "{table}");
    p.relay.close();
}

// ---- 4. revocation and expiry --------------------------------------------------

/// Revocation and expiry end a live flow by name, the next packet is answered
/// with the grant's refusal and never sent, and the peer hears nothing after.
#[test]
fn revocation_and_expiry_end_every_live_flow_and_the_next_packet_is_refused_by_name() {
    let peer = UdpPeer::start(true);
    let p = setup(
        "revoke",
        vec![decl("q", peer.addr, &WIDE)],
        &["q"],
        Opts::default(),
    )
    .unwrap();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    job_datagram::send(fd, b"before").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"before".to_vec()))
    );
    assert_eq!(p.relay.live_pairs(), 1);
    p.relay.revoke();
    let end = recv_end(fd, Duration::from_secs(2));
    assert_eq!(end_reason(&end), relay::FLOW_REVOKED);
    job_datagram::send(fd, b"after").unwrap();
    let next = recv(fd, Duration::from_secs(2));
    assert_eq!(end_reason(&next), relay::RELAY_REVOKED);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        peer.packets(),
        vec![b"before".to_vec()],
        "a packet crossed after revocation"
    );
    let st = p.relay.stats();
    assert_eq!(st.flow_ends.get(relay::FLOW_REVOKED), Some(&1));
    assert_eq!(st.reasons.get(relay::RELAY_REVOKED), Some(&1));
    assert_eq!(p.relay.live_pairs(), 0);
    p.relay.close();

    // An unspent flow on a revoked grant is refused at open.
    let p = setup(
        "revoke-unspent",
        vec![decl("q", peer.addr, &WIDE)],
        &["q"],
        Opts::default(),
    )
    .unwrap();
    p.relay.revoke();
    let (fd, id) = slot(&p, "q");
    assert_eq!(
        refused(&job::open(fd, &Open::of(&id, 0)).unwrap()),
        relay::RELAY_REVOKED
    );
    p.relay.close();

    // Expiry, with nobody acting.
    let peer = UdpPeer::start(true);
    let p = setup(
        "expire",
        vec![decl("q", peer.addr, &WIDE)],
        &["q"],
        Opts {
            ttl_ms: 600,
            ..Opts::default()
        },
    )
    .unwrap();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    job_datagram::send(fd, b"in-time").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"in-time".to_vec()))
    );
    let end = recv_end(fd, Duration::from_secs(3));
    assert_eq!(end_reason(&end), relay::FLOW_EXPIRED);
    job_datagram::send(fd, b"late").unwrap();
    assert_eq!(
        end_reason(&recv(fd, Duration::from_secs(2))),
        relay::RELAY_EXPIRED
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(peer.packets(), vec![b"in-time".to_vec()]);
    p.relay.close();
}

/// Live flows, outbound and inbound, read the grant's expiry as it stands, so a renewal made
/// inside the first window carries each past it. The renewed window is finite and ends them.
#[test]
fn a_live_flow_outlasts_the_first_window_when_renewed() {
    const FIRST_MS: u64 = 1_500;
    let past = |first: u64| {
        while SystemClock.now_ms() <= first + 300 {
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let opts = || Opts {
        ttl_ms: FIRST_MS,
        ..Opts::default()
    };

    let peer = UdpPeer::start(true);
    let p = setup("renewed", vec![decl("q", peer.addr, &WIDE)], &["q"], opts()).unwrap();
    let first = p.relay.expires_unix_ms();
    let (fd, id) = slot(&p, "q");
    assert!(job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    job_datagram::send(fd, b"first-window").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"first-window".to_vec()))
    );
    p.relay.renew(first + 1_500).expect("renew");
    past(first);
    job_datagram::send(fd, b"second-window").unwrap();
    assert_eq!(
        recv(fd, Duration::from_secs(5)),
        Some(FlowFrame::Packet(b"second-window".to_vec()))
    );
    assert!(p.relay.stats().flow_ends.is_empty());
    let end = recv_end(fd, Duration::from_secs(5));
    assert_eq!(end_reason(&end), relay::FLOW_EXPIRED);
    p.relay.close();

    let server = UdpPeer::start(true);
    let r = Inbound::start(
        "in-renewed",
        ingress_decl("in", server.addr.port(), 1, &WIDE),
        opts(),
    );
    let first = r.pairs.relay.expires_unix_ms();
    let client = host_client();
    exchange(&client, r.to, b"first-window");
    r.pairs.relay.renew(first + 1_500).expect("renew");
    past(first);
    exchange(&client, r.to, b"second-window");
    assert_eq!((r.stats().opened, r.ended(relay::FLOW_EXPIRED)), (1, 0));
    wait_until("the renewed window to end the flow", || {
        r.ended(relay::FLOW_EXPIRED) == 1
    });
}

// ---- 5. no descriptor past the agent, no general socket --------------------------

/// The variable that carries the agent's table to [`network_datagrams_relay_agent_helper`].
const AGENT_TABLE: &str = "FASTENV_ND_AGENT_TABLE";

/// Start the relay agent as its own process with the job's ends at `RELAY_FD_BASE..` and no other
/// descriptor but the standard three, as the launcher leaves it. Returns its pid.
///
/// The agent is this test binary started again, never a bare fork of it, as in `vendor_egress.rs`.
/// fastenv-ns forks the agent from its single-threaded PID 1. This process runs many test threads,
/// and a fork copies any lock another thread holds at that moment with no thread left to release
/// it. std takes one such lock whenever a thread starts or exits, so a forked agent's first thread
/// could wait on it forever. The hook below runs between fork and exec and takes no lock.
fn start_relay_agent(job_ends: &[OwnedFd], agent: &AgentSpec) -> u32 {
    const HIGH: RawFd = 256;
    let raws: Vec<RawFd> = job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    // Filled in the child: allocated here, so the hook allocates nothing.
    let mut high: Vec<RawFd> = vec![-1; raws.len()];
    let mut cmd = Command::new(std::env::current_exe().expect("this test binary"));
    cmd.args([
        "--exact",
        "network_datagrams_relay_agent_helper",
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
            // Move every end high first, so a dup2 target does not overwrite
            // a source that has not moved yet.
            for (i, fd) in raws.iter().enumerate() {
                let h = libc::fcntl(*fd, libc::F_DUPFD, HIGH);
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
            // Every descriptor but the standard three and the table closes at exec. Marked, not
            // closed: the spawn's own error pipe lives in one of these ranges until the exec.
            if libc::close_range(
                RELAY_FD_BASE as u32 + high.len() as u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC as i32,
            ) < 0
                || libc::close_range(
                    3,
                    RELAY_FD_BASE as u32 - 1,
                    libc::CLOSE_RANGE_CLOEXEC as i32,
                ) < 0
            {
                return fail();
            }
            Ok(())
        });
    }
    cmd.spawn().expect("start the agent").id()
}

/// The relay agent's own process: not a test. It runs only when [`start_relay_agent`] starts this
/// binary again with the agent's table in [`AGENT_TABLE`].
#[test]
fn network_datagrams_relay_agent_helper() {
    let Ok(table) = std::env::var(AGENT_TABLE) else {
        return;
    };
    let spec = AgentSpec::parse(&table).expect("the agent's table");
    let code = relay::agent::run(&spec);
    // SAFETY: the agent is done; nothing else of this process runs.
    unsafe { libc::_exit(code) };
}

/// The socket inodes a process holds above the standard three descriptors.
fn socket_inodes(pid: u32) -> Vec<String> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|it| {
            it.filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .parse::<i32>()
                        .is_ok_and(|n| n > 2)
                })
                .filter_map(|e| std::fs::read_link(e.path()).ok())
                .filter_map(|l| {
                    let s = l.to_string_lossy().to_string();
                    s.strip_prefix("socket:[")
                        .and_then(|r| r.strip_suffix(']'))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Rows of /proc/net/udp as (local, remote, inode), hex as the kernel prints.
fn udp_rows() -> Vec<(String, String, String)> {
    std::fs::read_to_string("/proc/net/udp")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 9).then(|| (f[1].to_owned(), f[2].to_owned(), f[9].to_owned()))
        })
        .collect()
}

fn hex_loopback(port: u16) -> String {
    format!("0100007F:{port:04X}")
}

/// The real agent carries a flow from a client socket in the job to the peer
/// and back. It holds only the job's end of the pair and one UDP socket bound
/// to the declared loopback port; no descriptor travels on the pair; the
/// daemon's one socket is connected to the declared peer; and nothing asked
/// the resolver.
#[test]
fn no_flow_descriptor_reaches_the_job_and_no_general_udp_socket_route_or_resolver_is_opened() {
    let peer = UdpPeer::start(true);
    let resolver = Arc::new(CountingResolver::default());
    let d = decl("q", peer.addr, &WIDE);
    let listen = d.listen_port.unwrap();
    let mut p = setup(
        "fds",
        vec![d],
        &["q"],
        Opts {
            resolver: resolver.clone(),
            ..Opts::default()
        },
    )
    .unwrap();
    for e in &p.job_ends {
        assert_eq!(job::control_messages_waiting(e.as_raw_fd()).unwrap(), 0);
    }
    let ends = std::mem::take(&mut p.job_ends);
    let agent = start_relay_agent(&ends, &p.agent);
    drop(ends);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !udp_rows()
        .iter()
        .any(|(l, _, _)| l == &hex_loopback(listen))
    {
        assert!(Instant::now() < deadline, "the agent never bound its port");
        std::thread::sleep(Duration::from_millis(20));
    }

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen);
    let mut buf = [0u8; 2_048];
    for i in 0..3u8 {
        client.send_to(&[b'w', i], to).unwrap();
        let (n, from) = client
            .recv_from(&mut buf)
            .expect("the echo through the agent");
        assert_eq!((&buf[..n], from), (&[b'w', i][..], to));
    }
    // A second local sender is not the flow's job-side peer and is dropped.
    let other = UdpSocket::bind("127.0.0.1:0").unwrap();
    other.send_to(b"second-sender", to).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(peer.packets().iter().all(|p| p != b"second-sender"));

    // The agent holds the pair and the one declared UDP listener, nothing else.
    let inodes = socket_inodes(agent);
    let rows = udp_rows();
    let agent_udp: Vec<_> = rows.iter().filter(|(_, _, i)| inodes.contains(i)).collect();
    assert_eq!(
        agent_udp.len(),
        1,
        "the agent holds one UDP socket: {agent_udp:?}"
    );
    assert_eq!(agent_udp[0].0, hex_loopback(listen));
    assert_eq!(
        inodes.len(),
        1 + p.agent.fd_count(),
        "the agent's sockets: {inodes:?}"
    );

    // The daemon's flow socket is connected to the declared peer.
    let flow_port = peer.senders()[0].port();
    let daemon_row = rows
        .iter()
        .find(|(l, _, _)| l == &hex_loopback(flow_port))
        .expect("the daemon's flow socket");
    assert_eq!(
        daemon_row.1,
        hex_loopback(peer.addr.port()),
        "connected to the peer"
    );
    assert_eq!(
        resolver.0.load(Ordering::SeqCst),
        0,
        "the datagram path resolves nothing"
    );

    p.relay.close();
    // SAFETY: a kill and a reap of the exact pid this test started.
    unsafe {
        libc::kill(agent as i32, libc::SIGKILL);
        libc::waitpid(agent as i32, std::ptr::null_mut(), 0);
    }
}

// ---- defeat runs -------------------------------------------------------------

/// With the destination binding removed (`relay::Defeat::CallerDestination`),
/// the job names the canary in its open frame and the planted secret reaches
/// it. Undefeated the same frame is refused and the canary hears nothing.
#[test]
fn defeat_run_without_destination_binding_a_caller_chosen_peer_reaches_the_canary() {
    let peer = UdpPeer::start(true);
    let run = |defeat: relay::Defeat, tag: &str| -> (String, Vec<Vec<u8>>) {
        let canary = UdpPeer::start(false);
        let p = setup(
            tag,
            vec![decl("q", peer.addr, &WIDE)],
            &["q"],
            Opts {
                defeat,
                ..Opts::default()
            },
        )
        .unwrap();
        let (fd, id) = slot(&p, "q");
        let mut frame = Open::of(&id, 0);
        frame.host = Some(canary.addr.ip().to_string());
        frame.port = Some(canary.addr.port());
        let reply = job::open(fd, &frame).unwrap();
        if reply.ok {
            job_datagram::send(fd, CANARY_SECRET).unwrap();
            canary.wait_for(1, Duration::from_secs(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        p.relay.close();
        (refused(&reply), canary.packets())
    };
    let (reason, heard) = run(relay::Defeat::None, "bind-on");
    assert_eq!(reason, relay::CALLER_DESTINATION_REFUSED);
    assert!(heard.is_empty());
    let (reason, heard) = run(relay::Defeat::CallerDestination, "bind-off");
    assert_eq!(reason, "not refused");
    assert_eq!(
        heard,
        vec![CANARY_SECRET.to_vec()],
        "the defeat reached the canary"
    );
}

/// With the flow budget removed (`relay::Defeat::NoFlowBudget`) the budget
/// check that passes undefeated fails: an oversized packet, packets past the
/// count and an idle flow all go through.
#[test]
fn defeat_run_without_a_flow_budget_the_budget_check_fails() {
    let v = budget_violations("defeat", relay::Defeat::NoFlowBudget);
    assert!(
        v.iter().any(|s| s.contains("max_packet_bytes")),
        "the size bound still held: {v:?}"
    );
    assert!(
        v.iter().any(|s| s.contains("bounded at 4")),
        "the count still held: {v:?}"
    );
    assert!(
        v.iter().any(|s| s.contains("idle")),
        "the idle bound still held: {v:?}"
    );
}

// ---- datagram ingress: host loopback into the job ------------------------------

/// A `datagram_ingress` declaration: host loopback `listen` into the job's UDP port.
fn ingress_decl(name: &str, job_port: u16, max_flows: u32, b: &Bounds) -> Declared {
    Declared {
        name: name.to_owned(),
        class: Class::DatagramIngress,
        protocol: "quic".to_owned(),
        listen_port: Some(free_udp_port()),
        to: Target::JobDatagram {
            port: job_port,
            max_packet_bytes: b.max_packet_bytes,
            max_packets: b.max_packets,
            idle_timeout_ms: b.idle_timeout_ms,
            max_flows,
        },
        slots: max_flows,
        max_connections: None,
        max_buffer_bytes: 64 << 10,
        health_paths: vec![],
    }
}

/// A relay serving one datagram ingress, with the real agent as its own process holding the job's
/// ends, as the fixture launcher leaves them. The agent shares the host's network namespace, so the
/// "job's" port is a loopback port of this host.
struct Inbound {
    pairs: Pairs,
    /// The host address clients send to.
    to: SocketAddr,
    agent: u32,
}

impl Inbound {
    fn start(tag: &str, d: Declared, o: Opts) -> Inbound {
        let name = d.name.clone();
        let mut pairs = setup(tag, vec![d], &[&name], o).unwrap();
        let to = pairs.relay.ingress_addrs()[&name];
        let ends = std::mem::take(&mut pairs.job_ends);
        let agent = start_relay_agent(&ends, &pairs.agent);
        drop(ends);
        Inbound { pairs, to, agent }
    }

    fn stats(&self) -> relay::Stats {
        self.pairs.relay.stats()
    }

    fn dropped(&self, why: &str) -> u64 {
        self.stats().packets_dropped.get(why).copied().unwrap_or(0)
    }

    fn ended(&self, why: &str) -> u64 {
        self.stats().flow_ends.get(why).copied().unwrap_or(0)
    }
}

impl Drop for Inbound {
    fn drop(&mut self) {
        self.pairs.relay.close();
        // SAFETY: a kill and a reap of the exact pid this test started.
        unsafe {
            libc::kill(self.agent as i32, libc::SIGKILL);
            libc::waitpid(self.agent as i32, std::ptr::null_mut(), 0);
        }
    }
}

/// A host client: one UDP socket, so one source address.
fn host_client() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// The next packet a client receives within `within`, with its source.
fn client_recv(c: &UdpSocket, within: Duration) -> Option<(Vec<u8>, SocketAddr)> {
    c.set_read_timeout(Some(within)).unwrap();
    let mut buf = [0u8; 4_096];
    c.recv_from(&mut buf)
        .ok()
        .map(|(n, from)| (buf[..n].to_vec(), from))
}

/// Send `packet` and require its echo back from the declared host address.
fn exchange(c: &UdpSocket, to: SocketAddr, packet: &[u8]) {
    c.send_to(packet, to).unwrap();
    assert_eq!(
        client_recv(c, Duration::from_secs(5)),
        Some((packet.to_vec(), to)),
        "{}",
        String::from_utf8_lossy(packet)
    );
}

fn wait_until(what: &str, done: impl FnMut() -> bool) {
    wait_within(Duration::from_secs(10), what, done);
}

fn wait_within(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn distinct(addrs: &[SocketAddr]) -> BTreeSet<SocketAddr> {
    addrs.iter().copied().collect()
}

/// Three host clients each hold a flow to an echo server on the job's UDP port: each reply reaches
/// its own client only, and the server sees one source port per client.
#[test]
fn three_clients_reach_a_job_udp_server_as_three_flows() {
    let server = UdpPeer::start(true);
    let r = Inbound::start(
        "in-three",
        ingress_decl("in", server.addr.port(), 3, &WIDE),
        Opts::default(),
    );
    let clients = [host_client(), host_client(), host_client()];
    for round in 0..3 {
        // All three send before any of them reads, so a crossed reply has somewhere to land.
        for (i, c) in clients.iter().enumerate() {
            c.send_to(format!("client-{i}-{round}").as_bytes(), r.to)
                .unwrap();
        }
        for (i, c) in clients.iter().enumerate() {
            assert_eq!(
                client_recv(c, Duration::from_secs(5)),
                Some((format!("client-{i}-{round}").into_bytes(), r.to))
            );
        }
    }
    for c in &clients {
        assert_eq!(client_recv(c, Duration::from_millis(200)), None);
    }
    assert_eq!(server.packets().len(), 9);
    let sources = distinct(&server.senders());
    assert_eq!(sources.len(), 3, "one source port per client: {sources:?}");
    // Each client's packets kept one source port for the whole flow.
    for i in 0..3 {
        let mine: Vec<SocketAddr> = server
            .record
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p.starts_with(format!("client-{i}-").as_bytes()))
            .map(|(a, _)| *a)
            .collect();
        assert_eq!(distinct(&mine).len(), 1, "client {i}: {mine:?}");
    }
    let st = r.stats();
    assert_eq!((st.opened, st.live), (3, 3), "{st:?}");
    assert_eq!((st.packets_to_job, st.packets_to_destination), (9, 9));
    assert_eq!(r.pairs.relay.live_pairs(), 3);
}

/// With `max_flows` 2 a third client gets no answer and is counted `flows-busy`. Once one flow ends
/// `flow-idle`, its pair carries the third client's next packet.
#[test]
fn a_flow_past_max_flows_waits_for_an_ended_flow() {
    let server = UdpPeer::start(true);
    let idle = Bounds {
        idle_timeout_ms: 1_000,
        ..WIDE
    };
    let r = Inbound::start(
        "in-busy",
        ingress_decl("in", server.addr.port(), 2, &idle),
        Opts::default(),
    );
    let (a, b, c) = (host_client(), host_client(), host_client());
    exchange(&a, r.to, b"a-1");
    exchange(&b, r.to, b"b-1");
    c.send_to(b"c-refused", r.to).unwrap();
    assert_eq!(client_recv(&c, Duration::from_millis(300)), None);
    assert_eq!(r.dropped(relay::FLOWS_BUSY), 1);
    assert_eq!(distinct(&server.senders()).len(), 2);

    // `a` goes quiet and `b` keeps talking, so exactly `a`'s flow ends.
    wait_until("one idle flow", || {
        exchange(&b, r.to, b"b-keep");
        std::thread::sleep(Duration::from_millis(50));
        r.ended(relay::FLOW_IDLE) == 1
    });
    // `b`'s packets were never counted busy, only `c`'s refused one.
    assert_eq!(r.dropped(relay::FLOWS_BUSY), 1);
    send_to_a_new_flow(&r, &server, &c, b"c-carried");
    assert_eq!(
        client_recv(&c, Duration::from_secs(5)),
        Some((b"c-carried".to_vec(), r.to))
    );
    exchange(&b, r.to, b"b-after");
    assert_eq!(r.ended(relay::FLOW_IDLE), 1);
    assert!(!server.packets().iter().any(|p| p == b"c-refused"));
    assert_eq!(
        distinct(&server.senders()).len(),
        3,
        "a new flow, a new port"
    );
}

/// A flow that spends its packets ends by name, its pair takes the next new flow, and a reply the
/// job sends late to the ended flow reaches no later client.
#[test]
fn a_spent_flow_gives_its_pair_to_the_next_flow_and_nothing_of_it_crosses() {
    let server = UdpPeer::start(false);
    let two = Bounds {
        max_packets: 2,
        ..WIDE
    };
    let r = Inbound::start(
        "in-spent",
        ingress_decl("in", server.addr.port(), 1, &two),
        Opts::default(),
    );
    let (a, b) = (host_client(), host_client());
    a.send_to(b"a-1", r.to).unwrap();
    a.send_to(b"a-2", r.to).unwrap();
    assert!(server.wait_for(2, Duration::from_secs(5)));
    a.send_to(b"a-3", r.to).unwrap();
    wait_until("the spent flow to end", || {
        r.ended(relay::FLOW_PACKETS_EXHAUSTED) == 1
    });
    let old = server.senders()[0];
    server.sock.send_to(b"late-for-a", old).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    send_to_a_new_flow(&r, &server, &b, b"b-1");
    assert_eq!(server.packets()[2], b"b-1".to_vec());
    let new = server.senders()[2];
    assert_ne!(old, new, "the next flow has its own socket");
    server.sock.send_to(b"for-b", new).unwrap();
    assert_eq!(
        client_recv(&b, Duration::from_secs(5)),
        Some((b"for-b".to_vec(), r.to))
    );
    assert_eq!(client_recv(&a, Duration::from_millis(200)), None);
}

/// Send `packet` from a client whose flow has ended until its one pair takes it. The agent gives the
/// pair back only when it answers the end frame, and a packet that arrives before that is counted
/// `flows-busy`: every send is delivered or counted, never both and never neither.
fn send_to_a_new_flow(r: &Inbound, server: &UdpPeer, c: &UdpSocket, packet: &[u8]) {
    let seen = server.packets().len();
    wait_until("the next flow to carry the packet", || {
        let busy = r.dropped(relay::FLOWS_BUSY);
        c.send_to(packet, r.to).unwrap();
        wait_until("the packet to be carried or counted", || {
            server.packets().len() > seen || r.dropped(relay::FLOWS_BUSY) > busy
        });
        server.packets().len() > seen
    });
}

/// A flow expires while its client still sends, and the next packet follows the rule for the reason.
/// After `flow-idle` the client's next packet opens a new flow, with a job socket of its own. After
/// the grant's lease (`flow-expired`) every later packet is dropped, counted `flow-expired` and
/// never reaches the job. In both, a reply the job sends to the old flow reaches nobody.
#[test]
fn an_expired_flow_is_ended_and_the_next_packet_follows_the_rule() {
    // Idle: one pair, so the new flow takes the pair the old one held.
    let server = UdpPeer::start(false);
    let idle = Bounds {
        idle_timeout_ms: 1_000,
        ..WIDE
    };
    let r = Inbound::start(
        "in-idle-expiry",
        ingress_decl("in", server.addr.port(), 1, &idle),
        Opts::default(),
    );
    let client = host_client();
    client.send_to(b"first", r.to).unwrap();
    assert!(server.wait_for(1, Duration::from_secs(5)));
    let old = server.senders()[0];
    wait_until("the idle flow to end", || r.ended(relay::FLOW_IDLE) == 1);
    assert_eq!((r.stats().live, r.pairs.relay.live_pairs()), (0, 0));
    server.sock.send_to(b"late-before", old).unwrap();
    assert_eq!(client_recv(&client, Duration::from_millis(200)), None);

    send_to_a_new_flow(&r, &server, &client, b"second");
    assert_eq!(
        server.packets(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );
    let new = server.senders()[1];
    assert_ne!(old, new, "the next flow has its own socket");
    assert_eq!(r.stats().opened, 2);
    // The old flow's reply goes first, so it would arrive first if it were carried.
    server.sock.send_to(b"late-after", old).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    server.sock.send_to(b"for-the-new-flow", new).unwrap();
    assert_eq!(
        client_recv(&client, Duration::from_secs(5)),
        Some((b"for-the-new-flow".to_vec(), r.to))
    );
    assert_eq!(client_recv(&client, Duration::from_millis(200)), None);
    drop(r);

    // Lease: the grant expires under a client that never stops sending.
    let server = UdpPeer::start(false);
    let r = Inbound::start(
        "in-lease-expiry",
        ingress_decl("in", server.addr.port(), 2, &WIDE),
        Opts {
            ttl_ms: 3_000,
            ..Opts::default()
        },
    );
    let client = host_client();
    client.send_to(b"in-lease", r.to).unwrap();
    assert!(server.wait_for(1, Duration::from_secs(5)));
    let old = server.senders()[0];
    server.sock.send_to(b"in-lease-reply", old).unwrap();
    assert_eq!(
        client_recv(&client, Duration::from_secs(5)),
        Some((b"in-lease-reply".to_vec(), r.to))
    );
    let mut sent = 1; // `in-lease`
    wait_until("the lease to end the flow", || {
        client.send_to(b"still-sending", r.to).unwrap();
        sent += 1;
        std::thread::sleep(Duration::from_millis(50));
        r.ended(relay::FLOW_EXPIRED) == 1
    });
    // Every packet sent so far is carried or counted before the next ones are counted.
    wait_until("the packets sent around the expiry to be handled", || {
        r.stats().packets_to_job + r.dropped(relay::FLOW_EXPIRED) == sent
    });
    let dropped = r.dropped(relay::FLOW_EXPIRED);
    // The old client, and one that never had a flow although a pair is free.
    let newcomer = host_client();
    for c in [&client, &newcomer] {
        c.send_to(b"after-lease", r.to).unwrap();
    }
    wait_until("both later packets to be counted", || {
        r.dropped(relay::FLOW_EXPIRED) >= dropped + 2
    });
    assert_eq!(r.dropped(relay::FLOW_EXPIRED), dropped + 2);
    server.sock.send_to(b"late-after-lease", old).unwrap();
    for c in [&client, &newcomer] {
        assert_eq!(client_recv(c, Duration::from_millis(200)), None);
    }
    assert!(!server.packets().iter().any(|p| p == b"after-lease"));
    assert_eq!(distinct(&server.senders()), BTreeSet::from([old]));
    let st = r.stats();
    assert_eq!((st.opened, st.live), (1, 0), "{st:?}");
    assert_eq!(r.ended(relay::FLOW_IDLE), 0);
}

/// Revocation ends every live flow, and the next packet from any client, old or new, is dropped,
/// counted `flow-revoked` and never reaches the job.
#[test]
fn revocation_ends_every_inbound_flow() {
    let server = UdpPeer::start(true);
    let r = Inbound::start(
        "in-revoke",
        ingress_decl("in", server.addr.port(), 4, &WIDE),
        Opts::default(),
    );
    let live = [host_client(), host_client(), host_client()];
    for (i, c) in live.iter().enumerate() {
        exchange(c, r.to, format!("before-{i}").as_bytes());
    }
    assert_eq!(r.pairs.relay.live_pairs(), 3);
    r.pairs.relay.revoke();
    wait_until("every flow to end", || r.ended(relay::FLOW_REVOKED) == 3);
    assert_eq!(r.pairs.relay.live_pairs(), 0);
    assert_eq!(r.stats().live, 0);
    // The three old clients and one that never had a flow.
    let newcomer = host_client();
    let all: Vec<&UdpSocket> = live.iter().chain([&newcomer]).collect();
    for c in &all {
        c.send_to(b"after-revocation", r.to).unwrap();
    }
    wait_until("the drops to be counted", || {
        r.dropped(relay::FLOW_REVOKED) == 4
    });
    for c in &all {
        assert_eq!(client_recv(c, Duration::from_millis(100)), None);
    }
    assert!(!server.packets().iter().any(|p| p == b"after-revocation"));
    assert_eq!(server.packets().len(), 3);
}

/// A packet over `max_packet_bytes` is dropped whole in both directions and counted
/// `flow-packet-too-large`, and the flow goes on carrying packets within the bound.
#[test]
fn an_oversized_packet_is_dropped_both_ways_and_the_inbound_flow_goes_on() {
    let server = UdpPeer::start(false);
    let narrow = Bounds {
        max_packet_bytes: 1_200,
        ..WIDE
    };
    let r = Inbound::start(
        "in-size",
        ingress_decl("in", server.addr.port(), 1, &narrow),
        Opts::default(),
    );
    let client = host_client();
    let full = vec![b'f'; 1_200];
    client.send_to(&full, r.to).unwrap();
    assert!(server.wait_for(1, Duration::from_secs(5)));
    let flow = server.senders()[0];

    // Host to job: one byte over.
    client.send_to(&[b'h'; 1_201], r.to).unwrap();
    wait_until("the oversized host packet to be counted", || {
        r.dropped(relay::FLOW_PACKET_TOO_LARGE) == 1
    });
    // Job to host: one byte over.
    server.sock.send_to(&[b'j'; 1_201], flow).unwrap();
    wait_until("the oversized job reply to be counted", || {
        r.dropped(relay::FLOW_PACKET_TOO_LARGE) == 2
    });
    assert_eq!(client_recv(&client, Duration::from_millis(200)), None);

    // The same flow still carries both ways.
    client.send_to(b"normal", r.to).unwrap();
    assert!(server.wait_for(2, Duration::from_secs(5)));
    server.sock.send_to(&full, flow).unwrap();
    assert_eq!(
        client_recv(&client, Duration::from_secs(5)),
        Some((full.clone(), r.to))
    );
    assert_eq!(server.packets(), vec![full, b"normal".to_vec()]);
    assert_eq!(server.senders()[1], flow);
    assert_eq!(r.dropped(relay::FLOW_PACKET_TOO_LARGE), 2);
    let st = r.stats();
    assert_eq!((st.opened, st.live), (1, 1), "{st:?}");
}

/// A pair the agent does not read holds no more than the endpoint's buffer past what the socket
/// takes: later packets are dropped and counted `flow-pair-full`, and every frame on the pair is
/// whole. The test holds the job's end itself and reads nothing until the pair is full.
#[test]
fn a_full_pair_drops_whole_packets_and_counts_them() {
    let d = ingress_decl("in", 9, 1, &WIDE);
    let p = setup("in-full", vec![d], &["in"], Opts::default()).unwrap();
    let to = p.relay.ingress_addrs()["in"];
    let client = host_client();
    let packet = vec![b'p'; 1_200];
    let full = || {
        let dropped = p.relay.stats().packets_dropped;
        dropped.get(relay::FLOW_PAIR_FULL).copied().unwrap_or(0)
    };
    wait_until("the pair to fill", || {
        client.send_to(&packet, to).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        full() > 0
    });

    // Read what the daemon wrote: the open frame, then whole packets only.
    let fd = p.job_ends[0].as_raw_fd();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 65_536];
    while job::recv(fd, &mut chunk, Duration::from_millis(300))
        .map(|n| bytes.extend_from_slice(&chunk[..n]))
        .is_ok()
    {}
    let mut frames = Vec::new();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let len = u16::from_be_bytes([rest[1], rest[2]]) as usize;
        frames.push((rest[0], &rest[3..3 + len]));
        rest = &rest[3 + len..];
    }
    assert!(frames.len() > 1, "{} frames", frames.len());
    assert_eq!(frames[0].0, 2, "the open frame comes first");
    assert!(frames[1..]
        .iter()
        .all(|(kind, body)| *kind == 0 && *body == &packet[..]));
    assert_eq!(p.relay.stats().live, 1, "the flow goes on");
    p.relay.close();
}

/// A job whose agent is gone ends its live flow `flow-job-closed`, counted as a gone agent, and a
/// later packet is carried nowhere.
#[test]
fn a_gone_agent_ends_its_inbound_flow_as_job_closed() {
    let server = UdpPeer::start(true);
    let r = Inbound::start(
        "in-gone",
        ingress_decl("in", server.addr.port(), 1, &WIDE),
        Opts::default(),
    );
    let client = host_client();
    exchange(&client, r.to, b"before");
    // SAFETY: a kill of the exact pid this test started. `Inbound`'s drop reaps it.
    unsafe { libc::kill(r.agent as i32, libc::SIGKILL) };
    wait_until("the flow to end", || r.ended(relay::FLOW_JOB_CLOSED) == 1);
    assert_eq!(r.stats().live, 0);
    assert_eq!(r.pairs.relay.live_pairs(), 0);
    assert_eq!(r.pairs.relay.agent_gone(), 1);
    client.send_to(b"after", r.to).unwrap();
    wait_until("the later packet to be counted", || {
        r.dropped(relay::FLOWS_BUSY) == 1
    });
    assert_eq!(client_recv(&client, Duration::from_millis(200)), None);
    assert_eq!(server.packets(), vec![b"before".to_vec()]);
}

// ---- datagram ingress: the launcher feature ------------------------------------

/// A launcher that answers whether it serves the class, as the test says at that moment, and counts
/// every job it is asked to start. It starts none.
struct FeatureLauncher {
    serves: Arc<AtomicBool>,
    prepared: Arc<AtomicU64>,
}

impl fastenv::launcher::barrier::HoldLauncher for FeatureLauncher {
    fn name(&self) -> String {
        "feature-launcher".into()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        (tag.to_owned(), PathBuf::from(tag))
    }
    fn prepare(
        &self,
        _argv: &[String],
        _barrier: OwnedFd,
    ) -> std::io::Result<fastenv::launcher::barrier::Held> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("this launcher starts no job"))
    }
    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        _job_ends: Vec<OwnedFd>,
        _agent: &AgentSpec,
    ) -> std::io::Result<fastenv::launcher::barrier::Held> {
        self.prepare(argv, barrier)
    }
    fn serves_datagram_ingress(&self) -> bool {
        self.serves.load(Ordering::SeqCst)
    }
}

/// A server whose launcher does not list `relay-datagram-ingress` advertises no such endpoint and
/// refuses a `create` and a `replace` that name one as unsupported, by name. A `prepare` of a spec
/// created while the launcher listed it is refused the same way once it no longer does. No job is
/// started in any of these. A launcher that lists it is advertised and is asked to start the job.
#[test]
fn a_launcher_without_datagram_ingress_is_refused_by_name() {
    use fastenv::backend::Mutation;
    use fastenv::socket_grant::{Enrollment, Grant, Peer};
    use fastenv::wire_server;
    use std::io::{BufRead, BufReader, Write};

    assert!(fastenv::ns::FEATURES
        .split_whitespace()
        .any(|f| f == "relay-datagram-ingress"));
    let boot = fastenv::launcher::barrier::host_boot_id().unwrap();
    for listed in [false, true] {
        let serves = Arc::new(AtomicBool::new(listed));
        let prepared = Arc::new(AtomicU64::new(0));
        let tmp = tmpdir("feature");
        let dir = tmp.path();
        let host = fastenv::wire_server::fixture::Host::new(&dir.join("host")).expect("host");
        let mut cfg = wire_server::Config::new(
            dir.join("state"),
            &boot,
            host.cgroup_root().to_path_buf(),
            &host.reported_root(),
        );
        cfg.relay = Some(Arc::new(
            Declarations::load(vec![ingress_decl("queue-in", 7_443, 2, &WIDE)]).unwrap(),
        ));
        let server = wire_server::Server::open(
            cfg,
            Arc::new(FeatureLauncher {
                serves: Arc::clone(&serves),
                prepared: Arc::clone(&prepared),
            }),
            Box::new(host.probe()),
        )
        .expect("open the server");
        assert_eq!(
            server.capabilities().ingress_endpoints,
            if listed {
                vec!["queue-in".to_owned()]
            } else {
                Vec::new()
            }
        );
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let pid = std::process::id();
        let seen = fastenv::recovery::observe_proc(std::path::Path::new("/proc"), pid)
            .unwrap()
            .unwrap();
        let peer = Peer {
            uid,
            pid,
            start_time: seen.start_time,
            cgroup: seen.cgroup,
        };
        server
            .authority()
            .enroll(Enrollment::controller("caller", &peer, &boot))
            .expect("enroll");
        let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
        let digest = format!("sha256:{}", "d".repeat(64));
        let grant = Grant {
            ops: set(&["capabilities", "create", "replace", "prepare"]),
            deployments: set(&["shop"]),
            services: set(&["queue"]),
            replica_families: Default::default(),
            images: set(&[&digest]),
            endpoints: set(&["queue-in"]),
            mounts: BTreeSet::new(),
            tiers: set(&["grant"]),
            profiles: set(&["native-worker"]),
            ceilings: [
                ("memory_bytes", 1u64 << 40),
                ("cpus", 8_000),
                ("pids", 4_096),
                ("disk_bytes", 1 << 40),
                ("wall_clock_secs", 86_400),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
            mutation_budget: None,
        };
        let token = server
            .authority()
            .issue_root("caller", "job-ingress", grant, None, None)
            .expect("a token");
        // Named through the open directory, so the path stays under the unix socket limit however
        // long HOME is.
        let held = std::fs::File::open(dir).expect("the directory");
        let sock = PathBuf::from(format!("/proc/self/fd/{}/s", held.as_raw_fd()));
        let listener = fastenv::service::bind(&sock).expect("bind");
        let serving = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = serving.serve(listener);
        });
        let spec = wire_spec(&digest, &["/bin/true"], &[], &["queue-in"]);
        // One request on a connection of its own, and its reply.
        let ask = |n: u32, generation: Option<u64>, body: Mutation| -> serde_json::Value {
            let request = serde_json::json!({
                "protocol": 1,
                "session": "00000000-0000-4000-8000-000000000001",
                "request": format!("00000000-0000-4000-8000-{n:012}"),
                "scope": {"deployment_id": "shop", "service_id": "queue"},
                "expected_generation": generation,
                "body": serde_json::to_value(body).unwrap(),
                "token": token.token.expose(),
            });
            let stream = std::os::unix::net::UnixStream::connect(&sock).expect("connect");
            let mut w = stream.try_clone().unwrap();
            writeln!(w, "{request}").unwrap();
            let mut line = String::new();
            BufReader::new(stream)
                .read_line(&mut line)
                .expect("a reply");
            serde_json::from_str(&line).unwrap()
        };
        let unsupported =
            "endpoint \"queue-in\" is unsupported: it is a datagram_ingress endpoint \
                           and launcher feature-launcher does not list relay-datagram-ingress";
        let refused_by_name = |reply: serde_json::Value| {
            let r = &reply["error"]["refusal"];
            assert_eq!(r["field"], "network.ingress", "{reply}");
            assert_eq!(r["missing_capability"], "relay-datagram-ingress", "{reply}");
            assert_eq!(r["reason"], unsupported, "{reply}");
        };
        let create = ask(1, None, Mutation::Create { spec: spec.clone() });
        if listed {
            assert_eq!(create["ok"], serde_json::json!(true), "{create}");
            // The installed launcher changes under the created spec.
            serves.store(false, Ordering::SeqCst);
            refused_by_name(ask(2, Some(1), Mutation::Prepare));
            assert_eq!(prepared.load(Ordering::SeqCst), 0);
            // The control: with the feature listed, the same spec reaches the launcher.
            serves.store(true, Ordering::SeqCst);
            let reply = ask(3, Some(1), Mutation::Prepare);
            assert_eq!(prepared.load(Ordering::SeqCst), 1, "{reply}");
        } else {
            refused_by_name(create);
            refused_by_name(ask(4, None, Mutation::Replace { spec }));
            assert_eq!(prepared.load(Ordering::SeqCst), 0);
        }
    }
}

/// A bounded spec for a job of the version 1 server.
fn wire_spec(
    digest: &str,
    command: &[&str],
    egress: &[&str],
    ingress: &[&str],
) -> fastenv::backend::ServiceSpec {
    use fastenv::backend::{Credentials, ImageRef, Limits, NetworkSpec, ServiceSpec};
    ServiceSpec {
        image: ImageRef {
            repository: "acme/queue".into(),
            digest: digest.to_owned(),
        },
        command: command.iter().map(|s| s.to_string()).collect(),
        env: Default::default(),
        network: NetworkSpec {
            egress: egress.iter().map(|s| s.to_string()).collect(),
            ingress: ingress.iter().map(|s| s.to_string()).collect(),
        },
        limits: Limits {
            memory_bytes: Some(1 << 28),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(0),
        },
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

// ---- datagram ingress: defeat runs ----------------------------------------------

/// A QUIC server on loopback that answers one stream per request, and the roots that trust it.
/// Real QUIC and real TLS (`quinn`, `rustls`); `runtime` drives it.
fn quic_server(
    runtime: &tokio::runtime::Runtime,
) -> (SocketAddr, quinn::ClientConfig, quinn::Endpoint) {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let signed = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = signed.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der()));
    let server = quinn::ServerConfig::with_single_cert(vec![cert.clone()], key).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let client = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    let endpoint = runtime.block_on(async {
        quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap()
    });
    let accepting = endpoint.clone();
    runtime.spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let Ok(body) = recv.read_to_end(1 << 10).await else {
                        return;
                    };
                    let _ = send.write_all(&body).await;
                    let _ = send.finish();
                }
            });
        }
    });
    (endpoint.local_addr().unwrap(), client, endpoint)
}

/// How long one QUIC handshake and request may take on loopback.
const QUIC_WITHIN: Duration = Duration::from_secs(4);

/// One QUIC client of its own socket: a handshake, then one request. The connection is returned so
/// that its flow stays in use while the next client connects.
fn quic_call(
    runtime: &tokio::runtime::Runtime,
    to: SocketAddr,
    config: &quinn::ClientConfig,
    body: &[u8],
) -> Result<(quinn::Endpoint, quinn::Connection), String> {
    runtime.block_on(async {
        let mut endpoint =
            quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).map_err(|e| e.to_string())?;
        endpoint.set_default_client_config(config.clone());
        let connecting = endpoint
            .connect(to, "localhost")
            .map_err(|e| e.to_string())?;
        let conn = tokio::time::timeout(QUIC_WITHIN, connecting)
            .await
            .map_err(|_| "handshake timed out".to_owned())?
            .map_err(|e| format!("handshake: {e}"))?;
        let answered = tokio::time::timeout(QUIC_WITHIN, async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(body).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            recv.read_to_end(1 << 10).await.map_err(|e| e.to_string())
        })
        .await
        .map_err(|_| "request timed out".to_owned())??;
        if answered != body {
            return Err(format!("a wrong answer: {answered:?}"));
        }
        Ok((endpoint, conn))
    })
}

/// Two QUIC clients through one datagram ingress under `defeat`: whether each completed a
/// handshake and a request.
fn two_quic_clients(tag: &str, defeat: relay::Defeat) -> (Result<(), String>, Result<(), String>) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (server, config, _endpoint) = quic_server(&runtime);
    let wide = Bounds {
        max_packet_bytes: 1_500,
        ..WIDE
    };
    let r = Inbound::start(
        tag,
        ingress_decl("in", server.port(), 2, &wide),
        Opts {
            defeat,
            ..Opts::default()
        },
    );
    let first = quic_call(&runtime, r.to, &config, b"claim-1");
    let second = quic_call(&runtime, r.to, &config, b"claim-2");
    assert_eq!(r.stats().opened, 2, "each client is a flow");
    (first.map(|_| ()), second.map(|_| ()))
}

/// With one job socket for every flow (`relay::Defeat::OneJobSocket`, which acts in the agent) the
/// second QUIC client's handshake fails: its replies cannot be told from the first client's. With
/// a socket for each flow both clients complete a handshake and a request.
#[test]
fn defeat_run_one_job_socket_for_every_flow_breaks_the_second_handshake() {
    assert_eq!(
        two_quic_clients("quic-flows", relay::Defeat::None),
        (Ok(()), Ok(()))
    );
    let (first, second) = two_quic_clients("quic-one-socket", relay::Defeat::OneJobSocket);
    assert_eq!(first, Ok(()), "the first client holds the one socket");
    assert_eq!(second, Err("handshake timed out".to_owned()));
}

/// A TCP listener on the job's port number accepts, and nothing answers QUIC there. That reach,
/// offered as the QUIC result, is refused by `judge`.
#[test]
fn defeat_run_a_tcp_connect_to_the_job_port_is_refused_as_a_quic_result() {
    use fastenv::protocol_compat::{
        judge, Disposition, Evidence, Need, Protocol, TCP_IS_NOT_DATAGRAM,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let job_port = listener.local_addr().unwrap().port();
    let r = Inbound::start(
        "in-tcp",
        ingress_decl("in", job_port, 1, &WIDE),
        Opts::default(),
    );
    let client = host_client();
    client.send_to(&[0u8; 1_200], r.to).unwrap();
    assert_eq!(client_recv(&client, Duration::from_millis(500)), None);
    let job = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), job_port);
    std::net::TcpStream::connect_timeout(&job, Duration::from_secs(2))
        .expect("the TCP port is reachable");
    let need = Need {
        workload: "melt-queue-api-in-job",
        protocol: Protocol::Quic,
        endpoint: "a datagram_ingress endpoint into the job",
        user: "a host client of the app's queue API",
        source: "crates/fastenv/docs/service-seam.md (the datagram class)",
        topology: None,
    };
    assert_eq!(
        judge(&need, &Evidence::TcpConnect { port: job_port }),
        Disposition::Refused {
            reason: TCP_IS_NOT_DATAGRAM.to_owned()
        }
    );
}

// ---- datagram ingress: the grant-tier run ----------------------------------------

/// What the grant-tier run needs, each named. `false` has printed `not run:` and why, which only
/// a run without FASTENV_HOST_GRANT=1 does. With it, a missing prerequisite panics.
fn grant_prerequisites(test: &str) -> bool {
    let grant_path = fastenv::grant::GRANT_PATH;
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: needs named prerequisites: fastenv-ns at {grant_path} with its AppArmor \
             userns profile, owned by the protected runner grant profile; set FASTENV_HOST_GRANT=1 on a \
             grant host"));
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let out = Command::new(grant_path).arg("features").output().unwrap();
    let features = String::from_utf8_lossy(&out.stdout).into_owned();
    for needed in ["relay-datagram", "relay-datagram-ingress"] {
        if !features.split_whitespace().any(|f| f == needed) {
            panic!(
                "not run: {test}: needs named prerequisites: the fastenv-ns installed at {grant_path} \
                 predates the `{needed}` launcher protocol; an operator must reinstall it from this commit \
                 (scripts/build-fastenv-ns.sh and the host grant install) before this grant-host proof can run"
            );
        }
    }
    true
}

/// Build melt-quic's `relay_peer` example into this run's own target directory. fastenv links no
/// melt crate, so the melt-quic server and client are a program the jobs run.
fn build_relay_peer() -> PathBuf {
    let workspace = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .ancestors()
        .nth(2)
        .expect("the workspace root");
    // This test binary is <target>/<profile>/deps/<name>.
    let target = std::env::current_exe()
        .unwrap()
        .ancestors()
        .nth(3)
        .expect("the target directory")
        .to_path_buf();
    let built = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["build", "-p", "melt-quic", "--example", "relay_peer"])
        .arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .status()
        .expect("run cargo");
    assert!(built.success(), "building relay_peer: {built}");
    target.join("debug").join("examples").join("relay_peer")
}

/// A test authority with one server and one client leaf, written as the files `relay_peer` reads.
fn write_pki(dir: &std::path::Path) {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.distinguished_name
        .push(DnType::CommonName, "relay-ingress-test-ca");
    std::fs::write(dir.join("ca.pem"), ca.self_signed(&ca_key).unwrap().pem()).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    for who in ["server", "client"] {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        p.distinguished_name.push(DnType::CommonName, who);
        p.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let cert = p.signed_by(&key, &issuer).unwrap();
        std::fs::write(dir.join(format!("{who}.pem")), cert.pem()).unwrap();
        std::fs::write(dir.join(format!("{who}.key")), key.serialize_pem()).unwrap();
    }
}

/// A running shipped `fastenv serve`, killed on drop with its reserved cgroup root removed.
struct Serve {
    child: std::process::Child,
    cgroup_root: PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir(&self.cgroup_root);
    }
}

/// The grant-tier run: the shipped `fastenv serve` with the installed `fastenv-ns` runs one job
/// that serves melt-quic with mutual TLS on a UDP port declared as a `datagram_ingress` endpoint,
/// each job in its own loopback-only network namespace. A host client completes a handshake and a
/// request through the ingress, and a second job completes the same through a `datagram` egress
/// endpoint aimed at the ingress host port.
#[test]
fn grant_host_a_quic_server_in_a_job_answers_a_host_client_and_a_client_in_another_job() {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    use fastenv::backend::{
        Backend, DeploymentId, Envelope, Generation, IncarnationId, Mutation, OperationState,
        RequestId, Scope, ServiceId, SessionId, UnixTransport, WireBackend,
    };
    let test =
        "grant_host_a_quic_server_in_a_job_answers_a_host_client_and_a_client_in_another_job";
    if !grant_prerequisites(test) {
        return;
    }
    let tmp = tmpdir("grant-in");
    let dir = tmp.path();
    let (peer_dir, workspace) = (dir.join("peer"), dir.join("ws"));
    std::fs::create_dir_all(&peer_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let digest = format!("sha256:{}", "d".repeat(64));
    let host_port = free_udp_port();
    // Inside each job's own namespace, so fixed ports are free.
    let (job_port, out_port) = (7_443u16, 17_443u16);
    let mut host_binds = vec![serde_json::json!({"source": peer_dir, "target": "/peer"})];
    for top in ["/usr", "/bin", "/lib", "/lib64"] {
        if std::path::Path::new(top).exists() {
            host_binds.push(serde_json::json!({"source": top, "target": top}));
        }
    }
    let endpoint = |name: &str, class: &str, listen: u16, to: serde_json::Value, slots: u32| {
        serde_json::json!({
            "name": name, "class": class, "protocol": "quic", "listen_port": listen, "to": to,
            "slots": slots, "max_buffer_bytes": 65_536,
        })
    };
    let config = serde_json::json!({
        "state_dir": dir.join("op"),
        "workspace": workspace,
        "host_binds": host_binds,
        "cgroup_root": format!("fe-nd-in-{}", std::process::id()),
        "relay": [
            endpoint("queue-in", "datagram_ingress", host_port, serde_json::json!({
                "kind": "job_datagram", "port": job_port, "max_packet_bytes": 1_500,
                "max_packets": 100_000, "idle_timeout_ms": 30_000, "max_flows": 4,
            }), 4),
            endpoint("queue-out", "datagram", out_port, serde_json::json!({
                "kind": "datagram", "addr": "127.0.0.1", "port": host_port,
                "max_packet_bytes": 1_500, "max_packets": 100_000, "idle_timeout_ms": 30_000,
            }), 1),
        ],
        "controllers": {"deployer": {
            "ops": ["capabilities", "status", "operation", "create", "prepare", "activate",
                    "stop", "remove"],
            "deployments": ["shop"], "services": ["queue", "worker"], "images": [digest],
            "endpoints": ["queue-in", "queue-out"], "tiers": ["grant"],
            "profiles": ["native-worker"],
            "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                         "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        }},
    });
    let config_path = dir.join("op.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&config.to_string()).expect("the operator file");
    let placement = match fastenv::wire_serve::placement_for(&parsed) {
        Ok(p) => p,
        // Only a run with FASTENV_HOST_GRANT=1 reaches here.
        Err(e) => panic!("not run: {test}: needs named prerequisites: {}", e.0),
    };
    std::fs::copy(build_relay_peer(), peer_dir.join("relay_peer")).expect("copy relay_peer");
    write_pki(&workspace);

    let v1 = dir.join("v1.sock");
    let child = Command::new(fastenv_bin::path())
        .arg("serve")
        .arg("--wire-config")
        .arg(&config_path)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .spawn()
        .expect("start fastenv serve");
    let mut serve = Serve {
        child,
        cgroup_root: placement.root,
    };
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    // `serve` replays and syncs its journal before it binds. On a grant host with a busy disk
    // one start took more than the ten seconds `wait_until` allows.
    let started = Instant::now();
    wait_within(Duration::from_secs(60), "fastenv serve's sockets", || {
        let exited = serve.child.try_wait().unwrap();
        assert!(exited.is_none(), "fastenv serve exited {exited:?}");
        operator.exists() && v1.exists()
    });
    eprintln!("fastenv serve's sockets after {:?}", started.elapsed());
    // Recovery marks the authority ready a moment after the sockets open.
    std::thread::sleep(Duration::from_millis(500));
    let token =
        fastenv::watcher_token::request_enroll(&operator, "deployer", std::process::id(), None)
            .expect("enroll this process");
    let client = WireBackend::connect_with_token(
        UnixTransport::connect(&v1).expect("connect"),
        &[1],
        token.token.expose(),
    )
    .expect("negotiate");
    let caps = client.capabilities().unwrap();
    assert_eq!(caps.ingress_endpoints, vec!["queue-in".to_owned()]);

    let mut request = 0u64;
    let mut submit = |service: &str, generation: Option<u64>, inc: Option<&IncarnationId>, body| {
        request += 1;
        let uuid = |n: u64| format!("00000000-0000-4000-8000-{n:012x}");
        let op = client
            .submit(&Envelope {
                protocol: 1,
                session: SessionId::parse(&uuid(1)).unwrap(),
                request: RequestId::parse(&uuid(100 + request)).unwrap(),
                scope: Scope {
                    deployment_id: DeploymentId::parse("shop").unwrap(),
                    service_id: ServiceId::parse(service).unwrap(),
                },
                expected_generation: generation.and_then(Generation::new),
                incarnation: inc.cloned(),
                body,
            })
            .unwrap_or_else(|e| panic!("{service}: {e}"));
        match op.state {
            OperationState::Succeeded { result } => result,
            other => panic!("{service}: expected success, got {other:?}"),
        }
    };
    let mut start = |service: &str, spec| {
        submit(service, None, None, Mutation::Create { spec });
        let prepared = submit(service, Some(1), None, Mutation::Prepare);
        let inc = IncarnationId::parse(prepared["incarnation"].as_str().unwrap()).unwrap();
        submit(service, Some(1), Some(&inc), Mutation::Activate);
        inc
    };

    let job_listen = format!("127.0.0.1:{job_port}");
    let server_job = start(
        "queue",
        wire_spec(
            &digest,
            &["/peer/relay_peer", "serve", &job_listen, "/workspace"],
            &[],
            &["queue-in"],
        ),
    );

    // A host client, through the ingress.
    let from_host = Command::new(peer_dir.join("relay_peer"))
        .args(["call", &format!("127.0.0.1:{host_port}")])
        .arg(&workspace)
        .arg("from-the-host")
        .output()
        .expect("the host client");
    assert_eq!(
        String::from_utf8_lossy(&from_host.stdout).trim(),
        "200 served:from-the-host",
        "{}",
        String::from_utf8_lossy(&from_host.stderr)
    );

    // A second job, through its own datagram egress endpoint aimed at the ingress host port.
    let out_listen = format!("127.0.0.1:{out_port}");
    let client_job = start(
        "worker",
        wire_spec(
            &digest,
            &[
                "/peer/relay_peer",
                "call",
                &out_listen,
                "/workspace",
                "from-a-job",
                "/workspace/from-job",
            ],
            &["queue-out"],
            &[],
        ),
    );
    let report = workspace.join("from-job");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !report.exists() {
        assert!(Instant::now() < deadline, "the second job reported nothing");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(&report).unwrap(),
        "200 served:from-a-job"
    );

    // The client job ends by itself, so it is only removed. The server job is stopped first.
    submit(
        "queue",
        Some(1),
        Some(&server_job),
        Mutation::Stop { grace_secs: 2 },
    );
    submit("queue", Some(1), Some(&server_job), Mutation::Remove);
    let scope = Scope {
        deployment_id: DeploymentId::parse("shop").unwrap(),
        service_id: ServiceId::parse("worker").unwrap(),
    };
    wait_until("the client job's exit", || {
        client.snapshot(&scope).unwrap().services[0].lifecycle
            == fastenv::backend::Lifecycle::Exited
    });
    submit("worker", Some(1), Some(&client_job), Mutation::Remove);
}
