// relay.rs — the bounded TCP relay: how a job in the grant namespace reaches
// its queue API, its database and its collector, and how a declared ingress
// reaches it back, without a route, a bridge, a firewall rule or any other
// host privilege.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The bounded TCP relay, as
//     implemented", and the capability and refusal matrix)
//   - crates/fastenv/docs/redesign-architecture.md section 3 (the grant) and
//     prd.md section 4.6 (network and secrets)
//
// The grant namespace is loopback-only: `ns::setup_and_fork` unshares
// `CLONE_NEWNET` and `ns::loopback_up` brings up `lo` and nothing else, so a
// job has no route out and the host has no route in. This module is the only
// way across that line, and it carries bytes, never authority:
//
//   - **Setup-time socketpairs, and no descriptor afterwards.** Every TCP
//     connection the job will ever make or receive is one `AF_UNIX` socketpair
//     made before the job is launched. The job's ends are installed by the
//     launcher at `RELAY_FD_BASE..`; the daemon keeps the peer ends. After
//     setup no descriptor is created for the job and none is sent to it: this
//     module never calls `sendmsg` with `SCM_RIGHTS`, so there is no payload
//     relay descriptor and no control descriptor to leak. A slot is spent when
//     it closes, unless the job's agent speaks wire version 2: then each side
//     ends a connection in band and the pair carries the next one
//     (`relay_stream.rs`). Either way the number of connections at once is
//     bounded by construction and not by a counter the job could race, and an
//     endpoint's `max_connections` bounds how many it carries in all.
//   - **Immutable endpoint IDs.** A slot is bound at setup to exactly one
//     operator-declared endpoint, and the endpoint's id is the digest of the
//     incarnation and that declaration. The open frame the job writes names
//     the id of the slot it was given; it carries no host, no port and no
//     name. A frame that names another endpoint, or that carries a
//     destination at all, is refused by name. Changing the declaration never
//     moves a live endpoint: the next incarnation gets a new id.
//   - **Destinations and DNS are validated on connect.** A literal address is
//     the declared one. A DNS name resolves at connect time, and every
//     address it resolves to must be one the operator pinned; a name that has
//     come to mean one allowed and one other address is refused whole, so a
//     rebind cannot be answered with the allowed half.
//   - **Expiry and revocation close pairs.** Every open checks the grant's
//     expiry and its revocation, and `Relay::revoke` shuts down every
//     daemon-side end it holds, so pairs that are already carrying bytes end
//     too. The daemon holds the only daemon-side ends, so a daemon that dies
//     closes every pair with it.
//   - **The relay is charged.** The slots, their buffers and the agent process
//     are reserved from the admission ledger before any pair exists, up the
//     grant chain, and released when the relay closes.
//   - **Unsupported is refused, never worked around.** TCP only, except the two
//     named datagram classes below. UDP or QUIC on any other class, and a unix
//     destination, are refused by name at declaration load. A listen address
//     that is not loopback is refused. There is no fallback path: a refusal is
//     the answer.
//   - **One named datagram class.** `datagram` carries UDP (and so QUIC) to
//     exactly one operator-declared peer, as one flow on one setup-time pair.
//     The agent binds the declared loopback UDP port inside the job; the daemon
//     opens one UDP socket connected to the declared peer and nothing else.
//     Each flow is bounded in packet size, packet count and idle time, is
//     charged to the ledger like any pair, and ends on revocation or expiry
//     with the next packet refused by name (`relay_datagram.rs`;
//     service-seam.md, "The datagram class, as implemented").
//   - **One named inbound datagram class.** `datagram_ingress` carries UDP
//     (and so QUIC) from one host loopback UDP port into one declared UDP port
//     of the job. Each client address is one flow on one of `max_flows`
//     setup-time pairs, sent into the job from its own socket, and the pair
//     takes the next new flow once its flow ends (`relay_datagram.rs`; same
//     section).
//   - **One named CONNECT class.** `vendor_connect` admits HTTPS CONNECT only to
//     the exact `host:443` entries an operator declares, each one of the
//     settled Docker agent sandbox allowlist (`VENDOR_CONNECT_HOSTS`). The
//     daemon reads the request, refuses every other form by name, resolves and
//     connects itself, and bounds each tunnel in bytes and idle time
//     (service-seam.md, "The vendor CONNECT class, as implemented").
//   - **One outside class.** `outside` carries plain TCP to exactly one
//     operator-declared `host:port` whose host is a DNS name. The endpoint's
//     name is that `host:port`, so a spec grants it per workload by writing
//     it in `network.egress`. The daemon resolves the name on connect and
//     connects to the declared port; the job never resolves it. A wildcard
//     and a bare IP are refused at load (`outside_endpoint`; service-seam.md,
//     "The outside endpoint class, as implemented").
//
// What is not here: a general outbound socket, a general UDP socket, name
// resolution inside the job, and the protocol inventory
// (`fastenv-network-protocol-compat`). `network.rs` holds the shared vocabulary
// those two features extend.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backend::Refusal;
use crate::journal::Clock;
use crate::quota::admission::{Class as ResClass, Kind, Ledger, ReserveRequest, Resources};

/// The first descriptor number a relay slot takes in the job. The launcher
/// installs the job's ends at `RELAY_FD_BASE..RELAY_FD_BASE + slots`, above
/// `ns::STATUS_FD` and `ns::BARRIER_FD`, so the job's own
/// `close_range(STATUS_FD + 1, ..)` before `execve` closes every one of them:
/// the workload itself never holds a relay descriptor, only the agent does.
pub const RELAY_FD_BASE: RawFd = 10;

/// How many TCP connections one incarnation's whole relay may carry at once.
/// One setup-time socketpair each, so this is also the descriptor and thread
/// bound.
pub const MAX_SLOTS_PER_GRANT: u32 = 64;

/// The version of the relay wire protocol that frames a stream connection and
/// reuses its pair. An agent table that names no version is version 1: raw
/// bytes, and a pair is spent when its connection closes.
pub const PAIR_REUSE_WIRE: u8 = 2;

/// How long a new connection waits for a pair of a reused endpoint to come
/// free before it is refused `slots-exhausted`.
pub const SLOT_WAIT: Duration = Duration::from_secs(5);

/// How many endpoints one incarnation may be granted, its health endpoint
/// included.
pub const MAX_ENDPOINTS: usize = 16;

/// How many endpoints the operator's whole table may declare.
pub const MAX_TABLE_ENDPOINTS: usize = 256;

/// The per-direction relay buffer bounds. Both are charged.
pub const MIN_BUFFER_BYTES: u64 = 4 << 10;
pub const MAX_BUFFER_BYTES: u64 = 1 << 20;

/// The largest open or reply frame either side will read.
pub const MAX_FRAME_BYTES: usize = 4 << 10;

/// How long a connect to a declared destination may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long either half waits for a reply frame, and how long a frame may take
/// to arrive once its first byte is readable. An egress slot's wait for the
/// job's open is not bounded by it: the slot waits for the job's whole life,
/// in ticks of this length, and only `close` ends that wait.
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// The field a relay refusal names.
pub const FIELD: &str = "network.relay";

// Refusal reasons. Each one is a name, and a name is the whole answer: there
// is no second path to try.
pub const ENDPOINT_NOT_DECLARED: &str = "endpoint-not-declared";
pub const ENDPOINT_NOT_GRANTED: &str = "endpoint-not-granted";
pub const ENDPOINT_MISMATCH: &str = "endpoint-mismatch";
pub const CALLER_DESTINATION_REFUSED: &str = "caller-destination-refused";
pub const SLOTS_EXHAUSTED: &str = "slots-exhausted";
pub const CONNECTIONS_EXHAUSTED: &str = "connections-exhausted";
pub const CONNECTION_LIMIT_OUT_OF_RANGE: &str = "connection-limit-out-of-range";
pub const RELAY_EXPIRED: &str = "relay-expired";
pub const RELAY_REVOKED: &str = "relay-revoked";
pub const RELAY_CLOSED: &str = "relay-closed";
pub const RELAY_POLICY_FENCED: &str = "relay-policy-fenced";
pub const DNS_NOT_DECLARED: &str = "dns-not-declared";
pub const DNS_UNRESOLVED: &str = "dns-unresolved";
pub const DNS_NOT_PINNED: &str = "dns-not-pinned";
pub const DESTINATION_UNREACHABLE: &str = "destination-unreachable";
pub const HEALTH_PATH_NOT_SCOPED: &str = "health-path-not-scoped";
pub const HEALTH_NOT_DECLARED: &str = "health-not-declared";
pub const PROTOCOL_UNSUPPORTED: &str = "protocol-unsupported";
pub const HOST_UNSUPPORTED: &str = "host-unsupported";
pub const LISTEN_NOT_LOOPBACK: &str = "listen-not-loopback";
pub const RELAY_BUDGET: &str = "relay-budget";
pub const AGENT_GONE: &str = "agent-gone";
pub const TOO_MANY_SLOTS: &str = "too-many-slots";
pub const TOO_MANY_ENDPOINTS: &str = "too-many-endpoints";
pub const BUFFER_OUT_OF_RANGE: &str = "buffer-out-of-range";
pub const NAME_INVALID: &str = "name-invalid";
pub const CLASS_FLOW_MISMATCH: &str = "class-flow-mismatch";
// The datagram class (`fastenv-relay-quic-datagram-path`).
pub const DATAGRAM_LIMIT_OUT_OF_RANGE: &str = "datagram-limit-out-of-range";
pub const DATAGRAM_ONE_FLOW: &str = "datagram-one-flow";
pub const DATAGRAM_FLOW_SLOTS: &str = "datagram-flow-slots";
/// A new client of a `datagram_ingress` endpoint found every pair busy.
pub const FLOWS_BUSY: &str = "flows-busy";
pub const FLOW_PACKET_TOO_LARGE: &str = "flow-packet-too-large";
pub const FLOW_PACKETS_EXHAUSTED: &str = "flow-packets-exhausted";
pub const FLOW_IDLE: &str = "flow-idle";
pub const FLOW_REVOKED: &str = "flow-revoked";
pub const FLOW_EXPIRED: &str = "flow-expired";
pub const FLOW_JOB_CLOSED: &str = "flow-job-closed";
/// A packet toward a `datagram_ingress` job was dropped because the pair
/// already held the endpoint's whole buffer.
pub const FLOW_PAIR_FULL: &str = "flow-pair-full";
pub const FLOW_FRAME_MALFORMED: &str = "flow-frame-malformed";
// The vendor CONNECT class (`fastenv-vendor-egress`).
pub const CONNECT_HOST_NOT_SETTLED: &str = "connect-host-not-settled";
pub const CONNECT_HOST_NOT_DECLARED: &str = "connect-host-not-declared";
pub const CONNECT_IP_LITERAL_REFUSED: &str = "connect-ip-literal-refused";
pub const CONNECT_PORT_REFUSED: &str = "connect-port-refused";
pub const CONNECT_METHOD_REFUSED: &str = "connect-method-refused";
pub const CONNECT_REQUEST_MALFORMED: &str = "connect-request-malformed";
pub const CONNECT_LIMIT_OUT_OF_RANGE: &str = "connect-limit-out-of-range";
// The outside class (`melt-native-egress-outside-dns-host`).
pub const OUTSIDE_WILDCARD_REFUSED: &str = "outside-wildcard-refused";
pub const OUTSIDE_IP_LITERAL_REFUSED: &str = "outside-ip-literal-refused";
pub const OUTSIDE_ENTRY_MALFORMED: &str = "outside-entry-malformed";
pub const OUTSIDE_ANSWER_REFUSED: &str = "outside-answer-refused";

// How a vendor CONNECT tunnel ended, when the relay ended it. These are not
// refusals: the tunnel was admitted and carried bytes. They are counted in
// `Stats::tunnel_ends` beside the other ends (`peer-closed`, `revoked`).
pub const TUNNEL_BYTES_EXHAUSTED: &str = "connect-bytes-exhausted";
pub const TUNNEL_IDLE: &str = "connect-idle";
pub const TUNNEL_REVOKED: &str = "connect-revoked";
pub const TUNNEL_EXPIRED: &str = "connect-expired";
pub const TUNNEL_PEER_CLOSED: &str = "connect-peer-closed";

/// The only hosts a `vendor_connect` endpoint may ever name: the Docker agent
/// sandbox's egress allowlist, settled by the owner on 1 November 2026
/// (service-seam.md, "Vendor-CLI endpoints, settled 1 November 2026"). The
/// first three are the claude login's own hosts
/// (`ctl/crates/agent/src/presets.rs`, `auth_profile("claude")`); the rest are
/// the `--egress-host` list of `docs/engineering-strategy.md` section 5. An
/// operator declares a subset; a host outside this list is refused at load,
/// so no declaration and no caller can widen it.
pub const VENDOR_CONNECT_HOSTS: [&str; 9] = [
    "api.anthropic.com",
    "console.anthropic.com",
    "platform.claude.com",
    "index.crates.io",
    "static.crates.io",
    "registry.npmjs.org",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// The one port a vendor CONNECT may name. HTTPS only.
pub const CONNECT_PORT: u16 = 443;

/// The bounds on one vendor CONNECT tunnel's bytes, both ways together.
pub const MAX_TUNNEL_BYTES: u64 = 4 << 30;

/// The bounds on one vendor CONNECT tunnel's idle time.
pub const MIN_TUNNEL_IDLE_MS: u64 = 100;
pub const MAX_TUNNEL_IDLE_MS: u64 = 60 * 60 * 1_000;

/// The bounds of one datagram flow's packet size. The low end is QUIC's own
/// minimum initial datagram, so a declaration that could never carry a QUIC
/// handshake is refused at load; the high end is the largest UDP payload.
pub const MIN_DATAGRAM_BYTES: u32 = 1_200;
pub const MAX_DATAGRAM_BYTES: u32 = 65_507;
/// The most packets one flow carries, both ways together, before it ends.
pub const MAX_FLOW_PACKETS: u64 = 1 << 24;
/// The most flows one `datagram_ingress` endpoint carries at once. Each one
/// is a setup-time pair.
pub const MAX_DATAGRAM_FLOWS: u32 = MAX_SLOTS_PER_GRANT;
/// The bounds of one flow's idle timeout.
pub const MIN_FLOW_IDLE_MS: u64 = 100;
pub const MAX_FLOW_IDLE_MS: u64 = 60 * 60 * 1_000;

fn refuse(reason: &str, detail: &str) -> Refusal {
    Refusal::new(
        FIELD,
        &format!("{reason}: {detail}"),
        Some(&format!("relay:{reason}")),
    )
}

/// The reason name of a relay refusal, for a caller that matches on it.
pub fn reason_of(r: &Refusal) -> Option<&str> {
    r.reason.split(':').next()
}

// ---- the declaration ---------------------------------------------------------

/// What an endpoint is for. The class fixes the direction, so a declaration
/// cannot name `database` and then point inward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The application's queue API. Job to host.
    Queue,
    /// The application's database. Job to host.
    Database,
    /// The telemetry collector. Job to host, and never added for a caller.
    Collector,
    /// A declared service ingress: host loopback to the job.
    Ingress,
    /// The readiness path of the job, reached by the daemon only.
    Health,
    /// HTTPS CONNECT to the exact `host:443` entries the operator declared,
    /// each one of [`VENDOR_CONNECT_HOSTS`]. Job to host. The agent listens
    /// on the declared loopback port inside the job as an HTTP proxy port;
    /// the daemon reads the CONNECT request, admits only a declared host and
    /// opens the tunnel itself (`fastenv-vendor-egress`).
    VendorConnect,
    /// Plain TCP to one outside `host:port`, a DNS name the daemon resolves
    /// on connect. Job to host. The endpoint's name is the `host:port`
    /// itself (`melt-native-egress-outside-dns-host`).
    Outside,
    /// One UDP flow to one declared peer, which carries QUIC. Job to host.
    /// The agent binds the declared loopback UDP port inside the job; the
    /// daemon's socket is connected to the declared peer and to nothing else
    /// (`fastenv-relay-quic-datagram-path`).
    Datagram,
    /// UDP, which carries QUIC, from host loopback into the job. The daemon
    /// binds the declared host loopback UDP port; each client address is one
    /// flow, and the agent sends it to the job's UDP port from a socket of its
    /// own (`fastenv-relay-carries-quic-into-a-job`).
    DatagramIngress,
}

/// Which way the bytes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Job to host. The agent listens inside the job; the daemon connects out.
    Egress,
    /// Host to job. The daemon listens on host loopback; the agent connects in.
    Inbound,
    /// Daemon to job, for readiness only. Nothing listens for a caller.
    Probe,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Queue => "queue",
            Class::Database => "database",
            Class::Collector => "collector",
            Class::Ingress => "ingress",
            Class::Health => "health",
            Class::VendorConnect => "vendor_connect",
            Class::Outside => "outside",
            Class::Datagram => "datagram",
            Class::DatagramIngress => "datagram_ingress",
        }
    }

    pub fn direction(self) -> Direction {
        match self {
            Class::Queue
            | Class::Database
            | Class::Collector
            | Class::VendorConnect
            | Class::Outside
            | Class::Datagram => Direction::Egress,
            Class::Ingress | Class::DatagramIngress => Direction::Inbound,
            Class::Health => Direction::Probe,
        }
    }

    /// Every class, for a report that must be complete.
    pub const ALL: [Class; 9] = [
        Class::Queue,
        Class::Database,
        Class::Collector,
        Class::Ingress,
        Class::Health,
        Class::VendorConnect,
        Class::Outside,
        Class::Datagram,
        Class::DatagramIngress,
    ];
}

/// Where an endpoint's bytes go. There is no variant for a host the caller
/// names, because no caller ever names one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    /// A host service at a literal address.
    Addr { addr: IpAddr, port: u16 },
    /// A host service by DNS name, with every address it is allowed to resolve
    /// to. The name is resolved on connect, and the whole answer must be
    /// inside this set.
    Dns {
        name: String,
        allowed: Vec<IpAddr>,
        port: u16,
    },
    /// A port on the job's own loopback, inside its network namespace.
    JobPort { port: u16 },
    /// `vendor_connect` only: the exact hosts a CONNECT may name, each one of
    /// [`VENDOR_CONNECT_HOSTS`], always on port [`CONNECT_PORT`], and the
    /// bounds of each tunnel. The host is the caller's to pick only from this
    /// set; a host outside it is refused by name and nothing is connected.
    Connect {
        hosts: Vec<String>,
        /// Bytes one tunnel carries, both ways together, before the relay
        /// ends it.
        max_tunnel_bytes: u64,
        /// How long a tunnel may carry nothing either way before the relay
        /// ends it.
        idle_timeout_ms: u64,
    },
    /// `outside` only: one DNS name and one port. The daemon resolves the
    /// name on every connect and connects to this port at the answer; no
    /// address set is pinned, because an outside host's addresses are not
    /// the operator's to know. The host is never a wildcard and never an IP.
    Outside { host: String, port: u16 },
    /// `datagram` only: the one peer a flow reaches, a literal address the
    /// operator declares, and the flow's bounds. Nothing a packet carries can
    /// move it: the daemon's socket is connected to this address.
    Datagram {
        addr: IpAddr,
        port: u16,
        /// The largest packet carried either way. A larger one is dropped and
        /// counted as `flow-packet-too-large`, never split or truncated.
        max_packet_bytes: u32,
        /// Packets the flow carries, both ways together, before the relay
        /// ends it as `flow-packets-exhausted`.
        max_packets: u64,
        /// How long the flow may carry nothing either way before the relay
        /// ends it as `flow-idle`.
        idle_timeout_ms: u64,
    },
    /// `datagram_ingress` only: a UDP port on the job's own loopback, the
    /// bounds of each flow, which mean what [`Target::Datagram`]'s mean, and
    /// how many flows run at once.
    JobDatagram {
        port: u16,
        max_packet_bytes: u32,
        max_packets: u64,
        idle_timeout_ms: u64,
        /// Flows at once, 1 to [`MAX_DATAGRAM_FLOWS`]. A new client while
        /// every one is busy gets no answer and is counted `flows-busy`.
        max_flows: u32,
    },
}

/// One endpoint, as the operator declared it. This is the whole source of a
/// destination: nothing a caller sends ever adds to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    /// The operator-declared endpoint name a spec may put in `network.egress`
    /// or `network.ingress`.
    pub name: String,
    pub class: Class,
    /// `tcp`, except a `datagram` or `datagram_ingress` endpoint, which is
    /// `udp` or `quic`. Any other protocol, or a datagram protocol on another
    /// class, is refused by name at load with no fallback.
    #[serde(default = "tcp")]
    pub protocol: String,
    /// The loopback port this endpoint is reached on: inside the job for an
    /// egress class, on the host for `ingress` (TCP) and `datagram_ingress`
    /// (UDP). `health` has none, because
    /// nothing listens for a caller.
    #[serde(default)]
    pub listen_port: Option<u16>,
    pub to: Target,
    /// The endpoint's setup-time pairs: how many TCP connections it carries at
    /// once, or in all under an agent that cannot reuse a pair. A
    /// `datagram_ingress` endpoint has one for each flow, so this equals its
    /// target's `max_flows`.
    pub slots: u32,
    /// Stream classes other than `health`: how many connections the endpoint
    /// carries in all. The next one is refused `connections-exhausted`. Absent
    /// is no such bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u64>,
    /// The per-direction relay buffer. Charged twice: once each way.
    pub max_buffer_bytes: u64,
    /// `health` only: the exact paths an `http` readiness probe may ask for.
    /// A path outside this set is refused, so a health endpoint is not a way
    /// in. Empty is a valid scope: the endpoint then serves only a `tcp`
    /// probe, a connect to the job port that sends no byte.
    #[serde(default)]
    pub health_paths: Vec<String>,
}

fn tcp() -> String {
    "tcp".to_owned()
}

/// A plain word, the same shape a fork name and a grant id take.
fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A DNS name of ordinary labels. A wildcard, a scheme, a port, a path or an
/// empty label is not one.
fn valid_dns_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Parse an outside endpoint, `host:port`, where the host is a DNS name of at
/// least two labels whose last label starts with a letter. A wildcard, a bare
/// IP (IPv4, IPv6 with or without brackets, or a numeric last label), a
/// scheme, a path, a missing or zero port and an empty label are refused by
/// name. The host is returned lowercased. Melt's spec parser calls this too,
/// so a deploy spec and the relay table hold one rule.
pub fn outside_endpoint(entry: &str) -> Result<(String, u16), Refusal> {
    let bad = |reason: &str, why: &str| {
        refuse(
            reason,
            &format!("outside endpoint {entry:?}: {why}; the form is host:port with a DNS name"),
        )
    };
    if entry.contains('*') {
        return Err(bad(
            OUTSIDE_WILDCARD_REFUSED,
            "a wildcard names more than one host, and an outside endpoint is exactly one",
        ));
    }
    let bare = entry.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok() || entry.parse::<SocketAddr>().is_ok() {
        return Err(bad(
            OUTSIDE_IP_LITERAL_REFUSED,
            "a bare IP is refused: the relay resolves a name, so an address is never the entry",
        ));
    }
    let Some((host, port)) = entry.rsplit_once(':') else {
        return Err(bad(OUTSIDE_ENTRY_MALFORMED, "the port is missing"));
    };
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if unbracketed.parse::<IpAddr>().is_ok() {
        return Err(bad(
            OUTSIDE_IP_LITERAL_REFUSED,
            "a bare IP is refused: the relay resolves a name, so an address is never the entry",
        ));
    }
    let port = match port.parse::<u16>() {
        Ok(p) if p != 0 && !port.starts_with('+') && !port.starts_with('0') => p,
        _ => {
            return Err(bad(
                OUTSIDE_ENTRY_MALFORMED,
                "the port is a number from 1 to 65535",
            ))
        }
    };
    let host = host.to_ascii_lowercase();
    if !valid_dns_name(&host) {
        return Err(bad(
            OUTSIDE_ENTRY_MALFORMED,
            "the host is not a plain DNS name",
        ));
    }
    let labels: Vec<&str> = host.split('.').collect();
    let last = labels.last().copied().unwrap_or_default();
    if !last.starts_with(|c: char| c.is_ascii_alphabetic()) {
        // `10.1`, `0x7f.1` and every all-numeric name read as an address to
        // some resolver, so a numeric last label is a bare IP here.
        return Err(bad(
            OUTSIDE_IP_LITERAL_REFUSED,
            "a host whose last label is numeric reads as an address and is refused",
        ));
    }
    if labels.len() < 2 {
        return Err(bad(
            OUTSIDE_ENTRY_MALFORMED,
            "a single-label host is a local name, not an outside one",
        ));
    }
    Ok((host, port))
}

/// A health path: absolute, no query, no fragment, no space, no control byte.
fn valid_health_path(s: &str) -> bool {
    s.starts_with('/')
        && s.len() <= 256
        && !s.contains('?')
        && !s.contains('#')
        && s.bytes().all(|b| (0x21..0x7f).contains(&b))
}

