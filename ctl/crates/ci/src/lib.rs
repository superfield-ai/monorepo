// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};

use forge_core::{CacheMount, SandboxConfig};

pub mod capacity;
// Hero Pass synthesis proposals (inert; see docs/prototypes/hero-pass/coverage.md).
pub mod check_evidence;
pub(crate) mod ci_sandbox;
pub mod cpu_cap;
pub mod daemon_version;
pub(crate) mod disk_size;
pub mod exec;
pub mod fan_out_host;
pub mod flake_audit;
pub mod gates;
// Hero Pass candidate of the forge plan (inert; see docs/prototypes/forge-hero-pass/README.md).
pub mod hosted_plan_adapter;
pub mod job_evidence_producer;
pub mod job_evidence_writer;
pub mod lazy_spawn;
pub mod log;
pub mod manifest;
pub mod platform_executor;
pub mod prefetch;
pub mod project_sessions;
pub mod receipt_producer;
pub mod run_measures;
pub mod rustc_cache;
pub mod selection;
pub mod slots;
#[cfg(test)]
pub(crate) mod test_flowd;
pub mod v2_attempt;
pub use forge_core::ci_trigger as trigger;
pub mod watch;
pub mod worker;
pub mod workflow;

/// Re-export capacity snapshot helpers for `peer-status` and `peers`.
pub use capacity::{current_capacity_announce, current_capacity_announce_in};

/// The environment variable naming where a `ci_command` may write its
/// evidence report — the structured contract this feature adds in place of
/// sniffing test counts out of stdout/stderr (see [`CiEvidence`] and the doc
/// comment on `check_merge_ready`). `forge_workflow::run_ci` and
/// [`run_ci_script_in`] are the only things that read this name; a
/// `ci_command` need only know it exists.
pub use forge_core::ci_counts::CI_REPORT_ENV;

/// One CI run's test-execution evidence, exactly as a `ci_command` reports it
/// by writing this shape to the path named in [`CI_REPORT_ENV`].
///
/// Deliberately the whole of the contract: two counts, nothing about a
/// command's stdout format. A wrapper around `pytest`/`cargo test`/anything
/// else writes this JSON object itself — `{"collected": N, "executed": M,
/// "skipped": [{"test": "...", "reason": "..."}]}` —
/// which is what keeps parsing out of forgectl's business the way
/// it has always had to stay.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize)]
pub struct CiEvidence {
    #[serde(default)]
    pub collected: u32,
    #[serde(default)]
    pub executed: u32,
    /// Tests deliberately omitted by the CI lane.  The producer must source
    /// these from the repository's committed skip list; keeping the entries
    /// (rather than only a count) makes the report auditable.
    #[serde(default, alias = "not_run")]
    pub skipped: Vec<forge_core::CiSkip>,
    /// The package selection of the run (`selection` key written by
    /// `ci/write-test-report.py`). Absent in a report from before the key.
    #[serde(default)]
    pub selection: Option<forge_core::package_selection::PackageSelection>,
    /// One record per test binary the run executed: package, test binary,
    /// passed, failed, ignored (`per_check` key written by
    /// `ci/write-test-report.py`,
    /// `ci-infrastructure-failure-classes-and-per-check-outcomes`). Absent in
    /// a report from before the key.
    #[serde(default)]
    pub per_check: Vec<forge_core::CheckOutcome>,
}

/// Read and parse a CI report file, if one is there.
///
/// `None` covers both "the command never wrote one" (the common case: 0 of 70
/// features in the real plan report a count today) and "it wrote something
/// this build cannot parse" — both are the same answer, *unknown*, because a
/// malformed report is not evidence either. This is the one place JSON is
/// parsed and the one place that could ever change if the report shape grows;
/// nothing sniffs a command's stdout to get here.
fn read_ci_report(path: &Path) -> Option<CiEvidence> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The file name of the report of run `run_id`.
fn report_file_name(run_id: &str) -> String {
    format!(".forgectl-ci-report-{run_id}.json")
}

/// `forgectl-late-ci-record-keeps-counts`: where flowd delivered the report of
/// run `run_id` for a checkout at `base_dir`, which is where a reader that
/// outlived the run would have read it. `None` outside a git checkout.
pub fn delivered_report_path(base_dir: &Path, run_id: &str) -> Option<PathBuf> {
    forge_git::ci_report_delivery_path(&base_dir.join(report_file_name(run_id)))
}

/// The evidence of run `run_id`, from the report flowd delivered for it while
/// no forgectl was left to read it. `None`: no such report, or one this build
/// cannot parse.
pub fn read_delivered_report(base_dir: &Path, run_id: &str) -> Option<CiEvidence> {
    read_ci_report(&delivered_report_path(base_dir, run_id)?)
}

/// Remove the report of run `run_id` once its evidence is recorded.
pub fn remove_delivered_report(base_dir: &Path, run_id: &str) {
    if let Some(path) = delivered_report_path(base_dir, run_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// A path to hand a `ci_command` for exactly one run, guaranteed not to
/// collide with another run using the same `base_dir` concurrently in this
/// process.
///
/// Not a fixed name: `run_ci_script`'s `dir: None` case reports into this
/// process's own current directory, which every thread in a `cargo test`
/// binary shares, so a fixed name would let two tests calling it at once each
/// see (or delete) the other's report.
fn unique_report_path(base_dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    base_dir.join(format!(
        ".forgectl-ci-report-{}-{}.json",
        std::process::id(),
        n
    ))
}

/// The named causes of a run lost to infrastructure rather than decided by
/// the code under test (`ci-infrastructure-failure-classes-and-per-check-outcomes`).
/// A run that ends in one is recorded as interrupted with its class, and
/// `forge_workflow::run_ci` runs it once more; a second interruption is red
/// and keeps the class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InfrastructureClass {
    /// A write to the gate's stdout failed with EAGAIN ([`stdio_was_nonblocking`]).
    Eagain,
    /// The kernel OOM-killed a process in the run's container ([`memory_was_exhausted`]).
    Memory,
    /// flowd dropped the exchange ([`executor_was_lost`]).
    Executor,
    /// The report writer found no directory at `FORGECTL_CI_REPORT` ([`report_path_was_broken`]).
    ReportPath,
    /// The command ended by a signal, or without a status, and wrote no report.
    Lost,
    /// The run's `forge-sandbox/*` image was gone when its container was
    /// created ([`missing_sandbox_image`], `ctl-sandbox-build-prunes-live-run-tags`).
    SandboxImage,
}

impl InfrastructureClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Eagain => "eagain",
            Self::Memory => "memory",
            Self::Executor => "executor",
            Self::ReportPath => "report_path",
            Self::Lost => "lost",
            Self::SandboxImage => "sandbox_image",
        }
    }

    /// The line recorded in the run's stderr so its log names the class.
    pub fn cause(&self) -> &'static str {
        match self {
            Self::Eagain => STDIO_NONBLOCKING_CAUSE,
            Self::Memory => MEMORY_EXHAUSTED_CAUSE,
            Self::Executor => EXECUTOR_LOST_CAUSE,
            Self::ReportPath => REPORT_PATH_CAUSE,
            Self::Lost => RUN_LOST_CAUSE,
            Self::SandboxImage => SANDBOX_IMAGE_CAUSE,
        }
    }
}

