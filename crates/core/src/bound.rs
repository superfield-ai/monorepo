//! The client side of flowd's `run_step` request (`docs/technical/daemon.md`
//! §4, §6) — [`RunStepArgs`], [`run_step`], and the wire types both this
//! module and `crates/flowd` use to speak the same JSON.
//!
//! `flowd-bound-scaffold` (step 1 of the phased migration) built a version of
//! this module that only resolved capability grants and handed back an unused
//! `Bound` sandwich, deliberately never spawning anything — see that
//! feature's own doc comment, preserved in git history. `flowd-switch-run-executor`
//! (this feature) is what daemon.md's own comment predicted would happen to
//! it: "superseded by `ran` the moment flowd-switch-run-executor makes flowd
//! actually spawn the container." The `Bound`/sealed-fields design is gone —
//! there is nothing left to seal once flowd, not the caller, does the
//! spawning — and this module now speaks daemon.md §4's real `run_step`
//! protocol: send everything flowd needs to run a step's commands inside a
//! container it builds, get back the finished run's `exit_code`/`stdout`/
//! `stderr`, or a refusal, or an error.
//!
//! ## Where this deviates from §4's wire shape, and why
//!
//! §4 writes the request as carrying `step: FlowStep` (the whole step
//! definition) plus a separately-computed `sandbox`. This module instead
//! sends `commands: Vec<String>` — the step's `run:` list already rendered
//! through shell-quoting/`timeout`-wrapping exactly the way
//! `crates/ci/src/exec.rs::command_for_step` always has — rather than the raw
//! `FlowStep`. Two reasons: first, that rendering is a pure function with
//! caller-specific inputs (`step.shell`, `step.timeout_minutes`) that has
//! lived in `forge_ci` since before flowd existed, and duplicating it inside
//! flowd would be a second place the same shell-quoting rule could drift from
//! the first; second, sending the already-rendered commands is what lets
//! `RunExecutor` keep resolving `step.working_directory` against the
//! caller's own worktree root exactly as it always has, with no change to
//! `command_for_step`'s behaviour. flowd still receives everything it needs
//! to build the `SandboxConfig` and run those commands confined — it is
//! simply handed the already-rendered argv strings instead of re-deriving
//! them from a `FlowStep` it would otherwise have to parse identically.
//! `docs/technical/daemon.md` §4's `Bound`-kind precedent (this same module,
//! one feature ago) already establishes that a documented, reasoned deviation
//! from the literal wire shape is acceptable when the finished-system shape
//! does not yet fit what a given step of the migration needs.
//!
//! ## Lazy spawn (`flowd-lazy-spawn`, `docs/technical/lazy-spawn.md`)
//!
//! [`run_step`] and [`refuse_if_unreachable`] themselves are **unchanged** by
//! this feature — still a bare `UnixStream::connect`, still turning any
//! connect failure into the same fixed `daemon.md` §4 refusal. What lazy-spawn
//! actually adds lives in two places:
//!
//! - [`claim_unix_socket`]/[`ClaimError`]: the bind()-as-mutex primitive §4
//!   specifies for two `flowd` processes racing to auto-spawn — pure socket
//!   syscalls, no process spawn, so it stays in this crate. `crates/flowd`'s
//!   own `server::bind` wraps it (adding the socket's mode/group); this
//!   crate's own test fixture (`src/bin/fake_flowd_fixture.rs`) uses it
//!   directly.
//! - [`resolve_flowd_binary`]: §3's three-tier decision (`$FLOWD_BIN` →
//!   `<repo-root>/target/release/flowd` → `flowd` on `$PATH`, `target/debug`
//!   excluded at every position) — pure, given the three inputs already
//!   read.
//!
//! The actual orchestration — connect, and on failure resolve a binary
//! (spawning `git rev-parse --show-toplevel` to find `repo_root`), spawn
//! `flowd` itself detached, poll briefly, then connect again — is
//! `forge_ci::lazy_spawn::ensure_flowd_reachable`, called by
//! `crates/ci/src/exec.rs` immediately before its own calls into
//! [`run_step`]/[`refuse_if_unreachable`], **not** inlined into either
//! function here. This crate is architecture.md's declared near-zero-
//! *process*-I/O crate (`docs/architecture.md`'s Overview table, enforced by
//! `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`)
//! — spawning `git` and spawning `flowd` are both real process spawns, and
//! an earlier version of this feature put them directly in this module
//! before that architectural test caught it; see this feature's own report
//! for that as a discrepancy in `lazy-spawn.md`, which assigns the client
//! auto-spawn to `forge_core::bound` without noting this crate cannot
//! spawn processes at all. `docs/technical/daemon.md`'s own §10 table
//! separately names this module's client entry point `resolve_bound` — that
//! name belonged to an earlier phase (`flowd-bound-scaffold`) whose `Bound`
//! sandwich this module's own doc comment above says was deleted by
//! `flowd-switch-run-executor`, superseded by the real `run_step`/
//! `refuse_if_unreachable` pair this module has spoken ever since.

use crate::cache::CacheMount;
use crate::types::SandboxConfig;
use std::path::{Path, PathBuf};

/// A caller's request to run a step's already-rendered commands inside
/// flowd's confinement decision (`docs/technical/daemon.md` §6).
pub struct RunStepArgs<'a> {
    pub step_id: &'a str,
    /// Capability names exactly as the step's `capabilities:` list wrote
    /// them.
    pub capabilities: &'a [String],
    /// Secret names exactly as the step's `secrets:` list wrote them
    /// (`flowd-secrets`) — checked against flowd's own `secret_grants` as
    /// part of the same all-or-nothing set `capabilities` is checked in.
    pub secrets: &'a [String],
    /// The `SandboxConfig` the caller would use if the request is granted —
    /// always `Some` for a confined call (the only kind this module sends;
    /// an unconfined step never reaches flowd at all, see
    /// `crates/ci/src/exec.rs`'s module doc on the host-exec fallback).
    pub sandbox: &'a SandboxConfig,
    /// The step's `run:` commands, already rendered by
    /// `command_for_step` (shell-quoted, `timeout`-wrapped where the step
    /// asks for it). Run in order, stopping at the first failure — the same
    /// fail-fast contract `run_commands_env` already carries.
    pub commands: &'a [String],
    /// The caller's worktree — bind-mounted read-write at the same absolute
    /// path inside the container, the one mount a confined run step gets.
    pub workdir: &'a Path,
    /// `step.env` plus the caller's `extra_env`, already merged — literal
    /// `-e NAME=value` flags, not names whose value flowd's own environment
    /// would supply.
    pub env: &'a [(String, String)],
    pub cache: &'a [CacheMount],
    pub cache_root: Option<&'a Path>,
    pub run_id: &'a str,
    /// For `SecretGrant.project` matching (`flowd-secrets`); empty for a
    /// caller with no project concept (a bare `workctl` flow step).
    pub project: &'a str,
    /// The sha this run is building, for the run ledger (§7.3); empty when
    /// the caller has none (a flow step outside `ci-exec`'s worktree-per-sha
    /// model).
    pub sha: &'a str,
    /// `ci_cost_workflow_hash()`, for the same ledger line; empty on the same
    /// terms as `sha`.
    pub workflow_hash: &'a str,
    /// The config file `workflow_hash` came from, for the same ledger line;
    /// empty when unknown.
    pub workflow_source: &'a str,
    /// The plan group this run was for, recorded in the run ledger so a
    /// group's release tag can require its own group's green line
    /// (`product-release-tags-sender`); empty when unknown.
    pub group: &'a str,
}

/// One finished, already-scrubbed run — `docs/technical/daemon.md` §4's
/// `ran` response.
#[derive(Debug, Clone)]
pub struct RanStep {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    /// `docker inspect --size`'s `SizeRw`, when flowd could measure it.
    pub container_bytes: Option<u64>,
    /// The command that failed, when one did — mirrors
    /// `crate::exec::RunOutput::failed_command` (an additive field beyond
    /// §4's literal shape, same justification as the deviation documented
    /// above).
    pub failed_command: Option<String>,
    /// The cache partitions flowd served this step from, `<name>=<dir>`.
    pub cache_partitions: Vec<String>,
}

/// A policy refusal — `docs/technical/daemon.md` §4's `refused` response.
/// Zero cost on flowd's side: no container was started, no credential
/// touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    pub fix: Option<String>,
}

