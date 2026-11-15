//! Proposed container log adapter interfaces. Not encoded by the current
//! wire protocol.
use std::num::NonZeroU64;

// Plan: ccsd-container-log-adapter
// Intent: durable incident storage precedes acknowledgment of raw log input.
// Approach: monitor source registration, cursor durability and local denial stay separate
// from public redaction and upstream provider revocation.
// Status: still a proposed *wire* shape. Since 29 October 2026 the behaviour exists as a
// library in `ccsd-core` (`log_source.rs`, `monitor.rs`, `monitor_ops.rs`) and `ccsd-scanner`:
// raw-spool access, scanning, durable incident and cursor records, attributable local denial
// and the source freeze are implemented and tested there. Since 15 November 2026 message types 86 to 97 (`monitor_wire`) carry the incident reads and the monitor's cursor, incident, gap and health calls, and the `ccsd` binary starts a `ccsd-monitor` process. No message carries a source batch or receipt, and source registration is operator
// configuration rather than the signed policy ADR 0006 asks for. The types below are the
// shapes a later wire feature would encode, kept so the protocol crate records the intent;
// they are not the library's own API, which is in `ccsd_core::log_source`.
#[derive(Debug, Clone)]
pub struct MonitorSource {
    pub incarnation: String,
    pub policy_epoch: NonZeroU64,
    pub source_registration: [u8; 32],
    pub segment: u64,
    pub offset: u64,
    pub max_chunk_bytes: NonZeroU64,
}
#[derive(Debug, Clone, Copy)]
pub enum MonitorHealth {
    Fresh,
    Gap,
    Stale,
    Unavailable,
}
#[derive(Debug, Clone, Copy)]
pub enum ProviderRevocation {
    Pending,
    Confirmed,
    Unsupported,
    Unknown,
}
pub trait DurableMonitor {
    type PersistedIncident;
    type Error;
    fn scan_and_persist(
        &self,
        source: &MonitorSource,
        protected_bytes: &[u8],
    ) -> Result<Self::PersistedIncident, Self::Error>;
    fn deny_and_acknowledge(
        &self,
        source: &MonitorSource,
        incident: Self::PersistedIncident,
    ) -> Result<(), Self::Error>;
}
