//! Executing `CiSection.workflow: Vec<CiStep>` — the module `docs/technical/
//! flowd.md`'s phased migration step 5 names, and the one that closes the
//! gap `crates/core/src/config.rs`'s own doc comment used to admit: a
//! project that writes `ci.workflow` has every step's `capabilities:`/
//! `cache:` parsed and validated (`ProjectConfig::validate`), folded into
//! [`crate::exec::cost_workflow_hash`]'s sibling
//! (`Config::ci_cost_workflow_hash`) — and then nothing ever ran any of it. A
//! capability request that reaches no executor is a request silently
//! dropped, indistinguishable from one silently granted until someone reads
//! the source, which is exactly the "no ad hoc scheduling mode" mistake this
//! module is written to avoid repeating for real.
//!
//! ## Same seam, not a parallel one
//!
//! Every step here is converted to a [`FlowStep`] ([`ci_workflow_step`], the
//! `ci.workflow` twin of [`crate::exec::ci_command_step`]) and run through
//! [`RunExecutor::run_full_env_with_grants`] — the identical entry point
//! `ci_command`-desugared single steps and every `workctl` `run:` step
//! already go through. A workflow step with `capabilities:`/`secrets:`
//! declared is now resolved against the operator's real grants
//! (`forge_core::bound::resolve_bound`, daemon-side) and confined or refused
//! for real, closing the gap named above. Nothing new talks to flowd, and
//! nothing new talks to docker: this module only decides *which* steps to
//! hand to the executor and *in what order*, never how a step is confined.
//!
//! ## v1 is sequential and single-slot — deliberately, not as an oversight
//!
//! [`run_ci_workflow`] runs every step in `request.steps` strictly in file
//! order, stopping at the first failure (the same fail-fast contract a
//! single step's own `run:` list already carries — see
//! [`crate::exec::run_commands`]'s doc comment), inside **one** worktree
//! checkout and **one** held capacity slot for the *whole* workflow's
//! duration — not one slot per step. `CiStep` carries no `needs:` field
//! today, so there is no dependency graph to fan out even if this module
//! wanted to, and real scheduled (DAG) parallelism for named steps is
//! `statemachine-dsl-unification.md` phase 3, which is not built. Inventing
//! ad hoc concurrency here — running independent-looking steps side by side
//! because they happen to have no declared relationship — would make
//! `ci.workflow` a third, undocumented scheduling mode alongside routed and
//! scheduled flows, which is precisely the outcome
//! `docs/technical/flowd.md` calls out as something to avoid. Anything that
//! actually wants parallel CI stays on today's existing path: independent
//! flows or steps, each with its own `ci_queue` entry, each getting its own
//! slot. Once phase 3 lands, `ci.workflow` should be revisited to desugar
//! into a scheduled flow (each step its own queue entry, chained by
//! inferred `needs:`) so it gets a slot each, matching the one-step-per-slot
//! capacity model everything else already uses instead of this interim
//! one-slot-per-workflow shape — that revisit is future work, not done here.

use std::path::Path;

use forge_core::config::CiStep;
use forge_core::{FlowStep, SandboxConfig, StepConclusion};

use crate::exec::{
    add_known, make_worktree, max_known, now_secs, remove_worktree, CiExecReport, CiExecResult,
    RunCost, RunExecutor, RunLedgerContext,
};

/// One `ci.workflow` step, as the engine's step type — the `CiStep` twin of
/// [`crate::exec::ci_command_step`].
///
/// `CiStep::run` is a single command (`String`), never a list, so this
/// always produces a one-command `run:` step. Every other [`FlowStep`] field
/// `CiStep` has no committed-YAML equivalent for today — `container:`,
/// `needs:`, `runs-on:`, `working_directory`, `shell`, `timeout_minutes`,
/// `env` — is left at [`FlowStep::default()`]: a workflow step is always
/// confined by the workflow's own image (see [`CiExecWorkflow::image`]),
/// never by a step-local override, because `ci.workflow` has no key to spell
/// one with.
pub fn ci_workflow_step(step: &CiStep) -> FlowStep {
    FlowStep {
        id: step.name.clone(),
        run: vec![step.run.clone()],
        capabilities: step.capabilities.clone(),
        secrets: step.secrets.clone(),
        cache: step.cache.clone(),
        ..FlowStep::default()
    }
}