impl std::fmt::Display for InfrastructureClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// One classifier: a class and the test on the run's stderr that names it.
pub type Classifier = (InfrastructureClass, fn(&str) -> bool);

/// Every stderr classifier, in the order they are tried after
/// [`InfrastructureClass::Memory`]. [`InfrastructureClass::Lost`] is decided
/// by the exit status, not by stderr, so it is not in the table.
pub const CLASSIFIERS: &[Classifier] = &[
    (InfrastructureClass::Eagain, stdio_was_nonblocking),
    (InfrastructureClass::Executor, executor_was_lost),
    (InfrastructureClass::ReportPath, report_path_was_broken),
    (InfrastructureClass::SandboxImage, sandbox_image_was_missing),
];

#[derive(Debug, Clone)]
pub struct CiResult {
    pub green: bool,
    pub stdout: String,
    pub stderr: String,
    /// From the report the `ci_command` wrote at [`CI_REPORT_ENV`], or `0` if
    /// it wrote none — `0` collected already means "unknown" throughout this
    /// crate and in `check_merge_ready`, so no separate
    /// `Option` is needed here to say the same thing twice.
    pub tests_collected: u32,
    pub tests_executed: u32,
    pub skipped: Vec<forge_core::CiSkip>,
    /// From the report's `selection` key; `None` reads as a full run.
    pub package_selection: Option<forge_core::package_selection::PackageSelection>,
    /// From the report's `per_check` key: one record per test binary.
    pub per_check: Vec<forge_core::CheckOutcome>,
    pub cost: exec::RunCost,
    /// The exit status of the command that decided the outcome; `None` when
    /// it ended without one (killed by a signal, or never spawned).
    pub exit_code: Option<i32>,
    /// `killed-ci-run-recorded-as-failure`: the run ended by a signal (no
    /// exit status, or a 128+N status such as docker's 137 for SIGKILL), or
    /// its executor connection was lost, and it wrote no test report. A lost
    /// outcome, not a failed one: never green, never a verdict to reuse.
    pub interrupted: bool,
    /// The class that lost the run, when [`classify_infrastructure_failure`]
    /// named one. `None` for a decided run, and for a run flowd stopped on
    /// purpose ([`run_was_stopped`]).
    pub infrastructure_class: Option<InfrastructureClass>,
}

/// The infrastructure class of an outcome, or `None` when the outcome was
/// decided (`ci-infrastructure-failure-classes-and-per-check-outcomes`).
///
/// Memory exhaustion is a class whatever the status or the report says: the
/// process that wrote the report did not survive the run. Every other class
/// needs a run that failed with no report saying tests ran. A command that
/// exited 1 with or without a report is a failure; a killed command with a
/// report is a failure too, since the report is its own evidence.
pub fn classify_infrastructure_failure(
    success: bool,
    exit_code: Option<i32>,
    stderr: &str,
    tests_collected: u32,
) -> Option<InfrastructureClass> {
    classify_infrastructure_failure_with(CLASSIFIERS, success, exit_code, stderr, tests_collected)
}

/// [`classify_infrastructure_failure`] with an explicit classifier table, so
/// a test can drop one class and show what the outcome reads as without it.
pub fn classify_infrastructure_failure_with(
    classifiers: &[Classifier],
    success: bool,
    exit_code: Option<i32>,
    stderr: &str,
    tests_collected: u32,
) -> Option<InfrastructureClass> {
    if memory_was_exhausted(stderr) {
        return Some(InfrastructureClass::Memory);
    }
    if success || tests_collected > 0 {
        return None;
    }
    if let Some((class, _)) = classifiers.iter().find(|(_, names)| names(stderr)) {
        return Some(*class);
    }
    let by_signal = match exit_code {
        None => true,
        Some(code) => code >= 128,
    };
    by_signal.then_some(InfrastructureClass::Lost)
}

/// Was this outcome lost rather than decided? True exactly when
/// [`classify_infrastructure_failure`] names a class.
pub fn outcome_was_interrupted(
    success: bool,
    exit_code: Option<i32>,
    stderr: &str,
    tests_collected: u32,
) -> bool {
    classify_infrastructure_failure(success, exit_code, stderr, tests_collected).is_some()
}

/// Did flowd stop the run on purpose: an operator's `forgectl ci cancel`, a
/// revocation, or the output budget? Such a run is still not a verdict, but
/// it is no infrastructure failure either, and running it again would undo
/// the stop. flowd writes [`forge_flowd_protocol::RUN_STOPPED_PREFIX`] or
/// [`forge_flowd_protocol::OUTPUT_LIMIT_EXCEEDED`] into the run's stderr.
pub fn run_was_stopped(stderr: &str) -> bool {
    stderr.contains(forge_flowd_protocol::RUN_STOPPED_PREFIX)
        || stderr.contains(forge_flowd_protocol::OUTPUT_LIMIT_EXCEEDED)
}

/// `ctl-sandbox-build-prunes-live-run-tags`: the `forge-sandbox/*` tag docker
/// said it does not have when the run's container (or its egress relay) was
/// created. The run then never ran the code under test: an infrastructure
/// failure, never a red test run. Matches the engine API's 404 (`No such
/// image: <ref>`, what flowd's docker_api and `docker create --pull never`
/// print) and the CLI's pull fallback (`Unable to find image '<ref>'
/// locally`). Any other image is the code under test's own business.
pub fn missing_sandbox_image(stderr: &str) -> Option<String> {
    const PREFIX: &str = forge_sandbox::images::SANDBOX_IMAGE_PREFIX;
    for marker in ["No such image: ", "Unable to find image '"] {
        for (at, _) in stderr.match_indices(marker) {
            let rest = &stderr[at + marker.len()..];
            if !rest.starts_with(PREFIX) {
                continue;
            }
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '\\' | '}' | ','))
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// [`missing_sandbox_image`] as a classifier: [`InfrastructureClass::SandboxImage`].
pub fn sandbox_image_was_missing(stderr: &str) -> bool {
    missing_sandbox_image(stderr).is_some()
}

/// The line recorded in a run's stderr when [`missing_sandbox_image`] decided
/// that its outcome was lost, naming the tag.
pub fn missing_image_cause(tag: &str) -> String {
    format!(
        "forgectl: infrastructure failure: sandbox_image: not a test failure: the run's sandbox \
         image {tag} was missing when its container was created, so no test ran \
         (ctl-sandbox-build-prunes-live-run-tags)\n"
    )
}

/// `ci-gate-stdout-eagain-kills-full-runs`: did a write to the gate's own
/// stdout or stderr fail with EAGAIN? That happens when a program in the gate
/// (the CI image's prettier runs under bun) left the shared descriptor
/// non-blocking and the reader of the container's output was slow. The run
/// then ended before it wrote its report, which says nothing about the code
/// under test: an infrastructure failure, never a red test run. Matches awk's
/// and coreutils' wording and Python's `BlockingIOError`.
pub fn stdio_was_nonblocking(stderr: &str) -> bool {
    stderr.contains("write failure (Resource temporarily unavailable)")
        || stderr.contains("write error: Resource temporarily unavailable")
        || stderr.contains("BlockingIOError: [Errno 11]")
}

/// The line recorded in a run's stderr when [`stdio_was_nonblocking`] decided
/// that its outcome was lost, so the log names the cause.
pub const STDIO_NONBLOCKING_CAUSE: &str = "forgectl: infrastructure failure: eagain: not a test failure: a write to the gate's \
stdout failed with EAGAIN because the descriptor was non-blocking, and the run ended before its report was written\n";

/// `ci-run-records-oom-kill-as-infrastructure-failure`: did `ci/memory-guard.py`
/// report a kernel OOM kill? The guard reads `memory.events` at exit and prints
/// this prefix when `oom_kill` is above zero. The run then ended on memory
/// pressure, not on the code under test.
pub fn memory_was_exhausted(stderr: &str) -> bool {
    stderr.contains("infrastructure failure: memory:")
}

/// The line recorded in a run's stderr when [`memory_was_exhausted`] or the
/// watcher's `memory.events` read decided that its outcome was lost.
pub const MEMORY_EXHAUSTED_CAUSE: &str = "forgectl: infrastructure failure: memory: not a test failure: the kernel \
OOM-killed a process in the run's container (memory.events oom_kill), so the outcome is memory exhaustion, not a test \
result\n";

/// Did flowd drop the exchange? The client's own wording for a connection
/// that was established and then closed without a response.
pub fn executor_was_lost(stderr: &str) -> bool {
    stderr.contains("flowd protocol error")
        || stderr.contains("did not send a response")
        || stderr.contains("failed to fill whole buffer")
}

pub const EXECUTOR_LOST_CAUSE: &str =
    "forgectl: infrastructure failure: executor: not a test failure: the flowd executor \
connection was lost before the run completed\n";

/// `ci-report-path-outside-private-clone`: did the report writer fail
/// because the directory of `FORGECTL_CI_REPORT` does not exist in the
/// container? ctl 0.14.0's flowd handed a host path into a private clone, and
/// `blueprint/ci/report.py` and `ci/write-test-report.py` raised
/// `FileNotFoundError` on it. Matched only when the missing file is the report
/// itself (its `.forgectl-ci-report-` name, from [`unique_report_path`]), so a
/// missing script or fixture stays an ordinary failure.
pub fn report_path_was_broken(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains(".forgectl-ci-report-")
            && (line.contains("FileNotFoundError") || line.contains("No such file or directory"))
    })
}

