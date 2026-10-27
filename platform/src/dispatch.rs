//! Durable dispatch and cancellation seams for service requests. Proposal only; nothing is persisted.
use uuid::Uuid;

use crate::customer_work::{AdmittedRequestRef, RequestScope};

// Plan: platform-service-request-dispatch
// Intent: a durable dispatch/outbox state machine from an admitted request and retained source to one
//         scoped executor operation; claim expiry, crashes and unknown submission outcomes are recovered
//         by querying the same operation, never by creating fresh work.
// Approach: record the executor operation id durably before submission, then submit or query that same
//           id. Today `requests::execute_op` moves a row from `queued` to `running` with no executor
//           identity; that transition is what this seam must replace. Executor adapters stay separate
//           from policy (`executors::ExecutorAdapter`).
// Status: state vocabulary and trait only; no transition is persisted or executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationIdentity { pub request: Uuid, pub executor_operation: Uuid, pub incarnation: Option<String> }
#[derive(Debug, Clone)]
pub enum DispatchState {
    PendingSubmission(OperationIdentity),
    Submitted(OperationIdentity),
    Unknown(OperationIdentity),
    ObservedTerminal { operation: OperationIdentity, result_digest: [u8; 32] },
}
pub trait DurableDispatch {
    type Error;
    /// Durably assign the executor operation id before any submission.
    fn record_intent(&self, admitted: &AdmittedRequestRef) -> Result<OperationIdentity, Self::Error>;
    fn submit_or_query_same(&self, scope: &RequestScope, operation: &OperationIdentity)
        -> Result<DispatchState, Self::Error>;
}

// Plan: platform-request-cancel-reconcile
// Intent: authorized idempotent cancel/terminate across queued and running requests using exact
//         incarnations, with pending-cleanup, interrupted and unknown states instead of false success.
// Approach: today `requests::cancel_op` sets `canceled` at once for queued and running rows. For running
//           work this seam reports `CancelPending`/`CleanupPending` until children, credential grants,
//           artifacts and usage are reconciled.
// Status: proposed scaffold; nothing implements the trait and `cancel_op` is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    Canceled,
    CancelPending(OperationIdentity),
    CleanupPending(OperationIdentity),
    Interrupted(OperationIdentity),
    AlreadyTerminal,
    Unknown(OperationIdentity),
}
pub trait CancelReconciler {
    type Error;
    fn request_cancel(&self, scope: &RequestScope, operation: &OperationIdentity) -> Result<CancelOutcome, Self::Error>;
    fn reconcile(&self, scope: &RequestScope, operation: &OperationIdentity) -> Result<CancelOutcome, Self::Error>;
}
