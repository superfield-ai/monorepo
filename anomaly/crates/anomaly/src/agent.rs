//! The agent reading surface: `top`, `findings`, `search`, `trace`, `explain`, `changes` and `metrics`, built on
//! [`TraceQuery`], [`RollupQuery`], [`MetricQuery`] and [`Analyzer`]. The reader is an AI agent with a small context window,
//! usually starting from a symptom and rarely from a trace id.
//!
//! Every command returns one JSON object with:
//! - `schema` ([`SCHEMA`]) and `command`;
//! - `items`, in a fixed order (severity, then time, then id), each with a `next` string that is the exact
//!   command to run for more detail;
//! - `shown`, `omitted` and `next_cursor`: the object stays inside the byte budget ([`DEFAULT_BUDGET`]), and
//!   rows that did not fit are counted in `omitted` and reached by passing `next_cursor` back as `--cursor`.
//!   `next_command` is that command, ready to run. A cursor is an offset into the ordered list, so it is
//!   stable while the data under it does not change.
//!
//! Every command is read only. Every command is tenant scoped through [`Caller`]: a tenant caller's SQL carries
//! its tenant, so another tenant's rows never leave the database. Text that reaches the output is scrubbed again
//! with [`crate::scrub`], so a row stored before a scrub rule existed is still redacted on read. Durations are
//! in milliseconds, times are UTC ISO 8601.
//!
//! `explain` is built without a model. It names facts and the span id each came from. When a fact is missing
//! it says `inconclusive` and lists what it could not see.

use crate::analysis::{fingerprint, AnalysisConfig, AnalysisError, Analyzer, FindingKind};
use crate::metrics::{MetricQuery, SeriesRequest};
use crate::model::{LogRow, Row, SpanRow};
use crate::query::{
    Caller, QueryError, RankBy, RollupQuery, TopQuery, Trace, TraceQuery, FINGERPRINT, MAX_LIMIT,
    READ_ROLE,
};
use crate::rollup::{self, is_error_span};
use crate::scrub::{scrub_row, scrub_str, scrub_value};
use crate::store::{Database, StoreError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// The version of every command's output.
pub const SCHEMA: &str = "melt.telemetry/1";
/// Bytes one output may take unless the caller asks for another budget.
pub const DEFAULT_BUDGET: usize = 8192;
/// The smallest budget that is honoured.
pub const MIN_BUDGET: usize = 1024;
/// Sibling calls with the same name, service and outcome are collapsed into one row from this many.
pub const COLLAPSE_MIN: usize = 3;
/// Longest text one field carries, in characters.
const CLIP: usize = 160;
/// Hours of changes `explain` looks back.
pub const CHANGES_LOOKBACK_HOURS: i64 = 24;
/// Days of history `explain` counts the fingerprint over.
pub const PRIOR_DAYS: i64 = 7;
/// Most traces one `search` page asks the database for.
pub const MAX_SEARCH_LIMIT: usize = 100;
/// Most rows one `changes` or `findings` page asks for.
pub const MAX_PAGE: usize = 200;

const NANOS_PER_MIN: i64 = 60_000_000_000;
const NANOS_PER_HOUR: i64 = 60 * NANOS_PER_MIN;

/// Traces matching the filters, newest first. `$1` tenant (null for all), `$2` earliest span start, `$3`
/// service, `$4` and `$5` attribute keys and values as text array literals (all must match one span), `$6` a
/// LIKE pattern for the span name or status message (null for none), `$7` `error` to keep traces with a
/// failing span (null for any), `$8` shortest trace duration in ns, `$9` limit, `$10` offset. Every column is
/// text: trace id, start, end, span count, failing span count, root name, services joined by commas, first
/// failing status message.
pub const SEARCH_SQL: &str = "select s.trace_id, min(s.start_unix_nano)::text, max(s.end_unix_nano)::text, count(*)::text, (count(*) filter (where s.status_code = 2))::text, coalesce(min(s.name) filter (where s.parent_span_id is null), ''), coalesce(string_agg(distinct s.resource ->> 'service.name', ','), ''), coalesce(min(s.status_message) filter (where s.status_code = 2), '') from episodes.spans s where s.start_unix_nano >= $2::bigint and ($1::text is null or s.tenant = $1::text) and s.trace_id in (select m.trace_id from episodes.spans m where ($1::text is null or m.tenant = $1::text) and m.start_unix_nano >= $2::bigint and ($3::text is null or m.resource ->> 'service.name' = $3::text) and ($6::text is null or m.name ilike $6::text or m.status_message ilike $6::text) and not exists (select 1 from unnest($4::text[], $5::text[]) as f(k, v) where coalesce(m.attributes ->> f.k, m.resource ->> f.k, (select e -> 'attributes' ->> f.k from jsonb_array_elements(m.events) e where e ->> 'name' = 'exception' limit 1)) is distinct from f.v)) group by s.trace_id having ($7::text is null or count(*) filter (where s.status_code = 2) > 0) and max(s.end_unix_nano) - min(s.start_unix_nano) >= $8::bigint order by min(s.start_unix_nano) desc, s.trace_id limit $9::bigint offset $10::bigint";
/// Columns [`SEARCH_SQL`] returns.
pub const SEARCH_COLS: usize = 8;
/// Deployments, restarts and rollbacks, newest first. `$1` tenant, `$2` and `$3` first and last span start in ns,
/// `$4` services as a text array literal (null for all), `$5` limit, `$6` offset. Every column is text: span id,
/// trace id, span name, start, status code, service, version, commit, deployment id.
pub const CHANGES_SQL: &str = "select span_id, trace_id, name, start_unix_nano::text, status_code::text, coalesce(attributes ->> 'melt.service', resource ->> 'service.name', ''), coalesce(resource ->> 'service.version', ''), coalesce(resource ->> 'vcs.ref.head.revision', ''), coalesce(resource ->> 'deployment.id', '') from episodes.spans where name in ('melt.runtime.deploy', 'melt.runtime.restart', 'melt.runtime.rollback') and start_unix_nano >= $2::bigint and start_unix_nano <= $3::bigint and ($1::text is null or tenant = $1::text) and ($4::text[] is null or coalesce(attributes ->> 'melt.service', resource ->> 'service.name', '') = any($4::text[])) order by start_unix_nano desc, span_id limit $5::bigint offset $6::bigint";
/// Columns [`CHANGES_SQL`] returns.
pub const CHANGES_COLS: usize = 9;
/// The traces that hold a span id. `$1` span id, `$2` tenant. At most two rows.
pub const SPAN_TRACE_SQL: &str = "select distinct trace_id from episodes.spans where span_id = $1 and ($2::text is null or tenant = $2::text) order by trace_id limit 2";
/// How often a fingerprint was seen in a span of minutes. `$1` fingerprint, `$2` tenant, `$3` first minute, `$4`
/// minute to stop before. One row: count, first seen, last seen (zero when never seen).
pub const PRIOR_SQL: &str = "select coalesce(sum(count), 0)::text, coalesce(min(first_seen), 0)::text, coalesce(max(last_seen), 0)::text from episodes.error_rollups where fingerprint = $1 and ($2::text is null or tenant = $2::text) and bucket_min >= $3::bigint and bucket_min < $4::bigint";

/// Runtime span names that are changes, and the word `changes` prints for each.
pub const CHANGE_KINDS: [(&str, &str); 3] = [
    ("melt.runtime.deploy", "deployment"),
    ("melt.runtime.restart", "restart"),
    ("melt.runtime.rollback", "rollback"),
];
/// How a metric crosses its threshold: a gauge falls below it, or a cumulative sum rises at all in the window.
#[derive(Clone, Copy)]
enum MetricRule {
    Below,
    Rises,
}
/// The series `explain` reads for each host: name, rule, limit (for `Below`) and what a crossing means.
const METRIC_CHECKS: [(&str, MetricRule, f64, &str); 4] = [
    (
        "system.memory.available",
        MetricRule::Below,
        268_435_456.0,
        "the host is low on memory",
    ),
    (
        "system.filesystem.available",
        MetricRule::Below,
        1_073_741_824.0,
        "the disk is nearly full",
    ),
    (
        "container.cpu.throttled_time",
        MetricRule::Rises,
        0.0,
        "the container was throttled",
    ),
    (
        "container.memory.oom_kills",
        MetricRule::Rises,
        0.0,
        "the kernel killed a process for memory",
    ),
];
/// Minutes before the trace and after it that the metric window covers.
const METRIC_LEAD_MIN: i64 = 10;
const METRIC_LAG_MIN: i64 = 5;
/// Hosts one trace reads series for at most.
const MAX_METRIC_HOSTS: usize = 3;
/// Attribute key prefixes that count as container or host usage on a span.
const USAGE_PREFIXES: [&str; 8] = [
    "container.cpu",
    "container.memory",
    "container.io",
    "container.pids",
    "container.usage",
    "host.cpu",
    "host.memory",
    "process.memory",
];

/// The attribute a dimension reads, as in the rollup.
pub fn dimension_key(dim: &str) -> Option<&'static str> {
    Some(match dim {
        "service" => "service.name",
        "version" => "service.version",
        "deployment" => "deployment.id",
        "host" => "host.name",
        "container" => "container.id",
        "tenant" => "tenant.id",
        "project" => "project",
        "route" => "http.route",
        "error_type" => "exception.type",
        "user" => "enduser.pseudo.id",
        _ => return None,
    })
}

