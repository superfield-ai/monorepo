//! A step runner over FastEnv's rootless runtime, for a host whose Docker daemon starts no container.
//!
//! Plan: flowd-fastenv-sandbox-parity (docs/prototypes/forge-prototype-plan.md §5 ctl; owner decision 4).
//! Intent: the forge's CI runs on FastEnv, and flowd still makes the attempt, the record and the signed receipt.
//! Approach: `step_runtime: {kind: fastenv_exec, ...}` in flowd's config selects this runner for attempt steps. It
//!           is off by default, and a flowd that is not a `developer` install refuses to start with it. Each step is
//!           `fastenv fork`, `fastenv exec` and `fastenv discard` (`forge_sandbox::fastenv_exec`), a program
//!           boundary, because ctl links no fastenv crate. The project's image names a base of the fastenv data
//!           root as `fastenv:<base>`. The runner keeps a small file per running step, so the supervisor here
//!           answers for the step's process group as the Docker supervisor answers for a container.
//! Status: prototype only. Ran once on the forge demo on 23 December 2026, no test. Not at parity with Docker:
//!         no network, no secrets, no environment, no cache mounts by volume, no image build, no hard disk bound.
//!         The independent watchdog still looks for a Docker container, so it does not stop a step of this runner.
//!         The runner stops a step itself after `step_seconds`. The v1 `run_step` socket path still runs Docker.
//!         The native backend (`forge_sandbox::native_ci`) stays the path to parity and stays unselectable.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge_core::SandboxConfig;
use forge_flowd_protocol::AttemptRecord;
use forge_sandbox::fastenv_exec::{plan_step, FastenvProgram};
use serde::{Deserialize, Serialize};

use crate::attempt_state::{RuntimeProbe, RuntimeSupervisor};
use crate::execution::{AttemptStepRuntime, StepRun};
use crate::profile_limits::RuntimeCapabilities;

/// `step_runtime:` in flowd's config. Absent is Docker, as before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepRuntimeConfig {
    /// The confined `docker run` path.
    #[default]
    Docker,
    /// PROTOTYPE ONLY: each attempt step runs through the `fastenv` program.
    FastenvExec {
        /// The `fastenv` program, built with its command-line verbs (`fork`, `exec`, `discard`).
        program: PathBuf,
        /// The fastenv data root that holds the bases.
        root: PathBuf,
        /// The longest one step may run, in seconds. The runner stops the step after it.
        #[serde(default = "default_step_seconds")]
        step_seconds: u64,
        /// Ask `fastenv exec` for the record of the files each step reads in its checkout (`--read-record`), for
        /// flowd's shadow predictions ([`crate::check_reuse_inputs`]). Off by default. The program must know the
        /// flag: one that does not fails every step.
        #[serde(default)]
        read_records: bool,
        /// The owners' stores of compiled crates, bound into every step ([`crate::build_store_mounts`]). Absent, a
        /// step has none.
        #[serde(default)]
        build_store: Option<crate::build_store_mounts::BuildStoreMounts>,
    },
}

fn default_step_seconds() -> u64 {
    900
}

/// The folder of the per-step files, under flowd's run root.
fn steps_dir(run_root: &Path) -> PathBuf {
    run_root.join("fastenv-steps")
}

