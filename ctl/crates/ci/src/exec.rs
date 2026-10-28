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
//! [`run_commands`]/[`run_commands_env`] still run a step's commands
//! directly, on the host, exactly as before — but only when the step is
//! **unconfined** (`sandbox: None`), a case `flowd-switch-run-executor`
//! deliberately leaves as it found it: `docs/technical/daemon.md` says an
//! unconfined run step is not refused, but §6's sequence only ever describes
//! the docker-spawn path, and neither that document nor this feature's own
//! handoff notes say who runs a host-side step or as which uid once flowd
//! exists. Until that is answered, [`RunExecutor::run_full_env_with_grants`]
//! keeps the existing host-exec fallback for that case, unchanged.
//!
//! A **confined** step (`sandbox: Some(cfg)`, from a step's own `container:`
//! or the caller's image) no longer reaches [`run_commands_env`]'s confined
//! branch from `RunExecutor` at all: [`RunExecutor::run_full_env_with_grants`]
//! sends the step to flowd (`forge_core::bound::run_step`) as its first
//! action, before anything below is computed locally — grant resolution,
//! `SandboxConfig` construction, the actual `docker run`, all happen
//! daemon-side (`crates/flowd/src/spawn.rs`) now, and this process never
//! touches the docker socket for a run step again. [`run_commands_env`]'s
//! own confined branch ([`run_confined`]) is not deleted — `flowd`
//! (`crates/flowd/src/spawn.rs`) reimplements the equivalent sequence in its
//! own process, and this crate's tests still exercise `run_commands`/
//! `run_commands_env`/`run_confined` directly as the low-level primitives
//! they are — but `RunExecutor` no longer calls them for a confined step.
//!
//! [`ci_exec`] is unaffected in shape by this: it still refuses `prompt`
//! steps, an empty image, and a docker-unavailable host itself, *before* a
//! slot or a worktree exists, then hands the confined step to
//! `run_full_env_with_grants` — the guard ordering documented there is
//! preserved, now split across the socket rather than happening in one
//! process (see that function's own doc comment for the split).
//!
//! The other processes this module starts are all `git`
//! (`make_worktree`/`remove_worktree`), which are the node's own, run outside
//! whatever the step is confined in and deliberately so: the worktree has to
//! exist before the container that mounts it.

use std::path::{Path, PathBuf};
use std::time::Instant;

use forge_core::bound::{self, BoundError, DryRunArgs, RunStepArgs, WouldRun};
use forge_core::cache;
use forge_core::step::{StepExecutor, StepRequest};
use forge_core::SandboxConfig;

use forge_core::{CacheMount, FlowStep, StepConclusion, StepKind, StepOutcome};

use crate::disk_size::allocated_size;

/// The command name flowd's socket-unreachable refusal names
/// (`docs/technical/daemon.md` §4) when a request goes out through this
/// module's one seam. Not per-caller (`ci-exec` vs `ci-worker` vs a
/// `workctl` flow step): the message exists to tell an operator which
/// systemd unit/group check to run, and that check is identical regardless
/// of which of the three actually asked.
const FLOWD_CALLER_COMMAND: &str = "a forgectl/workctl run step";

/// `sha`/`workflow_hash`/`project`, for the run ledger
/// (`docs/technical/daemon.md` §7.3) — carried separately from the rest of
/// [`RunExecutor::run_full_env_with_grants`]'s parameters because only
/// `crate::exec::ci_exec` (a real CI gate, checked out at a real sha) has
/// real values for them; every other caller (a bare `workctl` flow step) has
/// none, and `Default` is exactly "leave the ledger's project/sha/workflow_hash
/// blank for this run" rather than a sentinel a reader has to know to treat
/// specially.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunLedgerContext<'a> {
    pub project: &'a str,
    pub sha: &'a str,
    pub workflow_hash: &'a str,
    /// The config file `workflow_hash` came from; empty when unknown.
    pub workflow_source: &'a str,
    /// The plan group the run was for; empty when unknown.
    pub group: &'a str,
}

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
    /// `ci-target-cache-serves-stale-builds-across-worktrees`: the cache
    /// partitions flowd served this step from, one `<name>=<dir>` per
    /// mount (relative to the node's cache root). Evidence, not a measure:
    /// it is what lets a verdict be traced to the build directory it used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_partitions: Vec<String>,
    /// Writable-layer bytes added across the command containers.
    pub container_disk_bytes: Option<u64>,
    /// Total disk left by the run. For a confined run this is only known when
    /// both components above are known; an unconfined run has no container
    /// layer, so its worktree reading is the total.
    pub disk_bytes: Option<u64>,
    /// The backend and the uid/gid the job ran under
    /// (`flowd-ci-sandbox-without-docker`). `None` for an unconfined run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<forge_core::ci_backend::SandboxRecord>,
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

pub(crate) fn now_secs() -> u64 {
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
        sandbox: None,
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
        if command_cost.sandbox.is_some() {
            container_cost.sandbox = command_cost.sandbox.clone();
        }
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

pub(crate) fn add_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    Some(total?.saturating_add(value?))
}

pub(crate) fn max_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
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
        cache_partitions: Vec::new(),
        sandbox: confined.then(|| container_cost.sandbox.clone()).flatten(),
    }
}

