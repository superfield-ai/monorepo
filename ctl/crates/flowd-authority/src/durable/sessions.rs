//! Session and credential persistence for the durable store: operator
//! bootstrap, controller enrollment, delegation, rotation, revocation, and
//! live token resolution.
//!
//! Locking rule: every mutation in this file takes the store's single write
//! lock *before* it resolves the caller's token or walks the hierarchy, and
//! keeps it until its files and the advanced policy generation are on disk.
//! `admit_operation` takes the same lock for its whole check-and-write, so a
//! check performed before a revocation can never admit after it. No function
//! here performs a read-lock check followed by a separate write-lock write.

use super::{
    generate_credential, policy, sha256_digest, write_atomic_at, AuditRecord, AuthorizedContext,
    Boundary, DurableError, DurableStore, DurableStoreInner, SessionRevocation,
    StoredCredentialVersion, StoredOneAction, StoredSession,
};
use crate::status::Status;
use forge_flowd_protocol::{BearerToken, OperationStatus, SessionConstraints, SessionInfo};
use std::collections::HashSet;
use std::path::PathBuf;
use subtle::ConstantTimeEq;
use uuid::Uuid;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

impl DurableStore {
    // =========================================================================
    // Session & Credential Persistence
    // =========================================================================

    fn session_path(&self, session_id: &str) -> PathBuf {
        self.storage_dir
            .join("sessions")
            .join(format!("{}.json", session_id))
    }

    fn write_session_file(&self, session: &StoredSession) -> Result<(), DurableError> {
        let data = serde_json::to_vec_pretty(session)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic_at(
            Boundary::SessionRecord,
            &self.session_path(&session.session_id),
            &data,
        )?;
        Ok(())
    }

    /// Advance the policy generation under the held lock and persist it.
    fn advance_generation_locked(
        &self,
        inner: &mut DurableStoreInner,
    ) -> Result<u64, DurableError> {
        policy::advance_locked(&self.storage_dir, inner)
    }

