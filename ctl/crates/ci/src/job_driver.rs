//! The sequential `forge-ci` driver for a job workflow (`mode: scheduled`).
//!
//! It owns no graph rules: [`forge_flow::JobScheduler`] decides what is ready,
//! what is blocked and what the result is. This driver only does the work the
//! core leaves to a driver:
//!
//! * loop `ready().first()` then `admit` then run then `report` until the
//!   scheduler has a result (one job at a time, in ready order),
//! * give each admission its own fresh workspace ([`make_worktree`]) and its
//!   own slot reservation ([`slots::acquire_with_reservation`]),
//! * copy each declared output out of the workspace into a driver-owned store
//!   and report its sha256, and on consume copy it into the consumer's
//!   workspace, re-hash it and have the core verify the digest,
//! * persist [`JobRunState`] after every admit and every report, and on a
//!   restart requeue whatever was in flight.
//!
//! Legacy `ci.workflow` step lists never reach this module: the gate is
//! [`forge_flow::is_job_workflow`] and nothing else.
//!
//! The output name of a job is the relative path of the file in its workspace.
//! The slot file records the holder, not a reservation key: the reservation key
//! (`Admission::reservation`) is carried in [`StepContext`] and the report.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use forge_core::{FlowStep, SandboxConfig, StepConclusion};
use forge_flow::{
    is_job_workflow, parse_job_workflow, Admission, JobReport, JobRunState, JobScheduler, JobState,
    WorkflowResult,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::exec::{
    add_known, make_worktree, max_known, now_secs, remove_worktree, CiExecReport, CiExecResult,
    RunCost, RunExecutor, RunLedgerContext,
};

/// File name of the persisted state under the run directory.
pub const STATE_FILE: &str = "job-state.json";

/// Everything one job workflow run is given.
pub struct JobWorkflowRequest<'a> {
    pub repo: &'a Path,
    pub sha: &'a str,
    /// The workflow file's name, for messages.
    pub workflow: &'a str,
    /// The workflow file text, read by the caller.
    pub text: &'a str,
    pub workflow_hash: &'a str,
    pub image: Option<&'a str>,
    pub flowd_socket: &'a Path,
    pub project: &'a str,
    pub cache_root: &'a Path,
    pub work_root: &'a Path,
    pub slot_dir: &'a Path,
    pub slots: usize,
    /// Holds the state file and the artifact store. Reuse it to resume.
    pub run_dir: &'a Path,
    pub now: u64,
}

/// Where and as whom one step runs.
pub struct StepContext<'a> {
    pub job: &'a str,
    pub attempt: u32,
    pub workspace_key: &'a str,
    pub reservation_key: &'a str,
    pub dir: &'a Path,
}

pub struct StepResult {
    pub success: bool,
    pub detail: String,
    pub cost: RunCost,
}

/// Runs one step. A trait so tests inject a fake with no docker and no flowd.
pub trait JobStepExecutor {
    fn run_step(&mut self, ctx: &StepContext<'_>, step: &FlowStep) -> StepResult;
}

/// The real executor: [`RunExecutor`], confined, the way `ci_exec_workflow`
/// runs a step.
pub struct RunStepExecutor<'a> {
    pub sandbox: SandboxConfig,
    pub flowd_socket: &'a Path,
    pub cache_root: &'a Path,
    pub project: &'a str,
    pub sha: &'a str,
    pub workflow_hash: &'a str,
}

impl JobStepExecutor for RunStepExecutor<'_> {
    fn run_step(&mut self, ctx: &StepContext<'_>, step: &FlowStep) -> StepResult {
        let out = RunExecutor.run_full_env_with_grants(
            step,
            Some(ctx.dir),
            Some(&self.sandbox),
            &[],
            self.flowd_socket,
            Some(self.cache_root),
            &RunLedgerContext {
                project: self.project,
                sha: self.sha,
                workflow_hash: self.workflow_hash,
                workflow_source: "",
                group: "",
                allow_unconfined: false,
            },
        );
        StepResult {
            success: out.success,
            detail: if out.success {
                String::new()
            } else {
                format!(
                    "step '{}' failed (exit {:?}): {}",
                    step.id,
                    out.exit_code,
                    out.stderr.trim()
                )
            },
            cost: out.cost,
        }
    }
}

