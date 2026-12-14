//! Per-connection authorization of a Postgres static-key broker (ADR 0008,
//! owner decisions of 6 November 2026).
//!
//! A database password is a `static` credential: the stored value is the
//! upstream credential itself. ADR 0008 gives it one production path, the
//! static-key broker, which is the only process other than core that sees it.
//! [`crate::pg_broker`] is that broker for Postgres. Before it opens any
//! upstream connection it asks core here, once per workload connection.
//!
//! Rules, all fail closed, all checked before the value is opened:
//!
//! * Only a configured broker UID whose provider identity is configured as a
//!   Postgres provider ([`Config::pg_providers`]) may ask. One broker UID
//!   serves one provider identity (ADR 0008 isolation).
//! * The session is bound, live, undenied, unexpired and at the current
//!   policy epoch, and its principal owns the secret. Revoke, lease expiry
//!   and session end therefore stop every new connection here.
//! * The workload's kernel peer UID, which the broker read from the local
//!   socket, is the session's principal. Any other UID is `Unauthorized`.
//! * Typed policy allows action `Authorize`, the `ccsd-proxy` delivery mode,
//!   the exact path, the entry's tier and the upstream `host:port`.
//! * The connection's use-intent is journaled, with the SHA-256 of its
//!   descriptor bound in the signed audit record (`DbConnect`), before the
//!   value is opened. A refusal is audited too.
//!
//! The grant lasts at most [`BACKSTOP_REAUTH_SECS`] (`Config::db_window_secs`).
//! Core pushes the end of a connection it would now refuse to its broker
//! ([`Runtime::db_connections_to_cut`], the daemon's `SubscribeDbRevokes`
//! channel), so a revoke, a lease expiry, a session end or a denial closes an
//! open connection within about a second. The broker also reauthorizes an
//! open connection with [`Runtime::reauthorize_db_connection`] every half
//! window and closes it at the first refusal: the backstop for a push that did
//! not arrive. It ends the connection with [`Runtime::end_db_connection`].
//!
//! A reauthorization goes ahead of new connections' authorizations
//! (`KeepAliveGate` in the runtime): it must be decided within the 5-second
//! liveness bound. Each of these calls writes its journal record under the
//! state lock and waits for its fsync after it lets the lock go, shared with
//! every call waiting at once (group commit). It answers only once its record
//! is durable.
//!
//! The broker UID is always the caller's kernel peer UID. In the
//! `ccsd-pg-broker` process the daemon passes the connection's `SO_PEERCRED`
//! UID (wire types 61 to 64, `crate::daemon`), never a field of the frame.

use sha2::{Digest, Sha256};

use super::proxy_ops::{GateKind, ProxyUse};
use super::*;
use crate::journal::DB_CONNECT;
use crate::policy::DeliveryMode;

/// How long a database grant lasts, and so the most an open connection
/// outlives a revoke when core's push does not reach its broker (ADR 0013
/// step 5). The broker reauthorizes every half of it as a backstop.
pub const BACKSTOP_REAUTH_SECS: u64 = 30;
/// How often core looks for open database connections it would now refuse,
/// to push them to their broker. The push delivery target is under 1 second.
pub const REVOKE_PUSH_SWEEP_MS: u64 = 200;

/// Domain separator of the connection descriptor hash.
pub const DB_CONNECT_DOMAIN: &[u8] = b"ccsd-pg-connect-v1\0";

/// What a Postgres broker asks core to authorize for one workload connection.
#[derive(Debug, Clone)]
pub struct DbConnect<'a> {
    /// The vault path of the role password.
    pub path: &'a str,
    /// The upstream `host:port`. Policy must name it.
    pub destination: &'a str,
    pub database: &'a str,
    /// The Postgres role the password belongs to.
    pub role: &'a str,
    pub scopes: BTreeSet<String>,
    /// The kernel UID of the workload's end of the local socket.
    pub client_uid: u32,
    /// Fresh per connection, so two connections never share a hash.
    pub connection_id: [u8; 16],
}

/// A granted connection: the authorization, durable before it was returned,
/// and the password for this one upstream handshake.
#[derive(Debug)]
pub struct DbGrant {
    pub auth: ProxyAuthorization,
    pub secret: BrokerSecret,
}

fn field(h: &mut Sha256, b: &[u8]) {
    h.update((b.len() as u64).to_be_bytes());
    h.update(b);
}

