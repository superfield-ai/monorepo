use super::*;
use crate::config::TrustConfig;
use forge_flowd_protocol::{
    AncestryRule, AttemptRecord, ExecutionManifest, ReceiptPayload, AttemptState, AttemptStatus, AttemptStep, CandidateBinding, ManifestStep,
    OperationId, RevokedKey, TrustedExecutor,
};

/// The fixed test seed every signature vector is produced with. A test
/// key only: it is checked into the repository.
const TEST_SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
/// RFC 8032 §7.1 test 1 public key for [`TEST_SEED`].
const TEST_PUBLIC_KEY_HEX: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
/// Golden signature over the golden payload's domain-separated message.
const GOLDEN_SIGNATURE_HEX: &str = "da59bbb5f7fca9b8e39e0ef8dff94988e04ef0f0393c8df0f9f2710c825e0822b133db92d1fdecce5c61a1db80a6ec843c6894e67eff1ff838178b8608ac5906";

fn test_key() -> ReceiptKey {
    ReceiptKey::from_seed(&TEST_SEED, "rk-0123456789abcdef", "installation-42").unwrap()
}

fn golden_payload() -> ReceiptPayload {
    forge_flowd_protocol::receipt_canon::vectors::fixed_payload()
}

/// The gate flow file `sample_project` pins and `sample_manifest` records.
fn sample_gate_flow() -> forge_flowd_protocol::GateFlowPin {
    forge_flowd_protocol::GateFlowPin {
        name: "ci".to_string(),
        path: ".forgectl/gate.yaml".to_string(),
        digest: format!("sha256:{}", "ab".repeat(32)),
    }
}

