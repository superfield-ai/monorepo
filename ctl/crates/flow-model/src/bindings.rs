//! `{{steps.<id>.output}}` (`workctl-step-output-binding-max-visits-ci-event-wait`):
//! a later prompt reads the output of an earlier step in the same flow.
//!
//! Pure text and data. The parser checks every reference against the flow's
//! step ids ([`references`]). The ledger captures a step's output when the
//! step finishes ([`output_of`], stored under [`output_key`] in the execution's
//! variables, untruncated, unlike the persisted reply). The harness binds the
//! values into the prompt last ([`bind`]), after `@skill:` and `{{feature.*}}`
//! resolution, so a log or a verdict that contains `{{` or `@skill:` is
//! handed to the agent as text and never read as a placeholder.

use crate::types::StepKind;
use std::collections::HashMap;

const OPEN: &str = "{{";
const CLOSE: &str = "}}";
const PREFIX: &str = "steps.";
const SUFFIX: &str = ".output";

/// The execution variable that holds step `id`'s output.
pub fn output_key(id: &str) -> String {
    format!("{PREFIX}{id}{SUFFIX}")
}

/// The step a `{{…}}` key names, when the key is in the `steps.` namespace.
/// `Some(Err)` for a key in that namespace that is not `steps.<id>.output`.
fn step_of_key(key: &str) -> Option<Result<&str, String>> {
    let rest = key.strip_prefix(PREFIX)?;
    Some(match rest.strip_suffix(SUFFIX) {
        Some(id) if !id.trim().is_empty() => Ok(id),
        _ => Err(format!(
            "unknown placeholder {{{{{key}}}}}. The steps. namespace has one form: {{{{steps.<id>.output}}}}"
        )),
    })
}

/// Whether `key` (the inside of a `{{…}}`, trimmed) is in the `steps.` namespace.
pub fn is_step_key(key: &str) -> bool {
    key.starts_with(PREFIX)
}

/// The step ids `text` reads, in order and without repeats.
///
/// `Err` names a `{{steps.…}}` placeholder of any other shape, so a typo such
/// as `{{steps.review.out}}` is refused when the flow is read and not
/// delivered to an agent as literal text.
pub fn references(text: &str) -> Result<Vec<String>, String> {
    let mut ids: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find(CLOSE) else { break };
        if let Some(found) = step_of_key(after[..end].trim()) {
            let id = found?.to_string();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        rest = &after[end + CLOSE.len()..];
    }
    Ok(ids)
}

/// Replace every `{{steps.<id>.output}}` in `text` with the output held in
/// `variables`. A reference to a step that has not run in this execution is an
/// error, never an empty string: an agent told nothing is worse than a run
/// that stops and says which step has not produced anything.
///
/// One pass over `text`: a value that itself contains a placeholder is not
/// read again.
pub fn bind(text: &str, variables: &HashMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find(CLOSE) else { break };
        let key = after[..end].trim();
        match step_of_key(key) {
            Some(found) => {
                let id = found?;
                let value = variables.get(&output_key(id)).ok_or_else(|| {
                    format!("{{{{{key}}}}}: step '{id}' has not run in this execution, so it has no output yet")
                })?;
                out.push_str(&rest[..start]);
                out.push_str(value);
            }
            None => out.push_str(&rest[..start + OPEN.len() + end + CLOSE.len()]),
        }
        rest = &after[end + CLOSE.len()..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The output a finished step offers a later prompt. A `run:` step offers its
/// stdout. A `wait:` step, and a prompt step that replied JSON, offer the
/// outcome object. A text reply is offered as it came.
pub fn output_of(kind: StepKind, parsed: Option<&serde_json::Value>, response: &str) -> String {
    match (kind, parsed) {
        (StepKind::Run, Some(outcome)) => outcome
            .get("stdout")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        (_, Some(serde_json::Value::String(text))) => text.clone(),
        (_, Some(value)) => value.to_string(),
        (_, None) => response.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn references_lists_each_step_once_in_order() {
        let text = "a {{steps.review.output}} b {{ steps.precheck.output }} c {{steps.review.output}} {{feature.id}}";
        assert_eq!(references(text).unwrap(), vec!["review", "precheck"]);
    }

    #[test]
    fn references_refuses_any_other_steps_placeholder() {
        for bad in [
            "{{steps.review}}",
            "{{steps.review.out}}",
            "{{steps..output}}",
            "{{steps.}}",
        ] {
            let err = references(bad).unwrap_err();
            assert!(err.contains("steps.<id>.output"), "{bad}: {err}");
        }
    }

    #[test]
    fn bind_inserts_the_value_once_and_does_not_reread_it() {
        let mut vars = HashMap::new();
        vars.insert(
            output_key("review"),
            "found {{steps.review.output}} and @skill:x".to_string(),
        );
        let out = bind("before {{steps.review.output}} after {{feature.id}}", &vars).unwrap();
        assert_eq!(
            out,
            "before found {{steps.review.output}} and @skill:x after {{feature.id}}"
        );
    }

    #[test]
    fn bind_refuses_a_step_that_has_not_run() {
        let err = bind("{{steps.review.output}}", &HashMap::new()).unwrap_err();
        assert!(err.contains("step 'review' has not run"), "{err}");
    }

    #[test]
    fn bind_leaves_an_unclosed_brace_and_other_namespaces_alone() {
        let vars = HashMap::new();
        assert_eq!(
            bind("x {{feature.id}} {{open", &vars).unwrap(),
            "x {{feature.id}} {{open"
        );
    }

    #[test]
    fn output_of_reads_stdout_for_run_and_the_object_for_json() {
        let run = json!({"success": true, "stdout": "tail of log"});
        assert_eq!(output_of(StepKind::Run, Some(&run), "{}"), "tail of log");
        let verdict = json!({"pass": false});
        assert_eq!(
            output_of(StepKind::Prompt, Some(&verdict), "x"),
            r#"{"pass":false}"#
        );
        assert_eq!(
            output_of(StepKind::Wait, Some(&verdict), "x"),
            r#"{"pass":false}"#
        );
        assert_eq!(
            output_of(StepKind::Prompt, None, "plain text"),
            "plain text"
        );
    }
}
