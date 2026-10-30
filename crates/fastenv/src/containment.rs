//! Descendant containment and policy tightening seams. Proposal only; nothing is created.
use crate::backend::IncarnationId;
use std::num::NonZeroU64;

// Plan: fastenv-recursive-containment, fastenv-native-containment-prototype
// Intent: bounded child-scope launch inside the enclosing PID, cgroup and lifetime of an exact parent,
//         with independently reconstructed filesystem, network and credential authority.
// Approach: a descendant intent names the parent incarnation and controller epoch; the boundary list is
//           the vocabulary the scout prototype must exercise before the feature implements it. The
//           scout's own evidence contract is `conformance::acceptance::NATIVE_CONTAINMENT_PROTOTYPE`.
// Status: the vocabulary is exercised by `ns::nest::runtime`; this type creates nothing itself.
#[derive(Debug, Clone)]
pub struct DescendantIntent {
    pub parent_incarnation: IncarnationId,
    pub controller_epoch: NonZeroU64,
    /// Opaque proposal for ancestor authority; it is never itself authority.
    pub authority_proposal: [u8; 32],
    pub max_depth: NonZeroU64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescendantBoundary {
    ParentRequired,
    ApprovedImage,
    NetworkGrant,
    AncestorAuthority,
    Cleanup,
}

// Plan: fastenv-recursive-containment
// Intent: parent closure serializes with irreversible activation; cancellation observes recursive
//         emptiness, never an empty immediate cgroup.
// Approach: the launch takes an independently verified parent; emptiness is an observation with an
//           explicit unknown state.
// Status: implemented by `ns::nest::runtime::NestRuntime` (fixture-tier evidence in
//         tests/recursive_containment.rs; grant-tier tests there run only on a grant host).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtreeState {
    RecursivelyEmpty,
    Live { processes: NonZeroU64 },
    Unknown(String),
}
pub trait RecursiveContainment {
    type VerifiedParent;
    type ChildScope;
    /// What the caller asks for. It names no parent and carries no authority.
    type Request;
    type Error;
    fn launch_child(
        &self,
        parent: &Self::VerifiedParent,
        intent: &DescendantIntent,
        request: Self::Request,
    ) -> Result<Self::ChildScope, Self::Error>;
    fn observe_subtree(&self, parent: &Self::VerifiedParent) -> Result<SubtreeState, Self::Error>;
}

// Plan: fastenv-policy-tightening-transaction
// Intent: narrow an active parent boundary across all descendants before acknowledging success.
// Approach: persist requested, effective and pending versions; fence admission, delegation, activation
//           and mediated operations; enforce or terminate; only then commit. Recovery keeps the fence.
// Status: proposed scaffold; no transaction, journal record or enforcement exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TighteningPhase {
    Requested,
    Fenced,
    Enforced,
    Committed,
}
#[derive(Debug, Clone)]
pub struct PolicyVersions {
    pub requested: NonZeroU64,
    pub effective: NonZeroU64,
    /// Set while a tightening is fenced but not committed. Residual authority is reported, not hidden.
    pub pending: Option<(NonZeroU64, TighteningPhase)>,
}
pub trait PolicyTightening {
    type Fence;
    type Error;
    fn fence(
        &self,
        root: &IncarnationId,
        requested: NonZeroU64,
    ) -> Result<Self::Fence, Self::Error>;
    /// Enforce on every descendant, or terminate those that cannot be narrowed.
    fn enforce(&self, fence: &Self::Fence) -> Result<PolicyVersions, Self::Error>;
    fn commit(&self, fence: Self::Fence) -> Result<PolicyVersions, Self::Error>;
}
