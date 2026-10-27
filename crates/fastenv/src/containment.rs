//! Descendant containment and tightening seams. Proposal only.
use std::num::NonZeroU64;

// Plan: fastenv-recursive-containment, fastenv-ancestor-authority
// Intent: recursive services require explicit ancestor authority and staged tightening.
// Approach: descendant intents carry parent authority and cleanup obligations.
// Status: no nested containers, seccomp, mounts or cgroups are created.
#[derive(Debug, Clone)]
pub enum TighteningPhase { Admit, Restrict, Fence, Isolate }
#[derive(Debug, Clone)]
pub struct DescendantIntent {
    pub parent_incarnation: String,
    pub controller_epoch: NonZeroU64,
    pub authority_token: [u8; 32],
    pub phase: TighteningPhase,
}
#[derive(Debug, Clone)]
pub enum DescendantBoundary { ParentRequired, ApprovedImage, NetworkGrant, AncestorAuthority, Cleanup }