#[derive(Debug, Default)]
struct ContainerCost {
    cpu_time_usec: Option<u64>,
    peak_memory_bytes: Option<u64>,
    disk_bytes: Option<u64>,
    cleaned_up: Option<bool>,
    sandbox: Option<forge_core::ci_backend::SandboxRecord>,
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
    // `rm -f -v`: the container's anonymous volumes go with it
    // (`forge_sandbox::volumes`), not into a pile under the docker root.
    let args = forge_sandbox::container_rm_args(container_id);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let removed = forge_git::run_in("docker", &args, None);
    if removed.exit_ok || removal_raced_another_remover(&removed.stderr) {
        Ok(())
    } else {
        Err(format!(
            "could not remove retained CI container {}: {}",
            container_id,
            removed.stderr.trim()
        ))
    }
}

/// `ci-container-removal-race`: a concurrent CI run's sweep can be removing
/// the same stopped container. Docker then answers that the removal is
/// already in progress, or that the container no longer exists. Either way
/// the container is gone or going, which is what the caller asked for.
pub(crate) fn removal_raced_another_remover(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("is already in progress") || stderr.contains("no such container")
}

/// `ci-sweep-reaps-live-runs-containers`: the label naming the process that
/// started a retained container (`cache::current_owner_token`). A stopped
/// container whose owner still runs is mid-accounting and is not the
/// sweep's to remove.
pub(crate) const COST_OWNER_LABEL: &str = "forgectl.cost.owner";

/// From `docker ps` lines of `<id> <owner token>`, the containers whose
/// owner is gone. A container with no owner label predates the label and
/// counts as orphaned.
pub(crate) fn orphaned_cost_containers(listing: &str, alive: impl Fn(&str) -> bool) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?;
            let owner = fields.next().unwrap_or("");
            (owner.is_empty() || !alive(owner)).then(|| id.to_string())
        })
        .collect()
}

/// Reap stopped accounting containers left by an interrupted or failed
/// earlier caller. Active containers are never touched because another CI
/// slot may own them, and neither is a stopped one whose owning run is
/// still alive: it has not yet inspected and removed it.
fn sweep_stopped_cost_containers() {
    let format = format!("{{{{.ID}}}} {{{{.Label \"{}\"}}}}", COST_OWNER_LABEL);
    let listed = forge_git::run_in(
        "docker",
        &[
            "ps",
            "-a",
            "--filter",
            &format!("label={}", COST_CONTAINER_LABEL),
            "--filter",
            "status=exited",
            "--format",
            &format,
        ],
        None,
    );
    if listed.exit_ok {
        for container_id in orphaned_cost_containers(&listed.stdout, cache::owner_token_alive) {
            let _ = remove_container(&container_id);
        }
    }
    // And dangling volumes carrying forge's own `forge.owned` label; an
    // unlabeled volume is somebody else's and is never touched. On its own thread so a
    // backlog never delays the run this call precedes.
    std::thread::spawn(|| {
        let sweep = forge_sandbox::sweep_dangling_owned_volumes();
        if sweep.removed > 0 {
            eprintln!(
                "forgectl: removed {} dangling flowd-owned docker volume(s) ({} bytes)",
                sweep.removed, sweep.bytes
            );
        }
    });
}

