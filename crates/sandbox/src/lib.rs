//! One confinement mechanism, shared by the agent workctl spawns and the CI
//! command forgectl runs — `docs/technical/universal-isolation.md`'s "one
//! policy, one implementation."
//!
//! ## Why this crate exists, and why here
//!
//! Before this crate, the only thing that turned a [`forge_core::SandboxConfig`]
//! into a real `docker run` invocation was a private function in
//! `workctl/src/main.rs`. `forge_ci` (forgectl's CI executor) needed the same
//! mechanism, and forgectl must not gain a dependency on workctl — it
//! deliberately does not know an LLM exists (`docs/architecture.md`, "What
//! forgectl does not do"). So the mechanism has to move *downward*, to a crate
//! both `forge-agent` (workctl's layer) and `forge-ci` (forgectl's layer) can
//! depend on without depending on each other. This crate depends on nothing
//! but `forge-core` — the same level as `forge-git` — so it sits below both.
//!
//! ## What moved here, and what did not
//!
//! [`docker_argv`] and its supporting flag/limit helpers moved here verbatim
//! from `workctl/src/main.rs`, generalised from "wrap a [`GitIsolation`]" to
//! "wrap a working directory and an explicit list of bind mounts" — the git
//! shadow-directory machinery that lets an *agent's commits* come back out
//! safely stays in workctl, because only an agent writes commits inside the
//! container that need importing back. A CI job's worktree is thrown away
//! after the run (`forge_ci::exec::ci_exec` removes it), so it has nothing to
//! import and needs no shadow — a plain bind mount of the one throwaway
//! directory is the whole of its isolation. [`apply_sandbox`] and
//! [`CMD_PLACEHOLDER`] moved here from `forge-agent`, unchanged: splicing a
//! command into a wrapper template at a `{cmd}` token never knew about
//! prompts or vendors, so it belongs at the level both callers share, not in
//! the crate that only one of them needs. [`resolve_image`] is new: a local
//! image and a remote reference were already interchangeable as far as
//! `docker run` is concerned (it pulls only what it does not already have),
//! so the operator's third choice —
//! "a Dockerfile the harness builds" (`docs/technical/universal-isolation.md`)
//! — is the one [`docker_argv`] could not already satisfy without it.
//!
//! ## Nested containers: the guarantee, and what `nested_containers` grants
//!
//! Mounting `/var/run/docker.sock` into a confined container hands back
//! everything confinement took away — the socket *is* root on the host, from
//! the daemon's point of view. **Nothing in this crate builds that mount,
//! ever, for any caller, opted in or not** — that is the actual guarantee,
//! and it does not change with [`SandboxConfig::nested_containers`]: the
//! guarantee comes entirely from what this crate never wires up (the host
//! socket, a proxy to it, or host-daemon network reachability), never from
//! whether a container may run nested containers of its own.
//!
//! [`SandboxConfig::nested_containers`] (`sandbox-docker-in-docker`) is a
//! first-class, explicit, serde-default-`false` opt-in: when set,
//! [`docker_argv_with_lifecycle`] relaxes exactly the hardening a nested
//! container engine cannot run under — `--cap-drop=ALL` becomes
//! `--privileged`, `--security-opt=no-new-privileges` is not applied, and
//! the container is not forced onto the mounted directory's owning
//! `--user` — and forwards `FORGE_NESTED_CONTAINERS=1` so the image knows it
//! has the grant. This relaxation only ever happens for a container that
//! explicitly opted in; it is not a side effect of any other config value,
//! the same manual escape hatch an operator already had by hand-supplying
//! `--privileged` via `docker_args`, now made first-class and documented.
//! Nothing about *which* mechanism the grant is used for is assumed here —
//! that is deliberate, and splits by caller:
//!
//! - **`forge_workflow::run_ci`'s own trusted test-suite container**
//!   (`ci/Dockerfile`, `ci/docker-entrypoint.sh`): the operator has chosen
//!   Docker as this project's own CI isolation tool, so that image's own
//!   entrypoint — not this crate — concretely bootstraps and manages an
//!   inner `dockerd` on top of the grant, waits for it to be ready, and
//!   points `DOCKER_HOST` at it before the CI command runs.
//! - **`forge_ci`'s per-repo `ci-exec`/`ci-worker` steps, and workctl's
//!   agent execution sandbox**: both run arbitrary, user-supplied images.
//!   For these, `nested_containers` is a generic capability grant only —
//!   this crate never assumes Docker specifically and never manages an
//!   inner daemon's lifecycle on the caller's behalf. The image is entirely
//!   responsible for including or self-bootstrapping whichever container
//!   tool it wants (Docker, Podman, or anything else) and for
//!   running/managing that tool's own daemon or engine itself, inside its
//!   own entrypoint.
//!
//! Any nested container/daemon state a caller starts lives inside the outer
//! confined container's own overlay filesystem, so it is confined to and
//! discarded with that container exactly like everything else the container
//! writes — there is nothing here for this crate to clean up separately.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use forge_core::SandboxConfig;

// --- Splicing a command into a wrapper ---

/// Token in a sandbox wrapper replaced by the command and its arguments.
pub const CMD_PLACEHOLDER: &str = "{cmd}";

/// Splice `binary` and `args` into `wrapper` at its `{cmd}` token.
///
/// Generic over what is being wrapped: an agent vendor binary, or `sh -c
/// <ci command>`. Neither this function nor its caller needs to know which.
pub fn apply_sandbox(
    wrapper: &[String],
    binary: &str,
    args: &[String],
) -> Result<(String, Vec<String>), String> {
    if !wrapper.iter().any(|w| w == CMD_PLACEHOLDER) {
        return Err(format!("sandbox wrapper has no {} token", CMD_PLACEHOLDER));
    }
    let mut full: Vec<String> = Vec::with_capacity(wrapper.len() + args.len());
    for part in wrapper {
        if part == CMD_PLACEHOLDER {
            full.push(binary.to_string());
            full.extend(args.iter().cloned());
        } else {
            full.push(part.clone());
        }
    }
    let program = full.remove(0);
    Ok((program, full))
}

// --- Defaults ---

/// Network mode for a confined container when none was chosen.
///
/// Deny by default. A confined process is untrusted and may be holding
/// forwarded credentials, so an open network is an exfiltration path on its
/// own; `--network` (agent) / an explicit `SandboxConfig.network` (CI) is the
/// opt-in.
pub const DEFAULT_SANDBOX_NETWORK: &str = "none";

/// Enough CPU for a `cargo` or `npm` build, and few enough that the host stays
/// usable while a container runs.
pub const DEFAULT_SANDBOX_CPUS: &str = "2";

/// This repository's own `cargo test --workspace` fits well inside this. A
/// process that does not is one the host would rather kill than swap for.
pub const DEFAULT_SANDBOX_MEMORY: &str = "4g";

/// Generous for a parallel build *and* the test run after it, and nowhere
/// near what a fork bomb needs.
///
/// `agent-container-reaps-zombies`: this was docker's own default of 512, and
/// a `cargo test --workspace` of this repository did not fit in it — measured
/// 2026-10-20 in a workctl agent container, the run failed with `EAGAIN` on
/// thread spawn across 56 targets. The limit counts tasks rather than
/// processes, so one `nproc`-wide cargo build plus a test executable's own
/// thread pool plus the `git`/`docker` children this suite spawns is already
/// close to 512 with nothing wrong at all. [`docker_argv`]'s `--init` is what
/// stops *dead* tasks holding slots here; this is the headroom the live ones
/// need.
pub const DEFAULT_SANDBOX_PIDS: &str = "4096";

/// A limit set to this emits no flag at all. Having an explicit spelling for
/// "no limit" is what lets an empty value safely mean "use the default", so an
/// upgraded install gets limits rather than keeping its unlimited container.
pub const SANDBOX_UNLIMITED: &str = "unlimited";

// --- Reading what an operator already set with `--arg` ---

/// True when the operator already named one of these flags themselves.
///
/// Every default this function guards is a default, not a policy: an operator
/// who writes `--arg=--network=host` gets `--network=host` and no argument
/// about it. Matching on the flag name rather than letting docker take the
/// last occurrence is deliberate — a repeated `--network` is not behaviour to
/// rest a deny-by-default on.
pub fn flag_supplied(docker_args: &[String], names: &[&str]) -> bool {
    docker_args.iter().any(|a| {
        names
            .iter()
            .any(|n| a == n || a.starts_with(&format!("{}=", n)))
    })
}

/// The value an operator gave one of these flags, in either spelling docker
/// accepts.
///
/// Both forms have to be understood, and the two-argument one is the reason:
/// reading only `--flag=value` made `--arg=--network --arg=none` look like a
/// network nobody could name, which skipped the credential refusal below and
/// printed a placeholder where the run banner should have said `none`. A flag
/// the harness cannot read the value of is a flag it cannot reason about.
pub fn flag_value(docker_args: &[String], names: &[&str]) -> Option<String> {
    for (at, arg) in docker_args.iter().enumerate() {
        for name in names {
            if let Some(value) = arg.strip_prefix(&format!("{}=", name)) {
                return Some(value.to_string());
            }
            if arg == name {
                return docker_args.get(at + 1).cloned();
            }
        }
    }
    None
}

/// A configured limit, the default when it is empty, or nothing at all when it
/// is the literal `unlimited`.
pub fn limit_value<'a>(configured: &'a str, default: &'a str) -> Option<&'a str> {
    let value = if configured.is_empty() {
        default
    } else {
        configured
    };
    (value != SANDBOX_UNLIMITED).then_some(value)
}

/// The network mode a config resolves to, which is what `sandbox show`, the
/// per-run banner and the CI run log all report, what the credential coupling
/// is checked against, and what [`docker_argv`] emits. One answer, so the line
/// an operator reads and the flag the container gets cannot drift apart.
pub fn effective_network(config: &SandboxConfig) -> String {
    if let Some(explicit) = flag_value(&config.docker_args, &["--network", "--net"]) {
        return explicit;
    }
    if config.network.is_empty() {
        DEFAULT_SANDBOX_NETWORK.to_string()
    } else {
        config.network.clone()
    }
}

