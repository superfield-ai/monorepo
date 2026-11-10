//! Legacy workflow to versioned workflow converter (`workflow-converter-preview`).
//!
//! A legacy file has no `format_version`. Its `${{ matrix.k }}` is a plain
//! string replace, and every other `${{ }}` stays literal text. A versioned
//! file is read by the typed grammar: values reach a `run:` command as quoted
//! environment references, not as spliced text.
//!
//! The converter adds the envelope (`format_version`, `mode`) to the source
//! text and touches nothing else, so comments and layout survive and the diff
//! is the review. It then proves the result: both texts go through the real
//! parser ([`parse_flow_yaml_named`]) and the two step lists are compared
//! field by field. Any difference is a refusal that names the first one.
//!
//! This module only computes. It reads no file and writes no file.

use crate::jobs::is_job_workflow;
use crate::parse::parse_flow_yaml_named;
use crate::types::{Flow, FlowMode, FlowStep};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The grammar version the converter emits.
pub const TARGET_FORMAT_VERSION: u32 = 1;

/// The prefix the typed grammar's shell binding gives its variables.
const BIND_PREFIX: &str = "FORGE_EXPR_";

/// A proven conversion. `converted` is the new text, `diff` the unified diff
/// from the legacy text, `steps` how many expanded steps were compared.
#[derive(Debug, Clone)]
pub struct Conversion {
    pub converted: String,
    pub diff: String,
    pub mode: FlowMode,
    pub steps: usize,
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    format_version: Option<u32>,
}

/// Convert `legacy` (read from `path`, used in messages only). `Err` is a
/// refusal and carries the reason by name.
pub fn convert_workflow(legacy: &str, path: &str) -> Result<Conversion, String> {
    if is_job_workflow(legacy) {
        return Err(format!(
            "{path}: refused: this is already a job workflow (jobs:), not a legacy flow"
        ));
    }
    if let Ok(Probe {
        format_version: Some(v),
    }) = serde_saphyr::from_str::<Probe>(legacy)
    {
        return Err(format!(
            "{path}: refused: already versioned (format_version: {v}); nothing to convert"
        ));
    }
    let old = parse_flow_yaml_named(legacy, path)
        .map_err(|e| format!("{path}: refused: the legacy file does not parse: {e}"))?;
    if let Some(step) = old
        .steps
        .iter()
        .find(|s| s.run.iter().any(|c| c.contains(BIND_PREFIX)))
    {
        return Err(format!(
            "{path}: refused: step '{}' mentions {BIND_PREFIX}, a name the typed grammar reserves for bound values",
            step.id
        ));
    }
    let mode = if old.is_scheduled() {
        FlowMode::Scheduled
    } else {
        FlowMode::Routed
    };
    let converted = with_envelope(legacy, mode);
    let new = parse_flow_yaml_named(&converted, path).map_err(|e| {
        format!(
            "{path}: refused: the converted output does not parse as the versioned grammar: {e}"
        )
    })?;
    check_equivalence(&old, &new, mode)
        .map_err(|d| format!("{path}: refused: not equivalent: {d}"))?;
    let diff = unified_diff(legacy, &converted, path);
    Ok(Conversion {
        converted,
        diff,
        mode,
        steps: old.steps.len(),
    })
}

/// `legacy` with the envelope keys added before its first content line, or
/// after a leading `---` marker. Header comments stay on top.
fn with_envelope(legacy: &str, mode: FlowMode) -> String {
    let mode = match mode {
        FlowMode::Routed => "routed",
        FlowMode::Scheduled => "scheduled",
    };
    let block = format!("format_version: {TARGET_FORMAT_VERSION}\nmode: {mode}\n");
    let mut offset = 0;
    for line in legacy.split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            offset += line.len();
            continue;
        }
        if t == "---" {
            offset += line.len();
            if !line.ends_with('\n') {
                return format!("{}\n{block}", &legacy[..offset]);
            }
        }
        break;
    }
    format!("{}{block}{}", &legacy[..offset], &legacy[offset..])
}

/// Prove `new` means what `old` means, or return the first difference.
pub fn check_equivalence(old: &Flow, new: &Flow, mode: FlowMode) -> Result<(), String> {
    if new.format_version != Some(TARGET_FORMAT_VERSION) || new.mode != Some(mode) {
        return Err(format!(
            "envelope: expected format_version {TARGET_FORMAT_VERSION} and mode {mode:?}, got {:?} and {:?}",
            new.format_version, new.mode
        ));
    }
    same("flow name", &old.name, &new.name)?;
    same("flow vendor", &old.vendor, &new.vendor)?;
    same("flow triggers", &old.triggers, &new.triggers)?;
    let ids = |f: &Flow| f.steps.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
    same("step ids", &ids(old), &ids(new))?;
    for (o, n) in old.steps.iter().zip(&new.steps) {
        compare_step(o, &unbind(n)?)?;
    }
    Ok(())
}

fn same<T: serde::Serialize>(what: &str, legacy: &T, converted: &T) -> Result<(), String> {
    let (l, c) = (json(legacy), json(converted));
    if l == c {
        Ok(())
    } else {
        Err(format!("{what}: legacy `{l}` but converted `{c}`"))
    }
}

