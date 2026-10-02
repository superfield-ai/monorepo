//! The cross-tier trace query (blueprint OBS-P-002, OBS-D-001). One trace id in, every span and every log
//! that carries it out, so a human reads what the app, the worker, and the CI container did for one run as
//! one record. The rows come straight from `episodes.spans` and `episodes.logs`, joined by `trace_id`.
//!
//! The query is read-only. Nothing here writes, moves a cursor, or prunes.
//!
//! **Authority.** A [`Caller`] carries the roles it was granted and, when it acts for one tenant, that tenant.
//! A caller without [`READ_ROLE`] is refused with [`QueryError::Forbidden`] before the database is touched. A
//! caller bound to a tenant sees only that tenant's rows, so a trace id another tenant guessed shows nothing of
//! theirs. A caller with no tenant reads across tenants, which is the operator's view. When the database role
//! behind the query lacks the grant to read the schema, Postgres answers SQLSTATE `42501`, and that is reported
//! as [`QueryError::Forbidden`] too: the refusal reads the same whichever layer made it.
//!
//! **Bounds.** A trace is at most `max_rows` spans and `max_rows` logs. A longer trace is returned truncated
//! and says so in [`Trace::truncated`], so a runaway loop cannot make a reader load millions of rows.

use crate::model::{LogRow, SpanRow, MAX_TENANT};
use crate::store::{Database, StoreError};
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

/// The role that may read traces.
pub const READ_ROLE: &str = "telemetry.read";
/// Spans or logs one query returns at most, before truncation is reported.
pub const DEFAULT_MAX_ROWS: usize = 10_000;
/// Postgres SQLSTATE for insufficient privilege.
pub const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// Every span of one trace. `$1` trace id, `$2` tenant (null for every tenant), `$3` row limit. Every column
/// is text, in [`SpanRow`] field order.
pub const TRACE_SPANS_SQL: &str = "select trace_id, span_id, parent_span_id, name, kind::text, start_unix_nano::text, end_unix_nano::text, status_code::text, status_message, attributes::text, resource::text, events::text from episodes.spans where trace_id = $1 and ($2::text is null or tenant = $2::text) order by start_unix_nano, span_id limit $3::bigint";
/// Columns [`TRACE_SPANS_SQL`] returns.
pub const TRACE_SPAN_COLS: usize = 12;
/// Every log of one trace. `$1` trace id, `$2` tenant (null for every tenant), `$3` row limit. Every column
/// is text, in [`LogRow`] field order.
pub const TRACE_LOGS_SQL: &str = "select time_unix_nano::text, severity_number::text, severity_text, body, trace_id, span_id, attributes::text, resource::text from episodes.logs where trace_id = $1 and ($2::text is null or tenant = $2::text) order by time_unix_nano, id limit $3::bigint";
/// Columns [`TRACE_LOGS_SQL`] returns.
pub const TRACE_LOG_COLS: usize = 8;

/// Who is asking. Roles are the names the caller was granted; the tenant, when set, is the only tenant the
/// caller may see.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Caller {
    pub tenant: Option<String>,
    pub roles: Vec<String>,
}

impl Caller {
    /// A caller that reads across every tenant with `roles`.
    pub fn operator(roles: impl IntoIterator<Item = impl Into<String>>) -> Caller {
        Caller {
            tenant: None,
            roles: roles.into_iter().map(Into::into).collect(),
        }
    }

    /// A caller bound to one tenant with `roles`.
    pub fn tenant(
        tenant: impl Into<String>,
        roles: impl IntoIterator<Item = impl Into<String>>,
    ) -> Caller {
        Caller {
            tenant: Some(tenant.into()),
            roles: roles.into_iter().map(Into::into).collect(),
        }
    }

    /// Whether this caller holds [`READ_ROLE`].
    pub fn can_read(&self) -> bool {
        self.roles.iter().any(|r| r == READ_ROLE)
    }

    /// Why this caller cannot be used, or nothing. A missing role is not a problem here; it is a refusal.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(tenant) = &self.tenant {
            if tenant.is_empty() || tenant.len() > MAX_TENANT || tenant.contains('\0') {
                problems.push(format!(
                    "tenant must be 1 to {MAX_TENANT} bytes without NUL"
                ));
            }
        }
        if self.roles.iter().any(|r| r.is_empty() || r.contains('\0')) {
            problems.push("a role name must not be empty or contain NUL".into());
        }
        problems
    }
}

/// One trace: its spans in start order and its logs in time order.
#[derive(Debug, Clone, PartialEq)]
pub struct Trace {
    pub trace_id: String,
    pub spans: Vec<SpanRow>,
    pub logs: Vec<LogRow>,
    /// The trace has more spans or logs than the query returns.
    pub truncated: bool,
}

impl Trace {
    /// Nothing in the store carries this trace id for this caller.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty() && self.logs.is_empty()
    }

    /// The trace as one JSON object with OTLP column names.
    pub fn to_json(&self) -> Value {
        json!({
            "trace_id": self.trace_id,
            "truncated": self.truncated,
            "spans": self.spans.iter().map(span_json).collect::<Vec<_>>(),
            "logs": self.logs.iter().map(log_json).collect::<Vec<_>>(),
        })
    }
}

