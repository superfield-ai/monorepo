//! The unix-socket server (`docs/technical/daemon.md` §4, §6): accepts a
//! connection, reads `SO_PEERCRED`, and answers a `run_step` request with a
//! refusal, a real `ran` (this feature: flowd now actually spawns the
//! container), or an error.
//!
//! `handle_connection`/`resolve_run_step` are §6's flowd-side sequence in
//! full, as far as capabilities and network grants (no secrets yet —
//! `flowd-secrets`):
//!
//! 1. Peer check (`SO_PEERCRED`) — [`peer_cred`].
//! 2. Resolve the request set against `capability_grants` — any miss, or a
//!    non-empty `capabilities` with `sandbox: null`, is a zero-cost
//!    `Refused` before anything below runs. Ported from
//!    `flowd-bound-scaffold`, unchanged. A granted `network` capability then
//!    additionally requires a matching `network_grants` entry
//!    (`crate::network::resolve`, `flowd-network-egress`) — refused the same
//!    zero-cost way, before the sandbox-null check, matching `daemon.md`
//!    §6's stated order ("resolve the request set ... against
//!    `capability_grants`, `secret_grants`, `network_grants`" as one step,
//!    ahead of the sandbox-null check that follows it).
//! 3. Build the `SandboxConfig` — `network` granted sets `network` to the
//!    configured egress-only docker network and pushes `HTTP_PROXY`/
//!    `HTTPS_PROXY` as literal `docker_args` env; `image`/`docker_arg`
//!    grants applied as before; cache mounts from `step.cache` appended
//!    (`forge_core::cache::prepare_mounts`, the same mechanism
//!    `crates/ci/src/exec.rs` used in-process before this feature).
//! 4. Image resolution and the docker-availability refusal
//!    (`forge_sandbox::refuse_without_docker`/`resolve_image`) — an `Error`
//!    response, not a `Refused` one: this is not a policy answer, it is
//!    flowd being unable to answer at all (§4).
//! 5. Run-directory scaffold, spawn, measure, remove (steps 4 and 6-9 of §6)
//!    — [`crate::spawn`].
//! 6. Record — the run ledger ([`crate::ledger`]).
//! 7. Respond `ran`.

use crate::capability::{self, CapabilityGrant, Granted};
use crate::network::{self, NetworkGrant};
use crate::peercred::peer_cred;
use forge_core::bound::wire::{self, RunStepRequest, RunStepResponse};
use forge_core::bound::ClaimError;
use forge_core::SandboxConfig;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Why [`bind`] did not return a listener.
#[derive(Debug)]
pub enum BindError {
    /// `docs/technical/lazy-spawn.md` §4: another flowd process is already
    /// bound to and serving this socket path. Not an error to the caller —
    /// `main.rs` exits 0, the same clean exit the losing side of a race
    /// always gets.
    LostRace,
    /// A real I/O failure (permissions, a missing parent directory, ...).
    Io(std::io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::LostRace => write!(f, "another flowd is already listening"),
            BindError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Bind `socket_path`, using `forge_core::bound::claim_unix_socket`'s
/// bind()-as-mutex (`docs/technical/lazy-spawn.md` §4) rather than the
/// previous unconditional "remove whatever is there, then bind" — that
/// unconditional removal is exactly what would defeat the mutex two flowd
/// processes racing to auto-spawn need: it would let a second process delete
/// the *live* socket the first one just successfully bound and rebind over
/// it, producing two daemons instead of one. `claim_unix_socket` still
/// removes a genuinely stale socket file (flowd's own §8 crash-recovery
/// note: "the caller saw a closed socket and treats the step as not-run" — a
/// leftover socket file from an unclean shutdown must not make a fresh bind
/// fail with `EADDRINUSE` forever) — it only does so after confirming
/// nothing answers a connection attempt first.
pub fn bind(socket_path: &std::path::Path) -> Result<UnixListener, BindError> {
    let listener = match forge_core::bound::claim_unix_socket(socket_path) {
        Ok(listener) => listener,
        Err(ClaimError::AlreadyServing) => return Err(BindError::LostRace),
        Err(ClaimError::Io(e)) => return Err(BindError::Io(e)),
    };
    // §3: socket mode 0660. `bind` applies the process umask, which is not
    // guaranteed to land on 0660, so this sets it explicitly rather than
    // relying on the operator's umask matching by coincidence.
    std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o660),
    )
    .map_err(BindError::Io)?;
    chgrp_to_flowd_clients(socket_path);
    Ok(listener)
}

/// §3 says `/run/flowd/` and `/run/flowd/flowd.sock` are group
/// `flowd-clients`, but §9's committed unit creates `RuntimeDirectory=flowd`
/// under `Group=flowd` (systemd's `RuntimeDirectory=` has no separate group
/// knob — see `man systemd.exec`'s directory table), and `bind`'s own
/// `UnixListener::bind` creates the socket file with flowd's *primary*
/// group too. Neither the table's ownership nor `flowd-clients` membership
/// for connecting agents falls out of the unit alone. `scripts/install-flowd.sh`
/// makes flowd's system user a supplementary member of `flowd-clients` (in
/// addition to `docker`); systemd includes a user's own group memberships
/// alongside `SupplementaryGroups=` by default, so the running process is a
/// member without the committed unit needing to say so. A file's owner can
/// `chown` its group to any group they belong to without `CAP_CHOWN`
/// (`chown(2)`), so flowd corrects the socket's group itself here. Best
/// effort: if the operator has not (yet) added `flowd` to `flowd-clients`,
/// this fails silently and the self-check on the *next* start is what
/// surfaces the misconfiguration by name, per criterion 6 — `bind` runs
/// after self-check, not before, so this cannot be the thing criterion 6's
/// test exercises; that test corrupts a path self-check itself reads.
fn chgrp_to_flowd_clients(path: &std::path::Path) {
    crate::selfcheck::best_effort_chgrp(path, "flowd-clients");
}