/// Mount a per-run directory over each of `uncovered` (paths `cfg.image`
/// declares as `VOLUME`s that nothing mounts yet). The directories go when
/// the returned guard drops.
fn cover_declared_volumes(
    cfg: &mut SandboxConfig,
    uncovered: &[String],
    workdir: &Path,
) -> cache::EphemeralDirs {
    let mut dirs = cache::EphemeralDirs::default();
    if uncovered.is_empty() {
        return dirs;
    }
    let mounts = cache::volume_cover_mounts(uncovered);
    // Disposable volume covers belong to the same managed, durable storage
    // root as cache mounts.  Keeping this out of `$TMPDIR` makes ownership
    // discoverable after a killed client and lets flowd reconcile it.
    let root = cache::managed_storage_root();
    match cache::prepare_mounts_in(&root, "ci", &mounts, workdir, forge_sandbox::STABLE_WORKDIR) {
        Ok(prepared) => {
            cfg.docker_args.extend(prepared.docker_args);
            dirs.0.extend(prepared.ephemeral_dirs);
            dirs.0.extend(prepared.holds);
        }
        Err(why) => eprintln!(
            "warning: could not cover declared volume(s) {}: {why}",
            uncovered.join(", ")
        ),
    }
    dirs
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
        sandbox: None,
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
    // The same stable mount flowd's step spawn uses
    // (`forge_sandbox::STABLE_WORKDIR`, `ci-target-cache-path-dependent-binaries`):
    // the cost report is written inside the container at the translated
    // path and read back here at its host path.
    let mount = forge_sandbox::stable_workdir_mount(&workdir);
    let report_path = unique_cost_path(&workdir, "report");
    let _ = std::fs::remove_file(&report_path);
    let token = report_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    let run_label = format!("{}={}", COST_CONTAINER_LABEL, token);
    let report_in_container = forge_sandbox::translate_host_path(
        &report_path.display().to_string(),
        &workdir,
        &mount.container_dir,
    );
    let args = vec![
        "-c".to_string(),
        COST_WRAPPER.to_string(),
        "forgectl-cost".to_string(),
        command.to_string(),
        report_in_container,
    ];
    let translated_env = forge_sandbox::translate_env(extra_env, &workdir, &mount.container_dir);
    let mut cfg = cfg.clone();
    cfg.docker_args.push("--label".to_string());
    cfg.docker_args.push(format!(
        "{}={}",
        COST_OWNER_LABEL,
        cache::current_owner_token()
    ));
    for (key, value) in &translated_env {
        cfg.docker_args.push("-e".to_string());
        cfg.docker_args.push(format!("{}={}", key, value));
    }
    sweep_stopped_cost_containers();
    let git_mounts = forge_sandbox::git_common_dir_mounts(&workdir);
    // `ci-volumes-disposed-and-deduped`: a `VOLUME` the image declares gets
    // a per-run host directory mounted over it, so docker makes no anonymous
    // volume. Resolved here (a `dockerfile:` spec becomes its tag) so the
    // image can be inspected; the builder's own resolve is then a no-op.
    // This caller has no cache root, so the directory lives under the
    // system temp dir and is removed when the run ends — the same
    // disposal the state-root path gets, one disk over.
    // `ctl-sandbox-build-prunes-live-run-tags`: the tag is held until this
    // function returns, after the container is gone.
    // A resolve that failed (a build, or a hold it could not write) is the
    // step's refusal: nothing runs on a tag it could not hold.
    let (_cover_dirs, _image_hold, unresolved) =
        match forge_sandbox::resolve_image_held(&cfg.image, None, &cfg.docker_args) {
            Ok(forge_sandbox::ResolvedImage { image, hold }) => {
                cfg.image = image;
                let declared = forge_sandbox::declared_volumes(&cfg.image);
                let mut mounted = vec![mount.volume.clone()];
                mounted.extend(git_mounts.iter().cloned());
                let uncovered =
                    forge_sandbox::uncovered_volume_paths(&declared, &cfg.docker_args, &mounted);
                (
                    cover_declared_volumes(&mut cfg, &uncovered, &workdir),
                    hold,
                    None,
                )
            }
            Err(why) => (cache::EphemeralDirs::default(), None, Some(why)),
        };
    let cfg = &cfg;
    let confine = match unresolved {
        Some(why) => Err(why),
        None => forge_sandbox::backend::confine_ci(
            cfg,
            &workdir,
            &mount,
            &git_mounts,
            &run_label,
            "sh",
            &args,
            crate::ci_sandbox::backend_probe(),
        ),
    };
    let (confined, tier) = match confine {
        Ok((wrapped, tier)) => (Ok(wrapped), Some(tier)),
        Err(why) => (Err(why), None),
    };
    match confined {
        Ok((program, argv)) => {
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let mut result = forge_git::run_in(&program, &argv_refs, None);
            let mut cost = read_container_cost(&report_path);
            cost.sandbox = tier.map(|t| t.record());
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
            .run_full_env_with_grants(
                request.step,
                request.dir,
                sandbox.as_ref(),
                &[],
                request.flowd_socket,
                request.cache_root,
                &RunLedgerContext::default(),
            )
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
    ///
    /// Carries no capability grants — a step declaring `capabilities:` run
    /// through this entry point is refused (see [`Self::run_full_env`]'s doc
    /// comment); callers that hold an operator's grants use
    /// [`Self::run_full_env_with_grants`] instead.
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
    ///
    /// No flowd socket and no cache root reach a step through this
    /// signature — it exists so the many callers (mostly tests) that predate
    /// `capabilities:`/`cache:` keep compiling unchanged, which is safe
    /// precisely because none of them ever sets `step.capabilities`: an empty
    /// `capabilities` list never needs to ask flowd anything (see
    /// [`Self::run_full_env_with_grants`]'s doc comment on the two branches),
    /// and [`cache::prepare_mounts`] against an empty `cache:` list is never
    /// even called, so this is [`Self::run_full_env_with_grants`] with an
    /// unconfigured socket and no cache root, not a second code path.
    pub fn run_full_env(
        &self,
        step: &FlowStep,
        dir: Option<&Path>,
        sandbox: Option<&SandboxConfig>,
        extra_env: &[(String, String)],
    ) -> RunOutput {
        self.run_full_env_with_grants(
            step,
            dir,
            sandbox,
            extra_env,
            Path::new(""),
            None,
            &RunLedgerContext::default(),
        )
    }

    /// [`run_full_env`](Self::run_full_env): send a confined step to flowd
    /// as this function's first action — before any sandbox config is
    /// computed locally (criterion 1) — and let it resolve `step.capabilities`
    /// against its own grants, build the `SandboxConfig`, spawn the
    /// container, and return the finished run. An unconfined step
    /// (`sandbox_for_step` below resolves to `None`) never reaches flowd at
    /// all: it keeps running through [`run_commands_env`]'s existing
    /// host-exec path, per this module's doc comment on the carried-open
    /// daemon.md question of who runs an unconfined step and as which uid.
    ///
    /// This is the one place — for both `forgectl ci-exec`/`ci-worker` and
    /// workctl's flow engine, which both fall through to this function —
    /// that a step's capability *request* becomes (or does not become)
    /// something the container actually gets. The guard order `ci_exec`
    /// documents is preserved across the split: the two checks that can be
    /// answered with no I/O at all (an unknown-shape structural refusal, and
    /// "capabilities declared but nothing confines this step") still happen
    /// here, locally, before flowd is ever contacted; everything that needs
    /// an operator's actual grants (`docs/technical/daemon.md` §5.1) happens
    /// daemon-side, and a refusal there is exactly as free as a local one
    /// was — flowd never spawns a container to answer `Refused` (§6 step 2).
    ///
    /// `cache_root`, unlike the flowd socket, is never a trust boundary —
    /// see `forge_core::cache`'s module doc and
    /// `docs/technical/universal-isolation.md`, "Per-step build caches": a
    /// step declaring `cache:` is never refused over it, whether or not this
    /// caller passed a `cache_root` at all. `None` (every caller before this
    /// parameter existed) simply runs the step with no persistent cache,
    /// exactly the same as an empty `step.cache`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_full_env_with_grants(
        &self,
        step: &FlowStep,
        dir: Option<&Path>,
        sandbox: Option<&SandboxConfig>,
        extra_env: &[(String, String)],
        flowd_socket: &Path,
        cache_root: Option<&Path>,
        ledger: &RunLedgerContext<'_>,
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
        // whenever the project configured a default sandbox. Structural only
        // — no capability grant is applied here any more; that is flowd's
        // job, once (and only if) this step is confined at all.
        let step_sandbox = sandbox_for_step(step, sandbox);
        if (!step.capabilities.is_empty() || !step.secrets.is_empty()) && step_sandbox.is_none() {
            // A capability (or a secret — `flowd-secrets`) is a property of
            // a *container* this step runs in; declaring one on a step that
            // ends up unconfined (no `container:` on the step, and no image
            // passed in by the caller) has nothing to grant it in. Refusing
            // beats silently running unconfined with the request simply
            // never checked, which is exactly the "silent fallback" the
            // capability/secret model exists to rule out — and it is
            // answerable with no I/O, so it stays local rather than costing a
            // round trip to flowd for an answer that never depends on grants.
            let mut requested: Vec<&str> = step.capabilities.iter().map(String::as_str).collect();
            requested.extend(step.secrets.iter().map(String::as_str));
            return capability_refusal(format!(
                "step '{}' declares capabilities/secrets [{}], but nothing confines it: add \
                 `container: <image>` to the step, or run it where a CI/sandbox image is \
                 already configured. A capability or secret without a container has nothing to \
                 grant it in.",
                step.id,
                requested.join(", ")
            ));
        }
        let run_dir = working_dir.as_deref().or(dir);

        let Some(step_sandbox) = step_sandbox else {
            // Unconfined: the host-exec fallback this module's doc comment
            // documents as carried, not resolved, by daemon.md. No socket is
            // ever touched for this branch.
            let (step_sandbox, cache_warning) = apply_cache_mounts(step, None, cache_root, run_dir);
            let mut output = run_commands_env(&commands, run_dir, step_sandbox.as_ref(), &env);
            if let Some(warning) = cache_warning {
                append_warning(&mut output.stderr, &warning);
            }
            return output;
        };

        // Confined: everything from here on is flowd's (criterion 1). No
        // local capability resolution, no local `docker run` — see this
        // function's doc comment.
        let workdir = match run_dir {
            Some(dir) => dir.to_path_buf(),
            None => match std::env::current_dir() {
                Ok(dir) => dir,
                Err(e) => {
                    return capability_refusal(format!(
                        "cannot confine step '{}' with no working directory to mount: {}",
                        step.id, e
                    ))
                }
            },
        };
        let run_id = generate_run_id(&step.id);
        // `docker-api-job-carries-trace-context`: the trace context this
        // process was given is the one the run — and the job container flowd
        // starts for it — joins. Read once here, so `bound::run_step` takes
        // it as a parameter rather than reaching into the environment.
        let traceparent = forge_core::trace_context::from_env();
        let args = RunStepArgs {
            step_id: &step.id,
            capabilities: &step.capabilities,
            secrets: &step.secrets,
            sandbox: &step_sandbox,
            commands: &commands,
            workdir: &workdir,
            env: &env,
            cache: &step.cache,
            cache_root,
            run_id: &run_id,
            project: ledger.project,
            sha: ledger.sha,
            workflow_hash: ledger.workflow_hash,
            workflow_source: ledger.workflow_source,
            group: ledger.group,
            traceparent: traceparent.as_deref(),
        };
        // `flowd-lazy-spawn`: give a cold socket one chance to become a warm
        // one before `bound::run_step`'s own connect attempt — see
        // `crate::lazy_spawn`'s module doc for why this orchestration lives
        // here rather than inside `bound::run_step` itself.
        let spawned = crate::lazy_spawn::ensure_flowd_reachable(flowd_socket);
        // `flowd-lazy-spawn-dies-silently`: a refusal after a spawn attempt
        // names what became of the spawned daemon and where its output went.
        let noted =
            |message: String| crate::lazy_spawn::with_spawn_note(message, &spawned, flowd_socket);
        match bound::run_step(args, flowd_socket, FLOWD_CALLER_COMMAND) {
            Ok(ran) => RunOutput {
                success: ran.exit_code == Some(0),
                exit_code: ran.exit_code,
                stdout: ran.stdout,
                stderr: ran.stderr,
                duration_secs: ran.duration_ms / 1000,
                cost: RunCost {
                    wall_time_ms: Some(ran.duration_ms),
                    container_disk_bytes: ran.container_bytes,
                    disk_bytes: ran.container_bytes,
                    cache_partitions: ran.cache_partitions,
                    sandbox: ran.sandbox,
                    ..RunCost::default()
                },
                failed_command: ran.failed_command,
            },
            Err(BoundError::Refused(refusal)) => capability_refusal(match refusal.fix {
                Some(fix) => format!("{}\n{}", refusal.reason, fix),
                None => refusal.reason,
            }),
            Err(BoundError::Unreachable(message)) => capability_refusal(noted(message)),
            Err(BoundError::Flowd {
                error_kind,
                message,
            }) => capability_refusal(format!("flowd error ({error_kind}): {message}")),
            Err(BoundError::Protocol(message)) => {
                capability_refusal(noted(format!("flowd protocol error: {message}")))
            }
        }
    }

    /// `docs/technical/daemon.md` §4's `dry_run` amendment
    /// (`workctl-flow-show-dry-run`): ask flowd whether it would grant this
    /// step's exact capability/secret request right now, without running
    /// anything — the one non-acting request the wire protocol defines. Used
    /// by `workctl flow show` and forgectl's [`describe_lines`] so both
    /// surfaces report flowd's own verdict rather than re-deriving one from a
    /// local copy of grants that no longer exists in this process at all
    /// (`daemon.md` §2, §10) — `forge_core::container_capability::describe`,
    /// this function's in-process predecessor, is gone for exactly that
    /// reason.
    ///
    /// A step with no `capabilities`/`secrets` declared never asks flowd
    /// anything, the same "nothing to grant" shortcut
    /// [`Self::run_full_env_with_grants`] takes for a real run — this is
    /// [`DryRunVerdict::Unconfined`], answered locally. A step that declares
    /// either but has nothing confining it (no `container:` on the step and
    /// no caller-supplied `sandbox`) is refused locally too, before any
    /// socket is touched — the exact same structural fact
    /// [`Self::run_full_env_with_grants`] already refuses on, true
    /// regardless of what any operator's grants say, so answering it without
    /// a round trip is not a guess about flowd's *policy*.
    pub fn dry_run_step(
        &self,
        step: &FlowStep,
        sandbox: Option<&SandboxConfig>,
        flowd_socket: &Path,
        project: &str,
    ) -> DryRunVerdict {
        if step.capabilities.is_empty() && step.secrets.is_empty() {
            return DryRunVerdict::Unconfined;
        }
        let Some(step_sandbox) = sandbox_for_step(step, sandbox) else {
            let mut requested: Vec<&str> = step.capabilities.iter().map(String::as_str).collect();
            requested.extend(step.secrets.iter().map(String::as_str));
            return DryRunVerdict::Refused {
                reason: format!(
                    "step '{}' declares capabilities/secrets [{}], but nothing confines it: add \
                     `container: <image>` to the step. A capability or secret without a \
                     container has nothing to grant it in.",
                    step.id,
                    requested.join(", ")
                ),
                fix: None,
            };
        };
        crate::lazy_spawn::ensure_flowd_reachable(flowd_socket);
        match bound::dry_run(
            DryRunArgs {
                step_id: &step.id,
                capabilities: &step.capabilities,
                secrets: &step.secrets,
                sandbox: &step_sandbox,
                project,
            },
            flowd_socket,
            FLOWD_CALLER_COMMAND,
        ) {
            Ok(WouldRun {
                sandbox,
                secrets,
                network,
            }) => DryRunVerdict::Granted {
                sandbox,
                secrets,
                network,
            },
            Err(BoundError::Refused(refusal)) => DryRunVerdict::Refused {
                reason: refusal.reason,
                fix: refusal.fix,
            },
            // Unreachable's fuller `daemon.md` §4 message (socket path,
            // caller command, the systemctl/group check) is what
            // `capability_refusal` prints for a real run; an audit line
            // per step wants the short, unmistakable fact instead — see
            // this type's own doc comment on never guessing "granted" or
            // "refused" for it.
            Err(BoundError::Unreachable(_)) => DryRunVerdict::Unavailable {
                reason: "flowd not reachable".to_string(),
            },
            Err(BoundError::Flowd {
                error_kind,
                message,
            }) => DryRunVerdict::Unavailable {
                reason: format!("flowd error ({error_kind}): {message}"),
            },
            Err(BoundError::Protocol(message)) => DryRunVerdict::Unavailable {
                reason: format!("protocol error: {message}"),
            },
        }
    }
}

/// One step's dry-run verdict — [`RunExecutor::dry_run_step`]'s return type
/// and what [`describe_lines`] renders. Every case beyond [`Self::Unconfined`]
/// reflects flowd's own answer verbatim; nothing here is a locally
/// re-derived guess (`docs/technical/daemon.md` §2: the grants this used to
/// check in-process no longer exist in this process at all).
// One verdict per step of a dry run; the size gap is not on any hot path.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum DryRunVerdict {
    /// The step declares no `capabilities`/`secrets`: there was nothing to
    /// ask flowd, so nothing was asked.
    Unconfined,
    /// flowd would grant this exact request right now: the `SandboxConfig`
    /// it would run with, the secret *names* it would grant (never values),
    /// and whether network would be granted.
    Granted {
        sandbox: SandboxConfig,
        secrets: Vec<String>,
        network: bool,
    },
    /// flowd answered `refused` (or the same structural refusal it would
    /// give, decided locally before any socket was touched — see
    /// [`RunExecutor::dry_run_step`]'s doc comment). `reason`/`fix` are
    /// flowd's own text, verbatim, never re-derived.
    Refused { reason: String, fix: Option<String> },
    /// flowd could not be asked at all, or did not answer meaningfully
    /// (`error`, or a malformed/foreign response). Never treated as granted
    /// or refused — an operator reading this must see "unavailable", not a
    /// guess dressed up as an answer.
    Unavailable { reason: String },
}

