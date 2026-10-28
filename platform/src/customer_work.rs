//! Customer-work references for the isolated synthesis library. Values here copy identities that the
//! Platform binary already persists; they are never verified authority. No database, executor or route
//! is wired, and the binary's `requests.rs` is not linked into this library.
//!
//! Phase 2 refactor: source pinning, billable admission and request kinds are implemented on main
//! (`requests.rs`: `pin_and_materialize_snapshot`, `submit_op`'s 402/quota gate, `Kind`), so the earlier
//! proposal types for them were removed rather than kept as duplicates. The dispatcher is implemented on main
//! (binary-only `dispatch.rs` and `executor.rs`), so the earlier dispatch proposal (`OperationIdentity`,
//! `DispatchState`, `DurableDispatch`) was removed too; `DispatchRef` copies the row main persists instead.
use uuid::Uuid;

use crate::executors::ExecutorIntent;

#[derive(Debug, Clone)]
pub struct RequestScope {
    pub tenant: Uuid,
    pub project: Option<Uuid>,
    pub request: Uuid,
}

// Copy of the columns `requests::submit_op` writes to `service_requests` (kind, policy_version,
// request_version, snapshot_id, manifest_digest, price_version, usage_identity). Tenant checks, service
// enablement, quota, 402 and snapshot pinning stay in `requests.rs`; this reference adds no authority.
// Row-identity copy only, used by the executor and cancel seams and the example; nothing reads it from the
// database.
#[derive(Debug, Clone)]
pub struct AdmittedRequestRef {
    pub scope: RequestScope,
    /// `requests::Kind::as_str()`: "audit", "ci", "task" or "deployment".
    pub kind: String,
    pub policy_version: String,
    pub request_version: String,
    pub commit_sha: String,
    pub snapshot_id: Uuid,
    /// 64 lowercase hex characters, as `source_snapshots.manifest_digest`.
    pub manifest_digest: String,
    pub price_version: Option<u32>,
    pub usage_identity: String,
}

/// Copy of one `service_request_dispatches` row identity as main's `dispatch::admit` writes it. Unverified;
/// it is never an executor identity by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRef {
    pub dispatch_id: Uuid,
    pub request_id: Uuid,
    /// `op-<uuid>`, the one operation id every attempt uses.
    pub operation_id: String,
}

/// Throwaway synthesis bundle used by the isolated example; it is not a request format.
#[derive(Debug, Clone)]
pub struct CustomerWorkIntent {
    pub admitted: AdmittedRequestRef,
    pub dispatch: DispatchRef,
    pub executor: ExecutorIntent,
}
