//! The request authenticator: verify a token, check revocation, and hand back a principal.
//! Blueprint: AUTH-D-009, AUTH-C-005, AUTH-C-006, AUTH-C-026, AUTH-X-009, WORKER-P-006, WORKER-C-004, WORKER-C-005, IMPL-AUTH-RS-009..012.
//!
//! Revocation lives in Postgres and is checked on every request. If the store cannot be reached the
//! request is denied, never allowed (AUTH-D-009). Only user tokens may be cached as "not revoked", and only
//! briefly (60 seconds at most), because revoking an agent, worker, or delegated token must take effect at
//! once on every process (AUTH-C-026). Delegated tokens are single use: the first use records the token in the
//! revocation table with an atomic insert, so a replay or a race has exactly one winner.

use crate::token::{Claims, TokenError, TokenKind, Verifier};
use melt_pg::{PgError, Pool};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Layer-two DDL for the revocation table. Run as the admin in the app database.
pub const AUTH_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS revoked_tokens (
        jti         UUID PRIMARY KEY,
        expires_at  BIGINT NOT NULL,
        reason      TEXT NOT NULL,
        revoked_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS revoked_tokens_expires ON revoked_tokens (expires_at)",
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in AUTH_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

pub const MAX_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum AuthError {
    /// Malformed, wrongly signed, or otherwise unreadable. One bucket, so the response does not say which (AUTH-C-032).
    Unauthenticated,
    /// Past its expiry. Callers answer 401.
    Expired,
    Revoked,
    /// A delegated token was presented a second time.
    Replayed,
    /// The token is valid but not for this: wrong class, wrong task, or a missing scope. Callers answer 403.
    Forbidden(&'static str),
    /// The revocation store could not be reached. The request is denied.
    StoreUnavailable(PgError),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // What a client may see. The variant, not this text, tells the server how to log it.
        match self {
            AuthError::Unauthenticated | AuthError::Revoked | AuthError::Replayed => {
                write!(f, "unauthorized")
            }
            AuthError::Expired => write!(f, "token expired"),
            AuthError::Forbidden(_) => write!(f, "forbidden"),
            AuthError::StoreUnavailable(_) => write!(f, "authentication unavailable"),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<PgError> for AuthError {
    fn from(e: PgError) -> Self {
        AuthError::StoreUnavailable(e)
    }
}

/// Who is calling, as established by a verified, unrevoked token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub sub: String,
    pub kind: TokenKind,
    pub scopes: Vec<String>,
    pub jti: String,
    pub task_id: Option<String>,
    pub on_behalf_of: Option<String>,
}

impl Principal {
    fn from_claims(c: Claims) -> Principal {
        Principal {
            sub: c.sub,
            kind: c.kind,
            scopes: c.scopes,
            jti: c.jti,
            task_id: c.task_id,
            on_behalf_of: c.on_behalf_of,
        }
    }

    /// A scope matches exactly, or through a suffix wildcard: `admin:*` covers `admin:read` but not `administrator:x`.
    /// A bare `*` is an ordinary string and matches only itself.
    pub fn has_scope(&self, wanted: &str) -> bool {
        self.scopes.iter().any(|s| {
            s == wanted
                || s.strip_suffix(":*").is_some_and(|prefix| {
                    !prefix.is_empty()
                        && wanted
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with(':') && rest.len() > 1)
                })
        })
    }

    pub fn require_scope(&self, wanted: &'static str) -> Result<(), AuthError> {
        if self.has_scope(wanted) {
            Ok(())
        } else {
            Err(AuthError::Forbidden("missing scope"))
        }
    }
}

pub struct RevocationStore {
    pool: Pool,
    wait: Duration,
}

impl RevocationStore {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> RevocationStore {
        RevocationStore {
            pool,
            wait: Duration::from_secs(3),
        }
    }

    /// Record a revocation. Safe to call twice. `expires_at` is the token's own expiry, after which the row is dead weight.
    pub fn revoke(&self, jti: &str, expires_at: u64, reason: &str) -> Result<(), PgError> {
        let exp = expires_at.to_string();
        self.pool.get(self.wait)?.query("insert into revoked_tokens (jti, expires_at, reason) values ($1::uuid, $2::bigint, $3) on conflict (jti) do nothing", &[Some(jti), Some(&exp), Some(reason)])?;
        Ok(())
    }

    pub fn is_revoked(&self, jti: &str) -> Result<bool, PgError> {
        let r = self.pool.get(self.wait)?.query(
            "select 1 from revoked_tokens where jti = $1::uuid",
            &[Some(jti)],
        )?;
        Ok(!r.rows.is_empty())
    }

    /// Atomic first-use marker. Returns true for exactly one caller per token, however many race.
    pub fn consume(&self, jti: &str, expires_at: u64) -> Result<bool, PgError> {
        let exp = expires_at.to_string();
        let r = self.pool.get(self.wait)?.query("insert into revoked_tokens (jti, expires_at, reason) values ($1::uuid, $2::bigint, 'used') on conflict (jti) do nothing", &[Some(jti), Some(&exp)])?;
        Ok(r.affected() == Some(1))
    }

    /// Remove rows for tokens that have expired anyway. They can no longer verify, so nothing is lost.
    pub fn purge_expired(&self, now: u64) -> Result<usize, PgError> {
        let n = now.to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from revoked_tokens where expires_at < $1::bigint",
                &[Some(&n)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct Authenticator {
    verifier: Verifier,
    store: RevocationStore,
    clock: Clock,
    cache_ttl: Duration,
    /// jti of a user token seen unrevoked, and when.
    cache: Mutex<HashMap<String, Instant>>,
}

impl Authenticator {
    pub fn new(verifier: Verifier, store: RevocationStore) -> Authenticator {
        Authenticator {
            verifier,
            store,
            clock: Arc::new(system_clock),
            cache_ttl: MAX_CACHE_TTL,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Shorten the user-token cache. Longer than 60 seconds is clamped. Zero turns the cache off.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Authenticator {
        self.cache_ttl = ttl.min(MAX_CACHE_TTL);
        self
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Authenticator {
        self.clock = Arc::new(clock);
        self
    }

    fn verify(&self, token: &str) -> Result<Claims, AuthError> {
        self.verifier
            .verify(token, (self.clock)())
            .map_err(|e| match e {
                TokenError::Expired => AuthError::Expired,
                _ => AuthError::Unauthenticated,
            })
    }

    fn recently_clear(&self, jti: &str) -> bool {
        let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        c.retain(|_, seen| now.duration_since(*seen) < self.cache_ttl);
        c.contains_key(jti)
    }

    /// Authenticate a bearer token for an ordinary request. Delegated tokens are refused here: they are
    /// single use and go through [`Authenticator::authenticate_delegated`].
    pub fn authenticate(&self, token: &str) -> Result<Principal, AuthError> {
        let claims = self.verify(token)?;
        if claims.kind == TokenKind::Delegated {
            return Err(AuthError::Forbidden(
                "delegated tokens are for task submission only",
            ));
        }
        // Only user tokens may skip the store, and only for a moment. Everything else asks every time.
        let cacheable = claims.kind == TokenKind::User && !self.cache_ttl.is_zero();
        if !(cacheable && self.recently_clear(&claims.jti)) {
            if self.store.is_revoked(&claims.jti)? {
                return Err(AuthError::Revoked);
            }
            if cacheable {
                self.cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(claims.jti.clone(), Instant::now());
            }
        }
        Ok(Principal::from_claims(claims))
    }

    /// Authenticate and consume a delegated token for one specific task. It works once. A token for another
    /// task is refused without being consumed, so a wrong guess cannot burn a valid token (WORKER-C-004, WORKER-C-005).
    pub fn authenticate_delegated(
        &self,
        token: &str,
        expected_task_id: &str,
    ) -> Result<Principal, AuthError> {
        let claims = self.verify(token)?;
        if claims.kind != TokenKind::Delegated {
            return Err(AuthError::Forbidden("not a delegated token"));
        }
        if claims.task_id.as_deref() != Some(expected_task_id) {
            return Err(AuthError::Forbidden("token is for a different task"));
        }
        if self.store.is_revoked(&claims.jti)? {
            return Err(AuthError::Replayed);
        }
        if !self.store.consume(&claims.jti, claims.exp)? {
            return Err(AuthError::Replayed);
        }
        Ok(Principal::from_claims(claims))
    }

    /// Revoke a token now. Clears this process's cache entry. Other processes never cache anything but user
    /// tokens, and those entries age out within the cache lifetime.
    pub fn revoke(&self, claims: &Claims, reason: &str) -> Result<(), AuthError> {
        self.store.revoke(&claims.jti, claims.exp, reason)?;
        self.cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&claims.jti);
        Ok(())
    }

    pub fn store(&self) -> &RevocationStore {
        &self.store
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(scopes: &[&str]) -> Principal {
        Principal {
            sub: "u".into(),
            kind: TokenKind::User,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            jti: "j".into(),
            task_id: None,
            on_behalf_of: None,
        }
    }

    #[test]
    fn exact_scopes() {
        let p = principal(&["orders:read"]);
        assert!(p.has_scope("orders:read"));
        assert!(!p.has_scope("orders:write"));
        assert!(!p.has_scope("orders"));
        assert!(!p.has_scope("orders:read:extra"));
    }

    #[test]
    fn suffix_wildcards_do_not_leak() {
        let p = principal(&["admin:*"]);
        assert!(p.has_scope("admin:read") && p.has_scope("admin:users.delete"));
        for no in [
            "administrator:read",
            "admin",
            "admin:",
            "adminx:read",
            "other:admin:read",
        ] {
            assert!(!p.has_scope(no), "{no}");
        }
        assert!(
            !principal(&[":*"]).has_scope(":read"),
            "an empty prefix is not a wildcard"
        );
    }

    #[test]
    fn a_bare_star_is_not_a_wildcard() {
        let p = principal(&["*"]);
        assert!(p.has_scope("*"));
        assert!(!p.has_scope("orders:read") && !p.has_scope("anything"));
    }

    #[test]
    fn require_scope_maps_to_forbidden() {
        assert!(principal(&["a:b"]).require_scope("a:b").is_ok());
        assert!(matches!(
            principal(&[]).require_scope("a:b"),
            Err(AuthError::Forbidden(_))
        ));
    }

    #[test]
    fn client_facing_text_does_not_reveal_the_cause() {
        let texts: Vec<String> = [
            AuthError::Unauthenticated,
            AuthError::Revoked,
            AuthError::Replayed,
        ]
        .iter()
        .map(|e| e.to_string())
        .collect();
        assert!(texts.iter().all(|t| t == "unauthorized"));
        assert_eq!(
            AuthError::Forbidden("missing scope").to_string(),
            "forbidden"
        );
    }

    #[test]
    fn ddl_is_idempotent() {
        for sql in AUTH_DDL {
            assert!(sql.to_uppercase().contains("IF NOT EXISTS"));
        }
    }
}
