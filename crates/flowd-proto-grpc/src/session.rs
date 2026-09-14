//! Session store and live authority for flowd v2.
#![allow(clippy::result_large_err, clippy::too_many_arguments)]
//!
//! Enforces:
//! - Opaque credentials (>=256 bits random) with SHA-256 verifiers compared in constant time.
//! - Bounded delegation with explicit may_delegate, depth <= 4, rate-limiting, and scope intersection.
//! - Hierarchical revocation (revoking parent revokes all descendants).
//! - Subtree concurrency and resource quota aggregation.
//! - Credential rotation with max 60s overlap and stable session ID.
//! - One-action delegations atomically consumed on operation admission.
//! - Server wall-clock control with backward clock jump detection.
//! - Separation of administrative and worker methods.

use forge_flowd_protocol::{
    BearerToken, OneActionBinding as ProtoOneActionBinding, OperationId, SessionConstraints,
    SessionInfo,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use subtle::ConstantTimeEq;
use tonic::Status;
use uuid::Uuid;

/// Hex encode bytes without external dependencies.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Compute SHA-256 digest of data.
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Generate >=256 bits of cryptographic random secret material and its SHA-256 verifier.
pub fn generate_credential() -> (String, [u8; 32]) {
    let mut secret_bytes = [0u8; 32];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut secret_bytes)
        .expect("system crypto RNG must be available");
    let token = hex_encode(&secret_bytes);
    let verifier = sha256_digest(token.as_bytes());
    (token, verifier)
}

#[derive(Debug, Clone)]
pub struct StoredCredentialVersion {
    pub credential_id: String,
    pub verifier_sha256: [u8; 32],
    pub created_at: u64,
    pub expires_at: u64,
    pub revoked: bool,
}

#[derive(Debug, Clone)]
pub struct StoredOneAction {
    pub canonical_request_digest: String,
    pub consumed_operation_id: Option<OperationId>,
}

#[derive(Debug, Clone)]
pub struct StoredSession {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub depth: u32,
    pub actions: HashSet<String>,
    pub project_id: Option<String>,
    pub constraints: SessionConstraints,
    pub may_delegate: bool,
    pub created_at: u64,
    pub expires_at: u64,
    pub absolute_not_after: u64,
    pub revoked_at: Option<u64>,
    pub credential_versions: Vec<StoredCredentialVersion>,
    pub one_action: Option<StoredOneAction>,
    pub delegation_history: Vec<u64>,
}

impl StoredSession {
    pub fn to_session_info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            depth: self.depth,
            actions: self.actions.iter().cloned().collect(),
            project_id: self.project_id.clone(),
            constraints: self.constraints.clone(),
            may_delegate: self.may_delegate,
            created_at: self.created_at,
            expires_at: self.expires_at,
            absolute_not_after: self.absolute_not_after,
            revoked: self.revoked_at.is_some(),
            one_action_binding: self.one_action.as_ref().map(|oa| ProtoOneActionBinding {
                canonical_request_digest: oa.canonical_request_digest.clone(),
                consumed_operation_id: oa.consumed_operation_id,
            }),
        }
    }
}

/// Idempotency record to ensure duplicate identical submissions recover the original operation.
#[derive(Debug, Clone)]
pub struct StoredIdempotencyRecord {
    pub operation_id: OperationId,
    pub request_digest: String,
    pub created_at: u64,
}

#[derive(Debug, Clone)]
pub struct AuthorizedContext {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub depth: u32,
    pub actions: HashSet<String>,
    pub project_id: Option<String>,
    pub policy_generation: u64,
}

#[derive(Debug, Default)]
pub struct SessionStoreInner {
    pub installation: String,
    pub policy_generation: u64,
    pub sessions: HashMap<String, StoredSession>,
    pub active_runs: HashMap<String, usize>,
    pub idempotency_records: HashMap<String, StoredIdempotencyRecord>,
    pub last_seen_wall_clock: u64,
    pub clock_jump_detected: bool,
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    inner: Arc<RwLock<SessionStoreInner>>,
}

impl SessionStore {
    pub fn new(installation: &str) -> Self {
        SessionStore {
            inner: Arc::new(RwLock::new(SessionStoreInner {
                installation: installation.to_string(),
                policy_generation: 1,
                sessions: HashMap::new(),
                active_runs: HashMap::new(),
                idempotency_records: HashMap::new(),
                last_seen_wall_clock: 0,
                clock_jump_detected: false,
            })),
        }
    }

