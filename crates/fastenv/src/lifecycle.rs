//! Inert design seams for lifecycle preparation and activation. No daemon, grant, profile or wire opcode
//! is registered here.
use crate::backend::{Generation, ImageRef, IncarnationId, RequestId, Scope, ServiceSpec};
use std::num::NonZeroU64;

// Plan: fastenv-wire-lifecycle-server, fastenv-launcher-from-melt, fastenv-seam-services
// Intent: connect admission, a trusted prepare barrier and durable lifecycle recovery.
// Approach: correlate existing wire identities before selecting any real adapter.
// Status: proposal only; no process is launched and no capability is advertised.
#[derive(Debug, Clone)]
pub struct WorkloadIntent {
    pub request: RequestId,
    pub scope: Scope,
    pub generation: Generation,
    pub spec: ServiceSpec,
}
// Phase 2: one execution observation is shared by preparation and sender review.
// It remains an unverified observation; it is never a transferable bearer grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionIdentity {
    pub scope: Scope,
    pub generation: Generation,
    pub incarnation: IncarnationId,
    pub boot_id: String,
    pub process_start: u64,
    pub cgroup_identity: String,
}
#[derive(Debug, Clone)]
pub struct PreparedIdentity {
    pub execution: ExecutionIdentity,
    pub image: ImageRef,
    pub activation_nonce: [u8; 32],
}
