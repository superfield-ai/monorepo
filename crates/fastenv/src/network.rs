//! Network and endpoint seams. Proposal only; no route, netns, relay or firewall rule is applied.
//! Endpoint names are the operator-declared names of `backend::NetworkSpec`, never caller host strings.
use crate::backend::{Generation, IncarnationId};
use std::num::{NonZeroU32, NonZeroU64};

// Plan: fastenv-network-relay, fastenv-network-datagrams, fastenv-network-protocol-compat
// Intent: explicit endpoint classes with no ambient network, per exact incarnation.
// Approach: per-intent grants naming the target incarnation and generation, separate from admission.
// Status: shared vocabulary only; each feature's own seam follows below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointIntent {
    Http { endpoint: String },
    Tcp { endpoint: String },
    Datagram { endpoint: String },
    Unix { endpoint: String },
}
#[derive(Debug, Clone)]
pub struct NetworkIntent {
    pub incarnation: IncarnationId,
    pub generation: Generation,
    pub allowed: Vec<EndpointIntent>,
    pub grant_id: [u8; 32],
    pub expires_unix_ms: NonZeroU64,
}

// Plan: fastenv-network-relay
// Intent: bounded TCP relay pairs from setup-time socketpairs with immutable endpoint ids; no payload relay
//         descriptor, host route, bridge or firewall change.
// Approach: destinations and DNS are validated on connect; expiry and revocation close the pair; relay
//           buffers and processes are charged to the workload's budget.
// Status: implemented. `relay.rs` owns the operator declaration, the setup-time socketpairs, the endpoint
//         ids, the on-connect destination and DNS validation, expiry and revocation, the ledger charge and
//         the in-job agent; `relay::Relay` implements `RelayAuthority` below. The class vocabulary is
//         `relay::Class`, re-exported here so one name means one thing
//         (service-seam.md, "The bounded TCP relay, as implemented").
pub use crate::relay::Class as RelayClass;
#[derive(Debug, Clone)]
pub struct RelayEndpoint {
    pub endpoint_id: [u8; 32],
    pub class: RelayClass,
    pub max_buffer_bytes: NonZeroU64,
}
pub trait RelayAuthority {
    type RelayPair;
    type Error;
    fn open_pair(
        &self,
        intent: &NetworkIntent,
        endpoint: &RelayEndpoint,
    ) -> Result<Self::RelayPair, Self::Error>;
    fn revoke(&self, grant_id: &[u8; 32]) -> Result<(), Self::Error>;
}

// Plan: fastenv-network-datagrams
// Intent: the scout-approved named datagram capability with destination/flow identity and bounded
//         packet size, count and idle time; general routing still refuses.
// Approach: one flow per granted endpoint and peer; revocation ends active flows.
// Status: proposed scaffold; no UDP or QUIC path exists. Depends on the protocol-compat disposition.
#[derive(Debug, Clone)]
pub struct DatagramFlowIntent {
    pub network: NetworkIntent,
    pub endpoint: String,
    pub flow_id: [u8; 16],
    pub max_packet_bytes: NonZeroU32,
    pub max_packets: NonZeroU64,
    pub idle_timeout_ms: NonZeroU64,
}

// Plan: fastenv-network-protocol-compat
// Intent: record each real workload's protocol need and its probed disposition against the relay profile.
// Approach: an inventory row per workload and protocol; a TCP reachability result never stands in for a
//           required QUIC or datagram exchange.
// Status: record shape only; no probe exists and no row is produced. `NotProbed` is the honest default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Http,
    Quic,
    Udp,
    Dns,
    Unix,
}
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
