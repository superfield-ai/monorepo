//! A step as three `fastenv` commands: `fork`, `exec`, `discard`.
//!
//! Plan: flowd-fastenv-sandbox-parity (docs/prototypes/forge-prototype-plan.md §5 ctl; owner decision 4).
//! Intent: flowd runs a step on FastEnv's rootless runtime on a host whose Docker daemon starts no container.
//! Approach: a program boundary. ctl links no fastenv crate (`scripts/product-deps.toml`), so this file only
//!           writes the arguments of the `fastenv` program, as `sharp compose-candidate` is a program for Platform.
//!           `fastenv exec` runs the probe, makes the run cgroup and starts the job through the launcher of the
//!           fastenv host grant (`crates/fastenv/src/exec.rs`). Everything a Docker step has and `fastenv exec`
//!           has not is refused by name here, before anything runs. Nothing falls back to Docker or the host.
//! Status: prototype only. Ran once on the forge demo on 23 December 2026, no test. It is not the native backend
//!         (`native_ci.rs`, `native_wire.rs`), which stays the parity path and stays unselectable. A step run this
//!         way has no receipt of FastEnv's own, no hard disk bound, no secrets and no network.
//!         With a profile (`plan_step_profiled`, checklist "Next, in order" item 4) the step runs under FastEnv's
//!         `ci-step`: memory, processes, wall clock, CPU time and an OBSERVED disk bound, and FastEnv writes what
//!         the step used. A step that asks for a secret, a Docker API or a network is refused by a stable name
//!         (`refused`), with the lines of FastEnv's canon that refuse it. Ran on the forge demo, no test.

use std::path::{Path, PathBuf};

use forge_core::SandboxConfig;

/// The prefix of an image that names a base of the fastenv data root, such as `fastenv:alpine-3.24.2`.
pub const IMAGE_PREFIX: &str = "fastenv:";

/// Where a job sees its workspace (`fastenv exec --workspace`).
pub const WORKSPACE_IN_JOB: &str = "/workspace";

/// The `fastenv` program and its data root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastenvProgram {
    pub program: PathBuf,
    pub root: PathBuf,
}

/// One step, ready to run. Each field is a whole argument list for `program`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecStep {
    pub base: String,
    pub fork: Vec<String>,
    pub exec: Vec<String>,
    pub discard: Vec<String>,
}

/// The stable name of each refusal an agent can meet in a step of this runtime. Each starts the refusal's text, so
/// the programs between flowd and the agent can pass the name on without reading the sentence.
pub mod refused {
    /// A step asks for a secret. FastEnv's canon keeps a secret out of a job (`crates/fastenv/docs/prd.md`,
    /// section 4.6).
    pub const SECRET: &str = "ci_step_secret_refused";
    /// A step asks for a Docker API or for containers of its own (`crates/fastenv/docs/prd.md`, N-5, and
    /// `redesign-architecture.md` I-5).
    pub const DOCKER_API: &str = "ci_step_docker_api_refused";
    /// A step asks for a network. A job of `fastenv exec` has loopback only.
    pub const NETWORK: &str = "ci_step_network_refused";
    /// A step asks for another container capability this runtime does not have.
    pub const CAPABILITY: &str = "ci_step_capability_refused";
    /// Every name, for a program that passes a refusal on by its name.
    pub const ALL: [&str; 4] = [SECRET, DOCKER_API, NETWORK, CAPABILITY];

    /// The name a refusal's text starts with, if it is one of these.
    pub fn name_of(text: &str) -> Option<&'static str> {
        ALL.into_iter().find(|name| {
            text.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(':'))
        })
    }
}

/// Why this runtime gives a step no secret, in the words of FastEnv's canon.
pub const WHY_NO_SECRET: &str = "FastEnv's requirements keep a secret out of a job: \"Secrets must not be ambient \
     \u{2014} they must not be baked into base images, mounted from host directories, or delivered as environment \
     variables readable by the agent process. They must be brokered\" (crates/fastenv/docs/prd.md, section 4.6). No \
     broker is built for a CI step, so a step gets no secret at all";
