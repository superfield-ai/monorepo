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
///
/// A tag this builds stays held until this process exits
/// (`ctl-sandbox-build-prunes-live-run-tags`), since the caller never says
/// when its run ends. A long-lived process, or one that runs many runs, uses
/// [`resolve_image_held`] instead and drops the hold at run end. Anything
/// that is not a `dockerfile:` spec passes through unchanged and unheld: the
/// caller that resolved it holds it.
pub fn resolve_image_in(
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
) -> Result<String, String> {
    if !image.starts_with(DOCKERFILE_PREFIX) {
        return Ok(image.to_string());
    }
    let resolved = resolve_image_held(image, dir, docker_args)?;
    if let Some(hold) = resolved.hold {
        images::keep_for_process(hold);
    }
    Ok(resolved.image)
}

/// An image reference resolved for one run, with the hold that keeps a
/// sandbox tag from being pruned until the run ends.
#[derive(Debug)]
pub struct ResolvedImage {
    /// What `docker run` uses.
    pub image: String,
    /// Held for a `forge-sandbox/*` tag, `None` for any other image. Keep it
    /// alive until the run's containers are gone.
    pub hold: Option<images::ImageHold>,
}

/// [`resolve_image_in`] for a caller that knows when its run ends
/// (`ctl-sandbox-build-prunes-live-run-tags`). A `dockerfile:` spec is held
/// before it is built. An already resolved `forge-sandbox/*` tag is held
/// too, so a process handed a tag by another one holds it for its own run.
/// No other image needs a hold, since no prune removes it.
pub fn resolve_image_held(
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
) -> Result<ResolvedImage, String> {
    resolve_image_held_with(image, dir, docker_args, &[])
}

/// [`resolve_image_held`] with named extra build contexts
/// (`forgectl-ci-image-named-build-contexts`), already resolved against the
/// node grant by [`resolve_build_contexts`].
pub fn resolve_image_held_with(
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
    contexts: &[BuildContext],
) -> Result<ResolvedImage, String> {
    if image.starts_with(DOCKERFILE_PREFIX) {
        let retention = images::Retention::system()?;
        let (image, hold) = resolve_dockerfile_with(&retention, image, dir, docker_args, contexts)?;
        return Ok(ResolvedImage {
            image,
            hold: Some(hold),
        });
    }
    let hold = if image.starts_with(images::SANDBOX_IMAGE_PREFIX) {
        Some(images::ImageHolds::system()?.hold(image)?)
    } else {
        None
    };
    Ok(ResolvedImage {
        image: image.to_string(),
        hold,
    })
}

/// Build a `dockerfile:` spec under `retention`'s prefix, holding its tag
/// first, then prune what the build superseded.
#[cfg(test)]
pub(crate) fn resolve_dockerfile(
    retention: &images::Retention,
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
) -> Result<(String, images::ImageHold), String> {
    resolve_dockerfile_with(retention, image, dir, docker_args, &[])
}

/// [`resolve_dockerfile`] with named extra build contexts. The tag covers a
/// digest of every context's content.
pub(crate) fn resolve_dockerfile_with(
    retention: &images::Retention,
    image: &str,
    dir: Option<&str>,
    docker_args: &[String],
    contexts: &[BuildContext],
) -> Result<(String, images::ImageHold), String> {
    let Some(spec) = image.strip_prefix(DOCKERFILE_PREFIX) else {
        return Err(format!("{image} is not a {DOCKERFILE_PREFIX} spec"));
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
    let tag = retention.tag_for_bytes(&build_contexts::tag_input(&bytes, contexts)?);
    // `ctl-sandbox-build-prunes-live-run-tags`: held before the build, so a
    // prune that runs while this one builds, or between this build and the
    // run's container, keeps the tag. A prune that ran just before the hold
    // may have removed it, and the build below makes it again.
    let hold = retention.holds.hold(&tag)?;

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
    args.extend(build_contexts::build_context_args(contexts));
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
    // `ctl-docker-image-retention`: the build succeeded, so every older
    // sandbox tag is superseded, except the ones live runs hold. Best effort:
    // a failure here never fails the build, and an image a container uses is
    // kept.
    let _ = retention.prune_docker(std::slice::from_ref(&tag), false);
    Ok((tag, hold))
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
/// `(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())` into its code then runs against *another*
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
pub mod build_contexts;
pub use build_contexts::{resolve_build_contexts, BuildContext};
pub mod bounded_lock;
pub mod egress;
pub mod fastenv_exec;
pub mod egress_proxy;
pub mod identity;
// Hero Pass synthesis proposals (inert; see docs/prototypes/hero-pass/coverage.md).
pub mod images;
pub mod native_agent;
pub mod native_agent_turn;
pub mod native_agent_volume_wire;
pub mod native_agent_volumes;
#[cfg(test)]
mod native_agent_volumes_tests;
pub mod native_agent_wire;
pub mod native_ci;
pub mod native_execution;
pub mod native_nest_wire;
pub mod native_nested;
pub mod native_wire;
pub mod protected_runner;
// Hero Pass proposal (inert; see docs/prototypes/hero-pass/coverage.md).
pub mod image_holds;
pub mod volumes;
pub use volumes::{
    container_rm_args, declared_volumes, owned_volume_create_args, owned_volume_ls_args,
    sweep_dangling_owned_volumes, sweep_dangling_owned_volumes_named, uncovered_volume_paths,
    VolumeSweep, ANONYMOUS_VOLUME_LABEL, OWNED_VOLUME_LABEL,
};

#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod images_tests;
#[cfg(test)]
mod test_exec;

#[cfg(test)]
mod confine_tests;
#[cfg(test)]
mod reaping_tests;
