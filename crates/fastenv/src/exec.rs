// exec.rs — `fastenv exec <fork-id> -- <cmd>` implementation.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md sections 3 and 4
//   - crates/fastenv/docs/prd.md section 0.1 (RL-1, RL-2, RL-10, N-6)
//
// Pipeline
// --------
//  1. Validate the request: the backend must be `fastenv`, the network mode
//     must be `none` (loopback only, I-3), and no limit may need a controller
//     this design does not delegate. Each is a refusal by name.
//  2. Run the probe (`grant::probe`): the Landlock ruleset and the seccomp
//     filter a job gets, then the grant check. A failure is a refusal before
//     anything is created. There is no weaker mode and no fallback to crun,
//     docker, or the host.
//  3. Resolve the fork's root from the registry, and its overlay layers for
//     an overlay-userns fork (`fork::overlay_of`). fastenv-ns mounts them at
//     the root inside its own namespaces; nothing is mounted on the host.
//  4. Make the run cgroup under the delegated subtree when the job asks for a
//     limit (`run_cgroup`).
//  5. Run the job through fastenv-ns at the grant path, with an environment
//     fastenv builds exactly (PATH, HOME=/tmp, active secret leases) and a
//     status pipe on fd 3 for setup failures.
//  6. Kill the run cgroup (cgroup.kill) and remove it. PID namespace teardown
//     already killed every orphan when the job's PID 1 exited.
//  7. Emit the run record: tier `grant`, backend `fastenv`, uid, gid (RL-10).
//
// crun is no longer on this path, and nothing here falls back to it. There is
// one tier, `grant` (OD-5), so no flag selects or lowers it.

use std::fmt;
use std::io::Read;
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::ValueEnum;
use serde::Serialize;

use crate::fork;
use crate::grant::{self, Refusal};
use crate::host_control_plane::SecretLease;
use crate::ns::{self, errno_name, Bind, RunSpec, Step};
use crate::registry::{Registry, RegistryError};
use crate::run_cgroup::{shares_to_weight, Limits, RunCgroup};
use crate::telemetry::{CgroupUsage, JobTrace, TRACEPARENT};

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Options parsed from the `exec` subcommand flags.
#[derive(Debug)]
pub struct ExecOptions {
    /// The CI backend the job request selects. Anything but `fastenv` is
    /// refused (redesign-architecture.md section 4).
    pub backend: String,
    /// CPU shares (cgroup cpu.weight) or a cpuset (refused: not delegated).
    pub cpu: Option<CpuSpec>,
    /// cpu.max as a number of CPUs.
    pub cpus: Option<f64>,
    /// Memory limit in bytes (memory.max, with memory.swap.max 0).
    pub memory: Option<u64>,
    /// pids.max.
    pub pids: Option<u64>,
    /// Network mode. Only `none` (loopback only) is available.
    pub network: GuestNetworkMode,
    /// Host directory bound read-write at /workspace, which becomes the cwd.
    pub workspace: Option<PathBuf>,
    /// Declared mounts, such as caches.
    pub binds: Vec<Bind>,
    /// Active SecretLeases whose values are injected into the job
    /// environment at exec time. Expired leases are skipped with a warning.
    /// Secrets are never written to disk or logged at INFO level or below.
    pub secret_leases: Vec<SecretLease>,
    /// Wall-clock limit. The run is killed when it passes it.
    pub wall_clock: Option<Duration>,
    /// CPU-time budget in seconds, read from the run cgroup's `cpu.stat`.
    pub cpu_seconds: Option<u64>,
    /// Disk budget in bytes: the fork's upper layer plus the bound workspace.
    pub disk_bytes: Option<u64>,
    /// The caller's trace. When set the job sees `TRACEPARENT` and nothing
    /// else inherited, and the run record carries the trace id.
    pub trace: Option<JobTrace>,
}

/// Why fastenv stopped a run that went over a limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "limit", rename_all = "kebab-case")]
pub enum StopReason {
    WallClock {
        limit_secs: u64,
    },
    CpuTime {
        limit_secs: u64,
        used_secs: u64,
    },
    Memory {
        limit_bytes: u64,
    },
    Disk {
        limit_bytes: u64,
        used_bytes: u64,
    },
    /// The disk walk failed, for example on a directory the job made unreadable. A walk that cannot count
    /// counts as over the limit, never as zero. On the wire it is the `disk` limit.
    #[serde(rename = "disk")]
    DiskUnmeasurable {
        limit_bytes: u64,
    },
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StopReason::WallClock { limit_secs } => {
                write!(f, "stopped: the run passed its wall-clock limit of {limit_secs}s")
            }
            StopReason::CpuTime { limit_secs, used_secs } => write!(
                f,
                "stopped: the run used {used_secs}s of CPU time, over its limit of {limit_secs}s"
            ),
            StopReason::Memory { limit_bytes } => write!(
                f,
                "stopped: the run was killed for passing its memory limit of {limit_bytes} bytes"
            ),
            StopReason::Disk { limit_bytes, used_bytes } => write!(
                f,
                "stopped: the run wrote {used_bytes} bytes, over its disk limit of {limit_bytes} bytes"
            ),
            StopReason::DiskUnmeasurable { limit_bytes } => write!(
                f,
                "stopped: the run's disk use could not be measured, so it counts as over its disk limit of {limit_bytes} bytes"
            ),
        }
    }
}

/// The result of one run: the exit code, and why fastenv stopped it if it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub exit_code: i32,
    pub stopped: Option<StopReason>,
    /// What the job cgroup counted. `None` when the run had no cgroup.
    pub usage: Option<CgroupUsage>,
}

/// CPU resource specification.
#[derive(Debug, Clone)]
pub enum CpuSpec {
    /// Integer → OCI-style shares, applied as cgroup cpu.weight.
    Shares(u64),
    /// String with hyphen or comma → a cpuset.
    Cpuset(String),
}

/// Network modes a job request may name.
///
/// The grant tier gives every job its own network namespace with loopback
/// only (I-3). The egress modes are not designed yet (redesign-architecture.md
/// section 7, defeat run 4), and `host` would share the host's network, so
/// all but `none` are refused by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestNetworkMode {
    /// Share the caller's network namespace. Refused.
    Host,
    /// A private network namespace with loopback only.
    #[default]
    None,
    /// Private network namespace plus package mirror access. Refused.
    PackageMirrorOnly,
    /// Private network namespace plus an allowlist. Refused.
    Allowlist,
    /// Private network namespace with audited egress. Refused.
    AuditedEgress,
}

impl fmt::Display for GuestNetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            GuestNetworkMode::Host => "host",
            GuestNetworkMode::None => "none",
            GuestNetworkMode::PackageMirrorOnly => "package-mirror-only",
            GuestNetworkMode::Allowlist => "allowlist",
            GuestNetworkMode::AuditedEgress => "audited-egress",
        };
        f.write_str(label)
    }
}

