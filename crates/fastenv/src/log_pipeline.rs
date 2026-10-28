//! Log streaming and telemetry seams. Proposal only; no log is read, stored or streamed here.
//! Reuses the existing wire identities `IncarnationId`, `LogCursor` and `Scope`.
use crate::backend::{IncarnationId, LogCursor, Scope};
use std::num::NonZeroU64;

// Plan: fastenv-runtime-log-pipeline, fastenv-wire-event-log-streams
// Intent: keep the raw monitor channel and the redacted public channel from being confused.
// Approach: two distinct cursor types over the existing `LogCursor`, each bound to one incarnation.
// Status: shared vocabulary; no capture, redaction, durable cursor or stream is implemented.
/// Position in the protected raw stream. Only an enrolled monitor may hold one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMonitorCursor {
    pub incarnation: IncarnationId,
    pub position: LogCursor,
    pub policy_epoch: NonZeroU64,
}
/// Position in the redacted stream that clients may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicLogCursor {
    pub incarnation: IncarnationId,
    pub position: LogCursor,
    pub redaction_version: String,
}
#[derive(Debug, Clone)]
pub struct StreamIntent<C> {
    /// Where to resume; `None` means from the start of the retained stream, never "from now".
    pub resume_from: Option<C>,
    pub max_bytes: NonZeroU64,
}

// Plan: fastenv-runtime-log-pipeline
// Intent: bounded raw protected capture with a privileged monitor subscription whose acknowledgment
//         follows durable incident storage; public redaction happens after the monitor has seen the bytes.
// Approach: the monitor acknowledges a raw cursor only with a persisted-incident token; gaps are explicit.
//           Required-monitor profiles fail closed on monitoring loss. CCSD's side is ccsd-container-log-adapter.
// Status: proposed scaffold; nothing implements the trait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureGap {
    Rotation,
    SpoolFull,
    Restart,
    Unknown(String),
}
pub trait ProtectedCapture {
    type MonitorSubscription;
    type PersistedIncidents;
    type Error;
    fn subscribe_monitor(
        &self,
        from: &RawMonitorCursor,
    ) -> Result<Self::MonitorSubscription, Self::Error>;
    fn acknowledge(
        &self,
        through: &RawMonitorCursor,
        stored: Self::PersistedIncidents,
    ) -> Result<(), Self::Error>;
}

// Plan: fastenv-wire-event-log-streams
// Intent: cancellable bounded wire event and redacted-log streams scoped by principal and incarnation,
//         with durable cursors, explicit retention gaps and snapshot recovery.
// Approach: the server half of `Backend::events`/`Backend::logs` (today `WireBackend` refuses both);
//           token policy and revocation are rechecked for the life of the stream.
// Status: proposed scaffold; no opcode, stream transport or backpressure exists.
pub trait ScopedStreams {
    type VerifiedCaller;
    type LogStream;
    type Error;
    fn open_public_logs(
        &self,
        caller: &Self::VerifiedCaller,
        intent: &StreamIntent<PublicLogCursor>,
    ) -> Result<Self::LogStream, Self::Error>;
}

// Plan: fastenv-runtime-telemetry
// Intent: enrolled principal/incarnation/tier attribution with bounded exporter queues and an explicitly
//         granted collector; a caller cannot replace the destination or block cleanup on an export.
// Approach: the collector is an operator-declared endpoint name from `NetworkSpec::egress`, never a URL;
//           dropped samples are counted.
// Status: proposed scaffold; no collector or exporter is configured.
#[derive(Debug, Clone)]
pub struct TelemetryIntent {
    pub scope: Scope,
    pub incarnation: IncarnationId,
    pub retention_version: String,
    pub collector_endpoint: String,
    pub max_queued_records: NonZeroU64,
    pub sampling_digest: [u8; 32],
}
