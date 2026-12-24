// backend.rs — the fastenv::Backend interface: the typed, versioned contract a
// runtime calls to start and supervise containers.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Runtime contract, version 1")
//   - docs/technical/runtime-architecture/04-fastenv-service.md
//   - docs/technical/runtime-architecture/05-providers.md ("One backend contract")
//
// This module is the interface and its client half. It is not a service: the
// server half of the operations fastenv serves today is `wire_server`
// (`service::serve_v1`), and nothing here claims that a `Native` adapter
// exists. An adapter implements `Backend`, reports its own `Capabilities`, and
// refuses what it has not proven, by field, before any side effect.
// `run_adapter_contract` holds the vectors every adapter passes.
//
// Rules this file keeps:
//   - An operation is `pending`, `succeeded`, `failed` or `unknown`. An
//     `unknown` operation is never retried and never read as success.
//   - A reply lost after the request was written is `unknown`. Only a request
//     that was never written is a safe retry (`BackendError::NotSent`).
//   - Unknown protocol versions and unknown fields are refused by name.
//   - Authority is never a request field. The principal comes from enrollment.
//   - Streams are bounded, cancellable and have a deadline. A slow consumer
//     gets an explicit gap and a closed stream, never a blocked supervisor.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The one protocol major version this module speaks.
pub const PROTOCOL_VERSION: u32 = 1;
/// A request or reply frame larger than this is rejected before it is parsed.
pub const MAX_FRAME_BYTES: usize = 1 << 20;
/// The most items a stream buffers. A larger request is clamped to this.
pub const MAX_STREAM_BUFFER: usize = 1024;
/// The default retry window of a client session.
pub const SESSION_RETRY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Every mutation name, in the order of service-seam.md.
pub const MUTATION_OPS: [&str; 9] = [
    "pull", "create", "prepare", "activate", "replace", "stop", "signal", "exec", "remove",
];

// ---- identifiers -----------------------------------------------------------

/// A refusal to build an identifier from a malformed string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdError {
    pub kind: &'static str,
    pub value: String,
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a valid {}", self.value, self.kind)
    }
}

impl std::error::Error for IdError {}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let want = [8usize, 4, 4, 4, 12];
    parts.len() == 5
        && parts
            .iter()
            .zip(want)
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident, $kind:expr, $ok:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn parse(s: &str) -> Result<$name, IdError> {
                if $ok(s) {
                    Ok($name(s.to_owned()))
                } else {
                    Err(IdError { kind: $kind, value: s.to_owned() })
                }
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = IdError;
            fn try_from(s: String) -> Result<$name, IdError> {
                $name::parse(&s)
            }
        }
        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(
    /// A durable client session. Request IDs belong to one session.
    SessionId, "session id (a UUID)", is_uuid);
id_type!(
    /// A caller-generated request UUID. It names an operation, not a service.
    RequestId, "request id (a UUID)", is_uuid);
id_type!(
    /// A fresh UUID per process start. A service name never stands in for it.
    IncarnationId, "incarnation id (a UUID)", is_uuid);
id_type!(
    /// A deployment label: 1 to 64 of `[A-Za-z0-9_-]`. A label, never authority.
    DeploymentId, "deployment id", is_label);
id_type!(
    /// A service label inside a deployment. A label, never authority.
    ServiceId, "service id", is_label);

/// A monotonically increasing service generation, starting at 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Generation(u64);

impl Generation {
    pub fn new(n: u64) -> Option<Generation> {
        (n >= 1).then_some(Generation(n))
    }
    pub fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for Generation {
    type Error = String;
    fn try_from(n: u64) -> Result<Generation, String> {
        Generation::new(n).ok_or_else(|| "a generation starts at 1".to_owned())
    }
}

impl From<Generation> for u64 {
    fn from(g: Generation) -> u64 {
        g.0
    }
}

/// A position in the domain event sequence. Persist it only after the event is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cursor(pub u64);

/// A position in one incarnation's log: a segment and a byte offset in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LogCursor {
    pub segment: u64,
    pub offset: u64,
}

/// The service a request is about. The principal is not here: it derives from
/// the enrolled peer, never from a request field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub deployment_id: DeploymentId,
    pub service_id: ServiceId,
}

// ---- mutations -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRef {
    pub repository: String,
    /// `sha256:<64 hex>`. A tag is not an image.
    pub digest: String,
}

impl ImageRef {
    /// `sha256:` and 64 hex digits. The authorized registry source
    /// (`registry_source`) refuses a reference that fails this before it asks
    /// the transport anything, so a path-shaped digest never reaches a socket.
    pub fn digest_is_valid(&self) -> bool {
        self.digest
            .strip_prefix("sha256:")
            .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSpec {
    /// Operator-declared endpoint names. Empty unless explicitly granted. The
    /// collector is never added for the caller.
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default)]
    pub ingress: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub memory_bytes: Option<u64>,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    pub disk_bytes: Option<u64>,
    /// Zero is a service. It is not an infinite credential lease.
    pub wall_clock_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    /// `none`, `file` or `ccsd-proxy`.
    pub mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeMount {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
    /// The setup-job hand-over: the service, in the job's own deployment, that owns this volume and
    /// that this job ends before. The job writes the volume only while that service has no live
    /// incarnation (`quota::volume::Volumes::attach_hand_over`). Only a writable mount of a bounded
    /// job (`limits.wall_clock_secs`) names one. Absent from the encoding when unset, so a spec
    /// that does not ask has the digest it always had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_service: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileMount {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadinessProbe {
    /// `deadline_secs` is the per-service readiness wait. Unset keeps the
    /// daemon default. It is left out of the serialised spec when unset, so
    /// a spec without it keeps its digest.
    Tcp {
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_secs: Option<u64>,
    },
    Http {
        port: u16,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_secs: Option<u64>,
    },
    Exec {
        command: Vec<String>,
    },
}

/// The largest per-service readiness deadline a provider admits, in seconds.
pub const MAX_READINESS_DEADLINE_SECS: u64 = 600;

/// The immutable spec `create` and `replace` carry. `tier`, `profile` and
/// `credentials.mode` are checked against `Capabilities`, not parsed here, so
/// a refusal names the field and the missing capability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    pub image: ImageRef,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub network: NetworkSpec,
    #[serde(default)]
    pub limits: Limits,
    pub tier: String,
    pub profile: String,
    pub credentials: Credentials,
    #[serde(default)]
    pub volumes: Vec<VolumeMount>,
    #[serde(default)]
    pub files: Vec<FileMount>,
    #[serde(default)]
    pub readiness: Option<ReadinessProbe>,
    /// The environment variable under which the provider hands each job the
    /// incarnation it allocated (`MELT_INCARNATION_ID` for a Melt worker).
    /// The caller cannot write it into `env`: the incarnation is allocated at
    /// `prepare`, after the spec is fixed. Admitted only when the provider
    /// declares `Capabilities::incarnation_env`. Absent from the encoding when
    /// unset, so a spec that does not ask has the digest it always had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation_env: Option<String>,
    /// The non-zero image identity the job runs as. The provider maps it to its own host identity, a range
    /// of one (`fastenv-ns --map-user`), so the job holds no more on the host than any other job. Admitted
    /// only when the provider declares `Capabilities::map_user`. Absent from the encoding when unset, so a
    /// spec that names none has the digest it always had, and runs as the provider's host identity.
    ///
    /// It names an identity of the image, never a host account: the socket grant gate refuses `user`,
    /// `uid` and `gid` in any request, so the keys here say which side of the mapping they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_user: Option<ImageIds>,
}

impl ServiceSpec {
    /// The relay endpoints the spec names.
    pub(crate) fn relay_granted(&self) -> Vec<String> {
        let network = &self.network;
        network
            .egress
            .iter()
            .chain(&network.ingress)
            .cloned()
            .collect()
    }

    /// The job port the readiness probe connects to. An exec probe has none.
    pub(crate) fn readiness_port(&self) -> Option<u16> {
        match self.readiness.as_ref()? {
            ReadinessProbe::Tcp { port, .. } | ReadinessProbe::Http { port, .. } => Some(*port),
            ReadinessProbe::Exec { .. } => None,
        }
    }
}

/// The numeric identity of [`ServiceSpec::image_user`]. Neither part may be zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageIds {
    #[serde(rename = "image_uid")]
    pub uid: u32,
    #[serde(rename = "image_gid")]
    pub gid: u32,
}

/// An environment variable name a job may be handed: `[A-Z_][A-Z0-9_]*`, at
/// most 128 bytes.
pub fn env_name_is_valid(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_uppercase() || c == b'_')
        && b.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        && name.len() <= 128
}

/// A state-changing request. The enum is versioned by the envelope's protocol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Mutation {
    Pull {
        image: ImageRef,
    },
    Create {
        spec: ServiceSpec,
    },
    Prepare,
    /// `prepare` that also hands the job per-incarnation environment values (`launch_env`), which the
    /// caller knows only after the spec is fixed, such as the first task a Melt worker runs. The values reach
    /// the job's environment and nothing else: they are outside the spec digest and are never written to the
    /// journal by value (only a digest of the request body is). Admitted only when the provider declares
    /// `Capabilities::launch_env`. A caller that sends no `launch_env` sends [`Mutation::Prepare`], whose
    /// encoding is unchanged, so every existing prepare request keeps its bytes and no protocol bump follows.
    PrepareLaunch {
        launch_env: BTreeMap<String, String>,
    },
    Activate,
    Replace {
        spec: ServiceSpec,
    },
    Stop {
        grace_secs: u64,
    },
    Signal {
        signal: i32,
    },
    Exec {
        command: Vec<String>,
        limits: Limits,
    },
    Remove,
}

