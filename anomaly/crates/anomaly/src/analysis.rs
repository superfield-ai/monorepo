//! The analysis cursor (blueprint OBS-C-002, OBS-D-001). Each run reads the spans that ended since the last
//! run, in span end order, and produces three findings plus one deduplicated `uniques` summary:
//!
//! - **Error clusters**: spans with an error status, grouped by service, span name, and the status message
//!   with numbers and ids replaced, so one bug reported a thousand times is one cluster with a count.
//! - **Latency outliers**: spans whose duration is at least `outlier_factor` times the median of their
//!   service and span name, and at least `outlier_floor_ns`. Groups smaller than `outlier_min_samples`
//!   have no median worth trusting and produce nothing.
//! - **Orphan calls**: spans that name a parent which is not in the store, grouped by service and span name.
//!   A broken context propagation shows up here as a trace that is cut in two.
//! - **Uniques**: every finding above as one line with a stable fingerprint, deduplicated and sorted, for
//!   stdout or a dashboard. Two runs that find the same thing produce the same fingerprint.
//!
//! The cursor lives in `episodes.analysis_cursor`, one row per cursor name. It is the key
//! `(end_unix_nano, trace_id, span_id)` of the last span counted. A run reads spans with a larger key, up to
//! `now - lag`, and moves the cursor to the last span it counted inside one transaction. The row is locked
//! `FOR UPDATE` for the run and compared again on the advance, so two runners sharing a name cannot both
//! count the same span. A run that fails advances nothing, and the next run counts the same spans once.
//! A span that reaches the store late is still counted by a later run, because the cursor never jumps past
//! a span it has not read. `lag` must cover the longest span plus the exporter interval, or a child can be
//! read before its parent is written and reported as an orphan.
//!
//! A run is bounded by `max_spans`. When more spans are waiting the run says so in `truncated`, and the next
//! run continues from the cursor.
//!
//! `tenant` scopes a run to one tenant's spans. Each tenant's cursor needs its own name.

