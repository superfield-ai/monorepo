//! The typed Postgres issuance adapter (ADR 0015, feature
//! `ccsd-m6-db-adapters`).
//!
//! It implements [`ProviderAdapter::mint`], `revoke` and `inspect` for a
//! short-lived Postgres login role that the consuming process receives. The
//! process holds the credential, so every issuance is the weak path of
//! ADR 0008 ([`DbIssued::weak_path`], audit outcome
//! [`OUTCOME_ALLOWED_WEAK_PATH`]).
//!
//! Revocation is two controls and this file never merges them:
//!
//! * [`PgIssueAdapter::deny_new_auth`] (also the trait's `revoke`) removes
//!   `LOGIN` and the password. It claims only that new authentication is
//!   denied.
//! * [`PgIssueAdapter::terminate_sessions`] signals each open backend of the
//!   role and answers [`Terminated`](TerminateOutcome::Terminated) only when
//!   a recount of the server's own `pg_stat_activity` is zero.
//!
//! The admin password comes from an [`AdminSource`] (core's vault in the
//! broker process, ADR 0014 section 2) and lives only as zeroizing bytes
//! inside one SCRAM handshake. A new password reaches Postgres only as a
//! SCRAM-SHA-256 verifier. No password is printed.
//!
//! Not proven by anything in this file: another engine, another Postgres
//! version, a second host UID, any real application.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::audit::OUTCOME_ALLOWED_WEAK_PATH;
use crate::pg_broker::{Authority, UpstreamTls, WireCore};
use crate::pg_rotation::{hex, ident, lit, valid_role_name, ConnErr, Pg, QueryErr};
use crate::provider::{
    handle_digest, InspectOutcome, MintIntent, ProviderAdapter, ProviderCapabilities,
    ProviderError, ProviderGrant, RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::runtime::{db_connect_hash, DbConnect};

/// Every issued role starts with this. The adapter acts only on such roles.
pub const ISSUED_PREFIX: &str = "ccsdi_";
const HANDLE_PREFIX: &str = "pg-issued:";

/// The admin login of one call and how to release it.
pub struct AdminLease {
    pub role: String,
    pub password: Zeroizing<Vec<u8>>,
    /// Handed back to [`AdminSource::release`].
    pub token: [u8; 32],
}

/// Where the admin password comes from.
pub trait AdminSource: Send + Sync {
    fn acquire(&self) -> Option<AdminLease>;
    fn release(&self, token: [u8; 32]);
}

/// The admin credential from core's vault by an ADR 0013 authorization.
pub struct CoreAdmin {
    pub core: WireCore,
    pub path: String,
    pub role: String,
    pub destination: SocketAddr,
    pub database: String,
    pub owner_uid: u32,
    pub scopes: BTreeSet<String>,
}

impl AdminSource for CoreAdmin {
    fn acquire(&self) -> Option<AdminLease> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).ok()?;
        let destination = self.destination.to_string();
        let c = DbConnect {
            path: &self.path,
            destination: &destination,
            database: &self.database,
            role: &self.role,
            scopes: self.scopes.clone(),
            client_uid: self.owner_uid,
            connection_id: id,
        };
        let token = db_connect_hash(&c);
        let grant = self.core.connect(c).ok()?;
        Some(AdminLease {
            role: self.role.clone(),
            password: Zeroizing::new(grant.secret.expose().to_vec()),
            token,
        })
    }

    fn release(&self, token: [u8; 32]) {
        self.core.end(token);
    }
}

/// Test-only: break one property to show the matching test catches it.
#[cfg(feature = "test-defeat-pg-issue")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// `terminate_sessions` signals nobody. It still recounts, so it must
    /// answer `Residual`.
    SkipTerminate,
    /// `terminate_sessions` signals nobody and then claims `Terminated`
    /// without the recount.
    SkipTerminateAndClaim,
    /// `open` does not sweep a leftover temporary membership.
    SkipSweep,
}