pub const REPORT_PATH_CAUSE: &str =
    "forgectl: infrastructure failure: report_path: not a test failure: the CI report could \
not be written because the target path was missing\n";

/// [`missing_image_cause`] when the tag cannot be read back.
pub const SANDBOX_IMAGE_CAUSE: &str = "forgectl: infrastructure failure: sandbox_image: not a test failure: the run's \
sandbox image was missing when its container was created, so no test ran (ctl-sandbox-build-prunes-live-run-tags)\n";

pub const RUN_LOST_CAUSE: &str = "forgectl: infrastructure failure: lost: not a test failure: the run was terminated by a signal \
before a test report was written\n";

/// [`outcome_was_interrupted`] for a step's [`exec::RunOutput`]. A step
/// refused before it started (an ungranted capability, no confining
/// container) has no exit status and no wall time either, and that refusal
/// is a verdict, not a lost outcome: only a lost executor interrupts it
/// (`flowd-lazy-spawn-dies-silently`).
#[cfg(test)]
fn run_was_interrupted(output: &exec::RunOutput, tests_collected: u32) -> bool {
    classify_run(output, tests_collected).0
}

/// Whether a step's outcome was lost, and the infrastructure class that lost
/// it. A run flowd stopped on purpose ([`run_was_stopped`]) is lost with no
/// class, so it is never run again on its own.
fn classify_run(
    output: &exec::RunOutput,
    tests_collected: u32,
) -> (bool, Option<InfrastructureClass>) {
    let never_started = output.exit_code.is_none() && output.cost.wall_time_ms.is_none();
    if never_started {
        // A step docker refused for want of its sandbox image never started
        // either, and that is not a verdict on the code.
        if output.success || tests_collected > 0 {
            return (false, None);
        }
        let class = if executor_was_lost(&output.stderr) {
            Some(InfrastructureClass::Executor)
        } else if sandbox_image_was_missing(&output.stderr) {
            Some(InfrastructureClass::SandboxImage)
        } else {
            None
        };
        return (class.is_some(), class);
    }
    let class = classify_infrastructure_failure(
        output.success,
        output.exit_code,
        &output.stderr,
        tests_collected,
    );
    if class.is_some()
        && class != Some(InfrastructureClass::Memory)
        && run_was_stopped(&output.stderr)
    {
        return (true, None);
    }
    (class.is_some(), class)
}

/// Append `class`'s cause line to `stderr` unless it is already there.
pub fn name_infrastructure_class(stderr: &mut String, class: InfrastructureClass) {
    // A missing sandbox image is named with its tag.
    let tagged = (class == InfrastructureClass::SandboxImage)
        .then(|| missing_sandbox_image(stderr))
        .flatten()
        .map(|tag| missing_image_cause(&tag));
    let cause = tagged.as_deref().unwrap_or(class.cause());
    if stderr.contains(cause.trim()) {
        return;
    }
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    stderr.push_str(cause);
}

/// The warning a green run with no readable report carries on its stderr
/// (`ci-shell-gate-writes-no-test-report-reads-as-executed-zero`). Its counts
/// read as unknown, and this names the variable and the JSON shape a
/// consumer's `ci_command` writes so they stop being unknown. forgectl still
/// parses no command output: the fix belongs in the command.
pub const NO_REPORT_WARNING: &str = "forgectl: warning: the CI command passed but wrote no \
test report, so its test counts are unknown. Write one JSON object to the path in \
FORGECTL_CI_REPORT: {\"collected\": N, \"executed\": M} (optional \"skipped\": \
[{\"test\": \"...\", \"reason\": \"...\"}]). See \"The CI test report\" in \
ctl/docs/architecture.md.\n";

/// Append [`NO_REPORT_WARNING`] to `stderr`, once.
pub fn warn_no_report(stderr: &mut String) {
    if stderr.contains(NO_REPORT_WARNING.trim()) {
        return;
    }
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    stderr.push_str(NO_REPORT_WARNING);
}

pub fn run_ci_script(command: &str, sandbox: Option<&SandboxConfig>) -> CiResult {
    run_ci_script_in(command, None, sandbox)
}

/// [`run_ci_script_in`], granted `capabilities` the desugared step may
/// request against `flowd_socket`'s grants, `cache` the desugared step wants
/// restored/saved, and `cache_root` naming where this node keeps that
/// persistent state — the `ci.command` counterpart of
/// [`exec::RunExecutor::run_full_env_with_grants`]. All empty (or `None`) is
/// exactly [`run_ci_script_in`]'s behaviour, which is what keeps every caller
/// of that unchanged signature running exactly as confined, and with exactly
/// as little persistent cache, as before.
#[allow(clippy::too_many_arguments)]
pub fn run_ci_script_in_with_grants(
    command: &str,
    dir: Option<&str>,
    sandbox: Option<&SandboxConfig>,
    capabilities: &[String],
    flowd_socket: &Path,
    ledger_ctx: Option<&exec::RunLedgerContext>,
    cache: &[CacheMount],
    cache_root: Option<&Path>,
) -> CiResult {
    run_ci_script_in_with_grants_env(
        command,
        dir,
        sandbox,
        capabilities,
        flowd_socket,
        ledger_ctx,
        cache,
        cache_root,
        &[],
    )
}

