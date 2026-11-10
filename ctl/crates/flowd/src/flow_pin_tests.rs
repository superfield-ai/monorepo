// `flowd-gate-steps-from-pinned-flow-file`: the gate's steps come from a flow
// file the operator pinned by path and digest, read from the expected trunk
// object. Included from `execution.rs`'s test module so these share the real
// attempt-engine harness, a real scratch git repository and real `begin` calls.

use forge_flowd_protocol::GateFlowPin;

fn flow_pin_sha256(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Commit `text` at the pinned path on the checked-out branch and return the
/// commit id.
fn flow_pin_commit(repo: &Path, text: &str) -> String {
    commit_gate_flow(repo, text);
    git(repo, &["rev-parse", "HEAD"])
}

fn flow_pin_pin(text: &str) -> GateFlowPin {
    GateFlowPin {
        name: "gate".to_string(),
        path: GATE_FLOW_PATH.to_string(),
        digest: flow_pin_sha256(text.as_bytes()),
    }
}

/// A project that pins `pin` for the repository at `repo`. Unlike `project`,
/// it commits nothing: what is on trunk is the test's to arrange.
fn flow_pin_project(repo: &Path, pin: GateFlowPin) -> RegisteredProject {
    let mut p = project("ctl", "/never-used-repo", vec![manifest_step("unused", "true")]);
    p.repository = repo.to_str().unwrap().to_string();
    p.gate_flow = pin;
    p
}

fn flow_pin_harness(root: &Path, p: RegisteredProject) -> Harness {
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    harness(projects, root.join("repos"), root.join("runs"))
}

fn flow_pin_begin(h: &Harness, source: &str) -> Result<ExecutionManifest, ProtocolError> {
    h.engine
        .begin(&begin_intent("ctl", source, vec![]), OperationId::new(), OperationId::new())
        .map(|outcome| h.engine.get_attempt(outcome.execution_id).unwrap().manifest)
}

const FLOW_PIN_TWO_STEPS: &str = "name: gate\nsteps:\n  - id: build\n    run: echo build\n  - id: test\n    run:\n      - echo test\n      - echo more\n    timeout-minutes: 15\n";
const FLOW_PIN_ONE_STEP: &str = "name: gate\nsteps:\n  - id: build\n    run: echo build\n";

#[test]
fn flow_pin_resolves_the_manifest_steps_from_the_pinned_file_at_trunk() {
    let root = scratch_root("flow-pin-resolve");
    let (repo, initial) = init_repo(&root, "ctl");
    flow_pin_commit(&repo, FLOW_PIN_TWO_STEPS);
    let pin = flow_pin_pin(FLOW_PIN_TWO_STEPS);
    let h = flow_pin_harness(&root, flow_pin_project(&repo, pin.clone()));

    let manifest = flow_pin_begin(&h, &initial).expect("a pinned file at trunk resolves");
    assert_eq!(
        manifest.steps,
        vec![
            ManifestStep {
                id: "build".to_string(),
                command: "echo build".to_string(),
                timeout_seconds: None
            },
            ManifestStep {
                id: "test".to_string(),
                command: "echo test && echo more".to_string(),
                timeout_seconds: Some(900)
            },
        ]
    );
    assert_eq!(manifest.required_step_ids, vec!["build", "test"]);
    assert_eq!(manifest.flow_path, GATE_FLOW_PATH);
    assert_eq!(manifest.flow_digest, pin.digest);
    assert_eq!(
        manifest.flow_digest,
        flow_pin_sha256(FLOW_PIN_TWO_STEPS.as_bytes()),
        "the pinned digest is the sha256 of the file's bytes"
    );
    assert_eq!(manifest.workflow, "gate");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn flow_pin_a_policy_with_a_retired_key_or_a_bad_digest_fails_to_load_naming_the_key() {
    let root = scratch_root("flow-pin-policy");
    let digest = format!("sha256:{}", "ab".repeat(32));
    let project = |extra: &str, gate_flow: &str| {
        format!(
            "projects:\n  - project_id: ctl\n    repository: ctl\n    protected_destination: refs/heads/main\n{gate_flow}    image: ci:1\n    builder_image: docker:27\n    policy_version: \"1\"\n{extra}"
        )
    };
    let good_flow = format!(
        "    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n      digest: \"{digest}\"\n"
    );
    let load = |text: String| {
        let path = root.join("policy.yaml");
        std::fs::write(&path, text).unwrap();
        crate::config::load_policy_config(&path)
    };

    let ok = load(project("", &good_flow)).expect("the new shape loads");
    assert_eq!(ok.projects[0].gate_flow.digest, digest);

    let cases: Vec<(&str, String)> = vec![
        (
            "gate_workflow",
            project(
                "    gate_workflow:\n      name: gate\n      steps:\n        - id: build\n          command: make\n",
                &good_flow,
            ),
        ),
        (
            "gate_workflow",
            project(
                "",
                "    gate_workflow:\n      name: gate\n      steps:\n        - id: build\n          command: make\n",
            ),
        ),
        (
            "pinned_policy.steps",
            project(
                &format!(
                    "    pinned_policy:\n      trunk_ref: main\n      trunk_oid: {}\n      object_format: sha1\n      gate_flow: {{name: gate, path: .forgectl/gate.yaml, digest: \"{digest}\"}}\n      steps:\n        - id: build\n          command: make\n      image: ci:1\n      execution_profile: ci-unprivileged\n      network_rules: []\n      secrets: []\n      policy_version: \"1\"\n",
                    "a".repeat(40)
                ),
                &good_flow,
            ),
        ),
        (
            "policy_adoption",
            project("    policy_adoption:\n      adopt_source_workflow: true\n", &good_flow),
        ),
        (
            "digest",
            project("", "    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n"),
        ),
        (
            "gate_flow.digest",
            project(
                "",
                "    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n      digest: \"sha256:abc\"\n",
            ),
        ),
        (
            "gate_flow.digest",
            project(
                "",
                &format!(
                    "    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n      digest: \"sha1:{}\"\n",
                    "ab".repeat(20)
                ),
            ),
        ),
    ];
    for (key, text) in cases {
        let err = load(text).unwrap_err();
        assert!(err.contains(key), "{key}: {err}");
    }
    std::fs::remove_dir_all(&root).ok();
}

/// Defeat run: a candidate that rewrites the gate file to drop a step is run
/// with the pinned file's whole step list. A resolver that read the
/// candidate's tree would see another digest (and refuse), not the pinned one.
#[test]
fn flow_pin_a_candidate_that_drops_a_step_is_run_with_the_pinned_steps() {
    let root = scratch_root("flow-pin-defeat");
    let (repo, _initial) = init_repo(&root, "ctl");
    flow_pin_commit(&repo, FLOW_PIN_TWO_STEPS);
    let pin = flow_pin_pin(FLOW_PIN_TWO_STEPS);
    git(&repo, &["checkout", "-q", "-b", "cand", "main"]);
    let candidate = flow_pin_commit(&repo, FLOW_PIN_ONE_STEP);
    git(&repo, &["checkout", "-q", "main"]);
    let h = flow_pin_harness(&root, flow_pin_project(&repo, pin.clone()));

    let manifest = flow_pin_begin(&h, &candidate).expect("begin on the candidate");
    assert_eq!(
        manifest.required_step_ids,
        vec!["build", "test"],
        "the candidate's dropped step is still required"
    );
    assert_eq!(manifest.flow_digest, pin.digest, "the digest is the pinned one");
    assert_ne!(
        flow_pin_sha256(FLOW_PIN_ONE_STEP.as_bytes()),
        manifest.flow_digest,
        "the candidate's own file has another digest"
    );

    // What reading the candidate's tree would have done: refuse, naming a
    // digest that is not the pinned one. The attempt above did not.
    let clone = h.engine.clone_path("ctl");
    let err = crate::flow_pin::resolve(&clone, Some(&candidate), &pin).unwrap_err();
    assert!(
        err.to_string().contains(&flow_pin_sha256(FLOW_PIN_ONE_STEP.as_bytes())),
        "{err}"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn flow_pin_a_merged_edit_is_refused_until_the_operator_pins_the_new_digest() {
    let root = scratch_root("flow-pin-merged-edit");
    let (repo, _initial) = init_repo(&root, "ctl");
    let trunk_before = flow_pin_commit(&repo, FLOW_PIN_TWO_STEPS);
    let old_pin = flow_pin_pin(FLOW_PIN_TWO_STEPS);
    // One engine per attempt: a succeeded begin holds the project's one slot.
    let before = flow_pin_harness(&root, flow_pin_project(&repo, old_pin.clone()));
    flow_pin_begin(&before, &trunk_before).expect("before the edit merges");

    // The candidate's edit merges: trunk now holds the edited file.
    let merged = flow_pin_commit(&repo, FLOW_PIN_ONE_STEP);
    let new_digest = flow_pin_sha256(FLOW_PIN_ONE_STEP.as_bytes());
    let after = flow_pin_harness(&root, flow_pin_project(&repo, old_pin.clone()));
    let err = flow_pin_begin(&after, &merged).unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains(&old_pin.digest), "names the pinned digest: {message}");
    assert!(message.contains(&new_digest), "names the file's digest: {message}");
    assert!(message.contains("operator pins the new digest"), "{message}");

    // An operator pins the new digest: the next attempt resolves the edit.
    let repinned = flow_pin_pin(FLOW_PIN_ONE_STEP);
    assert_eq!(repinned.digest, new_digest);
    let h2 = flow_pin_harness(&root, flow_pin_project(&repo, repinned));
    let manifest = flow_pin_begin(&h2, &merged).expect("after the operator pins the new digest");
    assert_eq!(manifest.required_step_ids, vec!["build"]);
    assert_eq!(manifest.flow_digest, new_digest);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn flow_pin_begin_is_refused_by_name_in_each_unresolvable_case() {
    let root = scratch_root("flow-pin-refusals");
    let (repo, initial) = init_repo(&root, "ctl");
    flow_pin_commit(&repo, FLOW_PIN_TWO_STEPS);
    let pin = flow_pin_pin(FLOW_PIN_TWO_STEPS);

    // No expected trunk object: the destination has no tip.
    let mut no_tip = flow_pin_project(&repo, pin.clone());
    no_tip.protected_destination = "refs/heads/never-created".to_string();
    let err = flow_pin_begin(&flow_pin_harness(&root, no_tip), &initial).unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err:?}");
    assert!(err.to_string().contains("no expected trunk object"), "{err}");

    // The gate path is absent at trunk.
    let mut absent = flow_pin_project(&repo, pin.clone());
    absent.gate_flow.path = "ci/not-there.yaml".to_string();
    let err = flow_pin_begin(&flow_pin_harness(&root, absent), &initial).unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err:?}");
    assert!(err.to_string().contains("ci/not-there.yaml is absent at trunk"), "{err}");

    // The file's sha256 is not the pinned digest.
    let mut wrong = flow_pin_project(&repo, pin.clone());
    wrong.gate_flow.digest = format!("sha256:{}", "cd".repeat(32));
    let err = flow_pin_begin(&flow_pin_harness(&root, wrong), &initial).unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err:?}");
    assert!(err.to_string().contains(&pin.digest), "{err}");
    assert!(err.to_string().contains(&"cd".repeat(32)), "{err}");

    // The file fails the shared parser (and its digest is pinned correctly).
    // The same, for a prompt step and for a wait step.
    let cases = [
        ("broken", "name: gate\nsteps: [\n", "gate flow file refused"),
        (
            "prompt",
            "name: gate\nsteps:\n  - id: build\n    run: make\n  - id: ask\n    prompt: hello\n",
            "'ask' is a prompt step",
        ),
        (
            "wait",
            "name: gate\nsteps:\n  - id: build\n    run: make\n  - id: later\n    wait: ci\n    timeout-minutes: 5\n",
            "'later' is a wait step",
        ),
    ];
    for (name, text, expected) in cases {
        let (repo_c, initial_c) = init_repo(&root, name);
        flow_pin_commit(&repo_c, text);
        let err = flow_pin_begin(
            &flow_pin_harness(&root, flow_pin_project(&repo_c, flow_pin_pin(text))),
            &initial_c,
        )
        .unwrap_err();
        assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{name}: {err:?}");
        assert!(err.to_string().contains(expected), "{name}: {err}");
    }
    std::fs::remove_dir_all(&root).ok();
}

fn flow_pin_json_keys(value: &serde_json::Value, found: &mut Vec<String>, path: &str) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                found.push(format!("{path}.{key}"));
                flow_pin_json_keys(inner, found, &format!("{path}.{key}"));
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                flow_pin_json_keys(item, found, path);
            }
        }
        _ => {}
    }
}

