//! Actually running a run step's commands inside a container — the half of
//! `docs/technical/daemon.md` §6 (steps 4-9) that `flowd-bound-scaffold`
//! deliberately left undone: "no container is spawned by flowd yet."
//! `flowd-switch-run-executor` is what makes this file's functions get
//! called at all.
//!
//! Every command in a step's (already-rendered) `run:` list gets its own
//! `docker run`, labeled `flowd.run=<run-id>` and *not* `--rm`'d — the same
//! shape `crates/ci/src/exec.rs::run_confined` used before this feature, and
//! for the same two reasons: `docker inspect --size` needs the container to
//! still exist after it exits, and a label that outlives an unclean flowd
//! exit is exactly what `crate::reconcile` looks for at the next startup
//! (§8). Sequential and fail-fast: the first non-zero exit stops the loop,
//! matching `run_commands_env`'s existing contract, which every caller on
//! the other side of the socket was already relying on.
//!
//! ## What this deliberately does not port from `run_confined`
//!
//! `crates/ci/src/exec.rs::run_confined` also measured CPU-usec and
//! peak-memory via a cgroup-reading wrapper script spliced around every
//! command, for `RunCost`'s cost-estimation fields. That mechanism does not
//! move here: `docs/technical/daemon.md`'s run ledger (§7.3) has no cost
//! fields, and `RanStep` (`crates/core/src/bound.rs`) carries only
//! `duration_ms` and `container_bytes` (`docker inspect --size`, which this
//! module does still measure). A run step executed through flowd therefore
//! reports `RunCost::cpu_time_usec`/`peak_memory_bytes` as `None` — see this
//! feature's final report for why that scope cut was made under this
//! feature's time budget rather than silently dropped.

use forge_core::bound::wire::RunStepRequest;
use std::path::Path;
use std::process::Command;

/// What running one step's commands to completion (or first failure)
/// produced.
pub struct SpawnResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub container_bytes: Option<u64>,
    pub failed_command: Option<String>,
}

/// Run `request.commands` in order inside a container built from `sandbox`,
/// stopping at the first non-zero exit. `label` is this run's
/// `flowd.run=<run-id>` value, applied to every container this spawns.
pub fn run_step_commands(
    request: &RunStepRequest,
    sandbox: &forge_core::SandboxConfig,
    workdir: &Path,
    label: &str,
) -> Result<SpawnResult, String> {
    let started = std::time::Instant::now();
    let volumes = vec![format!("{}:{}", workdir.display(), workdir.display())];
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut container_bytes: Option<u64> = None;

    if request.commands.is_empty() {
        return Ok(SpawnResult {
            exit_code: None,
            stdout,
            stderr: "run step has no commands".to_string(),
            duration_ms: 0,
            container_bytes: None,
            failed_command: None,
        });
    }

    for command in &request.commands {
        let sandbox_with_env = with_extra_env(sandbox, &request.env);
        let (program, argv) = forge_sandbox::confine_retained(
            &sandbox_with_env,
            workdir,
            &volumes,
            label,
            "sh",
            &["-c".to_string(), command.clone()],
        )?;
        let output = Command::new(&program)
            .args(&argv)
            .output()
            .map_err(|e| format!("cannot spawn {}: {}", program, e))?;
        stdout.push_str(&String::from_utf8_lossy(&output.stdout));
        stderr.push_str(&String::from_utf8_lossy(&output.stderr));

        // The container this command just ran in — found by its label,
        // exactly one match because the previous iteration's container (if
        // any) was already removed below before this one started.
        let container_id = containers_with_label(label)
            .ok()
            .and_then(|ids| ids.into_iter().next());
        if let Some(id) = &container_id {
            if let Ok(size) = inspect_size_rw(id) {
                container_bytes = add_known(container_bytes, Some(size));
            }
            let _ = remove_container(id);
        }

        if !output.status.success() {
            return Ok(SpawnResult {
                exit_code: output.status.code(),
                stdout,
                stderr,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                container_bytes,
                failed_command: Some(command.clone()),
            });
        }
    }

    Ok(SpawnResult {
        exit_code: Some(0),
        stdout,
        stderr,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        container_bytes,
        failed_command: None,
    })
}

fn add_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    Some(total.unwrap_or(0).saturating_add(value?))
}

/// `sandbox.env` forwards the *host's* (flowd's own) value for a name at
/// `docker run` time — the same mechanism `docker_argv` already documents.
/// `request.env` are literal values the caller already resolved (`step.env`
/// plus its `extra_env`), so they are appended as `-e NAME=value` docker
/// arguments instead, mirroring `crates/ci/src/exec.rs::run_confined`'s
/// identical `extra_env` handling.
fn with_extra_env(
    sandbox: &forge_core::SandboxConfig,
    env: &[(String, String)],
) -> forge_core::SandboxConfig {
    if env.is_empty() {
        return sandbox.clone();
    }
    let mut with_env = sandbox.clone();
    for (key, value) in env {
        with_env.docker_args.push("-e".to_string());
        with_env.docker_args.push(format!("{}={}", key, value));
    }
    with_env
}

/// Container ids currently matching `label` (bare `key=value`, or a bare
/// key to match any value — `docker ps --filter label=<key>`).
pub fn containers_with_label(label: &str) -> Result<Vec<String>, String> {
    let output = Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("label={}", label)])
        .output()
        .map_err(|e| format!("cannot run docker ps: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "docker ps failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect())
}

fn inspect_size_rw(container_id: &str) -> Result<u64, String> {
    let output = Command::new("docker")
        .args(["inspect", "--size", "--format", "{{.SizeRw}}", container_id])
        .output()
        .map_err(|e| format!("cannot run docker inspect: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "docker inspect failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .map_err(|e| e.to_string())
}

/// Whether a docker network named `name` exists on this host — backs
/// `crate::selfcheck::check_egress_network` (`flowd-network-egress`,
/// `docs/technical/daemon.md` §3: "the egress network named in config
/// exists if any `network_grants` entry exists"). `docker network inspect`
/// exits non-zero for a name docker does not know; only the exit status is
/// read, not its output.
pub fn network_exists(name: &str) -> bool {
    Command::new("docker")
        .args(["network", "inspect", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn remove_container(container_id: &str) -> Result<(), String> {
    let output = Command::new("docker")
        .args(["rm", "-f", container_id])
        .output()
        .map_err(|e| format!("cannot run docker rm: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "could not remove container {}: {}",
            container_id,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docker_available() -> bool {
        Command::new("docker")
            .arg("version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn scratch_network_name(name: &str) -> String {
        format!(
            "flowd-network-exists-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    /// A definitely-nonexistent network name is `false` — no docker needed,
    /// since `docker network inspect` on a name docker has never heard of
    /// fails the same way whether or not the daemon is even reachable in a
    /// way that matters here (the `Result::unwrap_or(false)` fallback covers
    /// "docker isn't installed at all" too, which self-check's own
    /// `docker_available()` gate already refuses before this is ever
    /// called).
    #[test]
    fn a_name_docker_does_not_know_is_reported_absent() {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        assert!(!network_exists(&scratch_network_name("absent")));
    }

    /// A real (scratch, created and torn down within this test) docker
    /// network is reported present — proving this actually asks docker,
    /// not merely returning a fixed answer.
    #[test]
    fn a_real_scratch_network_is_reported_present() {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let name = scratch_network_name("present");
        let create = Command::new("docker")
            .args(["network", "create", &name])
            .output()
            .expect("docker network create");
        assert!(create.status.success(), "{:?}", create);

        assert!(network_exists(&name));

        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
    }
}
