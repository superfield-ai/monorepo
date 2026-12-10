//! Per-request proxy authorization on the runtime (ADR 0009, ADR 0008).
//!
//! The static-key broker (see [`crate::broker`]) holds a released secret for a
//! session. Before it sends any request upstream it asks core to authorize the
//! validated request object ([`ccsd_protocol::request::ValidatedRequest`]).
//! Core checks everything again and journals the use-intent, with the object's
//! SHA-256 in the signed audit record, before it replies.
//!
//! Rules, all fail closed:
//!
//! * Only a configured broker UID, for the provider whose adapter declaration
//!   produced the object, in a bound, live, undenied, unexpired,
//!   current-epoch session whose principal owns the secret, may ask.
//! * The destination is `host:port` of the object and must be in the policy's
//!   destination set for `ccsd-proxy` delivery. A request the policy does not
//!   name is refused. Method and operation allowlists are the adapter's
//!   declaration (operator configuration), not policy: the ADR 0004 grammar
//!   has no method, path or operation field, and this feature does not add
//!   one.
//! * Every mandatory monitored source must have reported healthy within
//!   [`SOURCE_HEALTH_MAX_AGE_SECS`]. A never-reported, stale or unhealthy
//!   source pauses all new proxy authorizations (`source_paused`, ADR 0006).
//!   The pause lifts by itself on the next healthy report. A denial never
//!   does.
//! * An authorization is valid for at most [`STREAM_REAUTH_SECS`] and never
//!   past the session. A long-lived response stream must be reauthorized,
//!   against the same checks, before each window ends. Unknown requests
//!   (including every request that predates a restart) cannot be
//!   reauthorized.
//!
//! Not implemented: a wire message for any of this, rate budgets, the
//! `non_revocable_copy` exposure note in `inspect`, recording the
//! `derivative` or `static` issuance capability on the vault entry, and any
//! monitor process. Source registration and the mandatory flag are operator
//! configuration here. ADR 0006 says signed policy.

use sha2::{Digest, Sha256};

use super::*;
use crate::journal::{DB_CONNECT, PROXY_REAUTH, PROXY_USE};
use crate::policy::DeliveryMode;
use ccsd_protocol::request::ValidatedRequest;

/// The longest an authorization lasts. An active stream is reauthorized at
/// least this often (chapter 7).
pub const STREAM_REAUTH_SECS: u64 = 5;
/// A healthy report older than this counts as unhealthy. A dead monitor must
/// not leave the gate open. Implementation default, not stated in the canon.
pub const SOURCE_HEALTH_MAX_AGE_SECS: u64 = 30;
/// Most requests tracked for reauthorization at once.
pub const MAX_PROXY_USES: usize = 4096;

/// Why a proxy call was refused, beyond the common session refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyFault {
    /// No valid adapter declaration for the broker's provider.
    NoAdapter,
    /// The object was built for another adapter than the broker's.
    AdapterMismatch,
    /// Reauthorization of a request core did not authorize in this process.
    UnknownRequest,
    /// The report names a source that is not a configured mandatory source.
    UnknownSource,
    /// Too many authorized requests are still open.
    TooManyOpen,
}

/// What a broker asks core to authorize.
#[derive(Debug)]
pub struct ProxyRequest<'a> {
    /// The vault path of the static secret the broker holds.
    pub path: &'a str,
    pub scopes: BTreeSet<String>,
    pub request: &'a ValidatedRequest,
}

/// An authorization for one request, durable before it was returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAuthorization {
    pub session_id: [u8; 16],
    pub request_hash: [u8; 32],
    pub authorized_at: u64,
    /// The broker must not send, and must end the stream, at this time.
    pub expires_at: u64,
    pub policy_epoch: u64,
}