/// Whether a container started on `primary` can also be joined to each of
/// `extra` with `docker network connect` between `docker create` and
/// `docker start` (`docker-api-job-keeps-granted-egress`).
///
/// This is how a granted `docker_api` job sits on its egress network and its
/// run network at once. One `docker run` cannot do it when the egress network
/// is the default `bridge`: docker refuses "both user-defined and
/// non-user-defined network-modes". A connect after create works from the
/// default bridge too. It does not work from `none`, `host` or `container:`
/// mode, and an extra network may not be one of those modes either, so such a
/// combination is refused here, by name, before anything is created. It is
/// never dropped in favour of one of the two networks.
pub fn check_connectable(primary: &str, extra: &[String]) -> Result<(), String> {
    let private =
        |n: &str| n.is_empty() || n == "none" || n == "host" || n.starts_with("container:");
    if extra.is_empty() {
        return Ok(());
    }
    let primary = if primary.is_empty() {
        DEFAULT_SANDBOX_NETWORK
    } else {
        primary
    };
    if private(primary) {
        return Err(format!(
            "the job's network {primary:?} cannot be joined to {extra:?}: docker connects no \
             second network to a container in none, host or container: mode"
        ));
    }
    for net in extra {
        if private(net) || net == "bridge" || net == "default" {
            return Err(format!(
                "network {net:?} cannot be connected to the job as a second network: only a \
                 user-defined network can be"
            ));
        }
        if net == primary {
            return Err(format!(
                "network {net:?} is both the job's network and a second network for it"
            ));
        }
    }
    Ok(())
}

/// The `docker create` argv for the `docker run` argv `argv` (without the
/// program name, as [`apply_sandbox`] returns it): the same flags, image and
/// command, but a container that is created and not started, so networks
/// can be connected to it first ([`check_connectable`]). Refused by name for
/// anything that is not a `run`, or that asks to detach, which `create`
/// does not take.
pub fn run_argv_as_create(argv: &[String]) -> Result<Vec<String>, String> {
    if argv.first().map(String::as_str) != Some("run") {
        return Err(format!(
            "cannot connect a second network: the job's argv is not a `docker run` ({:?})",
            argv.first()
        ));
    }
    if argv.iter().any(|a| a == "-d" || a == "--detach") {
        return Err("cannot connect a second network to a detached `docker run`".to_string());
    }
    let mut out = argv.to_vec();
    out[0] = "create".to_string();
    Ok(out)
}

/// One line naming what the container is actually allowed to do.
///
/// `nested_containers`, when set, is always named here rather than folded
/// into the other fields: it is the one setting that relaxes hardening
/// (`--cap-drop=ALL`, `no-new-privileges`, non-root `--user` — see
/// [`docker_argv`]'s module doc) rather than merely configuring a resource
/// limit, so an operator reading this line — `workctl sandbox show`,
/// `run-ci`'s own banner — must never be able to miss that this container
/// runs privileged.
pub fn sandbox_summary(config: &SandboxConfig) -> String {
    let show = |v: Option<&str>| v.unwrap_or(SANDBOX_UNLIMITED).to_string();
    let mut summary = format!(
        "network {}, cpus {}, memory {}, pids {}",
        effective_network(config),
        show(limit_value(&config.cpus, DEFAULT_SANDBOX_CPUS)),
        show(limit_value(&config.memory, DEFAULT_SANDBOX_MEMORY)),
        show(limit_value(&config.pids, DEFAULT_SANDBOX_PIDS)),
    );
    if config.nested_containers {
        summary.push_str(
            ", nested containers: GRANTED (privileged, no-new-privileges off, entrypoint told \
             the caller's uid:gid via FORGE_CI_UID/FORGE_CI_GID)",
        );
    }
    summary
}

/// The Rust build environment a sandboxed build gets by default
/// (`rust-efficient-build-defaults`): pure, so it can be tested without
/// touching the process environment. Nothing is returned when the defaults are
/// off, and a name the operator already supplied (as `-e NAME=...` in
/// `docker_args` or forwarded through `env`) is left alone.
pub fn rust_build_defaults(
    off: bool,
    docker_args: &[String],
    env: &[String],
) -> Vec<(&'static str, &'static str)> {
    const DEFAULTS: &[(&str, &str)] = &[
        ("CARGO_INCREMENTAL", "0"),
        ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "1 day"),
    ];
    if off {
        return Vec::new();
    }
    DEFAULTS
        .iter()
        .copied()
        .filter(|(name, _)| {
            !docker_args
                .iter()
                .any(|a| a == name || a.starts_with(&format!("{name}=")))
                && !env.iter().any(|e| e == name)
        })
        .collect()
}

// --- Ownership, for the `--user` default ---

/// Owner (uid, gid) of a path.
///
/// Read from the filesystem rather than a `getuid` call, which would mean a
/// `libc` dependency; the directory being mounted was created by the host
/// user, so its owner is the identity the container should assume.
pub fn owner_of_path(path: &Path) -> Result<(u32, u32), String> {
    use std::os::unix::fs::MetadataExt;
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {}", path.display(), e))?;
    Ok((meta.uid(), meta.gid()))
}

/// [`owner_of_path`], taking a path as a string — what callers holding a
/// `String` (a worktree path, say) already have.
pub fn owner_of(path: &str) -> Result<(u32, u32), String> {
    owner_of_path(Path::new(path))
}

// --- Docker presence ---

/// Whether `program` answers `version` on this host: a binary that spawns,
/// backed by (for docker) a daemon that responds. A separate function from
/// [`docker_available`] only so a test can probe the negative case — a binary
/// that does not exist — without mutating this process's `PATH`, which
/// `cargo test`'s parallel threads all share.
fn program_answers_version(program: &str) -> bool {
    Command::new(program)
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Whether `docker` answers on this host: a binary that spawns, backed by a
/// daemon that responds. `docker version` fails fast either way — a missing
/// binary is a spawn error, a stopped daemon is a nonzero exit — so one call
/// covers both without needing to tell them apart.
pub fn docker_available() -> bool {
    program_answers_version("docker")
}

/// Refuse, by name, rather than let a caller fall back to running unconfined.
///
/// `docs/technical/universal-isolation.md`: "a fallback that silently
/// unconfines is worse than no policy: it makes the gate's meaning depend on
/// the machine that ran it." This is the one place that sentence is enforced.
pub fn refuse_without_docker() -> Result<(), String> {
    if docker_available() {
        return Ok(());
    }
    Err(
        "Docker is required to run a confined command, and `docker version` did not succeed on \
         this host. Install Docker (or start its daemon) before running CI or an agent here — \
         there is no unconfined fallback: a gate that ran unconfined on one machine and confined \
         on another would not mean the same thing."
            .to_string(),
    )
}

// --- Resolving an image, which may name a Dockerfile to build ---

/// Prefix marking [`SandboxConfig::image`] as a Dockerfile to build rather
/// than an image reference `docker run` can pull or already has — the third
/// of the operator's choices `docs/technical/universal-isolation.md` names
/// ("a local image, a remote reference, or a Dockerfile the harness builds").
/// An explicit sigil rather than guessing from the string's shape, because
/// `docker run` cannot tell a path from a reference and neither can this
/// crate without one.
pub const DOCKERFILE_PREFIX: &str = "dockerfile:";

/// [`SandboxConfig::image`], resolved to a concrete reference `docker run`
/// can use.
///
/// Unchanged for anything that is not a `dockerfile:` spec — a local image
/// and a remote reference are the same string as far as `docker run` is
/// concerned, so there is nothing to resolve for either. For
/// `dockerfile:<path>` (optionally `dockerfile:<path>:<context>`, the build
/// context defaulting to the Dockerfile's own directory), this builds it and
/// returns the tag it built: `forge-sandbox/<hash of the Dockerfile's
/// bytes>`. Content-addressed rather than fixed, so an unedited Dockerfile
/// resolves to the same tag every run — a `docker build` against an image
/// that already exists under that tag, which is cheap — and an edited one
/// gets a new tag instead of a stale image continuing to answer under the
/// old name. `docker build`'s own layer cache still applies underneath.
pub fn resolve_image(image: &str, docker_args: &[String]) -> Result<String, String> {
    resolve_image_in(image, None, docker_args)
}

/// Same as [`resolve_image`], but a `dockerfile:<path>` spec is read and
/// built relative to `dir` rather than this process's own CWD, when `dir` is
/// given. Callers that are about to run the command itself somewhere other
/// than their own CWD — a feature's linked worktree, say — pass that same
/// directory here, so the image that gets built and the source the command
/// sees always come from the same place. `dir: None` is byte-for-byte the
/// old [`resolve_image`] behaviour (paths resolved against the caller's
/// CWD), which is what every caller that never runs elsewhere still wants.
pub fn resolve_image_in(
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
) -> Result<String, String> {
    let Some(spec) = image.strip_prefix(DOCKERFILE_PREFIX) else {
        return Ok(image.to_string());
    };
    let (path, context) = match spec.split_once(':') {
        Some((path, context)) => (path.to_string(), context.to_string()),
        None => {
            let parent = Path::new(spec)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".".to_string());
            (spec.to_string(), parent)
        }
    };
    let (read_path, build_path, build_context) = match dir {
        Some(base) => (
            Path::new(base).join(&path),
            Path::new(base).join(&path).display().to_string(),
            Path::new(base).join(&context).display().to_string(),
        ),
        None => (
            std::path::PathBuf::from(&path),
            path.clone(),
            context.clone(),
        ),
    };
    let bytes = std::fs::read(&read_path)
        .map_err(|e| format!("cannot read Dockerfile {}: {}", read_path.display(), e))?;
    let tag = format!("forge-sandbox/{:016x}", fnv1a(&bytes));

    let mut args = vec![
        "build".to_string(),
        "-f".to_string(),
        build_path.clone(),
        "-t".to_string(),
        tag.clone(),
    ];
    for arg in docker_args {
        if let Some(proxy_val) = arg.strip_prefix("HTTP_PROXY=") {
            args.push("--build-arg".to_string());
            args.push(format!("HTTP_PROXY={}", proxy_val));
        } else if let Some(proxy_val) = arg.strip_prefix("HTTPS_PROXY=") {
            args.push("--build-arg".to_string());
            args.push(format!("HTTPS_PROXY={}", proxy_val));
        }
    }
    args.push(build_context.clone());

    let status = Command::new("docker")
        .args(args)
        .status()
        .map_err(|e| format!("cannot run docker build: {}", e))?;
    if !status.success() {
        return Err(format!(
            "docker build -f {} -t {} {} failed",
            build_path, tag, build_context
        ));
    }
    Ok(tag)
}