/// The SHA-256 of a connection descriptor. It never covers the password.
pub fn db_connect_hash(c: &DbConnect<'_>) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(DB_CONNECT_DOMAIN);
    field(&mut h, c.path.as_bytes());
    field(&mut h, c.destination.as_bytes());
    field(&mut h, c.database.as_bytes());
    field(&mut h, c.role.as_bytes());
    for s in &c.scopes {
        field(&mut h, s.as_bytes());
    }
    h.update(c.client_uid.to_be_bytes());
    h.update(c.connection_id);
    h.finalize().into()
}

impl Runtime {
    /// Authorizes one workload connection and releases the role password for
    /// its upstream handshake. See the module rules.
    pub fn authorize_db_connection(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        c: DbConnect<'_>,
        live: Liveness,
    ) -> Result<DbGrant, Refusal> {
        // A new connection yields to the reauthorizations of open ones.
        let g = self.guard_after_keep_alive()?;
        // Its record is fsynced after the lock is let go.
        self.deferred(g, |g| {
            let hash = db_connect_hash(&c);
            let action = AuditAction::DbConnect;
            let mut a = g.proxy_gate(
                broker_uid,
                session_id,
                &live,
                c.path,
                action,
                GateKind::Postgres,
            )?;
            #[cfg(test)]
            let defeat = g.cfg.defeat_db_authorization;
            #[cfg(not(test))]
            let defeat = false;
            if !defeat && c.client_uid != a.owner {
                // Audited under the refused workload's kernel UID, on the
                // owner's session: ADR 0013 step 3. Decided from canon,
                // 14 December 2026, feature melt-fastenv-separate-accounts.
                return g.refuse(c.client_uid, action, session_id, Refusal::Unauthorized);
            }
            let request = policy::Request {
                action: policy::Action::Authorize,
                uid: a.owner,
                path: c.path.to_string(),
                tier: a.tier,
                assurance: 0,
                local_lifetime_secs: a.expiry.saturating_sub(a.now).max(1),
                upstream_lifetime_secs: None,
                scopes: c.scopes.clone(),
                destination: Some(c.destination.to_string()),
                delivery_mode: DeliveryMode::CcsdProxy,
            };
            let verdict = g.policy.as_ref().map(|p| p.evaluate(&request));
            if !defeat {
                match verdict {
                    None => return g.refuse(broker_uid, action, session_id, Refusal::NoPolicy),
                    Some(Err(d)) => {
                        return g.refuse(broker_uid, action, session_id, Refusal::Policy(d))
                    }
                    Some(Ok(_)) => {}
                }
            }
            if g.proxy_uses.contains_key(&(session_id, hash)) {
                return g.refuse(broker_uid, action, session_id, Refusal::Replay);
            }
            if g.proxy_uses.len() >= MAX_PROXY_USES {
                return g.refuse(
                    broker_uid,
                    action,
                    session_id,
                    Refusal::Proxy(ProxyFault::TooManyOpen),
                );
            }
            a.window_end = a.window_end.min(a.now + g.cfg.db_window_secs);
            // Use-intent first. If it cannot be made durable, nothing is opened.
            let auth = g.commit_proxy_intent(broker_uid, session_id, DB_CONNECT, hash, &a)?;
            let opened = {
                let seal = g.seal.as_ref().expect("checked by the gate");
                let v = g.vault.as_ref().expect("checked by the gate");
                let entry = v.latest_active(c.path).expect("found by the gate");
                (entry.version, v.open_entry(seal, entry))
            };
            match opened {
                (version, Ok(value)) => {
                    g.proxy_uses.insert(
                        (session_id, hash),
                        ProxyUse {
                            broker_uid,
                            path: c.path.to_string(),
                            kind: GateKind::Postgres,
                            window_end: auth.expires_at,
                            failed: None,
                            journaled_epoch: auth.policy_epoch,
                        },
                    );
                    Ok(DbGrant {
                        auth,
                        secret: BrokerSecret::new(
                            session_id,
                            c.path.to_string(),
                            version,
                            a.expiry,
                            value,
                        ),
                    })
                }
                (_, Err(f)) => Err(g.poison_vault(broker_uid, &f)),
            }
        })
    }
}

/// Where one reauthorization's time went inside core, from the call's start
/// on its worker thread: waiting for the state lock (the keep-alive turn
/// included), the checks under the lock, and the group-commit fsync wait after
/// it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReauthPhases {
    pub lock_wait: std::time::Duration,
    pub checks: std::time::Duration,
    pub sync: std::time::Duration,
}

impl Runtime {
    /// Reauthorizes an open database connection. Only a connection this
    /// broker UID opened with [`Runtime::authorize_db_connection`] qualifies:
    /// an HTTP request hash gets `Proxy(UnknownRequest)`.
    pub fn reauthorize_db_connection(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        connection_hash: [u8; 32],
        live: Liveness,
    ) -> Result<ProxyAuthorization, Refusal> {
        self.reauthorize_db_connection_timed(broker_uid, session_id, connection_hash, live)
            .0
    }