impl Mutation {
    pub fn op(&self) -> &'static str {
        match self {
            Mutation::Pull { .. } => "pull",
            Mutation::Create { .. } => "create",
            Mutation::Prepare => "prepare",
            // The same verb as `prepare`: a grant of `prepare` covers it, the journal records it as a `prepare`,
            // and no new verb row is needed. Only the wire tag (`prepare_launch`) differs.
            Mutation::PrepareLaunch { .. } => "prepare",
            Mutation::Activate => "activate",
            Mutation::Replace { .. } => "replace",
            Mutation::Stop { .. } => "stop",
            Mutation::Signal { .. } => "signal",
            Mutation::Exec { .. } => "exec",
            Mutation::Remove => "remove",
        }
    }

    /// `exec` and `signal` run something. Their outcome is not recoverable by
    /// running them again.
    pub fn is_idempotent(&self) -> bool {
        !matches!(self, Mutation::Exec { .. } | Mutation::Signal { .. })
    }

    /// Operations on an existing process name the incarnation.
    fn needs_incarnation(&self) -> bool {
        matches!(
            self,
            Mutation::Activate
                | Mutation::Stop { .. }
                | Mutation::Signal { .. }
                | Mutation::Exec { .. }
                | Mutation::Remove
        )
    }

    fn spec(&self) -> Option<&ServiceSpec> {
        match self {
            Mutation::Create { spec } | Mutation::Replace { spec } => Some(spec),
            _ => None,
        }
    }
}

/// One mutation with its identity. Unknown fields fail to parse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub protocol: u32,
    pub session: SessionId,
    pub request: RequestId,
    pub scope: Scope,
    /// The generation the caller expects. `replace` is a compare-and-swap on it.
    #[serde(default)]
    pub expected_generation: Option<Generation>,
    /// The exact process this mutation targets, when it targets one.
    #[serde(default)]
    pub incarnation: Option<IncarnationId>,
    pub body: Mutation,
}

impl Envelope {
    /// The digest of everything except the session and request IDs. The same
    /// request ID with another digest is refused as a changed body.
    pub fn body_digest(&self) -> String {
        let v = json!({
            "scope": self.scope,
            "expected_generation": self.expected_generation,
            "incarnation": self.incarnation,
            "body": self.body,
        });
        let mut out = String::new();
        canonical_json(&v, &mut out);
        let mut h = Sha256::new();
        h.update(out.as_bytes());
        format!("sha256:{}", hex::encode(h.finalize()))
    }
}

/// JSON with object keys sorted and no whitespace, whatever features other
/// crates enable on `serde_json`.
pub fn canonical_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical_json(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

// ---- refusals and errors ---------------------------------------------------

/// Why a request was refused: the field, the reason, and the capability the
/// provider lacks. Nothing ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub field: String,
    pub reason: String,
    pub missing_capability: Option<String>,
    /// What the reason alone does not say, such as a size and its cap. Absent from the wire form
    /// when empty. Boxed, so that a `Result` carrying a refusal stays small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[allow(clippy::box_collection)]
    pub detail: Option<Box<String>>,
}

impl Refusal {
    pub fn new(field: &str, reason: &str, missing: Option<&str>) -> Refusal {
        Refusal {
            field: field.to_owned(),
            reason: reason.to_owned(),
            missing_capability: missing.map(str::to_owned),
            detail: None,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused {}: {}", self.field, self.reason)?;
        if let Some(c) = &self.missing_capability {
            write!(f, " (missing capability {c})")?;
        }
        if let Some(d) = &self.detail {
            write!(f, ": {d}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// Refused before any side effect.
    Refused(Refusal),
    /// The peer and this side share no protocol version.
    UnsupportedVersion { requested: u32, supported: Vec<u32> },
    /// A frame over `MAX_FRAME_BYTES`, or one that is not a valid frame.
    Frame(String),
    /// The session is closed or past its retry window. Every request from it is refused.
    SessionExpired,
    /// The request was never written. Retrying cannot repeat an effect.
    NotSent(String),
    /// The backend failed before it could say anything about the operation.
    Backend(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::Refused(r) => r.fmt(f),
            BackendError::UnsupportedVersion {
                requested,
                supported,
            } => {
                write!(
                    f,
                    "protocol {requested} is unsupported (supported {supported:?})"
                )
            }
            BackendError::Frame(m) => write!(f, "bad frame: {m}"),
            BackendError::SessionExpired => f.write_str("the session is expired"),
            BackendError::NotSent(m) => write!(f, "request not sent: {m}"),
            BackendError::Backend(m) => write!(f, "backend error: {m}"),
        }
    }
}

impl std::error::Error for BackendError {}

impl From<Refusal> for BackendError {
    fn from(r: Refusal) -> BackendError {
        BackendError::Refused(r)
    }
}

// ---- operations ------------------------------------------------------------

/// The outcome of one mutation. Exactly one state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OperationState {
    /// Accepted, not finished.
    Pending,
    Succeeded {
        result: Value,
    },
    Failed {
        reason: String,
    },
    /// The effect may or may not have happened. Never retried automatically.
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Operation {
    pub request: RequestId,
    /// The `body_digest` the backend recorded.
    pub digest: String,
    #[serde(flatten)]
    pub state: OperationState,
}

impl Operation {
    pub fn is_unknown(&self) -> bool {
        matches!(self.state, OperationState::Unknown { .. })
    }
    pub fn is_succeeded(&self) -> bool {
        matches!(self.state, OperationState::Succeeded { .. })
    }
}

// ---- snapshots and events --------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Created,
    Preparing,
    Prepared,
    Activating,
    Running,
    Stopping,
    Exited,
    Removed,
    Failed,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Starting,
    Healthy,
    Unhealthy,
    /// The provider did not observe health: no probe is declared, the probe has not run, or the
    /// incarnation is not running. Never read as healthy.
    Unobserved,
}

/// How a process ended. A missed exit is `Unobserved`, never an invented code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitView {
    Code(i32),
    Signal(i32),
    Unobserved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceView {
    pub scope: Scope,
    /// `None` when the provider keeps no generations (see `Capabilities::generations`).
    pub generation: Option<Generation>,
    pub incarnation: Option<IncarnationId>,
    pub lifecycle: Lifecycle,
    pub health: HealthState,
    pub exit: Option<ExitView>,
    pub note: Option<String>,
    /// The incarnation's observed disk use, when the provider observes it (feature
    /// `fastenv-observed-disk-in-snapshot`). Absent from the encoding when `None`, so a client
    /// built before the field reads the same snapshot. `None` means not observed, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskUsage>,
    /// The host pid of the incarnation's root process, while it is running (feature
    /// `fastenv-incarnation-root-pid`, `Capabilities::incarnation_root_pid`). Every other process
    /// of the job descends from it. `None` once the incarnation stops, before it runs, or on a
    /// provider that does not declare the capability: never a stale or invented pid. Absent from
    /// the encoding when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_pid: Option<u32>,
}

/// What a provider observed of one incarnation's disk use: the bytes and inodes its writable
/// volumes hold, walked after the fact (`quota::volume::Volumes::observe_usage`). With `bound`
/// `Observed` it is a report, never a bound: a write past `limit_bytes` was not refused, and
/// `over` says it happened. A provider that declares `Observed` never reports `Hard` here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    /// The provider's declared disk bound, as in `Capabilities::disk`.
    pub bound: DiskBound,
    /// Allocated bytes, not apparent size: a sparse file is not free.
    pub bytes: u64,
    pub inodes: u64,
    /// The incarnation's declared `limits.disk_bytes`.
    pub limit_bytes: Option<u64>,
    /// `bytes` is above `limit_bytes`, or a volume is above its own byte or inode budget.
    pub over: bool,
    /// `true` once the incarnation ended and its volumes detached: the figures are the last
    /// observation, frozen, and later writers of the same volume never move them.
    pub final_reading: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u64,
    pub cursor: Cursor,
    pub services: Vec<ServiceView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub cursor: Cursor,
    pub incarnation: Option<IncarnationId>,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunk {
    pub incarnation: IncarnationId,
    pub at: LogCursor,
    pub text: String,
}

// ---- capabilities ----------------------------------------------------------

/// Who admits `network.ingress` and `readiness`, and in whose vocabulary.
///
/// The two fields travel together because one mechanism carries both: a
/// provider that exposes a job also probes it, and a provider that exposes
/// nothing has nothing to probe. Naming the model keeps the shared `admit`
/// from reading an empty `ingress_endpoints` as either "refuse everything" or
/// "allow everything" on a provider that speaks a different vocabulary; an
/// absent declaration is never a silent fallback either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetworkAdmission {
    /// The provider exposes no ingress and serves no readiness probe, so the
    /// shared `admit` refuses either by field. The default: a provider says
    /// what it carries, and silence carries nothing.
    #[default]
    None,
    /// The bounded relay (`relay.rs`). An ingress entry names one endpoint of
    /// `ingress_endpoints`; a readiness probe is admitted against
    /// `health_endpoints` and the paths each one scopes, and nothing else.
    Relay,
    /// The provider validates and serves both itself, in a vocabulary of its
    /// own, and names its own refusals before any side effect. The shared
    /// `admit` leaves both fields to it. The Docker backend's loopback port
    /// publish (`127.0.0.1:host:container`) and its own three probes are this
    /// model, and stay so until an accepted switch moves them.
    Provider,
}

/// How a provider bounds disk. `Observed` never claims a hard bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskBound {
    Hard,
    Observed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub max_frame_bytes: usize,
    pub max_stream_buffer: usize,
}

impl Default for Bounds {
    fn default() -> Bounds {
        Bounds {
            max_frame_bytes: MAX_FRAME_BYTES,
            max_stream_buffer: MAX_STREAM_BUFFER,
        }
    }
}

