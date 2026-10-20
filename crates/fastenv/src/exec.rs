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
use std::time::Instant;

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
    let env = job_env(&active_leases(&opts.secret_leases, Utc::now()));

    // ── 4. Run cgroup, only when a limit is asked for ────────────────────────
    let cgroup = if limits.is_empty() {
        None
    } else {
        Some(RunCgroup::create(&run_id(fork_id), &limits)?)
    };
    let spec = RunSpec {
        cgroup: cgroup.as_ref().map(|c| c.path.clone()),
        ..spec
    };

    // ── 5. Run through fastenv-ns ────────────────────────────────────────────
    let (exit_code, failure) = launch(Path::new(grant::GRANT_PATH), &spec, &env)?;

    // ── 6. No process of the run survives ────────────────────────────────────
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
    let record = RunRecord::new(fork_id, exit_code, started_at.elapsed().as_millis());
    tracing::info!(
        command = "exec",
        fork_id = fork_id,
        exec_command = ?command,
        exit_code = exit_code,
        tier = record.tier,
        run_record = %serde_json::to_string(&record).unwrap_or_default(),
        "exec complete"
    );
    Ok(exit_code)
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

/// The job's whole environment. Nothing is inherited from fastenv's own.
fn job_env(active: &[&SecretLease]) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "PATH".to_owned(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        ),
        ("HOME".to_owned(), "/tmp".to_owned()),
    ];
    for lease in active {
        env.push((lease.secret_name.clone(), lease.secret_value.clone()));
    }
    env
}

/// Run `launcher run ...` and wait. Returns the exit code and the setup
/// failure fastenv-ns reported on fd 3, if any.
fn launch(
    launcher: &Path,
    spec: &RunSpec,
    env: &[(String, String)],
) -> Result<(i32, Option<(Step, i32)>)> {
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
    let wait = child.wait().context("exec: wait for fastenv-ns")?;
    let mut line = String::new();
    let _ = status.read_to_string(&mut line);

    use std::os::unix::process::ExitStatusExt;
    let code = wait
        .code()
        .unwrap_or_else(|| 128 + wait.signal().unwrap_or(1));
    Ok((code, ns::parse_status_line(&line)))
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
        let env = job_env(&active_leases(&leases, Utc::now()));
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
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("ns.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho '{} 1' >&3\nexit 125\n",
                Step::UidMapWrite as u8
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = run_spec(
            Path::new("/r"),
            &["true".to_owned()],
            &ExecOptions::default(),
        );
        let (code, failure) = launch(&script, &spec, &job_env(&[])).unwrap();
        assert_eq!(code, 125);
        assert_eq!(failure, Some((Step::UidMapWrite, libc::EPERM)));
    }

    /// The launcher gets exactly the job env and no inherited variable.
    #[test]
    fn the_launcher_inherits_no_environment() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("env.txt");
        let script = dir.path().join("ns.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n/usr/bin/env > {}\n", out.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = run_spec(
            Path::new("/r"),
            &["true".to_owned()],
            &ExecOptions::default(),
        );
        launch(&script, &spec, &job_env(&[])).unwrap();
        let got = std::fs::read_to_string(&out).unwrap();
        let mut names: Vec<&str> = got
            .lines()
            .filter_map(|l| l.split('=').next())
            .filter(|n| !matches!(*n, "PWD" | "SHLVL" | "_"))
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["HOME", "PATH"], "{got}");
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
