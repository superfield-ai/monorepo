//! The metric series query. A series is a metric name plus its labels, which hold only the keys of
//! [`crate::conventions::METRIC_LABELS`] (tenant, project, service, host, container). The query reads
//! `episodes.metrics` by name, label filters and time range, and returns each series with its points and the
//! exemplars that name the traces the points came from. Design: `melt/docs/design/telemetry.md`.
//!
//! Authority and bounds follow [`crate::query::TraceQuery`]: a caller needs [`READ_ROLE`], a tenant caller sees
//! its tenant only, and at most `max_points` points come back, with `truncated` set when more exist.

use crate::conventions::METRIC_LABELS;
use crate::model::{series_key, Exemplar, MetricKind, MAX_NAME};
use crate::query::{Caller, QueryError, READ_ROLE};
use crate::store::Database;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// Points one query returns at most, before truncation is reported.
pub const DEFAULT_MAX_POINTS: usize = 20_000;

/// The points of one metric. `$1` name, `$2` tenant (null for every tenant), `$3` first time in ns, `$4` last
/// time in ns, `$5` label filter as a JSON object every point's labels must contain, `$6` row limit. Every
/// column is text: kind, unit, labels, time, value, exemplars.
pub const METRIC_POINTS_SQL: &str = "select kind, unit, labels::text, time_unix_nano::text, value::text, exemplars::text from episodes.metrics where name = $1 and ($2::text is null or tenant = $2::text) and time_unix_nano >= $3::bigint and time_unix_nano <= $4::bigint and labels @> $5::jsonb order by series, time_unix_nano limit $6::bigint";
/// Columns [`METRIC_POINTS_SQL`] returns.
pub const METRIC_POINT_COLS: usize = 6;

/// What to read.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRequest {
    pub name: String,
    /// Label equals value. Every key must be one of [`METRIC_LABELS`].
    pub labels: Vec<(String, String)>,
    pub from_unix_nano: i64,
    pub to_unix_nano: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub time_unix_nano: i64,
    pub value: f64,
}

/// One series: the points in time order and the exemplars of those points, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub labels: Value,
    pub kind: MetricKind,
    pub unit: String,
    pub points: Vec<Point>,
    pub exemplars: Vec<Exemplar>,
}

impl Series {
    pub fn min(&self) -> f64 {
        self.points
            .iter()
            .map(|p| p.value)
            .fold(f64::INFINITY, f64::min)
    }