/// What a provider proves today. A provider that lists a profile has passed
/// every positive and negative test of it. An empty list is a valid, honest report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub provider: String,
    pub backend_version: u32,
    pub protocol_versions: Vec<u32>,
    /// Allowed values today: `grant`. `trusted` is rejected and never listed.
    pub tiers: Vec<String>,
    pub profiles: Vec<String>,
    pub credential_modes: Vec<String>,
    /// Mutation names the provider implements.
    pub operations: Vec<String>,
    /// Endpoint names a spec may name in `network.egress`. Each one is an
    /// operator declaration with a destination of its own; a name absent from
    /// this list is refused, and egress is never automatic.
    pub egress_endpoints: Vec<String>,
    /// Which model admits `network.ingress` and `readiness`. The two lists
    /// below are read only under `NetworkAdmission::Relay`.
    #[serde(default)]
    pub network_admission: NetworkAdmission,
    /// Endpoint names a spec may name in `network.ingress`. Each one is a host
    /// loopback listener the provider forwards into the job over a setup-time
    /// pair (`relay.rs`). Empty on a provider that exposes no ingress.
    #[serde(default)]
    pub ingress_endpoints: Vec<String>,
    /// The readiness endpoints the provider declares, and for each the only
    /// paths a probe may ask for. Under `NetworkAdmission::Relay` a
    /// `readiness` a spec asks for is admitted against this and nothing else.
    #[serde(default)]
    pub health_endpoints: Vec<crate::relay::HealthEndpoint>,
    /// What each relay endpoint takes inside a job, health endpoints included: what
    /// [`Capabilities::admit_relay_grant`] reads. It names no host destination. Empty without a relay
    /// table, and omitted from the encoding then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_endpoints: Vec<crate::relay::JobEndpoint>,
    pub disk: Option<DiskBound>,
    /// Operation records survive a restart of the provider.
    pub durable_operations: bool,
    /// The provider allocates generations and compares them.
    pub generations: bool,
    pub events: bool,
    pub logs: bool,
    pub bounds: Bounds,
    /// The provider hands each job its own incarnation ID in the variable a
    /// spec names in `incarnation_env`. A provider that does not say so is
    /// asked for nothing, and a spec that asks is refused by name
    /// (`incarnation-env`). Omitted from the encoding when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incarnation_env: bool,
    /// The snapshot reports the host pid of a running incarnation's root process in
    /// `ServiceView::root_pid` (`incarnation-root-pid`). Omitted from the encoding when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incarnation_root_pid: bool,
    /// The provider hands each job the environment values a `prepare_launch` carries, so a caller can pass a
    /// value known only at launch (an initial task). A provider that does not say so is asked for nothing, and
    /// a `prepare_launch` is refused by name (`launch-env`) before any side effect. Omitted from the encoding
    /// when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub launch_env: bool,
    /// The provider runs a job as the non-root identity a spec names in `image_user`. A provider that does
    /// not say so is asked for nothing, and a spec that asks is refused by name (`map-user`). Omitted from
    /// the encoding when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub map_user: bool,
    /// The provider makes a mount point the pinned image lacks, outside the pinned tree. A provider that does not
    /// say so refuses such a mount. Omitted from the encoding when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub makes_mount_points: bool,
}

/// The most bytes one `launch_env` value may hold. Linux caps one environment string (`NAME=value`) at 128 KiB
/// (`MAX_ARG_STRLEN`), so a value over this could not reach the job whole.
pub const LAUNCH_ENV_VALUE_MAX: usize = 120 * 1024;
/// The most `launch_env` entries one prepare may carry.
pub const LAUNCH_ENV_ENTRIES_MAX: usize = 8;

impl Capabilities {
    /// Whether the endpoints `spec` names, with its health endpoint, are ones one job may hold together
    /// (`relay::admit_job_grant`). `fastenv serve` refuses the same grant at `create` and `replace`, so a
    /// deploy client asks this before it changes anything.
    pub fn admit_relay_grant(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        crate::relay::admit_job_grant(
            &self.job_endpoints,
            &spec.relay_granted(),
            spec.readiness_port(),
        )
    }

    /// Refuse, by field, anything this provider has not proven. Runs before
    /// any side effect, in the client and again in every adapter.
    pub fn admit(&self, env: &Envelope) -> Result<(), Refusal> {
        if !self.protocol_versions.contains(&env.protocol) {
            return Err(Refusal::new(
                "protocol",
                &format!(
                    "version {} is not supported (supported {:?})",
                    env.protocol, self.protocol_versions
                ),
                Some("protocol-version"),
            ));
        }
        // A `launch_env` against a provider that does not deliver one is refused by name before anything
        // else, so the missing capability, not a missing operation, is what the caller reads.
        if let Mutation::PrepareLaunch { launch_env } = &env.body {
            self.admit_launch_env(launch_env)?;
        }
        let op = env.body.op();
        if !self.operations.iter().any(|o| o == op) {
            return Err(Refusal::new(
                "op",
                &format!("{} does not implement {op}", self.provider),
                Some(&format!("op:{op}")),
            ));
        }
        if env.body.needs_incarnation() && env.incarnation.is_none() {
            return Err(Refusal::new(
                "incarnation",
                &format!("{op} names the exact incarnation it targets"),
                None,
            ));
        }
        if env.expected_generation.is_some() && !self.generations {
            return Err(Refusal::new(
                "expected_generation",
                &format!("{} keeps no generations to compare", self.provider),
                Some("generations"),
            ));
        }
        if let Some(spec) = env.body.spec() {
            self.admit_spec(spec)?;
        }
        if let Mutation::Pull { image } = &env.body {
            if !image.digest_is_valid() {
                return Err(Refusal::new(
                    "image.digest",
                    "an image is named by a full sha256 digest",
                    None,
                ));
            }
        }
        Ok(())
    }

    fn admit_launch_env(&self, launch_env: &BTreeMap<String, String>) -> Result<(), Refusal> {
        if !self.launch_env {
            return Err(Refusal::new(
                "launch_env",
                &format!(
                    "{} does not hand a job a launch environment, so it cannot be delivered",
                    self.provider
                ),
                Some("launch-env"),
            ));
        }
        if launch_env.is_empty() || launch_env.len() > LAUNCH_ENV_ENTRIES_MAX {
            return Err(Refusal::new(
                "launch_env",
                &format!("a prepare_launch carries 1 to {LAUNCH_ENV_ENTRIES_MAX} entries"),
                None,
            ));
        }
        for (name, value) in launch_env {
            if !env_name_is_valid(name) {
                return Err(Refusal::new(
                    "launch_env",
                    &format!("{name:?} is not an environment name a job can be handed"),
                    None,
                ));
            }
            if value.len() > LAUNCH_ENV_VALUE_MAX || value.contains('\0') {
                return Err(Refusal::new(
                    "launch_env",
                    &format!(
                        "the value of {name} is over {LAUNCH_ENV_VALUE_MAX} bytes or holds a NUL"
                    ),
                    None,
                ));
            }
        }
        Ok(())
    }

    fn admit_spec(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        if !spec.image.digest_is_valid() {
            return Err(Refusal::new(
                "image.digest",
                "an image is named by a full sha256 digest, never a tag",
                None,
            ));
        }
        if spec.tier == "trusted" {
            return Err(Refusal::new(
                "tier",
                "the trusted tier is rejected; there is no run without the host grant",
                None,
            ));
        }
        if !self.tiers.contains(&spec.tier) {
            return Err(Refusal::new(
                "tier",
                &format!("tier {:?} is not proven by {}", spec.tier, self.provider),
                Some(&format!("tier:{}", spec.tier)),
            ));
        }
        if !self.profiles.contains(&spec.profile) {
            return Err(Refusal::new(
                "profile",
                &format!(
                    "profile {:?} is not proven by {}",
                    spec.profile, self.provider
                ),
                Some(&format!("profile:{}", spec.profile)),
            ));
        }
        if !self.credential_modes.contains(&spec.credentials.mode) {
            return Err(Refusal::new(
                "credentials.mode",
                &format!(
                    "mode {:?} is not proven by {}",
                    spec.credentials.mode, self.provider
                ),
                Some(&format!("credentials:{}", spec.credentials.mode)),
            ));
        }
        for name in &spec.network.egress {
            if !self.egress_endpoints.contains(name) {
                return Err(Refusal::new(
                    "network.egress",
                    &format!("endpoint {name:?} is not declared; egress is never automatic"),
                    Some(&format!("egress:{name}")),
                ));
            }
        }
        if let Some(name) = &spec.incarnation_env {
            if !env_name_is_valid(name) || spec.env.contains_key(name) {
                return Err(Refusal::new(
                    "incarnation_env",
                    &format!(
                        "{name:?} is not an environment name the provider can fill, or env already sets it"
                    ),
                    None,
                ));
            }
            if !self.incarnation_env {
                return Err(Refusal::new(
                    "incarnation_env",
                    &format!(
                        "{} does not hand a job its incarnation, so {name} cannot be delivered",
                        self.provider
                    ),
                    Some("incarnation-env"),
                ));
            }
        }
        if let Some(user) = spec.image_user {
            if user.uid == 0 || user.gid == 0 {
                return Err(Refusal::new(
                    "image_user",
                    &format!(
                        "{}:{} names root, and no job runs as root inside its user namespace",
                        user.uid, user.gid
                    ),
                    Some("user:root"),
                ));
            }
            if !self.map_user {
                return Err(Refusal::new(
                    "image_user",
                    &format!(
                        "{} cannot run a job as an image identity, so image_user {}:{} cannot be applied",
                        self.provider, user.uid, user.gid
                    ),
                    Some("map-user"),
                ));
            }
        }
        self.admit_exposure(spec)?;
        for m in &spec.volumes {
            let Some(service) = &m.before_service else {
                continue;
            };
            let why = if ServiceId::parse(service).is_err() {
                "it does not name a service of this deployment"
            } else if m.read_only {
                "only a writable mount is handed over; drop it from a read-only mount"
            } else if spec.limits.wall_clock_secs.unwrap_or(0) == 0 {
                "only a job writes a volume before its service starts, and a job declares limits.wall_clock_secs"
            } else {
                continue;
            };
            return Err(Refusal::new(
                "volumes.before_service",
                &format!("{}: {service:?}: {why}", m.name),
                None,
            ));
        }
        if spec.limits.disk_bytes.is_some() && self.disk.is_none() {
            return Err(Refusal::new(
                "limits.disk_bytes",
                "the provider declares neither a hard nor an observed disk bound",
                Some("disk"),
            ));
        }
        Ok(())
    }

    /// `network.ingress` and `readiness` together, in the vocabulary this
    /// provider declared (`network_admission`).
    fn admit_exposure(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        match self.network_admission {
            // The provider owns both fields and names its own refusals
            // before any side effect, so reading them here would only rename
            // the refusal it already gives.
            NetworkAdmission::Provider => Ok(()),
            // Nothing is carried, so nothing is exposed and nothing is
            // probed. Refused by field, with no list to consult.
            NetworkAdmission::None => {
                if let Some(name) = spec.network.ingress.first() {
                    return Err(Refusal::new(
                        "network.ingress",
                        &format!(
                            "{} exposes no ingress, so {name:?} cannot be opened",
                            self.provider
                        ),
                        Some("ingress"),
                    ));
                }
                if spec.readiness.is_some() {
                    return Err(Refusal::new(
                        "readiness",
                        &format!("{} serves no readiness probe", self.provider),
                        Some("readiness"),
                    ));
                }
                Ok(())
            }
            // Ingress is declared the same way egress is, and refused the
            // same way. A name the provider has not declared is never opened
            // on the host, because exposing a job is the operator's decision
            // and not a request field (`fastenv-network-relay`).
            NetworkAdmission::Relay => {
                for name in &spec.network.ingress {
                    if !self.ingress_endpoints.contains(name) {
                        return Err(Refusal::new(
                            "network.ingress",
                            &format!(
                                "endpoint {name:?} is not declared; ingress is never automatic"
                            ),
                            Some(&format!("ingress:{name}")),
                        ));
                    }
                }
                self.admit_relay_readiness(spec)
            }
        }
    }

