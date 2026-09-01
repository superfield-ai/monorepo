use std::io::Write;
use std::process::{Command, Stdio};

fn forgectl(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .args(args)
        .output()
        .expect("run forgectl")
}

#[test]
fn hidden_path_returns_guidance_and_preserves_arguments() {
    let out = forgectl(&["pr", "create", "--draft", "a title"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hidden gh-compatible recovery alias"));
    assert!(stdout.contains("--draft a title"));
    assert!(stdout.contains("forgectl show-plan"));
}

#[test]
fn repo_global_before_path_is_accepted() {
    let out = forgectl(&["--repo", "owner/repo", "issue", "list", "--state", "open"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--repo owner/repo --state open"));
}

#[test]
fn normal_help_has_no_compatibility_surface() {
    let out = forgectl(&["--help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("gh-compatible"));
    assert!(!stdout.contains("pr create"));
}

#[test]
fn shell_dispatches_before_clap() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("shell")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start shell");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"issue list --limit 5\nexit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hidden gh-compatible recovery alias"));
    assert!(stdout.contains("--limit 5"));
}

#[test]
fn native_pr_list_outputs_pr_shaped_lines() {
    let out = forgectl(&["pr", "list"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("open features"));
}

#[test]
fn native_pr_checks_fails_without_arguments() {
    let out = forgectl(&["pr", "checks"]);
    assert!(!out.status.success());
}

#[test]
fn native_pr_checks_reports_distinct_states() {
    let out = forgectl(&["pr", "checks", "non-existent-feature"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Feature not found"));
}

#[test]
fn native_pr_merge_obeys_gated_merge() {
    let out = forgectl(&["pr", "merge", "non-existent-feature"]);
    assert!(!out.status.success());
    // Should say Feature not found, similar to canonical merge-feature.
    // wait, merge-feature actually prints "Feature non-existent-feature not found"
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Feature non-existent-feature not found"));
}