pub(crate) struct ProxyUse {
    pub(super) broker_uid: u32,
    pub(super) path: String,
    /// Which broker kind opened it, so a reauthorization runs the same gate.
    pub(super) kind: GateKind,
    /// The end of its last authorization window, the `expires_at` the broker
    /// was given. A reauthorization refused as `StaleLiveness` before this
    /// time keeps the record, so the broker may retry inside the window.
    pub(super) window_end: u64,
    /// A reauthorization failed with no record and the request was kept for a
    /// retry. Its end owes that record.
    pub(super) failed: Option<Refusal>,
    /// The policy epoch of the last grant that was journaled for this request
    /// (its start, or a reauthorization that changed it). A grant again at
    /// this epoch is unchanged and writes no record (ADR 0010, "What a
    /// journal record is for").
    pub(super) journaled_epoch: u64,
}

/// Which static-key broker kind asks. An HTTP broker needs a valid adapter
/// declaration (ADR 0009). A Postgres broker needs its provider configured as
/// a Postgres provider ([`Config::pg_providers`]). A provider is never both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateKind {
    Http,
    Postgres,
}

fn px(f: ProxyFault) -> Refusal {
    Refusal::Proxy(f)
}

/// The SHA-256 of the validated request object's canonical bytes.
pub fn request_hash(r: &ValidatedRequest) -> [u8; 32] {
    Sha256::digest(r.canonical_bytes()).into()
}

impl Runtime {
    /// A monitor reports a mandatory source healthy or not. Unhealthy takes
    /// effect in memory at once. Healthy needs its audit record durable first.
    pub fn report_source_health(
        &self,
        monitor_uid: u32,
        source: &str,
        healthy: bool,
    ) -> Result<(), Refusal> {
        let mut g = if healthy {
            self.guard()?
        } else {
            self.guard_for_denial()?
        };
        if !g.cfg.monitors.contains(&monitor_uid) {
            return Err(g.denial_refusal(Refusal::Unauthorized));
        }
        let is_mandatory = g.cfg.mandatory_sources.contains(source)
            || g.policy.as_ref().is_some_and(|p| {
                p.sources.get(source) == Some(&crate::policy::SourceMode::Mandatory)
            });
        let is_optional = g
            .policy
            .as_ref()
            .is_some_and(|p| p.sources.get(source) == Some(&crate::policy::SourceMode::Optional));
        if !is_mandatory && !is_optional {
            return Err(g.denial_refusal(px(ProxyFault::UnknownSource)));
        }
        if !healthy {
            let paused = g.source_health.remove(source).is_some();
            // The pause already holds in memory. The answer needs the record.
            let t = (g.cfg.clock)().max(g.high_water);
            let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let meta = Meta::new(
                monitor_uid,
                AuditAction::SourceHealth,
                [0; 16],
                epoch,
                OUTCOME_ALLOWED + 1,
            );
            let event = Event::AuditOnly { time: t };
            // Only a pause that began here is owed: repeats change nothing.
            return if paused {
                g.audit_effect(event, meta)
            } else {
                g.audit(event, meta)
            };
        }
        g.require_normal()?;
        let now = g.now()?;
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            monitor_uid,
            AuditAction::SourceHealth,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(Event::AuditOnly { time: now }, Some(meta))?;
        g.source_health.insert(source.to_string(), now);
        Ok(())
    }

    /// Whether every mandatory source is healthy now. With none configured the
    /// gate is open: monitoring is then absent, not healthy.
    pub fn sources_healthy(&self) -> Result<bool, Refusal> {
        let g = self.guard()?;
        let now = g.now()?;
        Ok(g.sources_ok(now))
    }

