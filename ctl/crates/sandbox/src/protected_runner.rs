//! Protected runner proposal.

use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;

// Plan: runtime-grant-profile-release-evidence
// Intent: keep operator provisioning and exact-candidate protected evidence separate from proposals.
// Approach: carry independently supplied runner/policy digests, the versioned foundation evidence contract
//           (fastenv `conformance::foundation`, still version 0) and an evidence class; only `Protected`
//           at the exact head can satisfy a cutover, and no gate capability is self-granted.
// Status: request shape only; no privilege, grant, runner, release tag or protected receipt is created.
//         platform-ci-request-executor has its own product-side seam in `platform/src/executors.rs`.
#[derive(Debug, Clone)]
pub struct ProtectedRunnerIntent {
    pub operator_policy_revision: String,
    pub runner_identity: String,
    pub image_digest: [u8; 32],
    pub kernel_profile_digest: [u8; 32],
    pub storage_bound_bytes: NonZeroU64,
    pub approved_endpoint_names: Vec<String>,
    pub credential_issuer: String,
    pub foundation_contract_version: u32,
    pub exact_candidate: CandidateBinding,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceClass {
    Protected,
    Advisory,
    DockerOrTrusted,
    MissingPrerequisite(String),
    StaleBase,
}
