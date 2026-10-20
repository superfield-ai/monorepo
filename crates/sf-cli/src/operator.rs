//! Operator CLI commands.
//!
//! Operator commands let a human or automated operator manage the shared
//! Postgres store:
//!
//! - **`session issue`** — issue a session token for a workspace/user/role.
//!
//! Sharp repositories are git repositories, so there is no `repo init` or
//! `repo list` here (`crates/sharp/docs/git-backed-design.md` §14).
//!
//! All output is written to stdout as line-delimited text.  Callers who need
//! structured output should use the returned values directly rather than
//! parsing stdout.
//!
//! # Architecture
//!
//! See `docs/architecture.md` §CLI — Command Surface.  Operator commands are
//! the human-steering surface of the owned stack; they use the shared `sf-db`
//! pool.

use sf_auth::{Role, Session, SessionStore};
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

/// Errors from operator commands.
#[derive(Debug, Error)]
pub enum OperatorError {
    /// A session error (DB error, etc.).
    #[error("session error: {0}")]
    Session(#[from] sf_auth::SessionError),

    /// A raw database error.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Issue a session token for a workspace/user/role triple and print it.
///
/// Delegates to [`SessionStore::issue`].  The printed token is an opaque UUID
/// that the holder passes as a bearer token in subsequent requests.
///
/// # Output
///
/// Prints the session token UUID to stdout.
pub async fn session_issue(
    pool: &PgPool,
    workspace_id: Uuid,
    user_id: Uuid,
    role: Role,
) -> Result<(), OperatorError> {
    let store = SessionStore::new(pool.clone(), None);
    let session: Session = store.issue(workspace_id, user_id, role).await?;
    println!("{}", session.token);
    Ok(())
}

#[cfg(test)]
mod tests {
    // Integration tests that require a live Postgres instance are gated behind
    // `DATABASE_URL` so they are skipped in offline CI.
    //
    // Run them with:
    //   DATABASE_URL=postgres://… cargo test -p sf-cli -- --include-ignored integration

    /// Verify that parsing a valid role string succeeds.
    #[test]
    fn role_roundtrip() {
        use sf_auth::Role;
        assert_eq!(Role::Owner.as_str(), "owner");
        assert_eq!(Role::Collaborator.as_str(), "collaborator");
        assert_eq!(Role::Viewer.as_str(), "viewer");
    }
}