/// The attempt id in a step label such as `flowd.execution=<id>`, made safe for a file and a fork name.
fn label_id(label: &str) -> String {
    label
        .rsplit('=')
        .next()
        .unwrap_or(label)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// What the runner writes before a step's process exists to anyone else: the process group and when its leader began.
#[derive(Debug, Serialize, Deserialize)]
struct StepProcess {
    pgid: i32,
    /// Field 22 of `/proc/<pid>/stat`, so a reused pid is not taken for the step.
    start_ticks: u64,
}

fn start_ticks(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name can hold spaces and brackets, so count from the last `)`.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn group_alive(pgid: i32) -> bool {
    // Signal 0 only asks. ESRCH is the one answer that means no process is left in the group.
    // SAFETY: `kill` with signal 0 sends nothing.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn signal_group(pgid: i32, signal: i32) {
    if pgid > 1 {
        // SAFETY: a plain signal to a process group this runner made itself.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

/// Whether the recorded step still has a process. A leader with another start time is another program.
fn recorded_alive(step: &StepProcess) -> bool {
    match start_ticks(step.pgid) {
        Some(ticks) if ticks != step.start_ticks => false,
        _ => group_alive(step.pgid),
    }
}

/// The runner. One instance serves every attempt of this flowd.
pub struct FastenvStepRunner {
    fastenv: FastenvProgram,
    run_root: PathBuf,
    step_seconds: u64,
    read_records: bool,
    counter: AtomicU64,
}

impl FastenvStepRunner {
    pub fn new(program: PathBuf, root: PathBuf, run_root: PathBuf, step_seconds: u64) -> Self {
        FastenvStepRunner {
            fastenv: FastenvProgram { program, root },
            run_root,
            step_seconds,
            read_records: false,
            counter: AtomicU64::new(0),
        }
    }

    /// Ask for a step read record of every step (`step_runtime.read_records`).
    pub fn with_read_records(mut self, on: bool) -> Self {
        self.read_records = on;
        self
    }

    /// `fastenv probe`: the host grant and the layers a job gets. An error names what the program said.
    pub fn probe(&self) -> Result<String, String> {
        let output = Command::new(&self.fastenv.program)
            .arg("probe")
            .arg("--root")
            .arg(&self.fastenv.root)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.fastenv.program.display()))?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() {
            Ok(said.trim().to_string())
        } else {
            Err(format!(
                "`fastenv probe` refused (exit {:?}): {}",
                output.status.code(),
                said.trim()
            ))
        }
    }

    fn fastenv(&self, args: &[String]) -> Result<(), String> {
        let output = Command::new(&self.fastenv.program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.fastenv.program.display()))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "`fastenv {}` failed (exit {:?}): {}",
                args.first().map(String::as_str).unwrap_or_default(),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

fn drain<R: Read>(mut stream: R, limit: usize, exhausted: &AtomicBool) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        let room = limit.saturating_sub(kept.len());
        if n > room {
            exhausted.store(true, Ordering::SeqCst);
        }
        kept.extend_from_slice(&buf[..n.min(room)]);
    }
    kept
}

impl AttemptStepRuntime for FastenvStepRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        let id = label_id(label);
        let fork_name = format!(
            "flowd-{id}-{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::SeqCst)
        );
        let mut step = plan_step(&self.fastenv, sandbox, workspace, env, &fork_name, command)?;
        // The record of what this step reads, for the shadow log. One file per attempt: its steps run one by one,
        // and the engine takes the file when the step ends. An old one is never taken for this step's.
        let observed = crate::check_reuse_inputs::observed_path(&self.run_root, &id);
        let _ = std::fs::remove_file(&observed);
        if self.read_records {
            if let Some(dir) = observed.parent() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
            }
            // After the verb, before the fork's name: `exec --read-record FILE ...`.
            step.exec.insert(1, "--read-record".to_string());
            step.exec.insert(2, observed.display().to_string());
        }
        let dir = steps_dir(&self.run_root);
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let record = dir.join(format!("{id}.json"));

        self.fastenv(&step.fork)?;
        // A new process group, so one signal reaches `fastenv exec`, the launcher and the job.
        let spawned = Command::new(&self.fastenv.program)
            .args(&step.exec)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = self.fastenv(&step.discard);
                return Err(format!(
                    "cannot spawn {}: {e}",
                    self.fastenv.program.display()
                ));
            }
        };
        let pgid = child.id() as i32;
        let process = StepProcess {
            pgid,
            start_ticks: start_ticks(pgid).unwrap_or(0),
        };
        if let Err(e) = std::fs::write(
            &record,
            serde_json::to_vec(&process).unwrap_or_default(),
        ) {
            signal_group(pgid, libc::SIGKILL);
            let _ = child.wait();
            let _ = self.fastenv(&step.discard);
            return Err(format!("cannot write {}: {e}", record.display()));
        }

        let exhausted = Arc::new(AtomicBool::new(false));
        let limit = usize::try_from(max_output_bytes).unwrap_or(usize::MAX);
        let out = child.stdout.take().expect("piped");
        let err = child.stderr.take().expect("piped");
        let out_flag = Arc::clone(&exhausted);
        let out_thread = std::thread::spawn(move || drain(out, limit, &out_flag));
        let err_flag = Arc::clone(&exhausted);
        let err_thread = std::thread::spawn(move || drain(err, limit, &err_flag));

        let started = Instant::now();
        let mut stopped: Option<&str> = None;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => {
                    signal_group(pgid, libc::SIGKILL);
                    return Err(format!("wait failed: {e}"));
                }
            }
            if stopped.is_none() {
                if exhausted.load(Ordering::SeqCst) {
                    stopped = Some("the step's output passed its budget");
                } else if started.elapsed() >= Duration::from_secs(self.step_seconds) {
                    stopped = Some("the step ran longer than step_seconds");
                }
                if stopped.is_some() {
                    signal_group(pgid, libc::SIGKILL);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // Whatever of the group outlived its leader goes now. The pipes close only when every holder is gone.
        signal_group(pgid, libc::SIGKILL);
        let out_bytes = out_thread.join().unwrap_or_default();
        let err_bytes = err_thread.join().unwrap_or_default();
        if !group_alive(pgid) {
            let _ = std::fs::remove_file(&record);
        }
        if let Err(why) = self.fastenv(&step.discard) {
            eprintln!("flowd: fastenv step runtime: {why}");
        }

        let stdout = String::from_utf8_lossy(&out_bytes).to_string();
        let mut stderr = String::from_utf8_lossy(&err_bytes).to_string();
        if let Some(why) = stopped {
            stderr.push_str(&format!("\nflowd: stopped: {why}\n"));
        }
        let output_exhausted = exhausted.load(Ordering::SeqCst)
            || (stdout.len() + stderr.len()) as u64 > max_output_bytes;
        let passed = status.success() && stopped.is_none() && !output_exhausted;
        Ok(StepRun {
            exit_code: status.code(),
            stdout,
            stderr,
            failed_command: (!passed).then(|| command.to_string()),
            output_exhausted,
        })
    }

    /// `fastenv exec` sets `pids.max` on the run cgroup. No hard disk bound exists on this path, so a profile
    /// with `workspace_bytes` is refused at admission (`profile_limits::admit`).
    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            pids_limit: true,
            storage_quota: false,
            detail: "fastenv exec: run cgroup with pids.max, no hard disk bound".to_string(),
        }
    }
}

