//! The `episodes` schema and batch writes (blueprint OBS-C-002, OBS-D-001, OBS-T-007).
//!
//! Tables use OTLP column names. Rows are scrubbed before they are written. Span inserts are idempotent
//! on `(tenant, trace_id, span_id)`, so a retried batch cannot duplicate spans.
//!
//! Every row carries a `tenant` column, copied from the [`TENANT_KEY`] resource attribute. Rows an app writes
//! about itself carry the empty tenant. Rows a collector receives carry the tenant its credential names, so
//! one database can hold the telemetry of many tenants and each can be queried and pruned on its own.
//!
//! The DDL is one idempotent program: `CREATE ... IF NOT EXISTS` for new databases and
//! `ADD COLUMN IF NOT EXISTS` so a database created before the tenant column converges to the same schema. A
//! guarded block swaps the legacy `(trace_id, span_id)` primary key for one that starts with the tenant, so two
//! tenants can store the same OTLP ids and a retry inside one tenant still deduplicates.
//!
//! `episodes.analysis_cursor` holds one row per named [analysis](crate::analysis) run: the key
//! `(last_unix_nano, last_tenant, last_trace_id, last_span_id)` of the last span it counted, in span end order.
//! The tenant is in the key because two tenants may hold identical ids and end times. The `spans_end_tenant_key`
//! index serves that keyset scan. A cursor row from before the tenant joined the key converges with the empty
//! tenant: the seed rewrites no row, so a run counts again only the spans at that one end instant.

use crate::model::{series_key, LogRow, MetricRow, Row, SpanRow, TENANT_KEY};
use crate::rollup::{self, Pending};
use crate::scrub::scrub_row;
use std::fmt;
use std::time::Duration;

/// A failed statement. `sqlstate` is the five character SQLSTATE when the server gave one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub sqlstate: Option<String>,
    pub message: String,
}