    /// Register a simple session (for testing compatibility).
    pub fn register_simple_session(
        &self,
        token: &str,
        session_id: &str,
        actions: Vec<String>,
        exp: u64,
    ) {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let verifier = sha256_digest(token.as_bytes());
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let mut act_set = HashSet::new();
        for a in actions {
            act_set.insert(a);
        }

        let session = StoredSession {
            session_id: session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions: act_set,
            project_id: None,
            constraints: SessionConstraints::default(),
            may_delegate: true,
            created_at: now,
            expires_at: exp,
            absolute_not_after: exp,
            revoked_at: None,
            credential_versions: vec![StoredCredentialVersion {
                credential_id: cred_id,
                verifier_sha256: verifier,
                created_at: now,
                expires_at: exp,
                revoked: false,
            }],
            one_action: None,
            delegation_history: vec![],
        };

        inner.sessions.insert(session_id.to_string(), session);
        inner.policy_generation += 1;
    }

    /// Bootstrap the server trust anchor and initial root operator credential.
    pub fn bootstrap_operator(
        &self,
        operator_session_id: &str,
    ) -> (SessionInfo, String, BearerToken) {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        inner.last_seen_wall_clock = now;

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let mut actions = HashSet::new();
        actions.insert("server.info".to_string());
        actions.insert("run.submit".to_string());
        actions.insert("run.preview".to_string());
        actions.insert("gate.perform".to_string());
        actions.insert("operation.read".to_string());
        actions.insert("operation.cancel".to_string());
        actions.insert("operation.renew".to_string());
        actions.insert("session.delegate".to_string());
        actions.insert("session.rotate".to_string());
        actions.insert("session.revoke".to_string());
        actions.insert("admin.enroll".to_string());
        actions.insert("admin.revoke".to_string());

        let session = StoredSession {
            session_id: operator_session_id.to_string(),
            parent_session_id: None,
            depth: 0,
            actions,
            project_id: None,
            constraints: SessionConstraints {
                max_concurrent_runs: Some(100),
                max_runtime_seconds: Some(86400),
                source_oid: None,
                workflow_digest: None,
                execution_profile: None,
            },
            may_delegate: true,
            created_at: now,
            expires_at: now + 365 * 86400,
            absolute_not_after: now + 365 * 86400,
            revoked_at: None,
            credential_versions: vec![StoredCredentialVersion {
                credential_id: cred_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at: now + 365 * 86400,
                revoked: false,
            }],
            one_action: None,
            delegation_history: vec![],
        };

        let info = session.to_session_info();
        inner
            .sessions
            .insert(operator_session_id.to_string(), session);
        inner.policy_generation += 1;

        (info, cred_id, BearerToken::new(raw_token))
    }

    /// Check for backward wall-clock jump and update clock state.
    fn check_clock_locked(inner: &mut SessionStoreInner, now: u64) -> Result<(), Status> {
        if inner.clock_jump_detected {
            return Err(Status::unavailable(
                "backward wall-clock jump detected: refusing new admissions until time is trustworthy",
            ));
        }
        // Allow up to 1 second of jitter
        if inner.last_seen_wall_clock > 0 && now + 1 < inner.last_seen_wall_clock {
            inner.clock_jump_detected = true;
            return Err(Status::unavailable(
                "backward wall-clock jump detected: refusing new admissions until time is trustworthy",
            ));
        }
        if now > inner.last_seen_wall_clock {
            inner.last_seen_wall_clock = now;
        }
        Ok(())
    }

    /// Manually trigger a clock jump for testing.
    pub fn trigger_clock_jump_for_test(&self) {
        let mut inner = self.inner.write().unwrap();
        inner.clock_jump_detected = true;
    }

    /// Manually reset clock jump detection (used for tests or recovery).
    pub fn reset_clock_jump(&self) {
        let mut inner = self.inner.write().unwrap();
        inner.clock_jump_detected = false;
        inner.last_seen_wall_clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
    }