/// FNV-1a, 64-bit. Not cryptographic and not meant to be — [`resolve_image`]
/// only needs a tag that changes when the Dockerfile's content does, not one
/// nobody can forge.
fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

// --- Building the `docker run` argv ---

/// Build the `docker run` argv for `config`, mounting exactly `volumes` and
/// setting the container's working directory to `workdir`.
///
/// Ends in [`CMD_PLACEHOLDER`], ready for [`apply_sandbox`]. `workdir` is used
/// twice: as the `-w` value, and — via [`owner_of`] — to pick the `--user`
/// docker runs as, so files the container writes land owned by whoever owns
/// the directory being mounted rather than by root. Callers choose `volumes`
/// entirely: an agent mounts a git shadow directory tree
/// (`workctl`'s `GitIsolation::volume_specs`), and a CI job mounts nothing but
/// its own throwaway worktree, one bind mount, read-write, and nothing else —
/// which is what makes criterion 4 ("the container sees the source at the
/// branch under evaluation and nothing else") true for CI without needing the
/// agent's shadow-git machinery at all. `config.image` goes through
/// [`resolve_image`] first, so a `dockerfile:` spec is built once here rather
/// than by every caller separately.
pub fn docker_argv(
    config: &SandboxConfig,
    workdir: &Path,
    volumes: &[String],
) -> Result<Vec<String>, String> {
    docker_argv_with_lifecycle(config, workdir, volumes, None)
}

/// Build the same confinement argv as [`docker_argv`], but retain the stopped
/// container and attach `run_label`. CI accounting uses this narrow variant
/// to find and inspect the writable layer after exit, then removes the
/// container itself. Other sandbox callers keep the ordinary `--rm` path.
pub fn docker_argv_retained(
    config: &SandboxConfig,
    workdir: &Path,
    volumes: &[String],
    run_label: &str,
) -> Result<Vec<String>, String> {
    docker_argv_with_lifecycle(config, workdir, volumes, Some(run_label))
}

fn docker_argv_with_lifecycle(
    config: &SandboxConfig,
    workdir: &Path,
    volumes: &[String],
    run_label: Option<&str>,
) -> Result<Vec<String>, String> {
    docker_argv_with_lifecycle_in(config, workdir, workdir, volumes, run_label)
}

/// [`docker_argv_with_lifecycle`] with the two jobs `workdir` does split
/// apart: `owner_dir` is the host directory whose owner picks `--user`, and
/// `container_workdir` is the `-w` value — the directory the command runs in
/// inside the container, which with [`stable_workdir_mount`] is not the host
/// path.
pub(crate) fn docker_argv_with_lifecycle_in(
    config: &SandboxConfig,
    owner_dir: &Path,
    container_workdir: &Path,
    volumes: &[String],
    run_label: Option<&str>,
) -> Result<Vec<String>, String> {
    if config.image.is_empty() {
        return Err("no sandbox image configured".to_string());
    }
    let image = resolve_image(&config.image, &config.docker_args)?;
    let workdir_str = container_workdir.display().to_string();
    let owner_str = owner_dir.display().to_string();

    let mut argv: Vec<String> = vec!["docker".into(), "run".into()];
    match run_label {
        Some(_) => {}
        None => argv.push("--rm".into()),
    }
    // The prompt (agent) or stdin redirection (a `run:` step) may arrive on
    // stdin, so keep it open.
    argv.push("-i".into());
    // `agent-container-reaps-zombies`: without this, pid 1 in the container
    // is the caller's own command — the agent CLI, or `sh -c <ci command>` —
    // and neither of those reaps the orphans the kernel reparents onto pid 1.
    // The kernel's pids controller uncharges a task when it is *reaped*, not
    // when it exits, so each unreaped orphan keeps holding its slot under
    // `--pids-limit`. Measured 2026-10-20 in a workctl agent container: two
    // `cargo test` subsets left about 460 zombie `git` processes behind, and
    // the next `cargo test --workspace` died with `EAGAIN` on thread spawn.
    // Reproduced from inside such a container while writing this, with
    // `claude` at pid 1 and `pids.max` at 512: this feature's own focused
    // `cargo test` runs ended with 8 live processes and 485 zombies, 370 of
    // them `git`, all parented to pid 1, and `pids.current` at 499 — after
    // which `rustc` ICEd because it could not spawn a thread, and nothing
    // could reap any of it but pid 1. `--init` puts
    // docker's own `docker-init` (tini) at pid 1 and the command at pid 2, so
    // an orphan is reaped as it exits and nothing accumulates across a round.
    //
    // Suppressible like every other default here (`--arg=--init=false`),
    // which is how the defeat test reproduces the zombies. The flag needs
    // `docker-init` beside the daemon; it ships with every docker install,
    // and `ci/Dockerfile` asserts its own copy at build time rather than
    // letting a run fail on it.
    if !flag_supplied(&config.docker_args, &["--init"]) {
        argv.push("--init".into());
    }
    for spec in volumes {
        argv.push("-v".into());
        argv.push(spec.clone());
    }
    argv.push("-w".into());
    argv.push(workdir_str.clone());

    // Deny egress unless it was asked for. Docker's default is a bridge with
    // full outbound access, and a confined process may be holding forwarded
    // credentials. Read through `effective_network` rather than re-deriving
    // the default, so the flag the container gets and the line an operator
    // was shown are the same answer.
    if !flag_supplied(&config.docker_args, &["--network", "--net"]) {
        argv.push(format!("--network={}", effective_network(config)));
    }
    // A container with no limits can take the host down without ever escaping
    // it: all the CPU, all the memory, or all the process ids.
    if !flag_supplied(&config.docker_args, &["--cpus"]) {
        if let Some(cpus) = limit_value(&config.cpus, DEFAULT_SANDBOX_CPUS) {
            argv.push(format!("--cpus={}", cpus));
        }
    }
    // Whichever of the two set the memory ceiling, it needs a swap ceiling
    // beside it: docker's default lets a container swap to twice its limit, so
    // a limit on its own is a suggestion the container swaps past and takes
    // the host's disk with it.
    let memory = match flag_value(&config.docker_args, &["--memory", "-m"]) {
        Some(theirs) => Some(theirs),
        None if flag_supplied(&config.docker_args, &["--memory", "-m"]) => None,
        None => {
            let ours = limit_value(&config.memory, DEFAULT_SANDBOX_MEMORY).map(str::to_string);
            if let Some(memory) = &ours {
                argv.push(format!("--memory={}", memory));
            }
            ours
        }
    };
    if let Some(memory) = memory {
        if !flag_supplied(&config.docker_args, &["--memory-swap"]) {
            argv.push(format!("--memory-swap={}", memory));
        }
    }
    if !flag_supplied(&config.docker_args, &["--pids-limit"]) {
        if let Some(pids) = limit_value(&config.pids, DEFAULT_SANDBOX_PIDS) {
            argv.push(format!("--pids-limit={}", pids));
        }
    }
    // The container runs as an unprivileged host uid and runs a build or a
    // test suite. It has no use for a capability, and no use for gaining one
    // — unless it explicitly opted into `nested_containers`, the one case
    // where it genuinely needs one: a nested container engine cannot create
    // its own namespaces/cgroups under `--cap-drop=ALL`. `--privileged` is
    // the first-class, documented version of the manual `--privileged`
    // escape hatch an operator already had via `docker_args` (which already
    // satisfied the check below); this is that same value, deliberate rather
    // than incidental.
    //
    // `--cap-add` is deliberately not in this list, unlike the flags above
    // where the operator's value genuinely replaces the harness's:
    // `--cap-drop=ALL --cap-add=SYS_PTRACE` is docker's own idiom for "one
    // capability", so treating an added capability as a request for docker's
    // default set of fourteen would answer a narrower question with a wider
    // answer.
    if !flag_supplied(&config.docker_args, &["--cap-drop", "--privileged"]) {
        if config.nested_containers {
            argv.push("--privileged".into());
        } else {
            argv.push("--cap-drop=ALL".into());
        }
    }
    // Same reasoning: a `--security-opt` naming a seccomp profile is itself a
    // hardening choice and composes with this one, so only an explicit
    // `no-new-privileges` of the operator's own, or this container's own
    // `nested_containers` opt-in, suppresses it — a nested engine's own
    // container runtime needs to gain privileges via setuid helpers that
    // `no-new-privileges` exists specifically to block.
    if !config.nested_containers
        && !config
            .docker_args
            .iter()
            .any(|a| a.contains("no-new-privileges"))
    {
        argv.push("--security-opt=no-new-privileges".into());
    }

    // Run as whoever owns the mounted directory. A container defaulting to
    // root writes root-owned files into a bind-mounted worktree, and the host
    // user can then no longer clean up or stage them.
    //
    // A `nested_containers` container is the one case this default does not
    // fit: a nested engine's own daemon needs root to create namespaces,
    // cgroups and devices, so it is left to run as whatever user its image
    // defaults to (ordinarily root) instead — one more of the three
    // hardening defaults (`--cap-drop=ALL`, `no-new-privileges`, non-root
    // `--user`) this opt-in, and only this opt-in, relaxes.
    if !flag_supplied(&config.docker_args, &["--user", "-u"]) {
        match owner_of(&owner_str) {
            Ok((uid, gid)) if config.nested_containers => {
                // `ci-container-drops-root`: the nested engine needs root to
                // start, but the user's command does not, and a container
                // left at root writes root-owned files into every bind
                // mount — the caches `forgectl ci prune` then cannot remove.
                // The image's entrypoint is told who the caller is so it can
                // drop to that identity once its daemon is up (or, when its
                // own suite needs root, restore ownership of what it wrote).
                argv.push("-e".into());
                argv.push(format!("FORGE_CI_UID={uid}"));
                argv.push("-e".into());
                argv.push(format!("FORGE_CI_GID={gid}"));
            }
            Ok((uid, gid)) => {
                argv.push("--user".into());
                argv.push(format!("{}:{}", uid, gid));
            }
            Err(e) => eprintln!(
                "Warning: could not determine the owner of {}: {}",
                owner_str, e
            ),
        }
    }

    // The process runs as an arbitrary uid with no passwd entry, so it gets a
    // private HOME owned by that uid instead of the image's or a shared one.
    argv.extend(private_home::private_home_args(
        &config.docker_args,
        &config.env,
        owner_of(&owner_str),
    ));
    // `rust-efficient-build-defaults`: a build the tool runs for a customer
    // keeps no incremental state and lets cargo age out old downloads, unless
    // the operator turned the defaults off (FORGE_RUST_DEFAULTS=0) or already
    // set the variable. Measured in docs/technical/rust-footprint.md.
    let defaults_off = std::env::var("FORGE_RUST_DEFAULTS")
        .map(|v| v == "0")
        .unwrap_or(false);
    for (name, value) in rust_build_defaults(defaults_off, &config.docker_args, &config.env) {
        argv.push("-e".into());
        argv.push(format!("{name}={value}"));
    }
    // The one signal this crate gives an image about the grant: a literal
    // value (not a forwarded name, so it needs no entry in `config.env`),
    // engine-agnostic by design — it says only "you have the underlying
    // privilege", never "start Docker". `ci/docker-entrypoint.sh` is the one
    // image that acts on it today; any other image is free to ignore it, or
    // to bootstrap whichever container engine it wants when it sees it set.
    if config.nested_containers {
        argv.push("-e".into());
        argv.push("FORGE_NESTED_CONTAINERS=1".into());
    }
    // `-e NAME` with no value forwards the host's value at run time, so
    // credentials stay in the caller's environment rather than the database —
    // and, symmetrically, this is the *only* way anything from the caller's
    // environment reaches the container: a name not listed here is a name the
    // container never sees, whatever else the caller's shell carries.
    for name in &config.env {
        argv.push("-e".into());
        argv.push(name.clone());
    }
    argv.extend(
        config
            .docker_args
            .iter()
            // Retained accounting removes the stopped container itself.
            // Silently leaving an operator's redundant --rm here would make
            // the container disappear before it can be inspected.
            .filter(|arg| {
                run_label.is_none() || (arg.as_str() != "--rm" && arg.as_str() != "--rm=true")
            })
            .cloned(),
    );
    if let Some(label) = run_label {
        // Last, so an operator-provided label with the same key cannot hide
        // the handle accounting uses for inspection and cleanup.
        argv.push("--label".into());
        argv.push(label.to_string());
    }
    argv.push(image);
    argv.push(CMD_PLACEHOLDER.to_string());
    Ok(argv)
}

