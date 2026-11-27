//! The request authenticator: verify a token, check revocation, and hand back a principal.
//! Blueprint: AUTH-D-009, AUTH-C-005, AUTH-C-006, AUTH-C-026, AUTH-X-009, WORKER-P-006, WORKER-C-004, WORKER-C-005, IMPL-AUTH-RS-009..012.
//!
//! Revocation lives in Postgres and is checked on every request. If the store cannot be reached the
//! request is denied, never allowed (AUTH-D-009). Only user tokens may be cached as "not revoked", and only
//! briefly (60 seconds at most), because revoking an agent, worker, or delegated token must take effect at
//! once on every process (AUTH-C-026). Delegated tokens are single use: the first use records the token in the
//! revocation table with an atomic insert, so a replay or a race has exactly one winner.

use crate::token::{Claims, TokenFault, TokenKind, Verifier, CLOCK_SKEW_SECS};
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

/// Where this process runs. A production process refuses every twin credential. A twin process accepts
/// only credentials minted for that exact twin, so a twin token is useless against production and against
/// another twin, and a production token is useless inside a twin (AUTH-D-005, AUTH-C-013, DATA-C-029).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Environment {
    Production,
    Twin(String),
}

impl Environment {
    fn admits(&self, claims_twin: Option<&str>) -> Result<(), AuthError> {
        match (self, claims_twin) {
            (Environment::Production, None) => Ok(()),
            (Environment::Production, Some(_)) => Err(AuthError::Forbidden(
                "twin credential used against production",
            )),
            (Environment::Twin(me), Some(t)) if me == t => Ok(()),
            (Environment::Twin(_), Some(_)) => {
                Err(AuthError::Forbidden("credential is for a different twin"))
            }
            (Environment::Twin(_), None) => Err(AuthError::Forbidden(
                "production credential used inside a twin",
            )),
        }
    }
}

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

/// An [`AuthError`] with, when the verifier itself refused the token, the [`TokenFault`] it found. The fault is
/// for the server's log only: a client answer must not depend on it (AUTH-C-032).
#[derive(Debug)]
pub struct Denial {
    pub error: AuthError,
    /// `None` when the token verified and a later check refused it, or the check could not run.
    pub fault: Option<TokenFault>,
}

impl From<AuthError> for Denial {
    fn from(error: AuthError) -> Self {
        Denial { error, fault: None }
    }
}

impl From<TokenFault> for Denial {
    fn from(fault: TokenFault) -> Self {
        let error = match fault {
            TokenFault::Expired => AuthError::Expired,
            TokenFault::Malformed | TokenFault::UnknownKey | TokenFault::BadSignature => {
                AuthError::Unauthenticated
            }
        };
        Denial {
            error,
            fault: Some(fault),
        }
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
    pub twin: Option<String>,
}

/// Who is on the record for an action, and who carried it out (AUTH-D-004, WORKER-C-010).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    /// The person or system the action is for.
    pub principal: String,
    /// The worker that did it, when it was not the principal.
    pub executor: Option<String>,
}

impl Principal {
    /// A delegated token names the person the worker acts for. Every other class acts for itself.
    pub fn attribution(&self) -> Attribution {
        match (&self.kind, &self.on_behalf_of) {
            (TokenKind::Delegated, Some(person)) => Attribution {
                principal: person.clone(),
                executor: Some(self.sub.clone()),
            },
            _ => Attribution {
                principal: self.sub.clone(),
                executor: None,
            },
        }
    }