/// Parse `500ms`, `30s`, `15m`, `2h` or `7d` into nanoseconds. Zero and overflow are refused.
pub fn parse_duration(text: &str) -> Option<i64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (digits, unit) = text.split_at(split);
    let n: i64 = digits.parse().ok().filter(|n| *n > 0)?;
    let per = match unit {
        "ms" => 1_000_000,
        "s" => 1_000_000_000,
        "m" => NANOS_PER_MIN,
        "h" => NANOS_PER_HOUR,
        "d" => 24 * NANOS_PER_HOUR,
        _ => return None,
    };
    n.checked_mul(per)
}

/// UTC ISO 8601 with seconds, for a unix time in nanoseconds.
pub fn iso(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn ms(ns: i64) -> f64 {
    (ns.max(0) as f64 / 1_000.0).round() / 1_000.0
}

fn clip(s: &str) -> String {
    let s = scrub_str(s);
    if s.chars().count() <= CLIP {
        s
    } else {
        let mut out: String = s.chars().take(CLIP - 1).collect();
        out.push('…');
        out
    }
}

fn array_literal<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = items
        .into_iter()
        .map(|i| format!("\"{}\"", i.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", quoted.join(","))
}

fn like_pattern(text: &str) -> String {
    let mut out = String::from("%");
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn invalid(problem: impl Into<String>) -> QueryError {
    QueryError::InvalidQuery(vec![problem.into()])
}

fn store_error(e: AnalysisError) -> QueryError {
    match e {
        AnalysisError::Config(p) => QueryError::InvalidQuery(p),
        other => QueryError::Store(StoreError::new(None, other.to_string())),
    }
}

fn int(row: &[Option<String>], i: usize, what: &str) -> Result<i64, QueryError> {
    row.get(i)
        .and_then(|v| v.as_deref())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| QueryError::MalformedRow(format!("{what} is not an integer")))
}

fn string(row: &[Option<String>], i: usize) -> String {
    row.get(i).cloned().flatten().unwrap_or_default()
}

fn offset_of(cursor: Option<&str>) -> Result<usize, QueryError> {
    match cursor {
        None => Ok(0),
        Some(c) => c
            .strip_prefix('c')
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| invalid(format!("cursor {c:?} is not one this tool printed"))),
    }
}

fn service_of(resource: &Value) -> String {
    resource
        .get("service.name")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

/// A command's answer. `empty` is true when there is nothing to show and nothing omitted: exit code 3.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub json: Value,
    pub empty: bool,
}

/// Fit `items` in `budget` bytes. `beyond` rows exist after the list. `base` is the command that produced the
/// list, so `next_command` can continue it.
fn fit(
    base: &str,
    command: &str,
    header: Vec<(&str, Value)>,
    items: Vec<Value>,
    beyond: usize,
    offset: usize,
    budget: usize,
) -> Reply {
    let budget = budget.max(MIN_BUDGET);
    let build = |n: usize| -> Value {
        let omitted = items.len() - n + beyond;
        let mut m = Map::new();
        m.insert("schema".into(), json!(SCHEMA));
        m.insert("command".into(), json!(command));
        for (k, v) in &header {
            m.insert((*k).into(), v.clone());
        }
        m.insert("shown".into(), json!(n));
        m.insert("omitted".into(), json!(omitted));
        if omitted > 0 {
            m.insert("next_cursor".into(), json!(format!("c{}", offset + n)));
            m.insert(
                "next_command".into(),
                json!(format!("{base} --cursor c{}", offset + n)),
            );
        } else {
            m.insert("next_cursor".into(), Value::Null);
        }
        m.insert("items".into(), Value::Array(items[..n].to_vec()));
        Value::Object(m)
    };
    let base_len = build(0).to_string().len() + 48;
    let mut used = base_len;
    let mut n = 0;
    for item in &items {
        used += item.to_string().len() + 1;
        if used > budget {
            break;
        }
        n += 1;
    }
    // Always make progress: a first row too big for the budget still prints, clipped by its own fields.
    n = n.max(items.len().min(1));
    while n > 1 && build(n).to_string().len() > budget {
        n -= 1;
    }
    Reply {
        empty: items.is_empty() && beyond == 0,
        json: build(n),
    }
}

/// Which view `trace` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceView {
    /// The tree with the critical path marked, failing spans first, repeated siblings collapsed.
    #[default]
    Summary,
    /// Every span in the tree and every log, paged.
    Full,
    /// Today's flat output with OTLP column names. It has no `schema`, no budget and no cursor.
    Raw,
}

/// `top`: the most urgent error groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopArgs {
    pub by: Vec<String>,
    pub since_ns: i64,
    pub rank_by: RankBy,
    pub filters: Vec<(String, String)>,
    pub min_severity: i16,
    pub limit: usize,
    pub cursor: Option<String>,
}

impl Default for TopArgs {
    /// `--by service,error_type --rank-by urgency --limit 10 --since 1h`.
    fn default() -> TopArgs {
        TopArgs {
            by: vec!["service".into(), "error_type".into()],
            since_ns: NANOS_PER_HOUR,
            rank_by: RankBy::Urgency,
            filters: Vec::new(),
            min_severity: 0,
            limit: 10,
            cursor: None,
        }
    }
}

/// `search`: traces by service, status, duration, attribute, text and time, plus the rollup dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchArgs {
    pub service: Option<String>,
    pub error_only: bool,
    pub min_duration_ns: i64,
    /// `(key, value)` attribute filters. A rollup dimension name is mapped to its attribute key.
    pub attrs: Vec<(String, String)>,
    pub text: Option<String>,
    pub since_ns: i64,
    pub limit: usize,
    pub cursor: Option<String>,
}

impl Default for SearchArgs {
    fn default() -> SearchArgs {
        SearchArgs {
            service: None,
            error_only: false,
            min_duration_ns: 0,
            attrs: Vec::new(),
            text: None,
            since_ns: 24 * NANOS_PER_HOUR,
            limit: 20,
            cursor: None,
        }
    }
}

/// Reads the store for an agent. `make` hands out a fresh database handle for each query a command makes.
pub struct Agent {
    make: Box<dyn Fn() -> Box<dyn Database> + Send + Sync>,
    now_unix_nano: i64,
    budget: usize,
    wait: Duration,
}

impl Agent {
    /// `now_unix_nano` is the end of every window, so one run is deterministic.
    pub fn new(
        make: impl Fn() -> Box<dyn Database> + Send + Sync + 'static,
        now_unix_nano: i64,
    ) -> Agent {
        Agent {
            make: Box::new(make),
            now_unix_nano,
            budget: DEFAULT_BUDGET,
            wait: Duration::from_secs(5),
        }
    }

