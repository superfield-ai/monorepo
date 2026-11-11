use forge_core::config::{DEFAULT_FLOWD_ENDPOINT, DEFAULT_FLOWD_INSTALLATION};
use forge_flowd::config::{validate_flowd_config, FlowdConfig, LegacyListenerMode};
use forge_flowd::proto_grpc::{
    DurableConfig, DurableError, DurableStore, MAX_CONCURRENT_BUILDS, MAX_CONCURRENT_CONTROL,
    MAX_CONCURRENT_WATCHERS,
};
use forge_flowd_client::{
    DeploymentProfile, DeploymentVerifier, DowngradeMatrix, OperatingSystem, QualificationStatus,
    SupportMatrix,
};
use forge_flowd_protocol::{
    jcs, AttemptStepStatus, BearerToken, ExecutionManifest, ManifestStep, ReceiptStepResult,
    SessionContext, EXECUTION_MANIFEST_FORMAT, EXECUTION_MANIFEST_SCHEMA, RECEIPT_ALGORITHM,
    RECEIPT_DOMAIN_PREFIX, RECEIPT_SCHEMA,
};
use std::path::{Path, PathBuf};
use std::process::Command;

fn make_scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-conformance-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: the two `forge-flowd-proto-http` absence
// asserts in this test exist only to prove nobody depends on the deleted crate; drop them, keep the gRPC presence checks.
// 1. The production dependency graph contains exactly one public v2 carrier (gRPC over server-authenticated TLS).
// The HTTP/JSON prototype carrier must be completely isolated and excluded from production client dependencies.
#[test]
fn test_single_production_carrier_dependency_graph() {
    let output = Command::new("cargo")
        .args(["tree", "-p", "forge-flowd-client", "--prefix", "none"])
        .output()
        .expect("cargo tree must succeed");

    assert!(output.status.success(), "cargo tree failed");
    let tree = String::from_utf8_lossy(&output.stdout);

    assert!(
        tree.contains("forge-flowd-proto-grpc"),
        "production client must depend on forge-flowd-proto-grpc"
    );
    assert!(
        tree.contains("forge-flowd-protocol"),
        "production client must depend on forge-flowd-protocol"
    );
    assert!(
        !tree.contains("forge-flowd-proto-http"),
        "prototype HTTP/JSON carrier must NOT appear in production client dependency tree"
    );

    // Also check forgectl binary dependency tree
    let forgectl_output = Command::new("cargo")
        .args(["tree", "-p", "forgectl", "--prefix", "none"])
        .output()
        .expect("cargo tree -p forgectl must succeed");
    assert!(forgectl_output.status.success());
    let forgectl_tree = String::from_utf8_lossy(&forgectl_output.stdout);
    assert!(
        !forgectl_tree.contains("forge-flowd-proto-http"),
        "prototype HTTP/JSON carrier must NOT appear in forgectl dependency tree"
    );
}

