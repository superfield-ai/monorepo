//! Runbook state in Postgres, through `melt-pg` (design: docs/design/runbooks.md, "Where runbook state lives").
//!
//! - [`PgStore`] keeps the sealed receipts and attestations in `runbook_records`. The seal is the same as the file
//!   store's, so a row edited or moved to another key does not open.
//! - [`PgEventSink`] appends each engine event to `runbook_events`, exactly as written. That table is the audit record.
//! - [`EpisodesSink`] writes each event to anomaly's `episodes.logs` through `melt-telemetry`, so runbook events
//!   join app spans and logs in one query. Every event of one upgrade shares one trace id, made from the runbook and
//!   the digest, so the nodes of ci, stage, and prod all write into one trace.
//!
//! The two tables are framework tables in Melt's master seed (`melt_data::schema::APP_DDL`). The `episodes` schema
//! is applied by `melt_telemetry::store::apply`. Nothing here creates a table: [`check_schema`] refuses a database
//! that was not seeded.

use crate::engine::EventSink;
use crate::store::{check_key, open, seal, Record, RecordKind, RecordStore, StoreError};
use melt_cred::kms::Kms;
use melt_pg::{PgError, Pool};
use melt_telemetry::model::{LogRow, Row};
use melt_telemetry::store::Store as Episodes;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

/// How long to wait for a pooled connection.
const WAIT: Duration = Duration::from_secs(10);

/// The service name on every `episodes` row this crate writes.
pub const SERVICE: &str = "melt-runbook";

fn db(e: PgError) -> StoreError {
    StoreError::Db(e.to_string())
}

/// Refuse a database that lacks the runbook tables or the `episodes` log table. The seed creates the first two, and
/// `melt_telemetry::store::apply` creates the third. The runbook command never creates them itself.
pub fn check_schema(pool: &Pool) -> Result<(), String> {
    let mut c = pool
        .get(WAIT)
        .map_err(|e| format!("cannot reach the runbook database: {e}"))?;
    let rows = c
        .query(
            "select r::text from unnest(array['runbook_records', 'runbook_events', 'episodes.logs']) as r \
             where to_regclass(r) is null",
            &[],
        )
        .map_err(|e| format!("cannot read the runbook database: {e}"))?;
    let missing: Vec<String> = rows.rows.into_iter().filter_map(|r| r[0].clone()).collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the runbook database has no {}: run the schema migration (`melt migrate schema`) and apply the episodes schema first",
            missing.join(", ")
        ))
    }
}

/// Sealed records in `runbook_records`. `pool` connects as a role that may read and write that table.
pub struct PgStore {
    pool: Pool,
    kms: Arc<Kms>,
}

impl PgStore {
    pub fn new(pool: Pool, kms: Arc<Kms>) -> PgStore {
        PgStore { pool, kms }
    }
}

fn place(kind: RecordKind, runbook: &str, digest: &str, step: &str) -> String {
    format!(
        "runbook_records ({}, {runbook}, {digest}, {step})",
        kind.name()
    )
}

impl RecordStore for PgStore {
    fn put(&self, r: &Record) -> Result<(), StoreError> {
        check_key(&r.runbook, &r.digest, &r.step)?;
        let sealed = seal(&self.kms, r)?;
        let created = r.created_at.to_string();
        let expires = r.expires_at.map(|e| e.to_string());
        let mut c = self.pool.get(WAIT).map_err(db)?;
        c.query(
            "insert into runbook_records (kind, runbook, digest, step, sealed, created_at, expires_at, node, who) \
             values ($1, $2, $3, $4, $5, $6::bigint, $7::bigint, $8, $9) \
             on conflict (kind, runbook, digest, step) do update set sealed = excluded.sealed, \
             created_at = excluded.created_at, expires_at = excluded.expires_at, node = excluded.node, \
             who = excluded.who, written_at = now()",
            &[
                Some(r.kind.name()),
                Some(&r.runbook),
                Some(&r.digest),
                Some(&r.step),
                Some(&sealed),
                Some(&created),
                expires.as_deref(),
                Some(&r.node),
                r.who.as_deref(),
            ],
        )
        .map_err(db)?;
        Ok(())
    }

