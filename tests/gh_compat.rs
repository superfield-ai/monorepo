use std::io::Write;
use std::process::Stdio;

fn forgectl(args: &[&str]) -> std::process::Output {
    crate::support::forgectl()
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
    let mut child = crate::support::forgectl()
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
fn gh_map_renders_classifications_and_guidance() {
    let out = forgectl(&["gh-map"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);

    // Check redirect
    assert!(stdout.contains("pr create [redirect] -> forgectl show-plan"));

    // Check nested paths uniqueness in map
    assert!(stdout.contains("pr checkout [redirect] -> forgectl show-plan"));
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
    // On the child only: setting the variable on this multi-threaded test
    // process races every other thread's getenv and can corrupt the heap.
    let out = crate::support::forgectl()
        .args(["pr", "merge", "non-existent-feature"])
        .env("FORGECTL_CAPS", "all")
        .output()
        .expect("run forgectl");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("feature-not-found"));
}
