use super::*;
use crate::policy::PolicyEntry;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_15f238e4();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-gate-test-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The hash flowd computes for a trunk with no `.forgectl.yaml`: what a
/// test's requests and ledger lines must carry to pass the hash check.
fn default_hash() -> String {
    forge_core::config::ci_cost_workflow_hash_of(None).unwrap()
}

/// A scratch trunk at `dir`: one commit, no `.forgectl.yaml`. Returns its sha.
fn scratch_trunk(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    sh(dir, &["init", "-q", "-b", "main"]);
    sh(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "trunk",
        ],
    );
    sh(dir, &["rev-parse", "HEAD"])
}

fn base_request(command: &str) -> GateRequest {
    GateRequest {
        protocol: 1,
        kind: "gate".to_string(),
        command: command.to_string(),
        project: "ctl".to_string(),
        feature_id: "f1".to_string(),
        repo: "/tmp/repo".to_string(),
        args: serde_json::json!({}),
        admitted_session_id: None,
        session_token: None,
    }
}

fn entry(uid: u32, commands: &[&str]) -> PolicyEntry {
    PolicyEntry {
        uid,
        project: "*".to_string(),
        commands: commands.iter().map(|c| c.to_string()).collect(),
        expires_at: None,
        features: vec!["*".to_string()],
    }
}

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_refusal_names_the_policy_file_beside_the_daemons_config() {
    let log_root = scratch_dir("user-policy");
    let config_dir = scratch_dir("user-config");
    let policy_path = config_dir.join("policy.yaml");
    let ctx = GateContext {
        policy_path: Some(policy_path.clone()),
        ..GateContext::default()
    };
    let response = resolve_gate(base_request("merge-feature"), &ctx, &log_root, 1000, 1, 0);
    match response {
        forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
            let named = policy_path.display().to_string();
            let fix = fix.expect("a refusal carries a fix");
            assert!(reason.contains(&named), "{reason}");
            assert!(fix.starts_with(&format!("add to {named}:")), "{fix}");
            assert!(!reason.contains(DEFAULT_POLICY_PATH), "{reason}");
            assert!(!fix.contains(DEFAULT_POLICY_PATH), "{fix}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn no_policy_at_all_refuses_every_gate_command() {
    let log_root = scratch_dir("no-policy");
    let ctx = GateContext::default();
    for command in ["set-ci", "merge-feature", "set-default-branch", "import"] {
        let response = resolve_gate(base_request(command), &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
                assert!(reason.contains("no flowd's policy.yaml entry"), "{reason}");
                assert!(fix.is_some());
            }
            other => panic!("expected Refused for {command}, got {other:?}"),
        }
    }
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    assert_eq!(
        audit.lines().count(),
        4,
        "one audit line per refused request"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

/// `forgectl-adopt-merged-removed`: a gate request for `adopt-merged` is
/// refused as an unknown command, even under a policy entry that names it, and
/// the refusal is audited. Every command flowd still answers is not refused
/// that way.
#[test]
fn adopt_merged_is_refused_as_an_unknown_command_even_when_policy_names_it() {
    let log_root = scratch_dir("adopt-merged-unknown");
    let ctx = GateContext {
        policy: vec![entry(1000, &["adopt-merged", "set-ci"])],
        ..Default::default()
    };
    match resolve_gate(base_request("adopt-merged"), &ctx, &log_root, 1000, 1, 0) {
        forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
            assert!(reason.starts_with("unknown-command: flowd "), "{reason}");
            assert!(reason.contains("'adopt-merged'"), "{reason}");
            let fix = fix.expect("an unknown command names the known ones");
            assert!(
                fix.contains("merge-feature") && fix.contains("force-close"),
                "{fix}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(line["outcome"], "refused");
    assert_eq!(line["command"], "adopt-merged");
    for known in GATE_COMMANDS {
        let r = resolve_gate(
            base_request(known),
            &GateContext::default(),
            &log_root,
            1000,
            1,
            0,
        );
        if let forge_core::bound::wire::GateResponse::Refused { reason, .. } = r {
            assert!(!reason.starts_with("unknown-command"), "{known}: {reason}");
        }
    }
    std::fs::remove_dir_all(&log_root).ok();
}

#[test]
fn a_policy_only_command_is_done_once_policy_matches() {
    let log_root = scratch_dir("policy-only-done");
    let ctx = GateContext {
        policy: vec![entry(1000, &["set-ci"])],
        ..Default::default()
    };
    let response = resolve_gate(base_request("set-ci"), &ctx, &log_root, 1000, 1, 0);
    assert!(matches!(
        response,
        forge_core::bound::wire::GateResponse::Done { .. }
    ));
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(parsed["outcome"], "done");
    assert_eq!(parsed["policy_entry"], 0);
    std::fs::remove_dir_all(&log_root).ok();
}

/// `merge-feature --no-push` never advances shared trunk, so it gets the
/// same policy-plus-audit-only shape as `set-ci`/etc — no run-ledger
/// match required, no clone touched. Proven by omitting both a matching
/// ledger line and any `push:` config and still getting `Done`.
#[test]
fn merge_feature_no_push_needs_no_ledger_line_or_push_config() {
    let log_root = scratch_dir("no-push-policy-only");
    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: None,
        repos_root: log_root.join("repos"),
        ..GateContext::default()
    };
    let mut req = base_request("merge-feature");
    req.args = serde_json::json!({ "no_push": true });
    let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
    assert!(matches!(
        response,
        forge_core::bound::wire::GateResponse::Done { .. }
    ));
    std::fs::remove_dir_all(&log_root).ok();
}

#[test]
fn merge_feature_with_policy_but_no_ledger_line_refuses_naming_sync_all() {
    let log_root = scratch_dir("no-ledger");
    let trunk = log_root.join("trunk");
    let trunk_sha = scratch_trunk(&trunk);
    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        ..Default::default()
    };
    let mut req = base_request("merge-feature");
    req.repo = trunk.display().to_string();
    req.args = serde_json::json!({
        "head_sha": "deadbeef",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });
    let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
    match response {
        forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
            assert!(reason.contains("no passing run"), "{reason}");
            assert!(reason.contains("sync-all"), "{reason}");
            assert!(reason.contains("f1"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

fn ledger_line(sha: &str, hash: &str) -> crate::ledger::RunLedgerLine {
    crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: "run-1".to_string(),
        uid: 1000,
        project: "ctl".to_string(),
        sha: sha.to_string(),
        workflow_hash: hash.to_string(),
        step_id: "ci".to_string(),
        exit_code: Some(0),
        duration_ms: 1,
        secrets: vec![],
        network: false,
        profile: Default::default(),
        execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
        workflow_source: Some("/worktree/.forgectl.yaml".to_string()),
        group: None,
        stopped_by: None,
    }
}

/// `consumer-first-gate` criterion 2: a run recorded under another hash
/// is refused with a message naming both hashes and the config file the
/// merging side's hash came from.
#[test]
fn a_workflow_hash_mismatch_names_both_hashes_and_the_config_file() {
    let log_root = scratch_dir("hash-mismatch");
    crate::ledger::append(&log_root, &ledger_line("deadbeef", "recordedhash")).unwrap();
    let trunk = log_root.join("trunk");
    let trunk_sha = scratch_trunk(&trunk);
    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        ..Default::default()
    };
    let mut req = base_request("merge-feature");
    req.repo = trunk.display().to_string();
    req.args = serde_json::json!({
        "head_sha": "deadbeef",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "workflow_source": "/repo/.forgectl.yaml",
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });
    match resolve_gate(req, &ctx, &log_root, 1000, 1, 0) {
        forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
            assert!(reason.contains("recordedhash"), "{reason}");
            assert!(reason.contains(&default_hash()), "{reason}");
            assert!(reason.contains("/repo/.forgectl.yaml"), "{reason}");
            assert!(
                reason.contains("recordedhash (computed from /worktree/.forgectl.yaml)"),
                "{reason}"
            );
            assert!(reason.contains("different workflow hash"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

/// An unusable push key for an ssh arbiter no longer refuses: the gate
/// answers `done` with a one-line pending note naming the key path, and
/// flowd makes no private clone (`merge-lands-without-push-credential`).
#[test]
fn an_unusable_push_key_lands_pending_naming_the_key_path() {
    let log_root = scratch_dir("bad-push-key");
    let caller_repo = log_root.join("caller");
    let trunk_sha = scratch_trunk(&caller_repo);
    sh(
        &caller_repo,
        &["remote", "add", "arbiter", "git@example.invalid:o/r.git"],
    );
    crate::ledger::append(&log_root, &ledger_line("deadbeef", &default_hash())).unwrap();
    let repos_root = log_root.join("repos");
    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/push-key"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: repos_root.clone(),
        ..GateContext::default()
    };
    let mut req = base_request("merge-feature");
    req.repo = caller_repo.display().to_string();
    req.args = serde_json::json!({
        "head_sha": "deadbeef",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });
    match resolve_gate(req, &ctx, &log_root, 1000, 1, 0) {
        forge_core::bound::wire::GateResponse::Done { output } => {
            assert!(output.starts_with("push pending"), "{output}");
            assert!(output.contains("/nonexistent/push-key"), "{output}");
            assert_eq!(output.lines().count(), 1, "{output}");
        }
        other => panic!("expected Done, got {other:?}"),
    }
    assert!(
        !repos_root.exists(),
        "no private clone may be made when the push is skipped"
    );
    std::fs::remove_dir_all(&log_root).ok();
}

#[test]
fn merge_feature_with_a_passing_ledger_line_but_no_push_config_lands_pending() {
    let log_root = scratch_dir("no-push-config");
    let trunk = log_root.join("trunk");
    let trunk_sha = scratch_trunk(&trunk);
    crate::ledger::append(
        &log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: "deadbeef".to_string(),
            workflow_hash: default_hash(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();
    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: None,
        repos_root: log_root.join("repos"),
        ..GateContext::default()
    };
    let mut req = base_request("merge-feature");
    req.repo = trunk.display().to_string();
    req.args = serde_json::json!({
        "head_sha": "deadbeef",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });
    let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
    match response {
        forge_core::bound::wire::GateResponse::Done { output } => {
            assert!(output.starts_with("push pending"), "{output}");
            assert!(output.contains("no push"), "{output}");
        }
        other => panic!("expected Done, got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

/// The literal test-plan line: "the same command with the policy in
/// place merges and the audit line is written" — end to end through
/// `resolve_gate`, a real scratch git fleet, and the real audit log.
#[test]
fn merge_feature_with_policy_and_a_passing_run_actually_merges_and_audits() {
    let log_root = scratch_dir("full-merge");
    let repos_root = log_root.join("flowd-repos");
    std::fs::create_dir_all(&repos_root).unwrap();

    // Build the same scratch fleet shape `crate::merge`'s own tests use.
    let bare = log_root.join("origin.git");
    let caller_repo = log_root.join("caller");
    std::fs::create_dir_all(&caller_repo).unwrap();
    let sh = |dir: &Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    std::process::Command::new("git")
        .args(["init", "-q", "--bare", bare.to_str().unwrap()])
        .output()
        .unwrap();
    sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    sh(&caller_repo, &["init", "-q", "-b", "main"]);
    sh(&caller_repo, &["config", "user.email", "c@example.com"]);
    sh(&caller_repo, &["config", "user.name", "c"]);
    std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
    sh(&caller_repo, &["add", "README.md"]);
    sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
    sh(
        &caller_repo,
        &["remote", "add", "arbiter", bare.to_str().unwrap()],
    );
    sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
    let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
    sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
    std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
    sh(&caller_repo, &["add", "a.txt"]);
    sh(&caller_repo, &["commit", "-q", "-m", "work"]);
    let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
    sh(&caller_repo, &["switch", "-q", "main"]);

    crate::ledger::append(
        &log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: head_sha.clone(),
            workflow_hash: default_hash(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();

    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/unused"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root,
        ..GateContext::default()
    };
    let mut req = base_request("merge-feature");
    req.project = "ctl".to_string();
    req.feature_id = "f1".to_string();
    req.repo = caller_repo.display().to_string();
    req.args = serde_json::json!({
        "head_sha": head_sha,
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });
    let response = resolve_gate(req, &ctx, &log_root, 1000, 42, 0);
    match response {
        forge_core::bound::wire::GateResponse::Done { output } => {
            assert!(
                output.contains("arbiter/main") || output.contains("arbiter/refs/heads/main"),
                "{output}"
            );
        }
        other => panic!("expected Done, got {other:?}"),
    }
    let remote_main = sh(&bare, &["rev-parse", "main"]);
    assert_ne!(
        remote_main, trunk_sha,
        "a real merge commit must have been pushed"
    );

    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 1);
    let parsed: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(parsed["outcome"], "done");
    assert_eq!(parsed["command"], "merge-feature");
    assert_eq!(parsed["feature_id"], "f1");
    assert_eq!(parsed["uid"], 1000);
    assert_eq!(parsed["pid"], 42);
    std::fs::remove_dir_all(&log_root).ok();
}

/// Defeat-provable, both halves in one test: refused with no policy, done with one.
#[test]
fn forgectl_caps_all_with_no_flowd_policy_refuses_the_same_request_that_a_policy_grants() {
    let log_root = scratch_dir("defeat-provable");
    let trunk = log_root.join("trunk");
    let trunk_sha = scratch_trunk(&trunk);
    let mut req = base_request("merge-feature");
    req.repo = trunk.display().to_string();
    req.args = serde_json::json!({
        "head_sha": "irrelevant-since-policy-refuses-first",
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });

    // No policy at all: refused (`Refused`); the caller's environment is never read here.
    let without_policy = GateContext::default();
    let refused = resolve_gate(req.clone(), &without_policy, &log_root, 1000, 1, 0);
    assert!(matches!(
        refused,
        forge_core::bound::wire::GateResponse::Refused { .. }
    ));

    // Same request plus a policy entry: it now reaches the ledger check, which
    // refuses for another reason, so the *policy* gate is what changed.
    let with_policy = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        ..Default::default()
    };
    let with = resolve_gate(req, &with_policy, &log_root, 1000, 1, 0);
    match with {
        forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("no passing run"),
                "expected the ledger refusal, not the policy one, once a policy entry \
                 exists: {reason}"
            );
        }
        other => panic!("expected Refused (ledger), got {other:?}"),
    }
    std::fs::remove_dir_all(&log_root).ok();
}

#[test]
fn merge_feature_for_project_requiring_receipt_refuses_when_no_receipt_found() {
    let log_root = scratch_dir("gate-no-receipt");
    let repos_root = scratch_dir("gate-no-receipt-repos");
    let bare = scratch_dir("gate-no-receipt-bare");
    let caller_repo = scratch_dir("gate-no-receipt-caller");

    std::process::Command::new("git")
        .args(["init", "-q", "--bare", bare.to_str().unwrap()])
        .output()
        .unwrap();
    sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    sh(&caller_repo, &["init", "-q", "-b", "main"]);
    sh(&caller_repo, &["config", "user.email", "c@example.com"]);
    sh(&caller_repo, &["config", "user.name", "c"]);
    std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
    sh(&caller_repo, &["add", "README.md"]);
    sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
    sh(
        &caller_repo,
        &["remote", "add", "arbiter", bare.to_str().unwrap()],
    );
    sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
    let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
    sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
    std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
    sh(&caller_repo, &["add", "a.txt"]);
    sh(&caller_repo, &["commit", "-q", "-m", "work"]);
    let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
    sh(&caller_repo, &["switch", "-q", "main"]);

    crate::ledger::append(
        &log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: head_sha.clone(),
            workflow_hash: default_hash(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();

    let key = crate::receipt::ReceiptKey::generate("exec-key-1", "node-1").unwrap();
    let mut reg_projects = std::collections::HashMap::new();
    reg_projects.insert(
        "ctl".to_string(),
        forge_flowd_protocol::RegisteredProject {
            project_id: "ctl".to_string(),
            repository: caller_repo.display().to_string(),
            protected_destination: "refs/heads/main".to_string(),
            allowed_staging_refs: vec!["refs/staging/*".to_string()],
            gate_flow: forge_flowd_protocol::GateFlowPin {
                name: "ci".to_string(),
                path: ".forgectl/gate.yaml".to_string(),
                digest: format!("sha256:{}", "ab".repeat(32)),
            },
            execution_profile: "ci-unprivileged".to_string(),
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
            trusted_executors: vec![forge_flowd_protocol::TrustedExecutor {
                key_id: "exec-key-1".to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: vec!["ci-unprivileged".to_string()],
            }],
            revoked_keys: Vec::new(),
            receipt_freshness_seconds: Some(86400),
            ancestry_rule: Some(forge_flowd_protocol::AncestryRule::FastForwardOrMerge),
            pinned_policy: None,
            application: None,
        },
    );

    let ctx = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/unused"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: repos_root.clone(),
        registered_projects: reg_projects,
        ..GateContext::default()
    };

    let mut req = base_request("merge-feature");
    req.project = "ctl".to_string();
    req.feature_id = "f1".to_string();
    req.repo = caller_repo.display().to_string();
    req.args = serde_json::json!({
        "head_sha": head_sha,
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
    });

    let response = resolve_gate(req, &ctx, &log_root, 1000, 42, 100);
    match response {
        forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("requires a verified execution receipt from a trusted executor"),
                "expected receipt refusal, got: {reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }

    std::fs::remove_dir_all(&log_root).ok();
    std::fs::remove_dir_all(&repos_root).ok();
    std::fs::remove_dir_all(&bare).ok();
    std::fs::remove_dir_all(&caller_repo).ok();
}

#[test]
fn merge_feature_with_valid_and_revoked_receipt_lifecycle() {
    let log_root = scratch_dir("gate-receipt-lifecycle");
    let repos_root = scratch_dir("gate-receipt-lifecycle-repos");
    let bare = scratch_dir("gate-receipt-lifecycle-bare");
    let caller_repo = scratch_dir("gate-receipt-lifecycle-caller");

    std::process::Command::new("git")
        .args(["init", "-q", "--bare", bare.to_str().unwrap()])
        .output()
        .unwrap();
    sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    sh(&caller_repo, &["init", "-q", "-b", "main"]);
    sh(&caller_repo, &["config", "user.email", "c@example.com"]);
    sh(&caller_repo, &["config", "user.name", "c"]);
    std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
    sh(&caller_repo, &["add", "README.md"]);
    sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
    sh(
        &caller_repo,
        &["remote", "add", "arbiter", bare.to_str().unwrap()],
    );
    sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
    let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
    sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
    std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
    sh(&caller_repo, &["add", "a.txt"]);
    sh(&caller_repo, &["commit", "-q", "-m", "work"]);
    let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
    sh(&caller_repo, &["switch", "-q", "main"]);

    crate::ledger::append(
        &log_root,
        &crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: head_sha.clone(),
            workflow_hash: default_hash(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();

    let key = crate::receipt::ReceiptKey::generate("exec-key-1", "node-1").unwrap();
    let now = 1000u64;

    let manifest = forge_flowd_protocol::ExecutionManifest {
        project_id: "ctl".to_string(),
        source_oid: head_sha.clone(),
        object_format: "sha1".to_string(),
        gate_eligible: true,
        required_step_ids: vec!["ci".to_string()],
        steps: vec![forge_flowd_protocol::ManifestStep {
            id: "ci".to_string(),
            command: "cargo test".to_string(),
            timeout_seconds: Some(600),
        }],
        workflow: "ci".to_string(),
        flow_path: ".forgectl/gate.yaml".to_string(),
        flow_digest: format!("sha256:{}", "ab".repeat(32)),
        execution_profile: "ci-unprivileged".to_string(),
        policy_version: "v1".to_string(),
        ..forge_flowd_protocol::ExecutionManifest::default()
    };
    let manifest_digest = manifest.digest().unwrap();

    let op_id = forge_flowd_protocol::OperationId::new();
    let payload = forge_flowd_protocol::ReceiptPayload {
        schema: forge_flowd_protocol::RECEIPT_SCHEMA.to_string(),
        algorithm: forge_flowd_protocol::RECEIPT_ALGORITHM.to_string(),
        canon_version: forge_flowd_protocol::jcs::JCS_VERSION,
        issuer: "node-1".to_string(),
        key_id: "exec-key-1".to_string(),
        project_id: "ctl".to_string(),
        source_oid: head_sha.clone(),
        object_format: "sha1".to_string(),
        expected_trunk_oid: String::new(),
        execution_id: op_id,
        attempt_id: op_id,
        manifest_digest,
        manifest_format: manifest.format,
        manifest_schema: manifest.schema.clone(),
        policy_version: "v1".to_string(),
        required_step_results: vec![forge_flowd_protocol::ReceiptStepResult {
            step_id: "ci".to_string(),
            status: forge_flowd_protocol::AttemptStepStatus::Succeeded,
            exit_code: Some(0),
            started_at: now - 30,
            finished_at: now - 10,
        }],
        build: None,
        platform: "linux/amd64".to_string(),
        execution_profile: "ci-unprivileged".to_string(),
        install_profile: forge_flowd_protocol::InstallProfile::Protected,
        created_at: now - 5,
        started_at: now - 40,
        finished_at: now - 5,
        outcome: "succeeded".to_string(),
        cleanup_confirmed: true,
    };

    let receipt = key.sign_payload(&payload, Some(manifest)).unwrap();

    let mut reg_projects = std::collections::HashMap::new();
    let reg_project = forge_flowd_protocol::RegisteredProject {
        project_id: "ctl".to_string(),
        repository: caller_repo.display().to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec!["refs/staging/*".to_string()],
        gate_flow: forge_flowd_protocol::GateFlowPin {
            name: "ci".to_string(),
            path: ".forgectl/gate.yaml".to_string(),
            digest: format!("sha256:{}", "ab".repeat(32)),
        },
        execution_profile: "ci-unprivileged".to_string(),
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
        trusted_executors: vec![forge_flowd_protocol::TrustedExecutor {
            key_id: "exec-key-1".to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: vec!["ci-unprivileged".to_string()],
        }],
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: Some(86400),
        ancestry_rule: Some(forge_flowd_protocol::AncestryRule::FastForwardOrMerge),
        pinned_policy: None,
        application: None,
    };
    reg_projects.insert("ctl".to_string(), reg_project.clone());

    // Part A: Revoked key rejects receipt
    let mut revoked_projects = reg_projects.clone();
    revoked_projects.get_mut("ctl").unwrap().revoked_keys =
        vec![forge_flowd_protocol::RevokedKey {
            key_id: "exec-key-1".to_string(),
            revoked_at: now - 100,
            reason: "emergency revocation".to_string(),
        }];

    let ctx_revoked = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/unused"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: repos_root.clone(),
        registered_projects: revoked_projects,
        ..GateContext::default()
    };

    let mut req_revoked = base_request("merge-feature");
    req_revoked.project = "ctl".to_string();
    req_revoked.feature_id = "f1".to_string();
    req_revoked.repo = caller_repo.display().to_string();
    req_revoked.args = serde_json::json!({
        "head_sha": head_sha,
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
        "receipt": serde_json::to_value(&receipt).unwrap(),
    });

    let response = resolve_gate(req_revoked, &ctx_revoked, &log_root, 1000, 42, now);
    match response {
        forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("key exec-key-1 revoked"),
                "expected revocation refusal, got: {reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }

    // Part B: Valid receipt succeeds through gate and protected push
    let ctx_valid = GateContext {
        policy: vec![entry(1000, &["merge-feature"])],
        push: Some(PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/unused"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: repos_root.clone(),
        registered_projects: reg_projects,
        ..GateContext::default()
    };

    let mut req_valid = base_request("merge-feature");
    req_valid.project = "ctl".to_string();
    req_valid.feature_id = "f1".to_string();
    req_valid.repo = caller_repo.display().to_string();
    req_valid.args = serde_json::json!({
        "head_sha": head_sha,
        "branch": "feature/f1",
        "workflow_hash": default_hash(),
        "expected_trunk_sha": trunk_sha,
        "trunk": "main",
        "receipt": serde_json::to_value(&receipt).unwrap(),
    });

    let response = resolve_gate(req_valid, &ctx_valid, &log_root, 1000, 42, now);
    match response {
        forge_core::bound::wire::GateResponse::Done { output } => {
            assert!(
                output.contains("arbiter/main") || output.contains("arbiter/refs/heads/main"),
                "{output}"
            );
        }
        other => panic!("expected Done, got {other:?}"),
    }

    let remote_main = sh(&bare, &["rev-parse", "main"]);
    assert_ne!(
        remote_main, trunk_sha,
        "merge commit must have been pushed to arbiter"
    );

    std::fs::remove_dir_all(&log_root).ok();
    std::fs::remove_dir_all(&repos_root).ok();
    std::fs::remove_dir_all(&bare).ok();
    std::fs::remove_dir_all(&caller_repo).ok();
}

fn v2_session(uid: u32, project: Option<&str>) -> forge_flowd_protocol::GateSession {
    forge_flowd_protocol::GateSession {
        session_id: format!("sess-{uid}"),
        uid,
        project: project.map(String::from),
    }
}

fn v2_engine(log_root: &Path, policy: Vec<PolicyEntry>) -> GateEngine {
    GateEngine::new(
        {
            let log_root = log_root.to_path_buf();
            move || GateContext {
                policy: policy.clone(),
                repos_root: log_root.join("repos"),
                ..GateContext::default()
            }
        },
        log_root.to_path_buf(),
    )
}

fn release_tag_for(project: &str) -> GateAction {
    GateAction::ReleaseTag {
        feature_id: "web".to_string(),
        args: serde_json::json!({
            "project": project, "group": "web", "version": "1.0.0",
            "head_sha": "a".repeat(40), "workflow_hash": "h", "trunk": "main",
        }),
    }
}

fn last_audit_line(log_root: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    serde_json::from_str(text.lines().last().expect("an audit line")).unwrap()
}

/// `flowd-v2-gate-carries-session-and-drops-dead-transports`: a session bound
/// to project A is refused a gate for project B, even though policy would
/// allow its uid on every project, and the audit line names the session's
/// uid and id, never uid 0.
#[test]
fn a_v2_gate_from_a_session_bound_to_project_a_is_refused_for_project_b() {
    use forge_flowd_protocol::GateBackend;
    let log_root = scratch_dir("v2-cross-project");
    let engine = v2_engine(&log_root, vec![entry(4242, &["release-tag"])]);
    let err = engine
        .perform_gate(
            &v2_session(4242, Some("proj-a")),
            &release_tag_for("proj-b"),
        )
        .unwrap_err();
    match err {
        ProtocolError::PolicyDenied(reason) => {
            assert!(reason.contains("bound to project 'proj-a'"), "{reason}");
            assert!(reason.contains("proj-b"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let line = last_audit_line(&log_root);
    assert_eq!(line["uid"], 4242, "{line}");
    assert_eq!(line["session_id"], "sess-4242", "{line}");
    assert_eq!(line["outcome"], "refused", "{line}");
    assert_eq!(line["project"], "proj-b", "{line}");
    std::fs::remove_dir_all(&log_root).ok();
}

/// Policy is matched with the session's uid, not uid 0. An entry for uid 0
/// does not admit a session of uid 4242, and an entry for 4242 does.
#[test]
fn a_v2_gate_matches_policy_with_the_sessions_uid() {
    use forge_flowd_protocol::GateBackend;
    let log_root = scratch_dir("v2-session-uid");
    let session = v2_session(4242, None);

    let root_only = v2_engine(&log_root, vec![entry(0, &["release-tag"])]);
    let err = root_only
        .perform_gate(&session, &release_tag_for("ctl"))
        .unwrap_err();
    assert!(
        matches!(
            &err,
            ProtocolError::PolicyDenied(r) if r.contains("allows uid 4242")
        ),
        "{err:?}"
    );
    let line = last_audit_line(&log_root);
    assert_eq!(line["uid"], 4242, "{line}");
    assert_eq!(line["session_id"], "sess-4242", "{line}");
    assert_eq!(line["outcome"], "refused", "{line}");
    assert!(line.get("policy_entry").is_none(), "{line}");

    let own_uid = v2_engine(&log_root, vec![entry(4242, &["release-tag"])]);
    let err = own_uid
        .perform_gate(&session, &release_tag_for("ctl"))
        .unwrap_err();
    match err {
        ProtocolError::PolicyDenied(reason) => {
            assert!(reason.contains("passing run of group web"), "{reason}")
        }
        other => panic!("expected the group-gate refusal, got {other:?}"),
    }
    assert_eq!(last_audit_line(&log_root)["policy_entry"], 0);
    std::fs::remove_dir_all(&log_root).ok();
}

/// An action that names no project runs as the session's own project, not a
/// fixed `ctl`.
#[test]
fn a_v2_gate_without_a_named_project_runs_as_the_sessions_project() {
    use forge_flowd_protocol::GateBackend;
    let log_root = scratch_dir("v2-session-project");
    let engine = v2_engine(&log_root, vec![]);
    let err = engine
        .perform_gate(
            &v2_session(4242, Some("proj-a")),
            &GateAction::SetDefaultBranch {
                branch: "main".to_string(),
            },
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err:?}");
    let line = last_audit_line(&log_root);
    assert_eq!(line["project"], "proj-a", "{line}");
    assert_eq!(line["uid"], 4242, "{line}");
    std::fs::remove_dir_all(&log_root).ok();
}

/// `product-release-tags-sender`: the v2 `GateAction::ReleaseTag` becomes
/// the `release-tag` `GateRequest`. Proven by what flowd then says: the
/// policy matches on the command, and the refusal names the group's gate.
#[test]
fn a_release_tag_action_maps_to_the_release_tag_gate_request() {
    use forge_flowd_protocol::GateBackend;
    let log_root = scratch_dir("v2-release-tag");
    let engine = v2_engine(&log_root, vec![entry(1234, &["release-tag"])]);
    let err = engine
        .perform_gate(
            &v2_session(1234, None),
            &GateAction::ReleaseTag {
                feature_id: "web".to_string(),
                args: serde_json::json!({
                    "project": "ctl", "group": "web", "version": "1.0.0",
                    "head_sha": "a".repeat(40), "workflow_hash": "h", "trunk": "main",
                }),
            },
        )
        .unwrap_err();
    match err {
        ProtocolError::PolicyDenied(reason) => {
            assert!(reason.contains("passing run of group web"), "{reason}")
        }
        other => panic!("expected the group-gate refusal, got {other:?}"),
    }
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    assert!(audit.contains("\"command\":\"release-tag\""), "{audit}");
    std::fs::remove_dir_all(&log_root).ok();
}
