//! Placement seams. Proposal only.

// Plan: fastenv-placement-docker-local-app, fastenv-placement-org-vm,
//       fastenv-placement-proxy-secrecy
// Intent: distinct placement modes carry distinct obligations and evidence.
// Approach: placement is explicit; local defaults never imply org privilege.
// Status: no orchestrator calls, no VM/proxy provisioning occurs.
#[derive(Debug, Clone)]
pub enum PlacementIntent {
    DockerLocal { image_digest: [u8; 32] },
    DockerLocalApp { app_id: String, image_digest: [u8; 32] },
    OrgVm { pool: String, image_digest: [u8; 32], approved_endpoint_names: Vec<String> },
    Unspecified,
}
#[derive(Debug, Clone)]
pub enum Obligation {
    PreparedIdentityRequired,
    SenderBindingRequired,
    HardStorageBound,
    DeadlineAndCancellation,
    ApprovedImageMapping,
    GrantedNetwork,
    RecursiveContainment,
    IndependentParentAuthority,
    PolicyTighteningFence,
    DescendantCleanup,
    VendorLoginCompatibility,
    MonitoredProxySecrecy,
}
pub fn lifecycle_obligations() -> Vec<Obligation> {
    vec![Obligation::PreparedIdentityRequired, Obligation::SenderBindingRequired,
        Obligation::HardStorageBound, Obligation::DeadlineAndCancellation,
        Obligation::ApprovedImageMapping, Obligation::GrantedNetwork]
}
