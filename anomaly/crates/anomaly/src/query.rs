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
use crate::rollup;
use crate::store::{Database, StoreError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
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
    /// The question is malformed: an unknown dimension, or a bound out of range.
    InvalidQuery(Vec<String>),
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
            QueryError::InvalidQuery(problems) => write!(f, "query: {}", problems.join("; ")),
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

pub(crate) fn parse_span(row: &[Option<String>]) -> Result<SpanRow, QueryError> {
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
    parse_log_at(row, 0)
}

/// A log row whose columns start at `skip`, after leading columns such as an id.
pub(crate) fn parse_log_at(row: &[Option<String>], skip: usize) -> Result<LogRow, QueryError> {
    if row.len() != TRACE_LOG_COLS + skip {
        return Err(QueryError::MalformedRow(format!(
            "log row has {} columns, expected {}",
            row.len(),
            TRACE_LOG_COLS + skip
        )));
    }
    let row = &row[skip..];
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

// ---------------------------------------------------------------------------------------------------------------
// The ranked error question: `RollupQuery::top`. It reads `episodes.error_rollups` only.
// ---------------------------------------------------------------------------------------------------------------

/// Rollup rows one question reads at most. More than this is reported in [`TopResult::truncated`].
pub const DEFAULT_MAX_ROLLUP_ROWS: usize = 20_000;
/// Groups one question returns at most.
pub const MAX_LIMIT: usize = 100;
/// Longest window, in minutes: the 30 day retention.
pub const MAX_WINDOW_MINUTES: u32 = 30 * 24 * 60;
/// Minutes in the recency check of the urgency score.
pub const RECENT_MINUTES: i64 = 5;

/// The rollup rows of a window. `$1` first minute, `$2` last minute, `$3` tenant (null for every tenant), `$4`
/// minimum severity, `$5..$14` one value filter per dimension in [`rollup::DIMS`] order (null for none), `$15`
/// row limit. Every column is text.
pub const TOP_ROWS_SQL: &str = "select bucket_min::text, fingerprint, overflow::text, service, version, deployment, host, container, tenant, project, route, error_type, enduser, label, count::text, first_seen::text, last_seen::text, severity::text, examples::text, users::text, tenants::text, hosts::text, merged::text from episodes.error_rollups where bucket_min >= $1::bigint and bucket_min <= $2::bigint and ($3::text is null or tenant = $3::text) and severity >= $4::smallint and ($5::text is null or service = $5::text) and ($6::text is null or version = $6::text) and ($7::text is null or deployment = $7::text) and ($8::text is null or host = $8::text) and ($9::text is null or container = $9::text) and ($10::text is null or tenant = $10::text) and ($11::text is null or project = $11::text) and ($12::text is null or route = $12::text) and ($13::text is null or error_type = $13::text) and ($14::text is null or enduser = $14::text) order by bucket_min, fingerprint, overflow, service, version, deployment, host, container, tenant, project, route, error_type, enduser limit $15::bigint";
/// Columns [`TOP_ROWS_SQL`] returns.
pub const TOP_ROW_COLS: usize = 23;
/// When each fingerprint of `$1` (a Postgres text array literal) was first seen. `$2` tenant (null for every
/// tenant). Returns one row per fingerprint.
pub const FIRST_SEEN_SQL: &str = "select fingerprint, min(first_seen)::text from episodes.error_rollups where fingerprint = any($1::text[]) and ($2::text is null or tenant = $2::text) group by fingerprint";
/// Rollup count per fingerprint and UTC day between minutes `$3` and `$4`. `$1`, `$2` as for [`FIRST_SEEN_SQL`].
/// Returns at most one row per fingerprint and day.
pub const DAILY_SQL: &str = "select fingerprint, (bucket_min / 1440)::text, sum(count)::text from episodes.error_rollups where fingerprint = any($1::text[]) and ($2::text is null or tenant = $2::text) and bucket_min >= $3::bigint and bucket_min <= $4::bigint group by fingerprint, bucket_min / 1440";
/// When each deployment of the services in `$1` (a text array literal) was first seen. `$2` tenant.
pub const DEPLOYS_SQL: &str = "select service, deployment, min(first_seen)::text from episodes.error_rollups where service = any($1::text[]) and deployment <> '' and ($2::text is null or tenant = $2::text) group by service, deployment";

/// The filter name that keeps one fingerprint. It is not a rollup dimension, so it is applied to the rows read.
pub const FINGERPRINT: &str = "fingerprint";

/// What to rank by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RankBy {
    /// The urgency score, highest first.
    #[default]
    Urgency,
    /// Occurrences in the window.
    Count,
    /// Occurrences in the last quarter of the window.
    Rate,
    /// Newest first seen first.
    New,
    /// Most distinct tenants, users and hosts.
    Spread,
}

impl RankBy {
    pub fn parse(s: &str) -> Option<RankBy> {
        Some(match s {
            "urgency" => RankBy::Urgency,
            "count" => RankBy::Count,
            "rate" => RankBy::Rate,
            "new" => RankBy::New,
            "spread" => RankBy::Spread,
            _ => return None,
        })
    }
}

/// One question about errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopQuery {
    /// Dimensions to group by, from [`rollup::DIMS`]. Empty groups by fingerprint alone.
    pub by: Vec<String>,
    /// The end of the window, in unix nanoseconds.
    pub now_unix_nano: i64,
    /// The window length in minutes, 1 to [`MAX_WINDOW_MINUTES`].
    pub window_minutes: u32,
    /// Keep only rows whose dimension equals the value.
    pub filters: Vec<(String, String)>,
    /// Keep only rows whose highest severity number is at least this. Zero keeps all.
    pub min_severity: i16,
    pub rank_by: RankBy,
    /// Groups returned, 1 to [`MAX_LIMIT`].
    pub limit: usize,
}

