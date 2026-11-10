use super::*;
use crate::{ExecutionManifest, ManifestParseError};

pub(crate) fn policy() -> PinnedPolicy {
    PinnedPolicy {
        trunk_ref: "main".to_string(),
        trunk_oid: "67a3e0b2e2d6b0a68da561a34d5cfad5f9215014".to_string(),
        object_format: "sha1".to_string(),
        gate_flow: GateFlowPin {
            name: "gate".to_string(),
            path: ".forgectl/gate.yaml".to_string(),
            digest: format!("sha256:{}", "ab".repeat(32)),
        },
        image: "rust:1.80".to_string(),
        execution_profile: "ci-small".to_string(),
        network_rules: vec![],
        secrets: vec![SecretReference {
            name: "registry-token".to_string(),
            version_id: Some("v7".to_string()),
        }],
        policy_version: "v1".to_string(),
    }
}

/// The manifest a faithful resolver builds from [`policy`].
pub(crate) fn manifest_for(p: &PinnedPolicy) -> ExecutionManifest {
    ExecutionManifest {
        project_id: "ctl".to_string(),
        repository: "/srv/git/ctl.git".to_string(),
        source_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
        object_format: p.object_format.clone(),
        workflow: p.gate_flow.name.clone(),
        required_step_ids: vec!["build".to_string(), "test".to_string()],
        steps: vec![
            ManifestStep {
                id: "build".to_string(),
                command: "cargo build --workspace".to_string(),
                timeout_seconds: None,
            },
            ManifestStep {
                id: "test".to_string(),
                command: "cargo test --workspace".to_string(),
                timeout_seconds: Some(900),
            },
        ],
        flow_path: p.gate_flow.path.clone(),
        flow_digest: p.gate_flow.digest.clone(),
        environment: p.secrets.clone(),
        network_rules: p.network_rules.clone(),
        execution_profile: p.execution_profile.clone(),
        policy_version: p.policy_version.clone(),
        policy_revision: p.revision().unwrap(),
        image: p.image.clone(),
        ..ExecutionManifest::default()
    }
}

const GOLDEN_POLICY_CANONICAL: &str = concat!(
    r#"{"execution_profile":"ci-small","gate_flow":{"digest":"sha256:"#,
    r#"abababababababababababababababababababababababababababababababab","#,
    r#""name":"gate","path":".forgectl/gate.yaml"},"image":"rust:1.80","network_rules":[],"#,
    r#""object_format":"sha1","policy_version":"v1","#,
    r#""secrets":[{"name":"registry-token","version_id":"v7"}],"#,
    r#""trunk_oid":"67a3e0b2e2d6b0a68da561a34d5cfad5f9215014","trunk_ref":"main"}"#,
);
const GOLDEN_POLICY_REVISION: &str =
    "sha256:6684a571ec30acc8e0079148292cf045e42a44b67e0d3bea11ca06a2f6690ed1";
const GOLDEN_MANIFEST_DIGEST: &str =
    "sha256:47272e72d4a699cfd30e1b44c1ce7aec5cd85d6bf55f088c7c2e75f420fc3ad6";

#[test]
fn golden_policy_and_manifest_digests_are_stable() {
    let p = policy();
    assert_eq!(p.canonical_json().unwrap(), GOLDEN_POLICY_CANONICAL);
    assert_eq!(p.revision().unwrap(), GOLDEN_POLICY_REVISION);
    // Stable across runs and across clones.
    assert_eq!(p.clone().revision().unwrap(), GOLDEN_POLICY_REVISION);
    let m = manifest_for(&p);
    assert_eq!(m.digest().unwrap(), GOLDEN_MANIFEST_DIGEST);
    assert_eq!(manifest_for(&p).digest().unwrap(), GOLDEN_MANIFEST_DIGEST);
}

#[test]
fn manifest_records_every_pinned_input_in_its_bytes() {
    let canonical = manifest_for(&policy()).canonical_json().unwrap();
    for needle in [
        r#""source_oid":"4b825dc642cb6eb9a060e54bf8d69288fbee4904""#,
        r#""policy_revision":"sha256:"#,
        r#""steps":[{"command":"cargo build --workspace""#,
        r#""flow_path":".forgectl/gate.yaml""#,
        r#""flow_digest":"sha256:"#,
        r#""image":"rust:1.80""#,
        r#""execution_profile":"ci-small""#,
        r#""network_rules":[]"#,
        r#""version_id":"v7""#,
    ] {
        assert!(
            canonical.contains(needle),
            "missing {needle} in {canonical}"
        );
    }
}

#[test]
fn every_pinned_field_moves_the_revision() {
    let base = policy().revision().unwrap();
    type Mut = Box<dyn Fn(&mut PinnedPolicy)>;
    let muts: Vec<Mut> = vec![
        Box::new(|p| p.trunk_oid.push('0')),
        Box::new(|p| p.gate_flow.name.push('x')),
        Box::new(|p| p.gate_flow.path.push('x')),
        Box::new(|p| p.gate_flow.digest = format!("sha256:{}", "cd".repeat(32))),
        Box::new(|p| p.image.push('x')),
        Box::new(|p| p.execution_profile.push('x')),
        Box::new(|p| p.network_rules.push("egress".to_string())),
        Box::new(|p| p.secrets[0].version_id = Some("v8".to_string())),
        Box::new(|p| p.policy_version = "v2".to_string()),
    ];
    for (i, m) in muts.iter().enumerate() {
        let mut p = policy();
        m(&mut p);
        assert_ne!(
            p.revision().unwrap(),
            base,
            "mutation {i} did not move revision"
        );
    }
}

#[test]
fn faithful_manifest_passes() {
    let p = policy();
    p.check_manifest(&manifest_for(&p)).unwrap();
}

