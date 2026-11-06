//! Proposed workload binding and monitoring interfaces. These traits are not
//! encoded by the wire protocol. The activation receipt itself is: it is
//! message type 66 (`crate::ActivationReceipt`, decided from canon, 6 November
//! 2026), never general KeySign use.
use std::num::NonZeroU64;

// Plan: ccsd-bind-session-to-container
// Intent: bind credential use to directly observed immutable prepared state.
// Approach: a read-only enrolled watcher supplies the observation; callers cannot attest.
// Status: proposal only. The implemented watcher, receipt and verifier are in
// `ccsd_core::binding` (30 October 2026), with core-shaped types (16-byte IDs, second
// clock). The receipt's wire message is `crate::Message::ActivationReceipt` (type 66), and
// the lifecycle transport is ccsd-core's fastenv wire client (`fastenv_source.rs`). These
// proposal types stay unassigned.
#[derive(Debug, Clone)]
pub struct BindingIntent {
    pub principal: String,
    pub domain: String,
    pub deployment: String,
    pub service: String,
    pub generation: NonZeroU64,
    pub incarnation: String,
    pub workload_digest: [u8; 32],
    pub activation_nonce: [u8; 32],
    pub issuer_epoch: NonZeroU64,
    pub audience: String,
    pub expires_unix_ms: NonZeroU64,
}
pub trait LifecycleWatcher {
    type PreparedObservation;
    type Error;
    fn observe_directly(
        &self,
        intent: &BindingIntent,
    ) -> Result<Self::PreparedObservation, Self::Error>;
}
pub trait ActivationIssuer<O> {
    type Receipt;
    type Error;
    fn bind_and_issue(
        &self,
        intent: &BindingIntent,
        observation: O,
    ) -> Result<Self::Receipt, Self::Error>;
}