/// What the adapter is configured with. Nothing here is a secret.
#[derive(Clone)]
pub struct IssueConfig {
    pub upstream: SocketAddr,
    pub upstream_tls: Option<UpstreamTls>,
    pub database: String,
    /// `scope -> NOLOGIN group role` that holds that scope's privileges.
    pub scope_groups: BTreeMap<String, String>,
    pub min_lifetime_secs: u64,
    pub max_lifetime_secs: u64,
    /// `CONNECTION LIMIT` of an issued role.
    pub connection_limit: u32,
    /// Bounds one admin call.
    pub timeout: Duration,
    /// How long `terminate_sessions` waits for the recount to reach zero.
    pub terminate_wait: Duration,
    #[cfg(feature = "test-defeat-pg-issue")]
    pub defeat: Defeat,
}

impl IssueConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.scope_groups.is_empty() {
            return Err("no scope is mapped to a group role".into());
        }
        for (scope, group) in &self.scope_groups {
            if scope.is_empty() || !valid_role_name(group) {
                return Err("a scope map entry is not a plain scope and role name".into());
            }
        }
        if self.min_lifetime_secs == 0 || self.min_lifetime_secs > self.max_lifetime_secs {
            return Err("the lifetime bounds are not a positive range".into());
        }
        if self.connection_limit == 0 {
            return Err("the connection limit must be positive".into());
        }
        if self.upstream_tls.is_none() && !self.upstream.ip().is_loopback() {
            return Err("a non-loopback upstream needs TLS".into());
        }
        Ok(())
    }
}

/// One issuance: the grant core validates, and the delivery marker.
pub struct DbIssued {
    pub grant: ProviderGrant,
    /// The consuming process receives the credential: always true.
    pub weak_path: bool,
}

impl DbIssued {
    /// The audit outcome core records for this delivery.
    pub fn audit_outcome(&self) -> u16 {
        if self.weak_path {
            OUTCOME_ALLOWED_WEAK_PATH
        } else {
            crate::audit::OUTCOME_ALLOWED
        }
    }
}

/// What [`PgIssueAdapter::terminate_sessions`] may claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// `signalled` backends were signalled and the server's own recount of
    /// them is zero. The only answer that claims termination.
    Terminated { signalled: u64 },
    /// The server showed no session of the role. Nothing was terminated.
    NoSessions,
    /// `open` sessions still show on the server. No claim.
    Residual { open: u64 },
    /// The role can still log in: denial must come first. Nothing was done.
    NotDenied,
    /// The server refused a control. Sessions may be open.
    Failed,
    /// The server was not reached. Sessions may be open.
    Unreachable,
}

/// What one admin connection found and removed on opening: temporary
/// memberships of issued roles that an earlier connection granted to the admin
/// and lost before it could revoke them (ADR 0014 section 6, ADR 0015).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipSweep {
    /// The issued roles whose leftover membership was revoked, in name order.
    pub roles: Vec<String>,
}

/// Receives each non-empty [`MembershipSweep`], to write it to the audit trail.
pub type SweepAudit = Arc<dyn Fn(&MembershipSweep) + Send + Sync>;

/// The adapter. One per broker process.
pub struct PgIssueAdapter<A: AdminSource> {
    cfg: IssueConfig,
    admin: A,
    rt: tokio::runtime::Runtime,
    sweep_audit: Option<SweepAudit>,
}

struct Open<'a, A: AdminSource> {
    pg: Pg,
    token: [u8; 32],
    owner: &'a PgIssueAdapter<A>,
}

