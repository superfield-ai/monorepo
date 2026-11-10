use crate::types::{Flow, FlowBranch, FlowExpect, FlowMode, FlowStep, FlowTrigger, WorktreeAccess};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowYaml {
    /// Version envelope. Absent means the legacy grammar.
    #[serde(default)]
    pub format_version: Option<u32>,
    /// Execution mode, `routed` or `scheduled`. Required with `format_version`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Inert namespace: read, never interpreted, never executed.
    #[serde(default)]
    pub extensions: Option<serde_json::Value>,
    pub name: String,
    #[serde(default)]
    pub steps: Vec<StepYaml>,
    #[serde(default)]
    pub vendor: Option<String>,
    /// `worktree: read-only` — the flow's agent steps run with the feature
    /// worktree mounted read-only. Absent or `read-write` is every other flow.
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(rename = "on", default)]
    pub triggers: Option<TriggersYaml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepYaml {
    pub id: String,
    /// `prompt:` — present on an inference step and absent on a `run:` one.
    /// Optional here rather than required so that which key is present can be
    /// *read* and reported on; [`step_action`] is what turns that into a kind
    /// or a refusal.
    #[serde(default)]
    pub prompt: Option<String>,
    /// `run:` — one shell command or a list of them.
    #[serde(default)]
    pub run: Option<RunYaml>,
    /// `uses:` is deliberately a small, explicit compatibility surface.  It
    /// is not a marketplace runner: [`action_shim`] either explains the
    /// native operation or refuses the action while the author is still
    /// looking at the workflow.
    #[serde(default)]
    pub uses: Option<String>,
    /// Action inputs are accepted so a supported action can be imported from
    /// an ordinary Actions file.  Shims do not consume them: setup is an image
    /// assertion, checkout/cache are no-ops, and the audit command has no
    /// GitHub token dependency.
    #[serde(default)]
    pub with: Option<serde::de::IgnoredAny>,
    #[serde(rename = "expect", default)]
    expect: Option<String>,
    #[serde(default)]
    branches: Vec<BranchYaml>,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    output: Option<String>,
    /// `if:` — the step runs only when this holds against the previous step's
    /// outcome. Absent means unconditional, which is every step written before
    /// this existed.
    #[serde(rename = "if", default)]
    if_condition: Option<String>,
    /// `needs:` — this step's dependencies, in scheduled mode. Absent (empty)
    /// means routed: this step's turn is decided by whichever step's
    /// `branches:`/`default:` names it, exactly as before this field existed.
    #[serde(default)]
    needs: StringOrMany,
    /// `runs-on:` — labels this step requires of its executing node.
    #[serde(default, rename = "runs-on")]
    runs_on: StringOrMany,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default, rename = "working-directory")]
    working_directory: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default, rename = "timeout-minutes")]
    timeout_minutes: Option<u64>,
    #[serde(default)]
    container: Option<String>,
    /// `capabilities:` — container capabilities this step requests beyond
    /// the default confined sandbox; see
    /// `forge_flow_model::capability_names`'s module doc for what a request
    /// does and does not grant by itself.
    #[serde(default)]
    capabilities: StringOrMany,
    /// `secrets:` — named secrets this step requests be delivered into its
    /// container; see `crate::types::FlowStep::secrets`'s doc for the
    /// mechanism and why it is refused on a prompt step, no exception.
    #[serde(default)]
    secrets: StringOrMany,
    /// `cache:` — named build/dependency caches this step wants
    /// restored/saved; see `forge_flow_model::cache`'s module doc for the
    /// mechanism.
    #[serde(default)]
    cache: Vec<CacheMountYaml>,
    #[serde(default)]
    strategy: Option<StrategyYaml>,
    /// `wait:` — the external event this step blocks on. `ci` is the only one:
    /// the CI result for the feature's current sha. Needs `timeout-minutes:`.
    #[serde(default)]
    wait: Option<String>,
    /// `max_visits:` — see [`crate::types::FlowStep::max_visits`].
    #[serde(default)]
    max_visits: Option<u32>,
    /// `max_visits_outcome:` — the name recorded when `max_visits` ends the flow.
    #[serde(default)]
    max_visits_outcome: Option<String>,
}

/// One `cache:` entry, exactly [`crate::types::CacheMount`]'s shape on the
/// wire — a separate YAML-facing type only because `#[serde(deny_unknown_fields)]`
/// belongs at the parse surface (catching a typo'd key) and not on the type
/// every other crate constructs and passes around.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheMountYaml {
    pub name: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub ephemeral: bool,
}

impl From<CacheMountYaml> for crate::types::CacheMount {
    fn from(raw: CacheMountYaml) -> Self {
        crate::types::CacheMount {
            name: raw.name,
            key: raw.key,
            paths: raw.paths,
            ephemeral: raw.ephemeral,
            read_only: false,
        }
    }
}

/// Actions accepts one dependency/label or a YAML sequence of them.
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
pub enum StringOrMany {
    #[default]
    Empty,
    One(String),
    Many(Vec<String>),
}

impl StringOrMany {
    fn values(&self) -> Vec<String> {
        match self {
            Self::Empty => Vec::new(),
            Self::One(value) => vec![value.clone()],
            Self::Many(values) => values.clone(),
        }
    }
    pub(crate) fn into_values(self) -> Vec<String> {
        match self {
            Self::Empty => Vec::new(),
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Many(values) => values.is_empty(),
        }
    }
}

/// The supported `on:` spellings. Named events may use YAML's null spelling
/// (`push:`), but event configuration is rejected rather than silently
/// dropping GitHub-only branch/path filters.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TriggersYaml {
    One(String),
    Many(Vec<String>),
    Named(BTreeMap<String, Option<serde::de::IgnoredAny>>),
}