impl StoreError {
    pub fn new(sqlstate: Option<String>, message: impl Into<String>) -> StoreError {
        StoreError {
            sqlstate,
            message: message.into(),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.sqlstate {
            Some(code) => write!(f, "{code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for StoreError {}

/// One database session. The caller owns the driver and maps its errors to [`StoreError`].
pub trait Session {
    /// Run statements that take no parameters.
    fn execute(&mut self, sql: &str) -> Result<(), StoreError>;
    /// Run one statement with text parameters. Returns the rows affected.
    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError>;
    /// Run one query with text parameters and return every row, each column as text (`NULL` as `None`).
    /// The SQL this crate issues casts every column to text, so a driver returns column text verbatim.
    /// A driver that cannot read rows keeps the default, and the analysis cursor fails closed on it.
    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        let _ = (sql, params);
        Err(StoreError::new(
            None,
            "this database driver does not support queries",
        ))
    }
}

/// A source of sessions, normally a connection pool that connects as the app role.
pub trait Database: Send {
    /// Wait up to `wait` for a session.
    fn session(&self, wait: Duration) -> Result<Box<dyn Session + '_>, StoreError>;
}

/// The identifier contained a NUL byte.
#[derive(Debug, PartialEq, Eq)]
pub struct NulByte;

/// Quote an identifier the way libpq's `PQescapeIdentifier` does.
fn quote_ident(s: &str) -> Result<String, NulByte> {
    if s.contains('\0') {
        return Err(NulByte);
    }
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

/// Layer-two DDL for the `episodes` schema. Run as the admin, then call [`grant_sql`] for the app role.
pub const EPISODES_DDL: &[&str] = &[
    "CREATE SCHEMA IF NOT EXISTS episodes",
    "CREATE TABLE IF NOT EXISTS episodes.spans (
        trace_id           TEXT NOT NULL,
        span_id            TEXT NOT NULL,
        parent_span_id     TEXT,
        name               TEXT NOT NULL,
        kind               SMALLINT NOT NULL DEFAULT 0,
        start_unix_nano    BIGINT NOT NULL,
        end_unix_nano      BIGINT NOT NULL,
        status_code        SMALLINT NOT NULL DEFAULT 0,
        status_message     TEXT,
        attributes         JSONB NOT NULL DEFAULT '{}',
        resource           JSONB NOT NULL DEFAULT '{}',
        events             JSONB NOT NULL DEFAULT '[]',
        tenant             TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (tenant, trace_id, span_id)
    )",
    "ALTER TABLE episodes.spans ADD COLUMN IF NOT EXISTS tenant TEXT NOT NULL DEFAULT ''",
    // A database created before the tenant joined the key holds the primary key (trace_id, span_id). Swap it for
    // (tenant, trace_id, span_id) in one statement. The test for this block is `ddl_key_swap_is_the_only_drop`.
    // Rows are not read or rewritten: the stamped tenant column already holds each row's tenant.
    "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conrelid = 'episodes.spans'::regclass AND c.contype = 'p' AND array_length(c.conkey, 1) = 2) THEN ALTER TABLE episodes.spans DROP CONSTRAINT spans_pkey; ALTER TABLE episodes.spans ADD PRIMARY KEY (tenant, trace_id, span_id); END IF; END $$",
    "CREATE INDEX IF NOT EXISTS spans_status_error ON episodes.spans (start_unix_nano) WHERE status_code = 2",
    "CREATE INDEX IF NOT EXISTS spans_start ON episodes.spans (start_unix_nano)",
    "CREATE INDEX IF NOT EXISTS spans_tenant_start ON episodes.spans (tenant, start_unix_nano)",
    "CREATE TABLE IF NOT EXISTS episodes.logs (
        id                BIGSERIAL PRIMARY KEY,
        time_unix_nano    BIGINT NOT NULL,
        severity_number   SMALLINT NOT NULL,
        severity_text     TEXT NOT NULL,
        body              TEXT NOT NULL,
        trace_id          TEXT,
        span_id           TEXT,
        attributes        JSONB NOT NULL DEFAULT '{}',
        resource          JSONB NOT NULL DEFAULT '{}',
        tenant            TEXT NOT NULL DEFAULT ''
    )",
    "ALTER TABLE episodes.logs ADD COLUMN IF NOT EXISTS tenant TEXT NOT NULL DEFAULT ''",
    "CREATE INDEX IF NOT EXISTS logs_trace ON episodes.logs (trace_id) WHERE trace_id IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS logs_time ON episodes.logs (time_unix_nano)",
    "CREATE INDEX IF NOT EXISTS logs_tenant_time ON episodes.logs (tenant, time_unix_nano)",
    "CREATE INDEX IF NOT EXISTS spans_end_key ON episodes.spans (end_unix_nano, trace_id, span_id)",
    "CREATE INDEX IF NOT EXISTS spans_end_tenant_key ON episodes.spans (end_unix_nano, tenant, trace_id, span_id)",
    "CREATE TABLE IF NOT EXISTS episodes.analysis_cursor (
        name            TEXT PRIMARY KEY,
        last_unix_nano  BIGINT NOT NULL,
        last_tenant     TEXT NOT NULL DEFAULT '',
        last_trace_id   TEXT NOT NULL DEFAULT '',
        last_span_id    TEXT NOT NULL DEFAULT '',
        updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "ALTER TABLE episodes.analysis_cursor ADD COLUMN IF NOT EXISTS last_tenant TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE episodes.analysis_cursor ADD COLUMN IF NOT EXISTS last_trace_id TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE episodes.analysis_cursor ADD COLUMN IF NOT EXISTS last_span_id TEXT NOT NULL DEFAULT ''",
    "CREATE TABLE IF NOT EXISTS episodes.error_rollups (
        bucket_min   BIGINT NOT NULL,
        fingerprint  TEXT NOT NULL,
        overflow     BOOLEAN NOT NULL DEFAULT false,
        service      TEXT NOT NULL DEFAULT '',
        version      TEXT NOT NULL DEFAULT '',
        deployment   TEXT NOT NULL DEFAULT '',
        host         TEXT NOT NULL DEFAULT '',
        container    TEXT NOT NULL DEFAULT '',
        tenant       TEXT NOT NULL DEFAULT '',
        project      TEXT NOT NULL DEFAULT '',
        route        TEXT NOT NULL DEFAULT '',
        error_type   TEXT NOT NULL DEFAULT '',
        enduser      TEXT NOT NULL DEFAULT '',
        label        TEXT NOT NULL DEFAULT '',
        count        BIGINT NOT NULL,
        first_seen   BIGINT NOT NULL,
        last_seen    BIGINT NOT NULL,
        severity     SMALLINT NOT NULL,
        examples     JSONB NOT NULL DEFAULT '[]',
        users        JSONB NOT NULL DEFAULT '[]',
        tenants      JSONB NOT NULL DEFAULT '[]',
        hosts        JSONB NOT NULL DEFAULT '[]',
        merged       BIGINT NOT NULL DEFAULT 0,
        PRIMARY KEY (bucket_min, fingerprint, overflow, service, version, deployment, host, container, tenant, project, route, error_type, enduser)
    )",
    "CREATE TABLE IF NOT EXISTS episodes.metrics (
        tenant           TEXT NOT NULL DEFAULT '',
        name             TEXT NOT NULL,
        series           TEXT NOT NULL,
        kind             TEXT NOT NULL,
        unit             TEXT NOT NULL DEFAULT '',
        monotonic        BOOLEAN NOT NULL DEFAULT false,
        temporality      SMALLINT NOT NULL DEFAULT 0,
        start_unix_nano  BIGINT NOT NULL,
        time_unix_nano   BIGINT NOT NULL,
        value            DOUBLE PRECISION NOT NULL,
        histogram        JSONB,
        labels           JSONB NOT NULL DEFAULT '{}',
        exemplars        JSONB NOT NULL DEFAULT '[]',
        PRIMARY KEY (tenant, name, series, time_unix_nano)
    )",
    "CREATE INDEX IF NOT EXISTS metrics_name_time ON episodes.metrics (name, time_unix_nano)",
    "CREATE INDEX IF NOT EXISTS metrics_time ON episodes.metrics (time_unix_nano)",
    "CREATE INDEX IF NOT EXISTS error_rollups_tenant_bucket ON episodes.error_rollups (tenant, bucket_min)",
    "CREATE INDEX IF NOT EXISTS error_rollups_fingerprint_bucket ON episodes.error_rollups (fingerprint, bucket_min)",
];

/// Grants for the app role: write and read telemetry, and delete for retention. Never DDL.
pub fn grant_sql(app_role: &str) -> Result<Vec<String>, NulByte> {
    let r = quote_ident(app_role)?;
    Ok(vec![
        format!("GRANT USAGE ON SCHEMA episodes TO {r}"),
        format!("GRANT SELECT, INSERT, DELETE ON episodes.spans, episodes.logs, episodes.metrics TO {r}"),
        format!("GRANT SELECT, INSERT, UPDATE ON episodes.analysis_cursor TO {r}"),
        format!("GRANT SELECT, INSERT, UPDATE, DELETE ON episodes.error_rollups TO {r}"),
        format!("GRANT USAGE ON SEQUENCE episodes.logs_id_seq TO {r}"),
    ])
}

/// Run the DDL and the grants as the admin.
pub fn apply(admin: &mut dyn Session, app_role: &str) -> Result<(), StoreError> {
    for sql in EPISODES_DDL {
        admin.execute(sql)?;
    }
    for sql in grant_sql(app_role).map_err(|_| StoreError::new(None, "NUL in role name"))? {
        admin.execute(&sql)?;
    }
    Ok(())
}

/// Columns in one span insert. The tenant comes last so the OTLP columns keep their positions.
pub const SPAN_COLS: usize = 13;
/// Columns in one log insert. The tenant comes last.
pub const LOG_COLS: usize = 9;
/// Columns in one metric insert.
pub const METRIC_COLS: usize = 13;
/// Postgres allows 65535 bind parameters. Stay well under it.
pub const MAX_BATCH: usize = 1000;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub spans: usize,
    pub logs: usize,
    pub metrics: usize,
}

