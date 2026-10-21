//! Session issue and validation backed by `auth.sessions` in Postgres.
//!
//! # Lifecycle
//!
//! 1. **Issue** — call [`SessionStore::issue`] to create a new session row and
//!    return an opaque [`Session`] token.  The token is a random UUID v4.
//! 2. **Validate** — call [`SessionStore::validate`] with the token.  Returns
//!    an [`AuthContext`] containing the workspace, user, and role, ready to be
//!    applied to a database connection for RLS.
//! 3. **Revoke** — call [`SessionStore::revoke`] to mark the session as revoked
//!    and remove it from the active set.
//!
//! # Token storage
//!
//! The database never holds a bearer token. It holds only the SHA-256 hash of
//! the token's 16 bytes, in `auth.sessions.token_hash`. The token is a random
//! UUID v4, so a plain hash is enough. A salt or key would add nothing. The
//! hash comes from the bought `sha2` crate. After the row is found by its hash,
//! the stored hash is compared again with `subtle`, in constant time.
//!
//! # Schema
//!
//! Sessions live in the `auth` PostgreSQL schema.  The migration that creates
//! the schema and tables is at
//! the master seed (`crates/sf-db/seed/schema.sql`).
//!
//! See `docs/architecture.md` §Single-Instance Database Schema Layout.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use thiserror::Error;
use uuid::Uuid;

use crate::context::{AuthContext, Role};

/// An active session token.
///
/// The token is an opaque UUID v4.  Callers store it as a bearer token
/// (cookie, header, etc.); the server validates it with [`SessionStore::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The session token — passed back to the client.
    pub token: Uuid,

    /// The workspace this session is scoped to.
    pub workspace_id: Uuid,

    /// The user who owns this session.
    pub user_id: Uuid,

    /// The role granted to the user in the workspace.
    pub role: Role,

    /// When this session expires.
    pub expires_at: DateTime<Utc>,
}

impl Session {
    /// Build an [`AuthContext`] from this session.
    ///
    /// The context is passed to `sf_db::acquire_workspace` to set the
    /// `app.current_principal_id` session variable on a database connection
    /// so that per-schema RLS policies fire correctly.
    pub fn into_auth_context(self) -> AuthContext {
        AuthContext::new(self.workspace_id, self.user_id, self.role)
    }
}

/// Errors returned by [`SessionStore`] operations.
#[derive(Debug, Error)]
pub enum SessionError {
    /// The session token is not in the `auth.sessions` table.
    #[error("session not found")]
    NotFound,

    /// The session exists but has expired.
    #[error("session expired")]
    Expired,

    /// The session has been explicitly revoked.
    #[error("session revoked")]
    Revoked,

    /// A role stored in the database could not be parsed.
    #[error("unknown role value in database: {0}")]
    UnknownRole(String),

    /// A database error from sqlx.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Validates and parses a `role` column value from the database.
///
/// Accepts the seven canonical PRD §3 role names plus the two legacy names
/// (`admin`, `member`) that predate the full role model, mapping them to their
/// closest current role so already-issued sessions keep validating:
///
/// - `admin`  → [`Role::Owner`]
/// - `member` → [`Role::Collaborator`]
pub(crate) fn parse_role(s: &str) -> Result<Role, SessionError> {
    match s {
        // Canonical PRD §3 roles.
        "owner" => Ok(Role::Owner),
        "requestor" => Ok(Role::Requestor),
        "steerer" => Ok(Role::Steerer),
        "collaborator" => Ok(Role::Collaborator),
        "agent" => Ok(Role::Agent),
        "auditor" => Ok(Role::Auditor),
        "viewer" => Ok(Role::Viewer),
        // Legacy names kept for sessions issued before the full role model.
        "admin" => Ok(Role::Owner),
        "member" => Ok(Role::Collaborator),
        other => Err(SessionError::UnknownRole(other.to_string())),
    }
}

/// The SHA-256 hash of a session token, as stored in `auth.sessions.token_hash`.
///
/// The hash covers the token's 16 raw bytes. This is the only form of the
/// token the database ever sees.
pub fn hash_token(token: &Uuid) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// True when `stored` equals the hash of `token`, compared in constant time.
fn token_matches(stored: &[u8], token: &Uuid) -> bool {
    stored.ct_eq(&hash_token(token)).into()
}

/// One `auth.sessions` row: token hash, workspace, user, role, expiry, revoked.
type SessionRow = (Vec<u8>, Uuid, Uuid, String, DateTime<Utc>, bool);

/// Handle to the `auth.sessions` table.
///
/// Cheap to clone — holds only an `Arc`-wrapped pool reference via [`PgPool`].
#[derive(Debug, Clone)]
pub struct SessionStore {
    pool: PgPool,
    /// Default session lifetime in seconds (default: 24 h).
    session_ttl_secs: i64,
}

impl SessionStore {
    /// Build a [`SessionStore`] from a shared pool.
    ///
    /// `session_ttl_secs` controls how long newly issued sessions stay valid.
    /// Pass `None` to use the default of 86 400 seconds (24 hours).
    pub fn new(pool: PgPool, session_ttl_secs: Option<i64>) -> Self {
        Self {
            pool,
            session_ttl_secs: session_ttl_secs.unwrap_or(86_400),
        }
    }