impl TriggersYaml {
    fn names(self) -> Result<Vec<String>, String> {
        match self {
            Self::One(one) => Ok(vec![one]),
            Self::Many(many) => Ok(many),
            Self::Named(named) => named
                .into_iter()
                .map(|(event, config)| match config {
                    None => Ok(event),
                    Some(_) => Err(format!(
                        "unsupported on: configuration for '{event}' (event filters are not supported)"
                    )),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyYaml {
    matrix: BTreeMap<String, Vec<String>>,
}

/// `run:` accepts a string or a list of strings, and the list is what lets an
/// Actions job whose every step is a `run:` collapse into one flow step
/// without loss — sequential and fail-fast, in one place.
///
/// "One place" and not "one container": the executor
/// (`forge_ci::exec::run_commands`) spawns the list on the host today, in one
/// directory, in order. The container is what `ci-runs-unconfined` adds around
/// that one spawn; nothing in this file arranges it.
///
/// A *string*, in the YAML sense: a command that YAML would read as some other
/// scalar has to be quoted, so the one-word command `true` is written
/// `run: "true"`. Neither variant here accepts a bool, and the refusal that
/// follows names the line and column of the offending value.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum RunYaml {
    One(String),
    Many(Vec<String>),
}

impl RunYaml {
    fn commands(self) -> Vec<String> {
        match self {
            RunYaml::One(one) => vec![one],
            RunYaml::Many(many) => many,
        }
    }
}

/// What a step does, decided by which of `prompt:` and `run:` it carries.
///
/// The only place both-keys and neither-key are refused, and the only place the
/// two YAML keys are looked at together; from here on the kind is read off the
/// commands by `FlowStep::kind`. It is a refusal and not a warning because a
/// step whose kind cannot be decided has no executor: guessing one would hand a
/// shell command to a model, or a prompt to `sh -c`. The DSL document
/// (`docs/technical/statemachine-dsl-unification.md`) specifies the same
/// refusal.
fn step_action(
    step_id: &str,
    prompt: Option<String>,
    run: Option<RunYaml>,
    uses: Option<String>,
) -> Result<(String, Vec<String>), String> {
    match (prompt, run, uses) {
        (Some(_), Some(_), _) => Err(format!(
            "Step '{}' has both prompt: and run: — a step is one kind, and which key it carries is what says which",
            step_id
        )),
        (Some(_), None, Some(_)) | (None, Some(_), Some(_)) => Err(format!(
            "Step '{}' has uses: together with prompt: or run: — an action shim is itself the step's native operation",
            step_id
        )),
        (None, None, None) => Err(format!(
            "Step '{}' has neither prompt: nor run: — one of them is what gives the step a kind",
            step_id
        )),
        (Some(prompt), None, None) => Ok((prompt, Vec::new())),
        (None, Some(run), None) => {
            let commands = run.commands();
            if commands.is_empty() {
                return Err(format!("Step '{}' has an empty run: list", step_id));
            }
            if let Some(blank) = commands.iter().position(|c| c.trim().is_empty()) {
                return Err(format!(
                    "Step '{}' run: command {} is empty",
                    step_id,
                    blank + 1
                ));
            }
            Ok((String::new(), commands))
        }
        (None, None, Some(action)) => Ok((String::new(), action_shim(&action)?)),
    }
}

/// Map the deliberately tiny Actions compatibility boundary to native `run:`
/// commands.  Each entry is intentionally a one-line policy decision: this
/// is documentation as well as parsing code, and anything absent is a hard
/// error rather than an invisible no-op.
pub fn action_shim(uses: &str) -> Result<Vec<String>, String> {
    let action = uses.split('@').next().unwrap_or(uses);
    let command = match action {
        // The executor starts in the requested commit's mounted worktree.
        "actions/checkout" => ": # checkout is already the mounted worktree",
        // The CI image, not an Action, supplies Rust and its components.
        "dtolnay/rust-toolchain" | "actions-rs/toolchain" => "rustc --version # image supplies the Rust toolchain",
        // Cache persistence belongs to the executor/image, not the workflow.
        "actions/cache" | "Swatinem/rust-cache" => ": # cache is managed outside the workflow",
        // This action's useful operation is exactly the ordinary audit command.
        "rustsec/audit-check" => "cargo audit # native equivalent of rustsec/audit-check",
        // Setup actions only assert that the selected image already has the tool.
        "actions/setup-node" => "node --version # image supplies Node",
        "actions/setup-python" => "python --version # image supplies Python",
        "actions/setup-go" => "go version # image supplies Go",
        "actions/setup-java" => "java -version # image supplies Java",
        "actions/setup-dotnet" => "dotnet --info # image supplies .NET",
        _ if action.starts_with("actions/setup-") => {
            let tool = action.trim_start_matches("actions/setup-");
            return Ok(vec![format!("{tool} --version # image supplies {tool}")]);
        }
        _ => return Err(format!(
            "unlisted uses: '{uses}' — forgectl does not run marketplace actions; use an ordinary run: step (for example, run act inside an image that provides it)"
        )),
    };
    Ok(vec![command.to_string()])
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchYaml {
    pub condition: String,
    pub goto: String,
}

/// What `expect:` means when the step does not say.
///
/// A prompt step keeps the `text` it has always defaulted to. A run step
/// defaults to `json`, because its reply is the outcome object the executor
/// produced — `{success, exit_code, …}` — and reading that as opaque text
/// would make it unroutable by anything but `default:`.
fn default_expect(kind: crate::types::StepKind) -> &'static str {
    match kind {
        crate::types::StepKind::Prompt => "text",
        crate::types::StepKind::Run | crate::types::StepKind::Wait => "json",
    }
}

/// The events a `wait:` step can block on.
const WAIT_EVENTS: &[&str] = &["ci"];

/// What `wait:` and `max_visits:` on a step must satisfy, checked once at the
/// file surface so a flow that could never behave is refused while its author
/// is still looking at it.
fn check_wait_and_visits(s: &StepYaml) -> Result<(), String> {
    if let Some(event) = &s.wait {
        if !WAIT_EVENTS.contains(&event.as_str()) {
            return Err(format!(
                "Step '{}' wait: '{}' is not an event a step can wait on (known: {})",
                s.id,
                event,
                WAIT_EVENTS.join(", ")
            ));
        }
        if s.prompt.is_some() || s.run.is_some() || s.uses.is_some() {
            return Err(format!(
                "Step '{}' has wait: together with prompt:, run: or uses: — a step is one kind",
                s.id
            ));
        }
        if !s.timeout_minutes.is_some_and(|t| t > 0) {
            return Err(format!(
                "Step '{}' wait: needs timeout-minutes: greater than zero — a wait with no deadline can block a run forever",
                s.id
            ));
        }
    }
    if s.max_visits == Some(0) {
        return Err(format!(
            "Step '{}' max_visits: 0 would forbid the step's first visit — use 1 or more",
            s.id
        ));
    }
    if let Some(name) = &s.max_visits_outcome {
        if s.max_visits.is_none() {
            return Err(format!(
                "Step '{}' has max_visits_outcome: without max_visits: — the name is recorded only when a visit limit ends the flow",
                s.id
            ));
        }
        if name.is_empty() || name.chars().any(|c| c.is_whitespace()) {
            return Err(format!(
                "Step '{}' max_visits_outcome: '{}' must be a non-empty name with no whitespace",
                s.id, name
            ));
        }
    }
    Ok(())
}

impl TryFrom<FlowYaml> for Flow {
    type Error = String;

    fn try_from(yaml: FlowYaml) -> Result<Self, Self::Error> {
        let steps: Result<Vec<FlowStep>, _> = yaml
            .steps
            .into_iter()
            .map(|s| {
                check_wait_and_visits(&s)?;
                let (prompt, run) = if s.wait.is_some() {
                    (String::new(), Vec::new())
                } else {
                    step_action(&s.id, s.prompt, s.run, s.uses)?
                };
                let kind = if s.wait.is_some() {
                    crate::types::StepKind::Wait
                } else if run.is_empty() {
                    crate::types::StepKind::Prompt
                } else {
                    crate::types::StepKind::Run
                };
                let expect = match s.expect {
                    Some(ref written) => FlowExpect::from_str(written)?,
                    None => FlowExpect::from_str(default_expect(kind))?,
                };
                let capabilities = s.capabilities.into_values();
                if !capabilities.is_empty() && kind != crate::types::StepKind::Run {
                    return Err(format!(
                        "Step '{}' declares capabilities: on a prompt step — capabilities \
                         are for the container a run: step is confined in, and a prompt step \
                         has no container of its own here",
                        s.id
                    ));
                }
                for name in &capabilities {
                    if !forge_flow_model::capability_names::is_known_capability(name) {
                        return Err(format!(
                            "Step '{}' declares capability '{}', which forgectl does not know \
                             (known: {}).",
                            s.id,
                            name,
                            forge_flow_model::capability_names::known_capability_names()
                        ));
                    }
                }
                let secrets = s.secrets.into_values();
                if !secrets.is_empty() && kind != crate::types::StepKind::Run {
                    return Err(format!(
                        "Step '{}' declares secrets: on a prompt step — secrets are delivered \
                         into the container a run: step is confined in, and a prompt step has no \
                         container of its own here. This has no exception, unlike capabilities: \
                         (see docs/technical/flowd.md's \"Secrets\" section on why a prompt step \
                         never gets one).",
                        s.id
                    ));
                }
                // Secret *names* are not a closed vocabulary the way
                // capability names are (`crate::types::FlowStep::secrets`'s
                // doc comment) — flowd's own `secret_grants` match is the
                // only place an unknown name is ever refused, so there is no
                // equivalent `is_known_capability`-style check here.
                let cache: Vec<crate::types::CacheMount> =
                    s.cache.into_iter().map(Into::into).collect();
                if !cache.is_empty() && kind != crate::types::StepKind::Run {
                    return Err(format!(
                        "Step '{}' declares cache: on a prompt step — a cache mount is for the \
                         container a run: step is confined in, and a prompt step has no \
                         container of its own here",
                        s.id
                    ));
                }
                forge_flow_model::cache::validate_mounts(&cache)
                    .map_err(|why| format!("Step '{}': {}", s.id, why))?;
                Ok::<FlowStep, String>(FlowStep {
                    id: s.id,
                    prompt,
                    expect,
                    branches: s
                        .branches
                        .into_iter()
                        .map(|b| FlowBranch {
                            condition: b.condition,
                            goto: b.goto,
                        })
                        .collect(),
                    default: s.default,
                    output: s.output,
                    if_condition: s.if_condition,
                    run,
                    needs: s.needs.into_values(),
                    runs_on: s.runs_on.into_values(),
                    env: s.env,
                    working_directory: s.working_directory,
                    shell: s.shell,
                    timeout_minutes: s.timeout_minutes,
                    container: s.container,
                    capabilities,
                    secrets,
                    cache,
                    max_visits: s.max_visits,
                    max_visits_outcome: s.max_visits_outcome,
                    wait: s.wait,
                })
            })
            .collect();

        let (format_version, mode) = parse_envelope(yaml.format_version, yaml.mode)?;
        Ok(Flow {
            format_version,
            mode,
            name: yaml.name,
            steps: steps?,
            vendor: yaml.vendor,
            worktree: match yaml.worktree.as_deref() {
                Some(access) => access.parse::<WorktreeAccess>()?,
                None => WorktreeAccess::default(),
            },
            triggers: parse_triggers(yaml.triggers)?,
        })
    }
}

/// The steps of one job in a job workflow (`crate::jobs`), built by the exact
/// conversion a flow's steps get so a job step means what a flow step means.
/// A job owns ordering, so a step may not carry `needs:`, routing, `runs-on:`
/// or a matrix of its own.
pub(crate) fn job_steps(job: &str, steps: Vec<StepYaml>) -> Result<Vec<FlowStep>, String> {
    for s in &steps {
        if !s.needs.is_empty()
            || !s.branches.is_empty()
            || s.default.is_some()
            || !s.runs_on.is_empty()
            || s.strategy.is_some()
        {
            return Err(format!(
                "job '{job}' step '{}': needs:, branches:, default:, runs-on: and strategy: belong on the job, not a step",
                s.id
            ));
        }
    }
    let flow = Flow::try_from(FlowYaml {
        format_version: None,
        mode: None,
        extensions: None,
        name: job.to_string(),
        steps,
        vendor: None,
        worktree: None,
        triggers: None,
    })?;
    Ok(flow.steps)
}

/// Parse a flow whose source is `path`.  Errors from this public boundary
/// always identify the source file; serde-saphyr supplies the line/column for
/// malformed YAML and unknown keys, while semantic errors get the step's
/// source line from the lightweight locator below.
pub fn parse_flow_yaml_named(yaml_text: &str, path: &str) -> Result<Flow, String> {
    check_format_version(yaml_text, path)?;
    let parsed: FlowYaml =
        serde_saphyr::from_str(yaml_text).map_err(|e| format!("{path}: YAML parse error: {e}"))?;

    if parsed.steps.is_empty() {
        return Err(format!("{path}:1: Flow must have at least one step"));
    }

    let mut seen = std::collections::HashSet::new();
    for step in &parsed.steps {
        if !seen.insert(step.id.clone()) {
            return Err(at_step(
                yaml_text,
                path,
                &step.id,
                format!("Duplicate step ID: {}", step.id),
            ));
        }
    }

    let step_ids: std::collections::HashSet<&str> = seen.iter().map(|s| s.as_str()).collect();
    for step in &parsed.steps {
        for branch in &step.branches {
            if !step_ids.contains(branch.goto.as_str()) {
                return Err(at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!(
                        "Step '{}' branch goto references unknown step: {}",
                        step.id, branch.goto
                    ),
                ));
            }
        }
        if let Some(ref default) = step.default {
            if !step_ids.contains(default.as_str()) {
                return Err(at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!(
                        "Step '{}' default references unknown step: {}",
                        step.id, default
                    ),
                ));
            }
        }
        for need in step.needs.values() {
            if !step_ids.contains(need.as_str()) {
                return Err(at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!(
                        "Step '{}' needs: references unknown step: {}",
                        step.id, need
                    ),
                ));
            }
        }
    }

    // v1 lint (`docs/technical/statemachine-dsl-unification.md` §3): a flow
    // mixing `needs:` with `branches:`/`default:` gets no defined semantics,
    // because a scheduled step's turn is decided by dependency completion
    // and a routed step's is decided by the previous step's outcome — two
    // different answers to "when does this run", and nothing here picks
    // between them. Named explicitly, both constructs, both step ids: the
    // handoff calls the plausible mixed case "expressible as a nested flow
    // step, which may be the right answer permanently", not a bug to work
    // around by guessing.
    if let Some(scheduled) = parsed.steps.iter().find(|s| !s.needs.values().is_empty()) {
        if let Some(routed) = parsed
            .steps
            .iter()
            .find(|s| !s.branches.is_empty() || s.default.is_some())
        {
            return Err(at_step(
                yaml_text,
                path,
                &scheduled.id,
                format!(
                    "Flow '{}' mixes needs: (step '{}') with branches:/default: (step '{}') — v1 \
                 lints this rather than defining mixed semantics; a scheduled flow may still \
                 use if: to skip steps",
                    parsed.name, scheduled.id, routed.id
                ),
            ));
        }
    }

    // `{{steps.<id>.output}}` (`workctl-step-output-binding-max-visits-ci-event-wait`):
    // a reference to a step the flow does not have, or one spelled any other
    // way, is refused here. At run time it would reach an agent as literal
    // text or stop a run half way through. `max_visits:` counts re-entries of
    // a routed step, and a scheduled step runs once, so there it is a mistake.
    for step in &parsed.steps {
        if step.max_visits.is_some() && !parsed.steps.iter().all(|s| s.needs.is_empty()) {
            return Err(at_step(
                yaml_text,
                path,
                &step.id,
                format!(
                    "Step '{}' max_visits: in a scheduled flow — a scheduled step runs once; \
                     max_visits: bounds a routed loop",
                    step.id
                ),
            ));
        }
        let prompt = step.prompt.as_deref().unwrap_or_default();
        let refs = forge_flow_model::bindings::references(prompt).map_err(|e| {
            at_step(
                yaml_text,
                path,
                &step.id,
                format!("Step '{}' prompt: {e}", step.id),
            )
        })?;
        if let Some(unknown) = refs.iter().find(|id| !step_ids.contains(id.as_str())) {
            return Err(at_step(
                yaml_text,
                path,
                &step.id,
                format!(
                    "Step '{}' prompt reads {{{{steps.{unknown}.output}}}}, and the flow has no step '{unknown}'",
                    step.id
                ),
            ));
        }
        let in_commands = match &step.run {
            Some(RunYaml::One(c)) => c.contains("{{steps."),
            Some(RunYaml::Many(cs)) => cs.iter().any(|c| c.contains("{{steps.")),
            None => false,
        };
        if in_commands {
            return Err(at_step(
                yaml_text,
                path,
                &step.id,
                format!(
                    "Step '{}' run: reads {{{{steps.<id>.output}}}} — only a prompt step can; a \
                     command reads the earlier step's files or its own environment",
                    step.id
                ),
            ));
        }
    }

    // Cycle check for a scheduled flow's `needs:` graph, reusing
    // `forge_flow_model::transitions::has_cycle_via` rather than a second graph walk — the
    // named prior mistake (`docs/technical/statemachine-dsl-unification.md`
    // §8) was exactly two copies of one graph algorithm drifting apart.
    for step in &parsed.steps {
        for need in step.needs.values() {
            if forge_flow_model::transitions::has_cycle_via(&step.id, &need, |id| {
                parsed
                    .steps
                    .iter()
                    .find(|s| &s.id == id)
                    .map(|s| s.needs.values())
                    .unwrap_or_default()
            }) {
                return Err(at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!(
                    "Step '{}' needs: {} creates a cycle in the scheduled flow's dependency graph",
                    step.id, need
                ),
                ));
            }
        }
    }

