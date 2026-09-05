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

use crate::cache::CacheMount;
use crate::types::SandboxConfig;
use std::path::Path;

/// A caller's request to run a step's already-rendered commands inside
/// flowd's confinement decision (`docs/technical/daemon.md` §6).
pub struct RunStepArgs<'a> {
    pub step_id: &'a str,
    /// Capability names exactly as the step's `capabilities:` list wrote
    /// them.
    pub capabilities: &'a [String],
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
    /// `ci_workflow_hash()`, for the same ledger line; empty on the same
    /// terms as `sha`.
    pub workflow_hash: &'a str,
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
    /// A response flowd sent could not be parsed as this protocol expects
    /// (a length prefix but malformed/foreign JSON, an unrecognized `kind`).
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
        },
        /// §4, unchanged.
        Error { error_kind: String, message: String },
    }

    /// Write one length-prefixed JSON frame: 4-byte big-endian length, then
    /// that many bytes of `serde_json` (§4's framing).
    pub fn write_frame<W: std::io::Write>(writer: &mut W, payload: &[u8]) -> std::io::Result<()> {
        let len = u32::try_from(payload.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frame too large for a u32 length prefix",
            )
        })?;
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
         Check: systemctl status flowd; is this uid in group flowd-clients?",
        socket_path.display(),
        caller_command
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
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let response_bytes = wire::read_frame(&mut stream).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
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
        } => Ok(RanStep {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            container_bytes,
            failed_command,
        }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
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

    fn scratch_socket(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flowd-bound-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("flowd.sock")
    }

    fn args<'a>(
        sandbox: &'a SandboxConfig,
        commands: &'a [String],
        workdir: &'a Path,
    ) -> RunStepArgs<'a> {
        RunStepArgs {
            step_id: "fetch",
            capabilities: &[],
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
        }
    }

    #[test]
    fn run_step_turns_a_refused_response_into_a_refusal_error() {
        let socket_path = scratch_socket("refused");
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
        let socket_path = scratch_socket("ran");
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
        let socket_path = scratch_socket("error");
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
        let socket_path = std::env::temp_dir().join(format!(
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
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    #[test]
    fn refuse_if_unreachable_matches_run_steps_own_detection() {
        let socket_path = std::env::temp_dir().join(format!(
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
}