fn span_json(s: &SpanRow) -> Value {
    json!({
        "trace_id": s.trace_id,
        "span_id": s.span_id,
        "parent_span_id": s.parent_span_id,
        "name": s.name,
        "kind": s.kind,
        "start_unix_nano": s.start_unix_nano,
        "end_unix_nano": s.end_unix_nano,
        "status_code": s.status_code,
        "status_message": s.status_message,
        "attributes": s.attributes,
        "resource": s.resource,
        "events": s.events,
    })
}

fn log_json(l: &LogRow) -> Value {
    json!({
        "time_unix_nano": l.time_unix_nano,
        "severity_number": l.severity_number,
        "severity_text": l.severity_text,
        "body": l.body,
        "trace_id": l.trace_id,
        "span_id": l.span_id,
        "attributes": l.attributes,
        "resource": l.resource,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryError {
    /// The caller may not read. Says which layer refused.
    Forbidden(String),
    /// The caller cannot be used. See [`Caller::problems`].
    Caller(Vec<String>),
    /// Not 32 lowercase hex characters, or all zero.
    InvalidTraceId(String),
    /// The database failed for a reason other than authority.
    Store(StoreError),
    /// A row came back in a shape this crate did not write.
    MalformedRow(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryError::Forbidden(why) => write!(f, "refused: {why}"),
            QueryError::Caller(problems) => write!(f, "caller: {}", problems.join("; ")),
            QueryError::InvalidTraceId(id) => write!(
                f,
                "trace id {id:?} is not 32 lowercase hex characters (and not all zero)"
            ),
            QueryError::Store(e) => write!(f, "store: {e}"),
            QueryError::MalformedRow(why) => write!(f, "malformed row: {why}"),
        }
    }
}

impl std::error::Error for QueryError {}

impl From<StoreError> for QueryError {
    fn from(e: StoreError) -> QueryError {
        if e.sqlstate.as_deref() == Some(INSUFFICIENT_PRIVILEGE) {
            QueryError::Forbidden(format!("the database role may not read telemetry: {e}"))
        } else {
            QueryError::Store(e)
        }
    }
}

/// Lowercase and validate a trace id. Uppercase hex is accepted and folded, since W3C `traceparent` is case
/// insensitive on input and the store holds lowercase.
pub fn normalize_trace_id(id: &str) -> Result<String, QueryError> {
    let id = id.trim().to_ascii_lowercase();
    let hex = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex || id.bytes().all(|b| b == b'0') {
        return Err(QueryError::InvalidTraceId(id));
    }
    Ok(id)
}

/// Reads traces from the episodes store through any [`Database`].
pub struct TraceQuery {
    db: Box<dyn Database>,
    wait: Duration,
    max_rows: usize,
}

impl TraceQuery {
    /// `db` connects as a role that may `SELECT` from `episodes.spans` and `episodes.logs`.
    pub fn new(db: Box<dyn Database>) -> TraceQuery {
        TraceQuery {
            db,
            wait: Duration::from_secs(5),
            max_rows: DEFAULT_MAX_ROWS,
        }
    }

    /// Return at most this many spans and this many logs per trace. Zero is treated as one.
    pub fn with_max_rows(mut self, max_rows: usize) -> TraceQuery {
        self.max_rows = max_rows.max(1);
        self
    }

    pub fn max_rows(&self) -> usize {
        self.max_rows
    }

    /// One trace's spans and logs for `caller`. The refusal comes before any database work.
    pub fn trace(&self, caller: &Caller, trace_id: &str) -> Result<Trace, QueryError> {
        if !caller.can_read() {
            return Err(QueryError::Forbidden(format!(
                "the caller does not hold the {READ_ROLE} role"
            )));
        }
        let problems = caller.problems();
        if !problems.is_empty() {
            return Err(QueryError::Caller(problems));
        }
        let trace_id = normalize_trace_id(trace_id)?;
        // One more than the bound tells truncation from an exact fit.
        let limit = (self.max_rows + 1).to_string();
        let mut c = self.db.session(self.wait)?;
        let params = [
            Some(trace_id.as_str()),
            caller.tenant.as_deref(),
            Some(limit.as_str()),
        ];
        let mut spans = Vec::new();
        for row in c.query(TRACE_SPANS_SQL, &params)? {
            spans.push(parse_span(&row)?);
        }
        let mut logs = Vec::new();
        for row in c.query(TRACE_LOGS_SQL, &params)? {
            logs.push(parse_log(&row)?);
        }
        let truncated = spans.len() > self.max_rows || logs.len() > self.max_rows;
        spans.truncate(self.max_rows);
        logs.truncate(self.max_rows);
        Ok(Trace {
            trace_id,
            spans,
            logs,
            truncated,
        })
    }
}

fn text(v: Option<&String>, what: &str) -> Result<String, QueryError> {
    v.cloned()
        .ok_or_else(|| QueryError::MalformedRow(format!("{what} is null")))
}

fn text_i64(v: Option<&String>, what: &str) -> Result<i64, QueryError> {
    text(v, what)?
        .parse()
        .map_err(|_| QueryError::MalformedRow(format!("{what} is not an integer")))
}

fn text_i16(v: Option<&String>, what: &str) -> Result<i16, QueryError> {
    text(v, what)?
        .parse()
        .map_err(|_| QueryError::MalformedRow(format!("{what} is not a small integer")))
}

fn text_json(v: Option<&String>, what: &str) -> Result<Value, QueryError> {
    serde_json::from_str(&text(v, what)?)
        .map_err(|_| QueryError::MalformedRow(format!("{what} is not JSON")))
}

fn parse_span(row: &[Option<String>]) -> Result<SpanRow, QueryError> {
    if row.len() != TRACE_SPAN_COLS {
        return Err(QueryError::MalformedRow(format!(
            "span row has {} columns, expected {TRACE_SPAN_COLS}",
            row.len()
        )));
    }
    Ok(SpanRow {
        trace_id: text(row[0].as_ref(), "trace_id")?,
        span_id: text(row[1].as_ref(), "span_id")?,
        parent_span_id: row[2].clone(),
        name: text(row[3].as_ref(), "name")?,
        kind: text_i16(row[4].as_ref(), "kind")?,
        start_unix_nano: text_i64(row[5].as_ref(), "start_unix_nano")?,
        end_unix_nano: text_i64(row[6].as_ref(), "end_unix_nano")?,
        status_code: text_i16(row[7].as_ref(), "status_code")?,
        status_message: row[8].clone(),
        attributes: text_json(row[9].as_ref(), "attributes")?,
        resource: text_json(row[10].as_ref(), "resource")?,
        events: text_json(row[11].as_ref(), "events")?,
    })
}

fn parse_log(row: &[Option<String>]) -> Result<LogRow, QueryError> {
    if row.len() != TRACE_LOG_COLS {
        return Err(QueryError::MalformedRow(format!(
            "log row has {} columns, expected {TRACE_LOG_COLS}",
            row.len()
        )));
    }
    Ok(LogRow {
        time_unix_nano: text_i64(row[0].as_ref(), "time_unix_nano")?,
        severity_number: text_i16(row[1].as_ref(), "severity_number")?,
        severity_text: text(row[2].as_ref(), "severity_text")?,
        body: text(row[3].as_ref(), "body")?,
        trace_id: row[4].clone(),
        span_id: row[5].clone(),
        attributes: text_json(row[6].as_ref(), "attributes")?,
        resource: text_json(row[7].as_ref(), "resource")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_ids_are_folded_and_validated() {
        assert_eq!(
            normalize_trace_id(" 0123456789ABCDEF0123456789abcdef ").unwrap(),
            "0123456789abcdef0123456789abcdef"
        );
        for bad in ["", "abc", &"0".repeat(32), &"g".repeat(32), &"a".repeat(33)] {
            assert!(
                matches!(normalize_trace_id(bad), Err(QueryError::InvalidTraceId(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_read_role_is_matched_exactly() {
        assert!(Caller::operator([READ_ROLE]).can_read());
        assert!(Caller::tenant("acme", ["other", READ_ROLE]).can_read());
        assert!(!Caller::operator(["telemetry.write"]).can_read());
        assert!(!Caller::operator(["TELEMETRY.READ"]).can_read());
        assert!(!Caller::default().can_read());
    }

    #[test]
    fn caller_problems() {
        assert!(Caller::operator([READ_ROLE]).problems().is_empty());
        assert_eq!(Caller::tenant("", [READ_ROLE]).problems().len(), 1);
        assert_eq!(
            Caller::tenant("a".repeat(MAX_TENANT + 1), [READ_ROLE])
                .problems()
                .len(),
            1
        );
        assert_eq!(Caller::operator([READ_ROLE, ""]).problems().len(), 1);
    }

    #[test]
    fn insufficient_privilege_is_a_refusal_and_other_errors_are_not() {
        let e: QueryError =
            StoreError::new(Some(INSUFFICIENT_PRIVILEGE.into()), "permission denied").into();
        assert!(matches!(e, QueryError::Forbidden(_)), "{e}");
        let e: QueryError = StoreError::new(Some("08006".into()), "connection lost").into();
        assert!(matches!(e, QueryError::Store(_)), "{e}");
    }

    #[test]
    fn row_shapes_are_checked() {
        assert!(matches!(
            parse_span(&vec![None; 3]),
            Err(QueryError::MalformedRow(_))
        ));
        let mut row: Vec<Option<String>> = vec![Some("x".into()); TRACE_SPAN_COLS];
        row[4] = Some("not a number".into());
        assert!(matches!(parse_span(&row), Err(QueryError::MalformedRow(_))));
        let mut row: Vec<Option<String>> = vec![Some("1".into()); TRACE_LOG_COLS];
        row[6] = Some("{".into());
        assert!(matches!(parse_log(&row), Err(QueryError::MalformedRow(_))));
        row[6] = Some("{}".into());
        row[7] = Some("{}".into());
        assert!(parse_log(&row).is_ok());
    }
}