    // Checked here, at the file surface, because the evaluator cannot say no:
    // routing answers in one bit, so an unreadable condition there can only
    // mean "did not match" and the step quietly takes its `default:` forever.
    // The case that forced this is `! .field`, which `architecture.md` once
    // advertised and which the old evaluator answered `true` to unconditionally
    // — a branch that fires on every response reads as a working flow.
    //
    // Both `workctl flow register` and the agent-driven `--apply-to` rewrite
    // land here, which is the point: a model rewriting a flow is exactly the
    // author most likely to reach for the spelling the docs used to show.
    for step in &parsed.steps {
        for branch in &step.branches {
            crate::check_condition(&branch.condition).map_err(|e| {
                at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!("Step '{}' branch condition: {}", step.id, e),
                )
            })?;
        }
        // An `if:` gets the identical treatment, and for a sharper version of
        // the same reason: an unreadable branch condition falls through to
        // `default:`, but an unreadable `if:` evaluates false and *skips the
        // step altogether*. A typo would silently remove a step from the flow.
        if let Some(cond) = &step.if_condition {
            crate::check_condition(cond).map_err(|e| {
                at_step(
                    yaml_text,
                    path,
                    &step.id,
                    format!("Step '{}' if: condition: {}", step.id, e),
                )
            })?;
        }
    }

    let flow: Flow = parsed
        .try_into()
        .map_err(|e: String| format!("{path}:1: {e}"))?;
    expand_matrices(flow, yaml_text, path)
}

