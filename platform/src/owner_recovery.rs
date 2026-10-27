//! Owner-authorized membership and key-loss recovery seams. Recovery-key provisioning, proof, rotation
//! and revocation are implemented on main (`claims.rs` `recovery_key.*` operations and
//! `registry::Registry::active_recovery_key`); the earlier proposal variants for them were removed in
//! Phase 2. No database, key store, enrollment or recovery path is wired here.
use uuid::Uuid;

// Plan: platform-owner-agent-enrollment
// Intent: enroll an additional agent only with a fresh action/tenant/new-key-bound recovery-owner proof
//         plus proof of possession of the new agent key; the new member gets recorded grants and no
//         owner recovery authority.
// Approach: add an enrollment action to the existing `recovery_key.challenge`/`submit` flow so the owner
//           challenge binds the new key; verify possession with the claim-style challenge. A session alone
//           or a foreign owner key never approves.
// Status: proposed scaffold; nothing implements the trait.
#[derive(Debug, Clone)]
pub struct AgentEnrollmentIntent {
    pub tenant: Uuid,
    pub new_agent_public_key: String,
    pub owner_challenge_id: Uuid,
    pub possession_challenge_id: Uuid,
    pub granted_scopes: Vec<String>,
}
pub trait AgentEnrollment {
    type VerifiedOwner;
    type VerifiedPossession;
    type Enrolled;
    type Error;
    fn verify_owner(&self, intent: &AgentEnrollmentIntent, signature: &[u8]) -> Result<Self::VerifiedOwner, Self::Error>;
    fn verify_possession(&self, intent: &AgentEnrollmentIntent, signature: &[u8]) -> Result<Self::VerifiedPossession, Self::Error>;
    fn enroll(&self, owner: Self::VerifiedOwner, possession: Self::VerifiedPossession) -> Result<Self::Enrolled, Self::Error>;
}

// Plan: platform-key-loss-recovery
// Intent: after every enrolled agent key is lost, restore organization access only through a fresh
//         tenant/target-key-bound recovery-key proof, retiring superseded access atomically.
// Approach: a dedicated recovery-key action bound to the replacement key; no support, payment or browser
//           evidence type exists to substitute. The enrolled-agent `recovery.*` flow stays separate.
// Status: proposed scaffold; nothing implements the trait.
#[derive(Debug, Clone)]
pub struct KeyLossRecoveryIntent {
    pub tenant: Uuid,
    pub replacement_agent_public_key: String,
    pub owner_challenge_id: Uuid,
}
pub trait KeyLossRecovery {
    type Restored;
    type Error;
    fn restore(&self, intent: &KeyLossRecoveryIntent, recovery_key_signature: &[u8]) -> Result<Self::Restored, Self::Error>;
}
