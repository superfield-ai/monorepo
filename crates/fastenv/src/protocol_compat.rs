//! Protocol compatibility of the bounded TCP relay profile (feature `fastenv-network-protocol-compat`).
//!
//! Canonical contract: `crates/fastenv/docs/service-seam.md`, "Protocol compatibility, as implemented".
//!
//! The relay carries TCP and nothing else. This module records what each real workload needs, probes the
//! relay profile with the real declaration loader, and judges the evidence. A result is only as good as
//! the protocol it measured: a TCP connect succeeding says nothing about a QUIC or datagram exchange, and
//! [`judge`] refuses to read it as one. Nothing here enables a protocol. A need the relay cannot carry is
//! `NeedsDatagramExtension` or `Refused`, never reported as implemented.

use crate::relay::{Class, Declarations, Declared, Target};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr};

/// The protocols a workload can need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Http,
    Quic,
    Udp,
    Dns,
    Unix,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Http => "http",
            Protocol::Quic => "quic",
            Protocol::Udp => "udp",
            Protocol::Dns => "dns",
            Protocol::Unix => "unix",
        }
    }

    /// True for a protocol that moves datagrams, which a stream relay cannot stand in for.
    pub fn is_datagram(self) -> bool {
        matches!(self, Protocol::Quic | Protocol::Udp)
    }

    /// The transport name a relay declaration is written with. HTTP is bytes over a TCP stream.
    fn declared_as(self) -> &'static str {
        match self {
            Protocol::Http => "tcp",
            other => other.name(),
        }
    }
}

/// What was found for one requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    NotProbed,
    SupportedByRelay {
        trace_digest: [u8; 32],
    },
    SupportedTopology {
        description: String,
        trace_digest: [u8; 32],
    },
    NeedsDatagramExtension,
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct ProtocolRequirement {
    pub workload: String,
    pub image_digest: String,
    pub protocol: Protocol,
    pub disposition: Disposition,
}

/// Refusal names. Each is the whole reason a [`Disposition::Refused`] carries.
pub const TCP_IS_NOT_DATAGRAM: &str = "tcp-reachability-is-not-a-datagram-exchange";
pub const NO_RESOLVER_ENDPOINT: &str = "no-dns-relay";
pub const NO_UNIX_RELAY: &str = "no-unix-relay";
pub const TOPOLOGY_UNRECORDED: &str = "topology-not-recorded";
pub const EVIDENCE_MISMATCH: &str = "evidence-measured-another-protocol";

/// One workload's real need. `source` names the code or document that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub workload: &'static str,
    pub protocol: Protocol,
    pub endpoint: &'static str,
    pub user: &'static str,
    pub source: &'static str,
    /// A supported topology that keeps this need off the relay, when one is recorded.
    pub topology: Option<&'static str>,
}

/// The inventory of real endpoint and protocol needs. Each row is read from the code or canon named.
pub fn inventory() -> Vec<Need> {
    vec![
        Need {
            workload: "platform-edge-to-worker",
            protocol: Protocol::Quic,
            endpoint: "worker QUIC server on a kernel-chosen loopback UDP port",
            user: "the platform API process (the edge)",
            source: "platform/src/worker.rs (Server::bind 127.0.0.1:0), platform/src/main.rs (the worker is the API's child; the API reads READY <addr>), melt/crates/melt-quic/src/lib.rs (quinn, ALPN melt-quic/1)",
            topology: Some(
                "edge and worker co-located in one job: the worker is the API's child process and binds 127.0.0.1, so the UDP flow stays on the job's own loopback and crosses no relay",
            ),
        },
        Need {
            workload: "platform-edge-ingress",
            protocol: Protocol::Http,
            endpoint: "the API's TCP listener, reached by a client on host loopback",
            user: "operators and agents calling the platform API",
            source: "platform/src/main.rs (TcpListener::bind(listen.bind))",
            topology: None,
        },
        Need {
            workload: "melt-queue-api-in-job",
            protocol: Protocol::Quic,
            endpoint: "the queue API's QUIC server on a UDP port inside a job",
            user: "scaled workers and `melt deploy scheduler`",
            source: "melt/docs/design/scheduler.md, crates/fastenv/docs/service-seam.md (the datagram_ingress class)",
            topology: None,
        },
        Need {
            workload: "testpg",
            protocol: Protocol::Tcp,
            endpoint: "Postgres wire protocol on a loopback TCP port",
            user: "database tests (nexum)",
            source: "docs/engineering-strategy.md (melt testpg)",
            topology: None,
        },
        Need {
            workload: "testmail",
            protocol: Protocol::Tcp,
            endpoint: "greenmail SMTP and IMAP on loopback TCP ports",
            user: "mail tests",
            source: "docs/engineering-strategy.md (testmail, greenmail/standalone)",
            topology: None,
        },
        Need {
            workload: "ci-node-oci-registry",
            protocol: Protocol::Http,
            endpoint: "FORGE_OCI_REGISTRY, plain HTTP on the node registry's loopback listener",
            user: "testpg and testmail image pulls",
            source: "docs/engineering-strategy.md (Images)",
            topology: None,
        },
        Need {
            workload: "job-name-resolution",
            protocol: Protocol::Dns,
            endpoint: "a resolver inside the job",
            user: "any workload that connects by name",
            source: "crates/fastenv/docs/service-seam.md (a job resolves nothing)",
            topology: None,
        },
        Need {
            workload: "unix-socket-peer",
            protocol: Protocol::Unix,
            endpoint: "a unix socket path on the host",
            user: "a workload that talks to a host daemon by path",
            source: "crates/fastenv/docs/service-seam.md (a unix destination has no relay)",
            topology: None,
        },
    ]
}

