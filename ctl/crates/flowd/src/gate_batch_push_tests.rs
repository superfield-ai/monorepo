//! `forgectl-batch-ci-through-flowd`: the push arm of `merge-feature` for a
//! batch. The request carries the batch tip as `head_sha`, the batch name and
//! the member ids. flowd requires a passing ledger run for the tip, moves the
//! remote trunk to the tip commit itself, and names the batch and every
//! member in its audit line.

use crate::config::PushConfig;
use crate::gate::{resolve_gate, GateContext};
use crate::policy::PolicyEntry;
use forge_core::bound::wire::{GateRequest, GateResponse};
use std::path::{Path, PathBuf};

const UID: u32 = 1000;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t.t"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("flowd-batch-push-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A caller repo whose `main` has one commit, pushed to a bare `origin`, and
/// a batch tip: two `merge: <id>` commits on top of `main`, each merging a
/// member branch, as `batch-compose` writes them. Returns (repo, origin,
/// trunk sha, tip sha).
fn caller_with_batch(dir: &Path) -> (PathBuf, PathBuf, String, String) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "trunk"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    let origin = dir.join("origin.git");
    git(dir, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    let mut tip = trunk.clone();
    for id in ["a", "b"] {
        git(
            &repo,
            &["checkout", "-q", "-b", &format!("feature/{id}"), &trunk],
        );
        std::fs::write(repo.join(format!("{id}.txt")), id).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", &format!("work {id}")]);
        let member = git(&repo, &["rev-parse", "HEAD"]);
        let tree = git(&repo, &["merge-tree", "--write-tree", &tip, &member]);
        let tree = tree.lines().next().unwrap().to_string();
        tip = git(
            &repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                &tip,
                "-p",
                &member,
                "-m",
                &format!("merge: {id}"),
            ],
        );
    }
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["update-ref", "refs/heads/integration/n", &tip]);
    (repo, origin, trunk, tip)
}

fn request(repo: &Path, trunk: &str, tip: &str) -> GateRequest {
    GateRequest {
        protocol: 1,
        kind: "gate".to_string(),
        command: "merge-feature".to_string(),
        project: "proj".to_string(),
        feature_id: "n".to_string(),
        repo: repo.display().to_string(),
        args: serde_json::json!({
            "project": "proj",
            "repo": repo.display().to_string(),
            "head_sha": tip,
            "branch": "integration/n",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk,
            "trunk": "main",
            "batch": "n",
            "members": ["a", "b"],
            "land_commit": true,
        }),
        session_token: None,
        admitted_session_id: None,
    }
}

/// The hash flowd computes for a trunk with no `.forgectl.yaml`.
fn default_hash() -> String {
    forge_core::config::ci_cost_workflow_hash_of(None).unwrap()
}

fn ctx(dir: &Path) -> GateContext {
    GateContext {
        policy: vec![PolicyEntry {
            uid: UID,
            project: "*".to_string(),
            commands: vec!["merge-feature".to_string()],
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        push: Some(PushConfig {
            remote: "origin".to_string(),
            key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }),
        repos_root: dir.join("repos"),
        ..GateContext::default()
    }
}

fn passing_line(sha: &str) -> crate::ledger::RunLedgerLine {
    crate::ledger::RunLedgerLine {
        ts: crate::ledger::now_ts(),
        run_id: "run-batch".to_string(),
        uid: UID,
        project: "proj".to_string(),
        sha: sha.to_string(),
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
    }
}

fn last_audit(log_root: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    serde_json::from_str(text.lines().last().unwrap()).unwrap()
}

/// A request that carries member ids is held to the ledger like any other:
/// with a passing run only for a member's own branch sha, the tip has none,
/// and flowd refuses with the no-passing-run text and pushes nothing.
#[test]
fn a_batch_push_with_no_passing_run_for_the_tip_is_refused() {
    let dir = scratch("refused");
    let log_root = dir.join("log");
    let (repo, origin, trunk, tip) = caller_with_batch(&dir);
    let member = git(&repo, &["rev-parse", "feature/a"]);
    crate::ledger::append(&log_root, &passing_line(&member)).unwrap();

    let response = resolve_gate(
        request(&repo, &trunk, &tip),
        &ctx(&dir),
        &log_root,
        UID,
        1,
        0,
    );

    match response {
        GateResponse::Refused { reason, .. } => {
            assert!(
                reason.contains(&format!("flowd has no passing run for {tip}")),
                "{reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(
        git(&origin, &["rev-parse", "main"]),
        trunk,
        "nothing pushed"
    );
    assert_eq!(last_audit(&log_root)["outcome"], "refused");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With a passing run for the tip, the remote trunk becomes the tip commit
/// itself (no merge commit of flowd's own), and the one `done` audit line
/// names the batch and every member.
#[test]
fn a_batch_push_lands_the_tip_commit_and_audits_the_batch_and_its_members() {
    let dir = scratch("lands");
    let log_root = dir.join("log");
    let (repo, origin, trunk, tip) = caller_with_batch(&dir);
    crate::ledger::append(&log_root, &passing_line(&tip)).unwrap();

    let response = resolve_gate(
        request(&repo, &trunk, &tip),
        &ctx(&dir),
        &log_root,
        UID,
        1,
        0,
    );

    match response {
        GateResponse::Done { output } => assert!(output.contains(&tip), "{output}"),
        other => panic!("expected Done, got {other:?}"),
    }
    assert_eq!(git(&origin, &["rev-parse", "main"]), tip);
    let text = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    let line = last_audit(&log_root);
    assert_eq!(line["outcome"], "done");
    let detail = line["detail"].as_str().unwrap();
    assert!(
        detail.contains("batch n") && detail.contains("members a, b"),
        "{detail}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without `land_commit` a request is a branch merge, as before: flowd makes
/// its own merge commit, so the remote trunk is not the sha it was sent.
#[test]
fn a_push_without_land_commit_still_merges_the_branch() {
    let dir = scratch("merges");
    let log_root = dir.join("log");
    let (repo, origin, trunk, tip) = caller_with_batch(&dir);
    crate::ledger::append(&log_root, &passing_line(&tip)).unwrap();
    let mut req = request(&repo, &trunk, &tip);
    req.args["land_commit"] = false.into();

    let response = resolve_gate(req, &ctx(&dir), &log_root, UID, 1, 0);

    assert!(
        matches!(response, GateResponse::Done { .. }),
        "{response:?}"
    );
    let pushed = git(&origin, &["rev-parse", "main"]);
    assert_ne!(pushed, tip);
    assert_eq!(git(&origin, &["rev-parse", &format!("{pushed}^2")]), tip);
    let _ = std::fs::remove_dir_all(&dir);
}
