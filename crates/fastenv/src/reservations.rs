//! Controller and capacity reservation seams. Proposal only; no reservation is created or enforced.
use crate::backend::{Generation, Scope};
use std::num::NonZeroU64;

// Plan: fastenv-controller-reservations
// Intent: durable controller acquisition with monotonically fenced epochs, and atomic worker-type and
//         ancestry-budget replica reservations that count prepared, starting, draining and uncertain work.
// Approach: an epoch-fenced lease is required for every reservation; capacity evidence that is absent is
//           `Unknown`, never free. The scheduler (melt-scheduler) consumes this; it keeps no second store.
// Status: proposed scaffold; no reservation store, epoch or recovery exists, nothing implements the trait.
#[derive(Debug, Clone)]
pub struct ReservationIntent {
    pub scope: Scope,
    pub generation: Generation,
    pub controller_epoch: NonZeroU64,
    pub requested_bytes: NonZeroU64,
    pub requested_pids: NonZeroU64,
    pub max_replicas: NonZeroU64,
}
#[derive(Debug, Clone)]
pub enum CapacityState {
    Available {
        free_bytes: u64,
        free_pids: u64,
    },
    Constrained {
        reason: String,
    },
    /// Absent evidence is never read as free capacity.
    Unknown,
}
pub trait ControllerReservations {
    type ControllerLease;
    type Reservation;
    type Error;
    /// A stale epoch is refused; a restart-overlapping acquisition cannot exceed `max_replicas`.
    fn acquire_or_renew(
        &self,
        scope: &Scope,
        epoch: NonZeroU64,
    ) -> Result<Self::ControllerLease, Self::Error>;
    fn reserve(
        &self,
        lease: &Self::ControllerLease,
        intent: &ReservationIntent,
    ) -> Result<Self::Reservation, Self::Error>;
    /// Capacity returns only after reconciled cleanup of the reserved incarnation.
    fn release_after_cleanup(
        &self,
        reservation: Self::Reservation,
    ) -> Result<CapacityState, Self::Error>;
}