impl Declared {
    /// Refuse anything this module does not implement, before it is ever used.
    /// Every refusal names the endpoint and the field.
    pub fn check(&self) -> Result<(), Refusal> {
        let at = |reason: &str, detail: &str| {
            refuse(reason, &format!("endpoint {:?}: {detail}", self.name))
        };
        if self.class == Class::Outside {
            // An outside endpoint's name is its destination, so a grant and a
            // spec that name it name exactly the host and port it reaches.
            let (host, port) = outside_endpoint(&self.name)?;
            if self.to
                != (Target::Outside {
                    host: host.clone(),
                    port,
                })
                || self.name != format!("{host}:{port}")
            {
                return Err(at(
                    NAME_INVALID,
                    "an outside endpoint is named host:port, lowercase, exactly its target",
                ));
            }
        } else if !valid_name(&self.name) {
            return Err(at(NAME_INVALID, "a name is 1 to 64 of [A-Za-z0-9_-]"));
        }
        let datagram_protocol = matches!(self.protocol.as_str(), "udp" | "quic");
        if matches!(self.class, Class::Datagram | Class::DatagramIngress) {
            if !datagram_protocol {
                return Err(at(
                    PROTOCOL_UNSUPPORTED,
                    &format!(
                        "a {} endpoint carries udp or quic, not {:?}",
                        self.class.name(),
                        self.protocol
                    ),
                ));
            }
        } else if self.protocol != "tcp" {
            return Err(at(
                PROTOCOL_UNSUPPORTED,
                &format!(
                    "protocol {:?} has no relay on class {}; this relay carries tcp, and udp \
                     or quic only on a declared datagram or datagram_ingress endpoint, and \
                     refuses the rest without a fallback",
                    self.protocol,
                    self.class.name()
                ),
            ));
        }
        if let (Class::DatagramIngress, Target::JobDatagram { max_flows, .. }) =
            (self.class, &self.to)
        {
            if !(1..=MAX_DATAGRAM_FLOWS).contains(max_flows) {
                return Err(at(
                    DATAGRAM_LIMIT_OUT_OF_RANGE,
                    &format!("max_flows is 1 to {MAX_DATAGRAM_FLOWS}, not {max_flows}"),
                ));
            }
            if self.slots != *max_flows {
                return Err(at(
                    DATAGRAM_FLOW_SLOTS,
                    &format!(
                        "a datagram_ingress endpoint has one pair for each flow, so slots is \
                         max_flows ({max_flows}), not {}",
                        self.slots
                    ),
                ));
            }
        }
        if self.slots == 0 || self.slots > MAX_SLOTS_PER_GRANT {
            return Err(at(
                TOO_MANY_SLOTS,
                &format!("slots is 1 to {MAX_SLOTS_PER_GRANT}, not {}", self.slots),
            ));
        }
        if let Some(max) = self.max_connections {
            if matches!(
                self.class,
                Class::Health | Class::Datagram | Class::DatagramIngress
            ) {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    &format!(
                        "max_connections bounds a stream endpoint's connections, and class {} \
                         takes none",
                        self.class.name()
                    ),
                ));
            }
            if max == 0 {
                return Err(at(
                    CONNECTION_LIMIT_OUT_OF_RANGE,
                    "max_connections is at least 1; leave it out for no bound",
                ));
            }
        }
        if !(MIN_BUFFER_BYTES..=MAX_BUFFER_BYTES).contains(&self.max_buffer_bytes) {
            return Err(at(
                BUFFER_OUT_OF_RANGE,
                &format!(
                    "max_buffer_bytes is {MIN_BUFFER_BYTES} to {MAX_BUFFER_BYTES}, not {}",
                    self.max_buffer_bytes
                ),
            ));
        }
        // The CONNECT target and the CONNECT class take each other and
        // nothing else: a database cannot become a proxy, and a proxy cannot
        // be pointed at a fixed address.
        match (self.class, &self.to) {
            (Class::VendorConnect, Target::Connect { .. }) => {}
            (Class::VendorConnect, _) | (_, Target::Connect { .. }) => {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    "the vendor_connect class takes the connect target, and only it does",
                ));
            }
            _ => {}
        }
        match (self.class, &self.to) {
            (Class::Datagram, Target::Datagram { .. }) => {}
            (Class::Datagram, _) | (_, Target::Datagram { .. }) => {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    "the datagram class takes the datagram target, and only it does",
                ));
            }
            _ => {}
        }
        match (self.class, &self.to) {
            (Class::DatagramIngress, Target::JobDatagram { .. }) => {}
            (Class::DatagramIngress, _) | (_, Target::JobDatagram { .. }) => {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    "the datagram_ingress class takes the job_datagram target, and only it does",
                ));
            }
            _ => {}
        }
        if let Target::Datagram { addr, .. } = &self.to {
            // One flow per granted endpoint and peer: the endpoint is one
            // peer, so it is one pair.
            if self.slots != 1 {
                return Err(at(
                    DATAGRAM_ONE_FLOW,
                    &format!(
                        "a datagram endpoint is one flow to one peer, so slots is 1, not {}",
                        self.slots
                    ),
                ));
            }
            if addr.is_unspecified() || addr.is_multicast() {
                return Err(at(HOST_UNSUPPORTED, &format!("{addr} is not one peer")));
            }
            if let IpAddr::V4(v4) = addr {
                if v4.is_broadcast() {
                    return Err(at(HOST_UNSUPPORTED, &format!("{addr} is not one peer")));
                }
            }
        }
        if let Target::Datagram {
            max_packet_bytes,
            max_packets,
            idle_timeout_ms,
            ..
        }
        | Target::JobDatagram {
            max_packet_bytes,
            max_packets,
            idle_timeout_ms,
            ..
        } = &self.to
        {
            if !(MIN_DATAGRAM_BYTES..=MAX_DATAGRAM_BYTES).contains(max_packet_bytes)
                || u64::from(*max_packet_bytes) > self.max_buffer_bytes
            {
                return Err(at(
                    DATAGRAM_LIMIT_OUT_OF_RANGE,
                    &format!(
                        "max_packet_bytes is {MIN_DATAGRAM_BYTES} to {MAX_DATAGRAM_BYTES} and at \
                         most max_buffer_bytes, not {max_packet_bytes}"
                    ),
                ));
            }
            if *max_packets == 0 || *max_packets > MAX_FLOW_PACKETS {
                return Err(at(
                    DATAGRAM_LIMIT_OUT_OF_RANGE,
                    &format!("max_packets is 1 to {MAX_FLOW_PACKETS}, not {max_packets}"),
                ));
            }
            if !(MIN_FLOW_IDLE_MS..=MAX_FLOW_IDLE_MS).contains(idle_timeout_ms) {
                return Err(at(
                    DATAGRAM_LIMIT_OUT_OF_RANGE,
                    &format!(
                        "idle_timeout_ms is {MIN_FLOW_IDLE_MS} to {MAX_FLOW_IDLE_MS}, not \
                         {idle_timeout_ms}"
                    ),
                ));
            }
        }
        match (self.class, &self.to) {
            (Class::Outside, Target::Outside { .. }) => {}
            (Class::Outside, _) | (_, Target::Outside { .. }) => {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    "the outside class takes the outside target, and only it does",
                ));
            }
            _ => {}
        }
        if let Target::Connect {
            hosts,
            max_tunnel_bytes,
            idle_timeout_ms,
        } = &self.to
        {
            if hosts.is_empty() {
                return Err(at(
                    CONNECT_HOST_NOT_SETTLED,
                    "a vendor_connect endpoint names the hosts it admits; an empty set admits none",
                ));
            }
            let mut seen = BTreeSet::new();
            for h in hosts {
                if !VENDOR_CONNECT_HOSTS.contains(&h.as_str()) {
                    return Err(at(
                        CONNECT_HOST_NOT_SETTLED,
                        &format!(
                            "{h:?} is not on the settled vendor allowlist (the Docker agent \
                             sandbox's, 1 November 2026); a vendor_connect endpoint names only \
                             those hosts, exactly"
                        ),
                    ));
                }
                if !seen.insert(h.as_str()) {
                    return Err(at(NAME_INVALID, &format!("host {h:?} is declared twice")));
                }
            }
            if *max_tunnel_bytes == 0 || *max_tunnel_bytes > MAX_TUNNEL_BYTES {
                return Err(at(
                    CONNECT_LIMIT_OUT_OF_RANGE,
                    &format!("max_tunnel_bytes is 1 to {MAX_TUNNEL_BYTES}, not {max_tunnel_bytes}"),
                ));
            }
            if !(MIN_TUNNEL_IDLE_MS..=MAX_TUNNEL_IDLE_MS).contains(idle_timeout_ms) {
                return Err(at(
                    CONNECT_LIMIT_OUT_OF_RANGE,
                    &format!(
                        "idle_timeout_ms is {MIN_TUNNEL_IDLE_MS} to {MAX_TUNNEL_IDLE_MS}, not \
                         {idle_timeout_ms}"
                    ),
                ));
            }
        }
        match (self.class.direction(), &self.to) {
            (Direction::Egress, Target::Connect { .. }) => {}
            (
                Direction::Egress,
                Target::Addr { port, .. }
                | Target::Dns { port, .. }
                | Target::Outside { port, .. }
                | Target::Datagram { port, .. },
            ) => {
                if *port == 0 {
                    return Err(at(HOST_UNSUPPORTED, "port 0 is not a destination"));
                }
            }
            (
                Direction::Inbound | Direction::Probe,
                Target::JobPort { port } | Target::JobDatagram { port, .. },
            ) => {
                if *port == 0 {
                    return Err(at(HOST_UNSUPPORTED, "port 0 is not a destination"));
                }
            }
            (dir, to) => {
                return Err(at(
                    CLASS_FLOW_MISMATCH,
                    &format!(
                        "class {} is {dir:?} and does not take the {} target",
                        self.class.name(),
                        match to {
                            Target::Addr { .. } => "addr",
                            Target::Dns { .. } => "dns",
                            Target::JobPort { .. } => "job_port",
                            Target::Connect { .. } => "connect",
                            Target::Outside { .. } => "outside",
                            Target::Datagram { .. } => "datagram",
                            Target::JobDatagram { .. } => "job_datagram",
                        }
                    ),
                ))
            }
        }
        if let Target::Dns { name, allowed, .. } = &self.to {
            if !valid_dns_name(name) {
                return Err(at(
                    HOST_UNSUPPORTED,
                    &format!("{name:?} is not a plain DNS name"),
                ));
            }
            if allowed.is_empty() {
                return Err(at(
                    DNS_NOT_PINNED,
                    "a DNS destination names every address it may resolve to; an empty set \
                     would make the resolver the authority",
                ));
            }
        }
        match self.class.direction() {
            Direction::Egress | Direction::Inbound => {
                if self.listen_port.is_none_or(|p| p == 0) {
                    return Err(at(
                        HOST_UNSUPPORTED,
                        "an egress or ingress endpoint names the loopback port it is reached on",
                    ));
                }
            }
            Direction::Probe => {
                if self.listen_port.is_some() {
                    return Err(at(
                        CLASS_FLOW_MISMATCH,
                        "a health endpoint has no listener: only the daemon reaches it",
                    ));
                }
            }
        }
        if self.class == Class::Health {
            // A health endpoint may scope no path at all: a `tcp` readiness
            // probe asks for none, because it is a TCP connect to the job
            // port and nothing more (`fastenv-daemon-tcp-probe-is-tcp`). An
            // `http` probe on such an endpoint is refused at probe time, since
            // no path it could ask for is scoped.
            if let Some(bad) = self.health_paths.iter().find(|p| !valid_health_path(p)) {
                return Err(at(
                    HEALTH_PATH_NOT_SCOPED,
                    &format!("{bad:?} is not an absolute path without a query"),
                ));
            }
        } else if !self.health_paths.is_empty() {
            return Err(at(
                CLASS_FLOW_MISMATCH,
                "only a health endpoint scopes paths",
            ));
        }
        Ok(())
    }

    /// The canonical bytes the endpoint id is taken over. Field order is the
    /// declaration's own, so the id of one declaration is one value.
    fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// What `Capabilities` reports for one health endpoint: the job port it probes
/// and the only paths it may ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthEndpoint {
    pub name: String,
    pub port: u16,
    pub paths: Vec<String>,
}

/// The operator's whole relay table for one daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declarations {
    by_name: BTreeMap<String, Declared>,
}

impl Declarations {
    /// Load a table. Every endpoint is checked, duplicate names and reused
    /// host loopback ports are refused, and nothing is used until all of it
    /// passes. A port inside a job is not checked here: each job is its own
    /// network namespace, so the job-side rules apply to one grant
    /// ([`Declarations::admit_grant`]).
    pub fn load(list: Vec<Declared>) -> Result<Declarations, Refusal> {
        if list.len() > MAX_TABLE_ENDPOINTS {
            return Err(refuse(
                TOO_MANY_ENDPOINTS,
                &format!(
                    "{} endpoints declared, {MAX_TABLE_ENDPOINTS} is the bound of the table",
                    list.len()
                ),
            ));
        }
        let mut by_name = BTreeMap::new();
        // The daemon's listeners are all on one host.
        let mut host_listeners = BTreeSet::new();
        for d in list {
            d.check()?;
            if d.class.direction() == Direction::Inbound {
                let port = d.listen_port.unwrap_or_default();
                if !host_listeners.insert(port) {
                    return Err(refuse(
                        HOST_UNSUPPORTED,
                        &format!(
                            "endpoint {:?}: host loopback port {port} is already declared for \
                             another inbound endpoint",
                            d.name
                        ),
                    ));
                }
            }
            if by_name.insert(d.name.clone(), d.clone()).is_some() {
                return Err(refuse(
                    NAME_INVALID,
                    &format!("endpoint {:?} is declared twice", d.name),
                ));
            }
        }
        Ok(Declarations { by_name })
    }

    /// Whether one incarnation may be granted the endpoints `granted` names,
    /// with the health endpoint on its readiness port `health`. This is the
    /// check [`Setup::open`] makes, asked before anything is made.
    pub fn admit_grant(&self, granted: &[String], health: Option<u16>) -> Result<(), Refusal> {
        // The refusals of a name are the table's. The rest is the shared check.
        self.select(granted, health)?;
        admit_job_grant(&self.job_endpoints(), granted, health)
    }

    /// What each endpoint of the table takes inside a job, for the capability
    /// report. A caller asks [`admit_job_grant`] over it before it changes
    /// anything.
    pub fn job_endpoints(&self) -> Vec<JobEndpoint> {
        self.all().map(JobEndpoint::of).collect()
    }

    /// How many setup-time pairs one incarnation granted `granted` and the health endpoint on
    /// `health` would take, for the server's descriptor headroom check
    /// (`crate::fd_headroom`). A grant the table refuses takes none: setup refuses it by name.
    pub fn slots_for(&self, granted: &[String], health: Option<u16>) -> u64 {
        self.select(granted, health)
            .map(|w| w.iter().map(|d| u64::from(d.slots)).sum())
            .unwrap_or(0)
    }

    /// The declarations one incarnation holds: each name in `granted` once, and
    /// the health endpoint declared on the job port `health`.
    fn select(&self, granted: &[String], health: Option<u16>) -> Result<Vec<Declared>, Refusal> {
        let mut wanted: Vec<Declared> = Vec::new();
        let mut seen = BTreeSet::new();
        for name in granted {
            let Some(d) = self.get(name) else {
                return Err(refuse(
                    ENDPOINT_NOT_DECLARED,
                    &format!(
                        "endpoint {name:?} is not declared; a destination is the operator's and \
                         never a caller's"
                    ),
                ));
            };
            if d.class == Class::Health {
                return Err(refuse(
                    HEALTH_NOT_DECLARED,
                    &format!(
                        "endpoint {name:?} is a health endpoint: only the daemon reaches it, so a \
                         spec does not name it"
                    ),
                ));
            }
            if seen.insert(name.clone()) {
                wanted.push(d.clone());
            }
        }
        if let Some(port) = health {
            let on_port = Target::JobPort { port };
            wanted.extend(
                self.all()
                    .filter(|d| d.class == Class::Health && d.to == on_port)
                    .cloned(),
            );
        }
        Ok(wanted)
    }

    /// Load from the operator's JSON array. A malformed table is a refusal,
    /// never an empty one.
    pub fn from_json(text: &str) -> Result<Declarations, Refusal> {
        let list: Vec<Declared> = serde_json::from_str(text).map_err(|e| {
            refuse(
                NAME_INVALID,
                &format!("the relay table is not readable: {e}"),
            )
        })?;
        Declarations::load(list)
    }

    pub fn get(&self, name: &str) -> Option<&Declared> {
        self.by_name.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn all(&self) -> impl Iterator<Item = &Declared> {
        self.by_name.values()
    }

    /// The names a spec may put in `network.egress`.
    pub fn egress_names(&self) -> Vec<String> {
        self.names_where(|c| c.direction() == Direction::Egress)
    }

    /// The names a spec may put in `network.ingress`.
    pub fn ingress_names(&self) -> Vec<String> {
        self.names_where(|c| c.direction() == Direction::Inbound)
    }

    fn names_where(&self, f: impl Fn(Class) -> bool) -> Vec<String> {
        self.by_name
            .values()
            .filter(|d| f(d.class))
            .map(|d| d.name.clone())
            .collect()
    }

    /// The health endpoints, for the capability report. A readiness probe is
    /// admitted against these and nothing else.
    pub fn health(&self) -> Vec<HealthEndpoint> {
        self.by_name
            .values()
            .filter(|d| d.class == Class::Health)
            .map(|d| HealthEndpoint {
                name: d.name.clone(),
                port: match d.to {
                    Target::JobPort { port } => port,
                    _ => 0,
                },
                paths: d.health_paths.clone(),
            })
            .collect()
    }
}

// ---- the per-grant check ------------------------------------------------------

/// What an endpoint's port inside a job is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobRole {
    /// The agent's listener inside the job, for an egress endpoint.
    Listener,
    /// The job's own port, which an inbound endpoint reaches.
    Target,
    /// The job's own port, which a readiness probe reaches.
    Health,
}

/// One declared endpoint as one job's network namespace sees it. It names no
/// host destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEndpoint {
    pub name: String,
    pub role: JobRole,
    pub port: u16,
}

impl JobEndpoint {
    fn of(d: &Declared) -> JobEndpoint {
        let job_port = match d.to {
            Target::JobPort { port } | Target::JobDatagram { port, .. } => port,
            _ => 0,
        };
        let (role, port) = match d.class.direction() {
            Direction::Egress => (JobRole::Listener, d.listen_port.unwrap_or_default()),
            Direction::Inbound => (JobRole::Target, job_port),
            Direction::Probe => (JobRole::Health, job_port),
        };
        JobEndpoint {
            name: d.name.clone(),
            role,
            port,
        }
    }
}

/// Whether a job that names `granted` and probes readiness on `health` may hold
/// those endpoints of `table`. `fastenv serve` asks this at `create` and
/// `replace`, and a deploy client asks it before it changes anything, over the
/// table the capability report carries. A name the table does not hold is not
/// judged here: admission refuses it by name.
pub fn admit_job_grant(
    table: &[JobEndpoint],
    granted: &[String],
    health: Option<u16>,
) -> Result<(), Refusal> {
    let mut held: Vec<JobEndpoint> = Vec::new();
    for name in granted {
        let named = table
            .iter()
            .find(|e| e.name == *name && e.role != JobRole::Health);
        if let Some(e) = named {
            if !held.contains(e) {
                held.push(e.clone());
            }
        }
    }
    if let Some(port) = health {
        held.extend(
            table
                .iter()
                .filter(|e| e.role == JobRole::Health && e.port == port)
                .cloned(),
        );
    }
    check_grant(&held, true)
}

#[cfg(debug_assertions)]
thread_local! {
    static ADMIT_EVERY_GRANT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Defeat run: while `on`, the per-grant check admits every grant asked on this
/// thread. A test uses it to show which callers share the check.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn defeat_grant_check_on_this_thread(on: bool) {
    ADMIT_EVERY_GRANT.with(|d| d.set(on));
}

/// The rules of one incarnation's grant, over everything it holds. Every caller
/// reaches them here. `ports` is false only under [`Defeat::SkipJobPortCheck`].
fn check_grant(held: &[JobEndpoint], ports: bool) -> Result<(), Refusal> {
    #[cfg(debug_assertions)]
    if ADMIT_EVERY_GRANT.with(|d| d.get()) {
        return Ok(());
    }
    check_endpoint_count(held)?;
    if ports {
        check_job_side_ports(held)?;
    }
    Ok(())
}

fn check_endpoint_count(held: &[JobEndpoint]) -> Result<(), Refusal> {
    if held.len() > MAX_ENDPOINTS {
        return Err(refuse(
            TOO_MANY_ENDPOINTS,
            &format!(
                "{} endpoints granted, {MAX_ENDPOINTS} is the bound",
                held.len()
            ),
        ));
    }
    Ok(())
}

/// One job-side port is one service, inside one job. `held` is everything one
/// incarnation holds, so these are the rules of its network namespace.
fn check_job_side_ports(held: &[JobEndpoint]) -> Result<(), Refusal> {
    // The agent's listeners inside the job.
    let mut listeners = BTreeMap::new();
    let mut health = BTreeMap::new();
    for e in held {
        if e.role == JobRole::Listener {
            if let Some(other) = listeners.insert(e.port, &e.name) {
                return Err(refuse(
                    HOST_UNSUPPORTED,
                    &format!(
                        "endpoints {other:?} and {:?} both listen on job loopback port {}; \
                         one job-side port is one service",
                        e.name, e.port
                    ),
                ));
            }
        }
        // A readiness probe is admitted by port (`Capabilities::admit`), so one
        // port names one health endpoint, or the scoped path set is whichever
        // name happens to sort first.
        if e.role == JobRole::Health {
            if let Some(other) = health.insert(e.port, &e.name) {
                return Err(refuse(
                    HOST_UNSUPPORTED,
                    &format!(
                        "endpoints {other:?} and {:?} are both health endpoints on job port \
                         {}, and a readiness probe is admitted by port, so one port names one",
                        e.name, e.port
                    ),
                ));
            }
        }
    }
    // A port that is both an egress endpoint's listener inside the job and
    // another endpoint's job port would cross the two: an inbound connection
    // would land in the agent's own egress listener and be carried out to that
    // endpoint's host destination, so a declared ingress would expose the
    // egress path instead of the job.
    for e in held {
        if e.role != JobRole::Listener {
            if let Some(egress) = listeners.get(&e.port) {
                return Err(refuse(
                    HOST_UNSUPPORTED,
                    &format!(
                        "job loopback port {} is both the listener of egress endpoint \
                         {egress:?} inside the job and the job port of endpoint {:?}; one \
                         job-side port is one service",
                        e.port, e.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

// ---- the immutable endpoint id ----------------------------------------------

/// The id of one endpoint of one incarnation: the digest of the incarnation and
/// the declaration as it stood when the pairs were made. It is in no request
/// field and cannot be chosen: the daemon binds it to a slot at setup and the
/// job can only name the one it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointId([u8; 32]);

impl EndpointId {
    /// Derive the id. Changing any byte of the declaration, or using it for
    /// another incarnation, is a different id.
    pub fn derive(incarnation: &str, d: &Declared) -> EndpointId {
        let mut h = Sha256::new();
        h.update(b"fastenv-relay-endpoint-v1\0");
        h.update(incarnation.as_bytes());
        h.update([0u8]);
        h.update(d.canonical());
        EndpointId(h.finalize().into())
    }

    pub fn bytes(&self) -> [u8; 32] {
        self.0
    }

    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn parse_hex(s: &str) -> Option<EndpointId> {
        let raw = hex::decode(s).ok()?;
        let fixed: [u8; 32] = raw.try_into().ok()?;
        Some(EndpointId(fixed))
    }
}

impl Serialize for EndpointId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for EndpointId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<EndpointId, D::Error> {
        let s = String::deserialize(d)?;
        EndpointId::parse_hex(&s).ok_or_else(|| serde::de::Error::custom("not a relay endpoint id"))
    }
}

// ---- the wire between the two halves of a pair -------------------------------

/// The first frame on a slot, written by whichever side opens it. It names the
/// endpoint id of the slot it is written on, and nothing else that could pick
/// a destination. `host`, `port` and `addr` are parsed only so that a frame
/// that carries one is refused by name instead of ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Open {
    pub endpoint: String,
    #[serde(default)]
    pub slot: u32,
    /// `health` only: the path the probe asks for. Checked against the
    /// declared scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Never honoured. Present so that a caller-chosen destination is a named
    /// refusal and not a silently dropped field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
}

impl Open {
    pub fn of(id: &EndpointId, slot: u32) -> Open {
        Open {
            endpoint: id.hex(),
            slot,
            ..Open::default()
        }
    }

    /// True when the frame tries to choose where the bytes go.
    pub fn names_a_destination(&self) -> bool {
        self.host.is_some() || self.port.is_some() || self.addr.is_some()
    }
}

/// The answer to an open. A refused open carries no bytes after it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
}

impl Reply {
    fn ok() -> Reply {
        Reply {
            ok: true,
            refusal: None,
        }
    }
    fn refused(r: Refusal) -> Reply {
        Reply {
            ok: false,
            refusal: Some(r),
        }
    }
}

/// Write one length-prefixed JSON frame. Nothing else is ever written before
/// the payload, and no control message is ever attached: this is a plain
/// `write`, so no descriptor can travel with it.
fn write_frame<T: Serialize>(fd: RawFd, v: &T) -> io::Result<()> {
    let body = serde_json::to_vec(v).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("frame too large"));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    write_all(fd, &out)
}

fn write_all(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: a write of `buf.len()` bytes from a valid slice.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

/// Read exactly `buf.len()` bytes within `deadline`. `Ok(false)` is a clean EOF
/// before the first byte.
fn read_exact_by(fd: RawFd, buf: &mut [u8], deadline: Instant) -> io::Result<bool> {
    let mut at = 0;
    while at < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        if !poll_in(fd, left)? {
            continue;
        }
        // SAFETY: a read into the remainder of a valid slice.
        let n = unsafe {
            libc::read(
                fd,
                buf[at..].as_mut_ptr().cast::<libc::c_void>(),
                buf.len() - at,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            if at == 0 {
                return Ok(false);
            }
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        at += n as usize;
    }
    Ok(true)
}

fn poll_in(fd: RawFd, left: Duration) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let n = unsafe { libc::poll(&mut p, 1, left.as_millis().min(i32::MAX as u128) as i32) };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(n > 0)
}

/// Read one length-prefixed JSON frame within `timeout`. `Ok(None)` is EOF
/// before any byte: the other half closed without opening.
fn read_frame<T: for<'de> Deserialize<'de>>(fd: RawFd, timeout: Duration) -> io::Result<Option<T>> {
    let deadline = Instant::now() + timeout;
    let mut len = [0u8; 4];
    if !read_exact_by(fd, &mut len, deadline)? {
        return Ok(None);
    }
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_FRAME_BYTES {
        return Err(io::Error::other(format!(
            "frame length {n} is out of range"
        )));
    }
    let mut body = vec![0u8; n];
    if !read_exact_by(fd, &mut body, deadline)? {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(io::Error::other)
}

// ---- the bounded pump --------------------------------------------------------

/// Bytes carried each way by one pair.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Carried {
    pub to_destination: u64,
    pub to_job: u64,
}

/// Copy bytes both ways between `a` and `b` until both directions end, with one
/// bounded buffer per direction and nothing queued beyond them. Returns what
/// was carried. `a` is the slot side.
fn pump(a: RawFd, b: RawFd, cap: usize) -> io::Result<Carried> {
    pump_with(a, b, cap, None).map(|(c, _)| c)
}

/// The bounds of one vendor CONNECT tunnel, checked by the pump itself so a
/// tunnel ends at its bound whatever either side does.
struct TunnelBound<'a> {
    /// Bytes read from either side, both ways together.
    max_bytes: u64,
    /// How long nothing may move either way.
    idle: Duration,
    /// Revocation or expiry, read on every turn: `Some(reason)` ends the
    /// tunnel with that reason.
    stop: &'a dyn Fn() -> Option<&'static str>,
}

/// [`pump`], with an optional tunnel bound. Returns what was carried and, when
/// the bound ended it, which bound.
fn pump_with(
    a: RawFd,
    b: RawFd,
    cap: usize,
    bound: Option<&TunnelBound<'_>>,
) -> io::Result<(Carried, Option<&'static str>)> {
    let cap = cap.clamp(MIN_BUFFER_BYTES as usize, MAX_BUFFER_BYTES as usize);
    let poll_ms = if bound.is_some() { 100 } else { 1_000 };
    let mut taken: u64 = 0;
    let mut last_moved = Instant::now();
    let mut ab = vec![0u8; cap];
    let mut ba = vec![0u8; cap];
    // (from, to, buffer, filled, at, read_open, write_open)
    let mut a_open = true;
    let mut b_open = true;
    let mut carried = Carried::default();
    let mut ab_len = 0usize;
    let mut ab_at = 0usize;
    let mut ba_len = 0usize;
    let mut ba_at = 0usize;
    while a_open || b_open || ab_at < ab_len || ba_at < ba_len {
        // The tunnel bound, before anything else this turn: revocation and
        // expiry first, then the byte bound once what was read is delivered,
        // then the idle bound.
        let mut room = usize::MAX;
        if let Some(bd) = bound {
            if let Some(why) = (bd.stop)() {
                return Ok((carried, Some(why)));
            }
            if taken >= bd.max_bytes && ab_at >= ab_len && ba_at >= ba_len {
                return Ok((carried, Some(TUNNEL_BYTES_EXHAUSTED)));
            }
            if last_moved.elapsed() >= bd.idle {
                return Ok((carried, Some(TUNNEL_IDLE)));
            }
            room = usize::try_from(bd.max_bytes.saturating_sub(taken)).unwrap_or(usize::MAX);
        }
        let mut fds = [
            libc::pollfd {
                fd: a,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: b,
                events: 0,
                revents: 0,
            },
        ];
        // Read only when this direction's buffer is drained, so nothing is
        // buffered past the bound and a slow destination backpressures the job.
        // A tunnel past its byte bound reads nothing more.
        if a_open && ab_at == ab_len && room > 0 {
            fds[0].events |= libc::POLLIN;
        }
        if b_open && ba_at == ba_len && room > 0 {
            fds[1].events |= libc::POLLIN;
        }
        if ab_at < ab_len {
            fds[1].events |= libc::POLLOUT;
        }
        if ba_at < ba_len {
            fds[0].events |= libc::POLLOUT;
        }
        if fds[0].events == 0 && fds[1].events == 0 {
            break;
        }
        // A side this turn asks nothing of leaves the poll set. Left in, its
        // hang-up is reported on every call and the loop never sleeps.
        for p in &mut fds {
            if p.events == 0 {
                p.fd = -1;
            }
        }
        // A read or write error on either side, or a hang-up with nothing
        // left to read, ends the pair both ways: no byte can cross it again.
        let mut broken = false;
        // SAFETY: two valid pollfds.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            continue;
        }
        let want = cap.min(room);
        if fds[0].revents & libc::POLLIN != 0 {
            match read_some(a, &mut ab[..want]) {
                Ok(0) => {
                    a_open = false;
                    // SAFETY: a shutdown of the write half of a valid fd.
                    unsafe { libc::shutdown(b, libc::SHUT_WR) };
                }
                Ok(got) => {
                    ab_len = got;
                    ab_at = 0;
                    taken = taken.saturating_add(got as u64);
                    last_moved = Instant::now();
                }
                Err(_) => broken = true,
            }
        }
        // What the first read took comes off the second's room.
        let want = match bound {
            Some(bd) => {
                cap.min(usize::try_from(bd.max_bytes.saturating_sub(taken)).unwrap_or(usize::MAX))
            }
            None => cap,
        };
        if fds[1].revents & libc::POLLIN != 0 && want > 0 && !broken {
            match read_some(b, &mut ba[..want]) {
                Ok(0) => {
                    b_open = false;
                    // SAFETY: a shutdown of the write half of a valid fd.
                    unsafe { libc::shutdown(a, libc::SHUT_WR) };
                }
                Ok(got) => {
                    ba_len = got;
                    ba_at = 0;
                    taken = taken.saturating_add(got as u64);
                    last_moved = Instant::now();
                }
                Err(_) => broken = true,
            }
        }
        if !broken
            && ab_at < ab_len
            && fds[1].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0
        {
            match write_some(b, &ab[ab_at..ab_len]) {
                Ok(n) => {
                    ab_at += n;
                    carried.to_destination += n as u64;
                    if n > 0 {
                        last_moved = Instant::now();
                    }
                }
                Err(_) => broken = true,
            }
        }
        if !broken
            && ba_at < ba_len
            && fds[0].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0
        {
            match write_some(a, &ba[ba_at..ba_len]) {
                Ok(n) => {
                    ba_at += n;
                    carried.to_job += n as u64;
                    if n > 0 {
                        last_moved = Instant::now();
                    }
                }
                Err(_) => broken = true,
            }
        }
        // A side asked for reading that reports an error or hang-up and has
        // nothing readable behind it is gone: nothing more can be read from it
        // or delivered to it. A side asked only for writing meets its end in
        // the write above, and a readable side in its read.
        let gone = |p: &libc::pollfd| {
            p.revents & libc::POLLNVAL != 0
                || (p.events & libc::POLLIN != 0
                    && p.revents & (libc::POLLERR | libc::POLLHUP) != 0
                    && p.revents & libc::POLLIN == 0)
        };
        if gone(&fds[0]) || gone(&fds[1]) {
            broken = true;
        }
        if broken {
            // SAFETY: shutdowns of two valid descriptors. `a` is a slot this
            // relay owns for its whole life; `b` is the caller's peer.
            unsafe {
                libc::shutdown(a, libc::SHUT_RDWR);
                libc::shutdown(b, libc::SHUT_RDWR);
            }
            break;
        }
        if !a_open && !b_open {
            break;
        }
    }
    Ok((carried, None))
}

fn read_some(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: a read into a valid slice.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock {
            return Err(e);
        }
        return Err(e);
    }
    Ok(n as usize)
}

/// Read what is there into `buf` once something is, by `deadline`.
fn read_some_by(fd: RawFd, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        if poll_in(fd, left)? {
            return read_some(fd, buf);
        }
    }
}

