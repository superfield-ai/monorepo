//! `ci-run-outlives-submitter`, at the CLI boundary: a run whose submitter
//! died left only flowd's run-ledger line. `sync-branch`, `check-merge-ready`
//! and `merge-feature` ask flowd for it over the socket and adopt a passing
//! line for the branch head and the current workflow hash. Nothing else is
//! adopted, and an old flowd is named, never silently skipped.
//!
//! The real `forgectl` binary, a real in-process flowd, a scratch repo. The
//! ledger lines are written the way flowd writes them after a step finishes,
//! which is the state a dead submitter leaves behind.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{
    start_scratch_flowd_granting, unreachable_flowd_socket, xdg_config_home_for,
};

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
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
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

/// A repo with one feature branch carrying a commit, its plan store at
/// `proj.plan` (so the ledger project is `proj`), synced once. Returns the
/// repo and the branch head sha.
fn repo_with_feature(base: &Path, xdg: &Path) -> (PathBuf, String) {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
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
    ] {
        let out = forgectl(&repo, xdg, &args);
        assert!(out.status.success(), "{args:?}: {}", both(&out));
    }
    let sha = git(&repo, &["rev-parse", "feature/auth"]);
    (repo, sha)
}

fn ledger_line(log_root: &Path, sha: &str, workflow_hash: &str, exit: i32, run_id: &str) {
    ledger_line_from(log_root, sha, workflow_hash, exit, run_id, None);
}

fn ledger_line_from(
    log_root: &Path,
    sha: &str,
    workflow_hash: &str,
    exit: i32,
    run_id: &str,
    source: Option<&str>,
) {
    forge_flowd::ledger::append(
        log_root,
        &forge_flowd::ledger::RunLedgerLine {
            ts: forge_flowd::ledger::now_ts(),
            run_id: run_id.to_string(),
            uid: 0,
            project: "proj".to_string(),
            sha: sha.to_string(),
            workflow_hash: workflow_hash.to_string(),
            step_id: "ci".to_string(),
            exit_code: Some(exit),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: forge_flowd::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: source.map(str::to_string),
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();
}

fn ci_green(repo: &Path, xdg: &Path) -> bool {
    let out = forgectl(repo, xdg, &["show-feature", "auth"]);
    both(&out).contains("CI: green=true")
}

/// The test plan: a passing line flowd recorded for the branch head, with the
/// submitter gone, is adopted by `check-merge-ready`. Before it, a line under
/// another hash and a failing line are each refused by name and leave the
/// record unchanged.
#[test]
fn a_passing_ledger_line_is_adopted_and_nothing_else_is() {
    let (socket, log_root) = start_scratch_flowd_granting(&[], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, sha) = repo_with_feature(&base, &xdg);
    let hash = forge_core::config::Config::default().ci_cost_workflow_hash();

    // No line at all.
    let out = forgectl(&repo, &xdg, &["sync-branch", "auth"]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        both(&out).contains("ledger: not adopted") && both(&out).contains("has no line"),
        "{}",
        both(&out)
    );
    assert!(!ci_green(&repo, &xdg));

    // A passing line under a different workflow hash.
    ledger_line(&log_root, &sha, "some-other-hash", 0, "run-other-hash");
    let out = forgectl(&repo, &xdg, &["check-merge-ready", "auth"]);
    assert!(
        both(&out).contains("workflow hash mismatch") && both(&out).contains("checks-not-green"),
        "{}",
        both(&out)
    );
    assert!(!ci_green(&repo, &xdg));

    // A failing line under the current hash.
    ledger_line(&log_root, &sha, &hash, 1, "run-failed");
    let out = forgectl(&repo, &xdg, &["sync-branch", "auth"]);
    assert!(
        both(&out).contains("did not pass") && both(&out).contains("run-failed"),
        "{}",
        both(&out)
    );
    assert!(!ci_green(&repo, &xdg));

    // The run that outlived its submitter passed: adopted, naming its source.
    ledger_line(&log_root, &sha, &hash, 0, "run-outlived-submitter");
    let out = forgectl(&repo, &xdg, &["check-merge-ready", "auth"]);
    let text = both(&out);
    assert!(
        text.contains("adopted from flowd ledger: run_id=run-outlived-submitter"),
        "{text}"
    );
    assert!(!text.contains("checks-not-green"), "{text}");
    assert!(ci_green(&repo, &xdg), "the adoption must be saved");
    // The line carries no profile mark: the label says unknown, never full.
    assert!(text.contains("profile=unknown"), "{text}");
    assert!(text.contains("(ci profile: unknown)"), "{text}");
    assert!(!text.contains("full"), "{text}");

    // The adopted record names the branch head it is about.
    let shown = both(&forgectl(&repo, &xdg, &["show-feature", "auth"]));
    assert!(
        shown.contains(&format!("sha={}", &sha[..7])) || shown.contains(&sha),
        "{shown}"
    );
}

/// An old flowd that does not know `ledger_verdict` answers "unknown request
/// kind". The client names it, rather than treating it as "no line".
#[test]
fn an_old_flowd_is_named_never_silently_skipped() {
    let (socket, _log_root) = start_scratch_flowd_granting(&[], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let (repo, _sha) = repo_with_feature(&base, &xdg);

    let old = unreachable_flowd_socket();
    let listener = std::os::unix::net::UnixListener::bind(&old).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = forge_core::bound::wire::read_frame(&mut stream);
            let answer = serde_json::json!({
                "kind": "error",
                "error_kind": "protocol",
                "message": "unknown request kind 'ledger_verdict' (this flowd implements: \
                            run_step, gate, grants_list, server_info)",
            });
            let _ =
                forge_core::bound::wire::write_frame(&mut stream, answer.to_string().as_bytes());
        }
    });
    let old_xdg = xdg_config_home_for(&old);
    let out = forgectl(&repo, &old_xdg, &["sync-branch", "auth"]);
    assert!(
        both(&out).contains("flowd too old for ledger adoption"),
        "{}",
        both(&out)
    );
    assert!(!ci_green(&repo, &old_xdg));
    let _ = std::fs::remove_file(&old);
}