/// The registered project holds a path and a digest and no step list: a
/// fully populated one serializes with no `steps` or `command` key anywhere.
#[test]
fn flow_pin_a_registered_project_holds_no_step_list() {
    let mut p = project("ctl", "/never-used-repo", vec![manifest_step("build", "make")]);
    p.allowed_staging_refs = vec!["refs/heads/staging/merge".to_string()];
    p.secrets = vec![forge_flowd_protocol::SecretSourceEntry {
        name: "TOKEN".to_string(),
        file: PathBuf::from("secrets/token"),
    }];
    p.network_rules = vec!["egress".to_string()];
    p.allowed_parameters = vec!["PARAM".to_string()];
    p.trusted_executors = vec![forge_flowd_protocol::TrustedExecutor {
        key_id: "k".to_string(),
        public_key: "00".repeat(32),
        allowed_profiles: vec!["ci-unprivileged".to_string()],
    }];
    p.revoked_keys = vec![forge_flowd_protocol::RevokedKey {
        key_id: "old".to_string(),
        revoked_at: 1,
        reason: "rotated".to_string(),
    }];
    p.receipt_freshness_seconds = Some(60);
    p.ancestry_rule = Some(forge_flowd_protocol::AncestryRule::FastForwardOrMerge);
    p.pinned_policy = Some(forge_flowd_protocol::policy_pin::PinnedPolicy {
        trunk_ref: "main".to_string(),
        trunk_oid: "a".repeat(40),
        object_format: "sha1".to_string(),
        gate_flow: p.gate_flow.clone(),
        image: "ci:1".to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        network_rules: vec![],
        secrets: vec![forge_flowd_protocol::SecretReference {
            name: "TOKEN".to_string(),
            version_id: Some("v1".to_string()),
        }],
        policy_version: "1".to_string(),
    });
    p.application = Some(forge_flowd_protocol::ApplicationWorkflowRegistration {
        application: "melt".to_string(),
        source_oids: vec!["b".repeat(40)],
    });
    let value = serde_json::to_value(&p).unwrap();
    let mut keys = Vec::new();
    flow_pin_json_keys(&value, &mut keys, "");
    assert!(keys.contains(&".gate_flow.digest".to_string()), "{keys:?}");
    assert!(keys.contains(&".pinned_policy.gate_flow.path".to_string()), "{keys:?}");
    let step_keys: Vec<&String> = keys
        .iter()
        .filter(|k| k.rsplit('.').next().is_some_and(|last| last == "steps" || last == "command"))
        .collect();
    assert!(step_keys.is_empty(), "a step list field is back: {step_keys:?}");
}