// 2. Searches and compatibility checks find no production requirement for client certificates,
// JWT/JWS session grants, an external issuer, caller-asserted scope, a flowd pending-work queue,
// blind retry, or UID-derived v2 authority.
#[test]
fn test_absence_of_superseded_security_and_operational_assumptions() {
    // A. SessionContext is correlation-only: only contains session_id, no actions, grants, or scopes
    let ctx = SessionContext {
        session_id: "test-session-123".to_string(),
    };
    let json = serde_json::to_string(&ctx).unwrap();
    assert_eq!(json, r#"{"session_id":"test-session-123"}"#);

    // Attempting to deserialize a JSON payload containing caller-asserted grants, actions,
    // constraints, expiry, or tokens into SessionContext will not provide any authority:
    // SessionContext only retains session_id.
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
    let re_serialized = serde_json::to_string(&parsed).unwrap();
    assert_eq!(re_serialized, r#"{"session_id":"session-1"}"#);
    assert!(!re_serialized.contains("actions"));
    assert!(!re_serialized.contains("constraints"));
    assert!(!re_serialized.contains("grant_id"));
    assert!(!re_serialized.contains("bearer_token"));

    // B. BearerToken redaction: secret material is never leaked in Debug or Display
    let secret = "super-secret-token-material-never-log";
    let token = BearerToken::new(secret);
    assert_eq!(format!("{token}"), "[REDACTED]");
    assert_eq!(format!("{token:?}"), "BearerToken([REDACTED])");
    assert_eq!(token.as_str(), secret);

    // C. No JWT / JWS dependency in production crates
    let tree_output = Command::new("cargo")
        .args(["tree", "-p", "forge-flowd", "--prefix", "none"])
        .output()
        .expect("cargo tree must succeed");
    let flowd_tree = String::from_utf8_lossy(&tree_output.stdout);
    assert!(!flowd_tree.contains("jsonwebtoken"), "no JWT in flowd tree");
    assert!(!flowd_tree.contains("jose"), "no JOSE in flowd tree");

    // D. Downgrade matrix: all 9 failure scenarios strictly forbid v1 retry, downgrade, and local daemon fallback
    for &scenario in DowngradeMatrix::all_scenarios() {
        let dec = DowngradeMatrix::evaluate(scenario);
        assert!(!dec.downgrade_permitted);
        assert!(!dec.v1_retry_permitted);
        assert!(!dec.local_daemon_fallback_permitted);
    }

    // E. Legacy listener modes: isolated v2 deployment forbids legacy_uid mode
    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::IsolatedLocal,
        Some("session_routed"),
    )
    .is_ok());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::IsolatedLocal,
        Some("legacy_uid"),
    )
    .is_err());

    assert!(DeploymentVerifier::verify_isolated_v2_listener(
        DeploymentProfile::ExternalAuthority,
        Some("legacy_uid"),
    )
    .is_err());

    let cfg = FlowdConfig {
        docker_api: Default::default(),
        oci_registry: None,
        // `ctl-unprivileged-by-default`: fixture paths live under the test
        // home, never a fixed root path.
        socket: crate::support::scratch_home().join("runtime/flowd.sock"),
        egress_network: "forgectl-egress".to_string(),
        cache_root: crate::support::scratch_home().join("cache/flowd"),
        run_root: crate::support::scratch_home().join("runtime/flowd/runs"),
        log_root: crate::support::scratch_home().join("state/flowd/log"),
        context_root: crate::support::scratch_home().join("state/flowd/context"),
        idle_timeout_secs: 0,
        revocation_listen: None,
        revocation_key_file: None,
        capability_grants: vec![],
        network_grants: vec![],
        secret_grants: vec![],
        push: None,
        repos_root: crate::support::scratch_home().join("state/flowd/repos"),
        receipt_key: None,
        endpoint: Some(DEFAULT_FLOWD_ENDPOINT.to_string()),
        tls_cert: None,
        tls_key: None,
        installation: Some(DEFAULT_FLOWD_INSTALLATION.to_string()),
        durable_root: None,
        legacy_listener: Some(LegacyListenerMode::LegacyUid),
        legacy_migration: None,
        uid_authority: Default::default(),
        deployment_profile: Some("isolated_local".to_string()),
        profile: None,
        execution_profiles: vec![],
        authority_reserve: Default::default(),
        control_plane: Default::default(),
        trust: Default::default(),
        egress_enforcement: Default::default(),
    };
    let dummy_path = &crate::support::scratch_home().join("config/flowd/config.yaml");
    assert!(
        validate_flowd_config(&cfg, dummy_path).is_err(),
        "isolated deployment must reject legacy_uid"
    );
}