/// Render one step's [`DryRunVerdict`] as printable lines — `workctl flow
/// show`'s and forgectl's shared rendering, so the two surfaces never drift
/// on wording. Empty for [`DryRunVerdict::Unconfined`]: a step that asked
/// flowd nothing has nothing to report.
pub fn describe_lines(step_id: &str, verdict: &DryRunVerdict) -> Vec<String> {
    match verdict {
        DryRunVerdict::Unconfined => Vec::new(),
        // `network` is not read separately here: `sandbox.network`
        // (rendered by `sandbox_summary`) is flowd's own answer for "what
        // this container would actually get" — flowd sets it to the egress
        // network exactly when `network` is true, so the two never
        // disagree and the bool would only duplicate the summary's own
        // "network ..." line.
        DryRunVerdict::Granted {
            sandbox, secrets, ..
        } => {
            let mut line = format!(
                "    {step_id} [granted] {}",
                forge_sandbox::sandbox_summary(sandbox)
            );
            if !secrets.is_empty() {
                line.push_str(&format!(", secrets: {}", secrets.join(", ")));
            }
            vec![line]
        }
        DryRunVerdict::Refused { reason, fix } => match fix {
            Some(fix) => vec![
                format!("    {step_id} [refused] {reason}"),
                format!("      fix: {fix}"),
            ],
            None => vec![format!("    {step_id} [refused] {reason}")],
        },
        DryRunVerdict::Unavailable { reason } => {
            vec![format!("    {step_id}: grant status unavailable: {reason}")]
        }
    }
}