    /// Bootstrap the root operator session.
    pub fn bootstrap_operator(
        &self,
        operator_session_id: &str,
    ) -> Result<(SessionInfo, String, BearerToken), DurableError> {
        let now = now_secs();

        self.check_clock(now)
            .map_err(|e| DurableError::PolicyDenied(e.message().to_string()))?;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let actions: HashSet<String> = vec![
            "server.info",
            "run.submit",
            "run.preview",
            "gate.perform",
            "grants.list",
            "operation.read",
            "operation.cancel",
            "operation.renew",
            "session.delegate",
            "session.rotate",
            "session.revoke",
            "admin.enroll",
            "admin.revoke",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let constraints = SessionConstraints {
            max_concurrent_runs: Some(100),
            max_runtime_seconds: Some(86400),
            source_oid: None,
            workflow_digest: None,
            execution_profile: None,
        };
        let expires_at = now + 365 * 86400;
        let absolute_not_after = expires_at;

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: operator_session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at,
            revoked: false,
        };

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: set the new uid field from the bootstrapping operator's uid
        // (getuid of the bootstrapping process, so bootstrap_operator gains no parameter).
        let session = StoredSession {
            session_id: operator_session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions,
            project_id: None,
            constraints: constraints.clone(),
            may_delegate: true,
            created_at: now,
            expires_at,
            absolute_not_after,
            revoked_at: None,
            revoked_generation: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
            bound_subjects: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let mut inner = self.inner.write().unwrap();
        self.write_session_file(&session)?;
        let generation = self.advance_generation_locked(&mut inner)?;
        inner
            .sessions
            .insert(operator_session_id.to_string(), session.clone());

        let audit = AuditRecord {
            session_id: operator_session_id.to_string(),
            issuing_controller: None,
            delegation_id: None,
            policy_version: generation,
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.bootstrap".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        self.append_audit_locked(&mut inner, audit)?;
        drop(inner);

        let info = session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// The live root operator sessions: depth 0, not revoked, holding
    /// `admin.enroll`. `clean-vm-install-test`: the bootstrap command refuses
    /// to mint a second operator while one of these exists, and recovery
    /// revokes exactly these before minting a new one.
    pub fn operator_sessions(&self) -> Vec<StoredSession> {
        let inner = self.inner.read().unwrap();
        let mut found: Vec<StoredSession> = inner
            .sessions
            .values()
            .filter(|s| {
                s.depth == 0 && s.revoked_at.is_none() && s.actions.contains("admin.enroll")
            })
            .cloned()
            .collect();
        found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        found
    }

    /// Register a simple session (for testing).
    pub fn register_simple_session(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
    ) -> Result<(), DurableError> {
        let now = now_secs();

        let verifier = sha256_digest(token.as_bytes());
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id,
            session_id: session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at: exp,
            revoked: false,
        };

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: set the new uid field; register_simple_session needs a uid source
        // (a sibling register_simple_session_with_uid, this one defaulting to the process uid; see flowd-proto-grpc session.rs).
        let session = StoredSession {
            session_id: session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions: actions.into_iter().collect(),
            project_id: None,
            constraints: SessionConstraints::default(),
            may_delegate: true,
            created_at: now,
            expires_at: exp,
            absolute_not_after: exp,
            revoked_at: None,
            revoked_generation: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
            bound_subjects: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let mut inner = self.inner.write().unwrap();
        self.write_session_file(&session)?;
        self.advance_generation_locked(&mut inner)?;
        inner.sessions.insert(session_id.to_string(), session);
        Ok(())
    }

    /// Release reserved capacity for a session.
    pub fn release_capacity(&self, session_id: &str) -> Result<(), DurableError> {
        let mut inner = self.inner.write().unwrap();
        let ops_dir = self.storage_dir.join("operations");

        for op in inner.operations.values_mut() {
            if op.session_id == session_id && op.capacity_reserved {
                op.capacity_reserved = false;
                let op_path = ops_dir.join(format!("{}.json", op.operation_id));
                let data = serde_json::to_vec_pretty(&op)
                    .map_err(|e| DurableError::Serialization(e.to_string()))?;
                write_atomic_at(Boundary::OperationLifecycle, &op_path, &data)?;
            }
        }
        Ok(())
    }

    /// Load a stored session and its active credential versions by session_id.
    pub fn get_session(&self, session_id: &str) -> Result<Option<StoredSession>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.sessions.get(session_id).cloned())
    }

    /// Revocation status of a session: `None` when the session is unknown or
    /// live, otherwise when and at which policy generation it was revoked.
    pub fn session_revocation(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionRevocation>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.sessions.get(session_id).and_then(|s| {
            s.revoked_at.map(|revoked_at| SessionRevocation {
                revoked_at,
                policy_generation: s.revoked_generation.unwrap_or(inner.policy_generation),
            })
        }))
    }

    /// Resolve raw bearer token against all stored credential versions using constant-time comparison.
    pub fn resolve_token(
        &self,
        raw_token: &str,
        now: u64,
    ) -> Result<(StoredSession, StoredCredentialVersion), Status> {
        let inner = self.inner.read().unwrap();
        Self::resolve_token_locked(&inner, raw_token, now)
    }

    pub(super) fn resolve_token_locked(
        inner: &DurableStoreInner,
        raw_token: &str,
        now: u64,
    ) -> Result<(StoredSession, StoredCredentialVersion), Status> {
        let presented_verifier = sha256_digest(raw_token.as_bytes());

        let mut matched = None;
        for session in inner.sessions.values() {
            for cred in &session.credential_versions {
                if cred.verifier_sha256.ct_eq(&presented_verifier).into() {
                    matched = Some((session.clone(), cred.clone()));
                    break;
                }
            }
            if matched.is_some() {
                break;
            }
        }

        let (session, cred_ver) = matched
            .ok_or_else(|| Status::unauthenticated("invalid or unknown bearer credential"))?;

        if cred_ver.revoked {
            return Err(Status::permission_denied(
                "credential version has been revoked",
            ));
        }

        if now > cred_ver.expires_at {
            return Err(Status::permission_denied(
                "credential version has expired after rotation overlap",
            ));
        }

        Ok((session, cred_ver))
    }

