//! Session and credential persistence for the durable store: operator
//! bootstrap, controller enrollment, delegation, rotation, revocation, and
//! live token resolution.
//!
//! Pure move out of `durable.rs`; no behavior change.

use super::{
    generate_credential, sha256_digest, write_atomic, AuditRecord, AuthorizedContext, DurableError,
    DurableStore, DurableStoreInner, StoredCredentialVersion, StoredOneAction, StoredSession,
};
use forge_flowd_protocol::{BearerToken, OperationStatus, SessionConstraints, SessionInfo};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use subtle::ConstantTimeEq;
use tonic::Status;
use uuid::Uuid;

impl DurableStore {
    // =========================================================================
    // Session & Credential Persistence
    // =========================================================================

    /// Bootstrap the root operator session.
    pub fn bootstrap_operator(
        &self,
        operator_session_id: &str,
    ) -> Result<(SessionInfo, String, BearerToken), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)
            .map_err(|e| DurableError::PolicyDenied(e.message().to_string()))?;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let actions: HashSet<String> = vec![
            "server.info",
            "run.submit",
            "run.preview",
            "gate.perform",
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
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", operator_session_id));
        let data = serde_json::to_vec_pretty(&session)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&session_path, &data)?;

        let mut inner = self.inner.write().unwrap();
        inner
            .sessions
            .insert(operator_session_id.to_string(), session.clone());

        let audit = AuditRecord {
            session_id: operator_session_id.to_string(),
            issuing_controller: None,
            delegation_id: None,
            policy_version: 1,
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

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        let info = session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Register a simple session (for testing).
    pub fn register_simple_session(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
    ) -> Result<(), DurableError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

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
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false)?;

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", session_id));
        let data = serde_json::to_vec_pretty(&session)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&session_path, &data)?;

        let mut inner = self.inner.write().unwrap();
        inner.sessions.insert(session_id.to_string(), session);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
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
                write_atomic(&op_path, &data)?;
            }
        }
        Ok(())
    }

    /// Load a stored session and its active credential versions by session_id.
    pub fn get_session(&self, session_id: &str) -> Result<Option<StoredSession>, DurableError> {
        let inner = self.inner.read().unwrap();
        Ok(inner.sessions.get(session_id).cloned())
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (session, _) = self.resolve_token(raw_token, now)?;
        self.check_hierarchy(&session, now)?;

        if !session.actions.contains(required_action) {
            return Err(Status::permission_denied(format!(
                "session lacks required action: {}",
                required_action
            )));
        }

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

        Ok(AuthorizedContext {
            session_id: session.session_id.clone(),
            parent_session_id: session.parent_session_id.clone(),
            depth: session.depth,
            actions: session.actions.clone(),
            project_id: session.project_id.clone(),
            policy_generation: self.policy_generation(),
        })
    }

    /// Check if a session is alive (used by watch loop).
    pub fn check_session_alive(&self, session_id: &str) -> Result<(), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let session = self
            .get_session(session_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::unauthenticated("session not found"))?;

        self.check_hierarchy(&session, now)?;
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (admin_session, _) = self.resolve_token(admin_token, now)?;
        self.check_hierarchy(&admin_session, now)?;

        if !admin_session.actions.contains("admin.enroll") {
            return Err(Status::permission_denied(
                "administrative permission 'admin.enroll' required to enroll controllers",
            ));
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
            credential_versions: vec![cred_ver],
            one_action: None,
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false).map_err(Status::from)?;

        let mut inner = self.inner.write().unwrap();
        if inner.sessions.contains_key(requested_session_id) {
            return Err(Status::already_exists(format!(
                "session id '{}' is already enrolled",
                requested_session_id
            )));
        }

        let session_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", requested_session_id));
        let data =
            serde_json::to_vec_pretty(&session).map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&session_path, &data).map_err(|e| Status::internal(e.to_string()))?;

        let audit = AuditRecord {
            session_id: requested_session_id.to_string(),
            issuing_controller: Some(admin_session.session_id.clone()),
            delegation_id: None,
            policy_version: self.policy_generation(),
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

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (parent_session, _) = self.resolve_token(parent_token, now)?;
        self.check_hierarchy(&parent_session, now)?;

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

        if parent_session.depth >= 4 {
            return Err(Status::permission_denied(
                "maximum delegation depth of 4 exceeded",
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
        let child_may_delegate = may_delegate && parent_session.may_delegate && (child_depth < 4);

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
            credential_versions: vec![cred_ver],
            one_action: one_action_digest.as_ref().map(|digest| StoredOneAction {
                canonical_request_digest: digest.clone(),
                consumed_operation_id: None,
            }),
            delegation_history: Vec::new(),
        };

        self.check_storage_capacity(false).map_err(Status::from)?;

        // Update parent delegation history on disk
        let mut updated_parent = parent_session.clone();
        updated_parent.delegation_history = del_hist;
        let parent_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", parent_session.session_id));
        let p_data = serde_json::to_vec_pretty(&updated_parent)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&parent_path, &p_data).map_err(|e| Status::internal(e.to_string()))?;

        // Write child session to disk
        let child_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", child_session_id));
        let c_data = serde_json::to_vec_pretty(&child_session)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&child_path, &c_data).map_err(|e| Status::internal(e.to_string()))?;

        let mut inner = self.inner.write().unwrap();

        let audit = AuditRecord {
            session_id: child_session_id.clone(),
            issuing_controller: Some(parent_session.session_id.clone()),
            delegation_id: None,
            policy_version: self.policy_generation(),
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

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        let info = child_session.to_session_info();
        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Rotate credential version for the calling session.
    pub fn rotate_credential(
        &self,
        caller_token: &str,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (session, _) = self.resolve_token(caller_token, now)?;
        self.check_hierarchy(&session, now)?;

        let overlap = overlap_seconds.min(60);
        let old_expires_at = now + overlap;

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

        self.check_storage_capacity(false).map_err(Status::from)?;

        let sess_path = self
            .storage_dir
            .join("sessions")
            .join(format!("{}.json", session.session_id));
        let data = serde_json::to_vec_pretty(&updated_session)
            .map_err(|e| Status::internal(e.to_string()))?;
        write_atomic(&sess_path, &data).map_err(|e| Status::internal(e.to_string()))?;

        let mut inner = self.inner.write().unwrap();
        inner
            .sessions
            .insert(session.session_id.clone(), updated_session);
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        Ok((
            session.session_id,
            cred_id,
            BearerToken::new(raw_token),
            old_expires_at,
        ))
    }

    /// Revoke a session and all its descendants.
    pub fn revoke_session(
        &self,
        caller_token: &str,
        target_session_id: &str,
        emergency: bool,
    ) -> Result<(String, u64, u32), Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        self.check_clock(now)?;
        let (caller_session, _) = self.resolve_token(caller_token, now)?;
        self.check_hierarchy(&caller_session, now)?;

        let caller_id = caller_session.session_id.clone();
        let is_admin = caller_session.actions.contains("admin.revoke");
        let is_self = caller_id == target_session_id;

        // Check if caller is an ancestor of target
        let mut is_ancestor = false;
        {
            let inner = self.inner.read().unwrap();
            let mut curr = inner.sessions.get(target_session_id).cloned();
            while let Some(s) = curr {
                if let Some(pid) = &s.parent_session_id {
                    if pid == &caller_id {
                        is_ancestor = true;
                        break;
                    }
                    curr = inner.sessions.get(pid).cloned();
                } else {
                    break;
                }
            }
        }

        if !is_admin && !is_self && !is_ancestor {
            return Err(Status::permission_denied(
                "insufficient authority to revoke target session",
            ));
        }

        let mut inner = self.inner.write().unwrap();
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

        let sess_dir = self.storage_dir.join("sessions");
        for id in &targets {
            if let Some(sess) = inner.sessions.get_mut(id) {
                sess.revoked_at = Some(now);
                if emergency {
                    for cred in &mut sess.credential_versions {
                        cred.revoked = true;
                    }
                }
                let sess_path = sess_dir.join(format!("{}.json", id));
                let data = serde_json::to_vec_pretty(&sess)
                    .map_err(|e| Status::internal(e.to_string()))?;
                write_atomic(&sess_path, &data).map_err(|e| Status::internal(e.to_string()))?;
            }
        }

        let count = targets.len() as u32;
        drop(inner);

        self.policy_generation.fetch_add(1, Ordering::SeqCst);
        Ok((target_session_id.to_string(), now, count))
    }
}