/// A run id unique enough for flowd's run-directory and container-label
/// namespace: process id (so two `ci-exec` invocations on one node never
/// collide) plus a per-process atomic counter (so two run steps in the same
/// process — a flow with several `run:` steps — never do either), plus the
/// step id, for a human skimming `docker ps` or the run ledger.
/// `forgectl-ci-cancel-command`: the handle naming every run id this
/// process generates (`<handle>-<n>-<step>`). `run-ci` prints it first, and
/// `forgectl ci cancel <handle>` cancels every step it submitted.
pub fn run_handle() -> String {
    std::process::id().to_string()
}

fn generate_run_id(step_id: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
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
    format!(
        "{}-{}-{}",
        run_handle(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        slug
    )
}

/// [`RunExecutor::run_full_env_with_grants`]'s cache half: bind-mount
/// `step.cache` into `sandbox`'s container, when there is a container to
/// mount into and a `cache_root` to mount from.
///
/// Deliberately never refuses. A cache mount is always an optimisation
/// layered onto a confinement decision this function did not make and does
/// not revisit — unlike `apply_granted_capabilities`, which changes whether
/// the container has network, this only ever adds bind mounts to a container
/// that was already going to run. When there is nothing to mount into
/// (`sandbox` is `None`, the same "no container" case the capability check
/// above refuses on) or nowhere configured to mount from (`cache_root` is
/// `None`, true for every caller that predates this parameter), the step
/// still runs — without a persistent cache, exactly as though every declared
/// mount had missed — and a warning is returned for the caller to surface,
/// not to act on.
fn apply_cache_mounts(
    step: &FlowStep,
    sandbox: Option<SandboxConfig>,
    cache_root: Option<&Path>,
    workdir: Option<&Path>,
) -> (Option<SandboxConfig>, Option<String>) {
    if step.cache.is_empty() {
        return (sandbox, None);
    }
    match (sandbox, cache_root) {
        (Some(mut cfg), Some(root)) => {
            let effective_workdir = workdir.unwrap_or_else(|| Path::new("."));
            // `flowd-stale-executor-refused`: a key this build cannot read
            // is a refusal, carried in the warning slot for this host-exec
            // fallback (which never confines, so the mounts never apply)
            // — the confined path refuses in flowd before the container.
            match cache::prepare_mounts(root, &step.id, &step.cache, effective_workdir) {
                Ok((mounts, warnings)) => {
                    cfg.docker_args.extend(mounts);
                    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
                    (Some(cfg), warning)
                }
                Err(why) => (Some(cfg), Some(format!("step '{}': {why}", step.id))),
            }
        }
        (sandbox, _) => (
            sandbox,
            Some(format!(
                "step '{}' declares cache: [{}] but has no confining container or no cache \
                 directory configured for this run \u{2014} running without a persistent \
                 cache, not refused: a cache is never load-bearing for correctness",
                step.id,
                step.cache
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        ),
    }
}

/// Append a non-fatal note to a command's captured stderr — the same pattern
/// `run_confined`'s retained-container cleanup failure already uses, so a
/// cache that could not be prepared shows up next to the command's own
/// output rather than only in a caller's log.
fn append_warning(target: &mut String, warning: &str) {
    if !target.is_empty() && !target.ends_with('\n') {
        target.push('\n');
    }
    target.push_str(&format!("warning: {}\n", warning));
}

/// A step refused before anything was spawned — no commands run, so the cost
/// fields are the same "never started" shape [`run_commands_env`] already
/// uses for its own "run step has no commands" early exit.
fn capability_refusal(reason: String) -> RunOutput {
    RunOutput {
        success: false,
        exit_code: None,
        stdout: String::new(),
        stderr: reason,
        duration_secs: 0,
        cost: RunCost::default(),
        failed_command: None,
    }
}

/// The *structural* confinement decision — whether this step runs in a
/// container at all, and starting from which image — with no capability
/// grant applied. Applying a granted capability to the `SandboxConfig` (what
/// `apply_granted_capabilities` used to do here) is flowd's job now: a
/// request this process cannot itself resolve, since it no longer holds any
/// grants at all (`docs/technical/daemon.md` §10). This function answers
/// only "is there a container to send to flowd in the first place", which is
/// exactly what the local "capability with no confining container" refusal
/// in [`RunExecutor::run_full_env_with_grants`] needs, with no round trip.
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
///
/// `capabilities` desugars from `ci.capabilities` (`CiSection::capabilities`)
/// the same way `command` desugars from `ci.command` — empty for a project
/// that has never set it, which is what keeps this step running exactly as
/// confined as before for everyone who has not opted in. A project that has
/// set it gets a step whose `capabilities` a caller holding matching
/// `capability_grants` (`run_full_env_with_grants`) can actually grant —
/// see `docs/technical/universal-isolation.md`'s "Per-step capability
/// grants" section.
///
/// `cache` desugars from `ci.cache` (`CiSection::cache`) the same way —
/// empty for a project that has never set it, and never checked against
/// anything an operator has to grant: see `forge_core::cache`'s module doc.
pub fn ci_command_flow(
    command: &str,
    capabilities: &[String],
    cache: &[CacheMount],
) -> forge_flow::Flow {
    forge_flow::Flow {
        format_version: None,
        mode: None,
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
            capabilities: capabilities.to_vec(),
            // `ci.command`'s single desugared step has no `ci.secrets` to
            // desugar from — only `CiStep` (named `ci.workflow` steps) and
            // `FlowStep` gain `secrets:` (this feature's acceptance
            // criteria); a project wanting a secret on its CI run uses
            // `ci.workflow` instead of the bare `ci.command` string form.
            secrets: Vec::new(),
            cache: cache.to_vec(),
            ..Default::default()
        }],
        vendor: None,
        worktree: Default::default(),
        triggers: Vec::new(),
    }
}

/// The single step of [`ci_command_flow`], as the engine's step type.
pub fn ci_command_step(command: &str, capabilities: &[String], cache: &[CacheMount]) -> FlowStep {
    ci_command_flow(command, capabilities, cache)
        .steps
        .into_iter()
        .next()
        .expect("ci_command_flow builds exactly one step")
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
    parse_step_yaml_for(
        yaml_text,
        &forge_flowd_protocol::ExecutorCapabilities::current(),
    )
}

/// [`parse_step_yaml`] against an explicit executor capability list: a flow
/// whose `format_version` the executor does not advertise is refused with the
/// `check_workflow_version` message.  An unversioned flow always passes.
pub fn parse_step_yaml_for(
    yaml_text: &str,
    caps: &forge_flowd_protocol::ExecutorCapabilities,
) -> Result<ParsedStep, String> {
    let flow = forge_flow::parse_flow_yaml(yaml_text)?;
    crate::workflow::check_workflow_version(&flow, caps)?;
    if flow.steps.len() != 1 {
        return Err(format!(
            "ci-exec runs one step, and this definition has {}",
            flow.steps.len()
        ));
    }
    let workflow = flow.name;
    let step: FlowStep = flow.steps.into_iter().next().unwrap();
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
    /// The config file `workflow_hash` came from; empty when unknown.
    pub workflow_source: &'a str,
    pub step: &'a FlowStep,
    pub image: Option<&'a str>,
    /// Where this node's flowd listens — read off `Config::flowd_socket` by
    /// every caller that has a `Config` (`ci-exec`'s own CLI arm, `forgectl
    /// ci-worker`). Replaces the pre-`flowd-switch-run-executor`
    /// `capability_grants` field: this node no longer holds the operator's
    /// grants at all, only where to ask for a decision
    /// (`docs/technical/daemon.md` §4/§10).
    pub flowd_socket: &'a Path,
    /// The project name flowd's run ledger records this run under
    /// (`docs/technical/daemon.md` §7.3) — the project id `sync-all`/
    /// `check-merge-ready` already key on, or empty for a caller with none.
    pub project: &'a str,
    /// Where this node keeps persistent step caches — `<node_root>/cache` for
    /// every real caller (`forgectl ci-exec`'s CLI arm, `forgectl ci-worker`),
    /// the same `node_root` `log_root`/`work_root`/`slot_dir` are already
    /// derived from. Required, unlike `capability_grants`: a cache is never a
    /// trust boundary a caller might deliberately withhold, only a directory
    /// a caller might not have anywhere useful to put — and every real caller
    /// does. See `forge_core::cache`'s module doc.
    pub cache_root: &'a Path,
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
    // Criterion 12/§4: socket unreachable is a refusal by the client, before
    // any request is sent — checked here, zero-cost, before a slot or a
    // worktree exists, the same guard position `refuse_without_docker` held
    // before this feature. Image resolution (a `dockerfile:` build included)
    // and the docker-availability check both move to flowd's own uid now —
    // this process never touches the docker socket for a run step again, so
    // there is nothing left here to check locally about docker itself.
    // `flowd-lazy-spawn`: give a cold socket one chance to become a warm one
    // before this preflight's own connect attempt (`crate::lazy_spawn`'s
    // module doc explains why the actual spawn lives here, not in
    // `forge_core::bound` itself).
    let spawned = crate::lazy_spawn::ensure_flowd_reachable(request.flowd_socket);
    bound::refuse_if_unreachable(request.flowd_socket, "forgectl ci-exec").map_err(|message| {
        crate::lazy_spawn::with_spawn_note(message, &spawned, request.flowd_socket)
    })?;
    let image = image_spec.to_string();

    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;

    // The confined container is about to build/test the source it will be
    // handed at `request.sha`, but it cannot compute that sha itself: its
    // bind-mounted worktree carries a `.git` file pointing at a gitdir on the
    // host it cannot see, so both `crates/core/build.rs`'s own live `git`
    // call and `tests/binary_version_stamp.rs`'s independent check would fail
    // inside it. Hand down the same answer computed out here, where `repo`
    // has real access to the object database — see `FORGE_GIT_COMMIT_OVERRIDE`
    // in both. No dirty suffix: `request.sha` names an exact, already
    // committed commit that `make_worktree` below checks out fresh, before
    // any build step runs, so it is clean by construction.
    let mut docker_args = Vec::new();
    if let Some(sha) = forge_git::git_rev_parse_short_in(repo, request.sha) {
        docker_args.push("-e".to_string());
        docker_args.push(format!("FORGE_GIT_COMMIT_OVERRIDE={}", sha));
    }
    // `flowd-ci-sandbox-without-docker`: the backend declaration is the
    // one committed at `request.sha`, read before any worktree or log exists
    // so a missing backend is refused first. flowd probes it again when it
    // spawns.
    let (ci_sandbox, ci_require) = crate::ci_sandbox::committed_ci_sandbox(repo, request.sha)?;
    if forge_core::ci_backend::is_declared(&ci_sandbox, &ci_require) {
        forge_sandbox::backend::select_backend(
            &ci_sandbox,
            &ci_require,
            crate::ci_sandbox::backend_probe(),
        )?;
        forge_core::ci_backend::refuse_unpinned_image(&image, |path| {
            let shown = forge_git::run_in(
                "git",
                &["show", &format!("{}:{path}", request.sha)],
                Some(repo),
            );
            shown.exit_ok.then_some(shown.stdout)
        })?;
    }
    let sandbox = SandboxConfig {
        image: image.clone(),
        docker_args,
        ci_sandbox,
        ci_require,
        ..SandboxConfig::default()
    };

    // The capability-grant check that used to run again here (a local
    // cost-optimization ahead of the shared `run_full_env_with_grants` path)
    // is gone: this process holds no grants to check against any more — only
    // flowd does (`docs/technical/daemon.md` §10). `run_full_env_with_grants`
    // below still refuses before a container is spawned, but the refusal
    // itself now costs one round trip to flowd rather than zero; flowd's own
    // `Refused` answer is still zero-cost on *its* side (§6 step 2: no
    // container started), which is what criterion 2 actually asks for.

    let pess = crate::capacity::Pessimistic::default();
    let est = crate::capacity::JobEstimate::pessimistic(&pess);
    // Local admission is authoritative: even a step placed by the fleet is
    // still checked here, so a stale view can delay but never oversubscribe.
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
    // The step's cpu cap, computed from the live reservations while this
    // slot is held (`crate::cpu_cap`).
    let capped =
        crate::cpu_cap::apply(&mut slot, &est, &usable_cpu, pess.cpu_millicores, &sandbox)?;
    let cpu_cap_millicores = capped.millicores;
    let sandbox = capped.sandbox;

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
                        "cpu_cap_millicores": cpu_cap_millicores,
                        "worktree": worktree.to_string_lossy(),
                    }),
                );
                (Some(log), None)
            }
            Err(why) => (None, Some(format!("log unwritten: {}", why))),
        };

    let output = executor.run_full_env_with_grants(
        request.step,
        Some(&worktree),
        Some(&sandbox),
        &[],
        request.flowd_socket,
        Some(request.cache_root),
        &RunLedgerContext {
            project: request.project,
            sha: request.sha,
            workflow_hash: request.workflow_hash,
            workflow_source: request.workflow_source,
            group: "",
        },
    );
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
pub(crate) fn make_worktree(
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
pub(crate) fn remove_worktree(repo: &str, path: &Path) -> (bool, Option<String>) {
    let Some(text) = path.to_str() else {
        return (
            false,
            Some(format!("path is not utf-8: {}", path.display())),
        );
    };
    // Somebody's checkout is never ours to delete: a branch checked out, or
    // a primary repository (`.git` a directory, never a tool-made worktree).
    // Neither `--force` nor the by-hand fallback below may touch it.
    if path.join(".git").is_dir() || forge_git::git_worktree_has_branch(text) {
        let note = format!(
            "kept worktree {}: it has a branch checked out or is a primary checkout, not a CI-made detached worktree",
            path.display()
        );
        eprintln!("{}", note);
        return (false, Some(note));
    }
    if forge_git::git_worktree_remove_in(repo, text) {
        forge_git::git_worktree_prune_in(repo);
        return (true, None);
    }
    // git refused a detached, tool-made worktree (or the path is no longer
    // a worktree at all) — take the directory out from under it and let prune settle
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
    include!("exec_tests.rs");
}
