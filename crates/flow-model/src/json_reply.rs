//! The JSON object an `expect: json` step's reply carries.
//!
//! A vendor often wraps its one object in a markdown fence, puts a sentence
//! before it, or adds text after it. A reply that is exactly one JSON value
//! parses as it always did. Otherwise the reply must hold exactly one
//! top-level object, and any text around it is kept for the caller to log.
//! Two different objects are ambiguous, so they fail by name.

use serde_json::Value;

/// The value a reply carries, and the reply's text outside that value.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonReply {
    pub value: Value,
    /// The text outside the object, trimmed. Empty when the reply was the value alone.
    pub surrounding: String,
}

/// Read the JSON value an `expect: json` reply carries.
///
/// The error text starts with `JSON parse error:` and names why the reply
/// could not be used.
pub fn parse_json_reply(reply: &str) -> Result<JsonReply, String> {
    let whole = match serde_json::from_str::<Value>(reply) {
        Ok(value) => {
            return Ok(JsonReply {
                value,
                surrounding: String::new(),
            })
        }
        Err(e) => e,
    };
    let spans = object_spans(reply);
    let Some(&(first_start, first_end)) = spans.first() else {
        return Err(format!(
            "JSON parse error: {whole}; the reply holds no JSON object"
        ));
    };
    let value = serde_json::from_str::<Value>(&reply[first_start..first_end])
        .expect("object_spans only keeps spans that parse");
    let others_differ = spans.iter().any(|&(start, end)| {
        serde_json::from_str::<Value>(&reply[start..end])
            .ok()
            .as_ref()
            != Some(&value)
    });
    if others_differ {
        return Err(format!(
            "JSON parse error: {whole}; the reply holds {} JSON objects, and they differ",
            spans.len()
        ));
    }
    let mut pieces = Vec::new();
    let mut at = 0;
    for &(start, end) in &spans {
        pieces.push(reply[at..start].trim());
        at = end;
    }
    pieces.push(reply[at..].trim());
    let surrounding = pieces
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(JsonReply { value, surrounding })
}

/// Whether a reply holds no JSON object at all, so that asking the agent
/// again for one is the only way to get a verdict out of it.
///
/// A reply with a bad object, or two differing ones, is not this case: asking
/// again would not make an ambiguous reply unambiguous.
pub fn holds_no_json_object(reply: &str) -> bool {
    parse_json_reply(reply).is_err() && object_spans(reply).is_empty()
}

/// The byte spans of every top-level `{...}` in `reply` that parses as an object.
///
/// Scanning resumes after each balanced span, so an object nested inside
/// another is never counted as a top-level object of its own.
fn object_spans(reply: &str) -> Vec<(usize, usize)> {
    let bytes = reply.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        match closing_brace(bytes, i) {
            Some(end) => {
                if serde_json::from_str::<Value>(&reply[i..end]).is_ok_and(|v| v.is_object()) {
                    spans.push((i, end));
                }
                i = end;
            }
            None => i += 1,
        }
    }
    spans
}

/// The index just past the `}` that closes the `{` at `open`, skipping braces inside strings.
fn closing_brace(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in bytes[open..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn value_of(reply: &str) -> Value {
        parse_json_reply(reply)
            .unwrap_or_else(|e| panic!("expected a value, got: {e}"))
            .value
    }

    #[test]
    fn a_reply_with_no_object_asks_for_one_and_an_ambiguous_reply_does_not() {
        assert!(holds_no_json_object(
            "The contextctl increment is already committed."
        ));
        assert!(!holds_no_json_object("{\"done\": true}"));
        assert!(!holds_no_json_object("{\"a\": 1} then {\"a\": 2}"));
    }

    #[test]
    fn a_reply_that_is_only_a_json_value_parses_as_before_with_no_surrounding_text() {
        let parsed = parse_json_reply("{\"done\": true}\n").unwrap();
        assert_eq!(parsed.value, json!({"done": true}));
        assert_eq!(parsed.surrounding, "");
        assert_eq!(value_of("[1, 2]"), json!([1, 2]));
        assert_eq!(value_of("\"text\""), json!("text"));
    }

    #[test]
    fn an_object_followed_by_trailing_text_is_taken_and_the_text_is_kept() {
        // The shape of the 2026-10-19 adopt-merged-requires-branch-tip reply.
        let reply =
            "{\"done\": true, \"unmet\": [], \"files\": [\"a.rs\"]}\n\nI also checked the docs.";
        let parsed = parse_json_reply(reply).unwrap();
        assert_eq!(
            parsed.value,
            json!({"done": true, "unmet": [], "files": ["a.rs"]})
        );
        assert_eq!(parsed.surrounding, "I also checked the docs.");
    }

    #[test]
    fn an_object_wrapped_in_a_markdown_fence_or_prose_is_taken() {
        let fenced =
            "Here is my report:\n```json\n{\"done\": false, \"unmet\": [\"tests\"]}\n```\n";
        let parsed = parse_json_reply(fenced).unwrap();
        assert_eq!(parsed.value, json!({"done": false, "unmet": ["tests"]}));
        assert_eq!(parsed.surrounding, "Here is my report:\n```json ```");
    }

    #[test]
    fn braces_inside_strings_and_nested_objects_do_not_end_the_object_early() {
        let reply = "done {\"note\": \"a } brace and \\\" quote\", \"inner\": {\"x\": 1}} ok";
        let parsed = parse_json_reply(reply).unwrap();
        assert_eq!(
            parsed.value,
            json!({"note": "a } brace and \" quote", "inner": {"x": 1}})
        );
        assert_eq!(parsed.surrounding, "done ok");
    }

    #[test]
    fn a_stray_brace_in_prose_before_the_object_does_not_hide_the_object() {
        let parsed = parse_json_reply("I used a { here. {\"done\": true}").unwrap();
        assert_eq!(parsed.value, json!({"done": true}));
        assert_eq!(parsed.surrounding, "I used a { here.");
    }

    #[test]
    fn identical_objects_repeated_in_the_reply_are_one_answer() {
        let parsed = parse_json_reply("{\"done\": true} again {\"done\": true}").unwrap();
        assert_eq!(parsed.value, json!({"done": true}));
        assert_eq!(parsed.surrounding, "again");
    }

    #[test]
    fn a_reply_with_no_json_object_fails_by_name() {
        let e = parse_json_reply("I am not JSON").unwrap_err();
        assert!(e.starts_with("JSON parse error:"), "{e}");
        assert!(e.contains("holds no JSON object"), "{e}");
    }

    #[test]
    fn a_reply_with_only_a_broken_object_fails_by_name() {
        let e = parse_json_reply("{\"done\": true,}").unwrap_err();
        assert!(e.contains("holds no JSON object"), "{e}");
    }

    #[test]
    fn two_different_top_level_objects_fail_by_name() {
        let e = parse_json_reply("{\"done\": true} then {\"done\": false}").unwrap_err();
        assert!(e.starts_with("JSON parse error:"), "{e}");
        assert!(e.contains("2 JSON objects, and they differ"), "{e}");
    }
}