    /// [`Runtime::reauthorize_db_connection`] with where its time went, for
    /// the daemon to log when a call is slow (feature
    /// `ccsd-broker-reset-root-cause-core-timing`).
    pub fn reauthorize_db_connection_timed(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        connection_hash: [u8; 32],
        live: Liveness,
    ) -> (Result<ProxyAuthorization, Refusal>, ReauthPhases) {
        let started = std::time::Instant::now();
        // Goes ahead of new connections, so a queue of them on a slow disk
        // cannot age the broker's liveness past its bound. Its record is
        // fsynced after the lock is let go.
        let g = match self.lock_for_keep_alive() {
            Ok(g) => g,
            Err(e) => {
                return (
                    Err(e),
                    ReauthPhases {
                        lock_wait: started.elapsed(),
                        ..ReauthPhases::default()
                    },
                )
            }
        };
        let lock_wait = started.elapsed();
        let mut g = g;
        let only = Some(GateKind::Postgres);
        if let Err(r) = g.reauth_journal_gate(broker_uid, session_id, connection_hash, only) {
            let phases = ReauthPhases {
                lock_wait,
                ..ReauthPhases::default()
            };
            return (Err(r), phases);
        }
        #[cfg(test)]
        let defeat_stamps = g.cfg.defeat_phase_stamps;
        let (out, checks, sync) = self.deferred_phased(g, |g| {
            let is_db = g
                .proxy_uses
                .get(&(session_id, connection_hash))
                .is_some_and(|u| u.kind == GateKind::Postgres && u.broker_uid == broker_uid);
            if !is_db {
                return g.refuse(
                    broker_uid,
                    AuditAction::ProxyReauth,
                    session_id,
                    Refusal::Proxy(ProxyFault::UnknownRequest),
                );
            }
            g.reauthorize_stream(broker_uid, session_id, connection_hash, live)
        });
        let phases = ReauthPhases {
            lock_wait,
            checks,
            sync,
        };
        #[cfg(test)]
        if defeat_stamps {
            return (out, ReauthPhases::default());
        }
        (out, phases)
    }

    /// Ends a database connection this broker UID opened. Anything else is
    /// left alone.
    pub fn end_db_connection(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        connection_hash: [u8; 32],
    ) {
        // Nothing is journaled, so it waits for no fsync.
        let is_db = match self.lock_state() {
            Ok(g) => g
                .proxy_uses
                .get(&(session_id, connection_hash))
                .is_some_and(|u| u.kind == GateKind::Postgres),
            Err(_) => false,
        };
        if is_db {
            self.end_proxy_request(broker_uid, session_id, connection_hash);
        }
    }
}

/// The most push channels one broker UID may hold for one session at once.
/// A broker that resubscribes while core has not yet seen its old channel
/// close needs a second, so the cap is small and not one.
pub const MAX_PUSH_CHANNELS: usize = 4;
/// The most push channels one broker UID holds across all sessions.
pub const MAX_PUSH_CHANNELS_PER_UID: usize = 16;

/// One push channel's place in core's count, released on drop.
pub struct DbPushChannel {
    rt: Arc<Runtime>,
    key: (u32, [u8; 16]),
}

impl Drop for DbPushChannel {
    fn drop(&mut self) {
        let mut n = self
            .rt
            .db_push_channels
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(c) = n.get_mut(&self.key) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                n.remove(&self.key);
            }
        }
    }
}

impl Runtime {
    /// Whether `broker_uid` may subscribe to the pushed end of its database
    /// connections of `session_id`: a configured broker UID of a Postgres
    /// provider, and nobody else (ADR 0013 step 5). At most
    /// [`MAX_PUSH_CHANNELS`] are open for one UID and session. The channel
    /// counts until the returned value drops.
    pub fn db_revoke_subscribe(
        self: &Arc<Self>,
        broker_uid: u32,
        session_id: [u8; 16],
    ) -> Result<DbPushChannel, Refusal> {
        {
            let g = self.lock_state()?;
            g.pg_broker_provider(broker_uid)?;
            // A session core does not know has no connection to push.
            if !g.sessions.contains_key(&session_id) {
                return Err(Refusal::UnknownSession);
            }
        }
        let key = (broker_uid, session_id);
        let mut n = self
            .db_push_channels
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let of_uid: usize = n
            .iter()
            .filter(|((uid, _), _)| *uid == broker_uid)
            .map(|(_, c)| *c)
            .sum();
        if of_uid >= MAX_PUSH_CHANNELS_PER_UID {
            return Err(Refusal::Unavailable);
        }
        let held = n.entry(key).or_insert(0);
        if *held >= MAX_PUSH_CHANNELS {
            return Err(Refusal::Unavailable);
        }
        *held += 1;
        Ok(DbPushChannel {
            rt: Arc::clone(self),
            key,
        })
    }