    /// Issue a new session for `(workspace_id, user_id, role)`.
    ///
    /// Inserts a row into `auth.sessions` and returns the new [`Session`].
    /// The row holds only the token's hash. The plaintext token exists only in
    /// the returned [`Session`].
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Db`] on any Postgres error.
    pub async fn issue(
        &self,
        workspace_id: Uuid,
        user_id: Uuid,
        role: Role,
    ) -> Result<Session, SessionError> {
        let token = Uuid::new_v4();
        let now = Utc::now();
        let expires_at = now + chrono::Duration::seconds(self.session_ttl_secs);

        sqlx::query(
            "INSERT INTO auth.sessions \
             (token_hash, workspace_id, user_id, role, issued_at, expires_at, revoked) \
             VALUES ($1, $2, $3, $4, $5, $6, FALSE)",
        )
        .bind(hash_token(&token).as_slice())
        .bind(workspace_id)
        .bind(user_id)
        .bind(role.as_str())
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;

        Ok(Session {
            token,
            workspace_id,
            user_id,
            role,
            expires_at,
        })
    }

    /// Validate `token` and return the associated [`AuthContext`].
    ///
    /// Checks that the session:
    /// - exists in `auth.sessions`,
    /// - has not been revoked,
    /// - has not expired (`expires_at > NOW()`).
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`], [`SessionError::Revoked`],
    /// [`SessionError::Expired`], or [`SessionError::Db`].
    pub async fn validate(&self, token: Uuid) -> Result<AuthContext, SessionError> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT token_hash, workspace_id, user_id, role, expires_at, revoked \
             FROM auth.sessions \
             WHERE token_hash = $1",
        )
        .bind(hash_token(&token).as_slice())
        .fetch_optional(&self.pool)
        .await?;

        let (stored_hash, workspace_id, user_id, role_str, expires_at, revoked) =
            row.ok_or(SessionError::NotFound)?;

        if !token_matches(&stored_hash, &token) {
            return Err(SessionError::NotFound);
        }

        if revoked {
            return Err(SessionError::Revoked);
        }

        if Utc::now() > expires_at {
            return Err(SessionError::Expired);
        }

        let role = parse_role(&role_str)?;
        Ok(AuthContext::new(workspace_id, user_id, role))
    }

    /// Revoke `token` by setting `revoked = TRUE` on the session row.
    ///
    /// Returns `Ok(())` even if the token does not exist (idempotent).
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Db`] on any Postgres error.
    pub async fn revoke(&self, token: Uuid) -> Result<(), SessionError> {
        sqlx::query("UPDATE auth.sessions SET revoked = TRUE WHERE token_hash = $1")
            .bind(hash_token(&token).as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    // ---------------------------------------------------------------------------
    // Unit tests — no live database required
    // ---------------------------------------------------------------------------

    /// Session::into_auth_context propagates workspace, user, and role.
    #[test]
    fn session_into_auth_context_propagates_fields() {
        let ws = Uuid::new_v4();
        let user = Uuid::new_v4();
        let session = Session {
            token: Uuid::new_v4(),
            workspace_id: ws,
            user_id: user,
            role: Role::Owner,
            expires_at: Utc::now() + Duration::hours(1),
        };

        let ctx = session.into_auth_context();
        assert_eq!(ctx.workspace_id, ws);
        assert_eq!(ctx.user_id, user);
        assert_eq!(ctx.role, Role::Owner);
        // principal_id encodes both ws and user.
        assert!(ctx.principal_id().contains(&ws.to_string()));
        assert!(ctx.principal_id().contains(&user.to_string()));
    }

    /// The stored hash is the SHA-256 of the token bytes, never the token itself.
    #[test]
    fn hash_token_is_sha256_of_the_token_bytes() {
        let token = Uuid::new_v4();
        let h = hash_token(&token);
        assert_eq!(h.len(), 32);
        assert_eq!(h, hash_token(&token), "the hash is deterministic");
        assert_ne!(&h[..16], token.as_bytes(), "the hash is not the token");
        assert_ne!(h, hash_token(&Uuid::new_v4()), "tokens hash apart");
        // A known vector: SHA-256 of sixteen zero bytes.
        let zero = hash_token(&Uuid::nil());
        let hex: String = zero.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "374708fff7719dd5979ec875d56cd2286f6d3cf7ec317a3b25632aab28ec37bb"
        );
    }

    /// The constant-time check accepts the right hash and refuses any other.
    #[test]
    fn token_matches_only_its_own_hash() {
        let token = Uuid::new_v4();
        assert!(token_matches(&hash_token(&token), &token));
        assert!(!token_matches(&hash_token(&Uuid::new_v4()), &token));
        assert!(
            !token_matches(token.as_bytes(), &token),
            "plaintext never matches"
        );
        assert!(!token_matches(&[], &token));
    }

    /// parse_role accepts all seven canonical roles.
    #[test]
    fn parse_role_accepts_known_values() {
        assert!(matches!(parse_role("owner"), Ok(Role::Owner)));
        assert!(matches!(parse_role("requestor"), Ok(Role::Requestor)));
        assert!(matches!(parse_role("steerer"), Ok(Role::Steerer)));
        assert!(matches!(parse_role("collaborator"), Ok(Role::Collaborator)));
        assert!(matches!(parse_role("agent"), Ok(Role::Agent)));
        assert!(matches!(parse_role("auditor"), Ok(Role::Auditor)));
        assert!(matches!(parse_role("viewer"), Ok(Role::Viewer)));
    }

    /// parse_role maps the legacy `admin`/`member` names onto current roles so
    /// sessions issued before the full role model keep validating.
    #[test]
    fn parse_role_maps_legacy_names() {
        assert!(matches!(parse_role("admin"), Ok(Role::Owner)));
        assert!(matches!(parse_role("member"), Ok(Role::Collaborator)));
    }

    /// parse_role rejects unknown strings.
    #[test]
    fn parse_role_rejects_unknown() {
        let err = parse_role("superuser").unwrap_err();
        assert!(matches!(err, SessionError::UnknownRole(_)));
    }

    // ---------------------------------------------------------------------------
    // Integration tests — require DATABASE_URL
    // ---------------------------------------------------------------------------

    /// Integration test: issue then validate returns matching context.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL with auth schema migrated"]
    async fn issue_and_validate_round_trip() {
        let cfg = sf_db::DbConfig::from_env().expect("DATABASE_URL must be set");
        let pool = sf_db::connect(&cfg).await.expect("pool creation failed");
        let store = SessionStore::new(pool, None);

        let ws = Uuid::new_v4();
        let user = Uuid::new_v4();

        let session = store
            .issue(ws, user, Role::Collaborator)
            .await
            .expect("issue failed");

        assert_eq!(session.workspace_id, ws);
        assert_eq!(session.user_id, user);
        assert_eq!(session.role, Role::Collaborator);

        let ctx = store
            .validate(session.token)
            .await
            .expect("validate failed");

        assert_eq!(ctx.workspace_id, ws);
        assert_eq!(ctx.user_id, user);
        assert_eq!(ctx.role, Role::Collaborator);
    }

    /// Integration test: the session table holds no plaintext token.
    ///
    /// The row's only token column is `token_hash`. It holds the SHA-256 of the
    /// token. No column of the row, read as text, contains the token.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL with auth schema migrated"]
    async fn session_table_holds_no_plaintext_token() {
        let cfg = sf_db::DbConfig::from_env().expect("DATABASE_URL must be set");
        let pool = sf_db::connect(&cfg).await.expect("pool creation failed");
        let store = SessionStore::new(pool.clone(), None);

        let session = store
            .issue(Uuid::new_v4(), Uuid::new_v4(), Role::Owner)
            .await
            .expect("issue failed");
        let hash = hash_token(&session.token);

        let columns: Vec<(String,)> = sqlx::query_as(
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = 'auth' AND table_name = 'sessions' ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .expect("columns");
        let columns: Vec<String> = columns.into_iter().map(|c| c.0).collect();
        assert!(columns.contains(&"token_hash".to_string()));
        assert!(
            !columns.contains(&"token".to_string()),
            "no plaintext token column: {columns:?}"
        );

        let (row_text, stored): (String, Vec<u8>) = sqlx::query_as(
            "SELECT s::text, s.token_hash FROM auth.sessions s WHERE s.token_hash = $1",
        )
        .bind(hash.as_slice())
        .fetch_one(&pool)
        .await
        .expect("the row is found by its hash");
        assert_eq!(stored, hash.to_vec());
        let plain = session.token.to_string();
        let plain_hex: String = session
            .token
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(
            !row_text.contains(&plain),
            "row holds the token: {row_text}"
        );
        assert!(
            !row_text.contains(&plain_hex),
            "row holds the token bytes: {row_text}"
        );

        // The token still validates, and a hash presented as a token does not.
        store
            .validate(session.token)
            .await
            .expect("validate failed");
        let forged = Uuid::from_slice(&hash[..16]).unwrap();
        assert!(matches!(
            store.validate(forged).await,
            Err(SessionError::NotFound)
        ));
    }

    /// Integration test: revoked session is rejected by validate.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL with auth schema migrated"]
    async fn revoked_session_is_rejected() {
        let cfg = sf_db::DbConfig::from_env().expect("DATABASE_URL must be set");
        let pool = sf_db::connect(&cfg).await.expect("pool creation failed");
        let store = SessionStore::new(pool, None);

        let ws = Uuid::new_v4();
        let user = Uuid::new_v4();

        let session = store
            .issue(ws, user, Role::Viewer)
            .await
            .expect("issue failed");

        store.revoke(session.token).await.expect("revoke failed");

        let err = store.validate(session.token).await.unwrap_err();
        assert!(matches!(err, SessionError::Revoked));
    }

    /// Integration test: validate sets workspace+role context consumed by RLS.
    ///
    /// Validates that the [`AuthContext`] returned by `validate` carries the
    /// correct `principal_id` format expected by `sf_db::acquire_workspace`.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL with auth schema migrated"]
    async fn validated_session_establishes_expected_context() {
        let cfg = sf_db::DbConfig::from_env().expect("DATABASE_URL must be set");
        let pool = sf_db::connect(&cfg).await.expect("pool creation failed");
        let store = SessionStore::new(pool.clone(), None);

        let ws = Uuid::new_v4();
        let user = Uuid::new_v4();
        let session = store
            .issue(ws, user, Role::Owner)
            .await
            .expect("issue failed");

        let ctx = store
            .validate(session.token)
            .await
            .expect("validate failed");

        // The context principal_id must be the compound workspace/user key.
        let expected_principal = format!("{}/{}", ws, user);
        assert_eq!(ctx.principal_id(), expected_principal);

        // acquire_workspace must accept the principal_id without error.
        let _tx = sf_db::acquire_workspace(&pool, ctx.principal_id())
            .await
            .expect("acquire_workspace failed");
    }
}