    /// Keep each output inside this many bytes. Below [`MIN_BUDGET`] it is raised to it.
    pub fn with_budget(mut self, bytes: usize) -> Agent {
        self.budget = bytes.max(MIN_BUDGET);
        self
    }

    fn authorize(&self, caller: &Caller) -> Result<(), QueryError> {
        if !caller.can_read() {
            return Err(QueryError::Forbidden(format!(
                "the caller does not hold the {READ_ROLE} role"
            )));
        }
        let problems = caller.problems();
        if !problems.is_empty() {
            return Err(QueryError::Caller(problems));
        }
        Ok(())
    }

    fn rows(
        &self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, QueryError> {
        let db = (self.make)();
        let mut session = db.session(self.wait)?;
        Ok(session.query(sql, params)?)
    }

    // -----------------------------------------------------------------------------------------------------
    // metrics
    // -----------------------------------------------------------------------------------------------------

    /// A summary of each series of one metric over the last `since_ns`: the count, min, max and latest value,
    /// and the exemplars, each with the `explain` command for its trace. It never prints the points.
    pub fn metrics(
        &self,
        caller: &Caller,
        name: &str,
        service: Option<&str>,
        since_ns: i64,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        if limit == 0 || limit > MAX_PAGE {
            return Err(invalid(format!("limit must be 1 to {MAX_PAGE}")));
        }
        let offset = offset_of(cursor)?;
        let labels = service
            .map(|s| vec![("service.name".to_string(), s.to_string())])
            .unwrap_or_default();
        let result = MetricQuery::new((self.make)()).series(
            caller,
            &SeriesRequest {
                name: name.to_string(),
                labels,
                from_unix_nano: self.now_unix_nano.saturating_sub(since_ns),
                to_unix_nano: self.now_unix_nano,
            },
        )?;
        let total = result.series.len();
        let mut base = format!(
            "melt telemetry metrics {name} --since {}",
            self.window_text(since_ns)
        );
        if let Some(s) = service {
            base.push_str(&format!(" --service {s}"));
        }
        let items: Vec<Value> = result
            .series
            .iter()
            .skip(offset)
            .take(limit)
            .map(|s| {
                let latest = s.latest();
                let exemplars: Vec<Value> = s
                    .exemplars
                    .iter()
                    .take(3)
                    .map(|e| {
                        json!({
                            "trace_id": e.trace_id,
                            "value": e.value,
                            "at": iso(e.time_unix_nano),
                            "next": format!("melt telemetry explain {}", e.trace_id),
                        })
                    })
                    .collect();
                let next = match s.exemplars.first() {
                    Some(e) => format!("melt telemetry explain {}", e.trace_id),
                    None => base.clone(),
                };
                json!({
                    "labels": scrub_value(&s.labels),
                    "kind": s.kind.as_str(),
                    "unit": clip(&s.unit),
                    "count": s.points.len(),
                    "min": s.min(),
                    "max": s.max(),
                    "latest": latest.map(|p| p.value),
                    "latest_at": latest.map(|p| iso(p.time_unix_nano)),
                    "exemplars": exemplars,
                    "next": next,
                })
            })
            .collect();
        let beyond = total.saturating_sub(offset + items.len());
        Ok(fit(
            &base,
            "metrics",
            vec![
                ("metric", json!(clip(name))),
                ("window", json!(self.window_text(since_ns))),
                ("until", json!(iso(self.now_unix_nano))),
                ("truncated", json!(result.truncated)),
            ],
            items,
            beyond,
            offset,
            self.budget,
        ))
    }

    // -----------------------------------------------------------------------------------------------------
    // top
    // -----------------------------------------------------------------------------------------------------

    /// The most urgent error groups, with the latency outliers and orphan calls of the same window as their own
    /// kinds when the grouping and filters allow them.
    pub fn top(&self, caller: &Caller, a: &TopArgs) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        if a.limit == 0 || a.limit > MAX_LIMIT {
            return Err(invalid(format!("limit must be 1 to {MAX_LIMIT}")));
        }
        let offset = offset_of(a.cursor.as_deref())?;
        let window = u32::try_from(((a.since_ns + NANOS_PER_MIN - 1) / NANOS_PER_MIN).max(1))
            .map_err(|_| invalid("since is too long"))?;
        let mut q = TopQuery::new(self.now_unix_nano)
            .window_minutes(window)
            .rank_by(a.rank_by)
            .limit(MAX_LIMIT)
            .min_severity(a.min_severity);
        q.by = a.by.clone();
        q.filters = a.filters.clone();
        let result = RollupQuery::new((self.make)()).top(caller, &q)?;

        let mut rows: Vec<Value> = result.groups.iter().map(group_json).collect();
        let by_ok = a.by.iter().all(|d| d == "service" || d == "error_type");
        let filters_ok = a
            .filters
            .iter()
            .all(|(d, _)| d == "service" || d == FINGERPRINT);
        if by_ok && filters_ok {
            let service = a
                .filters
                .iter()
                .rev()
                .find(|(d, _)| d == "service")
                .map(|(_, v)| v.as_str());
            let print = a
                .filters
                .iter()
                .rev()
                .find(|(d, _)| d == FINGERPRINT)
                .map(|(_, v)| v.as_str());
            for f in self.extras(caller, a.since_ns, service)? {
                if print.is_none_or(|p| f.fingerprint == p) && f.kind != FindingKind::Error {
                    rows.push(f.to_json());
                }
            }
        }
        let total = rows.len();
        let end = (offset + a.limit).min(total);
        let page: Vec<Value> = rows
            .into_iter()
            .skip(offset)
            .take(end.saturating_sub(offset))
            .collect();
        let beyond = total - end.max(offset.min(total));
        let base = format!(
            "melt telemetry top --by {} --since {} --rank-by {} --limit {}",
            a.by.join(","),
            self.window_text(a.since_ns),
            rank_name(a.rank_by),
            a.limit
        ) + &a
            .filters
            .iter()
            .map(|(k, v)| format!(" --filter {k}={v}"))
            .collect::<String>();
        Ok(fit(
            &base,
            "top",
            vec![
                ("window", json!(self.window_text(a.since_ns))),
                ("until", json!(iso(self.now_unix_nano))),
                ("rank_by", json!(rank_name(a.rank_by))),
                ("by", json!(a.by)),
                ("rollup_rows_read", json!(result.rows_read)),
            ],
            page,
            beyond,
            offset,
            self.budget,
        ))
    }

    fn window_text(&self, ns: i64) -> String {
        if ns % (24 * NANOS_PER_HOUR) == 0 {
            format!("{}d", ns / (24 * NANOS_PER_HOUR))
        } else if ns % NANOS_PER_HOUR == 0 {
            format!("{}h", ns / NANOS_PER_HOUR)
        } else if ns % NANOS_PER_MIN == 0 {
            format!("{}m", ns / NANOS_PER_MIN)
        } else {
            format!("{}s", (ns + 999_999_999) / 1_000_000_000)
        }
    }

    // -----------------------------------------------------------------------------------------------------
    // findings
    // -----------------------------------------------------------------------------------------------------

    /// Error clusters, latency outliers and orphan calls of the last `since_ns`, without a trace id.
    pub fn findings(
        &self,
        caller: &Caller,
        since_ns: i64,
        service: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        if limit == 0 || limit > MAX_PAGE {
            return Err(invalid(format!("limit must be 1 to {MAX_PAGE}")));
        }
        let offset = offset_of(cursor)?;
        let all = self.extras(caller, since_ns, service)?;
        let total = all.len();
        let end = (offset + limit).min(total);
        let page: Vec<Value> = all
            .iter()
            .skip(offset)
            .take(end.saturating_sub(offset))
            .map(Finding::to_json)
            .collect();
        let mut base = format!(
            "melt telemetry findings --since {}",
            self.window_text(since_ns)
        );
        if let Some(s) = service {
            base.push_str(&format!(" --service {s}"));
        }
        Ok(fit(
            &base,
            "findings",
            vec![
                ("window", json!(self.window_text(since_ns))),
                ("until", json!(iso(self.now_unix_nano))),
            ],
            page,
            total - end.max(offset.min(total)),
            offset,
            self.budget,
        ))
    }

