//! Core's side of the optional MCP interface (ADR 0016).
//!
//! The MCP interface is a separate process under its own UID (`ccsd-mcp`). It
//! talks to core over the existing socket and wire, so core decides every call
//! from the socket's kernel peer UID. [`Runtime::mcp_admit`] is the gate in
//! front of the daemon's dispatch. For a UID listed in `Config::mcp_peers` it
//!
//! * admits three messages only: `ProviderLeasesRequest` (inspect a lease),
//!   `IncidentReportRequest` (read an incident report) and `SessionPrepare`
//!   (request a session, which the policy then decides). Every other message
//!   is refused `Unauthorized`: no key operation, no policy apply, no secret
//!   release, no revoke, no vault write.
//! * refuses a `SessionPrepare` that asks for file delivery. The interface's
//!   caller is an agent, and a file would put a secret on disk for it.
//! * writes one signed audit record per call, allowed or refused, as that
//!   peer ([`AuditAction::McpCall`]). When the record cannot be written the
//!   call is refused: no unaudited call proceeds.
//!
//! A UID that is not listed passes through untouched, so the gate changes
//! nothing unless the operator turns the interface on.

use sha2::{Digest, Sha256};

use super::*;
use ccsd_protocol::Message;

/// The tools the interface may use, by the wire message each one sends.
fn admitted(message: &Message) -> bool {
    match message {
        Message::ProviderLeasesRequest | Message::IncidentReportRequest => true,
        Message::SessionPrepare { delivery_mode, .. } => *delivery_mode == 0,
        _ => false,
    }
}

fn detail_of(message: &Message) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"ccsd-mcp-call-v1\0");
    h.update(message.message_type().to_be_bytes());
    h.finalize().into()
}

impl Runtime {
    /// Whether `uid` is an MCP interface UID. Read without the state lock.
    pub fn is_mcp_peer(&self, uid: u32) -> bool {
        self.mcp_peers.contains(&uid)
    }

    /// Refuses, by name, every message a store opened by
    /// `ccsd --migrate-from-software-kek` does not serve
    /// ([`crate::seal_wire::migrate_only_admits`]). Any other store admits
    /// everything here. Read without the state lock.
    pub fn migrate_only_admit(&self, message: &Message) -> Result<(), Refusal> {
        if self.migrate_only && !crate::seal_wire::migrate_only_admits(message) {
            return Err(Refusal::Vault(crate::vault::VaultFault::MigrateOnly));
        }
        Ok(())
    }

    /// Admits or refuses `message` from `uid` and audits the decision.
    /// Returns `Ok` at once for a UID that is not an MCP interface UID.
    pub fn mcp_admit(&self, uid: u32, message: &Message) -> Result<(), Refusal> {
        if !self.is_mcp_peer(uid) {
            return Ok(());
        }
        #[cfg(test)]
        if self.lock_state()?.cfg.defeat_mcp_gate {
            return Ok(());
        }
        let verdict = if admitted(message) {
            Ok(())
        } else {
            Err(Refusal::Unauthorized)
        };
        let mut g = self.guard()?;
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let outcome = match &verdict {
            Ok(()) => OUTCOME_ALLOWED,
            Err(r) => refusal_code(r),
        };
        let meta = Meta::new(uid, AuditAction::McpCall, [0; 16], epoch, outcome)
            .with_detail(detail_of(message));
        let t = (g.cfg.clock)().max(g.high_water);
        g.commit(Event::AuditOnly { time: t }, Some(meta))?;
        verdict
    }
}

#[cfg(test)]
impl Runtime {
    /// Test-only: switches the gate off or on while the runtime runs, so a
    /// test can build state through the same UID before the gate applies.
    pub(crate) fn set_defeat_mcp_gate(&self, on: bool) {
        self.lock_state().unwrap().cfg.defeat_mcp_gate = on;
    }
}