    /// Under the relay a readiness probe is served through a declared health
    /// endpoint and its scoped paths, so it is admitted against
    /// `health_endpoints` and nothing else. `Exec` has no server at all and is
    /// refused by name, never run.
    fn admit_relay_readiness(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        let Some(probe) = &spec.readiness else {
            return Ok(());
        };
        let (port, path) =
            match probe {
                ReadinessProbe::Exec { .. } => return Err(Refusal::new(
                    "readiness",
                    "an exec readiness probe runs a command inside the job and has no server here",
                    Some("readiness:exec"),
                )),
                ReadinessProbe::Tcp { port, .. } => (*port, None),
                ReadinessProbe::Http { port, path, .. } => (*port, Some(path.as_str())),
            };
        if let ReadinessProbe::Tcp {
            deadline_secs: Some(d),
            ..
        }
        | ReadinessProbe::Http {
            deadline_secs: Some(d),
            ..
        } = probe
        {
            if *d > MAX_READINESS_DEADLINE_SECS {
                return Err(Refusal::new(
                    "readiness.deadline_secs",
                    &format!(
                        "a readiness deadline of {d} s is beyond the maximum of \
                         {MAX_READINESS_DEADLINE_SECS} s"
                    ),
                    Some("readiness:deadline"),
                ));
            }
        }
        let Some(h) = self.health_endpoints.iter().find(|h| h.port == port) else {
            return Err(Refusal::new(
                "readiness",
                &format!(
                    "no readiness endpoint is declared for port {port}; a probe reaches a \
                     job only through a declared one"
                ),
                Some(&format!("health:{port}")),
            ));
        };
        // A TCP probe names no path, so it needs no path scoped: the declared
        // endpoint on its port is the whole admission. An HTTP probe asks for
        // a path, and only a path the endpoint scopes is admitted
        // (`fastenv-tcp-probe-needs-no-path-scope`).
        let Some(want) = path else {
            return Ok(());
        };
        if !h.paths.iter().any(|p| p == want) {
            return Err(Refusal::new(
                "readiness",
                &format!(
                    "{want:?} is not one of the paths endpoint {:?} scopes ({:?})",
                    h.name, h.paths
                ),
                Some(&format!("health:{}", crate::relay::HEALTH_PATH_NOT_SCOPED)),
            ));
        }
        Ok(())
    }
}

// ---- streams ---------------------------------------------------------------

/// What a stream reader sees next.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem<T> {
    Item(T),
    /// Retention loss or overflow. Reconcile a snapshot from `snapshot_revision`,
    /// then resume at `earliest_cursor`.
    Gap {
        snapshot_revision: u64,
        earliest_cursor: Cursor,
    },
    /// Retention, rotation or restart loss in a byte stream, whose positions
    /// are `(segment, offset)` and not a domain cursor. `at` is where the loss
    /// is, and `earliest` is the first position still retained: resume there.
    /// A log stream carries this; an event stream never does.
    LogGap {
        kind: String,
        at: LogCursor,
        bytes_lost: u64,
        earliest: LogCursor,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnd {
    /// The reader cancelled.
    Cancelled,
    /// The deadline passed.
    Deadline,
    /// The reader fell behind the buffer. A gap was delivered first.
    Lagged,
    /// The producer finished or dropped.
    Closed,
    /// The authority ended it: the token was revoked, expired, or the scope it
    /// was opened under is no longer granted. Never a retry on the same token.
    Revoked,
    /// The source refused or failed while the stream was open. The note on
    /// [`StreamStatus`] says which.
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Next<T> {
    Item(StreamItem<T>),
    /// Nothing arrived within the wait. The stream is still open.
    Idle,
    End(StreamEnd),
}

struct Shared<T> {
    q: Mutex<Inner<T>>,
    cv: Condvar,
    cancel: AtomicBool,
    capacity: usize,
    deadline: Option<Instant>,
}

struct Inner<T> {
    items: VecDeque<StreamItem<T>>,
    closed: bool,
    overflowed: bool,
    lagged: Option<StreamItem<T>>,
    /// Why the producer ended it, when it said so. `None` is `Closed`, or
    /// `Lagged` after an overflow.
    end: Option<StreamEnd>,
}

/// The reading half. Dropping it cancels the stream.
pub struct Stream<T> {
    s: Arc<Shared<T>>,
}

/// The producing half. It never blocks.
pub struct StreamSender<T> {
    s: Arc<Shared<T>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Sent,
    /// The reader cancelled, or the deadline passed. Stop producing.
    Stopped,
    /// The buffer was full. The reader gets a gap and the stream ends.
    Overflow,
}

/// A bounded stream. `capacity` is clamped to `MAX_STREAM_BUFFER` and at least 1.
pub fn stream<T>(capacity: usize, deadline: Option<Duration>) -> (StreamSender<T>, Stream<T>) {
    let s = Arc::new(Shared {
        q: Mutex::new(Inner {
            items: VecDeque::new(),
            closed: false,
            overflowed: false,
            lagged: None,
            end: None,
        }),
        cv: Condvar::new(),
        cancel: AtomicBool::new(false),
        capacity: capacity.clamp(1, MAX_STREAM_BUFFER),
        deadline: deadline.map(|d| Instant::now() + d),
    });
    (StreamSender { s: s.clone() }, Stream { s })
}

impl<T> StreamSender<T> {
    /// Offer an item. A full buffer ends the stream with `gap`, which is what
    /// the reader receives in place of what it missed.
    pub fn offer(&self, item: T, gap: StreamItem<T>) -> Offer {
        let mut q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        if self.s.cancel.load(Ordering::SeqCst) || self.expired() {
            return Offer::Stopped;
        }
        if q.items.len() >= self.s.capacity {
            q.lagged = Some(gap);
            q.overflowed = true;
            q.closed = true;
            self.s.cv.notify_all();
            return Offer::Overflow;
        }
        q.items.push_back(StreamItem::Item(item));
        self.s.cv.notify_all();
        Offer::Sent
    }

    /// End the stream with an explicit gap and no items before it. A provider
    /// uses this when the reader's cursor is older than its retention.
    pub fn end_with_gap(&self, gap: StreamItem<T>) {
        let mut q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        q.lagged = Some(gap);
        q.closed = true;
        self.s.cv.notify_all();
    }

    /// End the stream with the reason the producer knows, after whatever it
    /// has already offered. The reader drains the buffer first and then sees
    /// this reason, so a revocation never hides the bytes already sent.
    pub fn end_with_reason(&self, reason: StreamEnd) {
        let mut q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        if q.end.is_none() {
            q.end = Some(reason);
        }
        q.closed = true;
        self.s.cv.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.s.cancel.load(Ordering::SeqCst) || self.expired()
    }

    fn expired(&self) -> bool {
        self.s.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

impl<T> Drop for StreamSender<T> {
    fn drop(&mut self) {
        let mut q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        q.closed = true;
        self.s.cv.notify_all();
    }
}

impl<T> Stream<T> {
    pub fn cancel(&self) {
        self.s.cancel.store(true, Ordering::SeqCst);
        self.s.cv.notify_all();
    }

    /// Wait up to `wait` for the next item.
    pub fn next(&self, wait: Duration) -> Next<T> {
        let until = Instant::now() + wait;
        let mut q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.s.cancel.load(Ordering::SeqCst) {
                return Next::End(StreamEnd::Cancelled);
            }
            if let Some(i) = q.items.pop_front() {
                return Next::Item(i);
            }
            if let Some(g) = q.lagged.take() {
                return Next::Item(g);
            }
            let now = Instant::now();
            if self.s.deadline.is_some_and(|d| now >= d) {
                return Next::End(StreamEnd::Deadline);
            }
            if q.closed {
                return Next::End(q.end.unwrap_or(if q.overflowed {
                    StreamEnd::Lagged
                } else {
                    StreamEnd::Closed
                }));
            }
            if now >= until {
                return Next::Idle;
            }
            let mut slice = until - now;
            if let Some(d) = self.s.deadline {
                slice = slice.min(d.saturating_duration_since(now));
            }
            q = self
                .s
                .cv
                .wait_timeout(q, slice)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

impl<T> Drop for Stream<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl<T> fmt::Debug for Stream<T> {
    /// The items are not printed: a log chunk is output, and output is not
    /// something a diagnostic puts in a message by itself.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let q = self.s.q.lock().unwrap_or_else(|p| p.into_inner());
        f.debug_struct("Stream")
            .field("buffered", &q.items.len())
            .field("capacity", &self.s.capacity)
            .field("closed", &q.closed)
            .finish_non_exhaustive()
    }
}

pub type EventStream = Stream<Event>;
pub type LogStream = Stream<LogChunk>;

// ---- the stream transport --------------------------------------------------
//
// A request and its reply are one line each, so a stream needs a transport of
// its own: one connection per stream, the open request written first, and
// every frame after it a line on that connection. The client cancels by
// closing its write half, which is also what a client that dies does, so the
// server needs no separate cancel opcode to free the stream.

/// The default buffer of a wire stream, in items.
pub const DEFAULT_STREAM_BUFFER: usize = 64;
/// The default deadline of a wire stream. A reader that wants longer asks.
pub const DEFAULT_STREAM_DEADLINE: Duration = Duration::from_secs(300);

/// What a reader asks of a stream: how much the server may buffer for it and
/// how long it may stay open. Both are clamped by the server's own bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRequest {
    pub buffer: usize,
    pub deadline: Duration,
}

impl Default for StreamRequest {
    fn default() -> StreamRequest {
        StreamRequest {
            buffer: DEFAULT_STREAM_BUFFER,
            deadline: DEFAULT_STREAM_DEADLINE,
        }
    }
}

impl StreamRequest {
    fn wire(&self) -> Value {
        json!({
            "buffer": self.buffer,
            "deadline_ms": u64::try_from(self.deadline.as_millis()).unwrap_or(u64::MAX),
        })
    }
}

/// One frame of an open stream, as the client reads it.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamFrame<T> {
    /// An item and, for a byte stream, the position just past it: that is the
    /// cursor to persist and resume from, because a chunk's own `at` says
    /// where it starts and not where the next one does.
    Item {
        item: T,
        through: Option<LogCursor>,
    },
    Gap(StreamItem<T>),
    End {
        reason: StreamEnd,
        note: String,
    },
}

/// Decode one frame line of an open stream.
pub fn decode_stream_frame<T: serde::de::DeserializeOwned>(
    line: &str,
) -> Result<StreamFrame<T>, BackendError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(BackendError::Frame(format!(
            "{} bytes exceeds the {MAX_FRAME_BYTES} byte frame bound",
            line.len()
        )));
    }
    let v: Value = serde_json::from_str(line).map_err(|e| BackendError::Frame(e.to_string()))?;
    if let Some(item) = v.get("item") {
        let item: T =
            serde_json::from_value(item.clone()).map_err(|e| BackendError::Frame(e.to_string()))?;
        let through = match v.get("through") {
            None | Some(Value::Null) => None,
            Some(t) => Some(
                serde_json::from_value::<LogCursor>(t.clone())
                    .map_err(|e| BackendError::Frame(e.to_string()))?,
            ),
        };
        return Ok(StreamFrame::Item { item, through });
    }
    if let Some(g) = v.get("gap") {
        let snapshot_revision = g
            .get("snapshot_revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| BackendError::Frame("a gap with no snapshot revision".into()))?;
        let earliest_cursor = g
            .get("earliest_cursor")
            .and_then(Value::as_u64)
            .map(Cursor)
            .ok_or_else(|| BackendError::Frame("a gap with no earliest cursor".into()))?;
        return Ok(StreamFrame::Gap(StreamItem::Gap {
            snapshot_revision,
            earliest_cursor,
        }));
    }
    if let Some(g) = v.get("log_gap") {
        let at = serde_json::from_value::<LogCursor>(g.get("at").cloned().unwrap_or(Value::Null))
            .map_err(|e| BackendError::Frame(e.to_string()))?;
        let earliest =
            serde_json::from_value::<LogCursor>(g.get("earliest").cloned().unwrap_or(Value::Null))
                .map_err(|e| BackendError::Frame(e.to_string()))?;
        return Ok(StreamFrame::Gap(StreamItem::LogGap {
            kind: g
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            at,
            bytes_lost: g.get("bytes_lost").and_then(Value::as_u64).unwrap_or(0),
            earliest,
        }));
    }
    if let Some(e) = v.get("end") {
        let note = e
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let reason = match e.get("reason").and_then(Value::as_str) {
            Some("cancelled") => StreamEnd::Cancelled,
            Some("deadline") => StreamEnd::Deadline,
            Some("lagged") => StreamEnd::Lagged,
            Some("closed") => StreamEnd::Closed,
            Some("revoked") => StreamEnd::Revoked,
            // An end whose reason this client does not know is not read as a
            // clean finish: it is a failure with the note it carried.
            _ => StreamEnd::Failed,
        };
        return Ok(StreamFrame::End { reason, note });
    }
    Err(BackendError::Frame(
        "a stream frame with no item, gap or end".into(),
    ))
}

/// What one read of a stream connection produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Line(String),
    /// Nothing arrived within the transport's own wait. The connection is
    /// open, and the reader checks whether it has been cancelled before it
    /// waits again: a reader that drops its `Stream` must not go unnoticed
    /// until the next frame happens to arrive.
    Idle,
    /// The peer ended the connection.
    End,
}

/// The reading half of one stream connection.
pub trait StreamTransport: Send {
    /// The next frame. It waits a bounded time and then reports `Idle`.
    fn next_frame(&mut self) -> Result<Frame, TransportError>;
    /// Tell the peer to stop producing. Closing the write half is the signal,
    /// so this must not close the read half: the end frame still arrives.
    fn cancel(&mut self);
}

/// Opens one connection per stream. The dialer owns the address, so
/// `backend.rs` stays transport-generic.
pub trait StreamDialer: Send + Sync {
    /// Connect, write `request` as one line, and return the reply line
    /// together with the transport the frames arrive on.
    fn dial(&self, request: &str) -> Result<(String, Box<dyn StreamTransport>), TransportError>;
}

/// A unix socket stream connection.
pub struct UnixStreamDialer {
    path: std::path::PathBuf,
}

impl UnixStreamDialer {
    pub fn new(path: &Path) -> UnixStreamDialer {
        UnixStreamDialer {
            path: path.to_path_buf(),
        }
    }
}

/// How long one read of a stream connection waits before it reports `Idle`.
const FRAME_POLL: Duration = Duration::from_millis(200);

struct UnixFrames {
    reader: BufReader<UnixStream>,
    /// A frame the socket's read timeout cut in half. It is kept here and
    /// finished by the next read, so a timeout never loses bytes.
    pending: String,
}

impl StreamTransport for UnixFrames {
    fn next_frame(&mut self) -> Result<Frame, TransportError> {
        if self.pending.len() > MAX_FRAME_BYTES {
            return Err(TransportError {
                sent: true,
                message: "a frame exceeds the frame bound".into(),
            });
        }
        match self.reader.read_line(&mut self.pending) {
            Ok(0) => Ok(Frame::End),
            Ok(_) if self.pending.ends_with('\n') => {
                let line = std::mem::take(&mut self.pending);
                Ok(Frame::Line(line.trim_end().to_owned()))
            }
            Ok(_) => Ok(Frame::Idle),
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(Frame::Idle)
            }
            Err(e) => Err(TransportError {
                sent: true,
                message: e.to_string(),
            }),
        }
    }

    fn cancel(&mut self) {
        let _ = self.reader.get_ref().shutdown(std::net::Shutdown::Write);
    }
}

