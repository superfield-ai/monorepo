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
//!    `HTTPS_PROXY`, plus the loopback `NO_PROXY`/`no_proxy` that keep a
//!    step's own `127.0.0.1` requests off that proxy, as literal
//!    `docker_args` env; `image`/`docker_arg` grants applied as before;
//!    cache mounts from `step.cache` appended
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
use crate::gate::GateContext;
use crate::network::{self, NetworkGrant};
use crate::peercred::peer_cred;
use crate::secrets::{self, SecretGrant, SecretResolveError};
use forge_core::bound::wire::{
    self, GateRequest, RequestEnvelope, RunStepRequest, RunStepResponse,
};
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
    /// `egress-policy-proxy-wiring`: the per-policy proxy listeners and the
    /// firewall installer. Set by `main.rs` whenever a grant is
    /// self-provisioned (`proxy:` unset). A step under such a grant uses
    /// its own policy's listener from here and never `default_proxy`. `None`
    /// keeps the pre-wiring behavior (explicit proxies, hand-built roots).
    pub egress: Option<std::sync::Arc<crate::egress_wiring::EgressWiring>>,
    /// The install profile this node qualified for at startup
    /// (`crate::profile`), stamped on every run-ledger line this server
    /// writes. Fixed for the process's lifetime like the other fields: a
    /// qualification is a property of how this process was started.
    pub profile: forge_flowd_protocol::InstallProfile,
}

/// Everything re-read from `config.yaml` fresh on every connection —
/// grants and the egress-network name all live in the same file, so a live
/// edit to any of them is visible on the next connection without a restart
/// (`daemon.md` §5.2's "re-read from disk on every request", applied here to
/// the whole grant surface, not only `capability_grants`).
#[derive(Debug, Clone, Default)]
pub struct NodeGrants {
    /// The config file this daemon loaded (`--config`, or its default
    /// layout). A refusal that tells the operator where to add a grant
    /// names this path, never a fixed root path (`flowd-messages-name-loaded-config`).
    pub config_path: std::path::PathBuf,
    pub capability_grants: Vec<CapabilityGrant>,
    pub network_grants: Vec<NetworkGrant>,
    pub egress_network: String,
    /// `flowd-secrets`: what `secrets:` a step may be handed, and from
    /// where. Re-read fresh on every connection, same as the other two
    /// grant lists (`daemon.md` §5.2's "re-read from disk on every request"
    /// applied to the whole grant surface).
    pub secret_grants: Vec<SecretGrant>,
    /// `ci-docker-test-lane`: the node's `docker_api:` config.
    pub docker_api: crate::docker_api::DockerApiNodeConfig,
    /// `ci-node-oci-registry`: the node registry, when this node hosts one.
    /// A `docker_api` run then gets a registry container on its network.
    pub oci_registry: Option<crate::oci_registry::OciRegistryNodeConfig>,
    /// `ctl-registry-descriptor-transport`: host registry override for testing or process.
    pub host_registry: Option<crate::oci_registry::HostRegistry>,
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
/// `idle_timeout_secs: 0` to this. When the window lapses the daemon exits 0
/// after closing its listener and removing its socket file, unless a
/// connection arrived after the idle check: that connection is served and the
/// daemon stays up (see [`serve_with_idle_hook`] for the two-phase exit and
/// why a connection can no longer be dropped on the floor).
pub fn serve(
    listener: UnixListener,
    socket_path: &Path,
    idle_timeout: Duration,
    roots: &ServerRoots,
    grants_for_request: impl Fn() -> NodeGrants,
    gate_context_for_request: impl Fn() -> GateContext,
) -> ! {
    serve_with_idle_hook(
        listener,
        socket_path,
        idle_timeout,
        roots,
        grants_for_request,
        gate_context_for_request,
        |_| {},
    )
}

/// Where [`serve_with_idle_hook`] is in its idle-exit decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStage {
    /// The idle check has decided to exit; nothing is closed yet.
    Decided,
    /// A connection arrived after the check: the daemon served it and stays.
    Aborted,
}

