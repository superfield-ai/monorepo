//! `revoke-everywhere`, authority side: what one node does when told to
//! revoke, and what it refuses afterwards.
//!
//! The coordinator (`forge_core::revocation`) sends an [`Order`]. This node's
//! [`Authority`] then, in this order:
//!
//! 1. denies new use of the subject, persisted before anything else so a
//!    crash afterwards still leaves the subject denied;
//! 2. revokes the sessions that hold it ([`Effects::revoke_sessions`]);
//! 3. cancels the runs that use it ([`Effects::cancel_runs`]);
//! 4. persists the applied generation and returns an [`Ack`] carrying it.
//!
//! If step 2 or 3 fails the authority returns an error and does not advance
//! its applied generation, so the coordinator records the node as failed,
//! never acknowledged. Replays are idempotent and an older order never lowers
//! the applied generation.
//!
//! Enforcement is [`Authority::check_delivery`]: a denied subject is refused,
//! and a subject with a freshness lease ([`Authority::grant_lease`], for
//! higher-risk secrets) is refused once the lease has expired. A state file
//! that exists but cannot be read refuses everything: damage is never read as
//! "nothing revoked". No file at all means nothing was ever revoked, so a node
//! that never received an order behaves exactly as before.
//!
//! [`Effects`] is a trait so tests use fakes. The production wiring of
//! session and run enumeration per subject is not part of this module.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use forge_core::revocation::{Ack, DeliverError, Order, Transport};
use serde::{Deserialize, Serialize};

/// File name of the state, inside flowd's `log_root`.
pub const STATE_FILE: &str = "revocation-state.json";

/// Side effects of a revocation on live state.
pub trait Effects {
    /// Revoke every session that holds `subject`; returns how many.
    fn revoke_sessions(&self, kind: &str, subject: &str) -> Result<u32, String>;
    /// Cancel every run affected by `subject`; returns how many.
    fn cancel_runs(&self, kind: &str, subject: &str) -> Result<u32, String>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    applied_generation: u64,
    /// `kind/subject` pairs denied for new use.
    #[serde(default)]
    denied: Vec<String>,
    /// `kind/subject` to the unix second its freshness lease expires.
    #[serde(default)]
    leases: BTreeMap<String, u64>,
}

fn key(kind: &str, subject: &str) -> String {
    format!("{kind}/{subject}")
}

/// This node's revocation authority, backed by one state file.
pub struct Authority<E: Effects> {
    path: PathBuf,
    effects: E,
}

impl<E: Effects> Authority<E> {
    pub fn new(path: impl Into<PathBuf>, effects: E) -> Self {
        Authority {
            path: path.into(),
            effects,
        }
    }

    fn load(&self) -> Result<State, String> {
        load(&self.path)
    }

    fn save(&self, s: &State) -> Result<(), String> {
        let tmp = self.path.with_extension("tmp");
        let text = serde_json::to_string(s).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Apply `order`. `Ok` only when new use is denied, sessions are revoked,
    /// runs are cancelled and the generation is persisted.
    pub fn apply(&self, order: &Order) -> Result<Ack, String> {
        let mut s = self.load()?;
        let k = key(&order.kind, &order.subject);
        if !s.denied.contains(&k) {
            s.denied.push(k.clone());
        }
        s.leases.remove(&k);
        self.save(&s)?;
        let sessions = self
            .effects
            .revoke_sessions(&order.kind, &order.subject)
            .map_err(|e| format!("revoking sessions failed: {e}"))?;
        let runs = self
            .effects
            .cancel_runs(&order.kind, &order.subject)
            .map_err(|e| format!("cancelling runs failed: {e}"))?;
        s.applied_generation = s.applied_generation.max(order.generation);
        self.save(&s)?;
        Ok(Ack {
            applied_generation: s.applied_generation,
            denied_new_use: true,
            sessions_revoked: sessions,
            runs_cancelled: runs,
        })
    }

    /// Give a higher-risk secret a freshness lease ending at `expires_at`.
    /// Refused for a denied subject.
    pub fn grant_lease(&self, kind: &str, subject: &str, expires_at: u64) -> Result<(), String> {
        let mut s = self.load()?;
        let k = key(kind, subject);
        if s.denied.contains(&k) {
            return Err(format!("{k} is revoked; a lease cannot be granted"));
        }
        s.leases.insert(k, expires_at);
        self.save(&s)
    }

    /// May `subject` be delivered at `now`?
    pub fn check_delivery(&self, kind: &str, subject: &str, now: u64) -> Result<(), String> {
        check_delivery(&self.path, kind, subject, now)
    }
}

fn load(path: &Path) -> Result<State, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t)
            .map_err(|e| format!("revocation state {} is unreadable: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!(
            "revocation state {} is unreadable: {e}",
            path.display()
        )),
    }
}

/// The delivery check against a state file, for callers that hold no
/// [`Authority`] (the run path). Fails closed on a damaged file.
pub fn check_delivery(path: &Path, kind: &str, subject: &str, now: u64) -> Result<(), String> {
    let s = load(path)?;
    let k = key(kind, subject);
    if s.denied.contains(&k) {
        return Err(format!("{kind} '{subject}' has been revoked on this node"));
    }
    if let Some(exp) = s.leases.get(&k) {
        if now >= *exp {
            return Err(format!(
                "freshness lease for {kind} '{subject}' expired; delivery refused until it is renewed"
            ));
        }
    }
    Ok(())
}

/// An [`Authority`] is a coordinator transport to one node.
impl<E: Effects> Transport for Authority<E> {
    fn deliver(&self, _node: &str, order: &Order) -> Result<Ack, DeliverError> {
        self.apply(order).map_err(DeliverError::Failed)
    }
}

#[cfg(test)]
#[path = "revocation_tests.rs"]
mod revocation_tests;