/// Everything one `ci.workflow` execution is given — the workflow twin of
/// [`crate::exec::CiExec`]. Every field means exactly what it means there;
/// `step` becomes `steps`, and every guard that used to gate one step (image
/// non-empty, flowd reachable, capacity, a slot, a worktree, a log) now
/// gates the whole list, taken once rather than once per step.
pub struct CiExecWorkflow<'a> {
    pub repo: &'a Path,
    pub sha: &'a str,
    pub workflow: &'a str,
    pub workflow_hash: &'a str,
    pub steps: &'a [CiStep],
    pub image: Option<&'a str>,
    pub flowd_socket: &'a Path,
    pub project: &'a str,
    pub cache_root: &'a Path,
    pub log_root: &'a Path,
    pub work_root: &'a Path,
    pub slot_dir: &'a Path,
    pub slots: usize,
    /// Unix seconds; the run's log partition follows from it.
    pub now: u64,
    pub flowd_client_config: Option<&'a forge_flowd_client::FlowdClientConfig>,
}

/// Run every step of `request.steps`, in order, holding one worktree and one
/// capacity slot for as long as the whole workflow takes — see this module's
/// doc comment for why that is a stated v1 restriction rather than an
/// oversight.
///
/// The guard order mirrors [`crate::exec::ci_exec`]'s exactly, so an
/// operator who already knows what a `ci-exec` refusal means at each stage
/// sees the same stages here: no image to confine steps in → flowd
/// unreachable → over capacity → (only past every guard that costs nothing)
/// a slot, a worktree, and a log. `CiStep` has no `prompt` shape at all
/// (`CiStep::run` is always a command), so the `StepExecutor::supports` /
/// `refusal` guard `ci_exec` checks first is structurally unreachable here
/// and is not repeated — see this module's own report for that tension.
pub fn run_ci_workflow(request: &CiExecWorkflow<'_>) -> Result<CiExecResult, String> {
    if request.steps.is_empty() {
        return Err("ci.workflow has no steps to run".to_string());
    }

    if let Some(client_config) = request.flowd_client_config {
        return run_ci_workflow_v2(request, client_config);
    }

    // Same reasoning and the same guard position as `ci_exec`: an unconfined
    // workflow run is not a cheaper failure than a refused one, so this is
    // checked before a slot, a worktree or a log exists. There is no
    // unconfined fallback for `ci.workflow`, same as for a single step.
    let image_spec = match request.image.filter(|i| !i.is_empty()) {
        Some(image) => image,
        None => {
            return Err(
                "ci-exec has no image to confine the workflow in \u{2014} pass --image (see \
                 docs/technical/universal-isolation.md: there is no unconfined fallback)"
                    .to_string(),
            )
        }
    };
    // Socket-unreachable is a refusal by the client, before any request is
    // sent — checked here, zero-cost, before a slot or a worktree exists,
    // same as `ci_exec`.
    // A stopped flowd is started here (`lazy_spawn`).
    crate::lazy_spawn::ensure_flowd_or_refuse(request.flowd_socket, "forgectl ci-exec")?;
    // `flowd-stale-executor-refused`: the daemon that will run this is asked
    // for its build commit here, before a worktree or a log exists, and a
    // daemon older than this client is a refusal naming both and the
    // restart command — never a silent run on code trunk has moved past.
    crate::daemon_version::refuse_if_daemon_stale(
        request.flowd_socket,
        request.repo,
        "forgectl ci-exec",
    )?;
    let image = image_spec.to_string();

    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;

    // See `ci_exec`'s own comment on `FORGE_GIT_COMMIT_OVERRIDE`: the
    // confined container cannot compute its own sha from a bind-mounted
    // worktree, so the answer is computed here, once, and handed to every
    // step's container the same way.
    let mut docker_args = Vec::new();
    if let Some(sha) = forge_git::git_rev_parse_short_in(repo, request.sha) {
        docker_args.push("-e".to_string());
        docker_args.push(format!("FORGE_GIT_COMMIT_OVERRIDE={}", sha));
    }
    let sandbox = SandboxConfig {
        image: image.clone(),
        docker_args,
        ..SandboxConfig::default()
    };

    // Admission and the slot are computed for the workflow as a whole, taken
    // once and held for every step below — this is the load-bearing
    // difference from `ci_exec`: one estimate, one slot, not one per step.
    let pess = crate::capacity::Pessimistic::default();
    let est = crate::capacity::JobEstimate::pessimistic(&pess);
    // What this host can give CI, after headroom: the admission check below and
    // the cpu cap both read it (`crate::capacity::usable_from_raw`).
    let usable_cpu = crate::capacity::usable_from_raw(
        &crate::capacity::observe_raw(request.work_root, request.work_root),
        &crate::capacity::Headroom::default(),
    );
    {
        let disk_dir = request
            .slot_dir
            .parent()
            .unwrap_or(request.slot_dir)
            .join("capacity")
            .join("disk");
        let reserved = crate::capacity::current_reserved(request.slot_dir, &disk_dir);
        let holders = crate::capacity::disk_holders_now(&disk_dir);
        crate::capacity::can_admit_with_holders(&est, &usable_cpu, &reserved, Some(&holders))?;
    }
    let mut slot = match crate::slots::acquire_with_reservation(
        request.slot_dir,
        request.slots,
        Some(&est),
    )? {
        crate::slots::Acquired::Slot(slot) => slot,
        crate::slots::Acquired::Busy { total } => return Ok(CiExecResult::Busy { total }),
    };
    // One cap for the whole workflow, as its one slot is (`crate::cpu_cap`).
    let capped =
        crate::cpu_cap::apply(&mut slot, &est, &usable_cpu, pess.cpu_millicores, &sandbox)?;
    let cpu_cap_millicores = capped.millicores;
    let sandbox = capped.sandbox;
    let slot_index = slot.index();
    // `?` here drops `slot` on the way out, same as `ci_exec`.
    let worktree = make_worktree(repo, request.work_root, request.workflow, request.sha)?;

    let (log, log_note) =
        match crate::log::RunLog::open(request.log_root, request.workflow, request.now) {
            Ok(log) => {
                let _ = log.event(
                    "run_start",
                    request.now,
                    serde_json::json!({
                        "sha": request.sha,
                        "workflow": request.workflow,
                        "workflow_hash": request.workflow_hash,
                        "steps": request
                            .steps
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>(),
                        "image": image,
                        "slot": slot_index,
                        "cpu_cap_millicores": cpu_cap_millicores,
                        "worktree": worktree.to_string_lossy(),
                    }),
                );
                (Some(log), None)
            }
            Err(why) => (None, Some(format!("log unwritten: {}", why))),
        };
    let mut log_note = log_note;

    // The walk is the driver's: one chain of run steps over the port below, and
    // the reducer decides each next step. The port runs one step in the
    // workflow's worktree and keeps what the report needs.
    let flow_steps = walk_steps(request.steps);
    let mut port = WorkflowPort {
        request,
        worktree: &worktree,
        sandbox: &sandbox,
        image: &image,
        log: log.as_ref(),
        log_note: &mut log_note,
        cost: RunCost::default(),
        outcomes: Vec::new(),
        failed_step: None,
        exit_code: None,
    };
    let mut events = forge_flow::MemLog::default();
    let walked =
        forge_flow::run_commands(request.workflow, &flow_steps, true, &mut port, &mut events);
    let WorkflowPort {
        cost: overall_cost,
        outcomes: step_outcomes,
        failed_step,
        exit_code: failed_exit_code,
        ..
    } = port;
    if let Err(why) = walked {
        let _ = remove_worktree(repo, &worktree);
        drop(slot);
        return Err(why.to_string());
    }
    let overall_success = failed_step.is_none();
    let overall_exit_code = if overall_success {
        Some(0)
    } else {
        failed_exit_code
    };

    let ended_all = now_secs();
    // Before the slot is given back, so the node never reports a free slot
    // whose worktree is still on disk — same ordering as `ci_exec`.
    let (cleaned_up, cleanup_note) = remove_worktree(repo, &worktree);
    drop(slot);

    Ok(CiExecResult::Ran(Box::new(CiExecReport {
        conclusion: if overall_success {
            StepConclusion::Success
        } else {
            StepConclusion::Failure
        },
        exit_code: overall_exit_code,
        outcome: serde_json::json!({
            "success": overall_success,
            "steps": step_outcomes,
            "failed_step": failed_step,
        }),
        log: log.as_ref().map(|l| l.path().to_path_buf()),
        log_note,
        slot: slot_index,
        duration_secs: ended_all.saturating_sub(request.now),
        cost: overall_cost,
        cleaned_up,
        cleanup_note,
    })))
}