fn sample_project(key_id: &str, pk_hex: &str) -> RegisteredProject {
    RegisteredProject {
        project_id: "ctl".to_string(),
        repository: "/var/lib/flowd/repos/ctl".to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec!["refs/staging/*".to_string()],
        gate_flow: sample_gate_flow(),
        execution_profile: "ci-small".to_string(),
        image: "rust:1.80".to_string(),
        builder_image: "docker:cli".to_string(),
        builder_platform: "linux/amd64".to_string(),
        image_contexts: Vec::new(),
        secrets: Vec::new(),
        mounts: Vec::new(),
        network_rules: Vec::new(),
        allowed_parameters: Vec::new(),
        defaults: forge_flowd_protocol::ManifestDefaults {
            max_runtime_seconds: 3600,
            lease_seconds: 600,
            max_attempt_duration_seconds: 14400,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: "v1".to_string(),
        allow_submodules: false,
        trusted_executors: vec![TrustedExecutor {
            key_id: key_id.to_string(),
            public_key: pk_hex.to_string(),
            allowed_profiles: vec!["ci-small".to_string()],
        }],
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: Some(86400),
        ancestry_rule: Some(AncestryRule::FastForwardOrMerge),
        pinned_policy: None,
        application: None,
    }
}

const SOURCE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const TRUNK_OID: &str = "67a3e0b2e2d6b0a68da561a34d5cfad5f9215014";

fn sample_manifest() -> ExecutionManifest {
    ExecutionManifest {
        project_id: "ctl".to_string(),
        source_oid: SOURCE_OID.to_string(),
        object_format: "sha1".to_string(),
        gate_eligible: true,
        required_step_ids: vec!["build".to_string(), "test".to_string()],
        steps: vec![
            ManifestStep {
                id: "build".to_string(),
                command: "cargo build".to_string(),
                timeout_seconds: Some(600),
            },
            ManifestStep {
                id: "test".to_string(),
                command: "cargo test".to_string(),
                timeout_seconds: Some(1200),
            },
        ],
        execution_profile: "ci-small".to_string(),
        policy_version: "v1".to_string(),
        workflow: sample_gate_flow().name,
        flow_path: sample_gate_flow().path,
        flow_digest: sample_gate_flow().digest,
        candidate: Some(CandidateBinding {
            destination_ref: "refs/heads/main".to_string(),
            staging_ref: "refs/staging/x".to_string(),
            candidate_oid: SOURCE_OID.to_string(),
            object_format: "sha1".to_string(),
            verified_at: 80,
            destination_oid: Some(TRUNK_OID.to_string()),
        }),
        ..ExecutionManifest::default()
    }
}

/// A receipt that verifies: the golden payload with the manifest digest
/// and build provenance taken from [`sample_manifest`].
fn verifiable_receipt(key: &ReceiptKey, profile: InstallProfile) -> ExecutionReceipt {
    let manifest = sample_manifest();
    let mut payload = golden_payload();
    payload.key_id = key.key_id().to_string();
    payload.issuer = key.issuer().to_string();
    payload.manifest_digest = manifest.digest().unwrap();
    payload.build = None;
    payload.install_profile = profile;
    key.sign_payload(&payload, Some(manifest)).unwrap()
}

fn verify(receipt: &ExecutionReceipt, project: &RegisteredProject) -> Result<ReceiptVerdict, ReceiptVerificationError> {
    verify_receipt(receipt, project, SOURCE_OID, "sha1", Some(TRUNK_OID), 215, &TrustConfig::default())
}

#[test]
fn golden_signature_vector_is_pinned() {
    let key = test_key();
    assert_eq!(key.public_key_hex(), TEST_PUBLIC_KEY_HEX);
    let receipt = key.sign_payload(&golden_payload(), None).unwrap();
    assert_eq!(receipt.signature, GOLDEN_SIGNATURE_HEX, "signature drifted");
    assert_eq!(
        receipt.digest().unwrap(),
        forge_flowd_protocol::receipt_canon::vectors::GOLDEN_DIGEST
    );
    let pk = hex_decode(TEST_PUBLIC_KEY_HEX).unwrap();
    let sig = hex_decode(GOLDEN_SIGNATURE_HEX).unwrap();
    verify_strict(&pk, &receipt.signed_message().unwrap(), &sig).unwrap();
    // Receipt JSON round trip keeps the signature verifiable.
    let json = serde_json::to_string(&receipt).unwrap();
    let parsed: ExecutionReceipt = serde_json::from_str(&json).unwrap();
    verify_strict(&pk, &parsed.signed_message().unwrap(), &sig).unwrap();
}

#[test]
fn verify_strict_rejects_bad_lengths_and_wrong_messages() {
    let key = test_key();
    let msg = b"flowd.execution-receipt.v2\0{}";
    let sig = hex_decode(&key.sign_bytes(msg)).unwrap();
    verify_strict(key.public_key_bytes(), msg, &sig[..]).unwrap();
    assert!(verify_strict(&key.public_key_bytes()[..31], msg, &sig[..]).is_err());
    assert!(verify_strict(key.public_key_bytes(), msg, &sig[..63]).is_err());
    assert!(verify_strict(key.public_key_bytes(), b"other", &sig[..]).is_err());
}

#[test]
fn a_verifiable_receipt_passes_and_reports_its_profile() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let verdict = verify(&verifiable_receipt(&key, InstallProfile::Protected), &project).unwrap();
    assert!(verdict.satisfies_protected);
    assert_eq!(verdict.key_id, key.key_id());
    assert!(verdict.digest.starts_with("sha256:"));

    let dev = verify(&verifiable_receipt(&key, InstallProfile::Developer), &project).unwrap();
    assert!(!dev.satisfies_protected, "developer receipts verify but do not satisfy protected policy");
}

