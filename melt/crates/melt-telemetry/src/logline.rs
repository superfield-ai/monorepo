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
        let mut exception = conv::exception(function, exception_type, message);
        // In this order, whatever order the map keeps; a key anomaly adds later follows them.
        for k in [
            conv::EXCEPTION_TYPE,
            conv::EXCEPTION_MESSAGE,
            conv::CODE_FILE_PATH,
            conv::CODE_LINE_NUMBER,
            conv::CODE_FUNCTION_NAME,
        ] {
            if let Some(v) = exception.remove(k) {
                line.fields.push((k.to_string(), v));
            }
        }
        line.fields.extend(exception);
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

    /// The line as one line of JSON: `event` first, then `severity`, the trace ids, the resource attributes in the
    /// order [`RESOURCE_ORDER`] names, and the fields in the order given.
    ///
    /// The order is written out here, key by key. It never comes from `serde_json::Map`, whose order depends on
    /// the `preserve_order` feature that Cargo unifies across a whole build. Melt does not enable that feature: it
    /// would change JSON key order in every crate a consumer builds with Melt (`scripts/check-melt-preserve-order.sh`).
    pub fn build(&self, resource: &Resource) -> String {
        let row = self.to_row(resource);
        let mut line = Ordered::default();
        line.put(conv::EVENT, json!(self.event));
        line.put("severity", json!(row.severity_text));
        if let (Some(t), Some(s)) = (&row.trace_id, &row.span_id) {
            line.put("trace_id", json!(t));
            line.put("span_id", json!(s));
        }
        if let Some(o) = row.resource.as_object() {
            for k in RESOURCE_ORDER {
                if let Some(v) = o.get(k) {
                    line.put(k, v.clone());
                }
            }
            // A key anomaly adds later is kept, after the known ones.
            for (k, v) in o {
                if !RESOURCE_ORDER.contains(&k.as_str()) {
                    line.put(k, v.clone());
                }
            }
        }
        // The fields in the order given, each with the value the row settled on, then the rest of the row's
        // attributes (the error dimensions).
        if let Some(o) = row.attributes.as_object() {
            for (k, _) in &self.fields {
                if let Some(v) = o.get(k).filter(|_| k != conv::EVENT) {
                    line.put(k, v.clone());
                }
            }
            for (k, v) in o {
                if k != conv::EVENT && !self.fields.iter().any(|(f, _)| f == k) {
                    line.put(k, v.clone());
                }
            }
        }
        line.to_json()
    }
}

/// The resource attributes of a log line, in the order they are printed.
pub const RESOURCE_ORDER: [&str; 11] = [
    conv::SERVICE_NAME,
    conv::SERVICE_VERSION,
    conv::SERVICE_INSTANCE_ID,
    conv::VCS_REF_HEAD_REVISION,
    conv::DEPLOYMENT_ID,
    conv::TENANT_ID,
    conv::PROJECT,
    conv::HOST_NAME,
    conv::CONTAINER_ID,
    conv::CONTAINER_NAME,
    conv::MELT_TIER,
];

/// A JSON object whose keys keep the order they were first put in. A key put twice keeps its first place and
/// takes the later value, as an insertion-ordered map would.
#[derive(Default)]
struct Ordered(Vec<(String, Value)>);

impl Ordered {
    fn put(&mut self, key: &str, value: Value) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    fn to_json(&self) -> String {
        let mut out = String::from("{");
        for (i, (k, v)) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&Value::String(k.clone()).to_string());
            out.push(':');
            out.push_str(&v.to_string());
        }
        out.push('}');
        out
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

    /// The keys of a printed line, in the order they were printed. Each key is a top-level `"key":`; no value in
    /// these lines is a string followed by a colon.
    fn keys_of(text: &str) -> Vec<String> {
        let v: Value = serde_json::from_str(text).unwrap();
        let mut keys: Vec<(usize, String)> = v
            .as_object()
            .unwrap()
            .keys()
            .map(|k| {
                let needle = format!("{}:", Value::String(k.clone()));
                (
                    text.find(&needle)
                        .unwrap_or_else(|| panic!("{needle} in {text}")),
                    k.clone(),
                )
            })
            .collect();
        keys.sort();
        keys.into_iter().map(|(_, k)| k).collect()
    }

    #[test]
    fn the_key_order_is_explicit_and_not_alphabetical() {
        let ctx = TraceContext::fresh().unwrap();
        let line = LogLine::error(
            "zz.failed",
            anomaly::code_function!(),
            "melt_pg::Error",
            "boom",
        )
        .trace(Some(&ctx))
        .field("zeta", json!(1))
        .field("alpha", json!(2))
        .field("zeta", json!(3))
        .end_user("bob");
        let text = line.build(&resource());
        let keys = keys_of(&text);
        let mut want: Vec<String> = ["event", "severity", "trace_id", "span_id"]
            .iter()
            .chain(RESOURCE_ORDER.iter())
            .chain(
                [
                    "exception.type",
                    "exception.message",
                    "code.file.path",
                    "code.line.number",
                    "code.function.name",
                    "zeta",
                    "alpha",
                    "enduser.pseudo.id",
                ]
                .iter(),
            )
            .map(|k| k.to_string())
            .collect();
        assert_eq!(keys, want, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["zeta"], 3,
            "a repeated field keeps its first place and its last value"
        );
        // The same line from a map would be sorted (or insertion-ordered under preserve_order); this one is neither
        // when the two differ.
        want.sort();
        assert_ne!(keys, want);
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