impl Default for ExecOptions {
    fn default() -> Self {
        ExecOptions {
            backend: grant::BACKEND.to_owned(),
            cpu: None,
            cpus: None,
            memory: None,
            pids: None,
            network: GuestNetworkMode::None,
            workspace: None,
            binds: Vec::new(),
            secret_leases: Vec::new(),
            wall_clock: None,
            cpu_seconds: None,
            disk_bytes: None,
            trace: None,
        }
    }
}

/// Parse a CPU spec from a CLI string.
/// A string containing '-' or ',' is treated as a cpuset; otherwise parsed as shares.
pub fn parse_cpu_spec(s: &str) -> Result<CpuSpec> {
    if s.contains('-') || s.contains(',') {
        Ok(CpuSpec::Cpuset(s.to_owned()))
    } else {
        let shares: u64 = s
            .parse()
            .with_context(|| format!("invalid cpu shares: {}", s))?;
        Ok(CpuSpec::Shares(shares))
    }
}

/// Parse a `--bind SRC:DST[:ro|rw]` value. Both paths must be absolute.
pub fn parse_bind(s: &str) -> Result<Bind> {
    let parts: Vec<&str> = s.split(':').collect();
    let (source, target, read_only) = match parts.as_slice() {
        [src, dst] => (*src, *dst, false),
        [src, dst, "ro"] => (*src, *dst, true),
        [src, dst, "rw"] => (*src, *dst, false),
        _ => bail!("invalid --bind '{s}': expected SRC:DST[:ro|rw]"),
    };
    let (source, target) = (PathBuf::from(source), PathBuf::from(target));
    if !source.is_absolute() || !target.is_absolute() {
        bail!("invalid --bind '{s}': both paths must be absolute");
    }
    Ok(Bind {
        source,
        target,
        read_only,
    })
}

/// The run record of one job (RL-10, and `sandbox` in ctl's
/// `StepResultFile`, redesign-architecture.md section 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunRecord {
    pub fork_id: String,
    pub tier: &'static str,
    pub sandbox: Sandbox,
    pub exit_code: i32,
    pub duration_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<StopReason>,
    /// The trace the run belongs to (job contract, "Trace context").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

/// The backend and the ids the job ran as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sandbox {
    pub backend: &'static str,
    pub uid: u32,
    pub gid: u32,
}

impl RunRecord {
    pub fn new(fork_id: &str, exit_code: i32, duration_ms: u128) -> RunRecord {
        // SAFETY: getuid and getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        RunRecord {
            fork_id: fork_id.to_owned(),
            tier: grant::TIER,
            sandbox: Sandbox {
                backend: grant::BACKEND,
                uid,
                gid,
            },
            exit_code,
            duration_ms,
            stopped: None,
            trace_id: None,
        }
    }
}

/// Refuse a request this tier cannot honour, before the probe runs.
fn validate(opts: &ExecOptions) -> Result<Limits, Refusal> {
    grant::check_backend(&opts.backend)?;
    if opts.network != GuestNetworkMode::None {
        return Err(Refusal::Unsupported {
            what: format!(
                "network mode '{}' is not available: a fastenv job gets loopback only \
                 (redesign-architecture.md I-3), and egress is not designed yet (section 7, \
                 defeat run 4)",
                opts.network
            ),
        });
    }
    let cpu_weight = match &opts.cpu {
        None => None,
        Some(CpuSpec::Shares(s)) => Some(shares_to_weight(*s)),
        Some(CpuSpec::Cpuset(cs)) => {
            return Err(Refusal::Unsupported {
                what: format!(
                    "cpuset '{cs}' is not available: the cpuset controller is not delegated \
                     (redesign-architecture.md H-8)"
                ),
            })
        }
    };
    Ok(Limits {
        memory: opts.memory,
        pids: opts.pids,
        cpus: opts.cpus,
        cpu_weight,
    })
}

/// Execute a command inside the fork's isolated environment.
///
/// Returns the exit code of the command (to be used as fastenv's exit code).
/// A refusal is returned as an error that downcasts to `grant::Refusal`.
///
/// * `fork_id`  — the fork's registry key.
/// * `command`  — argv[0..] to execute inside the job.
/// * `root`     — fastenv data root.
/// * `opts`     — backend, limits, mounts, and leases.
pub fn run_exec(fork_id: &str, command: &[String], root: &Path, opts: &ExecOptions) -> Result<i32> {
    let outcome = run_exec_outcome(fork_id, command, root, opts)?;
    if let Some(reason) = &outcome.stopped {
        eprintln!("fastenv: {reason}");
    }
    Ok(outcome.exit_code)
}

/// As `run_exec`, and reports why fastenv stopped the run when a limit did.
pub fn run_exec_outcome(
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
) -> Result<Outcome> {
    run_exec_counting(fork_id, command, root, opts, &[])
}

/// As [`run_exec_outcome`]. The disk limit also counts the bytes under `also_counted`, beside the fork's own layer
/// and the workspace. A profile names the job's writable mounts there (`exec_profiled`).
fn run_exec_counting(
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
    also_counted: &[PathBuf],
) -> Result<Outcome> {
    let started_at = Instant::now();

    if command.is_empty() {
        bail!("exec: no command specified");
    }

    // ── 1–2. Validate, then probe, before anything is created ────────────────
    let limits = validate(opts)?;
    grant::probe()?;

    // ── 3. Resolve the fork's root ───────────────────────────────────────────
    let registry = Registry::open(root)?;
    let fork_entry = registry.get_fork(fork_id).map_err(|e| match e {
        RegistryError::NotFound(_) => {
            anyhow::anyhow!("exec: fork not found: {}", fork_id)
        }
        other => anyhow::anyhow!("exec: registry error: {}", other),
    })?;
    let merged_path = fork_entry.merged_path.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "exec: fork '{}' has no root (merged_path is absent); run `fastenv fork` first",
            fork_id
        )
    })?;
    if !merged_path.is_dir() {
        bail!(
            "exec: fork root '{}' does not exist for fork '{}'",
            merged_path.display(),
            fork_id
        );
    }

    let overlay = fork::overlay_of(&registry, &fork_entry)?;
    let spec = RunSpec {
        overlay,
        ..run_spec(&merged_path, command, opts)
    };
    let env = job_env(
        &active_leases(&opts.secret_leases, Utc::now()),
        opts.trace.as_ref(),
    );

    // ── 4. Run cgroup, only when a limit is asked for ────────────────────────
    // A stop limit needs the cgroup too: cgroup.kill is how every process of
    // the run is reached.
    let stop_limited =
        opts.wall_clock.is_some() || opts.cpu_seconds.is_some() || opts.disk_bytes.is_some();
    let cgroup = if limits.is_empty() && !stop_limited {
        None
    } else {
        Some(RunCgroup::create(&run_id(fork_id), &limits)?)
    };
    let spec = RunSpec {
        cgroup: cgroup.as_ref().map(|c| c.path.clone()),
        ..spec
    };

    // ── 5. Run through fastenv-ns ────────────────────────────────────────────
    let mut disk_paths = vec![fork_entry.upper_path.clone()];
    disk_paths.extend(opts.workspace.clone());
    disk_paths.extend(also_counted.iter().cloned());
    let watch = Watch {
        wall_clock: opts.wall_clock,
        cpu_seconds: opts.cpu_seconds,
        disk: opts.disk_bytes.map(|max| (disk_paths, max)),
        memory: opts.memory,
        cgroup: cgroup.as_ref().map(|c| c.path.clone()),
    };
    let (exit_code, failure, stopped) = launch(Path::new(grant::GRANT_PATH), &spec, &env, &watch)?;

    // ── 6. Read what the cgroup counted, then no process of the run survives ─
    let usage = cgroup.as_ref().map(|c| CgroupUsage::read(&c.path));
    drop(cgroup);

    if let Some((step, e)) = failure {
        if step.needs_grant() || step.is_layer() {
            return Err(Refusal::from_failure((step, e)).into());
        }
        if step != Step::Execve {
            bail!(
                "exec: fastenv-ns setup failed at {}: {}",
                step.name(),
                errno_name(e)
            );
        }
    }

    // ── 7. Run record ────────────────────────────────────────────────────────
    let mut record = RunRecord::new(fork_id, exit_code, started_at.elapsed().as_millis());
    record.stopped = stopped.clone();
    record.trace_id = opts.trace.as_ref().map(|t| t.trace_id().to_owned());
    tracing::info!(
        command = "exec",
        fork_id = fork_id,
        exec_command = ?command,
        exit_code = exit_code,
        tier = record.tier,
        run_record = %serde_json::to_string(&record).unwrap_or_default(),
        "exec complete"
    );
    Ok(Outcome {
        exit_code,
        stopped,
        usage,
    })
}