impl StreamDialer for UnixStreamDialer {
    fn dial(&self, request: &str) -> Result<(String, Box<dyn StreamTransport>), TransportError> {
        let s = UnixStream::connect(&self.path).map_err(|e| TransportError {
            sent: false,
            message: e.to_string(),
        })?;
        let mut w = s.try_clone().map_err(|e| TransportError {
            sent: false,
            message: e.to_string(),
        })?;
        w.write_all(request.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .map_err(|e| TransportError {
                sent: false,
                message: e.to_string(),
            })?;
        // A bounded read wait, so the reader notices that it was cancelled
        // instead of sitting in a read until the next frame arrives.
        s.set_read_timeout(Some(FRAME_POLL))
            .map_err(|e| TransportError {
                sent: true,
                message: e.to_string(),
            })?;
        let mut frames = UnixFrames {
            reader: BufReader::new(s),
            pending: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match frames.next_frame()? {
                Frame::Line(reply) => return Ok((reply, Box::new(frames))),
                Frame::Idle if Instant::now() < deadline => {}
                Frame::Idle => {
                    return Err(TransportError {
                        sent: true,
                        message: "the peer did not answer the stream request".into(),
                    })
                }
                Frame::End => {
                    return Err(TransportError {
                        sent: true,
                        message: "the peer closed before answering the stream request".into(),
                    })
                }
            }
        }
    }
}

/// What a stream has reached, for a reader that persists its cursor. The
/// client's frame reader keeps it current, so a caller that stores
/// `event`/`public` after each item resumes a new connection exactly there.
#[derive(Debug, Default)]
struct Cursors {
    event: Option<Cursor>,
    public: Option<LogCursor>,
    items: u64,
    gaps: u64,
    end: Option<(StreamEnd, String)>,
}

/// A handle on the durable position and the outcome of one open stream.
#[derive(Debug, Default)]
pub struct StreamStatus {
    inner: Mutex<Cursors>,
}

impl StreamStatus {
    /// The cursor of the last event delivered. Persist it only after the
    /// event is applied: the server replays from just after it.
    pub fn event_cursor(&self) -> Option<Cursor> {
        self.lock().event
    }

    /// The position just past the last log bytes delivered.
    pub fn public_cursor(&self) -> Option<LogCursor> {
        self.lock().public
    }

    pub fn items(&self) -> u64 {
        self.lock().items
    }

    pub fn gaps(&self) -> u64 {
        self.lock().gaps
    }

