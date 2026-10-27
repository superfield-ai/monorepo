//! Capacity reservation seams. Proposal only; no reservation is created or enforced.
use crate::backend::{Generation, Scope};
use std::num::NonZeroU64;

// Plan: fastenv-controller-reservations
// Intent: reserve cgroup accounting before process start; never infer capacity.
// Approach: reservation intent names scope and generation and stays separate from observed capacity.
// Status: proposed scaffold; no reservation store, epoch or recovery exists.
#[derive(Debug, Clone)]
pub struct ReservationIntent {
    pub scope: Scope,
    pub generation: Generation,
    pub controller_epoch: NonZeroU64,
    pub requested_bytes: NonZeroU64,
    pub requested_pids: NonZeroU64,
    pub preferred_node: Option<String>,
}
#[derive(Debug, Clone)]
pub enum CapacityState {
    Available { free_bytes: u64, free_pids: u64 },
    Constrained { reason: String },
    /// Absent evidence is never read as free capacity.
    Unknown,
}
