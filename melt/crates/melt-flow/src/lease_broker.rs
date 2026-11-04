//! A [`CredentialBroker`] over the melt-cred lease store.
//!
//! The runner asks for a lease scoped to `execution/node` for one deployment. This adapter issues a melt-cred lease
//! on the secret the store holds under the deployment's name, to the uid the steps run as, for a fixed ttl. Each
//! call is a new lease, so a lease is never shared between nodes or attempts. `revoke` revokes it in the store, so
//! a step that kept the lease id cannot read the secret after the step ends. The flow lease id is the melt-cred
//! lease id. The secret never passes through the runner: the step reads it from melt-cred with the lease id.

use crate::runner::{CredentialBroker, Lease};
use melt_cred::lease::{LeaseId, LeaseStore};
use std::sync::Arc;
use std::time::Duration;

pub struct LeaseBroker {
    store: Arc<LeaseStore>,
    uid: u32,
    ttl: Duration,
}

impl LeaseBroker {
    /// `uid` is the uid the steps run as. The store's policy must let it lease each deployment's scope for `ttl`.
    pub fn new(store: Arc<LeaseStore>, uid: u32, ttl: Duration) -> LeaseBroker {
        LeaseBroker { store, uid, ttl }
    }
}

impl CredentialBroker for LeaseBroker {
    fn lease(&self, scope: &str, deployment: &str) -> Result<Lease, String> {
        let grant = self
            .store
            .issue(self.uid, deployment, self.ttl)
            .map_err(|e| format!("melt-cred: {e}"))?;
        Ok(Lease {
            id: grant.id.to_string(),
            scope: scope.to_string(),
        })
    }

    fn revoke(&self, lease: &Lease) {
        // An id this broker did not issue cannot parse or is unknown to the store. Either way nothing is live.
        if let Ok(id) = LeaseId::parse(&lease.id) {
            let _ = self.store.revoke(self.uid, &id);
        }
    }
}
