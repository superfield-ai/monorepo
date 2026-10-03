//! The typed `${{ }}` grammar applied to a versioned flow's steps.
//!
//! Only `expand_matrices` calls this, and only when `Flow.format_version` is
//! set. An unversioned flow never reaches this file: its matrix values go
//! through the legacy string replace in `parse.rs`, unchanged.
//!
//! Two rules decide everything here. A `run:` command is never built by
//! splicing a value into it: [`bind_for_shell_from`] leaves quoted
//! `"${FORGE_EXPR_n}"` references in the command and the values travel in
//! `FlowStep.env`. Every other string field is plain text, so
//! [`Template::render`] is the right tool for it.

use crate::expr::{bind_for_shell_from, parse_template, Expr, ExprError, ExprKind, Part, Template};
use crate::types::FlowStep;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The prefix `bind_for_shell` owns. A user `env:` key may not start with it.
pub const RESERVED_ENV_PREFIX: &str = "FORGE_EXPR_";

/// Every templated string of a step, with the name its errors use.
fn fields(step: &FlowStep) -> Vec<(String, &str)> {
    let mut out: Vec<(String, &str)> = vec![("prompt".into(), &step.prompt)];
    for (i, c) in step.run.iter().enumerate() {
        out.push((format!("run[{i}]"), c));
    }
    for (k, v) in &step.env {
        out.push((format!("env.{k}"), v));
    }
    let opt = [
        ("working-directory", &step.working_directory),
        ("shell", &step.shell),
        ("container", &step.container),
    ];
    for (name, v) in opt {
        if let Some(v) = v {
            out.push((name.into(), v));
        }
    }
    for (i, c) in step.cache.iter().enumerate() {
        out.push((format!("cache[{i}].name"), &c.name));
        out.push((format!("cache[{i}].key"), &c.key));
        for (j, p) in c.paths.iter().enumerate() {
            out.push((format!("cache[{i}].paths[{j}]"), p));
        }
    }
    out
}

fn is_matrix(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Ident(n) if n == "matrix")
}

/// Refuse a name the parse-time context does not hold. The context is
/// `{matrix: {axis: value}}` and nothing else, so any other root, or an axis
/// the step does not declare, is a mistake that would otherwise render empty.
fn check_names(e: &Expr, axes: Option<&BTreeSet<String>>, src: &str) -> Result<(), ExprError> {
    let axis_ok = |name: &str| axes.is_some_and(|a| a.contains(name));
    match &e.kind {
        ExprKind::Ident(n) => {
            if n != "matrix" {
                return Err(ExprError::at(
                    src,
                    e.start,
                    format!("unknown identifier `{n}` (only `matrix` is available here)"),
                ));
            }
            if axes.is_none() {
                return Err(ExprError::at(
                    src,
                    e.start,
                    "`matrix` is used but the step has no strategy.matrix",
                ));
            }
            Ok(())
        }
        ExprKind::Field(inner, name) if is_matrix(inner) => {
            check_names(inner, axes, src)?;
            if axis_ok(name) {
                Ok(())
            } else {
                Err(ExprError::at(
                    src,
                    inner.start,
                    format!("matrix has no axis `{name}`"),
                ))
            }
        }
        ExprKind::Field(inner, _) | ExprKind::Not(inner) => check_names(inner, axes, src),
        ExprKind::Index(inner, idx) => {
            check_names(inner, axes, src)?;
            if let (true, ExprKind::Str(k)) = (is_matrix(inner), &idx.kind) {
                if !axis_ok(k) {
                    return Err(ExprError::at(
                        src,
                        idx.start,
                        format!("matrix has no axis `{k}`"),
                    ));
                }
            }
            check_names(idx, axes, src)
        }
        ExprKind::Bin(_, l, r) => {
            check_names(l, axes, src)?;
            check_names(r, axes, src)
        }
        ExprKind::Call(_, args) => args.iter().try_for_each(|a| check_names(a, axes, src)),
        _ => Ok(()),
    }
}

/// 0-based index of the line that opens step `id` (`- id: x` or `id: x`).
fn step_index(yaml: &str, id: &str) -> Option<usize> {
    let want = format!("id: {id}");
    yaml.lines().position(|l| {
        let t = l.trim();
        t == want || t.strip_prefix("- ").is_some_and(|r| r.trim() == want)
    })
}

