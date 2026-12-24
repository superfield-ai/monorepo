// Unit tests for the protocol types, split out of `lib.rs` to keep it under the source line limit.

use super::*;

#[test]
fn operation_id_roundtrips() {
    let id = OperationId::new();
    let s = id.to_string();
    let parsed: OperationId = s.parse().unwrap();
    assert_eq!(id, parsed);
}

#[test]
fn endpoint_loopback_constructs_correctly() {
    let ep = Endpoint::loopback("installation-42", 7443);
    assert_eq!(ep.address, "https://127.0.0.1:7443");
    assert_eq!(ep.installation, "installation-42");
    assert!(ep.trust.contains("installation-42"));
}

#[test]
fn execution_spec_serializes() {
    let spec = ExecutionSpec {
        project_id: "test-project".to_string(),
        workflow_digest: "sha256:abc".to_string(),
        workflow_version: String::new(),
        source_oid: "oid123".to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        commands: vec!["echo hello".to_string()],
        env: HashMap::new(),
        capabilities: vec![],
        secrets: vec![],
        cache: vec![],
        max_runtime_seconds: 900,
        resources: ResourceLimits::default(),
        selection_base_oid: String::new(),
        selection_force_full: String::new(),
    };
    let json = serde_json::to_string(&spec).unwrap();
    let parsed: ExecutionSpec = serde_json::from_str(&json).unwrap();
    assert_eq!(spec, parsed);
}