#[test]
fn tampering_with_any_bound_field_invalidates_the_signature() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);
    verify(&receipt, &project).unwrap();

    let other_id = OperationId::new();
    type Tamper = Box<dyn Fn(&mut ReceiptPayload)>;
    let tampers: Vec<(&str, Tamper)> = vec![
        ("issuer", Box::new(|p| p.issuer.push('x'))),
        ("project_id", Box::new(|p| p.project_id = "ctl".to_string() + "2")),
        ("source_oid", Box::new(|p| p.source_oid = "0000000000000000000000000000000000000000".to_string())),
        ("object_format", Box::new(|p| p.object_format = "sha256".to_string())),
        ("expected_trunk_oid", Box::new(|p| p.expected_trunk_oid.clear())),
        ("execution_id", Box::new(move |p| p.execution_id = other_id)),
        ("attempt_id", Box::new(move |p| p.attempt_id = other_id)),
        ("manifest_digest", Box::new(|p| p.manifest_digest.push('0'))),
        ("manifest_format", Box::new(|p| p.manifest_format = 7)),
        ("manifest_schema", Box::new(|p| p.manifest_schema.push('x'))),
        ("policy_version", Box::new(|p| p.policy_version = "v2".to_string())),
        ("step order", Box::new(|p| p.required_step_results.swap(0, 1))),
        ("step status", Box::new(|p| p.required_step_results[1].status = AttemptStepStatus::Failed)),
        ("step exit", Box::new(|p| p.required_step_results[0].exit_code = Some(1))),
        ("step time", Box::new(|p| p.required_step_results[0].finished_at += 1)),
        ("platform", Box::new(|p| p.platform = "linux/arm64".to_string())),
        ("execution_profile", Box::new(|p| p.execution_profile = "ci-large".to_string())),
        ("install_profile", Box::new(|p| p.install_profile = InstallProfile::Developer)),
        ("key_id", Box::new(|p| p.key_id = "rk-other".to_string())),
        ("created_at", Box::new(|p| p.created_at += 1)),
        ("started_at", Box::new(|p| p.started_at += 1)),
        ("finished_at", Box::new(|p| p.finished_at += 1)),
        ("outcome", Box::new(|p| p.outcome = "failed".to_string())),
        ("cleanup_confirmed", Box::new(|p| p.cleanup_confirmed = false)),
        ("canon_version", Box::new(|p| p.canon_version = 2)),
        ("build", Box::new(|p| p.build = golden_payload().build)),
    ];
    for (name, tamper) in tampers {
        let mut t = receipt.clone();
        tamper(&mut t.payload);
        if t.payload == receipt.payload {
            // The tamper is a no-op against this receipt (field already had
            // that value): nothing to assert for it.
            continue;
        }
        let err = verify(&t, &project).expect_err(name);
        // A tampered payload whose key id still resolves must fail *on the
        // signature*, before any semantic check accepts a forged field; a
        // changed key id fails as unknown.
        match name {
            "key_id" => assert!(matches!(err, ReceiptVerificationError::UntrustedExecutor(_)), "{name}: {err}"),
            "canon_version" => assert!(matches!(err, ReceiptVerificationError::UnsupportedCanonVersion(2)), "{name}: {err}"),
            _ => assert!(
                matches!(err, ReceiptVerificationError::InvalidSignature(_)),
                "{name}: expected InvalidSignature, got {err}"
            ),
        }
    }

    // The signature itself.
    let mut bad_sig = receipt.clone();
    bad_sig.signature = hex_encode(&[0xaa; 64]);
    assert!(matches!(verify(&bad_sig, &project), Err(ReceiptVerificationError::InvalidSignature(_))));

    // The accompanying manifest cannot be swapped under a valid signature.
    let mut swapped = receipt.clone();
    let mut m = swapped.manifest.take().unwrap();
    m.steps[1].command = "true".to_string();
    swapped.manifest = Some(m);
    assert!(matches!(
        verify(&swapped, &project),
        Err(ReceiptVerificationError::ManifestDigestMismatch { .. })
    ));
}