// ---------------------------------------------------------------------------
// The step read record of one `exec` (`exec --read-record FILE`)
// ---------------------------------------------------------------------------

// Plan: fastenv-step-read-record (docs/prototypes/forge-prototype-plan.md §4.6 and §5 FastEnv: "A record of the files
//       a step reads"); the consumer is flowd's shadow log of CI memory (`ctl/crates/flowd/src/check_reuse.rs`).
// Intent: a CI step that flowd runs through `fastenv exec` leaves the record of what it read in its checkout.
// Approach: `exec` itself starts `forge_ci::step_reads::StepReadRecorder` on the bound workspace before the job and
//           ends it after the job's exit was observed, so the caller links no FastEnv crate and reads one JSON file.
//           `outside` is stated here, where it is known: the base's layer digest, a fork whose own layer is empty,
//           the command, the limits, the network mode and the mounts. A writable mount must be empty at the start
//           and a read-only one empty throughout, as the recorder asks. Nobody declares anything to `exec`, so every
//           record names `ambient_input_not_observed`: the caller decides what a declaration of its own is worth.
// Status: prototype. Ran on the forge demo on 23 December 2026, no test. A failure to start the record refuses the
//         run, and a failure to write it fails the command after the job, so no caller takes silence for a record.
/// The schema of the file `exec --read-record` writes.
pub const READ_RECORD_SCHEMA: &str = "fastenv.exec-read-record.v1";

/// A read record that is running. [`begin_read_record`] makes one, and [`ReadRecording::finish`] writes the file.
pub struct ReadRecording {
    recorder: crate::forge_ci::step_reads::StepReadRecorder,
    file: PathBuf,
    fork_id: String,
    base: String,
    base_layer_digest: Option<String>,
    started: Instant,
}

