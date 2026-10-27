//! Owner recovery-key proposal. Exclusively bound to recovery authority proofs.
//! No database, key store or enrollment path is wired.
use std::num::NonZeroU64;
use uuid::Uuid;

// Plan: platform-recovery-key-provisioning, platform-owner-agent-enrollment,
//       platform-key-loss-recovery
// Intent: owner recovery-key proof exclusively authorizes organization ownership changes.
// Approach: tenant/action/target-key bound single-use challenges; browser/support do not substitute.
// Status: proposal; creates no key, owner, agent enrollment or recovery grant.
#[derive(Debug, Clone)]
pub enum OwnerAction { Provision, Rotate, Revoke, EnrollAgent, RecoverLostAgentKeys }
#[derive(Debug, Clone)]
pub struct OwnerProofIntent {
    pub tenant: Uuid,
    pub action: OwnerAction,
    pub target_key_digest: [u8; 32],
    pub challenge: [u8; 32],
    pub expires_unix_ms: NonZeroU64,
}
pub trait RecoveryOwnerAuthority {
    type VerifiedOwnerProof;
    type Error;
    fn verify_and_consume(&self, action: &OwnerProofIntent, signed_proof: &[u8])
        -> Result<Self::VerifiedOwnerProof, Self::Error>;
}