impl<A: AdminSource> PgIssueAdapter<A> {
    pub fn new(cfg: IssueConfig, admin: A) -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            cfg,
            admin,
            rt,
            sweep_audit: None,
        })
    }

    /// Sends every non-empty membership sweep to `sink`, the caller's audit
    /// trail. The adapter also prints one `ccsd-pg-broker: audit:` line.
    pub fn with_sweep_audit(mut self, sink: SweepAudit) -> Self {
        self.sweep_audit = Some(sink);
        self
    }

    /// Revokes the admin's own leftover temporary membership of every issued
    /// role. The grant of `terminate_role_sessions` is temporary, but a lost
    /// connection or a dead broker leaves it granted, and a role with that
    /// membership holds more rights than intended. Every admin connection
    /// starts here, so the next one after the loss removes it. Only a row
    /// that the admin granted to itself, with `INHERIT` and without `SET`, is
    /// touched: the admin's own `ADMIN OPTION` rows of roles it created stay.
    async fn sweep(&self, pg: &mut Pg) -> Result<(), QueryErr> {
        #[cfg(feature = "test-defeat-pg-issue")]
        if self.cfg.defeat == Defeat::SkipSweep {
            return Ok(());
        }
        let rows = pg
            .query(&format!(
                "SELECT r.rolname FROM pg_catalog.pg_auth_members m \
                 JOIN pg_catalog.pg_roles r ON r.oid = m.roleid \
                 JOIN pg_catalog.pg_roles u ON u.oid = m.member \
                 WHERE u.rolname = CURRENT_USER AND m.grantor = m.member \
                 AND m.inherit_option AND NOT m.set_option \
                 AND r.rolname LIKE '{}%' ORDER BY 1",
                ISSUED_PREFIX.replace('_', "\\_")
            ))
            .await?;
        let mut done = Vec::new();
        for role in rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
        {
            revoke_membership(pg, &role).await?;
            done.push(role);
        }
        if !done.is_empty() {
            let found = MembershipSweep { roles: done };
            eprintln!(
                "ccsd-pg-broker: audit: revoked leftover temporary membership of {} issued role(s): {}",
                found.roles.len(),
                found.roles.join(",")
            );
            if let Some(sink) = &self.sweep_audit {
                sink(&found);
            }
        }
        Ok(())
    }

    fn deadline(&self) -> Instant {
        Instant::now() + self.cfg.timeout
    }

    fn open(&self) -> Result<Open<'_, A>, ConnErr> {
        let lease = self.admin.acquire().ok_or(ConnErr::Unreachable)?;
        let r = self.rt.block_on(Pg::login_to(
            self.cfg.upstream,
            self.cfg.upstream_tls.as_ref(),
            &self.cfg.database,
            &lease.role,
            &lease.password,
            self.deadline(),
        ));
        drop(lease.password);
        let r = match r {
            Ok(mut pg) => match self.rt.block_on(self.sweep(&mut pg)) {
                Ok(()) => Ok(pg),
                Err(QueryErr::Lost) => Err(ConnErr::Lost),
                // A refused sweep: the admin could not have granted it.
                Err(QueryErr::Sql(_)) => Ok(pg),
            },
            Err(e) => Err(e),
        };
        match r {
            Ok(pg) => Ok(Open {
                pg,
                token: lease.token,
                owner: self,
            }),
            Err(e) => {
                self.admin.release(lease.token);
                Err(e)
            }
        }
    }

    /// Issues one role. Typed: no peer SQL reaches Postgres.
    pub fn issue(&self, i: &MintIntent) -> Result<DbIssued, ProviderError> {
        let lifetime = i.requested_upstream_secs;
        if i.scopes.is_empty()
            || lifetime < self.cfg.min_lifetime_secs
            || lifetime > self.cfg.max_lifetime_secs
        {
            return Err(ProviderError::NotIssued);
        }
        let mut groups = BTreeSet::new();
        for s in &i.scopes {
            groups.insert(
                self.cfg
                    .scope_groups
                    .get(s)
                    .ok_or(ProviderError::NotIssued)?
                    .clone(),
            );
        }
        let role = format!("{ISSUED_PREFIX}{}", hex(&i.operation_id));
        let expires = i.issued_at.saturating_add(lifetime);
        let mut raw = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *raw).map_err(|_| ProviderError::NotIssued)?;
        let password = Zeroizing::new(hex(&*raw).into_bytes());
        let verifier = Zeroizing::new(postgres_protocol::password::scram_sha_256(&password));
        let sql =
            Zeroizing::new(format!(
            "CREATE ROLE {r} LOGIN PASSWORD {v} VALID UNTIL {u} CONNECTION LIMIT {n} IN ROLE {g}; \
             COMMENT ON ROLE {r} IS {t};",
            r = ident(&role),
            v = lit(&verifier),
            u = lit(&iso_utc(expires)),
            n = self.cfg.connection_limit,
            g = groups.iter().map(|g| ident(g)).collect::<Vec<_>>().join(", "),
            t = lit(&format!("ccsd issued {} exp {expires}", hex(&i.operation_id))),
        ));
        let mut o = self.open().map_err(|e| match e {
            ConnErr::Lost => ProviderError::Ambiguous,
            _ => ProviderError::NotIssued,
        })?;
        let r = self.rt.block_on(async {
            o.pg.query(&sql).await?;
            read_back(&mut o.pg, &role).await
        });
        let verified = match &r {
            Ok(Some(b)) => b.can_login && b.groups == groups && b.valid_until == Some(expires),
            _ => false,
        };
        if r.is_ok() && !verified {
            // The server's state is not what was asked: take the role away.
            let _ = self
                .rt
                .block_on(o.pg.query(&format!("DROP ROLE IF EXISTS {}", ident(&role))));
        }
        o.close();
        match r {
            Ok(_) if !verified => Err(ProviderError::NotIssued),
            Ok(_) => {
                let mut secret = Zeroizing::new(Vec::with_capacity(role.len() + 1 + 64));
                secret.extend_from_slice(role.as_bytes());
                secret.push(b':');
                secret.extend_from_slice(&password);
                Ok(DbIssued {
                    grant: ProviderGrant {
                        secret,
                        handle: Zeroizing::new(format!("{HANDLE_PREFIX}{role}").into_bytes()),
                        granted_scopes: i.scopes.clone(),
                        provider_expires_at: expires,
                        scope_assurance: ScopeAssurance::Verified,
                    },
                    weak_path: true,
                })
            }
            Err(QueryErr::Sql(_)) => Err(ProviderError::NotIssued),
            Err(QueryErr::Lost) => Err(ProviderError::Ambiguous),
        }
    }

    /// Denies NEW authentication as the issued role. Claims nothing about an
    /// open session: `Confirmed` means `rolcanlogin` reads false.
    pub fn deny_new_auth(&self, handle: &[u8]) -> RevokeOutcome {
        let Some(role) = role_of(handle) else {
            return RevokeOutcome::Failed;
        };
        let Ok(mut o) = self.open() else {
            return RevokeOutcome::Pending;
        };
        let r = self.rt.block_on(async {
            match o
                .pg
                .query(&format!(
                    "ALTER ROLE {} NOLOGIN PASSWORD NULL",
                    ident(&role)
                ))
                .await
            {
                // The role is gone: nothing can log in as it.
                Err(QueryErr::Sql(c)) if c == "42704" => return Ok(true),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            Ok(role_state(&mut o.pg, &role)
                .await?
                .is_none_or(|s| !s.can_login))
        });
        o.close();
        match r {
            Ok(true) => RevokeOutcome::Confirmed,
            Ok(false) | Err(QueryErr::Sql(_)) => RevokeOutcome::Failed,
            Err(QueryErr::Lost) => RevokeOutcome::Pending,
        }
    }

    /// Terminates the open sessions of a role whose new authentication is
    /// already denied. The claim is a recount on the server.
    pub fn terminate_sessions(&self, handle: &[u8]) -> TerminateOutcome {
        let Some(role) = role_of(handle) else {
            return TerminateOutcome::Failed;
        };
        let Ok(mut o) = self.open() else {
            return TerminateOutcome::Unreachable;
        };
        let out = self.rt.block_on(self.terminate_in(&mut o.pg, &role));
        o.close();
        match out {
            Ok(t) => t,
            Err(QueryErr::Sql(_)) => TerminateOutcome::Failed,
            Err(QueryErr::Lost) => TerminateOutcome::Unreachable,
        }
    }

    async fn terminate_in(&self, pg: &mut Pg, role: &str) -> Result<TerminateOutcome, QueryErr> {
        #[cfg(feature = "test-defeat-pg-issue")]
        let (skip, claim) = (
            self.cfg.defeat != Defeat::None,
            self.cfg.defeat == Defeat::SkipTerminateAndClaim,
        );
        #[cfg(not(feature = "test-defeat-pg-issue"))]
        let (skip, claim) = (false, false);
        let how = Terminate {
            wait: self.cfg.terminate_wait,
            skip_signal: skip,
            claim_without_recount: claim,
        };
        terminate_role_sessions(pg, role, how).await
    }
}