fn write_some(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: a write from a valid slice.
    let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

// ---- the vendor CONNECT request ----------------------------------------------

/// Read one HTTP request head off a slot: everything up to and including the
/// blank line, within `timeout` and [`MAX_FRAME_BYTES`]. Returns the head and
/// any bytes the client sent after it, which are the tunnel's first bytes.
/// `read` fills a buffer from the slot by the deadline; `Ok(0)` is the client
/// sending no more.
fn read_connect_head(
    mut read: impl FnMut(&mut [u8], Instant) -> io::Result<usize>,
    timeout: Duration,
) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Ok((buf, rest));
        }
        if buf.len() >= MAX_FRAME_BYTES {
            return Err(refuse(
                CONNECT_REQUEST_MALFORMED,
                &format!("the request head is longer than {MAX_FRAME_BYTES} bytes"),
            ));
        }
        let room = (MAX_FRAME_BYTES - buf.len()).min(chunk.len());
        match read(&mut chunk[..room], deadline) {
            Ok(0) => {
                return Err(refuse(
                    CONNECT_REQUEST_MALFORMED,
                    "the client closed before a complete request head",
                ))
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(refuse(
                    CONNECT_REQUEST_MALFORMED,
                    "no complete request head arrived in time",
                ))
            }
            Err(e) => {
                return Err(refuse(
                    CONNECT_REQUEST_MALFORMED,
                    &format!("the slot failed: {e}"),
                ))
            }
        }
    }
}

/// The host a CONNECT request head names, lowercased, once the method is
/// CONNECT, the target is `host:443` in authority form and the host is a name
/// and not an IP literal. Nothing here decides whether the host is allowed.
/// The head is parsed by `httparse`, imported for this ("Buy versus build",
/// step 5).
pub fn connect_target(head: &[u8]) -> Result<String, Refusal> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => {
            return Err(refuse(
                CONNECT_REQUEST_MALFORMED,
                "the request head is incomplete",
            ))
        }
        Err(e) => {
            return Err(refuse(
                CONNECT_REQUEST_MALFORMED,
                &format!("the request head is not HTTP/1.x: {e}"),
            ))
        }
    }
    let method = req.method.unwrap_or_default();
    if method != "CONNECT" {
        return Err(refuse(
            CONNECT_METHOD_REFUSED,
            &format!(
                "{method:?} is not CONNECT; this endpoint carries HTTPS CONNECT tunnels to \
                 declared hosts and never a plain HTTP request"
            ),
        ));
    }
    let target = req.path.unwrap_or_default();
    if target.starts_with('[') {
        return Err(refuse(
            CONNECT_IP_LITERAL_REFUSED,
            &format!("{target:?} names an IP literal; a CONNECT names a declared host"),
        ));
    }
    let Some((host, port)) = target.rsplit_once(':') else {
        return Err(refuse(
            CONNECT_REQUEST_MALFORMED,
            &format!("{target:?} is not the authority form host:port"),
        ));
    };
    if host.parse::<IpAddr>().is_ok() {
        return Err(refuse(
            CONNECT_IP_LITERAL_REFUSED,
            &format!("{target:?} names an IP literal; a CONNECT names a declared host"),
        ));
    }
    if port != "443" {
        return Err(refuse(
            CONNECT_PORT_REFUSED,
            &format!("{target:?} names port {port:?}; a CONNECT carries HTTPS on 443 only"),
        ));
    }
    let host = host.to_ascii_lowercase();
    if !valid_dns_name(&host) {
        return Err(refuse(
            CONNECT_HOST_NOT_DECLARED,
            &format!("{host:?} is not a plain DNS name, so it is no declared host"),
        ));
    }
    Ok(host)
}

/// The HTTP answer to a refused CONNECT: a 403, or a 502 when the declared
/// host did not accept, whose `X-Fastenv-Refusal` header is the capability
/// `relay:<reason>` and whose body is the whole refusal. The client reads the
/// name; there is no second path in the answer.
pub fn connect_refusal_response(r: &Refusal) -> Vec<u8> {
    let reason = reason_of(r).unwrap_or("refused");
    let status = if reason == DESTINATION_UNREACHABLE || reason == DNS_UNRESOLVED {
        "502 Bad Gateway"
    } else {
        "403 Forbidden"
    };
    let body = format!("{}\n", r.reason.replace(['\r', '\n'], " "));
    format!(
        "HTTP/1.1 {status}\r\nX-Fastenv-Refusal: relay:{reason}\r\nContent-Type: text/plain\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// One `AF_UNIX` stream socketpair, made before the job exists.
fn socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair returned two descriptors nobody else owns.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

// ---- resolution --------------------------------------------------------------

/// How a DNS destination is resolved. The declaration pins what the answer may
/// be; this only produces it.
pub trait Resolve: Send + Sync {
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

/// The host's own resolver.
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        (name, port).to_socket_addrs().map(|it| it.collect())
    }
}

/// A resolver whose answers an operator or a test sets. Used to show that a
/// name which has come to mean another address is refused on the next connect.
#[derive(Debug, Default)]
pub struct FixedResolver {
    answers: Mutex<BTreeMap<String, Vec<IpAddr>>>,
    /// Whole socket addresses, port included, for a fixture that must stand a
    /// loopback server in for `host:443` without binding port 443. Consulted
    /// before `answers`. A fixture route is advisory and is never vendor
    /// reachability.
    routes: Mutex<BTreeMap<String, Vec<SocketAddr>>>,
}

impl FixedResolver {
    pub fn new() -> FixedResolver {
        FixedResolver::default()
    }

    pub fn set(&self, name: &str, addrs: Vec<IpAddr>) {
        self.answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_owned(), addrs);
    }

    /// Route `name` to exactly these socket addresses, whatever port is asked
    /// for. Fixture use only.
    pub fn route(&self, name: &str, to: Vec<SocketAddr>) {
        self.routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_owned(), to);
    }
}

impl Resolve for FixedResolver {
    fn resolve(&self, name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Some(to) = self
            .routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
        {
            return Ok(to.clone());
        }
        let g = self.answers.lock().unwrap_or_else(|p| p.into_inner());
        match g.get(name) {
            Some(a) => Ok(a.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name} does not resolve"),
            )),
        }
    }
}

// ---- the defeat switch -------------------------------------------------------

/// A switch that turns one protection off so a test can show it is
/// load-bearing. Debug builds only, so a release build has no such field.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Honour a destination the caller named in its open frame instead of the
    /// immutable endpoint id's declared one, the way a SOCKS or an HTTP
    /// CONNECT proxy does. The job then reaches any host address it can name.
    CallerDestination,
    /// Hand the job a relay control descriptor: the daemon-side end of a slot
    /// of another incarnation's grant. The job then drives a pair whose
    /// destination its own grant does not name.
    LeakControlDescriptor,
    /// Stop binding a slot to one endpoint id: an open frame is honoured
    /// whatever id it names, so one granted slot reaches every declared
    /// endpoint of the daemon.
    NoEndpointBinding,
    /// Stop checking expiry and revocation on open, the way a relay that
    /// authorizes once at setup behaves.
    NoExpiryCheck,
    /// Widen the vendor CONNECT class to any host: a CONNECT is admitted
    /// whatever host it names, the way an open forward proxy behaves. The
    /// port and IP-literal checks stay, so only the host allowlist is gone.
    ConnectAnyHost,
    /// Widen the outside class to any host: an open frame on an outside slot
    /// that names a `host` and `port` is resolved and connected, the way an
    /// open egress relay behaves. Only the per-endpoint host binding is gone.
    OutsideAnyHost,
    /// Serve a `tcp` readiness probe as an HTTP GET of `/` again, the way the
    /// daemon did before `fastenv-daemon-tcp-probe-is-tcp`. A job port that
    /// speaks TCP and never HTTP, such as Postgres, is then never ready.
    TcpProbeAsHttp,
    /// Stop bounding a datagram flow: no packet count, no packet size and no
    /// idle timeout is enforced, the way a relay that only forwards does.
    NoFlowBudget,
    /// Send every flow of a `datagram_ingress` endpoint to the job from one
    /// socket, the way a relay that does not keep flows apart does. The job's
    /// server then sees one source port, and a reply cannot find its client.
    OneJobSocket,
    /// Spend a probe pair even when nothing in the job accepted, the way the
    /// relay did before `fastenv-snapshot-reports-health`: each retry of a slow
    /// start uses up one setup-time pair, and once they are gone the wait ends
    /// `slots-exhausted`, so a service that starts slowly is never ready.
    RefusedProbeSpendsPair,
    /// Skip the job-side port check of a grant, so one job holds an egress
    /// listener and an inbound endpoint on the same port. An inbound
    /// connection then lands in the job's own egress listener and is carried
    /// out to that endpoint's host destination.
    SkipJobPortCheck,
    /// Hand a reused pair back as soon as this side's connection stops
    /// sending, before the agent's `END`. The next connection on that pair
    /// then reads what the job still sends for the earlier one.
    ReturnBeforeEnd,
}

#[cfg(not(debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
}

// ---- what the daemon builds at setup ----------------------------------------

/// What one incarnation's relay is to be: the endpoints it is granted, the
/// budget it is charged to, and when the grant ends.
pub struct Setup {
    /// The incarnation the endpoint ids are derived for.
    pub incarnation: String,
    /// The operator's whole table. Only the granted names are used.
    pub declarations: Arc<Declarations>,
    /// The endpoint names the spec asked for, from `network.egress` and
    /// `network.ingress`. A name the table does not hold is refused.
    pub granted: Vec<String>,
    /// The job port of the incarnation's readiness probe. The health endpoint
    /// declared on it is granted to the daemon itself, so readiness does not
    /// need a spec field. `None` grants no health endpoint.
    pub health: Option<u16>,
    pub expires_unix_ms: u64,
    pub clock: Arc<dyn Clock>,
    pub resolver: Arc<dyn Resolve>,
    /// The ledger and the grant node every slot and buffer is charged to.
    pub ledger: Option<(Arc<Ledger>, String)>,
    pub defeat: Defeat,
}

/// The agent's whole view: one row per endpoint, naming the id, the direction,
/// the loopback port inside the job and the descriptors it was given. It holds
/// no host destination, because the agent never picks one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEndpoint {
    pub endpoint: EndpointId,
    pub class: Class,
    /// The port the agent listens on inside the job, for an egress class.
    #[serde(default)]
    pub listen_port: Option<u16>,
    /// The port inside the job the agent connects to, for an inbound class.
    #[serde(default)]
    pub job_port: Option<u16>,
    /// The first descriptor of this endpoint's slots, and how many there are.
    pub first_fd: RawFd,
    pub slots: u32,
    pub max_buffer_bytes: u64,
    /// `datagram` and `datagram_ingress` only: the largest packet the agent
    /// carries. Absent for every stream class, so a stream table's `--relay`
    /// argument is the bytes it always was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_packet_bytes: Option<u32>,
    /// [`Defeat::OneJobSocket`], which acts in the agent. Debug builds only.
    #[cfg(debug_assertions)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub one_job_socket: bool,
}

/// The `--relay` argument of fastenv-ns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub endpoints: Vec<AgentEndpoint>,
    /// [`PAIR_REUSE_WIRE`] when the agent frames stream connections and reuses
    /// their pairs. Absent for an agent that does not, so its `--relay`
    /// argument is the bytes it always was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire: Option<u8>,
}

impl AgentSpec {
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    /// How many descriptors the launcher installs, starting at
    /// [`RELAY_FD_BASE`].
    pub fn fd_count(&self) -> usize {
        self.endpoints.iter().map(|e| e.slots as usize).sum()
    }

    pub fn to_arg(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"endpoints\":[]}".to_owned())
    }

    pub fn parse(s: &str) -> Result<AgentSpec, String> {
        let spec: AgentSpec =
            serde_json::from_str(s).map_err(|e| format!("--relay is not a relay table: {e}"))?;
        match spec.wire {
            None | Some(PAIR_REUSE_WIRE) => Ok(spec),
            Some(v) => Err(format!(
                "--relay names wire version {v}, and this agent speaks {PAIR_REUSE_WIRE}"
            )),
        }
    }
}

/// The result of setup: the job's descriptors, the agent's table, and the
/// daemon's half.
#[derive(Debug)]
pub struct Pairs {
    /// The job's ends, in the order the launcher installs them at
    /// `RELAY_FD_BASE..`. The daemon drops them as soon as the launcher has
    /// them, so nothing but the agent holds one.
    pub job_ends: Vec<OwnedFd>,
    pub agent: AgentSpec,
    pub relay: Relay,
}

impl Pairs {
    /// Frame this relay's stream connections and reuse their pairs, on both
    /// halves. Only for a launcher that lists `relay-pair-reuse`, and only
    /// before [`Relay::start`]: an older agent carries raw bytes and stops
    /// after one connection.
    pub fn reuse_pairs(&mut self) {
        self.agent.wire = Some(PAIR_REUSE_WIRE);
        self.relay.inner.reuse_pairs.store(true, Ordering::SeqCst);
    }
}

struct SlotState {
    /// The daemon's end, held for the whole life of the relay. It is never
    /// handed to anything that could close it, because a descriptor number
    /// that has been freed can come to mean another socket, and a later
    /// `shutdown` of the number would then reach a stranger.
    fd: OwnedFd,
    /// Held by the one thread that serves this slot's connection. Cleared only
    /// when a reused pair comes free (`Relay::release`), and for a probe slot
    /// whose open found nothing accepting in the job (`Relay::give_back`).
    used: AtomicBool,
    /// A reused pair that broke: it never carries another connection.
    spent: AtomicBool,
    /// [`Defeat::ReturnBeforeEnd`]: handed back in the middle of a connection.
    #[cfg(debug_assertions)]
    dirty: AtomicBool,
    /// True only while this pair is actually carrying bytes. `revoke` shuts
    /// down exactly these, so a pair in flight ends and a slot still waiting
    /// for its open is left able to answer that open with its reason.
    live: AtomicBool,
}

struct EndpointState {
    id: EndpointId,
    declared: Declared,
    slots: Vec<SlotState>,
    /// Connections counted against `max_connections`.
    claimed: AtomicU64,
}

/// What a relay has done, for an operator and for a test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub opened: u64,
    pub refused: u64,
    pub live: u64,
    pub carried_to_destination: u64,
    pub carried_to_job: u64,
    /// Every refusal reason, with how often it was the answer.
    pub reasons: BTreeMap<String, u64>,
    /// Every destination a pair actually connected to.
    pub connected: BTreeSet<String>,
    /// Connections carried by each stream endpoint, by name.
    pub connections: BTreeMap<String, u64>,
    /// How each vendor CONNECT tunnel ended, with how often.
    pub tunnel_ends: BTreeMap<String, u64>,
    /// How each datagram flow ended, with how often.
    pub flow_ends: BTreeMap<String, u64>,
    /// Datagram packets carried to the declared peer and back to the job.
    pub packets_to_destination: u64,
    pub packets_to_job: u64,
    /// Datagram packets the relay dropped, by reason.
    pub packets_dropped: BTreeMap<String, u64>,
}

struct Inner {
    incarnation: String,
    grant_id: [u8; 32],
    endpoints: Vec<EndpointState>,
    /// The whole table, so a defeated daemon can be shown reaching an endpoint
    /// this grant does not hold.
    declarations: Arc<Declarations>,
    /// Always finite. Only [`Relay::renew`] moves it, and only later. Every open, tunnel and
    /// datagram flow reads it again each time.
    expires_unix_ms: AtomicU64,
    /// Held while `revoked`, `fenced` or `closed` is set, and by [`Relay::renew`] over its check of
    /// them and its write, so a renewal never lands after one of them.
    window: Mutex<()>,
    clock: Arc<dyn Clock>,
    resolver: Arc<dyn Resolve>,
    ledger: Option<(Arc<Ledger>, String)>,
    revoked: AtomicBool,
    /// A policy-tightening transaction fences opens until it commits. Not a revocation.
    fenced: AtomicBool,
    /// The job's agent keeps a probe pair whose connect found nothing accepting open for the next
    /// probe, so the daemon may give that slot back (`Relay::reuse_refused_probes`).
    reuse_refused_probes: AtomicBool,
    /// The agent speaks [`PAIR_REUSE_WIRE`] (`Pairs::reuse_pairs`).
    reuse_pairs: AtomicBool,
    /// Signalled when a reused pair comes free or is spent.
    freed: (Mutex<()>, Condvar),
    closed: AtomicBool,
    stats: Mutex<Stats>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    listeners: Mutex<Vec<TcpListener>>,
    /// The bound host address of each `datagram_ingress` endpoint, and the
    /// thread that owns its socket. `close` joins the threads, so the ports
    /// are free when it returns.
    udp_ingress: Mutex<Vec<(String, SocketAddr, std::thread::JoinHandle<()>)>>,
    agent_gone: AtomicU64,
    /// The defeat switch, in a debug build only. A release build's `Defeat`
    /// has one variant, so there is nothing to keep and nothing to read.
    #[cfg(debug_assertions)]
    defeat: Defeat,
}

/// The daemon's half of one incarnation's relay.
#[derive(Clone)]
pub struct Relay {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay")
            .field("incarnation", &self.inner.incarnation)
            .field("grant", &hex::encode(self.inner.grant_id))
            .field("endpoints", &self.endpoint_ids().keys().collect::<Vec<_>>())
            .field("revoked", &self.inner.revoked.load(Ordering::SeqCst))
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .finish()
    }
}

/// One connection counted against its endpoint's `max_connections`.
struct Claim {
    relay: Relay,
    e: usize,
    kept: bool,
}

