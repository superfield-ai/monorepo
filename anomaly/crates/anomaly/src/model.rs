//! OpenTelemetry-shaped rows for spans, logs and metric points. Blueprint: OBS-P-001, OBS-P-002, OBS-D-001.
//!
//! Field names and meanings follow the OTLP data model, so an exporter from the `opentelemetry` crates
//! (or an OTLP receiver) maps onto these rows without translation. `resource` carries the melt tier
//! attribute (`melt.tier`: infra, app, client, or probe).

use serde_json::Value;

pub const MAX_NAME: usize = 1024;
pub const MAX_ATTRIBUTES_BYTES: usize = 64 * 1024;
/// Resource attribute naming the tenant a row belongs to. A collector sets it from the credential that
/// authorised the write, never from the payload, so a client cannot file telemetry under another tenant.
/// The store copies it into the `tenant` column so retention and queries can be scoped by tenant.
pub const TENANT_KEY: &str = "tenant.id";
/// Longest tenant name a row may carry, in bytes.
pub const MAX_TENANT: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub struct SpanRow {
    /// 32 lowercase hex characters, not all zero.
    pub trace_id: String,
    /// 16 lowercase hex characters, not all zero.
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub name: String,
    /// OTLP SpanKind: 0 unspecified, 1 internal, 2 server, 3 client, 4 producer, 5 consumer.
    pub kind: i16,
    pub start_unix_nano: i64,
    pub end_unix_nano: i64,
    /// OTLP status code: 0 unset, 1 ok, 2 error.
    pub status_code: i16,
    pub status_message: Option<String>,
    pub attributes: Value,
    pub resource: Value,
    pub events: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogRow {
    pub time_unix_nano: i64,
    /// OTLP severity number 1 to 24.
    pub severity_number: i16,
    pub severity_text: String,
    pub body: String,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub attributes: Value,
    pub resource: Value,
}

/// The kinds of metric point the store keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Gauge,
    Sum,
    Histogram,
}

impl MetricKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MetricKind::Gauge => "gauge",
            MetricKind::Sum => "sum",
            MetricKind::Histogram => "histogram",
        }
    }

    pub fn parse(s: &str) -> Option<MetricKind> {
        Some(match s {
            "gauge" => MetricKind::Gauge,
            "sum" => MetricKind::Sum,
            "histogram" => MetricKind::Histogram,
            _ => return None,
        })
    }
}

/// A metric data point's link to the span it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Exemplar {
    /// 32 lowercase hex characters, not all zero.
    pub trace_id: String,
    /// 16 lowercase hex characters, or empty when the exemplar names no span.
    pub span_id: String,
    pub time_unix_nano: i64,
    pub value: f64,
}

/// One point of a time series. The series is the name plus `labels`, which hold only the keys of
/// [`crate::conventions::METRIC_LABELS`]. A gauge or sum carries its number in `value`. A histogram carries
/// its mean in `value` and its buckets in `histogram`.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricRow {
    pub name: String,
    pub unit: String,
    pub kind: MetricKind,
    /// A sum only: whether it never decreases.
    pub monotonic: bool,
    /// OTLP aggregation temporality: 0 unspecified, 1 delta, 2 cumulative.
    pub temporality: i16,
    pub start_unix_nano: i64,
    pub time_unix_nano: i64,
    pub value: f64,
    /// A histogram only: `{count, sum, min, max, bounds, buckets}`. Null otherwise.
    pub histogram: Value,
    /// The series labels: resource and point attributes, restricted to the allowed keys.
    pub labels: Value,
    pub exemplars: Vec<Exemplar>,
}

/// Longest label value, in bytes.
pub const MAX_LABEL_VALUE: usize = 256;
/// Most exemplars one point keeps.
pub const MAX_EXEMPLARS: usize = 8;

/// Keep the allowed metric labels of `attrs`. Returns the labels and the keys that were dropped: a key outside
/// [`crate::conventions::METRIC_LABELS`], or an allowed key whose value is not a short string. Later pairs
/// replace earlier ones, so point attributes override resource attributes.
pub fn filter_labels<'a>(
    attrs: impl IntoIterator<Item = (&'a str, &'a Value)>,
) -> (Value, Vec<String>) {
    let mut labels = serde_json::Map::new();
    let mut dropped = Vec::new();
    for (key, value) in attrs {
        let ok = crate::conventions::METRIC_LABELS.contains(&key)
            && value
                .as_str()
                .is_some_and(|v| !v.is_empty() && v.len() <= MAX_LABEL_VALUE);
        if ok {
            labels.insert(key.to_string(), value.clone());
        } else {
            dropped.push(key.to_string());
        }
    }
    (Value::Object(labels), dropped)
}

/// The labels as one canonical text, keys sorted: the identity of a series within a metric name.
pub fn series_key(labels: &Value) -> String {
    let mut entries: Vec<(&String, &Value)> = match labels {
        Value::Object(map) => map.iter().collect(),
        _ => Vec::new(),
    };
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let body: Vec<String> = entries
        .into_iter()
        .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), v))
        .collect();
    format!("{{{}}}", body.join(","))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Span(SpanRow),
    Log(LogRow),
    Metric(MetricRow),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