#[test]
fn unknown_and_revoked_keys_are_rejected_even_with_a_valid_signature() {
    let key = test_key();
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);

    // Trusted set names a different key id: the signature is valid under
    // the signer, yet the signer is not trusted for this project.
    let other = sample_project("rk-someone-else", &key.public_key_hex());
    assert!(matches!(
        verify(&receipt, &other),
        Err(ReceiptVerificationError::UntrustedExecutor(_))
    ));

    // Same key id listed with another public key: the signature fails.
    let impostor = ReceiptKey::generate(key.key_id(), "elsewhere").unwrap();
    let wrong_pk = sample_project(key.key_id(), &impostor.public_key_hex());
    assert!(matches!(
        verify(&receipt, &wrong_pk),
        Err(ReceiptVerificationError::InvalidSignature(_))
    ));

    // Empty trusted set: nothing verifies.
    let mut none = sample_project(key.key_id(), &key.public_key_hex());
    none.trusted_executors.clear();
    assert!(matches!(verify(&receipt, &none), Err(ReceiptVerificationError::UntrustedExecutor(_))));

    // Revoked.
    let mut revoked = sample_project(key.key_id(), &key.public_key_hex());
    revoked.revoked_keys.push(RevokedKey {
        key_id: key.key_id().to_string(),
        revoked_at: 200,
        reason: "emergency key rotation".to_string(),
    });
    assert!(matches!(verify(&receipt, &revoked), Err(ReceiptVerificationError::KeyRevoked { .. })));
}

#[test]
fn policy_bindings_are_checked_against_the_current_project() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);

    assert!(matches!(
        verify_receipt(&receipt, &project, SOURCE_OID, "sha1", Some(TRUNK_OID), 210 + 90000, &TrustConfig::default()),
        Err(ReceiptVerificationError::StaleReceipt { .. })
    ));
    assert!(matches!(
        verify_receipt(&receipt, &project, SOURCE_OID, "sha1", Some("0000000000000000000000000000000000000000"), 215, &TrustConfig::default()),
        Err(ReceiptVerificationError::TrunkMismatch { .. })
    ));
    // A gate that does not know the trunk yet, or a receipt that bound none,
    // skips the trunk comparison (the merge CAS still checks the live ref).
    verify_receipt(&receipt, &project, SOURCE_OID, "sha1", None, 215, &TrustConfig::default()).unwrap();
    assert!(matches!(
        verify_receipt(&receipt, &project, "0000000000000000000000000000000000000000", "sha1", None, 215, &TrustConfig::default()),
        Err(ReceiptVerificationError::SourceMismatch { .. })
    ));

    let mut v2 = project.clone();
    v2.policy_version = "v2".to_string();
    assert!(matches!(verify(&receipt, &v2), Err(ReceiptVerificationError::PolicyVersionMismatch { .. })));

    // Defeat runs for the gate flow binding: each comparison, removed, would
    // let one of these through.
    let mut other_path = project.clone();
    other_path.gate_flow.path = "ci/other.yaml".to_string();
    assert!(matches!(
        verify(&receipt, &other_path),
        Err(ReceiptVerificationError::FlowPathMismatch { .. })
    ));

    let mut other_digest = project.clone();
    other_digest.gate_flow.digest = format!("sha256:{}", "cd".repeat(32));
    assert!(matches!(
        verify(&receipt, &other_digest),
        Err(ReceiptVerificationError::FlowDigestMismatch { .. })
    ));

    let mut non_gate = receipt.clone();
    let mut m = non_gate.manifest.take().unwrap();
    m.gate_eligible = false;
    non_gate.manifest = Some(m);
    assert!(matches!(verify(&non_gate, &project), Err(ReceiptVerificationError::NotGateEligible)));

    let mut v1_schema = receipt.clone();
    v1_schema.payload.schema = "flowd.execution-receipt.v1".to_string();
    assert!(matches!(verify(&v1_schema, &project), Err(ReceiptVerificationError::UnsupportedSchema(_))));
}

