//! The `forge-ci` host of the `fan-out` strategy (`control-flow-design.md`,
//! step 13): a job workflow (`mode: scheduled`) run through the one engine.
//!
//! This module decides nothing about which job or step runs next.
//! [`forge_flow::run_jobs`] does: the scheduler ([`forge_flow::JobScheduler`])
//! owns the graph rules, the reducer owns every step, and the driver performs
//! each step as a `run` command and appends its event to `events.jsonl` in the
//! run directory. What this module supplies is the host's side of the ports:
//!
//! * [`CiJobHost`], the [`forge_flow::JobHost`] of a job attempt. It gives each
//!   attempt its own fresh workspace ([`make_worktree`]) and its own slot
//!   reservation ([`slots::acquire_with_reservation`]), copies each declared
//!   output out of the workspace into a store and names its sha256, and on
//!   consume copies it into the consumer's workspace, re-hashes it and has the
//!   scheduler verify the digest.
//! * [`StepRunPort`], the run port of one step in that workspace.
//!   [`RunExecutorPort`] is the real one: [`RunExecutor`], confined.
//! * the log, [`forge_flow::FileLog`] over `events.jsonl`. A restart replays it:
//!   a finished job is not run again, and a job that was in flight reruns as
//!   its next attempt in a fresh workspace (CI's requeue rule, open question 4
//!   of the design).
//!
//! A run directory that still holds the older `job-state.json` and has no
//! `events.jsonl` starts over from an empty log, and the old file is removed.
//!
//! Legacy `ci.workflow` step lists never reach this module: the gate is
//! [`forge_flow::is_job_workflow`] and nothing else.
//!
//! The output name of a job is the relative path of the file in its workspace.
//! The slot file records the holder, not a reservation key: the reservation key
//! (`Admission::reservation`) is carried in [`StepContext`].

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use forge_core::{FlowStep, SandboxConfig, StepConclusion};
use forge_flow::{
    is_job_workflow, parse_job_workflow, replay_jobs, Admission, Enter, FanOutEnd, FileLog,
    JobHost, JobRunState, JobState, LogStore, PortCall, PortReply, WorkflowResult,
};
use sha2::{Digest, Sha256};

use crate::exec::{
    add_known, make_worktree, max_known, now_secs, remove_worktree, CiExecReport, CiExecResult,
    RunCost, RunExecutor, RunLedgerContext,
};

/// File name of the event log under the run directory.
pub const EVENT_LOG: &str = "events.jsonl";
/// The state file the driver kept before the event log. It is never read.
pub const LEGACY_STATE_FILE: &str = "job-state.json";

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
    /// Holds the event log and the artifact store. Reuse it to resume.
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

/// Runs one step of a job in its workspace. A trait so tests inject a fake
/// with no docker and no flowd. The reply is the port's answer for the step:
/// `Finished` when it ran green, `Failed` with the text to keep when it did
/// not, `Refused` when the step was declined on principle.
pub trait StepRunPort {
    fn run(&mut self, ctx: &StepContext<'_>, call: &PortCall<'_>) -> (PortReply, RunCost);
}

/// The real run port: [`RunExecutor`], confined.
pub struct RunExecutorPort<'a> {
    pub sandbox: SandboxConfig,
    pub flowd_socket: &'a Path,
    pub cache_root: &'a Path,
    pub project: &'a str,
    pub sha: &'a str,
    pub workflow_hash: &'a str,
}