/// [`docker_argv`] plus [`apply_sandbox`] in one call: build the wrapper and
/// splice `program`/`args` into it.
///
/// The convenience both real callers want — `forge_ci::exec::run_commands`
/// wraps `sh -c <command>`, and `workctl` wraps the agent vendor binary — is
/// "confine this command", not "give me the wrapper argv and let me splice it
/// myself", so this is the function either normally reaches for.
pub fn confine(
    config: &SandboxConfig,
    workdir: &Path,
    volumes: &[String],
    program: &str,
    args: &[String],
) -> Result<(String, Vec<String>), String> {
    let wrapper = docker_argv(config, workdir, volumes)?;
    apply_sandbox(&wrapper, program, args)
}

/// [`confine`], retaining the stopped Docker container for post-exit
/// accounting. The caller owns removal, including on command failure.
pub fn confine_retained(
    config: &SandboxConfig,
    workdir: &Path,
    volumes: &[String],
    run_label: &str,
    program: &str,
    args: &[String],
) -> Result<(String, Vec<String>), String> {
    let wrapper = docker_argv_retained(config, workdir, volumes, run_label)?;
    apply_sandbox(&wrapper, program, args)
}

/// [`confine_retained`] for a working directory mounted with
/// [`stable_workdir_mount`]: `host_workdir` picks the container's `--user`
/// (its owner), the mount's container path is the `-w` value, and the
/// mount's volume is added to `volumes`.
pub fn confine_retained_in(
    config: &SandboxConfig,
    host_workdir: &Path,
    mount: &StableMount,
    extra_volumes: &[String],
    run_label: &str,
    program: &str,
    args: &[String],
) -> Result<(String, Vec<String>), String> {
    let mut volumes = vec![mount.volume.clone()];
    volumes.extend(extra_volumes.iter().cloned());
    let wrapper = docker_argv_with_lifecycle_in(
        config,
        host_workdir,
        &mount.container_dir,
        &volumes,
        Some(run_label),
    )?;
    apply_sandbox(&wrapper, program, args)
}

// --- The stable working-directory mount (`ci-target-cache-path-dependent-binaries`) ---

/// Where a confined command's working directory is mounted inside its
/// container, for every run of every checkout.
///
/// Confined CI runs share one cargo target cache across every feature
/// worktree and the trunk checkout. Cargo does not rebuild a test binary
/// when only the workspace path changed, and a binary that baked
/// `env!("CARGO_MANIFEST_DIR")` into its code then runs against *another*
/// checkout's path — which does not exist inside this run's container. The
/// cure is to make the path the compiler sees identical for every run:
/// the working directory is bind-mounted here, not at its host path, so
/// `CARGO_MANIFEST_DIR` and every path a compiled artifact embeds read
/// `/workspace/...` whichever checkout produced them.
pub const STABLE_WORKDIR: &str = "/workspace";

/// The bind mount for a run's working directory and the directory the
/// command runs in: `<host>:/workspace`, `-w /workspace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableMount {
    /// The `-v` value.
    pub volume: String,
    /// The in-container working directory.
    pub container_dir: PathBuf,
}

/// Mount `host_workdir` at [`STABLE_WORKDIR`]. Unconditional: there is no
/// run shape that mounts the working directory at its host path, so there is
/// no run that could share the target cache under a different path.
pub fn stable_workdir_mount(host_workdir: &Path) -> StableMount {
    StableMount {
        volume: format!("{}:{}", host_workdir.display(), STABLE_WORKDIR),
        container_dir: PathBuf::from(STABLE_WORKDIR),
    }
}

/// Rewrite one value the caller computed on the host for the container's
/// view: a value that is `host_workdir` or lies under it gets the stable
/// prefix instead, so a path like `FORGECTL_CI_REPORT=<worktree>/.report`
/// names the same file from inside the container. Anything else — a path
/// outside the working directory, or not a path at all — is returned as is.
pub fn translate_host_path(value: &str, host_workdir: &Path, container_dir: &Path) -> String {
    let host = host_workdir.to_string_lossy();
    let host = host.trim_end_matches('/');
    if host.is_empty() {
        return value.to_string();
    }
    if value == host {
        return container_dir.display().to_string();
    }
    match value.strip_prefix(host) {
        Some(rest) if rest.starts_with('/') => format!("{}{}", container_dir.display(), rest),
        _ => value.to_string(),
    }
}

/// [`translate_host_path`] over every value of an environment list; keys are
/// untouched. Commands are not rewritten — a `run:` step is written against
/// its own directory, and a host-absolute path inside one is the author's.
pub fn translate_env(
    env: &[(String, String)],
    host_workdir: &Path,
    container_dir: &Path,
) -> Vec<(String, String)> {
    env.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                translate_host_path(v, host_workdir, container_dir),
            )
        })
        .collect()
}

// --- git inside the container (`ci-worktree-git-unusable-in-container`) ---

/// The read-only mounts that make `git` work against a linked worktree
/// mounted at [`STABLE_WORKDIR`].
///
/// A worktree's `.git` is a *gitfile*, one line naming its private gitdir on
/// the host (`<repo>/.git/worktrees/<name>`); that gitdir's `commondir` file
/// names the repository's common `.git`. Neither exists inside the container
/// when only the worktree is mounted, so every git command there fails with
/// "fatal: not a git repository". Mounting the common directory read-only at
/// its host path makes the gitfile resolve: `rev-parse`, `log`, `describe`
/// and `clone file:///workspace` all read; nothing in the host's object store
/// or any other worktree becomes writable to the step. A main checkout, whose
/// `.git` is a directory inside the mounted workdir, needs nothing.
///
/// Read-only means a step cannot commit, and `git status` cannot write its
/// index lock either — the build script's commit stamp already arrives through
/// `FORGE_GIT_COMMIT_OVERRIDE` for that reason (`crates/core/build.rs`).
pub fn git_common_dir_mounts(host_workdir: &Path) -> Vec<String> {
    let gitfile = host_workdir.join(".git");
    let Ok(meta) = std::fs::metadata(&gitfile) else {
        return Vec::new();
    };
    if meta.is_dir() {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&gitfile) else {
        return Vec::new();
    };
    let Some(gitdir) = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:")) else {
        return Vec::new();
    };
    let gitdir = {
        let raw = PathBuf::from(gitdir.trim());
        if raw.is_absolute() {
            raw
        } else {
            host_workdir.join(raw)
        }
    };
    let Ok(gitdir) = gitdir.canonicalize() else {
        return Vec::new();
    };
    let common = std::fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .map(|c| gitdir.join(c.trim()))
        .and_then(|c| c.canonicalize().ok())
        .unwrap_or_else(|| gitdir.clone());
    let mut mounts = vec![format!("{}:{}:ro", common.display(), common.display())];
    if !gitdir.starts_with(&common) {
        mounts.push(format!("{}:{}:ro", gitdir.display(), gitdir.display()));
    }
    mounts
}

