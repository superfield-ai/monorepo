//! `forgectl pin-policy` (`policy-pinned-manifest-wiring`): the approved gate
//! policy is read from the trunk ref, never the working tree, and the block
//! it prints parses back through flowd's policy loader.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

const TRUNK_YAML: &str = "\
ci:
  image: rust:1.80
  workflow: .forgectl/gate.yaml
";

const GATE_FLOW: &str = "\
name: gate
steps:
  - id: build
    run: cargo build --workspace
  - id: test
    run: cargo test --workspace
    secrets: [registry-token]
";

/// `sha256:` and the hex digest of `text`, from the system `sha256sum` so the
/// expectation is not computed by the code under test.
fn sha256_of(text: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("sha256sum");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let hex = String::from_utf8(out.stdout).unwrap();
    format!("sha256:{}", hex.split_whitespace().next().unwrap())
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("fctl-pin-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A throwaway repo whose trunk (`main`) commits `TRUNK_YAML` and the gate
/// flow file it names.
fn repo_with_trunk(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join(".forgectl.yaml"), TRUNK_YAML).unwrap();
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(".forgectl/gate.yaml"), GATE_FLOW).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "trunk policy"]);
    repo
}

fn pin(root: &Path, repo: &Path, extra: &[&str]) -> Output {
    crate::support::forgectl()
        .arg("--db")
        .arg(root.join("store.json"))
        .args(["pin-policy", "--repo"])
        .arg(repo)
        .args([
            "--trunk-ref",
            "main",
            "--profile",
            "ci-small",
            "--policy-version",
            "v1",
            "--secret",
            "registry-token=v7",
        ])
        .args(extra)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

/// Wrap the emitted block in the minimum project entry flowd requires and
/// load it through flowd's own policy loader.
fn load_through_flowd(root: &Path, block: &str) -> forge_flowd::config::RegisteredProjectYaml {
    let mut text = String::from(
        "projects:\n  - project_id: ctl\n    repository: ctl\n    protected_destination: refs/heads/main\n    gate_flow:\n      name: gate\n      path: .forgectl/gate.yaml\n      digest: \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n    image: x\n    builder_image: y\n    policy_version: v1\n",
    );
    for line in block.lines() {
        text.push_str("    ");
        text.push_str(line);
        text.push('\n');
    }
    let path = root.join("policy.yaml");
    std::fs::write(&path, text).unwrap();
    let mut cfg = forge_flowd::config::load_policy_config(&path).expect("flowd loads the block");
    cfg.projects.remove(0)
}

#[test]
fn emits_trunk_policy_that_round_trips_through_the_flowd_loader() {
    let root = scratch("roundtrip");
    let repo = repo_with_trunk(&root);
    let out = pin(&root, &repo, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let block = String::from_utf8(out.stdout).unwrap();
    assert!(block.starts_with("pinned_policy:"), "{block}");
    // The block pins the gate file and holds no step list.
    assert!(block.contains("gate_flow:"), "{block}");
    assert!(
        !block.contains("steps:") && !block.contains("command:"),
        "{block}"
    );

    let entry = load_through_flowd(&root, &block);
    let policy = entry.pinned_policy.expect("pinned_policy parsed");
    let trunk_oid = git(&repo, &["rev-parse", "main"]);
    assert_eq!(policy.trunk_oid, trunk_oid);
    assert_eq!(policy.trunk_ref, "main");
    assert_eq!(policy.image, "rust:1.80");
    assert_eq!(policy.gate_flow.name, "gate");
    assert_eq!(policy.gate_flow.path, ".forgectl/gate.yaml");
    assert_eq!(policy.gate_flow.digest, sha256_of(GATE_FLOW));
    assert_eq!(policy.secrets[0].version_id.as_deref(), Some("v7"));

    // The revision flowd computes equals the one the library computes from
    // the same trunk object.
    let spec = forge_ci::manifest::PinSpec {
        object_format: "sha1".to_string(),
        execution_profile: "ci-small".to_string(),
        policy_version: "v1".to_string(),
        secret_versions: [("registry-token".to_string(), "v7".to_string())].into(),
    };
    let direct =
        forge_ci::manifest::pin_policy_from_trunk(repo.to_str().unwrap(), "main", &spec).unwrap();
    assert_eq!(policy, direct);
    assert_eq!(policy.revision().unwrap(), direct.revision().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reads_the_trunk_ref_not_the_working_tree() {
    let root = scratch("trunk-only");
    let repo = repo_with_trunk(&root);
    // An uncommitted edit to the working tree must not reach the policy.
    let edited = GATE_FLOW.replace("cargo build --workspace", "true");
    std::fs::write(repo.join(".forgectl/gate.yaml"), &edited).unwrap();
    let out = pin(&root, &repo, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let block = String::from_utf8(out.stdout).unwrap();
    assert!(
        block.contains(&sha256_of(GATE_FLOW)),
        "the digest is trunk's file, not the edited working tree: {block}"
    );
    assert!(!block.contains(&sha256_of(&edited)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_trunk_whose_ci_workflow_names_no_file_is_refused() {
    let root = scratch("no-flow");
    let repo = repo_with_trunk(&root);
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  image: rust:1.80\n  command: cargo test\n",
    )
    .unwrap();
    git(&repo, &["commit", "-am", "back to ci.command only"]);
    let out = pin(&root, &repo, &[]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "no policy is printed on refusal");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ci.workflow"), "{err}");
    assert!(err.contains("names no gate flow file"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn candidate_that_edits_the_gate_file_is_refused() {
    let root = scratch("altered");
    let repo = repo_with_trunk(&root);
    git(&repo, &["checkout", "-b", "cand"]);
    std::fs::write(
        repo.join(".forgectl/gate.yaml"),
        GATE_FLOW.replace("cargo build --workspace", "true"),
    )
    .unwrap();
    git(&repo, &["commit", "-am", "weaken the gate"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "main"]);
    let out = pin(&root, &repo, &["--candidate", &sha]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "no policy is printed on refusal");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("alters the gate flow file .forgectl/gate.yaml"),
        "{err}"
    );
    assert!(
        err.contains(&sha256_of(GATE_FLOW)),
        "names the pinned digest: {err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn candidate_that_removes_the_gate_file_is_refused() {
    let root = scratch("removed");
    let repo = repo_with_trunk(&root);
    git(&repo, &["checkout", "-b", "cand"]);
    git(&repo, &["rm", "-q", ".forgectl/gate.yaml"]);
    git(&repo, &["commit", "-m", "drop the gate file"]);
    let removed = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "main"]);

    let out = pin(&root, &repo, &["--candidate", &removed]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("has no gate flow file"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_honest_candidate_prints_the_policy() {
    let root = scratch("honest");
    let repo = repo_with_trunk(&root);
    let sha = git(&repo, &["rev-parse", "main"]);
    let out = pin(&root, &repo, &["--candidate", &sha]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("pinned_policy:"));
    let _ = std::fs::remove_dir_all(&root);
}