    /// The open database connections of `broker_uid` and `session_id` that
    /// core would refuse now, with the refusal code each would get. Writes no
    /// record and changes no grant. Each connection returned is marked as
    /// failed in memory, so the broker's `EndDbConnection` leaves the refusal
    /// record that a failed reauthorization would have (ADR 0010). The broker
    /// closes the connection, and one whose push was lost is cut by its own
    /// reauthorization (the backstop).
    pub fn db_connections_to_cut(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
    ) -> Result<Vec<([u8; 32], u16)>, Refusal> {
        let mut g = self.lock_state()?;
        g.pg_broker_provider(broker_uid)?;
        let mut cut = Vec::new();
        for ((sid, hash), u) in &g.proxy_uses {
            if *sid != session_id || u.broker_uid != broker_uid || u.kind != GateKind::Postgres {
                continue;
            }
            if let Some(r) = g.db_use_refusal(session_id, u) {
                cut.push((*hash, r));
            }
        }
        cut.sort_unstable_by_key(|(h, _)| *h);
        let mut out = Vec::with_capacity(cut.len());
        for (hash, why) in cut {
            out.push((hash, why.code()));
            if let Some(u) = g.proxy_uses.get_mut(&(session_id, hash)) {
                u.failed.get_or_insert(why);
            }
        }
        Ok(out)
    }
}

impl Inner {
    /// The provider of a configured broker UID that serves Postgres.
    fn pg_broker_provider(&self, broker_uid: u32) -> Result<String, Refusal> {
        match self.configured_broker(broker_uid, GateKind::Postgres) {
            Some(p) if self.cfg.pg_providers.contains(&p) => Ok(p),
            _ => Err(Refusal::Unauthorized),
        }
    }

    /// The refusal a reauthorization of this open connection would get now,
    /// from state alone: the session, denial, expiry, epoch, source freeze
    /// and secret checks of [`Inner::proxy_gate`], with no journal record and
    /// no change. `None` while the connection stays authorized. Left to the
    /// backstop poll: the broker's liveness (its own observation), a
    /// source's health pause (it lifts by itself, so one pause between two
    /// polls would cut what the poll never saw), and the audit receipt
    /// deadline (its gate counts time and changes state).
    fn db_use_refusal(&self, session_id: [u8; 16], u: &ProxyUse) -> Option<Refusal> {
        if let Err(r) = self.require_normal() {
            return Some(r);
        }
        if let Err(r) = self.vault_ready() {
            return Some(r);
        }
        let Some(s) = self.sessions.get(&session_id) else {
            return Some(Refusal::UnknownSession);
        };
        let owner = s.rec.uid;
        let now = (self.cfg.clock)().max(self.high_water);
        if self.denies_session(owner, &session_id)
            || matches!(
                s.status,
                Status::Closed(CloseReason::Denied | CloseReason::Invalidated)
            )
        {
            return Some(Refusal::Denied);
        }
        if matches!(s.status, Status::Closed(_)) || now >= s.rec.expiry {
            return Some(Refusal::Expired);
        }
        if self.policy.as_ref().map(|p| p.policy_epoch) != Some(s.rec.policy_epoch) {
            return Some(Refusal::StaleEpoch);
        }
        if s.status != Status::Bound {
            return Some(Refusal::Replay);
        }
        if let Err(Refusal::SourceFrozen) = self.source_gate(now) {
            return Some(Refusal::SourceFrozen);
        }
        let provider = self.configured_broker(u.broker_uid, GateKind::Postgres)?;
        let held = self
            .vault
            .as_ref()
            .and_then(|v| v.latest_active(&u.path))
            .filter(|e| e.owner_uid == owner);
        match held {
            None => Some(Refusal::Vault(VaultFault::NoSuchSecret)),
            Some(e)
                if e.provider == STATIC_RELEASE_PROVIDER
                    || e.provider == PASSWORD_HASH_PROVIDER =>
            {
                Some(Refusal::Vault(VaultFault::NoSuchSecret))
            }
            Some(e) if e.provider != provider => Some(Refusal::Unauthorized),
            Some(_) => None,
        }
    }
}