/// `sha256:<hex>` of some bytes.
pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

/// Hex sha256 of workflow text, for callers that need a workflow hash.
pub fn text_digest(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Run one job workflow end to end with the real confined executor.
pub fn run_job_workflow(request: &JobWorkflowRequest<'_>) -> Result<CiExecResult, String> {
    // The gate comes first: nothing below runs for a file that is not a job
    // workflow.
    if !is_job_workflow(request.text) {
        return Err(not_a_job_workflow(request.workflow));
    }
    let image = request
        .image
        .filter(|i| !i.is_empty())
        .ok_or_else(|| {
            "ci-exec has no image to confine the workflow in \u{2014} pass --image (see \
             docs/technical/universal-isolation.md: there is no unconfined fallback)"
                .to_string()
        })?
        .to_string();
    forge_core::bound::refuse_if_unreachable(request.flowd_socket, "forgectl ci-exec")?;
    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;
    let mut docker_args = Vec::new();
    if let Some(sha) = forge_git::git_rev_parse_short_in(repo, request.sha) {
        docker_args.push("-e".to_string());
        docker_args.push(format!("FORGE_GIT_COMMIT_OVERRIDE={sha}"));
    }
    let mut executor = RunStepExecutor {
        sandbox: SandboxConfig {
            image,
            docker_args,
            ..SandboxConfig::default()
        },
        flowd_socket: request.flowd_socket,
        cache_root: request.cache_root,
        project: request.project,
        sha: request.sha,
        workflow_hash: request.workflow_hash,
    };
    run_job_workflow_with(request, &mut executor)
}

fn not_a_job_workflow(name: &str) -> String {
    format!("{name}: not a job workflow (needs format_version, mode: scheduled and jobs:)")
}

/// The state file: a [`JobRunState`] plus the run it belongs to, flattened so
/// the JSON still reads as a `JobRunState`.
#[derive(Serialize, Deserialize)]
struct Saved {
    sha: String,
    workflow_hash: String,
    #[serde(flatten)]
    state: JobRunState,
}

fn persist(request: &JobWorkflowRequest<'_>, sched: &JobScheduler) -> Result<(), String> {
    let saved = Saved {
        sha: request.sha.to_string(),
        workflow_hash: request.workflow_hash.to_string(),
        state: sched.state().clone(),
    };
    let text = serde_json::to_string_pretty(&saved).map_err(|e| e.to_string())?;
    let path = request.run_dir.join(STATE_FILE);
    let tmp = request.run_dir.join(format!("{STATE_FILE}.tmp"));
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    };
    write().map_err(|e| format!("cannot save job state to {}: {e}", path.display()))
}

/// Build the scheduler: fresh, or restored with every in-flight job requeued.
/// The graph and persisted state of the run in `request.run_dir`, for the
/// evidence writer. Reads only; the state file is not touched.
pub fn load_run_state(
    request: &JobWorkflowRequest<'_>,
) -> Result<(forge_flow::JobGraph, JobRunState), String> {
    let sched = load_scheduler(request)?;
    Ok((sched.graph().clone(), sched.state().clone()))
}

fn load_scheduler(request: &JobWorkflowRequest<'_>) -> Result<JobScheduler, String> {
    let graph = parse_job_workflow(request.text, request.workflow)?;
    let path = request.run_dir.join(STATE_FILE);
    if !path.exists() {
        return Ok(JobScheduler::new(graph));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let saved: Saved =
        serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    if saved.sha != request.sha || saved.workflow_hash != request.workflow_hash {
        return Err(format!(
            "{} belongs to another run (sha {}, workflow {}); use a fresh run directory",
            path.display(),
            saved.sha,
            saved.workflow_hash
        ));
    }
    let mut sched = JobScheduler::restore(graph, saved.state)?;
    for (job, _) in sched.in_flight() {
        sched.requeue(&job)?;
    }
    Ok(sched)
}

/// A name is a relative path inside a workspace, never an escape from it.
fn safe_relative(name: &str) -> Result<PathBuf, String> {
    let p = Path::new(name);
    if name.is_empty()
        || p.is_absolute()
        || !p.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "artifact name '{name}' is not a safe relative path"
        ));
    }
    Ok(p.to_path_buf())
}

