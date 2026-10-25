//! `workctl-independent-reviewer-readonly-verdict`, at the CLI boundary: an
//! independent reviewer's reply is stored by `forgectl set-review
//! --verdict-file` beside the sha it reviewed, and `check-merge-ready` refuses
//! a feature whose verdict is missing, malformed, for an older sha, or failing,
//! once `ci.require_independent_review` is set.
//!
//! The real `forgectl` binary, a real in-process flowd that grants
//! `set-review`, a scratch repo.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const PASS: &str = r#"{"pass": true, "findings": []}"#;
const FAIL: &str = r#"{"pass": false, "findings": [{"cites": "criterion 1", "file": "auth.rs", "problem": "login is a stub", "fix": "implement it"}]}"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed:\n{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn forgectl(repo: &Path, xdg: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .current_dir(repo)
        .arg("--db")
        .arg(repo.join("proj.plan"))
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CAPS")
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A repo whose project config requires the independent review, with one
/// feature branch carrying a commit. Returns the repo and the branch head.
fn repo_requiring_review(base: &Path, xdg: &Path) -> (PathBuf, String) {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  require_independent_review: true\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["checkout", "-q", "-b", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "auth"]);
    git(&repo, &["checkout", "-q", "main"]);
    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        vec!["sync-branch", "auth"],
    ] {
        let out = forgectl(&repo, xdg, &args);
        assert!(out.status.success(), "{args:?}: {}", both(&out));
    }
    let sha = git(&repo, &["rev-parse", "feature/auth"]);
    (repo, sha)
}

fn store_verdict(repo: &Path, xdg: &Path, verdict: &str, text: &str, sha: &str) -> Output {
    let file = repo.join("verdict.json");
    std::fs::write(&file, text).unwrap();
    forgectl(
        repo,
        xdg,
        &[
            "set-review",
            "auth",
            verdict,
            "--verdict-file",
            file.to_str().unwrap(),
            "--sha",
            sha,
        ],
    )
}

fn reasons(repo: &Path, xdg: &Path) -> String {
    both(&forgectl(repo, xdg, &["check-merge-ready", "auth"]))
}

/// The test plan's merge-gate cases, in the order a feature meets them: no
/// verdict, an unreadable one, one for an older sha, a failing one that reaches
/// the fix round with its citations, and the passing one that clears the gate.
#[test]
fn the_merge_gate_refuses_a_missing_malformed_stale_or_failing_verdict() {
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-review"], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, sha) = repo_requiring_review(&base, &xdg);

    // Missing.
    let text = reasons(&repo, &xdg);
    assert!(text.contains("independent-review-missing"), "{text}");

    // Malformed: prose is unknown, never a pass. The ledger word the caller
    // gave does not matter: the gate reads the stored text.
    let out = store_verdict(&repo, &xdg, "pass", "LGTM, ship it", &sha);
    assert!(out.status.success(), "{}", both(&out));
    assert!(both(&out).contains("malformed"), "{}", both(&out));
    let text = reasons(&repo, &xdg);
    assert!(text.contains("independent-review-malformed"), "{text}");
    assert!(!text.contains("independent-review-missing"), "{text}");

    // A fail that cites nothing is malformed too: a finding with no citation
    // is not a finding.
    let uncited = r#"{"pass": false, "findings": [{"problem": "bad"}]}"#;
    store_verdict(&repo, &xdg, "fail", uncited, &sha);
    assert!(reasons(&repo, &xdg).contains("independent-review-malformed"));

    // Stale: a passing verdict for a sha that is no longer the head.
    let old = "0000000000000000000000000000000000000000";
    let out = store_verdict(&repo, &xdg, "pass", PASS, old);
    assert!(out.status.success(), "{}", both(&out));
    let text = reasons(&repo, &xdg);
    assert!(text.contains("independent-review-stale"), "{text}");
    assert!(!text.contains("independent-review-fail"), "{text}");

    // Failing, for the head: refused, and the citations are what show-feature
    // hands the fix round.
    store_verdict(&repo, &xdg, "fail", FAIL, &sha);
    let text = reasons(&repo, &xdg);
    assert!(text.contains("independent-review-fail"), "{text}");
    assert!(!text.contains("independent-review-stale"), "{text}");
    let shown = both(&forgectl(&repo, &xdg, &["show-feature", "auth"]));
    assert!(
        shown.contains("Independent review: fail") && shown.contains("criterion 1"),
        "{shown}"
    );

    // Passing, for the head: none of the independent reasons remain.
    store_verdict(&repo, &xdg, "pass", PASS, &sha);
    let text = reasons(&repo, &xdg);
    assert!(!text.contains("independent-review"), "{text}");
    assert!(
        both(&forgectl(&repo, &xdg, &["show-feature", "auth"]))
            .contains("Independent review: pass"),
        "show-feature must say what is stored"
    );

    // A later commit invalidates it.
    git(&repo, &["checkout", "-q", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() { /* real */ }\n").unwrap();
    git(&repo, &["commit", "-qam", "more"]);
    git(&repo, &["checkout", "-q", "main"]);
    forgectl(&repo, &xdg, &["sync-branch", "auth"]);
    let text = reasons(&repo, &xdg);
    assert!(text.contains("independent-review-stale"), "{text}");
}

/// The gate is opt-in: a project that has not asked for it sees no new reason.
#[test]
fn a_project_that_did_not_ask_for_the_independent_review_sees_no_new_reason() {
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-review"], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, _sha) = repo_requiring_review(&base, &xdg);
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  require_test_evidence: false\n",
    )
    .unwrap();
    let text = reasons(&repo, &xdg);
    assert!(!text.contains("independent-review"), "{text}");
}

/// `--verdict-file` and `--sha` come together: a reply with no sha could not be
/// bound to what was reviewed, so the command refuses it.
#[test]
fn a_verdict_file_without_its_sha_is_refused() {
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-review"], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, _sha) = repo_requiring_review(&base, &xdg);
    let file = repo.join("verdict.json");
    std::fs::write(&file, PASS).unwrap();
    let out = forgectl(
        &repo,
        &xdg,
        &[
            "set-review",
            "auth",
            "pass",
            "--verdict-file",
            file.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success(), "{}", both(&out));
    assert!(both(&out).contains("--sha"), "{}", both(&out));
}

/// An unreadable or oversized file is refused, not stored as an unknown.
#[test]
fn a_verdict_file_that_cannot_be_read_is_refused() {
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-review"], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, sha) = repo_requiring_review(&base, &xdg);
    let out = forgectl(
        &repo,
        &xdg,
        &[
            "set-review",
            "auth",
            "pass",
            "--verdict-file",
            "no-such-file.json",
            "--sha",
            &sha,
        ],
    );
    assert!(!out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains("cannot read the verdict file"),
        "{}",
        both(&out)
    );
    let big = repo.join("big.json");
    std::fs::write(&big, vec![b'x'; 70 * 1024]).unwrap();
    let out = forgectl(
        &repo,
        &xdg,
        &[
            "set-review",
            "auth",
            "pass",
            "--verdict-file",
            big.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert!(!out.status.success(), "{}", both(&out));
    assert!(both(&out).contains("at most"), "{}", both(&out));
    assert!(reasons(&repo, &xdg).contains("independent-review-missing"));
}