#[test]
fn session_context_is_correlation_only() {
    let ctx = SessionContext::new("session-corr-12345");
    let json = serde_json::to_string(&ctx).unwrap();
    assert_eq!(json, r#"{"session_id":"session-corr-12345"}"#);
    let parsed: SessionContext = serde_json::from_str(&json).unwrap();
    assert_eq!(ctx, parsed);
}

#[test]
fn caller_request_cannot_assert_grants_or_credentials() {
    // Attempting to deserialize a JSON payload containing caller-asserted
    // grants, actions, constraints, expiry, or tokens into SessionContext
    // will not provide any authority: SessionContext only retains session_id.
    let forged_json = r#"{
        "session_id": "session-1",
        "actions": ["run.submit", "gate.perform"],
        "constraints": {"max_runtime_seconds": 999999},
        "exp": 9999999999,
        "nbf": 0,
        "grant_id": "root-admin-grant",
        "bearer_token": "secret-token-xyz"
    }"#;
    let parsed: SessionContext = serde_json::from_str(forged_json).unwrap();
    assert_eq!(parsed.session_id, "session-1");

    // The serialized form contains only the correlation session_id
    let re_serialized = serde_json::to_string(&parsed).unwrap();
    assert_eq!(re_serialized, r#"{"session_id":"session-1"}"#);
    assert!(!re_serialized.contains("actions"));
    assert!(!re_serialized.contains("constraints"));
    assert!(!re_serialized.contains("grant_id"));
    assert!(!re_serialized.contains("bearer_token"));
}

#[test]
fn bearer_token_redaction() {
    let secret = "opaque-secret-credential-value-999";
    let token = BearerToken::new(secret);

    // Header value format
    assert_eq!(
        token.authorization_header_value(),
        format!("Bearer {}", secret)
    );
    assert_eq!(token.as_str(), secret);

    // Debug output MUST NOT contain the secret
    let debug_str = format!("{:?}", token);
    assert!(
        !debug_str.contains(secret),
        "Debug output leaked credential: {}",
        debug_str
    );
    assert!(debug_str.contains("[REDACTED]"));

    // Display output MUST NOT contain the secret
    let display_str = format!("{}", token);
    assert!(
        !display_str.contains(secret),
        "Display output leaked credential: {}",
        display_str
    );
    assert_eq!(display_str, "[REDACTED]");
}

#[test]
fn request_response_roundtrip() {
    let req = Request::GetServerInfo;
    let json = serde_json::to_string(&req).unwrap();
    let parsed: Request = serde_json::from_str(&json).unwrap();
    assert_eq!(req, parsed);

    let resp = Response::ServerInfo(ServerInfo {
        protocol_version: 2,
        build_version: "0.1.0".to_string(),
        build_commit: String::new(),
        installation: "installation-42".to_string(),
        profiles: vec!["ci-unprivileged".to_string()],
        profile: InstallProfile::Protected,
        workflow_format_versions: vec![1],
    });
    let json = serde_json::to_string(&resp).unwrap();
    let parsed: Response = serde_json::from_str(&json).unwrap();
    assert_eq!(resp, parsed);
}

#[test]
fn protocol_error_serializes() {
    let err = ProtocolError::WrongIdentity {
        expected: "installation-42".to_string(),
        got: "installation-99".to_string(),
    };
    let json = serde_json::to_string(&err).unwrap();
    eprintln!("ProtocolError JSON: {}", json);
    // serde serializes enum variants with their field names
    assert!(json.contains("WrongIdentity"));
    assert!(json.contains("installation-42"));
    assert!(json.contains("installation-99"));
}

/// The resolved manifest serializes through the restricted JCS
/// representation: canonical bytes, order-independent digest, bounded
/// integers, and *no secrets* — environment carries only references.
#[test]
fn execution_manifest_canonical_json_commits_to_restricted_jcs() {
    let manifest = ExecutionManifest {
        project_id: "ctl".to_string(),
        repository: "/srv/git/ctl.git".to_string(),
        source_oid: "a".repeat(40),
        object_format: "sha1".to_string(),
        workflow: "gate".to_string(),
        required_step_ids: vec!["build".to_string(), "test".to_string()],
        steps: vec![
            ManifestStep {
                id: "build".to_string(),
                command: "cargo build --release".to_string(),
                timeout_seconds: None,
            },
            ManifestStep {
                id: "test".to_string(),
                command: "cargo test --workspace".to_string(),
                timeout_seconds: None,
            },
        ],
        environment: vec![SecretReference {
            name: "registry-token".to_string(),
            version_id: None,
        }],
        ..ExecutionManifest::default()
    };
    // Environment holds a reference, never a value: the canonical bytes
    // must not contain the literal.
    let canonical = manifest.canonical_json().unwrap();
    assert!(!canonical.contains("s3cr3t"), "{}", canonical);
    assert!(canonical.contains("registry-token"), "{}", canonical);
    assert!(canonical.contains("\"format\":1"), "{}", canonical);
    assert!(
        canonical.contains("\"schema\":\"flowd.execution-manifest.v1\""),
        "{}",
        canonical
    );
    assert!(
        canonical.contains("\"object_format\":\"sha1\""),
        "{}",
        canonical
    );
    assert!(
        canonical.contains("\"defaults\":{\"lease_seconds\":600,\"max_attempt_duration_seconds\":14400,\"max_runtime_seconds\":3600}"),
        "{}",
        canonical
    );

    let digest_a = manifest.digest().unwrap();
    // Re-serializing from the canonical bytes yields the same digest.
    let reparse: ExecutionManifest = serde_json::from_str(&canonical).unwrap();
    assert_eq!(manifest, reparse);
    assert_eq!(digest_a, reparse.digest().unwrap());
    assert!(digest_a.starts_with("sha256:"));

    // A different source object is a different manifest and digest.
    let other = ExecutionManifest {
        source_oid: "b".repeat(40),
        ..manifest.clone()
    };
    assert_ne!(manifest.digest().unwrap(), other.digest().unwrap());
}

/// Unknown security-relevant fields are rejected when a manifest is
/// parsed from text (a peer's manifest), not silently dropped.
#[test]
fn execution_manifest_rejects_unknown_security_relevant_fields() {
    let text = r#"{
        "format": 1,
        "schema": "flowd.execution-manifest.v1",
        "project_id": "ctl",
        "repository": "/srv/git/ctl.git",
        "source_oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "object_format": "sha1",
        "workflow": "gate",
        "gate_eligible": true,
        "required_step_ids": ["build"],
        "steps": [{"id": "build", "command": "true"}],
        "defaults": {"max_runtime_seconds": 3600, "lease_seconds": 600, "max_attempt_duration_seconds": 14400},
        "allowed_parameters": [],
        "environment": [],
        "mounts": [],
        "network_rules": [],
        "execution_profile": "ci-unprivileged",
        "runtime_limits": {},
        "policy_version": "1",
        "override_result": "pass"
    }"#;
    let err = serde_json::from_str::<ExecutionManifest>(text).unwrap_err();
    assert!(err.to_string().contains("override_result"), "{}", err);
}

