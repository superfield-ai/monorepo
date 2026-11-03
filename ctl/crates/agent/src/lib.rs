//! Spawns headless agent CLIs (Claude Code, Codex, OpenCode, …) as subprocesses
//! and recovers the model's reply from their output.
//!
//! The harness treats every agent vendor as an opaque non-interactive command:
//! give it a prompt, get back text. Vendors are user-registered configs rather
//! than hardcoded integrations, so supporting a new CLI is a registration, not a
//! code change.
//!
//! Commands are spawned with `execve` directly — never through a shell — so
//! prompt text containing quotes, newlines, or shell metacharacters needs no
//! escaping and cannot cause injection.

use forge_core::{PromptDelivery, RegisteredVendor, VendorOutput};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub mod breaker;
pub mod credentials;
pub mod policy;
pub mod presets;
pub mod vault;

/// Placeholder replaced by the prompt under [`PromptDelivery::Arg`].
pub const PROMPT_PLACEHOLDER: &str = "{prompt}";

/// How often a running vendor is polled for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The result of one vendor invocation.
#[derive(Debug, Clone)]
pub struct AgentRun {
    /// The extracted reply — what to feed back into a flow.
    pub reply: String,
    pub stdout: String,
    pub stderr: String,
    /// `None` if the vendor was killed by a signal or the timeout.
    pub exit_code: Option<i32>,
    pub duration: Duration,
    pub timed_out: bool,
    /// Tokens used, if the vendor reports it via `usage_tokens_field`.
    pub tokens_used: Option<u64>,
    /// Cost in USD, if the vendor reports it via `usage_cost_field`.
    pub cost_usd: Option<f64>,
    /// True when the vendor wrote more than `MAX_CAPTURED_OUTPUT_BYTES` to
    /// stdout/stderr and the excess was discarded rather than held in
    /// memory. A truncated stdout will usually also fail `extract_reply`
    /// (cut-off JSON does not parse) — that failure is the real signal;
    /// these flags are for a caller that wants to say why, rather than just
    /// "vendor output was not valid JSON".
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// The vendor's own session id, when its JSON envelope names one. A later
    /// turn can resume that session through [`invoke_resumed`].
    pub session_id: Option<String>,
}

/// Splice a vendor command into a sandbox wrapper at its `{cmd}` token.
///
/// Lives in `forge-sandbox` now — it never knew about prompts or vendors, and
/// `forge-ci` needs the identical splice for a `sh -c <ci command>` under
/// `ci-runs-unconfined`. Re-exported here so every existing caller of
/// `forge_agent::apply_sandbox` keeps working unchanged.
pub use forge_sandbox::apply_sandbox;

/// Build the argument list for a vendor, substituting the prompt where asked.
pub fn render_args(vendor: &RegisteredVendor, prompt: &str) -> Vec<String> {
    match vendor.prompt_delivery {
        PromptDelivery::Arg => vendor
            .args
            .iter()
            .map(|a| a.replace(PROMPT_PLACEHOLDER, prompt))
            .collect(),
        PromptDelivery::Stdin => vendor.args.clone(),
    }
}

/// Harnesses whose CLI can resume a session by id with `--resume <id>`.
const RESUMABLE_HARNESSES: &[&str] = &["claude"];

/// The flag that resumes a session of `vendor`: its own `resume_flag` when
/// set, else `--resume` for a harness in [`RESUMABLE_HARNESSES`].
pub fn resume_flag(vendor: &RegisteredVendor) -> Option<&str> {
    vendor.resume_flag.as_deref().or_else(|| {
        RESUMABLE_HARNESSES
            .contains(&vendor.harness())
            .then_some("--resume")
    })
}

/// The session id a vendor's JSON envelope names, if its output carries one.
pub fn session_of(output: &VendorOutput, stdout: &str) -> Option<String> {
    if !matches!(output, VendorOutput::JsonField(_)) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    value.get("session_id")?.as_str().map(str::to_string)
}

/// Pull the reply out of a vendor's stdout according to its output mode.
pub fn extract_reply(output: &VendorOutput, stdout: &str) -> Result<String, String> {
    match output {
        VendorOutput::Text => Ok(stdout.trim().to_string()),
        VendorOutput::JsonField(field) => {
            let value: serde_json::Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("vendor output was not valid JSON: {}", e))?;
            let found = value
                .get(field)
                .ok_or_else(|| format!("vendor JSON has no field {:?}", field))?;
            match found {
                serde_json::Value::String(s) => Ok(s.clone()),
                other => Ok(other.to_string()),
            }
        }
    }
}

/// Token in a sandbox wrapper replaced by the vendor command and its arguments.
/// Also moved to `forge-sandbox`; re-exported for existing callers.
pub use forge_sandbox::CMD_PLACEHOLDER;

/// Where and how long a vendor invocation may run.
#[derive(Debug, Clone, Default)]
pub struct InvokeOptions {
    /// Kill the vendor after this long. Zero waits indefinitely.
    pub timeout: Duration,
    /// Directory to run the vendor in. Agents act on the filesystem, so this
    /// decides *which checkout* they modify — for feature work it is the
    /// feature's worktree, not wherever the harness happens to be.
    pub cwd: Option<PathBuf>,
    /// Fully-substituted sandbox wrapper argv containing one `{cmd}` token,
    /// which is replaced by the vendor command and its arguments.
    ///
    /// A working directory only says where an agent *starts*; an agent has a
    /// shell and can write anywhere it has permission to. Confinement has to
    /// come from the OS, so the harness runs the vendor under a wrapper
    /// (bubblewrap, a container, …) rather than trusting it to stay put.
    pub sandbox: Option<Vec<String>>,
}

impl InvokeOptions {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            cwd: None,
            sandbox: None,
        }
    }

    pub fn in_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }
}

/// A stop request for the vendor runs made by one worker thread.
///
/// The caller that gave up on a worker (an outer timeout, or a SIGTERM) asks
/// it to stop through this token instead of abandoning the thread. Every
/// `invoke` on that thread reads the token, so a request reaches the vendor
/// and its container without a parameter threaded through the flow engine.
#[derive(Debug, Default)]
pub struct RuntimeCancel {
    requested: std::sync::atomic::AtomicBool,
    /// Vendor runs started under this token and not yet returned.
    live_runs: std::sync::atomic::AtomicUsize,
    unconfirmed: std::sync::Mutex<Option<String>>,
}