impl Claim {
    /// The connection opened: it stays counted, and the stats say so.
    fn keep(mut self) {
        self.kept = true;
        let name = self.relay.inner.endpoints[self.e].declared.name.clone();
        let mut g = self
            .relay
            .inner
            .stats
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *g.connections.entry(name).or_default() += 1;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.kept {
            self.relay.inner.endpoints[self.e]
                .claimed
                .fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The holder name a relay's reservation is charged under.
pub fn holder(incarnation: &str) -> String {
    format!("relay-{incarnation}")
}

impl Setup {
    /// Make every pair. Nothing is launched and no byte moves: this only
    /// creates the socketpairs, derives the ids and charges the budget. A
    /// refusal creates nothing and charges nothing.
    pub fn open(self) -> Result<Pairs, Refusal> {
        let Setup {
            incarnation,
            declarations,
            granted,
            health,
            expires_unix_ms,
            clock,
            resolver,
            ledger,
            defeat,
        } = self;
        // A release build has no defeat path to take and `Inner` keeps no
        // such field, so the switch is read nowhere.
        #[cfg(not(debug_assertions))]
        let _ = defeat;
        if expires_unix_ms <= clock.now_ms() {
            return Err(refuse(
                RELAY_EXPIRED,
                "a relay is granted with an expiry in the future",
            ));
        }
        // Resolve the granted names against the table first, so an undeclared
        // name costs nothing.
        // Only the debug-only defeat below adds to the list.
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut wanted = declarations.select(&granted, health)?;
        // The defeat: the daemon hands the job a control descriptor for every
        // endpoint it declares, not only the ones this grant names. Each extra
        // descriptor is the whole capability of that endpoint, so the job can
        // drive a pair to a destination its own grant does not hold. The
        // undefeated path builds exactly `granted` and nothing else, and sends
        // no descriptor at all after setup.
        #[cfg(debug_assertions)]
        if defeat == Defeat::LeakControlDescriptor {
            for d in declarations
                .all()
                .filter(|d| d.class.direction() == Direction::Egress)
            {
                if !wanted.iter().any(|w| w.name == d.name) {
                    wanted.push(d.clone());
                }
            }
        }
        #[cfg(debug_assertions)]
        let check_ports = defeat != Defeat::SkipJobPortCheck;
        #[cfg(not(debug_assertions))]
        let check_ports = true;
        let held: Vec<JobEndpoint> = wanted.iter().map(JobEndpoint::of).collect();
        check_grant(&held, check_ports)?;
        let total: u64 = wanted.iter().map(|d| u64::from(d.slots)).sum();
        if total > u64::from(MAX_SLOTS_PER_GRANT) {
            return Err(refuse(
                TOO_MANY_SLOTS,
                &format!(
                    "{total} slots across the grant, {MAX_SLOTS_PER_GRANT} is the bound; a relay \
                     is bounded by the pairs made at setup and never grows"
                ),
            ));
        }
        let buffer_bytes: u64 = wanted
            .iter()
            .map(|d| {
                u64::from(d.slots)
                    .saturating_mul(d.max_buffer_bytes)
                    .saturating_mul(2)
            })
            .sum();
        // The budget first: nothing is created for a relay the grant chain
        // cannot hold. The agent process is one pid, and each slot is one
        // connection with one buffer each way.
        if let Some((ledger, node)) = &ledger {
            let amount = Resources {
                pids: 1,
                connections: total,
                network_buffer_bytes: buffer_bytes,
                ..Resources::default()
            };
            ledger
                .reserve(ReserveRequest {
                    holder: holder(&incarnation),
                    node: node.clone(),
                    kind: Kind::Relay,
                    class: ResClass::Work,
                    amount,
                })
                .map_err(|e| {
                    let r = e.refusal();
                    refuse(RELAY_BUDGET, &format!("{}: {}", r.field, r.reason))
                })?;
        }
        let release = |ledger: &Option<(Arc<Ledger>, String)>| {
            if let Some((l, _)) = ledger {
                let _ = l.release_uncgrouped(&holder(&incarnation));
            }
        };
        let mut job_ends: Vec<OwnedFd> = Vec::new();
        let mut agent = AgentSpec::default();
        let mut states: Vec<EndpointState> = Vec::new();
        for d in &wanted {
            let id = EndpointId::derive(&incarnation, d);
            let first_fd = RELAY_FD_BASE + job_ends.len() as RawFd;
            let mut slots = Vec::with_capacity(d.slots as usize);
            for _ in 0..d.slots {
                match socketpair() {
                    Ok((job, daemon)) => {
                        job_ends.push(job);
                        slots.push(SlotState {
                            fd: daemon,
                            used: AtomicBool::new(false),
                            spent: AtomicBool::new(false),
                            #[cfg(debug_assertions)]
                            dirty: AtomicBool::new(false),
                            live: AtomicBool::new(false),
                        });
                    }
                    Err(e) => {
                        release(&ledger);
                        return Err(refuse(
                            RELAY_BUDGET,
                            &format!("a setup-time socketpair cannot be made: {e}"),
                        ));
                    }
                }
            }
            agent.endpoints.push(AgentEndpoint {
                endpoint: id,
                class: d.class,
                listen_port: match d.class.direction() {
                    Direction::Egress => d.listen_port,
                    _ => None,
                },
                job_port: match (&d.to, d.class.direction()) {
                    (
                        Target::JobPort { port } | Target::JobDatagram { port, .. },
                        Direction::Inbound | Direction::Probe,
                    ) => Some(*port),
                    _ => None,
                },
                first_fd,
                slots: d.slots,
                max_buffer_bytes: d.max_buffer_bytes,
                max_packet_bytes: match &d.to {
                    Target::Datagram {
                        max_packet_bytes, ..
                    }
                    | Target::JobDatagram {
                        max_packet_bytes, ..
                    } => Some(*max_packet_bytes),
                    _ => None,
                },
                #[cfg(debug_assertions)]
                one_job_socket: defeat == Defeat::OneJobSocket && d.class == Class::DatagramIngress,
            });
            states.push(EndpointState {
                id,
                declared: d.clone(),
                slots,
                claimed: AtomicU64::new(0),
            });
        }
        let mut h = Sha256::new();
        h.update(b"fastenv-relay-grant-v1\0");
        h.update(incarnation.as_bytes());
        for s in &states {
            h.update(s.id.bytes());
        }
        let grant_id: [u8; 32] = h.finalize().into();
        Ok(Pairs {
            job_ends,
            agent,
            relay: Relay {
                inner: Arc::new(Inner {
                    incarnation,
                    grant_id,
                    endpoints: states,
                    declarations,
                    expires_unix_ms: AtomicU64::new(expires_unix_ms),
                    window: Mutex::new(()),
                    clock,
                    resolver,
                    ledger,
                    revoked: AtomicBool::new(false),
                    fenced: AtomicBool::new(false),
                    reuse_refused_probes: AtomicBool::new(false),
                    reuse_pairs: AtomicBool::new(false),
                    freed: (Mutex::new(()), Condvar::new()),
                    closed: AtomicBool::new(false),
                    stats: Mutex::new(Stats::default()),
                    threads: Mutex::new(Vec::new()),
                    listeners: Mutex::new(Vec::new()),
                    udp_ingress: Mutex::new(Vec::new()),
                    agent_gone: AtomicU64::new(0),
                    #[cfg(debug_assertions)]
                    defeat,
                }),
            },
        })
    }
}

impl Relay {
    pub fn incarnation(&self) -> &str {
        &self.inner.incarnation
    }

    pub fn grant_id(&self) -> [u8; 32] {
        self.inner.grant_id
    }

    pub fn expires_unix_ms(&self) -> u64 {
        self.inner.expires_unix_ms.load(Ordering::SeqCst)
    }

    /// Move the expiry to `until_unix_ms`, and answer the expiry the relay then has. An earlier
    /// time moves nothing. A closed, revoked, fenced or already expired relay is refused by name
    /// and keeps its expiry: nothing revives one. A renewal changes only the expiry: it adds no
    /// pair, endpoint, destination or charge. Whether the authority behind the relay still stands
    /// is the daemon's decision (`wire_server`, "The relay window, renewed" in service-seam.md).
    pub fn renew(&self, until_unix_ms: u64) -> Result<u64, Refusal> {
        let _window = self.window();
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(refuse(RELAY_CLOSED, "the relay is closed"));
        }
        if self.inner.revoked.load(Ordering::SeqCst) {
            return Err(refuse(RELAY_REVOKED, "a revoked relay is not renewed"));
        }
        if self.inner.fenced.load(Ordering::SeqCst) {
            return Err(refuse(RELAY_POLICY_FENCED, "a fenced relay is not renewed"));
        }
        let expires = self.expires_unix_ms();
        if self.inner.clock.now_ms() >= expires {
            return Err(refuse(RELAY_EXPIRED, "an expired relay is not renewed"));
        }
        let next = expires.max(until_unix_ms);
        self.inner.expires_unix_ms.store(next, Ordering::SeqCst);
        Ok(next)
    }

    fn window(&self) -> std::sync::MutexGuard<'_, ()> {
        self.inner.window.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The endpoint ids this relay holds, by name. The id is the whole
    /// authority: it is derived at setup and never reissued.
    pub fn endpoint_ids(&self) -> BTreeMap<String, EndpointId> {
        self.inner
            .endpoints
            .iter()
            .map(|e| (e.declared.name.clone(), e.id))
            .collect()
    }

    pub fn stats(&self) -> Stats {
        self.inner
            .stats
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// How many opens ended because the agent was gone. A job whose agent died
    /// has no network at all, and nothing pretends otherwise.
    pub fn agent_gone(&self) -> u64 {
        self.inner.agent_gone.load(Ordering::SeqCst)
    }

    /// The host loopback addresses a declared ingress is reachable on, by
    /// endpoint name, once `start` has bound them.
    pub fn ingress_addrs(&self) -> BTreeMap<String, SocketAddr> {
        let mut out = BTreeMap::new();
        for l in self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            if let Ok(a) = l.local_addr() {
                if let Some(e) = self.inner.endpoints.iter().find(|e| {
                    e.declared.class == Class::Ingress && e.declared.listen_port == Some(a.port())
                }) {
                    out.insert(e.declared.name.clone(), a);
                }
            }
        }
        for (name, a, _) in self
            .inner
            .udp_ingress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            out.insert(name.clone(), *a);
        }
        out
    }

    /// Start serving. One thread per egress slot waits for the job's open; one
    /// acceptor per declared ingress listens on host loopback and spends a slot
    /// per connection; one thread per declared datagram ingress owns its host
    /// loopback UDP socket and every flow on it. Health slots are left for
    /// `probe`.
    ///
    /// Nothing here touches a route, a bridge, a firewall rule or any
    /// interface: the only host objects it makes are a loopback TCP listener or
    /// UDP socket for each declared ingress, in this process, as this uid.
    pub fn start(&self) -> Result<(), Refusal> {
        for (i, e) in self.inner.endpoints.iter().enumerate() {
            match e.declared.class.direction() {
                Direction::Egress => {
                    for s in 0..e.slots.len() {
                        let me = self.clone();
                        let h = std::thread::Builder::new()
                            .name("fastenv-relay-egress".to_owned())
                            .spawn(move || me.serve_egress_slot(i, s))
                            .map_err(|err| {
                                refuse(RELAY_BUDGET, &format!("a relay thread: {err}"))
                            })?;
                        self.inner
                            .threads
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(h);
                    }
                }
                Direction::Inbound if e.declared.class == Class::DatagramIngress => {
                    self.start_datagram_ingress(i)?;
                }
                Direction::Inbound => {
                    let port = e.declared.listen_port.unwrap_or_default();
                    // Loopback only. A declaration that named another address
                    // was refused at load; this is the second place that holds.
                    let listener =
                        TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                            .map_err(|err| {
                            refuse(
                                LISTEN_NOT_LOOPBACK,
                                &format!("127.0.0.1:{port} cannot be bound for ingress: {err}"),
                            )
                        })?;
                    let dup = listener.try_clone().map_err(|err| {
                        refuse(LISTEN_NOT_LOOPBACK, &format!("the ingress listener: {err}"))
                    })?;
                    self.inner
                        .listeners
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(listener);
                    let me = self.clone();
                    let h = std::thread::Builder::new()
                        .name("fastenv-relay-ingress".to_owned())
                        .spawn(move || me.serve_ingress(i, dup))
                        .map_err(|err| refuse(RELAY_BUDGET, &format!("a relay thread: {err}")))?;
                    self.inner
                        .threads
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(h);
                }
                Direction::Probe => {}
            }
        }
        Ok(())
    }

    /// The live check every open makes, before anything is resolved or
    /// connected. Expiry and revocation are checked here and nowhere else.
    fn admit(&self) -> Result<(), Refusal> {
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoExpiryCheck {
            return Ok(());
        }
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(refuse(RELAY_CLOSED, "the relay is closed"));
        }
        if self.inner.revoked.load(Ordering::SeqCst) {
            return Err(refuse(
                RELAY_REVOKED,
                "the relay grant was revoked; no pair opens and every live pair is closed",
            ));
        }
        if self.inner.fenced.load(Ordering::SeqCst) {
            return Err(refuse(
                RELAY_POLICY_FENCED,
                "a policy-tightening transaction fences this relay; no pair opens until it commits",
            ));
        }
        let now = self.inner.clock.now_ms();
        let expires = self.expires_unix_ms();
        if now >= expires {
            return Err(refuse(
                RELAY_EXPIRED,
                &format!("the relay grant expired at {expires} and it is {now}"),
            ));
        }
        Ok(())
    }

    fn note_refusal(&self, r: &Refusal) {
        let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
        g.refused += 1;
        let reason = reason_of(r).unwrap_or("unknown").to_owned();
        *g.reasons.entry(reason).or_default() += 1;
    }

    fn note_open(&self, to: &str) {
        let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
        g.opened += 1;
        g.live += 1;
        g.connected.insert(to.to_owned());
    }

    fn note_closed(&self, c: Carried) {
        let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
        g.live = g.live.saturating_sub(1);
        g.carried_to_destination += c.to_destination;
        g.carried_to_job += c.to_job;
    }

    /// Claim a slot and borrow its daemon-side descriptor. A slot is single
    /// use, so this succeeds at most once for each one. The descriptor stays
    /// owned by the relay: the caller carries bytes over it and never closes
    /// it.
    fn take(&self, e: usize, s: usize) -> Option<RawFd> {
        let slot = &self.inner.endpoints[e].slots[s];
        if slot.used.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(slot.fd.as_raw_fd())
    }

    /// Give back a probe slot whose open the agent refused because nothing in
    /// the job accepted. The pair carried no byte and the agent waits on it for
    /// the next open, so it is still unspent.
    fn give_back(&self, e: usize, s: usize) {
        if !self.inner.reuse_refused_probes.load(Ordering::SeqCst) {
            return;
        }
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::RefusedProbeSpendsPair {
            return;
        }
        if self.inner.endpoints[e].declared.class == Class::Health {
            self.inner.endpoints[e].slots[s]
                .used
                .store(false, Ordering::SeqCst);
        }
    }

    /// True when endpoint `e`'s pairs are framed and reused.
    fn reuses(&self, e: usize) -> bool {
        self.inner.reuse_pairs.load(Ordering::SeqCst)
            && !matches!(
                self.inner.endpoints[e].declared.class,
                Class::Datagram | Class::DatagramIngress
            )
    }

    /// A reused pair's connection ended in band: the pair is free.
    fn release(&self, e: usize, s: usize) {
        self.mark_live(e, s, false);
        self.inner.endpoints[e].slots[s]
            .used
            .store(false, Ordering::SeqCst);
        self.wake_waiters();
    }

    /// A reused pair broke, or its agent side sent what cannot be answered:
    /// shut it down for good. No other pair is touched.
    fn spend(&self, e: usize, s: usize) {
        let slot = &self.inner.endpoints[e].slots[s];
        slot.spent.store(true, Ordering::SeqCst);
        slot.used.store(true, Ordering::SeqCst);
        slot.live.store(false, Ordering::SeqCst);
        // SAFETY: a shutdown of a descriptor this relay owns for its whole
        // life, so the number cannot mean another socket.
        unsafe { libc::shutdown(slot.fd.as_raw_fd(), libc::SHUT_RDWR) };
        self.wake_waiters();
    }

    /// Free the pair if its connection ended in band, and spend it otherwise.
    fn settle(&self, e: usize, s: usize, clean: bool) {
        if clean {
            self.release(e, s);
        } else {
            self.spend(e, s);
        }
    }

    fn wake_waiters(&self) {
        let _held = self.inner.freed.0.lock().unwrap_or_else(|p| p.into_inner());
        self.inner.freed.1.notify_all();
    }

    /// Claim a free pair of a reused endpoint, waiting up to [`SLOT_WAIT`]
    /// while every one is busy. `None` when none came free, when every pair is
    /// spent, or when the relay is closed or revoked.
    fn wait_for_pair(&self, e: usize) -> Option<(usize, RawFd)> {
        let deadline = Instant::now() + SLOT_WAIT;
        let slots = &self.inner.endpoints[e].slots;
        loop {
            let held = self.inner.freed.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(got) = (0..slots.len()).find_map(|s| self.take(e, s).map(|fd| (s, fd))) {
                return Some(got);
            }
            if slots.iter().all(|s| s.spent.load(Ordering::SeqCst))
                || self.inner.closed.load(Ordering::SeqCst)
                || self.inner.revoked.load(Ordering::SeqCst)
                || Instant::now() >= deadline
            {
                return None;
            }
            // The tick bounds how long a close or a revocation goes unseen.
            drop(
                self.inner
                    .freed
                    .1
                    .wait_timeout(held, Duration::from_millis(20))
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
    }

    /// Count one connection against endpoint `e`'s `max_connections`. The claim
    /// is given back unless the connection opens ([`Claim::keep`]).
    fn claim_connection(&self, e: usize) -> Result<Claim, Refusal> {
        let ep = &self.inner.endpoints[e];
        let max = ep.declared.max_connections.unwrap_or(u64::MAX);
        if ep
            .claimed
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then(|| n + 1)
            })
            .is_err()
        {
            return Err(refuse(
                CONNECTIONS_EXHAUSTED,
                &format!(
                    "endpoint {:?} carries at most {max} connections and has carried them",
                    ep.declared.name
                ),
            ));
        }
        Ok(Claim {
            relay: self.clone(),
            e,
            kept: false,
        })
    }

    /// True when a revocation landed while a pair was past admission and not
    /// yet live, so `revoke` did not shut it. Read only after the slot is
    /// marked live.
    fn revoked_mid_connect(&self) -> bool {
        // The defeated relay authorizes once at setup, and revocation closes
        // nothing.
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoExpiryCheck {
            return false;
        }
        self.inner.revoked.load(Ordering::SeqCst)
    }

    /// Mark one slot's pair as carrying bytes, or as done.
    fn mark_live(&self, e: usize, s: usize, live: bool) {
        self.inner.endpoints[e].slots[s]
            .live
            .store(live, Ordering::SeqCst);
    }

    /// Which endpoint an open frame's id names, and whether that is the slot's
    /// own endpoint. Nothing else in the frame can pick one.
    fn endpoint_of_frame(&self, slot_endpoint: usize, open: &Open) -> Result<usize, Refusal> {
        let named = EndpointId::parse_hex(&open.endpoint);
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoEndpointBinding {
            if let Some(id) = named {
                if let Some(i) = self.inner.endpoints.iter().position(|e| e.id == id) {
                    return Ok(i);
                }
            }
            return Ok(slot_endpoint);
        }
        match named {
            Some(id) if id == self.inner.endpoints[slot_endpoint].id => Ok(slot_endpoint),
            _ => Err(refuse(
                ENDPOINT_MISMATCH,
                &format!(
                    "this slot carries endpoint {:?} and no other; an id is bound at setup and \
                     is not a request field",
                    self.inner.endpoints[slot_endpoint].declared.name
                ),
            )),
        }
    }