/// The manifest's JCS bytes are deterministic across key orderings the
/// caller might choose: the digest is a property of the manifest, not of
/// the serialization order.
#[test]
fn execution_manifest_digest_is_order_independent() {
    let a = r#"{"b":1,"a":2}"#;
    let b = r#"{"a":2,"b":1}"#;
    assert_eq!(
        jcs::digest(&jcs::canonicalize_text(a).unwrap()),
        jcs::digest(&jcs::canonicalize_text(b).unwrap())
    );
}

/// Attempt lifecycle: only legal transitions advance, terminal states
/// are absorbing, and only a `Succeeded` attempt is passing.
#[test]
fn attempt_status_transitions_are_strict() {
    use AttemptStatus::*;
    assert!(Ready.can_advance_to(RunningStep));
    assert!(RunningStep.can_advance_to(Ready));
    assert!(RunningStep.can_advance_to(Finalizing));
    assert!(Finalizing.can_advance_to(Succeeded));
    // No bypass: a ready attempt cannot jump to Finalizing, and a
    // failed/cancelled/abandoned attempt cannot become passing.
    assert!(!Ready.can_advance_to(Finalizing));
    assert!(!Ready.can_advance_to(Succeeded));
    assert!(!Failed.can_advance_to(Succeeded));
    assert!(!Cancelled.can_advance_to(Ready));
    assert!(!Abandoned.can_advance_to(RunningStep));
    assert!(!Succeeded.can_advance_to(Ready));
    assert!(!Succeeded.can_advance_to(Finalizing));
    assert!(Succeeded.is_terminal());
    assert!(Succeeded.is_passing());
    assert!(!Failed.is_passing());
    assert!(!Cancelled.is_passing());
    assert!(!Abandoned.is_passing());
}

/// The attempt record's next-step rule: exactly the first non-terminal
/// step is the one that may be submitted next.
#[test]
fn attempt_record_names_only_the_next_step() {
    let record = AttemptRecord {
        execution_id: OperationId::new(),
        preparation_operation_id: OperationId::new(),
        session_id: "s".to_string(),
        project_id: "ctl".to_string(),
        status: AttemptStatus::Ready,
        intent_digest: "sha256:aa".to_string(),
        manifest: ExecutionManifest::default(),
        manifest_digest: "sha256:bb".to_string(),
        workspace: "/var/lib/flowd/attempts/1".to_string(),
        slot: 1,
        steps: vec![
            AttemptStep {
                step_id: "build".to_string(),
                command: "cargo build".to_string(),
                status: AttemptStepStatus::Succeeded,
                exit_code: Some(0),
                started_at: Some(1),
                finished_at: Some(2),
                failed_command: None,
                operation_id: None,
            },
            AttemptStep {
                step_id: "test".to_string(),
                command: "cargo test".to_string(),
                status: AttemptStepStatus::Pending,
                exit_code: None,
                started_at: None,
                finished_at: None,
                failed_command: None,
                operation_id: None,
            },
        ],
        created_at: 1,
        updated_at: 2,
        started_at: Some(1),
        finished_at: None,
        failure_reason: None,
        lease_until: Some(1000),
        absolute_deadline: Some(5000),
        active_watchdog_id: None,
        output_bytes: 0,
        degraded: false,
        receipt: None,
        profile: InstallProfile::default(),
        execution_profile: String::new(),
        stop_cause: None,
        lifecycle: None,
        lifecycle_history: Vec::new(),
        runtime_name: None,
        step_runs: Vec::new(),
        selection: None,
    };
    assert_eq!(record.next_step_id(), Some("test"));
    assert_eq!(record.next_step_index(), Some(1));
}

#[test]
fn resource_limits_helpers() {
    let limits = ResourceLimits {
        cpu_millicores: Some(1500),
        memory_bytes: Some(2147483648),
        disk_bytes: Some(10737418240),
    };
    assert_eq!(limits.cpus_flag(), Some("1.500".to_string()));
    assert_eq!(limits.memory_flag(), Some("2147483648b".to_string()));
    assert_eq!(limits.disk_flag(), Some("10737418240".to_string()));
}

