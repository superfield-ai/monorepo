//! `forgectl node executor-trust set-job-evidence`
//! (`job-evidence-writer-and-policy-cli`), through the real binary against a
//! throwaway plan store with generated keys. Nothing here reads the operator's
//! configuration or talks to a running flowd.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("forge-jepc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn forgectl(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(root)
        .arg("--db")
        .arg(root.join("proj.plan"))
        .args(["node", "executor-trust"])
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env_remove("FORGECTL_RECEIPT_KEY")
        .env("FORGECTL_NODE_KEY_PATH", root.join("node.key"))
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .output()
        .expect("the forgectl binary must be runnable")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A plan store with a trust policy naming one generated key. Returns its
/// root and the generation the policy is at.
fn with_policy(name: &str) -> (PathBuf, u64) {
    let root = scratch(name);
    forge_core::plan::bootstrap(&root.join("proj.plan")).unwrap();
    let (key, _) = forge_flowd::receipt::ReceiptKey::load_or_generate(
        &root.join("k").join("receipt.key"),
        None,
        "test",
    )
    .unwrap();
    let trust = forgectl(
        &root,
        &[
            "trust",
            "--project",
            "proj",
            "--key-id",
            key.key_id(),
            "--public-key",
            &key.public_key_hex(),
        ],
    );
    assert_eq!(trust.status.code(), Some(0), "{}", err(&trust));
    let generation = generation_of(&out(&trust));
    (root, generation)
}

fn generation_of(printed: &str) -> u64 {
    printed
        .split("generation ")
        .nth(1)
        .and_then(|rest| {
            rest.trim_end()
                .trim_end_matches('.')
                .split_whitespace()
                .next()
        })
        .and_then(|n| n.trim_end_matches('.').parse().ok())
        .unwrap_or_else(|| panic!("no generation in: {printed}"))
}

fn show(root: &Path) -> String {
    let shown = forgectl(root, &["show"]);
    assert_eq!(shown.status.code(), Some(0), "{}", err(&shown));
    out(&shown)
}

#[test]
fn set_job_evidence_replaces_the_rules_and_raises_the_generation() {
    let (root, g0) = with_policy("set");
    let first = forgectl(
        &root,
        &[
            "set-job-evidence",
            "--allow-cache-reuse",
            "--cache-max-age-secs",
            "600",
            "--allow-skipped",
            "lint",
            "--allow-skipped",
            "docs",
        ],
    );
    assert_eq!(first.status.code(), Some(0), "{}", err(&first));
    let g1 = generation_of(&out(&first));
    assert!(g1 > g0, "generation raised: {g0} -> {g1}");
    let shown = show(&root);
    assert!(shown.contains("allow_cache_reuse true"), "{shown}");
    assert!(shown.contains("cache_max_age_secs 600"), "{shown}");
    assert!(shown.contains("lint, docs"), "{shown}");

    // A second call replaces all three fields, it does not merge.
    let second = forgectl(&root, &["set-job-evidence", "--allow-skipped", "e2e"]);
    assert_eq!(second.status.code(), Some(0), "{}", err(&second));
    assert!(generation_of(&out(&second)) > g1);
    let shown = show(&root);
    assert!(shown.contains("allow_cache_reuse false"), "{shown}");
    assert!(shown.contains("cache_max_age_secs 0"), "{shown}");
    assert!(shown.contains("allow_skipped [e2e]"), "{shown}");
    assert!(!shown.contains("lint"), "{shown}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_reuse_with_a_zero_max_age_is_refused_and_changes_nothing() {
    let (root, g0) = with_policy("zero");
    let before = show(&root);
    let refused = forgectl(&root, &["set-job-evidence", "--allow-cache-reuse"]);
    assert_ne!(refused.status.code(), Some(0));
    assert!(
        err(&refused).contains("cache reuse needs a non-zero cache_max_age_secs"),
        "{}",
        err(&refused)
    );
    assert_eq!(show(&root), before, "policy unchanged");
    assert!(before.contains(&format!("generation {g0}")), "{before}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn with_no_policy_the_action_is_refused() {
    let root = scratch("nopolicy");
    forge_core::plan::bootstrap(&root.join("proj.plan")).unwrap();
    let refused = forgectl(&root, &["set-job-evidence", "--allow-skipped", "x"]);
    assert_ne!(refused.status.code(), Some(0));
    assert!(
        err(&refused).contains("no executor trust policy is configured"),
        "{}",
        err(&refused)
    );
    let _ = std::fs::remove_dir_all(&root);
}