    /// Authorizes one validated request. The use-intent, with the request
    /// hash in the signed audit record, is durable before this returns `Ok`.
    pub fn authorize_proxy_request(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        req: ProxyRequest<'_>,
        live: Liveness,
    ) -> Result<ProxyAuthorization, Refusal> {
        // A broker call: its record is fsynced after the lock is let go.
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            let hash = request_hash(req.request);
            let mut a = g.proxy_gate(
                broker_uid,
                session_id,
                &live,
                req.path,
                AuditAction::ProxyUse,
                GateKind::Http,
            )?;
            if g.cfg.adapters.get(&a.provider).map(|s| s.name.as_str())
                != Some(req.request.adapter())
            {
                return g.refuse(
                    broker_uid,
                    AuditAction::ProxyUse,
                    session_id,
                    px(ProxyFault::AdapterMismatch),
                );
            }
            let action = AuditAction::ProxyUse;
            let request = policy::Request {
                action: policy::Action::Authorize,
                uid: a.owner,
                path: req.path.to_string(),
                tier: a.tier,
                assurance: 0,
                local_lifetime_secs: a.expiry.saturating_sub(a.now).max(1),
                upstream_lifetime_secs: None,
                scopes: req.scopes.clone(),
                destination: Some(req.request.authority()),
                delivery_mode: DeliveryMode::CcsdProxy,
            };
            #[cfg(test)]
            let skip_destination = g.cfg.defeat_proxy_destination;
            #[cfg(not(test))]
            let skip_destination = false;
            let verdict = g.policy.as_ref().map(|p| p.evaluate(&request));
            match verdict {
                None => return g.refuse(broker_uid, action, session_id, Refusal::NoPolicy),
                Some(Err(d)) if !(skip_destination && d == policy::Denial::Destination) => {
                    return g.refuse(broker_uid, action, session_id, Refusal::Policy(d));
                }
                _ => {}
            }
            if g.proxy_uses.len() >= MAX_PROXY_USES
                && !g.proxy_uses.contains_key(&(session_id, hash))
            {
                return g.refuse(broker_uid, action, session_id, px(ProxyFault::TooManyOpen));
            }
            a.window_end = a.window_end.min(a.now + STREAM_REAUTH_SECS);
            let out = g.commit_proxy_intent(broker_uid, session_id, PROXY_USE, hash, &a)?;
            g.proxy_uses.insert(
                (session_id, hash),
                ProxyUse {
                    broker_uid,
                    path: req.path.to_string(),
                    kind: GateKind::Http,
                    window_end: out.expires_at,
                    failed: None,
                    journaled_epoch: out.policy_epoch,
                },
            );
            Ok(out)
        })
    }

    /// Reauthorizes an active stream. Every check of the first authorization
    /// runs again against current state. Refusal ends the request for good.
    pub fn reauthorize_proxy_stream(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        request_hash: [u8; 32],
        live: Liveness,
    ) -> Result<ProxyAuthorization, Refusal> {
        // A broker call: its record is fsynced after the lock is let go.
        let mut g = self.lock_for_keep_alive()?;
        g.reauth_journal_gate(broker_uid, session_id, request_hash, None)?;
        self.deferred(g, |g| {
            g.reauthorize_stream(broker_uid, session_id, request_hash, live)
        })
    }

    /// The broker finished or abandoned a request. It cannot be reauthorized.
    /// Nothing is journaled and no fsync waited for, unless a failed
    /// reauthorization of the request still has no record.
    pub fn end_proxy_request(&self, broker_uid: u32, session_id: [u8; 16], request_hash: [u8; 32]) {
        if let Ok(mut g) = self.lock_state() {
            if g.broker_use(broker_uid, session_id, request_hash).is_some() {
                let ended = g.proxy_uses.remove(&(session_id, request_hash));
                if let Some(why) = ended.and_then(|u| u.failed) {
                    g.record_failed_end(broker_uid, session_id, request_hash, &why);
                }
            }
        }
    }
}

