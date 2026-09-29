//! Twin credentials (blueprint AUTH-D-005, AUTH-C-013, WORKER-D-006, WORKER-P-007, DATA-C-029).
//!
//! A digital twin is a sandbox copy of production state. Credentials minted for a twin are good for that twin
//! only (the authenticator's [`Environment`](crate::authenticator::Environment) enforces this on both sides),
//! last at most an hour, and are revoked all at once when the twin is torn down. Minting one needs a human or an
//! agent holding `twin:issue`, never grants a scope the requester lacks, and is audited first.

use crate::authenticator::{Principal, RevocationStore};
use crate::token::{valid_scope, Claims, IssueRequest, Issuer, TokenError, TokenKind, MAX_SCOPES};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{PgError, Pool};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const SCOPE_ISSUE: &str = "twin:issue";

pub const TWIN_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS twin_tokens (
        jti        UUID PRIMARY KEY,
        twin_id    TEXT NOT NULL,
        expires_at BIGINT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS twin_tokens_twin ON twin_tokens (twin_id, expires_at)",
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in TWIN_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[derive(Debug)]
pub enum TwinError {
    Forbidden(&'static str),
    Invalid(&'static str),
    Pg(PgError),
    AuditUnavailable(AuditError),
    Token(TokenError),
}

impl fmt::Display for TwinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TwinError::Forbidden(_) => write!(f, "forbidden"),
            TwinError::Invalid(m) => write!(f, "{m}"),
            TwinError::Pg(e) => write!(f, "{e}"),
            TwinError::AuditUnavailable(e) => {
                write!(f, "refused because it could not be audited: {e}")
            }
            TwinError::Token(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for TwinError {}

impl From<PgError> for TwinError {
    fn from(e: PgError) -> Self {
        TwinError::Pg(e)
    }
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct TwinTokens {
    pool: Pool,
    audit: Arc<AuditLog>,
    issuer: Arc<Issuer>,
    clock: Clock,
    wait: Duration,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl TwinTokens {
    pub fn new(pool: Pool, audit: Arc<AuditLog>, issuer: Arc<Issuer>) -> TwinTokens {
        TwinTokens {
            pool,
            audit,
            issuer,
            clock: Arc::new(now_secs),
            wait: Duration::from_secs(5),
        }
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> TwinTokens {
        self.clock = Arc::new(clock);
        self
    }

    fn require(who: &Principal) -> Result<(), TwinError> {
        // A person or an agent may request a twin. A worker or a delegated token may not.
        if !matches!(who.kind, TokenKind::User | TokenKind::Agent) {
            return Err(TwinError::Forbidden(
                "this credential class may not manage twins",
            ));
        }
        if who.twin.is_some() {
            return Err(TwinError::Forbidden(
                "a twin credential may not mint more twin credentials",
            ));
        }
        if !who.has_scope(SCOPE_ISSUE) {
            return Err(TwinError::Forbidden("missing twin scope"));
        }
        Ok(())
    }

    fn audit_first(&self, who: &Principal, action: &str, twin_id: &str) -> Result<(), TwinError> {
        let actor_kind = if who.kind == TokenKind::Agent {
            ActorKind::Agent
        } else {
            ActorKind::User
        };
        self.audit
            .record(&AuditEntry {
                action: action.into(),
                actor_id: who.sub.clone(),
                actor_kind,
                resource_type: "twin".into(),
                resource_id: twin_id.into(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            })
            .map_err(TwinError::AuditUnavailable)
    }

    /// Mint a credential that works inside `twin_id` and nowhere else. `kind` is the class it acts as.
    pub fn issue(
        &self,
        who: &Principal,
        twin_id: &str,
        kind: TokenKind,
        sub: &str,
        scopes: &[&str],
        ttl_secs: u64,
    ) -> Result<(String, Claims), TwinError> {
        Self::require(who)?;
        if kind == TokenKind::Delegated {
            return Err(TwinError::Invalid(
                "delegated tokens are minted per task, not per twin",
            ));
        }
        if kind != who.kind || sub != who.sub {
            return Err(TwinError::Forbidden(
                "a twin credential must keep the caller's class and subject",
            ));
        }
        if scopes.len() > MAX_SCOPES || !scopes.iter().all(|s| valid_scope(s)) {
            return Err(TwinError::Invalid(
                "scopes must be short strings of letters, digits, and : . _ - *",
            ));
        }
        if !scopes.iter().all(|s| who.has_scope(s)) {
            return Err(TwinError::Forbidden(
                "cannot grant a scope the caller does not hold",
            ));
        }
        self.audit_first(who, "twin.issue", twin_id)?;
        let now = (self.clock)();
        let (token, claims) = self
            .issuer
            .issue(
                &IssueRequest::new(kind, sub, ttl_secs, now)
                    .scopes(scopes)
                    .in_twin(twin_id),
            )
            .map_err(TwinError::Token)?;
        let exp = claims.exp.to_string();
        self.pool.get(self.wait)?.query(
            "insert into twin_tokens (jti, twin_id, expires_at) values ($1::uuid, $2, $3::bigint)",
            &[Some(&claims.jti), Some(twin_id), Some(&exp)],
        )?;
        Ok((token, claims))
    }

    /// The twin is gone. Revoke every credential minted for it, at once. Returns how many were revoked.
    pub fn teardown(&self, who: &Principal, twin_id: &str) -> Result<usize, TwinError> {
        Self::require(who)?;
        self.audit_first(who, "twin.teardown", twin_id)?;
        let now = (self.clock)().to_string();
        let r = self.pool.get(self.wait)?.query(
            "insert into revoked_tokens (jti, expires_at, reason) select jti, expires_at, 'twin torn down' from twin_tokens where twin_id = $1 and expires_at > $2::bigint on conflict (jti) do nothing",
            &[Some(twin_id), Some(&now)],
        )?;
        Ok(r.affected().unwrap_or(0) as usize)
    }
}

/// Convenience for callers that hold a store and want to check a twin token was revoked.
pub fn revoked(store: &RevocationStore, claims: &Claims) -> Result<bool, PgError> {
    store.is_revoked(&claims.jti)
}