#[test]
fn developer_receipts_cannot_satisfy_a_protected_gate() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let dev = verifiable_receipt(&key, InstallProfile::Developer);
    let prot = verifiable_receipt(&key, InstallProfile::Protected);
    let gate = |r: &ExecutionReceipt, g: InstallProfile| {
        verify_receipt_for_gate(r, &project, SOURCE_OID, "sha1", Some(TRUNK_OID), 215, g, &TrustConfig::default())
    };
    assert!(matches!(
        gate(&dev, InstallProfile::Protected),
        Err(ReceiptVerificationError::InstallProfileNotProtected(p)) if p == "developer"
    ));
    assert!(gate(&dev, InstallProfile::Developer).is_ok());
    assert!(gate(&prot, InstallProfile::Protected).unwrap().satisfies_protected);
    assert!(gate(&prot, InstallProfile::Developer).is_ok());
}

fn record_in(state: AttemptState, status: AttemptStatus) -> AttemptRecord {
    let id = OperationId::new();
    let manifest = sample_manifest();
    AttemptRecord {
        execution_id: id,
        preparation_operation_id: id,
        session_id: "s".to_string(),
        project_id: "ctl".to_string(),
        status,
        intent_digest: String::new(),
        manifest_digest: manifest.digest().unwrap(),
        manifest,
        workspace: String::new(),
        slot: 1,
        steps: vec![
            AttemptStep {
                step_id: "build".to_string(),
                command: "cargo build".to_string(),
                status: AttemptStepStatus::Succeeded,
                exit_code: Some(0),
                started_at: Some(100),
                finished_at: Some(150),
                failed_command: None,
                operation_id: None,
            },
            AttemptStep {
                step_id: "test".to_string(),
                command: "cargo test".to_string(),
                status: AttemptStepStatus::Succeeded,
                exit_code: Some(0),
                started_at: Some(151),
                finished_at: Some(200),
                failed_command: None,
                operation_id: None,
            },
        ],
        created_at: 90,
        updated_at: 205,
        started_at: Some(90),
        finished_at: Some(205),
        failure_reason: None,
        lease_until: None,
        absolute_deadline: None,
        active_watchdog_id: None,
        output_bytes: 0,
        degraded: false,
        receipt: None,
        profile: InstallProfile::Protected,
        execution_profile: "ci-small".to_string(),
        stop_cause: None,
        lifecycle: Some(state),
        lifecycle_history: Vec::new(),
        runtime_name: None,
        step_runs: Vec::new(),
        selection: None,
    }
}

#[test]
fn only_a_succeeded_attempt_with_confirmed_cleanup_gets_a_receipt() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    for (state, status) in [
        (AttemptState::Finalizing, AttemptStatus::Finalizing),
        (AttemptState::Running { step: 1 }, AttemptStatus::RunningStep),
        (AttemptState::Failed, AttemptStatus::Failed),
        (AttemptState::Unknown, AttemptStatus::Unknown),
        (AttemptState::Cancelled, AttemptStatus::Cancelled),
    ] {
        let err = key.sign_attempt(&record_in(state, status), 210, true).unwrap_err();
        assert!(err.contains("refusing to sign"), "{state}: {err}");
    }
    let succeeded = record_in(AttemptState::Succeeded, AttemptStatus::Succeeded);
    let err = key.sign_attempt(&succeeded, 210, false).unwrap_err();
    assert!(err.contains("cleanup is not confirmed"), "{err}");

    let receipt = key.sign_attempt(&succeeded, 210, true).unwrap();
    let p = &receipt.payload;
    assert_eq!(p.expected_trunk_oid, TRUNK_OID);
    assert_eq!(p.install_profile, InstallProfile::Protected);
    assert_eq!(p.execution_profile, "ci-small");
    assert_eq!(p.manifest_format, succeeded.manifest.format);
    assert_eq!(p.attempt_id, succeeded.execution_id);
    assert_eq!(p.required_step_results.len(), 2);
    assert!(verify(&receipt, &project).unwrap().satisfies_protected);
    // Steps of two different attempts cannot be stitched: a receipt is one
    // attempt's whole ordered sequence under one attempt id.
    let other = key.sign_attempt(&record_in(AttemptState::Succeeded, AttemptStatus::Succeeded), 210, true).unwrap();
    let mut stitched = receipt.clone();
    stitched.payload.required_step_results[1] = other.payload.required_step_results[1].clone();
    stitched.payload.required_step_results[1].finished_at += 1;
    assert!(matches!(verify(&stitched, &project), Err(ReceiptVerificationError::InvalidSignature(_))));
}

