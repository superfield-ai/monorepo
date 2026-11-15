//! `CargoCheck` — structural verification gate for Rust semantic merge.
//!
//! Runs `cargo check` inside a given directory and surfaces any compiler
//! diagnostics.  A merge result that fails `cargo check` is rejected by the
//! semantic merge pipeline before it can be committed. The directory is the
//! scratch directory [`crate::semantic_merge`] extracts and deletes
//! (`docs/git-backed-design.md` §7); `sharp land` has its own gate runner in
//! [`crate::land`].
//!
//! # Design
//!
//! `cargo check --message-format=json` emits one JSON object per line on
//! stdout.  Each line is a `compiler-message` (diagnostic), `build-script-executed`,
//! `compiler-artifact`, or `build-finished` record.  We collect all
//! `compiler-message` entries whose level is `"error"` and surface them as a
//! structured [`CheckResult`].
//!
//! The gate of the Rust library path:
//! `docs/whitepaper.md`, "The merge paths as built".

use crate::error::SharpError;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

// ── Output types ─────────────────────────────────────────────────────────────

/// The outcome of a `cargo check` run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    /// Whether the workspace compiled without errors.
    pub success: bool,
    /// All compiler error diagnostics (empty if `success` is `true`).
    pub errors: Vec<CompilerError>,
}

/// A single compiler error extracted from `cargo check --message-format=json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompilerError {
    /// The diagnostic message text.
    pub message: String,
    /// The file where the error originates, if known.
    pub file: Option<String>,
    /// The 1-based line number, if known.
    pub line: Option<u32>,
    /// The error code (e.g. `E0308`), if present.
    pub code: Option<String>,
}

// ── Internal JSON shapes (cargo --message-format=json) ─────────────────────

#[derive(Deserialize)]
struct CargoMessage {
    reason: String,
    message: Option<CompilerMessagePayload>,
}

#[derive(Deserialize)]
struct CompilerMessagePayload {
    level: String,
    message: String,
    code: Option<DiagnosticCode>,
    spans: Vec<DiagnosticSpan>,
}

#[derive(Deserialize)]
struct DiagnosticCode {
    code: String,
}

#[derive(Deserialize)]
struct DiagnosticSpan {
    file_name: String,
    line_start: u32,
    is_primary: bool,
}

// ── Runners ──────────────────────────────────────────────────────────────────

/// One `cargo check` to run: where, with which build cache.
#[derive(Debug, Clone)]
pub struct CheckRequest {
    /// The directory the check runs in. It is a scratch copy of the merged tree.
    pub workspace_root: PathBuf,
    /// The cargo build cache (`CARGO_TARGET_DIR`), the one writable path.
    pub target_dir: Option<PathBuf>,
    /// The command to run instead of `cargo check`: the land gate and the
    /// projection gate set it (argv, first element the program). `None` is the
    /// merge check, `cargo check --message-format=json --quiet`.
    pub command: Option<Vec<String>>,
    /// Extra environment for a `command` (`SHARP_GATE=1`).
    pub env: Vec<(String, String)>,
    /// A time limit for this request. `None` leaves the runner's own limit.
    pub timeout: Option<Duration>,
}

/// What a runner hands back: cargo's exit status and its two streams.
#[derive(Debug, Clone)]
pub struct CargoOutput {
    pub success: bool,
    /// The exit code, `None` when a signal ended the process.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// A boxed future, so [`CheckRunner`] stays object safe without a macro crate.
pub type CheckFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CargoOutput, SharpError>> + Send + 'a>>;

/// Where a merged tree's `cargo check` runs.
///
/// `cargo check` runs the checked crate's `build.rs` and proc macros, so the
/// runner is the trust boundary of the merge gate. [`SandboxedCheck`] is the
/// default of [`crate::semantic_merge::MergeOptions`]. [`HostCheck`] is the
/// explicit opt-out. A test replaces both with a fake.
pub trait CheckRunner: std::fmt::Debug + Send + Sync {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a>;
}

/// Runs the request on the host, so the checked crate's `build.rs` and proc
/// macros run with the caller's full authority. Use it only on a tree whose
/// code you trust. It is never a default and never a fallback.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostCheck;

impl CheckRunner for HostCheck {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        Box::pin(async move {
            let mut cmd = command_of(req, None);
            if let Some(dir) = &req.target_dir {
                cmd.env("CARGO_TARGET_DIR", dir);
            }
            with_limit(
                req.timeout,
                collect(cmd, &req.workspace_root, "host command"),
            )
            .await
        })
    }
}