/// Why this runtime gives a step no Docker API.
pub const WHY_NO_DOCKER_API: &str = "FastEnv never depends on a Docker daemon: \"It never requires membership of \
     the `docker` or `kvm` group\" (crates/fastenv/docs/prd.md, N-5), and a job cannot start a container of its \
     own, because its seccomp filter denies `mount`, `unshare`, `setns` and any `CLONE_NEW*` \
     (crates/fastenv/docs/redesign-architecture.md, I-5). No Docker socket is put in a job";
/// Why this runtime gives a step no network.
pub const WHY_NO_NETWORK: &str = "A job has a network namespace with loopback only: \"No route to the host or the \
     node registry, and no route out at all\" (crates/fastenv/docs/redesign-architecture.md, I-3). The one bounded \
     way out in canon is an endpoint that an operator declares on FastEnv's version 1 server, and this runtime is \
     `fastenv exec`, which grants none";

/// What a registered flow file's step asks of the runtime beyond a command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepAsks<'a> {
    pub step: &'a str,
    pub secrets: &'a [String],
    pub capabilities: &'a [String],
}

/// Refuse, by a stable name, a step that asks this runtime for a secret, a Docker API, a network or any other
/// container capability. `None` when the step asks for nothing this runtime lacks. The caller refuses the flow file
/// where its author still looks at it.
pub fn refuse_asks(asks: &StepAsks<'_>) -> Option<String> {
    let step = asks.step;
    if !asks.secrets.is_empty() {
        return Some(format!(
            "{}: step '{step}' declares secrets: [{}]. {WHY_NO_SECRET}. Remove `secrets:` from the step.",
            refused::SECRET,
            asks.secrets.join(", ")
        ));
    }
    let capability = asks.capabilities.first()?;
    Some(match capability.as_str() {
        "docker_api" | "nested_containers" => format!(
            "{}: step '{step}' declares the capability `{capability}`. {WHY_NO_DOCKER_API}. Remove it from \
             `capabilities:` and run the tool itself in the step.",
            refused::DOCKER_API
        ),
        "network" => format!(
            "{}: step '{step}' declares the capability `network`. {WHY_NO_NETWORK}. Remove it from \
             `capabilities:` and commit what the step needs, such as vendored packages.",
            refused::NETWORK
        ),
        other => format!(
            "{}: step '{step}' declares the capability `{other}`, which is a setting of a Docker container. This \
             runtime runs a step through `fastenv exec`, which has no such thing. Remove it from `capabilities:`.",
            refused::CAPABILITY
        ),
    })
}

/// The named set of bounds a step runs under (`fastenv exec --profile`, `crates/fastenv/src/exec.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepProfile {
    /// The profile's name. `fastenv exec` serves `ci-step`.
    pub name: String,
    /// The most bytes the step's own layer, its checkout and its writable mounts may hold together. An observed
    /// bound: FastEnv walks them about ten times a second.
    pub disk_bytes: u64,
    /// The most CPU time, in seconds.
    pub cpu_seconds: u64,
    /// The longest run, in seconds.
    pub wall_clock_secs: u64,
    /// Where `fastenv exec` writes what the step used.
    pub usage_record: PathBuf,
}

