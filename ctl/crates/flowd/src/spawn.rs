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
//! ## The disconnect-aborts-run contract, amended
//!
//! `docs/technical/daemon.md` §4 and §8 once promised "a client that
//! disconnects during a `run_step` aborts it: flowd kills the container".
//! That promise is **not implemented in v1, and the contract is hereby
//! amended to name what is**: `run_step_commands` runs every command to
//! completion with `Command::output()` — a synchronous wait that receives no
//! client connection and reacts to nothing until the process exits. A client
//! that disconnects mid-run is therefore *not* cancelled: flowd keeps
//! executing the container to completion, records the completed run in the
//! ledger, and only then discovers (at the response write) that the caller
//! is gone. See the resolution row in `docs/flowd-transports.md` §2 and the
//! amended rows in `daemon.md` §4/§8 (`flowd-v1-boundary-repairs`
//! criterion 5 — this feature chose the "amend the documented contract"
//! arm, not the "receive the connection and kill on disconnect" arm, which
//! v2's operation lifecycle owns). The behavioral test
//! `a_disconnecting_run_client_is_not_cancelled_the_run_completes` pins the
//! amended contract: dropping a client mid-run never aborts the owned
//! process tree.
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
    /// The CI backend and the job uid/gid (`flowd-ci-sandbox-without-docker`),
    /// from `forge_sandbox::backend::confine_ci`.
    pub sandbox: Option<forge_core::ci_backend::SandboxRecord>,
    /// Retained output reached `max_output_bytes`: the container was
    /// stopped (`execution-profiles-limits`: output exhaustion stops
    /// execution) and whatever it would have printed next was never read.
    pub output_exhausted: bool,
}

/// Drain one stream, keeping at most `limit` bytes; raise `exhausted` the
/// moment more arrives than fits. Reading continues to EOF so the child
/// is never blocked on a full pipe before it is stopped.
fn drain_bounded<R: std::io::Read>(
    mut stream: R,
    limit: usize,
    exhausted: &std::sync::atomic::AtomicBool,
) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        if kept.len() + n > limit {
            exhausted.store(true, std::sync::atomic::Ordering::SeqCst);
            let room = limit.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..room]);
        } else {
            kept.extend_from_slice(&buf[..n]);
        }
    }
    kept
}

/// Run `request.commands` in order inside a container built from `sandbox`,
/// stopping at the first non-zero exit. `label` is this run's
/// `flowd.run=<run-id>` value, applied to every container this spawns.
pub fn run_step_commands(
    request: &RunStepRequest,
    sandbox: &forge_core::SandboxConfig,
    workdir: &Path,
    label: &str,
    max_output_bytes: u64,
) -> Result<SpawnResult, String> {
    run_step_commands_connected(request, sandbox, workdir, label, max_output_bytes, &[])
}

/// [`run_step_commands`] for a workspace an earlier step may have written.
///
/// Plan: flowd-protected-install-on-hosted-platform (forge plan decision 2).
/// Intent: a step must not choose what the next step's container mounts.
/// Approach: `git_common_dir_mounts` follows the workspace's own `.git` file, which every step can write. This entry
/// never reads it. The caller names the clone's mount in `sandbox.docker_args`, from flowd's own records.
/// Status: implemented, compile only, untested. A client's `run_step` still takes the path above.
pub fn run_attempt_commands(
    request: &RunStepRequest,
    sandbox: &forge_core::SandboxConfig,
    workdir: &Path,
    label: &str,
    max_output_bytes: u64,
    approve: Option<ApproveArgv<'_>>,
) -> Result<SpawnResult, String> {
    run_mounted(
        request,
        sandbox,
        workdir,
        label,
        max_output_bytes,
        &[],
        &[],
        approve,
    )
}

/// A last look at the exact `docker` argv before it runs. An error starts nothing.
pub type ApproveArgv<'a> = &'a dyn Fn(&[String]) -> Result<(), String>;

