// network_protocol_compat.rs — the protocol inventory probed against the relay profile (feature
// `fastenv-network-protocol-compat`).
//
// Canonical doc: crates/fastenv/docs/service-seam.md, "Protocol compatibility, as implemented".
//
// What is real here. The relay profile's own declaration loader decides every `RelayLoad` row. The
// datagram exchange is a real UDP exchange between two loopback sockets in this process, standing for
// the platform edge and its worker on one job's loopback. The TCP connect is a real connection to a
// real listener. What is not real: this does not run the Platform binary, the Platform image, melt-quic
// or a QUIC handshake. It records the protocol dispositions and proves the judge never lets TCP
// reachability stand for a datagram exchange. Developer-host (advisory) evidence, no containment claim.

use fastenv::protocol_compat::{
    inventory, judge, probe_relay, Disposition, Evidence, Need, Protocol, DATAGRAM_FOLLOW_ONS,
    NO_RESOLVER_ENDPOINT, NO_UNIX_RELAY, TCP_IS_NOT_DATAGRAM,
};
use sha2::{Digest, Sha256};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

fn need(workload: &str) -> Need {
    inventory()
        .into_iter()
        .find(|n| n.workload == workload)
        .unwrap_or_else(|| panic!("{workload} is not in the inventory"))
}

/// Two real loopback UDP sockets exchange packets both ways. Returns the packet count and a digest of
/// the bytes that actually crossed.
fn real_datagram_exchange() -> Evidence {
    let server = UdpSocket::bind("127.0.0.1:0").expect("bind server");
    let client = UdpSocket::bind("127.0.0.1:0").expect("bind client");
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let saddr = server.local_addr().expect("addr");
    let mut h = Sha256::new();
    let mut packets = 0;
    for i in 0..3u8 {
        let msg = [b'q', b'u', b'i', b'c', i];
        client.send_to(&msg, saddr).expect("send");
        let mut buf = [0u8; 64];
        let (n, from) = server.recv_from(&mut buf).expect("server recv");
        assert_eq!(&buf[..n], &msg);
        server.send_to(&buf[..n], from).expect("echo");
        let (m, _) = client.recv_from(&mut buf).expect("client recv");
        assert_eq!(&buf[..m], &msg);
        h.update(&buf[..m]);
        packets += 2;
    }
    Evidence::DatagramExchange {
        packets,
        trace_digest: h.finalize().into(),
    }
}

fn real_tcp_connect() -> Evidence {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let _c = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    Evidence::TcpConnect { port }
}

#[test]
fn every_inventory_row_gets_the_disposition_its_real_probe_supports() {
    let udp = real_datagram_exchange();
    let tcp_rows = [
        "testpg",
        "testmail",
        "platform-edge-ingress",
        "ci-node-oci-registry",
    ];
    for w in tcp_rows {
        let n = need(w);
        let ev = probe_relay(n.protocol);
        assert!(
            matches!(ev, Evidence::RelayLoad { accepted: true, .. }),
            "{w}: the relay must accept a tcp declaration"
        );
        assert!(
            matches!(judge(&n, &ev), Disposition::SupportedByRelay { .. }),
            "{w}"
        );
    }

    // The edge-to-worker QUIC path: the relay refuses a quic declaration by name, so the relay does not
    // carry it. The recorded topology (co-location on one job's loopback) is supported only by a real
    // datagram exchange.
    let edge = need("platform-edge-to-worker");
    let relay_ev = probe_relay(Protocol::Quic);
    match &relay_ev {
        Evidence::RelayLoad {
            accepted: false,
            refusal: Some(r),
            ..
        } => assert!(r.contains("protocol-unsupported"), "{r}"),
        other => panic!("the relay must refuse quic by name, got {other:?}"),
    }
    assert_eq!(judge(&edge, &relay_ev), Disposition::NeedsDatagramExtension);
    match judge(&edge, &udp) {
        Disposition::SupportedTopology {
            description,
            trace_digest,
        } => {
            assert!(description.contains("co-located"));
            assert_ne!(trace_digest, [0u8; 32]);
        }
        other => panic!("co-location with a real exchange is a topology, got {other:?}"),
    }

    // A datagram need with no recorded topology and a working exchange is still a relay gap.
    let mut bare = edge.clone();
    bare.topology = None;
    assert_eq!(judge(&bare, &udp), Disposition::NeedsDatagramExtension);

    assert_eq!(
        judge(&need("job-name-resolution"), &probe_relay(Protocol::Dns)),
        Disposition::Refused {
            reason: NO_RESOLVER_ENDPOINT.to_owned()
        }
    );
    assert_eq!(
        judge(&need("unix-socket-peer"), &probe_relay(Protocol::Unix)),
        Disposition::Refused {
            reason: NO_UNIX_RELAY.to_owned()
        }
    );
}

#[test]
fn the_relay_refuses_udp_quic_unix_and_dns_by_name_with_no_fallback() {
    for p in [Protocol::Udp, Protocol::Quic, Protocol::Unix, Protocol::Dns] {
        match probe_relay(p) {
            Evidence::RelayLoad {
                accepted: false,
                refusal: Some(r),
                ..
            } => assert!(r.contains("protocol-unsupported"), "{p:?}: {r}"),
            other => panic!("{p:?} must be refused, got {other:?}"),
        }
    }
    assert!(DATAGRAM_FOLLOW_ONS.len() >= 5);
}

// Defeat run: substitute TCP reachability for the required QUIC/datagram exchange. A TCP listener is up
// on the very port number the datagram path would use, nothing answers UDP there, and the TCP connect
// succeeds. The judge must refuse to read that as a datagram result.
#[test]
fn defeat_run_tcp_reachability_is_refused_as_a_quic_result() {
    let tcp = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let port = tcp.local_addr().expect("addr").port();
    // The honest datagram probe: nothing is listening for UDP on this port, so it gets no answer.
    let probe = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    probe
        .set_read_timeout(Some(Duration::from_millis(300)))
        .expect("timeout");
    probe.send_to(b"quic", ("127.0.0.1", port)).expect("send");
    let mut buf = [0u8; 16];
    assert!(
        probe.recv_from(&mut buf).is_err(),
        "no datagram answer exists on a tcp-only port"
    );
    // The false positive: the TCP connect to the same port works.
    let _c = TcpStream::connect(("127.0.0.1", port)).expect("tcp reachable");
    let substitute = Evidence::TcpConnect { port };

    for w in ["platform-edge-to-worker"] {
        assert_eq!(
            judge(&need(w), &substitute),
            Disposition::Refused {
                reason: TCP_IS_NOT_DATAGRAM.to_owned()
            },
            "{w}: tcp reachability must not pass as a quic exchange"
        );
    }
    // And the judge still passes a TCP need on TCP evidence, so the refusal is not a blanket one.
    assert!(real_tcp_connect() != Evidence::TcpConnect { port: 0 });
    assert!(matches!(
        judge(&need("testpg"), &probe_relay(Protocol::Tcp)),
        Disposition::SupportedByRelay { .. }
    ));
}
