// tighten_planes.rs — the mediated planes a policy-tightening transaction reconciles.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Revocation is an observed transaction")
//   - crates/fastenv/docs/service-seam.md ("Policy tightening, as implemented")
//
// Plan: fastenv-policy-tightening-transaction
// Intent: each adapter wraps one authority fastenv really holds (the socket-grant token authority, a
//         relay, the activation authority for credential receipts, the controller lease store) and does
//         three things the transaction needs: fence new mediated operations, withdraw the authority of
//         the scopes whose policy changed, and read the authority back to say what is left.
// Approach: a signed token, a relay grant, a prepared credential and a controller lease cannot be
//           narrowed in place, so the adapters revoke them for the affected scopes and the owner issues
//           new ones under the new policy version. Nothing here reaches past fastenv: a credential the
//           workload already consumed, data already read, and effects already completed are reported as
//           not claimed. A destination-side revocation needs destination-side evidence this module does
//           not have.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::activation::Activation;
use crate::backend::DeploymentId;
use crate::ns::nest::tighten::{
    Narrowing, Plane, PLANE_CHILD_TOKENS, PLANE_CONTROLLER_EXPIRY, PLANE_CREDENTIALS, PLANE_RELAYS,
};
use crate::relay::Relay;
use crate::reservations::Reservations;
use crate::socket_grant::Authority;

fn pick<'a, T>(pairs: &'a [(String, T)], scopes: &'a [String]) -> impl Iterator<Item = &'a T> + 'a {
    let set: BTreeSet<&String> = scopes.iter().collect();
    pairs
        .iter()
        .filter(move |(s, _)| set.contains(s))
        .map(|(_, v)| v)
}

/// Child tokens of the socket-grant authority, by job. A job belongs to one scope.
pub struct TokenPlane {
    pub authority: Arc<Authority>,
    /// `(scope, job)`.
    pub jobs: Vec<(String, String)>,
}

impl Plane for TokenPlane {
    fn name(&self) -> &'static str {
        PLANE_CHILD_TOKENS
    }
    fn fence(&self, n: &Narrowing) -> Result<(), String> {
        let jobs: Vec<String> = pick(&self.jobs, &n.subtree).cloned().collect();
        self.authority.fence_jobs(&n.txn, &jobs);
        Ok(())
    }
    fn enforce(&self, n: &Narrowing) -> Result<(), String> {
        // Every job is attempted: one the disk refuses must not leave the next one's tokens usable.
        let failed: Vec<String> = pick(&self.jobs, &n.revoke_scopes)
            .filter_map(|job| {
                let refused = self.authority.end_job(job, "policy tightened").err()?;
                Some(format!("job {job}: {refused:?}"))
            })
            .collect();
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String> {
        let mut left = Vec::new();
        for job in pick(&self.jobs, &n.revoke_scopes) {
            for (id, _, _) in self.authority.usable_tokens_of_job(job) {
                left.push(format!("token {id} of job {job} is still usable"));
            }
        }
        Ok(left)
    }
    fn not_claimed(&self, n: &Narrowing) -> Vec<String> {
        if pick(&self.jobs, &n.revoke_scopes).next().is_none() {
            return Vec::new();
        }
        vec!["child-tokens: data already read and operations already completed under a revoked token are not withdrawn".into()]
    }
    fn release(&self, n: &Narrowing) -> Result<(), String> {
        self.authority.release_job_fence(&n.txn);
        Ok(())
    }
}

/// Relay grants. A relay's endpoints are immutable, so the affected relay is revoked.
pub struct RelayPlane {
    /// `(scope, relay)`.
    pub relays: Vec<(String, Relay)>,
}

impl Plane for RelayPlane {
    fn name(&self) -> &'static str {
        PLANE_RELAYS
    }
    fn fence(&self, n: &Narrowing) -> Result<(), String> {
        pick(&self.relays, &n.subtree).for_each(Relay::fence);
        Ok(())
    }
    fn enforce(&self, n: &Narrowing) -> Result<(), String> {
        pick(&self.relays, &n.revoke_scopes).for_each(Relay::revoke);
        Ok(())
    }
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String> {
        // Clean only when the relay is revoked and no pair is live: the flag
        // alone says nothing of a pair still carrying bytes.
        Ok(pick(&self.relays, &n.revoke_scopes)
            .filter_map(|r| {
                if !r.is_revoked() {
                    return Some(format!("relay of {} is not revoked", r.incarnation()));
                }
                match r.live_pairs() {
                    0 => None,
                    live => Some(format!(
                        "relay of {} is revoked and {live} pair(s) are still live",
                        r.incarnation()
                    )),
                }
            })
            .collect())
    }
    fn not_claimed(&self, n: &Narrowing) -> Vec<String> {
        if pick(&self.relays, &n.revoke_scopes).next().is_none() {
            return Vec::new();
        }
        vec!["relays: bytes already delivered to a destination are not withdrawn".into()]
    }
    fn release(&self, n: &Narrowing) -> Result<(), String> {
        pick(&self.relays, &n.subtree).for_each(Relay::unfence);
        Ok(())
    }
}

