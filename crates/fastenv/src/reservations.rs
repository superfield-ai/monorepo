//! Capacity reservation seams. Proposal only.
use std::num::NonZeroU64;

// Plan: fastenv-reservations-and-cgroup-accounting
// Intent: reserve cgroup/accounting slots before process start; never infer capacity.
// Approach: separate reservation intent from observed capacity and reclaim policy.
// Status: proposal only; no reservation is created or enforced.
#[derive(Debug, Clone)]
pub struct ReservationIntent {
    pub controller_epoch: NonZeroU64,
    pub requested_bytes: NonZeroU64,
    pub requested_pids: NonZeroU64,
    pub preferred_node: Option<String>,
}
#[derive(Debug, Clone)]
pub enum CapacityState {
    Available { free_bytes: u64, free_pids: u64 },
    Constrained { reason: String },
    Unknown,
}
