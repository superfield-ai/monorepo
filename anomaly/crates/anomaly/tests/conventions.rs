//! A conforming row stays conforming through the sink's scrubber, and the defeat of one attribute is named.

use anomaly::code_function;
use anomaly::conventions::{check_span, exception, report, Resource, CODE_LINE_NUMBER};
use anomaly::model::{Row, SpanRow};
use anomaly::scrub::scrub_row;
use serde_json::{json, Value};

fn failing_span() -> SpanRow {
    let resource = Resource::new("anomaly-test", "0.1.0", "acme", "shop").with_deployment("dep-1");
    let mut attrs = exception(
        code_function!(),
        "io::Error",
        "disk full for ann@example.com",
    );
    attrs.extend(resource.error_dimensions(Some("ann")));
    SpanRow {
        trace_id: "a".repeat(32),
        span_id: "b".repeat(16),
        parent_span_id: None,
        name: "anomaly.test.write".into(),
        kind: 1,
        start_unix_nano: 1,
        end_unix_nano: 2,
        status_code: 2,
        status_message: Some("disk full".into()),
        attributes: Value::Object(attrs),
        resource: resource.to_json(),
        events: json!([]),
    }
}

#[test]
fn the_scrubber_keeps_a_failing_span_conforming() {
    let span = failing_span();
    let Row::Span(scrubbed) = scrub_row(&Row::Span(span)) else {
        unreachable!()
    };
    let problems = check_span(&scrubbed);
    assert!(problems.is_empty(), "{}", report(&problems));
    scrubbed.validate().unwrap();
    assert!(!scrubbed.attributes.to_string().contains("ann@"));
}

#[test]
fn without_the_line_number_the_check_names_it() {
    let mut span = failing_span();
    span.attributes
        .as_object_mut()
        .unwrap()
        .remove(CODE_LINE_NUMBER);
    let problems = check_span(&span);
    assert_eq!(report(&problems), "code.line.number: missing");
}
