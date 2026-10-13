//! One log line of `melt-collector`: a JSON object on a single line, built with `serde_json`.

use serde_json::{Map, Value};

/// The line for `event` with `fields` after it, in the order given.
pub fn log_line(event: &str, fields: &[(&str, Value)]) -> String {
    let mut map = Map::new();
    map.insert("event".to_string(), Value::from(event));
    for (k, v) in fields {
        map.insert((*k).to_string(), v.clone());
    }
    Value::Object(map).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_event_first_and_field_order() {
        let line = log_line("pruned", &[("spans", json!(3)), ("logs", json!(4))]);
        assert_eq!(line, r#"{"event":"pruned","spans":3,"logs":4}"#);
    }

    #[test]
    fn hostile_values_round_trip() {
        let hostile = "q\" b\\ n\n r\r t\t nul\u{0} bell\u{7} esc\u{1b} del\u{7f} é 😀 \u{2028}";
        let line = log_line(hostile, &[(hostile, json!(hostile)), ("n", json!(7))]);
        assert!(!line.contains('\n'), "a log line must stay on one line");
        let parsed: Value = serde_json::from_str(&line).expect("line parses");
        assert_eq!(parsed["event"], hostile);
        assert_eq!(parsed[hostile], hostile);
        assert_eq!(parsed["n"], 7);
    }
}