/// The stable name of the bound that ended a step, and the sentence for it, from FastEnv's account. `None` when no
/// bound ended it, or when the text is no account.
pub fn stop_of(account_json: &str) -> Option<(&'static str, String)> {
    let account: serde_json::Value = serde_json::from_str(account_json).ok()?;
    let stopped = account.get("stopped").filter(|s| s.is_object())?;
    let number = |key: &str| {
        stopped
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    Some(match stopped.get("limit").and_then(serde_json::Value::as_str)? {
        "disk" => (
            "ci_step_disk_limit_exceeded",
            match stopped.get("used_bytes") {
                Some(_) => format!(
                    "the step's checkout and writable mounts held {} bytes, over the limit of {} bytes",
                    number("used_bytes"),
                    number("limit_bytes")
                ),
                None => format!(
                    "the step's disk use could not be measured, so it counts as over the limit of {} bytes",
                    number("limit_bytes")
                ),
            },
        ),
        "memory" => (
            "ci_step_memory_limit_exceeded",
            format!("the step passed its memory limit of {} bytes and the kernel ended it", number("limit_bytes")),
        ),
        "cpu-time" => (
            "ci_step_cpu_time_limit_exceeded",
            format!("the step used {} seconds of CPU time, over the limit of {}", number("used_secs"), number("limit_secs")),
        ),
        "wall-clock" => (
            "ci_step_time_limit_exceeded",
            format!("the step ran longer than its limit of {} seconds", number("limit_secs")),
        ),
        _ => return None,
    })
}

/// The limit a step reached without being ended for it, from FastEnv's account: the process limit. The kernel
/// refuses the next process and ends nothing, so the step goes on or fails by itself. A fact about the step, not
/// the cause of its exit.
pub fn reached_of(account_json: &str) -> Option<(&'static str, String)> {
    let account: serde_json::Value = serde_json::from_str(account_json).ok()?;
    let limit = account["limits"]["pids"].as_u64()?;
    let peak = account["usage"]["pids_peak"].as_u64()?;
    (peak >= limit).then(|| {
        (
            "ci_step_process_limit_reached",
            format!("the step reached its limit of {limit} processes, and the kernel refused each one after that"),
        )
    })
}

fn refusal(what: &str) -> String {
    format!(
        "the fastenv step runtime refuses {what}. It runs a step through `fastenv exec`, which has no such thing. \
         There is no fallback to Docker or the host."
    )
}

fn limit(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value != "unlimited").then_some(value)
}

/// Write the three commands for one step, or refuse by name.
pub fn plan_step(
    fastenv: &FastenvProgram,
    sandbox: &SandboxConfig,
    workspace: &Path,
    env: &[(String, String)],
    fork_name: &str,
    command: &str,
) -> Result<ExecStep, String> {
    plan_step_profiled(fastenv, sandbox, workspace, env, fork_name, command, None)
}

