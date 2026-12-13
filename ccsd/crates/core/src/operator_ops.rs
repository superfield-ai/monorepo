//! An administrator binds a broker session for a named workload UID
//! (feature `ccsd-operator-cli`, the `ccsd-ctl session bind` command).
//!
//! Before this, a session's principal was always the peer that prepared it,
//! so only the workload's own UID could bind its session. A broker's
//! workload is a service account the operator does not log in as, so the
//! operator could not bind its session. [`Runtime::operator_bind_session`]
//! lets an administrator do it with the administrator's own identity:
//!
//! * The caller must be a configured administrator (`--admin`). Any other
//!   peer is refused `Unauthorized`, and the refusal is audited under the
//!   caller's UID. Nothing is prepared.
//! * The session's principal is `owner_uid`, never the caller. Typed policy
//!   is evaluated for that UID exactly as for its own `SessionPrepare`, so
//!   the administrator can bind only what policy already grants that UID.
//! * The delivery mode is always `ccsd-proxy`: this binds a broker session.
//!   The assurance is 0, there is no upstream lifetime and no job deadline,
//!   and the lifetime is capped by policy and `SESSION_MAX_LIFETIME_SECS`.
//! * The binding evidence is the administrator's statement, not a lifecycle
//!   observation: no watcher saw the workload. The digest is the image digest
//!   the administrator names. The audit trail holds the owner's prepare and
//!   bind records and one more `SessionBind` record under the
//!   administrator's UID, so the journal shows who bound it.

use super::*;

impl Runtime {
    /// Prepares and binds a `ccsd-proxy` session whose principal is
    /// `owner_uid`, on behalf of the administrator `operator_uid`. Returns the
    /// session ID.
    pub fn operator_bind_session(
        &self,
        operator_uid: u32,
        owner_uid: u32,
        ids: SessionIds,
        mut request: policy::Request,
    ) -> Result<[u8; 16], Refusal> {
        let observed_at = {
            let mut g = self.guard()?;
            #[cfg(any(test, feature = "test-defeat-operator-admin"))]
            let defeat = g.cfg.defeat_operator_admin;
            #[cfg(not(any(test, feature = "test-defeat-operator-admin")))]
            let defeat = false;
            if !defeat && !g.cfg.admins.contains(&operator_uid) {
                return g.refuse(
                    operator_uid,
                    AuditAction::SessionBind,
                    [0; 16],
                    Refusal::Unauthorized,
                );
            }
            g.require_normal()?;
            g.now()?
        };
        request.uid = owner_uid;
        request.action = policy::Action::Authorize;
        request.delivery_mode = policy::DeliveryMode::CcsdProxy;
        request.assurance = 0;
        request.upstream_lifetime_secs = None;
        let ids = SessionIds {
            job_deadline: None,
            ..ids
        };
        let evidence = Evidence {
            incarnation_id: ids.incarnation_id,
            nonce: ids.nonce,
            service_id: ids.service_id,
            digest: ids.digest,
            observed_at,
        };
        let id = self.prepare_session(owner_uid, ids, request)?;
        // Core is the observer here, so the bind observes at its own check:
        // the time taken above, before the prepare record was written, could
        // be more than LIVENESS_MAX_AGE_SECS old by then on a loaded host, and
        // core refused its own bind as StaleLiveness.
        self.bind_prepared(owner_uid, id, evidence, true)?;
        let mut g = self.guard()?;
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            operator_uid,
            AuditAction::SessionBind,
            id,
            epoch,
            OUTCOME_ALLOWED,
        );
        let t = g.now()?;
        g.commit(Event::AuditOnly { time: t }, Some(meta))?;
        Ok(id)
    }
}