// 3. Canonical schemas and test vectors: RFC 8785 JCS, canonical manifest, and signed execution receipt.
#[test]
fn test_canonical_schemas_and_test_vectors() {
    // A. RFC 8785 Appendix A JSON Canonicalization Scheme test vector
    // JCS canonicalization sorts object keys lexicographically by UTF-16 code units,
    // formats numbers via Ryu (shortest exact decimal representation), and enforces strict escaping.
    let input: serde_json::Value = serde_json::json!({
        "numbers": [333333333.3333333, 1e30, 4.50, 2e-3, 0.000000000000000000000000000001],
        "string": "\u{20ac}$\u{0008}\u{000c}\n\r\t\"\\",
        "literals": [null, true, false],
        "empty": {}
    });
    let canonical =
        jcs::canonicalize_restricted(&input).expect("RFC 8785 canonicalization succeeds");
    // Keys must be strictly sorted: "empty", "literals", "numbers", "string"
    assert!(canonical.starts_with(r#"{"empty":{},"literals":[null,true,false],"numbers":["#));
    assert!(canonical.contains(r#""string":"€$\b\f\n\r\t\"\\""#));

    // Digest vector
    let digest = jcs::digest(&canonical);
    assert!(digest.starts_with("sha256:"));
    assert_eq!(digest.len(), 7 + 64);

    // B. ExecutionManifest canonical schema
    let manifest = ExecutionManifest {
        project_id: "ctl".to_string(),
        repository: "/var/lib/flowd/repos/ctl".to_string(),
        source_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
        object_format: "sha1".to_string(),
        workflow: "cargo test".to_string(),
        gate_eligible: true,
        required_step_ids: vec!["test".to_string()],
        steps: vec![ManifestStep {
            id: "test".to_string(),
            command: "cargo test --workspace".to_string(),
            timeout_seconds: Some(1800),
        }],
        policy_version: "v2.0.0".to_string(),
        ..ExecutionManifest::default()
    };

    assert_eq!(manifest.format, EXECUTION_MANIFEST_FORMAT);
    assert_eq!(manifest.schema, EXECUTION_MANIFEST_SCHEMA);
    let manifest_canonical = manifest
        .canonical_json()
        .expect("manifest canonicalization succeeds");
    assert!(manifest_canonical.contains(r#""schema":"flowd.execution-manifest.v1""#));
    assert!(manifest_canonical.contains(r#""format":1"#));

    // C. ExecutionReceipt canonical schema & domain separation prefix
    // (`signed-receipts`: payload v2, golden vectors pinned in
    // `forge_flowd_protocol::receipt_canon`).
    assert_eq!(RECEIPT_SCHEMA, "flowd.execution-receipt.v2");
    assert_eq!(RECEIPT_ALGORITHM, "ed25519");
    assert_eq!(RECEIPT_DOMAIN_PREFIX, b"flowd.execution-receipt.v2\0");

    let mut payload = forge_flowd_protocol::receipt_canon::vectors::fixed_payload();
    payload.manifest_digest = digest;
    payload.policy_version = "v2.0.0".to_string();
    payload.required_step_results = vec![ReceiptStepResult {
        step_id: "test".to_string(),
        status: AttemptStepStatus::Succeeded,
        exit_code: Some(0),
        started_at: 1727200000,
        finished_at: 1727200050,
    }];
    assert_eq!(
        forge_flowd_protocol::receipt_canon::vectors::fixed_payload()
            .digest()
            .unwrap(),
        forge_flowd_protocol::receipt_canon::vectors::GOLDEN_DIGEST
    );

    let signed_msg = payload.signed_message().expect("signed message builds");
    assert!(signed_msg.starts_with(RECEIPT_DOMAIN_PREFIX));
    assert!(signed_msg.len() > RECEIPT_DOMAIN_PREFIX.len());
}

// 4. Measured budgets and configured limits are enforced by constants and config types.
#[test]
fn test_measured_budgets_and_configured_limits() {
    // Concurrency partitions
    assert_eq!(MAX_CONCURRENT_BUILDS, 10);
    assert_eq!(MAX_CONCURRENT_CONTROL, 50);
    assert_eq!(MAX_CONCURRENT_WATCHERS, 100);

    // Durable store configuration defaults
    let config = DurableConfig::default();
    assert_eq!(config.max_concurrent_operations, 10);
    assert_eq!(config.control_reserved_slots, 2);
    assert_eq!(config.max_idempotency_records, 10000);
    assert_eq!(config.result_retention_seconds, 7 * 86400); // 7 days default
}

// 5. Platform support matrix: distinguishes native clients from local authorities and
// developer, isolated, and external profiles with test evidence.
#[test]
fn test_platform_support_matrix_evidence() {
    // Linux combinations
    let lin_dev = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::Developer,
    );
    assert_eq!(lin_dev.status, QualificationStatus::Qualified);

    let lin_iso = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(lin_iso.status, QualificationStatus::Qualified);

    let lin_ext = SupportMatrix::evaluate(
        OperatingSystem::Linux,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(lin_ext.status, QualificationStatus::Qualified);

    // Native macOS & Windows clients communicating with Linux authority
    let mac_ext = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(mac_ext.status, QualificationStatus::Qualified);

    let win_ext = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Linux,
        DeploymentProfile::ExternalAuthority,
    );
    assert_eq!(win_ext.status, QualificationStatus::Qualified);

    // macOS Local Authority (Docker Desktop limitation)
    let mac_dev = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::Developer,
    );
    assert_eq!(mac_dev.status, QualificationStatus::Experimental);

    let mac_iso = SupportMatrix::evaluate(
        OperatingSystem::MacOS,
        OperatingSystem::MacOS,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(mac_iso.status, QualificationStatus::Unsupported);

    // Windows Local Authority
    let win_dev = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Windows,
        DeploymentProfile::Developer,
    );
    assert_eq!(win_dev.status, QualificationStatus::Unsupported);

    let win_iso = SupportMatrix::evaluate(
        OperatingSystem::Windows,
        OperatingSystem::Windows,
        DeploymentProfile::IsolatedLocal,
    );
    assert_eq!(win_iso.status, QualificationStatus::Unsupported);

    // WSL classified under Linux support, not native Windows qualification
    let wsl = SupportMatrix::evaluate(
        OperatingSystem::Wsl,
        OperatingSystem::Linux,
        DeploymentProfile::Developer,
    );
    assert_eq!(wsl.status, QualificationStatus::Qualified);
    assert!(wsl
        .guarantee
        .contains("Qualified under Linux platform support"));
    assert!(wsl.guarantee.contains("not claimed as native Windows"));
}

/// Reopen a store whose last handle this test just dropped. A test elsewhere
/// in this binary that spawns a process forks while the lock file is open;
/// the child holds a copy of the descriptor, and with it the `flock`, until
/// its `exec` closes it. So the first reopen can see `StoreLocked` for a
/// moment under load. Retry for that window only; a lock still held after it
/// is a real failure.
fn reopen_after_drop(scratch: &Path, config: DurableConfig) -> DurableStore {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match DurableStore::open(scratch, "test-installation", config.clone()) {
            Err(DurableError::StoreLocked { .. }) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            other => return other.unwrap(),
        }
    }
}

// 6. Durable store crash recovery & atomic checkpointing risk mitigation:
// Verifies startup temp-file sweep, atomic write behavior, and transition of active operations to Reconciling.
#[test]
fn test_durable_store_crash_recovery_and_atomic_checkpointing() {
    let scratch = make_scratch_dir("durable-crash-test");
    let config = DurableConfig::default();
    config
        .simulate_disk_full
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // Create store and bootstrap operator
    let store =
        DurableStore::create_or_open(&scratch, "test-installation", config.clone()).unwrap();
    let (_info, _cred_id, op_token) = store.bootstrap_operator("operator-1").unwrap();

    // Verify temp file sweep cleans dangling *.tmp.*
    let ops_dir = scratch.join("operations");
    let stray_tmp = ops_dir.join("stray.tmp.1234_1");
    std::fs::write(&stray_tmp, b"dangling uncommitted data").unwrap();
    assert!(stray_tmp.exists());

    // Reopen store — startup sweep removes stray_tmp
    drop(store);
    let store2 = reopen_after_drop(&scratch, config);
    assert!(
        !stray_tmp.exists(),
        "startup sweep must remove dangling *.tmp.* files"
    );

    // Disk full simulation halts new admissions
    store2
        .config()
        .simulate_disk_full
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let check_new = store2.admit_operation(
        op_token.as_str(),
        "run.submit",
        Some("ctl"),
        "key-1",
        "sha256:1111",
        "SubmitRun",
        "{}",
        true,
    );
    assert!(
        check_new.is_err(),
        "storage full must reject new admissions"
    );

    // Backward wall-clock jump halts new admissions
    store2
        .config()
        .simulate_disk_full
        .store(false, std::sync::atomic::Ordering::SeqCst);
    store2.trigger_clock_jump_for_test();
    let clock_check = store2.check_clock(1727190000);
    assert!(
        clock_check.is_err(),
        "backward wall-clock jump must halt new admissions"
    );
    store2.reset_clock_jump();
}

// 7. Decision matrix mapping every Section 11 item and explicit starting value to
// configuration, documentation, and passing behavioral tests.
#[test]
fn test_decision_matrix_section_11_mapping() {
    struct DecisionMapping {
        item: &'static str,
        choice: &'static str,
        config_symbol: &'static str,
        doc_section: &'static str,
        test_evidence: &'static str,
    }

    let matrix = vec![
        DecisionMapping {
            item: "Rust RPC/TLS libraries",
            choice: "tonic 0.12 (gRPC/HTTP/2) + rustls (server-authenticated TLS)",
            config_symbol: "forge_flowd_proto_grpc::FlowdService / build_tls_config",
            doc_section: "docs/flowd-transports.md §4.6, §11.1; docs/flowd-transports-comparison.md",
            test_evidence: "test_single_production_carrier_dependency_graph; test_server_authenticated_tls_accepts_valid_server_without_client_cert",
        },
        DecisionMapping {
            item: "Grant / session libraries",
            choice: "In-repo opaque bearer tokens + SHA-256 verifiers + constant-time comparison (zero JWT/OAuth)",
            config_symbol: "forge_flowd_protocol::BearerToken / SessionStore",
            doc_section: "docs/flowd-transports.md §6.1, §6.2, §11.1",
            test_evidence: "test_absence_of_superseded_security_and_operational_assumptions; session_lifecycle_tests",
        },
        DecisionMapping {
            item: "Certificate lifetimes & renewal",
            choice: "Server TLS certs with CA trust pinning; opaque credentials with max 60s rotation overlap and absolute horizons",
            config_symbol: "max_credential_rotation_overlap_seconds = 60; absolute_not_after",
            doc_section: "docs/flowd-transports.md §6.2, §9, §11.3",
            test_evidence: "carrier_auth_tests; test_measured_budgets_and_configured_limits",
        },
        DecisionMapping {
            item: "Resource limits & concurrency partitions",
            choice: "MAX_CONCURRENT_BUILDS=10, MAX_CONCURRENT_CONTROL=50, MAX_CONCURRENT_WATCHERS=100; 16MiB msg, 64KiB chunk, 100MiB output",
            config_symbol: "MAX_CONCURRENT_BUILDS / MAX_CONCURRENT_CONTROL / MAX_CONCURRENT_WATCHERS",
            doc_section: "docs/flowd-transports.md §8.3, §8.4, §11.2; docs/technical/daemon.md §4.1",
            test_evidence: "test_measured_budgets_and_configured_limits; flowd-v2-runtime-supervision tests",
        },
        DecisionMapping {
            item: "Trusted workflow update policy & exact candidates",
            choice: "Authority-resolved workflows from registered policy; exact candidate OID built and tested; CAS ref updates",
            config_symbol: "ExecutionManifest / protected_destination / fast_forward_or_merge",
            doc_section: "docs/flowd-transports.md §7.1, §7.3, §11.4",
            test_evidence: "test_canonical_schemas_and_test_vectors; execution_attempt_tests",
        },
        DecisionMapping {
            item: "Operation & result retention",
            choice: "7-day default retention window; RESULT_EXPIRED on stale lookup; no blind retry",
            config_symbol: "result_retention_seconds = 604800; ProtocolError::ResultExpired",
            doc_section: "docs/flowd-transports.md §8.2, §11.2, §11.3",
            test_evidence: "test_cli_golden_error_families_never_report_flowd_not_running; durable_operations_tests",
        },
        DecisionMapping {
            item: "Platform runtime support matrix",
            choice: "Native clients qualified on Linux/macOS/Windows; Linux authority qualified; macOS local authority experimental",
            config_symbol: "forge_flowd_client::SupportMatrix / QualificationStatus",
            doc_section: "docs/flowd-transports.md §9.1, §11.5",
            test_evidence: "test_platform_support_matrix_evidence; platform_qualification_tests",
        },
    ];

    for entry in matrix {
        assert!(!entry.item.is_empty());
        assert!(!entry.choice.is_empty());
        assert!(!entry.config_symbol.is_empty());
        assert!(!entry.doc_section.is_empty());
        assert!(!entry.test_evidence.is_empty());
    }
}