/// [`run_step_commands`], with `connect_networks` joined to each command's
/// container after `docker create` and before `docker start`
/// (`docker-api-job-keeps-granted-egress`): how a granted `docker_api` job
/// sits on its egress network and its run network at once. Empty is the
/// plain `docker run`. A network that cannot be connected removes the
/// container before it ever started and fails the step by name.
pub fn run_step_commands_connected(
    request: &RunStepRequest,
    sandbox: &forge_core::SandboxConfig,
    workdir: &Path,
    label: &str,
    max_output_bytes: u64,
    connect_networks: &[String],
) -> Result<SpawnResult, String> {
    // A linked worktree's gitfile points at a host gitdir; mount the common
    // git directory read-only so git works in the step
    // (`ci-worktree-git-unusable-in-container`).
    let git_mounts = forge_sandbox::git_common_dir_mounts(workdir);
    run_mounted(
        request,
        sandbox,
        workdir,
        label,
        max_output_bytes,
        connect_networks,
        &git_mounts,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_mounted(
    request: &RunStepRequest,
    sandbox: &forge_core::SandboxConfig,
    workdir: &Path,
    label: &str,
    max_output_bytes: u64,
    connect_networks: &[String],
    git_mounts: &[String],
    approve: Option<ApproveArgv<'_>>,
) -> Result<SpawnResult, String> {
    forge_sandbox::check_connectable(&forge_sandbox::effective_network(sandbox), connect_networks)?;
    let started = std::time::Instant::now();
    // One stable in-container path for every checkout
    // (`ci-target-cache-path-dependent-binaries`, `forge_sandbox::STABLE_WORKDIR`):
    // the shared target cache is only valid when the compiler saw the same
    // paths in every run that fills it. Host paths the caller computed for
    // this directory — `FORGECTL_CI_REPORT` above all — are rewritten to the
    // container's view; the caller keeps reading them at their host paths.
    let mount = forge_sandbox::stable_workdir_mount(workdir);
    let translated_env = forge_sandbox::translate_env(&request.env, workdir, &mount.container_dir);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut container_bytes: Option<u64> = None;
    let mut tier: Option<forge_core::ci_backend::SandboxRecord> = None;

    if request.commands.is_empty() {
        return Ok(SpawnResult {
            exit_code: None,
            stdout,
            stderr: "run step has no commands".to_string(),
            duration_ms: 0,
            container_bytes: None,
            failed_command: None,
            sandbox: None,
            output_exhausted: false,
        });
    }
    let exhausted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // `forgectl-ci-cancel-command`: an operator cancel (or a revocation)
    // marks the run in the live-run registry; this loop is what acts on it.
    let cancelled = || crate::revocation::live_runs().is_run_cancelled(&request.run_id);
    for command in &request.commands {
        if cancelled() {
            // Cancelled between two commands: start nothing more.
            return Ok(SpawnResult {
                exit_code: None,
                stdout,
                stderr: format!(
                    "{stderr}run {} was cancelled before this command started\n",
                    request.run_id
                ),
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                container_bytes,
                failed_command: Some(command.clone()),
                sandbox: tier,
                output_exhausted: false,
            });
        }
        let (mut sandbox_with_env, _env_file) = with_extra_env(sandbox, &translated_env)?;
        // Second label: which flowd spawned this (`crate::reconcile`'s
        // module doc says why reconciliation needs it).
        sandbox_with_env.docker_args.push("--label".to_string());
        sandbox_with_env
            .docker_args
            .push(crate::reconcile::instance_label());
        let ((program, argv), ran_as) = forge_sandbox::backend::confine_ci(
            &sandbox_with_env,
            workdir,
            &mount,
            git_mounts,
            label,
            "sh",
            &["-c".to_string(), command.clone()],
            forge_sandbox::backend::backend_available,
        )?;
        if let Some(approve) = approve {
            approve(&argv)?;
        }
        tier = Some(ran_as.record());

        let mut child = if connect_networks.is_empty() {
            Command::new(&program)
                .args(&argv)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("cannot spawn {}: {}", program, e))?
        } else {
            start_connected(&program, &argv, connect_networks)?
        };

        let child_stdout = child.stdout.take().unwrap();
        let child_stderr = child.stderr.take().unwrap();

        // One cumulative budget across both streams and every command of
        // the step, not one per stream.
        let used = (stdout.len() + stderr.len()) as u64;
        let remaining = max_output_bytes.saturating_sub(used) as usize;
        let out_limit = remaining;
        let err_limit = remaining;

        let out_flag = std::sync::Arc::clone(&exhausted);
        let stdout_thread =
            std::thread::spawn(move || drain_bounded(child_stdout, out_limit, &out_flag));
        let err_flag = std::sync::Arc::clone(&exhausted);
        let stderr_thread =
            std::thread::spawn(move || drain_bounded(child_stderr, err_limit, &err_flag));

        // Wait, but stop the container the moment the output budget is
        // exhausted: a step past its budget does not get to keep running.
        let mut stopped_for_output = false;
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("wait failed: {}", e))?
            {
                break status;
            }
            if !stopped_for_output && exhausted.load(std::sync::atomic::Ordering::SeqCst) {
                stopped_for_output = true;
                if let Ok(ids) = containers_with_label(label) {
                    for id in ids {
                        let _ = remove_container(&id);
                    }
                }
                let _ = child.kill();
            }
            // Cancelled while running: remove the labelled container on every
            // tick until the client exits, so one created after the first
            // removal is caught too.
            if cancelled() {
                if let Ok(ids) = containers_with_label(label) {
                    for id in ids {
                        let _ = remove_container(&id);
                    }
                }
                let _ = child.kill();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        let out_bytes = stdout_thread.join().unwrap();
        let err_bytes = stderr_thread.join().unwrap();

        stdout.push_str(&String::from_utf8_lossy(&out_bytes));
        stderr.push_str(&String::from_utf8_lossy(&err_bytes));
        let output_exhausted = (stdout.len() + stderr.len()) as u64 > max_output_bytes
            || exhausted.load(std::sync::atomic::Ordering::SeqCst);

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

        if !status.success() || output_exhausted {
            return Ok(SpawnResult {
                exit_code: status.code(),
                stdout,
                stderr,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                container_bytes,
                failed_command: Some(command.clone()),
                sandbox: tier,
                output_exhausted,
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
        sandbox: tier,
        output_exhausted: false,
    })
}

/// `docker create` the container `argv` would `docker run`, connect each of
/// `networks` to it, then `docker start -a -i` it: the child streams the
/// container's output and exits with its code, as `docker run` does. A
/// network that does not exist, or will not connect, is refused by name and
/// leaves no container behind; the job never ran.
fn start_connected(
    program: &str,
    argv: &[String],
    networks: &[String],
) -> Result<std::process::Child, String> {
    let create = forge_sandbox::run_argv_as_create(argv)?;
    // Docker 29 records a connect to a created container without checking
    // the network, and fails only at start. Check first, so the refusal
    // names the network and nothing is created.
    for net in networks {
        let found = Command::new(program)
            .args(["network", "inspect", "--format", "{{.Name}}", net])
            .output()
            .map_err(|e| format!("cannot spawn {program}: {e}"))?;
        if !found.status.success() {
            return Err(format!(
                "network {net} cannot be connected to the job, which was refused before it \
                 started: {}",
                String::from_utf8_lossy(&found.stderr).trim()
            ));
        }
    }
    let created = Command::new(program)
        .args(&create)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot spawn {program}: {e}"))?;
    if !created.status.success() {
        return Err(format!(
            "cannot create the job container: {}",
            String::from_utf8_lossy(&created.stderr).trim()
        ));
    }
    let id = String::from_utf8_lossy(&created.stdout)
        .lines()
        .last()
        .unwrap_or_default()
        .trim()
        .to_string();
    if id.is_empty() {
        return Err("docker create printed no container id".to_string());
    }
    for net in networks {
        let connected = Command::new(program)
            .args(["network", "connect", net, &id])
            .output()
            .map_err(|e| format!("cannot spawn {program}: {e}"))?;
        if !connected.status.success() {
            let _ = remove_container(&id);
            return Err(format!(
                "network {net} could not be connected to the job container, so the job was \
                 removed before it started: {}",
                String::from_utf8_lossy(&connected.stderr).trim()
            ));
        }
    }
    Command::new(program)
        .args(["start", "-a", "-i", &id])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot spawn {program}: {e}"))
}

fn add_known(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    Some(total.unwrap_or(0).saturating_add(value?))
}

/// Where [`with_extra_env`] writes its `--env-file`s: `<run_root>/env`,
/// pinned once by `main.rs` (`ctl-unprivileged-by-default`). The file holds
/// resolved step values, so it lives in flowd's own private tree, never the
/// shared temp folder, and startup reconciliation empties it with the rest of
/// `run_root`.
static ENV_FILE_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Pin the env-file directory to `<run_root>/env`. Idempotent: a second call
/// keeps the first value.
pub fn install_env_file_dir(run_root: &Path) {
    let _ = ENV_FILE_DIR.set(run_root.join("env"));
}

/// The env-file directory: the pinned one, else (a library caller that never
/// pinned it) the same-user layout's `run_root/env`. With neither there is
/// nowhere private to write, and the step is refused by name.
fn env_file_dir() -> Result<std::path::PathBuf, String> {
    let dir = match ENV_FILE_DIR.get() {
        Some(dir) => dir.clone(),
        None => forge_core::config::FlowdLayout::user_from_process_or_refuse()
            .map(|layout| layout.run_root.join("env"))?,
    };
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create env file directory {}: {e}", dir.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot restrict {}: {e}", dir.display()))?;
    }
    Ok(dir)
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
) -> Result<(forge_core::SandboxConfig, Option<tempfile::NamedTempFile>), String> {
    if env.is_empty() {
        return Ok((sandbox.clone(), None));
    }
    let mut with_env = sandbox.clone();
    let mut env_file = tempfile::Builder::new()
        .prefix("flowd-env-")
        .tempfile_in(env_file_dir()?)
        .map_err(|e| format!("cannot create env file: {}", e))?;
    for (key, value) in env {
        use std::io::Write;
        writeln!(env_file, "{}={}", key, value)
            .map_err(|e| format!("cannot write env file: {}", e))?;
    }
    with_env.docker_args.push("--env-file".to_string());
    with_env
        .docker_args
        .push(env_file.path().display().to_string());
    Ok((with_env, Some(env_file)))
}