#[test]
fn key_is_generated_on_first_use_with_private_permissions_and_reloaded() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("custody").join(RECEIPT_KEY_FILE);
    let (key, created) = ReceiptKey::load_or_generate(&path, None, "installation-42").unwrap();
    assert!(created);
    assert!(key.key_id().starts_with("rk-"));
    assert_eq!(key.key_id(), derive_key_id(key.public_key_bytes()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let (again, created) = ReceiptKey::load_or_generate(&path, None, "installation-42").unwrap();
    assert!(!created);
    assert_eq!(again.public_key_hex(), key.public_key_hex());
    assert_eq!(again.key_id(), key.key_id());
    let (named, _) = ReceiptKey::load_or_generate(&path, Some("rk-named"), "installation-42").unwrap();
    assert_eq!(named.key_id(), "rk-named");

    let config = temp.path().join("etc").join("config.yaml");
    assert_eq!(
        default_key_path(InstallProfile::Protected, &config),
        temp.path().join("etc").join(RECEIPT_KEY_FILE)
    );
    assert!(default_key_path(InstallProfile::Developer, &config).ends_with(Path::new("flowd").join(RECEIPT_KEY_FILE)));
}

#[test]
fn key_distinctness_enforcement() {
    let temp = tempfile::tempdir().unwrap();
    let rk = temp.path().join("receipt.key");
    let tls = temp.path().join("tls.key");
    let ssh = temp.path().join("id_ed25519");
    let node = temp.path().join("node_key");

    std::fs::write(&rk, "key-material-1").unwrap();
    std::fs::write(&tls, "key-material-2").unwrap();
    std::fs::write(&ssh, "key-material-1").unwrap(); // Duplicate!
    std::fs::write(&node, "key-material-3").unwrap();

    assert!(check_key_distinctness(Some(&rk), None, Some(&tls), None, Some(&node)).is_ok());
    assert!(check_key_distinctness(Some(&rk), None, Some(&rk), None, None).is_err());
    assert!(check_key_distinctness(Some(&rk), None, None, Some(&ssh), None).is_err());
    assert!(check_key_distinctness(Some(&rk), None, None, None, Some(&rk)).is_err());
}

/// The trunk-pinned policy matching `sample_project`'s registered gate.
fn pinned_policy() -> forge_flowd_protocol::policy_pin::PinnedPolicy {
    forge_flowd_protocol::policy_pin::PinnedPolicy {
        trunk_ref: "main".to_string(),
        trunk_oid: TRUNK_OID.to_string(),
        object_format: "sha1".to_string(),
        gate_flow: sample_gate_flow(),
        image: "rust:1.80".to_string(),
        execution_profile: "ci-small".to_string(),
        network_rules: Vec::new(),
        secrets: Vec::new(),
        policy_version: "v1".to_string(),
    }
}

fn pinned_manifest() -> ExecutionManifest {
    let policy = pinned_policy();
    ExecutionManifest {
        policy_revision: policy.revision().unwrap(),
        image: policy.image.clone(),
        ..sample_manifest()
    }
}

fn receipt_for(key: &ReceiptKey, manifest: ExecutionManifest) -> ExecutionReceipt {
    let mut payload = golden_payload();
    payload.key_id = key.key_id().to_string();
    payload.issuer = key.issuer().to_string();
    payload.manifest_digest = manifest.digest().unwrap();
    payload.build = None;
    key.sign_payload(&payload, Some(manifest)).unwrap()
}

#[test]
fn receipt_manifest_is_checked_against_the_pinned_merge_policy() {
    let key = test_key();
    let mut project = sample_project(key.key_id(), &key.public_key_hex());
    project.pinned_policy = Some(pinned_policy());
    verify(&receipt_for(&key, pinned_manifest()), &project).expect("faithful manifest verifies");

    // A manifest resolved without the pinned revision is refused.
    let unpinned = receipt_for(&key, sample_manifest());
    assert!(matches!(
        verify(&unpinned, &project),
        Err(ReceiptVerificationError::PolicyPin(
            forge_flowd_protocol::policy_pin::PolicyPinError::RevisionMismatch { .. }
        ))
    ));

    // Trunk moved since the manifest was resolved: stale revision refused.
    let mut moved = project.clone();
    moved.pinned_policy.as_mut().unwrap().trunk_oid = "1".repeat(40);
    assert!(matches!(
        verify(&receipt_for(&key, pinned_manifest()), &moved),
        Err(ReceiptVerificationError::PolicyPin(_))
    ));

    // Image drift is refused.
    let mut drift = pinned_manifest();
    drift.image = "evil:latest".to_string();
    assert!(matches!(
        verify(&receipt_for(&key, drift), &project),
        Err(ReceiptVerificationError::PolicyPin(_))
    ));
}

/// The pinned policy binds the manifest to the gate flow file by path and
/// digest: a manifest that read another file, or an edited one, is refused by
/// the policy even when the registered project's own pin is not consulted.
#[test]
fn pinned_policy_refuses_a_manifest_that_read_another_gate_flow_file() {
    let key = test_key();
    let mut project = sample_project(key.key_id(), &key.public_key_hex());
    project.pinned_policy = Some(pinned_policy());

    let mut other_digest = pinned_manifest();
    other_digest.flow_digest = format!("sha256:{}", "cd".repeat(32));
    // Not the pinned policy's: the project-level comparison refuses it first.
    assert!(matches!(
        verify(&receipt_for(&key, other_digest), &project),
        Err(ReceiptVerificationError::FlowDigestMismatch { .. })
    ));

    // Project and policy agree with each other, and disagree with the manifest.
    let mut repinned = project.clone();
    repinned.gate_flow.digest = format!("sha256:{}", "cd".repeat(32));
    repinned.pinned_policy.as_mut().unwrap().gate_flow.digest = repinned.gate_flow.digest.clone();
    assert!(matches!(
        verify(&receipt_for(&key, pinned_manifest()), &repinned),
        Err(ReceiptVerificationError::FlowDigestMismatch { .. })
    ));

    // The policy's pin differs from the project's: the policy refuses.
    let mut skewed = project.clone();
    skewed.pinned_policy.as_mut().unwrap().gate_flow.path = "ci/other.yaml".to_string();
    assert!(matches!(
        verify(&receipt_for(&key, pinned_manifest()), &skewed),
        Err(ReceiptVerificationError::PolicyPin(
            forge_flowd_protocol::policy_pin::PolicyPinError::RevisionMismatch { .. }
                | forge_flowd_protocol::policy_pin::PolicyPinError::FlowPathMismatch { .. }
        ))
    ));
}

#[test]
fn sign_ci_manifest_signs_the_given_manifests_own_digest() {
    let key = test_key();
    let manifest = pinned_manifest();
    let claim = CiStepClaim {
        project_id: &manifest.project_id,
        source_oid: &manifest.source_oid,
        step_id: &manifest.steps[0].id,
        execution_profile: &manifest.execution_profile,
        policy_version: &manifest.policy_version,
        started_at: 1,
        finished_at: 2,
    };
    let receipt =
        sign_ci_manifest(&key, manifest.clone(), &claim, true, true, 3).unwrap();
    assert_eq!(receipt.payload.manifest_digest, manifest.digest().unwrap());
    assert_eq!(receipt.manifest.as_ref(), Some(&manifest));
    let project = sample_project(key.key_id(), &key.public_key_hex());
    verify(&receipt, &project).ok();
    // The signature checks out against the key and the payload.
    let msg = receipt.signed_message().unwrap();
    let sig = hex_decode_for_test(&receipt.signature);
    ring::signature::UnparsedPublicKey::new(
        &ring::signature::ED25519,
        hex_decode_for_test(&key.public_key_hex()),
    )
    .verify(&msg, &sig)
    .unwrap();
    // A step the manifest lacks, or a failed step, is refused.
    let other = CiStepClaim {
        step_id: "not-a-step",
        ..claim.clone()
    };
    assert!(sign_ci_manifest(&key, manifest.clone(), &other, true, true, 3).is_err());
    assert!(sign_ci_manifest(&key, manifest.clone(), &claim, false, true, 3).is_err());
}

fn hex_decode_for_test(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// `trust-rotation-wiring`: the retired-key cases through
/// `verify_receipt_for_gate`. The golden receipt is created at 210.
fn gate_with_trust(
    receipt: &ExecutionReceipt,
    project: &RegisteredProject,
    trust: &TrustConfig,
) -> Result<ReceiptVerdict, ReceiptVerificationError> {
    verify_receipt_for_gate(
        receipt,
        project,
        SOURCE_OID,
        "sha1",
        Some(TRUNK_OID),
        215,
        InstallProfile::Protected,
        trust,
    )
}

fn retired_trust(key_id: &str, retired_at: u64, policy: bool) -> TrustConfig {
    TrustConfig {
        retired_receipt_keys: vec![crate::config::RetiredReceiptKey {
            key_id: key_id.to_string(),
            retired_at,
        }],
        historical_receipts: policy.then(|| crate::config::HistoricalReceiptPolicy {
            reason: "audit of pre-rotation merges".to_string(),
        }),
        ..TrustConfig::default()
    }
}

#[test]
fn retired_key_without_a_historical_policy_is_refused() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);
    let created = receipt.payload.created_at;
    let trust = retired_trust(key.key_id(), created + 1000, false);
    assert!(matches!(
        gate_with_trust(&receipt, &project, &trust),
        Err(ReceiptVerificationError::KeyRetired { .. })
    ));
}