/// Everything a connection needs beyond the live-reread grants: the three
/// root directories, fixed for this process's lifetime (unlike
/// `capability_grants`, these are not the kind of thing an operator edits
/// mid-run — a live `run_root`/`cache_root`/`log_root` change would orphan
/// whatever the previous roots already held).
#[derive(Debug, Clone)]
pub struct ServerRoots {
    pub run_root: PathBuf,
    pub cache_root: PathBuf,
    pub log_root: PathBuf,
    /// The self-provisioned proxy's own `http://<gateway-ip>:<port>` URL
    /// (`flowd-network-egress-self-provisioned`, `crate::proxy`), if flowd
    /// started one — `None` when `network_grants` is empty, or when every
    /// grant names an explicit bring-your-own `proxy` (criterion 4: nothing
    /// needs to self-provision in that case at all). Fixed for this
    /// process's lifetime, same as the other three fields: the proxy this
    /// URL names lives exactly as long as this process does (`crate::proxy`'s
    /// own doc comment), so there is no "restart made this stale" case for
    /// a live re-read to guard against, unlike `capability_grants`/
    /// `network_grants` themselves.
    pub default_proxy: Option<String>,
}

/// Everything re-read from `config.yaml` fresh on every connection —
/// grants and the egress-network name all live in the same file, so a live
/// edit to any of them is visible on the next connection without a restart
/// (`daemon.md` §5.2's "re-read from disk on every request", applied here to
/// the whole grant surface, not only `capability_grants`).
#[derive(Debug, Clone, Default)]
pub struct NodeGrants {
    pub capability_grants: Vec<CapabilityGrant>,
    pub network_grants: Vec<NetworkGrant>,
    pub egress_network: String,
}

/// How long [`serve`]'s accept loop sleeps between non-blocking `accept()`
/// polls while idle. Bounds how promptly an idle-exit fires past its
/// deadline (worst case: this much late) and how much CPU an idle daemon
/// burns waiting — both fine at 50ms for a window measured in seconds to
/// tens of minutes.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Accept connections until `idle_timeout` elapses with none, handling each
/// with `grants` (re-read by the caller once per connection — see `main.rs`
/// — so a live grant edit is visible without a restart, `daemon.md` §5.2's
/// "re-read from disk on every request" applied here to capability grants
/// too).
///
/// Idle self-exit (`docs/technical/lazy-spawn.md` §2): the listener is
/// polled non-blocking rather than accepted on with the usual blocking call,
/// so this loop can notice "no connection has arrived in `idle_timeout`"
/// without a second thread. `idle_timeout` of zero disables the check
/// entirely (`serve` never returns until killed) — `main.rs` wires
/// `idle_timeout_secs: 0` to this. When the window lapses: the listener is
/// dropped (closing the socket) and its file removed, then the process exits
/// 0. There is no window where the listener is bound but this loop has
/// stopped servicing it — the idle check only ever runs at the instant a
/// non-blocking `accept()` has just reported nothing pending, so a
/// connection racing the shutdown decision either lands in the previous
/// `accept()` call (serviced normally) or arrives after the socket is
/// already gone (`ENOENT`/`ECONNREFUSED`, the same fixed refusal an
/// unreachable flowd already produces — `daemon.md` §4, exit 6). Nothing in
/// between hangs or crashes.
pub fn serve(
    listener: UnixListener,
    socket_path: &Path,
    idle_timeout: Duration,
    roots: &ServerRoots,
    grants_for_request: impl Fn() -> NodeGrants,
) -> ! {
    listener
        .set_nonblocking(true)
        .expect("flowd: could not set the listening socket non-blocking");
    let mut last_activity = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                // `handle_connection` does its own blocking reads/writes on
                // this stream; only the listener itself needs to be
                // non-blocking for the idle poll below.
                if let Err(e) = stream.set_nonblocking(false) {
                    eprintln!("flowd: could not set accepted connection blocking: {e}");
                }
                let grants = grants_for_request();
                if let Err(e) = handle_connection(stream, &grants, roots) {
                    eprintln!("flowd: connection error: {e}");
                }
                last_activity = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if idle_timeout > Duration::ZERO && last_activity.elapsed() >= idle_timeout {
                    eprintln!(
                        "flowd: idle for {}s with no requests, exiting",
                        idle_timeout.as_secs()
                    );
                    drop(listener);
                    let _ = std::fs::remove_file(socket_path);
                    std::process::exit(0);
                }
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(e) => {
                eprintln!("flowd: accept error: {e}");
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

fn handle_connection(
    mut stream: UnixStream,
    grants: &NodeGrants,
    roots: &ServerRoots,
) -> std::io::Result<()> {
    // §6 step 1: peer check. The uid is what policy is keyed on and what the
    // run ledger records (§3); a peer whose credentials cannot be read at
    // all is treated as uid 0 having asked for nothing rather than as a
    // reason to hang up mid-protocol — `resolve_run_step` still runs the
    // capability check either way, so an unreadable peer cred narrows what a
    // request can be granted rather than silently trusting it.
    let uid = peer_cred(&stream).map(|c| c.uid).unwrap_or(0);

    let frame = match wire::read_frame(&mut stream) {
        Ok(bytes) => bytes,
        Err(e) => {
            // A transport-level failure reading the frame itself (e.g. the
            // client disconnected mid-write) — nothing to respond to.
            return Err(e);
        }
    };

    let response = match serde_json::from_slice::<RunStepRequest>(&frame) {
        Err(e) => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!("malformed request: {e}"),
        },
        Ok(request) if request.protocol != wire::PROTOCOL_VERSION => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unsupported protocol {} (this flowd implements {})",
                request.protocol,
                wire::PROTOCOL_VERSION
            ),
        },
        Ok(request) if request.kind != "run_step" => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unknown request kind '{}' (this flowd implements: run_step)",
                request.kind
            ),
        },
        Ok(request) => resolve_run_step(request, grants, roots, uid),
    };

    let payload = serde_json::to_vec(&response)
        .unwrap_or_else(|e| {
            // Cannot happen for these DTOs (no non-UTF8 bytes, no custom
            // Serialize that can fail) but a wire write must not panic on
            // an encode failure — fall back to a hand-written error frame.
            format!(r#"{{"kind":"error","error_kind":"internal","message":"failed to encode response: {e}"}}"#)
                .into_bytes()
        });
    wire::write_frame(&mut stream, &payload)
}