fn hex_id(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

fn small_json(v: &Value) -> bool {
    v.to_string().len() <= MAX_ATTRIBUTES_BYTES
}

fn json_has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(values) => values.iter().any(json_has_nul),
        Value::Object(values) => values
            .iter()
            .any(|(key, value)| key.contains('\0') || json_has_nul(value)),
        _ => false,
    }
}

impl SpanRow {
    pub fn validate(&self) -> Result<(), Invalid> {
        if !hex_id(&self.trace_id, 32) {
            return Err(Invalid(
                "trace_id must be 32 lowercase hex characters and not all zero",
            ));
        }
        if !hex_id(&self.span_id, 16) {
            return Err(Invalid(
                "span_id must be 16 lowercase hex characters and not all zero",
            ));
        }
        if self
            .parent_span_id
            .as_deref()
            .is_some_and(|p| !hex_id(p, 16))
        {
            return Err(Invalid(
                "parent_span_id must be 16 lowercase hex characters and not all zero",
            ));
        }
        if self.name.is_empty() || self.name.len() > MAX_NAME {
            return Err(Invalid("span name must be 1 to 1024 bytes"));
        }
        if self.name.contains('\0')
            || self
                .status_message
                .as_deref()
                .is_some_and(|s| s.contains('\0'))
            || json_has_nul(&self.attributes)
            || json_has_nul(&self.resource)
            || json_has_nul(&self.events)
        {
            return Err(Invalid("telemetry text must not contain NUL"));
        }
        if self.end_unix_nano < self.start_unix_nano {
            return Err(Invalid("span ends before it starts"));
        }
        if !(0..=2).contains(&self.status_code) || !(0..=5).contains(&self.kind) {
            return Err(Invalid("kind or status_code out of range"));
        }
        if !small_json(&self.attributes) || !small_json(&self.resource) || !small_json(&self.events)
        {
            return Err(Invalid("attributes, resource, or events exceed 64 KiB"));
        }
        Ok(())
    }
}

impl LogRow {
    pub fn validate(&self) -> Result<(), Invalid> {
        if !(1..=24).contains(&self.severity_number) {
            return Err(Invalid("severity_number must be 1 to 24"));
        }
        if self.trace_id.as_deref().is_some_and(|t| !hex_id(t, 32))
            || self.span_id.as_deref().is_some_and(|s| !hex_id(s, 16))
        {
            return Err(Invalid("trace_id or span_id is malformed"));
        }
        if self.span_id.is_some() && self.trace_id.is_none() {
            return Err(Invalid("a log with a span_id needs a trace_id"));
        }
        if self.severity_text.contains('\0')
            || self.body.contains('\0')
            || json_has_nul(&self.attributes)
            || json_has_nul(&self.resource)
        {
            return Err(Invalid("telemetry text must not contain NUL"));
        }
        if self.body.len() > MAX_ATTRIBUTES_BYTES
            || !small_json(&self.attributes)
            || !small_json(&self.resource)
        {
            return Err(Invalid("log body, attributes, or resource exceed 64 KiB"));
        }
        Ok(())
    }
}

impl MetricRow {
    pub fn validate(&self) -> Result<(), Invalid> {
        if self.name.is_empty() || self.name.len() > MAX_NAME {
            return Err(Invalid("metric name must be 1 to 1024 bytes"));
        }
        if self.name.contains('\0') || self.unit.contains('\0') || self.unit.len() > MAX_NAME {
            return Err(Invalid("telemetry text must not contain NUL"));
        }
        if !self.value.is_finite() {
            return Err(Invalid("metric value must be a finite number"));
        }
        if !(0..=2).contains(&self.temporality) {
            return Err(Invalid("temporality out of range"));
        }
        if self.time_unix_nano < 0 || self.start_unix_nano < 0 {
            return Err(Invalid("metric time must not be before 1970"));
        }
        let Value::Object(labels) = &self.labels else {
            return Err(Invalid("metric labels must be an object"));
        };
        let labels_ok = labels.iter().all(|(k, v)| {
            crate::conventions::METRIC_LABELS.contains(&k.as_str())
                && v.as_str().is_some_and(|v| {
                    !v.is_empty() && v.len() <= MAX_LABEL_VALUE && !v.contains('\0')
                })
        });
        if !labels_ok {
            return Err(Invalid(
                "a metric label must be tenant, project, service, host or container with a short string value",
            ));
        }
        if (self.kind == MetricKind::Histogram) != self.histogram.is_object() {
            return Err(Invalid("only a histogram carries buckets, and it must"));
        }
        if !small_json(&self.histogram) {
            return Err(Invalid("histogram exceeds 64 KiB"));
        }
        if self.exemplars.len() > MAX_EXEMPLARS {
            return Err(Invalid("a point keeps at most 8 exemplars"));
        }
        for e in &self.exemplars {
            if !hex_id(&e.trace_id, 32)
                || (!e.span_id.is_empty() && !hex_id(&e.span_id, 16))
                || !e.value.is_finite()
            {
                return Err(Invalid("exemplar ids or value are malformed"));
            }
        }
        Ok(())
    }
}