impl Inner {
    /// [`Runtime::reauthorize_proxy_stream`] under the state lock. A failure
    /// that ends a request leaves a record, now or as soon as the journal
    /// writes again (ADR 0010).
    pub(super) fn reauthorize_stream(
        &mut self,
        broker_uid: u32,
        session_id: [u8; 16],
        request_hash: [u8; 32],
        live: Liveness,
    ) -> Result<ProxyAuthorization, Refusal> {
        let known = self
            .broker_use(broker_uid, session_id, request_hash)
            .map(|u| (u.path.clone(), u.kind));
        let Some((path, kind)) = known else {
            self.require_normal()?;
            return self.refuse(
                broker_uid,
                AuditAction::ProxyReauth,
                session_id,
                px(ProxyFault::UnknownRequest),
            );
        };
        let before = self.reauth_records;
        let out = self
            .require_normal()
            .and_then(|()| {
                self.proxy_gate(
                    broker_uid,
                    session_id,
                    &live,
                    &path,
                    AuditAction::ProxyReauth,
                    kind,
                )
            })
            .and_then(|mut a| {
                let window = match kind {
                    GateKind::Postgres => self.cfg.db_window_secs,
                    GateKind::Http => STREAM_REAUTH_SECS,
                };
                a.window_end = a.window_end.min(a.now + window);
                // A grant of the same session, descriptor and policy epoch as
                // the last record is unchanged: the window is extended in
                // memory and nothing is journaled. A changed grant, a refusal
                // and an end still leave their record.
                #[cfg(test)]
                let always = self.cfg.defeat_unchanged_reauth_record;
                #[cfg(not(test))]
                let always = false;
                let unchanged = !always
                    && self
                        .proxy_uses
                        .get(&(session_id, request_hash))
                        .is_some_and(|u| u.journaled_epoch == a.epoch);
                if unchanged {
                    // The clock's high-water mark still moves, so a rollback
                    // below an unjournaled recheck is refused as before.
                    self.high_water = self.high_water.max(a.now);
                    return Ok(ProxyAuthorization {
                        session_id,
                        request_hash,
                        authorized_at: a.now,
                        expires_at: a.window_end,
                        policy_epoch: a.epoch,
                    });
                }
                let auth = self.commit_proxy_intent(
                    broker_uid,
                    session_id,
                    PROXY_REAUTH,
                    request_hash,
                    &a,
                )?;
                if let Some(u) = self.proxy_uses.get_mut(&(session_id, request_hash)) {
                    u.journaled_epoch = auth.policy_epoch;
                }
                Ok(auth)
            });
        match &out {
            Ok(auth) => {
                if let Some(u) = self.proxy_uses.get_mut(&(session_id, request_hash)) {
                    u.window_end = auth.expires_at;
                    u.failed = None;
                }
            }
            // A late liveness observation is transient: the database broker's
            // call waited in a queue on a loaded host. Inside the current
            // window the request stays, so the broker's retry is decided on
            // its own. Every other refusal, a stale one past the window, and
            // any refusal of an HTTP stream end the request for good.
            Err(Refusal::StaleLiveness)
                if kind == GateKind::Postgres && self.inside_window(session_id, request_hash) => {}
            Err(why) => {
                self.proxy_uses.remove(&(session_id, request_hash));
                if self.reauth_records == before {
                    self.record_failed_end(broker_uid, session_id, request_hash, why);
                }
            }
        }
        out
    }

    /// The journal check of a reauthorization, before any other check. A
    /// stream it refuses ends here. A database connection inside its window is
    /// kept for the broker's retry and marked, so that its end is recorded.
    /// A request of another kind than `only` is left alone.
    pub(super) fn reauth_journal_gate(
        &mut self,
        broker_uid: u32,
        session_id: [u8; 16],
        request_hash: [u8; 32],
        only: Option<GateKind>,
    ) -> Result<(), Refusal> {
        let Err(why) = self.require_journal() else {
            return Ok(());
        };
        let Some(kind) = self
            .broker_use(broker_uid, session_id, request_hash)
            .map(|u| u.kind)
            .filter(|kind| only.is_none_or(|o| o == *kind))
        else {
            return Err(why);
        };
        if kind == GateKind::Postgres && self.inside_window(session_id, request_hash) {
            if let Some(u) = self.proxy_uses.get_mut(&(session_id, request_hash)) {
                u.failed = Some(why.clone());
            }
        } else {
            self.proxy_uses.remove(&(session_id, request_hash));
            self.record_failed_end(broker_uid, session_id, request_hash, &why);
        }
        Err(why)
    }