    /// How the stream ended, and the note the server sent with it. `None`
    /// while it is still open.
    pub fn end(&self) -> Option<(StreamEnd, String)> {
        self.lock().end.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cursors> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Read frames off `t` into `tx` until the stream ends. One thread per stream.
fn pump_frames<T: serde::de::DeserializeOwned + Send + 'static>(
    mut t: Box<dyn StreamTransport>,
    tx: StreamSender<T>,
    status: Arc<StreamStatus>,
    note_cursor: fn(&mut Cursors, &T, Option<LogCursor>),
) {
    let gap_of = |g: &StreamItem<T>| match g {
        StreamItem::Gap {
            snapshot_revision,
            earliest_cursor,
        } => StreamItem::Gap {
            snapshot_revision: *snapshot_revision,
            earliest_cursor: *earliest_cursor,
        },
        StreamItem::LogGap {
            kind,
            at,
            bytes_lost,
            earliest,
        } => StreamItem::LogGap {
            kind: kind.clone(),
            at: *at,
            bytes_lost: *bytes_lost,
            earliest: *earliest,
        },
        StreamItem::Item(_) => StreamItem::Gap {
            snapshot_revision: 0,
            earliest_cursor: Cursor(0),
        },
    };
    loop {
        // The reader dropped its `Stream`, or its deadline passed: stop
        // producing and tell the server, so its buffer and its reservation go.
        if tx.is_stopped() {
            t.cancel();
            return;
        }
        let line = match t.next_frame() {
            Ok(Frame::Line(l)) => l,
            // Nothing yet: turn again, which is where a cancelled reader is
            // noticed and the server is told to stop.
            Ok(Frame::Idle) => continue,
            Ok(Frame::End) => {
                status
                    .lock()
                    .end
                    .get_or_insert((StreamEnd::Closed, "the stream connection ended".to_owned()));
                return;
            }
            Err(e) => {
                status
                    .lock()
                    .end
                    .get_or_insert((StreamEnd::Failed, e.message));
                tx.end_with_reason(StreamEnd::Failed);
                return;
            }
        };
        match decode_stream_frame::<T>(&line) {
            Ok(StreamFrame::Item { item, through }) => {
                {
                    let mut g = status.lock();
                    g.items += 1;
                    note_cursor(&mut g, &item, through);
                }
                let overflow = StreamItem::Gap {
                    snapshot_revision: 0,
                    earliest_cursor: Cursor(0),
                };
                match tx.offer(item, overflow) {
                    Offer::Sent => {}
                    Offer::Overflow | Offer::Stopped => {
                        t.cancel();
                        return;
                    }
                }
            }
            Ok(StreamFrame::Gap(g)) => {
                status.lock().gaps += 1;
                // A gap ends the stream: the reader reconciles a snapshot and
                // opens another one at the earliest retained position.
                tx.end_with_gap(gap_of(&g));
                if let StreamItem::Gap { .. } | StreamItem::LogGap { .. } = g {
                    // Take the server's own end frame if it comes, then stop.
                    if let Ok(Frame::Line(l)) = t.next_frame() {
                        if let Ok(StreamFrame::End { reason, note }) = decode_stream_frame::<T>(&l)
                        {
                            status.lock().end.get_or_insert((reason, note));
                        }
                    }
                }
                t.cancel();
                return;
            }
            Ok(StreamFrame::End { reason, note }) => {
                status.lock().end.get_or_insert((reason, note));
                tx.end_with_reason(reason);
                return;
            }
            Err(e) => {
                status
                    .lock()
                    .end
                    .get_or_insert((StreamEnd::Failed, e.to_string()));
                tx.end_with_reason(StreamEnd::Failed);
                return;
            }
        }
    }
}

// ---- the trait -------------------------------------------------------------

/// A container provider. `Native` (a client of the fastenv socket), `Docker`
/// and the migration `LocalProvider` implement it. Each reports only what it
/// proves. None retries an `unknown` operation, and none falls back to a
/// weaker provider.
pub trait Backend: Send + Sync {
    fn capabilities(&self) -> Result<Capabilities, BackendError>;
    /// Submit one mutation. A given request ID and body returns the stored
    /// operation. A changed body under the same request ID is refused.
    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError>;
    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError>;
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError>;
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError>;
    fn logs(&self, incarnation: &IncarnationId, from: LogCursor)
        -> Result<LogStream, BackendError>;
    /// Make the next call on a new connection, where this client dials its own. A caller that opens a new session
    /// asks for one, because [`WireBackend`] refuses a mutation once its connection is older than the session retry
    /// window. A call already in flight finishes on the old connection.
    fn renew_connection(&self) {}
}

// ---- negotiation and frames ------------------------------------------------

/// Pick the highest version both sides support, or say none is.
pub fn negotiate(offered: &[u32], supported: &[u32]) -> Result<u32, BackendError> {
    offered
        .iter()
        .copied()
        .filter(|v| supported.contains(v))
        .max()
        .ok_or_else(|| BackendError::UnsupportedVersion {
            requested: offered.iter().copied().max().unwrap_or(0),
            supported: supported.to_vec(),
        })
}

/// Parse one request line. Refuses an oversize frame before parsing, an
/// unsupported protocol and any unknown field, by name.
pub fn decode_envelope(line: &str, supported: &[u32]) -> Result<Envelope, BackendError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(BackendError::Frame(format!(
            "{} bytes exceeds the {MAX_FRAME_BYTES} byte frame bound",
            line.len()
        )));
    }
    // Read the version first so an unknown version is not reported as an unknown field.
    let raw: Value = serde_json::from_str(line).map_err(|e| BackendError::Frame(e.to_string()))?;
    let version = raw.get("protocol").and_then(Value::as_u64).ok_or_else(|| {
        BackendError::Refused(Refusal::new(
            "protocol",
            "the request names no protocol version",
            None,
        ))
    })?;
    let version = u32::try_from(version).unwrap_or(u32::MAX);
    if !supported.contains(&version) {
        return Err(BackendError::UnsupportedVersion {
            requested: version,
            supported: supported.to_vec(),
        });
    }
    serde_json::from_value::<Envelope>(raw).map_err(|e| {
        BackendError::Refused(Refusal::new(
            "request",
            &format!("refused by name: {e}"),
            None,
        ))
    })
}

// ---- the wire client -------------------------------------------------------

/// A failed exchange, and whether the request line reached the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub sent: bool,
    pub message: String,
}

/// One request line out, one reply line back.
pub trait Transport: Send {
    fn exchange(&mut self, line: &str) -> Result<String, TransportError>;
    /// [`Transport::exchange`] of a mutation. A transport with a read timeout waits as long as the peer may
    /// legitimately take to perform `body`.
    fn exchange_mutation(
        &mut self,
        line: &str,
        _body: &Mutation,
    ) -> Result<String, TransportError> {
        self.exchange(line)
    }
}

/// The longest stop grace the server waits for, whatever the request names.
pub const MAX_STOP_GRACE_SECS: u64 = 600;

/// How long a [`UnixTransport`] waits for the whole reply to one call. Each wait must be above the longest
/// legitimate server wait for that call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadTimeouts {
    /// Every call that is neither a prepare nor a stop.
    pub call: Duration,
    /// A `prepare`, which the server gives its whole image preparation deadline.
    pub prepare: Duration,
    /// What a stop gets above its grace.
    pub stop_margin: Duration,
    /// The length of one second of stop grace. One second, except where a test shortens the time scale.
    pub grace_second: Duration,
}

impl ReadTimeouts {
    /// The same wait for every call, a stop's grace counted in real seconds on top.
    pub fn uniform(wait: Duration) -> ReadTimeouts {
        ReadTimeouts {
            call: wait,
            prepare: wait,
            stop_margin: wait,
            grace_second: Duration::from_secs(1),
        }
    }

    /// The wait for one call: `body` is `None` for a call that is not a mutation.
    pub fn wait_for(&self, body: Option<&Mutation>) -> Duration {
        match body {
            Some(Mutation::Prepare | Mutation::PrepareLaunch { .. }) => self.prepare,
            Some(Mutation::Stop { grace_secs }) => self
                .grace_second
                .saturating_mul((*grace_secs).min(MAX_STOP_GRACE_SECS) as u32)
                .saturating_add(self.stop_margin),
            _ => self.call,
        }
    }
}

/// A unix socket carrying the line protocol of service-seam.md.
pub struct UnixTransport {
    reader: BufReader<UnixStream>,
    /// `None` waits for a reply until the peer answers or closes.
    timeouts: Option<ReadTimeouts>,
    /// A read timed out. The late reply may still arrive, so nothing more is asked on this connection.
    dead: bool,
}

/// Why a reply line was not read.
enum ReadFault {
    TimedOut,
    Io(std::io::Error),
}

impl UnixTransport {
    pub fn connect(path: &Path) -> std::io::Result<UnixTransport> {
        Ok(UnixTransport {
            reader: BufReader::new(UnixStream::connect(path)?),
            timeouts: None,
            dead: false,
        })
    }

    /// Give up on a reply that is not whole in time. The exchange fails as sent, and every later one on this
    /// transport fails as not sent.
    pub fn with_read_timeouts(mut self, timeouts: ReadTimeouts) -> UnixTransport {
        self.timeouts = Some(timeouts);
        self
    }

    fn ask(&mut self, line: &str, body: Option<&Mutation>) -> Result<String, TransportError> {
        if self.dead {
            return Err(TransportError {
                sent: false,
                message: "the connection is not used again after a read timeout".into(),
            });
        }
        let wait = self.timeouts.map(|t| t.wait_for(body));
        let w = self.reader.get_mut();
        w.write_all(line.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .map_err(|e| TransportError {
                sent: false,
                message: e.to_string(),
            })?;
        let read = match wait {
            None => {
                let mut reply = String::new();
                (&mut self.reader)
                    .take(MAX_FRAME_BYTES as u64 + 1)
                    .read_line(&mut reply)
                    .map(|_| reply)
                    .map_err(ReadFault::Io)
            }
            Some(wait) => self.read_within(wait),
        };
        match read {
            Ok(reply) if reply.is_empty() => Err(TransportError {
                sent: true,
                message: "the peer closed before replying".into(),
            }),
            Ok(reply) if reply.len() > MAX_FRAME_BYTES => Err(TransportError {
                sent: true,
                message: "the reply exceeds the frame bound".into(),
            }),
            Ok(reply) => Ok(reply.trim_end().to_owned()),
            Err(ReadFault::TimedOut) => {
                self.dead = true;
                Err(TransportError {
                    sent: true,
                    message: format!(
                        "no reply within {} s",
                        wait.unwrap_or_default().as_secs_f64()
                    ),
                })
            }
            Err(ReadFault::Io(e)) => Err(TransportError {
                sent: true,
                message: e.to_string(),
            }),
        }
    }

    /// One reply line, read by a deadline for the whole of it, so a peer that trickles bytes does not extend it.
    /// It stops one byte past the frame bound.
    fn read_within(&mut self, wait: Duration) -> Result<String, ReadFault> {
        let until = Instant::now().checked_add(wait);
        let mut reply = Vec::new();
        while !reply.ends_with(b"\n") && reply.len() <= MAX_FRAME_BYTES {
            if self.reader.buffer().is_empty() {
                let left = until.map_or(wait, |u| u.saturating_duration_since(Instant::now()));
                if left.is_zero() {
                    return Err(ReadFault::TimedOut);
                }
                self.reader
                    .get_ref()
                    .set_read_timeout(Some(left))
                    .map_err(ReadFault::Io)?;
            }
            let buf = match self.reader.fill_buf() {
                Ok(buf) => buf,
                Err(e) => match e.kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                        return Err(ReadFault::TimedOut)
                    }
                    _ => return Err(ReadFault::Io(e)),
                },
            };
            if buf.is_empty() {
                break;
            }
            let line = buf
                .iter()
                .position(|b| *b == b'\n')
                .map_or(buf.len(), |i| i + 1);
            let taken = line.min(MAX_FRAME_BYTES + 1 - reply.len());
            reply.extend_from_slice(&buf[..taken]);
            self.reader.consume(taken);
        }
        String::from_utf8(reply)
            .map_err(|e| ReadFault::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }
}

