//! A confined command as a context-operation step executor
//! (`ctx-executor-budgets`, `docs/contextctl/architecture.md` §§7.1, 10).
//!
//! The transport-neutral boundary is `flowd_authority::context_ops::executor`;
//! this is the adapter that lives next to the sandbox. It runs one command in
//! a container that sees exactly the step's granted inputs, read-only, at
//! `/workspace`, and nothing else of the host: the root filesystem is
//! read-only, there is no network (an egress grant is refused, because the
//! egress proxy is not part of this adapter), the environment holds only the
//! credentials the step was granted, and cpu, memory and process count are
//! capped by the sandbox defaults. Standard output is the step's output and is
//! cut off, and the container killed, the moment it passes the output budget.
//! Output that echoes a granted credential is discarded. Cancellation kills the
//! container. Error text is redacted of every granted
//! credential before it leaves this module.
//!
//! The adapter's attestation is [`InputTrust::EnforcedInput`]: the confinement
//! above is the evidence that the command could read only the envelope.

use flowd_authority::context_ops::executor::{
    redact, BudgetExceeded, BudgetKind, CancelToken, ContextStepExecutor, ExecFailure, InputTrust,
    Meter, StepRequest,
};
use forge_core::SandboxConfig;
use forge_sandbox::{confine_retained_in, StableMount};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Bytes of the command's standard error kept for a failure message.
const STDERR_KEPT: usize = 4096;

static NEXT: AtomicU64 = AtomicU64::new(1);

pub struct ConfinedCommandExecutor {
    capability: String,
    image: String,
    program: String,
    args: Vec<String>,
    scratch_root: PathBuf,
    /// The docker client that kills and removes a run's container. Always
    /// `docker` in production; [`Self::with_docker_client`] swaps it so a
    /// test can make one call fail deterministically.
    docker: PathBuf,
    /// How long cleanup retries a refused kill or remove.
    cleanup_deadline: Duration,
}

impl ConfinedCommandExecutor {
    /// `program args...` run inside `image`. `scratch_root` holds each run's
    /// private copy of its inputs and is removed after the run.
    pub fn new(
        capability: &str,
        image: &str,
        program: &str,
        args: &[&str],
        scratch_root: &Path,
    ) -> Self {
        ConfinedCommandExecutor {
            capability: capability.to_string(),
            image: image.to_string(),
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            scratch_root: scratch_root.to_path_buf(),
            docker: PathBuf::from("docker"),
            cleanup_deadline: CLEANUP_DEADLINE,
        }
    }

    /// Kill and remove containers through `client` instead of `docker`.
    /// For tests that need a kill or remove to fail on cue: the run itself
    /// still starts through the sandbox's own `docker`.
    pub fn with_docker_client(mut self, client: &Path) -> Self {
        self.docker = client.to_path_buf();
        self
    }

    /// Give up on a refused kill or remove after `deadline` instead of
    /// [`CLEANUP_DEADLINE`], so a test of the failure path stays short.
    pub fn with_cleanup_deadline(mut self, deadline: Duration) -> Self {
        self.cleanup_deadline = deadline;
        self
    }
}

fn input_file_name(name: &str) -> Result<&str, ExecFailure> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || name.starts_with('.')
    {
        return Err(ExecFailure::Failed(format!(
            "input name {name:?} is not a plain file name"
        )));
    }
    Ok(name)
}

/// How long cleanup keeps retrying a kill or remove that docker refused.
/// A loaded daemon answers slowly or not at all for seconds; giving up
/// sooner is what left containers behind (`context-executor-ignores-docker-errors`).
const CLEANUP_DEADLINE: Duration = Duration::from_secs(30);