/// The environment variable that names the sandbox launcher: a command line
/// (split on whitespace) that Sharp puts in front of `cargo check`.
pub const SANDBOX_ENV: &str = "SHARP_CHECK_SANDBOX";
/// Seconds the sandboxed check may run. Default [`DEFAULT_SANDBOX_TIMEOUT_SECS`].
pub const SANDBOX_TIMEOUT_ENV: &str = "SHARP_CHECK_SANDBOX_TIMEOUT_SECS";
/// The default time limit of a sandboxed check.
pub const DEFAULT_SANDBOX_TIMEOUT_SECS: u64 = 600;

/// Runs `cargo check` through an operator-named sandbox launcher, or refuses.
///
/// Sharp is standalone and links no Superfield crate (`docs/git-backed-design.md`
/// §2.2), so it cannot link `forge-sandbox` or fastenv. It starts the launcher
/// as a child process, as it starts the gate command. The launcher is run as
/// `<launcher...> cargo check --message-format=json --quiet` in the scratch
/// directory, with these variables set for it to turn into mounts:
/// `SHARP_SANDBOX_WORKSPACE` (mount read-only), `SHARP_SANDBOX_TARGET` (the one
/// writable mount), and `CARGO_HOME` when set (mount read-only). The launcher
/// must give the check no network and the invoking user's uid. Sharp enforces
/// the time limit and kills the process group.
///
/// With no launcher configured the check is refused with
/// [`SharpError::SandboxUnavailable`]. It never runs on the host instead.
#[derive(Debug, Clone)]
pub struct SandboxedCheck {
    launcher: Option<Vec<String>>,
    timeout: Duration,
}

impl SandboxedCheck {
    /// A runner with an explicit launcher command line, or none (always refuses).
    pub fn new(launcher: Option<Vec<String>>, timeout: Duration) -> Self {
        let launcher = launcher.filter(|l| !l.is_empty());
        Self { launcher, timeout }
    }

    /// Read the launcher from [`SANDBOX_ENV`] and the limit from
    /// [`SANDBOX_TIMEOUT_ENV`].
    pub fn from_env() -> Self {
        let launcher = std::env::var(SANDBOX_ENV)
            .ok()
            .map(|v| v.split_whitespace().map(str::to_string).collect());
        let secs = std::env::var(SANDBOX_TIMEOUT_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SANDBOX_TIMEOUT_SECS);
        Self::new(launcher, Duration::from_secs(secs))
    }
}

impl Default for SandboxedCheck {
    fn default() -> Self {
        Self::from_env()
    }
}

impl CheckRunner for SandboxedCheck {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        Box::pin(async move {
            let Some(launcher) = &self.launcher else {
                return Err(SharpError::SandboxUnavailable(format!(
                    "the merged tree's `cargo check` runs its build.rs and proc macros, so it \
                     runs only in a sandbox, and none is configured: set {SANDBOX_ENV} to a \
                     sandbox launcher command line"
                )));
            };
            let mut cmd = command_of(req, Some(launcher));
            cmd.env("SHARP_SANDBOX_WORKSPACE", &req.workspace_root);
            if let Some(dir) = &req.target_dir {
                cmd.env("SHARP_SANDBOX_TARGET", dir);
                cmd.env("CARGO_TARGET_DIR", dir);
            }
            let limit = req.timeout.unwrap_or(self.timeout);
            with_limit(
                Some(limit),
                collect(cmd, &req.workspace_root, "sandboxed command"),
            )
            .await
        })
    }
}

const CARGO_ARGS: [&str; 3] = ["check", "--message-format=json", "--quiet"];