impl Transport for UnixTransport {
    fn exchange(&mut self, line: &str) -> Result<String, TransportError> {
        self.ask(line, None)
    }
    fn exchange_mutation(&mut self, line: &str, body: &Mutation) -> Result<String, TransportError> {
        self.ask(line, Some(body))
    }
}

use std::io::Read as _;

/// A `Backend` that speaks version 1 lines over a `Transport`. It negotiates
/// before any operation. It never resends a request whose reply it lost.
pub struct WireBackend<T: Transport> {
    t: Mutex<T>,
    caps: Capabilities,
    started: Instant,
    window: Duration,
    /// The job-scoped signed token (`socket_grant`) this client presents on
    /// every line. `None` for a peer that serves version 1 without the gate.
    token: Option<String>,
    /// How a stream gets a connection of its own. Without one this client has
    /// no streaming transport and refuses `events` and `logs` by name.
    dialer: Option<Arc<dyn StreamDialer>>,
}

impl<T: Transport> WireBackend<T> {
    /// Negotiate a version and read the peer's capabilities. Fails if no
    /// common version exists.
    pub fn connect(t: T, supported: &[u32]) -> Result<WireBackend<T>, BackendError> {
        Self::connect_inner(t, supported, None)
    }

    /// As `connect`, presenting `token` on the negotiation line and on every
    /// request after it. A gated server (`service::serve_v1`) refuses a line
    /// with no token as `token-missing`, so a client of one connects this way.
    /// The token is a secret: it is never logged and never put in a reply.
    pub fn connect_with_token(
        t: T,
        supported: &[u32],
        token: &str,
    ) -> Result<WireBackend<T>, BackendError> {
        Self::connect_inner(t, supported, Some(token.to_owned()))
    }

    fn connect_inner(
        mut t: T,
        supported: &[u32],
        token: Option<String>,
    ) -> Result<WireBackend<T>, BackendError> {
        // `op` names the read the gate authorizes; `hello` carries the versions.
        let mut hello = json!({ "op": "capabilities", "hello": { "versions": supported } });
        if let Some(tok) = &token {
            hello["token"] = Value::String(tok.clone());
        }
        let hello = hello.to_string();
        let reply = t
            .exchange(&hello)
            .map_err(|e| BackendError::NotSent(e.message))?;
        let v: Value =
            serde_json::from_str(&reply).map_err(|e| BackendError::Frame(e.to_string()))?;
        let result = reply_result(&v)?;
        let version = result.get("version").and_then(Value::as_u64).unwrap_or(0) as u32;
        if !supported.contains(&version) {
            return Err(BackendError::UnsupportedVersion {
                requested: version,
                supported: supported.to_vec(),
            });
        }
        let caps: Capabilities =
            serde_json::from_value(result.get("capabilities").cloned().unwrap_or(Value::Null))
                .map_err(|e| BackendError::Frame(format!("capabilities: {e}")))?;
        if !caps.protocol_versions.contains(&version) {
            return Err(BackendError::UnsupportedVersion {
                requested: version,
                supported: caps.protocol_versions,
            });
        }
        Ok(WireBackend {
            t: Mutex::new(t),
            caps,
            started: Instant::now(),
            window: SESSION_RETRY_WINDOW,
            token,
            dialer: None,
        })
    }

    /// Give this client a stream transport: one connection per stream, dialled
    /// on demand. Without it `events` and `logs` are refused, whatever the
    /// peer's capabilities say.
    pub fn with_stream_dialer(mut self, dialer: Arc<dyn StreamDialer>) -> Self {
        self.dialer = Some(dialer);
        self
    }

    /// Shorten the session's retry window (tests, stricter operators).
    pub fn with_window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// `attest`: the prepared record of one `ccsd-proxy` incarnation, as this daemon journalled it
    /// (`attest_wire.rs`): its domain, deployment, service id, generation, digest and activation
    /// nonce, each id in hex. A caller that binds the incarnation's CCSD session reads it here, between
    /// `prepare` and `activate` (feature `melt-deploy-accepts-env-opt-in`). The socket grant's op table
    /// must name `attest`. It launches, signals and reads no secret.
    pub fn attest(&self, incarnation: &IncarnationId) -> Result<Value, BackendError> {
        let q =
            json!({ "protocol": self.protocol(), "query": "attest", "incarnation": incarnation });
        match self.call(&q) {
            Err(e) => Err(BackendError::NotSent(e.message)),
            Ok(r) => r,
        }
    }

    fn call(&self, v: &Value) -> Result<Result<Value, BackendError>, TransportError> {
        self.call_for(v, None)
    }

    fn call_for(
        &self,
        v: &Value,
        body: Option<&Mutation>,
    ) -> Result<Result<Value, BackendError>, TransportError> {
        let line = match (&self.token, v.as_object()) {
            (Some(tok), Some(o)) => {
                let mut o = o.clone();
                o.insert("token".into(), Value::String(tok.clone()));
                Value::Object(o).to_string()
            }
            _ => v.to_string(),
        };
        if line.len() > self.caps.bounds.max_frame_bytes {
            return Ok(Err(BackendError::Frame(format!(
                "{} bytes exceeds the frame bound",
                line.len()
            ))));
        }
        let reply = {
            let mut t = self.t.lock().unwrap_or_else(|p| p.into_inner());
            match body {
                Some(body) => t.exchange_mutation(&line, body)?,
                None => t.exchange(&line)?,
            }
        };
        Ok(serde_json::from_str::<Value>(&reply)
            .map_err(|e| BackendError::Frame(e.to_string()))
            .and_then(|r| reply_result(&r)))
    }
}

fn reply_result(v: &Value) -> Result<Value, BackendError> {
    if v.get("ok") == Some(&Value::Bool(true)) {
        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
    }
    let e = v
        .get("error")
        .ok_or_else(|| BackendError::Frame("a reply with neither result nor error".into()))?;
    let msg = e.get("message").and_then(Value::as_str).unwrap_or("");
    if let Some(r) = e
        .get("refusal")
        .and_then(|r| serde_json::from_value::<Refusal>(r.clone()).ok())
    {
        return Err(BackendError::Refused(r));
    }
    match e.get("kind").and_then(Value::as_str) {
        Some("refused") | Some("bad_request") => {
            Err(BackendError::Refused(Refusal::new("request", msg, None)))
        }
        _ => Err(BackendError::Backend(msg.to_owned())),
    }
}

impl<T: Transport> Backend for WireBackend<T> {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(self.caps.clone())
    }

    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
        if self.started.elapsed() > self.window {
            return Err(BackendError::SessionExpired);
        }
        self.caps.admit(request)?;
        let digest = request.body_digest();
        let unknown = |reason: String| Operation {
            request: request.request.clone(),
            digest: digest.clone(),
            state: OperationState::Unknown { reason },
        };
        let wire = serde_json::to_value(request).map_err(|e| BackendError::Frame(e.to_string()))?;
        match self.call_for(&wire, Some(&request.body)) {
            // Never written: nothing can have happened.
            Err(TransportError {
                sent: false,
                message,
            }) => Err(BackendError::NotSent(message)),
            // Written, no usable reply: the effect is not known. Do not resend.
            Err(TransportError {
                sent: true,
                message,
            }) => Ok(unknown(format!(
                "no reply after the request was sent: {message}"
            ))),
            Ok(Err(BackendError::Refused(r))) => Err(BackendError::Refused(r)),
            Ok(Err(e)) => Ok(unknown(format!("unusable reply: {e}"))),
            Ok(Ok(result)) => match serde_json::from_value::<Operation>(result) {
                Ok(op) if op.request == request.request && op.digest == digest => Ok(op),
                Ok(op) => Ok(unknown(format!(
                    "the reply answers request {} with digest {}, not this request",
                    op.request, op.digest
                ))),
                Err(e) => Ok(unknown(format!("the reply is not an operation: {e}"))),
            },
        }
    }

    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        if self.started.elapsed() > self.window {
            return Err(BackendError::SessionExpired);
        }
        let q = json!({ "protocol": self.caps.protocol_versions.iter().max(), "query": "operation",
                        "session": session, "request": request });
        match self.call(&q) {
            Err(e) => Err(BackendError::NotSent(e.message)),
            Ok(Err(e)) => Err(e),
            Ok(Ok(v)) => {
                let op = serde_json::from_value::<Operation>(v)
                    .map_err(|e| BackendError::Frame(e.to_string()))?;
                if &op.request != request {
                    return Err(BackendError::Frame(
                        "the reply answers a different request".into(),
                    ));
                }
                Ok(op)
            }
        }
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let q = json!({ "protocol": self.caps.protocol_versions.iter().max(), "query": "snapshot", "scope": scope });
        match self.call(&q) {
            Err(e) => Err(BackendError::NotSent(e.message)),
            Ok(Err(e)) => Err(e),
            Ok(Ok(v)) => serde_json::from_value(v).map_err(|e| BackendError::Frame(e.to_string())),
        }
    }

    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.event_stream(scope, after, StreamRequest::default())
            .map(|(s, _)| s)
    }

    fn logs(
        &self,
        incarnation: &IncarnationId,
        from: LogCursor,
    ) -> Result<LogStream, BackendError> {
        self.log_stream(incarnation, from, None, StreamRequest::default())
            .map(|(s, _)| s)
    }
}

// ---- the client's streams ---------------------------------------------------

impl<T: Transport> WireBackend<T> {
    /// Open the event stream of one scope, replaying from just after `after`.
    /// The returned [`StreamStatus`] carries the cursor to persist and the
    /// reason the stream ended, neither of which fits in `Stream` itself.
    pub fn event_stream(
        &self,
        scope: &Scope,
        after: Cursor,
        want: StreamRequest,
    ) -> Result<(EventStream, Arc<StreamStatus>), BackendError> {
        if !self.caps.events {
            return Err(BackendError::Refused(Refusal::new(
                "events",
                &format!("{} serves no event stream", self.caps.provider),
                Some("events"),
            )));
        }
        let req = json!({
            "protocol": self.protocol(),
            "query": "events",
            "scope": scope,
            "after": after,
            "stream": want.wire(),
        });
        self.open_stream(req, want, |c, e: &Event, _| c.event = Some(e.cursor))
    }