/// A directory-safe encoding: every byte outside `[A-Za-z0-9-]` becomes `_xx`.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' {
                (b as char).to_string()
            } else {
                format!("_{b:02x}")
            }
        })
        .collect()
}

fn store_path(run_dir: &Path, job: &str, name: &str) -> PathBuf {
    run_dir
        .join("artifacts")
        .join(encode(job))
        .join(encode(name))
}

/// Copy each declared output into the store. Returns name to digest.
fn collect_outputs(
    run_dir: &Path,
    dir: &Path,
    job: &str,
    outputs: &[String],
) -> Result<Vec<(String, String)>, String> {
    let mut got = Vec::new();
    for name in outputs {
        let rel = safe_relative(name)?;
        let src = dir.join(&rel);
        let meta = std::fs::symlink_metadata(&src)
            .map_err(|e| format!("declared output '{name}' is missing: {e}"))?;
        if !meta.is_file() {
            return Err(format!("declared output '{name}' is not a regular file"));
        }
        let bytes = std::fs::read(&src).map_err(|e| format!("cannot read output '{name}': {e}"))?;
        let dst = store_path(run_dir, job, name);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dst, &bytes).map_err(|e| format!("cannot store '{name}': {e}"))?;
        got.push((name.clone(), sha256_digest(&bytes)));
    }
    Ok(got)
}

/// Copy each input into the consumer workspace, re-hash what landed there and
/// have the core verify it. Any failure stops the job before its steps.
fn consume_inputs(
    sched: &JobScheduler,
    run_dir: &Path,
    dir: &Path,
    adm: &Admission,
) -> Result<(), String> {
    for b in &adm.inputs {
        let rel = safe_relative(&b.name)?;
        let from = store_path(run_dir, &b.from, &b.name);
        let dst = dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&from, &dst)
            .map_err(|e| format!("cannot copy input '{}' from '{}': {e}", b.name, b.from))?;
        let observed = sha256_digest(
            &std::fs::read(&dst).map_err(|e| format!("cannot read input '{}': {e}", b.name))?,
        );
        sched.verify_consumed(&adm.job, &b.name, &observed)?;
    }
    Ok(())
}

/// What happened to one attempt, short of the scheduler's own state.
struct Attempt {
    report: JobReport,
    note: Option<String>,
    cost: RunCost,
}

