//! Runtime signals — production errors and behavioral signals, keyed by commit id.
//!
//! A deployed app's runtime errors (pod crashes, health failures, unhandled
//! exceptions) and behavioral signals are recorded in `forge.runtime_signals`.
//! Each signal names the git commit id of the deployed change and, when known,
//! the deployment that produced it.
//!
//! sf-db owns the table and this module is its one writer and reader. Sharp
//! created the table as `sharp.runtime_signals`, linked to a Postgres episode
//! row. Sharp keeps no Postgres store now (`crates/sharp/docs/git-backed-design.md`
//! §14), so the seed moved the table into the `forge` schema with its rows
//! (`crates/sf-db/seed/schema.sql`, schema version 4). Rows written before the
//! move keep their `episode_id` and carry no `commit_id`.
//!
//! The gardening loop's intent-to-spec inference step (issue #709) reads a
//! recency-ordered summary through [`fetch_recent_runtime_signals`]. nexum's
//! runtime-signal projection (issue #708) reads one signal through [`find`].
//! Neither links the `sharp` crate.
//!
//! # Canonical docs
//!
//! - `docs/architecture.md` §Daemon Lifecycle — runtime-signal ingestion.
//! - `docs/adr-schema-boundary.md` — sf-db owns the `forge` schema.
//! - `docs/prd.md` US6 — Steerer intent inferred from real usage.

use chrono::{DateTime, Utc};
use serde_json::Value as Json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Error type for runtime-signal operations.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSignalError {
    /// A database error from sqlx (other than a missing table on read).
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    /// The commit id is not a full hex git object id (40 or 64 hex digits).
    #[error("invalid commit id {0:?}: expected 40 or 64 hex digits")]
    InvalidCommitId(String),
}

/// The kind of runtime signal captured from the deployed application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    /// An unhandled application error (exception, panic, HTTP 5xx spike).
    Error,
    /// A container or process crash (OOMKilled, CrashLoopBackOff, segfault).
    Crash,
    /// A health-probe failure (`/healthz` returned non-200 or timed out).
    HealthFailure,
    /// A behavioral anomaly that is not strictly an error (latency spike,
    /// unexpected output, degraded throughput).
    Behavior,
}

impl SignalKind {
    /// Canonical string stored in `signal_kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            SignalKind::Error => "error",
            SignalKind::Crash => "crash",
            SignalKind::HealthFailure => "health_failure",
            SignalKind::Behavior => "behavior",
        }
    }

    /// Parse the stored string. `None` for a value this build does not know.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "error" => Some(SignalKind::Error),
            "crash" => Some(SignalKind::Crash),
            "health_failure" => Some(SignalKind::HealthFailure),
            "behavior" => Some(SignalKind::Behavior),
            _ => None,
        }
    }
}

/// One row of `forge.runtime_signals`.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeSignal {
    /// Primary key.
    pub id: Uuid,
    /// The workspace (tenant) that produced this signal (#708).
    pub workspace_id: Uuid,
    /// Hex git commit id of the deployed change. `None` only on a row written
    /// before the table moved out of the `sharp` schema.
    pub commit_id: Option<String>,
    /// The Postgres episode an older row was linked to. New rows carry `None`.
    pub episode_id: Option<Uuid>,
    /// Opaque deployment identifier. `None` when the deployment is unknown.
    pub deployment_id: Option<String>,
    /// Category of signal (`error`, `crash`, `health_failure`, `behavior`).
    pub signal_kind: String,
    /// Where the signal came from (e.g. `"pod/api-server"`, `"healthz"`).
    pub source: String,
    /// Raw error message, log line, or behavioral description.
    pub message: String,
    /// Structured context (stack traces, labels, k8s metadata).
    pub payload: Json,
    /// Wall-clock time the signal was recorded.
    pub recorded_at: DateTime<Utc>,
}

/// What a caller supplies to [`record`].
#[derive(Debug, Clone)]
pub struct NewRuntimeSignal<'a> {
    /// The tenant that produced the signal.
    pub workspace_id: Uuid,
    /// Hex git commit id of the deployed change.
    pub commit_id: &'a str,
    /// Opaque deployment identifier; `None` if unknown.
    pub deployment_id: Option<&'a str>,
    /// Category of signal.
    pub kind: SignalKind,
    /// Where the signal came from.
    pub source: &'a str,
    /// Raw error message or behavioral description.
    pub message: &'a str,
    /// Structured context.
    pub payload: Json,
}

/// A compact, read-only view of one signal: the fields the inference step
/// renders into its agent prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSignalSummary {
    /// Primary key of the signal row.
    pub id: Uuid,
    /// Category of signal (`error`, `crash`, `health_failure`, `behavior`).
    pub signal_kind: String,
    /// Where the signal came from (e.g. `"pod/api-server"`, `"healthz"`).
    pub source: String,
    /// Raw error message, log line, or behavioral description.
    pub message: String,
    /// Wall-clock time the signal was recorded.
    pub recorded_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, workspace_id, commit_id, episode_id, deployment_id, signal_kind, \
                       source, message, payload, recorded_at";

/// A full hex git object id: SHA-1 (40) or SHA-256 (64), lowercase or not.
pub fn is_commit_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn row_to_signal(r: &sqlx::postgres::PgRow) -> Result<RuntimeSignal, sqlx::Error> {
    Ok(RuntimeSignal {
        id: r.try_get("id")?,
        workspace_id: r.try_get("workspace_id")?,
        commit_id: r.try_get("commit_id")?,
        episode_id: r.try_get("episode_id")?,
        deployment_id: r.try_get("deployment_id")?,
        signal_kind: r.try_get("signal_kind")?,
        source: r.try_get("source")?,
        message: r.try_get("message")?,
        payload: r.try_get("payload")?,
        recorded_at: r.try_get("recorded_at")?,
    })
}