#[test]
fn manifest_read_from_another_flow_file_or_digest_is_refused() {
    let p = policy();
    let mut moved = manifest_for(&p);
    moved.flow_path = "ci/other.yaml".to_string();
    assert!(matches!(
        p.check_manifest(&moved),
        Err(PolicyPinError::FlowPathMismatch { .. })
    ));
    let mut edited = manifest_for(&p);
    edited.flow_digest = format!("sha256:{}", "cd".repeat(32));
    assert!(matches!(
        p.check_manifest(&edited),
        Err(PolicyPinError::FlowDigestMismatch { .. })
    ));
    let mut unrecorded = manifest_for(&p);
    unrecorded.flow_digest.clear();
    assert!(matches!(
        p.check_manifest(&unrecorded),
        Err(PolicyPinError::FlowDigestMismatch { .. })
    ));
}

#[test]
fn manifest_whose_steps_disagree_with_its_required_ids_is_refused() {
    let p = policy();
    let mut extra = manifest_for(&p);
    extra.steps.push(ManifestStep {
        id: "extra".to_string(),
        command: "true".to_string(),
        timeout_seconds: None,
    });
    assert!(matches!(
        p.check_manifest(&extra),
        Err(PolicyPinError::StepSequence { .. })
    ));
    let mut swapped = manifest_for(&p);
    swapped.steps.swap(0, 1);
    assert!(matches!(
        p.check_manifest(&swapped),
        Err(PolicyPinError::StepSequence { .. })
    ));
}

#[test]
fn manifest_from_another_policy_revision_is_refused() {
    let p = policy();
    let mut moved = p.clone();
    moved.trunk_oid = "1111111111111111111111111111111111111111".to_string();
    // A manifest resolved when trunk was elsewhere is stale.
    let m = manifest_for(&moved);
    assert!(matches!(
        p.check_manifest(&m),
        Err(PolicyPinError::RevisionMismatch { .. })
    ));
    let mut unpinned = manifest_for(&p);
    unpinned.policy_revision.clear();
    assert!(matches!(
        p.check_manifest(&unpinned),
        Err(PolicyPinError::RevisionMismatch { .. })
    ));
}

#[test]
fn image_profile_network_and_secret_drift_is_refused() {
    let p = policy();
    type Mutation = Box<dyn Fn(&mut ExecutionManifest)>;
    let cases: Vec<(&str, Mutation)> = vec![
        ("image", Box::new(|m| m.image = "evil:latest".to_string())),
        (
            "execution_profile",
            Box::new(|m| m.execution_profile = "ci-privileged".to_string()),
        ),
        (
            "network_rules",
            Box::new(|m| m.network_rules.push("egress".to_string())),
        ),
        (
            "environment",
            Box::new(|m| m.environment[0].version_id = Some("v6".to_string())),
        ),
    ];
    for (field, mutate) in cases {
        let mut m = manifest_for(&p);
        mutate(&mut m);
        match p.check_manifest(&m) {
            Err(PolicyPinError::FieldMismatch { field: f, .. }) => assert_eq!(f, field),
            other => panic!("{field}: {other:?}"),
        }
    }
    let mut m = manifest_for(&p);
    m.environment[0].version_id = None;
    assert_eq!(
        p.check_manifest(&m),
        Err(PolicyPinError::SecretVersionMissing(
            "registry-token".to_string()
        ))
    );
    let mut m = manifest_for(&p);
    m.gate_eligible = false;
    assert_eq!(p.check_manifest(&m), Err(PolicyPinError::NotGateEligible));
}

#[test]
fn parse_strict_round_trips_and_rejects_duplicate_and_unknown_fields() {
    let m = manifest_for(&policy());
    let canonical = m.canonical_json().unwrap();
    assert_eq!(ExecutionManifest::parse_strict(&canonical).unwrap(), m);
    let pretty = serde_json::to_string_pretty(&m).unwrap();
    assert_eq!(ExecutionManifest::parse_strict(&pretty).unwrap(), m);

    let dup = canonical.replacen(
        r#""image":"rust:1.80""#,
        r#""image":"evil","image":"rust:1.80""#,
        1,
    );
    assert!(matches!(
        ExecutionManifest::parse_strict(&dup),
        Err(ManifestParseError::Jcs(jcs::JcsError::DuplicateKey(_)))
    ));
    let dup_nested = canonical.replacen(
        r#""version_id":"v7""#,
        r#""version_id":"v1","version_id":"v7""#,
        1,
    );
    assert!(matches!(
        ExecutionManifest::parse_strict(&dup_nested),
        Err(ManifestParseError::Jcs(jcs::JcsError::DuplicateKey(_)))
    ));
    let unknown = canonical.replacen(
        r#"{"allowed_parameters""#,
        r#"{"admin":true,"allowed_parameters""#,
        1,
    );
    assert!(matches!(
        ExecutionManifest::parse_strict(&unknown),
        Err(ManifestParseError::Rejected(_))
    ));
    let unknown_secret = canonical.replacen(
        r#""version_id":"v7""#,
        r#""version_id":"v7","value":"hunter2""#,
        1,
    );
    assert!(matches!(
        ExecutionManifest::parse_strict(&unknown_secret),
        Err(ManifestParseError::Rejected(_))
    ));
}

#[test]
fn legacy_manifest_without_new_fields_keeps_its_bytes() {
    let legacy = ExecutionManifest::default();
    let canonical = legacy.canonical_json().unwrap();
    assert!(!canonical.contains("policy_revision"));
    assert!(!canonical.contains("flow_path"));
    assert!(!canonical.contains("flow_digest"));
    assert!(!canonical.contains("\"image\""));
    assert_eq!(ExecutionManifest::parse_strict(&canonical).unwrap(), legacy);
}
