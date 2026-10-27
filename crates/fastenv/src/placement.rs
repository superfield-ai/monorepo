//! Placement seams. Proposal only.

// Plan: fastenv-docker-app-profile-completion, fastenv-ext-vm-per-org, fastenv-seam-services
// Intent: distinct placement modes carry distinct obligations and evidence.
// Approach: placement is explicit; local defaults never imply org privilege.
// Status: proposed scaffold; no orchestrator call and no VM provisioning occurs. The native
//         placement variant is deliberately absent until the owner's sibling-placement decision
//         (runtime-sibling-placement-decision, a decision with no code seam) is recorded.
#[derive(Debug, Clone)]
pub enum PlacementIntent {
    DockerLocal { image_digest: [u8; 32] },
    DockerLocalApp { app_id: String, image_digest: [u8; 32] },
    OrgVm { org: String, image_digest: [u8; 32], approved_endpoint_names: Vec<String> },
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