/// Compatibility entry point for callers holding a string rather than a file.
pub fn parse_flow_yaml(yaml_text: &str) -> Result<Flow, String> {
    parse_flow_yaml_named(yaml_text, "<flow>")
}

/// Versions of the workflow grammar this build parses.  A file with no
/// `format_version` is the legacy grammar and is always accepted.
pub const SUPPORTED_FORMAT_VERSIONS: &[u32] = &[1];

#[derive(Deserialize)]
struct VersionProbe {
    #[serde(default)]
    format_version: Option<u32>,
}

/// Look at `format_version` alone, before the strict parse, so a file from a
/// newer grammar is refused as "unsupported version" rather than as a
/// confusing unknown-field error.  Callers fold over many files and skip the
/// one that errors.
fn check_format_version(yaml_text: &str, path: &str) -> Result<(), String> {
    let probe: Option<VersionProbe> = serde_saphyr::from_str(yaml_text).ok();
    match probe.and_then(|p| p.format_version) {
        Some(v) if !SUPPORTED_FORMAT_VERSIONS.contains(&v) => Err(format!(
            "{path}: unsupported format_version {v} (supported: {SUPPORTED_FORMAT_VERSIONS:?}; omit it for the legacy grammar)"
        )),
        _ => Ok(()),
    }
}

fn parse_envelope(
    version: Option<u32>,
    mode: Option<String>,
) -> Result<(Option<u32>, Option<FlowMode>), String> {
    match (version, mode) {
        (None, None) => Ok((None, None)),
        (None, Some(_)) => Err(
            "mode: requires format_version: (a file without a version is the legacy grammar)"
                .into(),
        ),
        (Some(_), None) => {
            Err("mode: is required when format_version: is set (routed or scheduled)".into())
        }
        (Some(v), Some(m)) => Ok((Some(v), Some(m.parse()?))),
    }
}