/// [`serve`], with `at_idle_stage` called at each [`IdleStage`]. Production
/// passes a no-op; the idle-start tests pass a hook that holds the daemon
/// inside the window so a client can arrive in it deterministically
/// (`flowd-test-flakes-and-idle-start`).
///
/// ## The idle-exit window
///
/// Deciding to exit and closing the socket are not one step, and a client can
/// connect in between. Before this fix that connection was dropped when the
/// listener closed: the client's reachability probe had said "up", and its
/// very next connect then found no daemon, which showed as the fixed
/// `flowd is not running or not reachable at <path>` refusal on the first
/// start after an idle-out. The exit is now two-phase: the socket path is
/// first parked under another name (new clients see no socket and take the
/// ordinary cold-start path), then the listener is drained once more. If a
/// connection had arrived before the park, the daemon does not exit: it
/// serves that connection, puts its path back, and restarts its idle window.
pub fn serve_with_idle_hook(
    listener: UnixListener,
    socket_path: &Path,
    idle_timeout: Duration,
    roots: &ServerRoots,
    grants_for_request: impl Fn() -> NodeGrants,
    gate_context_for_request: impl Fn() -> GateContext,
    at_idle_stage: impl Fn(IdleStage),
) -> ! {
    listener
        .set_nonblocking(true)
        .expect("flowd: could not set the listening socket non-blocking");
    let mut last_activity = Instant::now();
    // `flowd-idle-exit-during-running-step`: connections still being served.
    // A step runs for the whole life of its connection's thread, so a
    // non-zero count is a running step or an open client, and the idle
    // check below treats either as activity. The timer alone counted
    // *arrivals*: a daemon with one 31-minute step and no second request
    // exited at 1800 s and the client read a closed socket.
    let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Hand one accepted connection to its own thread.
    let dispatch = |stream: UnixStream| -> bool {
        // `handle_connection` does its own blocking reads/writes on this
        // stream; only the listener itself needs to be non-blocking for the
        // idle poll.
        if let Err(e) = stream.set_nonblocking(false) {
            eprintln!("flowd: could not set accepted connection blocking: {e}");
            return false;
        }
        // Each connection runs on its own thread so a slow request or long
        // run cannot block the accept loop from servicing the next request
        // (gate, cancel, or otherwise). `flowd-v1-boundary-repairs`
        // criterion 3.
        let grants = grants_for_request();
        let gate_ctx = gate_context_for_request();
        // `roots` is cloned per connection so the spawned thread owns its
        // copy — the three roots paths plus the proxy URL, cheap, and the
        // only way a `&ServerRoots` parameter (as `main.rs` passes a
        // stack-owning local) can hand data to a `'static` thread.
        let roots = roots.clone();
        let in_flight = std::sync::Arc::clone(&in_flight);
        in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::spawn(move || {
            // Decremented however the handler ends, panic included.
            struct Done(std::sync::Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _done = Done(in_flight);
            if let Err(e) = handle_connection(stream, &grants, &roots, &gate_ctx) {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    eprintln!("flowd: connection error: {e}");
                }
            }
        });
        true
    };
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                dispatch(stream);
                last_activity = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if idle_timeout > Duration::ZERO && last_activity.elapsed() >= idle_timeout {
                    // Activity is more than arrivals: a connection still
                    // being served (a running step, an open client) or a
                    // container this instance owns keeps the daemon up.
                    let open = in_flight.load(std::sync::atomic::Ordering::SeqCst);
                    let owned = if open == 0 {
                        crate::spawn::containers_with_labels(&[
                            crate::reconcile::RUN_LABEL_KEY,
                            &crate::reconcile::instance_label(),
                        ])
                        .map(|ids| ids.len())
                        .unwrap_or(0)
                    } else {
                        0
                    };
                    // A watched schedule keeps the clock running
                    // (`crate::triggers`).
                    if open > 0 || owned > 0 || crate::triggers::keeps_alive() {
                        last_activity = Instant::now();
                        std::thread::sleep(ACCEPT_POLL_INTERVAL);
                        continue;
                    }
                    at_idle_stage(IdleStage::Decided);
                    // Phase 1: take the path away from new clients.
                    let parked = parked_path(socket_path);
                    let parked_ok = std::fs::rename(socket_path, &parked).is_ok();
                    // Phase 2: whatever connected before the park is still
                    // queued on the listener; serve it rather than drop it.
                    let mut served_pending = false;
                    while let Ok((stream, _addr)) = listener.accept() {
                        served_pending |= dispatch(stream);
                    }
                    if served_pending {
                        if parked_ok {
                            // Put the path back. `hard_link` never replaces
                            // a path that exists, so a daemon a cold client
                            // started in the meantime is left alone.
                            let _ = std::fs::hard_link(&parked, socket_path);
                            let _ = std::fs::remove_file(&parked);
                        }
                        last_activity = Instant::now();
                        at_idle_stage(IdleStage::Aborted);
                        continue;
                    }
                    eprintln!(
                        "flowd: idle for {}s with no requests, no open connections and no \
                         running containers of this instance, exiting",
                        idle_timeout.as_secs()
                    );
                    drop(listener);
                    let _ = std::fs::remove_file(if parked_ok { &parked } else { socket_path });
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

/// Where the socket file waits during the two-phase idle exit: beside the
/// socket, named for this process so two daemons never share it.
fn parked_path(socket_path: &Path) -> PathBuf {
    let mut name = socket_path.as_os_str().to_os_string();
    name.push(format!(".exiting.{}", std::process::id()));
    PathBuf::from(name)
}

/// Serialize one response DTO to bytes, falling back to a hand-written error
/// frame on an encode failure that cannot actually happen for these DTOs (no
/// non-UTF8 bytes, no custom `Serialize` that can fail) — a wire write must
/// never panic on it regardless.
fn encode(response: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(response).unwrap_or_else(|e| {
        format!(r#"{{"kind":"error","error_kind":"internal","message":"failed to encode response: {e}"}}"#)
            .into_bytes()
    })
}

/// The one identity decision for a connection, resolved fail-closed
/// (`flowd-v1-boundary-repairs` criterion 2): an unreadable peer credential
/// is an error the caller turns into a connection refusal, never a synthetic
/// `(0, 0)` identity. This is the exact mapping the old code got wrong — it
/// mapped [`peer_cred`] failure to `(0, 0)` and let the request proceed,
/// which `docs/flowd-transports.md` §2 records as "failed authentication is
/// represented as a real identity" whose "necessarily narrows authority"
/// claim is not generally valid (a policy that grants uid 0 — or any
/// policy in a hardened install — admits the unauthenticated caller as the
/// real identity).
fn peer_identity(cred: std::io::Result<crate::peercred::PeerCred>) -> std::io::Result<(u32, u32)> {
    let cred = cred?;
    // `pid` is recorded only (§3); the `u32` cast matches the ledger's own
    // `pid: u32` field (`crate::ledger::RunLedgerLine`). Nothing in flowd
    // keys policy on pid.
    Ok((cred.uid, cred.pid.max(0) as u32))
}

/// Binds the session behind `token` to `secret/<name>` for every secret the
/// run asks for, so a revocation of that secret finds and revokes the
/// session (`revocation::ProdEffects::revoke_sessions` uses the same key).
/// A run with no secrets binds nothing. Called only after the token was
/// authorized for `run.submit`; an unknown or revoked session is an error.
fn bind_run_secrets(
    store: &forge_flowd_proto_grpc::SessionStore,
    token: &str,
    secrets: &[String],
) -> Result<(), String> {
    if secrets.is_empty() {
        return Ok(());
    }
    let now = crate::ledger::now_ts().parse::<u64>().unwrap_or(0);
    let (session, _) = store
        .durable()
        .resolve_token(token, now)
        .map_err(|e| e.message().to_string())?;
    for name in secrets {
        store
            .durable()
            .bind_session_subject(&session.session_id, &format!("secret/{name}"))
            .map_err(|e| e.message().to_string())?;
    }
    Ok(())
}

/// The slot the client says this run holds (`slot_custody::SLOT_CLAIM_KEY`),
/// read from the request frame beside the `run_step` fields.
fn slot_claim(frame: &[u8]) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_slice(frame).ok()?;
    value
        .get(forge_core::slot_custody::SLOT_CLAIM_KEY)?
        .as_str()
        .map(PathBuf::from)
}

pub fn handle_connection(
    mut stream: UnixStream,
    grants: &NodeGrants,
    roots: &ServerRoots,
    gate_ctx: &GateContext,
) -> std::io::Result<()> {
    // §6 step 1 / §7.1 step 1: peer check. The uid is what policy is keyed
    // on and what both ledgers record (§3). A peer whose credentials cannot
    // be read at all is refused outright, before any request is parsed —
    // fail closed. Nothing is read, nothing is parsed, nothing is decided as
    // though the caller had any identity at all
    // (`flowd-v1-boundary-repairs` criterion 2).
    let (uid, pid) = peer_identity(peer_cred(&stream)).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("could not read peer credentials; connection refused: {e}"),
        )
    })?;

    let frame = match wire::read_frame(&mut stream) {
        Ok(bytes) => bytes,
        Err(e) => {
            // A transport-level failure reading the frame itself (e.g. the
            // client disconnected mid-write) — nothing to respond to.
            return Err(e);
        }
    };

    // Peek at the shared envelope first — `kind` decides which concrete
    // request type (and therefore which required fields) to parse the same
    // bytes as. `daemon.md` §4 defines both `run_step` and `gate` sharing
    // one framed-JSON wire; this is what lets one socket answer either
    // without `RunStepRequest` growing `gate`-only fields it would then have
    // to accept as optional forever.
    let envelope = serde_json::from_slice::<RequestEnvelope>(&frame);
    let payload: Vec<u8> = match envelope {
        Err(e) => encode(&RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!("malformed request: {e}"),
        }),
        Ok(env) if env.protocol != wire::PROTOCOL_VERSION => encode(&RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unsupported protocol {} (this flowd implements {})",
                env.protocol,
                wire::PROTOCOL_VERSION
            ),
        }),
        Ok(env) if env.kind == "run_step" => {
            match serde_json::from_slice::<RunStepRequest>(&frame) {
                Ok(request) => {
                    if gate_ctx.legacy_listener_mode
                        == Some(crate::config::LegacyListenerMode::SessionRouted)
                    {
                        let token = request.session_token.as_deref().unwrap_or("");
                        let authorized = match &gate_ctx.session_store {
                            Some(store) => store
                                .authenticate_and_authorize(token, "run.submit", None)
                                .is_ok(),
                            None => false,
                        };
                        if !authorized {
                            encode(&RunStepResponse::Refused {
                                reason: "refused: missing or invalid session token: legacy listener is operating in session_routed mode; UID alone provides no authority".to_string(),
                                fix: None,
                            })
                        } else if let Err(reason) = gate_ctx
                            .session_store
                            .as_ref()
                            .map_or(Ok(()), |s| bind_run_secrets(s, token, &request.secrets))
                        {
                            encode(&RunStepResponse::Refused {
                                reason: format!(
                                    "refused: could not bind the session to its secrets: {reason}"
                                ),
                                fix: None,
                            })
                        } else {
                            encode(&resolve_run_step_for(
                                request,
                                grants,
                                roots,
                                uid,
                                pid,
                                slot_claim(&frame),
                            ))
                        }
                    } else {
                        encode(&resolve_run_step_for(
                            request,
                            grants,
                            roots,
                            uid,
                            pid,
                            slot_claim(&frame),
                        ))
                    }
                }
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed run_step request: {e}"),
                }),
            }
        }
        Ok(env) if env.kind == "gate" => match serde_json::from_slice::<GateRequest>(&frame) {
            Ok(request) => {
                if gate_ctx.legacy_listener_mode
                    == Some(crate::config::LegacyListenerMode::SessionRouted)
                {
                    let token = request.session_token.as_deref().unwrap_or("");
                    let authorized = match &gate_ctx.session_store {
                        Some(store) => store
                            .authenticate_and_authorize(token, "gate.perform", None)
                            .is_ok(),
                        None => false,
                    };
                    if !authorized {
                        encode(&forge_core::bound::wire::GateResponse::Refused {
                            reason: "refused: missing or invalid session token: legacy listener is operating in session_routed mode; UID alone provides no authority".to_string(),
                            fix: None,
                        })
                    } else {
                        let now = crate::ledger::now_ts().parse::<u64>().unwrap_or(0);
                        encode(&crate::gate::resolve_gate(
                            request,
                            gate_ctx,
                            &roots.log_root,
                            uid,
                            pid,
                            now,
                        ))
                    }
                } else {
                    let now = crate::ledger::now_ts().parse::<u64>().unwrap_or(0);
                    encode(&crate::gate::resolve_gate(
                        request,
                        gate_ctx,
                        &roots.log_root,
                        uid,
                        pid,
                        now,
                    ))
                }
            }
            Err(e) => encode(&RunStepResponse::Error {
                error_kind: "protocol".to_string(),
                message: format!("malformed gate request: {e}"),
            }),
        },
        Ok(env) if env.kind == crate::grants_inventory::KIND => {
            match serde_json::from_slice::<crate::grants_inventory::GrantsListRequest>(&frame) {
                Ok(request) => {
                    let session = if gate_ctx.legacy_listener_mode
                        == Some(crate::config::LegacyListenerMode::SessionRouted)
                    {
                        let token = request.session_token.as_deref().unwrap_or("");
                        Some(match &gate_ctx.session_store {
                            Some(store) => store
                                .authenticate_and_authorize(token, "grants.list", None)
                                .is_ok(),
                            None => false,
                        })
                    } else {
                        None
                    };
                    encode(&crate::grants_inventory::resolve(
                        uid, session, grants, gate_ctx,
                    ))
                }
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed grants_list request: {e}"),
                }),
            }
        }
        // `oci-registry-sync-command`: fill every pin the config names now. The
        // config is this connection's fresh read, and the listener is the one
        // this process serves, so a pin added since startup is served next.
        Ok(env) if env.kind == wire::REGISTRY_SYNC_KIND => {
            match serde_json::from_slice::<wire::RegistrySyncRequest>(&frame) {
                Ok(_) => encode(&crate::oci_registry::answer_sync(
                    grants.oci_registry.as_ref(),
                    crate::oci_registry::host_registry().as_ref(),
                )),
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed registry_sync request: {e}"),
                }),
            }
        }
        // `ctl-registry-descriptor-transport`: authorized local descriptor evaluator
        // with open file descriptor passing over Unix socket.
        Ok(env) if env.kind == wire::REGISTRY_DESCRIBE_KIND => {
            return crate::oci_registry::handle_describe_connection(
                &stream,
                &frame,
                uid,
                grants.host_registry.as_ref(),
            );
        }
        // `flowd-stale-executor-refused`: which build is answering. The same
        // stamps as the `--version` banner, so a client can refuse a daemon
        // older than itself by name instead of running on it unawares.
        Ok(env) if env.kind == wire::SERVER_INFO_KIND => encode(&wire::ServerInfoResponse {
            build_version: env!("CARGO_PKG_VERSION").to_string(),
            build_commit: forge_core::GIT_COMMIT.to_string(),
            flowd_inputs: forge_core::FLOWD_INPUTS.to_string(),
        }),
        // `ci-run-outlives-submitter`: read-only, like `server_info`. A run
        // whose submitter died still has its line here, and a client adopts it
        // from this answer instead of reading the 0600 file itself.
        Ok(env) if env.kind == wire::LEDGER_VERDICT_KIND => {
            match serde_json::from_slice::<wire::LedgerVerdictRequest>(&frame) {
                Ok(request) => encode(&crate::ledger::verdict_for(
                    &roots.log_root,
                    &request.project,
                    &request.sha,
                    &request.workflow_hash,
                )),
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed ledger_verdict request: {e}"),
                }),
            }
        }
        // `ci-scheduled-and-tag-triggered-runs`: watch the named repository's
        // triggered profiles as this peer's uid, and answer with the runs
        // fired for the project so far.
        Ok(env) if env.kind == wire::TRIGGERED_RUNS_KIND => {
            match serde_json::from_slice::<wire::TriggeredRunsRequest>(&frame) {
                Ok(request) => match crate::triggers::watch(
                    &roots.log_root,
                    crate::triggers::WatchedProject {
                        project: request.project.clone(),
                        repo: request.repo,
                        trunk: request.trunk,
                        uid,
                    },
                ) {
                    Ok(()) => encode(&wire::TriggeredRunsResponse {
                        kind: wire::TRIGGERED_RUNS_KIND.to_string(),
                        runs: crate::triggers::runs_for(&roots.log_root, &request.project),
                    }),
                    Err(message) => encode(&RunStepResponse::Error {
                        error_kind: "config".to_string(),
                        message,
                    }),
                },
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed triggered_runs request: {e}"),
                }),
            }
        }
        // `forgectl-ci-cancel-command`: cancel one live v1 run. The peer uid
        // is the authority; the request names the caller's project.
        Ok(env) if env.kind == wire::CANCEL_RUN_KIND => {
            match serde_json::from_slice::<wire::CancelRunRequest>(&frame) {
                Ok(request) => encode(&crate::run_cancel::resolve(
                    &request,
                    uid,
                    crate::revocation::live_runs(),
                    &roots.log_root,
                )),
                Err(e) => encode(&RunStepResponse::Error {
                    error_kind: "protocol".to_string(),
                    message: format!("malformed cancel_run request: {e}"),
                }),
            }
        }
        Ok(env) => encode(&RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unknown request kind '{}' (this flowd implements: run_step, gate, grants_list, \
                 server_info, ledger_verdict, cancel_run, triggered_runs, registry_describe)",
                env.kind
            ),
        }),
    };
    wire::write_frame(&mut stream, &payload)
}