use crate::model::{MAX_NAME, MAX_TENANT};
use crate::store::{Database, Session, StoreError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// The cursor name a configuration starts with.
pub const DEFAULT_CURSOR: &str = "analysis";
/// Longest cursor name, in bytes.
pub const MAX_CURSOR_NAME: usize = 128;
/// Longest message kept in an error cluster, in characters.
pub const MAX_MESSAGE: usize = 200;

/// Create the cursor row when it is missing. `$1` name.
pub const CURSOR_INIT_SQL: &str = "insert into episodes.analysis_cursor (name, last_unix_nano) values ($1, 0) on conflict (name) do nothing";
/// Read and lock the cursor row for the run. `$1` name.
pub const CURSOR_LOCK_SQL: &str = "select last_unix_nano::text, last_tenant, last_trace_id, last_span_id from episodes.analysis_cursor where name = $1 for update";
/// Move the cursor, only if it still holds the key the run started from. `$1` name, `$2..$5` new key
/// (end, tenant, trace, span), `$6..$9` old key.
pub const CURSOR_ADVANCE_SQL: &str = "update episodes.analysis_cursor set last_unix_nano = $2::bigint, last_tenant = $3, last_trace_id = $4, last_span_id = $5, updated_at = now() where name = $1 and last_unix_nano = $6::bigint and last_tenant = $7 and last_trace_id = $8 and last_span_id = $9";
/// One page of spans after the key `$1..$4` (end, tenant, trace, span), ending at or before `$5`, for tenant
/// `$6` (null for all), at most `$7` rows. Every column is text, the span's own tenant is the last. A parent
/// counts only inside the span's own tenant. `has_parent` is `1` when the span is a root or its parent is
/// in the store, else `0`.
pub const WINDOW_SQL: &str = "select s.trace_id, s.span_id, s.parent_span_id, s.name, s.kind::text, s.start_unix_nano::text, s.end_unix_nano::text, s.status_code::text, s.status_message, s.resource ->> 'service.name', case when s.parent_span_id is null or exists (select 1 from episodes.spans p where p.tenant = s.tenant and p.trace_id = s.trace_id and p.span_id = s.parent_span_id) then '1' else '0' end, s.tenant from episodes.spans s where (s.end_unix_nano, s.tenant, s.trace_id, s.span_id) > ($1::bigint, $2, $3, $4) and s.end_unix_nano <= $5::bigint and ($6::text is null or s.tenant = $6::text) order by s.end_unix_nano, s.tenant, s.trace_id, s.span_id limit $7::bigint";
/// Columns [`WINDOW_SQL`] returns.
pub const WINDOW_COLS: usize = 12;

#[derive(Debug, Clone)]
pub struct AnalysisConfig {
    /// Row name in `episodes.analysis_cursor`.
    pub cursor: String,
    /// Only this tenant's spans. `None` reads every tenant.
    pub tenant: Option<String>,
    /// Spans that ended less than this long before the run wait for the next run.
    pub lag: Duration,
    /// Rows per query.
    pub page: usize,
    /// Most spans one run counts.
    pub max_spans: usize,
    /// A span is an outlier at this multiple of its group's median duration.
    pub outlier_factor: f64,
    /// And never below this duration, in nanoseconds.
    pub outlier_floor_ns: i64,
    /// Fewest spans a group needs before outliers are reported.
    pub outlier_min_samples: usize,
}

impl Default for AnalysisConfig {
    fn default() -> AnalysisConfig {
        AnalysisConfig {
            cursor: DEFAULT_CURSOR.into(),
            tenant: None,
            lag: Duration::from_secs(60),
            page: 1000,
            max_spans: 100_000,
            outlier_factor: 4.0,
            outlier_floor_ns: 1_000_000,
            outlier_min_samples: 4,
        }
    }
}

impl AnalysisConfig {
    /// Why this configuration cannot be used, or nothing.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.cursor.is_empty() || self.cursor.len() > MAX_CURSOR_NAME {
            problems.push(format!("cursor name must be 1 to {MAX_CURSOR_NAME} bytes"));
        }
        if self.cursor.contains('\0') {
            problems.push("cursor name must not contain NUL".into());
        }
        if let Some(tenant) = &self.tenant {
            if tenant.is_empty() || tenant.len() > MAX_TENANT || tenant.contains('\0') {
                problems.push(format!(
                    "tenant must be 1 to {MAX_TENANT} bytes without NUL"
                ));
            }
        }
        if self.page == 0 {
            problems.push("page must be at least 1".into());
        }
        if self.max_spans == 0 {
            problems.push("max_spans must be at least 1".into());
        }
        if !(self.outlier_factor.is_finite() && self.outlier_factor >= 1.0) {
            problems.push("outlier_factor must be a finite number of at least 1".into());
        }
        if self.outlier_floor_ns < 0 {
            problems.push("outlier_floor_ns must not be negative".into());
        }
        if self.outlier_min_samples < 2 {
            problems.push("outlier_min_samples must be at least 2".into());
        }
        if i64::try_from(self.lag.as_nanos()).is_err() {
            problems.push("lag is too long".into());
        }
        problems
    }
}

/// Where a cursor stands: the key of the last span counted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CursorKey {
    pub end_unix_nano: i64,
    pub tenant: String,
    pub trace_id: String,
    pub span_id: String,
}