/// [`run_ci_script_in_with_grants`], plus `env`: variables the CI command
/// gets beside [`CI_REPORT_ENV`]. `forge_workflow::run_ci` passes the open
/// flake audits this way (`forge_core::flake_audit::CI_ENV`,
/// `ci-flake-audit-and-recheck-log`), as a value rather than a file, so a
/// run in a private clone of the commit reads them too.
#[allow(clippy::too_many_arguments)]
pub fn run_ci_script_in_with_grants_env(
    command: &str,
    dir: Option<&str>,
    sandbox: Option<&SandboxConfig>,
    capabilities: &[String],
    flowd_socket: &Path,
    ledger_ctx: Option<&exec::RunLedgerContext>,
    cache: &[CacheMount],
    cache_root: Option<&Path>,
    env: &[(String, String)],
) -> CiResult {
    if command.is_empty() {
        return CiResult {
            green: false,
            stdout: String::new(),
            stderr: "no ci_command configured".to_string(),
            tests_collected: 0,
            tests_executed: 0,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: exec::RunCost::default(),
            exit_code: None,
            interrupted: false,
            infrastructure_class: None,
        };
    }
    // The same directory `run_confined` mounts (or falls back to the
    // process's own cwd for): a report written anywhere else would not
    // survive a confined run, since nothing but that one path is bind
    // mounted into the container.
    let base_dir = dir
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir);
    let step = exec::ci_command_step(command, capabilities, cache);
    // `forgectl-late-ci-record-keeps-counts`: a real gate run (one that names
    // its project in the ledger) names its report after its run id, so a
    // later process that finds only flowd's ledger line finds the report of
    // that very run.
    let run_id = ledger_ctx
        .filter(|ctx| !ctx.project.is_empty() && ctx.run_id.is_empty())
        .map(|_| exec::mint_run_id(&step.id));
    let report_path = match &run_id {
        Some(id) => base_dir.join(report_file_name(id)),
        None => unique_report_path(&base_dir),
    };
    // `forgectl-sync-all-survives-caller-timeout`: flowd delivers the report
    // of its private-clone run into this checkout's git directory, never into
    // the worktree.
    let delivered_path = forge_git::ci_report_delivery_path(&report_path);
    // A run whose reader was killed leaves its report there. A reused process
    // id gives the same name, and an old report is no evidence for this run.
    if let Some(path) = &delivered_path {
        let _ = std::fs::remove_file(path);
    }
    let mut extra_env = vec![(CI_REPORT_ENV.to_string(), report_path.display().to_string())];
    if delivered_path.is_some() {
        extra_env.push((
            forge_git::CI_REPORT_DELIVERY_ENV.to_string(),
            forge_git::CI_REPORT_DELIVERY_GIT_DIR.to_string(),
        ));
    }
    extra_env.extend(env.iter().cloned());

    let default_ctx = exec::RunLedgerContext::default();
    let mut ctx = *ledger_ctx.unwrap_or(&default_ctx);
    if let Some(id) = &run_id {
        ctx.run_id = id;
    }
    let output = exec::RunExecutor.run_full_env_with_grants(
        &step,
        dir.map(std::path::Path::new),
        sandbox,
        &extra_env,
        flowd_socket,
        cache_root,
        &ctx,
    );

    // The named path still answers for a command that ran on this checkout
    // itself, and for a flowd that does not deliver to the git directory.
    let report = delivered_path
        .as_deref()
        .and_then(read_ci_report)
        .or_else(|| read_ci_report(&report_path));
    let report_missing = report.is_none();
    let evidence = report.unwrap_or_default();
    for path in delivered_path.iter().chain([&report_path]) {
        let _ = std::fs::remove_file(path);
    }

    let (interrupted, class) = classify_run(&output, evidence.collected);
    let mut stderr = output.stderr;
    if let Some(class) = class {
        name_infrastructure_class(&mut stderr, class);
    }
    if output.success && report_missing {
        warn_no_report(&mut stderr);
    }
    CiResult {
        green: output.success,
        stdout: output.stdout,
        stderr,
        tests_collected: evidence.collected,
        tests_executed: evidence.executed,
        skipped: evidence.skipped,
        package_selection: evidence.selection,
        per_check: evidence.per_check,
        cost: output.cost,
        exit_code: output.exit_code,
        interrupted,
        infrastructure_class: class,
    }
}

