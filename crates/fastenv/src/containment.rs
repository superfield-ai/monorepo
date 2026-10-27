//! Descendant containment and tightening seams. Proposal only; nothing is created.
use crate::backend::IncarnationId;
use std::num::NonZeroU64;

// Plan: fastenv-recursive-containment, fastenv-policy-tightening-transaction,
//       fastenv-native-containment-prototype, fastenv-runtime-watchdog
// Intent: recursive services need explicit ancestor authority and staged tightening; supervision
//         must outlive the request-serving daemon.
// Approach: descendant intents name the parent incarnation, epoch and cleanup obligations.
// Status: proposed scaffold; no nested container, seccomp, mount, cgroup or watchdog is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TighteningPhase { Admit, Restrict, Fence, Isolate }
#[derive(Debug, Clone)]
pub struct DescendantIntent {
    pub parent_incarnation: IncarnationId,
    pub controller_epoch: NonZeroU64,
    /// Opaque proposal for ancestor authority; it is never itself authority.
    pub authority_proposal: [u8; 32],
    pub phase: TighteningPhase,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescendantBoundary { ParentRequired, ApprovedImage, NetworkGrant, AncestorAuthority, Cleanup }
/// Supervision of a timed job, independent of the request-serving daemon.
#[derive(Debug, Clone)]
pub struct DeadlineIntent {
    pub incarnation: IncarnationId,
    pub deadline_unix_ms: NonZeroU64,
    pub kill_grace_ms: NonZeroU64,
}