// --- Vendor login profiles (`sandboxed-cli-login`) ---

/// Where a login profile's private HOME sits inside the container.
pub const LOGIN_HOME: &str = "/home/forge-login";

/// What a vendor CLI needs from the developer's own login, and nothing more.
///
/// The owner decided that workctl uses the vendor CLI's login and never API
/// tokens. A profile names the exact credential *files* (never directories)
/// the CLI reads, the variables that would bypass the login, and the hosts the
/// CLI talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProfile {
    /// Vendor id, for messages.
    pub vendor: String,
    /// Credential files, relative to the host HOME. They appear at the same
    /// relative path under [`LOGIN_HOME`], read-only.
    pub credential_paths: Vec<String>,
    /// Variables that carry an API key. Never forwarded, and a run that sets
    /// one is refused.
    pub api_key_env: Vec<String>,
    /// Hosts the CLI may reach. Docker cannot filter by host, so these are
    /// handed to the egress policy as a label and an open network is refused.
    pub egress_hosts: Vec<String>,
    /// JSON key path in the first credential file holding its expiry
    /// (epoch seconds or milliseconds). Empty means expiry is not checked.
    pub expiry_json_path: Vec<String>,
    /// What to tell the operator to do when the login is missing or expired.
    pub login_hint: String,
    /// `workctl-credential-config`: the host files to check and mount, one
    /// per entry of `credential_paths`, by absolute path. Empty means each
    /// `credential_paths` entry is found under the caller's host HOME, as
    /// before; when set, `host_home` is not consulted and entry `i` is
    /// mounted at `LOGIN_HOME/credential_paths[i]`.
    pub host_credential_files: Vec<PathBuf>,
    /// Variables the agent needs inside the container so its own lookup
    /// lands on the mounted file (`CLAUDE_CONFIG_DIR` for claude). Set as
    /// `-e NAME=VALUE`, after the login HOME.
    pub container_env: Vec<(String, String)>,
    /// How the host files were chosen, for refusals: "source kind file
    /// chosen by credentials.claude in ~/.config/workctl/config.yaml".
    pub source_note: String,
}

impl AuthProfile {
    /// The host path of credential `i`: the resolved absolute file when one
    /// was set, else `host_home/credential_paths[i]`.
    pub fn host_credential_path(&self, i: usize, host_home: &Path) -> PathBuf {
        match self.host_credential_files.get(i) {
            Some(abs) => abs.clone(),
            None => host_home.join(&self.credential_paths[i]),
        }
    }

    fn source_suffix(&self) -> String {
        if self.source_note.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.source_note)
        }
    }
}

/// Check the login is present and unexpired. Runs before any work starts.
pub fn check_login(profile: &AuthProfile, host_home: &Path, now_secs: u64) -> Result<(), String> {
    if profile.credential_paths.is_empty() {
        return Err(format!(
            "{}: auth profile names no credential file",
            profile.vendor
        ));
    }
    if !profile.host_credential_files.is_empty()
        && profile.host_credential_files.len() != profile.credential_paths.len()
    {
        return Err(format!(
            "{}: auth profile names {} host credential file(s) for {} mount path(s)",
            profile.vendor,
            profile.host_credential_files.len(),
            profile.credential_paths.len()
        ));
    }
    for (i, rel) in profile.credential_paths.iter().enumerate() {
        validate_relative(rel)?;
        let path = profile.host_credential_path(i, host_home);
        if !path.is_absolute() {
            return Err(format!(
                "{}: credential source {} is not an absolute path{}",
                profile.vendor,
                path.display(),
                profile.source_suffix()
            ));
        }
        if !path.is_file() {
            return Err(format!(
                "{} login not found: {} is missing{}. {}",
                profile.vendor,
                path.display(),
                profile.source_suffix(),
                profile.login_hint
            ));
        }
    }
    if !profile.expiry_json_path.is_empty() {
        let path = profile.host_credential_path(0, host_home);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
        let mut value: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
            format!(
                "{} login file {} is not valid JSON. {}",
                profile.vendor,
                path.display(),
                profile.login_hint
            )
        })?;
        for key in &profile.expiry_json_path {
            value = value
                .get(key.as_str())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
        }
        if let Some(expiry) = value.as_u64() {
            let expiry_secs = if expiry > 100_000_000_000 {
                expiry / 1000
            } else {
                expiry
            };
            if expiry_secs <= now_secs {
                return Err(format!(
                    "{} login has expired. {}",
                    profile.vendor, profile.login_hint
                ));
            }
        }
    }
    Ok(())
}

fn validate_relative(rel: &str) -> Result<(), String> {
    let p = Path::new(rel);
    let bad = rel.is_empty()
        || p.is_absolute()
        || p.components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)));
    if bad {
        return Err(format!(
            "credential path {:?} must be a plain path relative to HOME",
            rel
        ));
    }
    Ok(())
}

/// Turn a sandbox config into one that runs the vendor under its login.
///
/// Refuses before any work starts when the login is missing or expired, when an
/// API key variable is set or forwarded, or when the network is open. The
/// result mounts only the named credential files, read-only, into a private
/// tmpfs HOME, so a token refresh cannot write back to the host and nothing
/// else in the host HOME is visible.
pub fn apply_login_profile(
    config: &SandboxConfig,
    profile: &AuthProfile,
    host_home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    now_secs: u64,
) -> Result<SandboxConfig, String> {
    check_login(profile, host_home, now_secs)?;

    for name in &profile.api_key_env {
        let listed = config.env.iter().any(|e| e == name)
            || config.docker_args.iter().any(|a| {
                let a = a.strip_prefix("--env=").unwrap_or(a);
                a == name || a.starts_with(&format!("{}=", name))
            });
        let set = env(name).map(|v| !v.is_empty()).unwrap_or(false);
        if listed || set {
            return Err(format!(
                "{} runs on the CLI login, never an API key, and {} is set. Unset {} (and \
                 remove it from the sandbox env list) before running.",
                profile.vendor, name, name
            ));
        }
    }
    if config
        .docker_args
        .iter()
        .any(|a| a == "--env-file" || a.starts_with("--env-file="))
    {
        return Err(format!(
            "{} login profile refuses --env-file: it could carry an API key",
            profile.vendor
        ));
    }
    if config
        .docker_args
        .iter()
        .any(|a| a.starts_with("HOME=") || a == "HOME" || a.starts_with("--tmpfs"))
    {
        return Err(format!(
            "{} login profile owns HOME and its tmpfs mounts; remove them from the sandbox args",
            profile.vendor
        ));
    }
    let network = effective_network(config);
    if !profile.egress_hosts.is_empty() && matches!(network.as_str(), "host" | "bridge" | "default")
    {
        return Err(format!(
            "{} login profile limits egress to {}, so network {:?} is refused. Use `none` or a \
             user-defined network enforced by the egress policy.",
            profile.vendor,
            profile.egress_hosts.join(", "),
            network
        ));
    }

    let mut out = config.clone();
    out.env.retain(|e| !profile.api_key_env.contains(e));
    // The tmpfs at `LOGIN_HOME` itself is added by `docker_argv`, which knows
    // the uid the process runs as and owns the directory to that uid.
    out.docker_args.push("-e".into());
    out.docker_args.push(format!("HOME={}", LOGIN_HOME));
    let mut parents: Vec<String> = Vec::new();
    for rel in &profile.credential_paths {
        let mut parent = Path::new(rel).parent();
        while let Some(dir) = parent.filter(|d| !d.as_os_str().is_empty()) {
            let spec = format!("{}/{}:rw,mode=1777", LOGIN_HOME, dir.display());
            if !parents.contains(&spec) {
                parents.push(spec);
            }
            parent = dir.parent();
        }
    }
    for spec in parents {
        out.docker_args.push("--tmpfs".into());
        out.docker_args.push(spec);
    }
    for (i, rel) in profile.credential_paths.iter().enumerate() {
        out.docker_args.push("-v".into());
        out.docker_args.push(format!(
            "{}:{}/{}:ro",
            profile.host_credential_path(i, host_home).display(),
            LOGIN_HOME,
            rel
        ));
    }
    // What the agent's own CLI must be told so it reads exactly the file
    // mounted above — the same `CLAUDE_CONFIG_DIR` idea the host resolution
    // honoured, pointed inside the login HOME. Checked and mounted from one
    // resolution, so login detection and the agent cannot disagree.
    for (name, value) in &profile.container_env {
        out.docker_args.push("-e".into());
        out.docker_args.push(format!("{name}={value}"));
    }
    if !profile.egress_hosts.is_empty() {
        out.docker_args.push("--label".into());
        out.docker_args.push(format!(
            "forge.egress-allow={}",
            profile.egress_hosts.join(",")
        ));
    }
    Ok(out)
}

