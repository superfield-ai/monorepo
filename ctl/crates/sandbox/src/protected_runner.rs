//! Protected runner proposal.

use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;

// Plan: runtime-grant-runner-provisioning, runtime-grant-profile-release-evidence
// Intent: keep operator provisioning and exact-candidate protected evidence separate from proposals.
// Approach: carry independently supplied runner/policy digests and required capability inventory.
// Status: request shape only; no privilege, grant, runner, release tag or protected receipt is created.
#[derive(Debug, Clone)]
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
