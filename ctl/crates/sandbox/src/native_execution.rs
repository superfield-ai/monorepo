//! Native execution proposals. Docker selection and all existing refusals are unchanged:
//! `backend::backend_available(CiBackend::Fastenv)` still answers false, so nothing here is reachable.
use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;

// Plan: ctl-ci-fastenv-backend, ctl-nested-containers-via-fastenv, ctl-agent-sandbox-on-fastenv
// Intent: basic CI, recursive service fixtures and vendor-agent parity are distinct evidence obligations.
// Approach: one profile vocabulary and one evidence list shared by the three native consumers.
// Status: shared vocabulary; no backend launch, probe success, installed release or switch is supplied.
#[derive(Debug, Clone)]
pub enum NativeProfile {
    ToolchainJob,
    RecursiveServiceFixtures,
    VendorAgent,
}
#[derive(Debug, Clone)]
pub enum NativeEvidence {
    ProtectedExactCandidateReceipt,
    SenderBinding,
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

// Plan: ctl-ci-fastenv-backend
// Intent: native `confine_ci` for a bounded toolchain job with authenticated grants, approved mounts and
//         cache, mapped user, network/storage limits, controller epoch and exact SHA/incarnation evidence.
// Approach: submit once, then query the same operation; a missing exit is `Unknown`, never green. The
//           selected backend stays `CiBackend::Fastenv` with no fallback to Docker or the host.
// Status: implemented as `crate::native_ci::run_native_ci_job` over ctl's own `NativeCiHost` seam; its
//         outcome maps onto `ExecutionObservation` (`NativeCiOutcome::observation`) and its receipt is
//         verified (`NativeReceipt::mismatch`). `NativeExecutionAdapter` itself is still not implemented, and
//         no adapter to the real fastenv wire client exists. The backend stays unselectable.
#[derive(Debug, Clone)]
pub struct NativeJobIntent {
    pub candidate: CandidateBinding,
    pub installed_ctl_build: String,
    pub principal: String,
    pub domain: String,
    pub incarnation: String,
    pub controller_epoch: NonZeroU64,
    pub image_digest: [u8; 32],
    pub profile: NativeProfile,
    pub required_evidence: Vec<NativeEvidence>,
}
pub trait NativeExecutionAdapter {
    type AcceptedOperation;
    type Error;
    fn submit(&self, intent: &NativeJobIntent) -> Result<Self::AcceptedOperation, Self::Error>;
    fn query_same(
        &self,
        operation: &Self::AcceptedOperation,
    ) -> Result<ExecutionObservation, Self::Error>;
}
#[derive(Debug, Clone)]
pub enum ExecutionObservation {
    Pending,
    Unknown,
    Interrupted,
    Refused(String),
    ObservedExit { code: i32, receipt: Vec<u8> },
}

// Plan: ctl-nested-containers-via-fastenv
// Intent: translate supported test-service launch declarations into scoped native child environments
//         under the parent job, with independent parent-policy enforcement and no further delegation.
// Approach: a child names its parent job incarnation; resources are charged to every ancestor; cleanup
//           completes only after the full subtree is observed empty.
// Status: proposed scaffold; no child is launched and `RecursiveServiceFixtures` has no passed profile.
#[derive(Debug, Clone)]
pub enum ChildDelegation {
    None,
}
#[derive(Debug, Clone)]
pub struct ChildServiceIntent {
    pub parent: NativeJobIntent,
    pub service: String,
    pub image_digest: [u8; 32],
    pub memory_bytes: NonZeroU64,
    pub delegation: ChildDelegation,
}

// Plan: ctl-agent-sandbox-on-fastenv
// Intent: the vendor CLI sandbox on the admitted native profile with bounded endpoints, worktree isolation,
//         declared credential delivery and complete cancellation, after the recorded decision permits it.
// Approach: Docker stays the default until `operator_switch_record` names the existing explicit operator
//           switch; a refused native capability never falls back to raw credential files or the host.
// Status: implemented as `crate::native_agent` (the operator switch `SandboxConfig::agent_backend`, the request,
//         its acceptance, the endpoint check and the turn over `NativeAgentHost`). This scaffold type itself is
//         still not read. `crate::native_agent_wire` serves `NativeAgentHost` over the wire, and workctl still
//         refuses a selected native sandbox by name (`native-agent-turn-not-wired`, no volume is mounted
//         into a job). A live vendor login through the relay is not observed.
#[derive(Debug, Clone)]
pub enum AgentCredentialDelivery {
    MonitoredProxy,
    DeclaredFile,
}
#[derive(Debug, Clone)]
pub struct AgentSandboxIntent {
    pub job: NativeJobIntent,
    pub vendor: String,
    pub worktree: String,
    pub approved_endpoint_names: Vec<String>,
    pub credential_delivery: AgentCredentialDelivery,
    pub operator_switch_record: Option<String>,
}