/// Start the record of what the job reads under `opts.workspace`. Call it right before the run.
pub fn begin_read_record(
    file: &Path,
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
) -> Result<ReadRecording> {
    use crate::forge_ci::step_reads::{StepInputs, StepReadRecorder};
    use sha2::{Digest, Sha256};
    let Some(workspace) = &opts.workspace else {
        bail!("exec: --read-record needs --workspace: the record is of the files read under it");
    };
    let registry = Registry::open(root)?;
    let fork = registry
        .get_fork(fork_id)
        .map_err(|e| anyhow::anyhow!("exec: --read-record: fork {fork_id}: {e}"))?;
    // The base's own statement of its layer. A base without one is not pinned, and then nothing outside is.
    let base_layer_digest = registry
        .get_base(&fork.base_key)
        .ok()
        .and_then(|base| std::fs::read(&base.meta_path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|meta| meta.get("layer_digest")?.as_str().map(str::to_string));
    // A fork that already holds writes of an earlier run starts from more than its base.
    let fresh =
        std::fs::read_dir(&fork.upper_path).is_ok_and(|mut entries| entries.next().is_none());
    let outside = base_layer_digest.as_ref().filter(|_| fresh).map(|layer| {
        let binds: Vec<String> = opts
            .binds
            .iter()
            .map(|b| {
                format!(
                    "{}:{}:{}",
                    b.source.display(),
                    b.target.display(),
                    b.read_only
                )
            })
            .collect();
        let stated = serde_json::json!({
            "schema": "fastenv.exec-outside.v1",
            "base_layer_digest": layer,
            "command": command,
            "backend": opts.backend,
            "cpu": format!("{:?}", opts.cpu),
            "cpus": opts.cpus.map(|c| c.to_string()),
            "memory": opts.memory,
            "pids": opts.pids,
            "network": format!("{:?}", opts.network),
            "binds": binds,
            "wall_clock_secs": opts.wall_clock.map(|d| d.as_secs()),
            "cpu_seconds": opts.cpu_seconds,
            "disk_bytes": opts.disk_bytes,
            "secret_leases": opts.secret_leases.len(),
        });
        format!(
            "sha256:{}",
            hex::encode(Sha256::digest(stated.to_string().as_bytes()))
        )
    });
    let mounts = |read_only: bool| -> Vec<PathBuf> {
        let of = opts.binds.iter().filter(|b| b.read_only == read_only);
        of.map(|b| b.source.clone()).collect()
    };
    let inputs = StepInputs {
        outside,
        empty_at_start: mounts(false),
        empty_throughout: mounts(true),
        declared_deterministic: false,
    };
    let recorder = StepReadRecorder::begin_with(workspace, fork_id, inputs)
        .map_err(|e| anyhow::anyhow!("exec: --read-record: {e}"))?;
    Ok(ReadRecording {
        recorder,
        file: file.to_path_buf(),
        fork_id: fork_id.to_string(),
        base: fork.base_key,
        base_layer_digest,
        started: Instant::now(),
    })
}

impl ReadRecording {
    /// End the record and write the file. `exited` says that the job's exit was observed.
    pub fn finish(self, exited: bool) -> Result<()> {
        use crate::forge_ci::step_reads::StepEnd;
        let wall_millis = self.started.elapsed().as_millis() as u64;
        // `validate` admits no network mode but `none`, so no job of `exec` has an egress endpoint.
        let reads = self.recorder.finish(StepEnd {
            exited,
            had_network: false,
        });
        let doc = serde_json::json!({
            "schema": READ_RECORD_SCHEMA,
            "fork": self.fork_id,
            "base": self.base,
            "base_layer_digest": self.base_layer_digest,
            "wall_millis": wall_millis,
            "reads": reads,
        });
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&doc)?)
            .with_context(|| format!("exec: --read-record: cannot write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.file)
            .with_context(|| format!("exec: --read-record: cannot write {}", self.file.display()))
    }
}

// ---------------------------------------------------------------------------
// The profile of one `exec` and its usage record (`exec --profile NAME --usage-record FILE`)
// ---------------------------------------------------------------------------

// Plan: fastenv-ci-parity-with-docker and flowd-fastenv-sandbox-parity (docs/prototypes/forge-prototype-plan.md §5
//       FastEnv and §12; owner decision 4; checklist "Next, in order" item 4).
// Intent: a caller asks `exec` for one named set of bounds for a CI step in place of loose flags, and reads back what
//         the step used. flowd's prototype step runtime is the caller (`ctl/crates/flowd/src/step_fastenv.rs`).
// Approach: `ci-step` is a profile of this verb only. It is not a profile of the version 1 server: `native-worker`
//           and `ci-isolated` are acceptance contracts of that server (service-seam.md, "Runtime contract, version
//           1"), and this verb proves none of them. `ci-isolated` and `native-agent-proxy` are the hostile-writer
//           profiles. They need a hard disk bound (prd.md section 0.3, item 5), and this verb has only the watched
//           one, so both are refused here by the name canon gives the missing part, `disk:hard`.
//           `ci-step` asks for every bound this verb can keep: memory, pids, wall clock, CPU time and disk. A
//           missing one is a refusal that names it. The network is loopback only and no secret lease is taken.
//           The disk bound is OBSERVED: fastenv walks the fork's own layer, the workspace and each writable mount
//           about ten times a second and ends the run when the sum is over. A fast writer can pass the bound
//           before the next walk. The record says `observed` and never `hard`. The job's `/tmp` is a tmpfs inside
//           the job, so its pages count against `memory.max`, which the kernel keeps.
//           The usage record is written after the run: what the run cgroup counted, the bytes on disk before and
//           after, the time, and the limit that ended the run if one did. A run that was refused writes none.
// Status: prototype. Ran on the forge demo, no test.
/// The one profile `exec` serves.
pub const CI_STEP_PROFILE: &str = "ci-step";
/// The schema of the file `exec --usage-record` writes.
pub const USAGE_RECORD_SCHEMA: &str = "fastenv.exec-usage.v1";

/// Refuse a profile this verb does not serve, and a `ci-step` request that lacks one of its bounds.
pub fn check_profile(name: &str, opts: &ExecOptions) -> std::result::Result<(), Refusal> {
    let refuse = |what: String| Err(Refusal::Unsupported { what });
    if crate::quota::is_hostile_writer_profile(name) {
        return refuse(format!(
            "profile '{name}' is not available: it needs a hard disk bound, and `fastenv exec` has only an observed              one. Missing capability: disk:hard (prd.md section 0.3, item 5). The profile this verb serves is              '{CI_STEP_PROFILE}', whose disk bound is observed"
        ));
    }
    if name != CI_STEP_PROFILE {
        return refuse(format!(
            "profile '{name}' is not a profile of `fastenv exec`. It serves '{CI_STEP_PROFILE}' only. The profiles              of the version 1 server are asked of that server"
        ));
    }
    let missing: Vec<&str> = [
        ("--memory", opts.memory.is_none()),
        ("--pids", opts.pids.is_none()),
        ("--wall-clock-secs", opts.wall_clock.is_none()),
        ("--cpu-seconds", opts.cpu_seconds.is_none()),
        ("--disk-bytes", opts.disk_bytes.is_none()),
    ]
    .into_iter()
    .filter_map(|(flag, absent)| absent.then_some(flag))
    .collect();
    if !missing.is_empty() {
        return refuse(format!(
            "profile '{CI_STEP_PROFILE}' bounds memory, processes, wall-clock time, CPU time and disk, and this              request leaves out {}",
            missing.join(", ")
        ));
    }
    if opts.network != GuestNetworkMode::None {
        return refuse(format!(
            "profile '{CI_STEP_PROFILE}' has loopback only, and this request asks for network mode '{}'",
            opts.network
        ));
    }
    if !opts.secret_leases.is_empty() {
        return refuse(format!(
            "profile '{CI_STEP_PROFILE}' takes no secret: a secret is brokered and never delivered into the job              (prd.md section 4.6)"
        ));
    }
    Ok(())
}

/// The bytes under each path the disk bound counts, or `None` for one that cannot be walked.
fn counted_bytes(paths: &[PathBuf]) -> Vec<Option<u64>> {
    paths
        .iter()
        .map(|p| crate::du::walk_upper_bytes(p).ok())
        .collect()
}

/// Run one job under `profile`, and write its usage record to `usage_record` when one is asked for.
///
/// The exit code is the job's. A refusal is an error that downcasts to `grant::Refusal`, and then no record exists.
pub fn exec_profiled(
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
    profile: Option<&str>,
    usage_record: Option<&Path>,
) -> Result<i32> {
    if let Some(name) = profile {
        check_profile(name, opts)?;
    }
    // What the bound counts beside the fork's own layer and the workspace: the writable mounts.
    let writable: Vec<PathBuf> = match profile {
        Some(_) => opts
            .binds
            .iter()
            .filter(|b| !b.read_only)
            .map(|b| b.source.clone())
            .collect(),
        None => Vec::new(),
    };
    let upper = Registry::open(root)
        .ok()
        .and_then(|r| r.get_fork(fork_id).ok())
        .map(|f| f.upper_path);
    let mut counted: Vec<PathBuf> = upper.iter().cloned().collect();
    counted.extend(opts.workspace.clone());
    counted.extend(writable.iter().cloned());
    let before = usage_record.map(|_| counted_bytes(&counted));
    let started = Instant::now();
    let mut outcome = run_exec_counting(fork_id, command, root, opts, &writable)?;
    let wall_millis = started.elapsed().as_millis() as u64;
    // The wall clock runs until the launcher is gone, and on a busy host the launcher can stay in the kernel for
    // minutes after the job's command ended (seen on the forge demo: a 3 second command, 205 seconds). A job that
    // was killed never exits 0, so a wall-clock stop with exit 0 is a command that ended by itself in time. It is
    // recorded as late and not as stopped.
    let exit_was_late =
        matches!(outcome.stopped, Some(StopReason::WallClock { .. })) && outcome.exit_code == 0;
    if exit_was_late {
        outcome.stopped = None;
    }
    if let Some(reason) = &outcome.stopped {
        eprintln!("fastenv: {reason}");
    }
    let Some(file) = usage_record else {
        return Ok(outcome.exit_code);
    };
    let after = counted_bytes(&counted);
    let before = before.unwrap_or_default();
    let sum = |v: &[Option<u64>]| {
        v.iter()
            .try_fold(0u64, |a, b| b.map(|b| a.saturating_add(b)))
    };
    let (bytes_before, bytes_after) = (sum(&before), sum(&after));
    // SAFETY: getuid and getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let usage = outcome.usage.as_ref();
    let doc = serde_json::json!({
        "schema": USAGE_RECORD_SCHEMA,
        "fork": fork_id,
        "profile": profile,
        "tier": grant::TIER,
        "backend": grant::BACKEND,
        "uid": uid,
        "gid": gid,
        "network": opts.network.to_string(),
        "secrets": opts.secret_leases.len(),
        "limits": {
            "memory_bytes": opts.memory,
            "pids": opts.pids,
            "cpus": opts.cpus,
            "wall_clock_secs": opts.wall_clock.map(|d| d.as_secs()),
            "cpu_seconds": opts.cpu_seconds,
            "disk_bytes": opts.disk_bytes,
        },
        // Never `hard` on this verb: the bound is a walk, about ten times a second.
        "disk_bound": opts.disk_bytes.map(|_| "observed"),
        "mounts": {
            "workspace": opts.workspace.is_some(),
            "read_only": opts.binds.iter().filter(|b| b.read_only).map(|b| b.target.display().to_string()).collect::<Vec<_>>(),
            "writable": opts.binds.iter().filter(|b| !b.read_only).map(|b| b.target.display().to_string()).collect::<Vec<_>>(),
        },
        "exit_code": outcome.exit_code,
        // Until the launcher was gone. It can be much longer than the command ran: see `exit_was_late`.
        "wall_millis": wall_millis,
        "exit_was_late": exit_was_late,
        "stopped": outcome.stopped,
        "usage": {
            "cpu_usec": usage.and_then(|u| u.cpu_usec),
            "memory_peak_bytes": usage.and_then(|u| u.memory_peak_bytes),
            "oom_kills": usage.and_then(|u| u.oom_kills),
            "io_read_bytes": usage.and_then(|u| u.io_read_bytes),
            "io_write_bytes": usage.and_then(|u| u.io_write_bytes),
            "pids_peak": usage.and_then(|u| u.pids_peak),
            // A counter the cgroup did not give is named here and is null above. It never means zero.
            "missing": usage.map(|u| u.missing.clone()),
        },
        "disk": {
            // The fork's own layer, the workspace and each writable mount, summed. Null when a walk failed.
            "bytes_before": bytes_before,
            "bytes_after": bytes_after,
            "bytes_written": bytes_before.zip(bytes_after).map(|(b, a)| a.saturating_sub(b)),
            "counted_paths": counted.len(),
        },
    });
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&doc)?)
        .with_context(|| format!("exec: --usage-record: cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, file)
        .with_context(|| format!("exec: --usage-record: cannot write {}", file.display()))?;
    Ok(outcome.exit_code)
}

fn run_spec(merged_path: &Path, command: &[String], opts: &ExecOptions) -> RunSpec {
    let mut binds = Vec::new();
    let mut cwd = PathBuf::from("/");
    if let Some(ws) = &opts.workspace {
        binds.push(Bind {
            source: ws.clone(),
            target: PathBuf::from("/workspace"),
            read_only: false,
        });
        cwd = PathBuf::from("/workspace");
    }
    binds.extend(opts.binds.iter().cloned());
    RunSpec {
        root: merged_path.to_path_buf(),
        overlay: None,
        binds,
        cgroup: None,
        cwd,
        command: command.to_vec(),
        map_user: None,
        barrier: false,
        // Version 0 `exec` grants no relay: a task started through it has
        // loopback and nothing else (`relay.rs`).
        relay: None,
        pinned_root: false,
    }
}

/// A run id safe for a cgroup name: the fork id, the pid, and the time.
fn run_id(fork_id: &str) -> String {
    let clean: String = fork_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{clean}-{}-{nanos}", std::process::id())
}

/// Keep the leases whose expiry is after `now`. Expired or unparseable ones
/// are skipped with a WARN log.
fn active_leases(leases: &[SecretLease], now: chrono::DateTime<Utc>) -> Vec<&SecretLease> {
    leases
        .iter()
        .filter(
            |lease| match chrono::DateTime::parse_from_rfc3339(&lease.expires_at) {
                Ok(expiry) if expiry.with_timezone(&Utc) > now => true,
                Ok(_) => {
                    tracing::warn!(
                        secret_name = %lease.secret_name,
                        expires_at = %lease.expires_at,
                        "exec: SecretLease expired, skipping injection"
                    );
                    false
                }
                Err(e) => {
                    tracing::warn!(
                        secret_name = %lease.secret_name,
                        expires_at = %lease.expires_at,
                        error = %e,
                        "exec: SecretLease has unparseable expiry, skipping injection"
                    );
                    false
                }
            },
        )
        .collect()
}

/// The job's whole environment. Nothing is inherited from fastenv's own. The
/// one addition is `TRACEPARENT`, when the caller passed a trace.
fn job_env(active: &[&SecretLease], trace: Option<&JobTrace>) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "PATH".to_owned(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        ),
        ("HOME".to_owned(), "/tmp".to_owned()),
    ];
    if let Some(t) = trace {
        env.push((TRACEPARENT.to_owned(), t.job_traceparent()));
    }
    for lease in active {
        env.push((lease.secret_name.clone(), lease.secret_value.clone()));
    }
    env
}

