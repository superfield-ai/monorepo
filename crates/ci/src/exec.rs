//! Running a deterministic step, and the stateless executor `forgectl ci-exec` is.
//!
//! Two layers, deliberately separate:
//!
//! - [`RunExecutor`] is the `forgectl` half of the shared step engine. It runs
//!   `run` steps and refuses `prompt` steps, which is how the boundary in
//!   `docs/architecture.md` — "forgectl deliberately doesn't know an LLM
//!   exists" — survives both binaries sharing one engine. `workctl` calls this
//!   same executor for a run step and its own vendor for a prompt step, so it
//!   runs both kinds; the branch is in `workctl/src/flow_engine.rs`.
//! - [`ci_exec`] is the whole of one remote CI job: take a slot, check the sha
//!   out into a throwaway worktree, run the step there, write the JSONL log,
//!   put the worktree back. It reads no plan and takes no `--db`, so a machine
//!   with none of this repository's state can be dispatched to over ssh.
//!
//! ## Where confinement happens
//!
//! [`run_commands`] is the only place in this file that runs anything a step
//! author wrote, and its `sandbox` parameter is the whole of
//! `ci-runs-unconfined`: `Some(cfg)` wraps `sh -c <command>` in
//! `forge_sandbox::confine` before spawning it, `None` runs it on the host as
//! before. There is no third option and no fallback between them — a caller
//! that means to run a CI gate resolves an image and refuses (by calling
//! [`forge_sandbox::refuse_without_docker`] and checking the image is
//! non-empty) *before* reaching this function, never after, so a refusal
//! never leaves a worktree made or a log opened behind it. [`ci_exec`] does
//! exactly that refusal for its caller, `forgectl ci-exec`; `forge_workflow::run_ci`
//! does the same for `sync-all`/`run-ci`. A `None` here is reserved for a
//! `run:` step that named no image at all — [`RunExecutor::execute_supported`]
//! reads that straight off [`StepRequest::image`], which is also how a bare
//! flow `run:` step (not a CI gate) keeps running unconfined exactly as it did
//! before this feature.
//!
//! The other processes this module starts are all `git`
//! (`make_worktree`/`remove_worktree`), which are the node's own, run outside
//! whatever the step is confined in and deliberately so: the worktree has to
//! exist before the container that mounts it.

use std::path::{Path, PathBuf};
use std::time::Instant;

use forge_core::step::{StepExecutor, StepRequest};
use forge_core::SandboxConfig;
use forge_core::{FlowStep, StepConclusion, StepKind, StepOutcome};

/// How much of a run step's captured output survives into its outcome.
///
/// The outcome object is persisted on a step record and can be interpolated
/// into a later prompt, so it is bounded the same way `run_ci`'s stored
/// `ci_output` already was. The two bounds are the same number and separate
/// constants: `forge_workflow` keeps its own private `CI_OUTPUT_LIMIT` for
/// `Feature::ci_output`, and nothing here reads it. This is a bound on the
/// *outcome*, not on the capture: what a command may write into memory at all
/// is capped separately by `MAX_CAPTURED_OUTPUT_BYTES` in `forge_git::run_in`,
/// and the JSONL log records the whole of it.
pub const RUN_OUTPUT_LIMIT: usize = 4000;

/// The step id a bare `ci_command` desugars to.
pub const CI_COMMAND_STEP_ID: &str = "ci";

/// The flow name a bare `ci_command` desugars to.
pub const CI_COMMAND_FLOW_NAME: &str = "ci";

/// How many names [`ci_exec`] will try before giving up on a free worktree
/// directory. Same shape and the same reason as `MAX_RUN_ID_ATTEMPTS` in
/// `crate::log`: a collision is a real event under concurrency, and an
/// unbounded loop over it is not.
const MAX_WORKTREE_NAME_ATTEMPTS: u32 = 64;

/// Cut `s` to `max` characters, on a character boundary.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// What running a step's commands produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunCost {
    /// Monotonic elapsed time for the whole step. `None` means the step never
    /// started; completed runs always carry a value, including failed runs.
    pub wall_time_ms: Option<u64>,
    /// CPU consumed by the step's command containers, summed across them.
    pub cpu_time_usec: Option<u64>,
    /// Average simultaneous CPU occupancy in millicores (`cpu / wall`) on the
    /// node that observed this run. It is a local packing signal, not a claim
    /// that logical cores on heterogeneous processors have equal throughput.
    pub average_cpu_millicores: Option<u64>,
    /// Greatest cgroup memory peak observed across the command containers.
    pub peak_memory_bytes: Option<u64>,
    /// Allocated bytes added to the bind-mounted worktree.
    pub worktree_disk_bytes: Option<u64>,
    /// Writable-layer bytes added across the command containers.
    pub container_disk_bytes: Option<u64>,
    /// Total disk left by the run. For a confined run this is only known when
    /// both components above are known; an unconfined run has no container
    /// layer, so its worktree reading is the total.
    pub disk_bytes: Option<u64>,
}

pub struct RunOutput {
    pub success: bool,
    /// The exit status of the command that decided the outcome — the first
    /// one to fail, or the last one when they all passed. `None` when no
    /// status existed to read: see `forge_git::CmdResult::code`.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_secs: u64,
    pub cost: RunCost,
    /// The command that failed, when one did. Named because a list step's
    /// exit code on its own does not say which of five commands produced it.
    pub failed_command: Option<String>,
}

impl RunOutput {
    /// The object routing reads, and the one written into the log.
    ///
    /// `stdout` and `stderr` are truncated to [`RUN_OUTPUT_LIMIT`] here and
    /// not before. The fields on `self` are whole, which is what [`ci_exec`]
    /// writes into the JSONL log; this is the bounded copy that travels in the
    /// outcome.
    pub fn value(&self) -> serde_json::Value {
        let mut object = serde_json::json!({
            "success": self.success,
            "exit_code": self.exit_code,
            "stdout": truncate_chars(&self.stdout, RUN_OUTPUT_LIMIT),
            "stderr": truncate_chars(&self.stderr, RUN_OUTPUT_LIMIT),
            "duration": self.duration_secs,
            "cost": self.cost,
        });
        if let Some(command) = &self.failed_command {
            object["failed_command"] = serde_json::json!(command);
        }
        object
    }

    pub fn outcome(&self) -> StepOutcome {
        StepOutcome::run(self.value())
    }

