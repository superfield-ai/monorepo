//! `e2e-case-record-out-of-repo-root`, the guard on the committed CI
//! configuration: contextctl's continuation e2e test used to write
//! `continuation-e2e-cases.md` beside the run's CI report, which forgectl
//! puts in the worktree root — so every run left an untracked file in the
//! checkout and could dirty a worktree before a merge. The record now goes
//! under the run's build directory, and because that directory is ephemeral
//! the CI command prints the record into the run log. Both halves are
//! configuration, so neither can be checked by the e2e test itself (which
//! only runs as root in a container); this is the guard that they stay.

use std::path::Path;

const RECORD_ENV: &str = "CONTEXTCTL_E2E_CASE_RECORD";

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn ci_command() -> String {
    let text = std::fs::read_to_string(repo_root().join(".forgectl.yaml")).expect(".forgectl.yaml");
    let doc: serde_yaml::Value = serde_yaml::from_str(&text).expect("valid yaml");
    doc["ci"]["command"]
        .as_str()
        .expect("ci.command")
        .to_string()
}

#[test]
fn ci_names_the_e2e_case_record_under_the_build_directory() {
    let command = ci_command();
    let assignment = command
        .split_whitespace()
        .find_map(|word| word.strip_prefix(&format!("{RECORD_ENV}=")))
        .unwrap_or_else(|| {
            panic!("ci.command must export {RECORD_ENV} for the e2e record: {command}")
        })
        .to_string();
    // The checkout is mounted at /workspace and the build directory is
    // /workspace/target (`CARGO_TARGET_DIR` in `ci.docker_args`). Anywhere
    // else under /workspace is the checkout itself.
    assert!(
        assignment.starts_with("/workspace/target/"),
        "{RECORD_ENV} must name a path under the build directory, not the checkout: {assignment}"
    );
    assert_eq!(
        Path::new(&assignment).parent(),
        Some(Path::new("/workspace/target")),
        "{assignment}"
    );
}

#[test]
fn the_report_script_prints_the_recorded_cases_into_the_run_log() {
    let script = std::fs::read_to_string(repo_root().join("ci/write-test-report.sh"))
        .expect("ci/write-test-report.sh");
    assert!(
        script.contains(RECORD_ENV),
        "the report script must read {RECORD_ENV}: the build directory it lives in is per-run, \
         so a green run keeps no record unless the log does"
    );
    assert!(
        script.contains("cat \"$record\""),
        "the report script must print the record it found"
    );
}

/// The recorder must not go back to deriving a path from the CI report, which
/// is the repository-root write this feature removed.
#[test]
fn the_recorder_never_derives_its_path_from_the_ci_report() {
    let recorder = repo_root().join("crates/contextctl/tests/continuation_e2e_cases/mod.rs");
    let source = std::fs::read_to_string(&recorder).expect("the continuation e2e recorder");
    let offenders: Vec<&str> = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| line.contains("FORGECTL_CI_REPORT"))
        .collect();
    assert!(
        offenders.is_empty(),
        "{} reads the CI report path again, which is in the worktree root: {offenders:?}",
        recorder.display()
    );
}