/// Everything [`run_step`] can fail with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundError {
    /// flowd answered `refused` — a policy answer, not a failure of flowd
    /// itself.
    Refused(Refusal),
    /// flowd answered `error` — it could not answer (docker down, a bug, a
    /// protocol mismatch).
    Flowd { error_kind: String, message: String },
    /// The socket could not be reached at all (`ENOENT`, `ECONNREFUSED`,
    /// `EACCES`) — a refusal *by the client*, before any request, per §4.
    /// The message is the fixed shape §4 specifies: the socket path, the
    /// command that needed it, and the check to run.
    Unreachable(String),
    /// A failure inside an established exchange, or a response flowd sent
    /// that could not be parsed as this protocol expects: a length prefix
    /// but malformed/foreign JSON, an unrecognized kind, a request frame
    /// refused by this side's own size check, or a connection that closed
    /// (or a response frame refused) between request and response.
    /// Deliberately **not** [`BoundError::Unreachable`]: for any of these
    /// the socket demonstrably answered, so the "flowd is not running"
    /// diagnosis is wrong
    /// (`flowd-v1-boundary-repairs` criterion 4: "the client read error is
    /// not classified as unreachable").
    Protocol(String),
}

impl std::fmt::Display for BoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BoundError::Refused(r) => match &r.fix {
                Some(fix) => write!(f, "{}\n{fix}", r.reason),
                None => write!(f, "{}", r.reason),
            },
            BoundError::Flowd {
                error_kind,
                message,
            } => write!(f, "flowd error ({error_kind}): {message}"),
            BoundError::Unreachable(msg) => write!(f, "{msg}"),
            BoundError::Protocol(msg) => write!(f, "flowd protocol error: {msg}"),
        }
    }
}

/// The wire shapes both `crates/core/src/bound.rs` (the client) and
/// `crates/flowd` (the server) serialize/deserialize — one definition so the
/// two ends of the socket cannot drift apart from each other, the same
/// reason `docker_argv` is one function shared by both `docker run` callers
/// (`crates/sandbox`'s doc comment).
pub mod wire {
    use super::CacheMount;
    use crate::types::SandboxConfig;
    use serde::{Deserialize, Serialize};

    /// `docs/technical/daemon.md` §4: "Every request carries `protocol: 1`."
    pub const PROTOCOL_VERSION: u32 = 1;

    /// The prefix of a `merge-feature` `done` output that says flowd did not
    /// push trunk (no `push:` section, an unusable key, or a failed push) and
    /// the caller must land the merge on its own local trunk. The push is
    /// recorded as pending; `forgectl backup` is the retry.
    pub const PUSH_PENDING_MARKER: &str = "push pending";

    /// §4's maximum request size: "so a broken client cannot pin memory."
    pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RunStepRequest {
        pub protocol: u32,
        /// Always `"run_step"` — `daemon.md` §4 also defines a `"gate"`
        /// kind, which `flowd-gate-authority` adds.
        pub kind: String,
        pub step_id: String,
        pub capabilities: Vec<String>,
        /// `flowd-secrets`: secret names the step requests, resolved
        /// against `secret_grants` alongside `capabilities`.
        /// `#[serde(default)]` so a pre-`flowd-secrets` client (and every
        /// test fixture predating this field) still speaks a protocol this
        /// version of flowd understands unchanged.
        #[serde(default)]
        pub secrets: Vec<String>,
        pub sandbox: Option<SandboxConfig>,
        pub commands: Vec<String>,
        pub workdir: String,
        pub env: Vec<(String, String)>,
        #[serde(default)]
        pub cache: Vec<CacheMount>,
        #[serde(default)]
        pub cache_root: Option<String>,
        pub run_id: String,
        #[serde(default)]
        pub project: String,
        #[serde(default)]
        pub sha: String,
        #[serde(default)]
        pub workflow_hash: String,
        /// `consumer-first-gate-gaps`: the config file `workflow_hash` was
        /// computed from, recorded in the run ledger so a hash-mismatch
        /// refusal can name it. Optional on the wire: an older client omits
        /// it, and an empty value is never written to the ledger.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub workflow_source: String,
        /// `product-release-tags-sender`: the plan group the run was for,
        /// recorded in the run ledger. Optional on the wire: an older client
        /// omits it, and an empty value is never written to the ledger.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub group: String,
        /// `workctl-flow-show-dry-run`: when true, flowd performs only the
        /// first three steps of its real `run_step` sequence (peer check,
        /// capability/secret/network grant resolution, building the
        /// `SandboxConfig`) and answers `refused` or `would_run` — never
        /// `ran`. The one non-acting request in the wire protocol
        /// (`docs/technical/daemon.md` §4): no secrets directory, no image
        /// resolution, no spawn, no run-ledger line. `#[serde(default)]` so
        /// every pre-existing client (which never sets this) keeps getting
        /// today's real-run behaviour unchanged.
        #[serde(default)]
        pub dry_run: bool,
        /// Opaque session credential for session-routed legacy listener mode.
        #[serde(default)]
        pub session_token: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum RunStepResponse {
        /// §4, unchanged.
        Refused { reason: String, fix: Option<String> },
        /// §4's real `ran` response — flowd actually spawned a container.
        Ran {
            exit_code: Option<i32>,
            stdout: String,
            stderr: String,
            duration_ms: u64,
            #[serde(default)]
            container_bytes: Option<u64>,
            #[serde(default)]
            failed_command: Option<String>,
            /// `ci-target-cache-serves-stale-builds-across-worktrees`: one
            /// `<name>=<partition>` per cache mount, the host directory
            /// (relative to the cache root) the step was served from.
            #[serde(default)]
            cache_partitions: Vec<String>,
        },
        /// §4, unchanged.
        Error { error_kind: String, message: String },
        /// `workctl-flow-show-dry-run`'s answer to a `dry_run: true`
        /// request that was not refused: the `SandboxConfig` flowd would
        /// actually run with, the secret *names* (never values) it would
        /// grant, and whether network would be granted. Nothing here was
        /// acted on — flowd did not create a secrets directory, resolve an
        /// image, spawn a container, or write a run-ledger line to produce
        /// this answer.
        WouldRun {
            sandbox: SandboxConfig,
            secrets: Vec<String>,
            network: bool,
        },
    }

    /// The envelope every request shares, before the `kind`-specific body is
    /// known — `daemon.md` §4: "Every request carries `protocol: 1`." Parsed
    /// first, off the raw frame, so the server can tell a `run_step` request
    /// from a `gate` one (`flowd-gate-authority`) before committing to either
    /// concrete struct's required fields. Unknown extra fields are ignored by
    /// serde's default behaviour, which is exactly what is wanted here: this
    /// type never rejects a frame the concrete type below would go on to
    /// accept.
    #[derive(Debug, Clone, Deserialize)]
    pub struct RequestEnvelope {
        pub protocol: u32,
        pub kind: String,
    }

    /// `flowd-stale-executor-refused`: the request kind that asks the daemon
    /// which build it is. No arguments beyond the envelope.
    pub const SERVER_INFO_KIND: &str = "server_info";

    /// `{"protocol": 1, "kind": "server_info"}`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ServerInfoRequest {
        pub protocol: u32,
        /// Always [`SERVER_INFO_KIND`].
        pub kind: String,
    }

    /// The daemon's answer: the same stamps its `--version` banner prints.
    /// A daemon that predates this kind answers with a `RunStepResponse::Error`
    /// naming an unknown kind instead, which the client reads as "older".
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ServerInfoResponse {
        pub build_version: String,
        pub build_commit: String,
    }

