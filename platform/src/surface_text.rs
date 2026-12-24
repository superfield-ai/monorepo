//! The one rule for a string an agent wrote that a browser will be shown.
//!
//! Two callers keep it: the published surfaces of the executable (`src/surfaces.rs`) and the forge's page documents
//! (`forge::views`). It lives in the library so that both read one copy.

use serde_json::Value;

/// The JSON path of the first string that could carry executable or injected content, if any. Platform escapes
/// every string it renders, so this is the second layer: such a spec is refused before it is stored.
pub fn executable_content(v: &Value, path: &str) -> Option<String> {
    match v {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            let bad = s.contains('<')
                || s.contains('>')
                || s.contains("{{")
                || s.contains("${")
                || s.contains('`')
                || s.chars().any(|c| c.is_control())
                || ["javascript:", "vbscript:", "data:", "file:"]
                    .iter()
                    .any(|scheme| lower.contains(scheme));
            bad.then(|| path.to_string())
        }
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, x)| executable_content(x, &format!("{path}/{i}"))),
        Value::Object(m) => m.iter().find_map(|(k, x)| {
            // A key is a name in the contract. It carries no markup either.
            executable_content(&Value::String(k.clone()), &format!("{path}/{k}"))
                .or_else(|| executable_content(x, &format!("{path}/{k}")))
        }),
        _ => None,
    }
}

/// What [`executable_content`] refuses, in words an agent can act on.
pub const REFUSED_IN_TEXT: &[&str] = &[
    "<",
    ">",
    "{{",
    "${",
    "a backtick",
    "a control character",
    "javascript:",
    "vbscript:",
    "data:",
    "file:",
];
