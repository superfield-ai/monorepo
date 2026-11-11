//! `forgectl-external-plan-dependency`, proven at the merge gate with the
//! real `forgectl` binary: a feature whose CI is green but which waits on
//! another plan's feature does not merge until that dependency is resolved
//! with evidence.
//!
//! `check-merge-ready` answers a question, so it exits 0 for "not ready" by
//! contract (`docs/architecture.md`, "Refused (6) versus a negative answer
//! (0)", and `operation_exit_codes.rs`). The refusal with a nonzero exit is
//! `merge-feature`'s, the command that was asked to merge. This test asserts
//! both: the answer names `external-dependency-unresolved` and the ref, and
//! the merge is refused with exit 6 naming the same.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const EXIT_REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-external-dep-gate-{}-{}",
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

fn forgectl(dir: &Path, store: &Path, xdg: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(dir: &Path, store: &Path, xdg: &Path, args: &[&str]) -> Output {
    let out = forgectl(dir, store, xdg, args);
    assert!(
        out.status.success(),
        "{:?} failed:\nstdout:\n{}\nstderr:\n{}",
        args,
        stdout(&out),
        stderr(&out)
    );
    out
}

#[test]
fn external_dependency_unresolved_blocks_the_merge_gate_until_resolved() {
    let root = scratch("gate");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = repo.join("proj.plan");

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["checkout", "-q", "-b", "feature/ui"]);
    std::fs::write(repo.join("ui.rs"), "fn page() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "ui"]);
    git(&repo, &["checkout", "-q", "main"]);

    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if the set-ci round trip is removed, drop the set-ci
    // grant and this comment; keep the scratch flowd and xdg, since the merge-feature step below still passes xdg.
    // `set-ci` is gate-family, so the fixture needs a flowd that grants it.
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-ci"], None);
    let xdg = xdg_config_home_for(&socket);
    for args in [
        &[
            "add-feature",
            "ui",
            "the login page needs the web form",
            "feature/ui",
        ][..],
        &["set-criteria", "ui", "--criterion", "login page renders"],
        &["sync-branch", "ui"],
        &["set-ci", "ui", "--green", "true", "--executed", "1"],
        &["add-external-dependency", "ui", "--on", "web:login-form"],
    ] {
        ok(&repo, &store, &xdg, args);
    }

    // The answer: not ready, the reason and the ref named. Exit 0 by contract.
    let answer = ok(&repo, &store, &xdg, &["check-merge-ready", "ui"]);
    let text = stdout(&answer);
    assert!(text.contains("ui: NOT ready"), "{text}");
    assert!(text.contains("external-dependency-unresolved"), "{text}");
    assert!(
        text.contains("external-dependency-unresolved: web:login-form"),
        "the answer must name the ref:\n{text}"
    );
    assert!(
        !text.contains("checks-not-green"),
        "CI is green; the external dependency is the only reason:\n{text}"
    );

    // The gate: merge-feature refuses with a nonzero exit, naming the ref.
    let merge = forgectl(&repo, &store, &xdg, &["merge-feature", "ui", "--no-push"]);
    assert_eq!(
        merge.status.code(),
        Some(EXIT_REFUSED),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&merge),
        stderr(&merge)
    );
    assert!(
        stderr(&merge).contains("external-dependency-unresolved: web:login-form"),
        "{}",
        stderr(&merge)
    );
    assert!(!stdout(&merge).contains("Merged"), "{}", stdout(&merge));

    // Empty evidence does not resolve it.
    let empty = forgectl(
        &repo,
        &store,
        &xdg,
        &[
            "resolve-external-dependency",
            "ui",
            "--on",
            "web:login-form",
            "--evidence",
            "",
        ],
    );
    assert_eq!(
        empty.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        stdout(&empty)
    );
    let still = ok(&repo, &store, &xdg, &["check-merge-ready", "ui"]);
    assert!(
        stdout(&still).contains("external-dependency-unresolved"),
        "{}",
        stdout(&still)
    );

    // Resolved with evidence, the gate passes.
    ok(
        &repo,
        &store,
        &xdg,
        &[
            "resolve-external-dependency",
            "ui",
            "--on",
            "web:login-form",
            "--evidence",
            "web merged login-form at 4f5e6d",
        ],
    );
    let ready = ok(&repo, &store, &xdg, &["check-merge-ready", "ui"]);
    assert!(
        stdout(&ready).contains("ui: READY to merge"),
        "{}",
        stdout(&ready)
    );
    assert!(
        !stdout(&ready).contains("external-dependency-unresolved"),
        "{}",
        stdout(&ready)
    );

    let _ = std::fs::remove_dir_all(&root);
}
