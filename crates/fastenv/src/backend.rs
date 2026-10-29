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
    Tcp { port: u16 },
    Http { port: u16, path: String },
    Exec { command: Vec<String> },
}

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
}

impl Refusal {
    pub fn new(field: &str, reason: &str, missing: Option<&str>) -> Refusal {
        Refusal {
            field: field.to_owned(),
            reason: reason.to_owned(),
            missing_capability: missing.map(str::to_owned),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused {}: {}", self.field, self.reason)?;
        if let Some(c) = &self.missing_capability {
            write!(f, " (missing capability {c})")?;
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
    /// The provider does not observe health.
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
    /// Endpoint names a spec may name in `network.egress`.
    pub egress_endpoints: Vec<String>,
    pub disk: Option<DiskBound>,
    /// Operation records survive a restart of the provider.
    pub durable_operations: bool,
    /// The provider allocates generations and compares them.
    pub generations: bool,
    pub events: bool,
    pub logs: bool,
    pub bounds: Bounds,
}

impl Capabilities {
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
        if spec.limits.disk_bytes.is_some() && self.disk.is_none() {
            return Err(Refusal::new(
                "limits.disk_bytes",
                "the provider declares neither a hard nor an observed disk bound",
                Some("disk"),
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
                return Next::End(if q.overflowed {
                    StreamEnd::Lagged
                } else {
                    StreamEnd::Closed
                });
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

pub type EventStream = Stream<Event>;
pub type LogStream = Stream<LogChunk>;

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
}

/// A unix socket carrying the line protocol of service-seam.md.
pub struct UnixTransport {
    reader: BufReader<UnixStream>,
}

impl UnixTransport {
    pub fn connect(path: &Path) -> std::io::Result<UnixTransport> {
        Ok(UnixTransport {
            reader: BufReader::new(UnixStream::connect(path)?),
        })
    }
}

impl Transport for UnixTransport {
    fn exchange(&mut self, line: &str) -> Result<String, TransportError> {
        let w = self.reader.get_mut();
        w.write_all(line.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .map_err(|e| TransportError {
                sent: false,
                message: e.to_string(),
            })?;
        let mut reply = String::new();
        match (&mut self.reader)
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_line(&mut reply)
        {
            Ok(0) => Err(TransportError {
                sent: true,
                message: "the peer closed before replying".into(),
            }),
            Ok(_) if reply.len() > MAX_FRAME_BYTES => Err(TransportError {
                sent: true,
                message: "the reply exceeds the frame bound".into(),
            }),
            Ok(_) => Ok(reply.trim_end().to_owned()),
            Err(e) => Err(TransportError {
                sent: true,
                message: e.to_string(),
            }),
        }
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
        })
    }

    /// Shorten the session's retry window (tests, stricter operators).
    pub fn with_window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    fn call(&self, v: &Value) -> Result<Result<Value, BackendError>, TransportError> {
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
        let reply = self
            .t
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .exchange(&line)?;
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
        match self.call(&wire) {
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

    fn events(&self, _scope: &Scope, _after: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "events",
            "the line client has no streaming transport yet",
            Some("events"),
        )))
    }

    fn logs(
        &self,
        _incarnation: &IncarnationId,
        _from: LogCursor,
    ) -> Result<LogStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "logs",
            "the line client has no streaming transport yet",
            Some("logs"),
        )))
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
                if !MUTATION_OPS.contains(&o.as_str()) {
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