/// Marks one vendor run as live until it returns, whatever its outcome.
pub struct RunGuard(std::sync::Arc<RuntimeCancel>);

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.0
            .live_runs
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RuntimeCancel {
    pub fn request(&self) {
        self.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Count a vendor run as live. Taken before `is_requested` is read, so a
    /// stop requested by another thread is seen by either the run or the
    /// waiter, never neither.
    pub fn track_run(self: &std::sync::Arc<Self>) -> RunGuard {
        self.live_runs
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        RunGuard(std::sync::Arc::clone(self))
    }

    /// Whether a vendor run under this token has not yet returned.
    pub fn has_live_run(&self) -> bool {
        self.live_runs.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// Record that a vendor runtime may still be running because its stop
    /// could not be confirmed. The first detail wins.
    pub fn mark_unconfirmed(&self, detail: String) {
        let mut slot = self.unconfirmed.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(detail);
        }
    }

    /// The reason a vendor runtime may still be running, if any stop failed.
    pub fn unconfirmed(&self) -> Option<String> {
        self.unconfirmed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

thread_local! {
    static RUNTIME_CANCEL: std::cell::RefCell<Option<std::sync::Arc<RuntimeCancel>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` on this thread with `cancel` as the stop token its vendor runs
/// read. The previous token is restored afterwards, even on a panic.
pub fn with_runtime_cancel<T>(cancel: std::sync::Arc<RuntimeCancel>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::sync::Arc<RuntimeCancel>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RUNTIME_CANCEL.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let previous = RUNTIME_CANCEL.with(|slot| slot.replace(Some(cancel)));
    let _restore = Restore(previous);
    f()
}

/// The stop token the calling thread's vendor runs read, if any. A caller
/// that hands vendor work to another thread takes this first and passes it to
/// [`with_runtime_cancel_opt`] there, because the token is thread-local.
pub fn current_runtime_cancel() -> Option<std::sync::Arc<RuntimeCancel>> {
    RUNTIME_CANCEL.with(|slot| slot.borrow().clone())
}

/// [`with_runtime_cancel`] when there is a token, a plain call when there is
/// not.
pub fn with_runtime_cancel_opt<T>(
    cancel: Option<std::sync::Arc<RuntimeCancel>>,
    f: impl FnOnce() -> T,
) -> T {
    match cancel {
        Some(cancel) => with_runtime_cancel(cancel, f),
        None => f(),
    }
}

/// Confirm a docker sandbox container is gone. A failure is recorded on the
/// run's stop token, so the caller knows a writer may still be running.
fn confirm_stopped(
    program: &str,
    argv: &[String],
    cancel: Option<&RuntimeCancel>,
) -> Result<(), String> {
    stop_named_sandbox(program, argv).inspect_err(|e| {
        if let Some(cancel) = cancel {
            cancel.mark_unconfirmed(e.clone());
        }
    })
}

/// `ETXTBSY` ("Text file busy") is the kernel refusing to exec a file some
/// process still holds open for writing. A vendor binary written a moment ago
/// hits it whenever any thread of this process forks between the write and
/// the exec: the child inherits the writer's descriptor until it execs
/// itself (`agent-test-fake-binary-etxtbsy`, seen failing CI on 2026-10-18).
/// An upgrade of the vendor CLI mid-run is the same race. The file is
/// complete and correct; only the unrelated holder has to let go, so this
/// waits a bounded ~2 s for it instead of failing the run.
fn spawn_past_text_file_busy(command: &mut Command) -> std::io::Result<std::process::Child> {
    const ETXTBSY: i32 = 26;
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Err(e) if e.raw_os_error() == Some(ETXTBSY) && attempts < 200 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Run a vendor CLI against a prompt and return its reply.
///
/// `timeout` of zero waits indefinitely. On timeout the child is killed and the
/// run is reported with `timed_out: true` rather than as an error, so callers
/// can decide whether to retry.
///
/// A non-zero exit is an error: agent CLIs report real failures that way, and
/// silently feeding a diagnostic back into a flow as if it were a reply would
/// corrupt the run.
pub fn invoke(
    vendor: &RegisteredVendor,
    prompt: &str,
    opts: &InvokeOptions,
) -> Result<AgentRun, String> {
    invoke_argv(vendor, render_args(vendor, prompt), prompt, opts)
}

/// Send one more turn into the vendor session `session_id`, so the agent
/// keeps the context of the turn that named it. Only a vendor with a
/// [`resume_flag`] can do this; any other is refused by name.
pub fn invoke_resumed(
    vendor: &RegisteredVendor,
    session_id: &str,
    prompt: &str,
    opts: &InvokeOptions,
) -> Result<AgentRun, String> {
    let Some(flag) = resume_flag(vendor) else {
        return Err(format!(
            "vendor {} cannot resume a session: its harness {} has no --resume",
            vendor.id,
            vendor.harness()
        ));
    };
    let mut args = render_args(vendor, prompt);
    args.push(flag.to_string());
    args.push(session_id.to_string());
    invoke_argv(vendor, args, prompt, opts)
}

fn invoke_argv(
    vendor: &RegisteredVendor,
    args: Vec<String>,
    prompt: &str,
    opts: &InvokeOptions,
) -> Result<AgentRun, String> {
    let started = Instant::now();
    let timeout = opts.timeout;
    let cancel = current_runtime_cancel();
    let _live = cancel.as_ref().map(|c| c.track_run());
    // A run whose worker was already told to stop never starts a writer.
    if cancel.as_ref().is_some_and(|c| c.is_requested()) {
        return Err(format!(
            "vendor {} not started: its run was cancelled",
            vendor.id
        ));
    }

    if let Some(dir) = &opts.cwd {
        if !dir.is_dir() {
            return Err(format!(
                "working directory does not exist: {}",
                dir.display()
            ));
        }
    }

    // Under a sandbox the wrapper is what we spawn; the vendor becomes its
    // argument. cwd is still set so a wrapper that inherits it lands correctly,
    // but the wrapper is what actually confines the agent.
    let (program, argv) = match &opts.sandbox {
        Some(wrapper) => apply_sandbox(wrapper, &vendor.binary, &args)?,
        None => (vendor.binary.clone(), args.clone()),
    };

    let mut command = Command::new(&program);
    if let Some(dir) = &opts.cwd {
        command.current_dir(dir);
    }
    // A vendor with a login profile runs on the CLI login, never an API key:
    // the variables that would bypass it are removed from the child.
    if let Some(profile) = presets::auth_profile(vendor.harness()) {
        for name in &profile.api_key_env {
            command.env_remove(name);
        }
    }
    // An unsandboxed run with a named login points the CLI at that login's
    // directory, so it does not inherit the operator's own config directory.
    // A sandboxed run gets the same effect from the mounted login instead.
    if let (None, Some(login)) = (&opts.sandbox, vendor.login.as_deref()) {
        let config = credentials::load_default(&credentials::process_env)?;
        if let Some((name, dir)) = credentials::unsandboxed_login_env(
            vendor.harness(),
            login,
            &config,
            &credentials::process_env,
        )? {
            command.env(name, dir);
        }
    }
    command
        .args(&argv)
        .stdin(match vendor.prompt_delivery {
            PromptDelivery::Stdin => Stdio::piped(),
            PromptDelivery::Arg => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_past_text_file_busy(&mut command)
        .map_err(|e| format!("failed to spawn {}: {}", program, e))?;

    if vendor.prompt_delivery == PromptDelivery::Stdin {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open vendor stdin".to_string())?;
        // A vendor is free to exit without reading all of its input — because it
        // ignores stdin, or because it failed early. That closes the pipe and
        // makes the write fail with EPIPE, which says nothing about whether the
        // run succeeded. Let the exit status and output decide, exactly as a
        // shell pipeline does for `yes | head`.
        match stdin.write_all(prompt.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(e) => return Err(format!("failed to write prompt to vendor stdin: {}", e)),
        }
        // Dropping closes the pipe, signalling end-of-prompt.
    }

    // Drain both pipes on their own threads. A vendor that writes more than a
    // pipe buffer would deadlock if we polled for exit without reading.
    let out = child
        .stdout
        .take()
        .ok_or_else(|| "failed to open vendor stdout".to_string())?;
    let err = child
        .stderr
        .take()
        .ok_or_else(|| "failed to open vendor stderr".to_string())?;
    let out_thread = std::thread::spawn(move || read_bounded(out, MAX_CAPTURED_OUTPUT_BYTES));
    let err_thread = std::thread::spawn(move || read_bounded(err, MAX_CAPTURED_OUTPUT_BYTES));

    let deadline = if timeout.is_zero() {
        None
    } else {
        Some(started + timeout)
    };
    let mut timed_out = false;
    let status = loop {
        match child
            .try_wait()
            .map_err(|e| format!("failed to poll vendor: {}", e))?
        {
            Some(status) => break status,
            None => {
                let cancelled = cancel.as_ref().is_some_and(|c| c.is_requested());
                let expired = deadline.is_some_and(|d| Instant::now() >= d);
                if cancelled || expired {
                    // A native wrapper is asked to stop first (SIGTERM) so it can stop its job and remove its
                    // volumes. Everything else, and a wrapper that does not stop, is killed.
                    let status = end_child(&mut child, is_native_wrapper(&argv))?;
                    confirm_native_stopped(&argv, &status, cancel.as_deref())?;
                    // Killing `docker run` only kills the client. The
                    // daemon can keep its container and every process in
                    // it alive, including an agent editing the worktree.
                    confirm_stopped(&program, &argv, cancel.as_deref())?;
                    if cancelled {
                        return Err(format!(
                            "vendor {} run was cancelled before it finished",
                            vendor.id
                        ));
                    }
                    timed_out = true;
                    break status;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    };

    let (stdout, stdout_truncated) = out_thread.join().unwrap_or_default();
    let (stderr, stderr_truncated) = err_thread.join().unwrap_or_default();
    let duration = started.elapsed();

    if !status.success() && !timed_out {
        // A wrapper that failed while its container was still active must
        // not leave a writer behind for the policy's next retry.
        confirm_stopped(&program, &argv, cancel.as_deref())?;
        confirm_native_stopped(&argv, &status, cancel.as_deref())?;
    }

    if timed_out {
        return Ok(AgentRun {
            reply: String::new(),
            stdout,
            stderr,
            exit_code: None,
            duration,
            timed_out: true,
            tokens_used: None,
            cost_usd: None,
            stdout_truncated,
            stderr_truncated,
            session_id: None,
        });
    }

    if !status.success() {
        return Err(format!(
            "vendor {} exited with {}: {}",
            vendor.id,
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            failure_detail(&stdout, &stderr, vendor.error_field.as_deref()),
        ));
    }

    // Some agent CLIs report failure in-band while still exiting 0. Catching it
    // here keeps an error message from being fed into a flow as a model reply.
    if let Some(field) = &vendor.error_field {
        if let Some(reply) = in_band_error(&stdout, field) {
            return Err(format!(
                "vendor {} reported {}: {}",
                vendor.id,
                field,
                reply.detail_or(&stdout),
            ));
        }
    }

    let reply = extract_reply(&vendor.output, &stdout)?;
    let tokens_used = vendor
        .usage_tokens_field
        .as_deref()
        .and_then(|field| extract_numeric_field(&stdout, field))
        .map(|n| n as u64);
    let cost_usd = vendor
        .usage_cost_field
        .as_deref()
        .and_then(|field| extract_numeric_field(&stdout, field));
    let session_id = session_of(&vendor.output, &stdout);
    Ok(AgentRun {
        reply,
        stdout,
        stderr,
        exit_code: status.code(),
        duration,
        timed_out: false,
        tokens_used,
        cost_usd,
        stdout_truncated,
        stderr_truncated,
        session_id,
    })
}

/// Whether the wrapper is workctl's native agent turn (`ctl-native-agent-turn-run`): it runs the vendor in a
/// fastenv job and owns that job and its volumes.
fn is_native_wrapper(argv: &[String]) -> bool {
    argv.first().map(String::as_str)
        == Some(forge_sandbox::native_agent_turn::NATIVE_TURN_SUBCOMMAND)
}

/// How long a native wrapper gets to stop its job and remove its volumes after SIGTERM.
const NATIVE_STOP_WAIT: Duration = Duration::from_secs(90);

/// End the child. A native wrapper gets SIGTERM and a bounded wait first, because killing it would orphan its job
/// and its volumes. Anything else, and a wrapper that does not exit in time, is killed.
fn end_child(
    child: &mut std::process::Child,
    native: bool,
) -> Result<std::process::ExitStatus, String> {
    if native {
        let sent = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if sent {
            let until = Instant::now() + NATIVE_STOP_WAIT;
            while Instant::now() < until {
                if let Some(status) = child
                    .try_wait()
                    .map_err(|e| format!("failed to poll vendor: {}", e))?
                {
                    return Ok(status);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }
    let _ = child.kill();
    child
        .wait()
        .map_err(|e| format!("failed to reap vendor: {}", e))
}

/// A native wrapper that exits with the unconfirmed-cleanup code left a job or a volume it could not show gone.
/// Recorded on the run's stop token like an unconfirmed Docker stop. A wrapper that was killed is unconfirmed too.
fn confirm_native_stopped(
    argv: &[String],
    status: &std::process::ExitStatus,
    cancel: Option<&RuntimeCancel>,
) -> Result<(), String> {
    use std::os::unix::process::ExitStatusExt;
    if !is_native_wrapper(argv) {
        return Ok(());
    }
    let why = if status.code() == Some(forge_sandbox::native_agent_turn::EXIT_CLEANUP_UNCONFIRMED) {
        "the native agent turn could not show its job and volumes removed"
    } else if status.signal().is_some() {
        "the native agent turn was killed before it removed its job and volumes"
    } else {
        return Ok(());
    };
    let detail = format!("{why}; the next native turn reaps them");
    if let Some(cancel) = cancel {
        cancel.mark_unconfirmed(detail.clone());
    }
    Err(detail)
}

/// Stop only the container named by this invocation's workctl wrapper. Other
/// sandbox wrappers have no `--name` and retain their ordinary lifecycle.
fn stop_named_sandbox(program: &str, argv: &[String]) -> Result<(), String> {
    if !Path::new(program)
        .file_name()
        .is_some_and(|name| name == "docker")
        || argv.first().map(String::as_str) != Some("run")
    {
        return Ok(());
    }
    let Some(index) = argv.iter().position(|arg| arg == "--name") else {
        return Ok(());
    };
    let Some(name) = argv.get(index + 1) else {
        return Err("docker wrapper has --name without a value".to_string());
    };
    let removed = Command::new("docker")
        .args(forge_sandbox::container_rm_args(name))
        .output()
        .map_err(|e| format!("cannot stop sandbox container {name}: {e}"))?;
    if removed.status.success() {
        return Ok(());
    }
    // Two races land here with the container already on its way out, and
    // both are routine rather than a lost writer: `--rm` removes a
    // container whose client exited normally, and the daemon answers
    // "removal of container ... is already in progress" when its own
    // auto-remove is running concurrently with this one (seen on about half
    // of the runs of this crate's Docker vendor tests on a loaded host).
    // Only an inspect proves the container is gone, and an in-progress
    // removal has not finished when it answers, so wait for it — bounded,
    // because the caller is promising its own caller that no process in
    // that container can still be editing the worktree.
    await_container_gone(
        name,
        String::from_utf8_lossy(&removed.stderr).trim(),
        || container_still_exists(name),
        CONTAINER_REMOVAL_WAIT,
    )
}

/// How long [`stop_named_sandbox`] waits for a removal the daemon has
/// already started. Removing a stopped container is a local metadata and
/// layer unlink; this is slack for a loaded host, not for a hung daemon.
const CONTAINER_REMOVAL_WAIT: Duration = Duration::from_secs(30);

/// Whether docker can still see the container `name`.
///
/// An inspect that neither finds it nor says it is gone — an unreachable
/// daemon, a denied socket — is an error: nothing here can then prove the
/// container stopped, and waiting would not change that.
fn container_still_exists(name: &str) -> Result<bool, String> {
    let inspect = Command::new("docker")
        .args(["container", "inspect", name])
        .output()
        .map_err(|e| format!("cannot verify sandbox container {name} stopped: {e}"))?;
    if inspect.status.success() {
        return Ok(true);
    }
    let detail = String::from_utf8_lossy(&inspect.stderr);
    if inspect_says_gone(&detail) {
        return Ok(false);
    }
    Err(format!(
        "cannot verify sandbox container {name} stopped: {}",
        detail.trim()
    ))
}

/// Whether a failed `docker container inspect` says the container is gone,
/// as against failing for a reason that proves nothing about it.
fn inspect_says_gone(stderr: &str) -> bool {
    stderr.contains("No such container") || stderr.contains("No such object")
}

/// Wait up to `wait` for a container to disappear, polling `exists`.
///
/// `failure` is what docker said when the removal itself failed; it is what
/// the caller is told if the container never goes away.
fn await_container_gone(
    name: &str,
    failure: &str,
    mut exists: impl FnMut() -> Result<bool, String>,
    wait: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    loop {
        if !exists()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "sandbox container {name} may still be running after its client exited: {failure}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// What a vendor's JSON reply says about its own failed run.
///
/// Both failure paths used to report the raw stdout blob cut to 500
/// characters. That put a session id and a `duration_ms` in front of
/// [`breaker::classify_error`] and cut the CLI's own message off the end —
/// the 22 October 2026 incident, where the `402f` inside a claude session id
/// opened the claude breaker as cost-exhausted for an hour while the run log
/// never said what claude had actually complained about. Narrowing the reply
/// to the fields that carry its error, and reporting those whole, fixes both
/// halves at once.
#[derive(Debug, Clone, PartialEq)]
pub struct VendorErrorReply {
    /// The vendor's own error text: `result` first, then `error`,
    /// `api_error_status` and `subtype`, joined when more than one is
    /// present. Empty when the envelope names none of them.
    pub message: String,
    /// The vendor's own error flag, when the registration names one.
    pub is_error: bool,
    /// Whether the reply proves a request reached the provider's API.
    /// `None` when the envelope does not report `duration_api_ms` at all.
    pub reached_api: Option<bool>,
}

/// The fields a vendor's error message can live in, in the order an operator
/// wants to read them. `result` is claude's own message; `error` and
/// `api_error_status` are what other envelopes carry; `subtype` is the CLI's
/// one-word name for the failure (`error_during_execution`), which is better
/// than nothing when a reply carries no prose.
const ERROR_TEXT_FIELDS: &[&str] = &["result", "error", "api_error_status", "subtype"];

impl VendorErrorReply {
    /// The text to report and to classify: the marker first when the API was
    /// never reached, then the vendor's own message, bounded.
    pub fn detail(&self) -> String {
        let message = truncate(self.message.trim(), MAX_VENDOR_MESSAGE_CHARS);
        if self.reached_api != Some(false) {
            return message;
        }
        // `duration_api_ms` 0 with a failure is the one fact no wording
        // carries: the request never left the machine, so nothing in this
        // reply is evidence about the account or the provider. On 22 October
        // 2026 that was a sandbox launched with no egress proxy.
        let marker = format!(
            "{} (duration_api_ms 0), so this reply says nothing about the account or the provider",
            breaker::API_NEVER_REACHED
        );
        if message.is_empty() {
            marker
        } else {
            format!("{marker}: {message}")
        }
    }

    /// [`Self::detail`], falling back to `stdout` when the envelope named no
    /// error field at all — an operator needs *something* to read.
    pub fn detail_or(&self, stdout: &str) -> String {
        let detail = self.detail();
        if detail.is_empty() {
            truncate(stdout.trim(), 500)
        } else {
            detail
        }
    }
}

/// Read a vendor's JSON stdout as a report of its own failure.
///
/// `None` when stdout is not a JSON object: a text vendor, or a CLI that died
/// before writing an envelope. Unparseable stdout is *not* an error here —
/// [`extract_reply`] reports that with a better message.
pub fn vendor_error_reply(stdout: &str, error_field: Option<&str>) -> Option<VendorErrorReply> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    if !value.is_object() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for field in ERROR_TEXT_FIELDS {
        if let Some(text) = error_text(value.get(*field)) {
            if !parts.contains(&text) {
                parts.push(text);
            }
        }
    }
    Some(VendorErrorReply {
        message: parts.join("; "),
        is_error: error_field
            .and_then(|field| value.get(field))
            .is_some_and(flags_failure),
        reached_api: value
            .get("duration_api_ms")
            .and_then(serde_json::Value::as_f64)
            .map(|ms| ms > 0.0),
    })
}

/// Whether a vendor's JSON stdout flags this run as failed.
///
/// Returns the reply to report. Unparseable stdout is *not* an error here —
/// [`extract_reply`] reports that with a better message.
fn in_band_error(stdout: &str, field: &str) -> Option<VendorErrorReply> {
    let reply = vendor_error_reply(stdout, Some(field))?;
    reply.is_error.then_some(reply)
}

/// Whether a vendor's error field says this run failed.
fn flags_failure(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => !s.is_empty() && s != "false",
        serde_json::Value::Null => false,
        other => !other.is_null(),
    }
}

/// One error field's text, if it carries any. A bare `true` is a flag, not a
/// message, and contributes nothing an operator can read.
fn error_text(value: Option<&serde_json::Value>) -> Option<String> {
    let text = match value? {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Null | serde_json::Value::Bool(_) => return None,
        // A nested error object (`{"type":"rate_limit_error",…}`) is reported
        // as it came: its own field names are what name the failure.
        other => other.to_string(),
    };
    (!text.is_empty()).then_some(text)
}

/// The detail to report for a vendor that exited non-zero.
///
/// A vendor that reports its failure in JSON knows more about it than either
/// pipe does, and its `result` is the field an operator needs. stderr is
/// still appended when it said anything: the wrapper's own complaint (a
/// sandbox refusing egress, a missing proxy) is a cause the vendor's envelope
/// cannot know, and [`breaker::classify_error`] calls that Engineering rather
/// than a vendor fault.
fn failure_detail(stdout: &str, stderr: &str, error_field: Option<&str>) -> String {
    let message = vendor_error_reply(stdout, error_field)
        .map(|reply| reply.detail())
        .filter(|detail| !detail.is_empty());
    let trailer = stderr.trim();
    match message {
        Some(detail) if trailer.is_empty() => detail,
        Some(detail) => format!("{detail} [stderr: {}]", truncate(trailer, 500)),
        // No envelope, or one that named no error field at all: the pipes
        // are all there is, exactly as before.
        None if !trailer.is_empty() => truncate(trailer, 500),
        None => truncate(stdout.trim(), 500),
    }
}

/// Read a top-level numeric JSON field from a vendor's stdout, for usage/cost
/// tracking. Only top-level fields are supported — a preset reporting usage
/// nested (e.g. under a `usage` object) needs a dotted-path follow-up; this is
/// a known, documented gap, not solved here.
fn extract_numeric_field(stdout: &str, field: &str) -> Option<f64> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    value.get(field)?.as_f64()
}

/// Ceiling on how much of a vendor's own error message is carried into the
/// error text. Four times the old blob cut, because that cut is exactly what
/// hid claude's `result` from the 22 October 2026 run log — still bounded,
/// because this text lands in a parked record an operator has to read.
const MAX_VENDOR_MESSAGE_CHARS: usize = 2_000;

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{}… ({} chars total)", kept, s.chars().count())
}

/// Ceiling on how much of one vendor invocation's stdout/stderr this reads
/// into memory. Far above any legitimate single-turn reply — a full JSON
/// envelope with a long response is typically well under a megabyte — this
/// exists to stop a runaway or hostile child from exhausting harness memory,
/// not to be stingy with normal output.
const MAX_CAPTURED_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Read from `reader` into a `String`, capped at `cap` bytes.
///
/// Keeps reading — and discarding — past the cap rather than stopping
/// outright: the caller runs this on its own thread specifically so a vendor
/// that writes more than a pipe buffer cannot deadlock the process waiting
/// for it to exit (see the comment where this is spawned), and stopping the
/// read the moment the cap is hit would reopen exactly that deadlock. Returns
/// the captured text — lossily decoded, since a cutoff can land mid-codepoint
/// — and whether the cap was hit.
fn read_bounded(mut reader: impl Read, cap: usize) -> (String, bool) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_2c196957() {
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
    use super::*;
    use forge_core::RegisteredVendor;

    // `tests-never-mutate-process-env`: the key a login-profile vendor must
    // never see, in this process's environment from before any test thread.
    forge_core::pre_main_env!("ANTHROPIC_API_KEY" => "sk-should-not-leak");

    fn vendor(
        binary: &str,
        args: &[&str],
        delivery: PromptDelivery,
        output: VendorOutput,
    ) -> RegisteredVendor {
        RegisteredVendor {
            id: "test".to_string(),
            binary: binary.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            prompt_delivery: delivery,
            output,
            error_field: None,
            usage_tokens_field: None,
            usage_cost_field: None,
            harness: None,
            login: None,
            resume_flag: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    // --- Sandboxing ---

    #[test]
    fn sandbox_splices_the_command_at_its_token() {
        let wrapper: Vec<String> = ["bwrap", "--bind", "/w", "/w", "--", "{cmd}"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args: Vec<String> = ["-p", "hello"].iter().map(|s| s.to_string()).collect();
        let (program, argv) = apply_sandbox(&wrapper, "claude", &args).unwrap();
        assert_eq!(program, "bwrap");
        assert_eq!(
            argv,
            vec!["--bind", "/w", "/w", "--", "claude", "-p", "hello"]
        );
    }

    #[test]
    fn sandbox_allows_arguments_after_the_command() {
        let wrapper: Vec<String> = ["wrap", "{cmd}", "--trailing"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (_, argv) = apply_sandbox(&wrapper, "bin", &["a".to_string()]).unwrap();
        assert_eq!(argv, vec!["bin", "a", "--trailing"]);
    }

    /// A wrapper without the token would silently run the sandbox and never the
    /// agent, which looks like a hung or empty run rather than a config error.
    #[test]
    fn sandbox_without_a_command_token_is_rejected() {
        let wrapper: Vec<String> = ["bwrap", "--bind", "/w"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = apply_sandbox(&wrapper, "claude", &[]).unwrap_err();
        assert!(err.contains("{cmd}"), "got: {}", err);
    }

    #[test]
    fn a_vendor_with_a_login_profile_never_sees_an_api_key() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("forge-agent-scrub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("fake-claude");
        std::fs::write(&bin, "#!/bin/sh\necho \"key=[$ANTHROPIC_API_KEY]\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            std::env::var("ANTHROPIC_API_KEY").as_deref(),
            Ok("sk-should-not-leak")
        );
        let mut v = vendor(
            bin.to_str().unwrap(),
            &[],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        v.id = "claude".to_string();
        let with_profile = invoke(&v, "", &InvokeOptions::default()).unwrap();
        v.id = "no-profile-vendor".to_string();
        let without = invoke(&v, "", &InvokeOptions::default()).unwrap();
        assert_eq!(with_profile.reply, "key=[]");
        assert!(without.reply.contains("sk-should-not-leak"));
    }

    /// A second vendor of the same harness is scrubbed too: the login is
    /// keyed on the harness, so `claude-sd` never runs with an API key.
    #[test]
    fn a_vendor_on_a_login_harness_never_sees_an_api_key_by_its_own_id() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("forge-agent-harness-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("fake-claude-sd");
        std::fs::write(&bin, "#!/bin/sh\necho \"key=[$ANTHROPIC_API_KEY]\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut v = vendor(
            bin.to_str().unwrap(),
            &[],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        v.id = "claude-sd".to_string();
        v.harness = Some("claude".to_string());
        let run = invoke(&v, "", &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, "key=[]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The race this retry exists for, made deterministic: the script is
    /// still open for writing when `invoke` execs it, exactly as when another
    /// test thread forks mid-write. The writer lets go after 100 ms.
    #[test]
    fn a_vendor_binary_still_open_for_writing_runs_once_released() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("forge-agent-etxtbsy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("busy-vendor");
        let mut writer = std::fs::File::create(&bin).unwrap();
        writer.write_all(b"#!/bin/sh\necho ran\n").unwrap();
        writer.flush().unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            Command::new(&bin).output().unwrap_err().raw_os_error(),
            Some(26),
            "the open writer must make a plain exec fail with ETXTBSY"
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(writer);
        });
        let v = vendor(
            bin.to_str().unwrap(),
            &[],
            PromptDelivery::Arg,
            VendorOutput::Text,
        );
        let result = invoke(&v, "", &InvokeOptions::default());
        release.join().unwrap();
        assert_eq!(result.unwrap().reply.trim(), "ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_declares_a_login_profile_with_file_paths_and_hosts() {
        let p = presets::auth_profile("claude").unwrap();
        assert!(p
            .credential_paths
            .iter()
            .all(|c| c.contains('.') && !c.ends_with('/')));
        assert!(p.api_key_env.contains(&"ANTHROPIC_API_KEY".to_string()));
        assert!(p.egress_hosts.contains(&"api.anthropic.com".to_string()));
        assert!(presets::auth_profile("opencode").is_none());
        let codex = presets::auth_profile("codex").unwrap();
        assert!(codex.api_key_env.contains(&"OPENAI_API_KEY".to_string()));
        assert!(codex.egress_hosts.contains(&"api.openai.com".to_string()));
    }

    #[test]
    fn invoke_runs_the_vendor_through_the_wrapper() {
        let v = vendor(
            "echo",
            &["from-vendor"],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        // `env` is a transparent wrapper: it runs whatever follows.
        let opts = InvokeOptions {
            sandbox: Some(
                ["env", "MARKER=1", "{cmd}"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
            ..InvokeOptions::default()
        };
        let run = invoke(&v, "", &opts).unwrap();
        assert_eq!(
            run.reply, "from-vendor",
            "the vendor must still run under the wrapper"
        );
    }

    #[test]
    fn a_broken_wrapper_is_reported_against_the_wrapper_not_the_vendor() {
        let v = vendor("echo", &["x"], PromptDelivery::Stdin, VendorOutput::Text);
        let opts = InvokeOptions {
            sandbox: Some(
                ["no-such-sandbox-xyz", "{cmd}"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
            ..InvokeOptions::default()
        };
        let err = invoke(&v, "", &opts).unwrap_err();
        assert!(err.contains("no-such-sandbox-xyz"), "got: {}", err);
    }

    #[test]
    fn usage_fields_are_extracted_from_json_stdout_alongside_a_text_reply() {
        let mut v = vendor(
            "echo",
            &[r#"{"result": "hi", "total_cost_usd": 0.0042, "tokens": 137}"#],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        v.usage_cost_field = Some("total_cost_usd".to_string());
        v.usage_tokens_field = Some("tokens".to_string());
        let run = invoke(&v, "", &InvokeOptions::default()).unwrap();
        assert_eq!(run.cost_usd, Some(0.0042));
        assert_eq!(run.tokens_used, Some(137));
    }

    #[test]
    fn usage_fields_are_none_when_not_configured() {
        let v = vendor(
            "echo",
            &["plain text"],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let run = invoke(&v, "", &InvokeOptions::default()).unwrap();
        assert_eq!(run.cost_usd, None);
        assert_eq!(run.tokens_used, None);
    }

    /// An agent that exits 0 but flags failure in-band must not yield a reply.
    #[test]
    fn in_band_error_field_fails_the_run_despite_exit_zero() {
        let mut v = vendor(
            "echo",
            &[r#"{"is_error": true, "result": "Credit balance too low"}"#],
            PromptDelivery::Stdin,
            VendorOutput::JsonField("result".to_string()),
        );
        v.error_field = Some("is_error".to_string());
        let err = invoke(&v, "", &InvokeOptions::default()).unwrap_err();
        assert!(err.contains("is_error"), "got: {}", err);
        assert!(
            err.contains("Credit balance too low"),
            "detail should surface, got: {}",
            err
        );
    }

    #[test]
    fn in_band_error_field_allows_a_successful_run_through() {
        let mut v = vendor(
            "echo",
            &[r#"{"is_error": false, "result": "pong"}"#],
            PromptDelivery::Stdin,
            VendorOutput::JsonField("result".to_string()),
        );
        v.error_field = Some("is_error".to_string());
        assert_eq!(
            invoke(&v, "", &InvokeOptions::default()).unwrap().reply,
            "pong"
        );
    }

    #[test]
    fn in_band_error_detects_truthy_shapes_only() {
        assert!(in_band_error(r#"{"is_error": true}"#, "is_error").is_some());
        assert!(in_band_error(r#"{"is_error": "boom"}"#, "is_error").is_some());
        assert!(in_band_error(r#"{"is_error": false}"#, "is_error").is_none());
        assert!(in_band_error(r#"{"is_error": null}"#, "is_error").is_none());
        // Absent field or non-JSON output is not an in-band error.
        assert!(in_band_error(r#"{"other": 1}"#, "is_error").is_none());
        assert!(in_band_error("plain text", "is_error").is_none());
    }

    /// The seam `breaker::API_NEVER_REACHED` exists for: a failed reply whose
    /// envelope reports `duration_api_ms` 0 says so in the error text, which
    /// is the only channel the classifier reads.
    #[test]
    fn vendor_error_detail_says_the_api_was_never_reached() {
        let stdout = r#"{"is_error": true, "duration_api_ms": 0,
            "result": "API Error: Connection error.",
            "session_id": "2883555c-4a9f-402f-9b1f-5029e4c3b503"}"#;
        let reply = vendor_error_reply(stdout, Some("is_error")).expect("a JSON envelope");
        assert!(reply.is_error);
        assert_eq!(reply.reached_api, Some(false));
        let detail = failure_detail(stdout, "", Some("is_error"));
        assert!(detail.contains(breaker::API_NEVER_REACHED), "{detail}");
        assert!(detail.contains("duration_api_ms 0"), "{detail}");
        assert!(detail.contains("API Error: Connection error."), "{detail}");
        // The session id that caused the incident is not in the text the
        // classifier sees at all.
        assert!(!detail.contains("2883555c"), "{detail}");
        assert_eq!(
            breaker::classify_error(&detail),
            breaker::FailureClass::Transport
        );
    }

    /// A reply that did reach the API carries no marker, so its own words
    /// decide — `duration_api_ms` above zero is not evidence of anything else.
    #[test]
    fn a_reply_that_reached_the_api_is_classified_on_its_own_words() {
        let stdout = r#"{"is_error": true, "duration_api_ms": 764,
            "result": "API Error: 402 Your credit balance is too low."}"#;
        let detail = failure_detail(stdout, "", Some("is_error"));
        assert!(!detail.contains(breaker::API_NEVER_REACHED), "{detail}");
        assert_eq!(
            breaker::classify_error(&detail),
            breaker::FailureClass::CostExhausted
        );
    }

    /// The vendor's own message is carried whole, not cut at the 500
    /// characters that used to hide claude's `result` behind its envelope.
    #[test]
    fn a_vendor_error_message_survives_the_old_blob_cut() {
        let message = format!("API Error: {}", "why it failed. ".repeat(60))
            .trim()
            .to_string();
        assert!(message.chars().count() > 500, "the fixture must exceed it");
        let stdout = serde_json::json!({
            "is_error": true,
            "duration_api_ms": 900,
            "result": message.clone(),
            "session_id": "7f1c0e21-55ab-4d68-8e0a-1c7b9d2f6a14",
        })
        .to_string();
        let detail = failure_detail(&stdout, "", Some("is_error"));
        assert!(detail.contains(&message), "cut short: {detail}");
        // Still bounded: a runaway message does not land whole in a parked
        // record.
        let huge = serde_json::json!({"is_error": true, "result": "x".repeat(9_000)}).to_string();
        let bounded = failure_detail(&huge, "", Some("is_error"));
        assert!(
            bounded.chars().count() < 2_100,
            "{} chars",
            bounded.chars().count()
        );
        assert!(bounded.contains("chars total"), "{bounded}");
    }

    /// `error` and `api_error_status` are reported too, for envelopes that use
    /// them instead of `result`, and a bare `true` flag adds no text.
    #[test]
    fn every_error_field_a_vendor_may_use_is_reported() {
        let stdout = r#"{"failed": true, "api_error_status": 429,
            "error": {"type": "rate_limit_error", "message": "slow down"}}"#;
        let detail = failure_detail(stdout, "", Some("failed"));
        assert!(detail.contains("rate_limit_error"), "{detail}");
        assert!(detail.contains("slow down"), "{detail}");
        assert!(detail.contains("429"), "{detail}");
        assert_eq!(
            breaker::classify_error(&detail),
            breaker::FailureClass::RateLimit
        );
        let flag_only = vendor_error_reply(r#"{"is_error": true}"#, Some("is_error")).unwrap();
        assert_eq!(flag_only.message, "");
        assert_eq!(flag_only.reached_api, None);
    }

    /// No envelope, no vendor message: the pipes are all there is, as before.
    #[test]
    fn a_failure_without_an_envelope_reports_the_pipes() {
        assert_eq!(
            failure_detail("some stdout", "a stderr complaint", Some("is_error")),
            "a stderr complaint"
        );
        assert_eq!(
            failure_detail("some stdout", "   ", Some("is_error")),
            "some stdout"
        );
    }

    #[test]
    fn arg_delivery_substitutes_every_placeholder() {
        let v = vendor(
            "echo",
            &["-n", "{prompt}", "--flag", "{prompt}"],
            PromptDelivery::Arg,
            VendorOutput::Text,
        );
        assert_eq!(render_args(&v, "hi"), vec!["-n", "hi", "--flag", "hi"]);
    }

    #[test]
    fn stdin_delivery_leaves_args_alone() {
        let v = vendor("cat", &["-"], PromptDelivery::Stdin, VendorOutput::Text);
        assert_eq!(render_args(&v, "hi"), vec!["-"]);
    }

    #[test]
    fn text_output_is_trimmed_stdout() {
        assert_eq!(
            extract_reply(&VendorOutput::Text, "  hello \n").unwrap(),
            "hello"
        );
    }

    #[test]
    fn json_output_reads_the_named_field() {
        let out = VendorOutput::JsonField("result".to_string());
        let reply = extract_reply(&out, r#"{"result": "the answer", "cost": 0.01}"#).unwrap();
        assert_eq!(reply, "the answer");
    }

    #[test]
    fn json_output_renders_non_string_fields_as_json() {
        let out = VendorOutput::JsonField("result".to_string());
        let reply = extract_reply(&out, r#"{"result": {"novel": true}}"#).unwrap();
        assert_eq!(reply, r#"{"novel":true}"#);
    }

    #[test]
    fn json_output_reports_bad_json_and_missing_fields() {
        let out = VendorOutput::JsonField("result".to_string());
        assert!(extract_reply(&out, "not json")
            .unwrap_err()
            .contains("not valid JSON"));
        assert!(extract_reply(&out, r#"{"other": 1}"#)
            .unwrap_err()
            .contains("no field"));
    }

    #[test]
    fn invoke_captures_a_text_reply_via_argv() {
        let v = vendor(
            "echo",
            &["{prompt}"],
            PromptDelivery::Arg,
            VendorOutput::Text,
        );
        let run = invoke(&v, "hello world", &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, "hello world");
        assert_eq!(run.exit_code, Some(0));
        assert!(!run.timed_out);
    }

    /// A vendor that exits without reading its input closes the pipe, and the
    /// write fails with EPIPE. That says nothing about whether the run
    /// succeeded, so it must not fail the invocation — this surfaced as a flaky
    /// test whenever the child won the race under load.
    #[test]
    fn a_vendor_that_ignores_stdin_still_succeeds() {
        // `echo` never reads stdin and exits immediately.
        let v = vendor(
            "echo",
            &["the-reply"],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        for _ in 0..25 {
            let run = invoke(&v, &"x".repeat(64 * 1024), &InvokeOptions::default())
                .expect("EPIPE from an unread prompt must not fail the run");
            assert_eq!(run.reply, "the-reply");
        }
    }

    /// A vendor that fails early, before reading its prompt, must be reported by
    /// its exit status rather than as a stdin write error.
    #[test]
    fn a_vendor_that_exits_early_reports_its_own_failure() {
        let v = vendor(
            "sh",
            &["-c", "echo 'bad flag' >&2; exit 2"],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let err = invoke(&v, &"x".repeat(64 * 1024), &InvokeOptions::default()).unwrap_err();
        assert!(err.contains("exited with 2"), "got: {}", err);
        assert!(err.contains("bad flag"), "got: {}", err);
    }

    #[test]
    fn invoke_passes_the_prompt_through_stdin() {
        let v = vendor("cat", &[], PromptDelivery::Stdin, VendorOutput::Text);
        let run = invoke(&v, "prompt via stdin", &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, "prompt via stdin");
    }

    /// Prompts go through execve, not a shell, so metacharacters are inert.
    #[test]
    fn prompt_metacharacters_are_not_interpreted() {
        let nasty = "$(touch /tmp/forge-agent-pwned); `whoami`; \"quoted\" 'single'\nnewline";
        let v = vendor("cat", &[], PromptDelivery::Stdin, VendorOutput::Text);
        let run = invoke(&v, nasty, &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, nasty.trim());
        assert!(!std::path::Path::new("/tmp/forge-agent-pwned").exists());
    }

    #[test]
    fn invoke_extracts_a_json_reply() {
        let v = vendor(
            "echo",
            &[r#"{"result": "json reply", "session_id": "abc"}"#],
            PromptDelivery::Arg,
            VendorOutput::JsonField("result".to_string()),
        );
        let run = invoke(&v, "ignored", &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, "json reply");
    }

    #[test]
    fn invoke_keeps_the_session_id_and_resumes_it_for_a_claude_harness() {
        // A stand-in claude: sh reads the extra argv as $0 and $*, so the reply
        // shows the --resume pair, and the envelope names a session.
        let mut v = vendor(
            "sh",
            &[
                "-c",
                r#"printf '{"result": "%s", "session_id": "s1"}' "$0 $*""#,
            ],
            PromptDelivery::Stdin,
            VendorOutput::JsonField("result".to_string()),
        );
        v.id = "claude".to_string();
        let first = invoke(&v, "", &InvokeOptions::default()).unwrap();
        assert_eq!(first.session_id.as_deref(), Some("s1"));
        let again = invoke_resumed(&v, "s1", "", &InvokeOptions::default()).unwrap();
        assert!(again.reply.ends_with("--resume s1"), "got: {}", again.reply);
    }

    #[test]
    fn a_vendor_without_a_resumable_harness_is_refused_by_name() {
        let v = vendor("cat", &[], PromptDelivery::Stdin, VendorOutput::Text);
        let err = invoke_resumed(&v, "s1", "", &InvokeOptions::default()).unwrap_err();
        assert!(err.contains("cannot resume a session"), "got: {err}");
    }

    #[test]
    fn a_vendor_names_its_own_resume_flag() {
        let mut v = vendor(
            "sh",
            &["-c", r#"printf '%s' "$0 $*""#],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        v.resume_flag = Some("--session".to_string());
        let run = invoke_resumed(&v, "s1", "", &InvokeOptions::default()).unwrap();
        assert_eq!(run.reply, "--session s1");
    }

    #[test]
    fn non_zero_exit_is_an_error_not_a_reply() {
        let v = vendor(
            "sh",
            &["-c", "echo 'boom' >&2; exit 4"],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let err = invoke(&v, "", &InvokeOptions::default()).unwrap_err();
        assert!(err.contains("exited with 4"), "got: {}", err);
        assert!(
            err.contains("boom"),
            "stderr should be surfaced, got: {}",
            err
        );
    }

    #[test]
    fn a_hanging_vendor_is_killed_at_the_timeout() {
        let v = vendor("sleep", &["30"], PromptDelivery::Stdin, VendorOutput::Text);
        let started = Instant::now();
        let run = invoke(&v, "", &InvokeOptions::with_timeout(Duration::from_secs(1))).unwrap();
        assert!(run.timed_out);
        assert_eq!(run.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A cancelled run must not keep writing once `invoke` has returned: the
    /// vendor is killed and the caller only gets its result after that.
    #[test]
    fn a_cancelled_run_stops_its_vendor_before_returning() {
        let dir = std::env::temp_dir().join(format!(
            "forge-agent-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("marker");
        let script = format!(
            "while :; do echo x >> {}; sleep 0.02; done",
            marker.display()
        );
        let v = vendor(
            "sh",
            &["-c", &script],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let cancel = std::sync::Arc::new(RuntimeCancel::default());
        let requester = std::sync::Arc::clone(&cancel);
        let started = Instant::now();
        let result = with_runtime_cancel(std::sync::Arc::clone(&cancel), || {
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    requester.request();
                });
                invoke(
                    &v,
                    "",
                    &InvokeOptions::with_timeout(Duration::from_secs(60)),
                )
            })
        });
        assert!(result.unwrap_err().contains("was cancelled"));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(cancel.unconfirmed(), None);
        let after_return = std::fs::read(&marker).unwrap().len();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            std::fs::read(&marker).unwrap().len(),
            after_return,
            "vendor kept writing"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A worker whose stop was already requested never spawns its vendor.
    #[test]
    fn a_run_on_a_cancelled_worker_never_starts() {
        let dir = std::env::temp_dir().join(format!("forge-agent-refuse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let script = format!("echo x > {}", marker.display());
        let v = vendor(
            "sh",
            &["-c", &script],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let cancel = std::sync::Arc::new(RuntimeCancel::default());
        cancel.request();
        let result = with_runtime_cancel(cancel, || {
            invoke(&v, "", &InvokeOptions::with_timeout(Duration::from_secs(5)))
        });
        assert!(result.unwrap_err().contains("not started"));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--rm` and this crate's own `docker rm -f` can be removing the same
    /// container at once; the loser is told the removal is already in
    /// progress, and the container is still inspectable for as long as that
    /// removal takes. Waiting it out is what makes the stop confirmable:
    /// the caller is promising nothing in that container still writes.
    #[test]
    fn a_removal_already_in_progress_is_waited_out() {
        let polls = std::cell::Cell::new(0);
        let gone_on_third = || {
            polls.set(polls.get() + 1);
            Ok(polls.get() < 3)
        };
        assert_eq!(
            await_container_gone(
                "c",
                "removal already in progress",
                gone_on_third,
                SHORT_WAIT
            ),
            Ok(())
        );
        assert_eq!(polls.get(), 3, "the container was not polled again");
    }

    /// A container that is still there when the wait runs out is reported,
    /// with what docker said about the failed removal: the caller has to
    /// know a writer may have survived.
    #[test]
    fn a_container_that_never_goes_away_is_reported_as_maybe_running() {
        let started = Instant::now();
        let error = await_container_gone("c", "device or resource busy", || Ok(true), SHORT_WAIT)
            .unwrap_err();
        assert!(
            error.contains("sandbox container c may still be running")
                && error.contains("device or resource busy"),
            "{error}"
        );
        assert!(started.elapsed() >= SHORT_WAIT, "it did not wait");
    }

    /// An inspect that cannot tell proves nothing and is not retried: an
    /// unreachable daemon stays unreachable, and the caller must not be told
    /// the container is gone.
    #[test]
    fn an_inspect_that_cannot_tell_fails_without_waiting() {
        let started = Instant::now();
        let error = await_container_gone(
            "c",
            "removal already in progress",
            || Err("cannot connect to the docker daemon".to_string()),
            UNREACHED_WAIT,
        )
        .unwrap_err();
        assert_eq!(error, "cannot connect to the docker daemon");
        assert!(started.elapsed() < UNREACHED_WAIT, "it waited anyway");
    }

    /// Only a container docker cannot find is gone. A daemon it cannot
    /// reach says nothing about the container, and treating that as gone
    /// would promise a caller that no writer survived.
    #[test]
    fn only_a_missing_container_counts_as_gone() {
        assert!(inspect_says_gone(
            "Error: No such container: forge-agent-7-1"
        ));
        assert!(inspect_says_gone("Error: No such object: forge-agent-7-1"));
        assert!(!inspect_says_gone(
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock"
        ));
        assert!(!inspect_says_gone(""));
    }

    /// Long enough to cover a few polls, short enough to wait out twice.
    const SHORT_WAIT: Duration = Duration::from_millis(300);

    /// A wait the test above must not reach, with room for a host under
    /// load rather than a margin that only holds on an idle one.
    const UNREACHED_WAIT: Duration = Duration::from_secs(30);

    /// What it costs this host, right now, to start a container of `image`
    /// and run one command in it. `None` when the probe itself fails.
    ///
    /// A timeout that has to outlast a container start is the one number in
    /// these tests that depends on the host, so it is measured instead of
    /// guessed: a quarter of a second idle, seconds under load. The probe
    /// also warms the image, so the run it sizes starts no slower.
    fn container_startup_cost(image: &str) -> Option<Duration> {
        let started = Instant::now();
        let status = Command::new("docker")
            .args(["run", "--rm", image, "true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        status.success().then(|| started.elapsed())
    }

    /// Removes the named container on drop, pass or fail. A killed Docker
    /// client can leave it created but never started, which `--rm` does not
    /// remove (`ctl-test-container-sweep`). The container also carries the
    /// test run label, `flowd.test-run=<tag>-<pid>-<nanos>`, so flowd's
    /// reconcile removes it if this process dies before the drop.
    struct NamedContainer(String);
    impl Drop for NamedContainer {
        fn drop(&mut self) {
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", &self.0])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn test_run_label(tag: &str, stamp: u128) -> String {
        format!("flowd.test-run={tag}-{}-{stamp}", std::process::id())
    }

    /// A killed Docker client must not leave a container editing its bind
    /// mount. This uses a real local image and checks the marker after return:
    /// alpine:3, which CI supplies (ci/images.tsv), since the fixture needs
    /// only `sh`.
    ///
    /// Nothing here is a stopwatch on the host. The timeout only has to
    /// outlast starting a container, so it is sized from a measurement of
    /// that ([`container_startup_cost`]) rather than from a constant that
    /// held on an idle host; and the removal race `invoke` waits out
    /// ([`await_container_gone`]) is why the container is reliably gone by
    /// the time this inspects it.
    #[test]
    fn timed_out_docker_vendor_stops_its_container_before_returning() {
        let image = "alpine:3";
        let available = Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !available {
            forge_test_skip::skipping!("Docker timeout integration: {image} is not installed");
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "forge-agent-timeout-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let name = format!("forge-agent-timeout-{}-{stamp}", std::process::id());
        let _container = NamedContainer(name.clone());
        let label = test_run_label("agent-timeout", stamp);
        let mut v = vendor(
            "sh",
            &[
                "-c",
                "while :; do date +%s%N > /out/marker; sleep 0.05; done",
            ],
            PromptDelivery::Arg,
            VendorOutput::Text,
        );
        v.id = "timeout-fixture".to_string();
        let Some(startup) = container_startup_cost(image) else {
            forge_test_skip::skipping!("Docker timeout integration: cannot start a container");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let opts = InvokeOptions {
            // Four times what starting a container just cost, so the
            // fixture is running and writing before the timeout fires on
            // any host this probe can describe. The subject of the test is
            // what happens after it fires.
            timeout: (startup * 4).max(Duration::from_secs(2)),
            sandbox: Some(vec![
                "docker".into(),
                "run".into(),
                "--rm".into(),
                "-i".into(),
                "--name".into(),
                name.clone(),
                "--label".into(),
                label.clone(),
                "-v".into(),
                format!("{}:/out", dir.display()),
                image.into(),
                "{cmd}".into(),
            ]),
            ..InvokeOptions::default()
        };
        let run = invoke(&v, "", &opts).unwrap();
        assert!(run.timed_out);
        let inspect = Command::new("docker")
            .args(["container", "inspect", &name])
            .output()
            .unwrap();
        assert!(
            !inspect.status.success(),
            "container {name} survived timeout"
        );
        let marker = dir.join("marker");
        let before = std::fs::read(&marker).expect("fixture wrote marker before timeout");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            before,
            "orphan container still writes"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stop request against a live Docker vendor kills its client, removes
    /// the container, and returns only after both. The container keeps
    /// writing its bind mount until then, so the marker must stop growing.
    /// Uses a real local image; skipped where it is not installed.
    ///
    /// The cancel waits for the container's first write rather than for a
    /// fixed delay, so a host too busy to start a container in three
    /// seconds does not turn into a missing marker; the removal race
    /// `invoke` waits out ([`await_container_gone`]) is why the container is
    /// reliably gone by the time this inspects it.
    #[test]
    fn cancelled_docker_vendor_stops_its_container_before_returning() {
        let image = "alpine:3";
        let available = Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !available {
            forge_test_skip::skipping!("Docker cancel integration: {image} is not installed");
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "forge-agent-cancel-docker-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let name = format!("forge-agent-cancel-docker-{}-{stamp}", std::process::id());
        let _container = NamedContainer(name.clone());
        let label = test_run_label("agent-cancel-docker", stamp);
        let mut v = vendor(
            "sh",
            &[
                "-c",
                "i=0; while :; do i=$((i+1)); echo $i > /out/marker; sleep 0.05; done",
            ],
            PromptDelivery::Arg,
            VendorOutput::Text,
        );
        v.id = "cancel-fixture".to_string();
        let opts = InvokeOptions {
            timeout: Duration::from_secs(120),
            sandbox: Some(vec![
                "docker".into(),
                "run".into(),
                "--rm".into(),
                "-i".into(),
                "--name".into(),
                name.clone(),
                "--label".into(),
                label.clone(),
                "-v".into(),
                format!("{}:/out", dir.display()),
                image.into(),
                "{cmd}".into(),
            ]),
            ..InvokeOptions::default()
        };
        let cancel = std::sync::Arc::new(RuntimeCancel::default());
        let requester = std::sync::Arc::clone(&cancel);
        let marker = dir.join("marker");
        let watched = marker.clone();
        let result = with_runtime_cancel(std::sync::Arc::clone(&cancel), || {
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    // The container is live once it has written the bind
                    // mount once. Cancelling before that would prove
                    // nothing about a running writer being stopped.
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !watched.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    requester.request();
                });
                invoke(&v, "", &opts)
            })
        });
        assert!(result.unwrap_err().contains("was cancelled"));
        assert_eq!(cancel.unconfirmed(), None);
        let inspect = Command::new("docker")
            .args(["container", "inspect", &name])
            .output()
            .unwrap();
        assert!(
            !inspect.status.success(),
            "container {name} survived the cancel"
        );
        let before = std::fs::read(&marker).expect("fixture wrote marker before cancel");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            before,
            "container kept writing after return"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Output larger than a pipe buffer must not deadlock the poll loop.
    #[test]
    fn large_output_does_not_deadlock() {
        let v = vendor(
            "sh",
            &[
                "-c",
                "for i in $(seq 1 20000); do echo 'padding line for pipe buffer'; done",
            ],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        let run = invoke(
            &v,
            "",
            &InvokeOptions::with_timeout(Duration::from_secs(30)),
        )
        .unwrap();
        assert!(!run.timed_out, "should have completed, not timed out");
        assert!(
            run.stdout.len() > 65_536,
            "expected output past a pipe buffer, got {}",
            run.stdout.len()
        );
    }

    /// A generator that reports an unbounded (`usize::MAX`) total, used to
    /// prove `read_bounded` stops growing its buffer without needing an
    /// actually-unbounded real stream in the test.
    struct Infinite {
        byte: u8,
    }

    impl Read for Infinite {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(self.byte);
            Ok(buf.len())
        }
    }

    #[test]
    fn read_bounded_returns_full_content_under_the_cap() {
        let (s, truncated) = read_bounded(std::io::Cursor::new(b"hello".to_vec()), 1024);
        assert_eq!(s, "hello");
        assert!(!truncated);
    }

    #[test]
    fn read_bounded_caps_captured_bytes_and_reports_truncation() {
        let (s, truncated) = read_bounded(std::io::Cursor::new(vec![b'x'; 200]), 100);
        assert_eq!(s.len(), 100, "captured content must not exceed the cap");
        assert!(truncated);
    }

    /// The whole reason `read_bounded` keeps reading past the cap instead of
    /// stopping: this must terminate rather than hang, exactly like a real
    /// hostile/runaway vendor writing far more than a pipe buffer would.
    #[test]
    fn read_bounded_drains_a_stream_much_larger_than_the_cap_without_hanging() {
        let reader = Infinite { byte: b'z' }.take(50 * 1024 * 1024); // 50MB
        let (s, truncated) = read_bounded(reader, 1024);
        assert_eq!(s.len(), 1024);
        assert!(truncated);
    }

    /// Feature work happens in a worktree, so the agent must run there — not
    /// wherever the harness was invoked.
    #[test]
    fn cwd_decides_which_directory_the_agent_acts_in() {
        let dir = {
            sweep_dead_scratch_dirs_2c196957();
            std::env::temp_dir()
        }
        .join(format!("forge-agent-cwd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let v = vendor("pwd", &[], PromptDelivery::Stdin, VendorOutput::Text);

        let run = invoke(&v, "", &InvokeOptions::default().in_dir(&dir)).unwrap();
        // Compare canonicalized: /tmp may be a symlink.
        assert_eq!(
            std::fs::canonicalize(run.reply.trim()).unwrap(),
            std::fs::canonicalize(&dir).unwrap()
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_working_directory_is_reported_before_spawning() {
        let v = vendor("pwd", &[], PromptDelivery::Stdin, VendorOutput::Text);
        let err = invoke(&v, "", &InvokeOptions::default().in_dir("/no/such/dir/xyz")).unwrap_err();
        assert!(
            err.contains("working directory does not exist"),
            "got: {}",
            err
        );
    }

    #[test]
    fn missing_binary_is_a_clear_error() {
        let v = vendor(
            "forge-no-such-agent-xyz",
            &[],
            PromptDelivery::Stdin,
            VendorOutput::Text,
        );
        assert!(invoke(&v, "", &InvokeOptions::default())
            .unwrap_err()
            .contains("failed to spawn"));
    }
}