/// Credential activation. A prepared record and a presented receipt are fastenv's to withdraw. A
/// receipt already consumed released a credential to the workload, and that is not.
pub struct CredentialPlane {
    pub activation: Arc<Activation>,
    /// `(scope, incarnation uuid)`.
    pub incarnations: Vec<(String, String)>,
}

impl Plane for CredentialPlane {
    fn name(&self) -> &'static str {
        PLANE_CREDENTIALS
    }
    fn fence(&self, n: &Narrowing) -> Result<(), String> {
        for inc in pick(&self.incarnations, &n.subtree) {
            if !self.activation.fence_incarnation(inc) {
                return Err(format!("{inc} is not an incarnation uuid"));
            }
        }
        Ok(())
    }
    fn enforce(&self, n: &Narrowing) -> Result<(), String> {
        for inc in pick(&self.incarnations, &n.revoke_scopes) {
            self.activation.forget(inc);
        }
        Ok(())
    }
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String> {
        Ok(pick(&self.incarnations, &n.revoke_scopes)
            .filter(|inc| self.activation.prepared(inc).is_some())
            .map(|inc| format!("incarnation {inc} still has a prepared activation record"))
            .collect())
    }
    fn not_claimed(&self, n: &Narrowing) -> Vec<String> {
        let consumed = self.activation.consumed_all();
        pick(&self.incarnations, &n.revoke_scopes)
            .filter(|inc| consumed.values().any(|v| v == *inc))
            .map(|inc| {
                format!(
                    "credentials: a receipt for {inc} was already consumed, so its credential reached the workload; revoking it at the destination needs destination-side evidence this transaction does not have"
                )
            })
            .collect()
    }
    fn release(&self, n: &Narrowing) -> Result<(), String> {
        for inc in pick(&self.incarnations, &n.subtree) {
            self.activation.unfence_incarnation(inc);
        }
        Ok(())
    }
}

/// Deployment controller leases.
pub struct ControllerPlane {
    pub reservations: Arc<Reservations>,
    /// `(scope, principal, deployment)`.
    pub controllers: Vec<(String, (String, DeploymentId))>,
}

impl Plane for ControllerPlane {
    fn name(&self) -> &'static str {
        PLANE_CONTROLLER_EXPIRY
    }
    fn fence(&self, n: &Narrowing) -> Result<(), String> {
        for (p, d) in pick(&self.controllers, &n.subtree) {
            self.reservations.fence_controller(p, d);
        }
        Ok(())
    }
    fn enforce(&self, n: &Narrowing) -> Result<(), String> {
        // Every controller is attempted: one whose expiry cannot be written must not leave the
        // next selected lease live.
        let failed: Vec<String> = pick(&self.controllers, &n.revoke_scopes)
            .filter_map(|(p, d)| {
                let e = self.reservations.expire_controller(p, d).err()?;
                Some(format!("{p}/{d}: {e:?}"))
            })
            .collect();
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String> {
        Ok(pick(&self.controllers, &n.revoke_scopes)
            .filter(|(p, d)| self.reservations.controller_live(p, d))
            .map(|(p, d)| format!("controller lease of {p}/{d} is still live"))
            .collect())
    }
    fn not_claimed(&self, n: &Narrowing) -> Vec<String> {
        if pick(&self.controllers, &n.revoke_scopes).next().is_none() {
            return Vec::new();
        }
        vec!["controller-expiry: replica reservations the ended epoch made stay until reconciled by the next controller".into()]
    }
    fn release(&self, n: &Narrowing) -> Result<(), String> {
        for (p, d) in pick(&self.controllers, &n.subtree) {
            self.reservations.unfence_controller(p, d);
        }
        Ok(())
    }
}