    /// The record of a request a failed reauthorization ended: action
    /// `ProxyReauth`, the refusal's outcome and the request hash. One that
    /// cannot be written now is owed, and the runtime fails closed.
    fn record_failed_end(
        &mut self,
        broker_uid: u32,
        session_id: [u8; 16],
        request_hash: [u8; 32],
        why: &Refusal,
    ) {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            broker_uid,
            AuditAction::ProxyReauth,
            session_id,
            epoch,
            refusal_code(why),
        )
        .with_detail(request_hash);
        let time = (self.cfg.clock)().max(self.high_water);
        // The failure is owed or fails the runtime closed: nothing to answer.
        let _ = self.audit_effect(Event::AuditOnly { time }, meta);
    }

    /// The open request `broker_uid` was authorized for.
    fn broker_use(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        request_hash: [u8; 32],
    ) -> Option<&ProxyUse> {
        self.proxy_uses
            .get(&(session_id, request_hash))
            .filter(|u| u.broker_uid == broker_uid)
    }

    /// Whether the request's last authorization window has not ended yet.
    fn inside_window(&self, session_id: [u8; 16], request_hash: [u8; 32]) -> bool {
        let Some(u) = self.proxy_uses.get(&(session_id, request_hash)) else {
            return false;
        };
        (self.cfg.clock)().max(self.high_water) < u.window_end
    }
}

/// What the common gate resolved.
pub(super) struct Gate {
    pub(super) provider: String,
    pub(super) owner: u32,
    pub(super) tier: u8,
    pub(super) now: u64,
    pub(super) expiry: u64,
    pub(super) window_end: u64,
    pub(super) epoch: u64,
}

impl Inner {
    /// The provider identity `broker_uid` is configured for, if it is a broker.
    pub(super) fn configured_broker(&self, broker_uid: u32, kind: GateKind) -> Option<String> {
        if let Some(p) = self.cfg.brokers.get(&broker_uid) {
            return Some(p.clone());
        }
        #[cfg(any(test, feature = "test-defeat-db-broker-uid"))]
        if self.cfg.defeat_db_broker_uid && kind == GateKind::Postgres {
            return self
                .cfg
                .brokers
                .values()
                .find(|p| self.cfg.pg_providers.contains(*p))
                .cloned();
        }
        let _ = kind;
        None
    }

    pub(super) fn sources_ok(&self, now: u64) -> bool {
        let from_cfg = self.cfg.mandatory_sources.iter();
        let from_policy: Box<dyn Iterator<Item = &String>> = match &self.policy {
            Some(p) => Box::new(p.sources.iter().filter_map(|(s, m)| {
                if *m == crate::policy::SourceMode::Mandatory {
                    Some(s)
                } else {
                    None
                }
            })),
            None => Box::new(std::iter::empty()),
        };
        from_cfg.chain(from_policy).all(|s| {
            self.source_health
                .get(s)
                .is_some_and(|t| *t <= now && now - *t <= SOURCE_HEALTH_MAX_AGE_SECS)
        })
    }

