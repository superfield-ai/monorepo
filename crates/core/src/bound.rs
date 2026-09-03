//! The client side of flowd's `run_step` request — `BoundRequest`, the
//! sealed [`Bound`], and [`resolve_bound`] — plus the wire types both this
//! module and `crates/flowd` use to speak the same JSON
//! (`docs/technical/daemon.md` §4). `flowd-bound-scaffold`
//! (`docs/technical/flowd.md`'s phased-migration step 1).
//!
//! ## What this module is not, yet
//!
//! [`resolve_bound`] has no caller in this feature — criterion 7 requires
//! `RunExecutor` (`crates/ci/src/exec.rs`) to keep calling
//! `container_capability::resolve` unchanged until `flowd-switch-run-executor`
//! switches it. So everything here is exercised only by this module's own
//! tests until that later feature wires it in. That is deliberate, not an
//! oversight: see this feature's handoff notes on why `container_capability.rs`
//! and its one caller are frozen for this step.
//!
//! ## The one protocol decision this feature had to make that `daemon.md`
//! §4 does not specify
//!
//! §4 enumerates exactly three response kinds — `refused`, `ran`, `error` —
//! written for the *finished* system, where a successful `run_step` always
//! means a container was spawned (`ran` carries `exit_code`,
//! `container_bytes`, and so on). Criterion 1 requires this step to resolve
//! capabilities and answer "a refusal or a `Bound`" *without* spawning
//! anything — there is no run to report `exit_code` or `duration_ms` for.
//! Answering `ran` with fabricated zero/empty fields would be a fabricated
//! run record for a run that never happened, which is worse than deviating
//! from the enumerated set. The conservative, spec-consistent choice made
//! here: a fourth response kind, `bound` (see [`wire::RunStepResponse::Bound`]),
//! used only in this feature and superseded by `ran` the moment
//! `flowd-switch-run-executor` makes flowd actually spawn the container.
//! `refused` and `error` are unchanged from §4 — those two do not depend on
//! whether a container was spawned, so there was nothing to decide for them.

use crate::types::SandboxConfig;
use std::path::{Path, PathBuf};

/// A caller's request to run one step under flowd's confinement decision.
///
/// Deliberately narrow for this feature: only what capability resolution
/// needs (`docs/technical/daemon.md` §6.2-§6.3). `secrets`, `project`,
/// `workdir`, `extra_env`, `run_id` — the rest of §4's `run_step` request —
/// belong to `flowd-secrets` and `flowd-switch-run-executor`, which extend
/// this request rather than this feature guessing their shape early.
pub struct BoundRequest<'a> {
    pub step_id: &'a str,
    /// Capability names exactly as a step's `capabilities:` list wrote
    /// them (`container_capability::ContainerCapability::parse`'s
    /// vocabulary, ported and extended on flowd's side).
    pub capabilities: &'a [String],
    /// The `SandboxConfig` the caller would use if the request is granted —
    /// `None` if there is no step-level `container:` and no caller-supplied
    /// image. Passed in, not recomputed inside `Bound`, so the container
    /// decision `resolve_bound` saw is provably the same one a later spawn
    /// would use (`docs/technical/flowd.md`'s "Proposed design" section,
    /// carried into the daemon).
    pub confining_container: Option<&'a SandboxConfig>,
}

/// One secret's delivery mount. Always empty in this feature's `Bound`
/// values — no `SecretGrant` exists yet (`flowd-secrets`) — kept as a real
/// field now, rather than added later, so `into_sandbox_and_mounts`'s
/// signature does not have to change under `flowd-secrets`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecretMount {
    pub name: String,
    pub host_path: PathBuf,
    pub container_path: PathBuf,
}

/// What a successful [`resolve_bound`] call returns.
///
/// Sealed: both fields are private, and this module exports no public way
/// to construct one other than [`resolve_bound`] succeeding. The only way to
/// use one is [`Bound::into_sandbox_and_mounts`], which consumes `self` and
/// returns both fields together — a caller cannot fetch `secret_mounts` and
/// the sandbox config as two independent steps and let them drift apart.
///
/// # Compile-time enforcement
///
/// Constructing a `Bound` from outside this module — even elsewhere in this
/// crate — fails to compile, because `sandbox`/`secret_mounts` are private
/// and there is no `pub fn new`/public struct-literal path. This is checked
/// by a real doctest, not just asserted in prose:
///
/// ```compile_fail
/// # use forge_core::bound::Bound;
/// let _ = Bound { sandbox: Default::default(), secret_mounts: Vec::new() };
/// ```
#[derive(Debug)]
pub struct Bound {
    sandbox: SandboxConfig,
    secret_mounts: Vec<SecretMount>,
}

impl Bound {
    /// The only way to use a `Bound`. Consumes `self`.
    pub fn into_sandbox_and_mounts(self) -> (SandboxConfig, Vec<SecretMount>) {
        (self.sandbox, self.secret_mounts)
    }
}

/// A policy refusal — `docs/technical/daemon.md` §4's `refused` response.
/// Zero cost on flowd's side: no container was started, no credential
/// touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    pub fix: Option<String>,
}