/// One docker call, its failure kept for the message.
fn docker(client: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(client)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", client.display()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!(
            "docker {} exited {}: {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Whether a container named exactly `name` still exists, running or not.
fn container_exists(client: &Path, name: &str) -> Result<bool, String> {
    let filter = format!("name=^/{name}$");
    docker(client, &["ps", "-aq", "--filter", &filter]).map(|ids| !ids.is_empty())
}

/// Whether the container named `name` is running. Absent counts as not.
fn container_running(client: &Path, name: &str) -> Result<bool, String> {
    let filter = format!("name=^/{name}$");
    docker(client, &["ps", "-q", "--filter", &filter]).map(|ids| !ids.is_empty())
}

/// Kill the run's container and confirm it is no longer running. A kill
/// that docker refuses, or that lands before the container exists, is
/// retried until the container is seen stopped or the deadline passes.
fn stop_container(client: &Path, name: &str, within: Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + within;
    let mut last = String::new();
    loop {
        if let Err(e) = docker(client, &["kill", name]) {
            last = e;
        }
        match container_running(client, name) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => last = e,
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "container {name} was still running after kill: {last}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Remove the run's container and confirm it is gone. A remove that docker
/// refuses is retried until the container is seen absent or the deadline
/// passes; the error names the container so nothing leaks silently.
fn remove_container(client: &Path, name: &str, within: Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + within;
    let mut last = String::new();
    loop {
        if let Err(e) = docker(client, &["rm", "-f", "-v", name]) {
            last = e;
        }
        match container_exists(client, name) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => last = e,
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("container {name} was not removed: {last}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Remove the container, as one named failure.
fn clean_up(client: &Path, name: &str, within: Duration) -> Result<(), ExecFailure> {
    remove_container(client, name, within)
        .map_err(|e| ExecFailure::Failed(format!("cleanup failed: {e}")))
}

impl ContextStepExecutor for ConfinedCommandExecutor {
    fn capability(&self) -> &str {
        &self.capability
    }

    fn trust(&self) -> InputTrust {
        InputTrust::EnforcedInput
    }

    fn execute(
        &self,
        request: &StepRequest<'_>,
        _meter: &Meter,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, ExecFailure> {
        if !request.grants.egress.is_empty() {
            return Err(ExecFailure::Failed(
                "egress grants are not supported by the confined command adapter: the container \
                 has no network and the egress proxy is not part of this adapter"
                    .into(),
            ));
        }
        std::fs::create_dir_all(&self.scratch_root)
            .map_err(|e| ExecFailure::Failed(e.to_string()))?;
        let work = tempfile::Builder::new()
            .prefix("ctx-exec-")
            .tempdir_in(&self.scratch_root)
            .map_err(|e| ExecFailure::Failed(e.to_string()))?;
        let inputs_dir = work.path().join("inputs");
        std::fs::create_dir_all(&inputs_dir).map_err(|e| ExecFailure::Failed(e.to_string()))?;
        // Only the granted inputs exist in the directory the container sees.
        for input in request.inputs {
            let path = inputs_dir.join(input_file_name(&input.name)?);
            std::fs::write(&path, &input.bytes).map_err(|e| ExecFailure::Failed(e.to_string()))?;
        }
        let secrets: Vec<String> = request
            .grants
            .secrets()
            .iter()
            .map(|s| s.to_string())
            .collect();
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();

        let name = format!(
            "ctx-exec-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let config = SandboxConfig {
            image: self.image.clone(),
            docker_args: vec![
                "--name".into(),
                name.clone(),
                "--read-only".into(),
                "--tmpfs".into(),
                "/tmp:size=64m".into(),
            ],
            env: request.grants.credentials.keys().cloned().collect(),
            network: "none".into(),
            cpus: "1".into(),
            memory: "512m".into(),
            pids: "128".into(),
            ..SandboxConfig::default()
        };
        let mount = StableMount {
            volume: format!("{}:/workspace:ro", inputs_dir.display()),
            container_dir: PathBuf::from("/workspace"),
        };
        let (program, args) = confine_retained_in(
            &config,
            &inputs_dir,
            &mount,
            &[],
            &format!("flowd.ctx-exec={name}"),
            &self.program,
            &self.args,
        )
        .map_err(ExecFailure::Failed)?;

        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (var, secret) in &request.grants.credentials {
            command.env(var, secret.expose());
        }
        let mut child = command
            .spawn()
            .map_err(|e| ExecFailure::Failed(format!("cannot start docker: {e}")))?;

        let limit = request.budget.output_bytes;
        let over = Arc::new(AtomicBool::new(false));
        let out = {
            let (mut pipe, over) = (child.stdout.take().expect("piped"), Arc::clone(&over));
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut buf = [0u8; 8192];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    kept.extend_from_slice(&buf[..n]);
                    if kept.len() as u64 > limit {
                        over.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                kept
            })
        };
        let err_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let err = {
            let (mut pipe, tail) = (child.stderr.take().expect("piped"), Arc::clone(&err_tail));
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap();
                    t.extend_from_slice(&buf[..n]);
                    if t.len() > STDERR_KEPT {
                        let cut = t.len() - STDERR_KEPT;
                        t.drain(..cut);
                    }
                }
            })
        };

        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(e.to_string()),
            }
            if cancel.is_cancelled() {
                let stopped = stop_container(&self.docker, &name, self.cleanup_deadline);
                let _ = child.wait();
                clean_up(&self.docker, &name, self.cleanup_deadline)?;
                stopped.map_err(|e| ExecFailure::Failed(format!("cleanup failed: {e}")))?;
                return Err(ExecFailure::Cancelled);
            }
            if over.load(Ordering::SeqCst) {
                let stopped = stop_container(&self.docker, &name, self.cleanup_deadline);
                let _ = child.wait();
                clean_up(&self.docker, &name, self.cleanup_deadline)?;
                stopped.map_err(|e| ExecFailure::Failed(format!("cleanup failed: {e}")))?;
                return Err(ExecFailure::Budget(BudgetExceeded {
                    kind: BudgetKind::OutputBytes,
                    limit,
                    attempted: limit + 1,
                }));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = err.join();
        let kept = out.join().unwrap_or_default();
        clean_up(&self.docker, &name, self.cleanup_deadline)?;
        // The reader stops at the budget, so the docker client can exit on a
        // broken pipe before the loop above noticed: the cause is the budget.
        if over.load(Ordering::SeqCst) {
            return Err(ExecFailure::Budget(BudgetExceeded {
                kind: BudgetKind::OutputBytes,
                limit,
                attempted: limit + 1,
            }));
        }
        match outcome {
            Ok(status) if status.success() => {
                if kept.len() as u64 > limit {
                    return Err(ExecFailure::Budget(BudgetExceeded {
                        kind: BudgetKind::OutputBytes,
                        limit,
                        attempted: kept.len() as u64,
                    }));
                }
                // A credential the step was granted must not travel onward in
                // its output: the output is retained and may be published.
                let text = String::from_utf8_lossy(&kept);
                if secret_refs.iter().any(|s| text.contains(s)) {
                    return Err(ExecFailure::Failed(
                        "the output contained a granted credential; it was discarded".into(),
                    ));
                }
                Ok(kept)
            }
            Ok(status) => {
                let tail = String::from_utf8_lossy(&err_tail.lock().unwrap()).into_owned();
                Err(ExecFailure::Failed(redact(
                    &format!("command exited with {status}: {}", tail.trim()),
                    &secret_refs,
                )))
            }
            Err(e) => Err(ExecFailure::Failed(redact(&e, &secret_refs))),
        }
    }
}
