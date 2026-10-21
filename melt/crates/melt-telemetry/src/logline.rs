//! One log line of `melt-collector`: a JSON object on a single line, built with `serde_json`. The builder follows
//! `anomaly::conventions`: a severity, a short stable `event` name, `trace_id` and `span_id` whenever a span is
//! active, the resource attributes, and the fields after them. An ERROR line also carries the exception, the code
//! location and the error dimensions, like a failing span.

use anomaly::conventions::{self as conv, Resource};
use anomaly::model::LogRow;
use anomaly::trace::TraceContext;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// OTLP severity levels, by their lowest severity number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Debug,
    Info,
    Warn,
    Error,
}

impl Severity {
    pub fn number(self) -> i16 {
        match self {
            Severity::Debug => 5,
            Severity::Info => 9,
            Severity::Warn => 13,
            Severity::Error => 17,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Severity::Debug => "DEBUG",
            Severity::Info => "INFO",
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
        }
    }
}

/// A log line under construction.
#[derive(Debug, Clone)]
pub struct LogLine {
    severity: Severity,
    event: String,
    trace: Option<(String, String)>,
    fields: Vec<(String, Value)>,
    end_user: Option<String>,
}

impl LogLine {
    /// A line for `event`, a short stable name in lower case such as `runtime.started`.
    pub fn new(severity: Severity, event: &str) -> LogLine {
        LogLine {
            severity,
            event: event.to_string(),
            trace: None,
            fields: Vec::new(),
            end_user: None,
        }
    }

    /// An ERROR line for `event`. The exception type, the scrubbed message, and the file and line of the caller are
    /// filled in. Pass `anomaly::code_function!()` for `function`.
    #[track_caller]
    pub fn error(event: &str, function: &str, exception_type: &str, message: &str) -> LogLine {
        let mut line = LogLine::new(Severity::Error, event);
        for (k, v) in conv::exception(function, exception_type, message) {
            line.fields.push((k, v));
        }
        line
    }

    /// Fill `trace_id` and `span_id` from the span that is active, when one is.
    pub fn trace(mut self, ctx: Option<&TraceContext>) -> LogLine {
        self.trace = ctx.map(|c| (c.trace_id.clone(), c.span_id.clone()));
        self
    }

    pub fn field(mut self, key: &str, value: Value) -> LogLine {
        self.fields.push((key.to_string(), value));
        self
    }

    /// The end user this line is about. Only a pseudonym of it is ever written.
    pub fn end_user(mut self, user: &str) -> LogLine {
        self.end_user = Some(user.to_string());
        self
    }