impl TopQuery {
    /// Errors of the last hour, by fingerprint, most urgent first, ten groups.
    pub fn new(now_unix_nano: i64) -> TopQuery {
        TopQuery {
            by: Vec::new(),
            now_unix_nano,
            window_minutes: 60,
            filters: Vec::new(),
            min_severity: 0,
            rank_by: RankBy::Urgency,
            limit: 10,
        }
    }

    pub fn by(mut self, dims: &[&str]) -> TopQuery {
        self.by = dims.iter().map(|d| d.to_string()).collect();
        self
    }

    pub fn filter(mut self, dim: &str, value: &str) -> TopQuery {
        self.filters.push((dim.into(), value.into()));
        self
    }

    pub fn rank_by(mut self, rank_by: RankBy) -> TopQuery {
        self.rank_by = rank_by;
        self
    }

    pub fn limit(mut self, limit: usize) -> TopQuery {
        self.limit = limit;
        self
    }

    pub fn window_minutes(mut self, minutes: u32) -> TopQuery {
        self.window_minutes = minutes;
        self
    }

    pub fn min_severity(mut self, severity: i16) -> TopQuery {
        self.min_severity = severity;
        self
    }

    fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        let filter_dims = self
            .filters
            .iter()
            .map(|(d, _)| d)
            .filter(|d| *d != FINGERPRINT);
        for d in self.by.iter().chain(filter_dims) {
            if !rollup::DIMS.contains(&d.as_str()) {
                p.push(format!(
                    "unknown dimension {d:?}; use one of {}",
                    rollup::DIMS.join(", ")
                ));
            }
        }
        if self.window_minutes == 0 || self.window_minutes > MAX_WINDOW_MINUTES {
            p.push(format!("window_minutes must be 1 to {MAX_WINDOW_MINUTES}"));
        }
        if self.limit == 0 || self.limit > MAX_LIMIT {
            p.push(format!("limit must be 1 to {MAX_LIMIT}"));
        }
        if !(0..=24).contains(&self.min_severity) {
            p.push("min_severity must be 0 to 24".into());
        }
        p
    }
}

/// A count of distinct values. Above the cap the count is a floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Distinct {
    pub count: usize,
    /// The real number is at least `count`.
    pub at_least: bool,
}

impl Distinct {
    fn of(set: &BTreeSet<String>) -> Distinct {
        Distinct {
            count: set.len().min(rollup::SET_CAP),
            at_least: set.len() > rollup::SET_CAP,
        }
    }
}

/// The last quarter of the window against the quarter before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trend {
    pub recent: i64,
    pub previous: i64,
    /// Percent change, or nothing when there was no previous count.
    pub change_pct: Option<i64>,
}

impl Trend {
    pub fn direction(&self) -> &'static str {
        match (self.previous, self.recent) {
            (0, 0) => "none",
            (0, _) => "new",
            (p, r) if r > p => "up",
            (p, r) if r < p => "down",
            _ => "flat",
        }
    }
}