    /// The analyzer's findings of the window, ordered by kind, then last seen (newest first), then fingerprint.
    fn extras(
        &self,
        caller: &Caller,
        since_ns: i64,
        service: Option<&str>,
    ) -> Result<Vec<Finding>, QueryError> {
        let config = AnalysisConfig {
            tenant: caller.tenant.clone(),
            ..AnalysisConfig::default()
        };
        let analyzer = Analyzer::new((self.make)(), config).map_err(store_error)?;
        let from = self.now_unix_nano.saturating_sub(since_ns);
        let a = analyzer
            .peek(from, self.now_unix_nano)
            .map_err(store_error)?;
        let keep = |s: &str| service.is_none_or(|w| w == s);
        let mut out = Vec::new();
        for c in a.error_clusters.iter().filter(|c| keep(&c.service)) {
            out.push(Finding {
                kind: FindingKind::Error,
                fingerprint: fingerprint(FindingKind::Error, &c.service, &c.name, &c.message),
                service: c.service.clone(),
                label: clip(&format!("{}: {}", c.name, c.message)),
                count: c.count,
                first: c.first_end_unix_nano,
                last: c.last_end_unix_nano,
                trace: c.sample_trace_id.clone(),
                extra: Vec::new(),
            });
        }
        for o in a.latency_outliers.iter().filter(|o| keep(&o.service)) {
            out.push(Finding {
                kind: FindingKind::Latency,
                fingerprint: fingerprint(FindingKind::Latency, &o.service, &o.name, ""),
                service: o.service.clone(),
                label: clip(&o.name),
                count: o.count,
                first: o.first_end_unix_nano,
                last: o.last_end_unix_nano,
                trace: o.sample_trace_id.clone(),
                extra: vec![
                    ("samples", json!(o.samples)),
                    ("median_ms", json!(ms(o.median_ns))),
                    ("threshold_ms", json!(ms(o.threshold_ns))),
                    ("max_ms", json!(ms(o.max_ns))),
                ],
            });
        }
        for o in a.orphan_calls.iter().filter(|o| keep(&o.service)) {
            out.push(Finding {
                kind: FindingKind::Orphan,
                fingerprint: fingerprint(FindingKind::Orphan, &o.service, &o.name, ""),
                service: o.service.clone(),
                label: clip(&o.name),
                count: o.count,
                first: o.first_end_unix_nano,
                last: o.last_end_unix_nano,
                trace: o.sample_trace_id.clone(),
                extra: Vec::new(),
            });
        }
        out.sort_by(|a, b| {
            (a.kind, std::cmp::Reverse(a.last), &a.fingerprint).cmp(&(
                b.kind,
                std::cmp::Reverse(b.last),
                &b.fingerprint,
            ))
        });
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------------------
    // search
    // -----------------------------------------------------------------------------------------------------

    /// Traces that match, newest first, one row each.
    pub fn search(&self, caller: &Caller, a: &SearchArgs) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        if a.limit == 0 || a.limit > MAX_SEARCH_LIMIT {
            return Err(invalid(format!("limit must be 1 to {MAX_SEARCH_LIMIT}")));
        }
        if a.attrs
            .iter()
            .any(|(k, _)| k.is_empty() || k.contains('\0'))
        {
            return Err(invalid("an attribute key must not be empty"));
        }
        let offset = offset_of(a.cursor.as_deref())?;
        let since = self.now_unix_nano.saturating_sub(a.since_ns).to_string();
        let keys = array_literal(a.attrs.iter().map(|(k, _)| k.as_str()));
        let values = array_literal(a.attrs.iter().map(|(_, v)| v.as_str()));
        let pattern = a.text.as_deref().map(like_pattern);
        let (min, limit, off) = (
            a.min_duration_ns.to_string(),
            (a.limit + 1).to_string(),
            offset.to_string(),
        );
        let rows = self.rows(
            SEARCH_SQL,
            &[
                caller.tenant.as_deref(),
                Some(&since),
                a.service.as_deref(),
                Some(&keys),
                Some(&values),
                pattern.as_deref(),
                a.error_only.then_some("error"),
                Some(&min),
                Some(&limit),
                Some(&off),
            ],
        )?;
        let beyond = usize::from(rows.len() > a.limit);
        let mut items = Vec::new();
        for row in rows.iter().take(a.limit) {
            if row.len() != SEARCH_COLS {
                return Err(QueryError::MalformedRow(format!(
                    "search row has {} columns, expected {SEARCH_COLS}",
                    row.len()
                )));
            }
            let (start, end) = (int(row, 1, "start")?, int(row, 2, "end")?);
            let failing = int(row, 4, "failing")?;
            let trace = string(row, 0);
            let mut item = json!({
                "kind": "trace",
                "trace_id": trace,
                "start": iso(start),
                "duration_ms": ms(end - start),
                "spans": int(row, 3, "spans")?,
                "failing_spans": failing,
                "root": clip(&string(row, 5)),
                "services": string(row, 6).split(',').filter(|s| !s.is_empty()).map(clip).collect::<Vec<_>>(),
                "next": if failing > 0 {
                    format!("melt telemetry explain {trace}")
                } else {
                    format!("melt telemetry trace {trace}")
                },
            });
            if failing > 0 {
                item["first_error"] = json!(clip(&string(row, 7)));
            }
            items.push(item);
        }
        let mut base = format!(
            "melt telemetry search --since {} --limit {}",
            self.window_text(a.since_ns),
            a.limit
        );
        if let Some(s) = &a.service {
            base.push_str(&format!(" --service {s}"));
        }
        if a.error_only {
            base.push_str(" --status error");
        }
        if a.min_duration_ns > 0 {
            base.push_str(&format!(
                " --min-duration {}ms",
                a.min_duration_ns / 1_000_000
            ));
        }
        for (k, v) in &a.attrs {
            base.push_str(&format!(" --attr {k}={v}"));
        }
        if let Some(t) = &a.text {
            base.push_str(&format!(" --text {t}"));
        }
        Ok(fit(
            &base,
            "search",
            vec![
                ("window", json!(self.window_text(a.since_ns))),
                ("order", json!("newest first")),
            ],
            items,
            beyond,
            offset,
            self.budget,
        ))
    }

    // -----------------------------------------------------------------------------------------------------
    // trace
    // -----------------------------------------------------------------------------------------------------