    /// Resolve the declared destination now. A literal address is the declared
    /// one; a name must resolve wholly inside the pinned set.
    fn destination(&self, d: &Declared) -> Result<SocketAddr, Refusal> {
        match &d.to {
            Target::Addr { addr, port } => Ok(SocketAddr::new(*addr, *port)),
            Target::JobPort { port } => Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), *port)),
            // A CONNECT endpoint has no destination of its own: the host is
            // read from the request and admitted by `serve_connect_slot`.
            Target::Connect { .. } => Err(refuse(
                CLASS_FLOW_MISMATCH,
                &format!("endpoint {:?} is a CONNECT endpoint", d.name),
            )),
            Target::Outside { host, port } => self.outside_destination(host, *port),
            Target::Datagram { addr, port, .. } => Ok(SocketAddr::new(*addr, *port)),
            Target::JobDatagram { port, .. } => {
                Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), *port))
            }
            Target::Dns {
                name,
                allowed,
                port,
            } => {
                if allowed.is_empty() {
                    return Err(refuse(
                        DNS_NOT_PINNED,
                        &format!("{name:?} names no allowed address"),
                    ));
                }
                let got = self.inner.resolver.resolve(name, *port).map_err(|e| {
                    refuse(DNS_UNRESOLVED, &format!("{name:?} does not resolve: {e}"))
                })?;
                if got.is_empty() {
                    return Err(refuse(
                        DNS_UNRESOLVED,
                        &format!("{name:?} resolves to nothing"),
                    ));
                }
                // The whole answer must be pinned. A name that has come to
                // mean one allowed and one other address is refused whole: the
                // allowed half is not a safe reading of a changed name.
                if let Some(bad) = got.iter().find(|a| !allowed.contains(&a.ip())) {
                    return Err(refuse(
                        DNS_NOT_DECLARED,
                        &format!(
                            "{name:?} resolves to {} which the operator did not declare; the \
                             answer is refused whole and no allowed address is substituted",
                            bad.ip()
                        ),
                    ));
                }
                let first = got
                    .iter()
                    .find(|a| allowed.contains(&a.ip()))
                    .copied()
                    .ok_or_else(|| {
                        refuse(
                            DNS_NOT_DECLARED,
                            &format!("{name:?} resolves to nothing declared"),
                        )
                    })?;
                Ok(SocketAddr::new(first.ip(), *port))
            }
        }
    }

    /// Resolve an outside endpoint's name now, by the daemon, and take the
    /// first usable answer at the declared port. The port is the
    /// declaration's whatever the resolver says, so an answer cannot move it.
    /// An unspecified, multicast or broadcast answer is not a host, and an
    /// answer that holds one is refused whole.
    fn outside_destination(&self, host: &str, port: u16) -> Result<SocketAddr, Refusal> {
        let got = self
            .inner
            .resolver
            .resolve(host, port)
            .map_err(|e| refuse(DNS_UNRESOLVED, &format!("{host:?} does not resolve: {e}")))?;
        let not_a_host = |ip: &IpAddr| match ip {
            IpAddr::V4(v4) => v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
            IpAddr::V6(v6) => v6.is_unspecified() || v6.is_multicast(),
        };
        if let Some(bad) = got.iter().find(|a| not_a_host(&a.ip())) {
            return Err(refuse(
                OUTSIDE_ANSWER_REFUSED,
                &format!(
                    "{host:?} resolves to {}, which is not a host; the answer is refused whole",
                    bad.ip()
                ),
            ));
        }
        got.first()
            .map(|a| SocketAddr::new(a.ip(), port))
            .ok_or_else(|| refuse(DNS_UNRESOLVED, &format!("{host:?} resolves to nothing")))
    }

    /// What a caller-chosen destination would be, for the defeat run only.
    #[cfg(debug_assertions)]
    fn caller_destination(&self, open: &Open) -> Option<SocketAddr> {
        let port = open.port?;
        let host = open.host.as_deref().or(open.addr.as_deref())?;
        let ip: IpAddr = host.parse().ok()?;
        Some(SocketAddr::new(ip, port))
    }

    /// Serve one egress slot: wait for the job's open, validate it, connect to
    /// the declared destination, then carry bytes until either side ends.
    fn serve_egress_slot(&self, e: usize, s: usize) {
        let Some(raw) = self.take(e, s) else {
            return;
        };
        // A reused pair serves one connection after another until it breaks.
        while self.serve_egress_open(e, s, raw) {}
    }

    /// Wait for one open on an egress slot and serve it. True when the pair is
    /// free again and waits for another open, which only a reused one is.
    fn serve_egress_open(&self, e: usize, s: usize, raw: RawFd) -> bool {
        // The job may call out at any time in its life, so the wait for its
        // open has no deadline of its own: it ticks until the open's first
        // byte is readable, or the relay is closed. Revocation and expiry are
        // not exits here: the open that follows is answered `relay-revoked` or
        // `relay-expired`, the job's deadline being the grant's expiry.
        loop {
            match poll_in(raw, FRAME_TIMEOUT) {
                Ok(true) => break,
                Ok(false) => {
                    if self.inner.closed.load(Ordering::SeqCst) {
                        return false;
                    }
                }
                Err(_) => {
                    self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
                    return false;
                }
            }
        }
        let open: Open = match read_frame(raw, FRAME_TIMEOUT) {
            Ok(Some(o)) => o,
            // The agent closed without opening, died, or sent what is not an
            // open: the job has no network through this slot and nothing is
            // invented for it.
            Ok(None) | Err(_) => {
                self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
                if self.reuses(e) {
                    self.spend(e, s);
                }
                return false;
            }
        };
        if self.inner.endpoints[e].declared.class == Class::VendorConnect {
            return self.serve_connect_slot(e, s, raw, &open);
        }
        if self.inner.endpoints[e].declared.class == Class::Datagram {
            self.serve_datagram_slot(e, s, raw, &open);
            return false;
        }
        let admitted = self
            .authorize_egress(e, &open)
            .and_then(|to| Ok((to, self.claim_connection(e)?)));
        match admitted {
            Ok((to, claim)) => {
                let cap = self.inner.endpoints[e].declared.max_buffer_bytes as usize;
                self.connect_and_pump(e, s, raw, to, cap, claim)
            }
            Err(r) => self.refuse_open(e, s, raw, &open, r),
        }
    }

    /// Answer a refused open. A reused pair carried nothing and takes the next
    /// open, unless the frame itself was at fault: then it is spent.
    fn refuse_open(&self, e: usize, s: usize, raw: RawFd, open: &Open, r: Refusal) -> bool {
        self.note_refusal(&r);
        let at_fault = open.names_a_destination()
            || matches!(
                reason_of(&r),
                Some(ENDPOINT_MISMATCH) | Some(CLASS_FLOW_MISMATCH)
            );
        let answered = write_frame(raw, &Reply::refused(r)).is_ok();
        if !self.reuses(e) {
            return false;
        }
        if at_fault || !answered {
            self.spend(e, s);
            return false;
        }
        true
    }

    /// Everything that must hold before a byte leaves the host, in the order
    /// that costs least: the grant, then the slot's own endpoint, then the
    /// frame, then the destination.
    fn authorize_egress(&self, e: usize, open: &Open) -> Result<SocketAddr, Refusal> {
        // The defeat honours a destination the frame names, after the grant.
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::CallerDestination {
            self.admit()?;
            if let Some(to) = self.caller_destination(open) {
                return Ok(to);
            }
        }
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::OutsideAnyHost
            && self.inner.endpoints[e].declared.class == Class::Outside
        {
            self.admit()?;
            if let (Some(host), Some(port)) = (open.host.as_deref(), open.port) {
                return self.outside_destination(host, port);
            }
        }
        let at = self.authorize_frame(e, open)?;
        self.destination(&self.inner.endpoints[at].declared)
    }

    /// The grant, the slot's own endpoint and the frame, for every egress
    /// open. Returns the endpoint the frame is admitted for.
    fn authorize_frame(&self, e: usize, open: &Open) -> Result<usize, Refusal> {
        self.admit()?;
        // A frame that names where to go is refused by name. The field is
        // parsed only so this refusal exists: ignoring it would read as
        // support.
        if open.names_a_destination() {
            return Err(refuse(
                CALLER_DESTINATION_REFUSED,
                "an open frame names no host, port or address; the destination is the \
                 operator's declaration for the endpoint this slot is bound to",
            ));
        }
        if open.path.is_some() {
            return Err(refuse(
                CLASS_FLOW_MISMATCH,
                "only a health open carries a path",
            ));
        }
        let at = self.endpoint_of_frame(e, open)?;
        let d = &self.inner.endpoints[at].declared;
        if d.class.direction() != Direction::Egress {
            return Err(refuse(
                CLASS_FLOW_MISMATCH,
                &format!("endpoint {:?} does not carry egress", d.name),
            ));
        }
        Ok(at)
    }

    /// Serve one vendor CONNECT slot. The frame is admitted exactly as any
    /// egress open is. The slot then speaks HTTP to the client in the job: the
    /// daemon reads one CONNECT request, admits it only for a declared
    /// `host:443`, checks the grant again, resolves and connects itself, and
    /// carries the tunnel inside its bounds. A refusal is an HTTP 403 whose
    /// `X-Fastenv-Refusal` header and body name the reason. Nothing falls
    /// back: no other host, port or path is tried.
    fn serve_connect_slot(&self, e: usize, s: usize, raw: RawFd, open: &Open) -> bool {
        let at = match self.authorize_frame(e, open) {
            Ok(at) => at,
            Err(r) => return self.refuse_open(e, s, raw, open, r),
        };
        let d = self.inner.endpoints[at].declared.clone();
        let Target::Connect {
            hosts,
            max_tunnel_bytes,
            idle_timeout_ms,
        } = &d.to
        else {
            let r = refuse(
                CLASS_FLOW_MISMATCH,
                &format!("endpoint {:?} is not a CONNECT endpoint", d.name),
            );
            return self.refuse_open(e, s, raw, open, r);
        };
        let reused = self.reuses(e);
        // Leave the pair as a failed write or read found it: spent.
        let broken = || {
            if reused {
                self.spend(e, s);
            }
            false
        };
        // The frame is admitted. What follows on the slot is the client's
        // HTTP, and every answer from here is HTTP too.
        if write_frame(raw, &Reply::ok()).is_err() {
            return broken();
        }
        let mut incoming = stream::Incoming::default();
        let head = read_connect_head(
            |buf, deadline| {
                if reused {
                    incoming.read_by(raw, buf, deadline)
                } else {
                    read_some_by(raw, buf, deadline)
                }
            },
            FRAME_TIMEOUT,
        );
        let (head, early) = match head {
            Ok(v) => v,
            Err(r) => return self.refuse_connect(e, s, raw, incoming, &r),
        };
        let host = match self.admit_connect(&head, hosts) {
            Ok(h) => h,
            Err(r) => return self.refuse_connect(e, s, raw, incoming, &r),
        };
        // The request may have waited: the grant is checked again before any
        // byte leaves the host.
        let claim = match self.admit().and_then(|()| self.claim_connection(at)) {
            Ok(c) => c,
            Err(r) => return self.refuse_connect(e, s, raw, incoming, &r),
        };
        let to = match self.inner.resolver.resolve(&host, CONNECT_PORT) {
            Ok(got) if !got.is_empty() => got[0],
            Ok(_) => {
                let r = refuse(DNS_UNRESOLVED, &format!("{host:?} resolves to nothing"));
                return self.refuse_connect(e, s, raw, incoming, &r);
            }
            Err(err) => {
                let r = refuse(DNS_UNRESOLVED, &format!("{host:?} does not resolve: {err}"));
                return self.refuse_connect(e, s, raw, incoming, &r);
            }
        };
        let mut stream = match TcpStream::connect_timeout(&to, CONNECT_TIMEOUT) {
            Ok(st) => st,
            Err(err) => {
                let r = refuse(
                    DESTINATION_UNREACHABLE,
                    &format!("{host}:{CONNECT_PORT} at {to} did not accept: {err}"),
                );
                return self.refuse_connect(e, s, raw, incoming, &r);
            }
        };
        const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";
        if !reused && write_all(raw, ESTABLISHED).is_err() {
            return false;
        }
        if !early.is_empty() && io::Write::write_all(&mut stream, &early).is_err() {
            return broken();
        }
        claim.keep();
        self.note_open(&format!("{host}:{CONNECT_PORT}"));
        self.mark_live(e, s, true);
        let me = self.clone();
        let stop = move || -> Option<&'static str> {
            #[cfg(debug_assertions)]
            if me.inner.defeat == Defeat::NoExpiryCheck {
                return None;
            }
            if me.inner.closed.load(Ordering::SeqCst) || me.inner.revoked.load(Ordering::SeqCst) {
                return Some(TUNNEL_REVOKED);
            }
            if me.inner.clock.now_ms() >= me.expires_unix_ms() {
                return Some(TUNNEL_EXPIRED);
            }
            None
        };
        let bound = TunnelBound {
            max_bytes: max_tunnel_bytes.saturating_sub(early.len() as u64),
            idle: Duration::from_millis(*idle_timeout_ms),
            stop: &stop,
        };
        let peer = stream.into_raw_fd();
        let cap = d.max_buffer_bytes as usize;
        let (mut carried, ended, clean) = if reused {
            let done = stream::carry(
                raw,
                Some(peer),
                cap,
                stream::Carry {
                    incoming,
                    first: ESTABLISHED.to_vec(),
                    bound: Some(&bound),
                    ..stream::Carry::default()
                },
            );
            (done.carried, done.ended, done.clean)
        } else {
            let (carried, ended) = pump_with(raw, peer, cap, Some(&bound)).unwrap_or_default();
            (carried, ended, false)
        };
        carried.to_destination += early.len() as u64;
        // SAFETY: a descriptor this function took ownership of.
        unsafe { libc::close(peer) };
        if !reused && ended.is_some() {
            // The relay ended the tunnel, so the job's end must see it end:
            // a shutdown of a descriptor this relay owns for its whole life.
            // SAFETY: as above.
            unsafe { libc::shutdown(raw, libc::SHUT_RDWR) };
        }
        self.mark_live(e, s, false);
        self.note_closed(carried);
        {
            let mut g = self.inner.stats.lock().unwrap_or_else(|p| p.into_inner());
            *g.tunnel_ends
                .entry(ended.unwrap_or(TUNNEL_PEER_CLOSED).to_owned())
                .or_default() += 1;
        }
        if reused {
            self.settle(e, s, clean);
        }
        clean
    }

    /// Admit one CONNECT request head against the endpoint's declared hosts.
    /// Returns the host, lowercased. The order is the cheapest refusal first:
    /// the method, the authority form, an IP literal, the port, the host.
    fn admit_connect(&self, head: &[u8], hosts: &[String]) -> Result<String, Refusal> {
        let target = connect_target(head)?;
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::ConnectAnyHost {
            return Ok(target);
        }
        if !hosts.iter().any(|h| h == &target) {
            return Err(refuse(
                CONNECT_HOST_NOT_DECLARED,
                &format!(
                    "{target}:{CONNECT_PORT} is not one of this endpoint's declared hosts \
                     {hosts:?}; a caller-chosen host is never admitted"
                ),
            ));
        }
        Ok(target)
    }

    /// Answer a refused CONNECT on the slot, by name, and end the connection.
    /// Not a fallback: the client learns why and nothing else is tried. True
    /// when the pair is reused and free again.
    fn refuse_connect(
        &self,
        e: usize,
        s: usize,
        raw: RawFd,
        incoming: stream::Incoming,
        r: &Refusal,
    ) -> bool {
        self.note_refusal(r);
        if self.reuses(e) {
            let done = stream::carry(
                raw,
                None,
                MAX_FRAME_BYTES,
                stream::Carry {
                    incoming,
                    first: connect_refusal_response(r),
                    drain: Some(FRAME_TIMEOUT),
                    ..stream::Carry::default()
                },
            );
            self.settle(e, s, done.clean);
            return done.clean;
        }
        let _ = write_all(raw, &connect_refusal_response(r));
        // SAFETY: a shutdown of a descriptor this relay owns for its whole
        // life, so the number cannot mean another socket.
        unsafe { libc::shutdown(raw, libc::SHUT_RDWR) };
        false
    }

    /// Connect to the declared destination and carry one connection. True when
    /// the pair is reused and free again.
    fn connect_and_pump(
        &self,
        e: usize,
        s: usize,
        slot: RawFd,
        to: SocketAddr,
        cap: usize,
        claim: Claim,
    ) -> bool {
        let reused = self.reuses(e);
        let stream = match TcpStream::connect_timeout(&to, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(e_) => {
                let r = refuse(
                    DESTINATION_UNREACHABLE,
                    &format!("the declared destination {to} did not accept: {e_}"),
                );
                self.note_refusal(&r);
                if write_frame(slot, &Reply::refused(r)).is_ok() {
                    return reused;
                }
                if reused {
                    self.spend(e, s);
                }
                return false;
            }
        };
        // Live before the revocation is read again: a revoke that lands from
        // here on sees the slot live and shuts it, and one that landed during
        // the connect, when the slot was not yet live, is seen here.
        self.mark_live(e, s, true);
        if self.revoked_mid_connect() {
            self.mark_live(e, s, false);
            let r = refuse(
                RELAY_REVOKED,
                "the relay grant was revoked while this pair was connecting; it never opened",
            );
            self.note_refusal(&r);
            let _ = write_frame(slot, &Reply::refused(r));
            if reused {
                self.spend(e, s);
            } else {
                // SAFETY: a shutdown of a descriptor this relay owns for its
                // whole life, so the number cannot mean another socket.
                unsafe { libc::shutdown(slot, libc::SHUT_RDWR) };
            }
            return false;
        }
        if write_frame(slot, &Reply::ok()).is_err() {
            self.mark_live(e, s, false);
            if reused {
                self.spend(e, s);
            }
            return false;
        }
        claim.keep();
        self.note_open(&to.to_string());
        let peer = stream.into_raw_fd();
        let (carried, clean) = if reused {
            let done = stream::carry(slot, Some(peer), cap, stream::Carry::default());
            (done.carried, done.clean)
        } else {
            (pump(slot, peer, cap).unwrap_or_default(), false)
        };
        // SAFETY: a descriptor this function took ownership of.
        unsafe { libc::close(peer) };
        self.mark_live(e, s, false);
        self.note_closed(carried);
        if reused && !clean {
            self.spend(e, s);
        }
        clean
    }

    /// Accept on the declared ingress listener and give each connection one
    /// pair. A reused endpoint whose pairs are all busy holds the connection
    /// until one comes free, up to [`SLOT_WAIT`]. With none to give the
    /// connection is closed: the bound is the pairs made at setup, and nothing
    /// grows it.
    fn serve_ingress(&self, e: usize, listener: TcpListener) {
        let mut next = 0usize;
        loop {
            let (stream, _) = match listener.accept() {
                Ok(v) => v,
                Err(_) => return,
            };
            if self.inner.closed.load(Ordering::SeqCst) {
                return;
            }
            let claim = match self.claim_connection(e) {
                Ok(c) => c,
                Err(r) => {
                    self.note_refusal(&r);
                    drop(stream);
                    continue;
                }
            };
            let slot = if self.reuses(e) {
                self.wait_for_pair(e)
            } else {
                loop {
                    if next >= self.inner.endpoints[e].slots.len() {
                        break None;
                    }
                    let at = next;
                    next += 1;
                    if let Some(fd) = self.take(e, at) {
                        break Some((at, fd));
                    }
                }
            };
            let Some((at, fd)) = slot else {
                let r = refuse(
                    SLOTS_EXHAUSTED,
                    &format!(
                        "endpoint {:?} was granted {} pairs at setup and every one is {}",
                        self.inner.endpoints[e].declared.name,
                        self.inner.endpoints[e].slots.len(),
                        if self.reuses(e) {
                            "carrying a connection or spent"
                        } else {
                            "spent"
                        }
                    ),
                );
                self.note_refusal(&r);
                drop(stream);
                continue;
            };
            let me = self.clone();
            let h = std::thread::Builder::new()
                .name("fastenv-relay-inbound".to_owned())
                .spawn(move || me.serve_inbound_pair(e, at, fd, stream, claim));
            match h {
                Ok(h) => {
                    let mut threads = self.inner.threads.lock().unwrap_or_else(|p| p.into_inner());
                    // A long-lived ingress accepts without end: keep only the
                    // handles of threads still running.
                    threads.retain(|t| !t.is_finished());
                    threads.push(h);
                }
                Err(_) => return,
            }
        }
    }

    /// One accepted ingress connection: open the slot toward the agent, which
    /// connects to the job's own loopback port, then carry bytes.
    fn serve_inbound_pair(&self, e: usize, at: usize, raw: RawFd, stream: TcpStream, claim: Claim) {
        let reused = self.reuses(e);
        #[cfg(debug_assertions)]
        let dirty = self.inner.endpoints[e].slots[at]
            .dirty
            .swap(false, Ordering::SeqCst);
        #[cfg(not(debug_assertions))]
        let dirty = false;
        if let Err(r) = self.admit() {
            self.note_refusal(&r);
            if reused {
                self.release(e, at);
            }
            return;
        }
        // A reused pair the agent cannot be asked on, or answers out of step
        // on, never carries another connection.
        let spend = || {
            if reused {
                self.spend(e, at);
            }
        };
        let id = self.inner.endpoints[e].id;
        // A pair handed back early (the defeat) is still in the earlier
        // connection, so it is carried on with no open.
        if !dirty {
            if write_frame(raw, &Open::of(&id, 0)).is_err() {
                self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
                spend();
                return;
            }
            match read_frame::<Reply>(raw, FRAME_TIMEOUT) {
                Ok(Some(r)) if r.ok => {}
                Ok(Some(r)) => {
                    let unreachable = r
                        .refusal
                        .as_ref()
                        .is_some_and(|x| reason_of(x) == Some(DESTINATION_UNREACHABLE));
                    if let Some(refusal) = r.refusal {
                        self.note_refusal(&refusal);
                    }
                    // The agent connected to nothing and waits on a reused
                    // pair for the next open.
                    if reused && unreachable {
                        self.release(e, at);
                    } else {
                        spend();
                    }
                    return;
                }
                _ => {
                    self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
                    spend();
                    return;
                }
            }
        }
        // As in `connect_and_pump`: live first, then the revocation read
        // again, so a revoke during the reply wait above still reaches it.
        self.mark_live(e, at, true);
        if self.revoked_mid_connect() {
            self.mark_live(e, at, false);
            self.note_refusal(&refuse(
                RELAY_REVOKED,
                "the relay grant was revoked while this pair was connecting; it never opened",
            ));
            // SAFETY: a shutdown of a descriptor this relay owns for its whole
            // life. The accepted connection is dropped unserved.
            unsafe { libc::shutdown(raw, libc::SHUT_RDWR) };
            spend();
            return;
        }
        claim.keep();
        let name = self.inner.endpoints[e].declared.name.clone();
        self.note_open(&format!("job:{name}"));
        let cap = self.inner.endpoints[e].declared.max_buffer_bytes as usize;
        let peer = stream.into_raw_fd();
        let (carried, clean) = if reused {
            #[cfg(debug_assertions)]
            let early = !dirty && self.inner.defeat == Defeat::ReturnBeforeEnd;
            #[cfg(not(debug_assertions))]
            let early = false;
            let done = stream::carry(
                raw,
                Some(peer),
                cap,
                stream::Carry {
                    return_before_end: early,
                    ..stream::Carry::default()
                },
            );
            #[cfg(debug_assertions)]
            if early && done.clean {
                self.inner.endpoints[e].slots[at]
                    .dirty
                    .store(true, Ordering::SeqCst);
            }
            (done.carried, done.clean)
        } else {
            (pump(raw, peer, cap).unwrap_or_default(), false)
        };
        // SAFETY: a descriptor this function took ownership of.
        unsafe { libc::close(peer) };
        self.mark_live(e, at, false);
        self.note_closed(carried);
        if reused {
            self.settle(e, at, clean);
        }
    }

    /// Probe the job's readiness through a declared health endpoint with an
    /// HTTP GET. The path must be one the operator scoped; nothing else is
    /// ever asked for, so a health endpoint is not a way into the job. An
    /// endpoint that scopes no path refuses every HTTP probe.
    pub fn probe(&self, name: &str, path: &str, timeout: Duration) -> Result<Readiness, Refusal> {
        let (e, at, raw) = self.open_probe(name, Some(path), timeout)?;
        self.note_open(&format!("health:{name}{path}"));
        self.mark_live(e, at, true);
        let mut incoming = stream::Incoming::default();
        let status = http_status_line(raw, self.reuses(e), &mut incoming, path, timeout);
        self.end_probe(e, at, raw, incoming, timeout, false);
        self.http_readiness(name, path, status)
    }

    /// Probe the job's readiness through a declared health endpoint with a
    /// TCP connect to the endpoint's job port and nothing more. The agent
    /// connects inside the job and answers the open; that answer is the whole
    /// probe, and no byte is sent to the job. The pair is then shut down, so
    /// the job sees its client close. A port that speaks TCP and never HTTP,
    /// such as Postgres, is ready as soon as it accepts.
    pub fn probe_tcp(&self, name: &str, timeout: Duration) -> Result<Readiness, Refusal> {
        let (e, at, raw) = self.open_probe(name, None, timeout)?;
        self.note_open(&format!("health:{name}"));
        self.mark_live(e, at, true);
        // The defeat: the old daemon asked a tcp probe for an HTTP answer.
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::TcpProbeAsHttp {
            let mut incoming = stream::Incoming::default();
            let status = http_status_line(raw, self.reuses(e), &mut incoming, "/", timeout);
            self.end_probe(e, at, raw, incoming, timeout, true);
            return self.http_readiness(name, "/", status);
        }
        self.end_probe(e, at, raw, stream::Incoming::default(), timeout, true);
        let port = match self.inner.endpoints[e].declared.to {
            Target::JobPort { port } => port,
            _ => 0,
        };
        Ok(Readiness {
            endpoint: name.to_owned(),
            path: String::new(),
            status: 0,
            ready: true,
            status_line: format!("tcp: the job accepted a connection on port {port}"),
        })
    }

    /// End a probe's connection. A reused pair ends it in band and comes free;
    /// any other pair is spent, and `shutdown` closes it so the job sees its
    /// client close.
    fn end_probe(
        &self,
        e: usize,
        at: usize,
        raw: RawFd,
        incoming: stream::Incoming,
        timeout: Duration,
        shutdown: bool,
    ) {
        if self.reuses(e) {
            let done = stream::carry(
                raw,
                None,
                MAX_FRAME_BYTES,
                stream::Carry {
                    incoming,
                    drain: Some(timeout),
                    ..stream::Carry::default()
                },
            );
            self.settle(e, at, done.clean);
        } else {
            if shutdown {
                // SAFETY: a shutdown of a descriptor this relay owns for its
                // whole life; the slot is spent, so nothing else uses it.
                unsafe { libc::shutdown(raw, libc::SHUT_RDWR) };
            }
            self.mark_live(e, at, false);
        }
        self.note_closed(Carried::default());
    }

    /// The part every readiness probe shares: the grant, the declared health
    /// endpoint, the path scope when an HTTP probe names one, one spent slot,
    /// and the agent's answer to the open. A `None` path is a `tcp` probe, and
    /// its open frame carries no path. Returns the endpoint, the slot and the
    /// daemon's end of it.
    fn open_probe(
        &self,
        name: &str,
        path: Option<&str>,
        timeout: Duration,
    ) -> Result<(usize, usize, RawFd), Refusal> {
        self.admit()?;
        let Some(e) = self
            .inner
            .endpoints
            .iter()
            .position(|e| e.declared.name == name && e.declared.class == Class::Health)
        else {
            let r = refuse(
                HEALTH_NOT_DECLARED,
                &format!("no health endpoint {name:?} is declared for this incarnation"),
            );
            self.note_refusal(&r);
            return Err(r);
        };
        let d = self.inner.endpoints[e].declared.clone();
        if let Some(path) = path {
            if !d.health_paths.iter().any(|p| p == path) {
                let r = refuse(
                    HEALTH_PATH_NOT_SCOPED,
                    &format!(
                        "{path:?} is not one of the scoped health paths {:?} of endpoint {name:?}",
                        d.health_paths
                    ),
                );
                self.note_refusal(&r);
                return Err(r);
            }
        }
        let slot = if self.reuses(e) {
            self.wait_for_pair(e)
        } else {
            (0..self.inner.endpoints[e].slots.len()).find_map(|s| self.take(e, s).map(|fd| (s, fd)))
        };
        let Some((at, raw)) = slot else {
            let r = refuse(
                SLOTS_EXHAUSTED,
                &format!(
                    "endpoint {name:?} was granted {} probe pairs at setup and every one is spent",
                    self.inner.endpoints[e].slots.len()
                ),
            );
            self.note_refusal(&r);
            return Err(r);
        };
        let mut open = Open::of(&self.inner.endpoints[e].id, 0);
        open.path = path.map(str::to_owned);
        let spend = || {
            if self.reuses(e) {
                self.spend(e, at);
            }
        };
        if write_frame(raw, &open).is_err() {
            spend();
            self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
            let r = refuse(AGENT_GONE, "the relay agent in the job is gone");
            self.note_refusal(&r);
            return Err(r);
        }
        match read_frame::<Reply>(raw, timeout) {
            Ok(Some(r)) if r.ok => Ok((e, at, raw)),
            Ok(Some(r)) => {
                let named = r.refusal.is_some();
                let refusal = r.refusal.unwrap_or_else(|| {
                    refuse(DESTINATION_UNREACHABLE, "the job refused the probe")
                });
                // Nothing in the job accepted: the agent connected to nothing,
                // carried no byte and waits on this pair for the next open, so
                // the slot is given back rather than spent. A probe of a slow
                // start then spends no pair until it connects.
                let unreachable = named && reason_of(&refusal) == Some(DESTINATION_UNREACHABLE);
                if self.reuses(e) {
                    #[cfg(debug_assertions)]
                    let unreachable =
                        unreachable && self.inner.defeat != Defeat::RefusedProbeSpendsPair;
                    self.settle(e, at, unreachable);
                } else if unreachable {
                    self.give_back(e, at);
                }
                self.note_refusal(&refusal);
                Err(refusal)
            }
            _ => {
                spend();
                self.inner.agent_gone.fetch_add(1, Ordering::SeqCst);
                let r = refuse(AGENT_GONE, "the relay agent in the job answered nothing");
                self.note_refusal(&r);
                Err(r)
            }
        }
    }

    /// The readiness an HTTP status line reports: ready on a 2xx.
    fn http_readiness(
        &self,
        name: &str,
        path: &str,
        status: io::Result<String>,
    ) -> Result<Readiness, Refusal> {
        let status = match status {
            Ok(s) => s,
            Err(e) => {
                let r = refuse(
                    DESTINATION_UNREACHABLE,
                    &format!("the readiness path {path:?} answered nothing: {e}"),
                );
                self.note_refusal(&r);
                return Err(r);
            }
        };
        let code = status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        Ok(Readiness {
            endpoint: name.to_owned(),
            path: path.to_owned(),
            status: code,
            ready: (200..300).contains(&code),
            status_line: status,
        })
    }

    /// Poll a scoped health path with HTTP until it answers ready or `within`
    /// passes.
    pub fn wait_ready(
        &self,
        name: &str,
        path: &str,
        within: Duration,
    ) -> Result<Readiness, Refusal> {
        self.wait_until(within, || self.probe(name, path, Duration::from_secs(2)))
    }

    /// Poll a health endpoint with a TCP connect until the job accepts or
    /// `within` passes.
    pub fn wait_ready_tcp(&self, name: &str, within: Duration) -> Result<Readiness, Refusal> {
        self.wait_until(within, || self.probe_tcp(name, Duration::from_secs(2)))
    }

    fn wait_until(
        &self,
        within: Duration,
        probe: impl Fn() -> Result<Readiness, Refusal>,
    ) -> Result<Readiness, Refusal> {
        let deadline = Instant::now() + within;
        let mut last;
        loop {
            let r = probe();
            let done = match &r {
                Ok(v) => v.ready,
                // A refusal of the scope, the grant or the declaration is the
                // answer: retrying it cannot change it.
                Err(e) => !matches!(
                    reason_of(e),
                    Some(DESTINATION_UNREACHABLE) | Some(AGENT_GONE)
                ),
            };
            last = Some(r);
            if done || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        last.expect("the loop runs at least once")
    }

    /// Revoke the grant. Every pair already carrying bytes is shut down both
    /// ways, so revocation reaches work in flight and not only the next open,
    /// and every pair still unspent stays readable just far enough to answer
    /// its next open with `relay-revoked`: a job learns why it was cut off
    /// rather than being handed a dead descriptor with no reason.
    pub fn revoke(&self) {
        {
            let _window = self.window();
            self.inner.revoked.store(true, Ordering::SeqCst);
        }
        // The defeated relay authorizes once at setup: revocation is a flag
        // nothing consults, and it closes nothing either.
        #[cfg(debug_assertions)]
        if self.inner.defeat == Defeat::NoExpiryCheck {
            return;
        }
        self.shutdown_pairs(true);
    }

    /// Fence new opens for a policy-tightening transaction. Pairs already carrying bytes go on until
    /// the transaction enforces. Idempotent.
    pub fn fence(&self) {
        let _window = self.window();
        self.inner.fenced.store(true, Ordering::SeqCst);
    }

    /// Say that the job's agent keeps a refused probe pair open for the next probe, which only a
    /// launcher listing `relay-probe-reuse` does. Until it is said, every probe spends its pair, as
    /// an older agent needs: it stops reading a pair once it has answered on it.
    pub fn reuse_refused_probes(&self, on: bool) {
        self.inner.reuse_refused_probes.store(on, Ordering::SeqCst);
    }

    pub fn unfence(&self) {
        self.inner.fenced.store(false, Ordering::SeqCst);
    }

    pub fn is_fenced(&self) -> bool {
        self.inner.fenced.load(Ordering::SeqCst)
    }

    pub fn is_revoked(&self) -> bool {
        self.inner.revoked.load(Ordering::SeqCst)
    }

    /// True while any daemon-side end of this relay is still carrying a pair that has been opened.
    pub fn live_pairs(&self) -> u64 {
        self.inner
            .endpoints
            .iter()
            .flat_map(|e| e.slots.iter())
            .filter(|s| s.live.load(Ordering::SeqCst))
            .count() as u64
    }

    /// How many of this relay's server threads (one per egress slot, one per
    /// ingress acceptor and one per accepted ingress pair) have not returned.
    pub fn running_threads(&self) -> usize {
        self.inner
            .threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|h| !h.is_finished())
            .count()
    }

    /// Close the relay and give back everything it was charged. Every pair
    /// ends, spent or not; the job keeps no network after it.
    pub fn close(&self) {
        let window = self.window();
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        drop(window);
        self.shutdown_pairs(false);
        // Closing the listeners makes the acceptors return.
        for l in self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
        {
            // Connecting once wakes an acceptor that is blocked in `accept`.
            if let Ok(a) = l.local_addr() {
                let _ = TcpStream::connect_timeout(&a, Duration::from_millis(50));
            }
            drop(l);
        }
        // Each datagram ingress thread reads `closed` within one tick, ends
        // its flows and drops its socket.
        let flows = std::mem::take(
            &mut *self
                .inner
                .udp_ingress
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for (_, _, h) in flows {
            let _ = h.join();
        }
        if let Some((ledger, _)) = &self.inner.ledger {
            let _ = ledger.release_uncgrouped(&holder(&self.inner.incarnation));
        }
    }

    /// Shut down daemon-side ends, which ends a pair that is carrying bytes
    /// and makes the agent's own side read EOF. `spent_only` leaves the pairs
    /// nobody has opened yet alone, so their next open is still answered with
    /// the reason they are refused.
    fn shutdown_pairs(&self, live_only: bool) {
        for e in &self.inner.endpoints {
            // A live datagram flow, either way, is ended by its own loop within one tick
            // of the revocation, which closes its peer socket and answers the
            // job by name (`relay_datagram.rs`), so its pair stays readable
            // for that answer. `close` still shuts every pair.
            if live_only && matches!(e.declared.class, Class::Datagram | Class::DatagramIngress) {
                continue;
            }
            for s in &e.slots {
                if live_only && !s.live.load(Ordering::SeqCst) {
                    continue;
                }
                // SAFETY: a shutdown of a descriptor this relay owns for its
                // whole life, so the number cannot mean another socket.
                unsafe { libc::shutdown(s.fd.as_raw_fd(), libc::SHUT_RDWR) };
            }
        }
    }

    /// True while the relay still has an unspent pair for `name`.
    pub fn has_slot(&self, name: &str) -> bool {
        self.inner
            .endpoints
            .iter()
            .enumerate()
            .filter(|(_, e)| e.declared.name == name)
            .any(|(at, e)| {
                let reused = self.reuses(at);
                e.slots.iter().any(|s| {
                    // A reused pair that a server thread holds is not spent.
                    let gone = if reused { &s.spent } else { &s.used };
                    !gone.load(Ordering::SeqCst)
                })
            })
    }

    /// The whole operator table this daemon holds, for a report.
    pub fn declarations(&self) -> &Declarations {
        &self.inner.declarations
    }
}