    pub fn conclusion(&self) -> StepConclusion {
        if self.success {
            StepConclusion::Success
        } else {
            StepConclusion::Failure
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// What [`run_commands`] spawned on this thread. Test builds only.
///
/// A route cannot be read off a result. `run_ci_script_in` used to call
/// `sh -c` itself, and the desugared one-step run flow it goes through now
/// reaches the same `sh -c` with the same string in the same directory — so a
/// test comparing the two verdicts passes just as well with the desugar
/// deleted, which is what a reviewer showed by deleting it. This is the
/// mechanism such a test can assert on instead: the commands [`run_commands`]
/// actually started. Thread-local because `cargo test` runs tests in parallel
/// threads and each must see only its own spawns; `#[cfg(test)]` because
/// nothing outside this crate's own tests has any business reading it.
#[cfg(test)]
pub mod spawned {
    use std::cell::RefCell;

    thread_local! {
        static COMMANDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(command: &str) {
        COMMANDS.with(|c| c.borrow_mut().push(command.to_string()));
    }

    /// Everything spawned on this thread since the last call, and clears it.
    pub fn take() -> Vec<String> {
        COMMANDS.with(|c| std::mem::take(&mut *c.borrow_mut()))
    }
}

/// Run `commands` in order in `dir`, stopping at the first failure.
///
/// Fail-fast and sequential is the contract a `run:` list carries: the list
/// exists so an Actions job whose every step is a `run:` collapses into one
/// flow step, and there each command only runs because the one before it
/// passed. Output accumulates across commands so a failure is readable
/// together with whatever set it up.
///
/// `sandbox` decides whether a command reaches the host directly or a
/// container — see "Where confinement happens" above. It is never resolved or
/// refused *in* this function: by the time a caller passes `Some(cfg)`, the
/// image is already known non-empty and Docker is already known to answer,
/// because [`ci_exec`] and `forge_workflow::run_ci` check both before a
/// worktree exists or a log is opened. This function's job is narrower —
/// build the argv and run it — precisely so it has no fallback branch of its
/// own to get wrong.
pub fn run_commands(
    commands: &[String],
    dir: Option<&Path>,
    sandbox: Option<&SandboxConfig>,
) -> RunOutput {
    run_commands_env(commands, dir, sandbox, &[])
}

/// [`run_commands`], plus extra environment variables set on every command it
/// runs — the one caller that needs this is `forge_ci::run_ci_script_in`,
/// telling the `ci_command` where to write `FORGECTL_CI_REPORT`. Kept as a
/// separate function rather than a new required parameter on
/// [`run_commands`] so [`RunExecutor::run_full`] and every plain `run:` flow
/// step it serves — none of which know anything about a CI report — stay at
/// the call shape they had before this existed.
pub fn run_commands_env(
    commands: &[String],
    dir: Option<&Path>,
    sandbox: Option<&SandboxConfig>,
    extra_env: &[(String, String)],
) -> RunOutput {
    let started = now_secs();
    let mut stdout = String::new();
    let mut stderr = String::new();
    let effective_dir = effective_workdir(dir);
    let excluded_paths: Vec<PathBuf> = extra_env
        .iter()
        .filter(|(key, _)| key == crate::CI_REPORT_ENV)
        .map(|(_, value)| PathBuf::from(value))
        .collect();
    let worktree_before = effective_dir
        .as_deref()
        .and_then(|path| allocated_size(path, &excluded_paths));
    // Disk discovery is accounting overhead rather than time the CI slot was
    // occupied by execution. Start after the baseline walk; finish_cost takes
    // the endpoint before its matching final walk.
    let monotonic_started = Instant::now();
    let mut container_cost = ContainerCost {
        cpu_time_usec: Some(0),
        peak_memory_bytes: Some(0),
        disk_bytes: Some(0),
        cleaned_up: None,
    };

    if commands.is_empty() {
        return RunOutput {
            success: false,
            exit_code: None,
            stdout,
            stderr: "run step has no commands".to_string(),
            duration_secs: 0,
            cost: RunCost::default(),
            failed_command: None,
        };
    }

    for command in commands {
        // The one place this module starts a process, and so the one place a
        // container wrapper belongs.
        #[cfg(test)]
        spawned::note(command);
        let (result, command_cost) = match sandbox {
            Some(cfg) => run_confined(cfg, effective_dir.as_deref(), command, extra_env),
            None => (
                forge_git::run_in_env(
                    "sh",
                    &["-c", command],
                    effective_dir.as_deref().and_then(|d| d.to_str()),
                    extra_env,
                ),
                ContainerCost::default(),
            ),
        };
        container_cost.cpu_time_usec =
            add_known(container_cost.cpu_time_usec, command_cost.cpu_time_usec);
        container_cost.peak_memory_bytes = max_known(
            container_cost.peak_memory_bytes,
            command_cost.peak_memory_bytes,
        );
        container_cost.disk_bytes = add_known(container_cost.disk_bytes, command_cost.disk_bytes);
        stdout.push_str(&result.stdout);
        stderr.push_str(&result.stderr);
        if !result.exit_ok {
            let cost = finish_cost(
                monotonic_started,
                effective_dir.as_deref(),
                worktree_before,
                &excluded_paths,
                sandbox.is_some(),
                &container_cost,
            );
            return RunOutput {
                success: false,
                exit_code: result.code,
                stdout,
                stderr,
                duration_secs: now_secs().saturating_sub(started),
                cost,
                failed_command: Some(command.clone()),
            };
        }
    }

    let cost = finish_cost(
        monotonic_started,
        effective_dir.as_deref(),
        worktree_before,
        &excluded_paths,
        sandbox.is_some(),
        &container_cost,
    );
    RunOutput {
        success: true,
        exit_code: Some(0),
        stdout,
        stderr,
        duration_secs: now_secs().saturating_sub(started),
        cost,
        failed_command: None,
    }
}

fn effective_workdir(dir: Option<&Path>) -> Option<PathBuf> {
    dir.map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
}

fn add_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    Some(total?.saturating_add(value?))
}

fn max_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    Some(total?.max(value?))
}

fn finish_cost(
    started: Instant,
    dir: Option<&Path>,
    worktree_before: Option<u64>,
    excluded_paths: &[PathBuf],
    confined: bool,
    container_cost: &ContainerCost,
) -> RunCost {
    let wall_time_ms = u64::try_from(started.elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let worktree_disk_bytes = match (
        worktree_before,
        dir.and_then(|path| allocated_size(path, excluded_paths)),
    ) {
        (Some(before), Some(after)) => Some(after.saturating_sub(before)),
        _ => None,
    };
    let disk_bytes = if confined {
        match (worktree_disk_bytes, container_cost.disk_bytes) {
            (Some(worktree), Some(container)) => Some(worktree.saturating_add(container)),
            _ => None,
        }
    } else {
        worktree_disk_bytes
    };
    let average_cpu_millicores = container_cost.cpu_time_usec.map(|cpu| cpu / wall_time_ms);
    RunCost {
        wall_time_ms: Some(wall_time_ms),
        cpu_time_usec: confined.then_some(container_cost.cpu_time_usec).flatten(),
        average_cpu_millicores: confined.then_some(average_cpu_millicores).flatten(),
        peak_memory_bytes: confined
            .then_some(container_cost.peak_memory_bytes)
            .flatten(),
        worktree_disk_bytes,
        container_disk_bytes: confined.then_some(container_cost.disk_bytes).flatten(),
        disk_bytes,
    }
}

/// Allocated bytes below `path`, without following symlinks. This is the
/// worktree half of disk-left-behind; cgroup accounting has no filesystem
/// counter, and the bind mount is the only persistent filesystem a confined
/// command can change.
fn allocated_size(path: &Path, excluded_paths: &[PathBuf]) -> Option<u64> {
    fn visit(path: &Path, excluded_paths: &[PathBuf], total: &mut u64) -> std::io::Result<()> {
        if excluded_paths.iter().any(|excluded| excluded == path) {
            return Ok(());
        }
        let metadata = std::fs::symlink_metadata(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            *total = total.saturating_add(metadata.blocks().saturating_mul(512));
        }
        #[cfg(not(unix))]
        {
            *total = total.saturating_add(metadata.len());
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                visit(&entry.path(), excluded_paths, total)?;
            }
        }
        Ok(())
    }

    let mut total = 0_u64;
    visit(path, excluded_paths, &mut total).ok()?;
    Some(total)
}

#[derive(Debug, Default)]
struct ContainerCost {
    cpu_time_usec: Option<u64>,
    peak_memory_bytes: Option<u64>,
    disk_bytes: Option<u64>,
    cleaned_up: Option<bool>,
}

fn unique_cost_path(dir: &Path, kind: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(
        ".forgectl-cost-{}-{}-{}",
        kind,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

const COST_CONTAINER_LABEL: &str = "forgectl.cost.run";

fn container_ids(label_filter: &str, status: Option<&str>) -> Vec<String> {
    let status_filter = status.map(|value| format!("status={}", value));
    let mut args = vec!["ps", "-aq", "--filter", label_filter];
    if let Some(filter) = status_filter.as_deref() {
        args.extend(["--filter", filter]);
    }
    let listed = forge_git::run_in("docker", &args, None);
    if !listed.exit_ok {
        return Vec::new();
    }
    listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

fn remove_container(container_id: &str) -> Result<(), String> {
    let removed = forge_git::run_in("docker", &["rm", "-f", container_id], None);
    if removed.exit_ok {
        Ok(())
    } else {
        Err(format!(
            "could not remove retained CI container {}: {}",
            container_id,
            removed.stderr.trim()
        ))
    }
}

/// Reap stopped accounting containers left by an interrupted or failed
/// earlier caller. Active containers are never touched because another CI
/// slot may own them.
fn sweep_stopped_cost_containers() {
    for container_id in container_ids(&format!("label={}", COST_CONTAINER_LABEL), Some("exited")) {
        let _ = remove_container(&container_id);
    }
}

fn read_container_cost(path: &Path) -> ContainerCost {
    let Ok(text) = std::fs::read_to_string(path) else {
        return ContainerCost::default();
    };
    let field = |name: &str| -> Option<u64> {
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("{}=", name)))?
            .parse()
            .ok()
    };
    ContainerCost {
        cpu_time_usec: field("cpu_usage_usec"),
        peak_memory_bytes: field("peak_memory_bytes"),
        disk_bytes: None,
        cleaned_up: None,
    }
}

const COST_WRAPPER: &str = r#"
read_cpu_usec() {
    if [ -r /sys/fs/cgroup/cpu.stat ]; then
        while read key value rest; do
            if [ "$key" = usage_usec ]; then printf '%s' "$value"; return; fi
        done < /sys/fs/cgroup/cpu.stat
    elif [ -r /sys/fs/cgroup/cpuacct/cpuacct.usage ]; then
        value=$(cat /sys/fs/cgroup/cpuacct/cpuacct.usage 2>/dev/null) || return
        printf '%s' "$((value / 1000))"
    elif [ -r /sys/fs/cgroup/cpu,cpuacct/cpuacct.usage ]; then
        value=$(cat /sys/fs/cgroup/cpu,cpuacct/cpuacct.usage 2>/dev/null) || return
        printf '%s' "$((value / 1000))"
    fi
}
read_memory_peak() {
    if [ -r /sys/fs/cgroup/memory.peak ]; then
        cat /sys/fs/cgroup/memory.peak 2>/dev/null
    elif [ -r /sys/fs/cgroup/memory/memory.max_usage_in_bytes ]; then
        cat /sys/fs/cgroup/memory/memory.max_usage_in_bytes 2>/dev/null
    fi
}
sh -c "$1"
status=$?
cpu_usage=$(read_cpu_usec)
peak_memory=$(read_memory_peak)
{
    printf 'cpu_usage_usec=%s\n' "$cpu_usage"
    printf 'peak_memory_bytes=%s\n' "$peak_memory"
} > "$2" 2>/dev/null
exit "$status"
"#;

/// Run one `sh -c <command>` inside `cfg`'s container, mounting exactly `dir`
/// (or the process's own working directory when `dir` is `None`) read-write
/// at the same absolute path — the one bind mount criterion 4 asks for: no
/// plan store, no host state dir, no sibling worktree, because none of them
/// is in `volumes`.
///
/// `extra_env` is forwarded as literal `-e NAME=value` flags, not names added
/// to `cfg.env` — `cfg.env` forwards the *host's* value for a name at
/// `docker run` time (the secret-handling contract `docker_argv` documents),
/// which is the wrong mechanism for a value this function already knows and
/// which is not a secret (a report path). Appended to a cloned `docker_args`
/// so it goes in before the image, same as every other CI-container flag.
fn run_confined(
    cfg: &SandboxConfig,
    dir: Option<&Path>,
    command: &str,
    extra_env: &[(String, String)],
) -> (forge_git::CmdResult, ContainerCost) {
    let workdir = match dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    {
        Some(w) => w,
        None => {
            return (
                forge_git::CmdResult {
                    exit_ok: false,
                    stdout: String::new(),
                    stderr: "cannot confine a command with no working directory to mount"
                        .to_string(),
                    code: None,
                },
                ContainerCost::default(),
            )
        }
    };
    let workdir_str = workdir.display().to_string();
    let volumes = vec![format!("{}:{}", workdir_str, workdir_str)];
    let report_path = unique_cost_path(&workdir, "report");
    let _ = std::fs::remove_file(&report_path);
    let token = report_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    let run_label = format!("{}={}", COST_CONTAINER_LABEL, token);
    let args = vec![
        "-c".to_string(),
        COST_WRAPPER.to_string(),
        "forgectl-cost".to_string(),
        command.to_string(),
        report_path.display().to_string(),
    ];
    let cfg = if extra_env.is_empty() {
        std::borrow::Cow::Borrowed(cfg)
    } else {
        let mut with_env = cfg.clone();
        for (key, value) in extra_env {
            with_env.docker_args.push("-e".to_string());
            with_env.docker_args.push(format!("{}={}", key, value));
        }
        std::borrow::Cow::Owned(with_env)
    };
    sweep_stopped_cost_containers();
    match forge_sandbox::confine_retained(&cfg, &workdir, &volumes, &run_label, "sh", &args) {
        Ok((program, argv)) => {
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let mut result = forge_git::run_in(&program, &argv_refs, None);
            let mut cost = read_container_cost(&report_path);
            let ids = container_ids(&format!("label={}", run_label), None);
            if let Some(container_id) = ids.first() {
                let inspected = forge_git::run_in(
                    "docker",
                    &["inspect", "--size", "--format", "{{.SizeRw}}", container_id],
                    None,
                );
                if inspected.exit_ok {
                    cost.disk_bytes = inspected.stdout.trim().parse().ok();
                }
                match remove_container(container_id) {
                    Ok(()) => cost.cleaned_up = Some(true),
                    Err(why) => {
                        cost.cleaned_up = Some(false);
                        if !result.stderr.is_empty() && !result.stderr.ends_with('\n') {
                            result.stderr.push('\n');
                        }
                        result.stderr.push_str(&format!("warning: {}\n", why));
                    }
                }
            } else if result.exit_ok {
                cost.cleaned_up = Some(false);
                result.stderr.push_str(
                    "warning: retained CI container could not be found for disk accounting\n",
                );
            }
            let _ = std::fs::remove_file(&report_path);
            (result, cost)
        }
        // Defensive: real callers resolve the image and check Docker before
        // ever passing `Some(cfg)`, so this is not the refusal path a bare
        // host without Docker takes (that refusal happens above this
        // function and never reaches here at all). It exists so a config
        // built by hand with an empty image fails loudly rather than as
        // `docker run ... "" {cmd}`.
        Err(why) => {
            let _ = std::fs::remove_file(&report_path);
            (
                forge_git::CmdResult {
                    exit_ok: false,
                    stdout: String::new(),
                    stderr: why,
                    code: None,
                },
                ContainerCost::default(),
            )
        }
    }
}

/// `forgectl`'s step executor: deterministic steps only.
pub struct RunExecutor;

impl StepExecutor for RunExecutor {
    fn executor_name(&self) -> &str {
        "forgectl"
    }

    fn supports(&self, kind: StepKind) -> bool {
        matches!(kind, StepKind::Run)
    }

    fn refusal(&self, kind: StepKind) -> String {
        format!(
            "forgectl does not execute {kind} steps \u{2014} it runs `run:` steps and nothing \
             else. Inference is workctl's, one layer up; see \"What forgectl does not do\" in \
             AGENTS.md."
        )
    }

    fn execute_supported(&self, request: &StepRequest<'_>) -> Result<StepOutcome, String> {
        // `request.image` is the field `ci-exec` has carried since before this
        // feature existed, specified for exactly this ("the confinement
        // feature will wrap the spawn in") and consumed by nothing until now.
        // A bare `run:` step in a flow that named no image keeps running
        // unconfined, exactly as it did before — this only changes behaviour
        // for a caller that opted in by naming one.
        let sandbox = request.image.map(|image| SandboxConfig {
            image: image.to_string(),
            ..SandboxConfig::default()
        });
        Ok(self
            .run_full(request.step, request.dir, sandbox.as_ref())
            .outcome())
    }
}

impl RunExecutor {
    /// The step's commands and everything they printed, before the outcome
    /// bound is applied.
    ///
    /// The two callers want different halves of the same run: a flow wants the
    /// bounded outcome object, and `run_ci` wants the whole of stdout to write
    /// into its log. Both go through here so there is one place a run step is
    /// executed. `sandbox` is [`run_commands`]'s parameter of the same name,
    /// unchanged.
    pub fn run_full(
        &self,
        step: &FlowStep,
        dir: Option<&Path>,
        sandbox: Option<&SandboxConfig>,
    ) -> RunOutput {
        self.run_full_env(step, dir, sandbox, &[])
    }

    /// [`run_full`](Self::run_full), plus extra environment variables set on
    /// the command — see [`run_commands_env`].
    pub fn run_full_env(
        &self,
        step: &FlowStep,
        dir: Option<&Path>,
        sandbox: Option<&SandboxConfig>,
        extra_env: &[(String, String)],
    ) -> RunOutput {
        let mut env: Vec<(String, String)> = step
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.extend_from_slice(extra_env);
        let commands = step
            .run
            .iter()
            .map(|command| command_for_step(step, command))
            .collect::<Vec<_>>();
        let working_dir = step.working_directory.as_ref().map(|path| match dir {
            Some(root) if std::path::Path::new(path).is_relative() => root.join(path),
            _ => std::path::PathBuf::from(path),
        });
        // A step-level `container:` is the more specific declaration, so it
        // deliberately overrides the workflow/CI image instead of vanishing
        // whenever the project configured a default sandbox.
        let step_sandbox = sandbox_for_step(step, sandbox);
        run_commands_env(
            &commands,
            working_dir.as_deref().or(dir),
            step_sandbox.as_ref(),
            &env,
        )
    }
}

fn sandbox_for_step(step: &FlowStep, sandbox: Option<&SandboxConfig>) -> Option<SandboxConfig> {
    step.container
        .as_ref()
        .map(|image| SandboxConfig {
            image: image.clone(),
            ..SandboxConfig::default()
        })
        .or_else(|| sandbox.cloned())
}

fn command_for_step(step: &FlowStep, command: &str) -> String {
    let shell = step.shell.as_deref().unwrap_or("sh");
    let script = format!("{shell} -c {}", shell_quote(command));
    match step.timeout_minutes {
        Some(minutes) => format!("timeout {}s {script}", minutes.saturating_mul(60)),
        None if step.shell.is_some() => script,
        None => command.to_string(),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// --- ci_command, desugared ---

/// The one-step run flow a bare `ci_command` means.
///
/// The compatibility guarantee: a project that has only ever configured
/// `ci_command: cargo test` is, from here on, a project with a one-step flow
/// whose single `run:` is that string. Nothing in its configuration changes
/// and the verdict is the same one — the command still reaches
/// `sh -c` through [`run_commands`], which is the same call `run_ci_script_in`
/// made directly before this existed.
pub fn ci_command_flow(command: &str) -> forge_flow::Flow {
    forge_flow::Flow {
        name: CI_COMMAND_FLOW_NAME.to_string(),
        steps: vec![forge_flow::FlowStep {
            id: CI_COMMAND_STEP_ID.to_string(),
            prompt: String::new(),
            expect: forge_flow::FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec![command.to_string()],
            needs: Vec::new(),
            runs_on: Vec::new(),
            env: std::collections::BTreeMap::new(),
            working_directory: None,
            shell: None,
            timeout_minutes: None,
            container: None,
        }],
        vendor: None,
        triggers: Vec::new(),
    }
}

/// The single step of [`ci_command_flow`], as the engine's step type.
pub fn ci_command_step(command: &str) -> FlowStep {
    ci_command_flow(command)
        .steps
        .into_iter()
        .next()
        .expect("ci_command_flow builds exactly one step")
        .into()
}

/// Canonical identity of the execution inputs a cost sample belongs to.
/// Empty environment/arguments deliberately hash to the serialized step
/// alone, matching queued jobs. Local `run-ci` appends its configured env
/// names and Docker arguments so two executions with different inputs do not
/// share an estimate merely because their shell text matches.
pub fn cost_workflow_hash(
    step: &FlowStep,
    env_names: &[String],
    docker_args: &[String],
) -> Result<String, String> {
    let mut encoded =
        serde_json::to_vec(step).map_err(|e| format!("cannot hash the step definition: {}", e))?;
    if !env_names.is_empty() || !docker_args.is_empty() {
        encoded.push(0);
        for name in env_names {
            encoded.extend(name.as_bytes());
            encoded.push(0);
        }
        encoded.push(0);
        for arg in docker_args {
            encoded.extend(arg.as_bytes());
            encoded.push(0);
        }
    }
    Ok(forge_core::config::fnv1a_hex(&encoded))
}

/// Read one step out of a flow definition.
///
/// `ci-exec` is handed a step, and the way to write one down is the flow YAML
/// this project already parses — so the file is a flow and this takes its only
/// step. More than one is refused rather than silently reduced: a caller who
/// passed a whole workflow expecting all of it to run must be told that is not
/// what happened.
#[derive(Debug)]
pub struct ParsedStep {
    pub workflow: String,
    pub workflow_hash: String,
    pub step: FlowStep,
}

pub fn parse_step_yaml(yaml_text: &str) -> Result<ParsedStep, String> {
    let flow = forge_flow::parse_flow_yaml(yaml_text)?;
    if flow.steps.len() != 1 {
        return Err(format!(
            "ci-exec runs one step, and this definition has {}",
            flow.steps.len()
        ));
    }
    let workflow = flow.name;
    let step: FlowStep = flow.steps.into_iter().next().unwrap().into();
    let workflow_hash = cost_workflow_hash(&step, &[], &[])?;
    Ok(ParsedStep {
        workflow,
        workflow_hash,
        step,
    })
}

// --- the stateless executor ---

/// Everything one `ci-exec` invocation is given.
///
/// No database, no feature id, no plan path: the whole point is that a node
/// can answer this without holding any of the plan. What it does need are
/// directories to write in, and those are handed in rather than discovered, so
/// a caller over ssh can put them wherever that node keeps scratch.
pub struct CiExec<'a> {
    /// The repository to make the worktree from.
    pub repo: &'a Path,
    pub sha: &'a str,
    pub workflow: &'a str,
    pub workflow_hash: &'a str,
    pub step: &'a FlowStep,
    pub image: Option<&'a str>,
    pub log_root: &'a Path,
    pub work_root: &'a Path,
    pub slot_dir: &'a Path,
    pub slots: usize,
    /// Unix seconds; the run's log partition follows from it.
    pub now: u64,
}

/// What one `ci-exec` invocation produced.
#[derive(Debug)]
pub struct CiExecReport {
    pub conclusion: StepConclusion,
    pub exit_code: Option<i32>,
    pub outcome: serde_json::Value,
    /// The JSONL log, when one could be written. A log that could not be
    /// written is reported in `log_note` and does not fail the run — the
    /// verdict matters more than the record of it, which is the rule `run_ci`
    /// already follows.
    pub log: Option<PathBuf>,
    pub log_note: Option<String>,
    pub slot: usize,
    pub duration_secs: u64,
    pub cost: RunCost,
    /// Whether the throwaway worktree is gone again. False means it is named
    /// in `cleanup_note` and still on disk.
    pub cleaned_up: bool,
    pub cleanup_note: Option<String>,
}

impl CiExecReport {
    /// The one word a caller over ssh reads off stdout.
    pub fn conclusion_label(&self) -> &'static str {
        if self.conclusion.is_success() {
            "success"
        } else {
            "failure"
        }
    }
}

/// The two things asking a node to run a step can produce.
#[derive(Debug)]
pub enum CiExecResult {
    Ran(Box<CiExecReport>),
    /// Every slot is taken. Immediately, and with nothing done: no worktree
    /// was made and no log was written, so the caller is free to ask another
    /// node.
    Busy {
        total: usize,
    },
}

/// Run one step at one sha on this node, holding no plan state at all.
pub fn ci_exec(request: &CiExec<'_>) -> Result<CiExecResult, String> {
    let executor = RunExecutor;
    // First, and before a slot or a worktree or a log: a refused step must
    // cost the node nothing. `supports` and `refusal` are the same pair
    // `StepExecutor::execute` consults, so a step definition refused here and
    // the same step refused inside a flow give the caller one message rather
    // than two wordings of it.
    let kind = request.step.kind();
    if !executor.supports(kind) {
        return Err(executor.refusal(kind));
    }
    // Same reasoning, for the same guard order: an unconfined CI run is not a
    // cheaper failure than a refused one, so this is checked before a slot, a
    // worktree or a log exists too. `ci-exec` is deliberately stateless and
    // holds no configuration to fall back to (`CiExec` takes every path and
    // setting explicitly — see the struct doc above) — `--image` is the only
    // source (`grep -n 'args.image' src/lib.rs`: passed straight through, no
    // `effective_ci_image` in between), unlike `forge_workflow::run_ci`,
    // which does fall back to `sandbox.image` because it holds a resolved
    // `Config`.
    let image_spec = match request.image.filter(|i| !i.is_empty()) {
        Some(image) => image,
        None => {
            return Err(
                "ci-exec has no image to confine the step in \u{2014} pass --image (see \
                 docs/technical/universal-isolation.md: there is no unconfined fallback)"
                    .to_string(),
            )
        }
    };
    forge_sandbox::refuse_without_docker()?;
    let image = forge_sandbox::resolve_image(image_spec)?;
    let sandbox = SandboxConfig {
        image: image.clone(),
        ..SandboxConfig::default()
    };

    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;

    let pess = crate::capacity::Pessimistic::default();
    let est = crate::capacity::JobEstimate::pessimistic(&pess);
    // Local admission is authoritative: even a step placed by the fleet is
    // still checked here, so a stale view can delay but never oversubscribe.
    {
        let disk_dir = request
            .slot_dir
            .parent()
            .unwrap_or(request.slot_dir)
            .join("capacity")
            .join("disk");
        let raw = crate::capacity::observe_raw(request.work_root, request.work_root);
        let usable = crate::capacity::usable_from_raw(&raw, &crate::capacity::Headroom::default());
        let reserved = crate::capacity::current_reserved(request.slot_dir, &disk_dir);
        crate::capacity::can_admit(&est, &usable, &reserved)?;
    }
    let slot = match crate::slots::acquire_with_reservation(
        request.slot_dir,
        request.slots,
        Some(&est),
    )? {
        crate::slots::Acquired::Slot(slot) => slot,
        crate::slots::Acquired::Busy { total } => return Ok(CiExecResult::Busy { total }),
    };

    let slot_index = slot.index();
    // `?` here drops `slot` on the way out, so a node that could not check the
    // sha out does not leave a slot held for the life of the process.
    let worktree = make_worktree(repo, request.work_root, &request.step.id, request.sha)?;

    let (log, log_note) =
        match crate::log::RunLog::open(request.log_root, &request.step.id, request.now) {
            Ok(log) => {
                // Written before the command is spawned, so a run killed
                // halfway still leaves a record of what was attempted.
                let _ = log.event(
                    "run_start",
                    request.now,
                    serde_json::json!({
                        "sha": request.sha,
                        "workflow": request.workflow,
                        "workflow_hash": request.workflow_hash,
                        "step": request.step.id,
                        "image": image,
                        "commands": request.step.run,
                        "slot": slot_index,
                        "worktree": worktree.to_string_lossy(),
                    }),
                );
                (Some(log), None)
            }
            Err(why) => (None, Some(format!("log unwritten: {}", why))),
        };

    let output = executor.run_full(request.step, Some(&worktree), Some(&sandbox));
    let ended = now_secs();

    let mut log_note = log_note;
    if let Some(log) = &log {
        let mut trouble: Vec<String> = Vec::new();
        let mut note = |result: Result<(), String>| {
            if let Err(why) = result {
                trouble.push(why);
            }
        };
        // `output.stdout`, not the outcome's copy of it: the outcome is bounded
        // to `RUN_OUTPUT_LIMIT` because it travels into a later prompt, and the
        // log is the place the whole of what the command printed survives.
        note(log.output("stdout", ended, &output.stdout));
        note(log.output("stderr", ended, &output.stderr));
        note(log.event(
            "run_end",
            ended,
            serde_json::json!({
                "conclusion": if output.success { "success" } else { "failure" },
                "exit_code": output.exit_code,
                "failed_command": output.failed_command,
                "duration_secs": ended.saturating_sub(request.now),
            }),
        ));
        note(log.cost(
            ended,
            &crate::log::CostSample {
                format_version: crate::log::COST_FORMAT_VERSION,
                key: crate::log::CostKey {
                    workflow: request.workflow.to_string(),
                    workflow_hash: request.workflow_hash.to_string(),
                    step: request.step.id.clone(),
                    image: image.clone(),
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
            log_note = Some(format!("log incomplete: {}", why));
        }
    }

    // Before the slot is given back, so the node never reports a free slot
    // whose worktree is still on disk.
    let (cleaned_up, cleanup_note) = remove_worktree(repo, &worktree);
    drop(slot);

    Ok(CiExecResult::Ran(Box::new(CiExecReport {
        conclusion: output.conclusion(),
        exit_code: output.exit_code,
        outcome: output.value(),
        log: log.as_ref().map(|l| l.path().to_path_buf()),
        log_note,
        slot: slot_index,
        duration_secs: ended.saturating_sub(request.now),
        cost: output.cost,
        cleaned_up,
        cleanup_note,
    })))
}

/// Check `sha` out into a throwaway worktree under `work_root`.
///
/// The name carries the step and the sha so a directory left behind by a
/// killed run says what it was, and a counter so two runs of one step at one
/// sha cannot collide. `git worktree add` refuses a path that already exists,
/// which is what makes the counter a claim rather than a guess.
fn make_worktree(
    repo: &str,
    work_root: &Path,
    step_id: &str,
    sha: &str,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(work_root)
        .map_err(|e| format!("cannot create {}: {}", work_root.display(), e))?;
    let short: String = sha.chars().take(12).collect();
    let slug: String = step_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut last = String::new();
    for attempt in 1..=MAX_WORKTREE_NAME_ATTEMPTS {
        let name = if attempt == 1 {
            format!("{}-{}", slug, short)
        } else {
            format!("{}-{}-{}", slug, short, attempt)
        };
        let path = work_root.join(&name);
        if path.exists() {
            continue;
        }
        let added = forge_git::git_worktree_add_detached_in(
            repo,
            path.to_str()
                .ok_or_else(|| format!("worktree path is not utf-8: {}", path.display()))?,
            sha,
        );
        if added.exit_ok {
            return Ok(path);
        }
        last = added.stderr.trim().to_string();
        // Only a name somebody else took between the `exists` check and here
        // is worth another attempt. Every other refusal — an unknown sha, an
        // unwritable `work_root`, a repository that is not one — says the same
        // thing 64 times, and 64 `git worktree add` invocations is a long way
        // to travel to repeat an answer already given.
        if !last.contains("already exists") {
            break;
        }
    }
    Err(format!(
        "cannot check {} out of {}: {}",
        sha,
        repo,
        if last.is_empty() {
            "no free worktree name".to_string()
        } else {
            last
        }
    ))
}

/// Put the worktree back. Reports rather than fails: the verdict is already
/// known, and a node that could not tidy up must still answer.
fn remove_worktree(repo: &str, path: &Path) -> (bool, Option<String>) {
    let Some(text) = path.to_str() else {
        return (
            false,
            Some(format!("path is not utf-8: {}", path.display())),
        );
    };
    if forge_git::git_worktree_remove_in(repo, text) {
        forge_git::git_worktree_prune_in(repo);
        return (true, None);
    }
    // git refused — take the directory out from under it and let prune settle
    // the administrative record, which is the state `git worktree prune`
    // exists for.
    let removed = std::fs::remove_dir_all(path).is_ok();
    forge_git::git_worktree_prune_in(repo);
    if removed && !path.exists() {
        (true, Some(format!("removed {} by hand", path.display())))
    } else {
        (false, Some(format!("worktree left at {}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::FlowExpect;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-exec-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_step(id: &str, commands: &[&str]) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: String::new(),
            expect: FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: commands.iter().map(|c| c.to_string()).collect(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    fn prompt_step(id: &str) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: "what broke?".to_string(),
            expect: FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn actions_run_options_reach_the_command_executor() {
        let root = scratch("actions-run-options");
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let mut step = run_step("options", &["printf '%s:%s' \"$MARK\" \"$0\""]);
        step.env.insert("MARK".to_string(), "present".to_string());
        step.working_directory = Some("child".to_string());
        step.shell = Some("bash".to_string());
        let output = RunExecutor.run_full(&step, Some(&root), None);
        assert!(output.success, "{}", output.stderr);
        assert_eq!(output.stdout, "present:bash");
        assert!(command_for_step(
            &FlowStep {
                timeout_minutes: Some(2),
                ..step
            },
            "true"
        )
        .starts_with("timeout 120s bash -c"));
    }

    #[test]
    fn a_step_container_overrides_the_configured_ci_image() {
        let mut step = run_step("container", &["true"]);
        step.container = Some("step-image:1".to_string());
        let configured = SandboxConfig {
            image: "project-image:1".to_string(),
            ..SandboxConfig::default()
        };
        assert_eq!(
            sandbox_for_step(&step, Some(&configured)).unwrap().image,
            "step-image:1"
        );
    }

    /// A one-commit repository, so the worktree tests have a sha to check out.
    struct Repo {
        dir: PathBuf,
    }

    impl Repo {
        fn new(name: &str) -> Repo {
            let dir = scratch(name).join("repo");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.to_str().unwrap();
            for args in [
                vec!["init", "-q", "."],
                vec!["config", "user.email", "t@example.invalid"],
                vec!["config", "user.name", "t"],
            ] {
                let r = forge_git::run_in("git", &args, Some(path));
                assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
            }
            std::fs::write(dir.join("marker.txt"), "in the tree\n").unwrap();
            for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
                let r = forge_git::run_in("git", &args, Some(path));
                assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
            }
            Repo { dir }
        }

        fn head(&self) -> String {
            forge_git::run_in(
                "git",
                &["rev-parse", "HEAD"],
                Some(self.dir.to_str().unwrap()),
            )
            .stdout
            .trim()
            .to_string()
        }

        fn scratch_root(&self) -> PathBuf {
            self.dir.parent().unwrap().to_path_buf()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.scratch_root());
        }
    }

    // --- the outcome a run step produces ---

    /// Test-plan item 1: the outcome carries the exit code, whether it
    /// succeeded, and the captured output within the existing bound.
    ///
    /// Two phases so the bound is proved rather than assumed: the whole of
    /// what the command printed is on the `RunOutput`, and only the outcome
    /// object — the copy that travels into a later prompt — is cut.
    #[test]
    fn a_run_outcome_carries_exit_code_success_and_bounded_output() {
        let ok = run_commands(&["echo hello".to_string()], None, None);
        assert!(ok.success);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.stdout.contains("hello"), "{:?}", ok.stdout);
        assert_eq!(ok.value()["success"], serde_json::json!(true));
        assert_eq!(ok.value()["exit_code"], serde_json::json!(0));

        let bad = run_commands(&["exit 3".to_string()], None, None);
        assert!(!bad.success);
        assert_eq!(bad.exit_code, Some(3));
        assert_eq!(bad.value()["exit_code"], serde_json::json!(3));
        assert_eq!(bad.value()["success"], serde_json::json!(false));

        let big = run_commands(
            &[format!("printf 'x%.0s' $(seq 1 {})", RUN_OUTPUT_LIMIT * 2)],
            None,
            None,
        );
        assert!(big.success, "{:?}", big.stderr);
        assert_eq!(
            big.stdout.chars().count(),
            RUN_OUTPUT_LIMIT * 2,
            "the capture itself is not what the outcome bound cuts"
        );
        assert_eq!(
            big.value()["stdout"].as_str().unwrap().chars().count(),
            RUN_OUTPUT_LIMIT,
            "the outcome object is bounded, because it travels into a prompt"
        );
    }

    /// Sequential and fail-fast, which is the whole of what a `run:` list
    /// promises. The marker files are how the test can tell "did not run" from
    /// "ran and printed nothing".
    #[test]
    fn commands_run_in_order_and_stop_at_the_first_failure() {
        let dir = scratch("fail-fast");
        let output = run_commands(
            &[
                "touch one".to_string(),
                "exit 7".to_string(),
                "touch three".to_string(),
            ],
            Some(&dir),
            None,
        );
        assert!(!output.success);
        assert_eq!(output.exit_code, Some(7));
        assert_eq!(output.failed_command.as_deref(), Some("exit 7"));
        assert!(dir.join("one").exists(), "the first command runs");
        assert!(
            !dir.join("three").exists(),
            "nothing after the failure runs"
        );

        // And with nothing failing, every command runs, in order.
        let output = run_commands(
            &[
                "echo first > order".to_string(),
                "echo second >> order".to_string(),
            ],
            Some(&dir),
            None,
        );
        assert!(output.success, "{:?}", output.stderr);
        assert_eq!(
            std::fs::read_to_string(dir.join("order")).unwrap(),
            "first\nsecond\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unconfined_cost_records_wall_and_worktree_but_not_container_metrics() {
        let dir = scratch("unconfined-cost");
        let output = run_commands(
            &["dd if=/dev/zero of=left.bin bs=4096 count=1 2>/dev/null".to_string()],
            Some(&dir),
            None,
        );
        assert!(output.success, "{}", output.stderr);
        assert!(output.cost.wall_time_ms.is_some());
        assert!(output
            .cost
            .worktree_disk_bytes
            .is_some_and(|bytes| bytes > 0));
        assert_eq!(output.cost.disk_bytes, output.cost.worktree_disk_bytes);
        assert_eq!(output.cost.cpu_time_usec, None);
        assert_eq!(output.cost.average_cpu_millicores, None);
        assert_eq!(output.cost.peak_memory_bytes, None);
        assert_eq!(output.cost.container_disk_bytes, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn omitted_run_directory_uses_the_current_worktree_for_disk_accounting() {
        assert_eq!(
            effective_workdir(None),
            std::env::current_dir().ok(),
            "execution and both disk snapshots must resolve the same fallback"
        );
    }

    #[test]
    fn a_missing_cgroup_field_is_unknown_and_never_zero() {
        let dir = scratch("missing-cgroup");
        let report = dir.join("report");
        std::fs::write(&report, "cpu_usage_usec=250\npeak_memory_bytes=\n").unwrap();
        let cost = read_container_cost(&report);
        assert_eq!(cost.cpu_time_usec, Some(250));
        assert_eq!(cost.peak_memory_bytes, None);
        assert_eq!(cost.disk_bytes, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `run_commands_env`'s whole reason to exist, at the unconfined
    /// (`sandbox: None`) path: a variable named here reaches the command,
    /// and `run_commands` (its zero-extra-env wrapper) does not leak it in
    /// when nobody asked for it.
    #[test]
    fn run_commands_env_forwards_a_variable_to_the_command() {
        const TEST_ENV: &str = "FORGECTL_TEST_EXTRA_ENV_7F0A";
        let with = run_commands_env(
            &[format!("echo -n \"${TEST_ENV}\"")],
            None,
            None,
            &[(TEST_ENV.to_string(), "/tmp/report.json".to_string())],
        );
        assert!(with.success);
        assert_eq!(with.stdout, "/tmp/report.json");

        let without = run_commands(&[format!("echo -n \"${TEST_ENV}\"")], None, None);
        assert!(without.success);
        assert_eq!(without.stdout, "");
    }

    /// The confined half of the same guarantee, against real Docker: a
    /// container gets none of the caller's environment except what is
    /// explicitly named (`ci-runs-unconfined`), so `extra_env` has to be
    /// spliced into `docker_args` as a literal `-e NAME=value` rather than
    /// relying on `cfg.env`'s "forward the host's value" mechanism — see
    /// `run_confined`'s doc comment. This is the test that would fail if that
    /// splice were dropped and `extra_env` silently only worked unconfined.
    #[test]
    fn run_commands_env_forwards_a_variable_into_a_confined_command() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let dir = scratch("ci-confined-env");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        };
        let output = run_commands_env(
            &["echo -n \"$FORGECTL_CI_REPORT\" > report-seen.txt".to_string()],
            Some(&dir),
            Some(&sandbox),
            &[(
                "FORGECTL_CI_REPORT".to_string(),
                "/work/report.json".to_string(),
            )],
        );
        assert!(output.success, "{:?}", output.stderr);
        assert_eq!(
            std::fs::read_to_string(dir.join("report-seen.txt")).unwrap(),
            "/work/report.json",
            "the container never saw the variable this call named"
        );
        assert!(output.cost.wall_time_ms.is_some());
        assert!(output.cost.cpu_time_usec.is_some());
        assert!(output.cost.average_cpu_millicores.is_some());
        assert!(output.cost.peak_memory_bytes.is_some());
        assert!(output.cost.container_disk_bytes.is_some());
        assert!(output.cost.disk_bytes.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confined_cost_combines_multi_container_cpu_memory_and_disk() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let dir = scratch("ci-confined-cost");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            memory: "64m".to_string(),
            ..Default::default()
        };
        let output = run_commands(
            &[
                "dd if=/dev/zero of=/dev/shm/first bs=1M count=8 2>/dev/null; dd if=/dev/zero of=worktree.bin bs=1M count=1 2>/dev/null".to_string(),
                "dd if=/dev/zero of=/tmp/layer.bin bs=1M count=1 2>/dev/null".to_string(),
            ],
            Some(&dir),
            Some(&sandbox),
        );
        assert!(output.success, "{}", output.stderr);
        let cost = output.cost;
        assert!(
            cost.cpu_time_usec.is_some_and(|value| value > 0),
            "{:?}",
            cost
        );
        assert!(
            cost.peak_memory_bytes
                .is_some_and(|value| (8 * 1024 * 1024..=64 * 1024 * 1024).contains(&value)),
            "the cgroup peak must include the tmpfs allocation and stay under the ceiling: {:?}",
            cost
        );
        assert!(
            cost.worktree_disk_bytes
                .is_some_and(|value| value >= 1024 * 1024),
            "{:?}",
            cost
        );
        assert!(
            cost.container_disk_bytes.is_some_and(|value| value > 0),
            "both stopped containers must be inspectable before cleanup: {:?}",
            cost
        );
        assert_eq!(
            cost.disk_bytes,
            Some(
                cost.worktree_disk_bytes
                    .unwrap()
                    .saturating_add(cost.container_disk_bytes.unwrap())
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retained_container_is_removed_after_accounting() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let dir = scratch("ci-container-cleanup");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        };
        let (result, cost) = run_confined(&sandbox, Some(&dir), "true", &[]);
        assert!(result.exit_ok, "{}", result.stderr);
        assert_eq!(cost.cleaned_up, Some(true), "{}", result.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 2, forgectl's half: the executor runs `run:` and refuses
    /// `prompt:`. Two-phase — the run step going through is what makes the
    /// refusal mean "this kind, specifically".
    #[test]
    fn forgectl_runs_a_run_step_and_refuses_a_prompt_step() {
        let outcome = RunExecutor
            .execute(&StepRequest::new(&run_step("gates", &["true"])))
            .expect("a run step is forgectl's kind");
        assert_eq!(outcome.conclusion, StepConclusion::Success);

        let err = RunExecutor
            .execute(&StepRequest::new(&prompt_step("ask")))
            .expect_err("a prompt step is not forgectl's kind");
        assert!(err.contains("prompt"), "{}", err);
        assert!(
            err.contains("workctl"),
            "the refusal must say where the kind does live: {}",
            err
        );
    }

    // --- ci_command, desugared ---

    /// Criterion 5: the existing `ci_command` is a one-step run flow, and the
    /// step's single command is the string that was configured.
    #[test]
    fn ci_command_desugars_to_a_one_step_run_flow() {
        let flow = ci_command_flow("cargo test --workspace");
        assert_eq!(flow.name, CI_COMMAND_FLOW_NAME);
        assert_eq!(flow.steps.len(), 1, "one step, not a workflow");

        let step = ci_command_step("cargo test --workspace");
        assert_eq!(step.id, CI_COMMAND_STEP_ID);
        assert_eq!(step.kind(), StepKind::Run);
        assert_eq!(step.run, vec!["cargo test --workspace".to_string()]);
        assert!(
            step.prompt.is_empty(),
            "a desugared ci_command is never an inference step"
        );
    }

    /// `ci-exec` runs one step. A caller who hands it a whole workflow is told
    /// so rather than quietly having four of five steps dropped.
    #[test]
    fn a_step_definition_with_more_than_one_step_is_refused() {
        let one = parse_step_yaml("name: ci\nsteps:\n  - id: t\n    run: cargo test\n").unwrap();
        assert_eq!(one.workflow, "ci");
        assert_eq!(one.step.id, "t");
        assert_eq!(one.step.run, vec!["cargo test".to_string()]);
        assert_eq!(
            one.workflow_hash,
            cost_workflow_hash(&one.step, &[], &[]).unwrap()
        );
        assert_ne!(
            one.workflow_hash,
            cost_workflow_hash(&one.step, &["TOKEN".to_string()], &[]).unwrap()
        );

        let err = parse_step_yaml(
            "name: ci\nsteps:\n  - id: a\n    run: cargo test\n  - id: b\n    run: cargo fmt\n",
        )
        .unwrap_err();
        assert!(err.contains("one step"), "{}", err);
        assert!(err.contains('2'), "the refusal must say how many: {}", err);
    }

    // --- the stateless executor ---

    fn request<'a>(
        repo: &'a Repo,
        sha: &'a str,
        step: &'a FlowStep,
        roots: &'a (PathBuf, PathBuf, PathBuf),
        slots: usize,
    ) -> CiExec<'a> {
        CiExec {
            repo: &repo.dir,
            sha,
            workflow: "ci",
            workflow_hash: "test-hash",
            step,
            image: Some(TEST_IMAGE),
            log_root: &roots.0,
            work_root: &roots.1,
            slot_dir: &roots.2,
            slots,
            now: 1_700_000_000,
        }
    }

    /// This host is documented to have Docker (the test plan asks for real
    /// integration tests, not stubs) and `alpine:3` is small and already
    /// local wherever this suite has run before, so `ci_exec`'s tests confine
    /// their steps in a real container rather than a mocked one.
    const TEST_IMAGE: &str = "alpine:3";

    fn roots(repo: &Repo) -> (PathBuf, PathBuf, PathBuf) {
        let base = repo.scratch_root();
        (base.join("logs"), base.join("work"), base.join("slots"))
    }

    /// Criterion 3, end to end and with no plan anywhere in it: the sha is
    /// checked out, the commands run *in that worktree*, a JSONL log is
    /// written, the conclusion comes back, and the worktree is gone again.
    #[test]
    fn ci_exec_runs_the_step_in_a_worktree_at_the_sha_logs_it_and_cleans_up() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let repo = Repo::new("end-to-end");
        let head = repo.head();
        let roots = roots(&repo);
        // `marker.txt` is committed, so finding it proves the commands ran in a
        // checkout of the sha and not in the caller's directory, and `pwd` on
        // stdout says which checkout that was.
        let step = run_step("gates", &["test -f marker.txt", "pwd"]);

        let report = match ci_exec(&request(&repo, &head, &step, &roots, 2)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(report.conclusion, StepConclusion::Success);
        assert_eq!(report.conclusion_label(), "success");
        assert_eq!(report.exit_code, Some(0));

        let ran_in = report.outcome["stdout"]
            .as_str()
            .unwrap()
            .trim()
            .to_string();
        assert!(
            ran_in.starts_with(roots.1.to_str().unwrap()),
            "the step ran in {} rather than under the work root {}",
            ran_in,
            roots.1.display()
        );
        assert!(
            !std::path::Path::new(&ran_in).exists(),
            "the throwaway worktree is gone again"
        );
        assert!(report.cleaned_up, "{:?}", report.cleanup_note);

        let log = report.log.as_ref().expect("a log was written");
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.contains("\"kind\":\"run_start\""), "{}", text);
        assert!(text.contains("\"kind\":\"run_end\""), "{}", text);
        assert!(text.contains("\"kind\":\"ci_cost\""), "{}", text);
        assert!(text.contains("\"workflow\":\"ci\""), "{}", text);
        assert!(text.contains("\"workflow_hash\":\"test-hash\""), "{}", text);
        assert!(report.cost.cpu_time_usec.is_some(), "{:?}", report.cost);
        assert!(report.cost.peak_memory_bytes.is_some(), "{:?}", report.cost);
        assert!(report.cost.disk_bytes.is_some(), "{:?}", report.cost);
        assert!(text.contains(&head), "the log names the sha: {}", text);
        assert!(text.contains(TEST_IMAGE), "the image is recorded: {}", text);

        // A failing step is a conclusion, not an error.
        let bad = run_step("gates", &["exit 5"]);
        let report = match ci_exec(&request(&repo, &head, &bad, &roots, 2)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("the node is idle again"),
        };
        assert_eq!(report.conclusion, StepConclusion::Failure);
        assert_eq!(report.conclusion_label(), "failure");
        assert_eq!(report.exit_code, Some(5));
        let failed_log = std::fs::read_to_string(report.log.as_ref().unwrap()).unwrap();
        let failed_cost: serde_json::Value = failed_log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .find(|event: &serde_json::Value| event["kind"] == "ci_cost")
            .expect("a failed command still records what it consumed");
        assert_eq!(failed_cost["conclusion"], "failure");
        assert!(failed_cost["cost"]["wall_time_ms"].as_u64().is_some());
    }

    /// Criterion 4 as the executor sees it: with the node's only slot held,
    /// `ci-exec` answers busy and does nothing — no worktree, no log — so the
    /// caller can turn to another node.
    ///
    /// Two-phase: the same request runs once the slot is released, which is
    /// what stops "busy" from also being the answer to "this never worked".
    #[test]
    fn ci_exec_answers_busy_without_making_a_worktree_when_the_node_is_full() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let repo = Repo::new("busy");
        let head = repo.head();
        let roots = roots(&repo);
        let step = run_step("gates", &["true"]);

        let held = match crate::slots::acquire(&roots.2, 1).unwrap() {
            crate::slots::Acquired::Slot(slot) => slot,
            crate::slots::Acquired::Busy { .. } => panic!("an empty node hands out its slot"),
        };

        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Busy { total } => assert_eq!(total, 1),
            CiExecResult::Ran(_) => panic!("a full node ran the step anyway"),
        }
        assert!(
            !roots.0.exists(),
            "a busy answer writes no log: {}",
            roots.0.display()
        );
        assert!(
            !roots.1.exists(),
            "a busy answer makes no worktree: {}",
            roots.1.display()
        );

        drop(held);
        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => assert_eq!(report.conclusion, StepConclusion::Success),
            CiExecResult::Busy { .. } => panic!("the released slot must be takeable"),
        }
    }

    /// The refusal costs the node nothing: it happens before the slot, the
    /// worktree and the log, which is why a step definition somebody wrote by
    /// hand cannot make forgectl do inference work to find that out.
    #[test]
    fn ci_exec_refuses_a_prompt_step_before_it_takes_a_slot() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let repo = Repo::new("refuse");
        let head = repo.head();
        let roots = roots(&repo);
        let step = prompt_step("ask");

        let err = ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap_err();
        assert!(err.contains("prompt"), "{}", err);
        assert!(!roots.2.exists(), "no slot directory was even created");
        assert!(!roots.1.exists(), "no worktree was made");
        assert!(!roots.0.exists(), "no log was written");

        // And the node is untouched: a run step still goes through.
        let ran = ci_exec(&request(
            &repo,
            &head,
            &run_step("gates", &["true"]),
            &roots,
            1,
        ))
        .unwrap();
        assert!(matches!(ran, CiExecResult::Ran(_)));
    }

    /// A sha the repository does not have is a refusal with the slot given
    /// back, not a slot held for the life of the process.
    #[test]
    fn an_unknown_sha_is_refused_and_the_slot_comes_back() {
        if !forge_sandbox::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let repo = Repo::new("unknown-sha");
        let roots = roots(&repo);
        let step = run_step("gates", &["true"]);

        let err = ci_exec(&request(
            &repo,
            "0000000000000000000000000000000000000000",
            &step,
            &roots,
            1,
        ))
        .unwrap_err();
        assert!(err.contains("cannot check"), "{}", err);

        let head = repo.head();
        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => assert_eq!(report.conclusion, StepConclusion::Success),
            CiExecResult::Busy { .. } => panic!("the failed run left its slot held"),
        }
    }
}