    fn get(
        &self,
        kind: RecordKind,
        runbook: &str,
        digest: &str,
        step: &str,
    ) -> Result<Option<Record>, StoreError> {
        check_key(runbook, digest, step)?;
        let mut c = self.pool.get(WAIT).map_err(db)?;
        let rows = c
            .query(
                "select sealed from runbook_records where kind = $1 and runbook = $2 and digest = $3 and step = $4",
                &[Some(kind.name()), Some(runbook), Some(digest), Some(step)],
            )
            .map_err(db)?;
        let Some(row) = rows.rows.first() else {
            return Ok(None);
        };
        let where_ = place(kind, runbook, digest, step);
        let sealed = row[0]
            .as_deref()
            .ok_or_else(|| StoreError::Tampered(where_.clone()))?;
        open(&self.kms, kind, runbook, digest, step, sealed, &where_).map(Some)
    }

    fn remove(
        &self,
        kind: RecordKind,
        runbook: &str,
        digest: &str,
        step: &str,
    ) -> Result<(), StoreError> {
        check_key(runbook, digest, step)?;
        let mut c = self.pool.get(WAIT).map_err(db)?;
        c.query(
            "delete from runbook_records where kind = $1 and runbook = $2 and digest = $3 and step = $4",
            &[Some(kind.name()), Some(runbook), Some(digest), Some(step)],
        )
        .map_err(db)?;
        Ok(())
    }

    fn is_approval_used(&self, approval_id: &str) -> Result<bool, StoreError> {
        crate::store::safe(approval_id, "approval_id has invalid characters")?;
        let mut c = self.pool.get(WAIT).map_err(db)?;
        let rows = c
            .query(
                "select 1 from runbook_events where body->>'approval_id' = $1 limit 1",
                &[Some(approval_id)],
            )
            .map_err(db)?;
        Ok(!rows.rows.is_empty())
    }

    fn record_approval(&self, _approval_id: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

fn text<'v>(event: &'v Value, key: &str) -> Option<&'v str> {
    event.get(key).and_then(Value::as_str)
}

/// Appends each event to `runbook_events`, unchanged. `pool` connects as a role that may insert there.
pub struct PgEventSink {
    pool: Pool,
}

impl PgEventSink {
    pub fn new(pool: Pool) -> PgEventSink {
        PgEventSink { pool }
    }
}