/// Intent digest is the JCS of the submitted spec — deterministic and
/// distinct from the resolved manifest digest.
#[test]
fn begin_intent_digest_is_canonical() {
    let intent = BeginExecutionIntent {
        spec: ExecutionSpec {
            project_id: "ctl".to_string(),
            source_oid: "a".repeat(40),
            commands: vec!["cargo test".to_string()],
            ..ExecutionSpec::default()
        },
        idempotency_key: "k".to_string(),
        workspace: None,
        destination_ref: None,
        staging_ref: None,
        candidate_oid: None,
        session_id: "s".to_string(),
        now: 100,
    };
    let d1 = intent.intent_digest().unwrap();
    assert!(d1.starts_with("sha256:"));
    let same = BeginExecutionIntent { ..intent.clone() };
    assert_eq!(d1, same.intent_digest().unwrap());
    let changed = BeginExecutionIntent {
        spec: ExecutionSpec {
            commands: vec!["cargo build".to_string()],
            ..intent.spec.clone()
        },
        ..intent
    };
    assert_ne!(d1, changed.intent_digest().unwrap());
}

#[test]
fn session_info_and_requests_roundtrip() {
    let session = SessionInfo {
        session_id: "sess-child-1".to_string(),
        parent_session_id: Some("sess-root-0".to_string()),
        depth: 1,
        actions: vec!["run.submit".to_string(), "operation.read".to_string()],
        project_id: Some("project-1".to_string()),
        constraints: SessionConstraints {
            max_concurrent_runs: Some(2),
            max_runtime_seconds: Some(600),
            source_oid: None,
            workflow_digest: None,
            execution_profile: Some("ci-unprivileged".to_string()),
        },
        may_delegate: false,
        created_at: 1000,
        expires_at: 2000,
        absolute_not_after: 3000,
        revoked: false,
        one_action_binding: Some(OneActionBinding {
            canonical_request_digest: "sha256:abc123canonical".to_string(),
            consumed_operation_id: None,
        }),
    };

    let json = serde_json::to_string(&session).unwrap();
    let parsed: SessionInfo = serde_json::from_str(&json).unwrap();
    assert_eq!(session, parsed);

    let enroll_req = EnrollControllerRequest {
        requested_session_id: "ctrl-1".to_string(),
        actions: vec!["run.submit".to_string(), "session.delegate".to_string()],
        project_id: None,
        constraints: SessionConstraints::default(),
        may_delegate: true,
        duration_seconds: 3600,
        absolute_duration_seconds: 14400,
    };
    let enroll_json = serde_json::to_string(&enroll_req).unwrap();
    let enroll_parsed: EnrollControllerRequest = serde_json::from_str(&enroll_json).unwrap();
    assert_eq!(enroll_req, enroll_parsed);

    let rot_req = RotateCredentialRequest {
        overlap_seconds: 45,
    };
    let rot_json = serde_json::to_string(&rot_req).unwrap();
    let rot_parsed: RotateCredentialRequest = serde_json::from_str(&rot_json).unwrap();
    assert_eq!(rot_req, rot_parsed);

    let rev_req = RevokeSessionRequest {
        session_id: "sess-target".to_string(),
        emergency: true,
    };
    let rev_json = serde_json::to_string(&rev_req).unwrap();
    let rev_parsed: RevokeSessionRequest = serde_json::from_str(&rev_json).unwrap();
    assert_eq!(rev_req, rev_parsed);
}

#[test]
fn install_profile_defaults_to_developer_and_roundtrips() {
    assert_eq!(InstallProfile::default(), InstallProfile::Developer);
    assert_eq!(
        serde_json::to_string(&InstallProfile::Protected).unwrap(),
        "\"protected\""
    );
    assert_eq!(
        "Protected".parse::<InstallProfile>().unwrap(),
        InstallProfile::Protected
    );
    assert!("isolated".parse::<InstallProfile>().is_err());
    // A pre-profile ServerInfo (no `profile` key) reads as developer:
    // an unlabeled node can never be mistaken for a protected one.
    let info: ServerInfo = serde_json::from_str(
        r#"{"protocol_version":2,"build_version":"0","installation":"i","profiles":[]}"#,
    )
    .unwrap();
    assert_eq!(info.profile, InstallProfile::Developer);
}