/// The supervisor for this runner's steps: the process group in the step's file.
pub struct FastenvRuntimeSupervisor {
    run_root: PathBuf,
}

impl FastenvRuntimeSupervisor {
    pub fn new(run_root: PathBuf) -> Self {
        FastenvRuntimeSupervisor { run_root }
    }

    fn file(&self, record: &AttemptRecord) -> PathBuf {
        steps_dir(&self.run_root).join(format!(
            "{}.json",
            label_id(&record.execution_id.to_string())
        ))
    }

    fn read(&self, record: &AttemptRecord) -> Result<Option<StepProcess>, ()> {
        match std::fs::read(self.file(record)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| ()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(()),
        }
    }
}

impl RuntimeSupervisor for FastenvRuntimeSupervisor {
    fn probe(&self, record: &AttemptRecord) -> RuntimeProbe {
        match self.read(record) {
            Ok(None) => RuntimeProbe::Absent,
            Ok(Some(step)) if recorded_alive(&step) => RuntimeProbe::Found,
            Ok(Some(_)) => {
                let _ = std::fs::remove_file(self.file(record));
                RuntimeProbe::Absent
            }
            Err(()) => RuntimeProbe::Undeterminable,
        }
    }

    fn terminate(&self, record: &AttemptRecord) -> RuntimeProbe {
        if let Ok(Some(step)) = self.read(record) {
            if recorded_alive(&step) {
                signal_group(step.pgid, libc::SIGKILL);
                // The kernel ends the job's pid namespace with its first process. Give it a moment to be seen.
                for _ in 0..100 {
                    if !group_alive(step.pgid) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        self.probe(record)
    }
}
