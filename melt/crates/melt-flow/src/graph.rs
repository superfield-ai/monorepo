//! Inert graph proposal. It has no runtime dependency on the development daemon.
use std::num::NonZeroU64;
// Plan: melt-agent-flow-runtime
// Intent: pin graph work, explicit human approval and cancellation/effect identities.
// Approach: application-owned graph semantics over protocol adapters, never ctl implementation links.
// Status: proposed first subset; no graph executes, approval is not inferred from strings.
#[derive(Debug, Clone)]
pub struct GraphIntent {
    pub digest: [u8; 32],
    pub nodes: Vec<NodeIntent>,
    pub cancellation_id: String,
}
#[derive(Debug, Clone)]
pub struct NodeIntent {
    pub id: String,
    pub needs: Vec<String>,
    pub action: ActionIntent,
    pub attempts: NonZeroU64,
}
#[derive(Debug, Clone)]
pub enum ActionIntent {
    Workload {
        deployment: String,
        effect_key: String,
    },
    HumanApproval {
        action_digest: [u8; 32],
        artifact_digest: [u8; 32],
        environment: String,
    },
    Join,
}
pub trait GraphAuthority {
    type VerifiedApproval;
    type Error;
    fn verify_approval(&self, node: &NodeIntent) -> Result<Self::VerifiedApproval, Self::Error>;
    fn cancel(&self, execution: &str) -> Result<(), Self::Error>;
}