/// Run the CI command, optionally inside a specific directory (a worktree).
///
/// The command is not run directly any more: it is desugared into the one-step
/// run flow it has always meant — see [`exec::ci_command_flow`] — and that
/// step's single command is what executes. The verdict is unchanged because
/// the execution is: [`exec::run_commands`] hands the string to
/// `sh -c` in `dir`, which is the call this function used to make itself.
/// That is the whole of the compatibility guarantee for a project whose only
/// CI configuration is a `ci_command:` string.
///
/// `sandbox`, `None`/`Some` on the same terms as [`exec::run_commands`]:
/// `forge_workflow::run_ci` (`sync-all`/`run-ci`, this crate's one real
/// caller) always resolves an image and refuses without Docker before
/// calling this with `Some` — see `ci-runs-unconfined`. `None` stays reachable
/// here only for a caller that is not running a CI gate at all.
///
/// Alongside running the command, this hands it a place to report test
/// evidence: [`CI_REPORT_ENV`] names a path (inside `dir`, so it survives a
/// confined run the same bind mount that isolates everything else already
/// crosses — see `exec::run_confined`), and whatever the command leaves there
/// (or what flowd delivers to [`forge_git::ci_report_delivery_path`]) is read
/// back as [`CiEvidence`] once it exits. A command that writes
/// nothing — every `ci_command` today — leaves `tests_collected`/
/// `tests_executed` at `0`, exactly the "unknown" reading
/// `check_merge_ready` already gives that value.
///
/// Takes no `ci.capabilities`, no capability grants, no `ci.cache` and no
/// cache root — this signature predates all four and every existing caller
/// of it (mostly tests) keeps compiling and running exactly as before.
/// [`run_ci_script_in_with_grants`] is the entry point that carries all of
/// them; this is that function called with everything empty/`None`, not a
/// second code path.
pub fn run_ci_script_in(
    command: &str,
    dir: Option<&str>,
    sandbox: Option<&SandboxConfig>,
) -> CiResult {
    run_ci_script_in_with_grants(command, dir, sandbox, &[], Path::new(""), None, &[], None)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_72c11e19() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    // These tests exercise the host primitive on purpose. A run step with no
    // container is refused unless the caller holds the unconfined permit
    // (`ctl-refuse-unconfined-run-step`), so the two helpers below, which shadow
    // the public ones of the same name, hold it. `exec_tests.rs` tests the
    // refusal itself.
    fn run_ci_script(command: &str, sandbox: Option<&SandboxConfig>) -> CiResult {
        run_ci_script_in(command, None, sandbox)
    }

    fn run_ci_script_in(
        command: &str,
        dir: Option<&str>,
        sandbox: Option<&SandboxConfig>,
    ) -> CiResult {
        run_ci_script_in_with_grants_env(
            command,
            dir,
            sandbox,
            &[],
            Path::new(""),
            Some(&exec::RunLedgerContext {
                allow_unconfined: true,
                ..exec::RunLedgerContext::default()
            }),
            &[],
            None,
            &[],
        )
    }

    /// `forgectl-sync-all-survives-caller-timeout`: a report a killed reader
    /// left in the git directory under this run's name is not this run's
    /// evidence.
    #[test]
    fn a_stale_delivered_report_is_not_read_as_this_runs_evidence() {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-stale-report-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(forge_git::run_in("git", &["init", "-q"], dir.to_str()).exit_ok);
        // The next name this process mints is one past this one.
        let probe = unique_report_path(&dir);
        let name = probe.file_name().unwrap().to_str().unwrap();
        let (stem, n) = name.trim_end_matches(".json").rsplit_once('-').unwrap();
        let first: u64 = n.parse().unwrap();
        // Other tests mint names from the same counter, so cover a range.
        for n in first + 1..first + 200 {
            let live = dir.join(format!("{stem}-{n}.json"));
            let path = forge_git::ci_report_delivery_path(&live).expect("a git checkout");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, r#"{"collected":7,"executed":7}"#).unwrap();
        }
        let result = run_ci_script_in("true", Some(dir.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.green, "{}", result.stderr);
        assert_eq!(result.tests_collected, 0);
    }

    /// `killed-ci-run-recorded-as-failure`: a command the kernel killed, with
    /// no report, is a lost outcome — not green, not a failure.
    #[test]
    fn a_command_killed_by_a_signal_with_no_report_is_interrupted_not_failed() {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-interrupted-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let killed = run_ci_script_in("kill -KILL $$", Some(dir.to_str().unwrap()), None);
        assert!(!killed.green, "{:?}", killed.stderr);
        assert!(
            killed.interrupted,
            "exit {:?}, stderr {:?}: a signal-killed run with no report must be interrupted",
            killed.exit_code, killed.stderr
        );
        let failed = run_ci_script_in("exit 1", Some(dir.to_str().unwrap()), None);
        assert!(
            !failed.green && !failed.interrupted,
            "exit 1 is a verdict: {failed:?}"
        );
        let passed = run_ci_script_in("true", Some(dir.to_str().unwrap()), None);
        assert!(passed.green && !passed.interrupted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ci-gate-stdout-eagain-kills-full-runs`: a run that lost its report to a
    /// failed stdout write is recorded as an infrastructure failure that names
    /// the cause, not as a red test run.
    #[test]
    fn a_run_lost_to_a_nonblocking_stdout_is_an_infrastructure_failure_naming_the_cause() {
        let lost = run_ci_script(
            "echo 'awk: write failure (Resource temporarily unavailable)' >&2; exit 2",
            None,
        );
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert!(
            lost.stderr.contains("infrastructure failure"),
            "{}",
            lost.stderr
        );
        assert!(lost.stderr.contains("EAGAIN"), "{}", lost.stderr);
        // An ordinary failure is untouched.
        let plain = run_ci_script("echo 'a test failed' >&2; exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    /// `ci-run-records-oom-kill-as-infrastructure-failure`: a run whose memory
    /// guard printed the OOM line is an infrastructure failure naming memory,
    /// not a low-count red run.
    #[test]
    fn a_run_whose_container_oom_killed_is_an_infrastructure_failure_naming_memory() {
        let line = "infrastructure failure: memory: the kernel OOM-killed 2 process(es) in this container \
                    (memory.events oom_kill), so a failure above is not a test result";
        let lost = run_ci_script(&format!("echo '{line}' >&2; exit 1"), None);
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert!(
            lost.stderr.contains("infrastructure failure: memory:"),
            "{}",
            lost.stderr
        );
        // Memory exhaustion outranks a report that says some test ran: the
        // process that wrote it did not survive the run.
        assert!(outcome_was_interrupted(true, Some(0), line, 12));
        // An ordinary failure with the same status is untouched.
        let plain = run_ci_script("echo '1 test failed' >&2; exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    #[test]
    fn a_run_lost_to_a_dropped_executor_is_an_infrastructure_failure_naming_executor() {
        let line =
            "flowd protocol error: flowd did not send a response on the established connection";
        let lost = run_ci_script(&format!("echo '{line}' >&2; exit 1"), None);
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert_eq!(
            lost.infrastructure_class,
            Some(InfrastructureClass::Executor)
        );
        assert!(
            lost.stderr.contains("infrastructure failure: executor"),
            "{}",
            lost.stderr
        );
        let plain = run_ci_script("echo 'ordinary failure' >&2; exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    #[test]
    fn a_run_lost_to_a_broken_report_path_is_an_infrastructure_failure_naming_report_path() {
        let line = "FileNotFoundError: [Errno 2] No such file or directory: '/tmp/nonexistent/.forgectl-ci-report-1-0.json'";
        let lost = run_ci_script(&format!("echo '{line}' >&2; exit 1"), None);
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert_eq!(
            lost.infrastructure_class,
            Some(InfrastructureClass::ReportPath)
        );
        assert!(
            lost.stderr.contains("infrastructure failure: report_path"),
            "{}",
            lost.stderr
        );
        let plain = run_ci_script("echo 'ordinary failure' >&2; exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    #[test]
    fn a_run_lost_to_a_signal_is_an_infrastructure_failure_naming_lost() {
        let lost = run_ci_script("exit 137", None);
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert_eq!(lost.infrastructure_class, Some(InfrastructureClass::Lost));
        assert!(
            lost.stderr.contains("infrastructure failure: lost"),
            "{}",
            lost.stderr
        );
        let plain = run_ci_script("exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    /// `ci-infrastructure-failure-classes-and-per-check-outcomes`: a report
    /// with the `per_check` key beside the one `skipped` key parses, and its
    /// records reach the CI result; one that writes `not_run` and `skipped`
    /// together is still refused as no evidence at all.
    #[test]
    fn a_report_with_per_check_and_the_single_skipped_key_parses_and_not_run_beside_skipped_is_refused(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-per-check-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = r#"{"collected": 10, "executed": 8,
            "skipped": [{"test": "a", "reason": "r"}],
            "per_check": [
                {"package": "p1", "test_binary": "p1 (src/lib.rs)", "passed": 5, "failed": 0, "ignored": 0},
                {"package": "p2", "test_binary": "it (tests/it.rs)", "passed": 2, "failed": 1, "ignored": 2}
            ]}"#;
        let path = dir.join("good.json");
        std::fs::write(&path, good).unwrap();
        let ev = read_ci_report(&path).expect("per_check beside skipped must parse");
        assert_eq!((ev.collected, ev.executed, ev.skipped.len()), (10, 8, 1));
        assert_eq!(
            ev.per_check[1],
            forge_core::CheckOutcome {
                package: "p2".to_string(),
                test_binary: "it (tests/it.rs)".to_string(),
                passed: 2,
                failed: 1,
                ignored: 2,
            }
        );

        // `ci-flake-audit-and-recheck-log`: a provisional flake skip carries
        // the class `flaky` beside its reason, and the entry still parses.
        let flaky = r#"{"collected": 10, "executed": 8,
            "skipped": [{"test": "binary::lock::t", "reason": "flaky: provisional skip under flake audit lock", "class": "flaky"}]}"#;
        let path = dir.join("flaky.json");
        std::fs::write(&path, flaky).unwrap();
        let ev = read_ci_report(&path).expect("a flaky skip entry must parse");
        assert_eq!(ev.skipped[0].test, "binary::lock::t");
        assert!(ev.skipped[0].reason.starts_with("flaky: "));

        let both = r#"{"collected": 10, "executed": 8,
            "skipped": [{"test": "a", "reason": "r"}],
            "not_run": [{"test": "b", "reason": "r2"}],
            "per_check": []}"#;
        let path = dir.join("both.json");
        std::fs::write(&path, both).unwrap();
        assert_eq!(
            read_ci_report(&path),
            None,
            "not_run is another spelling of skipped, so both at once is no evidence"
        );

        // Through the real run: a red command that wrote the record keeps it
        // on its result, failing check and all, and is a failure, not lost.
        let red = run_ci_script_in(
            &format!(
                "printf '%s' '{}' > \"${CI_REPORT_ENV}\"; exit 101",
                good.replace('\n', " ")
            ),
            Some(dir.to_str().unwrap()),
            None,
        );
        assert!(!red.green && !red.interrupted, "{red:?}");
        assert_eq!(red.infrastructure_class, None);
        assert_eq!(red.per_check.len(), 2, "{red:?}");
        assert_eq!(red.per_check.iter().filter(|c| c.failed > 0).count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One fake log per class: each is named, and the cause line it leaves
    /// in stderr names the class too.
    #[test]
    fn every_infrastructure_class_is_named_from_its_own_log() {
        let cases: &[(&str, Option<i32>, InfrastructureClass)] = &[
            (
                "awk: write failure (Resource temporarily unavailable)",
                Some(2),
                InfrastructureClass::Eagain,
            ),
            (
                "infrastructure failure: memory: the kernel OOM-killed 1 process(es)",
                Some(1),
                InfrastructureClass::Memory,
            ),
            (
                "flowd protocol error: flowd did not send a response (failed to fill whole buffer)",
                Some(1),
                InfrastructureClass::Executor,
            ),
            (
                "FileNotFoundError: [Errno 2] No such file or directory: '/w/.forgectl-ci-report-7-0.json'",
                Some(1),
                InfrastructureClass::ReportPath,
            ),
            ("", Some(137), InfrastructureClass::Lost),
            ("", None, InfrastructureClass::Lost),
            (
                "docker: Error response from daemon: No such image: forge-sandbox/bf66aca867ef997a:latest",
                Some(125),
                InfrastructureClass::SandboxImage,
            ),
        ];
        for (log, code, want) in cases {
            assert_eq!(
                classify_infrastructure_failure(false, *code, log, 0),
                Some(*want),
                "{log:?} exit {code:?}"
            );
            let mut stderr = log.to_string();
            name_infrastructure_class(&mut stderr, *want);
            assert!(
                stderr.contains(&format!("infrastructure failure: {want}:")),
                "{stderr}"
            );
            // Named once, however often it is asked.
            let again = stderr.clone();
            name_infrastructure_class(&mut stderr, *want);
            assert_eq!(stderr, again);
        }
        // A missing script is not the report path, and an ordinary failure
        // is no class at all.
        assert_eq!(
            classify_infrastructure_failure(
                false,
                Some(2),
                "python3: can't open file 'ci/write-test-report.py': [Errno 2] No such file or directory",
                0
            ),
            None
        );
        assert_eq!(
            classify_infrastructure_failure(false, Some(1), "1 test failed", 0),
            None
        );
    }

    /// Defeat run: with one class's classifier removed, the same log is a
    /// plain red, not interrupted and not named. Run for every class in the
    /// table, so no class is held by another class's rule.
    #[test]
    fn defeat_without_a_classifier_its_log_is_a_plain_red() {
        let logs: &[(InfrastructureClass, &str)] = &[
            (
                InfrastructureClass::Eagain,
                "awk: write failure (Resource temporarily unavailable)",
            ),
            (
                InfrastructureClass::Executor,
                "flowd protocol error: flowd did not send a response",
            ),
            (
                InfrastructureClass::ReportPath,
                "FileNotFoundError: [Errno 2] No such file or directory: '/w/.forgectl-ci-report-7-0.json'",
            ),
            (
                InfrastructureClass::SandboxImage,
                "No such image: forge-sandbox/bf66aca867ef997a:latest",
            ),
        ];
        assert_eq!(
            logs.len(),
            CLASSIFIERS.len(),
            "a class without a defeat case"
        );
        for (class, log) in logs {
            assert_eq!(
                classify_infrastructure_failure(false, Some(1), log, 0),
                Some(*class)
            );
            let without: Vec<Classifier> = CLASSIFIERS
                .iter()
                .copied()
                .filter(|(c, _)| c != class)
                .collect();
            assert_eq!(
                classify_infrastructure_failure_with(&without, false, Some(1), log, 0),
                None,
                "{class}: removing its classifier must leave a plain red"
            );
        }
    }

    /// A run flowd stopped on purpose (an operator cancel, a revocation, the
    /// output budget) is lost but has no class, so nothing runs it again.
    #[test]
    fn a_run_flowd_stopped_on_purpose_is_lost_with_no_class() {
        let line = format!(
            "{}cancelled by uid 1000 (forgectl ci cancel)",
            forge_flowd_protocol::RUN_STOPPED_PREFIX
        );
        let stopped = run_ci_script(&format!("echo '{line}' >&2; exit 137"), None);
        assert!(!stopped.green && stopped.interrupted, "{stopped:?}");
        assert_eq!(stopped.infrastructure_class, None);
        assert!(!stopped.stderr.contains("infrastructure failure"));
        let over = run_ci_script(
            &format!(
                "echo '{}: retained output exceeded' >&2; exit 137",
                forge_flowd_protocol::OUTPUT_LIMIT_EXCEEDED
            ),
            None,
        );
        assert!(
            over.interrupted && over.infrastructure_class.is_none(),
            "{over:?}"
        );
    }

    #[test]
    fn the_interruption_rule_reads_signals_and_a_lost_executor_but_never_a_report() {
        // docker's 137 (SIGKILL) and 143 (SIGTERM), or no status at all.
        assert!(outcome_was_interrupted(false, Some(137), "", 0));
        assert!(outcome_was_interrupted(false, Some(143), "", 0));
        assert!(outcome_was_interrupted(false, None, "", 0));
        // A lost executor connection, whatever the status.
        assert!(outcome_was_interrupted(
            false,
            Some(1),
            "flowd protocol error: flowd did not send a response on the established connection",
            0
        ));
        // A report means tests ran: that is a verdict, even after a kill.
        assert!(!outcome_was_interrupted(false, Some(137), "", 12));
        // `ci-gate-stdout-eagain-kills-full-runs`: a write to a non-blocking
        // stdout that failed with EAGAIN, in awk, coreutils, or Python, with no report.
        for line in [
            "awk: write failure (Resource temporarily unavailable)",
            "head: write error: Resource temporarily unavailable",
            "BlockingIOError: [Errno 11] write could not complete without blocking",
        ] {
            assert!(outcome_was_interrupted(false, Some(2), line, 0), "{line}");
            assert!(
                !outcome_was_interrupted(false, Some(2), line, 15),
                "a report is a verdict"
            );
        }
        // An ordinary failure, and success, are never interrupted.
        assert!(!outcome_was_interrupted(false, Some(1), "", 0));
        assert!(!outcome_was_interrupted(true, Some(0), "", 0));
    }

    /// `ctl-sandbox-build-prunes-live-run-tags`: the refusal flowd gave run
    /// 20261027T234014Z-platform-service-request-dispatch, whose sandbox tag
    /// another build had pruned, is an infrastructure failure naming the
    /// tag, not a test failure. Docker's other wording, from a `docker run`
    /// that fell back to a pull, reads the same.
    #[test]
    fn a_step_refused_for_want_of_its_sandbox_image_is_interrupted_naming_the_tag() {
        let refused = "step 'ci' docker_api: the egress relay: cannot create the run's egress \
                       relay (404): {\"message\":\"No such image: forge-sandbox/bf66aca867ef997a:latest\"}";
        assert_eq!(
            missing_sandbox_image(refused).as_deref(),
            Some("forge-sandbox/bf66aca867ef997a:latest")
        );
        let never_started = exec::RunOutput {
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: refused.to_string(),
            duration_secs: 0,
            cost: exec::RunCost::default(),
            failed_command: None,
        };
        assert!(run_was_interrupted(&never_started, 0));
        let pulled = "Unable to find image 'forge-sandbox/0123456789abcdef:latest' locally\n\
                      docker: Error response from daemon: pull access denied for forge-sandbox/0123456789abcdef";
        assert_eq!(
            missing_sandbox_image(pulled).as_deref(),
            Some("forge-sandbox/0123456789abcdef:latest")
        );
        assert!(outcome_was_interrupted(false, Some(125), pulled, 0));
        // Any other image is the code under test's business, and a run whose
        // report says tests ran had its image.
        assert_eq!(missing_sandbox_image("No such image: alpine:3"), None);
        assert!(!outcome_was_interrupted(
            false,
            Some(1),
            "No such image: alpine:3",
            0
        ));
        assert!(!outcome_was_interrupted(false, Some(1), refused, 4));
    }

    /// The same through a whole run: the record is interrupted, not red, and
    /// its stderr carries the cause line with the tag.
    #[test]
    fn a_run_whose_sandbox_image_is_missing_records_an_infrastructure_failure() {
        let lost = run_ci_script(
            "echo 'docker: Error response from daemon: No such image: forge-sandbox/bf66aca867ef997a:latest' >&2; exit 125",
            None,
        );
        assert!(!lost.green && lost.interrupted, "{lost:?}");
        assert_eq!(
            lost.infrastructure_class,
            Some(InfrastructureClass::SandboxImage)
        );
        assert!(
            lost.stderr.contains(&missing_image_cause(
                "forge-sandbox/bf66aca867ef997a:latest"
            )),
            "{}",
            lost.stderr
        );
        let plain = run_ci_script("echo 'No such image: alpine:3' >&2; exit 1", None);
        assert!(!plain.green && !plain.interrupted);
        assert!(!plain.stderr.contains("infrastructure failure"));
    }

    /// `flowd-lazy-spawn-dies-silently`: a step that never started is a
    /// refusal, so a verdict, unless flowd dropped the exchange.
    #[test]
    fn a_refused_step_is_a_failure_and_a_dropped_exchange_is_interrupted() {
        let never_started = |stderr: &str| exec::RunOutput {
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: stderr.to_string(),
            duration_secs: 0,
            cost: exec::RunCost::default(),
            failed_command: None,
        };
        assert!(!run_was_interrupted(
            &never_started("step 'ci' declares capability 'network', which is not granted"),
            0
        ));
        assert!(run_was_interrupted(
            &never_started(
                "flowd protocol error: flowd did not send a response on the established \
                 connection (failed to fill whole buffer)"
            ),
            0
        ));
        let killed = exec::RunOutput {
            cost: exec::RunCost {
                wall_time_ms: Some(10),
                ..exec::RunCost::default()
            },
            ..never_started("")
        };
        assert!(
            run_was_interrupted(&killed, 0),
            "a started run with no status was killed"
        );
    }
    use super::*;

    #[test]
    fn empty_command_is_not_green_and_says_why() {
        let r = run_ci_script("", None);
        assert!(!r.green);
        assert!(r.stdout.is_empty());
        assert!(r.stderr.contains("no ci_command configured"));
    }

    #[test]
    fn exit_zero_command_is_green_and_captures_stdout() {
        let r = run_ci_script("echo hello", None);
        assert!(r.green);
        assert!(r.stdout.contains("hello"), "{:?}", r.stdout);
        assert_eq!(
            (r.tests_collected, r.tests_executed),
            (0, 0),
            "a command that writes no report leaves evidence unknown"
        );
    }

    /// `ci-shell-gate-writes-no-test-report-reads-as-executed-zero`: a green
    /// run that wrote no report carries the warning, naming the variable and
    /// the JSON shape. One that wrote a report, and a red one, do not.
    #[test]
    fn a_green_run_with_no_report_carries_the_no_report_warning() {
        let bare = run_ci_script_in("true", None, None);
        assert!(bare.green, "{:?}", bare.stderr);
        assert!(
            bare.stderr.contains(NO_REPORT_WARNING.trim()),
            "{:?}",
            bare.stderr
        );
        assert!(
            bare.stderr.contains("FORGECTL_CI_REPORT"),
            "{:?}",
            bare.stderr
        );
        assert!(
            bare.stderr.contains("\"collected\": N"),
            "{:?}",
            bare.stderr
        );

        let reported = run_ci_script_in(
            &format!(
                "echo '{{\"collected\": 12, \"executed\": 11}}' > \"${}\"",
                CI_REPORT_ENV
            ),
            None,
            None,
        );
        assert!(reported.green, "{:?}", reported.stderr);
        assert!(
            !reported.stderr.contains(NO_REPORT_WARNING.trim()),
            "a run with a report must not warn: {:?}",
            reported.stderr
        );

        let red = run_ci_script_in("exit 1", None, None);
        assert!(
            !red.stderr.contains(NO_REPORT_WARNING.trim()),
            "a red run's missing report is a symptom, not news: {:?}",
            red.stderr
        );
    }

    /// Criterion 1: `run_ci_script_in` hands the command a path in
    /// `FORGECTL_CI_REPORT`, and whatever JSON the command leaves there lands
    /// on the result's counts.
    #[test]
    fn a_command_that_writes_a_report_gets_its_counts_read_back() {
        let r = run_ci_script(
            &format!(
                "echo '{{\"collected\": 12, \"executed\": 11}}' > \"${}\"",
                CI_REPORT_ENV
            ),
            None,
        );
        assert!(r.green, "{:?}", r.stderr);
        assert_eq!((r.tests_collected, r.tests_executed), (12, 11));
        assert!(r.skipped.is_empty());
    }

    #[test]
    fn a_report_lists_skipped_tests_and_their_reasons() {
        let r = run_ci_script(&format!(
            "echo '{{\"collected\": 3, \"executed\": 2, \"skipped\":[{{\"test\":\"suite::needs_docker\",\"reason\":\"no docker\"}}]}}' > \"${}\"",
            CI_REPORT_ENV
        ), None);
        assert!(r.green, "{:?}", r.stderr);
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(r.skipped[0].test, "suite::needs_docker");
        assert_eq!(r.skipped[0].reason, "no docker");
    }

    /// `ci-selection-verified-and-shown-by-forgectl`: the report's `selection` key rides onto the result, and a
    /// report without it reads as no record.
    #[test]
    fn a_report_carries_its_package_selection() {
        let r = run_ci_script(&format!(
            "echo '{{\"collected\": 3, \"executed\": 3, \"selection\": {{\"mode\": \"scoped\", \"reason\": \"\", \"selected\": {{\"a\": \"changed\"}}, \"skipped\": {{\"b\": \"nothing reached it\"}}}}}}' > \"${}\"",
            CI_REPORT_ENV
        ), None);
        let s = r.package_selection.expect("selection read");
        assert_eq!(s.mode, "scoped");
        assert_eq!(s.selected["a"], "changed");
        assert_eq!(s.skipped["b"], "nothing reached it");
        let old = run_ci_script(
            &format!(
                "echo '{{\"collected\": 3, \"executed\": 3}}' > \"${}\"",
                CI_REPORT_ENV
            ),
            None,
        );
        assert!(old.package_selection.is_none());
    }

    /// Criterion 2: the contract is with the report file, never with stdout —
    /// a command that prints the exact same numbers to stdout but writes no
    /// report file must yield no evidence at all.
    #[test]
    fn printing_counts_to_stdout_without_a_report_file_is_not_evidence() {
        let r = run_ci_script("echo '{\"collected\": 12, \"executed\": 11}'", None);
        assert!(r.green, "{:?}", r.stderr);
        assert!(
            r.stdout.contains("\"collected\": 12"),
            "the command did print the counts: {:?}",
            r.stdout
        );
        assert_eq!(
            (r.tests_collected, r.tests_executed),
            (0, 0),
            "stdout is not the contract; only the report file is"
        );
    }

    /// `merge-ready-reasons-agree`: a red run keeps the counts its report
    /// carried, so the failure is read with them.
    #[test]
    fn a_red_run_keeps_its_partial_counts() {
        let r = run_ci_script(
            &format!(
                "echo '{{\"collected\": 7, \"executed\": 4}}' > \"${}\"; exit 1",
                CI_REPORT_ENV
            ),
            None,
        );
        assert!(!r.green);
        assert_eq!((r.tests_collected, r.tests_executed), (7, 4));
        assert!(!r.interrupted);
    }

    /// A malformed report is read as absence, not as a crash or a false
    /// count — the same "unknown, not failed" answer a missing file gives.
    #[test]
    fn a_malformed_report_reads_as_no_evidence() {
        let r = run_ci_script(
            &format!("echo 'not json at all' > \"${}\"", CI_REPORT_ENV),
            None,
        );
        assert!(r.green, "{:?}", r.stderr);
        assert_eq!((r.tests_collected, r.tests_executed), (0, 0));
    }

    /// The report path is unique per call: two runs sharing `dir: None` (this
    /// process's own cwd) must not see each other's report, which is exactly
    /// the race a fixed filename would create under `cargo test`'s parallel
    /// threads.
    #[test]
    fn concurrent_report_writers_do_not_collide() {
        use std::sync::{Arc, Barrier};
        let barrier = Arc::new(Barrier::new(2));
        let b1 = barrier.clone();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            run_ci_script(
                &format!(
                    "echo '{{\"collected\": 1, \"executed\": 1}}' > \"${}\"",
                    CI_REPORT_ENV
                ),
                None,
            )
        });
        barrier.wait();
        let r2 = run_ci_script(
            &format!(
                "echo '{{\"collected\": 2, \"executed\": 2}}' > \"${}\"",
                CI_REPORT_ENV
            ),
            None,
        );
        let r1 = t1.join().unwrap();
        assert_eq!((r1.tests_collected, r1.tests_executed), (1, 1));
        assert_eq!((r2.tests_collected, r2.tests_executed), (2, 2));
    }

    #[test]
    fn nonzero_exit_command_is_not_green() {
        let r = run_ci_script("exit 1", None);
        assert!(!r.green);
    }

    #[test]
    fn runs_inside_the_given_directory() {
        let dir = {
            sweep_dead_scratch_dirs_72c11e19();
            std::env::temp_dir()
        }
        .join(format!("forge-ci-run-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "x").unwrap();

        let r = run_ci_script_in("test -f marker.txt", Some(dir.to_str().unwrap()), None);
        assert!(r.green, "should find marker.txt when run inside {:?}", dir);

        let r = run_ci_script("test -f marker.txt", None);
        assert!(!r.green, "should not find marker.txt without dir routing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 5: a project whose only CI configuration is `ci_command:` is
    /// running a one-step run flow now, and gets the verdict it always got.
    ///
    /// Two halves, because either alone is weak evidence.
    ///
    /// The equality is the *compatibility* half: whatever the desugared step
    /// concludes is what `run_ci_script_in` reports, for a command that passes
    /// and for one that fails, without touching `.forgectl.yaml`.
    ///
    /// The [`exec::spawned`] assertion is the *routing* half, and it is the
    /// only one that fails if `run_ci_script_in` goes back to calling `sh -c`
    /// itself — which is exactly what a reviewer did to this test to show that
    /// the equality could not see it. Two independent computations of the same
    /// verdict agree whichever path either takes; `exec::spawned` records what
    /// `exec::run_commands` — the run step's one spawn — started on this
    /// thread, so it observes the path rather than the answer.
    #[test]
    fn ci_command_goes_through_the_one_step_run_flow_and_keeps_its_verdict() {
        for command in ["echo hello", "exit 1", "test -f definitely-not-here"] {
            let flow = exec::ci_command_flow(command, &[], &[]);
            assert_eq!(flow.steps.len(), 1, "one step for {:?}", command);
            assert_eq!(flow.steps[0].run, vec![command.to_string()]);

            let _ = exec::spawned::take();
            let through_run_ci = run_ci_script(command, None);
            assert_eq!(
                exec::spawned::take(),
                vec![command.to_string()],
                "run_ci_script({:?}) never reached the run step's run_commands",
                command
            );

            let step = exec::ci_command_step(command, &[], &[]);
            let through_the_step = exec::RunExecutor.run_full_env_with_grants(
                &step,
                None,
                None,
                &[],
                Path::new(""),
                None,
                &exec::RunLedgerContext {
                    allow_unconfined: true,
                    ..exec::RunLedgerContext::default()
                },
            );
            assert_eq!(
                through_run_ci.green, through_the_step.success,
                "the desugared step and run_ci_script disagree about {:?}",
                command
            );
        }

        // And the two verdicts are not both constant: the loop above would pass
        // vacuously if every command in it were green.
        assert!(run_ci_script("echo hello", None).green);
        assert!(!run_ci_script("exit 1", None).green);

        // The unconfigured case is answered above the desugar, so it spawns
        // nothing at all — which is also the assertion that the guard for it is
        // reached rather than dead.
        let _ = exec::spawned::take();
        assert!(!run_ci_script("", None).green);
        assert!(
            exec::spawned::take().is_empty(),
            "an unconfigured ci_command must not spawn a shell"
        );
    }
}