/// Ask `path` for one HTTP/1.0 answer over a probe pair and read its status
/// line, within `timeout`. A `framed` pair carries both inside `DATA` frames.
fn http_status_line(
    raw: RawFd,
    framed: bool,
    incoming: &mut stream::Incoming,
    path: &str,
    timeout: Duration,
) -> io::Result<String> {
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nUser-Agent: fastenv-relay\r\n\
         Connection: close\r\n\r\n"
    );
    if framed {
        stream::send_data(raw, request.as_bytes())?;
    } else {
        write_all(raw, request.as_bytes())?;
    }
    let deadline = Instant::now() + timeout;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head.len() < 512 {
        let more = if framed {
            incoming.read_by(raw, &mut byte, deadline)? > 0
        } else {
            read_exact_by(raw, &mut byte, deadline)?
        };
        if !more {
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).trim().to_owned())
}

/// What a readiness probe found: the HTTP status at a scoped path, or, for a
/// `tcp` probe, an accepted connect with an empty `path` and `status` 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    pub endpoint: String,
    pub path: String,
    pub status: u16,
    pub ready: bool,
    pub status_line: String,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The daemon holds the only daemon-side ends, so dropping the relay is
        // what a daemon that dies does: every pair closes with it.
        for e in &self.endpoints {
            for s in &e.slots {
                // SAFETY: a shutdown of a descriptor this relay still owns;
                // the `OwnedFd` is dropped after this, which closes it.
                unsafe { libc::shutdown(s.fd.as_raw_fd(), libc::SHUT_RDWR) };
            }
        }
        if let Some((ledger, _)) = &self.ledger {
            if !self.closed.load(Ordering::SeqCst) {
                let _ = ledger.release_uncgrouped(&holder(&self.incarnation));
            }
        }
    }
}

// ---- the proposed seam, now implemented -------------------------------------

impl crate::network::RelayAuthority for Relay {
    type RelayPair = Readiness;
    type Error = Refusal;

    /// The only pair a caller can ask for after setup is a readiness probe on a
    /// scoped path: a payload pair is one of the setup-time socketpairs and is
    /// never created on demand.
    fn open_pair(
        &self,
        intent: &crate::network::NetworkIntent,
        endpoint: &crate::network::RelayEndpoint,
    ) -> Result<Readiness, Refusal> {
        if intent.grant_id != self.inner.grant_id {
            return Err(refuse(
                ENDPOINT_NOT_GRANTED,
                "the intent names another relay grant",
            ));
        }
        let Some(e) = self
            .inner
            .endpoints
            .iter()
            .find(|e| e.id.bytes() == endpoint.endpoint_id)
        else {
            return Err(refuse(
                ENDPOINT_NOT_GRANTED,
                "no endpoint of this grant has that id",
            ));
        };
        // An endpoint that scopes a path is probed there with HTTP; one that
        // scopes none serves only a `tcp` probe.
        match e.declared.health_paths.first().cloned() {
            Some(path) => self.probe(&e.declared.name, &path, Duration::from_secs(2)),
            None => self.probe_tcp(&e.declared.name, Duration::from_secs(2)),
        }
    }

    fn revoke(&self, grant_id: &[u8; 32]) -> Result<(), Refusal> {
        if grant_id != &self.inner.grant_id {
            return Err(refuse(
                ENDPOINT_NOT_GRANTED,
                "the revocation names another relay grant",
            ));
        }
        Relay::revoke(self);
        Ok(())
    }
}

// ---- the agent, inside the job ----------------------------------------------

/// The relay agent: the half of the relay that runs inside the job's network
/// namespace, as a sibling of the workload under the job's PID 1.
///
/// It holds the job's ends of the setup-time socketpairs and nothing else. It
/// never learns a host destination, and it cannot create one: for an egress
/// endpoint it listens on the declared loopback port inside the job and hands
/// each connection to one slot, and for an inbound endpoint it waits for the
/// daemon's open and connects to the declared loopback port inside the job.
///
/// The workload itself holds no relay descriptor: `ns::exec_job` closes every
/// descriptor above the status fd before `execve`, and the agent's are all
/// above it ([`RELAY_FD_BASE`]).
pub mod agent {
    use super::*;

    /// Serve the table until every endpoint is done. Returns the exit code.
    pub fn run(spec: &AgentSpec) -> i32 {
        let reuse = spec.wire == Some(PAIR_REUSE_WIRE);
        let mut handles = Vec::new();
        for e in &spec.endpoints {
            match e.class.direction() {
                Direction::Egress if e.class == Class::Datagram => {
                    let e = e.clone();
                    match std::thread::Builder::new()
                        .name("relay-agent-datagram".to_owned())
                        .spawn(move || super::datagram::agent_flow(&e))
                    {
                        Ok(h) => handles.push(h),
                        Err(_) => return 1,
                    }
                }
                Direction::Egress => {
                    let e = e.clone();
                    match std::thread::Builder::new()
                        .name("relay-agent-listen".to_owned())
                        .spawn(move || listen(&e, reuse))
                    {
                        Ok(h) => handles.push(h),
                        Err(_) => return 1,
                    }
                }
                Direction::Inbound if e.class == Class::DatagramIngress => {
                    let shared = super::datagram::JobSocket::default();
                    for s in 0..e.slots {
                        let (e, shared) = (e.clone(), shared.clone());
                        match std::thread::Builder::new()
                            .name("relay-agent-datagram-ingress".to_owned())
                            .spawn(move || {
                                super::datagram::agent_ingress(&e, e.first_fd + s as RawFd, &shared)
                            }) {
                            Ok(h) => handles.push(h),
                            Err(_) => return 1,
                        }
                    }
                }
                Direction::Inbound | Direction::Probe => {
                    for s in 0..e.slots {
                        let e = e.clone();
                        match std::thread::Builder::new()
                            .name("relay-agent-inbound".to_owned())
                            .spawn(move || inbound(&e, e.first_fd + s as RawFd, reuse))
                        {
                            Ok(h) => handles.push(h),
                            Err(_) => return 1,
                        }
                    }
                }
            }
        }
        for h in handles {
            let _ = h.join();
        }
        0
    }

