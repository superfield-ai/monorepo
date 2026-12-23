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
        return Err(refusal(&format!(
            "the network `{network}`: a job has loopback only"
        )));
    }
    if !env.is_empty() || !sandbox.env.is_empty() {
        return Err(refusal(
            "a step with environment variables or secrets: `fastenv exec` builds the job's environment itself",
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
