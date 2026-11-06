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
// Defeat runs, at the end of this file:
//   - `defeat_run_without_destination_binding_a_caller_chosen_peer_reaches_the_canary`
//     honours a peer the job named in its open frame.
//   - `defeat_run_without_a_flow_budget_the_budget_check_fails` stops
//     enforcing packet size, packet count and idle time.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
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
        health: false,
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