    /// Check if session or any ancestor is expired or revoked.
    pub fn check_hierarchy(&self, session: &StoredSession, now: u64) -> Result<(), Status> {
        let inner = self.inner.read().unwrap();
        Self::check_hierarchy_locked(&inner, session, now)
    }

    pub(super) fn check_hierarchy_locked(
        inner: &DurableStoreInner,
        session: &StoredSession,
        now: u64,
    ) -> Result<(), Status> {
        if session.revoked_at.is_some() {
            return Err(Status::permission_denied("session has been revoked"));
        }
        if now > session.expires_at || now > session.absolute_not_after {
            return Err(Status::permission_denied("session has expired"));
        }

        let mut curr_parent_id = session.parent_session_id.clone();

        while let Some(parent_id) = curr_parent_id {
            let parent = inner.sessions.get(&parent_id).ok_or_else(|| {
                Status::permission_denied("ancestor session not found (revoked or purged)")
            })?;

            if parent.revoked_at.is_some() {
                return Err(Status::permission_denied(
                    "ancestor session has been revoked",
                ));
            }
            if now > parent.expires_at || now > parent.absolute_not_after {
                return Err(Status::permission_denied("ancestor session has expired"));
            }
            curr_parent_id = parent.parent_session_id.clone();
        }

        Ok(())
    }

    /// Resolve the caller and check its hierarchy under an already-held lock.
    fn authenticate_locked(
        inner: &DurableStoreInner,
        raw_token: &str,
        now: u64,
    ) -> Result<StoredSession, Status> {
        let (session, _) = Self::resolve_token_locked(inner, raw_token, now)?;
        Self::check_hierarchy_locked(inner, &session, now)?;
        Ok(session)
    }

    /// Calculate active runs in the session subtree.
    pub fn subtree_active_runs(&self, target_session_id: &str) -> usize {
        let inner = self.inner.read().unwrap();
        self.subtree_active_runs_locked(&inner, target_session_id)
    }

    pub(super) fn subtree_active_runs_locked(
        &self,
        inner: &DurableStoreInner,
        target_session_id: &str,
    ) -> usize {
        let mut direct_runs = 0;
        for op in inner.operations.values() {
            if op.session_id == target_session_id
                && op.capacity_reserved
                && matches!(
                    op.status,
                    OperationStatus::Accepted
                        | OperationStatus::Running
                        | OperationStatus::Cancelling
                        | OperationStatus::Reconciling
                )
            {
                direct_runs += 1;
            }
        }

        let mut child_runs = 0;
        for sess in inner.sessions.values() {
            if sess.parent_session_id.as_deref() == Some(target_session_id) {
                child_runs += self.subtree_active_runs_locked(inner, &sess.session_id);
            }
        }

        direct_runs + child_runs
    }

    /// Authenticate request and check live authorization, hierarchy, action, and project.
    pub fn authenticate_and_authorize(
        &self,
        raw_token: &str,
        required_action: &str,
        project_id: Option<&str>,
    ) -> Result<AuthorizedContext, Status> {
        let now = now_secs();

        self.check_clock(now)?;
        // One read lock covers token resolution, the hierarchy walk and the
        // generation reported in the context, so they describe one view.
        let inner = self.inner.read().unwrap();
        let session = Self::authenticate_locked(&inner, raw_token, now)?;

        if !session.actions.contains(required_action) {
            return Err(Status::permission_denied(format!(
                "session lacks required action: {}",
                required_action
            )));
        }

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: the binding is checked only when the
        // request names a project. This function serves the v1 session-routed socket gate (flowd/src/server.rs:570,
        // which passes None) and context_service, not v2 PerformGate (that path is durable.rs admit_locked). Refuse a
        // project-bound session with project_id None for "gate.perform", or have the v1 gate name its project.
        if let Some(bound_proj) = &session.project_id {
            if let Some(req_proj) = project_id {
                if bound_proj != req_proj {
                    return Err(Status::permission_denied(format!(
                        "session restricted to project '{}', cannot access '{}'",
                        bound_proj, req_proj
                    )));
                }
            }
        }

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: set the new AuthorizedContext uid from the stored session's uid.
        Ok(AuthorizedContext {
            session_id: session.session_id.clone(),
            parent_session_id: session.parent_session_id.clone(),
            depth: session.depth,
            actions: session.actions.clone(),
            project_id: session.project_id.clone(),
            policy_generation: inner.policy_generation,
        })
    }

