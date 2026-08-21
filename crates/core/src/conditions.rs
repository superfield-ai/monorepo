use serde_json::Value;

pub fn evaluate_condition(condition: &str, response: &Value) -> bool {
    let cond = condition.trim();

    // Handle simple boolean conditions like ".novel == true"
    if let Some(idx) = cond.find(" == ") {
        let path = &cond[..idx].trim();
        let expected = &cond[idx + 4..].trim();
        let val = get_path(response, path);
        return matches_simple(val, expected);
    }

    // Handle simple equality conditions like ".novel = true"
    if let Some(idx) = cond.find(" = ") {
        let path = &cond[..idx].trim();
        let expected = &cond[idx + 2..].trim();
        let val = get_path(response, path);
        return matches_simple(val, expected);
    }

    // Handle negated: "! .novel"
    if let Some(rest) = cond.strip_prefix("!") {
        return !evaluate_condition(rest.trim(), response);
    }

    // Handle combined conditions with &&
    if let Some(parts) = split_condition(cond, " && ") {
        let mut left = parts.0.clone();
        left.push(parts.1);
        return left.iter().all(|p| evaluate_condition(p, response));
    }

    // Handle combined conditions with ||
    if let Some(parts) = split_condition(cond, " || ") {
        let mut left = parts.0.clone();
        left.push(parts.1);
        return left.iter().any(|p| evaluate_condition(p, response));
    }

    // Handle ".existing_feature != null"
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
        result.push(full[last_end..].trim());
        let last = result.pop().unwrap();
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