/// §6 in full, as far as this feature goes (no secrets — `flowd-secrets`):
/// resolve the request set, build the `SandboxConfig`, spawn, measure,
/// remove, record, respond. Stops at the first refusal — see the module doc
/// for the exact order, preserved from `ci_exec`'s guard ordering
/// (criterion 2).
fn resolve_run_step(
    request: RunStepRequest,
    grants: &NodeGrants,
    roots: &ServerRoots,
    uid: u32,
) -> RunStepResponse {
    let granted = match capability::resolve(
        &request.step_id,
        &request.capabilities,
        &grants.capability_grants,
    ) {
        Ok(granted) => granted,
        Err(reason) => {
            return RunStepResponse::Refused {
                reason,
                fix: None, // capability::resolve's message already embeds the fix inline
            };
        }
    };

    // `daemon.md` §6 step 2: resolving the request set against
    // `capability_grants`/`network_grants` is one combined step, ahead of
    // the sandbox-null check below — a step granted `network` but missing a
    // matching `NetworkGrant` refuses here, zero cost, exactly like an
    // ungranted capability, never reaching as far as "is there a container
    // to grant it in at all".
    let network_grant = if granted.network() {
        match network::resolve(&request.step_id, &grants.network_grants) {
            Ok(grant) => Some(grant),
            Err(reason) => return RunStepResponse::Refused { reason, fix: None },
        }
    } else {
        None
    };

    if !request.capabilities.is_empty() && request.sandbox.is_none() {
        // §6 step 2's exact rule, ported from `crates/ci/src/exec.rs`'s
        // same refusal: "a capability without a container has nothing to
        // grant it in" — no exception, ever.
        return RunStepResponse::Refused {
            reason: format!(
                "step '{}' declares capabilities [{}], but sandbox is null: a capability \
                 without a container has nothing to grant it in",
                request.step_id,
                request.capabilities.join(", ")
            ),
            fix: None,
        };
    }

    let Some(sandbox) = request.sandbox.clone() else {
        // Not this feature's problem to run: an unconfined step with no
        // capabilities requested (the "sandbox: null, nothing requested"
        // case daemon.md §4 says is not refused) never reaches flowd at all
        // in this feature's own client (`RunExecutor`'s host-exec fallback,
        // `crates/ci/src/exec.rs`'s module doc) — but another caller could
        // still send one, and this is what it means for flowd to be asked
        // to run nothing confined: there is nothing here for flowd to do
        // that would not either duplicate the caller's own host-exec path
        // (wrong uid: flowd is not the caller) or silently do nothing while
        // claiming success. Refused, naming why, rather than guessed at.
        return RunStepResponse::Refused {
            reason: "sandbox is null: flowd only runs confined steps; an unconfined step is \
                     the caller's own host-exec path, not a request flowd answers"
                .to_string(),
            fix: None,
        };
    };
    let sandbox = apply_granted_capabilities(
        sandbox,
        &granted,
        &grants.egress_network,
        network_grant,
        roots.default_proxy.as_deref(),
    );

    if let Err(message) = forge_sandbox::refuse_without_docker() {
        return RunStepResponse::Error {
            error_kind: "docker".to_string(),
            message,
        };
    }
    let resolved_image = match forge_sandbox::resolve_image(&sandbox.image) {
        Ok(image) => image,
        Err(message) => {
            return RunStepResponse::Error {
                error_kind: "docker".to_string(),
                message,
            }
        }
    };
    let mut sandbox = sandbox;
    sandbox.image = resolved_image;

    let workdir = Path::new(&request.workdir);
    let cache_warning = if request.cache.is_empty() {
        None
    } else if let Some(cache_root) = request.cache_root.as_deref().map(Path::new) {
        let (mounts, warnings) = forge_core::cache::prepare_mounts(
            cache_root,
            &request.step_id,
            &request.cache,
            workdir,
        );
        sandbox.docker_args.extend(mounts);
        (!warnings.is_empty()).then(|| warnings.join("; "))
    } else {
        Some(format!(
            "step '{}' declares cache: but no cache_root was configured for this run — \
             running without a persistent cache",
            request.step_id
        ))
    };
    let _ = &roots.cache_root; // cache_root comes from the request per-call (criterion: caller-supplied), roots.cache_root is this node's configured default surfaced for future callers that omit one.

    let run_dir = roots.run_root.join(&request.run_id);
    if let Err(e) = std::fs::create_dir_all(&run_dir) {
        return RunStepResponse::Error {
            error_kind: "internal".to_string(),
            message: format!("cannot create run directory {}: {}", run_dir.display(), e),
        };
    }
    #[cfg(unix)]
    let _ = std::fs::set_permissions(
        &run_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );

    let label = format!("{}={}", crate::reconcile::RUN_LABEL_KEY, request.run_id);
    let spawned = crate::spawn::run_step_commands(&request, &sandbox, workdir, &label);
    let _ = std::fs::remove_dir_all(&run_dir);

    let spawned = match spawned {
        Ok(s) => s,
        Err(message) => {
            return RunStepResponse::Error {
                error_kind: "docker".to_string(),
                message,
            }
        }
    };

    let mut stderr = spawned.stderr;
    if let Some(warning) = cache_warning {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!("warning: {}\n", warning));
    }

    let ledger_line = crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: request.run_id.clone(),
        uid,
        project: request.project.clone(),
        sha: request.sha.clone(),
        workflow_hash: request.workflow_hash.clone(),
        step_id: request.step_id.clone(),
        exit_code: spawned.exit_code,
        duration_ms: spawned.duration_ms,
        secrets: Vec::new(),
        network: granted.network(),
    };
    if let Err(e) = crate::ledger::append(&roots.log_root, &ledger_line) {
        eprintln!("flowd: could not append to the run ledger: {e}");
    }

    RunStepResponse::Ran {
        exit_code: spawned.exit_code,
        stdout: spawned.stdout,
        stderr,
        duration_ms: spawned.duration_ms,
        container_bytes: spawned.container_bytes,
        failed_command: spawned.failed_command,
    }
}