impl EventSink for PgEventSink {
    fn emit(&mut self, event: &Value) -> Result<(), String> {
        let ts = event
            .get("ts")
            .and_then(Value::as_u64)
            .ok_or("an event needs a ts")?
            .to_string();
        let body = event.to_string();
        let mut c = self.pool.get(WAIT).map_err(|e| e.to_string())?;
        c.query(
            "insert into runbook_events (ts, event, runbook, digest, step, outcome, body) \
             values ($1::bigint, $2, $3, $4, $5, $6, $7::jsonb)",
            &[
                Some(&ts),
                Some(text(event, "event").ok_or("an event needs a kind")?),
                Some(text(event, "runbook").ok_or("an event needs a runbook")?),
                Some(text(event, "digest").ok_or("an event needs a digest")?),
                Some(text(event, "step").ok_or("an event needs a step")?),
                text(event, "outcome"),
                Some(&body),
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// The trace id every event of one upgrade shares: the first 32 hex characters of a hash of the runbook and the
/// digest. Every node computes the same id, so one trace holds the whole ci, stage, and prod run.
pub fn trace_id(runbook: &str, digest: &str) -> String {
    let mut hash = Sha256::new();
    for part in [runbook, digest] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let id = hex[..32].to_string();
    // An all-zero id is invalid in OTLP. A hash prefix of 128 zero bits will not happen, but stay valid if it does.
    if id.bytes().all(|b| b == b'0') {
        "0".repeat(31) + "1"
    } else {
        id
    }
}

/// The `episodes.logs` row for one engine event. Failures and refusals are errors, a rollback start is a warning,
/// everything else is information. The attributes are the event itself.
pub fn log_row(event: &Value) -> Result<LogRow, String> {
    let ts = event
        .get("ts")
        .and_then(Value::as_u64)
        .ok_or("an event needs a ts")?;
    let kind = text(event, "event").ok_or("an event needs a kind")?;
    let runbook = text(event, "runbook").ok_or("an event needs a runbook")?;
    let digest = text(event, "digest").ok_or("an event needs a digest")?;
    let step = text(event, "step").unwrap_or("");
    let outcome = text(event, "outcome");
    let (severity_number, severity_text) = match (kind, outcome) {
        (_, Some("failed" | "refused")) | ("refused", _) => (17, "ERROR"),
        ("rollback:start", _) => (13, "WARN"),
        _ => (9, "INFO"),
    };
    let body = match outcome {
        Some(o) => format!("runbook {kind} {step} {o}"),
        None => format!("runbook {kind} {step}"),
    };
    let time_unix_nano = i64::try_from(ts)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .ok_or("the event time is out of range")?;
    Ok(LogRow {
        time_unix_nano,
        severity_number,
        severity_text: severity_text.into(),
        body,
        trace_id: Some(trace_id(runbook, digest)),
        span_id: None,
        attributes: event.clone(),
        resource: json!({"service.name": SERVICE, "melt.tier": "infra"}),
    })
}

/// Writes each event to `episodes.logs`. `pool` connects as a role with the `episodes` grants.
pub struct EpisodesSink {
    store: Episodes,
}

impl EpisodesSink {
    pub fn new(pool: Pool) -> EpisodesSink {
        EpisodesSink {
            store: Episodes::new(pool),
        }
    }
}

impl EventSink for EpisodesSink {
    fn emit(&mut self, event: &Value) -> Result<(), String> {
        let row = log_row(event)?;
        let (written, rejected) = self
            .store
            .write(&[Row::Log(row)])
            .map_err(|e| format!("episodes: {e}"))?;
        if written.logs != 1 || rejected != 0 {
            return Err(format!(
                "episodes kept {} of 1 event ({rejected} rejected)",
                written.logs
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, outcome: Option<&str>) -> Value {
        json!({"ts": 1_800_000_000u64, "event": kind, "runbook": "app-upgrade", "digest": "sha256:aa",
               "step": "ci:rehearse", "outcome": outcome})
    }

    #[test]
    fn one_upgrade_is_one_trace_and_another_digest_is_another() {
        let a = trace_id("app-upgrade", "sha256:aa");
        assert_eq!(a, trace_id("app-upgrade", "sha256:aa"));
        assert_ne!(a, trace_id("app-upgrade", "sha256:bb"));
        assert_ne!(
            trace_id("ab", "c"),
            trace_id("a", "bc"),
            "parts are length-prefixed"
        );
        assert_eq!(a.len(), 32);
        assert!(a
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn a_log_row_is_valid_otlp_with_the_event_as_attributes() {
        let row = log_row(&event("step:end", Some("passed"))).unwrap();
        assert!(Row::Log(row.clone()).validate().is_ok());
        assert_eq!(row.time_unix_nano, 1_800_000_000 * 1_000_000_000);
        assert_eq!(row.body, "runbook step:end ci:rehearse passed");
        assert_eq!(row.attributes["step"], "ci:rehearse");
        assert_eq!(row.resource["service.name"], SERVICE);
        assert_eq!(row.trace_id, Some(trace_id("app-upgrade", "sha256:aa")));
    }

    #[test]
    fn failures_and_refusals_are_errors_and_a_rollback_is_a_warning() {
        let sev = |k: &str, o: Option<&str>| log_row(&event(k, o)).unwrap().severity_text;
        assert_eq!(sev("step:end", Some("failed")), "ERROR");
        assert_eq!(sev("refused", Some("refused")), "ERROR");
        assert_eq!(sev("refused", None), "ERROR");
        assert_eq!(sev("rollback:start", None), "WARN");
        assert_eq!(sev("step:start", None), "INFO");
        assert_eq!(sev("attest", Some("attested")), "INFO");
    }

    #[test]
    fn an_event_without_its_key_fields_is_refused() {
        for key in ["ts", "event", "runbook", "digest"] {
            let mut e = event("step:start", None);
            e.as_object_mut().unwrap().remove(key);
            assert!(log_row(&e).is_err(), "{key}");
        }
        let mut e = event("step:start", None);
        e["ts"] = json!(u64::MAX);
        assert!(
            log_row(&e).is_err(),
            "a time past i64 nanoseconds is refused"
        );
    }
}