fn parse_triggers(raw: Option<TriggersYaml>) -> Result<Vec<FlowTrigger>, String> {
    raw.map(TriggersYaml::names)
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(|event| match event.as_str() {
        "push" => Ok(FlowTrigger::Push),
        "pull_request" => Ok(FlowTrigger::PullRequest),
        "workflow_dispatch" => Ok(FlowTrigger::WorkflowDispatch),
        _ => Err(format!("unsupported on: event '{event}' (supported: push, pull_request, workflow_dispatch)")),
    })
        .collect()
}

fn at_step(yaml: &str, path: &str, id: &str, message: String) -> String {
    let needle = format!("id: {id}");
    let line = yaml
        .lines()
        .position(|line| line.trim() == needle)
        .map(|n| n + 1)
        .unwrap_or(1);
    format!("{path}:{line}: {message}")
}

/// Matrix values are expanded now, before the scheduler or ledger see a flow.
/// The generated ids are stable and substitutions work in every supported
/// string field, including `run`, `env`, and `working-directory`.
fn expand_matrices(flow: Flow, yaml: &str, path: &str) -> Result<Flow, String> {
    // Re-read just strategy from the already-valid YAML so it remains a parse
    // surface concern and is never a scheduling-time surprise.
    let parsed: FlowYaml =
        serde_saphyr::from_str(yaml).map_err(|e| format!("{path}: YAML parse error: {e}"))?;
    let Flow {
        format_version,
        mode,
        name,
        steps: original_steps,
        vendor,
        worktree,
        triggers,
    } = flow;
    let mut steps = Vec::new();
    let mut expanded_ids = BTreeMap::<String, Vec<String>>::new();
    let versioned = format_version.is_some();
    for (step, source) in original_steps.into_iter().zip(parsed.steps) {
        let mut step = step;
        if step.kind() != crate::types::StepKind::Run
            && (!source.env.is_empty()
                || source.working_directory.is_some()
                || source.shell.is_some()
                || (source.timeout_minutes.is_some() && step.kind() != crate::types::StepKind::Wait)
                || source.container.is_some()
                || !source.capabilities.is_empty()
                || !source.secrets.is_empty()
                || !source.cache.is_empty()
                || source.strategy.is_some())
        {
            return Err(at_step(
                yaml,
                path,
                &step.id,
                "Actions run options are supported only on run: steps".to_string(),
            ));
        }
        // A versioned flow takes the typed grammar (`crate::versioned`); an
        // unversioned one never enters it and keeps the legacy replace below.
        let axes = source.strategy.as_ref().map(|s| {
            s.matrix
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        });
        if versioned {
            crate::versioned::check_step(&step, axes.as_ref(), yaml, path)?;
        }
        let Some(strategy) = source.strategy else {
            if versioned {
                crate::versioned::expand_step(&mut step, &BTreeMap::new())
                    .map_err(|m| crate::versioned::at_step(yaml, path, &step.id, m))?;
            }
            expanded_ids.insert(step.id.clone(), vec![step.id.clone()]);
            steps.push(step);
            continue;
        };
        if strategy.matrix.is_empty() {
            return Err(at_step(
                yaml,
                path,
                &step.id,
                "strategy.matrix must name at least one axis".to_string(),
            ));
        }
        let mut variants = vec![BTreeMap::new()];
        for (key, values) in strategy.matrix {
            if values.is_empty() {
                return Err(at_step(
                    yaml,
                    path,
                    &step.id,
                    format!("strategy.matrix.{key} must not be empty"),
                ));
            }
            let mut next = Vec::new();
            for old in variants {
                for value in &values {
                    let mut v = old.clone();
                    v.insert(key.clone(), value.clone());
                    next.push(v);
                }
            }
            variants = next;
        }
        for vars in variants {
            let suffix = vars
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            let mut expanded = step.clone();
            expanded.id = format!("{}[{}]", expanded.id, suffix);
            if versioned {
                crate::versioned::expand_step(&mut expanded, &vars)
                    .map_err(|m| crate::versioned::at_step(yaml, path, &step.id, m))?;
            } else {
                substitute_step(&mut expanded, &vars);
            }
            expanded_ids
                .entry(step.id.clone())
                .or_default()
                .push(expanded.id.clone());
            steps.push(expanded);
        }
    }
    let mut result = Flow {
        format_version,
        mode,
        name,
        steps,
        vendor,
        worktree,
        triggers,
    };
    // `needs: build` means every parse-time-expanded `build[...]` variant,
    // not a phantom unexpanded id. This is done before the flow is exposed to
    // the scheduler, so its graph is the visible graph.
    for step in &mut result.steps {
        step.needs = step
            .needs
            .iter()
            .flat_map(|need| {
                expanded_ids
                    .get(need)
                    .cloned()
                    .unwrap_or_else(|| vec![need.clone()])
            })
            .collect();
    }
    let mut ids = std::collections::HashSet::new();
    for step in &result.steps {
        if !ids.insert(step.id.clone()) {
            return Err(at_step(
                yaml,
                path,
                &step.id,
                format!("matrix expansion produces duplicate step ID: {}", step.id),
            ));
        }
    }
    Ok(result)
}