/// The urgency score and its parts. The formula and weights are in `melt/docs/design/telemetry.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Urgency {
    /// 0 to 100: the parts summed, then clamped.
    pub score: u8,
    /// 0 (below ERROR), 15 (ERROR), 25 (FATAL).
    pub severity: i32,
    /// 0 to 24: up to 8 each for distinct tenants, users and hosts.
    pub spread: i32,
    /// 0 to 20 from the trend.
    pub growth: i32,
    /// 20 first seen inside the window, 12 first seen after the latest deploy of its service, else 0.
    pub newness: i32,
    /// 10 when seen in the last five minutes.
    pub recency: i32,
    /// 0, or -25 when the error ran at a flat rate for the seven days before.
    pub steady_noise: i32,
}

/// One ranked group.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// The grouped dimensions and their values. An overflow row reads `__other__`.
    pub key: Vec<(String, String)>,
    pub fingerprint: String,
    pub service: String,
    /// The span name or `log`, and the normalized message.
    pub label: String,
    pub count: i64,
    pub rate_per_min: f64,
    pub trend: Trend,
    pub first_seen: i64,
    pub last_seen: i64,
    /// When this fingerprint was first seen at all, within the caller's tenant.
    pub fingerprint_first_seen: i64,
    pub users: Distinct,
    pub tenants: Distinct,
    pub hosts: Distinct,
    /// `trace_id:span_id` of up to three occurrences.
    pub examples: Vec<String>,
    /// Occurrences merged into an `__other__` row.
    pub merged: i64,
    pub urgency: Urgency,
    /// The command that shows one occurrence.
    pub next: String,
}

/// The answer: the ranked groups and what it cost to compute them.
#[derive(Debug, Clone, PartialEq)]
pub struct TopResult {
    pub groups: Vec<Group>,
    /// Rollup rows read by every statement of the question. Does not depend on the raw volume.
    pub rows_read: usize,
    /// More rollup rows matched than the question reads.
    pub truncated: bool,
}