/// The limits fastenv watches while a run is alive.
#[derive(Debug, Default)]
struct Watch {
    wall_clock: Option<Duration>,
    cpu_seconds: Option<u64>,
    /// The paths whose bytes are summed, and the budget.
    disk: Option<(Vec<PathBuf>, u64)>,
    /// The memory.max the cgroup holds, to report an OOM kill by name.
    memory: Option<u64>,
    cgroup: Option<PathBuf>,
}

const POLL: Duration = Duration::from_millis(10);
/// Disk and CPU are read every this many polls.
const SLOW_POLL_EVERY: u32 = 10;

impl Watch {
    /// The reason to stop the run now, if a limit is passed.
    fn over(&self, started: Instant, tick: u32) -> Option<StopReason> {
        if let Some(limit) = self.wall_clock {
            if started.elapsed() >= limit {
                return Some(StopReason::WallClock {
                    limit_secs: limit.as_secs(),
                });
            }
        }
        if !tick.is_multiple_of(SLOW_POLL_EVERY) {
            return None;
        }
        if let (Some(limit), Some(cg)) = (self.cpu_seconds, &self.cgroup) {
            if let Some(used_us) = cpu_usage_usec(cg) {
                if used_us > limit * 1_000_000 {
                    return Some(StopReason::CpuTime {
                        limit_secs: limit,
                        used_secs: used_us / 1_000_000,
                    });
                }
            }
        }
        if let Some((paths, limit)) = &self.disk {
            // A walk that fails (a job can `chmod 000` a filled directory) counts as over the limit,
            // never as zero bytes.
            let mut used: u64 = 0;
            for p in paths {
                match walk_bytes(p) {
                    Ok(b) => used = used.saturating_add(b),
                    Err(_) => {
                        return Some(StopReason::DiskUnmeasurable {
                            limit_bytes: *limit,
                        })
                    }
                }
            }
            if used > *limit {
                return Some(StopReason::Disk {
                    limit_bytes: *limit,
                    used_bytes: used,
                });
            }
        }
        None
    }