impl CursorKey {
    fn to_json(&self) -> Value {
        json!({
            "end_unix_nano": self.end_unix_nano,
            "tenant": self.tenant,
            "trace_id": self.trace_id,
            "span_id": self.span_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorCluster {
    pub service: String,
    pub name: String,
    /// The status message with digits and ids replaced by `#`.
    pub message: String,
    pub count: usize,
    pub sample_trace_id: String,
    pub first_end_unix_nano: i64,
    pub last_end_unix_nano: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyOutlier {
    pub service: String,
    pub name: String,
    /// Spans in the group this run.
    pub samples: usize,
    pub median_ns: i64,
    /// A span at or above this duration is an outlier.
    pub threshold_ns: i64,
    /// Outliers in the group.
    pub count: usize,
    pub max_ns: i64,
    /// The slowest span's trace.
    pub sample_trace_id: String,
    /// When the earliest and the latest outlier ended.
    pub first_end_unix_nano: i64,
    pub last_end_unix_nano: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanCall {
    pub service: String,
    pub name: String,
    pub count: usize,
    pub sample_trace_id: String,
    pub first_end_unix_nano: i64,
    pub last_end_unix_nano: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindingKind {
    Error,
    Latency,
    Orphan,
}

impl FindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingKind::Error => "error",
            FindingKind::Latency => "latency",
            FindingKind::Orphan => "orphan",
        }
    }
}

/// One distinct finding. The fingerprint is stable across runs and processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unique {
    pub kind: FindingKind,
    /// 16 hex characters: FNV-1a of the kind, service, name, and detail.
    pub fingerprint: String,
    pub service: String,
    pub name: String,
    /// The cluster message, the latency threshold, or empty for an orphan.
    pub detail: String,
    pub count: usize,
    pub sample_trace_id: String,
}

/// What one run found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    pub cursor: String,
    pub tenant: Option<String>,
    /// Where the run started.
    pub from: CursorKey,
    /// Where the cursor stands now.
    pub to: CursorKey,
    /// Spans that ended after this waited for the next run.
    pub upper_unix_nano: i64,
    pub spans_scanned: usize,
    /// `max_spans` was reached and more spans may be waiting.
    pub truncated: bool,
    pub error_clusters: Vec<ErrorCluster>,
    pub latency_outliers: Vec<LatencyOutlier>,
    pub orphan_calls: Vec<OrphanCall>,
    pub uniques: Vec<Unique>,
}

impl Analysis {
    /// Structured JSON for stdout or a dashboard.
    pub fn to_json(&self) -> Value {
        json!({
            "cursor": self.cursor,
            "tenant": self.tenant,
            "from": self.from.to_json(),
            "to": self.to.to_json(),
            "upper_unix_nano": self.upper_unix_nano,
            "spans_scanned": self.spans_scanned,
            "truncated": self.truncated,
            "error_clusters": self.error_clusters.iter().map(|c| json!({
                "service": c.service, "name": c.name, "message": c.message, "count": c.count,
                "sample_trace_id": c.sample_trace_id,
                "first_end_unix_nano": c.first_end_unix_nano, "last_end_unix_nano": c.last_end_unix_nano,
            })).collect::<Vec<_>>(),
            "latency_outliers": self.latency_outliers.iter().map(|o| json!({
                "service": o.service, "name": o.name, "samples": o.samples, "median_ns": o.median_ns,
                "threshold_ns": o.threshold_ns, "count": o.count, "max_ns": o.max_ns,
                "sample_trace_id": o.sample_trace_id,
            })).collect::<Vec<_>>(),
            "orphan_calls": self.orphan_calls.iter().map(|o| json!({
                "service": o.service, "name": o.name, "count": o.count, "sample_trace_id": o.sample_trace_id,
            })).collect::<Vec<_>>(),
            "uniques": self.uniques.iter().map(|u| json!({
                "kind": u.kind.as_str(), "fingerprint": u.fingerprint, "service": u.service, "name": u.name,
                "detail": u.detail, "count": u.count, "sample_trace_id": u.sample_trace_id,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisError {
    /// The configuration cannot be used. See [`AnalysisConfig::problems`].
    Config(Vec<String>),
    /// The database refused or failed. Nothing was advanced.
    Store(StoreError),
    /// Another runner moved this cursor during the run. Nothing was advanced.
    CursorMoved(String),
    /// A span row came back in a shape this crate did not write.
    MalformedRow(String),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnalysisError::Config(problems) => write!(f, "configuration: {}", problems.join("; ")),
            AnalysisError::Store(e) => write!(f, "store: {e}"),
            AnalysisError::CursorMoved(name) => write!(f, "cursor {name:?} moved during the run"),
            AnalysisError::MalformedRow(why) => write!(f, "malformed span row: {why}"),
        }
    }
}

impl std::error::Error for AnalysisError {}

impl From<StoreError> for AnalysisError {
    fn from(e: StoreError) -> AnalysisError {
        AnalysisError::Store(e)
    }
}

/// Runs the analysis against the episodes store through any [`Database`].
pub struct Analyzer {
    db: Box<dyn Database>,
    config: AnalysisConfig,
    wait: Duration,
}

/// One span as the window query returns it.
struct Scanned {
    tenant: String,
    trace_id: String,
    span_id: String,
    name: String,
    service: String,
    end_unix_nano: i64,
    duration_ns: i64,
    status_code: i16,
    status_message: String,
    has_parent: bool,
}

impl Analyzer {
    /// `db` connects as the app role, which can read spans and read, insert, and update the cursor.
    pub fn new(db: Box<dyn Database>, config: AnalysisConfig) -> Result<Analyzer, AnalysisError> {
        let problems = config.problems();
        if !problems.is_empty() {
            return Err(AnalysisError::Config(problems));
        }
        Ok(Analyzer {
            db,
            config,
            wait: Duration::from_secs(5),
        })
    }

    pub fn config(&self) -> &AnalysisConfig {
        &self.config
    }

    /// Analyse the spans that ended after the cursor and at or before `now_unix_nano - lag`, then move the
    /// cursor. On any error the transaction is rolled back and the cursor stays where it was.
    pub fn run(&self, now_unix_nano: i64) -> Result<Analysis, AnalysisError> {
        let lag = i64::try_from(self.config.lag.as_nanos()).unwrap_or(i64::MAX);
        let upper = now_unix_nano.saturating_sub(lag);
        let mut c = self.db.session(self.wait)?;
        c.execute("begin")?;
        match self.run_in(&mut *c, upper) {
            Ok(analysis) => {
                c.execute("commit")?;
                Ok(analysis)
            }
            Err(e) => {
                let _ = c.execute("rollback");
                Err(e)
            }
        }
    }

    /// Read the spans after `from` that ended at or before `upper`, up to `max_spans`. Returns them, the key
    /// of the last one, and whether `max_spans` cut the read short. Writes nothing.
    fn scan(
        &self,
        c: &mut dyn Session,
        from: &CursorKey,
        upper: i64,
    ) -> Result<(Vec<Scanned>, CursorKey, bool), AnalysisError> {
        let mut key = from.clone();
        let mut scanned: Vec<Scanned> = Vec::new();
        let mut truncated = false;
        loop {
            let remaining = self.config.max_spans - scanned.len();
            if remaining == 0 {
                truncated = true;
                break;
            }
            let limit = remaining.min(self.config.page);
            let end = key.end_unix_nano.to_string();
            let upper_text = upper.to_string();
            let limit_text = limit.to_string();
            let page = c.query(
                WINDOW_SQL,
                &[
                    Some(&end),
                    Some(&key.tenant),
                    Some(&key.trace_id),
                    Some(&key.span_id),
                    Some(&upper_text),
                    self.config.tenant.as_deref(),
                    Some(&limit_text),
                ],
            )?;
            let got = page.len();
            for row in page {
                let span = parse_row(&row)?;
                key = CursorKey {
                    end_unix_nano: span.end_unix_nano,
                    tenant: span.tenant.clone(),
                    trace_id: span.trace_id.clone(),
                    span_id: span.span_id.clone(),
                };
                scanned.push(span);
            }
            if got < limit {
                break;
            }
        }

        Ok((scanned, key, truncated))
    }

    /// Analyse the spans that ended after `from_unix_nano` and at or before `upper_unix_nano`, without a cursor
    /// and without a write. Two calls on the same data give the same answer, so a reader can ask any window.
    pub fn peek(
        &self,
        from_unix_nano: i64,
        upper_unix_nano: i64,
    ) -> Result<Analysis, AnalysisError> {
        let mut c = self.db.session(self.wait)?;
        let from = CursorKey {
            end_unix_nano: from_unix_nano,
            tenant: String::new(),
            trace_id: String::new(),
            span_id: String::new(),
        };
        let (scanned, to, truncated) = self.scan(&mut *c, &from, upper_unix_nano)?;
        let (error_clusters, latency_outliers, orphan_calls) = aggregate(&scanned, &self.config);
        let uniques = uniques_of(&error_clusters, &latency_outliers, &orphan_calls);
        Ok(Analysis {
            cursor: String::new(),
            tenant: self.config.tenant.clone(),
            from,
            to,
            upper_unix_nano,
            spans_scanned: scanned.len(),
            truncated,
            error_clusters,
            latency_outliers,
            orphan_calls,
            uniques,
        })
    }

    fn run_in(&self, c: &mut dyn Session, upper: i64) -> Result<Analysis, AnalysisError> {
        let name = self.config.cursor.as_str();
        c.execute_params(CURSOR_INIT_SQL, &[Some(name)])?;
        let rows = c.query(CURSOR_LOCK_SQL, &[Some(name)])?;
        let from = match rows.first() {
            Some(row) if row.len() == 4 => CursorKey {
                end_unix_nano: text_i64(row[0].as_deref(), "last_unix_nano")?,
                tenant: row[1].clone().unwrap_or_default(),
                trace_id: row[2].clone().unwrap_or_default(),
                span_id: row[3].clone().unwrap_or_default(),
            },
            _ => {
                return Err(AnalysisError::MalformedRow(format!(
                    "cursor {name:?} missing after insert"
                )))
            }
        };

        let (scanned, key, truncated) = self.scan(c, &from, upper)?;
        let (error_clusters, latency_outliers, orphan_calls) = aggregate(&scanned, &self.config);
        let uniques = uniques_of(&error_clusters, &latency_outliers, &orphan_calls);

        if key != from {
            let new_end = key.end_unix_nano.to_string();
            let old_end = from.end_unix_nano.to_string();
            let moved = c.execute_params(
                CURSOR_ADVANCE_SQL,
                &[
                    Some(name),
                    Some(&new_end),
                    Some(&key.tenant),
                    Some(&key.trace_id),
                    Some(&key.span_id),
                    Some(&old_end),
                    Some(&from.tenant),
                    Some(&from.trace_id),
                    Some(&from.span_id),
                ],
            )?;
            if moved != 1 {
                return Err(AnalysisError::CursorMoved(name.to_string()));
            }
        }

        Ok(Analysis {
            cursor: name.to_string(),
            tenant: self.config.tenant.clone(),
            from,
            to: key,
            upper_unix_nano: upper,
            spans_scanned: scanned.len(),
            truncated,
            error_clusters,
            latency_outliers,
            orphan_calls,
            uniques,
        })
    }
}

fn text_i64(text: Option<&str>, what: &str) -> Result<i64, AnalysisError> {
    text.and_then(|t| t.parse().ok())
        .ok_or_else(|| AnalysisError::MalformedRow(format!("{what} is not an integer")))
}

fn parse_row(row: &[Option<String>]) -> Result<Scanned, AnalysisError> {
    if row.len() != WINDOW_COLS {
        return Err(AnalysisError::MalformedRow(format!(
            "{} columns, expected {WINDOW_COLS}",
            row.len()
        )));
    }
    let text = |i: usize, what: &str| -> Result<String, AnalysisError> {
        row[i]
            .clone()
            .ok_or_else(|| AnalysisError::MalformedRow(format!("{what} is null")))
    };
    let start = text_i64(row[5].as_deref(), "start_unix_nano")?;
    let end = text_i64(row[6].as_deref(), "end_unix_nano")?;
    let status_code = i16::try_from(text_i64(row[7].as_deref(), "status_code")?)
        .map_err(|_| AnalysisError::MalformedRow("status_code out of range".into()))?;
    let name = text(3, "name")?;
    if name.len() > MAX_NAME {
        return Err(AnalysisError::MalformedRow("name too long".into()));
    }
    Ok(Scanned {
        tenant: text(11, "tenant")?,
        trace_id: text(0, "trace_id")?,
        span_id: text(1, "span_id")?,
        name,
        service: row[9].clone().unwrap_or_default(),
        end_unix_nano: end,
        duration_ns: end.saturating_sub(start).max(0),
        status_code,
        status_message: row[8].clone().unwrap_or_default(),
        has_parent: row[10].as_deref() == Some("1"),
    })
}

/// A span in a latency group: its duration, its trace, and when it ended.
type Sample<'a> = (i64, &'a str, i64);

type Findings = (Vec<ErrorCluster>, Vec<LatencyOutlier>, Vec<OrphanCall>);

fn aggregate(spans: &[Scanned], config: &AnalysisConfig) -> Findings {
    let mut errors: BTreeMap<(String, String, String), ErrorCluster> = BTreeMap::new();
    let mut groups: BTreeMap<(String, String), Vec<Sample>> = BTreeMap::new();
    let mut orphans: BTreeMap<(String, String), OrphanCall> = BTreeMap::new();
    for s in spans {
        if s.status_code == 2 {
            let message = normalize_message(&s.status_message);
            errors
                .entry((s.service.clone(), s.name.clone(), message.clone()))
                .and_modify(|c| {
                    c.count += 1;
                    c.first_end_unix_nano = c.first_end_unix_nano.min(s.end_unix_nano);
                    c.last_end_unix_nano = c.last_end_unix_nano.max(s.end_unix_nano);
                })
                .or_insert_with(|| ErrorCluster {
                    service: s.service.clone(),
                    name: s.name.clone(),
                    message,
                    count: 1,
                    sample_trace_id: s.trace_id.clone(),
                    first_end_unix_nano: s.end_unix_nano,
                    last_end_unix_nano: s.end_unix_nano,
                });
        }
        groups
            .entry((s.service.clone(), s.name.clone()))
            .or_default()
            .push((s.duration_ns, &s.trace_id, s.end_unix_nano));
        if !s.has_parent {
            orphans
                .entry((s.service.clone(), s.name.clone()))
                .and_modify(|o| {
                    o.count += 1;
                    o.first_end_unix_nano = o.first_end_unix_nano.min(s.end_unix_nano);
                    o.last_end_unix_nano = o.last_end_unix_nano.max(s.end_unix_nano);
                })
                .or_insert_with(|| OrphanCall {
                    service: s.service.clone(),
                    name: s.name.clone(),
                    count: 1,
                    sample_trace_id: s.trace_id.clone(),
                    first_end_unix_nano: s.end_unix_nano,
                    last_end_unix_nano: s.end_unix_nano,
                });
        }
    }

    let mut outliers = Vec::new();
    for ((service, name), mut durations) in groups {
        if durations.len() < config.outlier_min_samples {
            continue;
        }
        durations.sort_by_key(|(d, _, _)| *d);
        let median = durations[durations.len() / 2].0;
        let scaled = (median as f64 * config.outlier_factor).min(i64::MAX as f64) as i64;
        let threshold = scaled.max(config.outlier_floor_ns);
        let over: Vec<&Sample> = durations
            .iter()
            .filter(|(d, _, _)| *d >= threshold)
            .collect();
        if over.is_empty() {
            continue;
        }
        let (max_ns, sample, _) = *over[over.len() - 1];
        let first_end = over.iter().map(|o| o.2).min().unwrap_or(0);
        let last_end = over.iter().map(|o| o.2).max().unwrap_or(0);
        outliers.push(LatencyOutlier {
            service,
            name,
            samples: durations.len(),
            median_ns: median,
            threshold_ns: threshold,
            count: over.len(),
            max_ns,
            sample_trace_id: sample.to_string(),
            first_end_unix_nano: first_end,
            last_end_unix_nano: last_end,
        });
    }

    (
        errors.into_values().collect(),
        outliers,
        orphans.into_values().collect(),
    )
}

fn uniques_of(
    errors: &[ErrorCluster],
    outliers: &[LatencyOutlier],
    orphans: &[OrphanCall],
) -> Vec<Unique> {
    let mut by_print: BTreeMap<String, Unique> = BTreeMap::new();
    let mut add = |kind: FindingKind,
                   service: &str,
                   name: &str,
                   detail: String,
                   count: usize,
                   sample: &str| {
        let fingerprint = fingerprint(kind, service, name, &detail);
        by_print
            .entry(fingerprint.clone())
            .and_modify(|u| u.count += count)
            .or_insert_with(|| Unique {
                kind,
                fingerprint,
                service: service.to_string(),
                name: name.to_string(),
                detail,
                count,
                sample_trace_id: sample.to_string(),
            });
    };
    for c in errors {
        add(
            FindingKind::Error,
            &c.service,
            &c.name,
            c.message.clone(),
            c.count,
            &c.sample_trace_id,
        );
    }
    for o in outliers {
        add(
            FindingKind::Latency,
            &o.service,
            &o.name,
            String::new(),
            o.count,
            &o.sample_trace_id,
        );
    }
    for o in orphans {
        add(
            FindingKind::Orphan,
            &o.service,
            &o.name,
            String::new(),
            o.count,
            &o.sample_trace_id,
        );
    }
    let mut uniques: Vec<Unique> = by_print.into_values().collect();
    uniques.sort_by(|a, b| {
        (a.kind, &a.service, &a.name, &a.detail).cmp(&(b.kind, &b.service, &b.name, &b.detail))
    });
    uniques
}

/// The stable identity of a finding: FNV-1a 64 over kind, service, name, and detail, as 16 hex characters.
pub fn fingerprint(kind: FindingKind, service: &str, name: &str, detail: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [kind.as_str(), service, name, detail] {
        for b in part.bytes().chain(std::iter::once(0)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// Replace every run of digits, and every run of eight or more hex characters, with `#`; collapse whitespace;
/// keep at most [`MAX_MESSAGE`] characters. Messages that differ only by a number or an id cluster together.
pub fn normalize_message(message: &str) -> String {
    fn flush(run: &mut String, out: &mut String) {
        if run.is_empty() {
            return;
        }
        let hex = run.strip_prefix("0x").unwrap_or(run);
        if hex.len() >= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push('#');
        } else {
            let mut in_digits = false;
            for ch in run.chars() {
                if ch.is_ascii_digit() {
                    if !in_digits {
                        out.push('#');
                    }
                    in_digits = true;
                } else {
                    out.push(ch);
                    in_digits = false;
                }
            }
        }
        run.clear();
    }
    let mut out = String::new();
    let mut run = String::new();
    let mut space = false;
    for ch in message.chars() {
        if ch.is_ascii_alphanumeric() {
            if run.is_empty() && space {
                out.push(' ');
                space = false;
            }
            run.push(ch);
            continue;
        }
        flush(&mut run, &mut out);
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
    }
    flush(&mut run, &mut out);
    out.trim().chars().take(MAX_MESSAGE).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_differing_by_numbers_or_ids_normalize_alike() {
        assert_eq!(
            normalize_message("timeout after 30s for 0af7651916cd43dd8448eb211c80319c"),
            normalize_message("timeout after 31s for deadbeefdeadbeefdeadbeefdeadbeef")
        );
        assert_eq!(normalize_message("  user   42 missing "), "user # missing");
        assert_eq!(
            normalize_message("row 7 of user42: 0xdeadbeef"),
            "row # of user#: #"
        );
        assert_ne!(normalize_message("cafe"), normalize_message("beef"));
        assert_eq!(
            normalize_message(&"x".repeat(500)).chars().count(),
            MAX_MESSAGE
        );
    }

    #[test]
    fn fingerprints_are_stable_and_distinct_per_kind() {
        let a = fingerprint(FindingKind::Error, "api", "GET /x", "boom");
        assert_eq!(a, fingerprint(FindingKind::Error, "api", "GET /x", "boom"));
        assert_eq!(a.len(), 16);
        assert_ne!(
            a,
            fingerprint(FindingKind::Latency, "api", "GET /x", "boom")
        );
        assert_ne!(a, fingerprint(FindingKind::Error, "api", "GET /x", "boo"));
    }

    #[test]
    fn default_config_is_valid_and_bad_values_are_named() {
        assert!(AnalysisConfig::default().problems().is_empty());
        let bad = AnalysisConfig {
            cursor: String::new(),
            tenant: Some(String::new()),
            page: 0,
            max_spans: 0,
            outlier_factor: f64::NAN,
            outlier_floor_ns: -1,
            outlier_min_samples: 1,
            ..AnalysisConfig::default()
        };
        assert_eq!(bad.problems().len(), 7);
    }
}
