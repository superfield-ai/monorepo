//! Log streaming and telemetry seams. Proposal only; no log is read, stored or streamed here.
//! Reuses the existing wire identities `IncarnationId`, `LogCursor` and `Scope`.
use crate::backend::{IncarnationId, LogCursor, Scope};
use std::num::NonZeroU64;

// Plan: fastenv-runtime-log-pipeline, fastenv-wire-event-log-streams
// Intent: keep the raw monitor channel and the redacted public channel from being confused.
// Approach: two distinct cursor types over the existing `LogCursor`, each bound to one incarnation.
// Status: proposed scaffold; no capture, redaction, durable cursor or stream is implemented.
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

// Plan: fastenv-runtime-telemetry
// Intent: tenant/incarnation-scoped spans and metrics with attributable retention.
// Approach: telemetry intent carries scope and incarnation; collection and egress are separate decisions.
// Status: proposed scaffold; no collector or exporter is configured.
#[derive(Debug, Clone)]
pub struct TelemetryIntent {
    pub scope: Scope,
    pub incarnation: IncarnationId,
    pub retention_version: String,
    pub sampling_digest: [u8; 32],
}