    /// Open the redacted log stream of one incarnation. `from` is a position
    /// in the public stream's own offset space; `LogCursor { segment: 0,
    /// offset: 0 }` means the start of what is retained. A raw position is not
    /// a public one and is refused by name, never served other bytes.
    pub fn log_stream(
        &self,
        incarnation: &IncarnationId,
        from: LogCursor,
        redaction_version: Option<&str>,
        want: StreamRequest,
    ) -> Result<(LogStream, Arc<StreamStatus>), BackendError> {
        if !self.caps.logs {
            return Err(BackendError::Refused(Refusal::new(
                "logs",
                &format!("{} serves no log stream", self.caps.provider),
                Some("logs"),
            )));
        }
        let mut req = json!({
            "protocol": self.protocol(),
            "query": "logs",
            "incarnation": incarnation,
            "from": from,
            "stream": want.wire(),
        });
        if let Some(v) = redaction_version {
            req["redaction_version"] = Value::String(v.to_owned());
        }
        self.open_stream(req, want, |c, _: &LogChunk, through| {
            if let Some(t) = through {
                c.public = Some(t);
            }
        })
    }

    fn protocol(&self) -> u32 {
        self.caps
            .protocol_versions
            .iter()
            .copied()
            .max()
            .unwrap_or(PROTOCOL_VERSION)
    }

    fn open_stream<I: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        mut req: Value,
        want: StreamRequest,
        note: fn(&mut Cursors, &I, Option<LogCursor>),
    ) -> Result<(Stream<I>, Arc<StreamStatus>), BackendError> {
        let dialer = self.dialer.as_ref().ok_or_else(|| {
            BackendError::Refused(Refusal::new(
                "stream",
                "this client was given no stream transport",
                None,
            ))
        })?;
        if let Some(tok) = &self.token {
            req["token"] = Value::String(tok.clone());
        }
        let line = req.to_string();
        if line.len() > self.caps.bounds.max_frame_bytes {
            return Err(BackendError::Frame(format!(
                "{} bytes exceeds the frame bound",
                line.len()
            )));
        }
        let (reply, transport) = dialer
            .dial(&line)
            .map_err(|e| BackendError::NotSent(e.message))?;
        let v: Value =
            serde_json::from_str(&reply).map_err(|e| BackendError::Frame(e.to_string()))?;
        let result = reply_result(&v)?;
        if result.get("stream").is_none() {
            return Err(BackendError::Frame(
                "the reply to a stream request opened no stream".into(),
            ));
        }
        // The server clamps both bounds; buffer what it agreed to.
        let buffer = result
            .get("stream")
            .and_then(|s| s.get("buffer"))
            .and_then(Value::as_u64)
            .map(|b| b as usize)
            .unwrap_or(want.buffer);
        // A grace over the server's deadline, so its own `end` frame arrives
        // before this side gives up and reports a deadline of its own.
        let (tx, rx) = stream::<I>(buffer, Some(want.deadline + Duration::from_secs(5)));
        let status = Arc::new(StreamStatus::default());
        let theirs = Arc::clone(&status);
        std::thread::Builder::new()
            .name("fastenv-stream".to_owned())
            .spawn(move || pump_frames(transport, tx, theirs, note))
            .map_err(|e| BackendError::Backend(format!("cannot start a stream reader: {e}")))?;
        Ok((rx, status))
    }
}

// ---- shared adapter contract vectors ---------------------------------------

/// One named vector and its outcome.
pub type VectorOutcome = (&'static str, Result<(), String>);

fn sample_spec(tier: &str, profile: &str, mode: &str, egress: &[&str]) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: format!("sha256:{}", "a".repeat(64)),
        },
        command: vec!["/bin/true".into()],
        env: BTreeMap::new(),
        network: NetworkSpec {
            egress: egress.iter().map(|s| s.to_string()).collect(),
            ingress: vec![],
        },
        limits: Limits::default(),
        tier: tier.into(),
        profile: profile.into(),
        credentials: Credentials { mode: mode.into() },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

fn sample(protocol: u32, body: Mutation) -> Envelope {
    Envelope {
        protocol,
        session: SessionId::parse("5b2f4c1e-0000-4000-8000-000000000001").unwrap(),
        request: RequestId::parse("b827906d-b0cd-493d-a436-1e307de05c64").unwrap(),
        scope: Scope {
            deployment_id: DeploymentId::parse("contract").unwrap(),
            service_id: ServiceId::parse("vector").unwrap(),
        },
        expected_generation: None,
        incarnation: Some(IncarnationId::parse("0d8f2a3c-0000-4000-8000-0000000000aa").unwrap()),
        body,
    }
}

/// Run every vector an adapter must pass, against a backend that has no
/// running service in the scope `contract/vector`. Each vector is a refusal
/// or an honesty rule, so none starts a process.
pub fn run_adapter_contract(b: &dyn Backend) -> Vec<VectorOutcome> {
    let mut out: Vec<VectorOutcome> = Vec::new();
    let caps = match b.capabilities() {
        Ok(c) => c,
        Err(e) => return vec![("capabilities", Err(format!("capabilities failed: {e}")))],
    };

    out.push((
        "capabilities-are-honest",
        (|| {
            if caps.provider.is_empty() {
                return Err("provider is empty".into());
            }
            if !caps.protocol_versions.contains(&PROTOCOL_VERSION) {
                return Err("version 1 is not listed".into());
            }
            if caps.tiers.iter().any(|t| t != "grant") {
                return Err(format!(
                    "tiers {:?} include one that is not allowed",
                    caps.tiers
                ));
            }
            for o in &caps.operations {
                if !MUTATION_OPS.contains(&o.as_str())
                    && !crate::nest_wire::NEST_OPERATIONS.contains(&o.as_str())
                    && !crate::agent_wire::AGENT_QUERIES.contains(&o.as_str())
                    && !crate::agent_volume_wire::AGENT_VOLUME_QUERIES.contains(&o.as_str())
                {
                    return Err(format!("operation {o:?} is not in the contract"));
                }
            }
            if !caps.profiles.is_empty() && caps.tiers.is_empty() {
                return Err("a profile is listed with no tier".into());
            }
            if caps.disk == Some(DiskBound::Observed)
                && caps
                    .profiles
                    .iter()
                    .any(|p| crate::quota::is_hostile_writer_profile(p))
            {
                return Err(
                    "an observed disk bound cannot back hostile-writer profiles (native-agent-proxy, ci-isolated)"
                        .into(),
                );
            }
            Ok(())
        })(),
    ));

    out.push(("unsupported-protocol-is-refused", {
        let r = b.submit(&sample(99, Mutation::Prepare));
        refused_or_version(r, "protocol")
    }));

    out.push(("trusted-tier-is-refused", {
        let mut c = caps.clone();
        if !c.operations.iter().any(|o| o == "create") {
            c.operations.push("create".into());
        }
        // The shared admission rule must refuse it whatever the provider lists.
        let local = c.admit(&sample(
            1,
            Mutation::Create {
                spec: sample_spec("trusted", "native-worker", "none", &[]),
            },
        ));
        let remote = b.submit(&sample(
            1,
            Mutation::Create {
                spec: sample_spec("trusted", "native-worker", "none", &[]),
            },
        ));
        match (local, remote) {
            (Err(r), Err(BackendError::Refused(_))) if r.field == "tier" => Ok(()),
            (l, r) => Err(format!(
                "expected a tier refusal from both, got {l:?} and {r:?}"
            )),
        }
    }));

    out.push((
        "unadvertised-operations-are-refused",
        (|| {
            for op in MUTATION_OPS {
                if caps.operations.iter().any(|o| o == op) {
                    continue;
                }
                let body = match op {
                    "pull" => Mutation::Pull {
                        image: sample_spec("grant", "x", "none", &[]).image,
                    },
                    "create" => Mutation::Create {
                        spec: sample_spec("grant", "native-worker", "none", &[]),
                    },
                    "prepare" => Mutation::Prepare,
                    "activate" => Mutation::Activate,
                    "replace" => Mutation::Replace {
                        spec: sample_spec("grant", "native-worker", "none", &[]),
                    },
                    "stop" => Mutation::Stop { grace_secs: 1 },
                    "signal" => Mutation::Signal { signal: 15 },
                    "exec" => Mutation::Exec {
                        command: vec!["true".into()],
                        limits: Limits::default(),
                    },
                    _ => Mutation::Remove,
                };
                match b.submit(&sample(1, body)) {
                    Err(BackendError::Refused(r))
                        if r.field == "op" && r.missing_capability.is_some() => {}
                    other => return Err(format!("{op} is not advertised but returned {other:?}")),
                }
            }
            Ok(())
        })(),
    ));

    out.push(("undeclared-egress-is-refused", {
        if !caps.operations.iter().any(|o| o == "create") {
            Ok(())
        } else {
            let (tier, profile, mode) = (
                caps.tiers
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "grant".into()),
                caps.profiles
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "native-worker".into()),
                caps.credential_modes
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "none".into()),
            );
            match b.submit(&sample(
                1,
                Mutation::Create {
                    spec: sample_spec(&tier, &profile, &mode, &["collector-not-granted"]),
                },
            )) {
                Err(BackendError::Refused(r))
                    if r.field == "network.egress"
                        || r.field == "profile"
                        || r.field == "tier"
                        || r.field == "credentials.mode" =>
                {
                    Ok(())
                }
                other => Err(format!("an undeclared egress endpoint returned {other:?}")),
            }
        }
    }));

    out.push(("a-never-seen-request-is-not-success", {
        let s = SessionId::parse("5b2f4c1e-0000-4000-8000-0000000000ff").unwrap();
        let r = RequestId::parse("c0ffee00-0000-4000-8000-0000000000ff").unwrap();
        match b.operation(&s, &r) {
            Ok(op) if op.is_succeeded() => Err("an unseen request reported success".into()),
            _ => Ok(()),
        }
    }));

    out.push(("an-absent-service-is-not-running", {
        let scope = sample(1, Mutation::Prepare).scope;
        match b.snapshot(&scope) {
            Ok(s)
                if s.services
                    .iter()
                    .any(|v| v.lifecycle == Lifecycle::Running && v.scope == scope) =>
            {
                Err("an absent service is reported running".into())
            }
            _ => Ok(()),
        }
    }));

    out
}

fn refused_or_version(r: Result<Operation, BackendError>, field: &str) -> Result<(), String> {
    match r {
        Err(BackendError::Refused(x)) if x.field == field => Ok(()),
        Err(BackendError::UnsupportedVersion { .. }) => Ok(()),
        other => Err(format!("expected a refusal of {field}, got {other:?}")),
    }
}
