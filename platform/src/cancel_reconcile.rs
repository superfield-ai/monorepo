//! Cancellation reconciliation seam for dispatched service requests. Proposal only: nothing is persisted,
//! no executor is called, and the binary's `requests::cancel_op` and `dispatch::cancel` are unchanged.
//!
//! The dispatcher is implemented on main in the binary-only modules `dispatch.rs` (durable outbox, one
//! `op-<uuid>` operation per request) and `executor.rs` (the `Executor` transport with `cancel`). This library
//! cannot link them, so it names them and holds a copy of the dispatch row identity (`DispatchRef`).
use crate::customer_work::{DispatchRef, RequestScope};

// Plan: platform-request-cancel-reconcile
// Intent: authorized idempotent cancel/terminate across queued and running requests using exact
//         incarnations, with pending-cleanup, interrupted and unknown states instead of false success.
// Approach: today `requests::cancel_op` sets `service_requests.status = 'canceled'` and calls
//           `dispatch::cancel`, which marks the dispatch record canceled in the same transaction. It then
//           calls `Dispatcher::cancel_downstream` once, best effort, and answers 200. For running work this
//           seam would report `CancelPending`/`CleanupPending` until the executor, children, credential grants,
//           artifacts and usage reconcile, querying the same operation id through `Executor::query`.
// Status: proposed scaffold; nothing implements the trait and main's cancel path is unchanged.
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