impl StepRunPort for RunExecutorPort<'_> {
    fn run(&mut self, ctx: &StepContext<'_>, call: &PortCall<'_>) -> (PortReply, RunCost) {
        let step: &FlowStep = call.step;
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
                run_id: "",
            },
        );
        let reply = if out.success {
            PortReply::Finished {
                reply: String::new(),
                spend: Default::default(),
                node: None,
            }
        } else {
            PortReply::Failed {
                reason: format!(
                    "step '{}' failed (exit {:?}): {}",
                    step.id,
                    out.exit_code,
                    out.stderr.trim()
                ),
            }
        };
        (reply, out.cost)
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
    // A stopped flowd is started here, before a slot or a worktree exists.
    crate::lazy_spawn::ensure_flowd_or_refuse(request.flowd_socket, "forgectl ci-exec")?;
    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;
    let mut docker_args = Vec::new();
    if let Some(sha) = forge_git::git_rev_parse_short_in(repo, request.sha) {
        docker_args.push("-e".to_string());
        docker_args.push(format!("FORGE_GIT_COMMIT_OVERRIDE={sha}"));
    }
    let mut executor = RunExecutorPort {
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

/// What names this run in its log: the commit and the workflow text. A log
/// written for another pair is refused, never resumed.
fn identity(request: &JobWorkflowRequest<'_>) -> String {
    format!("{}:{}", request.sha, request.workflow_hash)
}

/// The graph and the scheduler state of the run in `request.run_dir`, folded
/// from its event log, for the evidence writer. Reads only. A job that was in
/// flight is counted as pending again, as a restart would count it.
pub fn load_run_state(
    request: &JobWorkflowRequest<'_>,
) -> Result<(forge_flow::JobGraph, JobRunState), String> {
    let graph = parse_job_workflow(request.text, request.workflow)?;
    let records = FileLog::new(request.run_dir.join(EVENT_LOG)).replay()?;
    let (sched, _) = replay_jobs(graph.clone(), &identity(request), &records)?;
    Ok((graph, sched.state().clone()))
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
/// have the scheduler verify it. Any failure stops the job before its steps.
fn consume_inputs(
    run_dir: &Path,
    dir: &Path,
    adm: &Admission,
    verify: &dyn Fn(&str, &str) -> Result<(), String>,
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
        verify(&b.name, &observed)?;
    }
    Ok(())
}

/// The host of job attempts: slots, workspaces, and artifacts. The steps
/// themselves go to `port`.
pub struct CiJobHost<'a> {
    request: &'a JobWorkflowRequest<'a>,
    repo: &'a str,
    port: &'a mut dyn StepRunPort,
    slot: Option<crate::slots::Slot>,
    worktree: Option<PathBuf>,
    /// The cost of every step this host ran.
    pub cost: RunCost,
    /// One entry per step this host ran, in order.
    pub steps_run: Vec<serde_json::Value>,
    /// The slot the last attempt held.
    pub last_slot: usize,
}

impl<'a> CiJobHost<'a> {
    pub fn new(
        request: &'a JobWorkflowRequest<'a>,
        repo: &'a str,
        port: &'a mut dyn StepRunPort,
    ) -> Self {
        CiJobHost {
            request,
            repo,
            port,
            slot: None,
            worktree: None,
            cost: RunCost::default(),
            steps_run: Vec::new(),
            last_slot: 0,
        }
    }
}