fn json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Every field of a step: ids, commands, env, expectations, branches, cache
/// mounts and the rest, in the model's own field order.
fn compare_step(old: &FlowStep, new: &FlowStep) -> Result<(), String> {
    let (Value::Object(o), Value::Object(n)) = (json(old), json(new)) else {
        return Err("a step did not serialize as an object".into());
    };
    let mut keys: Vec<&String> = o.keys().chain(n.keys()).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
        let (l, c) = (
            o.get(k).unwrap_or(&Value::Null),
            n.get(k).unwrap_or(&Value::Null),
        );
        if l != c {
            return Err(format!(
                "step '{}' field `{k}`: legacy `{l}` but converted `{c}`",
                old.id
            ));
        }
    }
    Ok(())
}

/// The converted step with every `"${FORGE_EXPR_n}"` put back as its value,
/// when that is provably what the legacy splice produced. The typed grammar
/// quotes a bound value, the legacy replace does not, and the two agree only
/// when the shell reads both the same way. Anything else is refused here.
fn unbind(step: &FlowStep) -> Result<FlowStep, String> {
    let mut out = step.clone();
    let mut used = Vec::new();
    for (i, command) in step.run.iter().enumerate() {
        out.run[i] = unbind_command(&step.id, i, command, &step.env, &mut used)?;
    }
    for name in used {
        out.env.remove(&name);
    }
    Ok(out)
}

fn unbind_command(
    id: &str,
    index: usize,
    command: &str,
    env: &BTreeMap<String, String>,
    used: &mut Vec<String>,
) -> Result<String, String> {
    let open = format!("\"${{{BIND_PREFIX}");
    let mut out = String::new();
    let mut rest = command;
    while let Some(at) = rest.find(&open) {
        let after = &rest[at + open.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let name = format!("{BIND_PREFIX}{digits}");
        let tail = &after[digits.len()..];
        let (true, Some(value)) = (
            !digits.is_empty() && tail.starts_with("}\""),
            env.get(&name),
        ) else {
            // Not a binding: the text stays as written and is compared as is.
            out.push_str(&rest[..at + open.len()]);
            rest = after;
            continue;
        };
        let before = format!("{out}{}", &rest[..at]);
        let here = format!("step '{id}' run[{index}] value of {name}");
        if command.contains("<<") {
            return Err(format!(
                "{here}: a heredoc may not expand the bound reference the way the legacy splice did"
            ));
        }
        if let Some(why) = quote_hazard(&before) {
            return Err(format!("{here}: {why}"));
        }
        if let Some(why) = unsafe_value(value) {
            return Err(format!(
                "{here}: `{value}` {why}, so quoting it is not the legacy raw splice"
            ));
        }
        used.push(name);
        out = before;
        out.push_str(value);
        rest = &tail[2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Why a value may differ once quoted: the shell would split, expand or
/// reinterpret it when spliced raw, but not when quoted.
fn unsafe_value(v: &str) -> Option<&'static str> {
    if v.is_empty() {
        return Some("is empty (a raw splice vanishes, a quoted one is an empty argument)");
    }
    let ok = |c: char| c.is_ascii_alphanumeric() || "_./:@%+=,-".contains(c);
    if v.chars().all(ok) {
        None
    } else {
        Some("holds characters the shell treats specially")
    }
}

/// A binding sits where the shell reads it differently than a raw splice:
/// inside single quotes, or right after a backslash.
fn quote_hazard(before: &str) -> Option<&'static str> {
    let (mut single, mut double, mut escaped) = (false, false, false);
    for c in before.chars() {
        if escaped {
            escaped = false;
        } else if single {
            single = c != '\'';
        } else if c == '\\' {
            escaped = true;
        } else if c == '\'' && !double {
            single = true;
        } else if c == '"' {
            double = !double;
        }
    }
    if single {
        Some("it sits inside single quotes, where the quoted reference stays literal")
    } else if escaped {
        Some("it follows a backslash, which would escape the quote instead of the value")
    } else {
        None
    }
}

/// A unified diff with three lines of context. The converter's change is an
/// insertion, but the function is exact for any pair: it trims the common
/// head and tail and shows what is left as one hunk. Empty when equal.
pub fn unified_diff(old: &str, new: &str, path: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (removed, added) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    if removed.is_empty() && added.is_empty() {
        return String::new();
    }
    let (before, after) = (head.min(3), tail.min(3));
    let start = head - before;
    let range = |len: usize| {
        let first = if len == 0 { start } else { start + 1 };
        format!("{first},{len}")
    };
    let mut out = format!("--- a/{path}\n+++ b/{path} (converted)\n");
    out.push_str(&format!(
        "@@ -{} +{} @@\n",
        range(before + removed.len() + after),
        range(before + added.len() + after)
    ));
    for l in &a[start..head] {
        out.push_str(&format!(" {l}\n"));
    }
    for l in removed {
        out.push_str(&format!("-{l}\n"));
    }
    for l in added {
        out.push_str(&format!("+{l}\n"));
    }
    for l in &a[a.len() - tail..a.len() - tail + after] {
        out.push_str(&format!(" {l}\n"));
    }
    out
}

#[cfg(test)]
#[path = "convert_tests.rs"]
mod convert_tests;