    pub fn max(&self) -> f64 {
        self.points
            .iter()
            .map(|p| p.value)
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// The newest point.
    pub fn latest(&self) -> Option<&Point> {
        self.points.last()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "labels": self.labels,
            "kind": self.kind.as_str(),
            "unit": self.unit,
            "points": self.points.iter().map(|p| json!([p.time_unix_nano, p.value])).collect::<Vec<_>>(),
            "exemplars": self.exemplars.iter().map(|e| json!({
                "trace_id": e.trace_id,
                "span_id": e.span_id,
                "time_unix_nano": e.time_unix_nano,
                "value": e.value,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeriesResult {
    pub series: Vec<Series>,
    /// More points exist than the query returns.
    pub truncated: bool,
}

pub struct MetricQuery {
    db: Box<dyn Database>,
    wait: Duration,
    max_points: usize,
}

impl MetricQuery {
    /// `db` connects as a role that may `SELECT` from `episodes.metrics`.
    pub fn new(db: Box<dyn Database>) -> MetricQuery {
        MetricQuery {
            db,
            wait: Duration::from_secs(5),
            max_points: DEFAULT_MAX_POINTS,
        }
    }

    /// Return at most this many points. Zero is treated as one.
    pub fn with_max_points(mut self, max_points: usize) -> MetricQuery {
        self.max_points = max_points.max(1);
        self
    }

    /// The series of one metric name for `caller`. The refusal comes before any database work.
    pub fn series(&self, caller: &Caller, req: &SeriesRequest) -> Result<SeriesResult, QueryError> {
        if !caller.can_read() {
            return Err(QueryError::Forbidden(format!(
                "the caller does not hold the {READ_ROLE} role"
            )));
        }
        let problems = caller.problems();
        if !problems.is_empty() {
            return Err(QueryError::Caller(problems));
        }
        let mut bad = Vec::new();
        if req.name.is_empty() || req.name.len() > MAX_NAME || req.name.contains('\0') {
            bad.push(format!(
                "metric name must be 1 to {MAX_NAME} bytes without NUL"
            ));
        }
        for (k, v) in &req.labels {
            if !METRIC_LABELS.contains(&k.as_str()) {
                bad.push(format!(
                    "{k:?} is not a metric label; use one of {}",
                    METRIC_LABELS.join(", ")
                ));
            }
            if v.contains('\0') {
                bad.push(format!("the value of {k:?} must not contain NUL"));
            }
        }
        if req.to_unix_nano < req.from_unix_nano {
            bad.push("the time range ends before it starts".into());
        }
        if !bad.is_empty() {
            return Err(QueryError::InvalidQuery(bad));
        }
        let filter: serde_json::Map<String, Value> = req
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        let filter = Value::Object(filter).to_string();
        let (from, to) = (req.from_unix_nano.to_string(), req.to_unix_nano.to_string());
        let limit = (self.max_points + 1).to_string();
        let mut c = self.db.session(self.wait)?;
        let rows = c.query(
            METRIC_POINTS_SQL,
            &[
                Some(req.name.as_str()),
                caller.tenant.as_deref(),
                Some(from.as_str()),
                Some(to.as_str()),
                Some(filter.as_str()),
                Some(limit.as_str()),
            ],
        )?;
        let truncated = rows.len() > self.max_points;
        let mut by_series: BTreeMap<String, Series> = BTreeMap::new();
        for row in rows.iter().take(self.max_points) {
            let (labels, kind, unit, point, exemplars) = parse(row)?;
            let s = by_series
                .entry(series_key(&labels))
                .or_insert_with(|| Series {
                    labels,
                    kind,
                    unit,
                    points: Vec::new(),
                    exemplars: Vec::new(),
                });
            s.points.push(point);
            s.exemplars.extend(exemplars);
        }
        let mut series: Vec<Series> = by_series.into_values().collect();
        for s in &mut series {
            s.points.sort_by_key(|p| p.time_unix_nano);
            // Newest first, and one entry per trace.
            s.exemplars.sort_by(|a, b| {
                b.time_unix_nano
                    .cmp(&a.time_unix_nano)
                    .then(a.trace_id.cmp(&b.trace_id))
            });
            let mut seen = std::collections::BTreeSet::new();
            s.exemplars.retain(|e| seen.insert(e.trace_id.clone()));
        }
        Ok(SeriesResult { series, truncated })
    }
}

type Parsed = (Value, MetricKind, String, Point, Vec<Exemplar>);

fn parse(row: &[Option<String>]) -> Result<Parsed, QueryError> {
    let bad =
        |what: &str| QueryError::MalformedRow(format!("metric {what} is missing or malformed"));
    if row.len() != METRIC_POINT_COLS {
        return Err(QueryError::MalformedRow(format!(
            "metric row has {} columns, expected {METRIC_POINT_COLS}",
            row.len()
        )));
    }
    let col = |i: usize, what: &str| row[i].as_deref().ok_or_else(|| bad(what));
    let kind = MetricKind::parse(col(0, "kind")?).ok_or_else(|| bad("kind"))?;
    let labels: Value = serde_json::from_str(col(2, "labels")?).map_err(|_| bad("labels"))?;
    let time_unix_nano = col(3, "time")?.parse().map_err(|_| bad("time"))?;
    let value = col(4, "value")?.parse().map_err(|_| bad("value"))?;
    let list: Value = serde_json::from_str(col(5, "exemplars")?).map_err(|_| bad("exemplars"))?;
    let exemplars = list
        .as_array()
        .ok_or_else(|| bad("exemplars"))?
        .iter()
        .map(|e| {
            Some(Exemplar {
                trace_id: e.get("trace_id")?.as_str()?.to_string(),
                span_id: e.get("span_id")?.as_str()?.to_string(),
                time_unix_nano: e.get("time_unix_nano")?.as_i64()?,
                value: e.get("value")?.as_f64()?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad("exemplars"))?;
    Ok((
        labels,
        kind,
        col(1, "unit")?.to_string(),
        Point {
            time_unix_nano,
            value,
        },
        exemplars,
    ))
}
