//! One maintenance pass that removes rows no verifier can still accept: revoked-token ledger rows, agent and twin
//! token rows, and expired recovery grants. Each keeps a row for `CLOCK_SKEW_SECS` past its expiry. Run it on a
//! timer from one job. It is safe to run at any time and from many processes, since each statement only deletes rows
//! that are already useless.

use crate::agents::{AgentError, AgentRegistry};
use crate::authenticator::RevocationStore;
use crate::recovery_flow::{FlowError, RecoveryService};
use crate::twins::{TwinError, TwinTokens};
use melt_pg::PgError;
use std::fmt;

/// How many rows each purge removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Purged {
    pub revoked_tokens: usize,
    pub agent_tokens: usize,
    pub twin_tokens: usize,
    pub recovery_grants: usize,
}

#[derive(Debug)]
pub enum PurgeError {
    Pg(PgError),
    Agents(AgentError),
    Twins(TwinError),
    Recovery(FlowError),
}

impl fmt::Display for PurgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PurgeError::Pg(e) => write!(f, "{e}"),
            PurgeError::Agents(e) => write!(f, "{e}"),
            PurgeError::Twins(e) => write!(f, "{e}"),
            PurgeError::Recovery(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PurgeError {}

/// Purge everything that has expired as of `now`. Stops at the first error.
pub fn run(
    now: u64,
    store: &RevocationStore,
    agents: &AgentRegistry,
    twins: &TwinTokens,
    recovery: &RecoveryService,
) -> Result<Purged, PurgeError> {
    Ok(Purged {
        revoked_tokens: store.purge_expired(now).map_err(PurgeError::Pg)?,
        agent_tokens: agents.purge_expired(now).map_err(PurgeError::Agents)?,
        twin_tokens: twins.purge_expired(now).map_err(PurgeError::Twins)?,
        recovery_grants: recovery.purge_expired(now).map_err(PurgeError::Recovery)?,
    })
}
