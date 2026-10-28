//! Key-loss recovery seam. Recovery-key binding at the first claim, proof, rotation and revocation are
//! implemented on main (`claims.rs` `claim.submit` and `recovery_key.*` operations, and
//! `registry::Registry::active_recovery_key`), and so is additional-agent enrollment (`claims.rs`
//! `agent_enrollment.challenge`/`submit`, approved by the `recovery_key` `enroll` action). The earlier proposals
//! for them were removed. No database, key store or recovery path is wired here.
use uuid::Uuid;

// Plan: platform-key-loss-recovery
// Intent: after every enrolled agent key is lost, restore organization access only through a fresh
//         tenant/target-key-bound recovery-key proof, retiring superseded access atomically.
// Approach: one more action in `claims.rs::recovery_key_challenge`, beside prove, rotate, revoke
//           and enroll. Like `enroll`, its context binds `target_public_key` (here the replacement agent key)
//           and refuses the recovery key itself; unlike `enroll`, its submit retires every superseded agent
//           key in the same transaction. No support, payment or browser evidence type exists to substitute.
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
    fn restore(
        &self,
        intent: &KeyLossRecoveryIntent,
        recovery_key_signature: &[u8],
    ) -> Result<Self::Restored, Self::Error>;
}
