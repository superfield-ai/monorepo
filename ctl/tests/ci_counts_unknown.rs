//! `ci-shell-gate-writes-no-test-report-reads-as-executed-zero`, proven with
//! the real `forgectl` binary: a green CI record whose command wrote no
//! `FORGECTL_CI_REPORT` (collected 0) prints `collected=unknown
//! executed=unknown` and names the report in `show-feature` and
//! `check-merge-ready`. A record with counts prints the numbers.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const UNKNOWN: &str = "collected=unknown executed=unknown (no FORGECTL_CI_REPORT report)";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-ci-counts-unknown-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) {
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
}

fn ok(dir: &Path, store: &Path, xdg: &Path, args: &[&str]) -> String {
    let out: Output = crate::support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("the forgectl binary must be runnable");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{:?} failed:\nstdout:\n{}\nstderr:\n{}",
        args,
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

#[test]
fn a_green_run_with_no_report_prints_unknown_and_a_reported_run_prints_numbers() {
    let root = scratch("counts");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = repo.join("proj.plan");

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["checkout", "-q", "-b", "feature/gate"]);
    std::fs::write(repo.join("gate.rs"), "fn gate() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "gate"]);
    git(&repo, &["checkout", "-q", "main"]);

    // `set-ci` is gate-family, so the fixture needs a flowd that grants it.
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-ci"], None);
    let xdg = xdg_config_home_for(&socket);
    for args in [
        &["add-feature", "gate", "a shell gate", "feature/gate"][..],
        &["set-criteria", "gate", "--criterion", "the gate runs"],
        &["sync-branch", "gate"],
        // Green, and no report: both counts stay 0.
        &["set-ci", "gate", "--green", "true"],
    ] {
        ok(&repo, &store, &xdg, args);
    }

    let shown = ok(&repo, &store, &xdg, &["show-feature", "gate"]);
    let ci_line = shown
        .lines()
        .find(|l| l.trim_start().starts_with("CI: green="))
        .unwrap_or_else(|| panic!("no CI line:\n{shown}"));
    assert!(ci_line.contains("green=true"), "{ci_line}");
    assert!(ci_line.contains(UNKNOWN), "{ci_line}");
    assert!(!ci_line.contains("collected=0"), "{ci_line}");
    assert!(!ci_line.contains("executed=0"), "{ci_line}");

    let answer = ok(&repo, &store, &xdg, &["check-merge-ready", "gate"]);
    assert!(
        answer.contains(&format!("gate: CI {UNKNOWN}")),
        "check-merge-ready must say unknown:\n{answer}"
    );
    assert!(!answer.contains("collected=0"), "{answer}");

    // A report with counts prints the numbers, as before.
    ok(
        &repo,
        &store,
        &xdg,
        &["set-ci", "gate", "--collected", "12", "--executed", "11"],
    );
    let shown = ok(&repo, &store, &xdg, &["show-feature", "gate"]);
    assert!(
        shown.contains("collected=12 executed=11 skipped=0"),
        "{shown}"
    );
    assert!(!shown.contains("unknown executed"), "{shown}");
    let answer = ok(&repo, &store, &xdg, &["check-merge-ready", "gate"]);
    assert!(
        answer.contains("gate: CI collected=12 executed=11 skipped=0"),
        "{answer}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
