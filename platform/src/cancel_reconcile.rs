//! Cancellation reconciliation seam for dispatched service requests. Proposal only: nothing here is persisted or
//! called. The binary's `cancellation.rs` implements cancellation (`platform/docs/architecture.md`, "Request
//! cancellation").
//!
//! The dispatcher is implemented on main in the binary-only modules `dispatch.rs` (durable outbox, one
//! `op-<uuid>` operation per request) and `executor.rs` (the `Executor` transport with `cancel`). This library
//! cannot link them, so it names them and holds a copy of the dispatch row identity (`DispatchRef`).
use crate::customer_work::{DispatchRef, RequestScope};

// Plan: platform-request-cancel-reconcile
// Intent: authorized idempotent cancel/terminate across queued and running requests using exact
//         incarnations, with pending-cleanup, interrupted and unknown states instead of false success.
// Approach: before this feature `requests::cancel_op` marked the request canceled and asked the executor once,
//           best effort. The binary now reports `cancel_pending`/`cleanup_pending` until the executor, children
//           and credential grants reconcile, querying the same operation id through `Executor::query`.
// Status: superseded. The binary implements cancellation in `cancellation.rs` (`request`, `reconcile`), with the
//         states `cancel_pending`, `cleanup_pending`, `canceled`, `interrupted` and `unknown`. Nothing implements
//         this trait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    Canceled,
    CancelPending(DispatchRef),
    CleanupPending(DispatchRef),
    Interrupted(DispatchRef),
    AlreadyTerminal,
    Unknown(DispatchRef),
}
pub trait CancelReconciler {
    type Error;
    fn request_cancel(
        &self,
        scope: &RequestScope,
        dispatch: &DispatchRef,
    ) -> Result<CancelOutcome, Self::Error>;
    fn reconcile(
        &self,
        scope: &RequestScope,
        dispatch: &DispatchRef,
    ) -> Result<CancelOutcome, Self::Error>;
}