/// What a probe actually measured. The variant is the protocol that was exercised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    /// The relay's declaration loader was run on a declaration of this transport.
    RelayLoad {
        transport: String,
        accepted: bool,
        refusal: Option<String>,
    },
    /// A TCP connection to the endpoint's port succeeded. Says nothing of datagrams.
    TcpConnect { port: u16 },
    /// A datagram exchange outside the relay, on the job's own loopback.
    DatagramExchange {
        packets: u32,
        trace_digest: [u8; 32],
    },
    /// A flow the relay's `datagram` class carried, measured on the relay's own
    /// counters, with what ran over it. `protocol` is what the client spoke
    /// (`quic` or `udp`); `handshake` is true only when a QUIC handshake with
    /// mutual TLS completed and a call returned over the flow
    /// (`fastenv-relay-quic-datagram-path`).
    RelayedDatagram {
        protocol: String,
        handshake: bool,
        packets_to_destination: u64,
        packets_to_job: u64,
        trace_digest: [u8; 32],
    },
}

/// Run the relay profile's declaration loader on a declaration of `protocol`. This is the relay's own
/// code deciding, not a table in this module.
pub fn probe_relay(protocol: Protocol) -> Evidence {
    let transport = protocol.declared_as();
    let declared = Declared {
        name: "probe".to_owned(),
        class: Class::Queue,
        protocol: transport.to_owned(),
        listen_port: Some(15432),
        to: Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 9,
        },
        slots: 1,
        max_connections: None,
        max_buffer_bytes: 4096,
        health_paths: vec![],
    };
    match Declarations::load(vec![declared]) {
        Ok(_) => Evidence::RelayLoad {
            transport: transport.to_owned(),
            accepted: true,
            refusal: None,
        },
        Err(r) => Evidence::RelayLoad {
            transport: transport.to_owned(),
            accepted: false,
            refusal: Some(r.reason),
        },
    }
}

/// The digest of a trace: the need, the evidence and what was found, in a fixed form.
pub fn trace_digest(need: &Need, evidence: &Evidence) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(need.workload.as_bytes());
    h.update([0]);
    h.update(need.protocol.name().as_bytes());
    h.update([0]);
    h.update(format!("{evidence:?}").as_bytes());
    h.finalize().into()
}

/// Judge one need against the evidence. Evidence that measured another protocol than the one needed
/// never passes: a TCP connect does not stand in for a datagram exchange.
pub fn judge(need: &Need, evidence: &Evidence) -> Disposition {
    match need.protocol {
        Protocol::Dns => {
            return Disposition::Refused {
                reason: NO_RESOLVER_ENDPOINT.to_owned(),
            }
        }
        Protocol::Unix => {
            return Disposition::Refused {
                reason: NO_UNIX_RELAY.to_owned(),
            }
        }
        _ => {}
    }
    let digest = trace_digest(need, evidence);
    if need.protocol.is_datagram() {
        return match evidence {
            Evidence::TcpConnect { .. } => Disposition::Refused {
                reason: TCP_IS_NOT_DATAGRAM.to_owned(),
            },
            Evidence::RelayLoad {
                transport,
                accepted,
                ..
            } => {
                if transport != need.protocol.name() {
                    Disposition::Refused {
                        reason: EVIDENCE_MISMATCH.to_owned(),
                    }
                } else if *accepted {
                    // Unreachable while the relay refuses datagrams. Not believed without a trace.
                    Disposition::NotProbed
                } else {
                    // The relay refused the transport. A topology is not proven by a refusal.
                    Disposition::NeedsDatagramExtension
                }
            }
            Evidence::DatagramExchange { packets, .. } => {
                if *packets == 0 {
                    Disposition::NotProbed
                } else if let Some(t) = need.topology {
                    topology_or_extension(t, digest)
                } else {
                    // The flow works outside the relay. That is not the relay carrying it.
                    Disposition::NeedsDatagramExtension
                }
            }
            Evidence::RelayedDatagram {
                protocol,
                handshake,
                packets_to_destination,
                packets_to_job,
                ..
            } => {
                if protocol != need.protocol.name() {
                    Disposition::Refused {
                        reason: EVIDENCE_MISMATCH.to_owned(),
                    }
                } else if *packets_to_destination == 0
                    || *packets_to_job == 0
                    || (need.protocol == Protocol::Quic && !handshake)
                {
                    // A flow that carried nothing one way, or a QUIC need with no
                    // completed handshake, proves nothing.
                    Disposition::NotProbed
                } else {
                    Disposition::SupportedByRelay {
                        trace_digest: digest,
                    }
                }
            }
        };
    }
    match evidence {
        Evidence::RelayLoad {
            transport,
            accepted: true,
            ..
        } if transport == "tcp" => Disposition::SupportedByRelay {
            trace_digest: digest,
        },
        Evidence::RelayLoad {
            accepted: false,
            refusal,
            ..
        } => Disposition::Refused {
            reason: refusal.clone().unwrap_or_default(),
        },
        _ => Disposition::Refused {
            reason: EVIDENCE_MISMATCH.to_owned(),
        },
    }
}

