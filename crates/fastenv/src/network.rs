//! Network and endpoint seams. Proposal only; no route, netns or firewall rule is applied.
use crate::backend::{Generation, IncarnationId};
use std::num::NonZeroU64;

// Plan: fastenv-network-relay, fastenv-network-protocol-compat, fastenv-network-datagrams
// Intent: explicit egress and endpoint classes with no ambient network, per exact incarnation.
// Approach: per-intent grants naming the target incarnation and generation, separate from admission.
// Status: proposed scaffold; no relay, protocol translation, datagram path or grant check exists.
//         The protocol-compat probes of fastenv-network-protocol-compat are executed evidence; only
//         the endpoint-class vocabulary here relates to it.
#[derive(Debug, Clone)]
pub enum EndpointIntent {
    Http { host: String, port: u16 },
    Tcp { host: String, port: u16 },
    Datagram { host: String, port: u16 },
    Unix { path: String },
}
#[derive(Debug, Clone)]
pub struct NetworkIntent {
    pub incarnation: IncarnationId,
    pub generation: Generation,
    pub allowed: Vec<EndpointIntent>,
    pub grant_id: [u8; 32],
    pub expires_unix_ms: NonZeroU64,
}