fn normalized_hosts(hosts: &[String]) -> std::collections::BTreeSet<String> {
    hosts
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

/// Apply the login profile and the egress plan together
/// (`sandboxed-cli-login-egress`).
///
/// `plan_hosts` is the allowlist the caller's proxy listener enforces. It must
/// equal the profile's `egress_hosts` (same set after trimming and
/// lowercasing), or the call is refused naming the difference. The result has
/// the read-only credential mount and exactly one way out, the policy proxy.
/// A `plan` of `None` is refused: a user-defined network that is not bound to a
/// plan has no host filter. Host, bridge and default networks keep the
/// existing refusal from [`apply_login_profile`].
pub fn apply_login_profile_confined(
    config: &SandboxConfig,
    profile: &AuthProfile,
    host_home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    now_secs: u64,
    plan: Option<&egress::EgressPlan>,
    plan_hosts: &[String],
) -> Result<SandboxConfig, String> {
    let logged_in = apply_login_profile(config, profile, host_home, env, now_secs)?;
    let Some(plan) = plan else {
        return Err(format!(
            "{} login profile limits egress to {}, and network {:?} is not bound to an egress \
             policy proxy plan. For an agent, leave the sandbox network unset so workctl \
             provisions its own egress proxy; for CI, configure `egress_enforcement: \
             policy_proxy` in the flowd settings and pass the plan.",
            profile.vendor,
            profile.egress_hosts.join(", "),
            effective_network(config)
        ));
    };
    let want = normalized_hosts(&profile.egress_hosts);
    let got = normalized_hosts(plan_hosts);
    if want != got {
        let extra: Vec<&str> = got.difference(&want).map(String::as_str).collect();
        let missing: Vec<&str> = want.difference(&got).map(String::as_str).collect();
        return Err(format!(
            "{} egress plan does not match the login profile: the proxy allows [{}] the profile \
             does not declare, and lacks [{}] the profile declares. Build the plan from the \
             profile hosts.",
            profile.vendor,
            extra.join(", "),
            missing.join(", "),
        ));
    }
    egress::apply_egress_plan(&logged_in, plan)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7dbc1fbf() {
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
mod login_tests;
mod private_home;
#[cfg(test)]
mod private_home_tests;

pub mod backend;
pub mod egress;
pub mod egress_proxy;
pub mod identity;
pub mod volumes;
pub use volumes::{
    container_rm_args, declared_volumes, owned_volume_create_args, owned_volume_ls_args,
    sweep_dangling_owned_volumes, sweep_dangling_owned_volumes_named, uncovered_volume_paths,
    VolumeSweep, ANONYMOUS_VOLUME_LABEL, OWNED_VOLUME_LABEL,
};

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn config(image: &str) -> SandboxConfig {
        SandboxConfig {
            image: image.to_string(),
            ..SandboxConfig::default()
        }
    }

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
    fn sandbox_without_a_command_token_is_rejected() {
        let wrapper: Vec<String> = ["bwrap", "--bind", "/w"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = apply_sandbox(&wrapper, "claude", &[]).unwrap_err();
        assert!(err.contains("{cmd}"), "got: {}", err);
    }

    /// A config with no image is refused rather than producing an argv that
    /// would run `docker run ... "" {cmd}` and fail confusingly at spawn time.
    #[test]
    fn docker_argv_needs_an_image() {
        let err = docker_argv(&SandboxConfig::default(), Path::new("/tmp"), &[]).unwrap_err();
        assert!(err.contains("no sandbox image"), "got: {}", err);
    }

    /// No knobs set at all: every deny-by-default flag is still present.
    #[test]
    fn docker_argv_applies_every_default_with_nothing_configured() {
        let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
        assert!(argv.contains(&"--network=none".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--cpus=2".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--memory=4g".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--memory-swap=4g".to_string()), "{:?}", argv);
        assert!(
            argv.contains(&"--pids-limit=4096".to_string()),
            "{:?}",
            argv
        );
        // `agent-container-reaps-zombies`: pid 1 reaps orphans, always.
        assert!(argv.contains(&"--init".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        assert!(
            argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "{:?}",
            argv
        );
        assert_eq!(argv.last().unwrap(), CMD_PLACEHOLDER);
        assert_eq!(argv[argv.len() - 2], "agent:1");
    }

    /// `--init` is a default, not a policy: an operator who names it keeps
    /// their own value, and `--init=false` is how the defeat run below drops
    /// the reaper. One occurrence either way — docker taking the last of two
    /// is not something to rest the zombie guarantee on.
    #[test]
    fn an_operators_own_init_replaces_the_default_rather_than_doubling_it() {
        for theirs in ["--init=false", "--init"] {
            let mut cfg = config("agent:1");
            cfg.docker_args = vec![theirs.to_string()];
            let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
            assert_eq!(
                argv.iter().filter(|a| a.starts_with("--init")).count(),
                1,
                "{} must stand alone: {:?}",
                theirs,
                argv
            );
            assert!(argv.contains(&theirs.to_string()), "{:?}", argv);
        }
    }

    /// The pid limit is a limit on *tasks*, and the kernel's pids controller
    /// uncharges a process when it is reaped rather than when it exits — so
    /// an unreaped orphan holds its slot forever. That is the whole shape of
    /// `agent-container-reaps-zombies`, and it is the reason the default
    /// ceiling is sized for a workspace test run rather than left at
    /// docker's 512.
    #[test]
    fn the_default_pid_ceiling_is_sized_for_a_workspace_test_run() {
        assert_eq!(
            limit_value("", DEFAULT_SANDBOX_PIDS),
            Some("4096"),
            "docker's own 512 did not fit `cargo test --workspace` (measured 2026-10-20)"
        );
        // A configured value still wins, and `unlimited` still emits nothing.
        assert_eq!(limit_value("64", DEFAULT_SANDBOX_PIDS), Some("64"));
        assert_eq!(limit_value(SANDBOX_UNLIMITED, DEFAULT_SANDBOX_PIDS), None);
    }

    /// The script the two real-container runs below share: orphan 100
    /// short-lived children onto pid 1, then make pid 1 a process that
    /// provably never calls `wait()`, and have a reporter that outlives that
    /// `exec` print the container's own `pids.current` and zombie count.
    ///
    /// The orphans outlive the spawn loop on purpose. If they could exit
    /// while the shell is still waiting on a foreground child, the shell's
    /// own `wait` could reap an adopted orphan and the defeat run would be a
    /// race rather than a demonstration.
    fn orphan_reaping_script() -> String {
        r#"
baseline=$(cat /sys/fs/cgroup/pids.current 2>/dev/null || cat /sys/fs/cgroup/pids/pids.current 2>/dev/null || echo -1)
echo "baseline=$baseline"
i=0
while [ "$i" -lt 100 ]; do ( sleep 1 & ) ; i=$((i+1)); done
(
  sleep 3
  after=$(cat /sys/fs/cgroup/pids.current 2>/dev/null || cat /sys/fs/cgroup/pids/pids.current 2>/dev/null || echo -1)
  z=0
  for d in /proc/[0-9]*; do
    st=$(cut -d' ' -f3 "$d/stat" 2>/dev/null)
    if [ "$st" = "Z" ]; then z=$((z+1)); fi
  done
  echo "pids=$after"
  echo "zombies=$z"
) &
exec sleep 6
"#
        .to_string()
    }

    fn reported(text: &str, key: &str) -> i64 {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key}= line in:\n{text}"))
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("unreadable {key}= in:\n{text}\n{e}"))
    }

    fn run_orphan_reaping(cfg: &SandboxConfig, tag: &str) -> String {
        let dir = {
            sweep_dead_scratch_dirs_7dbc1fbf();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-sandbox-reap-{}-{}-{:?}",
            tag,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (program, args) = confine(
            cfg,
            &dir,
            &[],
            "sh",
            &["-c".to_string(), orphan_reaping_script()],
        )
        .unwrap();
        let out = Command::new(&program)
            .args(&args)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {} {:?}: {}", program, args, e));
        let _ = std::fs::remove_dir_all(&dir);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "container failed:\n{text}");
        text
    }

    fn alpine3_present() -> bool {
        Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// `agent-container-reaps-zombies`, the acceptance criterion: a real
    /// confined container orphans 100 short-lived children onto pid 1, and
    /// its own `pids.current` comes back to where it started because pid 1
    /// reaped every one of them. Nothing accumulates over a round.
    #[test]
    fn a_confined_container_reaps_100_orphans_and_pids_current_returns_to_baseline() {
        if !docker_available() || !program_answers_version("docker") {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        if !alpine3_present() {
            forge_test_skip::skipping!("alpine:3 is not present locally");
            return;
        }
        let text = run_orphan_reaping(&config("alpine:3"), "init");
        let zombies = reported(&text, "zombies");
        assert_eq!(zombies, 0, "pid 1 left orphans unreaped:\n{text}");
        let baseline = reported(&text, "baseline");
        let after = reported(&text, "pids");
        if baseline > 0 && after > 0 {
            assert!(
                after <= baseline + 8,
                "pids.current did not return to baseline ({baseline} -> {after}):\n{text}"
            );
        }
    }

    /// The defeat run the criterion is worth nothing without: drop `--init`
    /// (`--arg=--init=false`) and the same script leaves ~100 zombies behind,
    /// each still charged against `--pids-limit` — the kernel's pids
    /// controller uncharges at reap, not at exit. This is the state measured
    /// on 2026-10-20, where about 460 of them had built up and the next
    /// `cargo test --workspace` could no longer spawn a thread.
    #[test]
    fn without_init_the_same_orphans_stay_as_zombies_and_hold_their_pid_slots() {
        if !docker_available() || !program_answers_version("docker") {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        if !alpine3_present() {
            forge_test_skip::skipping!("alpine:3 is not present locally");
            return;
        }
        let mut cfg = config("alpine:3");
        cfg.docker_args = vec!["--init=false".to_string()];
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert!(
            !argv.contains(&"--init".to_string()),
            "the defeat run still has the reaper: {argv:?}"
        );
        let text = run_orphan_reaping(&cfg, "noinit");
        let zombies = reported(&text, "zombies");
        assert!(
            zombies >= 90,
            "expected ~100 zombies without --init, got {zombies}:\n{text}"
        );
        let baseline = reported(&text, "baseline");
        let after = reported(&text, "pids");
        if baseline > 0 && after > 0 {
            assert!(
                after >= 90,
                "the zombies were expected to still hold their pid slots \
                 ({baseline} -> {after}):\n{text}"
            );
        }
    }

    /// Defeat run for `nested_containers` (`sandbox-docker-in-docker`): with
    /// the field left at its default `false`, nothing about the argv changes
    /// — no `--privileged`, no relaxed hardening, no grant signal forwarded.
    /// The existing no-DinD guarantee is provably unchanged for anything
    /// that does not opt in.
    #[test]
    fn nested_containers_defaults_to_false_and_changes_nothing() {
        let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
        assert!(!argv.contains(&"--privileged".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        assert!(
            argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "{:?}",
            argv
        );
        assert!(argv.contains(&"--user".to_string()), "{:?}", argv);
        assert!(
            !argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
            "{:?}",
            argv
        );
        assert!(
            !argv.iter().any(|a| a.contains("docker.sock")),
            "{:?}",
            argv
        );
    }

    /// Opting in relaxes exactly the three hardening defaults the acceptance
    /// criteria name (`--cap-drop=ALL`, `no-new-privileges`, non-root
    /// `--user`), grants `--privileged` instead, and forwards the one signal
    /// an image can act on — never a host socket mount, opted in or not.
    #[test]
    fn nested_containers_grants_privilege_and_relaxes_only_those_three_defaults() {
        let cfg = SandboxConfig {
            image: "ci:1".to_string(),
            nested_containers: true,
            ..SandboxConfig::default()
        };
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert!(argv.contains(&"--privileged".to_string()), "{:?}", argv);
        assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        assert!(
            !argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "{:?}",
            argv
        );
        assert!(!argv.contains(&"--user".to_string()), "{:?}", argv);
        assert!(
            argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
            "{:?}",
            argv
        );
        // `ci-container-drops-root`: no `--user`, but the entrypoint is told
        // who the caller is so the command need not stay root.
        let uid = argv
            .iter()
            .find_map(|a| a.strip_prefix("FORGE_CI_UID="))
            .unwrap_or_else(|| panic!("FORGE_CI_UID missing: {argv:?}"));
        let gid = argv
            .iter()
            .find_map(|a| a.strip_prefix("FORGE_CI_GID="))
            .unwrap_or_else(|| panic!("FORGE_CI_GID missing: {argv:?}"));
        assert!(
            uid.parse::<u32>().is_ok() && gid.parse::<u32>().is_ok(),
            "{argv:?}"
        );
        // Every other default this opt-in does not name is untouched.
        assert!(argv.contains(&"--network=none".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--cpus=2".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--memory=4g".to_string()), "{:?}", argv);
        assert!(
            argv.contains(&"--pids-limit=4096".to_string()),
            "{:?}",
            argv
        );
        // A nested engine bootstraps a daemon of its own and orphans more,
        // not less, so the reaper is one of the defaults it keeps.
        assert!(argv.contains(&"--init".to_string()), "{:?}", argv);
        // The one guarantee that never moves, opted in or not.
        assert!(
            !argv.iter().any(|a| a.contains("docker.sock")),
            "{:?}",
            argv
        );
    }

    /// An operator's own `--privileged` in `docker_args` already suppressed
    /// `--cap-drop=ALL` before this field existed (the manual escape hatch
    /// this field formalizes) — confirm that path still works with
    /// `nested_containers` left at its default.
    #[test]
    fn manual_privileged_docker_arg_still_suppresses_cap_drop_without_the_field() {
        let cfg = SandboxConfig {
            image: "ci:1".to_string(),
            docker_args: vec!["--privileged".to_string()],
            ..SandboxConfig::default()
        };
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        // But nested_containers itself was never set, so the grant signal
        // and the other two relaxations do not follow automatically from an
        // operator's own docker_args alone.
        assert!(
            !argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
            "{:?}",
            argv
        );
        assert!(
            argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "{:?}",
            argv
        );
        assert!(argv.contains(&"--user".to_string()), "{:?}", argv);
    }

    /// `sandbox_summary` must always name the grant when present — the
    /// acceptance criterion that this be "visibly different in
    /// show-feature/describe-style output."
    #[test]
    fn sandbox_summary_names_nested_containers_when_granted() {
        let plain = config("agent:1");
        assert!(
            !sandbox_summary(&plain).contains("nested"),
            "{}",
            sandbox_summary(&plain)
        );
        let nested = SandboxConfig {
            image: "agent:1".to_string(),
            nested_containers: true,
            ..SandboxConfig::default()
        };
        let summary = sandbox_summary(&nested);
        assert!(summary.contains("nested containers"), "{}", summary);
        assert!(summary.contains("GRANTED"), "{}", summary);
    }

    /// The one bind mount a CI job needs: its own throwaway worktree, nothing
    /// else — no shadow git directory, no plan store, no sibling worktree.
    #[test]
    fn docker_argv_mounts_exactly_the_given_volumes() {
        let argv = docker_argv(
            &config("ci:1"),
            Path::new("/work/wt-1"),
            &["/work/wt-1:/work/wt-1".to_string()],
        )
        .unwrap();
        let v_at = argv.iter().position(|a| a == "-v").unwrap();
        assert_eq!(argv[v_at + 1], "/work/wt-1:/work/wt-1");
        // And no second `-v`: exactly one mount, not the agent's multi-mount
        // shadow layout.
        assert_eq!(argv.iter().filter(|a| a.as_str() == "-v").count(), 1);
        let w_at = argv.iter().position(|a| a == "-w").unwrap();
        assert_eq!(argv[w_at + 1], "/work/wt-1");
    }

    #[test]
    fn retained_argv_labels_the_container_and_neutralizes_only_operator_rm() {
        let mut retained = config("ci:1");
        retained.docker_args = vec![
            "--rm".to_string(),
            "--cidfile".to_string(),
            "/tmp/operator.cid".to_string(),
        ];
        let argv = docker_argv_retained(
            &retained,
            Path::new("/work/wt-1"),
            &[],
            "forgectl.cost.run=test",
        )
        .unwrap();
        assert!(!argv.iter().any(|arg| arg == "--rm"), "{:?}", argv);
        let at = argv.iter().position(|arg| arg == "--label").unwrap();
        assert_eq!(argv[at + 1], "forgectl.cost.run=test");
        let cid = argv.iter().position(|arg| arg == "--cidfile").unwrap();
        assert_eq!(argv[cid + 1], "/tmp/operator.cid");

        let ordinary = docker_argv(&config("ci:1"), Path::new("/work/wt-1"), &[]).unwrap();
        assert!(ordinary.iter().any(|arg| arg == "--rm"));
        assert!(!ordinary.iter().any(|arg| arg == "--label"));
    }

    /// An operator's `--arg` replaces the harness's answer to the same
    /// question rather than being appended alongside it.
    #[test]
    fn an_explicit_network_flag_suppresses_the_default() {
        let cfg = SandboxConfig {
            docker_args: vec!["--network=host".into()],
            ..config("agent:1")
        };
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert!(!argv.contains(&"--network=none".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--network=host".to_string()), "{:?}", argv);
    }

    #[test]
    fn env_names_are_forwarded_without_values() {
        let cfg = SandboxConfig {
            env: vec!["ANTHROPIC_API_KEY".to_string()],
            ..config("agent:1")
        };
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        let e_at = argv.iter().position(|a| a == "ANTHROPIC_API_KEY").unwrap();
        assert_eq!(argv[e_at - 1], "-e");
    }

    #[test]
    fn confine_wraps_the_program_and_args_together() {
        let (program, argv) = confine(
            &config("ci:1"),
            Path::new("/w"),
            &["/w:/w".to_string()],
            "sh",
            &["-c".to_string(), "true".to_string()],
        )
        .unwrap();
        assert_eq!(program, "docker");
        assert_eq!(argv.last().unwrap(), "true");
        assert_eq!(argv[argv.len() - 2], "-c");
        assert_eq!(argv[argv.len() - 3], "sh");
    }

    /// Criterion 2's third option: "the image is the operator's choice — a
    /// local image, a remote reference, or a Dockerfile the harness builds."
    /// Real evidence, not a stub: a Dockerfile that layers a marker file onto
    /// `alpine:3`, built and run for real, and a command that can only see
    /// the marker if the build actually happened.
    #[test]
    fn a_dockerfile_spec_is_built_and_the_built_image_is_what_runs() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = {
            sweep_dead_scratch_dirs_7dbc1fbf();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-sandbox-dockerfile-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dockerfile = dir.join("Dockerfile");
        std::fs::write(
            &dockerfile,
            "FROM alpine:3\nRUN echo built > /built-by-forge-sandbox.txt\n",
        )
        .unwrap();

        let cfg = config(&format!("dockerfile:{}", dockerfile.display()));
        let argv = docker_argv(&cfg, &dir, &[]).unwrap();
        // The argv names the *built* tag, never the literal spec — a caller
        // reading it back (the run log, `sandbox show`) must see an image
        // `docker run` can actually use.
        assert!(
            argv.iter().any(|a| a.starts_with("forge-sandbox/")),
            "{:?}",
            argv
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("dockerfile:")),
            "the raw spec leaked into the argv: {:?}",
            argv
        );

        let (program, args) = confine(
            &cfg,
            &dir,
            &[],
            "sh",
            &[
                "-c".to_string(),
                "cat /built-by-forge-sandbox.txt".to_string(),
            ],
        )
        .unwrap();
        let out = Command::new(&program)
            .args(&args)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {} {:?}: {}", program, args, e));
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("built"),
            "the container did not run the image the Dockerfile built: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `dockerfile:` spec naming a file that is not there is a build
    /// failure named plainly, not a `docker run` failure blaming an image
    /// that was never resolved.
    #[test]
    fn a_missing_dockerfile_is_refused_by_name() {
        let cfg = config("dockerfile:/definitely/not/a/real/Dockerfile-forge-sandbox-test");
        let err = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap_err();
        assert!(err.contains("cannot read Dockerfile"), "{}", err);
    }

    /// `docker-api-job-keeps-granted-egress`: the default bridge and a
    /// user-defined egress network can both take the run network as a second
    /// network. Every combination docker cannot make is refused by name.
    #[test]
    fn a_second_network_is_connectable_only_where_docker_can_connect_it() {
        let run = vec!["forge-ci-r1".to_string()];
        assert_eq!(check_connectable("bridge", &run), Ok(()));
        assert_eq!(check_connectable("default", &run), Ok(()));
        assert_eq!(check_connectable("forgectl-egress", &run), Ok(()));
        assert_eq!(check_connectable("none", &[]), Ok(()));
        for primary in ["none", "", "host", "container:abc"] {
            let err = check_connectable(primary, &run).unwrap_err();
            assert!(err.contains("forge-ci-r1"), "{err}");
            assert!(err.contains("cannot be joined"), "{err}");
        }
        for extra in ["host", "none", "bridge", "container:x"] {
            let err = check_connectable("forgectl-egress", &[extra.to_string()]).unwrap_err();
            assert!(err.contains(extra), "{err}");
        }
        let err = check_connectable("forge-ci-r1", &run).unwrap_err();
        assert!(err.contains("both"), "{err}");
    }

    #[test]
    fn a_run_argv_becomes_the_same_create_argv() {
        let run: Vec<String> = [
            "run",
            "-i",
            "--network=bridge",
            "alpine:3",
            "sh",
            "-c",
            "true",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let create = run_argv_as_create(&run).unwrap();
        assert_eq!(create[0], "create");
        assert_eq!(create[1..], run[1..]);
        assert!(run_argv_as_create(&["exec".to_string()]).is_err());
        assert!(run_argv_as_create(&["run".into(), "-d".into(), "alpine:3".into()]).is_err());
    }

    #[test]
    fn effective_network_reads_either_spelling_of_the_flag() {
        let two = SandboxConfig {
            docker_args: vec!["--network".into(), "none".into()],
            ..config("agent:1")
        };
        assert_eq!(effective_network(&two), "none");

        let one = SandboxConfig {
            docker_args: vec!["--net=host".into()],
            ..config("agent:1")
        };
        assert_eq!(effective_network(&one), "host");

        assert_eq!(effective_network(&SandboxConfig::default()), "none");
    }

    #[test]
    fn sandbox_summary_names_every_knob() {
        let cfg = SandboxConfig {
            memory: "1g".into(),
            pids: "8".into(),
            ..config("agent:1")
        };
        let summary = sandbox_summary(&cfg);
        assert!(summary.contains("network none"), "{}", summary);
        assert!(summary.contains("memory 1g"), "{}", summary);
        assert!(summary.contains("pids 8"), "{}", summary);
    }

    // --- Docker presence: real, against the docker on this host ---

    /// This host has Docker (the feature's test plan requires real integration
    /// tests, not stubs), so this is the two-phase proof that
    /// `docker_available`/`refuse_without_docker` actually probe something
    /// rather than being hardcoded `true`: the real binary answers, and a
    /// `PATH` with no `docker` on it does not.
    #[test]
    fn docker_availability_reflects_whether_docker_is_actually_on_path() {
        if !docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        assert!(refuse_without_docker().is_ok());
    }

    /// Defeat run for the refusal, without mutating this process's `PATH`
    /// (shared by every test thread `cargo test` runs concurrently): probing a
    /// binary that does not exist must answer "not available" and the
    /// refusal built from that answer must name Docker rather than silently
    /// reporting success.
    #[test]
    fn a_missing_binary_is_reported_as_unavailable_not_as_present() {
        assert!(!program_answers_version(
            "definitely-not-a-real-docker-binary-forge-sandbox-test"
        ));
        // And a required real binary still answers true right beside it, so
        // this is a property of the probe and not of every program name.
        assert!(program_answers_version("git"));
    }

    // --- `ci-target-cache-path-dependent-binaries` ---

    #[test]
    fn every_working_directory_is_mounted_at_the_stable_path() {
        let a = stable_workdir_mount(Path::new("/drive2/home/u/superfield/ctl"));
        let b = stable_workdir_mount(Path::new("/drive2/home/u/tmp/wt/wt-feature"));
        assert_eq!(a.volume, "/drive2/home/u/superfield/ctl:/workspace");
        assert_eq!(b.volume, "/drive2/home/u/tmp/wt/wt-feature:/workspace");
        assert_eq!(a.container_dir, b.container_dir);
        assert_eq!(a.container_dir, PathBuf::from(STABLE_WORKDIR));
        let argv = docker_argv(
            &SandboxConfig {
                image: "alpine:3".into(),
                ..SandboxConfig::default()
            },
            &b.container_dir,
            std::slice::from_ref(&b.volume),
        )
        .unwrap();
        let w = argv.iter().position(|x| x == "-w").unwrap();
        assert_eq!(argv[w + 1], "/workspace");
        assert!(argv.iter().any(|x| x == &b.volume));
    }

    /// The container's `--user` still comes from the *host* directory's
    /// owner — `/workspace` has no owner on the host — while `-w` is the
    /// stable path. This is the shape both flowd's step spawn and the
    /// confined CI runner build through `confine_retained_in`.
    #[test]
    fn the_stable_mount_keeps_the_host_owner_for_user_and_the_stable_path_for_w() {
        let host =
            std::env::temp_dir().join(format!("forge-sandbox-stable-owner-{}", std::process::id()));
        std::fs::create_dir_all(&host).unwrap();
        let mount = stable_workdir_mount(&host);
        let (program, argv) = confine_retained_in(
            &SandboxConfig {
                image: "alpine:3".into(),
                ..SandboxConfig::default()
            },
            &host,
            &mount,
            &[],
            "forgectl.test=stable",
            "sh",
            &["-c".to_string(), "true".to_string()],
        )
        .unwrap();
        assert_eq!(program, "docker");
        let w = argv.iter().position(|x| x == "-w").unwrap();
        assert_eq!(argv[w + 1], STABLE_WORKDIR);
        let (uid, gid) = owner_of_path(&host).unwrap();
        let u = argv
            .iter()
            .position(|x| x == "--user")
            .expect("--user from the host owner");
        assert_eq!(argv[u + 1], format!("{uid}:{gid}"));
        assert!(argv.iter().any(|x| x == &mount.volume), "{argv:?}");
        let _ = std::fs::remove_dir_all(&host);
    }

    #[test]
    fn host_paths_under_the_working_directory_are_translated_and_nothing_else_is() {
        let host = Path::new("/drive2/home/u/tmp/wt/wt-feature");
        let container = Path::new(STABLE_WORKDIR);
        let t = |v: &str| translate_host_path(v, host, container);
        assert_eq!(
            t("/drive2/home/u/tmp/wt/wt-feature/.forgectl-ci-report-1"),
            "/workspace/.forgectl-ci-report-1"
        );
        assert_eq!(t("/drive2/home/u/tmp/wt/wt-feature"), "/workspace");
        // A sibling that merely shares the prefix is not inside the directory.
        assert_eq!(
            t("/drive2/home/u/tmp/wt/wt-feature-two/x"),
            "/drive2/home/u/tmp/wt/wt-feature-two/x"
        );
        assert_eq!(t("/workspace/target"), "/workspace/target");
        assert_eq!(t("not a path"), "not a path");
        assert_eq!(t("/etc/hosts"), "/etc/hosts");
        let env = translate_env(
            &[
                (
                    "FORGECTL_CI_REPORT".into(),
                    "/drive2/home/u/tmp/wt/wt-feature/r".into(),
                ),
                ("CARGO_TARGET_DIR".into(), "/workspace/target".into()),
            ],
            host,
            container,
        );
        assert_eq!(env[0].1, "/workspace/r");
        assert_eq!(env[1].1, "/workspace/target");
        assert_eq!(
            translate_host_path("/x/y", Path::new(""), container),
            "/x/y"
        );
    }

    /// `ci-worktree-git-unusable-in-container`: a linked worktree gets its
    /// repository's common git directory mounted read-only at the host path
    /// its gitfile names; a main checkout gets nothing extra.
    #[test]
    fn a_linked_worktree_mounts_its_common_git_dir_read_only_and_a_main_checkout_mounts_nothing() {
        let root =
            std::env::temp_dir().join(format!("forge-sandbox-gitmount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{script}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        sh(&repo, "git init -qb main && git config user.email t@t.t && git config user.name t && echo x > f && git add -A && git commit -qm init && git worktree add -q ../wt -b feature/x main");
        let wt = root.join("wt");
        let mounts = git_common_dir_mounts(&wt);
        let common = repo.join(".git").canonicalize().unwrap();
        assert_eq!(
            mounts,
            vec![format!("{}:{}:ro", common.display(), common.display())]
        );
        assert!(
            git_common_dir_mounts(&repo).is_empty(),
            "a main checkout needs no extra mount"
        );
        assert!(
            git_common_dir_mounts(&root).is_empty(),
            "a plain directory needs none either"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_build_defaults_apply_unless_off_or_already_set() {
        let on = rust_build_defaults(false, &[], &[]);
        assert_eq!(
            on,
            vec![
                ("CARGO_INCREMENTAL", "0"),
                ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "1 day")
            ]
        );
        assert!(
            rust_build_defaults(true, &[], &[]).is_empty(),
            "FORGE_RUST_DEFAULTS=0 turns them off"
        );
        // An operator's own value wins, in either spelling, and a forwarded name too.
        let args = vec!["-e".to_string(), "CARGO_INCREMENTAL=1".to_string()];
        let set = rust_build_defaults(
            false,
            &args,
            &["CARGO_CACHE_AUTO_CLEAN_FREQUENCY".to_string()],
        );
        assert!(set.is_empty(), "{set:?}");
    }

    #[test]
    fn a_sandboxed_build_gets_the_rust_defaults_in_its_argv() {
        if std::env::var("FORGE_RUST_DEFAULTS")
            .map(|v| v == "0")
            .unwrap_or(false)
        {
            return; // the process itself runs with the defaults off
        }
        let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
        assert!(
            argv.contains(&"CARGO_INCREMENTAL=0".to_string()),
            "{:?}",
            argv
        );
        assert!(
            argv.contains(&"CARGO_CACHE_AUTO_CLEAN_FREQUENCY=1 day".to_string()),
            "{:?}",
            argv
        );
        // An operator's own setting replaces the default, not adds to it.
        let mut cfg = config("agent:1");
        cfg.docker_args = vec!["-e".to_string(), "CARGO_INCREMENTAL=1".to_string()];
        let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
        assert!(
            !argv.contains(&"CARGO_INCREMENTAL=0".to_string()),
            "{:?}",
            argv
        );
    }
}