/// A recorded topology counts only as a topology: it needs a description and a trace of a datagram
/// exchange that really happened. The trace here is the digest of the evidence in hand.
fn topology_or_extension(description: &str, digest: [u8; 32]) -> Disposition {
    if description.is_empty() {
        return Disposition::Refused {
            reason: TOPOLOGY_UNRECORDED.to_owned(),
        };
    }
    Disposition::SupportedTopology {
        description: description.to_owned(),
        trace_digest: digest,
    }
}

/// The exact follow-on acceptance requirements for a datagram path that must cross the relay, recorded by
/// `fastenv-network-datagrams`. The owner decided on 5 November 2026 to build the path; the relay's
/// `datagram` class (`relay_datagram.rs`, `fastenv-relay-quic-datagram-path`) implements them.
pub const DATAGRAM_FOLLOW_ONS: &[&str] = &[
    "a named datagram endpoint class declared by the operator, one flow per granted endpoint and peer, never a caller-chosen address",
    "a bounded packet size, packet count and idle timeout per flow, charged to the grant's admission ledger",
    "the flow id and endpoint id are immutable and bound at setup, as a relay slot is",
    "revocation and expiry end every live flow, and the next packet is refused by name",
    "no descriptor for a flow reaches the job beyond the agent, and no general UDP socket, route or resolver is opened",
    "a real QUIC handshake (melt-quic, mutual TLS) crosses the extension, traced, with a TCP-only run refused as a defeat run",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn need(p: Protocol, topology: Option<&'static str>) -> Need {
        Need {
            workload: "w",
            protocol: p,
            endpoint: "e",
            user: "u",
            source: "s",
            topology,
        }
    }

    #[test]
    fn the_inventory_names_every_row_once_with_a_source() {
        let rows = inventory();
        let mut names: Vec<_> = rows.iter().map(|n| n.workload).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), rows.len());
        assert!(rows.iter().all(|n| !n.source.is_empty()));
    }

    #[test]
    fn tcp_reachability_never_satisfies_a_datagram_need() {
        for p in [Protocol::Quic, Protocol::Udp] {
            for t in [None, Some("co-located")] {
                assert_eq!(
                    judge(&need(p, t), &Evidence::TcpConnect { port: 1 }),
                    Disposition::Refused {
                        reason: TCP_IS_NOT_DATAGRAM.to_owned()
                    }
                );
            }
        }
    }

    #[test]
    fn evidence_of_another_transport_is_refused() {
        let ev = probe_relay(Protocol::Udp);
        assert_eq!(
            judge(&need(Protocol::Quic, None), &ev),
            Disposition::Refused {
                reason: EVIDENCE_MISMATCH.to_owned()
            }
        );
    }

    /// A flow the datagram class carried passes a QUIC need only with a completed handshake and packets both
    /// ways; anything less proves nothing, and a UDP flow is not QUIC evidence.
    #[test]
    fn a_relayed_flow_passes_a_quic_need_only_with_a_handshake_both_ways() {
        let relayed =
            |protocol: &str, handshake: bool, to: u64, back: u64| Evidence::RelayedDatagram {
                protocol: protocol.to_owned(),
                handshake,
                packets_to_destination: to,
                packets_to_job: back,
                trace_digest: [7; 32],
            };
        let quic = need(Protocol::Quic, None);
        assert!(matches!(
            judge(&quic, &relayed("quic", true, 9, 8)),
            Disposition::SupportedByRelay { .. }
        ));
        assert_eq!(
            judge(&quic, &relayed("quic", false, 9, 8)),
            Disposition::NotProbed
        );
        assert_eq!(
            judge(&quic, &relayed("quic", true, 9, 0)),
            Disposition::NotProbed
        );
        assert_eq!(
            judge(&quic, &relayed("udp", true, 9, 8)),
            Disposition::Refused {
                reason: EVIDENCE_MISMATCH.to_owned()
            }
        );
        assert_eq!(
            judge(&need(Protocol::Tcp, None), &relayed("quic", true, 9, 8)),
            Disposition::Refused {
                reason: EVIDENCE_MISMATCH.to_owned()
            }
        );
    }
}