/// The coordinator's guard: a passing docs-profile line is adopted, with
/// `profile=docs` shown, only for a diff the docs profile covers. The same
/// line for a branch that touches code is refused by name.
#[test]
fn a_docs_profile_line_is_adopted_only_for_a_docs_only_diff() {
    let (socket, log_root) = start_scratch_flowd_granting(&[], None);
    let base = socket.parent().unwrap().to_path_buf();
    let xdg = xdg_config_home_for(&socket);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  command: 'true'\n  profiles:\n    - name: docs\n      when_only: ['docs/**']\n      command: 'true'\n",
    )
    .unwrap();
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    for (branch, path) in [
        ("feature/code", "auth.rs"),
        ("feature/docs", "docs/guide.md"),
    ] {
        git(&repo, &["checkout", "-q", "-b", branch]);
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join(path), "x\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", branch]);
        git(&repo, &["checkout", "-q", "main"]);
    }
    for args in [
        vec!["add-feature", "code", "code change", "feature/code"],
        vec!["set-criteria", "code", "--criterion", "works"],
        vec!["add-feature", "docs", "docs change", "feature/docs"],
        vec!["set-criteria", "docs", "--criterion", "reads well"],
    ] {
        let out = forgectl(&repo, &xdg, &args);
        assert!(out.status.success(), "{args:?}: {}", both(&out));
    }
    let code_sha = git(&repo, &["rev-parse", "feature/code"]);
    let docs_sha = git(&repo, &["rev-parse", "feature/docs"]);

    // Learn the current hash from the client's own mismatch message.
    ledger_line(&log_root, &code_sha, "probe-hash", 0, "run-probe");
    let probe = both(&forgectl(&repo, &xdg, &["sync-branch", "code"]));
    let hash = probe
        .split("the current hash is ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no hash in: {probe}"))
        .to_string();

    let source = "the project file ci-profile=docs";
    ledger_line_from(
        &log_root,
        &code_sha,
        &hash,
        0,
        "run-docs-on-code",
        Some(source),
    );
    let out = both(&forgectl(&repo, &xdg, &["check-merge-ready", "code"]));
    assert!(
        out.contains("profile-outside-diff") && out.contains("auth.rs"),
        "{out}"
    );
    assert!(out.contains("checks-not-green"), "{out}");
    let shown = both(&forgectl(&repo, &xdg, &["show-feature", "code"]));
    assert!(shown.contains("CI: green=false"), "{shown}");

    ledger_line_from(&log_root, &docs_sha, &hash, 0, "run-docs", Some(source));
    let out = both(&forgectl(&repo, &xdg, &["sync-branch", "docs"]));
    assert!(
        out.contains("adopted from flowd ledger: run_id=run-docs") && out.contains("profile=docs"),
        "{out}"
    );
    let ready = both(&forgectl(&repo, &xdg, &["check-merge-ready", "docs"]));
    assert!(ready.contains("(ci profile: docs)"), "{ready}");
    assert!(!ready.contains("checks-not-green"), "{ready}");
}