/// The workflow's steps as the chain the driver walks. Each id leads with the
/// step's position, so two steps with one name stay two steps.
fn walk_steps(steps: &[CiStep]) -> Vec<FlowStep> {
    steps
        .iter()
        .enumerate()
        .map(|(at, step)| {
            let mut flow = ci_workflow_step(step);
            flow.id = format!("{at}:{}", step.name);
            flow
        })
        .collect()
}

/// A walk step's name as the workflow wrote it.
fn walk_name(id: &str) -> &str {
    id.split_once(':').map_or(id, |(_, name)| name)
}

/// The run port of `ci.workflow` on a node with no v2 listener: one step in
/// the workflow's worktree, through [`RunExecutor`], and the record the report
/// and the run log need for it.
struct WorkflowPort<'a, 'b> {
    request: &'a CiExecWorkflow<'a>,
    worktree: &'a Path,
    sandbox: &'a SandboxConfig,
    image: &'a str,
    log: Option<&'a crate::log::RunLog>,
    log_note: &'b mut Option<String>,
    cost: RunCost,
    outcomes: Vec<serde_json::Value>,
    failed_step: Option<String>,
    exit_code: Option<i32>,
}

impl forge_flow::RunPort for WorkflowPort<'_, '_> {
    fn run(&mut self, call: &forge_flow::PortCall<'_>) -> forge_flow::PortReply {
        let request = self.request;
        let mut flow_step = call.step.clone();
        flow_step.id = walk_name(&flow_step.id).to_string();
        let started = now_secs();
        let output = RunExecutor.run_full_env_with_grants(
            &flow_step,
            Some(self.worktree),
            Some(self.sandbox),
            &[],
            request.flowd_socket,
            Some(request.cache_root),
            &RunLedgerContext {
                project: request.project,
                sha: request.sha,
                workflow_hash: request.workflow_hash,
                workflow_source: "",
                group: "",
                allow_unconfined: false,
            },
        );
        let ended = now_secs();

        let overall = &mut self.cost;
        overall.wall_time_ms = add_known(overall.wall_time_ms, output.cost.wall_time_ms);
        overall.cpu_time_usec = add_known(overall.cpu_time_usec, output.cost.cpu_time_usec);
        overall.peak_memory_bytes =
            max_known(overall.peak_memory_bytes, output.cost.peak_memory_bytes);
        overall.worktree_disk_bytes =
            add_known(overall.worktree_disk_bytes, output.cost.worktree_disk_bytes);
        overall.container_disk_bytes = add_known(
            overall.container_disk_bytes,
            output.cost.container_disk_bytes,
        );
        overall.disk_bytes = add_known(overall.disk_bytes, output.cost.disk_bytes);

        let mut step_value = output.value();
        step_value["step"] = serde_json::json!(flow_step.id);
        self.outcomes.push(step_value);

        if let Some(log) = self.log {
            let mut trouble: Vec<String> = Vec::new();
            let mut note = |result: Result<(), String>| {
                if let Err(why) = result {
                    trouble.push(why);
                }
            };
            note(log.output(
                "stdout",
                ended,
                &format!("[{}]\n{}", flow_step.id, output.stdout),
            ));
            note(log.output(
                "stderr",
                ended,
                &format!("[{}]\n{}", flow_step.id, output.stderr),
            ));
            note(log.event(
                "run_end",
                ended,
                serde_json::json!({
                    "step": flow_step.id,
                    "conclusion": if output.success { "success" } else { "failure" },
                    "exit_code": output.exit_code,
                    "failed_command": output.failed_command,
                    "duration_secs": ended.saturating_sub(started),
                }),
            ));
            note(log.cost(
                ended,
                &crate::log::CostSample {
                    format_version: crate::log::COST_FORMAT_VERSION,
                    key: crate::log::CostKey {
                        workflow: request.workflow.to_string(),
                        workflow_hash: request.workflow_hash.to_string(),
                        step: flow_step.id.clone(),
                        image: self.image.to_string(),
                    },
                    conclusion: if output.success {
                        "success".to_string()
                    } else {
                        "failure".to_string()
                    },
                    cost: output.cost.clone(),
                },
            ));
            if let Some(why) = trouble.first() {
                *self.log_note = Some(format!("log incomplete: {}", why));
            }
        }

        if output.success {
            forge_flow::PortReply::Finished {
                reply: String::new(),
                spend: Default::default(),
                node: None,
            }
        } else {
            // Fail-fast: the same sequential contract a single step's own
            // `run:` list already carries. The chain ends here, so a later step
            // never sees the worktree a failed earlier one left behind as if
            // nothing had gone wrong.
            self.exit_code = output.exit_code;
            self.failed_step = Some(flow_step.id.clone());
            forge_flow::PortReply::Failed {
                reason: format!(
                    "step '{}' failed (exit {:?})",
                    flow_step.id, output.exit_code
                ),
            }
        }
    }
}

