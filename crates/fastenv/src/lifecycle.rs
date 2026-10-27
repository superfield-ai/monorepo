//! Inert design seams for lifecycle preparation and activation. No daemon, grant, profile or wire opcode
//! is registered here.
use crate::backend::{Generation, ImageRef, IncarnationId, RequestId, Scope, ServiceSpec};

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
// Plan: fastenv-socket-sender-binding, fastenv-credential-activation
// Intent: one execution observation shared by preparation and sender binding.
// Approach: extracted from two duplicated identity shapes; an unverified observation, never a bearer grant.
// Status: proposed scaffold (Phase 2 refactor); nothing verifies any field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionIdentity {
    pub scope: Scope,
    pub generation: Generation,
    pub incarnation: IncarnationId,
    pub boot_id: String,
    pub process_start: u64,
    pub cgroup_identity: String,
}
// Plan: fastenv-credential-activation, ccsd-bind-session-to-container
// Intent: a prepared-but-not-running identity that a credential binding can name before release.
// Approach: activation nonce is single-use proposal data; consumption must be durable and happen before release.
// Status: proposed scaffold; no barrier, consumption or process start is implemented.
#[derive(Debug, Clone)]
pub struct PreparedIdentity {
    pub execution: ExecutionIdentity,
    pub image: ImageRef,
    pub activation_nonce: [u8; 32],
}
