//! Placement seams. Proposal only.
use std::num::NonZeroU64;

// Plan: fastenv-docker-app-profile-completion, fastenv-ext-vm-per-org, fastenv-seam-services
// Intent: distinct placement modes carry distinct obligations and evidence.
// Approach: placement is explicit; local defaults never imply org privilege.
// Status: shared vocabulary; no orchestrator call and no VM provisioning occurs. The native
//         placement variant is deliberately absent until runtime-sibling-placement-decision (a
//         documentation decision with no code seam) is merged in canon.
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
/// Throwaway review list for the synthesis example; not consulted by any admission path.
pub fn lifecycle_obligations() -> Vec<Obligation> {
    vec![Obligation::PreparedIdentityRequired, Obligation::SenderBindingRequired,
        Obligation::HardStorageBound, Obligation::DeadlineAndCancellation,
        Obligation::ApprovedImageMapping, Obligation::GrantedNetwork]
}

// Plan: fastenv-docker-app-profile-completion
// Intent: the local-app subset supported Compose workloads need, each case on a real engine.
// Approach: the optional `docker` module keeps refusing a requirement until its conformance case passes;
//           this list names the cases, it never marks one supported.
// Status: vocabulary only; the feature's code is in `crates/fastenv/src/docker` (feature `docker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAppRequirement {
    RetainedSingleWriterVolume, ReadOnlyFile, LocalNetworking, DeclaredIngress, Readiness,
    BoundedLogs, ImageAuthorization, PersistentAdapterRecovery,
}

// Plan: fastenv-ext-vm-per-org
// Intent: an org-keyed VM lifecycle with a guest fastenv service and authenticated bounded host/guest
//         transport; hosts without approved optional prerequisites refuse the VM profile.
// Approach: explicit boot/start/stop/adopt/reboot/cleanup on one org's VM; no cross-org mount or reuse.
//           The design itself is fastenv-ext-vm-design (a scout with no code seam here).
// Status: proposed scaffold; nothing implements the trait and no VM is provisioned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgVmPrerequisite { Kvm, ApprovedKernel, ApprovedGuestImage, HostGuestTransport, OperatorConfiguration }
pub trait OrgVmLifecycle {
    type VmHandle;
    type Error;
    /// Refuses, naming each missing prerequisite, before any side effect.
    fn preflight(&self, intent: &PlacementIntent) -> Result<(), Vec<OrgVmPrerequisite>>;
    fn boot(&self, intent: &PlacementIntent, generation: NonZeroU64) -> Result<Self::VmHandle, Self::Error>;
    fn adopt(&self, org: &str) -> Result<Option<Self::VmHandle>, Self::Error>;
    fn stop_and_clean(&self, vm: Self::VmHandle) -> Result<(), Self::Error>;
}