impl JobHost for CiJobHost<'_> {
    fn enter(
        &mut self,
        adm: &Admission,
        verify: &dyn Fn(&str, &str) -> Result<(), String>,
    ) -> Enter {
        let pess = crate::capacity::Pessimistic::default();
        let est = crate::capacity::JobEstimate::pessimistic(&pess);
        match crate::slots::acquire_with_reservation(
            self.request.slot_dir,
            self.request.slots,
            Some(&est),
        ) {
            Ok(crate::slots::Acquired::Slot(s)) => {
                self.last_slot = s.index();
                self.slot = Some(s);
            }
            Ok(crate::slots::Acquired::Busy { total }) => return Enter::Busy { total },
            Err(why) => return Enter::Error(why),
        }
        let worktree = match make_worktree(
            self.repo,
            self.request.work_root,
            &adm.workspace,
            self.request.sha,
        ) {
            Ok(w) => w,
            Err(why) => return Enter::Failed(why),
        };
        self.worktree = Some(worktree.clone());
        match consume_inputs(self.request.run_dir, &worktree, adm, verify) {
            Ok(()) => Enter::Ready,
            Err(why) => Enter::Failed(why),
        }
    }

    fn run_step(&mut self, adm: &Admission, call: &PortCall<'_>) -> PortReply {
        let Some(dir) = self.worktree.clone() else {
            return PortReply::Failed {
                reason: format!("job '{}' has no workspace", adm.job),
            };
        };
        let ctx = StepContext {
            job: &adm.job,
            attempt: adm.attempt,
            workspace_key: &adm.workspace,
            reservation_key: &adm.reservation,
            dir: &dir,
        };
        let (reply, cost) = self.port.run(&ctx, call);
        self.cost.wall_time_ms = add_known(self.cost.wall_time_ms, cost.wall_time_ms);
        self.cost.cpu_time_usec = add_known(self.cost.cpu_time_usec, cost.cpu_time_usec);
        self.cost.peak_memory_bytes =
            max_known(self.cost.peak_memory_bytes, cost.peak_memory_bytes);
        self.cost.disk_bytes = add_known(self.cost.disk_bytes, cost.disk_bytes);
        self.steps_run.push(serde_json::json!({
            "job": adm.job,
            "step": call.step.id,
            "success": matches!(reply, PortReply::Finished { .. }),
        }));
        reply
    }

    fn collect(&mut self, adm: &Admission) -> Result<Vec<(String, String)>, String> {
        let dir = self
            .worktree
            .clone()
            .ok_or_else(|| format!("job '{}' has no workspace", adm.job))?;
        let outputs = self.outputs_of(adm);
        collect_outputs(self.request.run_dir, &dir, &adm.job, &outputs)
    }

    fn leave(&mut self, _adm: &Admission) {
        if let Some(worktree) = self.worktree.take() {
            let _ = remove_worktree(self.repo, &worktree);
        }
        self.slot = None;
    }
}

impl CiJobHost<'_> {
    /// The outputs the job declares, read from the workflow the request holds.
    fn outputs_of(&self, adm: &Admission) -> Vec<String> {
        parse_job_workflow(self.request.text, self.request.workflow)
            .ok()
            .and_then(|g| g.job(&adm.job).map(|j| j.outputs.clone()))
            .unwrap_or_default()
    }
}

/// Run one job workflow with the given step port. Public so a test can inject
/// a fake.
pub fn run_job_workflow_with(
    request: &JobWorkflowRequest<'_>,
    port: &mut dyn StepRunPort,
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
    let graph = parse_job_workflow(request.text, request.workflow)?;
    // A run directory from before the event log has a state file and no log.
    // The state file is not read: the run starts over from an empty log.
    let log_path = request.run_dir.join(EVENT_LOG);
    let legacy = request.run_dir.join(LEGACY_STATE_FILE);
    if legacy.exists() && !log_path.exists() {
        std::fs::remove_file(&legacy)
            .map_err(|e| format!("cannot remove {}: {e}", legacy.display()))?;
    }
    let mut log = FileLog::new(log_path);
    let mut host = CiJobHost::new(request, repo, port);
    let ended = forge_flow::run_jobs(graph, &identity(request), &mut log, &mut host)?;
    let (sched, notes) = match ended {
        FanOutEnd::Busy { total } => return Ok(CiExecResult::Busy { total }),
        FanOutEnd::Finished { sched, notes } => (sched, notes),
    };
    let result = sched.result().expect("a finished run has a result");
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
    let notes: BTreeMap<String, String> = notes;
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
            "steps": host.steps_run,
        }),
        log: None,
        log_note: None,
        slot: host.last_slot,
        duration_secs: now_secs().saturating_sub(request.now),
        cost: host.cost,
        cleaned_up: true,
        cleanup_note: None,
    })))
}

#[cfg(test)]
mod tests {
    include!("fan_out_host_tests.rs");
}