/// §6.3, ported from `crates/ci/src/exec.rs`'s `apply_granted_capabilities`:
/// `network` granted sets `network` to the operator-configured egress-only
/// docker network (`egress_network`, `forgectl-egress` by default) instead
/// of the old literal `"bridge"`, and — when a matching `NetworkGrant` was
/// found (always `Some` here when `granted.network()` is true; the caller,
/// `resolve_run_step`, already refused otherwise via `crate::network::resolve`
/// before reaching this function) — pushes `HTTP_PROXY`/`HTTPS_PROXY` into
/// `docker_args` as literal env, the same `-e NAME=value` idiom
/// `forge_sandbox::docker_argv` already uses for `HOME=/tmp`.
/// `image` granted replaces `image`; `docker_arg` granted appends to
/// `docker_args`; `nested_containers` granted (`sandbox-docker-in-docker`,
/// ported into `capability.rs` by `flowd-switch-run-executor`) sets
/// `SandboxConfig::nested_containers`, the same one-field flip `network`
/// used to get. `crates/sandbox/src/lib.rs` (`effective_network`,
/// `docker_argv`) needs no change for any of this: both already treat
/// `network` as an opaque network name and `docker_args` as literal argv to
/// copy verbatim.
///
/// `flowd-network-egress-self-provisioned`: the proxy env pushed is
/// `network_grant.proxy` (an operator's explicit bring-your-own override,
/// criterion 4) when set, else `default_proxy` — flowd's own
/// self-provisioned proxy's real address (`roots.default_proxy`,
/// `crate::proxy`). Both `None` (only reachable if a `NetworkGrant` exists
/// with no explicit `proxy` and flowd never started a self-provisioned one —
/// should not happen in production, `main.rs` always starts one before
/// serving whenever any grant needs it, but a defensive default rather than
/// a panic for a caller that builds a `NodeGrants`/`ServerRoots` pair by
/// hand, e.g. a test) pushes no proxy env at all, same as the pre-this-
/// feature "no matching grant found" shape.
fn apply_granted_capabilities(
    mut cfg: SandboxConfig,
    granted: &Granted,
    egress_network: &str,
    network_grant: Option<&NetworkGrant>,
    default_proxy: Option<&str>,
) -> SandboxConfig {
    if granted.network() {
        cfg.network = egress_network.to_string();
        if let Some(grant) = network_grant {
            let proxy = grant.proxy.as_deref().or(default_proxy);
            if let Some(proxy) = proxy {
                cfg.docker_args.push("-e".to_string());
                cfg.docker_args.push(format!("HTTP_PROXY={proxy}"));
                cfg.docker_args.push("-e".to_string());
                cfg.docker_args.push(format!("HTTPS_PROXY={proxy}"));
            }
        }
    }
    if let Some(image) = granted.image() {
        cfg.image = image.to_string();
    }
    for arg in granted.docker_args() {
        cfg.docker_args.push(arg.to_string());
    }
    if granted.nested_containers() {
        cfg.nested_containers = true;
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::ContainerCapability;
    use std::io::Write as _;

    fn docker_available() -> bool {
        forge_sandbox::docker_available()
    }

    fn scratch_roots(name: &str) -> ServerRoots {
        let dir = std::env::temp_dir().join(format!(
            "flowd-server-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        ServerRoots {
            run_root: dir.join("runs"),
            cache_root: dir.join("cache"),
            log_root: dir.join("log"),
            default_proxy: None,
        }
    }

    /// `NodeGrants` with only `capability_grants` set — the shape almost
    /// every pre-`flowd-network-egress` test in this module wants: no
    /// network grants at all, a harmless non-empty `egress_network` in case
    /// some future change reads it even when unused.
    fn node_grants(capability_grants: Vec<CapabilityGrant>) -> NodeGrants {
        NodeGrants {
            capability_grants,
            network_grants: vec![],
            egress_network: "forgectl-egress".to_string(),
        }
    }

    /// `NodeGrants` with both capability and network grants set, and a
    /// caller-chosen `egress_network` — for tests that need a step's
    /// `network` request to actually clear `crate::network::resolve`.
    fn node_grants_with_network(
        capability_grants: Vec<CapabilityGrant>,
        network_grants: Vec<NetworkGrant>,
        egress_network: &str,
    ) -> NodeGrants {
        NodeGrants {
            capability_grants,
            network_grants,
            egress_network: egress_network.to_string(),
        }
    }

    fn base_request(
        step_id: &str,
        capabilities: Vec<String>,
        sandbox: Option<SandboxConfig>,
    ) -> RunStepRequest {
        RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: step_id.to_string(),
            capabilities,
            sandbox,
            commands: vec!["true".to_string()],
            workdir: std::env::temp_dir().display().to_string(),
            env: vec![],
            cache: vec![],
            cache_root: None,
            run_id: format!("test-run-{}", std::process::id()),
            project: String::new(),
            sha: String::new(),
            workflow_hash: String::new(),
        }
    }

    #[test]
    fn a_granted_network_capability_with_a_matching_network_grant_sets_the_egress_network_and_pushes_proxy_env(
    ) {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }];
        let granted = capability::resolve("fetch", &["network".to_string()], &grants).unwrap();
        let network_grant = NetworkGrant {
            step: String::new(),
            proxy: Some("http://forgectl-egress-proxy:3128".to_string()),
            allow: vec!["index.crates.io".to_string()],
        };
        let cfg = apply_granted_capabilities(
            SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            },
            &granted,
            "forgectl-egress",
            Some(&network_grant),
            None,
        );
        assert_eq!(cfg.network, "forgectl-egress");
        assert_eq!(
            cfg.docker_args,
            vec![
                "-e".to_string(),
                "HTTP_PROXY=http://forgectl-egress-proxy:3128".to_string(),
                "-e".to_string(),
                "HTTPS_PROXY=http://forgectl-egress-proxy:3128".to_string(),
            ]
        );
    }

    /// Defensive: `resolve_run_step` never actually calls this function with
    /// `network_grant: None` while `granted.network()` is true — it refuses
    /// first, via `crate::network::resolve`, before this function is ever
    /// reached (see `resolve_run_step`'s own doc comment). This pins what
    /// happens if that contract were ever violated by a future refactor: the
    /// egress network still gets set (the boolean gate still means
    /// something), but no proxy env is fabricated out of nothing.
    #[test]
    fn a_granted_network_capability_with_no_network_grant_sets_the_egress_network_but_pushes_no_proxy_env(
    ) {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }];
        let granted = capability::resolve("fetch", &["network".to_string()], &grants).unwrap();
        let cfg = apply_granted_capabilities(
            SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            },
            &granted,
            "forgectl-egress",
            None,
            None,
        );
        assert_eq!(cfg.network, "forgectl-egress");
        assert!(cfg.docker_args.is_empty(), "{:?}", cfg.docker_args);
    }

    #[test]
    fn a_granted_image_capability_replaces_the_sandbox_image() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
            step: "push-image".to_string(),
        }];
        let granted = capability::resolve("push-image", &["image".to_string()], &grants).unwrap();
        let cfg = apply_granted_capabilities(
            SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            },
            &granted,
            "forgectl-egress",
            None,
            None,
        );
        assert_eq!(cfg.image, "ci-deploy:latest");
    }

    #[test]
    fn a_granted_docker_arg_capability_is_appended() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::DockerArg("--ulimit=nofile=65536".to_string()),
            step: String::new(),
        }];
        let granted = capability::resolve("build", &["docker_arg".to_string()], &grants).unwrap();
        let cfg = apply_granted_capabilities(
            SandboxConfig {
                image: "ci:1".to_string(),
                docker_args: vec!["--existing".to_string()],
                ..Default::default()
            },
            &granted,
            "forgectl-egress",
            None,
            None,
        );
        assert_eq!(
            cfg.docker_args,
            vec![
                "--existing".to_string(),
                "--ulimit=nofile=65536".to_string()
            ]
        );
    }

    #[test]
    fn a_granted_nested_containers_capability_sets_the_sandbox_flag() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::NestedContainers,
            step: String::new(),
        }];
        let granted =
            capability::resolve("build", &["nested_containers".to_string()], &grants).unwrap();
        let cfg = apply_granted_capabilities(
            SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            },
            &granted,
            "forgectl-egress",
            None,
            None,
        );
        assert!(cfg.nested_containers);
    }

    #[test]
    fn an_ungranted_request_is_refused_not_run() {
        let request = base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        );
        let response = resolve_run_step(
            request,
            &node_grants(vec![]),
            &scratch_roots("ungranted"),
            1000,
        );
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("fetch"), "{}", reason);
                assert!(reason.contains("network"), "{}", reason);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_capability_with_no_container_is_refused() {
        // A matching `NetworkGrant` too, so this request clears the
        // network-grant check (`crate::network::resolve`) and reaches the
        // "no container" check this test is actually about — otherwise, per
        // `daemon.md` §6 step 2's combined-resolve ordering, this would
        // refuse on the missing `NetworkGrant` first instead.
        let grants = node_grants_with_network(
            vec![CapabilityGrant {
                capability: ContainerCapability::Network,
                step: String::new(),
            }],
            vec![NetworkGrant {
                step: String::new(),
                proxy: Some("http://proxy:3128".to_string()),
                allow: vec![],
            }],
            "forgectl-egress",
        );
        let request = base_request("fetch", vec!["network".to_string()], None);
        let response = resolve_run_step(request, &grants, &scratch_roots("no-container"), 1000);
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("nothing to grant it in"), "{}", reason);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// The "sandbox: null, nothing requested" case: not refused by
    /// `capability::resolve` or the no-container check, but flowd still has
    /// no confined step to run here — refused naming why, not silently
    /// treated as success (see `resolve_run_step`'s doc comment on this
    /// branch).
    #[test]
    fn a_null_sandbox_with_nothing_requested_is_refused_as_nothing_for_flowd_to_run() {
        let request = base_request("plain", vec![], None);
        let response = resolve_run_step(
            request,
            &node_grants(vec![]),
            &scratch_roots("null-sandbox"),
            1000,
        );
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("host-exec"), "{}", reason);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// A defeat-provable proof that flowd, not the caller, spawns the
    /// container: the command reads a file that exists only inside the
    /// container image (never on this host's own filesystem), so a `Ran`
    /// with the right stdout is only possible if flowd itself invoked
    /// `docker run`.
    #[test]
    fn a_granted_request_actually_spawns_a_container_and_returns_its_output() {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let mut request = base_request(
            "build",
            vec![],
            Some(SandboxConfig {
                image: "alpine:3".to_string(),
                ..Default::default()
            }),
        );
        request.commands = vec!["cat /etc/alpine-release".to_string()];
        let response = resolve_run_step(
            request,
            &node_grants(vec![]),
            &scratch_roots("spawns"),
            1000,
        );
        match response {
            RunStepResponse::Ran {
                exit_code, stdout, ..
            } => {
                assert_eq!(exit_code, Some(0));
                assert!(!stdout.trim().is_empty(), "{:?}", stdout);
            }
            other => panic!("expected Ran, got {other:?}"),
        }
    }

    /// The regression this feature's acceptance criteria name explicitly:
    /// a granted capability with no confining container still refuses.
    /// (Duplicates `a_capability_with_no_container_is_refused` above under
    /// the exact name this feature's report cites, so a reader auditing the
    /// two required regression tests finds both by name.)
    #[test]
    fn regression_a_granted_capability_with_no_confining_container_still_refuses() {
        // As in `a_capability_with_no_container_is_refused` above: a
        // matching `NetworkGrant` clears the network-grant check first, so
        // this test still exercises the "no container" branch it is named
        // for rather than the (also real, separately tested) missing-
        // `NetworkGrant` refusal.
        let grants = node_grants_with_network(
            vec![CapabilityGrant {
                capability: ContainerCapability::Network,
                step: String::new(),
            }],
            vec![NetworkGrant {
                step: String::new(),
                proxy: Some("http://proxy:3128".to_string()),
                allow: vec![],
            }],
            "forgectl-egress",
        );
        let request = base_request("fetch", vec!["network".to_string()], None);
        let response = resolve_run_step(
            request,
            &grants,
            &scratch_roots("regression-no-container"),
            1000,
        );
        // Asserts the *specific* refusal text, not merely "some refusal
        // happened": this request's `sandbox: None` would also trip the
        // separate, unrelated "flowd only runs confined steps" branch below
        // in `resolve_run_step` (a step that requested nothing at all and
        // has no container) — matching only `Refused { .. }` would pass
        // vacuously even if the specific "capability without a container"
        // mechanism this criterion names were deleted, so long as *that*
        // other branch still fired. Pinning the message is what makes this
        // test prove the right mechanism, and it is exactly this line a
        // defeat run (revert to a version with no message check) would fail
        // to distinguish.
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("nothing to grant it in"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// The second named regression: a partially granted set still refuses
    /// the whole set, even though `network` alone is granted.
    #[test]
    fn regression_a_partially_granted_set_still_refuses_the_whole_set() {
        let grants = node_grants(vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }]);
        let request = base_request(
            "fetch",
            vec!["network".to_string(), "image".to_string()],
            Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        );
        let response =
            resolve_run_step(request, &grants, &scratch_roots("regression-partial"), 1000);
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("image"), "{}", reason);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    // ---- `flowd-network-egress`: the missing-`NetworkGrant` refusal and
    // the fail-closed migration (test plan #1 and #3) ----

    /// Test plan #1: a step granted the `network` capability, but with no
    /// matching `NetworkGrant` in `network_grants`, refuses naming the
    /// missing `NetworkGrant` config — zero cost, before docker is ever
    /// touched (no real docker needed to prove this: the refusal happens in
    /// `resolve_run_step` before `forge_sandbox::refuse_without_docker` is
    /// even called).
    #[test]
    fn a_granted_network_capability_with_no_matching_network_grant_is_refused_naming_network_grants(
    ) {
        let grants = node_grants(vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }]);
        assert!(
            grants.network_grants.is_empty(),
            "this test is specifically the no-NetworkGrant-at-all case"
        );
        let request = base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        );
        let response = resolve_run_step(
            request,
            &grants,
            &scratch_roots("missing-network-grant"),
            1000,
        );
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("fetch"), "{reason}");
                assert!(reason.contains("network_grants"), "{reason}");
                assert!(
                    reason.contains("/etc/flowd/config.yaml"),
                    "the fix must name flowd's own config file: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// Test plan #3, and this feature's own most load-bearing test (per its
    /// handoff notes: "make sure it actually proves a step that WOULD have
    /// worked under the old all-or-nothing model now refuses, not just that
    /// a config missing `network_grants` refuses in the abstract"). Real
    /// docker, one unchanged `capability_grants: [{capability: network}]`
    /// config (exactly what used to be sufficient, flipping `cfg.network`
    /// straight to `bridge`), and a command (`true`) that exits 0 in well
    /// under a second whenever it actually reaches a container:
    ///
    /// - **Without** a `network_grants` entry: refused, by the specific
    ///   `NetworkGrant`-missing mechanism (not `capability::resolve`'s own,
    ///   unrelated missing-grant message) — proven by asserting the reason
    ///   names `network_grants` and does *not* name `capability_grants`.
    /// - **With** a matching `network_grants` entry added — same
    ///   `capability_grants`, same step, same command — actually runs and
    ///   returns `Ran`.
    ///
    /// The second half is what makes the first half a real regression proof
    /// rather than an assertion about a hypothetical: it demonstrates this
    /// exact request really would have gone on to spawn a real container the
    /// moment a grant exists, which is exactly the risk a fail-closed
    /// migration is supposed to guard an operator against silently.
    #[test]
    fn regression_a_bare_network_capability_grant_that_used_to_reach_bridge_now_refuses_without_a_network_grant(
    ) {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let capability_grants = vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }];
        let mut request = base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "alpine:3".to_string(),
                ..Default::default()
            }),
        );
        request.commands = vec!["true".to_string()];

        // Without a NetworkGrant: fail-closed.
        let without_grant = node_grants(capability_grants.clone());
        let refused = resolve_run_step(
            request.clone(),
            &without_grant,
            &scratch_roots("fail-closed-without-grant"),
            1000,
        );
        match refused {
            RunStepResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("network_grants"),
                    "must be the NetworkGrant-missing refusal specifically: {reason}"
                );
                assert!(
                    !reason.contains("capability_grants"),
                    "must not be capability::resolve's own, unrelated missing-grant message: \
                     {reason}"
                );
            }
            RunStepResponse::Ran { .. } => panic!(
                "a bare 'network' capability grant with no matching NetworkGrant must never \
                 reach a real docker run — this is exactly the fail-closed migration this \
                 feature exists to enforce"
            ),
            other => panic!("expected Refused, got {other:?}"),
        }

        // The exact same request, the exact same capability_grants — now
        // with a matching NetworkGrant added. `egress_network: "bridge"`
        // here on purpose: this half of the test is about the grant lookup
        // succeeding, not about the real egress-only network mechanism
        // (proven separately, with a real scratch docker network, by
        // `a_granted_network_capability_actually_reaches_a_proxy_on_the_configured_egress_network`
        // below) — `"bridge"` always exists on a docker host, so this proves
        // the missing-grant refusal above and nothing else.
        let with_grant = node_grants_with_network(
            capability_grants,
            vec![NetworkGrant {
                step: String::new(),
                proxy: Some("http://example-proxy.invalid:3128".to_string()),
                allow: vec![],
            }],
            "bridge",
        );
        let ran = resolve_run_step(
            request,
            &with_grant,
            &scratch_roots("fail-closed-with-grant"),
            1000,
        );
        match ran {
            RunStepResponse::Ran { exit_code, .. } => assert_eq!(exit_code, Some(0)),
            other => panic!(
                "the identical request, granted a matching NetworkGrant, must actually run: \
                 got {other:?}"
            ),
        }
    }

    /// Test plan #2: a granted `network` capability actually places the
    /// container on the configured egress network and actually pushes
    /// `HTTP_PROXY`/`HTTPS_PROXY` as literal env — proven against a real
    /// (scratch, created and torn down within this test) docker network and
    /// a trivial local echo listener reachable only on that network, not by
    /// asserting the argv shape. The confined command reads `$HTTP_PROXY`
    /// and fetches it: this only succeeds if the container actually landed
    /// on the named egress network (an ordinary bridge/none network has no
    /// route to a container on a different network, and this scratch
    /// network is created `--internal`, mirroring production, so it also
    /// has no route anywhere else) *and* `HTTP_PROXY` was actually set to
    /// the proxy's real address, not merely present in the argv as an
    /// unrelated string.
    #[test]
    fn a_granted_network_capability_actually_reaches_a_proxy_on_the_configured_egress_network() {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }

        struct ScratchNetwork(String);
        impl ScratchNetwork {
            fn create(name: &str) -> Self {
                let output = std::process::Command::new("docker")
                    .args(["network", "create", "--internal", name])
                    .output()
                    .expect("docker network create");
                assert!(output.status.success(), "{:?}", output);
                ScratchNetwork(name.to_string())
            }
        }
        impl Drop for ScratchNetwork {
            fn drop(&mut self) {
                let _ = std::process::Command::new("docker")
                    .args(["network", "rm", &self.0])
                    .output();
            }
        }

        struct ScratchProxy {
            container_id: String,
        }
        impl ScratchProxy {
            /// A trivial echo listener: busybox's `nc`, looped to answer
            /// every connection with a fixed, valid HTTP response — attached
            /// only to `network`, the same dual-homed-onto-the-egress-network
            /// shape a real forward proxy has, minus the actual proxying
            /// (this test only needs to prove reachability and the literal
            /// `HTTP_PROXY` value, not exercise a real CONNECT/SNI-peek
            /// relay). Alpine's busybox has no `httpd` applet, only `nc`.
            fn start(name: &str, network: &str) -> Self {
                let output = std::process::Command::new("docker")
                    .args([
                        "run",
                        "-d",
                        "--rm",
                        "--network",
                        network,
                        "--name",
                        name,
                        "alpine:3",
                        "sh",
                        "-c",
                        "while true; do printf 'HTTP/1.1 200 OK\\r\\nContent-Length: \
                         13\\r\\nConnection: close\\r\\n\\r\\nok-from-proxy' | nc -l -p 8080; \
                         done",
                    ])
                    .output()
                    .expect("docker run (scratch proxy)");
                assert!(output.status.success(), "{:?}", output);
                let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
                ScratchProxy { container_id }
            }
        }
        impl Drop for ScratchProxy {
            fn drop(&mut self) {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", &self.container_id])
                    .output();
            }
        }

        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let network_name = format!("flowd-egress-test-net-{suffix}");
        let proxy_name = format!("flowd-egress-test-proxy-{suffix}");

        let _network = ScratchNetwork::create(&network_name);
        let _proxy = ScratchProxy::start(&proxy_name, &network_name);

        let grants = node_grants_with_network(
            vec![CapabilityGrant {
                capability: ContainerCapability::Network,
                step: String::new(),
            }],
            vec![NetworkGrant {
                step: String::new(),
                proxy: Some(format!("http://{proxy_name}:8080")),
                allow: vec![],
            }],
            &network_name,
        );

        let mut request = base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "alpine:3".to_string(),
                ..Default::default()
            }),
        );
        // A short retry loop absorbs the proxy container's own startup
        // race (it was just started above, `-d`, with no readiness wait)
        // without making this test flaky.
        request.commands = vec![
            "for i in $(seq 1 20); do wget -qO- \"$HTTP_PROXY\" && exit 0; sleep 0.5; done; \
             exit 1"
                .to_string(),
        ];

        let response = resolve_run_step(
            request,
            &grants,
            &scratch_roots("egress-network-reachability"),
            1000,
        );
        match response {
            RunStepResponse::Ran {
                exit_code, stdout, ..
            } => {
                assert_eq!(exit_code, Some(0), "stdout: {stdout}");
                assert!(stdout.contains("ok-from-proxy"), "{:?}", stdout);
            }
            other => panic!("expected Ran, got {other:?}"),
        }
    }

    /// A run's directory under `run_root` is created before the spawn and
    /// gone again once flowd responds — the normal (non-crash) half of
    /// criterion 5's "run directory is emptied" lifecycle; the crash half
    /// is `crate::reconcile`'s own tests.
    #[test]
    fn the_run_directory_does_not_survive_a_normal_run() {
        if !docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let roots = scratch_roots("rundir-lifecycle");
        let mut request = base_request(
            "build",
            vec![],
            Some(SandboxConfig {
                image: "alpine:3".to_string(),
                ..Default::default()
            }),
        );
        request.run_id = "lifecycle-run-1".to_string();
        let expected_dir = roots.run_root.join(&request.run_id);
        let response = resolve_run_step(request, &node_grants(vec![]), &roots, 1000);
        assert!(
            matches!(response, RunStepResponse::Ran { .. }),
            "{response:?}"
        );
        assert!(!expected_dir.exists(), "{}", expected_dir.display());
    }

    /// End-to-end over a real unix socket pair: proves `handle_connection`
    /// actually reads a length-prefixed frame, decodes it, and writes back
    /// one flowd's own client (`bound::run_step`) can decode — not just that
    /// the pure `resolve_run_step` function returns the right value.
    #[test]
    fn handle_connection_round_trips_a_refusal_over_a_real_socket() {
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let roots = scratch_roots("round-trip");
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &node_grants(vec![]), &roots).unwrap();
        });

        let request = base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        );
        let payload = serde_json::to_vec(&request).unwrap();
        wire::write_frame(&mut client, &payload).unwrap();
        client.flush().unwrap();

        let response_bytes = wire::read_frame(&mut client).unwrap();
        let response: RunStepResponse = serde_json::from_slice(&response_bytes).unwrap();
        match response {
            RunStepResponse::Refused { reason, .. } => assert!(reason.contains("network")),
            other => panic!("expected Refused, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn a_wrong_protocol_version_is_an_error_response() {
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let roots = scratch_roots("wrong-protocol");
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &node_grants(vec![]), &roots).unwrap();
        });

        let mut request = base_request("fetch", vec![], None);
        request.protocol = 99;
        let payload = serde_json::to_vec(&request).unwrap();
        wire::write_frame(&mut client, &payload).unwrap();

        let response_bytes = wire::read_frame(&mut client).unwrap();
        let response: RunStepResponse = serde_json::from_slice(&response_bytes).unwrap();
        match response {
            RunStepResponse::Error { error_kind, .. } => assert_eq!(error_kind, "protocol"),
            other => panic!("expected Error, got {other:?}"),
        }
        handle.join().unwrap();
    }

    // ---- `flowd-lazy-spawn`: bind()-as-mutex and idle self-exit ----
    //
    // `claim_unix_socket`'s own core race/stale-recovery behaviour is
    // covered directly by its unit tests in `crates/core/src/bound.rs`
    // (`claim_unix_socket_race_exactly_one_of_many_wins`,
    // `claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process`,
    // `claim_unix_socket_does_not_clobber_a_live_socket`). What is specific
    // to *this* crate is `bind`'s own wrapping — that it maps a lost race to
    // `BindError::LostRace` rather than a generic `Io` error — and `serve`'s
    // idle self-exit, which needs a real separate process
    // (`src/bin/flowd_serve_harness.rs`) because it calls
    // `std::process::exit(0)`.

    fn scratch_socket_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flowd-server-lazy-spawn-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("flowd.sock")
    }

    #[test]
    fn bind_maps_a_lost_race_to_bind_error_lost_race_not_a_generic_io_error() {
        let socket_path = scratch_socket_path("bind-lost-race");
        let _live = bind(&socket_path).expect("first bind should win");
        let result = bind(&socket_path);
        assert!(matches!(result, Err(BindError::LostRace)), "{result:?}");
    }

    #[test]
    fn bind_race_exactly_one_of_many_processes_worth_of_binders_wins() {
        let socket_path = std::sync::Arc::new(scratch_socket_path("bind-race-many"));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let socket_path = std::sync::Arc::clone(&socket_path);
                std::thread::spawn(move || bind(&socket_path))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners = results.iter().filter(|r| r.is_ok()).count();
        let losers = results
            .iter()
            .filter(|r| matches!(r, Err(BindError::LostRace)))
            .count();
        assert_eq!(winners, 1, "{results:?}");
        assert_eq!(losers, 7, "{results:?}");
    }

    // The idle-exit tests need a genuine separate process spawned via
    // `src/bin/flowd_serve_harness.rs` (that binary's own module doc
    // explains why: `serve` calls `std::process::exit(0)` on idle timeout,
    // which would take this test binary itself down if exercised in-process)
    // and therefore live in `tests/lazy_spawn.rs` instead of here:
    // `CARGO_BIN_EXE_<name>` is only populated by Cargo for integration test
    // binaries under `tests/`, not for a crate's own unit tests — the same
    // fix `crates/core`'s own lazy-spawn tests needed for the same reason.
}