    /// `docs/technical/daemon.md` §4's `gate` request — `flowd-gate-authority`.
    /// One request per gate-family command (`set-ci`, `set-review`,
    /// `merge-feature`, `set-default-branch`, `import`); `args` carries
    /// whatever that command needs flowd to see, command-specific (§7.1).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct GateRequest {
        pub protocol: u32,
        /// Always `"gate"`.
        pub kind: String,
        pub command: String,
        pub project: String,
        /// Empty for a command with no single feature to name (`import`);
        /// policy entries that name specific `features` (not `"*"`) never
        /// match an empty feature id — see `crate::policy` (in
        /// `crates/flowd`) for the matching rule this implies.
        pub feature_id: String,
        /// The caller's own repository — where flowd fetches a feature
        /// branch from for `merge-feature` (§7.1); unused by the other four
        /// commands, but always sent so the wire shape does not depend on
        /// which command this is.
        pub repo: String,
        pub args: serde_json::Value,
        /// Opaque session credential for session-routed legacy listener mode.
        #[serde(default)]
        pub session_token: Option<String>,
    }

    /// `docs/technical/daemon.md` §4's `gate` responses.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum GateResponse {
        Refused { reason: String, fix: Option<String> },
        Done { output: String },
        Error { error_kind: String, message: String },
    }

    /// Write one length-prefixed JSON frame: 4-byte big-endian length, then
    /// that many bytes of `serde_json` (§4's framing). Refuses a payload
    /// over [`MAX_FRAME_BYTES`] **before** writing anything, so an
    /// oversized serialized result produces an explicit bounded outcome
    /// rather than a half-written frame whose length prefix claims bytes the
    /// reader is allowed to refuse — the write side of the same bounded-
    /// memory property `read_frame` already enforces on the read side
    /// (`flowd-v1-boundary-repairs` criterion 4: "the 16 MiB frame limit is
    /// either enforced before execution or its failure mode is fixed and
    /// tested"). `payload.len()` is already known here; comparing it costs
    /// nothing before the syscalls, so the fixed failure mode is the safe
    /// default even for a caller (like the server's response path) that, in
    /// v1, cannot know the size until after execution.
    pub fn write_frame<W: std::io::Write>(writer: &mut W, payload: &[u8]) -> std::io::Result<()> {
        let len = u32::try_from(payload.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frame too large for a u32 length prefix",
            )
        })?;
        if len > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
            ));
        }
        writer.write_all(&len.to_be_bytes())?;
        writer.write_all(payload)?;
        writer.flush()
    }

    /// Read one length-prefixed JSON frame, refusing anything over
    /// [`MAX_FRAME_BYTES`] before allocating a buffer for it.
    pub fn read_frame<R: std::io::Read>(reader: &mut R) -> std::io::Result<Vec<u8>> {
        let mut len_bytes = [0u8; 4];
        reader.read_exact(&mut len_bytes)?;
        let len = u32::from_be_bytes(len_bytes);
        if len > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
            ));
        }
        let mut buf = vec![0u8; len as usize];
        reader.read_exact(&mut buf)?;
        Ok(buf)
    }
}

/// Claim `socket_path` as this process's own listening socket — the
/// mutual-exclusion mechanism `docs/technical/lazy-spawn.md` §4 specifies for
/// two `flowd` processes racing to auto-spawn against the same cold socket
/// path: `bind()` on a Unix domain socket is atomic at the kernel level (only
/// one of several concurrent `bind()` calls against a path that does not yet
/// exist can create the socket file), so `bind()` is the mutex for a cold
/// path. A short-lived advisory lock file beside the socket ([`ClaimLock`])
/// additionally serializes the stale-socket recovery below, so a claimant
/// that is between `bind()` and `listen()` is never mistaken for a stale
/// leftover.
///
/// `UnixListener::bind` fails with `AddrInUse` whenever the path already
/// exists as a file at all — live or stale, the kernel does not distinguish
/// the two at bind time (§4's own note). This function tells them apart the
/// same way `daemon.md` §8's crash-recovery already has to: a `connect()`
/// attempt against the existing path either succeeds (something is actually
/// listening — we lost the race, cleanly) or fails (a leftover socket file
/// from a crash or an unfinished bind elsewhere — safe to unlink and retry).
/// Bounded to a handful of attempts so a pathological multi-way race
/// resolves by declaring the last attempt a loss rather than looping forever
/// under contention.
///
/// Used by `crates/flowd`'s own `server::bind` (which wraps this with the
/// socket's mode/group) and by this crate's own lazy-spawn test fixture
/// (`src/bin/fake_flowd_fixture.rs`) — `crates/flowd` cannot be a dependency
/// of this crate (see this module's own doc comment on why bound.rs's tests
/// build a fake server locally), so the one piece of the race-prevention
/// mechanism both a real flowd and a test double need to share lives here.
pub fn claim_unix_socket(
    socket_path: &Path,
) -> Result<std::os::unix::net::UnixListener, ClaimError> {
    // Held for the whole claim: the stale-or-live decision and the bind that
    // may follow an unlink. See [`ClaimLock`] for the race this closes.
    match claim_inner(socket_path, true) {
        Ok(listener) => Ok(listener),
        Err(ClaimStep::Lost | ClaimStep::Busy) => Err(ClaimError::AlreadyServing),
        Err(ClaimStep::Io(e)) => Err(ClaimError::Io(e)),
    }
}

/// Take the [`ClaimLock`] (waiting for it when `wait`, otherwise giving up
/// with [`ClaimStep::Busy`] when another claimant holds it), then run the
/// bind-or-recover loop under it.
fn claim_inner(
    socket_path: &Path,
    wait: bool,
) -> Result<std::os::unix::net::UnixListener, ClaimStep> {
    let _lock = if wait {
        ClaimLock::acquire(socket_path).map_err(ClaimStep::Io)?
    } else {
        match ClaimLock::try_acquire(socket_path).map_err(ClaimStep::Io)? {
            Some(lock) => lock,
            None => return Err(ClaimStep::Busy),
        }
    };
    claim_locked(socket_path)
}

/// The advisory lock every claimant of one socket path holds from before its
/// first `bind()` until its listener is up.
///
/// Why it exists (`flowd-test-flakes-and-idle-start`, the bind race): the
/// kernel creates the socket file at `bind()` and only starts accepting at
/// `listen()`. A second claimant that saw `AddrInUse` in that gap got
/// `ECONNREFUSED` from its liveness `connect()`, concluded the winner was
/// stale, unlinked the winner's live path and bound its own, so two
/// processes both believed they won. With every claimant serialized on this
/// lock, nobody can run the liveness probe while another claimant is between
/// `bind()` and `listen()`, so a path that exists and refuses connections
/// really is a leftover from a process that is gone. The kernel drops the
/// lock when its holder dies, so a crashed claimant cannot wedge the path.
struct ClaimLock {
    _file: std::fs::File,
}

impl ClaimLock {
    /// The lock file beside the socket: `<socket path>.lock`.
    fn path_for(socket_path: &Path) -> std::path::PathBuf {
        let mut name = socket_path.as_os_str().to_os_string();
        name.push(".lock");
        std::path::PathBuf::from(name)
    }