    /// Resolve raw bearer token against stored credentials using constant-time comparison.
    fn resolve_token_locked<'a>(
        inner: &'a SessionStoreInner,
        raw_token: &str,
        now: u64,
    ) -> Result<(&'a StoredSession, &'a StoredCredentialVersion), Status> {
        let presented_verifier = sha256_digest(raw_token.as_bytes());

        let mut matched_session = None;
        let mut matched_version = None;

        for session in inner.sessions.values() {
            for version in &session.credential_versions {
                if version.verifier_sha256.ct_eq(&presented_verifier).into() {
                    matched_session = Some(session);
                    matched_version = Some(version);
                    break;
                }
            }
            if matched_session.is_some() {
                break;
            }
        }

        let session = matched_session
            .ok_or_else(|| Status::unauthenticated("invalid or unknown bearer credential"))?;
        let version = matched_version.unwrap();

        if version.revoked {
            return Err(Status::permission_denied(
                "credential version has been revoked",
            ));
        }

        if now > version.expires_at {
            return Err(Status::permission_denied(
                "credential version has expired after rotation overlap",
            ));
        }

        Ok((session, version))
    }

    /// Check if session or any of its ancestors is revoked or expired.
    fn check_hierarchy_locked(
        inner: &SessionStoreInner,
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

    /// Calculate active runs in the subtree rooted at target_session_id.
    fn subtree_active_runs(inner: &SessionStoreInner, target_session_id: &str) -> usize {
        let mut count = *inner.active_runs.get(target_session_id).unwrap_or(&0);
        for session in inner.sessions.values() {
            if session.parent_session_id.as_deref() == Some(target_session_id) {
                count += Self::subtree_active_runs(inner, &session.session_id);
            }
        }
        count
    }

    /// Authenticate request and check live authorization, hierarchy, policy, actions, and project.
    pub fn authenticate_and_authorize(
        &self,
        raw_token: &str,
        required_action: &str,
        project_id: Option<&str>,
    ) -> Result<AuthorizedContext, Status> {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;

        let (session, _) = Self::resolve_token_locked(&inner, raw_token, now)?;
        Self::check_hierarchy_locked(&inner, session, now)?;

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
            policy_generation: inner.policy_generation,
        })
    }

    /// Check if a session is currently alive and unrevoked (used by watch loop).
    pub fn check_session_alive(&self, session_id: &str) -> Result<(), Status> {
        let inner = self.inner.read().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let session = inner
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::unauthenticated("session not found"))?;

        Self::check_hierarchy_locked(&inner, session, now)?;
        Ok(())
    }

    /// Create an administrative controller enrollment.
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
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;
        let (admin_session, _) = Self::resolve_token_locked(&inner, admin_token, now)?;
        Self::check_hierarchy_locked(&inner, admin_session, now)?;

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

        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());
        let expires_at = now + duration_seconds.max(60);
        let absolute_not_after = now + absolute_duration_seconds.max(duration_seconds);

        let mut act_set = HashSet::new();
        for a in actions {
            act_set.insert(a);
        }

        let new_session = StoredSession {
            session_id: requested_session_id.to_string(),
            parent_session_id: Some(admin_session.session_id.clone()),
            depth: 1,
            actions: act_set,
            project_id,
            constraints,
            may_delegate,
            created_at: now,
            expires_at,
            absolute_not_after,
            revoked_at: None,
            credential_versions: vec![StoredCredentialVersion {
                credential_id: cred_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at,
                revoked: false,
            }],
            one_action: None,
            delegation_history: vec![],
        };

        let info = new_session.to_session_info();
        inner
            .sessions
            .insert(requested_session_id.to_string(), new_session);
        inner.policy_generation += 1;

        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Delegate a bounded child session from an authorized parent session.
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
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;
        let (parent_session, _) = Self::resolve_token_locked(&inner, parent_token, now)?;
        Self::check_hierarchy_locked(&inner, parent_session, now)?;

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

        let parent_id = parent_session.session_id.clone();
        let parent_entry = inner.sessions.get_mut(&parent_id).unwrap();

        // Rate limiting: max 10 child creations in last 60 seconds
        let window = now.saturating_sub(60);
        parent_entry.delegation_history.retain(|&ts| ts >= window);
        if parent_entry.delegation_history.len() >= 10 {
            return Err(Status::resource_exhausted(
                "delegation rate limit exceeded: maximum 10 child sessions per minute",
            ));
        }
        parent_entry.delegation_history.push(now);

        // Scope intersection & privilege expansion check
        let mut child_actions = HashSet::new();
        for a in &actions {
            if !parent_entry.actions.contains(a) {
                return Err(Status::permission_denied(format!(
                    "privilege expansion: requested action '{}' is not held by parent session",
                    a
                )));
            }
            child_actions.insert(a.clone());
        }

        // Project binding check
        let child_project = if let Some(parent_proj) = &parent_entry.project_id {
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

        // Constraints intersection: child constraints cannot exceed parent
        let child_max_runs = match (
            parent_entry.constraints.max_concurrent_runs,
            constraints.max_concurrent_runs,
        ) {
            (Some(p), Some(c)) => Some(p.min(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };

        let child_max_runtime = match (
            parent_entry.constraints.max_runtime_seconds,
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
                .or_else(|| parent_entry.constraints.source_oid.clone()),
            workflow_digest: constraints
                .workflow_digest
                .or_else(|| parent_entry.constraints.workflow_digest.clone()),
            execution_profile: constraints
                .execution_profile
                .or_else(|| parent_entry.constraints.execution_profile.clone()),
        };

        // Lifetime bounds: Child CANNOT exceed any ancestor's absolute_not_after
        let parent_absolute = parent_entry.absolute_not_after;
        let requested_expires = now + duration_seconds.max(1);
        let child_absolute = parent_absolute;
        let child_expires = requested_expires
            .min(parent_entry.expires_at)
            .min(child_absolute);

        let child_depth = parent_entry.depth + 1;
        let child_may_delegate = may_delegate && parent_entry.may_delegate && (child_depth < 4);

        let child_session_id = format!("sess-child-{}", Uuid::new_v4());
        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        let one_action_state = one_action_digest.map(|digest| StoredOneAction {
            canonical_request_digest: digest,
            consumed_operation_id: None,
        });

        let child_session = StoredSession {
            session_id: child_session_id.clone(),
            parent_session_id: Some(parent_id),
            depth: child_depth,
            actions: child_actions,
            project_id: child_project,
            constraints: child_constraints,
            may_delegate: child_may_delegate,
            created_at: now,
            expires_at: child_expires,
            absolute_not_after: child_absolute,
            revoked_at: None,
            credential_versions: vec![StoredCredentialVersion {
                credential_id: cred_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at: child_expires,
                revoked: false,
            }],
            one_action: one_action_state,
            delegation_history: vec![],
        };

        let info = child_session.to_session_info();
        inner.sessions.insert(child_session_id, child_session);
        inner.policy_generation += 1;

        Ok((info, cred_id, BearerToken::new(raw_token)))
    }

    /// Rotate credentials for the calling session.
    pub fn rotate_credential(
        &self,
        caller_token: &str,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), Status> {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;
        let (session, _) = Self::resolve_token_locked(&inner, caller_token, now)?;
        Self::check_hierarchy_locked(&inner, session, now)?;

        let session_id = session.session_id.clone();
        let session_entry = inner.sessions.get_mut(&session_id).unwrap();

        // Overlap capped at 60 seconds
        let overlap = overlap_seconds.min(60);
        let old_expires_at = now + overlap;

        // Set expiry on existing active credential versions to now + overlap
        for version in &mut session_entry.credential_versions {
            if !version.revoked && version.expires_at > old_expires_at {
                version.expires_at = old_expires_at;
            }
        }

        // Generate new credential
        let (raw_token, verifier) = generate_credential();
        let cred_id = format!("cred-{}", Uuid::new_v4());

        session_entry
            .credential_versions
            .push(StoredCredentialVersion {
                credential_id: cred_id.clone(),
                verifier_sha256: verifier,
                created_at: now,
                expires_at: session_entry.expires_at,
                revoked: false,
            });

        inner.policy_generation += 1;

        Ok((
            session_id,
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
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;
        let (caller_session, _) = Self::resolve_token_locked(&inner, caller_token, now)?;
        Self::check_hierarchy_locked(&inner, caller_session, now)?;

        // Authorization: Caller must be admin, self, or an ancestor of target
        let caller_id = caller_session.session_id.clone();
        let is_admin = caller_session.actions.contains("admin.revoke");
        let is_self = caller_id == target_session_id;

        let mut is_ancestor = false;
        let mut curr_parent = inner
            .sessions
            .get(target_session_id)
            .and_then(|s| s.parent_session_id.clone());
        while let Some(pid) = curr_parent {
            if pid == caller_id {
                is_ancestor = true;
                break;
            }
            curr_parent = inner
                .sessions
                .get(&pid)
                .and_then(|s| s.parent_session_id.clone());
        }

        if !is_admin && !is_self && !is_ancestor {
            return Err(Status::permission_denied(
                "insufficient authority to revoke target session",
            ));
        }

        // Collect target and all its descendants
        let mut targets = vec![target_session_id.to_string()];
        let mut idx = 0;
        while idx < targets.len() {
            let current = targets[idx].clone();
            for s in inner.sessions.values() {
                if s.parent_session_id.as_deref() == Some(&current)
                    && !targets.contains(&s.session_id)
                {
                    targets.push(s.session_id.clone());
                }
            }
            idx += 1;
        }

        let descendant_count = targets.len() as u32;

        for id in &targets {
            if let Some(session) = inner.sessions.get_mut(id) {
                session.revoked_at = Some(now);
                if emergency {
                    for v in &mut session.credential_versions {
                        v.revoked = true;
                    }
                }
            }
        }

        inner.policy_generation += 1;

        Ok((target_session_id.to_string(), now, descendant_count))
    }

    /// Transactional admission of an operation (submit run or gate):
    /// Enforces:
    /// - Live authorization & policy generation check
    /// - Quota check aggregated across parent tree
    /// - One-action binding atomic consumption
    /// - Idempotency recovery
    pub fn admit_operation(
        &self,
        token: &str,
        required_action: &str,
        project_id: Option<&str>,
        idempotency_key: &str,
        canonical_request_digest: &str,
        is_run: bool,
    ) -> Result<(OperationId, bool, String), Status> {
        let mut inner = self.inner.write().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self::check_clock_locked(&mut inner, now)?;
        let (session, _) = Self::resolve_token_locked(&inner, token, now)?;
        Self::check_hierarchy_locked(&inner, session, now)?;

        if !session.actions.contains(required_action) {
            return Err(Status::permission_denied(format!(
                "session lacks required action: {}",
                required_action
            )));
        }

        if let Some(bound_proj) = &session.project_id {
            if let Some(req_proj) = project_id {
                if bound_proj != req_proj {
                    return Err(Status::permission_denied(
                        "project not authorized for session",
                    ));
                }
            }
        }

        let session_id = session.session_id.clone();
        let idem_lookup_key = format!("{}:{}:{}", inner.installation, session_id, idempotency_key);

        // 1. Check idempotency record before mutating state
        if let Some(rec) = inner.idempotency_records.get(&idem_lookup_key) {
            if rec.request_digest == canonical_request_digest {
                // Identical retry: recover existing operation
                return Ok((rec.operation_id, true, session_id));
            } else {
                return Err(Status::already_exists(
                    "idempotency key conflict: identical key reused with different request payload",
                ));
            }
        }

        // 2. One-action delegation check
        {
            let session_entry = inner.sessions.get(&session_id).unwrap();
            if let Some(one_action) = &session_entry.one_action {
                if one_action.consumed_operation_id.is_some() {
                    return Err(Status::permission_denied(
                        "one-action delegation already consumed",
                    ));
                }
                if one_action.canonical_request_digest != canonical_request_digest {
                    return Err(Status::permission_denied(
                        "request does not match one-action canonical binding",
                    ));
                }
            }
        }

        // 3. Quota check across parent tree
        if is_run {
            // Check session limit
            let session_sub_runs = Self::subtree_active_runs(&inner, &session_id);
            let session_max_runs = inner
                .sessions
                .get(&session_id)
                .unwrap()
                .constraints
                .max_concurrent_runs;
            if let Some(max_runs) = session_max_runs {
                if session_sub_runs >= max_runs as usize {
                    return Err(Status::resource_exhausted(
                        "session concurrency quota exceeded",
                    ));
                }
            }

            // Check every ancestor's limit
            let mut curr_parent = inner
                .sessions
                .get(&session_id)
                .unwrap()
                .parent_session_id
                .clone();
            while let Some(pid) = curr_parent {
                if let Some(parent_sess) = inner.sessions.get(&pid) {
                    let parent_sub_runs = Self::subtree_active_runs(&inner, &pid);
                    if let Some(max_runs) = parent_sess.constraints.max_concurrent_runs {
                        if parent_sub_runs >= max_runs as usize {
                            return Err(Status::resource_exhausted(
                                "ancestor concurrency quota exceeded for session tree",
                            ));
                        }
                    }
                    curr_parent = parent_sess.parent_session_id.clone();
                } else {
                    break;
                }
            }

            // Reserve capacity
            let count = inner.active_runs.entry(session_id.clone()).or_insert(0);
            *count += 1;
        }

        let op_id = OperationId::new();

        // Atomically consume one-action binding if present
        let session_entry = inner.sessions.get_mut(&session_id).unwrap();
        if let Some(one_action) = &mut session_entry.one_action {
            one_action.consumed_operation_id = Some(op_id);
        }

        // Store idempotency record
        inner.idempotency_records.insert(
            idem_lookup_key,
            StoredIdempotencyRecord {
                operation_id: op_id,
                request_digest: canonical_request_digest.to_string(),
                created_at: now,
            },
        );

        Ok((op_id, false, session_id))
    }

    /// Release reserved capacity when an operation completes.
    pub fn release_capacity(&self, session_id: &str) {
        let mut inner = self.inner.write().unwrap();
        if let Some(count) = inner.active_runs.get_mut(session_id) {
            if *count > 0 {
                *count -= 1;
            }
        }
    }
}