    /// One pair of an egress endpoint, as the agent holds it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PairState {
        Free,
        Busy,
        Spent,
    }

    /// The pairs of one egress endpoint, and the signal that one changed.
    type Pool = Arc<(Mutex<Vec<PairState>>, Condvar)>;

    /// The next pair for a new connection. Without reuse a pair is taken once.
    /// With it a connection waits up to [`SLOT_WAIT`] for a busy pair.
    fn take_pair(pool: &Pool, reuse: bool) -> Option<usize> {
        let deadline = Instant::now() + SLOT_WAIT;
        let mut pairs = pool.0.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(i) = pairs.iter().position(|p| *p == PairState::Free) {
                pairs[i] = PairState::Busy;
                return Some(i);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if !reuse || left.is_zero() || pairs.iter().all(|p| *p == PairState::Spent) {
                return None;
            }
            pairs = pool
                .1
                .wait_timeout(pairs, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Listen on the endpoint's declared loopback port inside the job, and give
    /// each accepted connection one setup-time pair. With none to give the
    /// connection is closed: there is no new descriptor to make and nothing to
    /// grow.
    fn listen(e: &AgentEndpoint, reuse: bool) {
        let Some(port) = e.listen_port else {
            return;
        };
        let Ok(listener) =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
        else {
            // Say so on the job's own output, which the capture takes, then
            // exit the whole agent: a relay that cannot listen is not a relay
            // that half works, and a live sibling thread would keep this
            // process alive so the parent could not see the failure and retry.
            eprintln!("fastenv-relay: cannot listen on 127.0.0.1:{port}");
            // SAFETY: the agent is a forked process; exit without running the
            // parent's atexit handlers.
            unsafe { libc::_exit(1) };
        };
        let pool: Pool = Arc::new((
            Mutex::new(vec![PairState::Free; e.slots as usize]),
            Condvar::new(),
        ));
        loop {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let Some(at) = take_pair(&pool, reuse) else {
                eprintln!(
                    "fastenv-relay: endpoint {} has no pair free of its {} setup-time pairs",
                    e.endpoint.hex(),
                    e.slots
                );
                drop(stream);
                continue;
            };
            let fd = e.first_fd + at as RawFd;
            let (e, pool) = (e.clone(), pool.clone());
            if std::thread::Builder::new()
                .name("fastenv-relay-egress".to_owned())
                .spawn(move || {
                    let free = egress(&e, fd, stream, reuse);
                    if !free {
                        // SAFETY: the pair is spent; nothing else in the agent
                        // holds it, and its number is never used again.
                        unsafe { libc::close(fd) };
                    }
                    let state = if free {
                        PairState::Free
                    } else {
                        PairState::Spent
                    };
                    pool.0.lock().unwrap_or_else(|p| p.into_inner())[at] = state;
                    pool.1.notify_all();
                })
                .is_err()
            {
                return;
            }
        }
    }

    /// One accepted connection inside the job: open the pair by naming the id
    /// the daemon bound to it, and carry bytes if the daemon admits it. The
    /// frame names no destination, because the agent has none to name. True
    /// when the pair is reused and free again.
    fn egress(e: &AgentEndpoint, fd: RawFd, stream: TcpStream, reuse: bool) -> bool {
        if write_frame(fd, &Open::of(&e.endpoint, 0)).is_err() {
            return false;
        }
        match read_frame::<Reply>(fd, FRAME_TIMEOUT) {
            Ok(Some(r)) if r.ok => {}
            Ok(Some(r)) => {
                if let Some(x) = r.refusal {
                    // A CONNECT client in the job reads the refusal by name
                    // as HTTP, so a revoked or expired grant says why.
                    if e.class == Class::VendorConnect {
                        let mut stream = stream;
                        let _ = io::Write::write_all(&mut stream, &connect_refusal_response(&x));
                    }
                    eprintln!("fastenv-relay: refused: {x}");
                }
                return reuse;
            }
            _ => return false,
        }
        let peer = stream.into_raw_fd();
        let cap = e.max_buffer_bytes as usize;
        let free = if reuse {
            stream::carry(fd, Some(peer), cap, stream::Carry::default()).clean
        } else {
            let _ = pump(fd, peer, cap);
            false
        };
        // SAFETY: a descriptor this function took ownership of.
        unsafe { libc::close(peer) };
        free
    }

    /// One inbound or probe slot: wait for the daemon's open, check that it
    /// names this slot's own endpoint, connect to the declared loopback port
    /// inside the job, then carry bytes.
    ///
    /// A probe slot whose connect found nothing accepting answers the open
    /// with `destination-unreachable` and waits for the next open on the same
    /// pair: no byte reached the job and the pair carried nothing, so the
    /// daemon gives the slot back and a slow start does not spend the
    /// endpoint's pairs (`fastenv-snapshot-reports-health`). A pair that
    /// connected is spent, unless the pair is reused: then every connection
    /// that ends in band leaves it waiting for the next open.
    fn inbound(e: &AgentEndpoint, fd: RawFd, reuse: bool) {
        loop {
            // A reused pair may wait idle for the job's whole life.
            if reuse {
                loop {
                    match poll_in(fd, FRAME_TIMEOUT) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(_) => return,
                    }
                }
            }
            if !inbound_once(e, fd, reuse) {
                return;
            }
        }
    }

    /// One open on an inbound or probe slot. True when the slot is still
    /// unspent and waits for another open: a probe whose connect found nothing
    /// accepting, and on a reused pair any such connect and any connection
    /// that ended in band.
    fn inbound_once(e: &AgentEndpoint, fd: RawFd, reuse: bool) -> bool {
        let open: Open = match read_frame(fd, Duration::from_secs(86_400)) {
            Ok(Some(o)) => o,
            _ => return false,
        };
        let named = EndpointId::parse_hex(&open.endpoint);
        if named != Some(e.endpoint) {
            let _ = write_frame(
                fd,
                &Reply::refused(refuse(
                    ENDPOINT_MISMATCH,
                    "this slot carries one endpoint and no other",
                )),
            );
            return false;
        }
        let Some(port) = e.job_port else {
            let _ = write_frame(
                fd,
                &Reply::refused(refuse(
                    CLASS_FLOW_MISMATCH,
                    "the endpoint declares no port inside the job",
                )),
            );
            return false;
        };
        let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let stream = match TcpStream::connect_timeout(&to, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(err) => {
                let answered = write_frame(
                    fd,
                    &Reply::refused(refuse(
                        DESTINATION_UNREACHABLE,
                        &format!("nothing in the job accepts on 127.0.0.1:{port}: {err}"),
                    )),
                )
                .is_ok();
                return answered && (reuse || e.class == Class::Health);
            }
        };
        if write_frame(fd, &Reply::ok()).is_err() {
            return false;
        }
        let peer = stream.into_raw_fd();
        let cap = e.max_buffer_bytes as usize;
        let free = if reuse {
            stream::carry(fd, Some(peer), cap, stream::Carry::default()).clean
        } else {
            let _ = pump(fd, peer, cap);
            false
        };
        // SAFETY: a descriptor this function took ownership of.
        unsafe { libc::close(peer) };
        if !free {
            // SAFETY: the pair is spent; nothing else in the agent holds it.
            unsafe { libc::close(fd) };
        }
        free
    }
}

/// The whole capability one relay descriptor carries, for the side that holds
/// the job's end of a slot: write the open frame, read the answer, then carry
/// bytes. The agent uses exactly this, and nothing else is reachable through a
/// slot. It is public so that a test can hold a descriptor the way a job does.
pub mod job {
    use super::*;

    /// Write the open frame and read the answer.
    pub fn open(fd: RawFd, frame: &Open) -> io::Result<Reply> {
        write_frame(fd, frame)?;
        read_frame(fd, FRAME_TIMEOUT)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }

    /// Send payload bytes on an opened slot.
    pub fn send(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
        write_all(fd, bytes)
    }

    /// Receive up to `buf.len()` payload bytes within `timeout`.
    pub fn recv(fd: RawFd, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        read_some_by(fd, buf, Instant::now() + timeout)
    }

    /// Whether any control message — a descriptor — ever arrives on a slot.
    /// This module sends none, so the answer is always zero; a test asserts it
    /// rather than taking the claim on trust.
    pub fn control_messages_waiting(fd: RawFd) -> io::Result<usize> {
        let mut byte = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut control = [0u8; 256];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        // SAFETY: a peek with a valid msghdr over buffers owned here.
        let n = unsafe {
            libc::recvmsg(
                fd,
                &mut msg,
                libc::MSG_PEEK | libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            return Err(e);
        }
        let mut count = 0usize;
        // SAFETY: cmsg walking over the control buffer recvmsg just filled.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    count += 1;
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        Ok(count)
    }
}

// ---- the reused stream pair ----------------------------------------------------

#[path = "relay_stream.rs"]
mod stream;

// ---- the datagram class --------------------------------------------------------

#[path = "relay_datagram.rs"]
mod datagram;
pub use datagram::{job_datagram, FlowFrame};

/// Every loopback address this module is willing to bind or connect to on the
/// host side, for a reader checking that nothing else is reachable.
pub fn loopback_only(a: &SocketAddr) -> bool {
    match a.ip() {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST || v4.is_loopback(),
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST || v6.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::SystemClock;

    fn declared(name: &str, class: Class, port: u16) -> Declared {
        Declared {
            name: name.to_owned(),
            class,
            protocol: "tcp".to_owned(),
            listen_port: match class.direction() {
                Direction::Probe => None,
                _ => Some(port),
            },
            to: match class.direction() {
                Direction::Egress => Target::Addr {
                    addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    port: 9,
                },
                _ => Target::JobPort { port: 8080 },
            },
            slots: 2,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: match class {
                Class::Health => vec!["/healthz".to_owned()],
                _ => vec![],
            },
        }
    }

    #[test]
    fn a_declaration_refuses_every_protocol_but_tcp_and_every_mismatched_class() {
        let mut d = declared("db", Class::Database, 5432);
        d.protocol = "udp".to_owned();
        let r = d.check().expect_err("udp has no relay");
        assert_eq!(reason_of(&r), Some(PROTOCOL_UNSUPPORTED));
        assert_eq!(
            r.missing_capability.as_deref(),
            Some("relay:protocol-unsupported")
        );
        for p in ["quic", "unix", "http", ""] {
            let mut d = declared("db", Class::Database, 5432);
            d.protocol = p.to_owned();
            assert_eq!(
                reason_of(&d.check().expect_err("not tcp")),
                Some(PROTOCOL_UNSUPPORTED),
                "{p} must be refused by name"
            );
        }
        // An egress class pointing inward, and an ingress class pointing out.
        let mut d = declared("db", Class::Database, 5432);
        d.to = Target::JobPort { port: 1 };
        assert_eq!(
            reason_of(&d.check().expect_err("inward database")),
            Some(CLASS_FLOW_MISMATCH)
        );
        let mut d = declared("web", Class::Ingress, 8080);
        d.to = Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 80,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("outward ingress")),
            Some(CLASS_FLOW_MISMATCH)
        );
        // A health endpoint scopes paths, and only a health endpoint does. It
        // may scope none: it then serves only a `tcp` probe, and an `http`
        // probe on it is refused by name at probe time
        // (`an_http_probe_needs_a_scoped_path_and_an_endpoint_with_none_refuses_it`).
        let mut d = declared("probe", Class::Health, 0);
        d.health_paths.clear();
        d.check()
            .expect("a health endpoint with no path serves a tcp probe");
        assert!(Declarations::load(vec![d]).is_ok());
        let mut d = declared("probe", Class::Health, 0);
        d.health_paths = vec!["/ok?x=1".to_owned()];
        assert_eq!(
            reason_of(&d.check().expect_err("a query is not a path")),
            Some(HEALTH_PATH_NOT_SCOPED)
        );
        let mut d = declared("db", Class::Database, 5432);
        d.health_paths = vec!["/healthz".to_owned()];
        assert_eq!(
            reason_of(&d.check().expect_err("not a health endpoint")),
            Some(CLASS_FLOW_MISMATCH)
        );
        // A DNS destination pins its addresses.
        let mut d = declared("db", Class::Database, 5432);
        d.to = Target::Dns {
            name: "db.internal".to_owned(),
            allowed: vec![],
            port: 5432,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("unpinned dns")),
            Some(DNS_NOT_PINNED)
        );
        let mut d = declared("db", Class::Database, 5432);
        d.to = Target::Dns {
            name: "*.internal".to_owned(),
            allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port: 5432,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("a wildcard is not a name")),
            Some(HOST_UNSUPPORTED)
        );
        // The bounds.
        let mut d = declared("db", Class::Database, 5432);
        d.slots = MAX_SLOTS_PER_GRANT + 1;
        assert_eq!(
            reason_of(&d.check().expect_err("too many slots")),
            Some(TOO_MANY_SLOTS)
        );
        let mut d = declared("db", Class::Database, 5432);
        d.max_buffer_bytes = MAX_BUFFER_BYTES + 1;
        assert_eq!(
            reason_of(&d.check().expect_err("buffer too large")),
            Some(BUFFER_OUT_OF_RANGE)
        );
        assert!(declared("db", Class::Database, 5432).check().is_ok());
    }

    fn datagram_ingress(max_flows: u32) -> Declared {
        Declared {
            name: "queue-in".to_owned(),
            class: Class::DatagramIngress,
            protocol: "quic".to_owned(),
            listen_port: Some(7443),
            to: Target::JobDatagram {
                port: 8443,
                max_packet_bytes: 1_500,
                max_packets: 10_000,
                idle_timeout_ms: 20_000,
                max_flows,
            },
            slots: max_flows,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        }
    }

    #[test]
    fn a_datagram_ingress_declaration_loads_and_its_bad_forms_are_refused() {
        let why = |d: Declared| {
            let r = Declarations::load(vec![d]).expect_err("refused at load");
            reason_of(&r).unwrap_or_default().to_owned()
        };
        // The declared form, as an operator writes it.
        let table = Declarations::from_json(
            r#"[{"name":"queue-in","class":"datagram_ingress","protocol":"quic","listen_port":7443,
                 "to":{"kind":"job_datagram","port":8443,"max_packet_bytes":1500,"max_packets":10000,
                       "idle_timeout_ms":20000,"max_flows":8},
                 "slots":8,"max_buffer_bytes":65536}]"#,
        )
        .expect("a datagram ingress with 8 flows loads");
        assert_eq!(table.get("queue-in"), Some(&datagram_ingress(8)));
        assert_eq!(table.ingress_names(), vec!["queue-in"]);
        assert!(table.egress_names().is_empty());
        let mut udp = datagram_ingress(8);
        udp.protocol = "udp".to_owned();
        assert!(Declarations::load(vec![udp]).is_ok());
        for ok in [1, MAX_DATAGRAM_FLOWS] {
            assert!(
                Declarations::load(vec![datagram_ingress(ok)]).is_ok(),
                "{ok}"
            );
        }

        for bad in [0, 65] {
            assert_eq!(
                why(datagram_ingress(bad)),
                DATAGRAM_LIMIT_OUT_OF_RANGE,
                "{bad}"
            );
        }
        let mut d = datagram_ingress(8);
        d.slots = 1;
        assert_eq!(why(d), DATAGRAM_FLOW_SLOTS);
        let mut d = datagram_ingress(8);
        d.protocol = "tcp".to_owned();
        assert_eq!(why(d), PROTOCOL_UNSUPPORTED);
        // A `datagram` target on it.
        let mut d = datagram_ingress(1);
        d.to = Target::Datagram {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 8443,
            max_packet_bytes: 1_500,
            max_packets: 10,
            idle_timeout_ms: 1_000,
        };
        assert_eq!(why(d), CLASS_FLOW_MISMATCH);
        let mut d = datagram_ingress(8);
        d.to = Target::JobPort { port: 8443 };
        assert_eq!(why(d), CLASS_FLOW_MISMATCH);
        // A `job_datagram` target on another class, whatever protocol it takes.
        for class in Class::ALL {
            if class == Class::DatagramIngress {
                continue;
            }
            let mut d = datagram_ingress(1);
            d.class = class;
            if class != Class::Datagram {
                d.protocol = "tcp".to_owned();
            }
            if class == Class::Health {
                d.listen_port = None;
            }
            // An outside endpoint's name is its destination, so that rule refuses it first.
            let mut want = CLASS_FLOW_MISMATCH;
            if class == Class::Outside {
                d.name = "api.example.com:443".to_owned();
                want = NAME_INVALID;
            }
            assert_eq!(why(d), want, "{class:?}");
        }
        // The flow bounds are the `datagram` class's, and the job port is a port.
        let bounds = |f: fn(&mut u16, &mut u32, &mut u64, &mut u64)| {
            let mut d = datagram_ingress(2);
            if let Target::JobDatagram {
                port,
                max_packet_bytes,
                max_packets,
                idle_timeout_ms,
                ..
            } = &mut d.to
            {
                f(port, max_packet_bytes, max_packets, idle_timeout_ms);
            }
            why(d)
        };
        assert_eq!(bounds(|p, _, _, _| *p = 0), HOST_UNSUPPORTED);
        assert_eq!(bounds(|_, b, _, _| *b = 1_199), DATAGRAM_LIMIT_OUT_OF_RANGE);
        assert_eq!(bounds(|_, _, n, _| *n = 0), DATAGRAM_LIMIT_OUT_OF_RANGE);
        assert_eq!(bounds(|_, _, _, i| *i = 10), DATAGRAM_LIMIT_OUT_OF_RANGE);
        let mut d = datagram_ingress(2);
        d.listen_port = None;
        assert_eq!(why(d), HOST_UNSUPPORTED);
        // A job port the agent itself listens on would send host packets back out.
        let mut out = declared("out", Class::Database, 8443);
        out.listen_port = Some(8443);
        let table = Declarations::load(vec![datagram_ingress(2), out]).expect("the table");
        let granted = ["queue-in".to_owned(), "out".to_owned()];
        let r = table.admit_grant(&granted, None).expect_err("one job port");
        assert_eq!(reason_of(&r), Some(HOST_UNSUPPORTED));
    }

    #[test]
    fn an_endpoint_id_is_the_incarnation_and_the_whole_declaration() {
        let d = declared("db", Class::Database, 5432);
        let a = EndpointId::derive("inc-1", &d);
        assert_eq!(a, EndpointId::derive("inc-1", &d));
        assert_ne!(a, EndpointId::derive("inc-2", &d));
        let mut moved = d.clone();
        moved.to = Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
            port: 9,
        };
        assert_ne!(
            a,
            EndpointId::derive("inc-1", &moved),
            "a changed destination is a different endpoint, so a live id cannot be re-pointed"
        );
        let mut wider = d.clone();
        wider.slots += 1;
        assert_ne!(a, EndpointId::derive("inc-1", &wider));
        assert_eq!(EndpointId::parse_hex(&a.hex()), Some(a));
        assert_eq!(EndpointId::parse_hex("nope"), None);
    }

    #[test]
    fn a_table_refuses_a_duplicate_name_and_a_reused_loopback_port() {
        let ok = Declarations::load(vec![
            declared("queue", Class::Queue, 5001),
            declared("db", Class::Database, 5432),
            declared("web", Class::Ingress, 8080),
            declared("probe", Class::Health, 0),
        ])
        .expect("a valid table");
        assert_eq!(ok.egress_names(), vec!["db", "queue"]);
        assert_eq!(ok.ingress_names(), vec!["web"]);
        assert_eq!(
            ok.health(),
            vec![HealthEndpoint {
                name: "probe".to_owned(),
                port: 8080,
                paths: vec!["/healthz".to_owned()],
            }]
        );
        let dup = Declarations::load(vec![
            declared("db", Class::Database, 5432),
            declared("db", Class::Queue, 5001),
        ])
        .expect_err("a duplicate name");
        assert_eq!(reason_of(&dup), Some(NAME_INVALID));
        // The daemon's listeners are all on one host, so two inbound
        // endpoints cannot share a host port.
        let port = Declarations::load(vec![
            declared("web", Class::Ingress, 9001),
            declared("api", Class::Ingress, 9001),
        ])
        .expect_err("a reused host port");
        assert_eq!(reason_of(&port), Some(HOST_UNSUPPORTED));
        // An egress and an ingress endpoint may share a number: one port is
        // inside the job's namespace and one is on the host.
        Declarations::load(vec![
            declared("db", Class::Database, 5432),
            declared("web", Class::Ingress, 5432),
        ])
        .expect("two sides, two spaces");
    }

    /// One incarnation's setup over `table`, as `granted` and `health` name it.
    fn grant_setup(
        table: &Arc<Declarations>,
        granted: &[&str],
        health: Option<u16>,
        defeat: Defeat,
    ) -> Result<Pairs, Refusal> {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Setup {
            incarnation: "inc-grant".to_owned(),
            declarations: Arc::clone(table),
            granted: granted.iter().map(|s| s.to_string()).collect(),
            health,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat,
        }
        .open()
    }

    /// The refusal of a grant, naming `reason` and every one of `named`.
    fn refused_naming(r: Result<Pairs, Refusal>, reason: &str, named: &[&str]) {
        let r = r.expect_err("the grant is refused");
        assert_eq!(reason_of(&r), Some(reason), "{r}");
        for word in named {
            assert!(r.reason.contains(word), "{word} is not named: {r}");
        }
    }

    /// An egress listener on job port `listen` toward host port `to`.
    fn egress_to(name: &str, listen: u16, to: u16) -> Declared {
        let mut d = declared(name, Class::Database, listen);
        d.to = Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: to,
        };
        d
    }

    /// An ingress from host port `listen` to job port `job`.
    fn ingress_to(name: &str, listen: u16, job: u16) -> Declared {
        let mut d = declared(name, Class::Ingress, listen);
        d.to = Target::JobPort { port: job };
        d
    }

    #[test]
    fn job_side_ports_are_not_checked_across_the_table() {
        // The table of the consumer finding's refusal a.
        let table = Declarations::load(vec![
            egress_to("a", 8091, 8091),
            ingress_to("b", 8091, 8091),
        ])
        .expect("two endpoints, which two jobs may hold");
        assert_eq!(table.egress_names(), vec!["a"]);
        assert_eq!(table.ingress_names(), vec!["b"]);

        let many = |n: u16| {
            (0..n)
                .map(|i| declared(&format!("db-{i}"), Class::Database, 6_000 + i))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            Declarations::load(many(20)).expect("20 endpoints").len(),
            20
        );
        Declarations::load(many(256)).expect("the table bound");
        let over = Declarations::load(many(257)).expect_err("past the table bound");
        assert_eq!(reason_of(&over), Some(TOO_MANY_ENDPOINTS));
    }

    #[test]
    fn a_grant_that_crosses_job_side_ports_is_refused_at_setup() {
        let mut list = vec![egress_to("a", 8091, 8091), ingress_to("b", 8091, 8091)];
        for i in 0..17 {
            let mut d = declared(&format!("db-{i}"), Class::Database, 6_000 + i);
            d.slots = 1;
            list.push(d);
        }
        // The health endpoint of the service on job port 8091, and one on
        // another port.
        for (name, port) in [("s-health", 8091), ("w-health", 8092)] {
            let mut d = declared(name, Class::Health, 0);
            d.to = Target::JobPort { port };
            list.push(d);
        }
        let table = Arc::new(Declarations::load(list).expect("the table"));

        // Declaration and grant order do not decide it.
        for granted in [["a", "b"], ["b", "a"]] {
            refused_naming(
                grant_setup(&table, &granted, None, Defeat::None),
                HOST_UNSUPPORTED,
                &["8091", "\"a\"", "\"b\""],
            );
        }
        grant_setup(&table, &["a"], None, Defeat::None).expect("a alone");
        grant_setup(&table, &["b"], None, Defeat::None).expect("b alone");

        let seventeen: Vec<String> = (0..17).map(|i| format!("db-{i}")).collect();
        let seventeen: Vec<&str> = seventeen.iter().map(String::as_str).collect();
        refused_naming(
            grant_setup(&table, &seventeen, None, Defeat::None),
            TOO_MANY_ENDPOINTS,
            &["17"],
        );
        grant_setup(&table, &seventeen[..16], None, Defeat::None).expect("16 endpoints");
        // The health endpoint is one of the incarnation's endpoints.
        refused_naming(
            grant_setup(&table, &seventeen[..16], Some(8092), Defeat::None),
            TOO_MANY_ENDPOINTS,
            &["17"],
        );

        // An incarnation holds the health endpoint of its own readiness port
        // and no other, so another service's health endpoint on job port 8091
        // does not cross this job's listener there.
        let other = grant_setup(&table, &["a"], Some(8092), Defeat::None).expect("its own health");
        assert_eq!(
            other.relay.endpoint_ids().keys().collect::<Vec<_>>(),
            vec!["a", "w-health"]
        );
        refused_naming(
            grant_setup(&table, &["a"], Some(8091), Defeat::None),
            HOST_UNSUPPORTED,
            &["8091", "\"a\"", "\"s-health\""],
        );
        // An ingress and the readiness of the same job server name one job
        // port. That is the ordinary case and stays allowed.
        grant_setup(&table, &["b"], Some(8091), Defeat::None).expect("one server");

        // The same question, asked before anything is made.
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        table
            .admit_grant(&names(&["a"]), None)
            .expect("a alone is admitted");
        let r = table
            .admit_grant(&names(&["a", "b"]), None)
            .expect_err("a crossed grant");
        assert_eq!(reason_of(&r), Some(HOST_UNSUPPORTED));

        // Two health endpoints on one job port: readiness is admitted by port,
        // so one port would name two path sets.
        let first = declared("probe", Class::Health, 0);
        let mut second = declared("probe2", Class::Health, 0);
        second.health_paths = vec!["/admin".to_owned()];
        let two = Arc::new(Declarations::load(vec![first, second]).expect("the table"));
        refused_naming(
            grant_setup(&two, &[], Some(8080), Defeat::None),
            HOST_UNSUPPORTED,
            &["8080", "\"probe\"", "\"probe2\""],
        );
        grant_setup(&two, &[], None, Defeat::None).expect("no readiness, no health endpoint");
    }

    #[test]
    fn two_egress_listeners_on_one_port_are_one_jobs_conflict_only() {
        let table = Arc::new(
            Declarations::load(vec![
                egress_to("db-blue", 5432, 15_432),
                egress_to("db-green", 5432, 25_432),
            ])
            .expect("two endpoints on one job listen port load"),
        );
        refused_naming(
            grant_setup(&table, &["db-blue", "db-green"], None, Defeat::None),
            HOST_UNSUPPORTED,
            &["5432", "\"db-blue\"", "\"db-green\""],
        );
        let blue = grant_setup(&table, &["db-blue"], None, Defeat::None).expect("one job");
        let green = grant_setup(&table, &["db-green"], None, Defeat::None).expect("another job");
        assert_eq!(blue.agent.endpoints[0].listen_port, Some(5432));
        assert_eq!(green.agent.endpoints[0].listen_port, Some(5432));
    }

    /// Whether something listens on `127.0.0.1:port`, read without connecting,
    /// so no pair of the listener's endpoint is spent.
    fn listening(port: u16) -> bool {
        let local = format!("0100007F:{port:04X}");
        std::fs::read_to_string("/proc/net/tcp")
            .expect("/proc/net/tcp")
            .lines()
            .any(|l| {
                let mut f = l.split_whitespace().skip(1);
                f.next() == Some(local.as_str()) && f.nth(1) == Some("0A")
            })
    }

    /// Defeat run: skip the setup check and one job holds egress `a` and
    /// ingress `b` on one job port. The agent's inbound connection for `b`
    /// lands in the agent's own egress listener, and the daemon carries it out
    /// to `a`'s host destination: the declared ingress exposes the egress path.
    #[test]
    fn defeat_run_without_the_setup_check_an_ingress_lands_in_the_jobs_own_egress_listener() {
        let free = || {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("the address").port()
        };
        let destination = TcpListener::bind("127.0.0.1:0").expect("a's destination");
        let to = destination.local_addr().expect("the address").port();
        let (job_port, mut host_port) = (free(), free());
        while host_port == job_port {
            host_port = free();
        }
        let table = Arc::new(
            Declarations::load(vec![
                egress_to("a", job_port, to),
                ingress_to("b", host_port, job_port),
            ])
            .expect("the table"),
        );

        // The real check refuses the grant.
        refused_naming(
            grant_setup(&table, &["a", "b"], None, Defeat::None),
            HOST_UNSUPPORTED,
            &[&job_port.to_string()],
        );

        let Pairs {
            job_ends,
            agent: spec,
            relay,
        } = grant_setup(&table, &["a", "b"], None, Defeat::SkipJobPortCheck).expect("defeated");
        relay.start().expect("start");
        // One agent row per endpoint with one pair each, at the descriptor
        // this process holds.
        let mut ends = job_ends.into_iter();
        let rows: Vec<AgentEndpoint> = spec
            .endpoints
            .iter()
            .map(|e| {
                let mut mine = ends.by_ref().take(e.slots as usize);
                let mut row = e.clone();
                row.first_fd = mine.next().expect("a pair").into_raw_fd();
                row.slots = 1;
                mine.for_each(drop);
                row
            })
            .collect();
        std::thread::spawn(move || {
            agent::run(&AgentSpec {
                endpoints: rows,
                wire: None,
            })
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !listening(job_port) {
            assert!(Instant::now() < deadline, "the agent never listened");
            std::thread::sleep(Duration::from_millis(10));
        }

        // A host client of the ingress. No server of the job exists: what
        // answers it is `a`'s destination on the host.
        let mut client =
            TcpStream::connect(("127.0.0.1", host_port)).expect("the declared ingress");
        io::Write::write_all(&mut client, b"via-ingress\n").expect("send");
        let got = accepted(&destination, Duration::from_secs(10));
        assert_eq!(
            got.as_deref(),
            Some(b"via-ingress\n".as_slice()),
            "the defeated relay must carry the inbound connection to a's destination"
        );
        relay.close();
    }

    #[test]
    fn setup_makes_one_pair_per_slot_and_refuses_an_undeclared_name() {
        let table = Arc::new(
            Declarations::load(vec![
                declared("db", Class::Database, 5432),
                declared("probe", Class::Health, 0),
            ])
            .expect("a valid table"),
        );
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let base = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: Arc::clone(&table),
            granted: vec!["db".to_owned()],
            health: Some(8080),
            expires_unix_ms: clock.now_ms() + 60_000,
            clock: Arc::clone(&clock),
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        };
        let pairs = base.open().expect("setup");
        // Two endpoints, two slots each, so four descriptors from
        // RELAY_FD_BASE, and the agent's table says so.
        assert_eq!(pairs.job_ends.len(), 4);
        assert_eq!(pairs.agent.fd_count(), 4);
        assert_eq!(pairs.agent.endpoints[0].first_fd, RELAY_FD_BASE);
        assert_eq!(pairs.agent.endpoints[1].first_fd, RELAY_FD_BASE + 2);
        // The agent's table carries no host destination at all.
        let arg = pairs.agent.to_arg();
        assert!(!arg.contains("addr"), "{arg}");
        assert!(!arg.contains("dns"), "{arg}");
        assert_eq!(AgentSpec::parse(&arg).expect("round trip"), pairs.agent);
        let ids = pairs.relay.endpoint_ids();
        assert_eq!(
            ids.get("db"),
            Some(&EndpointId::derive("inc-1", table.get("db").unwrap()))
        );
        drop(pairs);

        let undeclared = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: Arc::clone(&table),
            granted: vec!["whatever-the-caller-wants".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock: Arc::clone(&clock),
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect_err("an undeclared endpoint");
        assert_eq!(reason_of(&undeclared), Some(ENDPOINT_NOT_DECLARED));

        // A spec cannot name a health endpoint: only the daemon reaches it.
        let health = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: Arc::clone(&table),
            granted: vec!["probe".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock: Arc::clone(&clock),
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect_err("a health endpoint is not a spec field");
        assert_eq!(reason_of(&health), Some(HEALTH_NOT_DECLARED));

        // An expiry in the past grants nothing.
        let expired = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: table,
            granted: vec!["db".to_owned()],
            health: None,
            expires_unix_ms: 1,
            clock,
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect_err("an expired grant");
        assert_eq!(reason_of(&expired), Some(RELAY_EXPIRED));
    }

    #[test]
    fn an_open_frame_that_names_a_destination_is_refused_by_name() {
        let o: Open = serde_json::from_str(r#"{"endpoint":"00","host":"10.0.0.1","port":5432}"#)
            .expect("the fields are parsed so that they can be refused");
        assert!(o.names_a_destination());
        let plain = Open::of(
            &EndpointId::derive("i", &declared("db", Class::Database, 1)),
            0,
        );
        assert!(!plain.names_a_destination());
        let wire = serde_json::to_string(&plain).expect("serialize");
        assert!(!wire.contains("host"), "{wire}");
        assert!(!wire.contains("port"), "{wire}");
    }

    #[test]
    fn a_dns_destination_is_refused_whole_when_it_moves() {
        let resolver = Arc::new(FixedResolver::new());
        resolver.set("db.internal", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let mut d = declared("db", Class::Database, 5432);
        d.to = Target::Dns {
            name: "db.internal".to_owned(),
            allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port: 5432,
        };
        let table = Arc::new(Declarations::load(vec![d]).expect("a valid table"));
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let pairs = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: table,
            granted: vec!["db".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::clone(&resolver) as Arc<dyn Resolve>,
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect("setup");
        let d = pairs.relay.inner.endpoints[0].declared.clone();
        assert_eq!(
            pairs.relay.destination(&d).expect("the pinned address"),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5432)
        );
        // The name comes to mean one pinned and one other address.
        resolver.set(
            "db.internal",
            vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)),
            ],
        );
        let r = pairs
            .relay
            .destination(&d)
            .expect_err("a moved name is refused whole");
        assert_eq!(reason_of(&r), Some(DNS_NOT_DECLARED));
        resolver.set("db.internal", vec![]);
        assert_eq!(
            reason_of(&pairs.relay.destination(&d).expect_err("nothing")),
            Some(DNS_UNRESOLVED)
        );
    }

    #[test]
    fn revocation_and_expiry_close_the_gate_for_every_open() {
        struct Fixed(AtomicU64);
        impl Clock for Fixed {
            fn now_ms(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        let clock = Arc::new(Fixed(AtomicU64::new(1_000)));
        let table = Arc::new(
            Declarations::load(vec![declared("db", Class::Database, 5432)]).expect("table"),
        );
        let pairs = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: table,
            granted: vec!["db".to_owned()],
            health: None,
            expires_unix_ms: 5_000,
            clock: Arc::clone(&clock) as Arc<dyn Clock>,
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect("setup");
        assert!(pairs.relay.admit().is_ok());
        clock.0.store(5_000, Ordering::SeqCst);
        assert_eq!(
            reason_of(&pairs.relay.admit().expect_err("expired")),
            Some(RELAY_EXPIRED)
        );
        clock.0.store(1_000, Ordering::SeqCst);
        pairs.relay.revoke();
        assert_eq!(
            reason_of(&pairs.relay.admit().expect_err("revoked")),
            Some(RELAY_REVOKED)
        );
    }

    #[test]
    fn renew_never_revives_a_revoked_closed_fenced_or_expired_relay() {
        struct Fixed(AtomicU64);
        impl Clock for Fixed {
            fn now_ms(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        let clock = Arc::new(Fixed(AtomicU64::new(1_000)));
        let open = |tag: &str| {
            let table = Arc::new(
                Declarations::load(vec![declared("db", Class::Database, 5432)]).expect("table"),
            );
            Setup {
                incarnation: format!("inc-{tag}"),
                declarations: table,
                granted: vec!["db".to_owned()],
                health: None,
                expires_unix_ms: 5_000,
                clock: Arc::clone(&clock) as Arc<dyn Clock>,
                resolver: Arc::new(SystemResolver),
                ledger: None,
                defeat: Defeat::None,
            }
            .open()
            .expect("setup")
        };
        let refused = |relay: &Relay, want: &str| {
            let r = relay.renew(60_000).expect_err(want);
            assert_eq!(reason_of(&r), Some(want));
            assert_eq!(relay.expires_unix_ms(), 5_000, "{want}: the expiry moved");
        };

        // A live relay is renewed, and never to an earlier time.
        let live = open("live");
        assert_eq!(live.relay.renew(9_000).expect("renew"), 9_000);
        assert_eq!(live.relay.renew(2_000).expect("renew"), 9_000);
        assert_eq!(live.relay.expires_unix_ms(), 9_000);
        clock.0.store(8_999, Ordering::SeqCst);
        assert!(live.relay.admit().is_ok());
        clock.0.store(1_000, Ordering::SeqCst);

        let revoked = open("revoked");
        revoked.relay.revoke();
        refused(&revoked.relay, RELAY_REVOKED);

        let closed = open("closed");
        closed.relay.close();
        refused(&closed.relay, RELAY_CLOSED);

        let fenced = open("fenced");
        fenced.relay.fence();
        refused(&fenced.relay, RELAY_POLICY_FENCED);
        // The commit lifts the fence, and a later renewal is the relay's own again.
        fenced.relay.unfence();
        assert_eq!(fenced.relay.renew(6_000).expect("renew"), 6_000);

        let expired = open("expired");
        clock.0.store(5_000, Ordering::SeqCst);
        refused(&expired.relay, RELAY_EXPIRED);
        assert_eq!(
            reason_of(&expired.relay.admit().expect_err("expired")),
            Some(RELAY_EXPIRED)
        );
    }

    #[test]
    fn a_slot_is_spent_once_and_the_bound_is_the_pairs_made_at_setup() {
        let table = Arc::new(
            Declarations::load(vec![declared("db", Class::Database, 5432)]).expect("table"),
        );
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let pairs = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: table,
            granted: vec!["db".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::new(SystemResolver),
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect("setup");
        assert!(pairs.relay.has_slot("db"));
        assert!(pairs.relay.take(0, 0).is_some());
        assert!(pairs.relay.take(0, 0).is_none(), "a slot is single use");
        assert!(pairs.relay.take(0, 1).is_some());
        assert!(!pairs.relay.has_slot("db"));
    }

    #[test]
    fn a_frame_is_bounded_and_a_slot_carries_one_endpoint() {
        let (a, b) = socketpair().expect("a pair");
        let id = EndpointId::derive("inc-1", &declared("db", Class::Database, 1));
        write_frame(a.as_raw_fd(), &Open::of(&id, 3)).expect("write");
        let got: Open = read_frame(b.as_raw_fd(), Duration::from_secs(1))
            .expect("read")
            .expect("a frame");
        assert_eq!(got.endpoint, id.hex());
        assert_eq!(got.slot, 3);
        // A length past the bound is refused rather than allocated.
        write_all(a.as_raw_fd(), &u32::MAX.to_be_bytes()).expect("write a length");
        let e = read_frame::<Open>(b.as_raw_fd(), Duration::from_secs(1))
            .expect_err("an unbounded frame");
        assert!(e.to_string().contains("out of range"), "{e}");
    }

    #[test]
    fn the_pump_carries_both_ways_within_its_bound() {
        let (a, b) = socketpair().expect("a pair");
        let (c, d) = socketpair().expect("a pair");
        let brw = b.as_raw_fd();
        let crw = c.as_raw_fd();
        let h = std::thread::spawn(move || pump(brw, crw, MIN_BUFFER_BYTES as usize));
        write_all(a.as_raw_fd(), b"ping").expect("write");
        let mut got = [0u8; 4];
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(read_exact_by(d.as_raw_fd(), &mut got, deadline).expect("read"));
        assert_eq!(&got, b"ping");
        write_all(d.as_raw_fd(), b"pong").expect("write back");
        let mut back = [0u8; 4];
        assert!(read_exact_by(a.as_raw_fd(), &mut back, deadline).expect("read"));
        assert_eq!(&back, b"pong");
        drop(a);
        drop(d);
        let carried = h.join().expect("the pump").expect("no error");
        assert_eq!(carried.to_destination, 4);
        assert_eq!(carried.to_job, 4);
        drop((b, c));
    }

    #[test]
    fn a_relay_binds_and_connects_on_loopback_only() {
        assert!(loopback_only(&"127.0.0.1:1".parse().unwrap()));
        assert!(loopback_only(&"[::1]:1".parse().unwrap()));
        assert!(!loopback_only(&"0.0.0.0:1".parse().unwrap()));
        assert!(!loopback_only(&"10.0.0.1:1".parse().unwrap()));
    }

    fn vendor(hosts: &[&str]) -> Declared {
        Declared {
            name: "vendor".to_owned(),
            class: Class::VendorConnect,
            protocol: "tcp".to_owned(),
            listen_port: Some(3128),
            to: Target::Connect {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                max_tunnel_bytes: 1 << 20,
                idle_timeout_ms: 5_000,
            },
            slots: 4,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        }
    }

    /// A reused relay over `d` with no agent: the test holds the job's ends.
    fn reused_pairs(d: Declared, health: Option<u16>) -> Pairs {
        let granted = match health {
            Some(_) => vec![],
            None => vec![d.name.clone()],
        };
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut pairs = Setup {
            incarnation: "inc-bad-frame".to_owned(),
            declarations: Arc::new(Declarations::load(vec![d]).expect("a valid table")),
            granted,
            health,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::new(FixedResolver::new()) as Arc<dyn Resolve>,
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect("setup");
        pairs.reuse_pairs();
        pairs.relay.start().expect("start");
        pairs
    }

    /// A frame of no known kind, with an `END` right behind it.
    const BAD_FRAME_THEN_END: [u8; 10] = [9, 0, 0, 0, 0, 3, 0, 0, 0, 0];

    /// Everything the relay still writes on `fd` before it ends the pair.
    fn drained(fd: RawFd) -> Vec<u8> {
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match job::recv(fd, &mut buf, Duration::from_secs(5)).expect("the pair ends") {
                0 => return got,
                n => got.extend_from_slice(&buf[..n]),
            }
        }
    }

    /// A malformed frame in place of a CONNECT head spends the pair, even with
    /// a good `END` behind it. The client is still told why.
    #[test]
    fn a_bad_frame_in_a_connect_head_spends_the_reused_pair() {
        let mut d = vendor(&["api.anthropic.com"]);
        d.slots = 1;
        let pairs = reused_pairs(d, None);
        let id = pairs.relay.endpoint_ids()["vendor"];
        let fd = pairs.job_ends[0].as_raw_fd();
        assert!(job::open(fd, &Open::of(&id, 0)).expect("open").ok);
        job::send(fd, &BAD_FRAME_THEN_END).expect("send");
        let told = String::from_utf8_lossy(&drained(fd)).into_owned();
        assert!(told.contains(CONNECT_REQUEST_MALFORMED), "{told}");
        assert!(!pairs.relay.has_slot("vendor"), "the pair was not spent");
        assert!(job::open(fd, &Open::of(&id, 0)).is_err());
        pairs.relay.close();
    }

    /// A malformed frame in place of a probe's answer spends the pair too.
    #[test]
    fn a_bad_frame_in_a_probe_answer_spends_the_reused_pair() {
        let mut d = declared("db-health", Class::Health, 0);
        d.slots = 1;
        let pairs = reused_pairs(d, Some(8080));
        let fd = pairs.job_ends[0].as_raw_fd();
        let agent = std::thread::spawn(move || {
            let _: Option<Open> = read_frame(fd, Duration::from_secs(5)).expect("the open");
            write_frame(fd, &Reply::ok()).expect("the reply");
            write_all(fd, &BAD_FRAME_THEN_END).expect("the frames");
        });
        assert!(pairs
            .relay
            .probe("db-health", "/healthz", Duration::from_secs(5))
            .is_err());
        agent.join().expect("the agent");
        assert!(!pairs.relay.has_slot("db-health"), "the pair was not spent");
        pairs.relay.close();
    }

    /// The settled allowlist is the Docker agent sandbox's, exactly: the
    /// claude login's three hosts and the six `--egress-host` entries.
    #[test]
    fn the_vendor_allowlist_is_the_docker_sandbox_list() {
        let want: BTreeSet<&str> = [
            "api.anthropic.com",
            "console.anthropic.com",
            "platform.claude.com",
            "index.crates.io",
            "static.crates.io",
            "registry.npmjs.org",
            "github.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
        ]
        .into_iter()
        .collect();
        let got: BTreeSet<&str> = VENDOR_CONNECT_HOSTS.iter().copied().collect();
        assert_eq!(got, want);
        assert_eq!(got.len(), VENDOR_CONNECT_HOSTS.len(), "no host twice");
        assert!(vendor(&VENDOR_CONNECT_HOSTS).check().is_ok());
    }

    #[test]
    fn a_vendor_connect_declaration_names_only_settled_hosts_inside_its_bounds() {
        assert!(vendor(&["api.anthropic.com"]).check().is_ok());
        for bad in [
            "example.com",
            "*.anthropic.com",
            "anthropic.com",
            "API.anthropic.com",
            "api.anthropic.com.",
            "api.anthropic.com:443",
            "1.1.1.1",
        ] {
            let r = vendor(&[bad]).check().expect_err(bad);
            assert_eq!(reason_of(&r), Some(CONNECT_HOST_NOT_SETTLED), "{bad}: {r}");
        }
        let r = vendor(&[]).check().expect_err("no host");
        assert_eq!(reason_of(&r), Some(CONNECT_HOST_NOT_SETTLED));
        let r = vendor(&["github.com", "github.com"])
            .check()
            .expect_err("a host twice");
        assert_eq!(reason_of(&r), Some(NAME_INVALID));
        // The class and the target take each other and nothing else.
        let mut d = vendor(&["github.com"]);
        d.to = Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 443,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("a proxy with a fixed address")),
            Some(CLASS_FLOW_MISMATCH)
        );
        let mut d = declared("db", Class::Database, 5432);
        d.to = vendor(&["github.com"]).to;
        assert_eq!(
            reason_of(&d.check().expect_err("a database as a proxy")),
            Some(CLASS_FLOW_MISMATCH)
        );
        // The bounds of each tunnel.
        for (bytes, idle) in [
            (0, 5_000),
            (MAX_TUNNEL_BYTES + 1, 5_000),
            (1 << 20, MIN_TUNNEL_IDLE_MS - 1),
            (1 << 20, MAX_TUNNEL_IDLE_MS + 1),
        ] {
            let mut d = vendor(&["github.com"]);
            d.to = Target::Connect {
                hosts: vec!["github.com".to_owned()],
                max_tunnel_bytes: bytes,
                idle_timeout_ms: idle,
            };
            assert_eq!(
                reason_of(&d.check().expect_err("out of range")),
                Some(CONNECT_LIMIT_OUT_OF_RANGE),
                "{bytes} {idle}"
            );
        }
        // A vendor endpoint is an egress name a spec may grant.
        let t = Declarations::load(vec![vendor(&["github.com"])]).expect("a table");
        assert_eq!(t.egress_names(), vec!["vendor"]);
    }

    #[test]
    fn a_connect_request_is_refused_by_name_unless_it_names_a_host_on_443() {
        let head = |s: &str| s.as_bytes().to_vec();
        assert_eq!(
            connect_target(&head(
                "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n"
            ))
            .expect("a CONNECT"),
            "api.anthropic.com"
        );
        assert_eq!(
            connect_target(&head("CONNECT GitHub.com:443 HTTP/1.1\r\n\r\n")).expect("a CONNECT"),
            "github.com",
            "a host name is compared lowercased"
        );
        for (req, want) in [
            (
                "GET http://api.anthropic.com/ HTTP/1.1\r\nHost: api.anthropic.com\r\n\r\n",
                CONNECT_METHOD_REFUSED,
            ),
            ("POST / HTTP/1.1\r\n\r\n", CONNECT_METHOD_REFUSED),
            (
                "CONNECT api.anthropic.com:80 HTTP/1.1\r\n\r\n",
                CONNECT_PORT_REFUSED,
            ),
            (
                "CONNECT api.anthropic.com:8443 HTTP/1.1\r\n\r\n",
                CONNECT_PORT_REFUSED,
            ),
            (
                "CONNECT 1.1.1.1:443 HTTP/1.1\r\n\r\n",
                CONNECT_IP_LITERAL_REFUSED,
            ),
            (
                "CONNECT [2606:4700::1111]:443 HTTP/1.1\r\n\r\n",
                CONNECT_IP_LITERAL_REFUSED,
            ),
            (
                "CONNECT api.anthropic.com HTTP/1.1\r\n\r\n",
                CONNECT_REQUEST_MALFORMED,
            ),
            (
                "CONNECT *.x.com:443 HTTP/1.1\r\n\r\n",
                CONNECT_HOST_NOT_DECLARED,
            ),
            ("not http at all\r\n\r\n", CONNECT_REQUEST_MALFORMED),
            (
                "CONNECT api.anthropic.com:443 HTTP/1.1\r\n",
                CONNECT_REQUEST_MALFORMED,
            ),
        ] {
            let r = connect_target(&head(req)).expect_err(req);
            assert_eq!(reason_of(&r), Some(want), "{req:?}: {r}");
            let answer = String::from_utf8(connect_refusal_response(&r)).unwrap();
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
            assert!(
                answer.contains(&format!("X-Fastenv-Refusal: relay:{want}\r\n")),
                "{answer}"
            );
        }
    }

    /// The pump's tunnel bound ends a tunnel at its byte count, at its idle
    /// time, and at the stop signal, whatever the two sides do.
    #[test]
    fn a_tunnel_bound_ends_the_pump_at_its_bytes_its_idle_time_and_its_stop() {
        let never = || -> Option<&'static str> { None };
        // Bytes: 10 KiB offered, 4 KiB allowed.
        let (a_job, a) = socketpair().unwrap();
        let (b, b_peer) = socketpair().unwrap();
        write_all(a_job.as_raw_fd(), &[7u8; 10 << 10]).unwrap();
        let bound = TunnelBound {
            max_bytes: 4 << 10,
            idle: Duration::from_secs(5),
            stop: &never,
        };
        let (c, why) = pump_with(a.as_raw_fd(), b.as_raw_fd(), 64 << 10, Some(&bound)).unwrap();
        assert_eq!(why, Some(TUNNEL_BYTES_EXHAUSTED));
        assert_eq!(c.to_destination, 4 << 10);
        drop(b_peer);
        // Idle: nothing moves.
        let (_a_job, a) = socketpair().unwrap();
        let (b, _b_peer) = socketpair().unwrap();
        let bound = TunnelBound {
            max_bytes: 1 << 20,
            idle: Duration::from_millis(300),
            stop: &never,
        };
        let t = Instant::now();
        let (_, why) = pump_with(a.as_raw_fd(), b.as_raw_fd(), 64 << 10, Some(&bound)).unwrap();
        assert_eq!(why, Some(TUNNEL_IDLE));
        assert!(t.elapsed() < Duration::from_secs(3));
        // Stop: revocation or expiry, read every turn.
        let (_a_job, a) = socketpair().unwrap();
        let (b, _b_peer) = socketpair().unwrap();
        let revoked = || -> Option<&'static str> { Some(TUNNEL_REVOKED) };
        let bound = TunnelBound {
            max_bytes: 1 << 20,
            idle: Duration::from_secs(5),
            stop: &revoked,
        };
        let (_, why) = pump_with(a.as_raw_fd(), b.as_raw_fd(), 64 << 10, Some(&bound)).unwrap();
        assert_eq!(why, Some(TUNNEL_REVOKED));
    }

    // ---- the outside class (`melt-native-egress-outside-dns-host`) ----------

    fn outside(host: &str, port: u16, listen: u16, slots: u32) -> Declared {
        Declared {
            name: format!("{host}:{port}"),
            class: Class::Outside,
            protocol: "tcp".to_owned(),
            listen_port: Some(listen),
            to: Target::Outside {
                host: host.to_owned(),
                port,
            },
            slots,
            max_connections: None,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        }
    }

    #[test]
    fn an_outside_entry_is_a_dns_host_and_a_port_and_a_wildcard_or_a_bare_ip_is_refused() {
        assert_eq!(
            outside_endpoint("api.example.com:443").expect("a dns name and a port"),
            ("api.example.com".to_owned(), 443)
        );
        assert_eq!(
            outside_endpoint("API.Example.com:8443").expect("case is folded"),
            ("api.example.com".to_owned(), 8443)
        );
        for w in ["*.example.com:443", "*:443", "api.*.com:443", "*"] {
            let r = outside_endpoint(w).expect_err("a wildcard");
            assert_eq!(reason_of(&r), Some(OUTSIDE_WILDCARD_REFUSED), "{w}");
        }
        for ip in [
            "10.0.0.1:443",
            "10.0.0.1",
            "127.0.0.1:80",
            "[::1]:443",
            "::1",
            "[2001:db8::1]:443",
            "2001:db8::1",
            "0x7f.1:443",
            "10.1:443",
        ] {
            let r = outside_endpoint(ip).expect_err("a bare IP");
            assert_eq!(reason_of(&r), Some(OUTSIDE_IP_LITERAL_REFUSED), "{ip}");
        }
        for bad in [
            "api.example.com",
            "api.example.com:",
            "api.example.com:0",
            "api.example.com:65536",
            "api.example.com:+443",
            "api.example.com:0443",
            "https://api.example.com:443",
            "api.example.com/v1:443",
            "api..example.com:443",
            "-api.example.com:443",
            "localhost:443",
            "queue-api",
        ] {
            let r = outside_endpoint(bad).expect_err("not host:port");
            assert_eq!(reason_of(&r), Some(OUTSIDE_ENTRY_MALFORMED), "{bad}");
        }
    }

    #[test]
    fn an_outside_declaration_is_named_by_its_target_and_takes_only_the_outside_target() {
        assert!(outside("api.example.com", 443, 18443, 2).check().is_ok());
        let table = Declarations::load(vec![
            outside("api.example.com", 443, 18443, 2),
            declared("queue", Class::Queue, 5001),
        ])
        .expect("a valid table");
        assert_eq!(table.egress_names(), vec!["api.example.com:443", "queue"]);
        // The name is the target: it cannot name one host and reach another.
        let mut d = outside("api.example.com", 443, 18443, 2);
        d.name = "other.example.com:443".to_owned();
        assert_eq!(
            reason_of(&d.check().expect_err("a name that is not its target")),
            Some(NAME_INVALID)
        );
        let mut d = outside("api.example.com", 443, 18443, 2);
        d.name = "inference".to_owned();
        assert_eq!(
            reason_of(&d.check().expect_err("a plain name")),
            Some(OUTSIDE_ENTRY_MALFORMED)
        );
        // A wildcard or a bare IP never loads.
        let mut d = outside("api.example.com", 443, 18443, 2);
        d.name = "*.example.com:443".to_owned();
        d.to = Target::Outside {
            host: "*.example.com".to_owned(),
            port: 443,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("a wildcard")),
            Some(OUTSIDE_WILDCARD_REFUSED)
        );
        let mut d = outside("api.example.com", 443, 18443, 2);
        d.name = "10.0.0.1:443".to_owned();
        d.to = Target::Outside {
            host: "10.0.0.1".to_owned(),
            port: 443,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("a bare IP")),
            Some(OUTSIDE_IP_LITERAL_REFUSED)
        );
        // The class and the target take each other and nothing else.
        let mut d = declared("db", Class::Database, 5432);
        d.to = Target::Outside {
            host: "api.example.com".to_owned(),
            port: 443,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("a database is not outside")),
            Some(CLASS_FLOW_MISMATCH)
        );
        let mut d = outside("api.example.com", 443, 18443, 2);
        d.to = Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 443,
        };
        assert_eq!(
            reason_of(&d.check().expect_err("outside takes no address")),
            Some(NAME_INVALID)
        );
    }

    /// Accept one connection on `l` within `wait`, and read what it carries.
    fn accepted(l: &TcpListener, wait: Duration) -> Option<Vec<u8>> {
        l.set_nonblocking(true).expect("nonblocking");
        let deadline = Instant::now() + wait;
        loop {
            match l.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).expect("blocking");
                    s.set_read_timeout(Some(Duration::from_secs(2)))
                        .expect("timeout");
                    let mut buf = [0u8; 16];
                    let n = io::Read::read(&mut s, &mut buf).unwrap_or(0);
                    return Some(buf[..n].to_vec());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    /// What one workload granted `api.example.test:<named>` saw.
    struct OutsideRun {
        named: Reply,
        named_bytes: Option<Vec<u8>>,
        other_host: Reply,
        other_host_reached: bool,
        other_port: Reply,
        other_port_reached: bool,
        other_id: Reply,
    }

    fn outside_run(defeat: Defeat) -> OutsideRun {
        let named = TcpListener::bind("127.0.0.1:0").expect("bind");
        let same_host_other_port = TcpListener::bind("127.0.0.1:0").expect("bind");
        let other_host = TcpListener::bind("127.0.0.1:0").expect("bind");
        let (pn, po, ph) = (
            named.local_addr().unwrap().port(),
            same_host_other_port.local_addr().unwrap().port(),
            other_host.local_addr().unwrap().port(),
        );
        // Both names resolve to loopback here, so only the relay's binding
        // of the name and the port keeps the workload to one of them.
        let resolver = Arc::new(FixedResolver::new());
        resolver.set("api.example.test", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        resolver.set("other.example.test", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let other_decl = outside("other.example.test", ph, 18003, 1);
        let table = Arc::new(
            Declarations::load(vec![
                outside("api.example.test", pn, 18001, 4),
                outside("api.example.test", po, 18002, 1),
                other_decl.clone(),
            ])
            .expect("a valid table"),
        );
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let granted = format!("api.example.test:{pn}");
        let pairs = Setup {
            incarnation: "inc-out".to_owned(),
            declarations: table,
            granted: vec![granted.clone()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: resolver as Arc<dyn Resolve>,
            ledger: None,
            defeat,
        }
        .open()
        .expect("setup");
        // Only the granted endpoint has slots: the other two are not reachable
        // through any descriptor the job holds.
        assert_eq!(pairs.job_ends.len(), 4);
        assert!(pairs.relay.has_slot(&granted));
        assert!(!pairs.relay.has_slot(&format!("api.example.test:{po}")));
        assert!(!pairs.relay.has_slot(&format!("other.example.test:{ph}")));
        pairs.relay.start().expect("start");
        let id = pairs.relay.endpoint_ids()[&granted];
        let fd = |i: usize| pairs.job_ends[i].as_raw_fd();

        let reply = job::open(fd(0), &Open::of(&id, 0)).expect("open");
        let named_bytes = if reply.ok {
            job::send(fd(0), b"named").expect("send");
            accepted(&named, Duration::from_secs(5))
        } else {
            None
        };
        let named_reply = reply;

        let wait = Duration::from_millis(500);
        let ask = |slot: u32, host: &str, port: u16| Open {
            host: Some(host.to_owned()),
            port: Some(port),
            ..Open::of(&id, slot)
        };
        let other_host_reply = job::open(fd(1), &ask(1, "other.example.test", ph)).expect("open");
        let other_host_reached = accepted(&other_host, wait).is_some();
        let other_port_reply = job::open(fd(2), &ask(2, "api.example.test", po)).expect("open");
        let other_port_reached = accepted(&same_host_other_port, wait).is_some();
        let other_id = job::open(
            fd(3),
            &Open::of(&EndpointId::derive("inc-out", &other_decl), 3),
        )
        .expect("open");
        pairs.relay.close();
        OutsideRun {
            named: named_reply,
            named_bytes,
            other_host: other_host_reply,
            other_host_reached,
            other_port: other_port_reply,
            other_port_reached,
            other_id,
        }
    }

    fn refused_by(r: &Reply) -> Option<String> {
        r.refusal
            .as_ref()
            .and_then(|x| reason_of(x).map(str::to_owned))
    }

    #[test]
    fn an_outside_endpoint_reaches_its_named_host_and_port_and_nothing_else() {
        let run = outside_run(Defeat::None);
        assert!(
            run.named.ok,
            "the named host is reached: {:?}",
            run.named.refusal
        );
        assert_eq!(run.named_bytes.as_deref(), Some(&b"named"[..]));
        assert!(!run.other_host.ok);
        assert_eq!(
            refused_by(&run.other_host).as_deref(),
            Some(CALLER_DESTINATION_REFUSED)
        );
        assert!(
            !run.other_host_reached,
            "another host must never be connected"
        );
        assert!(!run.other_port.ok);
        assert_eq!(
            refused_by(&run.other_port).as_deref(),
            Some(CALLER_DESTINATION_REFUSED)
        );
        assert!(
            !run.other_port_reached,
            "another port of the same host must never be connected"
        );
        assert!(!run.other_id.ok);
        assert_eq!(
            refused_by(&run.other_id).as_deref(),
            Some(ENDPOINT_MISMATCH)
        );
    }

    /// The defeat run: with the per-endpoint host binding gone the relay
    /// connects to whatever outside host the frame names, so the other-host
    /// assertion of the test above fails. It is load-bearing.
    #[cfg(debug_assertions)]
    #[test]
    fn defeat_run_an_outside_relay_that_allows_any_host_reaches_the_other_host() {
        let run = outside_run(Defeat::OutsideAnyHost);
        assert!(run.named.ok);
        assert!(
            run.other_host.ok && run.other_host_reached,
            "the defeat must reach the other host, or the test above proves nothing: {:?}",
            run.other_host.refusal
        );
    }

    #[test]
    fn an_outside_name_is_resolved_by_the_relay_at_the_declared_port() {
        let resolver = Arc::new(FixedResolver::new());
        // The answer carries another port; the declared one is used.
        resolver.route("api.example.test", vec!["127.0.0.1:9".parse().unwrap()]);
        let table = Arc::new(
            Declarations::load(vec![outside("api.example.test", 443, 18001, 1)]).expect("table"),
        );
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let pairs = Setup {
            incarnation: "inc-1".to_owned(),
            declarations: table,
            granted: vec!["api.example.test:443".to_owned()],
            health: None,
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::clone(&resolver) as Arc<dyn Resolve>,
            ledger: None,
            defeat: Defeat::None,
        }
        .open()
        .expect("setup");
        // The agent's table names no host: the job never learns or resolves it.
        let arg = pairs.agent.to_arg();
        assert!(!arg.contains("example"), "{arg}");
        let d = pairs.relay.inner.endpoints[0].declared.clone();
        assert_eq!(
            pairs.relay.destination(&d).expect("resolved"),
            "127.0.0.1:443".parse::<SocketAddr>().unwrap()
        );
        resolver.route("api.example.test", vec!["0.0.0.0:443".parse().unwrap()]);
        assert_eq!(
            reason_of(&pairs.relay.destination(&d).expect_err("not a host")),
            Some(OUTSIDE_ANSWER_REFUSED)
        );
        resolver.route("api.example.test", vec![]);
        assert_eq!(
            reason_of(&pairs.relay.destination(&d).expect_err("nothing")),
            Some(DNS_UNRESOLVED)
        );
    }

    // ---- readiness probes, by kind (`fastenv-daemon-tcp-probe-is-tcp`) -----

    /// A relay with one health endpoint on job port `port` scoping `paths`,
    /// and its agent serving the job's ends on threads of this process.
    /// Nothing is unshared: the job port is a host loopback listener the test
    /// holds, so this proves the probe protocol and no containment.
    fn health_relay(port: u16, paths: &[&str], defeat: Defeat) -> Relay {
        health_relay_with(port, paths, defeat, false)
    }

    fn health_relay_with(port: u16, paths: &[&str], defeat: Defeat, reuse: bool) -> Relay {
        let mut d = declared("db-health", Class::Health, 0);
        d.to = Target::JobPort { port };
        d.slots = 4;
        d.health_paths = paths.iter().map(|p| p.to_string()).collect();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut pairs = Setup {
            incarnation: "inc-health".to_owned(),
            declarations: Arc::new(Declarations::load(vec![d]).expect("a valid table")),
            granted: vec![],
            health: Some(port),
            expires_unix_ms: clock.now_ms() + 60_000,
            clock,
            resolver: Arc::new(FixedResolver::new()) as Arc<dyn Resolve>,
            ledger: None,
            defeat,
        }
        .open()
        .expect("setup");
        if reuse {
            pairs.reuse_pairs();
        }
        let Pairs {
            job_ends,
            agent: spec,
            relay,
        } = pairs;
        relay.start().expect("start");
        // One agent row per job end, so the agent serves exactly the
        // descriptors this process holds, wherever they were numbered.
        let rows: Vec<AgentEndpoint> = spec
            .endpoints
            .iter()
            .flat_map(|e| (0..e.slots).map(move |_| e.clone()))
            .zip(job_ends)
            .map(|(mut row, fd)| {
                row.first_fd = fd.into_raw_fd();
                row.slots = 1;
                row
            })
            .collect();
        let wire = spec.wire;
        std::thread::spawn(move || {
            agent::run(&AgentSpec {
                endpoints: rows,
                wire,
            })
        });
        // The agent above is this build's, which keeps a refused probe pair open.
        relay.reuse_refused_probes(true);
        relay
    }

    /// A reused health endpoint answers far more probes than it has pairs,
    /// `tcp` and `http`, and also after probes that found nothing accepting.
    #[test]
    fn a_reused_probe_pair_answers_probe_after_probe() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().unwrap().port();
        drop(l);
        let relay = health_relay_with(port, &["/healthz"], Defeat::None, true);
        for _ in 0..10 {
            assert!(relay
                .probe_tcp("db-health", Duration::from_secs(5))
                .is_err());
        }
        let l = TcpListener::bind(("127.0.0.1", port)).expect("the job's own port");
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut head = [0u8; 512];
                    if io::Read::read(&mut s, &mut head).is_ok_and(|n| n > 0) {
                        let _ = io::Write::write_all(&mut s, b"HTTP/1.0 200 OK\r\n\r\n");
                    }
                });
            }
        });
        for n in 0..50 {
            let tcp = relay.probe_tcp("db-health", Duration::from_secs(5));
            assert!(tcp.is_ok_and(|r| r.ready), "tcp probe {n}");
            let http = relay.probe("db-health", "/healthz", Duration::from_secs(5));
            assert!(
                http.as_ref().is_ok_and(|r| r.ready),
                "http probe {n}: {http:?}"
            );
        }
        assert_eq!(relay.stats().reasons.get(SLOTS_EXHAUSTED), None);
        relay.close();
    }

    /// A job port that speaks TCP and never HTTP, the way Postgres waits for
    /// its client to speak first. Every connection's received bytes are sent
    /// on the channel once the client closes.
    fn tcp_only_listener() -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                let tx = tx.clone();
                std::thread::spawn(move || {
                    s.set_read_timeout(Some(Duration::from_secs(20))).ok();
                    let mut got = Vec::new();
                    let _ = io::Read::read_to_end(&mut s, &mut got);
                    let _ = tx.send(got);
                });
            }
        });
        (port, rx)
    }

    #[test]
    fn a_tcp_probe_is_a_connect_that_sends_nothing_and_needs_no_path() {
        let (port, seen) = tcp_only_listener();
        let relay = health_relay(port, &[], Defeat::None);
        let r = relay
            .probe_tcp("db-health", Duration::from_secs(5))
            .expect("a tcp probe of a listening port");
        assert!(r.ready, "{r:?}");
        assert_eq!(r.path, "", "a tcp probe asks for no path");
        assert_eq!(r.status, 0, "a tcp probe has no HTTP status");
        assert!(r.status_line.contains(&port.to_string()), "{r:?}");
        // The job saw a connection that carried no byte, and saw it close.
        let got = seen
            .recv_timeout(Duration::from_secs(10))
            .expect("the job saw the probe's connection close");
        assert!(got.is_empty(), "a tcp probe sent {got:?}");
        let again = relay
            .wait_ready_tcp("db-health", Duration::from_secs(10))
            .expect("waiting on a listening port");
        assert!(again.ready, "{again:?}");
        relay.close();
    }

    #[test]
    fn a_tcp_probe_of_a_closed_port_is_not_ready() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().unwrap().port()
        };
        let relay = health_relay(port, &[], Defeat::None);
        let r = relay
            .probe_tcp("db-health", Duration::from_secs(5))
            .expect_err("nothing accepts on the job port");
        assert_eq!(reason_of(&r), Some(DESTINATION_UNREACHABLE), "{r}");
        // Waiting retries an unreachable port, and each retry spends one of
        // the pairs made at setup, so the wait ends refused either way: never
        // ready.
        let waited = relay
            .wait_ready_tcp("db-health", Duration::from_millis(300))
            .expect_err("still nothing accepts");
        assert!(
            matches!(
                reason_of(&waited),
                Some(DESTINATION_UNREACHABLE) | Some(SLOTS_EXHAUSTED)
            ),
            "{waited}"
        );
        relay.close();
    }

    /// A probe that found nothing accepting spends no pair: the agent waits on
    /// the same pair for the next open and the daemon gives the slot back. So
    /// far more probes than the endpoint has pairs still end in a ready one
    /// once the job listens (`fastenv-snapshot-reports-health`).
    #[test]
    fn a_probe_that_finds_nothing_accepting_spends_no_pair() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().unwrap().port()
        };
        let relay = health_relay(port, &[], Defeat::None);
        let slots = relay.inner.endpoints[0].slots.len();
        let probes = 100;
        assert!(probes > 64 && probes > slots);
        for n in 0..probes {
            let r = relay
                .probe_tcp("db-health", Duration::from_secs(5))
                .expect_err("nothing accepts on the job port");
            assert_eq!(
                reason_of(&r),
                Some(DESTINATION_UNREACHABLE),
                "probe {n} of {probes} on {slots} pairs: {r}"
            );
        }
        assert!(relay.has_slot("db-health"), "no pair was spent");
        let l = TcpListener::bind(("127.0.0.1", port)).expect("the job listens");
        std::thread::spawn(move || {
            for s in l.incoming() {
                drop(s);
            }
        });
        let r = relay
            .wait_ready_tcp("db-health", Duration::from_secs(10))
            .expect("the job accepts now");
        assert!(r.ready, "{r:?}");
        // A probe that connected spends its pair, as every carried pair does.
        let used = relay.inner.endpoints[0]
            .slots
            .iter()
            .filter(|s| s.used.load(Ordering::SeqCst))
            .count();
        assert_eq!(used, 1, "only the probe that connected is spent");
        relay.close();
    }

    /// The defeat run: a relay that spends a pair on every refused probe runs
    /// out of pairs long before 100 probes, and the wait ends refused.
    #[test]
    fn defeat_a_refused_probe_that_spends_its_pair_exhausts_the_endpoint() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().unwrap().port()
        };
        let relay = health_relay(port, &[], Defeat::RefusedProbeSpendsPair);
        let reasons: Vec<String> = (0..100)
            .map(|_| {
                let r = relay
                    .probe_tcp("db-health", Duration::from_secs(5))
                    .expect_err("nothing accepts on the job port");
                reason_of(&r).unwrap_or_default().to_owned()
            })
            .collect();
        assert!(
            reasons.iter().any(|r| r == SLOTS_EXHAUSTED),
            "the defeated relay must run out of pairs: {reasons:?}"
        );
        assert!(!relay.has_slot("db-health"));
        relay.close();
    }

    #[test]
    fn an_http_probe_needs_a_scoped_path_and_an_endpoint_with_none_refuses_it() {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let _ = io::BufRead::read_line(
                        &mut io::BufReader::new(s.try_clone().unwrap()),
                        &mut line,
                    );
                    let body = if line.starts_with("GET /healthz ") {
                        "HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok"
                    } else {
                        "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                    };
                    let _ = io::Write::write_all(&mut s, body.as_bytes());
                });
            }
        });
        // An endpoint that scopes no path refuses every HTTP probe by name,
        // the empty path included, and spends no pair on it.
        let none = health_relay(port, &[], Defeat::None);
        for path in ["/healthz", ""] {
            let r = none
                .probe("db-health", path, Duration::from_secs(5))
                .expect_err("no path is scoped");
            assert_eq!(reason_of(&r), Some(HEALTH_PATH_NOT_SCOPED), "{path:?}: {r}");
        }
        assert!(none.has_slot("db-health"));
        none.close();
        // An endpoint that scopes `/healthz` runs it as an HTTP GET there, and
        // refuses any other path.
        let scoped = health_relay(port, &["/healthz"], Defeat::None);
        let ok = scoped
            .wait_ready("db-health", "/healthz", Duration::from_secs(10))
            .expect("the scoped path");
        assert!(ok.ready, "{ok:?}");
        assert_eq!(ok.status, 200);
        assert_eq!(ok.path, "/healthz");
        let r = scoped
            .probe("db-health", "/admin", Duration::from_secs(5))
            .expect_err("an unscoped path");
        assert_eq!(reason_of(&r), Some(HEALTH_PATH_NOT_SCOPED));
        scoped.close();
    }

    /// Defeat run: serve a tcp probe as an HTTP GET again, the way the daemon
    /// did before. The same TCP-only port that
    /// `a_tcp_probe_is_a_connect_that_sends_nothing_and_needs_no_path` finds
    /// ready is never ready, and the job is sent an HTTP request it never
    /// asked for.
    #[cfg(debug_assertions)]
    #[test]
    fn defeat_run_a_tcp_probe_asked_for_http_never_finds_a_tcp_only_port_ready() {
        let (port, seen) = tcp_only_listener();
        let relay = health_relay(port, &[], Defeat::TcpProbeAsHttp);
        let r = relay.probe_tcp("db-health", Duration::from_secs(1));
        assert!(
            !matches!(&r, Ok(v) if v.ready),
            "the defeated probe found a port that never speaks HTTP ready: {r:?}"
        );
        let got = seen
            .recv_timeout(Duration::from_secs(10))
            .expect("the job saw the probe's connection close");
        assert!(
            got.starts_with(b"GET / HTTP/1.0"),
            "the defeated probe sent {:?}",
            String::from_utf8_lossy(&got)
        );
        relay.close();
    }
}