    /// Check if a session is alive (used by watch loop).
    pub fn check_session_alive(&self, session_id: &str) -> Result<(), Status> {
        let now = now_secs();

        let inner = self.inner.read().unwrap();
        let session = inner
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::unauthenticated("session not found"))?;

        Self::check_hierarchy_locked(&inner, session, now)?;
        Ok(())
    }

    /// Enroll a controller.
    #[allow(clippy::too_many_arguments)]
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
        let now = now_secs();

        self.check_clock(now)?;
        self.check_storage_capacity(false).map_err(Status::from)?;

        let mut inner = self.inner.write().unwrap();
        let admin_session = Self::authenticate_locked(&inner, admin_token, now)?;

        if !admin_session.actions.contains("admin.enroll") {
            return Err(Status::permission_denied(
                "administrative permission 'admin.enroll' required to enroll controllers",
            ));
        }

        if inner.sessions.contains_key(requested_session_id) {
            return Err(Status::already_exists(format!(
                "session id '{}' is already enrolled",
                requested_session_id
            )));
        }

        let expires_at = now + duration_seconds.max(60);
        let absolute_not_after = now + absolute_duration_seconds.max(duration_seconds);

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: requested_session_id.to_string(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at,
            revoked: false,
        };

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: set the new uid field from the enrolling caller's uid.
        let session = StoredSession {
            session_id: requested_session_id.to_string(),
            parent_session_id: Some(admin_session.session_id.clone()),
            depth: 1,
            actions: actions.into_iter().collect(),
            project_id,
            constraints,
            may_delegate,
            created_at: now,
            expires_at,
            absolute_not_after,
            revoked_at: None,
            revoked_generation: None,
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
            bound_subjects: Vec::new(),
        };

        self.write_session_file(&session).map_err(Status::from)?;
        let generation = self
            .advance_generation_locked(&mut inner)
            .map_err(Status::from)?;

        let audit = AuditRecord {
            session_id: requested_session_id.to_string(),
            issuing_controller: Some(admin_session.session_id.clone()),
            delegation_id: None,
            policy_version: generation,
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.enroll".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        self.append_audit_locked(&mut inner, audit)
            .map_err(Status::from)?;
        inner
            .sessions
            .insert(requested_session_id.to_string(), session.clone());
        drop(inner);

        let info = session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Delegate a child session.
    #[allow(clippy::too_many_arguments)]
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
        let now = now_secs();

        self.check_clock(now)?;
        self.check_storage_capacity(false).map_err(Status::from)?;

        let mut inner = self.inner.write().unwrap();
        let parent_session = Self::authenticate_locked(&inner, parent_token, now)?;

        // `control_plane.max_delegation_depth`: the child would sit at
        // `parent.depth + 1`; refuse by name when that passes the budget.
        // Checked first: a session at the deepest level also has
        // `may_delegate == false`, and the depth budget is the reason why.
        let max_depth = self.config.control_plane.max_delegation_depth;
        if let Err(limit) = crate::budgets::check(
            "max_delegation_depth",
            u64::from(max_depth),
            u64::from(parent_session.depth) + 1,
            "levels",
        ) {
            return Err(Status::permission_denied(limit.to_string()));
        }

        if !parent_session.may_delegate {
            return Err(Status::permission_denied(
                "parent session does not have delegation rights (may_delegate is false)",
            ));
        }

        if !parent_session.actions.contains("session.delegate") {
            return Err(Status::permission_denied(
                "parent session lacks 'session.delegate' action",
            ));
        }

        // Rate limiting: max 10 child sessions in last 60 seconds
        let window = now.saturating_sub(60);
        let mut del_hist = parent_session.delegation_history.clone();
        del_hist.retain(|&ts| ts >= window);
        if del_hist.len() >= 10 {
            return Err(Status::resource_exhausted(
                "delegation rate limit exceeded: maximum 10 child sessions per minute",
            ));
        }
        del_hist.push(now);

        // Scope intersection
        let mut child_actions = HashSet::new();
        for a in &actions {
            if !parent_session.actions.contains(a) {
                return Err(Status::permission_denied(format!(
                    "privilege expansion: requested action '{}' is not held by parent session",
                    a
                )));
            }
            child_actions.insert(a.clone());
        }

        // Project binding check
        let child_project = if let Some(parent_proj) = &parent_session.project_id {
            if let Some(req_proj) = &project_id {
                if req_proj != parent_proj {
                    return Err(Status::permission_denied(
                        "privilege expansion: child cannot expand project scope beyond parent",
                    ));
                }
            }
            Some(parent_proj.clone())
        } else {
            project_id
        };

        let child_max_runs = match (
            parent_session.constraints.max_concurrent_runs,
            constraints.max_concurrent_runs,
        ) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let child_max_runtime = match (
            parent_session.constraints.max_runtime_seconds,
            constraints.max_runtime_seconds,
        ) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let child_constraints = SessionConstraints {
            max_concurrent_runs: child_max_runs,
            max_runtime_seconds: child_max_runtime,
            source_oid: constraints
                .source_oid
                .or_else(|| parent_session.constraints.source_oid.clone()),
            workflow_digest: constraints
                .workflow_digest
                .or_else(|| parent_session.constraints.workflow_digest.clone()),
            execution_profile: constraints
                .execution_profile
                .or_else(|| parent_session.constraints.execution_profile.clone()),
        };

        let child_absolute = parent_session.absolute_not_after;
        let requested_expires = now + duration_seconds.max(1);
        let child_expires = requested_expires
            .min(parent_session.expires_at)
            .min(child_absolute);

        let child_depth = parent_session.depth + 1;
        let child_may_delegate =
            may_delegate && parent_session.may_delegate && (child_depth < max_depth);

        let child_session_id = format!("sess-child-{}", Uuid::new_v4());
        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let cred_ver = StoredCredentialVersion {
            credential_id: cred_id.clone(),
            session_id: child_session_id.clone(),
            verifier_sha256: verifier,
            created_at: now,
            expires_at: child_expires,
            revoked: false,
        };

        // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) EDIT: set the new uid field; a child session inherits its parent's uid.
        let child_session = StoredSession {
            session_id: child_session_id.clone(),
            parent_session_id: Some(parent_session.session_id.clone()),
            depth: child_depth,
            actions: child_actions.clone(),
            project_id: child_project.clone(),
            constraints: child_constraints.clone(),
            may_delegate: child_may_delegate,
            created_at: now,
            expires_at: child_expires,
            absolute_not_after: child_absolute,
            revoked_at: None,
            revoked_generation: None,
            credential_versions: vec![cred_ver],
            one_action: one_action_digest.as_ref().map(|digest| StoredOneAction {
                canonical_request_digest: digest.clone(),
                consumed_operation_id: None,
            }),
            delegation_history: Vec::new(),
            bound_subjects: Vec::new(),
        };

        // Update parent delegation history and write the child, all under
        // the lock that admission and revocation share.
        let mut updated_parent = parent_session.clone();
        updated_parent.delegation_history = del_hist;
        self.write_session_file(&updated_parent)
            .map_err(Status::from)?;
        self.write_session_file(&child_session)
            .map_err(Status::from)?;
        let generation = self
            .advance_generation_locked(&mut inner)
            .map_err(Status::from)?;

        let audit = AuditRecord {
            session_id: child_session_id.clone(),
            issuing_controller: Some(parent_session.session_id.clone()),
            delegation_id: None,
            policy_version: generation,
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.create_child".to_string(),
            outcome: "ok".to_string(),
            timestamp: now,
        };
        self.append_audit_locked(&mut inner, audit)
            .map_err(Status::from)?;
        inner
            .sessions
            .insert(parent_session.session_id.clone(), updated_parent);
        inner
            .sessions
            .insert(child_session_id.clone(), child_session.clone());
        drop(inner);

        let info = child_session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Rotate credential version for the calling session. The rotated-out
    /// credential's shortened lifetime is a revocation-class change, so it
    /// advances the policy generation under the lock.
    pub fn rotate_credential(
        &self,
        caller_token: &str,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), Status> {
        let now = now_secs();

        self.check_clock(now)?;
        self.check_storage_capacity(false).map_err(Status::from)?;

        let mut inner = self.inner.write().unwrap();
        let session = Self::authenticate_locked(&inner, caller_token, now)?;

        // `control_plane.max_credential_overlap_secs`: a request for a longer
        // overlap is refused by name, never silently shortened.
        crate::budgets::check(
            "max_credential_overlap_secs",
            self.config.control_plane.max_credential_overlap_secs,
            overlap_seconds,
            "seconds",
        )
        .map_err(|limit| Status::invalid_argument(limit.to_string()))?;
        let old_expires_at = now + overlap_seconds;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let mut updated_session = session.clone();
        for cred in &mut updated_session.credential_versions {
            if !cred.revoked && cred.expires_at > old_expires_at {
                cred.expires_at = old_expires_at;
            }
        }

        updated_session
            .credential_versions
            .push(StoredCredentialVersion {
                credential_id: cred_id.clone(),
                session_id: session.session_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at: session.expires_at,
                revoked: false,
            });

        self.write_session_file(&updated_session)
            .map_err(Status::from)?;
        self.advance_generation_locked(&mut inner)
            .map_err(Status::from)?;
        inner
            .sessions
            .insert(session.session_id.clone(), updated_session);
        drop(inner);

        Ok((
            session.session_id,
            cred_id,
            BearerToken::new(raw_token),
            old_expires_at,
        ))
    }

    /// Revoke a session and all its descendants.
    ///
    /// Authority check, descendant walk, session writes and the generation
    /// advance all happen under the one write lock, so an admission either
    /// observes the session live at generation `g` (and commits at `g`) or
    /// observes it revoked at `g + 1`.
    pub fn revoke_session(
        &self,
        caller_token: &str,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        self.revoke_session_as(Some(caller_token), target_session_id, emergency)
    }

    /// Revoke a session on the authority's own behalf (a revocation order
    /// applied by this node, `revoke-everywhere-wiring`): the same walk,
    /// writes, generation advance and audit as [`Self::revoke_session`], with
    /// no caller token to check because the caller is the daemon itself.
    pub fn revoke_session_as_authority(
        &self,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        self.revoke_session_as(None, target_session_id, emergency)
    }

    /// Bind a session to a `kind/subject` key so a revocation of the subject
    /// can find it. Refused for an unknown or already revoked session.
    pub fn bind_session_subject(&self, session_id: &str, key: &str) -> Result<(), Status> {
        let mut inner = self.inner.write().unwrap();
        let Some(sess) = inner.sessions.get(session_id) else {
            return Err(Status::not_found("no such session"));
        };
        if sess.revoked_at.is_some() {
            return Err(Status::permission_denied("session is revoked"));
        }
        if sess.bound_subjects.iter().any(|k| k == key) {
            return Ok(());
        }
        let mut updated = sess.clone();
        updated.bound_subjects.push(key.to_string());
        self.write_session_file(&updated).map_err(Status::from)?;
        inner.sessions.insert(session_id.to_string(), updated);
        Ok(())
    }

    /// Ids of the live (not revoked) sessions bound to `key`.
    pub fn sessions_bound_to(&self, key: &str) -> Vec<String> {
        let inner = self.inner.read().unwrap();
        let mut ids: Vec<String> = inner
            .sessions
            .values()
            .filter(|s| s.revoked_at.is_none() && s.bound_subjects.iter().any(|k| k == key))
            .map(|s| s.session_id.clone())
            .collect();
        ids.sort();
        ids
    }

    fn revoke_session_as(
        &self,
        caller_token: Option<&str>,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        let now = now_secs();

        self.check_clock(now)?;

        let mut inner = self.inner.write().unwrap();
        let caller_id = match caller_token {
            Some(token) => {
                let caller_session = Self::authenticate_locked(&inner, token, now)?;
                let caller_id = caller_session.session_id.clone();
                let is_admin = caller_session.actions.contains("admin.revoke");
                let is_self = caller_id == target_session_id;

                // Check if caller is an ancestor of target
                let mut is_ancestor = false;
                let mut curr = inner.sessions.get(target_session_id);
                while let Some(s) = curr {
                    match &s.parent_session_id {
                        Some(pid) if pid == &caller_id => {
                            is_ancestor = true;
                            break;
                        }
                        Some(pid) => curr = inner.sessions.get(pid),
                        None => break,
                    }
                }

                if !is_admin && !is_self && !is_ancestor {
                    return Err(Status::permission_denied(
                        "insufficient authority to revoke target session",
                    ));
                }
                caller_id
            }
            None => {
                if !inner.sessions.contains_key(target_session_id) {
                    return Err(Status::not_found("no such session"));
                }
                "authority".to_string()
            }
        };

        let mut targets = vec![target_session_id.to_string()];
        let mut idx = 0;
        while idx < targets.len() {
            let parent = targets[idx].clone();
            for sess in inner.sessions.values() {
                if sess.parent_session_id.as_deref() == Some(&parent)
                    && !targets.contains(&sess.session_id)
                {
                    targets.push(sess.session_id.clone());
                }
            }
            idx += 1;
        }

        // The generation this revocation commits at. Session files carry it
        // before the generation file is written, so a crash in between is
        // repaired on open by taking the maximum of the two.
        let revoked_generation = inner.policy_generation + 1;

        let mut revoked = Vec::with_capacity(targets.len());
        for id in &targets {
            if let Some(sess) = inner.sessions.get(id) {
                let mut updated = sess.clone();
                updated.revoked_at = Some(now);
                updated.revoked_generation = Some(revoked_generation);
                if emergency {
                    for cred in &mut updated.credential_versions {
                        cred.revoked = true;
                    }
                }
                self.write_session_file(&updated).map_err(Status::from)?;
                revoked.push(updated);
            }
        }
        // Publish the revocation in memory before anything else can fail:
        // refusing is always the safe side.
        for sess in revoked {
            inner.sessions.insert(sess.session_id.clone(), sess);
        }
        let generation = self
            .advance_generation_locked(&mut inner)
            .map_err(Status::from)?;
        debug_assert_eq!(generation, revoked_generation);

        let audit = AuditRecord {
            session_id: target_session_id.to_string(),
            issuing_controller: Some(caller_id),
            delegation_id: None,
            policy_version: generation,
            request_digest: String::new(),
            peer_identity: None,
            executor: self.installation.clone(),
            operation_id: String::new(),
            method: "session.revoke".to_string(),
            outcome: if emergency { "emergency" } else { "ok" }.to_string(),
            timestamp: now,
        };
        if let Err(e) = self.append_audit_locked(&mut inner, audit) {
            tracing::warn!(
                session_id = %target_session_id,
                error = %e,
                "audit append failed after revocation commit"
            );
        }

        let count = targets.len() as u32;
        drop(inner);

        Ok((target_session_id.to_string(), now, count))
    }
}

#[cfg(test)]
mod vocabulary_tests {
    use super::*;
    use crate::durable::DurableConfig;

    /// Every action name the flowd server hands to `authenticate_and_authorize`
    /// must be in the bootstrap operator's action set, or that route refuses
    /// the very operator it exists for.
    #[test]
    fn the_bootstrap_operator_holds_every_action_the_flowd_server_checks() {
        let store = DurableStore::new_in_memory("vocab", DurableConfig::default()).unwrap();
        let (_, _, token) = store.bootstrap_operator("root-operator").unwrap();
        for action in ["run.submit", "gate.perform", "grants.list"] {
            store
                .authenticate_and_authorize(token.as_str(), action, None)
                .unwrap_or_else(|e| panic!("operator must hold {action}: {e:?}"));
        }
        let err = store
            .authenticate_and_authorize(token.as_str(), "not.an.action", None)
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("lacks required action"),
            "{err:?}"
        );
    }
}
