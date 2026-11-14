//! Session store and live authority for flowd v2.
#![allow(clippy::result_large_err, clippy::too_many_arguments)]
//!
//! Backed by authority-local SQLite via DurableStore.
//! Enforces:
//! - Opaque credentials (>=256 bits random) with SHA-256 verifiers compared in constant time.
//! - Bounded delegation with explicit may_delegate, depth <= 4, rate-limiting, and scope intersection.
//! - Hierarchical revocation (revoking parent revokes all descendants).
//! - Subtree concurrency and resource quota aggregation.
//! - Credential rotation with max 60s overlap and stable session ID.
//! - One-action delegations atomically consumed on operation admission.
//! - Server wall-clock control with backward clock jump detection.
//! - Separation of administrative and worker methods.

pub use crate::durable::{
    generate_credential, hex_encode, sha256_digest, AuditRecord, AuthorizedContext, DurableConfig,
    DurableError, DurableStore, StoredCredentialVersion, StoredIdempotencyRecord, StoredOneAction,
    StoredOperationRecord, StoredSession,
};
use crate::status::grpc_status;
use forge_flowd_protocol::{BearerToken, OperationId, SessionConstraints, SessionInfo};
use std::path::Path;
use std::sync::Arc;
use tonic::Status;

#[derive(Clone, Debug)]
pub struct SessionStore {
    durable: Arc<DurableStore>,
}

impl SessionStore {
    /// Create a new in-memory session store (backed by in-memory SQLite).
    pub fn new(installation: &str) -> Self {
        let durable = DurableStore::new_in_memory(installation, DurableConfig::default())
            .expect("in-memory durable store initialization");
        SessionStore {
            durable: Arc::new(durable),
        }
    }

    /// Open an existing persistent SQLite store. Refuses to silently recreate if missing.
    pub fn open(path: impl AsRef<Path>, installation: &str) -> Result<Self, DurableError> {
        let durable = DurableStore::open(path, installation, DurableConfig::default())?;
        Ok(SessionStore {
            durable: Arc::new(durable),
        })
    }

    /// Create or open a persistent SQLite store.
    pub fn create_or_open(
        path: impl AsRef<Path>,
        installation: &str,
    ) -> Result<Self, DurableError> {
        let durable = DurableStore::create_or_open(path, installation, DurableConfig::default())?;
        Ok(SessionStore {
            durable: Arc::new(durable),
        })
    }

    /// Create a store with custom configuration.
    pub fn with_config(installation: &str, config: DurableConfig) -> Result<Self, DurableError> {
        let durable = DurableStore::new_in_memory(installation, config)?;
        Ok(SessionStore {
            durable: Arc::new(durable),
        })
    }

    /// Wrap an existing DurableStore.
    pub fn with_durable(durable: Arc<DurableStore>) -> Self {
        SessionStore { durable }
    }

    /// Access the underlying durable store.
    pub fn durable(&self) -> &DurableStore {
        &self.durable
    }

    /// Clone the underlying Arc<DurableStore>.
    pub fn durable_arc(&self) -> Arc<DurableStore> {
        Arc::clone(&self.durable)
    }

    /// Register a simple session (for testing) that policy matches as `uid`.
    pub fn register_simple_session_with_uid(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
        uid: u32,
    ) {
        self.durable
            .register_simple_session_with_uid(token, session_id, actions, exp, uid)
            .expect("register_simple_session_with_uid");
    }

    /// Register a simple session (for testing) for the process's own uid.
    pub fn register_simple_session(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
    ) {
        self.durable
            .register_simple_session(token, session_id, actions, exp)
            .expect("register_simple_session");
    }

    /// Bootstrap root operator credential into SQLite. The root session's
    /// uid is the bootstrapping process's uid.
    pub fn bootstrap_operator(
        &self,
        operator_session_id: &str,
    ) -> (SessionInfo, String, BearerToken) {
        self.durable
            .bootstrap_operator(operator_session_id)
            .expect("bootstrap operator")
    }

    /// Authenticate request and check live authorization.
    pub fn authenticate_and_authorize(
        &self,
        raw_token: &str,
        required_action: &str,
        project_id: Option<&str>,
    ) -> Result<AuthorizedContext, Status> {
        self.durable
            .authenticate_and_authorize(raw_token, required_action, project_id)
            .map_err(grpc_status)
    }