/// Everything [`resolve_bound`] can fail with.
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
    use super::SecretMount;
    use crate::types::SandboxConfig;
    use serde::{Deserialize, Serialize};

    /// `docs/technical/daemon.md` §4: "Every request carries `protocol: 1`."
    pub const PROTOCOL_VERSION: u32 = 1;

    /// §4's maximum request size: "so a broken client cannot pin memory."
    pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RunStepRequest {
        pub protocol: u32,
        /// Always `"run_step"` in this feature — `daemon.md` §4 also
        /// defines a `"gate"` kind, which `flowd-gate-authority` adds; this
        /// module has no reason to construct one yet.
        pub kind: String,
        pub step_id: String,
        pub capabilities: Vec<String>,
        pub sandbox: Option<SandboxConfig>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum RunStepResponse {
        /// §4, unchanged.
        Refused { reason: String, fix: Option<String> },
        /// Not in §4 — this feature's own addition; see this module's doc
        /// comment ("The one protocol decision..."). Superseded by `ran`
        /// once `flowd-switch-run-executor` actually spawns a container.
        Bound {
            sandbox: SandboxConfig,
            #[serde(default)]
            secret_mounts: Vec<SecretMount>,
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

/// Speak `docs/technical/daemon.md` §4's wire protocol to resolve `request`
/// against flowd's grants at `socket_path`.
///
/// `socket_path` is configuration, not a constant (criterion 2): the real
/// caller reads it from wherever this process's own config keeps it (a
/// `local.json`/`.forgectl.yaml`-shaped field, wired up when
/// `flowd-switch-run-executor` adds the actual call site), not from a
/// hardcoded `/run/flowd/flowd.sock` baked into this function.
pub fn resolve_bound(request: BoundRequest, socket_path: &Path) -> Result<Bound, BoundError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(format!(
            "flowd is not running or not reachable at {} ({e}).\n  Check: systemctl status \
             flowd; is this uid in group flowd-clients?",
            socket_path.display()
        ))
    })?;

    let wire_request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: request.step_id.to_string(),
        capabilities: request.capabilities.to_vec(),
        sandbox: request.confining_container.cloned(),
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Unreachable(format!("failed to send request: {e}")))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Unreachable(format!("failed to read response: {e}")))?;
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
        wire::RunStepResponse::Bound {
            sandbox,
            secret_mounts,
        } => Ok(Bound {
            sandbox,
            secret_mounts,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};

    /// A minimal fake flowd: accepts exactly one connection, reads one
    /// frame, replies with the given response, then closes — enough to
    /// exercise `resolve_bound`'s framing and response handling without
    /// depending on `crates/flowd` (this crate cannot depend on a binary
    /// crate; `crates/flowd`'s own tests separately prove the real server
    /// speaks the same shapes, see `crates/flowd/tests/server.rs`).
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

    #[test]
    fn resolve_bound_turns_a_refused_response_into_a_refusal_error() {
        let socket_path = scratch_socket("refused");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Refused {
            reason: "step 'fetch' declares capability 'network', which is not granted".to_string(),
            fix: Some("add to /etc/flowd/config.yaml: ...".to_string()),
        });
        let request = BoundRequest {
            step_id: "fetch",
            capabilities: &["network".to_string()],
            confining_container: None,
        };
        let err = resolve_bound(request, &socket_path).unwrap_err();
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
    fn resolve_bound_turns_a_bound_response_into_a_usable_bound() {
        let socket_path = scratch_socket("bound");
        let handle = serve_once(&socket_path, |req| {
            assert_eq!(req.step_id, "fetch");
            let sandbox = SandboxConfig {
                image: "ci:1".to_string(),
                network: "bridge".to_string(),
                ..Default::default()
            };
            wire::RunStepResponse::Bound {
                sandbox,
                secret_mounts: Vec::new(),
            }
        });
        let request = BoundRequest {
            step_id: "fetch",
            capabilities: &["network".to_string()],
            confining_container: Some(&SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
        let bound = resolve_bound(request, &socket_path).unwrap();
        let (sandbox, mounts) = bound.into_sandbox_and_mounts();
        assert_eq!(sandbox.network, "bridge");
        assert!(mounts.is_empty());
        handle.join().unwrap();
    }

    #[test]
    fn resolve_bound_turns_an_error_response_into_a_flowd_error() {
        let socket_path = scratch_socket("error");
        let handle = serve_once(&socket_path, |_req| wire::RunStepResponse::Error {
            error_kind: "docker".to_string(),
            message: "docker daemon unreachable".to_string(),
        });
        let request = BoundRequest {
            step_id: "fetch",
            capabilities: &[],
            confining_container: None,
        };
        let err = resolve_bound(request, &socket_path).unwrap_err();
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
    fn resolve_bound_refuses_by_name_when_the_socket_does_not_exist() {
        let socket_path = std::env::temp_dir().join(format!(
            "flowd-bound-test-{}-nonexistent.sock",
            std::process::id()
        ));
        let request = BoundRequest {
            step_id: "fetch",
            capabilities: &[],
            confining_container: None,
        };
        let err = resolve_bound(request, &socket_path).unwrap_err();
        match err {
            BoundError::Unreachable(msg) => {
                assert!(msg.contains(&socket_path.display().to_string()), "{}", msg);
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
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