fn fail(note: String) -> Attempt {
    Attempt {
        report: JobReport::failure(),
        note: Some(note),
        cost: RunCost::default(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_attempt(
    request: &JobWorkflowRequest<'_>,
    repo: &str,
    sched: &JobScheduler,
    adm: &Admission,
    outputs: &[String],
    executor: &mut dyn JobStepExecutor,
    steps_run: &mut Vec<serde_json::Value>,
) -> Attempt {
    let worktree = match make_worktree(repo, request.work_root, &adm.workspace, request.sha) {
        Ok(w) => w,
        Err(why) => return fail(why),
    };
    let attempt = (|| -> Attempt {
        if let Err(why) = consume_inputs(sched, request.run_dir, &worktree, adm) {
            return fail(why);
        }
        let mut cost = RunCost::default();
        for step in &adm.steps {
            let ctx = StepContext {
                job: &adm.job,
                attempt: adm.attempt,
                workspace_key: &adm.workspace,
                reservation_key: &adm.reservation,
                dir: &worktree,
            };
            let r = executor.run_step(&ctx, step);
            cost.wall_time_ms = add_known(cost.wall_time_ms, r.cost.wall_time_ms);
            cost.cpu_time_usec = add_known(cost.cpu_time_usec, r.cost.cpu_time_usec);
            cost.peak_memory_bytes = max_known(cost.peak_memory_bytes, r.cost.peak_memory_bytes);
            cost.disk_bytes = add_known(cost.disk_bytes, r.cost.disk_bytes);
            steps_run.push(serde_json::json!({
                "job": adm.job, "step": step.id, "success": r.success,
            }));
            if !r.success {
                return Attempt {
                    report: JobReport::failure(),
                    note: Some(r.detail),
                    cost,
                };
            }
        }
        match collect_outputs(request.run_dir, &worktree, &adm.job, outputs) {
            Ok(got) => {
                let pairs: Vec<(&str, &str)> =
                    got.iter().map(|(n, d)| (n.as_str(), d.as_str())).collect();
                Attempt {
                    report: JobReport::success(&pairs),
                    note: None,
                    cost,
                }
            }
            Err(why) => Attempt {
                report: JobReport::failure(),
                note: Some(why),
                cost,
            },
        }
    })();
    let _ = remove_worktree(repo, &worktree);
    attempt
}

/// Run one job workflow with the given step executor. Public so a test can
/// inject a fake.
pub fn run_job_workflow_with(
    request: &JobWorkflowRequest<'_>,
    executor: &mut dyn JobStepExecutor,
) -> Result<CiExecResult, String> {
    if !is_job_workflow(request.text) {
        return Err(not_a_job_workflow(request.workflow));
    }
    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;
    std::fs::create_dir_all(request.run_dir)
        .map_err(|e| format!("cannot create {}: {e}", request.run_dir.display()))?;
    let mut sched = load_scheduler(request)?;
    persist(request, &sched)?;

    let mut cost = RunCost::default();
    let mut steps_run = Vec::new();
    let mut notes: BTreeMap<String, String> = BTreeMap::new();
    let mut last_slot = 0usize;
    let pess = crate::capacity::Pessimistic::default();
    let est = crate::capacity::JobEstimate::pessimistic(&pess);

    while sched.result().is_none() {
        let Some(next) = sched.ready().first().cloned() else {
            return Err(
                "jobs are still in flight or unreachable: nothing is ready and there is no result"
                    .to_string(),
            );
        };
        let adm = sched.admit(&next)?;
        persist(request, &sched)?;
        let slot = match crate::slots::acquire_with_reservation(
            request.slot_dir,
            request.slots,
            Some(&est),
        ) {
            Ok(crate::slots::Acquired::Slot(s)) => s,
            Ok(crate::slots::Acquired::Busy { total }) => {
                sched.requeue(&next)?;
                persist(request, &sched)?;
                return Ok(CiExecResult::Busy { total });
            }
            Err(why) => {
                sched.requeue(&next)?;
                persist(request, &sched)?;
                return Err(why);
            }
        };
        last_slot = slot.index();
        let outputs = sched
            .graph()
            .job(&next)
            .map(|j| j.outputs.clone())
            .unwrap_or_default();
        let attempt = run_attempt(
            request,
            repo,
            &sched,
            &adm,
            &outputs,
            executor,
            &mut steps_run,
        );
        cost.wall_time_ms = add_known(cost.wall_time_ms, attempt.cost.wall_time_ms);
        cost.cpu_time_usec = add_known(cost.cpu_time_usec, attempt.cost.cpu_time_usec);
        cost.peak_memory_bytes = max_known(cost.peak_memory_bytes, attempt.cost.peak_memory_bytes);
        cost.disk_bytes = add_known(cost.disk_bytes, attempt.cost.disk_bytes);
        if let Some(note) = attempt.note {
            notes.insert(adm.attempt_id.clone(), note);
        }
        sched.report(&next, adm.attempt, attempt.report)?;
        drop(slot);
        persist(request, &sched)?;
    }

    let result = sched.result().expect("loop ends on a result");
    let jobs: Vec<serde_json::Value> = sched
        .graph()
        .jobs
        .iter()
        .map(|j| {
            let state = sched.job_state(&j.id).cloned().unwrap_or(JobState::Pending);
            let attempt = sched.state().attempts.get(&j.id).copied().unwrap_or(0);
            serde_json::json!({
                "job": j.id,
                "state": format!("{state:?}"),
                "attempt": attempt,
                "note": notes.get(&format!("{}#{}", j.id, attempt)),
            })
        })
        .collect();
    let success = result == WorkflowResult::Success;
    Ok(CiExecResult::Ran(Box::new(CiExecReport {
        conclusion: if success {
            StepConclusion::Success
        } else {
            StepConclusion::Failure
        },
        exit_code: Some(if success { 0 } else { 1 }),
        outcome: serde_json::json!({
            "success": success,
            "result": format!("{result:?}"),
            "jobs": jobs,
            "notes": notes,
            "steps": steps_run,
        }),
        log: None,
        log_note: None,
        slot: last_slot,
        duration_secs: now_secs().saturating_sub(request.now),
        cost,
        cleaned_up: true,
        cleanup_note: None,
    })))
}

#[cfg(test)]
mod tests {
    include!("job_driver_tests.rs");
}