    fn open(socket_path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Self::path_for(socket_path))
    }

    /// Wait for the lock.
    fn acquire(socket_path: &Path) -> std::io::Result<Self> {
        let file = Self::open(socket_path)?;
        file.lock()?;
        Ok(ClaimLock { _file: file })
    }

    /// Take the lock only if nobody holds it right now.
    fn try_acquire(socket_path: &Path) -> std::io::Result<Option<Self>> {
        let file = Self::open(socket_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ClaimLock { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

enum ClaimStep {
    Lost,
    /// Another claimant holds the lock: it is between `bind()` and a live
    /// listener, so this one must not touch the path.
    Busy,
    Io(std::io::Error),
}

/// The bind-or-recover loop. The caller must hold the [`ClaimLock`].
fn claim_locked(socket_path: &Path) -> Result<std::os::unix::net::UnixListener, ClaimStep> {
    use std::os::unix::net::{UnixListener, UnixStream};

    const MAX_ATTEMPTS: u32 = 8;
    for _ in 0..MAX_ATTEMPTS {
        match UnixListener::bind(socket_path) {
            Ok(listener) => return Ok(listener),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                match UnixStream::connect(socket_path) {
                    Ok(_) => return Err(ClaimStep::Lost),
                    Err(_) => {
                        // Stale: nothing answers, the path still exists, and
                        // (the lock is held) no claimant is mid-bind, so it
                        // is a leftover from a crash. Unlink and retry.
                        let _ = std::fs::remove_file(socket_path);
                        continue;
                    }
                }
            }
            Err(e) => return Err(ClaimStep::Io(e)),
        }
    }
    // Still failing after the bounded retries: treat it as a lost race.
    Err(ClaimStep::Lost)
}

/// Why [`claim_unix_socket`] did not return a listener.
#[derive(Debug)]
pub enum ClaimError {
    /// Something else is already listening and answering connections at this
    /// path. Per `lazy-spawn.md` §4: "The losing process exits without
    /// treating this as an error."
    AlreadyServing,
    /// A real I/O failure unrelated to the race (permissions, a missing
    /// parent directory, ...).
    Io(std::io::Error),
}

/// `docs/technical/lazy-spawn.md` §3's three-tier binary resolution, mirrored
/// exactly from `forgectl`'s own (`plugins/forgectl/skills/demo-loop/SKILL.md`,
/// "Binary resolution"): `$FLOWD_BIN` override, always wins; then
/// `<repo-root>/target/release/flowd` via `git rev-parse --show-toplevel`;
/// then `flowd` on `$PATH`. `target/debug/flowd` is excluded **at every
/// position**, including an explicit `$FLOWD_BIN` pointed at one — the same
/// rule forgectl's own resolution states for itself ("a debug build sitting
/// in a tree someone is actively editing is not a build anyone decided was
/// good enough"), and lazy-spawn.md §3 repeats verbatim for flowd.
///
/// Pure and independently testable: takes the three already-read inputs
/// rather than reading `std::env`/spawning `git` itself — this crate is
/// architecture.md's declared near-zero-*process*-I/O crate (`docs/architecture.md`'s
/// Overview table, enforced by
/// `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`),
/// so resolving `$FLOWD_BIN`/reading `$PATH`/spawning `git rev-parse
/// --show-toplevel` to find the three inputs below, and the actual `flowd`
/// spawn once a binary is chosen, both live in `forge_ci::lazy_spawn`
/// instead — the real caller `forge_ci::exec`, which already spawns
/// processes throughout this crate's own confinement/git work. This
/// function is the one piece of §3's rule that has no I/O of its own, so it
/// stays here, shared and independently testable without mutating
/// process-global environment state (this repo's own rule against
/// `std::env::set_var` in tests racing `cargo test`'s parallel threads —
/// `crates/git/src/lib.rs`'s doc comment on `run_in_env`).
pub fn resolve_flowd_binary(
    flowd_bin: Option<&Path>,
    repo_root: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(bin) = flowd_bin {
        // `concurrent-ci-runs-killed-together`: an explicit `FLOWD_BIN` is the
        // whole answer. It used to fall through to the repo-root release
        // build when unusable, which defeated the one guard the forge-ci
        // tests had against spawning a real flowd: they blanked `FLOWD_BIN`
        // and `PATH`, the fallback found `target/release/flowd` anyway, and
        // that daemon's startup reconcile removed every live CI container.
        return is_usable_flowd_binary(bin).then(|| bin.to_path_buf());
    }
    if let Some(root) = repo_root {
        let candidate = root.join("target").join("release").join("flowd");
        if is_usable_flowd_binary(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("flowd");
            if is_usable_flowd_binary(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether `path` both exists as an executable file and is not a
/// `target/debug/` build — the two conditions `resolve_flowd_binary` applies
/// at every position.
fn is_usable_flowd_binary(path: &Path) -> bool {
    !is_under_target_debug(path) && is_executable_file(path)
}

/// True when `path` has `target` immediately followed by `debug` anywhere in
/// its components — catches `target/debug/flowd` itself and anything nested
/// under it, matching how a real cargo build tree is laid out.
fn is_under_target_debug(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    components
        .windows(2)
        .any(|pair| pair[0] == "target" && pair[1] == "debug")
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// How to start flowd with no systemd unit: the per-user development daemon
/// (`docs/technical/daemon.md` §9.2, `lazy-spawn.md` §8). Appended to every
/// "flowd is not running" refusal so the message is not only about the system
/// service.
pub const DEV_DAEMON_HINT: &str = "No system service? Start the per-user development daemon: \
    `scripts/install-flowd.sh --profile developer --prefix ~/.local/flowd`, then \
    `flowd --config ~/.local/flowd/etc/flowd/config.yaml &` (or set FLOWD_BIN to a built flowd \
    and re-run: the client starts it itself). See docs/technical/daemon.md section 9.2.";

/// The fixed refusal `docs/technical/daemon.md` §4 specifies for a socket
/// flowd is not listening on: "Socket unreachable ... is a refusal by the
/// client, before any request." `caller_command` is the command name to name
/// in the second line (e.g. `"forgectl ci-exec"`).
fn unreachable_message(
    socket_path: &Path,
    caller_command: &str,
    io_error: &std::io::Error,
) -> String {
    format!(
        "flowd is not running or not reachable at {} ({io_error}).\n  This command needs it: {}.\n  \
         Check: systemctl status flowd; is this uid in group flowd-clients?\n  {}",
        socket_path.display(),
        caller_command,
        DEV_DAEMON_HINT
    )
}

/// The `Protocol` error for a request that could not be written after the
/// connection had already succeeded — including an oversized request frame,
/// which [`wire::write_frame`]'s size check now refuses up front instead of
/// only on the read side after execution. The socket demonstrably was
/// reachable (connect succeeded), so this is a request/protocol failure,
/// never an "unreachable" condition
/// (`flowd-v1-boundary-repairs` criterion 4).
fn request_write_error(socket_path: &Path, io_error: &std::io::Error) -> String {
    format!(
        "could not write the request frame to flowd at {} ({io_error}).\n  \
         This is not an 'unreachable' condition — the socket answered and the request is \
         being refused here, before any execution.",
        socket_path.display()
    )
}

/// The `Protocol` error for a response that never arrived after a
/// successfully-written request. A read failure on an established exchange is
/// not "flowd is not running": the socket demonstrably was reachable and the
/// request was written, so the loss happened in the exchange itself — flowd
/// closed the connection without a response, or the response frame was
/// refused past this protocol's [`wire::MAX_FRAME_BYTES`] limit. Naming it a
/// protocol/transport failure is exactly the honest classification this
/// feature's criterion demands ("the client read error is not classified as
/// unreachable").
fn response_read_error(socket_path: &Path, io_error: &std::io::Error) -> String {
    format!(
        "flowd did not send a response on the established connection at {} ({io_error}).\n  \
         This is not an 'unreachable' condition — the socket answered and the request was \
         written; the exchange failed or the response was refused for exceeding the frame limit.",
        socket_path.display()
    )
}

/// Speak `docs/technical/daemon.md` §4's `run_step` protocol: send `args` to
/// flowd at `socket_path` and return the finished run, or why it did not
/// happen. `caller_command` names the command in the socket-unreachable
/// message (criterion 12) — the client refuses by name before any request is
/// sent, with no fallback to an in-process path.
///
/// `socket_path` is configuration, not a constant (criterion 2 of
/// `flowd-bound-scaffold`, carried into this feature): the real caller reads
/// it from `Config::flowd_socket`.
pub fn run_step(
    args: RunStepArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<RanStep, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: args.step_id.to_string(),
        capabilities: args.capabilities.to_vec(),
        secrets: args.secrets.to_vec(),
        sandbox: Some(args.sandbox.clone()),
        commands: args.commands.to_vec(),
        workdir: args.workdir.display().to_string(),
        env: args.env.to_vec(),
        cache: args.cache.to_vec(),
        cache_root: args.cache_root.map(|p| p.display().to_string()),
        run_id: args.run_id.to_string(),
        project: args.project.to_string(),
        sha: args.sha.to_string(),
        workflow_hash: args.workflow_hash.to_string(),
        workflow_source: args.workflow_source.to_string(),
        group: args.group.to_string(),
        dry_run: false,
        session_token: None,
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::RunStepResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::RunStepResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::RunStepResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            container_bytes,
            failed_command,
            cache_partitions,
        } => Ok(RanStep {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            container_bytes,
            failed_command,
            cache_partitions,
        }),
        wire::RunStepResponse::WouldRun { .. } => Err(BoundError::Protocol(
            "flowd answered would_run to a request that did not set dry_run".to_string(),
        )),
    }
}

/// A caller's request to ask flowd whether it would grant a step's exact
/// capability/secret request right now, without running anything —
/// `docs/technical/daemon.md` §4's `dry_run` amendment
/// (`workctl-flow-show-dry-run`). The one non-acting request the wire
/// protocol defines: flowd performs the peer check and grant resolution and
/// builds the `SandboxConfig` it would use, then stops.
pub struct DryRunArgs<'a> {
    pub step_id: &'a str,
    pub capabilities: &'a [String],
    pub secrets: &'a [String],
    /// The `SandboxConfig` the caller would use if this step actually ran —
    /// same meaning as [`RunStepArgs::sandbox`]. Always required: a step
    /// with nothing confining it is never sent here at all (see
    /// `forge_ci::exec::RunExecutor::dry_run_step`, which answers that case
    /// locally, with no round trip).
    pub sandbox: &'a SandboxConfig,
    /// For `SecretGrant.project` matching; empty for a caller with no
    /// project concept (a bare `workctl` flow step), same as
    /// [`RunStepArgs::project`].
    pub project: &'a str,
}

/// What flowd would do — `docs/technical/daemon.md` §4's `would_run`
/// response. Nothing here was acted on: no secrets directory, no image
/// resolution, no spawn, no run-ledger line.
#[derive(Debug, Clone)]
pub struct WouldRun {
    pub sandbox: SandboxConfig,
    /// Secret *names* flowd would grant — never values.
    pub secrets: Vec<String>,
    pub network: bool,
}

/// `flowd-stale-executor-refused`: ask the daemon on `socket_path` which
/// build it is. `Ok(None)` means the daemon answered but does not know the
/// request kind — it predates the field, which is the answer "older than any
/// client that asks". `Err` is unreachable or a protocol failure.
pub fn server_info(
    socket_path: &Path,
    caller_command: &str,
) -> Result<Option<wire::ServerInfoResponse>, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::ServerInfoRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::SERVER_INFO_KIND.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(info) = serde_json::from_slice::<wire::ServerInfoResponse>(&response_bytes) {
        return Ok(Some(info));
    }
    match serde_json::from_slice::<wire::RunStepResponse>(&response_bytes) {
        Ok(wire::RunStepResponse::Error { message, .. })
            if message.contains("unknown request kind") =>
        {
            Ok(None)
        }
        Ok(other) => Err(BoundError::Protocol(format!(
            "unexpected answer to server_info: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode server_info response: {e}"
        ))),
    }
}

/// Speak `docs/technical/daemon.md` §4's `run_step` protocol with
/// `dry_run: true` set: send `args` to flowd at `socket_path` and return
/// what it would do, or why it would refuse, or why it could not be asked at
/// all. `caller_command` names the command in the socket-unreachable
/// message, the same contract [`run_step`] and [`gate`] already honour — no
/// fallback to any local guess, ever.
pub fn dry_run(
    args: DryRunArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<WouldRun, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: args.step_id.to_string(),
        capabilities: args.capabilities.to_vec(),
        secrets: args.secrets.to_vec(),
        sandbox: Some(args.sandbox.clone()),
        commands: Vec::new(),
        workdir: String::new(),
        env: Vec::new(),
        cache: Vec::new(),
        cache_root: None,
        run_id: String::new(),
        project: args.project.to_string(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: true,
        session_token: None,
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::RunStepResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::RunStepResponse::WouldRun {
            sandbox,
            secrets,
            network,
        } => Ok(WouldRun {
            sandbox,
            secrets,
            network,
        }),
        wire::RunStepResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::RunStepResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::RunStepResponse::Ran { .. } => Err(BoundError::Protocol(
            "flowd answered ran to a dry_run request".to_string(),
        )),
    }
}

/// A caller's request to perform one gate-family action
/// (`docs/technical/daemon.md` §4, §7 — `flowd-gate-authority`).
pub struct GateArgs<'a> {
    /// `set-ci` | `set-review` | `merge-feature` | `set-default-branch` |
    /// `import`, spelled the way the command is typed.
    pub command: &'a str,
    pub project: &'a str,
    /// Empty for `import`, which names no single feature.
    pub feature_id: &'a str,
    pub repo: &'a Path,
    pub args: serde_json::Value,
}

/// What flowd did — `docs/technical/daemon.md` §4's `done` response. `output`
/// is command-specific: for `merge-feature`, the pushed trunk sha; for the
/// other four, a short echo, unused by the caller beyond logging.
#[derive(Debug, Clone)]
pub struct GateOutcome {
    pub output: String,
}

/// Speak `docs/technical/daemon.md` §4's `gate` protocol: send `args` to
/// flowd at `socket_path` and return what it did, or why it did not.
/// `caller_command` names the command in the socket-unreachable message, the
/// same contract [`run_step`] already honours — no fallback to any local
/// check, ever (§4, §8: "flowd not running ... There is no fallback to an
/// in-process path").
pub fn gate(
    args: GateArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<GateOutcome, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: args.command.to_string(),
        project: args.project.to_string(),
        feature_id: args.feature_id.to_string(),
        repo: args.repo.display().to_string(),
        args: args.args,
        session_token: None,
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::GateResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::GateResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::GateResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::GateResponse::Done { output } => Ok(GateOutcome { output }),
    }
}

/// Whether `socket_path` currently answers a connection attempt — used as a
/// zero-cost preflight by a caller (`crate::exec::ci_exec`) that wants to
/// refuse before doing any other work (making a worktree, taking a slot) when
/// flowd is plainly down, mirroring `forge_sandbox::refuse_without_docker`'s
/// role in the same function. [`run_step`] performs the identical check on
/// its own connect call, so this is an optimization, not the only place the
/// refusal can happen.
pub fn refuse_if_unreachable(socket_path: &Path, caller_command: &str) -> Result<(), String> {
    use std::os::unix::net::UnixStream;
    match UnixStream::connect(socket_path) {
        Ok(_) => Ok(()),
        Err(e) => Err(unreachable_message(socket_path, caller_command, &e)),
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_800cfc7a() {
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
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};
    use std::path::PathBuf;

    /// A minimal fake flowd: accepts exactly one connection, reads one
    /// frame, replies with the given response, then closes — enough to
    /// exercise [`run_step`]'s framing and response handling without
    /// depending on `crates/flowd` (this crate cannot depend on a binary
    /// crate; `crates/flowd`'s own tests separately prove the real server
    /// speaks the same shapes).
    fn serve_once(
        socket_path: &Path,
        respond: impl FnOnce(wire::RunStepRequest) -> wire::RunStepResponse + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(socket_path).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _addr) = listener.accept().unwrap();
            let bytes = wire::read_frame(&mut conn).unwrap();
            let request: wire::RunStepRequest = serde_json::from_slice(&bytes).unwrap();
            let response = respond(request);
            let payload = serde_json::to_vec(&response).unwrap();
            wire::write_frame(&mut conn, &payload).unwrap();
        })
    }

    /// Returns the scratch directory alongside the socket path so the
    /// caller can bind the latter to a local variable for the rest of the
    /// test — dropping the former (removing the directory, per
    /// [`ScratchDir`]'s own `Drop`) deletes the socket file too, so it must
    /// outlive every use of the path this function returns.
    fn scratch_socket(name: &str) -> (ScratchDir, PathBuf) {
        let dir = ScratchDir::new(name);
        let socket_path = dir.join("flowd.sock");
        (dir, socket_path)
    }

    fn args<'a>(
        sandbox: &'a SandboxConfig,
        commands: &'a [String],
        workdir: &'a Path,
    ) -> RunStepArgs<'a> {
        RunStepArgs {
            step_id: "fetch",
            capabilities: &[],
            secrets: &[],
            sandbox,
            commands,
            workdir,
            env: &[],
            cache: &[],
            cache_root: None,
            run_id: "run-1",
            project: "",
            sha: "",
            workflow_hash: "",
            workflow_source: "",
            group: "",
        }
    }

    #[test]
    fn run_step_turns_a_refused_response_into_a_refusal_error() {
        let (_scratch, socket_path) = scratch_socket("refused");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Refused {
            reason: "step 'fetch' declares capability 'network', which is not granted".to_string(),
            fix: Some("add to /etc/flowd/config.yaml: ...".to_string()),
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["true".to_string()];
        let workdir = PathBuf::from("/tmp");
        let err = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap_err();
        match err {
            BoundError::Refused(r) => {
                assert!(r.reason.contains("network"), "{}", r.reason);
                assert!(r.fix.is_some());
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn run_step_turns_a_ran_response_into_a_ran_step() {
        let (_scratch, socket_path) = scratch_socket("ran");
        let handle = serve_once(&socket_path, |req| {
            assert_eq!(req.step_id, "fetch");
            assert_eq!(req.commands, vec!["true".to_string()]);
            wire::RunStepResponse::Ran {
                exit_code: Some(0),
                stdout: "hi".to_string(),
                stderr: String::new(),
                duration_ms: 42,
                container_bytes: Some(1024),
                failed_command: None,
                cache_partitions: Vec::new(),
            }
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["true".to_string()];
        let workdir = PathBuf::from("/tmp");
        let ran = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap();
        assert_eq!(ran.exit_code, Some(0));
        assert_eq!(ran.stdout, "hi");
        assert_eq!(ran.duration_ms, 42);
        assert_eq!(ran.container_bytes, Some(1024));
        handle.join().unwrap();
    }

    #[test]
    fn run_step_turns_an_error_response_into_a_flowd_error() {
        let (_scratch, socket_path) = scratch_socket("error");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Error {
            error_kind: "docker".to_string(),
            message: "docker daemon unreachable".to_string(),
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["true".to_string()];
        let workdir = PathBuf::from("/tmp");
        let err = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap_err();
        match err {
            BoundError::Flowd {
                error_kind,
                message,
            } => {
                assert_eq!(error_kind, "docker");
                assert!(message.contains("docker"));
            }
            other => panic!("expected Flowd, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn run_step_refuses_by_name_when_the_socket_does_not_exist() {
        let socket_path = {
            sweep_dead_scratch_dirs_800cfc7a();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-bound-test-{}-nonexistent.sock",
            std::process::id()
        ));
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["true".to_string()];
        let workdir = PathBuf::from("/tmp");
        let err = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap_err();
        match err {
            BoundError::Unreachable(msg) => {
                assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
                assert!(msg.contains("forgectl ci-exec"), "{}", msg);
                assert!(msg.contains("systemctl status flowd"), "{}", msg);
                assert!(msg.contains("per-user development daemon"), "{}", msg);
                assert!(msg.contains("--profile developer"), "{}", msg);
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    // ---- dry_run (`workctl-flow-show-dry-run`) ----

    fn dry_run_args<'a>(sandbox: &'a SandboxConfig) -> DryRunArgs<'a> {
        DryRunArgs {
            step_id: "fetch",
            capabilities: &[],
            secrets: &[],
            sandbox,
            project: "",
        }
    }

    #[test]
    fn dry_run_sends_the_flag_true_and_never_sends_run_step_with_it_unset() {
        let (_scratch, socket_path) = scratch_socket("dry-run-flag");
        let handle = serve_once(&socket_path, |req| {
            assert!(req.dry_run, "dry_run must ask for dry_run: true");
            assert!(
                req.commands.is_empty(),
                "a dry_run request has nothing to run: {:?}",
                req.commands
            );
            wire::RunStepResponse::WouldRun {
                sandbox: SandboxConfig {
                    image: "ci:1".to_string(),
                    ..Default::default()
                },
                secrets: vec![],
                network: false,
            }
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let would_run = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap();
        assert_eq!(would_run.sandbox.image, "ci:1");
        assert!(!would_run.network);
        assert!(would_run.secrets.is_empty());
        handle.join().unwrap();
    }

    #[test]
    fn dry_run_turns_a_would_run_response_into_a_would_run_outcome() {
        let (_scratch, socket_path) = scratch_socket("dry-run-would-run");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::WouldRun {
            sandbox: SandboxConfig {
                image: "ci:1".to_string(),
                network: "forgectl-egress".to_string(),
                ..Default::default()
            },
            secrets: vec!["registry-token".to_string()],
            network: true,
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let would_run = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap();
        assert_eq!(would_run.sandbox.network, "forgectl-egress");
        assert!(would_run.network);
        assert_eq!(would_run.secrets, vec!["registry-token".to_string()]);
        handle.join().unwrap();
    }

    #[test]
    fn dry_run_turns_a_refused_response_into_a_refusal_error_with_flowds_own_reason() {
        let (_scratch, socket_path) = scratch_socket("dry-run-refused");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Refused {
            reason: "step 'fetch' declares capability 'network', which is not granted".to_string(),
            fix: Some("add to /etc/flowd/config.yaml: ...".to_string()),
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
        match err {
            BoundError::Refused(r) => {
                assert!(r.reason.contains("network"), "{}", r.reason);
                assert!(r.fix.is_some());
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn dry_run_never_causes_a_ran_response_and_refuses_one_as_a_protocol_error() {
        let (_scratch, socket_path) = scratch_socket("dry-run-unexpected-ran");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Ran {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            container_bytes: None,
            failed_command: None,
            cache_partitions: Vec::new(),
        });
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
        assert!(matches!(err, BoundError::Protocol(_)), "{err:?}");
        handle.join().unwrap();
    }

    #[test]
    fn dry_run_refuses_by_name_when_the_socket_does_not_exist() {
        let socket_path = {
            sweep_dead_scratch_dirs_800cfc7a();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-bound-test-{}-dry-run-nonexistent.sock",
            std::process::id()
        ));
        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let err = dry_run(dry_run_args(&sandbox), &socket_path, "workctl flow show").unwrap_err();
        match err {
            BoundError::Unreachable(msg) => {
                assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
                assert!(msg.contains("workctl flow show"), "{}", msg);
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    // ---- gate (`flowd-gate-authority`) ----

    fn serve_gate_once(
        socket_path: &Path,
        respond: impl FnOnce(wire::GateRequest) -> wire::GateResponse + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(socket_path).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _addr) = listener.accept().unwrap();
            let bytes = wire::read_frame(&mut conn).unwrap();
            let request: wire::GateRequest = serde_json::from_slice(&bytes).unwrap();
            let response = respond(request);
            let payload = serde_json::to_vec(&response).unwrap();
            wire::write_frame(&mut conn, &payload).unwrap();
        })
    }

    #[test]
    fn gate_turns_a_done_response_into_a_gate_outcome() {
        let (_scratch, socket_path) = scratch_socket("gate-done");
        let handle = serve_gate_once(&socket_path, |req| {
            assert_eq!(req.command, "merge-feature");
            assert_eq!(req.project, "ctl");
            assert_eq!(req.feature_id, "flowd-gate-authority");
            wire::GateResponse::Done {
                output: "pushed arbiter/main 6926e54..c4927b5".to_string(),
            }
        });
        let outcome = gate(
            GateArgs {
                command: "merge-feature",
                project: "ctl",
                feature_id: "flowd-gate-authority",
                repo: Path::new("/tmp/repo"),
                args: serde_json::json!({"head_sha": "6926e54"}),
            },
            &socket_path,
            "forgectl merge-feature",
        )
        .unwrap();
        assert!(outcome.output.contains("c4927b5"));
        handle.join().unwrap();
    }

    #[test]
    fn gate_turns_a_refused_response_into_a_refusal_error() {
        let (_scratch, socket_path) = scratch_socket("gate-refused");
        let handle = serve_gate_once(&socket_path, |_req| wire::GateResponse::Refused {
            reason: "no policy entry for uid 1000".to_string(),
            fix: Some("add to /etc/flowd/policy.yaml: ...".to_string()),
        });
        let err = gate(
            GateArgs {
                command: "merge-feature",
                project: "ctl",
                feature_id: "f1",
                repo: Path::new("/tmp/repo"),
                args: serde_json::json!({}),
            },
            &socket_path,
            "forgectl merge-feature",
        )
        .unwrap_err();
        match err {
            BoundError::Refused(r) => {
                assert!(r.reason.contains("policy"), "{}", r.reason);
                assert!(r.fix.is_some());
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn gate_turns_an_error_response_into_a_flowd_error() {
        let (_scratch, socket_path) = scratch_socket("gate-error");
        let handle = serve_gate_once(&socket_path, |_req| wire::GateResponse::Error {
            error_kind: "internal".to_string(),
            message: "trunk moved: rejected".to_string(),
        });
        let err = gate(
            GateArgs {
                command: "merge-feature",
                project: "ctl",
                feature_id: "f1",
                repo: Path::new("/tmp/repo"),
                args: serde_json::json!({}),
            },
            &socket_path,
            "forgectl merge-feature",
        )
        .unwrap_err();
        match err {
            BoundError::Flowd {
                error_kind,
                message,
            } => {
                assert_eq!(error_kind, "internal");
                assert!(message.contains("trunk moved"));
            }
            other => panic!("expected Flowd, got {other:?}"),
        }
        handle.join().unwrap();
    }

    #[test]
    fn gate_refuses_by_name_when_the_socket_does_not_exist() {
        let socket_path = {
            sweep_dead_scratch_dirs_800cfc7a();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-bound-test-{}-gate-nonexistent.sock",
            std::process::id()
        ));
        let err = gate(
            GateArgs {
                command: "merge-feature",
                project: "ctl",
                feature_id: "f1",
                repo: Path::new("/tmp/repo"),
                args: serde_json::json!({}),
            },
            &socket_path,
            "forgectl merge-feature",
        )
        .unwrap_err();
        match err {
            BoundError::Unreachable(msg) => {
                assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
                assert!(msg.contains("forgectl merge-feature"), "{}", msg);
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    #[test]
    fn refuse_if_unreachable_matches_run_steps_own_detection() {
        let socket_path = {
            sweep_dead_scratch_dirs_800cfc7a();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-bound-test-{}-preflight-nonexistent.sock",
            std::process::id()
        ));
        let err = refuse_if_unreachable(&socket_path, "forgectl ci-exec").unwrap_err();
        assert!(err.contains(&socket_path.display().to_string()), "{}", err);
        assert!(err.contains("forgectl ci-exec"), "{}", err);
    }

    #[test]
    fn write_frame_then_read_frame_round_trips() {
        let (mut a, mut b) = StdUnixStream::pair().unwrap();
        wire::write_frame(&mut a, b"hello").unwrap();
        let got = wire::read_frame(&mut b).unwrap();
        assert_eq!(got, b"hello");
    }

    #[test]
    fn read_frame_rejects_a_length_over_the_16mib_cap() {
        let (mut a, mut b) = StdUnixStream::pair().unwrap();
        // Claim a 32 MiB frame without sending one — read_frame must refuse
        // before trying to allocate/read that much.
        a.write_all(&(32u32 * 1024 * 1024).to_be_bytes()).unwrap();
        let err = wire::read_frame(&mut b).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    // ---- lazy spawn (`docs/technical/lazy-spawn.md`) ----

    /// A scratch directory scoped to one test invocation, for fixtures
    /// (binaries to resolve, sockets to bind) that must not be visible to
    /// any other test.
    ///
    /// `bound-stale-socket-test-flaky-under-parallel-suite`: this file's own
    /// `claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process`
    /// was seen once to fail with `Err(AlreadyServing)` under a full `cargo
    /// test --workspace` run, immediately after a prior run had left real
    /// fixture processes (`crates/ci/tests/lazy_spawn.rs`'s
    /// `fake-flowd-fixture-copy`, a *different* crate's tests, sharing this
    /// same host's `/tmp`) still alive in the background. The name+pid+nanos
    /// path below was already effectively unique per invocation (confirmed:
    /// 200k back-to-back `SystemTime::now()` calls on this host never
    /// repeated a nanosecond), so a same-name collision was never the literal
    /// mechanism — but the fix `lazy-spawn.md`'s reviewers asked for either
    /// way is to stop *trusting* a path is empty and start *making* it empty:
    /// clearing on the way in, exactly as `workctl`'s own `TempStore` fixture
    /// already does for the identical reason (see its doc comment in
    /// `workctl/src/tests/flow.rs`) — "a run killed mid-test would otherwise
    /// leave [something] behind, and the next run ... would load somebody
    /// else's" — plus clearing again on the way out via `Drop`, so a test
    /// never leaves a scratch directory, a socket file, or (had one been
    /// created here) a process's mount point behind on a host shared with
    /// other users, panic or no.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> ScratchDir {
            let dir = {
                sweep_dead_scratch_dirs_800cfc7a();
                std::env::temp_dir()
            }
            .join(format!(
                "flowd-lazy-spawn-test-{}-{}-{name}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            // Cleared on the way in as well as the way out: whatever this
            // test's own assertions assume about this path (empty, or
            // containing exactly the fixture the test itself just wrote)
            // must be true because this call just made it true, not because
            // nothing else was ever expected to touch it.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            ScratchDir(dir)
        }
    }

    impl std::ops::Deref for ScratchDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes an executable file at `path` (any content — resolution only
    /// checks "exists and executable", per §3) and returns it.
    fn touch_executable(path: &Path) -> PathBuf {
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }

    fn touch_nonexecutable(path: &Path) -> PathBuf {
        std::fs::write(path, b"not executable").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        path.to_path_buf()
    }

    // -- binary resolution: pure, no ambient env, no ENV_LOCK needed --

    #[test]
    fn flowd_bin_override_wins_even_when_a_release_build_also_exists() {
        let dir = ScratchDir::new("flowd-bin-wins");
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(repo_root.join("target/release")).unwrap();
        let release = touch_executable(&repo_root.join("target/release/flowd"));
        let explicit = touch_executable(&dir.join("my-flowd"));

        let resolved = resolve_flowd_binary(Some(&explicit), Some(&repo_root), None);
        assert_eq!(resolved, Some(explicit));
        assert_ne!(resolved, Some(release));
    }

    #[test]
    fn unset_flowd_bin_prefers_release_build_over_path() {
        let dir = ScratchDir::new("release-over-path");
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(repo_root.join("target/release")).unwrap();
        let release = touch_executable(&repo_root.join("target/release/flowd"));

        let path_dir = dir.join("path-bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        touch_executable(&path_dir.join("flowd"));
        let path_var = std::ffi::OsString::from(path_dir.as_os_str());

        let resolved = resolve_flowd_binary(None, Some(&repo_root), Some(&path_var));
        assert_eq!(resolved, Some(release));
    }

    #[test]
    fn path_is_used_when_no_override_and_no_release_build_exist() {
        let dir = ScratchDir::new("path-fallback");
        let repo_root = dir.join("repo-with-no-target-dir");
        std::fs::create_dir_all(&repo_root).unwrap();

        let path_dir = dir.join("path-bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        let on_path = touch_executable(&path_dir.join("flowd"));
        let path_var = std::ffi::OsString::from(path_dir.as_os_str());

        let resolved = resolve_flowd_binary(None, Some(&repo_root), Some(&path_var));
        assert_eq!(resolved, Some(on_path));
    }

    #[test]
    fn an_explicit_flowd_bin_that_is_unusable_disables_every_fallback() {
        let dir = ScratchDir::new("flowd-bin-explicit-missing");
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(repo_root.join("target/release")).unwrap();
        let release = touch_executable(&repo_root.join("target/release/flowd"));
        let missing = dir.join("nowhere").join("flowd");
        let path_var = std::env::join_paths([release.parent().unwrap()]).unwrap();
        assert_eq!(
            resolve_flowd_binary(Some(&missing), Some(&repo_root), Some(&path_var)),
            None,
            "a set FLOWD_BIN that does not exist must not fall through to {}",
            release.display()
        );
    }

    #[test]
    fn target_debug_is_excluded_at_every_position() {
        let dir = ScratchDir::new("debug-excluded");

        // Position 1: an explicit $FLOWD_BIN pointed at a debug build.
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(repo_root.join("target/debug")).unwrap();
        let debug_bin = touch_executable(&repo_root.join("target/debug/flowd"));
        assert_eq!(resolve_flowd_binary(Some(&debug_bin), None, None), None);

        // Position 2: <repo-root>/target/release/flowd absent, only a debug
        // build under the same repo root — never falls back to it.
        assert_eq!(resolve_flowd_binary(None, Some(&repo_root), None), None);

        // Position 3: $PATH resolves only into a target/debug directory.
        let path_var = std::ffi::OsString::from(repo_root.join("target/debug").as_os_str());
        assert_eq!(resolve_flowd_binary(None, None, Some(&path_var)), None);
    }

    #[test]
    fn a_nonexecutable_file_at_flowd_bin_is_not_used() {
        let dir = ScratchDir::new("nonexec");
        let not_exec = touch_nonexecutable(&dir.join("flowd"));
        assert_eq!(resolve_flowd_binary(Some(&not_exec), None, None), None);
    }

    #[test]
    fn no_binary_anywhere_resolves_to_none() {
        let dir = ScratchDir::new("nothing-anywhere");
        let repo_root = dir.join("repo-with-nothing-built");
        std::fs::create_dir_all(&repo_root).unwrap();
        let empty_path_dir = dir.join("empty-path");
        std::fs::create_dir_all(&empty_path_dir).unwrap();
        let path_var = std::ffi::OsString::from(empty_path_dir.as_os_str());

        assert_eq!(
            resolve_flowd_binary(None, Some(&repo_root), Some(&path_var)),
            None
        );
    }

    // -- claim_unix_socket: the bind()-as-mutex primitive (§4) --

    #[test]
    fn claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process() {
        let dir = ScratchDir::new("claim-stale");
        let socket_path = dir.join("flowd.sock");
        {
            // Bind once, then drop without unlinking — `UnixListener`'s
            // `Drop` does not remove the path, which is exactly what
            // simulates a crashed process leaving a socket file behind
            // (`daemon.md` §8).
            let _listener = UnixListener::bind(&socket_path).unwrap();
        }
        assert!(socket_path.exists());
        let claimed = claim_unix_socket(&socket_path);
        assert!(claimed.is_ok(), "{claimed:?}");
    }

    #[test]
    fn claim_unix_socket_does_not_clobber_a_live_socket() {
        let dir = ScratchDir::new("claim-live");
        let socket_path = dir.join("flowd.sock");
        let live = UnixListener::bind(&socket_path).unwrap();

        let result = claim_unix_socket(&socket_path);
        assert!(
            matches!(result, Err(ClaimError::AlreadyServing)),
            "{result:?}"
        );

        // The original listener must still be the one actually bound — not
        // deleted-then-replaced by the loser's own attempt.
        let mut client = StdUnixStream::connect(&socket_path).unwrap();
        client.write_all(b"probe").unwrap();
        // `claim_unix_socket`'s own liveness probe (the `connect()` it made
        // to decide `AlreadyServing`) is itself a queued, empty connection
        // in `live`'s own backlog — `accept()` may hand that one back
        // first, so skip anything that is not our own "probe" write rather
        // than assuming accept order.
        loop {
            let (mut server_side, _addr) = live.accept().unwrap();
            let mut buf = [0u8; 5];
            if server_side.read_exact(&mut buf).is_ok() {
                assert_eq!(&buf, b"probe");
                break;
            }
        }
    }

    #[test]
    fn claim_unix_socket_race_exactly_one_of_many_wins() {
        let dir = ScratchDir::new("claim-race");
        let socket_path = std::sync::Arc::new(dir.join("flowd.sock"));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let socket_path = std::sync::Arc::clone(&socket_path);
                std::thread::spawn(move || claim_unix_socket(&socket_path))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let winners = results.iter().filter(|r| r.is_ok()).count();
        let losers = results
            .iter()
            .filter(|r| matches!(r, Err(ClaimError::AlreadyServing)))
            .count();
        assert_eq!(winners, 1, "{results:?}");
        assert_eq!(losers, 7, "{results:?}");
    }

    // `forge_ci::lazy_spawn`'s own tests (`crates/ci/tests/lazy_spawn.rs`)
    // cover the auto-spawn orchestration end to end, including "no binary
    // anywhere still gets the unchanged fixed refusal" — that behavior lives
    // one crate up now (see this module's own doc comment on why), so there
    // is nothing left to test at that level here beyond what the pure
    // `resolve_flowd_binary` and `claim_unix_socket` tests above already
    // cover.

    // ---- `flowd-v1-boundary-repairs` criterion 4: honest frame limits ----

    /// The write side of the 16 MiB frame cap: a payload at or under
    /// `MAX_FRAME_BYTES` goes through untouched, a payload one byte over is
    /// refused by name **before** a single byte reaches the wire. This is the
    /// fixed, bounded failure mode criterion 4 requires — an oversized
    /// serialized result is not emitted as a half-written frame whose length
    /// prefix claims more than the reader is allowed to take.
    #[test]
    fn write_frame_refuses_a_payload_over_max_frame_bytes_before_writing() {
        let mut sink = Vec::new();

        let at_limit = vec![0u8; wire::MAX_FRAME_BYTES as usize];
        wire::write_frame(&mut sink, &at_limit).unwrap();
        assert_eq!(sink.len(), 4 + wire::MAX_FRAME_BYTES as usize);

        let mut ground = Vec::new();
        let over_limit = vec![0u8; wire::MAX_FRAME_BYTES as usize + 1];
        let err = wire::write_frame(&mut ground, &over_limit).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("16777216-byte limit"),
            "the refusal must name the cap, got: {err}"
        );
        assert!(
            ground.is_empty(),
            "an oversized frame must be refused before writing a single byte"
        );
    }

    /// Criterion 4's client-side half: a request whose serialized frame
    /// would exceed the cap is refused **before execution** — `run_step`
    /// fails locally at the write, nothing is delivered to the socket, and
    /// the classification is `Protocol` (this end refused it), never
    /// `Unreachable`.
    #[test]
    fn an_oversized_request_is_refused_client_side_before_any_execution() {
        let (_scratch, socket_path) = scratch_socket("oversized-request");
        // A real listener exists — so connect() succeeds and the only way
        // `run_step` can fail is its own pre-write size refusal, not an
        // unreachable socket.
        let listener = UnixListener::bind(&socket_path).unwrap();

        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["x".repeat(wire::MAX_FRAME_BYTES as usize + 1)];
        let workdir = PathBuf::from("/tmp");
        let err = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap_err();
        match err {
            BoundError::Protocol(msg) => {
                assert!(msg.contains("exceeds the 16777216-byte limit"), "{msg}");
                assert!(msg.contains("before any execution"), "{msg}");
                assert!(msg.contains("not an 'unreachable' condition"), "{msg}");
            }
            BoundError::Unreachable(_) => panic!(
                "an oversized request refused locally is Protocol (this end refused it), \
                 never Unreachable"
            ),
            other => panic!("expected Protocol, got {other:?}"),
        }

        // Nothing reached the server side: the queued connection (Linux keeps
        // the connected-but-unaccepted peer in the backlog) carries no bytes —
        // an EOF read before a single frame byte. (Reader side is that
        // connection; writer side is the client stream `run_step` just
        // dropped.)
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match listener.accept() {
                Ok((mut conn, _addr)) => {
                    let mut buf = [0u8; 16];
                    let n = conn.read(&mut buf).unwrap();
                    assert_eq!(
                        n, 0,
                        "no frame byte may reach the server for an oversized request"
                    );
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the client connection never reached the backlog"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        }
    }

    /// Criterion 4's other half: a read failure inside an *established*
    /// exchange — flowd demonstrably answered (it accepted the connection
    /// and read the request), then the connection closed without a response —
    /// is `Protocol`, never `Unreachable` ("flowd is not running"). The
    /// socket-unreachable diagnosis is exactly wrong for this case, and the
    /// test pins that the classification no longer collapses the two.
    #[test]
    fn run_step_read_failure_after_a_successful_write_is_protocol_not_unreachable() {
        let (_scratch, socket_path) = scratch_socket("read-failure");
        let listener = UnixListener::bind(&socket_path).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _addr) = listener.accept().unwrap();
            // Read the request, then die without answering — flowd accepted
            // the exchange and disappeared mid-way.
            let _ = wire::read_frame(&mut conn);
            drop(conn);
        });

        let sandbox = SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        };
        let commands = vec!["true".to_string()];
        let workdir = PathBuf::from("/tmp");
        let err = run_step(
            args(&sandbox, &commands, &workdir),
            &socket_path,
            "forgectl ci-exec",
        )
        .unwrap_err();
        match err {
            BoundError::Protocol(msg) => {
                assert!(msg.contains("not an 'unreachable' condition"), "{msg}");
                assert!(msg.contains("response"), "{msg}");
            }
            BoundError::Unreachable(_) => panic!(
                "a read failure on an exchange flowd already acknowledged must be Protocol, \
                 not Unreachable"
            ),
            other => panic!("expected Protocol, got {other:?}"),
        }
    }
}

// The claim-lock tests live in their own file to keep this one under the
// 2000-line navigation ceiling.
#[cfg(test)]
#[path = "bound_claim_tests.rs"]
mod claim_tests;
