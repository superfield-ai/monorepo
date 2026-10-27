//! Log streaming and telemetry seams. Proposal only.
use std::num::NonZeroU64;

#[derive(Debug, Clone)]
pub struct RawMonitorCursor {
    pub incarnation: String,
    pub offset: u64,
    pub policy_epoch: NonZeroU64,
}
#[derive(Debug, Clone)]
pub struct PublicLogCursor {
    pub incarnation: String,
    pub offset: u64,
    pub redaction_version: String,
}
#[derive(Debug, Clone, Copy)]
pub enum Replay { None, FromStart, From(RawMonitorCursor) }
#[derive(Debug, Clone)]
pub struct StreamIntent<C> {
    pub cursor: C,
    pub max_bytes: NonZeroU64,
    pub replay: Replay,
}
#[derive(Debug, Clone)]
pub struct TelemetryIntent {
    pub scope: crate::backend::Scope,
    pub incarnation: String,
    pub retention_version: String,
    pub sampling_digest: [u8; 32],
}