/// Record one runtime signal against the commit of the deployed change.
///
/// The commit id is stored lowercase.
///
/// # Errors
///
/// - [`RuntimeSignalError::InvalidCommitId`] when `commit_id` is not 40 or 64
///   hex digits. Nothing is written.
/// - [`RuntimeSignalError::Database`] on a database error, including an
///   unknown `workspace_id` (foreign key).
pub async fn record(
    pool: &PgPool,
    signal: NewRuntimeSignal<'_>,
) -> Result<RuntimeSignal, RuntimeSignalError> {
    if !is_commit_id(signal.commit_id) {
        return Err(RuntimeSignalError::InvalidCommitId(
            signal.commit_id.to_string(),
        ));
    }
    let row = sqlx::query(&format!(
        "INSERT INTO forge.runtime_signals \
             (workspace_id, commit_id, deployment_id, signal_kind, source, message, payload) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING {COLUMNS}"
    ))
    .bind(signal.workspace_id)
    .bind(signal.commit_id.to_ascii_lowercase())
    .bind(signal.deployment_id)
    .bind(signal.kind.as_str())
    .bind(signal.source)
    .bind(signal.message)
    .bind(&signal.payload)
    .fetch_one(pool)
    .await?;
    Ok(row_to_signal(&row)?)
}

/// One signal by id, or `None` when there is no such row.
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<RuntimeSignal>, RuntimeSignalError> {
    let row = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM forge.runtime_signals WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_signal).transpose()?)
}

/// Every signal recorded against `commit_id`, oldest first.
///
/// # Errors
///
/// [`RuntimeSignalError::InvalidCommitId`] when `commit_id` is not a full hex
/// object id.
pub async fn query_by_commit(
    pool: &PgPool,
    commit_id: &str,
) -> Result<Vec<RuntimeSignal>, RuntimeSignalError> {
    if !is_commit_id(commit_id) {
        return Err(RuntimeSignalError::InvalidCommitId(commit_id.to_string()));
    }
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM forge.runtime_signals \
         WHERE commit_id = $1 ORDER BY recorded_at ASC, id ASC"
    ))
    .bind(commit_id.to_ascii_lowercase())
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_signal).collect::<Result<_, _>>()?)
}

/// Every signal linked to a deployment, oldest first: a post-deploy timeline.
pub async fn query_by_deployment(
    pool: &PgPool,
    deployment_id: &str,
) -> Result<Vec<RuntimeSignal>, RuntimeSignalError> {
    let rows = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM forge.runtime_signals \
         WHERE deployment_id = $1 ORDER BY recorded_at ASC, id ASC"
    ))
    .bind(deployment_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_signal).collect::<Result<_, _>>()?)
}

/// Fetch the most recent runtime signals across all commits and deployments.
///
/// Returns up to `limit` rows ordered by `recorded_at` **descending** (newest
/// first), the natural order for "what has the software been doing lately?".
///
/// # Graceful degradation
///
/// If `forge.runtime_signals` does not exist yet (an unseeded substrate), this
/// returns `Ok(vec![])` instead of an error, so the loop step no-ops.
///
/// # Errors
///
/// Returns [`RuntimeSignalError::Database`] on any Postgres error other than a
/// missing `runtime_signals` table.
pub async fn fetch_recent_runtime_signals(
    pool: &PgPool,
    limit: i64,
) -> Result<Vec<RuntimeSignalSummary>, RuntimeSignalError> {
    let result = sqlx::query_as::<_, (Uuid, String, String, String, DateTime<Utc>)>(
        "SELECT id, signal_kind, source, message, recorded_at \
         FROM forge.runtime_signals \
         ORDER BY recorded_at DESC \
         LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await;

    match result {
        Ok(rows) => Ok(rows
            .into_iter()
            .map(
                |(id, signal_kind, source, message, recorded_at)| RuntimeSignalSummary {
                    id,
                    signal_kind,
                    source,
                    message,
                    recorded_at,
                },
            )
            .collect()),
        Err(e) => {
            // "relation does not exist" means an unseeded substrate: no signals yet.
            let msg = e.to_string();
            if msg.contains("runtime_signals") && msg.contains("does not exist") {
                Ok(Vec::new())
            } else {
                Err(RuntimeSignalError::Database(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_kind_roundtrip() {
        for (kind, s) in [
            (SignalKind::Error, "error"),
            (SignalKind::Crash, "crash"),
            (SignalKind::HealthFailure, "health_failure"),
            (SignalKind::Behavior, "behavior"),
        ] {
            assert_eq!(kind.as_str(), s);
            assert_eq!(SignalKind::parse(s), Some(kind));
        }
    }

    #[test]
    fn signal_kind_unknown_returns_none() {
        assert!(SignalKind::parse("unknown_kind").is_none());
    }

    #[test]
    fn commit_ids_are_full_hex_object_ids() {
        assert!(is_commit_id(&"a".repeat(40)));
        assert!(is_commit_id(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_commit_id(&"a".repeat(39)));
        assert!(!is_commit_id(&"a".repeat(41)));
        assert!(!is_commit_id(&format!("{}g", "a".repeat(39))));
        assert!(!is_commit_id("HEAD"));
        assert!(!is_commit_id(""));
    }
}
