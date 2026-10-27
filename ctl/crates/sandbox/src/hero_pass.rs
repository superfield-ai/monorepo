//! Native execution proposals. Docker selection and all existing refusals are unchanged.
use forge_core::hero_pass::CandidateBinding;
use std::num::NonZeroU64;
// Plan: ctl-ci-fastenv-backend, ctl-nested-containers-via-fastenv,
//       ctl-agent-sandbox-on-fastenv
// Intent: basic CI, recursive services and vendor-agent parity are distinct evidence obligations.
// Approach: typed exact-run intent names installed build and explicit operator switch,
// while independently enforced ancestry and credential/client parity remain required.
// Status: no backend launch, probe success, installed release or switch is supplied.
pub struct NativeJobIntent {
    pub candidate: CandidateBinding,
    pub installed_ctl_build: String,
    pub principal: String,
    pub domain: String,
    pub incarnation: String,
    pub controller_epoch: NonZeroU64,
    pub image_digest: [u8; 32],
    pub profile: NativeProfile,
    pub operator_switch_record: Option<String>,
    pub required_evidence: Vec<NativeEvidence>,
}
pub enum NativeProfile { ToolchainJob, RecursiveServiceFixtures, VendorAgent }
pub enum NativeEvidence {
    ProtectedExactCandidateReceipt, SenderBinding, HardStorageBound, DeadlineAndCancellation,
    ApprovedImageMapping, GrantedNetwork, RecursiveContainment, IndependentParentAuthority,
    PolicyTighteningFence, DescendantCleanup, VendorLoginCompatibility, MonitoredProxySecrecy,
}
pub trait NativeExecutionAdapter {
    type AcceptedOperation;
    type Error;
    fn submit(&self, intent: &NativeJobIntent) -> Result<Self::AcceptedOperation, Self::Error>;
    fn query_same(&self, operation: &Self::AcceptedOperation) -> Result<ExecutionObservation, Self::Error>;
}
pub enum ExecutionObservation { Pending, Unknown, Interrupted, Refused(String), ObservedExit { code: i32, receipt: Vec<u8> } }

// Plan: runtime-grant-runner-provisioning, runtime-grant-profile-release-evidence
// Intent: keep operator provisioning and exact-candidate protected evidence separate from proposals.
// Approach: carry independently supplied runner/policy digests and required capability inventory.
// Status: request shape only; no privilege, grant, runner, release tag or protected receipt is created.
pub struct ProtectedRunnerIntent {
    pub operator_policy_revision: String,
    pub runner_identity: String,
    pub image_digest: [u8; 32],
    pub kernel_profile_digest: [u8; 32],
    pub storage_bound_bytes: NonZeroU64,
    pub approved_endpoint_names: Vec<String>,
    pub credential_issuer: String,
    pub exact_candidate: CandidateBinding,
}
