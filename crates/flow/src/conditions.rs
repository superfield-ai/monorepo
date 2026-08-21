use serde_json::Value;

pub fn evaluate_condition(condition: &str, response: &Value) -> bool {
    let cond = condition.trim();

    if let Some(idx) = cond.find(" == ") {
        let path = &cond[..idx].trim();
        let expected = &cond[idx + 4..].trim();
        let val = get_path(response, path);
        return matches_simple(val, expected);
    }

    if let Some(idx) = cond.find(" = ") {
        let path = &cond[..idx].trim();
        let expected = &cond[idx + 2..].trim();
        let val = get_path(response, path);
        return matches_simple(val, expected);
    }

    if let Some(rest) = cond.strip_prefix("!") {
        return !evaluate_condition(rest.trim(), response);
    }

    if let Some(parts) = split_condition(cond, " && ") {
        let mut left = parts.0.clone();
        left.push(parts.1);
        return left.iter().all(|p| evaluate_condition(p, response));
    }

    if let Some(parts) = split_condition(cond, " || ") {
        let mut left = parts.0.clone();
        left.push(parts.1);
        return left.iter().any(|p| evaluate_condition(p, response));
    }

    if let Some(idx) = cond.find(" != ") {
        let path = &cond[..idx].trim();
        let expected = &cond[idx + 3..].trim();
        let val = get_path(response, path);
        return !matches_simple(val, expected);
    }

    false
}

fn split_condition<'a>(cond: &'a str, sep: &'a str) -> Option<(Vec<&'a str>, &'a str)> {
    let full = cond.trim();
    let mut depth = 0i32;
    let mut result = Vec::new();
    let mut last_end = 0;
    let mut found = false;

    let chars: Vec<char> = full.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {
                if depth == 0 && full[i..].starts_with(sep) {
                    let part: &str = full[last_end..i].trim();
                    result.push(part);
                    last_end = i + sep.len();
                    found = true;
                }
            }
        }
        i += 1;
    }

    if found {
        let last: &str = full[last_end..].trim();
        Some((result, last))
    } else {
        None
    }
}

fn get_path<'a>(response: &'a Value, path: &str) -> Option<&'a Value> {
    if path == "true" || path == "false" {
        return None;
    }
    let path = path.trim_start_matches('.').trim_start_matches('/');
    let key = path.trim_start_matches('.').trim_start_matches('/');

    let mut current = response;
    for part in key.split('.') {
        match current {
            Value::Object(map) => {
                current = map.get(part)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn matches_simple(val: Option<&Value>, expected: &str) -> bool {
    match (val, expected) {
        (Some(Value::Bool(b)), "true") => *b,
        (Some(Value::Bool(b)), "false") => !*b,
        (Some(Value::String(s)), other) => s == other,
        (Some(Value::Number(n)), other) => {
            n.as_i64()
                .map(|ni| ni.to_string() == other)
                .unwrap_or(false)
                || n.as_u64()
                    .map(|nu| nu.to_string() == other)
                    .unwrap_or(false)
                || n.as_f64()
                    .map(|nf| nf.to_string() == other)
                    .unwrap_or(false)
        }
        (Some(Value::Null), "null") => true,
        (None, "null") => true,
        (Some(v), _) if v.is_null() => expected == "null",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // These deliberately stop at single comparisons — no `&&`/`||`, and no
    // leading `!` combined with a comparison. `==`/`=` are matched before
    // either the `&&`/`||` splitter or the `!`-prefix check ever run, so
    // `.a == true && .b == null` reads as one equality whose expected value
    // is the literal string "true && .b == null", and `!.ok == true` reads
    // the same way — the `!` never gets stripped, because " == " is found
    // first and consumes the whole condition. A test asserting the correct
    // behavior for either shape would fail until that's fixed, and one
    // asserting the current behavior would lock the bug in as "tested".
    // Tracked separately as `flow-condition-precedence`, which fixes the
    // precedence (leading-bang-plus-comparison included — found while writing
    // these tests, not previously known) and adds that coverage.

    #[test]
    fn equals_true_matches_a_bool_field() {
        assert!(evaluate_condition(".ok == true", &json!({"ok": true})));
        assert!(!evaluate_condition(".ok == true", &json!({"ok": false})));
    }

    #[test]
    fn equals_matches_a_string_field() {
        assert!(evaluate_condition(
            ".status == done",
            &json!({"status": "done"})
        ));
        assert!(!evaluate_condition(
            ".status == done",
            &json!({"status": "pending"})
        ));
    }

    #[test]
    fn equals_matches_a_number_field() {
        assert!(evaluate_condition(".count == 3", &json!({"count": 3})));
        assert!(!evaluate_condition(".count == 3", &json!({"count": 4})));
    }

    #[test]
    fn equals_null_matches_a_missing_or_null_field() {
        assert!(evaluate_condition(".missing == null", &json!({})));
        assert!(evaluate_condition(".x == null", &json!({"x": null})));
        assert!(!evaluate_condition(".x == null", &json!({"x": "present"})));
    }

    #[test]
    fn not_equals_is_the_negation_of_equals() {
        assert!(evaluate_condition(
            ".status != done",
            &json!({"status": "pending"})
        ));
        assert!(!evaluate_condition(
            ".status != done",
            &json!({"status": "done"})
        ));
    }

    #[test]
    fn nested_path_reads_through_an_object() {
        assert!(evaluate_condition(
            ".data.status == ready",
            &json!({"data": {"status": "ready"}})
        ));
    }
}
