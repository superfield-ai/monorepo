//! Bounded, namespaced context operations (`ctx-operation-runtime`):
//! `docs/contextctl/architecture.md` §7 and the flowd transport paper's
//! 2026-10-09 amendment. Three parts, each a file:
//!
//! - [`plan`]: the normalized, versioned sequential plan and what is rejected
//!   before admission (fan-out, unsupported kinds, missing budgets).
//! - [`state`]: the §7.2 state machine as one pure `transition`, the durable
//!   record, and the reader's view that never carries a private label.
//! - [`runtime`]: durable admission under declared namespace limits, leases
//!   with fencing tokens, separate capacity pools, usage rollups, explicit
//!   cancellation fences and crash recovery.
//!
//! - [`executor`]: bounded execution of one leased step behind an adapter
//!   trait — budgets, scoped grants, server-assigned input envelopes and
//!   retained candidates (`ctx-executor-budgets`).
//!
//! The execution-attempt API, its reservations and its status are untouched;
//! this facility is beside them, never a replacement.

pub mod executor;
pub mod plan;
pub mod runtime;
pub mod state;

pub use plan::{
    normalize, CancellationBehavior, CapacityPool, OperationDefinition, OperationPlan,
    PlanRejection, PlanStep, RetryPolicy, StepBudget, StepDefinition, SUPPORTED_STEP_KINDS,
};
pub use runtime::{
    Admission, AdmissionRequest, CancelReply, ContextOperationRuntime, DomainUsage,
    EffectResolution, NamespaceLimits, PoolReservations, PublicationGuard, PublicationRefusal,
    RuntimeError, RuntimeResult, CONTEXT_OPERATIONS_DIR,
};
pub use state::{
    transition, Event, InputSnapshotRef, InvalidTransition, Lease, OperationRecord, OperationState,
    ParkReason, StepRecord, Usage, VisibleOperation,
};