pub struct Store {
    db: Box<dyn Database>,
    wait: Duration,
}

fn placeholders(rows: usize, cols: usize, casts: &[&str]) -> String {
    (0..rows)
        .map(|r| {
            let cells: Vec<String> = (0..cols)
                .map(|c| {
                    format!(
                        "${}{}",
                        r * cols + c + 1,
                        casts.get(c).copied().unwrap_or("")
                    )
                })
                .collect();
            format!("({})", cells.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl Store {
    /// `db` connects as the app role to the app database.
    pub fn new(db: Box<dyn Database>) -> Store {
        Store {
            db,
            wait: Duration::from_secs(5),
        }
    }

    /// Validate, scrub, and insert. Invalid rows are skipped and counted, never written.
    /// Returns how many rows were written and how many were rejected.
    pub fn write(&self, rows: &[Row]) -> Result<(Written, usize), StoreError> {
        let mut spans = Vec::new();
        let mut logs = Vec::new();
        let mut metrics = Vec::new();
        let mut rejected = 0;
        for r in rows {
            if r.validate().is_err() {
                rejected += 1;
                continue;
            }
            match scrub_row(r) {
                Row::Span(s) => spans.push(s),
                Row::Log(l) => logs.push(l),
                Row::Metric(m) => metrics.push(m),
            }
        }
        let mut c = self.db.session(self.wait)?;
        c.execute("begin")?;
        let result = write_and_roll_up(&mut *c, &spans, &logs).and_then(|mut written| {
            written.metrics = write_metrics(&mut *c, &metrics)?;
            Ok(written)
        });
        match result {
            Ok(written) => {
                c.execute("commit")?;
                Ok((written, rejected))
            }
            Err(error) if is_data_error(&error) => {
                c.execute("rollback")?;
                c.execute("begin")?;
                let mut written = Written::default();
                let mut pending = Pending::default();
                for row in &spans {
                    c.execute("savepoint telemetry_row")?;
                    match write_rows(&mut *c, std::slice::from_ref(row), &[]) {
                        Ok(count) => {
                            written.spans += count.spans;
                            if count.spans > 0 {
                                pending.add_span(row);
                            }
                            c.execute("release savepoint telemetry_row")?;
                        }
                        Err(error) if is_data_error(&error) => {
                            c.execute("rollback to savepoint telemetry_row")?;
                            c.execute("release savepoint telemetry_row")?;
                            rejected += 1;
                        }
                        Err(error) => {
                            let _ = c.execute("rollback");
                            return Err(error);
                        }
                    }
                }
                for row in &logs {
                    c.execute("savepoint telemetry_row")?;
                    match write_rows(&mut *c, &[], std::slice::from_ref(row)) {
                        Ok(count) => {
                            written.logs += count.logs;
                            pending.add_log(row);
                            c.execute("release savepoint telemetry_row")?;
                        }
                        Err(error) if is_data_error(&error) => {
                            c.execute("rollback to savepoint telemetry_row")?;
                            c.execute("release savepoint telemetry_row")?;
                            rejected += 1;
                        }
                        Err(error) => {
                            let _ = c.execute("rollback");
                            return Err(error);
                        }
                    }
                }
                for row in &metrics {
                    c.execute("savepoint telemetry_row")?;
                    match write_metrics(&mut *c, std::slice::from_ref(row)) {
                        Ok(count) => {
                            written.metrics += count;
                            c.execute("release savepoint telemetry_row")?;
                        }
                        Err(error) if is_data_error(&error) => {
                            c.execute("rollback to savepoint telemetry_row")?;
                            c.execute("release savepoint telemetry_row")?;
                            rejected += 1;
                        }
                        Err(error) => {
                            let _ = c.execute("rollback");
                            return Err(error);
                        }
                    }
                }
                if let Err(error) = pending.flush(&mut *c) {
                    let _ = c.execute("rollback");
                    return Err(error);
                }
                c.execute("commit")?;
                Ok((written, rejected))
            }
            Err(error) => {
                let _ = c.execute("rollback");
                Err(error)
            }
        }
    }

    /// Delete telemetry older than `before_unix_nano`, for every tenant. Returns spans and logs removed
    /// (OBS-T-007).
    pub fn prune_before(&self, before_unix_nano: i64) -> Result<Written, StoreError> {
        let cut = before_unix_nano.to_string();
        let mut c = self.db.session(self.wait)?;
        let spans = c.execute_params(
            "delete from episodes.spans where end_unix_nano < $1::bigint",
            &[Some(&cut)],
        )?;
        let logs = c.execute_params(
            "delete from episodes.logs where time_unix_nano < $1::bigint",
            &[Some(&cut)],
        )?;
        let metrics = c.execute_params(
            "delete from episodes.metrics where time_unix_nano < $1::bigint",
            &[Some(&cut)],
        )?;
        let minute = before_unix_nano
            .div_euclid(rollup::BUCKET_NANOS)
            .to_string();
        c.execute_params(rollup::PRUNE_SQL, &[Some(&minute)])?;
        Ok(Written {
            spans,
            logs,
            metrics,
        })
    }

    /// Delete one tenant's telemetry older than `before_unix_nano`. Other tenants' rows are untouched.
    pub fn prune_tenant_before(
        &self,
        tenant: &str,
        before_unix_nano: i64,
    ) -> Result<Written, StoreError> {
        let cut = before_unix_nano.to_string();
        let mut c = self.db.session(self.wait)?;
        let spans = c.execute_params(
            "delete from episodes.spans where tenant = $1 and end_unix_nano < $2::bigint",
            &[Some(tenant), Some(&cut)],
        )?;
        let logs = c.execute_params(
            "delete from episodes.logs where tenant = $1 and time_unix_nano < $2::bigint",
            &[Some(tenant), Some(&cut)],
        )?;
        let metrics = c.execute_params(
            "delete from episodes.metrics where tenant = $1 and time_unix_nano < $2::bigint",
            &[Some(tenant), Some(&cut)],
        )?;
        let minute = before_unix_nano
            .div_euclid(rollup::BUCKET_NANOS)
            .to_string();
        c.execute_params(rollup::PRUNE_TENANT_SQL, &[Some(tenant), Some(&minute)])?;
        Ok(Written {
            spans,
            logs,
            metrics,
        })
    }

    /// Recompute every error rollup from the raw spans and logs, in one transaction. Use it when the rollups
    /// are lost or were written by an older build. Needs a driver that can read rows.
    pub fn rebuild_rollups(&self) -> Result<rollup::Rebuilt, StoreError> {
        let mut c = self.db.session(self.wait)?;
        c.execute("begin")?;
        match rollup::rebuild(&mut *c) {
            Ok(rebuilt) => {
                c.execute("commit")?;
                Ok(rebuilt)
            }
            Err(error) => {
                let _ = c.execute("rollback");
                Err(error)
            }
        }
    }
}

/// The tenant column value for a resource: its [`TENANT_KEY`] string, or the empty tenant.
fn tenant_of(resource: &serde_json::Value) -> String {
    resource
        .get(TENANT_KEY)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn is_data_error(error: &StoreError) -> bool {
    error
        .sqlstate
        .as_deref()
        .is_some_and(|code| code.starts_with("22") || code.starts_with("23"))
}

/// Write the rows, then the rollup of the error spans and logs that were new. An error span is inserted on its
/// own so a retried span (a conflict, zero rows) is not counted twice.
fn write_and_roll_up(
    c: &mut dyn Session,
    spans: &[SpanRow],
    logs: &[LogRow],
) -> Result<Written, StoreError> {
    let plain: Vec<SpanRow> = spans
        .iter()
        .filter(|s| !rollup::is_error_span(s))
        .cloned()
        .collect();
    let mut written = write_rows(c, &plain, logs)?;
    let mut pending = Pending::default();
    for s in spans.iter().filter(|s| rollup::is_error_span(s)) {
        let n = write_rows(c, std::slice::from_ref(s), &[])?;
        written.spans += n.spans;
        if n.spans > 0 {
            pending.add_span(s);
        }
    }
    for l in logs {
        pending.add_log(l);
    }
    pending.flush(c)?;
    Ok(written)
}

/// Insert metric points. A retried point (same tenant, name, series and time) is a conflict and counts zero.
fn write_metrics(c: &mut dyn Session, metrics: &[MetricRow]) -> Result<usize, StoreError> {
    let mut written = 0;
    for chunk in metrics.chunks(MAX_BATCH) {
        let mut params: Vec<Option<String>> = Vec::with_capacity(chunk.len() * METRIC_COLS);
        for m in chunk {
            let exemplars: Vec<serde_json::Value> = m
                .exemplars
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "trace_id": e.trace_id,
                        "span_id": e.span_id,
                        "time_unix_nano": e.time_unix_nano,
                        "value": e.value,
                    })
                })
                .collect();
            params.extend([
                Some(tenant_of(&m.labels)),
                Some(m.name.clone()),
                Some(series_key(&m.labels)),
                Some(m.kind.as_str().to_string()),
                Some(m.unit.clone()),
                Some(m.monotonic.to_string()),
                Some(m.temporality.to_string()),
                Some(m.start_unix_nano.to_string()),
                Some(m.time_unix_nano.to_string()),
                Some(m.value.to_string()),
                (!m.histogram.is_null()).then(|| m.histogram.to_string()),
                Some(m.labels.to_string()),
                Some(serde_json::Value::Array(exemplars).to_string()),
            ]);
        }
        let refs: Vec<Option<&str>> = params.iter().map(|p| p.as_deref()).collect();
        let casts = [
            "",
            "",
            "",
            "",
            "",
            "::boolean",
            "::smallint",
            "::bigint",
            "::bigint",
            "::double precision",
            "::jsonb",
            "::jsonb",
            "::jsonb",
        ];
        let sql = format!(
            "insert into episodes.metrics (tenant, name, series, kind, unit, monotonic, temporality, start_unix_nano, time_unix_nano, value, histogram, labels, exemplars) values {} on conflict (tenant, name, series, time_unix_nano) do nothing",
            placeholders(chunk.len(), METRIC_COLS, &casts)
        );
        written += c.execute_params(&sql, &refs)?;
    }
    Ok(written)
}

fn write_rows(
    c: &mut dyn Session,
    spans: &[SpanRow],
    logs: &[LogRow],
) -> Result<Written, StoreError> {
    let mut written = Written::default();
    for chunk in spans.chunks(MAX_BATCH) {
        let mut params: Vec<Option<String>> = Vec::with_capacity(chunk.len() * SPAN_COLS);
        for s in chunk {
            params.extend([
                Some(s.trace_id.clone()),
                Some(s.span_id.clone()),
                s.parent_span_id.clone(),
                Some(s.name.clone()),
                Some(s.kind.to_string()),
                Some(s.start_unix_nano.to_string()),
                Some(s.end_unix_nano.to_string()),
                Some(s.status_code.to_string()),
                s.status_message.clone(),
                Some(s.attributes.to_string()),
                Some(s.resource.to_string()),
                Some(s.events.to_string()),
                Some(tenant_of(&s.resource)),
            ]);
        }
        let refs: Vec<Option<&str>> = params.iter().map(|p| p.as_deref()).collect();
        let casts = [
            "",
            "",
            "",
            "",
            "::smallint",
            "::bigint",
            "::bigint",
            "::smallint",
            "",
            "::jsonb",
            "::jsonb",
            "::jsonb",
            "",
        ];
        let sql = format!(
                "insert into episodes.spans (trace_id, span_id, parent_span_id, name, kind, start_unix_nano, end_unix_nano, status_code, status_message, attributes, resource, events, tenant) values {} on conflict (tenant, trace_id, span_id) do nothing",
                placeholders(chunk.len(), SPAN_COLS, &casts)
            );
        written.spans += c.execute_params(&sql, &refs)?;
    }
    for chunk in logs.chunks(MAX_BATCH) {
        let mut params: Vec<Option<String>> = Vec::with_capacity(chunk.len() * LOG_COLS);
        for l in chunk {
            params.extend([
                Some(l.time_unix_nano.to_string()),
                Some(l.severity_number.to_string()),
                Some(l.severity_text.clone()),
                Some(l.body.clone()),
                l.trace_id.clone(),
                l.span_id.clone(),
                Some(l.attributes.to_string()),
                Some(l.resource.to_string()),
                Some(tenant_of(&l.resource)),
            ]);
        }
        let refs: Vec<Option<&str>> = params.iter().map(|p| p.as_deref()).collect();
        let casts = [
            "::bigint",
            "::smallint",
            "",
            "",
            "",
            "",
            "::jsonb",
            "::jsonb",
            "",
        ];
        let sql = format!(
                "insert into episodes.logs (time_unix_nano, severity_number, severity_text, body, trace_id, span_id, attributes, resource, tenant) values {}",
                placeholders(chunk.len(), LOG_COLS, &casts)
            );
        written.logs += c.execute_params(&sql, &refs)?;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_is_idempotent_and_never_destructive() {
        for sql in EPISODES_DDL {
            let u = sql.to_uppercase();
            if u.starts_with("DO $$") {
                // The one allowed exception: see `ddl_key_swap_is_the_only_drop`.
                continue;
            }
            assert!(u.contains("IF NOT EXISTS"), "{sql}");
            assert!(!u.contains("DROP "), "{sql}");
            // The only ALTER allowed is the convergent, additive one.
            if u.contains("ALTER ") {
                assert!(u.starts_with("ALTER TABLE"), "{sql}");
                assert!(u.contains("ADD COLUMN IF NOT EXISTS"), "{sql}");
                assert!(u.contains("DEFAULT"), "{sql}");
            }
        }
    }

    #[test]
    fn tenant_column_comes_from_the_resource() {
        assert_eq!(
            tenant_of(&serde_json::json!({ "tenant.id": "acme" })),
            "acme"
        );
        assert_eq!(tenant_of(&serde_json::json!({ "tenant.id": 7 })), "");
        assert_eq!(tenant_of(&serde_json::json!({})), "");
        assert_eq!(tenant_of(&serde_json::Value::Null), "");
    }

    #[test]
    fn ddl_key_swap_is_the_only_drop() {
        let blocks: Vec<&&str> = EPISODES_DDL
            .iter()
            .filter(|s| s.to_uppercase().starts_with("DO $$"))
            .collect();
        assert_eq!(blocks.len(), 1, "exactly one guarded block");
        let u = blocks[0].to_uppercase();
        // It only touches the spans primary key, only when it is the two-column legacy key, and it never
        // reads or writes rows.
        assert!(
            u.contains("IF EXISTS (SELECT 1 FROM PG_CONSTRAINT"),
            "guarded"
        );
        assert!(
            u.contains("ARRAY_LENGTH(C.CONKEY, 1) = 2"),
            "legacy key only"
        );
        assert!(u.contains("DROP CONSTRAINT SPANS_PKEY"));
        assert!(u.contains("ADD PRIMARY KEY (TENANT, TRACE_ID, SPAN_ID)"));
        for bad in [
            "DELETE ",
            "UPDATE ",
            "INSERT ",
            "TRUNCATE",
            "DROP TABLE",
            "DROP COLUMN",
        ] {
            assert!(!u.contains(bad), "{bad}");
        }
        // Everything else in the seed has no DROP at all.
        for sql in EPISODES_DDL
            .iter()
            .filter(|s| !s.to_uppercase().starts_with("DO $$"))
        {
            assert!(!sql.to_uppercase().contains("DROP "), "{sql}");
        }
        // The fresh table and the insert agree on the key.
        let ddl = EPISODES_DDL.join("\n");
        assert!(ddl.contains("PRIMARY KEY (tenant, trace_id, span_id)"));
    }

    #[test]
    fn grants_never_include_ddl_and_quote_the_role() {
        let g = grant_sql("app_rw").unwrap().join(";");
        assert!(g.contains("\"app_rw\""));
        for bad in ["CREATE", "ALTER", "DROP", "TRUNCATE", "ALL PRIVILEGES"] {
            assert!(!g.to_uppercase().contains(bad), "{bad}");
        }
        assert!(grant_sql("x\"; drop schema episodes; --")
            .unwrap()
            .join(";")
            .contains("\"x\"\"; drop schema"));
    }

    #[test]
    fn placeholder_layout() {
        assert_eq!(
            placeholders(2, 3, &["", "::int"]),
            "($1, $2::int, $3), ($4, $5::int, $6)"
        );
        assert_eq!(placeholders(0, 3, &[]), "");
    }
}