    /// Whether the kernel OOM-killed a process of the run.
    fn oom_killed(&self) -> Option<StopReason> {
        let limit = self.memory?;
        let events = std::fs::read_to_string(self.cgroup.as_ref()?.join("memory.events")).ok()?;
        let killed = events
            .lines()
            .filter_map(|l| l.strip_prefix("oom_kill "))
            .any(|n| n.trim().parse::<u64>().unwrap_or(0) > 0);
        killed.then_some(StopReason::Memory { limit_bytes: limit })
    }
}

/// The bytes the disk limit counts under one path.
#[cfg(not(test))]
fn walk_bytes(p: &Path) -> Result<u64> {
    crate::du::walk_upper_bytes(p)
}

/// As above. The defeat run of the unreadable-directory test restores the old `unwrap_or(0)`.
#[cfg(test)]
fn walk_bytes(p: &Path) -> Result<u64> {
    if tests::WALK_ERROR_IS_ZERO.with(|d| d.get()) {
        return Ok(crate::du::walk_upper_bytes(p).unwrap_or(0));
    }
    crate::du::walk_upper_bytes(p)
}

/// `usage_usec` from a cgroup's `cpu.stat`.
fn cpu_usage_usec(cgroup: &Path) -> Option<u64> {
    std::fs::read_to_string(cgroup.join("cpu.stat"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

/// The exit code, the setup failure fastenv-ns reported on fd 3, and the limit
/// that stopped the run.
type Launched = (i32, Option<(Step, i32)>, Option<StopReason>);

/// Run `launcher run ...` and wait, enforcing `watch`. Returns the exit code,
/// the setup failure fastenv-ns reported on fd 3 if any, and why fastenv
/// stopped the run if a limit did.
fn launch(
    launcher: &Path,
    spec: &RunSpec,
    env: &[(String, String)],
    watch: &Watch,
) -> Result<Launched> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error()).context("exec: status pipe");
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // SAFETY: read_fd is ours and owned by this File from here on.
    let mut status = unsafe { std::fs::File::from_raw_fd(read_fd) };

    let mut cmd = Command::new(launcher);
    cmd.args(spec.to_args()).env_clear();
    for (k, v) in env {
        cmd.env(k, v);
    }
    // SAFETY: the closure only makes async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            if write_fd == ns::STATUS_FD {
                if libc::fcntl(write_fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(write_fd, ns::STATUS_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    // SAFETY: the parent's copy of the write end is no longer needed.
    unsafe { libc::close(write_fd) };
    let mut child = spawned
        .with_context(|| format!("exec: cannot start fastenv-ns at {}", launcher.display()))?;

    let started = Instant::now();
    let mut stopped = None;
    let mut tick = 0u32;
    let wait = loop {
        if let Some(w) = child.try_wait().context("exec: wait for fastenv-ns")? {
            break w;
        }
        if stopped.is_none() {
            stopped = watch.over(started, tick);
            if stopped.is_some() {
                if let Some(cg) = &watch.cgroup {
                    let _ = std::fs::write(cg.join("cgroup.kill"), b"1");
                }
                let _ = child.kill();
            }
        }
        tick = tick.wrapping_add(1);
        std::thread::sleep(POLL);
    };
    if stopped.is_none() {
        stopped = watch.oom_killed();
    }
    let mut line = String::new();
    let _ = status.read_to_string(&mut line);

    use std::os::unix::process::ExitStatusExt;
    let code = wait
        .code()
        .unwrap_or_else(|| 128 + wait.signal().unwrap_or(1));
    Ok((code, ns::parse_status_line(&line), stopped))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Assert that a `run_exec` result came from the launcher path: either the
/// job ran, or the request was refused by name. Any other error fails.
#[cfg(test)]
pub(crate) fn assert_reaches_launcher(result: &Result<i32>) {
    if let Err(e) = result {
        assert!(
            e.downcast_ref::<Refusal>().is_some(),
            "exec must run the job or refuse by name, got: {e:#}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_lease(name: &str, value: &str, expires_at: &str) -> SecretLease {
        SecretLease {
            secret_name: name.to_owned(),
            scope: "test".to_owned(),
            expires_at: expires_at.to_owned(),
            secret_value: value.to_owned(),
        }
    }

    fn refusal(result: Result<i32>) -> Refusal {
        let err = result.expect_err("expected a refusal");
        err.downcast_ref::<Refusal>()
            .unwrap_or_else(|| panic!("expected a Refusal, got: {err:#}"))
            .clone()
    }

    /// Defeat run 6: a job request with backend docker is refused before any
    /// probe or namespace, with the section 4 text.
    #[test]
    fn a_docker_backend_request_is_refused() {
        let root = TempDir::new().unwrap();
        let opts = ExecOptions {
            backend: "docker".to_owned(),
            ..ExecOptions::default()
        };
        let r = refusal(run_exec("f", &["true".to_owned()], root.path(), &opts));
        assert_eq!(
            r,
            Refusal::WrongBackend {
                backend: "docker".into()
            }
        );
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[test]
    fn every_network_mode_but_none_is_refused_by_name() {
        for mode in [
            GuestNetworkMode::Host,
            GuestNetworkMode::PackageMirrorOnly,
            GuestNetworkMode::Allowlist,
            GuestNetworkMode::AuditedEgress,
        ] {
            let opts = ExecOptions {
                network: mode,
                ..ExecOptions::default()
            };
            let r = validate(&opts).unwrap_err();
            assert!(
                r.to_string()
                    .contains(&format!("network mode '{mode}' is not available")),
                "{r}"
            );
        }
        assert!(validate(&ExecOptions::default()).is_ok());
    }

    #[test]
    fn a_cpuset_is_refused_and_shares_become_a_weight() {
        let opts = ExecOptions {
            cpu: Some(CpuSpec::Cpuset("0-3".into())),
            ..ExecOptions::default()
        };
        assert!(validate(&opts).unwrap_err().to_string().contains("cpuset"));
        let opts = ExecOptions {
            cpu: Some(CpuSpec::Shares(1024)),
            memory: Some(1 << 20),
            ..ExecOptions::default()
        };
        let l = validate(&opts).unwrap();
        assert_eq!(l.cpu_weight, Some(39));
        assert_eq!(l.memory, Some(1 << 20));
    }

    /// Without the grant, exec refuses before it reads or creates anything
    /// under the data root, and never falls back to another runtime.
    #[test]
    fn without_the_grant_exec_refuses_before_creating_anything() {
        if grant::probe().is_ok() {
            return; // a grant host runs the job; tests/grant_host.rs covers it
        }
        let root = TempDir::new().unwrap();
        let r = refusal(run_exec(
            "f",
            &["true".to_owned()],
            root.path(),
            &ExecOptions::default(),
        ));
        assert_eq!(r, grant::probe().unwrap_err());
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[test]
    fn the_run_record_names_the_tier_backend_uid_and_gid() {
        let rec = RunRecord::new("fork-1", 0, 5);
        let json: serde_json::Value = serde_json::to_value(&rec).unwrap();
        assert_eq!(json["tier"], "grant");
        assert_eq!(json["sandbox"]["backend"], "fastenv");
        assert_eq!(json["sandbox"]["uid"], unsafe { libc::getuid() });
        assert_eq!(json["sandbox"]["gid"], unsafe { libc::getgid() });
    }

    #[test]
    fn the_workspace_is_bound_read_write_and_becomes_the_cwd() {
        let opts = ExecOptions {
            workspace: Some("/home/u/ws".into()),
            binds: vec![parse_bind("/home/u/cache:/cache:ro").unwrap()],
            ..ExecOptions::default()
        };
        let spec = run_spec(Path::new("/r"), &["make".to_owned()], &opts);
        assert_eq!(spec.cwd, PathBuf::from("/workspace"));
        assert_eq!(spec.binds[0].target, PathBuf::from("/workspace"));
        assert!(!spec.binds[0].read_only);
        assert!(spec.binds[1].read_only);
    }

    #[test]
    fn bind_values_parse_and_relative_paths_are_refused() {
        let b = parse_bind("/a:/b").unwrap();
        assert!(!b.read_only);
        assert!(parse_bind("/a:/b:ro").unwrap().read_only);
        assert!(parse_bind("a:/b").is_err());
        assert!(parse_bind("/a:/b:rx").is_err());
    }

    #[test]
    fn the_job_env_is_built_exactly_with_active_leases_only() {
        let leases = [
            make_lease("OLD_SECRET", "leaked!", "2000-01-01T00:00:00Z"),
            make_lease("LIVE_SECRET", "safe!", "2099-01-01T00:00:00Z"),
            make_lease("BAD", "x", "not a date"),
        ];
        let env = job_env(&active_leases(&leases, Utc::now()), None);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["PATH", "HOME", "LIVE_SECRET"]);
        assert!(!env.iter().any(|(_, v)| v.contains("leaked!")));
    }

    #[test]
    fn run_ids_are_safe_cgroup_names() {
        let id = run_id("a/b c");
        assert!(id.starts_with("a_b_c-"));
        assert!(id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    /// A launcher that fails setup reports its step on fd 3, and exec reads
    /// it. The stand-in launcher is a shell script, so this tests the status
    /// pipe, not isolation.
    #[test]
    fn a_setup_failure_on_the_status_fd_is_read_back() {
        let dir = TempDir::new().unwrap();
        let script = stand_in(
            &dir,
            &format!("echo '{} 1' >&3\nexit 125", Step::UidMapWrite as u8),
        );
        let spec = run_spec(
            Path::new("/r"),
            &["true".to_owned()],
            &ExecOptions::default(),
        );
        let (code, failure, stopped) =
            launch(&script, &spec, &job_env(&[], None), &Watch::default()).unwrap();
        assert_eq!(stopped, None);
        assert_eq!(code, 125);
        assert_eq!(failure, Some((Step::UidMapWrite, libc::EPERM)));
    }

    /// The launcher gets exactly the job env and no inherited variable.
    #[test]
    fn the_launcher_inherits_no_environment() {
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("env.txt");
        let script = stand_in(&dir, &format!("/usr/bin/env > {}", out.display()));
        let spec = run_spec(
            Path::new("/r"),
            &["true".to_owned()],
            &ExecOptions::default(),
        );
        launch(&script, &spec, &job_env(&[], None), &Watch::default()).unwrap();
        let got = std::fs::read_to_string(&out).unwrap();
        let mut names: Vec<&str> = got
            .lines()
            .filter_map(|l| l.split('=').next())
            .filter(|n| !matches!(*n, "PWD" | "SHLVL" | "_"))
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["HOME", "PATH"], "{got}");
    }

    /// The job sees TRACEPARENT with the exec span as parent, plus its own
    /// PATH and HOME, and no other inherited variable.
    #[test]
    fn the_job_sees_traceparent_and_nothing_else_inherited() {
        let trace = JobTrace::new(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "run-1",
            "acme",
            "widgets",
        )
        .unwrap();
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("env.txt");
        let script = stand_in(&dir, &format!("/usr/bin/env > {}", out.display()));
        let spec = run_spec(
            Path::new("/r"),
            &["true".to_owned()],
            &ExecOptions::default(),
        );
        launch(
            &script,
            &spec,
            &job_env(&[], Some(&trace)),
            &Watch::default(),
        )
        .unwrap();
        let got = std::fs::read_to_string(&out).unwrap();
        let mut names: Vec<&str> = got
            .lines()
            .filter_map(|l| l.split('=').next())
            .filter(|n| !matches!(*n, "PWD" | "SHLVL" | "_"))
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["HOME", "PATH", "TRACEPARENT"], "{got}");
        let line = got.lines().find(|l| l.starts_with("TRACEPARENT=")).unwrap();
        assert_eq!(
            line,
            format!("TRACEPARENT={}", trace.job_traceparent()),
            "{got}"
        );
        assert!(line.contains(trace.exec_span_id()));
    }

    /// A stand-in launcher: a shell script run in place of fastenv-ns. It
    /// tests the watchdog and the status pipe, not isolation.
    ///
    /// The script that is executed is never open for writing in this
    /// process. Tests run on parallel threads, and a fork on any of them
    /// copies every descriptor this process holds at that instant. If the
    /// script's write descriptor were among them, the child would hold it
    /// until its own exec or exit, and an exec of the script in that window
    /// fails with ETXTBSY. O_CLOEXEC does not help, because the child holds
    /// the copy until it execs, and a rename does not help, because the
    /// kernel counts writers on the inode, not the name. So this process
    /// writes only a source file, which nothing executes, and a `cp` child
    /// writes the script. The only writer of the script is that `cp`, a
    /// single-threaded process that forks nothing, and it has exited before
    /// this returns.
    fn stand_in(dir: &TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let source = dir.path().join("ns.sh.source");
        let script = dir.path().join("ns.sh");
        std::fs::write(&source, format!("#!/bin/sh\n{body}\n")).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(&script)
            .status()
            .unwrap();
        assert!(copied.success(), "cp of the stand-in script: {copied}");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn stand_in_run(script: &Path, watch: &Watch) -> (i32, Option<StopReason>, Duration) {
        let spec = run_spec(Path::new("/r"), &["x".to_owned()], &ExecOptions::default());
        let t = Instant::now();
        let (code, _, stopped) = launch(script, &spec, &job_env(&[], None), watch).unwrap();
        (code, stopped, t.elapsed())
    }

    /// A stand-in runs at once while other threads fork, every time. Each
    /// fork copies the descriptors this process holds at that instant, so a
    /// script written here would be busy (ETXTBSY) whenever a fork landed in
    /// its write window and the child had not yet exec'd.
    #[test]
    fn a_stand_in_runs_at_once_while_other_threads_fork() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let stop = Arc::new(AtomicBool::new(false));
        let forkers: Vec<_> = (0..4)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = std::process::Command::new("true").status();
                    }
                })
            })
            .collect();
        let mut busy = 0;
        for _ in 0..200 {
            let dir = TempDir::new().unwrap();
            let script = stand_in(&dir, "exit 0");
            match std::process::Command::new(&script).status() {
                Ok(s) => assert!(s.success(), "{s}"),
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => busy += 1,
                Err(e) => panic!("the stand-in did not start: {e}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        for f in forkers {
            f.join().unwrap();
        }
        assert_eq!(busy, 0, "{busy} of 200 stand-ins were busy at exec");
    }

    #[test]
    fn a_run_over_its_wall_clock_is_killed_and_says_why() {
        let dir = TempDir::new().unwrap();
        let script = stand_in(&dir, "exec sleep 30");
        let watch = Watch {
            wall_clock: Some(Duration::from_millis(300)),
            ..Watch::default()
        };
        let (code, stopped, took) = stand_in_run(&script, &watch);
        assert_eq!(stopped, Some(StopReason::WallClock { limit_secs: 0 }));
        assert_eq!(code, 137);
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    thread_local! {
        /// Defeat switch for `walk_bytes`: a failed walk reads as zero bytes again. Per thread, so no other
        /// test sees it.
        pub(super) static WALK_ERROR_IS_ZERO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Run a stand-in that sleeps over an upper layer holding a filled directory with mode 000.
    fn run_over_an_unreadable_directory() -> (i32, Option<StopReason>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let upper = dir.path().join("upper");
        let d = upper.join("d");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("big"), vec![0u8; 65_536]).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o000)).unwrap();
        let script = stand_in(&dir, "exec sleep 2");
        let watch = Watch {
            disk: Some((vec![upper], 10_000)),
            ..Watch::default()
        };
        let (code, stopped, _) = stand_in_run(&script, &watch);
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        (code, stopped)
    }

    /// A job that fills a directory and then makes it unreadable does not escape the disk limit: the
    /// failed walk counts as over the limit, never as zero bytes.
    #[test]
    fn a_filled_directory_with_mode_000_trips_the_disk_limit() {
        let (code, stopped) = run_over_an_unreadable_directory();
        assert_eq!(
            stopped,
            Some(StopReason::DiskUnmeasurable {
                limit_bytes: 10_000
            })
        );
        assert_eq!(code, 137);
        let wire = serde_json::to_value(stopped.unwrap()).unwrap();
        assert_eq!(wire["limit"], "disk", "the wire names the disk limit");
    }

    /// Defeat run: with a failed walk read as zero the same job runs to its end unstopped.
    #[test]
    fn defeat_run_a_failed_walk_read_as_zero_lets_the_job_pass_its_disk_limit() {
        WALK_ERROR_IS_ZERO.with(|d| d.set(true));
        let (code, stopped) = run_over_an_unreadable_directory();
        WALK_ERROR_IS_ZERO.with(|d| d.set(false));
        assert_eq!(stopped, None, "the defeat must let the job pass its limit");
        assert_eq!(code, 0);
    }

    #[test]
    fn a_run_over_its_disk_limit_is_killed_and_says_why() {
        let dir = TempDir::new().unwrap();
        let upper = dir.path().join("upper");
        std::fs::create_dir(&upper).unwrap();
        let script = stand_in(
            &dir,
            &format!(
                "dd if=/dev/zero of={}/big bs=1024 count=64 2>/dev/null\nexec sleep 30",
                upper.display()
            ),
        );
        let watch = Watch {
            disk: Some((vec![upper], 10_000)),
            ..Watch::default()
        };
        let (code, stopped, took) = stand_in_run(&script, &watch);
        assert_eq!(
            stopped,
            Some(StopReason::Disk {
                limit_bytes: 10_000,
                used_bytes: 65_536
            })
        );
        assert_eq!(code, 137);
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn a_run_over_its_cpu_budget_is_killed_and_says_why() {
        let dir = TempDir::new().unwrap();
        let cg = dir.path().join("cg");
        std::fs::create_dir(&cg).unwrap();
        std::fs::write(
            cg.join("cpu.stat"),
            "usage_usec 5000000\nuser_usec 5000000\n",
        )
        .unwrap();
        let script = stand_in(&dir, "exec sleep 30");
        let watch = Watch {
            cpu_seconds: Some(2),
            cgroup: Some(cg),
            ..Watch::default()
        };
        let (code, stopped, took) = stand_in_run(&script, &watch);
        assert_eq!(
            stopped,
            Some(StopReason::CpuTime {
                limit_secs: 2,
                used_secs: 5
            })
        );
        assert_eq!(code, 137);
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn an_oom_kill_in_the_run_cgroup_is_reported_as_the_memory_limit() {
        let dir = TempDir::new().unwrap();
        let cg = dir.path().join("cg");
        std::fs::create_dir(&cg).unwrap();
        std::fs::write(
            cg.join("memory.events"),
            "low 0\nmax 3\noom 1\noom_kill 1\n",
        )
        .unwrap();
        let script = stand_in(&dir, "exit 137");
        let watch = Watch {
            memory: Some(1 << 20),
            cgroup: Some(cg),
            ..Watch::default()
        };
        let (code, stopped, _) = stand_in_run(&script, &watch);
        assert_eq!(
            stopped,
            Some(StopReason::Memory {
                limit_bytes: 1 << 20
            })
        );
        assert_eq!(code, 137);
    }

    #[test]
    fn a_run_inside_every_limit_is_not_stopped() {
        let dir = TempDir::new().unwrap();
        let cg = dir.path().join("cg");
        std::fs::create_dir(&cg).unwrap();
        std::fs::write(cg.join("cpu.stat"), "usage_usec 1000\n").unwrap();
        std::fs::write(cg.join("memory.events"), "oom_kill 0\n").unwrap();
        let script = stand_in(&dir, "exit 0");
        let watch = Watch {
            wall_clock: Some(Duration::from_secs(60)),
            cpu_seconds: Some(60),
            disk: Some((vec![dir.path().join("none")], 1 << 20)),
            memory: Some(1 << 20),
            cgroup: Some(cg),
        };
        assert_eq!(stand_in_run(&script, &watch).0, 0);
        assert_eq!(stand_in_run(&script, &watch).1, None);
    }

    #[test]
    fn parse_cpu_spec_shares_and_cpusets() {
        assert!(matches!(
            parse_cpu_spec("1024").unwrap(),
            CpuSpec::Shares(1024)
        ));
        assert!(matches!(parse_cpu_spec("0-3").unwrap(), CpuSpec::Cpuset(_)));
        assert!(matches!(parse_cpu_spec("0,2").unwrap(), CpuSpec::Cpuset(_)));
        assert!(parse_cpu_spec("lots").is_err());
    }
}