    /// The line as a row that `anomaly::conventions::check_log` can judge.
    pub fn to_row(&self, resource: &Resource) -> LogRow {
        let mut attributes = Map::new();
        attributes.insert(conv::EVENT.into(), json!(self.event));
        for (k, v) in &self.fields {
            attributes.insert(k.clone(), v.clone());
        }
        if self.severity == Severity::Error || self.end_user.is_some() {
            for (k, v) in resource.error_dimensions(self.end_user.as_deref()) {
                attributes.insert(k, v);
            }
        }
        LogRow {
            time_unix_nano: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64),
            severity_number: self.severity.number(),
            severity_text: self.severity.text().to_string(),
            body: self.event.clone(),
            trace_id: self.trace.as_ref().map(|t| t.0.clone()),
            span_id: self.trace.as_ref().map(|t| t.1.clone()),
            attributes: Value::Object(attributes),
            resource: resource.to_json(),
        }
    }

    /// The line as one line of JSON: `event` first, then `severity`, the trace ids, the resource attributes, and
    /// the fields in the order given.
    pub fn build(&self, resource: &Resource) -> String {
        let row = self.to_row(resource);
        let mut map = Map::new();
        map.insert(conv::EVENT.into(), json!(self.event));
        map.insert("severity".into(), json!(row.severity_text));
        if let (Some(t), Some(s)) = (&row.trace_id, &row.span_id) {
            map.insert("trace_id".into(), json!(t));
            map.insert("span_id".into(), json!(s));
        }
        for part in [&row.resource, &row.attributes] {
            if let Some(o) = part.as_object() {
                for (k, v) in o {
                    if k != conv::EVENT {
                        map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        Value::Object(map).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anomaly::conventions::{check_log, report};

    fn resource() -> Resource {
        Resource::new("melt-collector", "0.1.0", "system", "melt").with_deployment("dep-1")
    }

    fn conforms(line: &LogLine) {
        let row = line.to_row(&resource());
        let problems = check_log(&row);
        assert!(problems.is_empty(), "{}", report(&problems));
        row.validate().unwrap();
    }

    #[test]
    fn keeps_event_first_and_field_order() {
        let line = LogLine::new(Severity::Info, "pruned")
            .field("spans", json!(3))
            .field("logs", json!(4));
        conforms(&line);
        let text = line.build(&resource());
        assert!(
            text.starts_with(
                r#"{"event":"pruned","severity":"INFO","service.name":"melt-collector""#
            ),
            "{text}"
        );
        assert!(text.ends_with(r#""spans":3,"logs":4}"#), "{text}");
    }

    #[test]
    fn an_active_span_gives_both_ids_and_no_span_gives_neither() {
        let ctx = TraceContext::fresh().unwrap();
        let line = LogLine::new(Severity::Info, "listening").trace(Some(&ctx));
        conforms(&line);
        let v: Value = serde_json::from_str(&line.build(&resource())).unwrap();
        assert_eq!(v["trace_id"], ctx.trace_id);
        assert_eq!(v["span_id"], ctx.span_id);
        let row = line.to_row(&resource());
        assert_eq!(row.trace_id, Some(ctx.trace_id));
        assert_eq!(row.span_id, Some(ctx.span_id));
        let bare: Value =
            serde_json::from_str(&LogLine::new(Severity::Info, "x.y").build(&resource())).unwrap();
        assert!(bare.get("trace_id").is_none() && bare.get("span_id").is_none());
    }

    #[test]
    fn an_error_line_has_the_exception_location_and_dimensions() {
        let line = LogLine::error(
            "prune.failed",
            anomaly::code_function!(),
            "melt_pg::Error",
            "cannot connect for bob@example.com",
        )
        .end_user("bob");
        conforms(&line);
        let v: Value = serde_json::from_str(&line.build(&resource())).unwrap();
        for k in [
            "exception.type",
            "exception.message",
            "code.file.path",
            "code.line.number",
            "code.function.name",
            "host.name",
            "container.id",
            "enduser.pseudo.id",
            "deployment.id",
            "service.version",
        ] {
            assert!(v.get(k).is_some(), "{k} in {v}");
        }
        let text = v.to_string();
        assert!(
            !text.contains("bob@") && !text.contains("\"bob\""),
            "{text}"
        );
    }

    #[test]
    fn a_bad_event_name_fails_the_check() {
        let row = LogLine::new(Severity::Info, "Bad Event").to_row(&resource());
        assert_eq!(check_log(&row)[0].key, "event");
    }

    #[test]
    fn hostile_values_round_trip() {
        let hostile = "q\" b\\ n\n r\r t\t nul\u{0} bell\u{7} esc\u{1b} del\u{7f} é 😀 \u{2028}";
        let line = LogLine::new(Severity::Info, hostile)
            .field(hostile, json!(hostile))
            .field("n", json!(7))
            .build(&resource());
        assert!(!line.contains('\n'), "a log line must stay on one line");
        let parsed: Value = serde_json::from_str(&line).expect("line parses");
        assert_eq!(parsed["event"], hostile);
        assert_eq!(parsed[hostile], hostile);
        assert_eq!(parsed["n"], 7);
    }
}