    /// One trace. [`TraceView::Raw`] returns today's flat object, scrubbed on read.
    pub fn trace(
        &self,
        caller: &Caller,
        trace_id: &str,
        view: TraceView,
        cursor: Option<&str>,
        max_rows: usize,
    ) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        let offset = offset_of(cursor)?;
        let trace = scrubbed(
            TraceQuery::new((self.make)())
                .with_max_rows(max_rows)
                .trace(caller, trace_id)?,
        );
        if view == TraceView::Raw {
            return Ok(Reply {
                empty: trace.is_empty(),
                json: trace.to_json(),
            });
        }
        let id = trace.trace_id.clone();
        if trace.is_empty() {
            return Ok(Reply {
                empty: true,
                json: json!({"schema": SCHEMA, "command": "trace", "trace_id": id, "items": [], "shown": 0, "omitted": 0, "next_cursor": null}),
            });
        }
        let full = view == TraceView::Full;
        let tree = Tree::build(&trace.spans);
        let mut items = tree.items(!full);
        let wanted: BTreeSet<&str> = trace
            .spans
            .iter()
            .filter(|s| full || is_error_span(s))
            .map(|s| s.span_id.as_str())
            .collect();
        for log in trace.logs.iter().filter(|l| {
            l.span_id.as_deref().is_some_and(|s| wanted.contains(s))
                || (full && l.span_id.is_none())
        }) {
            items.push(log_item(log));
        }
        let services: BTreeSet<String> = trace
            .spans
            .iter()
            .map(|s| service_of(&s.resource))
            .collect();
        let header = vec![
            ("trace_id", json!(id)),
            ("view", json!(if full { "full" } else { "summary" })),
            ("duration_ms", json!(ms(tree.trace_duration()))),
            ("spans", json!(trace.spans.len())),
            (
                "failing_spans",
                json!(tree.fail.iter().filter(|f| **f).count()),
            ),
            ("orphans", json!(tree.orphan.iter().filter(|o| **o).count())),
            ("services", json!(services)),
            ("critical_path_ms", json!(ms(tree.critical_ms()))),
            ("truncated", json!(trace.truncated)),
        ];
        let base = format!(
            "melt telemetry trace {id}{}",
            if full { " --full" } else { " --summary" }
        );
        let page: Vec<Value> = items.into_iter().skip(offset).collect();
        Ok(fit(&base, "trace", header, page, 0, offset, self.budget))
    }

    // -----------------------------------------------------------------------------------------------------
    // changes
    // -----------------------------------------------------------------------------------------------------

    /// Deployments, restarts and rollbacks read from the `melt.runtime` spans.
    pub fn changes(
        &self,
        caller: &Caller,
        service: Option<&str>,
        since_ns: i64,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        if limit == 0 || limit > MAX_PAGE {
            return Err(invalid(format!("limit must be 1 to {MAX_PAGE}")));
        }
        let offset = offset_of(cursor)?;
        let services = service.map(|s| array_literal([s]));
        let (rows, beyond) = self.change_rows(
            caller,
            self.now_unix_nano.saturating_sub(since_ns),
            self.now_unix_nano,
            services.as_deref(),
            limit,
            offset,
        )?;
        let mut base = format!(
            "melt telemetry changes --since {}",
            self.window_text(since_ns)
        );
        if let Some(s) = service {
            base.push_str(&format!(" --service {s}"));
        }
        Ok(fit(
            &base,
            "changes",
            vec![
                ("window", json!(self.window_text(since_ns))),
                ("until", json!(iso(self.now_unix_nano))),
            ],
            rows.iter().map(Change::to_json).collect(),
            beyond,
            offset,
            self.budget,
        ))
    }

    fn change_rows(
        &self,
        caller: &Caller,
        from: i64,
        to: i64,
        services: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<Change>, usize), QueryError> {
        let (from, to, limit_text, off) = (
            from.to_string(),
            to.to_string(),
            (limit + 1).to_string(),
            offset.to_string(),
        );
        let rows = self.rows(
            CHANGES_SQL,
            &[
                caller.tenant.as_deref(),
                Some(&from),
                Some(&to),
                services,
                Some(&limit_text),
                Some(&off),
            ],
        )?;
        let beyond = usize::from(rows.len() > limit);
        let mut out = Vec::new();
        for row in rows.iter().take(limit) {
            if row.len() != CHANGES_COLS {
                return Err(QueryError::MalformedRow(format!(
                    "change row has {} columns, expected {CHANGES_COLS}",
                    row.len()
                )));
            }
            let name = string(row, 2);
            let kind = CHANGE_KINDS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, k)| *k)
                .unwrap_or("change");
            out.push(Change {
                span_id: string(row, 0),
                trace_id: string(row, 1),
                kind,
                time: int(row, 3, "start")?,
                failed: int(row, 4, "status")? == 2,
                service: string(row, 5),
                version: string(row, 6),
                commit: string(row, 7),
                deployment: string(row, 8),
            });
        }
        Ok((out, beyond))
    }

    // -----------------------------------------------------------------------------------------------------
    // explain
    // -----------------------------------------------------------------------------------------------------

    /// A short causal report for a trace id (32 hex) or a span id (16 hex).
    /// The series of the hosts (and containers) in `spans`, from [`METRIC_CHECKS`], that crossed their threshold
    /// between `METRIC_LEAD_MIN` minutes before `start` and `METRIC_LAG_MIN` after `end`. One item each, with `next`.
    fn threshold_metrics(
        &self,
        caller: &Caller,
        spans: &[SpanRow],
        start: i64,
        end: i64,
    ) -> Result<Vec<Value>, QueryError> {
        let resource_of = |key: &str| -> BTreeSet<String> {
            spans
                .iter()
                .filter_map(|s| s.resource.get(key).and_then(Value::as_str))
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect()
        };
        let hosts: Vec<String> = resource_of("host.name")
            .into_iter()
            .take(MAX_METRIC_HOSTS)
            .collect();
        let containers = resource_of("container.id");
        let from = start - METRIC_LEAD_MIN * NANOS_PER_MIN;
        let to = (end + METRIC_LAG_MIN * NANOS_PER_MIN).min(self.now_unix_nano);
        let window = self.window_text(self.now_unix_nano.saturating_sub(from));
        let query = MetricQuery::new((self.make)());
        let mut out = Vec::new();
        for host in &hosts {
            for (name, rule, limit, what) in METRIC_CHECKS {
                let mut labels = vec![("host.name".to_string(), host.clone())];
                let per_container = name.starts_with("container.");
                if per_container && containers.len() == 1 {
                    labels.push((
                        "container.id".into(),
                        containers.iter().next().cloned().unwrap_or_default(),
                    ));
                }
                let result = query.series(
                    caller,
                    &SeriesRequest {
                        name: name.to_string(),
                        labels,
                        from_unix_nano: from,
                        to_unix_nano: to,
                    },
                )?;
                for s in result.series {
                    let (Some(first), Some(last)) = (s.points.first(), s.latest()) else {
                        continue;
                    };
                    let (crossed, observed) = match rule {
                        MetricRule::Below => (s.min() < limit, s.min()),
                        MetricRule::Rises => (last.value > first.value, last.value - first.value),
                    };
                    if !crossed {
                        continue;
                    }
                    let at = s
                        .points
                        .iter()
                        .find(|p| match rule {
                            MetricRule::Below => p.value == observed,
                            MetricRule::Rises => p.value > first.value,
                        })
                        .map(|p| p.time_unix_nano)
                        .unwrap_or(last.time_unix_nano);
                    let text = match rule {
                        MetricRule::Below => {
                            format!("{name} on {host} fell to {observed}, below {limit} ({what})")
                        }
                        MetricRule::Rises => {
                            format!("{name} on {host} rose by {observed} in the window ({what})")
                        }
                    };
                    out.push(json!({
                        "kind": "metric",
                        "metric": name,
                        "host": host,
                        "labels": scrub_value(&s.labels),
                        "unit": clip(&s.unit),
                        "observed": observed,
                        "threshold": match rule { MetricRule::Below => json!(limit), MetricRule::Rises => json!(0) },
                        "at": iso(at),
                        "text": clip(&text),
                        "next": format!("melt telemetry metrics {name} --since {window}"),
                    }));
                }
            }
        }
        Ok(out)
    }

    pub fn explain(&self, caller: &Caller, id: &str) -> Result<Reply, QueryError> {
        self.authorize(caller)?;
        let id = id.trim().to_ascii_lowercase();
        if !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid(format!(
                "{id:?} is neither a trace id (32 hex) nor a span id (16 hex)"
            )));
        }
        let (trace_id, focus) = match id.len() {
            32 => (id.clone(), None),
            16 => {
                let rows = self.rows(SPAN_TRACE_SQL, &[Some(&id), caller.tenant.as_deref()])?;
                match rows.len() {
                    0 => {
                        return Ok(Reply {
                            empty: true,
                            json: json!({"schema": SCHEMA, "command": "explain", "id": id, "verdict": "inconclusive", "unseen": [format!("no span {id} is visible to this caller")], "items": [], "shown": 0, "omitted": 0, "next_cursor": null}),
                        })
                    }
                    1 => (string(&rows[0], 0), Some(id.clone())),
                    _ => {
                        return Err(invalid(format!(
                            "span id {id} is in more than one trace; pass a trace id"
                        )))
                    }
                }
            }
            _ => {
                return Err(invalid(format!(
                    "{id:?} is neither a trace id (32 hex) nor a span id (16 hex)"
                )))
            }
        };
        let trace = scrubbed(TraceQuery::new((self.make)()).trace(caller, &trace_id)?);
        if trace.is_empty() {
            return Ok(Reply {
                empty: true,
                json: json!({"schema": SCHEMA, "command": "explain", "id": id, "verdict": "inconclusive", "unseen": [format!("no span of trace {trace_id} is visible to this caller")], "items": [], "shown": 0, "omitted": 0, "next_cursor": null}),
            });
        }
        let tree = Tree::build(&trace.spans);
        let mut items: Vec<Value> = Vec::new();
        let mut unseen: Vec<String> = Vec::new();

        // The failing span: the earliest-ending failing span on the critical path, or the span asked about.
        let on_path: BTreeSet<usize> = tree.path.iter().copied().collect();
        let focus_idx = focus
            .as_deref()
            .and_then(|f| trace.spans.iter().position(|s| s.span_id == f));
        let failing = match focus_idx {
            Some(i) if tree.fail[i] => Some(i),
            _ => tree
                .path
                .iter()
                .copied()
                .filter(|i| tree.fail[*i])
                .min_by_key(|i| {
                    (
                        trace.spans[*i].end_unix_nano,
                        std::cmp::Reverse(tree.depth[*i]),
                    )
                }),
        };
        if let (Some(f), None) = (focus.as_deref(), focus_idx) {
            unseen.push(format!("span {f} is not in the stored part of its trace"));
        }
        for &i in tree.orphan_indices().iter() {
            let s = &trace.spans[i];
            unseen.push(format!(
                "span {} ({}, {}) names parent {} that is not stored: an orphan call with no propagated context, so the path above it is unknown",
                s.span_id,
                service_of(&s.resource),
                clip(&s.name),
                s.parent_span_id.as_deref().unwrap_or("")
            ));
        }
        if trace.truncated {
            unseen.push(
                "the trace has more rows than the query reads, so some spans are not seen".into(),
            );
        }

        let mut services: BTreeSet<String> = BTreeSet::new();
        let mut fingerprint_of_failure: Option<String> = None;
        match failing {
            Some(i) => {
                let s = &trace.spans[i];
                items.push(json!({
                    "kind": "failing_span",
                    "span_id": s.span_id,
                    "name": clip(&s.name),
                    "service": service_of(&s.resource),
                    "on_critical_path": on_path.contains(&i),
                    "text": format!("{} in {} is the first failing span{}", clip(&s.name), service_of(&s.resource), if on_path.contains(&i) { " on the critical path" } else { ", which is off the critical path" }),
                    "next": format!("melt telemetry search --service {} --status error", service_of(&s.resource)),
                }));
                let path = tree.path_to(i);
                let shown: Vec<Value> = path
                    .iter()
                    .take(12)
                    .map(|p| json!({"span_id": trace.spans[*p].span_id, "name": clip(&trace.spans[*p].name), "service": service_of(&trace.spans[*p].resource)}))
                    .collect();
                items.push(json!({
                    "kind": "path_from_root",
                    "span_id": s.span_id,
                    "spans": shown,
                    "elided": path.len().saturating_sub(12),
                    "next": format!("melt telemetry trace {trace_id} --summary"),
                }));
                items.push(error_item(s, &trace_id));
                for p in &path {
                    services.insert(service_of(&trace.spans[*p].resource));
                }
                fingerprint_of_failure = rollup::from_span(s).map(|c| c.fingerprint);
            }
            None => {
                unseen.push(if tree.fail.iter().any(|f| *f) {
                    "a span failed, but none on the critical path did".to_string()
                } else {
                    "no span in the trace failed".to_string()
                });
                for &p in &tree.path {
                    services.insert(service_of(&trace.spans[p].resource));
                }
            }
        }

        // What dominated the latency: the critical-path span with the most time of its own.
        let total = tree.trace_duration();
        if let Some(&d) = tree.path.iter().max_by_key(|i| {
            (
                tree.own[**i],
                std::cmp::Reverse(trace.spans[**i].span_id.clone()),
            )
        }) {
            if total > 0 {
                let s = &trace.spans[d];
                items.push(json!({
                    "kind": "dominant_latency",
                    "span_id": s.span_id,
                    "name": clip(&s.name),
                    "service": service_of(&s.resource),
                    "self_ms": ms(tree.own[d]),
                    "share_pct": tree.own[d] * 100 / total,
                    "trace_ms": ms(total),
                    "text": format!("{} spent {} ms of its own time, {}% of the {} ms trace", clip(&s.name), ms(tree.own[d]), tree.own[d] * 100 / total, ms(total)),
                    "next": format!("melt telemetry search --service {} --min-duration {}ms", service_of(&s.resource), (tree.own[d] / 1_000_000).max(1)),
                }));
            }
        }

        // Usage the spans of the involved services carry.
        let mut usage: BTreeMap<String, (String, Map<String, Value>)> = BTreeMap::new();
        for s in &trace.spans {
            let svc = service_of(&s.resource);
            if !services.contains(&svc) {
                continue;
            }
            let found: Map<String, Value> = [&s.attributes, &s.resource]
                .iter()
                .filter_map(|v| v.as_object())
                .flat_map(|m| m.iter())
                .filter(|(k, _)| USAGE_PREFIXES.iter().any(|p| k.starts_with(p)))
                .map(|(k, v)| (k.clone(), scrub_value(v)))
                .collect();
            if !found.is_empty() {
                usage.entry(svc).or_insert((s.span_id.clone(), found));
            }
        }
        for (svc, (span, attrs)) in usage {
            items.push(json!({
                "kind": "usage",
                "span_id": span,
                "service": svc,
                "attributes": attrs,
                "next": format!("melt telemetry changes --service {svc} --since 24h"),
            }));
        }

        // Recent changes of the services involved, before the trace began.
        let start = trace
            .spans
            .iter()
            .map(|s| s.start_unix_nano)
            .min()
            .unwrap_or(self.now_unix_nano);

        // Metric series of the same hosts over the trace's window that crossed a threshold.
        let end = trace
            .spans
            .iter()
            .map(|s| s.end_unix_nano)
            .max()
            .unwrap_or(start);
        match self.threshold_metrics(caller, &trace.spans, start, end) {
            Ok(found) => items.extend(found),
            Err(e) => unseen.push(clip(&format!("metric series could not be read: {e}"))),
        }
        if !services.is_empty() {
            let list = array_literal(services.iter().map(String::as_str));
            let (changes, _) = self.change_rows(
                caller,
                start - CHANGES_LOOKBACK_HOURS * NANOS_PER_HOUR,
                start,
                Some(&list),
                5,
                0,
            )?;
            for c in changes {
                items.push(c.to_json());
            }
        }

        // How often the same fingerprint was seen before.
        if let (Some(fp), Some(i)) = (&fingerprint_of_failure, failing) {
            let minute = start.div_euclid(NANOS_PER_MIN);
            let (from, to) = ((minute - PRIOR_DAYS * 1440).to_string(), minute.to_string());
            let rows = self.rows(
                PRIOR_SQL,
                &[Some(fp), caller.tenant.as_deref(), Some(&from), Some(&to)],
            )?;
            let row = rows.first().cloned().unwrap_or_default();
            let count = int(&row, 0, "count").unwrap_or(0);
            items.push(json!({
                "kind": "history",
                "span_id": trace.spans[i].span_id,
                "fingerprint": fp,
                "window_days": PRIOR_DAYS,
                "prior_count": count,
                "first_seen": (count > 0).then(|| iso(int(&row, 1, "first").unwrap_or(0))),
                "last_seen": (count > 0).then(|| iso(int(&row, 2, "last").unwrap_or(0))),
                "text": if count == 0 { format!("fingerprint {fp} was not seen in the {PRIOR_DAYS} days before this trace: it is new") } else { format!("fingerprint {fp} was seen {count} times in the {PRIOR_DAYS} days before this trace") },
                "next": format!("melt telemetry top --by host --filter fingerprint={fp}"),
            }));
        }

        let found = unseen.is_empty() && failing.is_some_and(|i| on_path.contains(&i));
        let header = vec![
            ("trace_id", json!(trace_id)),
            (
                "verdict",
                json!(if found { "found" } else { "inconclusive" }),
            ),
            (
                "unseen",
                json!(unseen.iter().map(|u| clip(u)).collect::<Vec<_>>()),
            ),
        ];
        Ok(fit(
            &format!("melt telemetry explain {id}"),
            "explain",
            header,
            items,
            0,
            0,
            self.budget,
        ))
    }
}