/// The child to start: the request's command or `cargo check`, behind the
/// launcher when there is one. It leads its own process group.
fn command_of(req: &CheckRequest, launcher: Option<&Vec<String>>) -> tokio::process::Command {
    let mut argv: Vec<String> = launcher.cloned().unwrap_or_default();
    match &req.command {
        Some(c) => argv.extend(c.iter().cloned()),
        None => {
            argv.push("cargo".into());
            argv.extend(CARGO_ARGS.iter().map(|a| a.to_string()));
        }
    }
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.envs(req.env.iter().map(|(k, v)| (k, v)));
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Await `fut` for at most `limit`. A timeout is an error, and dropping the
/// future kills the process group (see [`collect`]).
async fn with_limit(
    limit: Option<Duration>,
    fut: impl Future<Output = Result<CargoOutput, SharpError>>,
) -> Result<CargoOutput, SharpError> {
    match limit {
        None => fut.await,
        Some(d) => match tokio::time::timeout(d, fut).await {
            Ok(r) => r,
            Err(_) => Err(SharpError::CargoCheckProcess(format!(
                "command exceeded {}s",
                d.as_secs()
            ))),
        },
    }
}

/// Kills the child's process group when dropped before the child finished, so
/// a timeout takes the grandchildren with it.
struct GroupKill(Option<u32>);

impl Drop for GroupKill {
    fn drop(&mut self) {
        crate::hooks::kill_process_group(self.0);
    }
}

async fn collect(
    mut cmd: tokio::process::Command,
    dir: &Path,
    what: &str,
) -> Result<CargoOutput, SharpError> {
    let child = cmd
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| SharpError::CargoCheckProcess(format!("failed to spawn {what}: {e}")))?;
    let mut guard = GroupKill(child.id());
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| SharpError::CargoCheckProcess(format!("failed to run {what}: {e}")))?;
    guard.0 = None;
    Ok(CargoOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

// ── Entry point ──────────────────────────────────────────────────────────────

/// Run `cargo check` inside `workspace_root` on the host and return the result.
///
/// The check runs the crate's build scripts and proc macros on the host. A
/// caller gating code it does not trust uses [`run_cargo_check_with`] and a
/// [`SandboxedCheck`].
pub async fn run_cargo_check(workspace_root: &Path) -> Result<CheckResult, SharpError> {
    run_cargo_check_with_target(workspace_root, None).await
}

/// [`run_cargo_check`] with `CARGO_TARGET_DIR` set to `target_dir`, so a
/// scratch directory that is deleted after the check keeps its build cache.
/// `None` leaves the environment alone.
pub async fn run_cargo_check_with_target(
    workspace_root: &Path,
    target_dir: Option<&Path>,
) -> Result<CheckResult, SharpError> {
    run_cargo_check_with(&HostCheck, workspace_root, target_dir).await
}

/// Run the check through `runner` and parse its diagnostics.
pub async fn run_cargo_check_with(
    runner: &dyn CheckRunner,
    workspace_root: &Path,
    target_dir: Option<&Path>,
) -> Result<CheckResult, SharpError> {
    let req = CheckRequest {
        workspace_root: workspace_root.to_path_buf(),
        target_dir: target_dir.map(Path::to_path_buf),
        command: None,
        env: Vec::new(),
        timeout: None,
    };
    parse_output(runner.run(&req).await?)
}

fn parse_output(output: CargoOutput) -> Result<CheckResult, SharpError> {
    let mut errors: Vec<CompilerError> = Vec::new();

    for line in output.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: CargoMessage = match serde_json::from_str(line) {
            Ok(m) => m,
            Err(_) => continue, // skip unparseable lines
        };
        if msg.reason != "compiler-message" {
            continue;
        }
        let Some(payload) = msg.message else {
            continue;
        };
        if payload.level != "error" {
            continue;
        }
        // Find primary span for file/line info.
        let primary = payload.spans.iter().find(|s| s.is_primary);
        errors.push(CompilerError {
            message: payload.message,
            file: primary.map(|s| s.file_name.clone()),
            line: primary.map(|s| s.line_start),
            code: payload.code.map(|c| c.code),
        });
    }

    // Also treat a non-zero exit and no structured errors as a generic failure
    // (e.g. cargo itself couldn't parse the manifest).
    if !output.success && errors.is_empty() {
        return Err(SharpError::CargoCheckFailed(output.stderr));
    }

    Ok(CheckResult {
        success: errors.is_empty(),
        errors,
    })
}

impl CheckResult {
    /// Format the errors into a human-readable string for error messages.
    pub fn format_errors(&self) -> String {
        self.errors
            .iter()
            .map(|e| {
                let location = match (&e.file, &e.line) {
                    (Some(f), Some(l)) => format!("{f}:{l}: "),
                    (Some(f), None) => format!("{f}: "),
                    _ => String::new(),
                };
                let code = e
                    .code
                    .as_deref()
                    .map(|c| format!("[{c}] "))
                    .unwrap_or_default();
                format!("{location}{code}{}", e.message)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