    /// Checks shared by first authorization and reauthorization.
    pub(super) fn proxy_gate(
        &mut self,
        broker_uid: u32,
        session_id: [u8; 16],
        live: &Liveness,
        path: &str,
        action: AuditAction,
        kind: GateKind,
    ) -> Result<Gate, Refusal> {
        self.require_normal()?;
        // No new proxy use or database connection while retention is lost.
        if let Err(r) = self.audit_gate() {
            return self.refuse(broker_uid, action, session_id, r);
        }
        // The broker is the caller's kernel peer UID. Only a configured broker
        // UID has a provider identity, so any other peer is refused here,
        // before a session or a secret is looked at.
        let Some(provider) = self.configured_broker(broker_uid, kind) else {
            return Err(Refusal::Unauthorized);
        };
        let is_pg = self.cfg.pg_providers.contains(&provider);
        let spec_ok = match kind {
            GateKind::Http => {
                !is_pg
                    && self
                        .cfg
                        .adapters
                        .get(&provider)
                        .is_some_and(|s| s.validate().is_ok())
            }
            GateKind::Postgres => is_pg && !self.cfg.adapters.contains_key(&provider),
        };
        if !spec_ok {
            return self.refuse(broker_uid, action, session_id, px(ProxyFault::NoAdapter));
        }
        self.vault_ready()?;
        let Some(owner) = self.sessions.get(&session_id).map(|s| s.rec.uid) else {
            return Err(Refusal::UnknownSession);
        };
        #[cfg(test)]
        let weak_session = self.cfg.defeat_proxy_session
            || (kind == GateKind::Postgres && self.cfg.defeat_db_authorization);
        #[cfg(not(test))]
        let weak_session = false;
        let now = if weak_session {
            self.now()?
        } else {
            self.check_session_for(broker_uid, owner, &session_id, action)?
        };
        let s = &self.sessions[&session_id];
        let (status, incarnation, expiry, epoch) = (
            s.status,
            s.rec.incarnation_id,
            s.rec.expiry,
            s.rec.policy_epoch,
        );
        let stale = if weak_session {
            None
        } else if status != Status::Bound {
            Some(Refusal::Replay)
        } else if live.incarnation_id != incarnation {
            Some(Refusal::IncarnationMismatch)
        } else if !fresh(now, live.observed_at) {
            Some(Refusal::StaleLiveness)
        } else {
            None
        };
        if let Some(r) = stale {
            return self.refuse(broker_uid, action, session_id, r);
        }
        if let Err(r) = self.source_gate(now) {
            return self.refuse(broker_uid, action, session_id, r);
        }
        let found = self
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .map(|e| (e.owner_uid, e.tier, e.provider.clone()));
        let Some((e_owner, tier, e_provider)) = found.filter(|f| f.0 == owner) else {
            return self.refuse(
                broker_uid,
                action,
                session_id,
                Refusal::Vault(VaultFault::NoSuchSecret),
            );
        };
        debug_assert_eq!(e_owner, owner);
        // A static secret stored for direct release, and a password whose only
        // release is its hash, are never a broker's root.
        if e_provider == STATIC_RELEASE_PROVIDER || e_provider == super::PASSWORD_HASH_PROVIDER {
            return self.refuse(
                broker_uid,
                action,
                session_id,
                Refusal::Vault(VaultFault::NoSuchSecret),
            );
        }
        if e_provider != provider {
            return self.refuse(broker_uid, action, session_id, Refusal::Unauthorized);
        }
        Ok(Gate {
            provider,
            owner,
            tier,
            now,
            expiry,
            window_end: expiry,
            epoch,
        })
    }

    /// Journals the use-intent with the request hash bound in the signature.
    pub(super) fn commit_proxy_intent(
        &mut self,
        broker_uid: u32,
        session_id: [u8; 16],
        kind: u8,
        hash: [u8; 32],
        a: &Gate,
    ) -> Result<ProxyAuthorization, Refusal> {
        let action = match kind {
            PROXY_USE => AuditAction::ProxyUse,
            DB_CONNECT => AuditAction::DbConnect,
            _ => AuditAction::ProxyReauth,
        };
        let meta =
            Meta::new(broker_uid, action, session_id, a.epoch, OUTCOME_ALLOWED).with_detail(hash);
        let committed = self.commit(
            Event::ProxyIntent {
                time: a.now,
                session_id,
                broker_uid,
                kind,
                request_hash: hash,
            },
            Some(meta),
        );
        #[cfg(test)]
        let committed = if self.cfg.defeat_proxy_audit {
            // The unsafe variant keeps no fail-closed state either.
            self.journal_fault = false;
            Ok(())
        } else {
            committed
        };
        committed?;
        Ok(ProxyAuthorization {
            session_id,
            request_hash: hash,
            authorized_at: a.now,
            expires_at: a.window_end,
            policy_epoch: a.epoch,
        })
    }
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod proxy_tests;