    /// Check if session is alive.
    pub fn check_session_alive(&self, session_id: &str) -> Result<(), Status> {
        self.durable
            .check_session_alive(session_id)
            .map_err(grpc_status)
    }

    /// Enroll controller in SQLite.
    pub fn enroll_controller(
        &self,
        admin_token: &str,
        requested_session_id: &str,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: SessionConstraints,
        may_delegate: bool,
        duration_seconds: u64,
        absolute_duration_seconds: u64,
    ) -> Result<(SessionInfo, String, BearerToken), Status> {
        self.durable
            .enroll_controller(
                admin_token,
                requested_session_id,
                actions,
                project_id,
                constraints,
                may_delegate,
                duration_seconds,
                absolute_duration_seconds,
            )
            .map_err(grpc_status)
    }

    /// Delegate a child session in SQLite.
    pub fn create_child_session(
        &self,
        parent_token: &str,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: SessionConstraints,
        may_delegate: bool,
        duration_seconds: u64,
        one_action_digest: Option<String>,
    ) -> Result<(SessionInfo, String, BearerToken), Status> {
        self.durable
            .create_child_session(
                parent_token,
                actions,
                project_id,
                constraints,
                may_delegate,
                duration_seconds,
                one_action_digest,
            )
            .map_err(grpc_status)
    }

    /// Rotate credential version in SQLite.
    pub fn rotate_credential(
        &self,
        caller_token: &str,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), Status> {
        self.durable
            .rotate_credential(caller_token, overlap_seconds)
            .map_err(grpc_status)
    }

    /// Revoke session and all descendants in SQLite.
    pub fn revoke_session(
        &self,
        caller_token: &str,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        self.durable
            .revoke_session(caller_token, target_session_id, emergency)
            .map_err(grpc_status)
    }

    /// Durably admit a gate operation, returning the admitted session's uid
    /// and project binding with the operation, so the handler builds the
    /// session it hands the gate backend from what was admitted.
    pub fn admit_gate_operation(
        &self,
        token: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
    ) -> Result<crate::durable::AdmittedOperation, Status> {
        self.durable
            .admit_operation_as_session(
                token,
                "gate.perform",
                project_id,
                idempotency_key,
                canonical_request_digest,
                "gate.perform",
                "{}",
                false,
            )
            .map_err(grpc_status)
    }

    /// Durably admit an operation with idempotency and capacity check.
    pub fn admit_operation(
        &self,
        token: &str,
        required_action: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
        is_run: bool,
    ) -> Result<(OperationId, bool, String), Status> {
        self.durable
            .admit_operation(
                token,
                required_action,
                project_id,
                idempotency_key,
                canonical_request_digest,
                required_action,
                "{}",
                is_run,
            )
            .map_err(grpc_status)
    }

    /// Validate a run or step request against authority policy, audit any
    /// refusal, and durably admit it, all under one mutation lock.
    pub fn admit_run_request(
        &self,
        token: &str,
        required_action: &str,
        idempotency_key: &str,
        canonical_request_digest: &str,
        request: crate::durable::RunRequest,
        is_run: bool,
    ) -> Result<(crate::durable::ValidatedRequest, OperationId, bool, String), Status> {
        self.durable
            .admit_run_request(
                token,
                required_action,
                idempotency_key,
                canonical_request_digest,
                required_action,
                request,
                is_run,
            )
            .map_err(grpc_status)
    }

    /// Only the session that began an attempt may read or cancel it.
    pub fn authorize_attempt_access(
        &self,
        session_id: &str,
        record_session_id: &str,
    ) -> Result<(), Status> {
        self.durable
            .authorize_attempt_access(session_id, record_session_id)
            .map_err(grpc_status)
    }

    /// Release reserved capacity.
    pub fn release_capacity(&self, session_id: &str) -> Result<(), DurableError> {
        self.durable.release_capacity(session_id)
    }

    /// Manually trigger clock jump for testing.
    pub fn trigger_clock_jump_for_test(&self) {
        self.durable.trigger_clock_jump_for_test();
    }

    /// Manually reset clock jump for testing.
    pub fn reset_clock_jump(&self) {
        self.durable.reset_clock_jump();
    }
}