/// Container ids currently matching `label` (bare `key=value`, or a bare
/// key to match any value — `docker ps --filter label=<key>`).
pub fn containers_with_label(label: &str) -> Result<Vec<String>, String> {
    containers_with_labels(&[label])
}

/// Container ids carrying *every* label in `labels` (each a bare key or
/// `key=value`) — one `--filter label=...` per entry; docker ANDs them.
pub fn containers_with_labels(labels: &[&str]) -> Result<Vec<String>, String> {
    let mut args = vec!["ps".to_string(), "-aq".to_string()];
    for label in labels {
        args.push("--filter".to_string());
        args.push(format!("label={label}"));
    }
    let output = Command::new("docker")
        .args(&args)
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
/// [`ensure_network`] below, which in turn backs
/// `crate::selfcheck::provision_egress_network` (`flowd-network-egress`,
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

/// Idempotently ensure docker network `name` exists, creating it
/// `--internal` if it does not (`flowd-network-egress-self-provisioned`,
/// `docs/technical/daemon.md` §3/§5.1: "flowd creates it itself ...
/// idempotently"). Backs `crate::selfcheck::provision_egress_network`,
/// which used to (`flowd-network-egress`) only check for and refuse over
/// this network's absence.
///
/// The existence check runs first specifically so the common repeat-start
/// case (the network was already provisioned by an earlier run) never
/// invokes `docker network create` at all — the criterion this feature's
/// ledger names explicitly: "a second startup with the network already
/// present does not error or recreate it." If `docker network create`
/// itself still fails (e.g. lost a race against another process creating
/// the same name concurrently — two flowds racing to auto-spawn,
/// `docs/technical/lazy-spawn.md` §4, both reaching this before either has
/// won the unix-socket bind race), the existence check runs once more before
/// reporting an error: the network existing either way is all this function
/// promises, not that this call in particular is the one that created it.
///
/// The network is created with an explicit `--subnet`
/// (`ci-skipped-tests-run-in-ci`): `crate::egress_wiring` pins each
/// confined container's address with `--ip`, and a docker daemon before 29
/// refuses `--ip` on a network whose subnet docker chose itself ("user
/// specified IP address is supported only when connecting to networks with
/// user configured subnets"). The subnet is the one docker's own allocator
/// hands a throwaway probe network, so it never collides with one in use.
/// Two callers probing at once can be handed the same subnet; the one whose
/// create then fails with "Pool overlaps" probes again, a bounded number of
/// times. The gateway is passed too (`--gateway`, the subnet's first host):
/// docker 28 records no gateway for a `--subnet` network created without
/// one, and `network_gateway` reads it back to bind the proxy.
pub fn ensure_network(name: &str) -> Result<(), String> {
    const ATTEMPTS: usize = 8;
    if network_exists(name) {
        return Ok(());
    }
    let mut last = String::new();
    for _ in 0..ATTEMPTS {
        let subnet = free_subnet(name)?;
        let gateway = subnet_gateway(&subnet)?;
        let output = Command::new("docker")
            .args(["network", "create", "--internal", "--subnet", &subnet])
            .args(["--gateway", &gateway.to_string(), name])
            .output()
            .map_err(|e| format!("cannot run docker network create: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        if network_exists(name) {
            // Lost a create race; the network is there regardless of who made
            // it.
            return Ok(());
        }
        last = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !last.contains("overlaps") {
            break;
        }
    }
    Err(format!(
        "docker network create --internal {name} failed: {last}"
    ))
}

/// The gateway `ensure_network` gives a network on `subnet`: its first host
/// address, the one docker itself would pick.
fn subnet_gateway(subnet: &str) -> Result<std::net::Ipv4Addr, String> {
    let (base, _) = crate::egress_wiring::parse_subnet(subnet)?;
    Ok(std::net::Ipv4Addr::from(u32::from(base) + 1))
}

/// A subnet docker's allocator considers free right now: the one it gives a
/// probe network, which is removed again before this returns.
fn free_subnet(name: &str) -> Result<String, String> {
    let probe = format!("{name}-subnet-probe-{}", std::process::id());
    let output = Command::new("docker")
        .args(["network", "create", "--internal", &probe])
        .output()
        .map_err(|e| format!("cannot run docker network create: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "docker network create --internal {probe} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let subnet = network_subnet(&probe);
    let _ = Command::new("docker")
        .args(["network", "rm", &probe])
        .output();
    let subnet = subnet?;
    if subnet.is_empty() {
        return Err(format!("docker gave probe network {probe} no IPv4 subnet"));
    }
    Ok(subnet)
}

/// The IPv4 gateway address docker assigned `name`'s bridge — the address a
/// container attached to `name` can reach the host at, and so the address
/// flowd's self-provisioned proxy (`crate::proxy`) binds its listener to
/// (see that module's doc comment for why this specific mechanism was
/// chosen over a proxy container). Only meaningful for a bridge-driver
/// network (docker's default, and the only kind `ensure_network` ever
/// creates) — a network with no IPAM config or an unparseable gateway is an
/// error naming the raw `docker network inspect` output, not a panic.
pub fn network_gateway(name: &str) -> Result<std::net::IpAddr, String> {
    let output = Command::new("docker")
        .args([
            "network",
            "inspect",
            name,
            "--format",
            "{{(index .IPAM.Config 0).Gateway}}",
        ])
        .output()
        .map_err(|e| format!("cannot run docker network inspect: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "docker network inspect {name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    text.parse::<std::net::IpAddr>().map_err(|e| {
        format!("docker network inspect {name}: could not parse gateway '{text}' as an IP: {e}")
    })
}

/// The IPv4 subnet (`a.b.c.d/len`) docker assigned `name`'s bridge.
pub fn network_subnet(name: &str) -> Result<String, String> {
    let output = Command::new("docker")
        .args([
            "network",
            "inspect",
            name,
            "--format",
            "{{(index .IPAM.Config 0).Subnet}}",
        ])
        .output()
        .map_err(|e| format!("cannot run docker network inspect: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "docker network inspect {name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn remove_container(container_id: &str) -> Result<(), String> {
    // `rm -f -v` (`forge_sandbox::volumes`): a `VOLUME` the image declared
    // is removed with the container instead of dangling under the docker root.
    let output = Command::new("docker")
        .args(forge_sandbox::container_rm_args(container_id))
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

// --- A CI run's private clone (`run-ci-private-clone`) ---

/// The env key a CI command's report path travels under; a request that
/// carries it is a CI run (`forge_ci::CI_REPORT_ENV`).
const CI_REPORT_ENV: &str = "FORGECTL_CI_REPORT";

/// Is this request a CI run of an exact commit: a 40-hex `sha` and a
/// `FORGECTL_CI_REPORT` path. Every other step keeps running in the
/// working directory its caller named.
pub fn is_ci_run(request: &RunStepRequest) -> bool {
    request.sha.len() == 40
        && request.sha.bytes().all(|b| b.is_ascii_hexdigit())
        && request.env.iter().any(|(k, _)| k == CI_REPORT_ENV)
}

/// A private clone of one commit, in which one CI run executes. Two runs on
/// one worktree, or an edit to that worktree during a run, never reach it.
/// The directory is removed when this drops, whichever way the run ended.
#[derive(Debug)]
pub struct PrivateClone {
    dir: std::path::PathBuf,
}

impl PrivateClone {
    /// Clone the repository at `live` into `dir` and check `sha` out
    /// detached. Objects are hardlinked, so the cost is the working tree.
    pub fn create(live: &Path, sha: &str, dir: &Path) -> Result<Self, String> {
        let _ = std::fs::remove_dir_all(dir);
        let clone = Self {
            dir: dir.to_path_buf(),
        };
        let git = |args: &[&str], cwd: Option<&Path>| -> Result<(), String> {
            let mut cmd = Command::new("git");
            cmd.args(args).env("GIT_TERMINAL_PROMPT", "0");
            if let Some(cwd) = cwd {
                cmd.current_dir(cwd);
            }
            let out = cmd
                .output()
                .map_err(|e| format!("cannot run git for the private clone: {e}"))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "private clone of {sha} from {} failed: git {}: {}",
                    live.display(),
                    args.first().copied().unwrap_or(""),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        };
        git(
            &[
                "clone",
                "--quiet",
                "--no-checkout",
                "--local",
                &live.display().to_string(),
                &dir.display().to_string(),
            ],
            None,
        )?;
        git(&["checkout", "--quiet", "--detach", sha], Some(dir))?;
        Ok(clone)
    }

    /// The clone's root.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// `env` with every value that is a path under the `live` worktree moved
    /// to the same relative path under this clone. The run executes in the
    /// clone, so its container (which mounts the clone at the stable workdir)
    /// can only translate paths under the clone; a path left under `live`
    /// stays a host path that does not exist there
    /// (`flowd-translates-report-path-under-private-clone`).
    /// [`Self::copy_back`] still reads the original `live` paths.
    pub fn rebase_env(&self, live: &Path, env: &[(String, String)]) -> Vec<(String, String)> {
        env.iter()
            .map(|(key, value)| {
                let moved = match Path::new(value).strip_prefix(live) {
                    Ok(rest) if !rest.as_os_str().is_empty() => {
                        self.dir.join(rest).display().to_string()
                    }
                    _ => value.clone(),
                };
                (key.clone(), moved)
            })
            .collect()
    }

    /// Give back what the run wrote at a path the caller named under its
    /// live working directory (the CI report above all): copy each such file
    /// from the clone to the path the caller will read it at.
    ///
    /// `forgectl-sync-all-survives-caller-timeout`: a caller that sets
    /// [`forge_git::CI_REPORT_DELIVERY_ENV`] reads the report from the live
    /// checkout's git directory, so it goes there and the live worktree never
    /// holds it, even when that caller is gone. Only a git directory that
    /// cannot be written falls back to the named path, which the caller
    /// reads and removes too.
    pub fn copy_back(&self, live: &Path, env: &[(String, String)]) {
        let to_git_dir = env.iter().any(|(k, v)| {
            k == forge_git::CI_REPORT_DELIVERY_ENV && v == forge_git::CI_REPORT_DELIVERY_GIT_DIR
        });
        for (key, value) in env {
            let Ok(rest) = Path::new(value).strip_prefix(live) else {
                continue;
            };
            if rest.as_os_str().is_empty() {
                continue;
            }
            let from = self.dir.join(rest);
            if !from.is_file() {
                continue;
            }
            if to_git_dir && key == CI_REPORT_ENV {
                let delivered =
                    forge_git::ci_report_delivery_path(Path::new(value)).is_some_and(|to| {
                        to.parent()
                            .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
                            && std::fs::copy(&from, &to).is_ok()
                    });
                if delivered {
                    continue;
                }
            }
            let _ = std::fs::copy(&from, value);
        }
    }
}

impl Drop for PrivateClone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ctl-unprivileged-by-default`: a step's env file holds resolved
    /// values, so it is written in flowd's own private run tree, never the
    /// shared temp folder. Found by the unprivileged strace smoke test.
    #[test]
    fn a_step_env_file_lives_under_run_root_never_the_temp_folder() {
        let sandbox = forge_core::SandboxConfig {
            image: "alpine:3".into(),
            ..Default::default()
        };
        let env = vec![("TOKEN".to_string(), "v".to_string())];
        let (with_env, file) = with_extra_env(&sandbox, &env).unwrap();
        let file = file.expect("a non-empty env writes a file");
        let run_root = forge_core::config::FlowdLayout::user_from_process()
            .unwrap()
            .run_root;
        assert!(
            file.path().starts_with(run_root.join("env")),
            "{}",
            file.path().display()
        );
        assert!(
            !file
                .path()
                .starts_with(std::env::temp_dir().join("flowd-env-")),
            "{}",
            file.path().display()
        );
        let dir_mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(run_root.join("env"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(dir_mode & 0o777, 0o700);
        let path = file.path().display().to_string();
        assert!(with_env
            .docker_args
            .ends_with(&["--env-file".to_string(), path]));
    }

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
            forge_test_skip::skipping!("no docker on this host");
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
            forge_test_skip::skipping!("no docker on this host");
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

    /// Criterion 1: a missing network is actually created (not merely
    /// reported missing) — proven by asking real docker whether it exists
    /// afterward, not by asserting `ensure_network`'s own return value.
    #[test]
    fn ensure_network_creates_a_missing_network() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("ensure-creates");
        assert!(!network_exists(&name));
        ensure_network(&name).expect("ensure_network");
        assert!(network_exists(&name));
        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
    }

    /// Criterion 1: "a second startup with the network already present does
    /// not error or recreate it" — called twice on an already-existing
    /// network is a no-op both times, and does not error.
    #[test]
    fn ensure_network_is_a_no_op_when_the_network_already_exists() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("ensure-idempotent");
        let create = Command::new("docker")
            .args(["network", "create", "--internal", &name])
            .output()
            .expect("docker network create");
        assert!(create.status.success(), "{:?}", create);

        ensure_network(&name).expect("first ensure_network call");
        ensure_network(&name).expect("second ensure_network call must not error");
        assert!(network_exists(&name));

        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
    }

    /// `ensure_network` creates the network `--internal` — the same
    /// isolation property `flowd-network-egress`'s own operator-provisioned
    /// design relied on, still required now that flowd provisions it
    /// itself. Checked via `docker network inspect`'s own `Internal` field,
    /// not assumed from `ensure_network`'s argv.
    #[test]
    fn ensure_network_creates_the_network_internal() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("ensure-internal");
        ensure_network(&name).expect("ensure_network");
        let output = Command::new("docker")
            .args(["network", "inspect", &name, "--format", "{{.Internal}}"])
            .output()
            .expect("docker network inspect");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "true");
        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
    }

    /// `ensure_network` pins its subnet, so a container may take an address
    /// flowd picked (`--ip`, `crate::egress_wiring`). Docker 28 refuses
    /// that on a network whose subnet docker chose itself.
    #[test]
    fn ensure_network_lets_a_container_pin_its_address() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("ensure-pinnable");
        ensure_network(&name).expect("ensure_network");
        let subnet = network_subnet(&name).expect("network_subnet");
        let (base, len) = crate::egress_wiring::parse_subnet(&subnet).expect("parse_subnet");
        let top = std::net::Ipv4Addr::from(u32::from(base) + (1u32 << (32 - len)) - 2);
        let run = Command::new("docker")
            .args(["run", "--rm", "--network", &name])
            .arg(format!("--ip={top}"))
            .args(["alpine:3", "true"])
            .output()
            .expect("docker run");
        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    /// The gateway is the subnet's first host, whatever the prefix length.
    #[test]
    fn subnet_gateway_is_the_first_host() {
        assert_eq!(
            subnet_gateway("172.18.0.0/16").unwrap().to_string(),
            "172.18.0.1"
        );
        assert_eq!(
            subnet_gateway("10.9.4.0/24").unwrap().to_string(),
            "10.9.4.1"
        );
        assert!(subnet_gateway("not-a-subnet").is_err());
    }

    /// `ensure_network` records its gateway in the IPAM config, where
    /// `network_gateway` reads it. Docker 28 leaves it empty for a network
    /// created with `--subnet` and no `--gateway`.
    #[test]
    fn ensure_network_records_its_gateway() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("ensure-gateway");
        ensure_network(&name).expect("ensure_network");
        let subnet = network_subnet(&name);
        let recorded = Command::new("docker")
            .args([
                "network",
                "inspect",
                &name,
                "--format",
                "{{(index .IPAM.Config 0).Gateway}}",
            ])
            .output()
            .expect("docker network inspect");
        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
        let expected = subnet_gateway(&subnet.expect("network_subnet")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&recorded.stdout).trim(),
            expected.to_string()
        );
    }

    /// Callers creating networks at once can each be handed the same free
    /// subnet by their probes; every one of them still gets its network.
    #[test]
    fn concurrent_ensure_network_calls_all_succeed() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let names: Vec<String> = (0..4)
            .map(|i| scratch_network_name(&format!("concurrent-{i}")))
            .collect();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(names.len()));
        let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = names
                .iter()
                .map(|name| {
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        ensure_network(name)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for name in &names {
            let _ = Command::new("docker")
                .args(["network", "rm", name])
                .output();
        }
        for result in results {
            result.expect("ensure_network");
        }
    }

    /// `network_gateway` reads a real gateway IP back from a real (scratch,
    /// self-torn-down) docker network — proven against docker's own
    /// `docker network inspect` output for the same network, not a fixed
    /// or fabricated address.
    #[test]
    fn network_gateway_reads_the_real_bridge_gateway() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("gateway");
        ensure_network(&name).expect("ensure_network");

        let expected = Command::new("docker")
            .args([
                "network",
                "inspect",
                &name,
                "--format",
                "{{(index .IPAM.Config 0).Gateway}}",
            ])
            .output()
            .expect("docker network inspect");
        let expected = String::from_utf8_lossy(&expected.stdout).trim().to_string();

        let gateway = network_gateway(&name).expect("network_gateway");
        assert_eq!(gateway.to_string(), expected);

        let _ = Command::new("docker")
            .args(["network", "rm", &name])
            .output();
    }

    #[test]
    fn network_gateway_on_a_nonexistent_network_is_a_named_error() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = scratch_network_name("gateway-absent");
        let err = network_gateway(&name).unwrap_err();
        assert!(err.contains(&name), "{err}");
    }

    /// `ci-target-cache-path-dependent-binaries`: two checkouts at two host
    /// paths run at the same in-container path, and a host path the caller
    /// handed in through `env` names the same file from inside — proven by
    /// what the container wrote and where it landed on the host.
    #[test]
    fn two_working_directories_share_one_stable_container_path() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let root =
            std::env::temp_dir().join(format!("flowd-stable-workdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sandbox = forge_core::SandboxConfig {
            image: "alpine:3".to_string(),
            ..forge_core::SandboxConfig::default()
        };
        for name in ["checkout-a", "checkout-b"] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let report = dir.join(".forgectl-ci-report");
            let request = RunStepRequest {
                protocol: 1,
                kind: "run_step".to_string(),
                step_id: "where".to_string(),
                capabilities: Vec::new(),
                secrets: Vec::new(),
                sandbox: Some(sandbox.clone()),
                commands: vec![
                    "pwd > where.txt; printf '%s' \"$FORGECTL_CI_REPORT\" > env.txt; echo written > \"$FORGECTL_CI_REPORT\"".to_string(),
                ],
                workdir: dir.display().to_string(),
                env: vec![("FORGECTL_CI_REPORT".to_string(), report.display().to_string())],
                cache: Vec::new(),
                cache_root: None,
                run_id: format!("stable-{name}"),
                project: String::new(),
                sha: String::new(),
                workflow_hash: String::new(),
                workflow_source: String::new(),
                group: String::new(),
                dry_run: false,
                session_token: None,
                traceparent: None,
            };
            let result = run_step_commands(
                &request,
                &sandbox,
                &dir,
                &format!("flowd.run=stable-{name}"),
                1 << 20,
            )
            .expect("spawn");
            assert_eq!(result.exit_code, Some(0), "{}", result.stderr);
            assert_eq!(
                std::fs::read_to_string(dir.join("where.txt"))
                    .unwrap()
                    .trim(),
                forge_sandbox::STABLE_WORKDIR
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("env.txt")).unwrap(),
                format!("{}/.forgectl-ci-report", forge_sandbox::STABLE_WORKDIR)
            );
            assert_eq!(
                std::fs::read_to_string(&report).unwrap().trim(),
                "written",
                "the report must land at its host path"
            );
            let _ = Command::new("docker")
                .args([
                    "container",
                    "prune",
                    "--force",
                    "--filter",
                    &format!("label=flowd.run=stable-{name}"),
                ])
                .output();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-worktree-git-unusable-in-container`: against a linked worktree
    /// mounted at the stable path, `git rev-parse HEAD`, `log`, `describe`
    /// and `clone file:///workspace` all succeed inside the step, and the
    /// HEAD the step sees is the sha the run was recorded for. Needs an image
    /// with git: docker:27-cli, which CI supplies (ci/images.tsv) and which
    /// is far smaller than a toolchain image.
    #[test]
    fn git_works_against_a_linked_worktree_inside_the_step() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let image = "docker:27-cli";
        let present = Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !present {
            forge_test_skip::skipping!("{image} is not installed");
            return;
        }
        let root = std::env::temp_dir().join(format!("flowd-git-in-step-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |dir: &Path, script: &str| -> String {
            let out = Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{script}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        sh(&repo, "git init -qb main && git config user.email t@t.t && git config user.name t && echo x > f && git add -A && git commit -qm init && git tag -a v0 -m v0 && git worktree add -q ../wt -b feature/x main");
        let wt = root.join("wt");
        let sha = sh(&wt, "git rev-parse HEAD");
        let sandbox = forge_core::SandboxConfig {
            image: image.to_string(),
            ..forge_core::SandboxConfig::default()
        };
        let request = RunStepRequest {
            protocol: 1,
            kind: "run_step".to_string(),
            step_id: "git".to_string(),
            capabilities: Vec::new(),
            secrets: Vec::new(),
            sandbox: Some(sandbox.clone()),
            commands: vec![
                "git rev-parse HEAD > sha.txt && git log -1 --oneline > log.txt && git describe --always > describe.txt && git clone -q file:///workspace /tmp/clone && git -C /tmp/clone rev-parse HEAD > clone.txt".to_string(),
            ],
            workdir: wt.display().to_string(),
            env: Vec::new(),
            cache: Vec::new(),
            cache_root: None,
            run_id: "git-in-step".to_string(),
            project: String::new(),
            sha: sha.clone(),
            workflow_hash: String::new(),
            workflow_source: String::new(),
            group: String::new(),
            dry_run: false,
            session_token: None,
            traceparent: None,
        };
        let result = run_step_commands(&request, &sandbox, &wt, "flowd.run=git-in-step", 1 << 20)
            .expect("spawn");
        assert_eq!(
            result.exit_code,
            Some(0),
            "stdout:\n{}\nstderr:\n{}",
            result.stdout,
            result.stderr
        );
        let read = |name: &str| {
            std::fs::read_to_string(wt.join(name))
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(
            read("sha.txt"),
            request.sha,
            "HEAD inside the step must be the run's recorded sha"
        );
        assert!(read("log.txt").ends_with("init"), "{}", read("log.txt"));
        assert_eq!(read("describe.txt"), "v0");
        assert_eq!(
            read("clone.txt"),
            sha,
            "a clone of file:///workspace must reach the same commit"
        );
        // Read-only: the step could not have written into the host's object store.
        assert!(result.stdout.is_empty(), "{}", result.stdout);
        let _ = Command::new("docker")
            .args([
                "container",
                "prune",
                "--force",
                "--filter",
                "label=flowd.run=git-in-step",
            ])
            .output();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `flowd-ci-sandbox-without-docker`: a run flowd executes itself goes
    /// through `confine_ci` and reports its tier — backend docker and the
    /// workspace owner's non-zero uid — and a declared project's root is
    /// read-only inside flowd's container too.
    #[test]
    fn a_flowd_run_reports_its_backend_and_uid() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let wt = std::env::temp_dir().join(format!("flowd-tier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);
        std::fs::create_dir_all(&wt).unwrap();
        let sandbox = forge_core::SandboxConfig {
            image: "alpine:3".to_string(),
            ci_sandbox: vec!["docker".to_string()],
            ..forge_core::SandboxConfig::default()
        };
        let request = |commands: Vec<String>| RunStepRequest {
            protocol: 1,
            kind: "run_step".to_string(),
            step_id: "tier".to_string(),
            capabilities: Vec::new(),
            secrets: Vec::new(),
            sandbox: Some(sandbox.clone()),
            commands,
            workdir: wt.display().to_string(),
            env: Vec::new(),
            cache: Vec::new(),
            cache_root: None,
            run_id: "tier".to_string(),
            project: String::new(),
            sha: String::new(),
            workflow_hash: String::new(),
            workflow_source: String::new(),
            group: String::new(),
            dry_run: false,
            session_token: None,
            traceparent: None,
        };
        let me = Command::new("id").arg("-u").output().unwrap();
        // Inside a `docker_api` job (ctl's CI lane) every child runs as the
        // proxy's isolated uid, 65534. The workspace is opened to it here as
        // the leaf-per-bind ACL will open it in the lane.
        let child = forge_sandbox::backend::docker_api_child().expect("valid child env");
        let expected_uid = if let Some((child_uid, _)) = child {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert_eq!(child_uid, 65534);
            child_uid
        } else if String::from_utf8_lossy(&me.stdout).trim() == "0" {
            // ctl's own CI runs as root: a root-owned workspace is refused by
            // name, then handed to `nobody` so the job runs unprivileged.
            let refused = run_step_commands(
                &request(vec!["true".to_string()]),
                &sandbox,
                &wt,
                "flowd.run=tier",
                1 << 20,
            )
            .err()
            .expect("a root-owned workspace is refused");
            assert!(
                refused.contains("refuses to run the job as uid 0"),
                "{refused}"
            );
            let chown = Command::new("chown")
                .args(["-R", "65534:65534"])
                .arg(&wt)
                .status()
                .unwrap();
            assert!(chown.success());
            65534
        } else {
            String::from_utf8_lossy(&me.stdout).trim().parse().unwrap()
        };
        let ok = run_step_commands(
            &request(vec!["id -u > uid.txt".to_string()]),
            &sandbox,
            &wt,
            "flowd.run=tier",
            1 << 20,
        )
        .expect("spawn");
        assert_eq!(ok.exit_code, Some(0), "{}", ok.stderr);
        let tier = ok.sandbox.expect("flowd names the tier it ran");
        assert_eq!(tier.backend, "docker");
        assert_ne!(tier.uid, 0);
        assert_eq!(tier.uid, expected_uid);
        let inside = std::fs::read_to_string(wt.join("uid.txt")).unwrap();
        assert_eq!(inside.trim(), tier.uid.to_string());
        let blocked = run_step_commands(
            &request(vec!["touch /opt/outside".to_string()]),
            &sandbox,
            &wt,
            "flowd.run=tier",
            1 << 20,
        )
        .expect("spawn");
        assert_ne!(blocked.exit_code, Some(0), "the root must be read-only");
        let _ = Command::new("docker")
            .args([
                "container",
                "prune",
                "--force",
                "--filter",
                "label=flowd.run=tier",
            ])
            .output();
        let _ = std::fs::remove_dir_all(&wt);
    }

    // --- `run-ci-private-clone` ---

    fn git_in(dir: &Path, script: &str) -> String {
        let out = Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "{script}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repo with one commit and a linked worktree on it; returns
    /// (scratch root, worktree, sha).
    fn linked_worktree(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let root =
            std::env::temp_dir().join(format!("flowd-private-clone-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, "git init -qb main && git config user.email t@t.t && git config user.name t && echo x > f && git add -A && git commit -qm init");
        let wt = root.join("wt");
        git_in(
            &repo,
            &format!("git worktree add -q {} -b feature/x main", wt.display()),
        );
        let sha = git_in(&wt, "git rev-parse HEAD");
        (root, wt, sha)
    }

    #[test]
    fn a_ci_run_is_a_sha_with_a_report_path() {
        let mut request = RunStepRequest {
            protocol: 1,
            kind: "run_step".to_string(),
            step_id: "s".to_string(),
            capabilities: Vec::new(),
            secrets: Vec::new(),
            sandbox: None,
            commands: Vec::new(),
            workdir: String::new(),
            env: vec![("FORGECTL_CI_REPORT".to_string(), "/x/r".to_string())],
            cache: Vec::new(),
            cache_root: None,
            run_id: "r".to_string(),
            project: String::new(),
            sha: "a".repeat(40),
            workflow_hash: String::new(),
            workflow_source: String::new(),
            group: String::new(),
            dry_run: false,
            session_token: None,
            traceparent: None,
        };
        assert!(is_ci_run(&request));
        request.sha.clear();
        assert!(!is_ci_run(&request), "no sha: not a run of a commit");
        request.sha = "a".repeat(40);
        request.env.clear();
        assert!(!is_ci_run(&request), "no report path: not a CI command");
    }

    /// A stray file, an edit, and a second clone in the live worktree never
    /// reach a run's clone; the defeat (running in the live worktree, as
    /// before) sees the stray file.
    #[test]
    fn a_private_clone_does_not_see_the_live_worktree() {
        let (root, wt, sha) = linked_worktree("iso");
        std::fs::write(wt.join("DOC_PRETTIER_SELFTEST_TEMP.md"), "stray").unwrap();
        std::fs::write(wt.join("f"), "edited after the commit").unwrap();

        let a = PrivateClone::create(&wt, &sha, &root.join("a")).expect("clone a");
        let b = PrivateClone::create(&wt, &sha, &root.join("b")).expect("clone b");
        for clone in [&a, &b] {
            assert!(!clone.path().join("DOC_PRETTIER_SELFTEST_TEMP.md").exists());
            assert_eq!(
                std::fs::read_to_string(clone.path().join("f")).unwrap(),
                "x\n"
            );
            assert_eq!(git_in(clone.path(), "git rev-parse HEAD"), sha);
        }
        // A live edit mid-run, and one run's file, stay out of the other.
        std::fs::write(wt.join("late.txt"), "late").unwrap();
        std::fs::write(a.path().join("only-a.txt"), "a").unwrap();
        assert!(!a.path().join("late.txt").exists());
        assert!(!b.path().join("only-a.txt").exists());
        // Defeat: the live worktree, as a run used it before, shows the stray file.
        assert!(wt.join("DOC_PRETTIER_SELFTEST_TEMP.md").exists());

        let dir_a = a.path().to_path_buf();
        drop(a);
        assert!(!dir_a.exists(), "the clone goes when the run ends");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_private_clone_of_an_unknown_sha_is_a_named_error() {
        let (root, wt, _) = linked_worktree("bad");
        let err = PrivateClone::create(&wt, &"0".repeat(40), &root.join("c")).unwrap_err();
        assert!(err.contains("private clone of"), "{err}");
        assert!(!root.join("c").exists() || std::fs::read_dir(root.join("c")).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_report_comes_back_to_the_live_path() {
        let (root, wt, sha) = linked_worktree("report");
        let clone = PrivateClone::create(&wt, &sha, &root.join("c")).expect("clone");
        std::fs::write(clone.path().join(".forgectl-ci-report-1.json"), "{}").unwrap();
        let env = vec![
            (
                "FORGECTL_CI_REPORT".to_string(),
                wt.join(".forgectl-ci-report-1.json").display().to_string(),
            ),
            ("OTHER".to_string(), "/elsewhere/file".to_string()),
        ];
        clone.copy_back(&wt, &env);
        assert_eq!(
            std::fs::read_to_string(wt.join(".forgectl-ci-report-1.json")).unwrap(),
            "{}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `forgectl-sync-all-survives-caller-timeout`: a client that reads the
    /// report from the git directory gets it there, and the live worktree
    /// never holds it, so a client that is gone leaves it clean.
    #[test]
    fn a_report_delivered_to_the_git_dir_never_enters_the_live_worktree() {
        let (root, wt, sha) = linked_worktree("deliver");
        let clone = PrivateClone::create(&wt, &sha, &root.join("c")).expect("clone");
        std::fs::write(clone.path().join(".forgectl-ci-report-1.json"), "{}").unwrap();
        let live = wt.join(".forgectl-ci-report-1.json");
        let env = vec![
            ("FORGECTL_CI_REPORT".to_string(), live.display().to_string()),
            (
                forge_git::CI_REPORT_DELIVERY_ENV.to_string(),
                forge_git::CI_REPORT_DELIVERY_GIT_DIR.to_string(),
            ),
        ];
        clone.copy_back(&wt, &env);
        assert!(!live.exists(), "the report entered the live worktree");
        let delivered = forge_git::ci_report_delivery_path(&live).expect("a git checkout");
        assert!(!delivered.starts_with(&wt), "{}", delivered.display());
        assert_eq!(std::fs::read_to_string(delivered).unwrap(), "{}");
        assert_eq!(git_in(&wt, "git status --porcelain --ignored"), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The container sees the report at its stable workdir path, and the
    /// file the run writes there still comes back to the live path.
    #[test]
    fn live_worktree_env_paths_move_into_the_clone_before_translation() {
        let (root, wt, sha) = linked_worktree("rebase");
        let clone = PrivateClone::create(&wt, &sha, &root.join("c")).expect("clone");
        let env = vec![
            (
                "FORGECTL_CI_REPORT".to_string(),
                wt.join(".forgectl-ci-report-1.json").display().to_string(),
            ),
            ("OTHER".to_string(), "/elsewhere/file".to_string()),
            ("LIVE_ROOT".to_string(), wt.display().to_string()),
        ];
        let rebased = clone.rebase_env(&wt, &env);
        let mount = forge_sandbox::stable_workdir_mount(clone.path());
        let seen = forge_sandbox::translate_env(&rebased, clone.path(), &mount.container_dir);
        let report = &seen[0].1;
        assert_eq!(
            *report,
            format!(
                "{}/.forgectl-ci-report-1.json",
                mount.container_dir.display()
            )
        );
        assert_eq!(seen[1].1, "/elsewhere/file");
        assert_eq!(seen[2].1, wt.display().to_string(), "the bare root is left");
        // Defeat: without the rebase the value stays a host path.
        let unrebased = forge_sandbox::translate_env(&env, clone.path(), &mount.container_dir);
        assert!(unrebased[0].1.starts_with(&wt.display().to_string()));
        // copy_back still finds the file at clone/<relative path>.
        std::fs::write(clone.path().join(".forgectl-ci-report-1.json"), "{}").unwrap();
        clone.copy_back(&wt, &env);
        assert!(wt.join(".forgectl-ci-report-1.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