impl TopResult {
    pub fn to_json(&self) -> Value {
        let distinct = |d: Distinct| json!({"count": d.count, "at_least": d.at_least});
        json!({
            "rows_read": self.rows_read,
            "truncated": self.truncated,
            "groups": self.groups.iter().map(|g| json!({
                "key": g.key.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
                "fingerprint": g.fingerprint,
                "service": g.service,
                "label": g.label,
                "count": g.count,
                "rate_per_min": g.rate_per_min,
                "trend": {"recent": g.trend.recent, "previous": g.trend.previous, "change_pct": g.trend.change_pct, "direction": g.trend.direction()},
                "first_seen": g.first_seen,
                "last_seen": g.last_seen,
                "fingerprint_first_seen": g.fingerprint_first_seen,
                "users": distinct(g.users),
                "tenants": distinct(g.tenants),
                "hosts": distinct(g.hosts),
                "examples": g.examples,
                "merged": g.merged,
                "urgency": {
                    "score": g.urgency.score, "severity": g.urgency.severity, "spread": g.urgency.spread,
                    "growth": g.urgency.growth, "newness": g.urgency.newness, "recency": g.urgency.recency,
                    "steady_noise": g.urgency.steady_noise,
                },
                "next": g.next,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Answers ranked questions about errors from the rollup, through any [`Database`].
pub struct RollupQuery {
    db: Box<dyn Database>,
    wait: Duration,
    max_rows: usize,
}

struct Acc {
    key: Vec<(String, String)>,
    fingerprint: String,
    service: String,
    label: String,
    count: i64,
    recent: i64,
    previous: i64,
    first_seen: i64,
    last_seen: i64,
    severity: i16,
    examples: Vec<String>,
    users: BTreeSet<String>,
    tenants: BTreeSet<String>,
    hosts: BTreeSet<String>,
    merged: i64,
}

fn text_set(v: Option<&String>, what: &str) -> Result<Vec<String>, QueryError> {
    match text_json(v, what)? {
        Value::Array(items) => items
            .into_iter()
            .map(|i| {
                i.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| QueryError::MalformedRow(format!("{what} holds a non-string")))
            })
            .collect(),
        _ => Err(QueryError::MalformedRow(format!("{what} is not a list"))),
    }
}

fn array_literal(items: &BTreeSet<String>) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| format!("\"{}\"", i.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", quoted.join(","))
}

/// What the urgency score is computed from.
#[derive(Debug, Clone, Copy)]
pub struct UrgencyInputs {
    /// The highest OTLP severity number seen.
    pub severity: i16,
    pub tenants: Distinct,
    pub users: Distinct,
    pub hosts: Distinct,
    pub trend: Trend,
    /// 20 first seen inside the window, 12 first seen after the latest deploy, else 0.
    pub newness: i32,
    /// Seen in the last five minutes.
    pub seen_recently: bool,
    /// Present at a flat rate for the seven days before.
    pub steady: bool,
}

/// The urgency of a group. Pure and deterministic: the same inputs give the same parts and the same score.
pub fn urgency(i: &UrgencyInputs) -> Urgency {
    fn tier(n: usize) -> i32 {
        match n {
            100.. => 8,
            20..=99 => 6,
            5..=19 => 4,
            2..=4 => 2,
            _ => 0,
        }
    }
    let severity = match i.severity {
        21.. => 25,
        17..=20 => 15,
        _ => 0,
    };
    let spread = tier(i.tenants.count) + tier(i.users.count) + tier(i.hosts.count);
    let growth = match (i.trend.previous, i.trend.recent) {
        (_, 0) => 0,
        (0, _) => 10,
        _ => match i.trend.change_pct.unwrap_or(0) {
            300.. => 20,
            100..=299 => 14,
            50..=99 => 8,
            1..=49 => 4,
            _ => 0,
        },
    };
    let recency = if i.seen_recently { 10 } else { 0 };
    let steady_noise = if i.steady { -25 } else { 0 };
    let total = severity + spread + growth + i.newness + recency + steady_noise;
    Urgency {
        score: total.clamp(0, 100) as u8,
        severity,
        spread,
        growth,
        newness: i.newness,
        recency,
        steady_noise,
    }
}

impl RollupQuery {
    /// `db` connects as a role that may `SELECT` from `episodes.error_rollups`.
    pub fn new(db: Box<dyn Database>) -> RollupQuery {
        RollupQuery {
            db,
            wait: Duration::from_secs(5),
            max_rows: DEFAULT_MAX_ROLLUP_ROWS,
        }
    }

    /// Read at most this many rollup rows per question. Zero is treated as one.
    pub fn with_max_rows(mut self, max_rows: usize) -> RollupQuery {
        self.max_rows = max_rows.max(1);
        self
    }

    /// The most urgent, frequent, newest or widespread errors for `caller`, grouped by `q.by`.
    ///
    /// A tenant caller sees its own tenant only and cannot group by or filter on another tenant. Only an
    /// operator caller may group by `tenant`.
    pub fn top(&self, caller: &Caller, q: &TopQuery) -> Result<TopResult, QueryError> {
        if !caller.can_read() {
            return Err(QueryError::Forbidden(format!(
                "the caller does not hold the {READ_ROLE} role"
            )));
        }
        let problems = caller.problems();
        if !problems.is_empty() {
            return Err(QueryError::Caller(problems));
        }
        let problems = q.problems();
        if !problems.is_empty() {
            return Err(QueryError::InvalidQuery(problems));
        }
        if let Some(own) = &caller.tenant {
            if q.by.iter().any(|d| d == "tenant") {
                return Err(QueryError::Forbidden(
                    "only an operator caller may group by tenant".into(),
                ));
            }
            if q.filters.iter().any(|(d, v)| d == "tenant" && v != own) {
                return Err(QueryError::Forbidden(
                    "a tenant caller may only filter on its own tenant".into(),
                ));
            }
        }

        let now_min = q.now_unix_nano.div_euclid(rollup::BUCKET_NANOS);
        let window = i64::from(q.window_minutes);
        let from_min = now_min - window + 1;
        let quarter = (window / 4).max(1);
        let filter_for = |dim: &str| -> Option<&str> {
            q.filters
                .iter()
                .rev()
                .find(|(d, _)| d == dim)
                .map(|(_, v)| v.as_str())
        };
        let only_fingerprint = filter_for(FINGERPRINT);
        let (from_text, now_text, sev_text) = (
            from_min.to_string(),
            now_min.to_string(),
            q.min_severity.to_string(),
        );
        let limit_text = (self.max_rows + 1).to_string();
        let mut params: Vec<Option<&str>> = vec![
            Some(&from_text),
            Some(&now_text),
            caller.tenant.as_deref(),
            Some(&sev_text),
        ];
        params.extend(rollup::DIMS.iter().map(|d| filter_for(d)));
        params.push(Some(&limit_text));

        let mut c = self.db.session(self.wait)?;
        let rows = c.query(TOP_ROWS_SQL, &params)?;
        let mut rows_read = rows.len();
        let truncated = rows.len() > self.max_rows;

        let by_idx: Vec<usize> =
            q.by.iter()
                .filter_map(|d| rollup::DIMS.iter().position(|x| x == d))
                .collect();
        let mut groups: BTreeMap<(String, Vec<String>), Acc> = BTreeMap::new();
        for row in rows.into_iter().take(self.max_rows) {
            if row.len() != TOP_ROW_COLS {
                return Err(QueryError::MalformedRow(format!(
                    "rollup row has {} columns, expected {TOP_ROW_COLS}",
                    row.len()
                )));
            }
            let bucket = text_i64(row[0].as_ref(), "bucket_min")?;
            let fingerprint = text(row[1].as_ref(), "fingerprint")?;
            if only_fingerprint.is_some_and(|f| f != fingerprint) {
                continue;
            }
            let overflow = text(row[2].as_ref(), "overflow")? == "true";
            let dims: Vec<String> = (0..rollup::DIMS.len())
                .map(|i| {
                    let v = row[3 + i].clone().unwrap_or_default();
                    if overflow && i != rollup::TENANT_DIM {
                        rollup::OTHER.to_string()
                    } else {
                        v
                    }
                })
                .collect();
            let count = text_i64(row[14].as_ref(), "count")?;
            let first = text_i64(row[15].as_ref(), "first_seen")?;
            let last = text_i64(row[16].as_ref(), "last_seen")?;
            let severity = text_i16(row[17].as_ref(), "severity")?;
            let examples = text_set(row[18].as_ref(), "examples")?;
            let users = text_set(row[19].as_ref(), "users")?;
            let tenants = text_set(row[20].as_ref(), "tenants")?;
            let hosts = text_set(row[21].as_ref(), "hosts")?;
            let merged = text_i64(row[22].as_ref(), "merged")?;
            let key_values: Vec<String> = by_idx.iter().map(|&i| dims[i].clone()).collect();
            let acc = groups
                .entry((fingerprint.clone(), key_values.clone()))
                .or_insert_with(|| Acc {
                    key: by_idx
                        .iter()
                        .zip(&key_values)
                        .map(|(&i, v)| (rollup::DIMS[i].to_string(), v.clone()))
                        .collect(),
                    fingerprint,
                    service: dims[0].clone(),
                    label: row[13].clone().unwrap_or_default(),
                    count: 0,
                    recent: 0,
                    previous: 0,
                    first_seen: i64::MAX,
                    last_seen: i64::MIN,
                    severity: 0,
                    examples: Vec::new(),
                    users: BTreeSet::new(),
                    tenants: BTreeSet::new(),
                    hosts: BTreeSet::new(),
                    merged: 0,
                });
            acc.count += count;
            if bucket > now_min - quarter {
                acc.recent += count;
            } else if bucket > now_min - 2 * quarter {
                acc.previous += count;
            }
            acc.first_seen = acc.first_seen.min(first);
            acc.last_seen = acc.last_seen.max(last);
            acc.severity = acc.severity.max(severity);
            for e in examples {
                if acc.examples.len() < rollup::MAX_EXAMPLES && !acc.examples.contains(&e) {
                    acc.examples.push(e);
                }
            }
            acc.users.extend(users);
            acc.tenants.extend(tenants);
            acc.hosts.extend(hosts);
            acc.merged += merged;
        }

        // History for the fingerprints in view: when each was first seen, its last seven full days, and the
        // deployments of its services. Each statement returns a few rows per fingerprint, not per raw span.
        let fingerprints: BTreeSet<String> = groups.keys().map(|(f, _)| f.clone()).collect();
        let services: BTreeSet<String> = groups.values().map(|a| a.service.clone()).collect();
        let mut first_seen: BTreeMap<String, i64> = BTreeMap::new();
        let mut daily: BTreeMap<String, BTreeMap<i64, i64>> = BTreeMap::new();
        let mut deploys: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        if !groups.is_empty() {
            let fp_list = array_literal(&fingerprints);
            let svc_list = array_literal(&services);
            let today = now_min.div_euclid(1440);
            let (day_from, day_to) = (
                ((today - 7) * 1440).to_string(),
                (today * 1440 - 1).to_string(),
            );
            let tenant = caller.tenant.as_deref();
            let history = c.query(FIRST_SEEN_SQL, &[Some(&fp_list), tenant])?;
            rows_read += history.len();
            for r in &history {
                if r.len() != 2 {
                    return Err(QueryError::MalformedRow("first seen row".into()));
                }
                first_seen.insert(
                    text(r[0].as_ref(), "fingerprint")?,
                    text_i64(r[1].as_ref(), "first_seen")?,
                );
            }
            let days = c.query(
                DAILY_SQL,
                &[Some(&fp_list), tenant, Some(&day_from), Some(&day_to)],
            )?;
            rows_read += days.len();
            for r in &days {
                if r.len() != 3 {
                    return Err(QueryError::MalformedRow("daily row".into()));
                }
                daily
                    .entry(text(r[0].as_ref(), "fingerprint")?)
                    .or_default()
                    .insert(
                        text_i64(r[1].as_ref(), "day")?,
                        text_i64(r[2].as_ref(), "count")?,
                    );
            }
            let dep = c.query(DEPLOYS_SQL, &[Some(&svc_list), tenant])?;
            rows_read += dep.len();
            for r in &dep {
                if r.len() != 3 {
                    return Err(QueryError::MalformedRow("deployment row".into()));
                }
                deploys
                    .entry(text(r[0].as_ref(), "service")?)
                    .or_default()
                    .push(text_i64(r[2].as_ref(), "first_seen")?);
            }
        }

        let window_start_ns = from_min * rollup::BUCKET_NANOS;
        let recent_ns = (now_min - RECENT_MINUTES + 1) * rollup::BUCKET_NANOS;
        let today = now_min.div_euclid(1440);
        let mut out: Vec<Group> = groups
            .into_values()
            .map(|a| {
                let fp_first = first_seen
                    .get(&a.fingerprint)
                    .copied()
                    .unwrap_or(a.first_seen)
                    .min(a.first_seen);
                let trend = Trend {
                    recent: a.recent,
                    previous: a.previous,
                    change_pct: (a.previous > 0)
                        .then(|| (a.recent - a.previous) * 100 / a.previous),
                };
                let latest_deploy = deploys
                    .get(&a.service)
                    .filter(|d| d.len() >= 2)
                    .and_then(|d| d.iter().max().copied());
                let newness = if fp_first >= window_start_ns {
                    20
                } else if latest_deploy.is_some_and(|d| fp_first >= d) {
                    12
                } else {
                    0
                };
                let steady = daily.get(&a.fingerprint).is_some_and(|d| {
                    let counts: Vec<i64> = (today - 7..today)
                        .filter_map(|day| d.get(&day).copied())
                        .collect();
                    counts.len() == 7
                        && counts.iter().max().copied().unwrap_or(0)
                            <= 2 * counts.iter().min().copied().unwrap_or(0)
                });
                let (tenants, users, hosts) = (
                    Distinct::of(&a.tenants),
                    Distinct::of(&a.users),
                    Distinct::of(&a.hosts),
                );
                let u = urgency(&UrgencyInputs {
                    severity: a.severity,
                    tenants,
                    users,
                    hosts,
                    trend,
                    newness,
                    seen_recently: a.last_seen >= recent_ns,
                    steady,
                });
                let next = match a.examples.first() {
                    Some(e) => format!(
                        "melt telemetry explain {}",
                        e.split(':').next().unwrap_or(e)
                    ),
                    None => "melt telemetry top (no example id was kept)".into(),
                };
                Group {
                    key: a.key,
                    fingerprint: a.fingerprint,
                    service: a.service,
                    label: a.label,
                    count: a.count,
                    rate_per_min: (a.count as f64 / window as f64 * 100.0).round() / 100.0,
                    trend,
                    first_seen: a.first_seen,
                    last_seen: a.last_seen,
                    fingerprint_first_seen: fp_first,
                    users,
                    tenants,
                    hosts,
                    examples: a.examples,
                    merged: a.merged,
                    urgency: u,
                    next,
                }
            })
            .collect();
        let spread = |g: &Group| g.users.count + g.tenants.count + g.hosts.count;
        out.sort_by(|a, b| {
            let ord = match q.rank_by {
                RankBy::Urgency => b.urgency.score.cmp(&a.urgency.score),
                RankBy::Count => b.count.cmp(&a.count),
                RankBy::Rate => b.trend.recent.cmp(&a.trend.recent),
                RankBy::New => b.fingerprint_first_seen.cmp(&a.fingerprint_first_seen),
                RankBy::Spread => spread(b).cmp(&spread(a)),
            };
            ord.then(b.count.cmp(&a.count))
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
                .then_with(|| a.key.cmp(&b.key))
        });
        out.truncate(q.limit);
        Ok(TopResult {
            groups: out,
            rows_read,
            truncated,
        })
    }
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