/// How [`terminate_role_sessions`] runs. The two flags are the defeat runs and
/// are false in every default build.
#[derive(Clone, Copy)]
pub(crate) struct Terminate {
    /// How long to wait for the recount to reach zero.
    pub(crate) wait: Duration,
    pub(crate) skip_signal: bool,
    pub(crate) claim_without_recount: bool,
}

/// Terminates the open sessions of `role`, whose new authentication is already
/// denied, over the admin connection `pg` (ADR 0015 section 3). The rotation
/// retire (ADR 0014 section 6) uses it too. `Terminated` and `NoSessions` are
/// both reads of a zero count on the server. An error means no claim, and the
/// temporary membership may still be granted if the connection was lost: the
/// caller revokes it on another connection.
pub(crate) async fn terminate_role_sessions(
    pg: &mut Pg,
    role: &str,
    how: Terminate,
) -> Result<TerminateOutcome, QueryErr> {
    match role_state(pg, role).await? {
        None => return Ok(TerminateOutcome::NoSessions),
        Some(s) if s.can_login => return Ok(TerminateOutcome::NotDenied),
        Some(_) => {}
    }
    // The server lets a role signal only backends whose privileges it
    // holds. The membership is temporary and always revoked.
    let grant = pg
        .query(&format!(
            "GRANT {} TO CURRENT_USER WITH INHERIT TRUE, SET FALSE",
            ident(role)
        ))
        .await;
    let out = match grant {
        Ok(_) => signal_and_recount(pg, role, how).await,
        Err(e) => Err(e),
    };
    let revoked = revoke_membership(pg, role).await;
    match (out, revoked) {
        (Ok(t), Ok(())) => Ok(t),
        // A membership that could not be removed is a fault, not a claim.
        (Ok(_), Err(e)) => Err(e),
        (Err(e), _) => Err(e),
    }
}

