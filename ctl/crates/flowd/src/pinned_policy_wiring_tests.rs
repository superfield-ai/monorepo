// `policy-pinned-manifest-wiring` tests. Included from `execution.rs`'s test
// module so they share the real harness. They drive the `pinned_policy`
// branches of `resolve_manifest` through `begin`. The steps come from the gate
// flow file the project pins; the pinned policy names the same file.

fn wiring_steps() -> Vec<ManifestStep> {
    vec![
        manifest_step("pinned-build", "test -f README.md"),
        manifest_step("pinned-test", "true"),
    ]
}

fn wiring_gate_flow() -> forge_flowd_protocol::GateFlowPin {
    let pairs: Vec<(String, String)> = wiring_steps()
        .into_iter()
        .map(|s| (s.id, s.command))
        .collect();
    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, &pairs).1
}

fn wiring_policy(trunk_oid: &str) -> forge_flowd_protocol::policy_pin::PinnedPolicy {
    forge_flowd_protocol::policy_pin::PinnedPolicy {
        trunk_ref: "main".to_string(),
        trunk_oid: trunk_oid.to_string(),
        object_format: "sha1".to_string(),
        gate_flow: wiring_gate_flow(),
        image: "pinned-image:7".to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        network_rules: Vec::new(),
        secrets: vec![forge_flowd_protocol::SecretReference {
            name: "TOKEN".to_string(),
            version_id: Some("ver-42".to_string()),
        }],
        policy_version: "1".to_string(),
    }
}

fn wiring_manifest(pinned: Option<forge_flowd_protocol::policy_pin::PinnedPolicy>) -> ExecutionManifest {
    let root = scratch_root("pinned-wiring");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut p = project("ctl", repo.to_str().unwrap(), wiring_steps());
    p.secrets = vec![forge_flowd_protocol::SecretSourceEntry {
        name: "TOKEN".to_string(),
        file: root.join("tok"),
    }];
    p.pinned_policy = pinned;
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    let manifest = h.engine.get_attempt(outcome.execution_id).unwrap().manifest;
    std::fs::remove_dir_all(&root).ok();
    manifest
}

#[test]
fn pinned_policy_stamps_the_flow_pin_revision_image_and_secret_version() {
    let policy = wiring_policy(&"a".repeat(40));
    let m = wiring_manifest(Some(policy.clone()));
    assert_eq!(
        m.steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["pinned-build", "pinned-test"]
    );
    assert_eq!(m.required_step_ids, vec!["pinned-build", "pinned-test"]);
    assert_eq!(m.flow_path, GATE_FLOW_PATH);
    assert_eq!(m.flow_digest, policy.gate_flow.digest);
    assert!(!m.policy_revision.is_empty());
    assert_eq!(m.policy_revision, policy.revision().unwrap());
    assert_eq!(m.image, "pinned-image:7");
    assert_eq!(m.environment.len(), 1);
    assert_eq!(m.environment[0].name, "TOKEN");
    assert_eq!(m.environment[0].version_id.as_deref(), Some("ver-42"));
    // The manifest passes the check receipt verification runs.
    policy.check_manifest(&m).unwrap();
}

#[test]
fn pinned_policy_revision_moves_with_the_trunk_object() {
    let a = wiring_manifest(Some(wiring_policy(&"a".repeat(40))));
    let b = wiring_manifest(Some(wiring_policy(&"b".repeat(40))));
    assert_ne!(a.policy_revision, b.policy_revision);
}

#[test]
fn without_a_pinned_policy_revision_image_and_versions_stay_empty() {
    let m = wiring_manifest(None);
    assert_eq!(m.policy_revision, "");
    assert_eq!(m.image, "");
    assert_eq!(m.steps.len(), 2);
    assert_eq!(m.steps[0].id, "pinned-build");
    assert_eq!(m.flow_digest, wiring_gate_flow().digest, "the flow pin does not need a pinned policy");
    assert_eq!(m.environment.len(), 1);
    assert_eq!(m.environment[0].version_id, None);
}
