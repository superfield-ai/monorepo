//! Network and endpoint seams. Proposal only.
use std::num::NonZeroU64;

// Plan: fastenv-network-egress, fastenv-network-policy-fence
// Intent: explicit egress policy and endpoint classes, with no ambient network.
// Approach: per-intent grants, separate from process admission.
// Status: no route/iptables/netns configuration is applied.
#[derive(Debug, Clone)]
pub enum EndpointIntent {
    Http { host: String, port: u16 },
    Tcp { host: String, port: u16 },
    Datagram { host: String, port: u16 },
    Unix { path: String },
}
#[derive(Debug, Clone)]
pub struct NetworkIntent {
    pub allowed: Vec<EndpointIntent>,
    pub grant_id: [u8; 32],
    pub expires_unix_ms: NonZeroU64,
}
