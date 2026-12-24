//! What `melt-collector` prints, read back and held to the log conventions (`anomaly::conventions`).

use anomaly::conventions::{check_log, report, RESOURCE_REQUIRED};
use anomaly::model::LogRow;
use serde_json::{json, Map, Value};
use std::process::Command;

/// A printed line, split back into the row it came from: the resource keys, and the rest as attributes.
fn row_of(line: &str) -> LogRow {
    let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    let (mut resource, mut attributes) = (Map::new(), Map::new());
    for (k, val) in v.as_object().unwrap() {
        let is_resource = RESOURCE_REQUIRED.contains(&k.as_str())
            || ["host.name", "container.id", "container.name", "melt.tier"].contains(&k.as_str());
        if is_resource {
            &mut resource
        } else {
            &mut attributes
        }
        .insert(k.clone(), val.clone());
    }
    let severity = attributes.remove("severity").unwrap();
    let text = severity.as_str().unwrap().to_string();
    LogRow {
        time_unix_nano: 1,
        severity_number: if text == "ERROR" { 17 } else { 9 },
        severity_text: text,
        body: v["event"].as_str().unwrap().to_string(),
        trace_id: attributes
            .remove("trace_id")
            .map(|t| t.as_str().unwrap().to_string()),
        span_id: attributes
            .remove("span_id")
            .map(|t| t.as_str().unwrap().to_string()),
        attributes: Value::Object(attributes),
        resource: json!(resource),
    }
}

#[test]
fn the_collectors_error_line_conforms() {
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_melt-collector")
            .unwrap()
            .leak(),
    )
    .arg("bogus")
    .env_remove("MELT_COLLECTOR_RETENTION")
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text.lines().next().expect("one line");
    let row = row_of(line);
    assert_eq!(row.attributes["event"], "collector.failed");
    let problems = check_log(&row);
    assert!(problems.is_empty(), "{}: {line}", report(&problems));
    assert!(row.attributes["code.file.path"]
        .as_str()
        .unwrap()
        .ends_with("melt-collector.rs"));
}