fn rank_name(r: RankBy) -> &'static str {
    match r {
        RankBy::Urgency => "urgency",
        RankBy::Count => "count",
        RankBy::Rate => "rate",
        RankBy::New => "new",
        RankBy::Spread => "spread",
    }
}

fn trend_word(direction: &str) -> &'static str {
    match direction {
        "up" => "rising",
        "down" => "falling",
        "flat" => "flat",
        "new" => "new",
        _ => "none",
    }
}

fn distinct(d: crate::query::Distinct) -> Value {
    if d.at_least {
        json!(format!("{}+", d.count))
    } else {
        json!(d.count)
    }
}

fn group_json(g: &crate::query::Group) -> Value {
    let (trace, span) = match g.examples.first() {
        Some(e) => match e.split_once(':') {
            Some((t, s)) => (Some(t.to_string()), Some(s.to_string())),
            None => (Some(e.clone()), None),
        },
        None => (None, None),
    };
    json!({
        "kind": "error",
        "key": g.key.iter().map(|(k, v)| (k.clone(), json!(clip(v)))).collect::<Map<_, _>>(),
        "fingerprint": g.fingerprint,
        "label": clip(&g.label),
        "urgency": {
            "score": g.urgency.score,
            "parts": {
                "severity": g.urgency.severity, "spread": g.urgency.spread, "growth": g.urgency.growth,
                "newness": g.urgency.newness, "recency": g.urgency.recency, "steady_noise": g.urgency.steady_noise,
            },
        },
        "count": g.count,
        "rate_per_min": g.rate_per_min,
        "trend": trend_word(g.trend.direction()),
        "first_seen": iso(g.first_seen),
        "last_seen": iso(g.last_seen),
        "users": distinct(g.users),
        "tenants": distinct(g.tenants),
        "hosts": distinct(g.hosts),
        "example_trace": trace,
        "example_span": span,
        "next": g.next,
    })
}