/// `path:line: message`, the line being the step's own (line 1 if not found).
pub(crate) fn at_step(yaml: &str, path: &str, id: &str, message: String) -> String {
    let line = step_index(yaml, id).map_or(1, |n| n + 1);
    format!("{path}:{line}: {message}")
}

fn line_of_key(yaml: &str, step_id: &str, key: &str) -> Option<usize> {
    let want = format!("{key}:");
    yaml.lines()
        .enumerate()
        .skip(step_index(yaml, step_id)?)
        .find(|(_, l)| l.trim_start().starts_with(&want))
        .map(|(n, _)| n + 1)
}

/// Parse-time checks of one step of a versioned flow. Returns the final
/// `path:line: message` string.
pub(crate) fn check_step(
    step: &FlowStep,
    axes: Option<&BTreeSet<String>>,
    yaml: &str,
    path: &str,
) -> Result<(), String> {
    if let Some(key) = step.env.keys().find(|k| k.starts_with(RESERVED_ENV_PREFIX)) {
        let line = line_of_key(yaml, &step.id, key).unwrap_or(1);
        return Err(format!(
            "{path}:{line}: Step '{}' env key '{key}' is reserved: names starting with \
             {RESERVED_ENV_PREFIX} carry bound expression values",
            step.id
        ));
    }
    for (label, text) in fields(step) {
        let wrap = |e: ExprError| at_step(yaml, path, &step.id, format!("{label}: {e}"));
        let template = parse_template(text).map_err(wrap)?;
        for part in &template.parts {
            if let Part::Expr(e) = part {
                check_names(e, axes, &template.source).map_err(wrap)?;
            }
        }
        // The interpreter name is a command word: splicing a value there is
        // the same hazard as splicing into a command, and it has no env route.
        if label == "shell" && template.parts.iter().any(|p| matches!(p, Part::Expr(_))) {
            return Err(at_step(
                yaml,
                path,
                &step.id,
                "shell: may not contain ${{ }} in a versioned flow".to_string(),
            ));
        }
    }
    Ok(())
}

fn render_field(label: &str, text: &str, ctx: &Value) -> Result<String, String> {
    parse_template(text)
        .and_then(|t: Template| t.render(ctx))
        .map_err(|e| format!("{label}: {e}"))
}

/// Evaluate a versioned step's templates against `{matrix: vars}`. `run:`
/// commands are bound for the shell, every other field is rendered as text.
pub(crate) fn expand_step(
    step: &mut FlowStep,
    vars: &BTreeMap<String, String>,
) -> Result<(), String> {
    let ctx = json!({ "matrix": vars });
    let r = |label: &str, text: &str| render_field(label, text, &ctx);
    step.prompt = r("prompt", &step.prompt)?;
    let mut bound: Vec<(String, String)> = Vec::new();
    let mut commands = Vec::with_capacity(step.run.len());
    for (i, command) in step.run.iter().enumerate() {
        let template = parse_template(command).map_err(|e| format!("run[{i}]: {e}"))?;
        let b = bind_for_shell_from(&template, &ctx, bound.len())
            .map_err(|e| format!("run[{i}]: {e}"))?;
        commands.push(b.command);
        bound.extend(b.env);
    }
    step.run = commands;
    let mut env = BTreeMap::new();
    for (k, v) in &step.env {
        env.insert(k.clone(), r(&format!("env.{k}"), v)?);
    }
    env.extend(bound);
    step.env = env;
    for (name, field) in [
        ("working-directory", &mut step.working_directory),
        ("container", &mut step.container),
    ] {
        if let Some(v) = field.as_deref() {
            *field = Some(r(name, v)?);
        }
    }
    for (i, c) in step.cache.iter_mut().enumerate() {
        c.name = r(&format!("cache[{i}].name"), &c.name)?;
        c.key = r(&format!("cache[{i}].key"), &c.key)?;
        for (j, p) in c.paths.iter_mut().enumerate() {
            *p = r(&format!("cache[{i}].paths[{j}]"), p)?;
        }
    }
    Ok(())
}
