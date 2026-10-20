//! Auth routes — session revoke, and refusal of unauthenticated issuance.
//!
//! These routes are **public** (no auth middleware).
//!
//! | Method | Path                         | Description                          |
//! |--------|------------------------------|--------------------------------------|
//! | POST   | `/api/auth/session`          | Refused with `403`                   |
//! | DELETE | `/api/auth/session/{token}`  | Revoke an existing session token     |
//! | GET    | `/api/auth/health`           | Liveness probe (no auth required)    |
//! | POST   | `/api/auth/register`         | Refused with `403`                   |
//!
//! # No HTTP login path
//!
//! The HTTP API has no way to verify a credential. There is no password store
//! and no passkey ceremony behind it. The two issuing routes once minted a
//! session for any caller, with any workspace and role. They now refuse every
//! request with `403 Forbidden`. They read no body. They touch no database.
//!
//! A session is issued only by an operator on the host, with
//! `superfield session issue <ws-id> <uid> <role>`. That command needs the
//! database credential, which is the verified credential here. A real login
//! path belongs to the planned move onto melt-auth.
//!
//! Revoke stays public. Holding the token is the proof needed to revoke it.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::json;
use uuid::Uuid;

use crate::state::AppState;

/// The refusal both issuing routes return.
const NO_LOGIN_PATH: &str = "Session issuance over HTTP is disabled. The API cannot verify a \
     credential. An operator issues sessions with `superfield session issue`.";

fn refuse_issuance() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({"error": NO_LOGIN_PATH}))).into_response()
}

/// `GET /api/auth/health` — liveness probe.
///
/// Always returns `200 OK` with `{"status":"ok"}`.
pub async fn health() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

/// `POST /api/auth/session` — refused.
///
/// Always `403 Forbidden`. See the module docs: the HTTP API has no login path.
pub async fn issue_session() -> Response {
    refuse_issuance()
}

/// `DELETE /api/auth/session/{token}` — revoke an existing session.
///
/// Idempotent — revokes the session if it exists and returns `204 No Content`.
pub async fn revoke_session(
    State(state): State<AppState>,
    Path(token_str): Path<String>,
) -> impl IntoResponse {
    let token = match token_str.parse::<Uuid>() {
        Ok(t) => t,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid token format"})),
            )
                .into_response()
        }
    };

    match state.session_store().revoke(token).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /api/auth/register` — refused.
///
/// Always `403 Forbidden`. It once created a workspace Owner for any caller,
/// with no password check. See the module docs: the HTTP API has no login path.
pub async fn register() -> Response {
    refuse_issuance()
}

/// Build the public auth router (no middleware — callers must NOT wrap this in
/// the auth middleware layer).
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/auth/health", get(health))
        .route("/api/auth/session", post(issue_session))
        .route("/api/auth/session/{token}", delete(revoke_session))
        .route("/api/auth/register", post(register))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use super::router;
    use crate::state::AppState;

    /// A pool that never dials Postgres. The refusals must not need one.
    fn offline_router() -> axum::Router {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://localhost/placeholder")
            .expect("lazy pool");
        let store = sf_auth::SessionStore::new(pool.clone(), Some(3600));
        router(AppState::new(pool, store))
    }

    async fn post(path: &str, body: &str, token: Option<&str>) -> StatusCode {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("x-session-token", t);
        }
        let req = req.body(Body::from(body.to_owned())).unwrap();
        offline_router().oneshot(req).await.unwrap().status()
    }

    /// An unauthenticated caller cannot mint a session for any workspace or role.
    #[tokio::test]
    async fn unauthenticated_session_issue_is_refused() {
        let body = format!(
            r#"{{"workspace_id":"{}","user_id":"{}","role":"owner"}}"#,
            Uuid::new_v4(),
            Uuid::new_v4()
        );
        assert_eq!(
            post("/api/auth/session", &body, None).await,
            StatusCode::FORBIDDEN
        );
        // A malformed body is refused the same way. The route reads no body.
        assert_eq!(
            post("/api/auth/session", "{}", None).await,
            StatusCode::FORBIDDEN
        );
    }

    /// An unauthenticated caller cannot register an Owner.
    #[tokio::test]
    async fn unauthenticated_register_is_refused() {
        let body = r#"{"username":"mallory","password":"anything"}"#;
        assert_eq!(
            post("/api/auth/register", body, None).await,
            StatusCode::FORBIDDEN
        );
    }

    /// A token in the request does not unlock issuance either. Nothing here
    /// can verify a credential, so the refusal is unconditional.
    #[tokio::test]
    async fn issuance_is_refused_even_with_a_token_header() {
        let token = Uuid::new_v4().to_string();
        let body = format!(
            r#"{{"workspace_id":"{}","user_id":"{}","role":"admin"}}"#,
            Uuid::new_v4(),
            Uuid::new_v4()
        );
        assert_eq!(
            post("/api/auth/session", &body, Some(&token)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(
                "/api/auth/register",
                r#"{"username":"a","password":"b"}"#,
                Some(&token)
            )
            .await,
            StatusCode::FORBIDDEN
        );
    }
}