/// §6 in full, as far as this feature goes (no secrets — `flowd-secrets`):
/// resolve the request set, build the `SandboxConfig`, spawn, measure,
/// remove, record, respond. Stops at the first refusal — see the module doc
/// for the exact order, preserved from `ci_exec`'s guard ordering
/// (criterion 2).
/// Why `sha` cannot name the commit a run is recorded under, or `None` when
/// it is a 40-hex git sha (or empty where `required` is false).
fn invalid_run_sha(sha: &str, required: bool) -> Option<String> {
    if sha.is_empty() && !required {
        return None;
    }
    if sha.is_empty() {
        return Some(
            "refused: run_step request has an empty sha; a run must name the 40-hex commit it runs"
                .to_string(),
        );
    }
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!(
            "refused: run_step request sha '{sha}' is not a 40-hex commit sha"
        ));
    }
    None
}

#[cfg(test)]
fn resolve_run_step(
    request: RunStepRequest,
    grants: &NodeGrants,
    roots: &ServerRoots,
    uid: u32,
) -> RunStepResponse {
    resolve_run_step_for(request, grants, roots, uid, 0, None)
}

/// [`resolve_run_step`] for a caller whose pid is known: `client_pid` is
/// whose slot flowd takes custody of while the container runs
/// (`crate::step_custody`). `0` takes no custody. The trigger scheduler
/// (`crate::triggers`) runs its fired jobs through this same function.
pub(crate) fn resolve_run_step_for(
    request: RunStepRequest,
    grants: &NodeGrants,
    roots: &ServerRoots,
    uid: u32,
    client_pid: u32,
    claim: Option<PathBuf>,
) -> RunStepResponse {
    // `ci-run-records-empty-sha`: a project run is recorded in the ledger
    // under its sha, and gate verdicts are read by it, so a request without
    // a real one is refused before anything is written. A project-less step
    // (a workctl agent step) and a dry run record no verdict; an empty sha
    // stays allowed there, a malformed one never is.
    let sha_required = !request.dry_run && !request.project.is_empty();
    if let Some(reason) = invalid_run_sha(&request.sha, sha_required) {
        return RunStepResponse::Refused { reason, fix: None };
    }
    let granted = match capability::resolve_for_project(
        &request.step_id,
        &request.project,
        &request.capabilities,
        &grants.capability_grants,
        &grants.config_path,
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
        match network::resolve_for_project(
            &request.step_id,
            &request.project,
            &grants.network_grants,
            &grants.config_path,
        ) {
            Ok(grant) => Some(grant),
            Err(reason) => return RunStepResponse::Refused { reason, fix: None },
        }
    } else {
        None
    };

    // `secret-identity-delivery-wiring`: the v1 path has no execution
    // profile, so the combined request is checked against the unprofiled
    // default (`allow_network_with_secrets` off). It runs before any secret
    // source is read and before anything is registered or written.
    {
        let effective_network = if granted.network() {
            grants.egress_network.as_str()
        } else {
            request
                .sandbox
                .as_ref()
                .map_or("none", |s| s.network.as_str())
        };
        let unprofiled = crate::profile_limits::ExecutionProfile {
            name: crate::profile_limits::UNPROFILED.to_string(),
            ..crate::profile_limits::ci_small()
        };
        // An ungranted secret is refused by name further down; judging grants
        // here reads no source.
        let all_granted = secrets::all_granted(
            &request.step_id,
            &request.project,
            &request.secrets,
            &grants.secret_grants,
        );
        if let Err(reason) = crate::secret_delivery::check_network_secrets(
            &unprofiled,
            effective_network,
            !request.secrets.is_empty() && all_granted,
        ) {
            return RunStepResponse::Refused { reason, fix: None };
        }
    }

    // `flowd-secrets`, criterion 3: resolving `secrets` against
    // `secret_grants` is part of the same combined step as capabilities/
    // network above — "any miss → refused", ahead of the sandbox-null check
    // below, so an ungranted secret costs exactly as little as an ungranted
    // capability. Reading the source's plaintext here (rather than only
    // matching names) is safe to do ahead of the sandbox-null check: nothing
    // sensitive leaves flowd's own process until `write_secret_dir` below,
    // which runs only once a real container is known to exist.
    // `revoke-everywhere`: a revoked secret, or one whose freshness lease ran
    // out, is refused before its source is read. A damaged state file refuses.
    let revocation_state = roots.log_root.join(crate::revocation::STATE_FILE);
    let now = crate::control_plane::unix_now();
    // Registered before the check so a revocation either finds this run or
    // the check below sees the denial; cleared on every return.
    // `forgectl-ci-cancel-command`: the submitting uid and project are the
    // only caller `cancel_run` lets stop this run.
    let live = crate::revocation::live_runs().register_owned(
        &request.run_id,
        &request.secrets,
        Some((uid, request.project.clone())),
    );
    for name in &request.secrets {
        if let Err(reason) = crate::revocation::check_delivery(
            &revocation_state,
            forge_core::revocation::KIND_SECRET,
            name,
            now,
        ) {
            return RunStepResponse::Refused { reason, fix: None };
        }
    }
    let resolved_secrets = if request.secrets.is_empty() {
        Vec::new()
    } else {
        match secrets::resolve(
            &request.step_id,
            &request.project,
            &request.secrets,
            &grants.secret_grants,
            &grants.config_path,
        ) {
            Ok(resolved) => resolved,
            Err(SecretResolveError::Refused(reason)) => {
                return RunStepResponse::Refused { reason, fix: None };
            }
            Err(SecretResolveError::Unreadable(message)) => {
                return RunStepResponse::Error {
                    error_kind: "internal".to_string(),
                    message,
                };
            }
        }
    };

    if (!request.capabilities.is_empty() || !request.secrets.is_empty())
        && request.sandbox.is_none()
    {
        // §6 step 2's exact rule, ported from `crates/ci/src/exec.rs`'s
        // same refusal: "a capability [or secret] without a container has
        // nothing to grant it in" — no exception, ever, and no exception for
        // a `secrets:` request either (`docs/technical/flowd.md`'s "Secrets"
        // section: a `prompt` step never gets one, full stop).
        let requested: Vec<&str> = request
            .capabilities
            .iter()
            .chain(request.secrets.iter())
            .map(String::as_str)
            .collect();
        return RunStepResponse::Refused {
            reason: format!(
                "step '{}' declares capabilities/secrets [{}], but sandbox is null: a \
                 capability or secret without a container has nothing to grant it in",
                request.step_id,
                requested.join(", ")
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
    // `egress-policy-proxy-wiring`: a self-provisioned grant (`proxy:` unset)
    // is bound to the listener of its own policy digest, never the shared
    // one. An explicit `proxy:` keeps the bring-your-own path untouched.
    let wiring = roots
        .egress
        .as_ref()
        .filter(|_| network_grant.is_some_and(|g| g.proxy.is_none()));
    let sandbox = apply_granted_capabilities(
        sandbox,
        &granted,
        &grants.egress_network,
        network_grant,
        if wiring.is_some() {
            None
        } else {
            roots.default_proxy.as_deref()
        },
    );
    let mut egress_plan = None;
    let sandbox = match (wiring, network_grant) {
        (Some(wiring), Some(grant)) => match wiring.bind(sandbox, grant, &grants.egress_network) {
            Ok((bound, plan)) => {
                egress_plan = Some(plan);
                bound
            }
            Err(reason) => {
                return RunStepResponse::Refused {
                    reason: format!(
                        "step '{}' cannot be bound to its egress policy proxy (egress_enforcement: policy_proxy): {reason}",
                        request.step_id
                    ),
                    fix: None,
                };
            }
        },
        _ => sandbox,
    };

    // `workctl-flow-show-dry-run`, `docs/technical/daemon.md` §4's `dry_run`
    // amendment: the one non-acting request. Everything above this point —
    // peer check (`handle_connection`), resolving `capabilities`/`secrets`/
    // `network_grants`, and building the `SandboxConfig` — is real and
    // already happened; everything below (secrets directory, image
    // resolution, spawn, the run ledger) never runs for a dry-run request.
    // No gate-audit line either: that log is `gate`-only, and this request
    // acted on nothing for either log to record.
    if request.dry_run {
        return RunStepResponse::WouldRun {
            sandbox,
            secrets: request.secrets.clone(),
            network: granted.network(),
        };
    }

    if let Err(message) = forge_sandbox::refuse_without_docker() {
        return RunStepResponse::Error {
            error_kind: "docker".to_string(),
            message,
        };
    }
    // `ctl-sandbox-build-prunes-live-run-tags`: the tag stays held until this
    // function returns, after the step's containers are gone, so a build
    // elsewhere never prunes it before the container (or the egress relay,
    // which runs in the same image) is created.
    let (resolved_image, _image_hold) =
        match forge_sandbox::resolve_image_held(&sandbox.image, None, &sandbox.docker_args) {
            Ok(resolved) => (resolved.image, resolved.hold),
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
    let mut cache_partitions: Vec<String> = Vec::new();
    // `ci-ephemeral-target-partitions`: per-run cache directories go when this
    // function returns, by any path, including the early refusals below.
    let mut ephemeral_dirs = forge_core::cache::EphemeralDirs::default();
    // `ci-volumes-disposed-and-deduped`: every `VOLUME` the image declares
    // that no `cache:` entry or operator flag already covers gets an
    // ephemeral mount of its own, so docker never creates an anonymous
    // volume for it. A step's explicit `cache:` entry at the path wins.
    let declared_volumes = forge_sandbox::declared_volumes(&sandbox.image);
    let cache_paths_as_mounts: Vec<String> = request
        .cache
        .iter()
        .flat_map(|m| m.paths.iter().map(|p| format!("cache:{p}")))
        .collect();
    let uncovered_volumes = forge_sandbox::uncovered_volume_paths(
        &declared_volumes,
        &sandbox.docker_args,
        &cache_paths_as_mounts,
    );
    let mut cache_mounts = request.cache.clone();
    cache_mounts.extend(forge_core::cache::volume_cover_mounts(&uncovered_volumes));
    let cache_warning = if cache_mounts.is_empty() {
        None
    } else if let Some(cache_root) = request.cache_root.as_deref().map(Path::new) {
        // `secret-identity-delivery`: caches are partitioned by project and
        // trust profile, so a secret-holding step never shares a cache
        // directory with one that holds none.
        let partition = crate::secret_delivery::partitioned_cache_root(
            cache_root,
            &request.project,
            &crate::secret_delivery::trust_partition(
                crate::profile_limits::UNPROFILED,
                !request.secrets.is_empty(),
            ),
        );
        // `flowd-stale-executor-refused`: a cache key this build cannot
        // read refuses the step here, before a container exists, naming
        // the mount and the expression — never a silently shared partition.
        // `ci-target-cache-serves-stale-builds-across-worktrees`: a mount
        // under the stable container workdir is served per checkout, so one
        // checkout's target never passes as another's; the partitions used
        // are returned with the run as evidence.
        let prepared = match forge_core::cache::prepare_mounts_in(
            &partition,
            &request.step_id,
            &cache_mounts,
            workdir,
            forge_sandbox::STABLE_WORKDIR,
        ) {
            Ok(prepared) => prepared,
            Err(message) => {
                return RunStepResponse::Error {
                    error_kind: "config".to_string(),
                    message: format!("step '{}': {message}", request.step_id),
                };
            }
        };
        sandbox.docker_args.extend(prepared.docker_args);
        cache_partitions = prepared.partitions;
        ephemeral_dirs.0.extend(prepared.ephemeral_dirs);
        ephemeral_dirs.0.extend(prepared.holds);
        // `ci-container-drops-root`: the image's entrypoint restores the
        // caller's ownership of these paths when its command had to run as
        // root (see ci/docker-entrypoint.sh).
        let cache_paths: Vec<&str> = cache_mounts
            .iter()
            .flat_map(|m| m.paths.iter().map(String::as_str))
            .collect();
        if !cache_paths.is_empty() {
            sandbox.docker_args.push("-e".into());
            sandbox
                .docker_args
                .push(format!("FORGE_CI_CACHE_PATHS={}", cache_paths.join(":")));
        }
        (!prepared.warnings.is_empty()).then(|| prepared.warnings.join("; "))
    } else {
        // No state root to serve the cover from: a tmpfs still keeps docker
        // from creating an anonymous volume, and it costs nothing to dispose.
        for path in &uncovered_volumes {
            sandbox.docker_args.push("--tmpfs".into());
            sandbox.docker_args.push(path.clone());
        }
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

    // `run-ci-private-clone`: a CI run of a commit executes in a private
    // clone of that commit, never in the live worktree, so another run or an
    // edit there cannot reach it. The caches above stay keyed by the live
    // checkout. The clone goes when this function returns.
    let live_workdir = workdir;
    let private_clone = if crate::spawn::is_ci_run(&request) {
        let dir = roots.run_root.join(format!("{}.checkout", request.run_id));
        match crate::spawn::PrivateClone::create(live_workdir, &request.sha, &dir) {
            Ok(clone) => Some(clone),
            Err(message) => {
                let _ = std::fs::remove_dir_all(&run_dir);
                return RunStepResponse::Error {
                    error_kind: "workdir".to_string(),
                    message,
                };
            }
        }
    } else {
        None
    };
    let workdir = private_clone
        .as_ref()
        .map_or(live_workdir, |clone| clone.path());

    // `flowd-secrets`, criterion 4/`daemon.md` §6.4: one `0400` file per
    // granted secret, under the same per-run directory the reconciliation
    // sweep (§8) and the unconditional `remove_dir_all` below already own
    // the lifetime of — nothing here needs its own separate cleanup path.
    // Bind-mounted read-only at `/run/secrets`, never as `-e NAME=value`
    // (`docs/technical/flowd.md`'s "Secrets" section: `docker inspect`'s
    // `Config.Env` must never show it).
    if !resolved_secrets.is_empty() {
        if let Err(message) = secrets::write_secret_dir(&run_dir, &resolved_secrets, uid) {
            // `daemon.md` §8: "Secrets dir cannot be created / chowned →
            // error{internal} before spawn; nothing ran."
            let _ = std::fs::remove_dir_all(&run_dir);
            return RunStepResponse::Error {
                error_kind: "internal".to_string(),
                message,
            };
        }
        // This feature's own security review (criterion 9) finding: §6.4's
        // literal "mkdir -m 0700 <run_root>/<run-id>" would, in a genuine
        // separate-uid production install, make the granted secret
        // *unreadable by the very container it was delivered to*. A bind
        // mount does not relax permission checks — the kernel still walks
        // every path component's mode against the requesting uid, including
        // this directory itself — so a `0700`, flowd-owned parent blocks
        // *any* non-flowd uid from ever traversing into it, regardless of
        // which mount namespace or path is used to reach it. `0711` (search
        // only for group/other, no read/write) is what lets the confined
        // container — running as the caller's own uid, never flowd's —
        // actually reach the file `write_secret_dir` just chowned to it,
        // while still refusing every *other* uid both a directory listing
        // (no `r`) and any file inside it not individually chowned to that
        // exact uid (each file stays `0400`, checked in
        // `secrets::write_secret_dir`) — the same "traversal is not content
        // access" property `/tmp`'s own `1777` relies on. Scoped to only
        // the secrets branch: a request with no `secrets:` never bind-mounts
        // this directory into anything, so its mode is moot for it.
        #[cfg(unix)]
        let _ = std::fs::set_permissions(
            &run_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o711),
        );
        sandbox.docker_args.push("-v".to_string());
        sandbox
            .docker_args
            .push(format!("{}:/run/secrets:ro", run_dir.display()));
    }

    if live.is_cancelled() {
        let _ = std::fs::remove_dir_all(&run_dir);
        return RunStepResponse::Refused {
            reason: "a secret this step uses was revoked before it started".to_string(),
            fix: None,
        };
    }
    // Firewall rules for this container's address go in before it starts
    // and come off when `_firewall` drops, on every path out of this
    // function. A failed install refuses the step: nothing ran.
    let _firewall = match (wiring, egress_plan.as_ref()) {
        (Some(wiring), Some(plan)) => match wiring.install(plan, &mut sandbox) {
            Ok(guard) => Some(guard),
            Err(message) => {
                let _ = std::fs::remove_dir_all(&run_dir);
                return RunStepResponse::Refused {
                    reason: format!(
                        "step '{}' refused: the egress firewall rules for its container could not be installed ({message}). \
                         `egress_enforcement: policy_proxy` is set and this step's network_grants entry sets no `proxy:`, so flowd confines it with its own policy proxy and host firewall rules, \
                         which need iptables rights (CAP_NET_ADMIN) for flowd's uid. Nothing ran. Grant that right, set `egress_enforcement: shared_proxy` (the default), or set `proxy:` on the grant to use your own proxy.",
                        request.step_id
                    ),
                    fix: None,
                };
            }
        },
        _ => None,
    };
    // `ci-node-oci-registry`: images the project needs from the node
    // registry, refused by name before a proxy, network or container exists.
    if let Err(reason) = crate::oci_registry::check_project_images(
        grants.oci_registry.as_ref(),
        &forge_oci::Store::new(&crate::oci_registry::store_root(&roots.cache_root)),
        &sandbox.oci_images,
    ) {
        let _ = std::fs::remove_dir_all(&run_dir);
        return RunStepResponse::Refused {
            reason: format!("step '{}' {reason}", request.step_id),
            fix: None,
        };
    }
    // `ci-docker-test-lane`: a granted `docker_api` step gets its own proxy,
    // run network and TMPDIR before it starts, and loses them after it
    // exits, however it exits (`docs/technical/ci-docker-proxy.md`).
    let docker_api_run = if granted.docker_api() {
        match crate::docker_api::wiring::DockerApiRun::start(
            crate::docker_api::wiring::Prepare {
                run_id: &request.run_id,
                project: &request.project,
                flowd_instance: crate::reconcile::instance_id(),
                node: &grants.docker_api,
                run_dir: &run_dir,
                workdir,
                job_uid: uid,
                egress_granted: granted.network(),
                egress_proxy: egress_plan
                    .as_ref()
                    .map(|plan| format!("http://{}", plan.proxy))
                    .or_else(|| network_grant.and_then(|g| g.proxy.clone()))
                    .or_else(|| roots.default_proxy.clone()),
                engine: crate::docker_api::engine::Engine::from_env(),
                // `docker-api-job-carries-trace-context`: the run joins the
                // trace of whatever asked for it, when it was given one.
                traceparent: request.traceparent.as_deref(),
                registry: grants.oci_registry.as_ref().map(|r| {
                    let store = crate::oci_registry::store_root(&roots.cache_root);
                    crate::docker_api::wiring::RegistrySetup {
                        pins: r.stocked_pins(&forge_oci::Store::new(&store)),
                        store,
                        host: r.listen.clone(),
                        server: r.server.clone(),
                    }
                }),
            },
            &mut sandbox,
        ) {
            Ok(run) => Some(run),
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&run_dir);
                return RunStepResponse::Refused {
                    reason: format!("step '{}' docker_api: {reason}", request.step_id),
                    fix: None,
                };
            }
        }
    } else {
        None
    };
    let label = format!("{}={}", crate::reconcile::RUN_LABEL_KEY, request.run_id);
    // `flowd-orphaned-steps-counted`: hold the client's slot from here until
    // this function returns — after the container has exited and the ledger
    // line below is written — whether or not the client is still alive.
    let custody = match crate::step_custody::take_for_client(client_pid, claim.as_deref(), &request)
    {
        Ok(custody) => custody,
        Err(reason) => {
            let _ = std::fs::remove_dir_all(&run_dir);
            return RunStepResponse::Refused { reason, fix: None };
        }
    };
    let connect_networks = docker_api_run
        .as_ref()
        .map(|run| run.connect_networks().to_vec())
        .unwrap_or_default();
    // `flowd-translates-report-path-under-private-clone`: the step runs in
    // the clone, so env paths under the live worktree (the CI report) move
    // into the clone first; translate_env then maps them to the container's
    // stable workdir. `copy_back` below still uses the live paths.
    let mut spawn_request = request.clone();
    if let Some(clone) = &private_clone {
        spawn_request.env = clone.rebase_env(live_workdir, &request.env);
    }
    let spawned = crate::spawn::run_step_commands_connected(
        &spawn_request,
        &sandbox,
        workdir,
        &label,
        crate::output::DEFAULT_MAX_OUTPUT_BYTES,
        &connect_networks,
    );
    if let Some(clone) = &private_clone {
        clone.copy_back(live_workdir, &request.env);
    }
    let docker_api_report = docker_api_run.map(|run| run.finish());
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

    // `flowd-secrets`, criterion 5/`docs/technical/flowd.md`'s "Output is
    // scrubbed" rule: every resolved value replaced by
    // `***REDACTED:<name>***` in both streams, before either sink below (the
    // ledger — names only, never values — and the `Ran` response this
    // function returns, which is what the caller's process, its own JSONL
    // log, and `RunOutput::value()` all see) ever gets the text. Applied
    // whenever the step had any secret, and skipped otherwise — not a mode a
    // caller can opt out of.
    let scrubbed_stdout = secrets::scrub(&spawned.stdout, &resolved_secrets);
    let mut stderr = secrets::scrub(&spawned.stderr, &resolved_secrets);
    if spawned.output_exhausted {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!(
            "{}: retained output exceeded {} bytes; the step was stopped\n",
            crate::output::OUTPUT_LIMIT_EXCEEDED,
            crate::output::DEFAULT_MAX_OUTPUT_BYTES
        ));
    }
    if let Some(report) = &docker_api_report {
        for line in crate::docker_api::wiring::summary_lines(report) {
            if !stderr.is_empty() && !stderr.ends_with('\n') {
                stderr.push('\n');
            }
            stderr.push_str(&line);
            stderr.push('\n');
        }
    }
    if let Some(warning) = cache_warning {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!("warning: {}\n", warning));
    }
    // A run flowd stopped on purpose says so to its client, which then does
    // not mistake it for a run lost to infrastructure and run it again.
    if let Some(reason) = live.stopped_by() {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!(
            "{}{reason}\n",
            crate::run_cancel::RUN_STOPPED_PREFIX
        ));
    }

    let mut ledger_line = run_ledger_line(
        &request,
        uid,
        spawned.exit_code,
        spawned.duration_ms,
        granted.network(),
        roots.profile,
    );
    // `forgectl-ci-cancel-command`: a run an operator cancelled is recorded
    // as cancelled (`stopped_by`), never as a plain failure.
    ledger_line.stopped_by = live.stopped_by();
    if let Err(e) = crate::ledger::append(&roots.log_root, &ledger_line) {
        eprintln!("flowd: could not append to the run ledger: {e}");
    }
    // The container has exited and its ledger line is written: release the
    // slot now, in order, before the response is built or sent, so a client
    // whose run has returned never finds its own slot still in custody.
    drop(custody);

    RunStepResponse::Ran {
        exit_code: spawned.exit_code,
        stdout: scrubbed_stdout,
        stderr,
        duration_ms: spawned.duration_ms,
        container_bytes: spawned.container_bytes,
        failed_command: spawned.failed_command,
        cache_partitions,
        sandbox: spawned.sandbox,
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
/// `forge_sandbox::docker_argv` already uses for `HOME=/home/forge-login`.
/// `image` granted replaces `image`; `docker_arg` granted appends to
/// `docker_args`; `nested_containers` granted (`sandbox-docker-in-docker`,
/// ported into `capability.rs` by `flowd-switch-run-executor`) sets
/// `SandboxConfig::nested_containers`, the same one-field flip `network`
/// used to get. `crates/sandbox/src/lib.rs` (`effective_network`,
/// `docker_argv`) needs no change for any of this: both already treat
/// `network` as an opaque network name and `docker_args` as literal argv to
/// copy verbatim.
///
/// `flowd-lane-proxy-sets-no-no-proxy`: whenever `HTTP_PROXY`/`HTTPS_PROXY`
/// are pushed, `NO_PROXY` and `no_proxy` are pushed too, carrying the
/// loopback hosts ([`LOOPBACK_NO_PROXY`]) merged into whatever value the
/// step or the grant already set ([`merged_no_proxy`]). Without them a
/// client that honors the proxy for every destination — bun's `fetch`, 1.3.14
/// and 1.4.4 — sends even a `127.0.0.1` request to the egress proxy, which
/// refuses it with a bare 403.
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
    let mut proxy_pushed = false;
    if granted.network() {
        cfg.network = egress_network.to_string();
        if let Some(grant) = network_grant {
            let proxy = grant.proxy.as_deref().or(default_proxy);
            if let Some(proxy) = proxy {
                cfg.docker_args.push("-e".to_string());
                cfg.docker_args.push(format!("HTTP_PROXY={proxy}"));
                cfg.docker_args.push("-e".to_string());
                cfg.docker_args.push(format!("HTTPS_PROXY={proxy}"));
                proxy_pushed = true;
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
    // `flowd-lane-proxy-sets-no-no-proxy`: pushed last, after the grant's
    // own `docker_arg` args, so that for a duplicated name — where docker
    // keeps the last `-e` it was given — the merged value is the one the
    // step sees, rather than a bare `NO_PROXY` the step or the grant set
    // winning and dropping the loopback hosts back out again.
    if proxy_pushed {
        let merged = merged_no_proxy(&cfg.docker_args);
        cfg.docker_args.push("-e".to_string());
        cfg.docker_args.push(format!("NO_PROXY={merged}"));
        cfg.docker_args.push("-e".to_string());
        cfg.docker_args.push(format!("no_proxy={merged}"));
    }
    cfg
}

/// The loopback hosts a proxy-honoring client must not send to the egress
/// proxy. `flowd-lane-proxy-sets-no-no-proxy`: bun's `fetch` (1.3.14 and
/// 1.4.4) honors `HTTP_PROXY` for every destination, loopback included, so
/// a step that is granted network and starts a server of its own on
/// `127.0.0.1` had its own requests to that server answered by the egress
/// proxy with a bare 403. Found 29 October 2026 by run
/// `20261029T012729Z-platform-blueprint-engine-baseline`, where 24
/// blueprint engine tests failed in the lane and passed in the CI image.
const LOOPBACK_NO_PROXY: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// The `NO_PROXY` value to set for a step that is getting proxy env:
/// whatever `NO_PROXY`/`no_proxy` value `args` already carries, in the
/// order it was given, with any missing [`LOOPBACK_NO_PROXY`] host appended.
/// Keeping the existing value matters because a step or an operator's
/// `docker_arg` grant may already exempt a host this function knows nothing
/// about, and replacing that value outright would send those requests back
/// through the proxy.
///
/// Reads the `-e NAME=value`/`--env NAME=value`/`--env=NAME=value` forms,
/// which are the ones flowd and a workflow's `docker_args` produce. A
/// name-only `-e NO_PROXY`, which forwards the host's value rather than
/// stating one, carries no value to merge and is left alone: the merged
/// `-e NO_PROXY=...` pushed after it supersedes it.
fn merged_no_proxy(args: &[String]) -> String {
    let mut hosts: Vec<String> = Vec::new();
    let mut push = |host: &str| {
        let host = host.trim();
        if !host.is_empty() && !hosts.iter().any(|h| h == host) {
            hosts.push(host.to_string());
        }
    };
    let mut env_value_next = false;
    for arg in args {
        let assignment = if env_value_next {
            env_value_next = false;
            Some(arg.as_str())
        } else if arg == "-e" || arg == "--env" {
            env_value_next = true;
            None
        } else {
            arg.strip_prefix("--env=")
        };
        let Some((name, value)) = assignment.and_then(|a| a.split_once('=')) else {
            continue;
        };
        if name.eq_ignore_ascii_case("NO_PROXY") {
            value.split(',').for_each(&mut push);
        }
    }
    LOOPBACK_NO_PROXY.iter().for_each(|h| push(h));
    hosts.join(",")
}

/// The run-ledger line for a finished `run_step`. `workflow_source` is copied
/// from the request (absent for an older client) so a later hash-mismatch
/// refusal can name the config file the recorded hash came from.
pub(crate) fn run_ledger_line(
    request: &RunStepRequest,
    uid: u32,
    exit_code: Option<i32>,
    duration_ms: u64,
    network: bool,
    profile: forge_flowd_protocol::InstallProfile,
) -> crate::ledger::RunLedgerLine {
    crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: request.run_id.clone(),
        uid,
        project: request.project.clone(),
        sha: request.sha.clone(),
        workflow_hash: request.workflow_hash.clone(),
        step_id: request.step_id.clone(),
        exit_code,
        duration_ms,
        // Names only, never values: `request.secrets` is the granted set.
        secrets: request.secrets.clone(),
        network,
        profile,
        execution_profile: crate::profile_limits::UNPROFILED.to_string(),
        workflow_source: (!request.workflow_source.is_empty())
            .then(|| request.workflow_source.clone()),
        group: (!request.group.is_empty()).then(|| request.group.clone()),
        stopped_by: None,
    }
}

// Split into `server/tests.rs` (`flowd-gate-authority`) rather than an
// inline `mod tests { ... }`: this module's test suite alone had grown past
// `tests/source_layout.rs`'s 2000-line-per-file navigation ceiling once the
// `gate` request dispatch landed here. A plain `mod tests;` with no
// `#[path]` already resolves to `server/tests.rs` by Rust's own default
// module-file convention, and a child module sees this module's private
// items exactly as an inline one would — nothing here changed which items
// the tests can reach, only which file they live in.
#[cfg(test)]
mod bind_race_tests;
#[cfg(test)]
mod cancel_tests;
#[cfg(test)]
mod docker_api_tests;
#[cfg(test)]
mod egress_wiring_tests;
#[cfg(test)]
mod empty_sha_tests;
#[cfg(test)]
mod granted_capability_tests;
#[cfg(test)]
mod grants_inventory_tests;
#[cfg(test)]
mod oci_registry_tests;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod revocation_tests;
#[cfg(test)]
mod scratch_proxy_tests;
#[cfg(test)]
mod secret_network_tests;
#[cfg(test)]
mod session_binding_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod triggered_runs_tests;