fn substitute_step(step: &mut FlowStep, vars: &BTreeMap<String, String>) {
    let replace = |value: &str| {
        vars.iter().fold(value.to_string(), |out, (key, val)| {
            out.replace(&format!("${{{{ matrix.{key} }}}}"), val)
        })
    };
    step.prompt = replace(&step.prompt);
    step.run = step.run.iter().map(|value| replace(value)).collect();
    step.env = step
        .env
        .iter()
        .map(|(key, value)| (key.clone(), replace(value)))
        .collect();
    step.working_directory = step.working_directory.as_deref().map(replace);
    step.shell = step.shell.as_deref().map(replace);
    step.container = step.container.as_deref().map(replace);
    step.cache = step
        .cache
        .iter()
        .map(|c| crate::types::CacheMount {
            name: replace(&c.name),
            key: replace(&c.key),
            paths: c.paths.iter().map(|p| replace(p)).collect(),
            ephemeral: false,
            read_only: false,
        })
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StepKind;

    #[test]
    fn parses_a_minimal_single_step_flow() {
        let flow = parse_flow_yaml("name: test\nsteps:\n  - id: a\n    prompt: hello\n").unwrap();
        assert_eq!(flow.name, "test");
        assert_eq!(flow.steps.len(), 1);
        assert_eq!(flow.steps[0].id, "a");
        assert_eq!(flow.steps[0].expect, FlowExpect::Text);
    }

    #[test]
    fn rejects_a_flow_with_no_steps() {
        let err = parse_flow_yaml("name: empty\nsteps: []\n").unwrap_err();
        assert!(err.contains("at least one step"), "{}", err);
    }

    #[test]
    fn rejects_duplicate_step_ids() {
        let yaml = "name: dup\nsteps:\n  - id: a\n    prompt: x\n  - id: a\n    prompt: y\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("Duplicate step ID: a"), "{}", err);
    }

    #[test]
    fn rejects_a_branch_goto_to_an_unknown_step() {
        let yaml = "name: badgoto\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.ok == true'\n        goto: nowhere\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("unknown step: nowhere"), "{}", err);
    }

    #[test]
    fn rejects_a_default_pointing_at_an_unknown_step() {
        let yaml = "name: baddefault\nsteps:\n  - id: a\n    prompt: x\n    default: nowhere\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("unknown step: nowhere"), "{}", err);
    }

    #[test]
    fn rejects_a_needs_reference_to_an_unknown_step() {
        let yaml =
            "name: badneeds\nsteps:\n  - id: a\n    run: 'true'\n    needs:\n      - nowhere\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(
            err.contains("needs: references unknown step: nowhere"),
            "{}",
            err
        );
    }

    /// Criterion 2: mixing `needs:` with `branches:`/`default:` is a lint
    /// error naming both constructs, not defined mixed semantics.
    #[test]
    fn rejects_a_flow_mixing_needs_with_branches() {
        let yaml = "name: mixed\nsteps:\n  - id: a\n    run: 'true'\n  - id: b\n    run: 'true'\n    needs:\n      - a\n  - id: c\n    prompt: x\n    default: a\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("needs:"), "{}", err);
        assert!(err.contains("branches:/default:"), "{}", err);
        assert!(err.contains("step 'b'"), "{}", err);
        assert!(err.contains("step 'c'"), "{}", err);
    }

    #[test]
    fn rejects_a_flow_mixing_needs_with_branches_the_other_way_round() {
        // Same lint, with the routed step declared first — the mix is
        // refused regardless of which construct the parser meets first.
        let yaml = "name: mixed\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.ok == true'\n        goto: b\n  - id: b\n    run: 'true'\n    needs:\n      - a\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("needs:"), "{}", err);
        assert!(err.contains("branches:/default:"), "{}", err);
    }

    /// A scheduled flow may still use `if:` to skip steps — the v1 lint is
    /// only about `needs:` mixed with `branches:`/`default:`.
    #[test]
    fn a_scheduled_flow_may_still_use_if_to_skip_a_step() {
        let yaml = "name: skip\nsteps:\n  - id: a\n    run: 'true'\n  - id: b\n    run: 'true'\n    needs:\n      - a\n    if: '.success == true'\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert!(flow.is_scheduled());
    }

    #[test]
    fn rejects_a_needs_cycle() {
        let yaml = "name: cyclic\nsteps:\n  - id: a\n    run: 'true'\n    needs:\n      - b\n  - id: b\n    run: 'true'\n    needs:\n      - a\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("creates a cycle"), "{}", err);
    }

    #[test]
    fn accepts_a_needs_diamond_with_no_cycle() {
        let yaml = "name: diamond\nsteps:\n  - id: a\n    run: 'true'\n  - id: b\n    run: 'true'\n    needs:\n      - a\n  - id: c\n    run: 'true'\n    needs:\n      - a\n  - id: d\n    run: 'true'\n    needs:\n      - b\n      - c\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert!(flow.is_scheduled());
    }

    #[test]
    fn accepts_a_branch_goto_that_matches_a_real_step() {
        let yaml = "name: ok\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.ok == true'\n        goto: b\n  - id: b\n    prompt: y\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].branches[0].goto, "b");
    }

    /// The refusal that has to happen here because the evaluator cannot make
    /// it: `! .ok` is not a condition, and answering it at routing time can
    /// only mean "did not match", which looks exactly like a branch that was
    /// simply not taken. Registration is the last moment somebody is looking
    /// at the file.
    #[test]
    fn rejects_a_branch_condition_the_evaluator_cannot_read() {
        let yaml = "name: bare\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '! .ok'\n        goto: b\n  - id: b\n    prompt: y\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("Step 'a' branch condition"), "{}", err);
        assert!(err.contains("`.ok`"), "{}", err);
    }

    #[test]
    fn accepts_the_compound_and_negated_conditions_the_grammar_documents() {
        let yaml = "name: ok\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.novel == true && .existing_feature == null'\n        goto: b\n      - condition: '!(.a == 1 || .b == 2)'\n        goto: b\n  - id: b\n    prompt: y\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].branches.len(), 2);
    }

    #[test]
    fn parses_json_expect() {
        let flow = parse_flow_yaml("name: t\nsteps:\n  - id: a\n    prompt: x\n    expect: json\n")
            .unwrap();
        assert_eq!(flow.steps[0].expect, FlowExpect::Json);
    }

    /// The actual compatibility check for the serde_yaml -> serde-saphyr
    /// migration: every real flow definition in this repo, not just the
    /// synthetic examples above, still parses. `CARGO_MANIFEST_DIR` is this
    /// crate's own directory (`crates/flow`); `flows/` lives two levels up,
    /// at the repo root.
    #[test]
    fn every_flow_file_in_the_repo_still_parses() {
        let flows_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flows");
        let mut checked = 0;
        for entry in std::fs::read_dir(&flows_dir).unwrap() {
            let path = entry.unwrap().path();
            let is_yaml = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yaml") | Some("yml")
            );
            if !is_yaml {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            parse_flow_yaml(&raw)
                .unwrap_or_else(|e| panic!("{} failed to parse: {}", path.display(), e));
            checked += 1;
        }
        assert!(
            checked > 0,
            "no flow files found under {}",
            flows_dir.display()
        );
    }

    // --- run steps ---

    /// `run:` as a single string: one command, and the kind follows from the
    /// key with nothing else written down.
    #[test]
    fn a_run_string_becomes_a_one_command_run_step() {
        let flow =
            parse_flow_yaml("name: ci\nsteps:\n  - id: test\n    run: cargo test\n").unwrap();
        assert_eq!(flow.steps[0].kind(), StepKind::Run);
        assert_eq!(flow.steps[0].run, vec!["cargo test".to_string()]);
        assert!(flow.steps[0].prompt.is_empty());
        // Its reply is the outcome object, so it is routable without the
        // author having to say `expect: json`.
        assert_eq!(flow.steps[0].expect, FlowExpect::Json);
    }

    /// The parser's half of a list step: the order the file was written in is
    /// the order the step keeps. Where they then run in that order, sequentially
    /// and fail-fast, is `forge_ci::exec::run_commands` — on the host today, and
    /// this test says nothing about that.
    #[test]
    fn a_run_list_keeps_its_commands_in_order() {
        let yaml = "name: ci\nsteps:\n  - id: gates\n    run:\n      - cargo fmt --check\n      - cargo clippy\n      - cargo test\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].kind(), StepKind::Run);
        assert_eq!(
            flow.steps[0].run,
            vec![
                "cargo fmt --check".to_string(),
                "cargo clippy".to_string(),
                "cargo test".to_string()
            ]
        );
    }

    /// The kind is inferred, and a prompt step is still a prompt step with no
    /// `run:` anywhere near it.
    #[test]
    fn a_prompt_step_is_still_inferred_as_a_prompt_step() {
        let flow = parse_flow_yaml("name: t\nsteps:\n  - id: a\n    prompt: hello\n").unwrap();
        assert_eq!(flow.steps[0].kind(), StepKind::Prompt);
        assert!(flow.steps[0].run.is_empty());
        assert_eq!(flow.steps[0].expect, FlowExpect::Text);
    }

    /// Both keys is a parse error, not a precedence rule. A step with both has
    /// no kind, and guessing one would hand a shell command to a model.
    #[test]
    fn a_step_carrying_both_prompt_and_run_is_refused() {
        let yaml = "name: t\nsteps:\n  - id: a\n    prompt: hello\n    run: cargo test\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("both prompt: and run:"), "{}", err);
        assert!(
            err.contains("Step 'a'"),
            "the refusal must name the step: {}",
            err
        );
    }

    /// A blank command inside a `run:` list is refused, and named by position.
    ///
    /// The sibling of the empty-list, both-keys and neither-key refusals above,
    /// and the same reason: `sh -c ""` exits 0, so a blank entry is a step that
    /// passes without running anything. Two phases — the same list with the
    /// blank filled in parses, so the refusal is the blank entry and not the
    /// shape of a two-command list.
    #[test]
    fn a_blank_command_in_a_run_list_is_refused_by_position() {
        let err = parse_flow_yaml(
            "name: t\nsteps:\n  - id: gates\n    run:\n      - cargo test\n      - \"   \"\n",
        )
        .unwrap_err();
        assert!(err.contains("command 2 is empty"), "{}", err);
        assert!(
            err.contains("Step 'gates'"),
            "the refusal must name the step: {}",
            err
        );

        // The one-string form goes through the same check.
        let err = parse_flow_yaml("name: t\nsteps:\n  - id: gates\n    run: \"\"\n").unwrap_err();
        assert!(err.contains("command 1 is empty"), "{}", err);

        let ok = parse_flow_yaml(
            "name: t\nsteps:\n  - id: gates\n    run:\n      - cargo test\n      - echo ok\n",
        )
        .unwrap();
        assert_eq!(ok.steps[0].run.len(), 2);
    }

    /// Neither key is refused for the same reason: nothing can execute it.
    #[test]
    fn a_step_carrying_neither_prompt_nor_run_is_refused() {
        let err = parse_flow_yaml("name: t\nsteps:\n  - id: a\n    expect: text\n").unwrap_err();
        assert!(err.contains("neither prompt: nor run:"), "{}", err);
    }

    #[test]
    fn an_empty_run_list_is_refused() {
        let err = parse_flow_yaml("name: t\nsteps:\n  - id: a\n    run: []\n").unwrap_err();
        assert!(err.contains("empty run: list"), "{}", err);
    }

    /// A run step routes like any other: `.success == false` is a condition
    /// over the outcome object, and the parser checks it the same way.
    #[test]
    fn a_run_step_may_branch_on_its_outcome() {
        let yaml = "name: ci\nsteps:\n  - id: test\n    run: cargo test\n    branches:\n      - condition: '.success == false'\n        goto: triage\n  - id: triage\n    prompt: what broke?\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].kind(), StepKind::Run);
        assert_eq!(flow.steps[0].branches[0].goto, "triage");
        assert_eq!(flow.steps[1].kind(), StepKind::Prompt);
    }

    /// `if:` reaches the step, and is validated the same way a branch
    /// condition is — an unreadable one would evaluate false and remove the
    /// step from the flow silently.
    #[test]
    fn an_if_condition_is_parsed_and_checked() {
        let flow = parse_flow_yaml(
            "name: t\nsteps:\n  - id: a\n    prompt: go\n  - id: cleanup\n    prompt: tidy\n    if: always()\n",
        )
        .unwrap();
        assert_eq!(flow.steps[0].if_condition, None);
        assert_eq!(flow.steps[1].if_condition.as_deref(), Some("always()"));

        let err =
            parse_flow_yaml("name: t\nsteps:\n  - id: a\n    prompt: go\n    if: \"! .ok\"\n")
                .unwrap_err();
        assert!(
            err.contains("if: condition"),
            "the refusal must name what it refused: {}",
            err
        );
    }

    #[test]
    fn actions_shaped_run_options_are_preserved() {
        let flow = parse_flow_yaml("name: ci\non: [push, pull_request, workflow_dispatch]\nsteps:\n  - id: test\n    run: echo ok\n    env:\n      RUST_LOG: debug\n    working-directory: crates/flow\n    shell: bash\n    timeout-minutes: 3\n    container: rust:latest\n    runs-on: [linux]\n").unwrap();
        assert_eq!(
            flow.triggers,
            vec![
                FlowTrigger::Push,
                FlowTrigger::PullRequest,
                FlowTrigger::WorkflowDispatch
            ]
        );
        let step = &flow.steps[0];
        assert_eq!(step.env.get("RUST_LOG"), Some(&"debug".to_string()));
        assert_eq!(step.working_directory.as_deref(), Some("crates/flow"));
        assert_eq!(step.shell.as_deref(), Some("bash"));
        assert_eq!(step.timeout_minutes, Some(3));
        assert_eq!(step.container.as_deref(), Some("rust:latest"));
    }

    #[test]
    fn unsupported_actions_syntax_is_loud_and_located() {
        let err = parse_flow_yaml_named(
            "name: ci\nsteps:\n  - id: test\n    run: true\n    uses: actions/checkout@v4\n",
            "ci.yml",
        )
        .unwrap_err();
        assert!(err.contains("ci.yml"), "{err}");
        assert!(err.contains("uses"), "{err}");
        assert!(err.contains("line") || err.contains(":5"), "{err}");
        let err = parse_flow_yaml_named(
            "name: ci\non: schedule\nsteps:\n  - id: test\n    run: echo ok\n",
            "ci.yml",
        )
        .unwrap_err();
        assert!(
            err.contains("ci.yml:1") && err.contains("unsupported on: event 'schedule'"),
            "{err}"
        );
    }

    #[test]
    fn well_known_actions_desugar_to_their_native_operations() {
        let cases = [
            (
                "actions/checkout@v4",
                ": # checkout is already the mounted worktree",
            ),
            (
                "dtolnay/rust-toolchain@stable",
                "rustc --version # image supplies the Rust toolchain",
            ),
            (
                "actions/cache@v4",
                ": # cache is managed outside the workflow",
            ),
            (
                "Swatinem/rust-cache@v2",
                ": # cache is managed outside the workflow",
            ),
            (
                "rustsec/audit-check@v2",
                "cargo audit # native equivalent of rustsec/audit-check",
            ),
            (
                "actions/setup-node@v4",
                "node --version # image supplies Node",
            ),
            (
                "actions/setup-python@v5",
                "python --version # image supplies Python",
            ),
        ];
        for (uses, expected) in cases {
            let yaml = format!("name: ci\nsteps:\n  - id: shim\n    uses: {uses}\n    with:\n      ignored: input\n");
            let flow = parse_flow_yaml(&yaml).unwrap_or_else(|err| panic!("{uses}: {err}"));
            assert_eq!(flow.steps[0].run, vec![expected.to_string()], "{uses}");
        }
    }

    #[test]
    fn setup_actions_assert_the_image_provides_the_named_tool() {
        let flow =
            parse_flow_yaml("name: ci\nsteps:\n  - id: setup\n    uses: actions/setup-bun@v2\n")
                .unwrap();
        assert_eq!(
            flow.steps[0].run,
            vec!["bun --version # image supplies bun".to_string()]
        );
    }

    #[test]
    fn an_unlisted_action_is_a_hard_parse_error_with_the_act_escape_hatch() {
        let err = parse_flow_yaml_named(
            "name: ci\nsteps:\n  - id: publish\n    uses: acme/publish@v1\n",
            "ci.yml",
        )
        .unwrap_err();
        assert!(err.contains("unlisted uses: 'acme/publish@v1'"), "{err}");
        assert!(err.contains("run act inside an image"), "{err}");
    }

    #[test]
    fn a_shim_cannot_be_silently_combined_with_a_run_or_prompt() {
        let err = parse_flow_yaml(
            "name: ci\nsteps:\n  - id: ambiguous\n    uses: actions/checkout@v4\n    run: echo unsafe\n",
        )
        .unwrap_err();
        assert!(err.contains("uses: together with prompt: or run:"), "{err}");
    }

    #[test]
    fn the_repository_ci_file_is_a_forgectl_flow_without_marketplace_actions() {
        // A fixture, not a live workflow: the repository's former
        // .github/workflows/ci.yml, kept unchanged after `ctl-remove-gh-actions`
        // so the parser keeps proving it reads a real workflow file.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/convert_fixtures/ok/github_actions_ci.yml");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("uses:"),
            "{} must not depend on Actions",
            path.display()
        );
        let flow = parse_flow_yaml_named(&raw, &path.display().to_string())
            .unwrap_or_else(|err| panic!("{} failed to parse: {err}", path.display()));
        assert_eq!(flow.steps.len(), 5);
        assert!(flow.steps.iter().any(|step| {
            step.id == "test"
                && step
                    .run
                    .iter()
                    .any(|run| run == "cargo test --workspace --locked")
        }));
    }

    #[test]
    fn matrix_is_expanded_during_parse_and_substituted() {
        let flow = parse_flow_yaml("name: ci\nsteps:\n  - id: test\n    run: echo ${{ matrix.os }} ${{ matrix.rust }}\n    env:\n      TARGET: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu, macos]\n        rust: ['1.80', stable]\n").unwrap();
        assert_eq!(flow.steps.len(), 4);
        assert_eq!(flow.steps[0].id, "test[os=ubuntu,rust=1.80]");
        assert_eq!(flow.steps[0].run, vec!["echo ubuntu 1.80"]);
        assert_eq!(flow.steps[3].id, "test[os=macos,rust=stable]");
        assert_eq!(flow.steps[3].env.get("TARGET"), Some(&"macos".to_string()));
    }

    #[test]
    fn scalar_actions_needs_and_runs_on_are_accepted() {
        let flow = parse_flow_yaml("name: ci\nsteps:\n  - id: build\n    run: echo build\n    runs-on: linux\n  - id: test\n    run: echo test\n    needs: build\n").unwrap();
        assert_eq!(flow.steps[0].runs_on, vec!["linux"]);
        assert_eq!(flow.steps[1].needs, vec!["build"]);
    }

    #[test]
    fn a_need_on_a_matrix_step_expands_to_every_visible_variant() {
        let flow = parse_flow_yaml("name: ci\nsteps:\n  - id: build\n    run: echo ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [linux, macos]\n  - id: test\n    run: echo test\n    needs: build\n").unwrap();
        assert_eq!(
            flow.steps[2].needs,
            vec!["build[os=linux]", "build[os=macos]"]
        );
    }

    // ---- `flowd-secrets` ----

    #[test]
    fn a_run_step_declaring_secrets_parses_them_in_order() {
        let flow = parse_flow_yaml(
            "name: ci\nsteps:\n  - id: push\n    run: make push\n    container: ci:1\n    secrets: [registry-token, npm-token]\n",
        )
        .unwrap();
        assert_eq!(
            flow.steps[0].secrets,
            vec!["registry-token".to_string(), "npm-token".to_string()]
        );
    }

    #[test]
    fn a_run_step_with_no_secrets_defaults_to_empty() {
        let flow = parse_flow_yaml("name: ci\nsteps:\n  - id: build\n    run: echo hi\n").unwrap();
        assert!(flow.steps[0].secrets.is_empty());
    }

    /// Test plan: "A prompt step declaring `secrets:` is refused by name" —
    /// no exception, unlike nothing else in this schema; matches the
    /// existing `capabilities:`-on-a-prompt-step refusal in shape.
    #[test]
    fn a_prompt_step_declaring_secrets_is_refused_by_name() {
        let yaml =
            "name: ci\nsteps:\n  - id: ask\n    prompt: hello\n    secrets: [registry-token]\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("ask"), "{}", err);
        assert!(err.contains("secrets:"), "{}", err);
        assert!(err.contains("prompt step"), "{}", err);
    }

    /// A single secret name (not a YAML list) is accepted, the same
    /// `StringOrMany` convention `capabilities:`/`runs-on:` already follow.
    #[test]
    fn a_single_scalar_secret_is_accepted() {
        let flow = parse_flow_yaml(
            "name: ci\nsteps:\n  - id: push\n    run: make push\n    container: ci:1\n    secrets: registry-token\n",
        )
        .unwrap();
        assert_eq!(flow.steps[0].secrets, vec!["registry-token".to_string()]);
    }
}

#[cfg(test)]
mod envelope_tests {
    include!("parse_envelope_tests.rs");
}