impl Row {
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Row::Span(s) => s.validate(),
            Row::Log(l) => l.validate(),
            Row::Metric(m) => m.validate(),
        }
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use serde_json::json;

    pub fn span(n: u64) -> SpanRow {
        SpanRow {
            trace_id: format!("{n:032x}"),
            span_id: format!("{n:016x}"),
            parent_span_id: None,
            name: format!("op-{n}"),
            kind: 2,
            start_unix_nano: 1_000 + n as i64,
            end_unix_nano: 2_000 + n as i64,
            status_code: 1,
            status_message: None,
            attributes: json!({"http.method": "GET"}),
            resource: json!({"service.name": "melt-test", "melt.tier": "app"}),
            events: json!([]),
        }
    }

    pub fn log(n: u64) -> LogRow {
        LogRow {
            time_unix_nano: 5_000 + n as i64,
            severity_number: 9,
            severity_text: "INFO".into(),
            body: format!("hello {n}"),
            trace_id: Some(format!("{n:032x}")),
            span_id: Some(format!("{n:016x}")),
            attributes: json!({}),
            resource: json!({"melt.tier": "app"}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn rejects_nul_in_text_and_nested_json() {
        let mut s = span(1);
        s.status_message = Some("bad\0status".into());
        assert!(s.validate().is_err());
        s.status_message = None;
        s.attributes = serde_json::json!({"nested": ["bad\u{0}value"]});
        assert!(s.validate().is_err());
        let mut l = log(1);
        l.body.push('\0');
        assert!(l.validate().is_err());
    }

    #[test]
    fn good_rows_validate() {
        assert!(span(1).validate().is_ok());
        assert!(log(1).validate().is_ok());
        assert!(Row::Span(span(2)).validate().is_ok());
    }

    #[test]
    fn ids_are_checked() {
        for bad in [
            "",
            "0",
            &"0".repeat(32),
            &"g".repeat(32),
            &"A".repeat(32),
            &"1".repeat(31),
            &"1".repeat(33),
        ] {
            let mut s = span(1);
            s.trace_id = bad.to_string();
            assert!(s.validate().is_err(), "trace_id {bad:?}");
        }
        let mut s = span(1);
        s.span_id = "0".repeat(16);
        assert!(s.validate().is_err(), "all-zero span id");
        s.span_id = "1".repeat(16);
        s.parent_span_id = Some("xyz".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn time_kind_status_and_name_are_checked() {
        let mut s = span(1);
        s.end_unix_nano = s.start_unix_nano - 1;
        assert!(s.validate().is_err());
        let mut s = span(1);
        s.status_code = 3;
        assert!(s.validate().is_err());
        let mut s = span(1);
        s.kind = 6;
        assert!(s.validate().is_err());
        let mut s = span(1);
        s.name.clear();
        assert!(s.validate().is_err());
        s.name = "x".repeat(MAX_NAME + 1);
        assert!(s.validate().is_err());
    }

    #[test]
    fn oversized_json_is_refused() {
        let mut s = span(1);
        s.attributes = serde_json::json!({ "blob": "x".repeat(MAX_ATTRIBUTES_BYTES) });
        assert_eq!(
            s.validate(),
            Err(Invalid("attributes, resource, or events exceed 64 KiB"))
        );
        let mut l = log(1);
        l.body = "x".repeat(MAX_ATTRIBUTES_BYTES + 1);
        assert!(l.validate().is_err());
    }

    #[test]
    fn log_checks() {
        let mut l = log(1);
        l.severity_number = 0;
        assert!(l.validate().is_err());
        let mut l = log(1);
        l.trace_id = None;
        assert!(l.validate().is_err(), "span id without trace id");
        l.span_id = None;
        assert!(l.validate().is_ok(), "a log with no trace context is fine");
    }
}

impl Row {
    pub fn resource(&self) -> &Value {
        match self {
            Row::Span(s) => &s.resource,
            Row::Log(l) => &l.resource,
            Row::Metric(m) => &m.labels,
        }
    }

    /// The tenant named by [`TENANT_KEY`] in the resource, or the empty string when the row has none.
    pub fn tenant(&self) -> &str {
        self.resource()
            .get(TENANT_KEY)
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// Set [`TENANT_KEY`] in the resource, replacing any value the producer sent. A resource that is not a
    /// JSON object becomes one holding only the tenant.
    pub fn set_tenant(&mut self, tenant: &str) {
        let resource = match self {
            Row::Span(s) => &mut s.resource,
            Row::Log(l) => &mut l.resource,
            Row::Metric(m) => &mut m.labels,
        };
        if !resource.is_object() {
            *resource = Value::Object(serde_json::Map::new());
        }
        if let Value::Object(map) = resource {
            map.insert(TENANT_KEY.to_string(), Value::String(tenant.to_string()));
        }
    }
}
