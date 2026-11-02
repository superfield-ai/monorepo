//! The runtime-signal read nexum's projection needs.
//!
//! The table `forge.runtime_signals` belongs to the appliance schema. nexum reads one signal by id and
//! nothing else: the projection joins it to a deployment (`runtime_signal_projection`). nexum owns this read so
//! it does not link the deprecated `sf-db` crate. Rows are written by whatever deploys the app, never by nexum.

use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Error from reading a runtime signal.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSignalError {
    /// A database error from sqlx.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// One `forge.runtime_signals` row, less the columns the projection ignores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSignal {
    /// Primary key.
    pub id: Uuid,
    /// The workspace (tenant) that produced the signal.
    pub workspace_id: Uuid,
    /// Hex git commit id of the deployed change, or `None` on a row written before commits keyed signals.
    pub commit_id: Option<String>,
    /// Opaque deployment identifier, or `None` when the deployment is unknown.
    pub deployment_id: Option<String>,
    /// Category of signal (`error`, `crash`, `health_failure`, `behavior`).
    pub signal_kind: String,
    /// Where the signal came from.
    pub source: String,
    /// Raw error message or behavioral description.
    pub message: String,
    /// Structured context.
    pub payload: serde_json::Value,
}

/// One signal by id, or `None` when there is no such row.
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<RuntimeSignal>, RuntimeSignalError> {
    let row = sqlx::query(
        "SELECT id, workspace_id, commit_id, deployment_id, signal_kind, source, message, payload \
         FROM forge.runtime_signals WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| {
        Ok(RuntimeSignal {
            id: r.try_get("id")?,
            workspace_id: r.try_get("workspace_id")?,
            commit_id: r.try_get("commit_id")?,
            deployment_id: r.try_get("deployment_id")?,
            signal_kind: r.try_get("signal_kind")?,
            source: r.try_get("source")?,
            message: r.try_get("message")?,
            payload: r.try_get("payload")?,
        })
    })
    .transpose()
}