/// As [`plan_step`], under `profile` when one is given. FastEnv itself refuses a profile whose bounds are not all
/// there, so a sandbox with no memory or process limit is refused by FastEnv, by name, before the job exists.
pub fn plan_step_profiled(
    fastenv: &FastenvProgram,
    sandbox: &SandboxConfig,
    workspace: &Path,
    env: &[(String, String)],
    fork_name: &str,
    command: &str,
    profile: Option<&StepProfile>,
) -> Result<ExecStep, String> {
    let Some(base) = sandbox.image.strip_prefix(IMAGE_PREFIX) else {
        return Err(refusal(&format!(
            "the image `{}`: the project's image must name a base of the fastenv data root as `{IMAGE_PREFIX}<base>`",
            sandbox.image
        )));
    };
    if base.is_empty()
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(refusal(&format!("the base name `{base}`")));
    }
    let network = crate::effective_network(sandbox);
    if network != crate::DEFAULT_SANDBOX_NETWORK {
        return Err(format!(
            "{}: the step asks for the network `{network}`. {WHY_NO_NETWORK}.",
            refused::NETWORK
        ));
    }
    // flowd hands a step its secrets as environment variables, or as files with the paths in the environment.
    if !env.is_empty() {
        return Err(format!(
            "{}: the step is handed {} secret value(s). {WHY_NO_SECRET}.",
            refused::SECRET,
            env.len()
        ));
    }
    if !sandbox.env.is_empty() {
        return Err(refusal(
            "a step with environment variables: `fastenv exec` builds the job's environment itself",
        ));
    }
    let root = fastenv.root.display().to_string();
    let mut exec = vec![
        "exec".to_string(),
        "--root".to_string(),
        root.clone(),
        "--network".to_string(),
        "none".to_string(),
        "--workspace".to_string(),
        workspace.display().to_string(),
    ];
    if let Some(cpus) = limit(&sandbox.cpus) {
        exec.extend(["--cpus".to_string(), cpus.to_string()]);
    }
    if let Some(memory) = limit(&sandbox.memory) {
        let bytes = memory.strip_suffix('b').unwrap_or(memory);
        if bytes.parse::<u64>().is_err() {
            return Err(refusal(&format!(
                "the memory limit `{memory}`: it must be a number of bytes"
            )));
        }
        exec.extend(["--memory".to_string(), bytes.to_string()]);
    }
    if let Some(pids) = limit(&sandbox.pids) {
        exec.extend(["--pids".to_string(), pids.to_string()]);
    }
    if let Some(profile) = profile {
        exec.extend([
            "--profile".to_string(),
            profile.name.clone(),
            "--wall-clock-secs".to_string(),
            profile.wall_clock_secs.to_string(),
            "--cpu-seconds".to_string(),
            profile.cpu_seconds.to_string(),
            "--disk-bytes".to_string(),
            profile.disk_bytes.to_string(),
            "--usage-record".to_string(),
            profile.usage_record.display().to_string(),
        ]);
    }
    let mut args = sandbox.docker_args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // The container's name and labels are how flowd finds a Docker container. The runner keeps its own record.
            "--name" | "--label" => {
                args.next();
            }
            "-v" => {
                let spec = args.next().map(String::as_str).unwrap_or_default();
                let parts: Vec<&str> = spec.split(':').collect();
                let (source, target, mode) = match parts.as_slice() {
                    [source, target] => (*source, *target, "rw"),
                    [source, target, mode @ ("ro" | "rw")] => (*source, *target, *mode),
                    _ => return Err(refusal(&format!("the mount `{spec}`"))),
                };
                if !source.starts_with('/') || !target.starts_with('/') {
                    return Err(refusal(&format!(
                        "the mount `{spec}`: a named volume is Docker's"
                    )));
                }
                // flowd's file delivery of secrets is a mount at this path (`identity::secret_mount_args`).
                let secrets_at = crate::identity::SECRET_MOUNT_POINT;
                if target == secrets_at || target.starts_with(&format!("{secrets_at}/")) {
                    return Err(format!(
                        "{}: the step is handed secret files at {target}. {WHY_NO_SECRET}.",
                        refused::SECRET
                    ));
                }
                if source.ends_with("docker.sock") || target.ends_with("docker.sock") {
                    return Err(format!(
                        "{}: the step is handed a Docker socket (`{spec}`). {WHY_NO_DOCKER_API}.",
                        refused::DOCKER_API
                    ));
                }
                exec.extend(["--bind".to_string(), format!("{source}:{target}:{mode}")]);
            }
            other if other.starts_with("--storage-opt=size=") => {
                return Err(refusal(
                    "a hard disk bound on the workspace: name an execution profile with `workspace_bytes: 0`",
                ));
            }
            other => return Err(refusal(&format!("the Docker argument `{other}`"))),
        }
    }
    exec.push(fork_name.to_string());
    exec.extend(["--".to_string(), "sh".to_string(), "-c".to_string()]);
    exec.push(command.to_string());
    Ok(ExecStep {
        base: base.to_string(),
        fork: vec![
            "fork".to_string(),
            "--root".to_string(),
            root.clone(),
            "--base".to_string(),
            base.to_string(),
            "--name".to_string(),
            fork_name.to_string(),
        ],
        exec,
        discard: vec![
            "discard".to_string(),
            "--root".to_string(),
            root,
            fork_name.to_string(),
        ],
    })
}