struct Finding {
    kind: FindingKind,
    fingerprint: String,
    service: String,
    label: String,
    count: usize,
    first: i64,
    last: i64,
    trace: String,
    extra: Vec<(&'static str, Value)>,
}

impl Finding {
    fn to_json(&self) -> Value {
        let mut v = json!({
            "kind": self.kind.as_str(),
            "fingerprint": self.fingerprint,
            "service": self.service,
            "label": self.label,
            "count": self.count,
            "first_seen": iso(self.first),
            "last_seen": iso(self.last),
            "example_trace": self.trace,
            "next": format!("melt telemetry explain {}", self.trace),
        });
        for (k, x) in &self.extra {
            v[*k] = x.clone();
        }
        v
    }
}

struct Change {
    span_id: String,
    trace_id: String,
    kind: &'static str,
    time: i64,
    failed: bool,
    service: String,
    version: String,
    commit: String,
    deployment: String,
}

impl Change {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "span_id": self.span_id,
            "time": iso(self.time),
            "service": clip(&self.service),
            "version": clip(&self.version),
            "commit": clip(&self.commit),
            "deployment_id": clip(&self.deployment),
            "result": if self.failed { "error" } else { "ok" },
            "next": format!("melt telemetry trace {}", self.trace_id),
        })
    }
}

fn error_item(s: &SpanRow, trace_id: &str) -> Value {
    let exception = s
        .events
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e.get("name").and_then(Value::as_str) == Some("exception"))
        .and_then(|e| e.get("attributes"));
    let pick = |key: &str| -> Option<String> {
        [Some(&s.attributes), exception]
            .into_iter()
            .flatten()
            .find_map(|a| a.get(key))
            .map(|v| match v {
                Value::String(t) => clip(t),
                other => clip(&other.to_string()),
            })
    };
    let mut m = Map::new();
    m.insert("kind".into(), json!("error"));
    m.insert("span_id".into(), json!(s.span_id));
    if let Some(msg) = s.status_message.as_deref().filter(|m| !m.is_empty()) {
        m.insert("status_message".into(), json!(clip(msg)));
    }
    for key in [
        "exception.type",
        "exception.message",
        "code.file.path",
        "code.line.number",
        "code.function.name",
        "db.query.summary",
    ] {
        if let Some(v) = pick(key) {
            m.insert(key.into(), json!(v));
        }
    }
    m.insert(
        "next".into(),
        json!(format!("melt telemetry trace {trace_id} --full")),
    );
    Value::Object(m)
}

fn log_item(l: &LogRow) -> Value {
    let span = l.span_id.clone().unwrap_or_default();
    json!({
        "kind": "log",
        "time": iso(l.time_unix_nano),
        "severity": l.severity_text,
        "span_id": span,
        "body": clip(&l.body),
        "next": if span.is_empty() { "melt telemetry top".to_string() } else { format!("melt telemetry explain {span}") },
    })
}