/// `ci.workflow` on a node that names a flowd v2 listener: each step is one
/// `submit_step` of one execution. The same chain, the same driver.
fn run_ci_workflow_v2(
    request: &CiExecWorkflow<'_>,
    client_config: &forge_flowd_client::FlowdClientConfig,
) -> Result<CiExecResult, String> {
    use forge_flowd_client::{BeginExecutionOptions, ClientError, FlowdClient, GrpcFlowdClient};
    use forge_flowd_protocol::{ExecutionSpec, ProtocolError};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to initialize tokio runtime: {e}"))?;
    let client = rt
        .block_on(GrpcFlowdClient::connect(client_config))
        .map_err(|e| format!("flowd v2 connect failed: {e}"))?;

    let spec = ExecutionSpec {
        project_id: request.project.to_string(),
        workflow_digest: request.workflow_hash.to_string(),
        source_oid: request.sha.to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        commands: request.steps.iter().map(|s| s.run.clone()).collect(),
        env: std::collections::HashMap::new(),
        capabilities: request
            .steps
            .iter()
            .flat_map(|s| s.capabilities.clone())
            .collect(),
        secrets: request
            .steps
            .iter()
            .flat_map(|s| s.secrets.clone())
            .collect(),
        cache: Vec::new(),
        ..Default::default()
    };

    let begin_key = format!(
        "exec:{}:{}:{}",
        request.project, request.sha, request.workflow_hash
    );

    let (execution_id, _prep_id, _manifest_digest, _step_ids) = match rt
        .block_on(client.begin_execution(spec.clone(), begin_key, BeginExecutionOptions::default()))
    {
        Ok(res) => res,
        Err(ClientError::Protocol(ProtocolError::ResourceExhausted(_))) => {
            return Ok(CiExecResult::Busy { total: 1 });
        }
        Err(e) => {
            return Err(format!("begin_execution failed: {e}"));
        }
    };

    struct V2Port<'a> {
        rt: &'a tokio::runtime::Runtime,
        client: &'a GrpcFlowdClient,
        spec: &'a ExecutionSpec,
        execution_id: forge_flowd_protocol::OperationId,
        outcomes: Vec<serde_json::Value>,
        failed_step: Option<String>,
        exit_code: Option<i32>,
        final_terminal: bool,
        error: Option<String>,
    }

    impl forge_flow::RunPort for V2Port<'_> {
        fn run(&mut self, call: &forge_flow::PortCall<'_>) -> forge_flow::PortReply {
            let name = walk_name(&call.step.id).to_string();
            let step_key = format!(
                "step:{}:{}:{}",
                self.execution_id,
                name,
                forge_flowd_protocol::jcs::digest(call.step.run.first().map_or("", String::as_str))
            );
            let sub = match self.rt.block_on(self.client.submit_step(
                self.spec.clone(),
                step_key,
                self.execution_id,
                name.clone(),
            )) {
                Ok(s) => s,
                Err(e) => {
                    let why = format!("submit_step '{}' failed: {e}", name);
                    self.error = Some(why.clone());
                    return forge_flow::PortReply::Aborted { reason: why };
                }
            };
            let code = sub.exit_code.unwrap_or(0);
            let success = code == 0;
            self.outcomes.push(serde_json::json!({
                "step": name,
                "exit_code": code,
                "success": success,
            }));
            self.final_terminal = sub.attempt_terminal;
            if success {
                forge_flow::PortReply::Finished {
                    reply: String::new(),
                    spend: Default::default(),
                    node: None,
                }
            } else {
                self.exit_code = sub.exit_code;
                self.failed_step = Some(name.clone());
                forge_flow::PortReply::Failed {
                    reason: format!("step '{name}' failed (exit {code})"),
                }
            }
        }
    }

    let mut port = V2Port {
        rt: &rt,
        client: &client,
        spec: &spec,
        execution_id,
        outcomes: Vec::new(),
        failed_step: None,
        exit_code: Some(0),
        final_terminal: false,
        error: None,
    };
    let start_time = now_secs();
    let flow_steps = walk_steps(request.steps);
    let mut events = forge_flow::MemLog::default();
    let walked =
        forge_flow::run_commands(request.workflow, &flow_steps, true, &mut port, &mut events);
    if let Err(why) = walked {
        return Err(port.error.take().unwrap_or_else(|| why.to_string()));
    }
    let mut overall_success = port.failed_step.is_none();
    let mut overall_exit_code = if overall_success {
        Some(0)
    } else {
        port.exit_code
    };
    if overall_success && !port.final_terminal {
        overall_success = false;
        overall_exit_code = Some(-1);
    }

    let ended_all = now_secs();

    Ok(CiExecResult::Ran(Box::new(CiExecReport {
        conclusion: if overall_success {
            StepConclusion::Success
        } else {
            StepConclusion::Failure
        },
        exit_code: overall_exit_code,
        outcome: serde_json::json!({
            "success": overall_success,
            "steps": port.outcomes,
            "failed_step": port.failed_step,
        }),
        log: None,
        log_note: None,
        slot: 0,
        duration_secs: ended_all.saturating_sub(start_time),
        cost: RunCost::default(),
        cleaned_up: true,
        cleanup_note: None,
    })))
}

/// Refuse a parsed workflow whose `format_version:` the executor does not
/// advertise.  Legacy files (no version) always pass.  The error names the
/// version and the supported list so the operator can see why one workflow
/// was skipped.
pub fn check_workflow_version(
    flow: &forge_flow::Flow,
    caps: &forge_flowd_protocol::ExecutorCapabilities,
) -> Result<(), String> {
    if caps.supports_workflow_version(flow.format_version) {
        return Ok(());
    }
    Err(format!(
        "workflow '{}' needs format_version {:?}; executor supports {:?}",
        flow.name, flow.format_version, caps.workflow_format_versions
    ))
}

#[cfg(test)]
mod tests {
    include!("workflow_tests.rs");
}

#[cfg(test)]
mod version_tests;