    fn from_claims(c: Claims) -> Principal {
        Principal {
            sub: c.sub,
            kind: c.kind,
            scopes: c.scopes,
            jti: c.jti,
            task_id: c.task_id,
            on_behalf_of: c.on_behalf_of,
            twin: c.twin,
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
    /// `None` for a process with no database ([`RevocationStore::without_database`]).
    pool: Option<Pool>,
    wait: Duration,
}

impl RevocationStore {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> RevocationStore {
        RevocationStore {
            pool: Some(pool),
            wait: Duration::from_secs(3),
        }
    }

    /// A store for a process that runs with no database at all, such as a development server or a test of
    /// something other than revocation. Nothing can be revoked in it, so no token is revoked: [`Self::revoke`]
    /// fails, and [`Self::is_revoked`] answers false. A delegated token is never accepted, because its single
    /// use cannot be recorded ([`Self::consume`] answers false). Every other check of the [`Authenticator`] still
    /// runs. A process that has a database uses [`RevocationStore::new`].
    pub fn without_database() -> RevocationStore {
        RevocationStore {
            pool: None,
            wait: Duration::from_secs(3),
        }
    }

    /// True for a store made with [`RevocationStore::without_database`].
    pub fn is_without_database(&self) -> bool {
        self.pool.is_none()
    }

    fn conn(&self) -> Result<Option<melt_pg::Pooled>, PgError> {
        self.pool.as_ref().map(|p| p.get(self.wait)).transpose()
    }

    /// Record a revocation. Safe to call twice. `expires_at` is the token's own expiry, after which the row is dead weight.
    /// A store without a database cannot record one and answers [`PgError::Closed`].
    pub fn revoke(&self, jti: &str, expires_at: u64, reason: &str) -> Result<(), PgError> {
        let exp = expires_at.to_string();
        let Some(mut conn) = self.conn()? else {
            return Err(PgError::Closed);
        };
        conn.query("insert into revoked_tokens (jti, expires_at, reason) values ($1::uuid, $2::bigint, $3) on conflict (jti) do nothing", &[Some(jti), Some(&exp), Some(reason)])?;
        Ok(())
    }

    pub fn is_revoked(&self, jti: &str) -> Result<bool, PgError> {
        let Some(mut conn) = self.conn()? else {
            return Ok(false);
        };
        let r = conn.query(
            "select 1 from revoked_tokens where jti = $1::uuid",
            &[Some(jti)],
        )?;
        Ok(!r.rows.is_empty())
    }

    /// Atomic first-use marker. Returns true for exactly one caller per token, however many race. A store without a
    /// database returns false for every caller, so a delegated token is never used.
    pub fn consume(&self, jti: &str, expires_at: u64) -> Result<bool, PgError> {
        let exp = expires_at.to_string();
        let Some(mut conn) = self.conn()? else {
            return Ok(false);
        };
        let r = conn.query("insert into revoked_tokens (jti, expires_at, reason) values ($1::uuid, $2::bigint, 'used') on conflict (jti) do nothing", &[Some(jti), Some(&exp)])?;
        Ok(r.affected() == Some(1))
    }

    /// Remove rows for tokens that have expired anyway. They can no longer verify, so nothing is lost. A verifier
    /// whose clock runs behind could still accept a token for up to `CLOCK_SKEW_SECS` after its expiry, so a row
    /// is kept that long past its token's expiry.
    pub fn purge_expired(&self, now: u64) -> Result<usize, PgError> {
        let n = now.saturating_sub(CLOCK_SKEW_SECS).to_string();
        let Some(mut conn) = self.conn()? else {
            return Ok(0);
        };
        Ok(conn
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
    environment: Environment,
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
            environment: Environment::Production,
            cache_ttl: MAX_CACHE_TTL,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Shorten the user-token cache. Longer than 60 seconds is clamped. Zero turns the cache off.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Authenticator {
        self.cache_ttl = ttl.min(MAX_CACHE_TTL);
        self
    }

    /// Set where this process runs. The default is production.
    pub fn with_environment(mut self, environment: Environment) -> Authenticator {
        self.environment = environment;
        self
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Authenticator {
        self.clock = Arc::new(clock);
        self
    }

    fn verify(&self, token: &str) -> Result<Claims, Denial> {
        let claims = self.verifier.verify_explained(token, (self.clock)())?;
        // Before any store lookup, so a token for the wrong environment is never consumed or cached.
        self.environment.admits(claims.twin.as_deref())?;
        Ok(claims)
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
        self.authenticate_claims(token).map(Principal::from_claims)
    }

    /// [`Authenticator::authenticate`], returning the verified claims. A caller that may later revoke the
    /// token, such as a session logout, needs its `jti` and expiry.
    pub fn authenticate_claims(&self, token: &str) -> Result<Claims, AuthError> {
        self.authenticate_claims_explained(token)
            .map_err(|d| d.error)
    }

    /// [`Authenticator::authenticate_claims`], the same single check, with the [`TokenFault`] of a token the
    /// verifier refused.
    pub fn authenticate_claims_explained(&self, token: &str) -> Result<Claims, Denial> {
        let claims = self.verify(token)?;
        if claims.kind == TokenKind::Delegated {
            return Err(
                AuthError::Forbidden("delegated tokens are for task submission only").into(),
            );
        }
        // Only user tokens may skip the store, and only for a moment. Everything else asks every time.
        // Twin teardown must take effect immediately, even for user credentials.
        let cacheable =
            claims.kind == TokenKind::User && claims.twin.is_none() && !self.cache_ttl.is_zero();
        if !(cacheable && self.recently_clear(&claims.jti)) {
            if self
                .store
                .is_revoked(&claims.jti)
                .map_err(AuthError::from)?
            {
                return Err(AuthError::Revoked.into());
            }
            if cacheable {
                self.cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(claims.jti.clone(), Instant::now());
            }
        }
        Ok(claims)
    }

    /// Authenticate and consume a delegated token for one specific task. It works once. A token for another
    /// task is refused without being consumed, so a wrong guess cannot burn a valid token (WORKER-C-004, WORKER-C-005).
    pub fn authenticate_delegated(
        &self,
        token: &str,
        expected_task_id: &str,
    ) -> Result<Principal, AuthError> {
        let claims = self.verify(token).map_err(|d| d.error)?;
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
            twin: None,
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

    #[test]
    fn attribution_names_the_person_and_the_worker() {
        let mut p = principal(&[]);
        assert_eq!(
            p.attribution(),
            Attribution {
                principal: "u".into(),
                executor: None
            }
        );
        p.kind = TokenKind::Delegated;
        p.sub = "worker-3".into();
        p.on_behalf_of = Some("user-9".into());
        assert_eq!(
            p.attribution(),
            Attribution {
                principal: "user-9".into(),
                executor: Some("worker-3".into())
            }
        );
        // A non-delegated token that somehow carries on_behalf_of is not treated as delegated.
        p.kind = TokenKind::Agent;
        assert_eq!(
            p.attribution(),
            Attribution {
                principal: "worker-3".into(),
                executor: None
            }
        );
    }

    /// A store with no database revokes nothing and records nothing, so it never accepts a single-use token, and
    /// the Authenticator's other checks still run: the class rule and the twin rule.
    #[test]
    fn without_a_database_nothing_is_revoked_and_no_delegated_token_is_used() {
        use crate::token::{generate_signing_key, IssueRequest, Issuer};
        let key = generate_signing_key().unwrap();
        let issuer = Issuer::new(key.clone(), "k1");
        let auth = Authenticator::new(
            Verifier::new(vec![("k1".into(), *key.verifying_key())]),
            RevocationStore::without_database(),
        )
        .with_clock(|| 1_800_000_000);
        assert!(auth.store().is_without_database());
        let now = 1_800_000_000;
        let (agent, claims) = issuer
            .issue(&IssueRequest::new(TokenKind::Agent, "a", 600, now).scopes(&["x:y"]))
            .unwrap();
        assert_eq!(auth.authenticate(&agent).unwrap().sub, "a");
        assert!(matches!(
            auth.revoke(&claims, "test"),
            Err(AuthError::StoreUnavailable(_))
        ));
        let (delegated, _) = issuer
            .issue(&IssueRequest::new(TokenKind::Delegated, "w", 600, now).bound_to("t1", "u1"))
            .unwrap();
        assert!(matches!(
            auth.authenticate(&delegated),
            Err(AuthError::Forbidden(_))
        ));
        assert!(matches!(
            auth.authenticate_delegated(&delegated, "t1"),
            Err(AuthError::Replayed)
        ));
        let (twin, _) = issuer
            .issue(&IssueRequest::new(TokenKind::Agent, "a", 600, now).in_twin("t1"))
            .unwrap();
        assert!(matches!(
            auth.authenticate(&twin),
            Err(AuthError::Forbidden(_))
        ));
        assert_eq!(auth.store().purge_expired(now).unwrap(), 0);
    }

    #[test]
    fn environments_admit_only_their_own_credentials() {
        let prod = Environment::Production;
        assert!(prod.admits(None).is_ok());
        assert!(matches!(
            prod.admits(Some("t1")),
            Err(AuthError::Forbidden(_))
        ));
        let twin = Environment::Twin("t1".into());
        assert!(twin.admits(Some("t1")).is_ok());
        assert!(
            matches!(twin.admits(Some("t2")), Err(AuthError::Forbidden(_))),
            "another twin's credential"
        );
        assert!(
            matches!(twin.admits(None), Err(AuthError::Forbidden(_))),
            "a production credential inside a twin"
        );
        assert!(
            matches!(
                Environment::Twin("T1".into()).admits(Some("t1")),
                Err(AuthError::Forbidden(_))
            ),
            "twin ids compare exactly"
        );
    }
}