/// A trace with every text field passed through the scrubber again.
fn scrubbed(t: Trace) -> Trace {
    Trace {
        trace_id: t.trace_id,
        truncated: t.truncated,
        spans: t
            .spans
            .into_iter()
            .map(|s| match scrub_row(&Row::Span(s)) {
                Row::Span(s) => s,
                Row::Log(_) | Row::Metric(_) => unreachable!("a span scrubs to a span"),
            })
            .collect(),
        logs: t
            .logs
            .into_iter()
            .map(|l| match scrub_row(&Row::Log(l)) {
                Row::Log(l) => l,
                Row::Span(_) | Row::Metric(_) => unreachable!("a log scrubs to a log"),
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------------------------------------
// The span tree.
// ---------------------------------------------------------------------------------------------------------

/// A trace's spans as a forest, with the numbers the summary needs. Indexes are into the span slice.
struct Tree<'a> {
    spans: &'a [SpanRow],
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    /// The span names a parent that is not stored.
    orphan: Vec<bool>,
    depth: Vec<usize>,
    /// Duration in ns.
    dur: Vec<i64>,
    /// Duration minus the time its children cover, in ns.
    own: Vec<i64>,
    fail: Vec<bool>,
    sub_fail: Vec<bool>,
    size: Vec<usize>,
    critical: Vec<bool>,
    /// Root to leaf along the critical path.
    path: Vec<usize>,
    /// Spans skipped because an earlier span had the same id.
    live: Vec<bool>,
}

enum Entry {
    Span(usize),
    Group(Vec<usize>),
}

impl<'a> Tree<'a> {
    fn build(spans: &'a [SpanRow]) -> Tree<'a> {
        let n = spans.len();
        let mut index: HashMap<&str, usize> = HashMap::new();
        let mut live = vec![true; n];
        for (i, s) in spans.iter().enumerate() {
            // The first copy of a span id keeps it.
            if *index.entry(s.span_id.as_str()).or_insert(i) != i {
                live[i] = false;
            }
        }
        let mut children = vec![Vec::new(); n];
        let mut roots = Vec::new();
        let mut orphan = vec![false; n];
        for (i, s) in spans.iter().enumerate().filter(|(i, _)| live[*i]) {
            match s.parent_span_id.as_deref() {
                None => roots.push(i),
                Some(p) => match index.get(p) {
                    Some(&pi) if pi != i => children[pi].push(i),
                    _ => {
                        orphan[i] = true;
                        roots.push(i);
                    }
                },
            }
        }
        let key = |i: &usize| (spans[*i].start_unix_nano, spans[*i].span_id.clone());
        for c in &mut children {
            c.sort_by_key(key);
        }
        roots.sort_by_key(key);

        // Preorder from the roots. A cycle is unreachable from any root, so each is cut at its earliest span.
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut depth = vec![0usize; n];
        let mut seen = vec![false; n];
        let walk =
            |start: usize, order: &mut Vec<usize>, seen: &mut Vec<bool>, depth: &mut Vec<usize>| {
                let mut stack = vec![start];
                seen[start] = true;
                while let Some(i) = stack.pop() {
                    order.push(i);
                    for &c in children[i].iter().rev() {
                        if !seen[c] {
                            seen[c] = true;
                            depth[c] = depth[i] + 1;
                            stack.push(c);
                        }
                    }
                }
            };
        for &r in &roots.clone() {
            walk(r, &mut order, &mut seen, &mut depth);
        }
        let mut extra_roots = Vec::new();
        for i in 0..n {
            if live[i] && !seen[i] {
                orphan[i] = true;
                extra_roots.push(i);
                walk(i, &mut order, &mut seen, &mut depth);
            }
        }
        roots.extend(extra_roots);

        let dur: Vec<i64> = spans
            .iter()
            .map(|s| s.end_unix_nano.saturating_sub(s.start_unix_nano).max(0))
            .collect();
        let fail: Vec<bool> = spans.iter().map(is_error_span).collect();
        let mut own = dur.clone();
        let mut sub_fail = fail.clone();
        let mut size = vec![1usize; n];
        for &i in order.iter().rev() {
            let mut spans_iv: Vec<(i64, i64)> = children[i]
                .iter()
                .filter(|c| seen[**c] && depth[**c] == depth[i] + 1)
                .map(|&c| {
                    (
                        spans[c].start_unix_nano.max(spans[i].start_unix_nano),
                        spans[c].end_unix_nano.min(spans[i].end_unix_nano),
                    )
                })
                .filter(|(a, b)| b > a)
                .collect();
            spans_iv.sort();
            let (mut covered, mut cursor) = (0i64, i64::MIN);
            for (a, b) in spans_iv {
                let a = a.max(cursor);
                if b > a {
                    covered += b - a;
                    cursor = b;
                }
            }
            own[i] = (dur[i] - covered).max(0);
            for &c in &children[i] {
                if seen[c] && depth[c] == depth[i] + 1 {
                    sub_fail[i] |= sub_fail[c];
                    size[i] += size[c];
                }
            }
        }

        // The critical path: from the root that ends last, always into the child that ends last.
        let latest = |list: &[usize]| {
            list.iter().copied().min_by_key(|i| {
                (
                    std::cmp::Reverse(spans[*i].end_unix_nano),
                    spans[*i].start_unix_nano,
                    spans[*i].span_id.clone(),
                )
            })
        };
        let true_roots: Vec<usize> = roots.iter().copied().filter(|r| !orphan[*r]).collect();
        let mut path = Vec::new();
        let mut critical = vec![false; n];
        let mut at = latest(if true_roots.is_empty() {
            &roots
        } else {
            &true_roots
        });
        while let Some(i) = at {
            if critical[i] {
                break;
            }
            critical[i] = true;
            path.push(i);
            at = latest(&children[i]);
        }
        Tree {
            spans,
            children,
            roots,
            orphan,
            depth,
            dur,
            own,
            fail,
            sub_fail,
            size,
            critical,
            path,
            live,
        }
    }

    fn orphan_indices(&self) -> Vec<usize> {
        (0..self.spans.len())
            .filter(|i| self.live[*i] && self.orphan[*i])
            .collect()
    }

    fn trace_duration(&self) -> i64 {
        let live = || (0..self.spans.len()).filter(|i| self.live[*i]);
        let start = live().map(|i| self.spans[i].start_unix_nano).min();
        let end = live().map(|i| self.spans[i].end_unix_nano).max();
        match (start, end) {
            (Some(s), Some(e)) => (e - s).max(0),
            _ => 0,
        }
    }

    fn critical_ms(&self) -> i64 {
        self.path.first().map(|i| self.dur[*i]).unwrap_or(0)
    }

    /// The span and its ancestors, root first.
    fn path_to(&self, i: usize) -> Vec<usize> {
        let by_id: HashMap<&str, usize> = (0..self.spans.len())
            .filter(|k| self.live[*k])
            .map(|k| (self.spans[k].span_id.as_str(), k))
            .collect();
        let mut out = vec![i];
        let mut at = i;
        while let Some(&p) = self.spans[at]
            .parent_span_id
            .as_deref()
            .and_then(|p| by_id.get(p))
        {
            if out.contains(&p) {
                break;
            }
            out.push(p);
            at = p;
        }
        out.reverse();
        out
    }

    /// The display order of `list`: failing subtrees first, then start time, then id. With `collapse`, three or
    /// more siblings with the same name, service and outcome off the critical path become one group.
    fn entries(&self, list: &[usize], collapse: bool) -> Vec<Entry> {
        let mut sorted: Vec<usize> = list.to_vec();
        sorted.sort_by_key(|i| {
            (
                !self.sub_fail[*i],
                self.spans[*i].start_unix_nano,
                self.spans[*i].span_id.clone(),
            )
        });
        if !collapse {
            return sorted.into_iter().map(Entry::Span).collect();
        }
        let key = |i: usize| {
            (
                self.spans[i].name.clone(),
                service_of(&self.spans[i].resource),
                self.fail[i],
            )
        };
        let mut groups: BTreeMap<(String, String, bool), Vec<usize>> = BTreeMap::new();
        for &i in sorted.iter().filter(|i| !self.critical[**i]) {
            groups.entry(key(i)).or_default().push(i);
        }
        let mut out = Vec::new();
        let mut done: BTreeSet<(String, String, bool)> = BTreeSet::new();
        for &i in &sorted {
            let k = key(i);
            match groups.get(&k) {
                Some(g) if !self.critical[i] && g.len() >= COLLAPSE_MIN => {
                    if done.insert(k) {
                        out.push(Entry::Group(g.clone()));
                    }
                }
                _ => out.push(Entry::Span(i)),
            }
        }
        out
    }

    /// The tree as rows in display order.
    fn items(&self, collapse: bool) -> Vec<Value> {
        let mut out = Vec::new();
        let mut stack: Vec<(Entry, usize)> = self
            .entries(&self.roots, collapse)
            .into_iter()
            .rev()
            .map(|e| (e, 0))
            .collect();
        while let Some((entry, depth)) = stack.pop() {
            match entry {
                Entry::Span(i) => {
                    out.push(self.span_item(i, depth));
                    let kids = self.entries(&self.children[i], collapse);
                    stack.extend(kids.into_iter().rev().map(|e| (e, depth + 1)));
                }
                Entry::Group(g) => out.push(self.group_item(&g, depth)),
            }
        }
        out
    }

    fn span_item(&self, i: usize, depth: usize) -> Value {
        let s = &self.spans[i];
        let mut v = json!({
            "kind": "span",
            "depth": depth,
            "span_id": s.span_id,
            "name": clip(&s.name),
            "service": service_of(&s.resource),
            "status": if self.fail[i] { "error" } else if s.status_code == 1 { "ok" } else { "unset" },
            "duration_ms": ms(self.dur[i]),
            "self_ms": ms(self.own[i]),
            "critical": self.critical[i],
            "next": format!("melt telemetry explain {}", s.span_id),
        });
        if self.orphan[i] {
            v["orphan"] = json!(true);
        }
        if self.fail[i] {
            if let Some(m) = s.status_message.as_deref().filter(|m| !m.is_empty()) {
                v["error"] = json!(clip(m));
            }
        }
        v
    }

    fn group_item(&self, g: &[usize], depth: usize) -> Value {
        let first = g[0];
        let s = &self.spans[first];
        let failing = g.iter().filter(|i| self.fail[**i]).count();
        let mut v = json!({
            "kind": "calls",
            "depth": depth,
            "name": clip(&s.name),
            "service": service_of(&s.resource),
            "x": g.len(),
            "failing": failing,
            "status": if failing > 0 { "error" } else { "ok" },
            "total_ms": ms(g.iter().map(|i| self.dur[*i]).sum()),
            "self_ms": ms(g.iter().map(|i| self.own[*i]).sum()),
            "max_ms": ms(g.iter().map(|i| self.dur[*i]).max().unwrap_or(0)),
            "spans_below": g.iter().map(|i| self.size[*i]).sum::<usize>() - g.len(),
            "first_span_id": s.span_id,
            "next": format!("melt telemetry explain {}", s.span_id),
        });
        if failing > 0 {
            if let Some(m) = s.status_message.as_deref().filter(|m| !m.is_empty()) {
                v["error"] = json!(clip(m));
            }
        }
        v
    }
}