/// Removes the temporary membership of `role` that the connected admin granted
/// to itself. Postgres answers success with a warning when there is none, so
/// it is safe to repeat.
pub(crate) async fn revoke_membership(pg: &mut Pg, role: &str) -> Result<(), QueryErr> {
    pg.query(&format!("REVOKE {} FROM CURRENT_USER", ident(role)))
        .await
        .map(|_| ())
}

async fn signal_and_recount(
    pg: &mut Pg,
    role: &str,
    how: Terminate,
) -> Result<TerminateOutcome, QueryErr> {
    // Every backend of the role, with no filter on `backend_type`: Postgres
    // hides that column from a viewer without the role's privileges, and a
    // filter on it would then count zero.
    let sessions = format!(
        "FROM pg_stat_activity WHERE pid <> pg_backend_pid() \
         AND usesysid = (SELECT oid FROM pg_roles WHERE rolname = {})",
        lit(role)
    );
    if count(pg, &format!("SELECT count(*) {sessions}")).await? == 0 {
        return Ok(TerminateOutcome::NoSessions);
    }
    let signalled = if how.skip_signal {
        0
    } else {
        count(
            pg,
            &format!("SELECT count(pg_terminate_backend(pid)) {sessions}"),
        )
        .await?
    };
    if how.claim_without_recount {
        return Ok(TerminateOutcome::Terminated { signalled: 1 });
    }
    let until = Instant::now() + how.wait;
    loop {
        let open = count(pg, &format!("SELECT count(*) {sessions}")).await?;
        if open == 0 {
            return Ok(TerminateOutcome::Terminated { signalled });
        }
        if Instant::now() >= until {
            return Ok(TerminateOutcome::Residual { open });
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl<A: AdminSource> Open<'_, A> {
    fn close(self) {
        drop(self.pg);
        self.owner.admin.release(self.token);
    }
}

impl<A: AdminSource> ProviderAdapter for PgIssueAdapter<A> {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(ProviderCapabilities {
            scopes: self.cfg.scope_groups.keys().cloned().collect(),
            min_lifetime_secs: self.cfg.min_lifetime_secs,
            max_lifetime_secs: self.cfg.max_lifetime_secs,
            revocation: RevocationMode::Supported,
        })
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        self.issue(intent).map(|d| d.grant)
    }

    /// Denial of new authentication only. See the module comment.
    fn revoke(&self, handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        self.deny_new_auth(handle)
    }

    fn inspect(&self, operation_id: &[u8; 16]) -> InspectOutcome {
        let role = format!("{ISSUED_PREFIX}{}", hex(operation_id));
        let Ok(mut o) = self.open() else {
            return InspectOutcome::Unknown;
        };
        let r = self.rt.block_on(role_state(&mut o.pg, &role));
        o.close();
        match r {
            Ok(Some(s)) => InspectOutcome::Issued {
                handle: Zeroizing::new(format!("{HANDLE_PREFIX}{role}").into_bytes()),
                provider_expires_at: s.valid_until.unwrap_or(0),
            },
            Ok(None) => InspectOutcome::NotIssued,
            Err(_) => InspectOutcome::Unknown,
        }
    }
}

impl<A: AdminSource> PgIssueAdapter<A> {
    /// The digest core records for an issued handle.
    pub fn handle_digest_of(role: &str) -> [u8; 32] {
        handle_digest(format!("{HANDLE_PREFIX}{role}").as_bytes())
    }
}

/// The issued role a handle names, or none. A handle that does not name an
/// issued role is refused, so the adapter never touches another role.
fn role_of(handle: &[u8]) -> Option<String> {
    let role = std::str::from_utf8(handle)
        .ok()?
        .strip_prefix(HANDLE_PREFIX)?;
    (valid_role_name(role) && role.starts_with(ISSUED_PREFIX)).then(|| role.to_string())
}

struct RoleState {
    can_login: bool,
    valid_until: Option<u64>,
}

async fn role_state(pg: &mut Pg, role: &str) -> Result<Option<RoleState>, QueryErr> {
    let rows = pg
        .query(&format!(
            "SELECT rolcanlogin::text, extract(epoch from rolvaliduntil)::bigint::text \
             FROM pg_roles WHERE rolname = {}",
            lit(role)
        ))
        .await?;
    let Some(r) = rows.first() else {
        return Ok(None);
    };
    Ok(Some(RoleState {
        can_login: r.first().and_then(|c| c.as_deref()) == Some("true"),
        valid_until: r
            .get(1)
            .and_then(|c| c.as_deref())
            .and_then(|c| c.parse().ok()),
    }))
}

struct Back {
    can_login: bool,
    valid_until: Option<u64>,
    groups: BTreeSet<String>,
}

async fn read_back(pg: &mut Pg, role: &str) -> Result<Option<Back>, QueryErr> {
    let Some(s) = role_state(pg, role).await? else {
        return Ok(None);
    };
    let rows = pg
        .query(&format!(
            "SELECT g.rolname FROM pg_auth_members m \
             JOIN pg_roles g ON g.oid = m.roleid JOIN pg_roles r ON r.oid = m.member \
             WHERE r.rolname = {}",
            lit(role)
        ))
        .await?;
    Ok(Some(Back {
        can_login: s.can_login,
        valid_until: s.valid_until,
        groups: rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect(),
    }))
}

async fn count(pg: &mut Pg, sql: &str) -> Result<u64, QueryErr> {
    let rows = pg.query(sql).await?;
    rows.first()
        .and_then(|r| r.first())
        .and_then(|c| c.as_deref())
        .and_then(|c| c.parse().ok())
        .ok_or(QueryErr::Lost)
}

/// `YYYY-MM-DD HH:MM:SS+00` for Unix seconds (proleptic Gregorian, UTC).
pub fn iso_utc(epoch: u64) -> String {
    let (days, secs) = ((epoch / 86_400) as i64, epoch % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}+00",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_utc_matches_known_instants() {
        assert_eq!(iso_utc(0), "1970-01-01 00:00:00+00");
        assert_eq!(iso_utc(951_782_400), "2000-02-29 00:00:00+00");
        assert_eq!(iso_utc(1_763_164_800), "2025-11-15 00:00:00+00");
    }

    #[test]
    fn a_handle_must_name_an_issued_role() {
        assert_eq!(
            role_of(b"pg-issued:ccsdi_ab12").as_deref(),
            Some("ccsdi_ab12")
        );
        assert_eq!(role_of(b"pg-issued:postgres"), None);
        assert_eq!(role_of(b"pg-role:ccsdi_ab12"), None);
        assert_eq!(role_of(b"pg-issued:ccsdi_a\"b"), None);
    }
}
