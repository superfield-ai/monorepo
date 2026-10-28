//! `flowd-ci-sandbox-without-docker`: the real `forgectl show-feature`
//! names the backend and job uid/gid of the recorded CI run on its CI line,
//! and says `sandbox=unrecorded` for a record written before the field.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

const MANIFEST: &str = "ci:\n  command: 'true'\n  image: 'alpine:3'\n";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-show-feature-sandbox-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {o:?}");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn forgectl(_root: &Path, repo: &Path, store: &Path, caps: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = support::forgectl();
    cmd.current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CI_COMMAND")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
    if let Some(c) = caps {
        cmd.env("FORGECTL_CAPS", c);
    }
    cmd.output().unwrap()
}

fn ci_line(o: &Output) -> String {
    let text = String::from_utf8_lossy(&o.stdout);
    text.lines()
        .find(|l| l.starts_with("  CI: "))
        .unwrap_or_else(|| {
            panic!(
                "no CI line in:\n{text}\n{}",
                String::from_utf8_lossy(&o.stderr)
            )
        })
        .to_string()
}

fn record(
    sha: &str,
    sandbox: Option<forge_core::ci_backend::SandboxRecord>,
) -> forge_core::plan::results::StepResultFile {
    let config = forge_core::config::Config {
        ci_command: forge_core::config::Resolved {
            value: "true".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    forge_core::plan::results::StepResultFile {
        format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
        sha: sha.to_string(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: config.ci_cost_workflow_hash(),
        image: "alpine:3".to_string(),
        step: "ci".to_string(),
        conclusion: forge_core::StepConclusion::Success,
        tests_collected: 1,
        tests_executed: 1,
        tests_skipped: 0,
        recorded_at: 1,
        receipt: None,
        selection: Vec::new(),
        profile: None,
        job_evidence: None,
        sandbox,
        prefetch: None,
        package_selection: None,
        trace_id: None,
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: Vec::new(),
        infrastructure_class: None,
        attempts: Vec::new(),
    }
}

#[test]
fn show_feature_names_the_recorded_backend_and_uid() {
    let root = scratch("tier");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".forgectl.yaml"), MANIFEST).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "manifest"]);
    let new_sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "old"]);
    let old_sha = git(&repo, &["rev-parse", "HEAD"]);
    let store = root.join("proj.plan");
    for (id, branch) in [("new", "new"), ("old", "old")] {
        let o = forgectl(
            &root,
            &repo,
            &store,
            Some("plan"),
            &["add-feature", id, "work", branch],
        );
        assert!(o.status.success(), "add-feature: {o:?}");
    }
    let mut db = forge_core::Database::load(&store).unwrap();
    db.features.get_mut("new").unwrap().branch_sha = Some(new_sha.clone());
    db.features.get_mut("old").unwrap().branch_sha = Some(old_sha.clone());
    db.save(&store).unwrap();
    forge_core::plan::results::write_step_result(
        &store,
        &record(
            &new_sha,
            Some(forge_core::ci_backend::SandboxRecord {
                backend: "docker".to_string(),
                uid: 1003,
                gid: 1004,
            }),
        ),
    )
    .unwrap();
    forge_core::plan::results::write_step_result(&store, &record(&old_sha, None)).unwrap();

    let line = ci_line(&forgectl(
        &root,
        &repo,
        &store,
        None,
        &["show-feature", "new"],
    ));
    assert!(
        line.ends_with(" sandbox=docker uid=1003 gid=1004"),
        "{line}"
    );
    let line = ci_line(&forgectl(
        &root,
        &repo,
        &store,
        None,
        &["show-feature", "old"],
    ));
    assert!(line.ends_with(" sandbox=unrecorded"), "{line}");
    let _ = std::fs::remove_dir_all(&root);
}

/// `ci-infrastructure-failure-classes-and-per-check-outcomes`: the real
/// `forgectl show-feature` names the infrastructure class on the CI line,
/// lists both attempts of a rerun, and prints the failing checks of the
/// per-check record stored on the CI result, and only the failing ones.
#[test]
fn show_feature_prints_the_failing_checks_the_class_and_both_attempts() {
    let root = scratch("checks");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".forgectl.yaml"), MANIFEST).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "manifest"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let store = root.join("proj.plan");
    let o = forgectl(
        &root,
        &repo,
        &store,
        Some("plan"),
        &["add-feature", "red", "work", "red"],
    );
    assert!(o.status.success(), "add-feature: {o:?}");
    let mut db = forge_core::Database::load(&store).unwrap();
    let f = db.features.get_mut("red").unwrap();
    f.branch_sha = Some(sha.clone());
    f.ci_infrastructure_class = Some("lost".to_string());
    db.save(&store).unwrap();

    let check = |package: &str, binary: &str, passed, failed| forge_core::CheckOutcome {
        package: package.to_string(),
        test_binary: binary.to_string(),
        passed,
        failed,
        ignored: 0,
    };
    let attempt = |n, conclusion, run: &str| forge_core::plan::results::StepAttempt {
        attempt: n,
        conclusion,
        recorded_at: n as u64,
        infrastructure_class: Some("lost".to_string()),
        run_id: Some(run.to_string()),
    };
    let mut r = record(&sha, None);
    r.conclusion = forge_core::StepConclusion::Failure;
    r.infrastructure_class = Some("lost".to_string());
    r.per_check = vec![
        check("forge-ci", "forge_ci (src/lib.rs)", 12, 0),
        check("forgectl", "binary (tests/binary_tests.rs)", 40, 2),
    ];
    r.attempts = vec![
        attempt(1, forge_core::StepConclusion::Interrupted, "run-a"),
        attempt(2, forge_core::StepConclusion::Failure, "run-b"),
    ];
    forge_core::plan::results::write_step_result(&store, &r).unwrap();

    let o = forgectl(&root, &repo, &store, None, &["show-feature", "red"]);
    let line = ci_line(&o);
    assert!(line.contains(" infrastructure=lost "), "{line}");
    assert!(!line.contains("interrupted=true"), "{line}");
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(
        text.contains("  CI attempt 1: interrupted infrastructure=lost run=run-a\n"),
        "{text}"
    );
    assert!(
        text.contains("  CI attempt 2: failure infrastructure=lost run=run-b\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "  CI failing check: binary (tests/binary_tests.rs) in package forgectl \
             (2 failed, 40 passed, 0 ignored)\n"
        ),
        "{text}"
    );
    assert!(
        !text.contains("forge_ci (src/lib.rs)"),
        "a passing check is not printed: {text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
