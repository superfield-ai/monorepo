// --- Feature context interpolation ---
//
// This is the bridge between the two halves: the forge decides *what* to work
// on, and these placeholders carry that decision into the agent's prompt.

/// What a prompt can be filled in from: the feature, plus the forge's current
/// verdict on it.
///
/// The verdict is what turns a retry into a repair. Without it the loop
/// re-prompts a stalled feature with byte-identical text, and the agent never
/// learns that its last attempt failed or why.
pub struct PromptContext<'a> {
    pub feature: &'a Feature,
    /// Why the feature cannot merge right now; empty means it can.
    pub blockers: Vec<&'static str>,
    /// The paths the last trunk merge conflicted on, kept until a later merge
    /// or sync clears them. Empty when there is no such conflict.
    pub trunk_conflict: Vec<String>,
}

impl<'a> PromptContext<'a> {
    fn new(db: &Database, db_path: &Path, feature: &'a Feature) -> Self {
        let trunk_conflict = match TrunkConflicts::at(db_path).get(&feature.id) {
            Ok(paths) => paths,
            Err(e) => {
                eprintln!("could not read the trunk merge record for {}: {}", feature.id, e);
                Vec::new()
            }
        };
        Self {
            blockers: db.check_merge_ready(&feature.id),
            trunk_conflict,
            feature,
        }
    }
}

/// Substitute `{{feature.*}}` placeholders in a prompt.
///
/// Returns an error naming any placeholder it cannot resolve. Leaving a literal
/// `{{feature.problem}}` in a prompt sent to an agent would silently produce
/// nonsense work, so an unknown or unbound placeholder must fail loudly.
fn interpolate_feature(prompt: &str, ctx: Option<&PromptContext>) -> Result<String, String> {
    if !prompt.contains("{{") {
        return Ok(prompt.to_string());
    }
    let Some(ctx) = ctx else {
        return Err("prompt uses {{feature.*}} but no feature is bound — \
                    pass --feature <id> or --select"
            .to_string());
    };

    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // Unclosed brace: emit the rest verbatim.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let key = after[..end].trim();
        if forge_core::bindings::is_step_key(key) {
            // `{{steps.<id>.output}}` is bound last, by `bind_step_outputs`.
            out.push_str(&rest[start..start + 2 + end + 2]);
        } else {
            out.push_str(&resolve_feature_key(key, ctx)?);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_feature_key(key: &str, ctx: &PromptContext) -> Result<String, String> {
    let f = ctx.feature;
    let value = match key {
        "feature.id" => f.id.clone(),
        "feature.problem" => f.problem.clone(),
        "feature.branch" => f.branch_name.clone(),
        "feature.status" => f.status.to_string(),
        "feature.kind" => f.kind.to_string(),
        "feature.risk" => f.risk.to_string(),
        "feature.handoff" => f.agent_handoff.clone(),
        "feature.criteria" => bullet_list(&f.acceptance_criteria),
        "feature.test_plan" => bullet_list(&f.test_plan),
        "feature.touchpoints" => bullet_list(&f.expected_touchpoints),
        "feature.test_surfaces" => bullet_list(&f.test_surfaces),
        "feature.dependencies" => bullet_list(&f.dependencies),

        // The forge's verdict. These are what let a retry differ from the first
        // attempt: what is still wrong, and what the tests actually said.
        "feature.blockers" => {
            let mut lines: Vec<String> = ctx.blockers.iter().map(|b| format!("- {}", b)).collect();
            if !ctx.trunk_conflict.is_empty() {
                lines.push(format!(
                    "- trunk-merge-conflict: {}; merge trunk into the branch and resolve these paths",
                    ctx.trunk_conflict.join(", ")
                ));
            }
            if lines.is_empty() {
                "(none — this feature is ready to merge)".to_string()
            } else {
                lines.join("\n")
            }
        }
        "feature.ci_status" => if f.ci_checks_green {
            "passing"
        } else {
            "failing"
        }
        .to_string(),
        "feature.ci_output" => f
            .ci_output
            .clone()
            .unwrap_or_else(|| "(CI has not run yet)".to_string()),

        other => {
            return Err(format!(
                "unknown placeholder {{{{{}}}}}. Known: feature.id, .problem, .branch, .status, \
             .kind, .risk, .handoff, .criteria, .test_plan, .touchpoints, .test_surfaces, \
             .dependencies, .blockers, .ci_status, .ci_output",
                other
            ))
        }
    };
    Ok(value)
}

fn bullet_list(items: &[String]) -> String {
    if items.is_empty() {
        return "(none)".to_string();
    }
    items
        .iter()
        .map(|i| format!("- {}", i))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Bind `{{steps.<id>.output}}` into a prompt, as the last step of building it.
///
/// Last because the outputs are an agent's reply or a command's stdout: text
/// that may hold `{{` or `@skill:`, which the resolvers before this would
/// otherwise read as placeholders or as nested flows to run.
fn bind_step_outputs(db: &Database, exec_id: &str, prompt: &str) -> Result<String, String> {
    match db.flow_executions.get(exec_id) {
        Some(exec) => forge_core::bindings::bind(prompt, &exec.state.variables),
        None => Ok(prompt.to_string()),
    }
}

/// The name a flow ended with when a step's `max_visits:` refused another
/// visit. A flow that ended by routing has none.
fn visit_limit_outcome(db: &Database, exec_id: &str) -> Option<String> {
    db.flow_executions.get(exec_id)?.state.outcome.clone()
}
