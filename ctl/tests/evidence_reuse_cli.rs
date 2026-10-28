//! `ci-per-check-evidence-carry-forward`: the real `forgectl show-feature`
//! prints the shadow record beside the head's CI result, and
//! `forgectl ci evidence-reuse` reports the sample. Trunk asks for `enforce`,
//! and both say it acts as shadow and gates nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

const MANIFEST: &str =
    "ci:\n  command: 'true'\n  image: 'alpine:3'\n  evidence_reuse:\n    mode: enforce\n";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-evidence-reuse-cli-{}-{}",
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

fn forgectl(repo: &Path, store: &Path, caps: Option<&str>, args: &[&str]) -> Output {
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

fn key(sha: &str) -> forge_core::plan::results::ResultKey {
    let config = forge_core::config::Config {
        ci_command: forge_core::config::Resolved {
            value: "true".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    forge_core::plan::results::ResultKey {
        sha: sha.to_string(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: config.ci_cost_workflow_hash(),
        image: "alpine:3".to_string(),
    }
}

#[test]
fn show_feature_and_the_report_print_the_shadow_record_and_activate_nothing() {
    use forge_core::evidence_reuse::*;
    let root = scratch("show");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".forgectl.yaml"), MANIFEST).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "manifest"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let store = root.join("proj.plan");
    let o = forgectl(
        &repo,
        &store,
        Some("plan"),
        &["add-feature", "x", "work", "x"],
    );
    assert!(o.status.success(), "add-feature: {o:?}");
    let mut db = forge_core::Database::load(&store).unwrap();
    db.features.get_mut("x").unwrap().branch_sha = Some(sha.clone());
    db.save(&store).unwrap();

    let check = |package: &str, decision, outcome: &str| CheckDecision {
        check: format!("{package}/{package} (src/lib.rs)"),
        package: package.to_string(),
        decision,
        reason: "r".to_string(),
        fingerprint: Some("f".to_string()),
        outcome: outcome.to_string(),
    };
    let record = ReuseRecord {
        mode: "shadow".to_string(),
        requested: ReuseMode::Enforce,
        gates: false,
        note: Some(ENFORCE_NOT_ACTIVATED.to_string()),
        sha: sha.clone(),
        run_id: Some("run-2".to_string()),
        recorded_at: 2_000,
        queued: false,
        fingerprints: InputFingerprints::default(),
        source_sha: Some("0123456789abcdef".to_string()),
        source_run: Some("run-1".to_string()),
        precondition: None,
        compared: true,
        checks: vec![
            check("a", Decision::Reuse, "passed"),
            check("b", Decision::Rerun, "passed"),
            check("c", Decision::Reuse, "failed"),
        ],
        misses: vec![ReuseMiss {
            check: "c/c (src/lib.rs)".to_string(),
            package: "c".to_string(),
            fingerprint: "f".to_string(),
        }],
    };
    forge_core::plan::results::write_beside(&store, &key(&sha), RECORD_FILE, &record).unwrap();

    let shown = forgectl(&repo, &store, None, &["show-feature", "x"]);
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(
        text.contains(
            "  CI evidence reuse: shadow (requested enforce, gates nothing): would reuse 2 of 3 checks from the green at 0123456789ab (run run-1); 1 rerun; 1 miss(es)"
        ),
        "{text}"
    );
    assert!(
        text.contains("  CI evidence reuse note: enforce is requested but not activated"),
        "{text}"
    );
    assert!(
        text.contains("  CI evidence reuse miss: c/c (src/lib.rs) (reuse disabled for c)"),
        "{text}"
    );

    let report = forgectl(&repo, &store, None, &["ci", "evidence-reuse"]);
    assert!(report.status.success(), "{report:?}");
    let text = String::from_utf8_lossy(&report.stdout);
    assert!(
        text.contains("evidence reuse mode on trunk: enforce"),
        "{text}"
    );
    assert!(
        text.contains("residual payoff: 2 of 3 required check(s) would have carried"),
        "{text}"
    );
    assert!(text.contains("miss: c/c (src/lib.rs) at"), "{text}");
    assert!(
        text.contains("enforce: not activated; the sample does not meet the bar yet"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
