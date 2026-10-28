//! `ci-flake-audit-and-recheck-log`: the real `forgectl flake-audit` against
//! a scratch plan store. An audit opens only on a mixed outcome of a test
//! trunk passed, a receipt `ci/flake-grade.py` wrote grades it, only a flaky
//! grade skips, the plan views print every open audit, an expired audit
//! fails the gate, and retiring needs `replan`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// A receipt the monorepo's `ci/flake-grade.py` wrote: the candidate passed
/// six times, trunk passed four times and failed twice, with no code change.
const FLAKY_RECEIPT: &str = include_str!("fixtures/flake_grade_receipt.json");
const TEST: &str = "binary::store_lock::two_writers_take_turns";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-flake-audit-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {o:?}");
}

struct Plan {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
}

impl Plan {
    fn new(name: &str) -> Plan {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  command: 'true'\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "manifest"]);
        let plan = Plan {
            store: root.join("proj.plan"),
            root,
            repo,
        };
        for id in ["repair", "candidate", "other"] {
            let o = plan.run(Some("plan"), &["add-feature", id, "work", id]);
            assert!(o.status.success(), "add-feature: {o:?}");
        }
        plan
    }

    fn run(&self, caps: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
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

    fn open(&self, extra: &[&str], trunk: &str) -> Output {
        let mut args = vec![
            "flake-audit",
            "open",
            "store-lock",
            "--test",
            TEST,
            "--package",
            "forgectl",
            "--feature",
            "repair",
            "--candidate",
            "candidate",
            "--outcome",
            "pass",
            "--outcome",
            "fail",
            "--trunk-outcome",
            trunk,
        ];
        args.extend_from_slice(extra);
        self.run(Some("plan"), &args)
    }

    fn receipt(&self, name: &str, text: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }

    fn audit_file(&self) -> PathBuf {
        self.store.join("flake-audits/store-lock.yaml")
    }
}

impl Drop for Plan {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_test_red_on_trunk_opens_no_audit_and_a_mixed_outcome_on_a_passing_one_does() {
    let plan = Plan::new("open");
    let o = plan.open(&[], "fail");
    assert!(!o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("trunk regression"), "{}", out(&o));
    assert!(!plan.audit_file().exists(), "a refused open writes nothing");

    let o = plan.open(&[], "pass");
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("stays required"), "{}", out(&o));
    let text = std::fs::read_to_string(plan.audit_file()).expect("the audit is a plan file");
    assert!(text.contains("repair_feature: 'repair'"), "{text}");
    // The candidate that tripped it waits for the grade; other work does not.
    let o = plan.run(None, &["check-merge-ready", "candidate"]);
    assert!(out(&o).contains("flake-audit-grading"), "{}", out(&o));
    let o = plan.run(None, &["check-merge-ready", "other"]);
    assert!(!out(&o).contains("flake-audit-grading"), "{}", out(&o));
}

#[test]
fn a_flaky_receipt_from_ci_flake_grade_puts_the_skip_in_force_and_every_view_prints_it() {
    let plan = Plan::new("grade");
    assert!(plan.open(&[], "pass").status.success());
    let receipt = plan.receipt("grade.json", FLAKY_RECEIPT);
    let o = plan.run(
        Some("plan"),
        &["flake-audit", "grade", "store-lock", "--receipt", &receipt],
    );
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("graded flaky"), "{}", out(&o));
    assert!(
        out(&o).contains("provisional skip is in force"),
        "{}",
        out(&o)
    );

    let banner = "flake audit store-lock: binary::store_lock::two_writers_take_turns [skipped] age 0d, owner repair, expires";
    for args in [
        &["show-plan"][..],
        &["show-feature", "other"],
        &["check-merge-ready", "other"],
    ] {
        let o = plan.run(None, args);
        let text = out(&o);
        assert!(
            text.contains("FLAKE AUDITS: 1 open, 1 provisional skip(s) in force"),
            "{args:?}: {text}"
        );
        assert!(text.contains(banner), "{args:?}: {text}");
        assert!(text.contains("recheck log 0"), "{args:?}: {text}");
    }
    let o = plan.run(None, &["flake-audit", "show", "store-lock"]);
    assert!(out(&o).contains("grade flaky"), "{}", out(&o));
    assert!(
        out(&o).contains("trunk 4 pass, 2 fail, 0 infra"),
        "{}",
        out(&o)
    );
}

/// Defeat run: a candidate that makes a stable test flaky is refused a skip.
#[test]
fn defeat_a_candidate_that_makes_a_stable_test_flaky_is_refused_a_skip() {
    let plan = Plan::new("defeat-skip");
    assert!(plan.open(&[], "pass").status.success());
    let run = |tree: &str, outcome: &str| {
        format!(r#"{{"tree":"{tree}","mode":"alone","outcome":"{outcome}"}}"#)
    };
    let runs = [
        run("candidate", "pass"),
        run("candidate", "fail"),
        run("trunk", "pass"),
        run("trunk", "pass"),
    ]
    .join(",");
    let receipt = plan.receipt(
        "regression.json",
        &format!(r#"{{"test":"{TEST}","runs":[{runs}]}}"#),
    );
    let o = plan.run(
        Some("plan"),
        &["flake-audit", "grade", "store-lock", "--receipt", &receipt],
    );
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("graded deterministic"), "{}", out(&o));
    assert!(out(&o).contains("candidate regression"), "{}", out(&o));
    let o = plan.run(None, &["show-plan"]);
    assert!(
        !out(&o).contains("FLAKE AUDITS"),
        "no skip, no open audit: {}",
        out(&o)
    );
    let o = plan.run(None, &["flake-audit", "list"]);
    assert!(out(&o).contains("[closed: deterministic]"), "{}", out(&o));
}

/// Defeat run: an expired audit fails the gate, for every feature but its
/// own repair.
#[test]
fn defeat_an_expired_audit_fails_the_gate() {
    let plan = Plan::new("defeat-expiry");
    assert!(plan
        .open(&["--expires", "2020-01-01"], "pass")
        .status
        .success());
    let o = plan.run(None, &["check-merge-ready", "other"]);
    assert!(out(&o).contains("flake-audit-expired"), "{}", out(&o));
    assert!(out(&o).contains("(EXPIRED)"), "{}", out(&o));
    let o = plan.run(None, &["check-merge-ready", "repair"]);
    assert!(!out(&o).contains("flake-audit-expired"), "{}", out(&o));
    let o = plan.run(None, &["flake-audit", "list"]);
    assert!(
        out(&o).contains("expires 2020-01-01 (EXPIRED)"),
        "{}",
        out(&o)
    );
}

#[test]
fn retiring_a_test_needs_replan_and_closes_the_log_without_reruns() {
    let plan = Plan::new("retire");
    assert!(plan.open(&[], "pass").status.success());
    let retire = [
        "flake-audit",
        "retire",
        "store-lock",
        "--reason",
        "deleted with its feature",
    ];
    let o = plan.run(Some("spec,plan"), &retire);
    assert!(!o.status.success(), "retire must need replan: {}", out(&o));
    let o = plan.run(Some("replan"), &retire);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("closed without reruns"), "{}", out(&o));
    let o = plan.run(None, &["check-merge-ready", "candidate"]);
    assert!(!out(&o).contains("flake-audit"), "{}", out(&o));
}