#[test]
fn retired_key_with_policy_accepts_receipts_at_or_before_retirement() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);
    let created = receipt.payload.created_at;
    let before = retired_trust(key.key_id(), created + 1, true);
    assert!(gate_with_trust(&receipt, &project, &before).is_ok());
    let exactly = retired_trust(key.key_id(), created, true);
    assert!(gate_with_trust(&receipt, &project, &exactly).is_ok());
}

#[test]
fn retired_key_with_policy_refuses_receipts_after_retirement() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);
    let created = receipt.payload.created_at;
    let trust = retired_trust(key.key_id(), created - 1, true);
    assert!(matches!(
        gate_with_trust(&receipt, &project, &trust),
        Err(ReceiptVerificationError::KeyRetired { .. })
    ));
}

#[test]
fn key_not_listed_as_retired_is_unaffected_and_revoked_still_wins() {
    let key = test_key();
    let project = sample_project(key.key_id(), &key.public_key_hex());
    let receipt = verifiable_receipt(&key, InstallProfile::Protected);
    let other = retired_trust("rk-someone-else", 0, false);
    assert!(gate_with_trust(&receipt, &project, &other).is_ok());

    // A revoked key is never accepted, even under the historical policy.
    let mut revoked = project.clone();
    revoked.revoked_keys.push(RevokedKey {
        key_id: key.key_id().to_string(),
        revoked_at: 200,
        reason: "emergency key rotation".to_string(),
    });
    let policy = retired_trust(key.key_id(), u64::MAX, true);
    assert!(matches!(
        gate_with_trust(&receipt, &revoked, &policy),
        Err(ReceiptVerificationError::KeyRevoked { .. })
    ));
}

/// `forge-ci-drops-flowd-server-link`: the key type forge-ci signs with is the
/// one flowd verifies against, not a lookalike.
#[test]
fn the_flowd_key_type_is_the_forge_core_key_type() {
    let key: forge_core::receipt_key::ReceiptKey = test_key();
    let _same: ReceiptKey = key.clone();
    assert_eq!(key.public_key_hex(), TEST_PUBLIC_KEY_HEX);
}
