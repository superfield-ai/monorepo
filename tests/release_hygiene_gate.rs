//! `release-hygiene-gate`, at the command surface: `claim` refuses while a
//! promoted binary under the project's `target/release` reports a commit
//! other than trunk's, names the binary and the promotion command, and
//! `--allow-stale-release` claims anyway with the override recorded where
//! `show-feature` shows it. Real binary, scratch project and store.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-release-gate-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn forgectl(project: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env("XDG_STATE_HOME", project.parent().unwrap().join("state"))
        .env("XDG_CONFIG_HOME", project.parent().unwrap().join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .current_dir(project)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn fake_release_binary(project: &Path, name: &str, sha: &str) {
    let dir = project.join("target").join("release");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho '{name} 0.0.0 ({sha}) · by test'\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn claim_refuses_while_a_release_binary_is_stale_and_records_the_override() {
    let root = scratch("stale-binary");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q", "-b", "main", "."]);
    git(&project, &["config", "user.email", "t@example.invalid"]);
    git(&project, &["config", "user.name", "t"]);
    std::fs::write(project.join("README"), "x\n").unwrap();
    // The fake release binaries live under target/, which a real checkout
    // ignores too; select-next refuses a dirty trunk otherwise.
    std::fs::write(project.join(".gitignore"), "target/\n").unwrap();
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-qm", "init"]);
    let head = git(&project, &["rev-parse", "--short", "HEAD"]);
    let store = root.join("proj.plan");

    for id in ["a", "b", "c"] {
        let out = forgectl(
            &project,
            &store,
            &[
                "add-feature",
                id,
                "a problem",
                &format!("feature/{id}"),
                "--risk",
                "3",
            ],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // A promoted forgectl built at another commit: refused by name.
    fake_release_binary(&project, "forgectl", "0ldsha0");
    let out = forgectl(&project, &store, &["claim", "a"]);
    let text = stdout(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("release binaries differ from main"), "{text}");
    assert!(text.contains("forgectl: built at 0ldsha0"), "{text}");
    assert!(text.contains("cargo release-all"), "{text}");
    assert!(text.contains("--allow-stale-release"), "{text}");
    assert!(!text.contains("Claimed a for"), "{text}");
    let shown = stdout(&forgectl(&project, &store, &["show-feature", "a"]));
    assert!(shown.contains("Claim: none"), "{shown}");

    // The override claims and is recorded where show-feature shows it.
    let out = forgectl(&project, &store, &["claim", "a", "--allow-stale-release"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("Claimed a for"), "{text}");
    let shown = stdout(&forgectl(&project, &store, &["show-feature", "a"]));
    assert!(
        shown.contains("Claim override (--allow-stale-release): release binaries differ"),
        "{shown}"
    );

    // Promoted at trunk's commit: nothing refused, no override recorded.
    fake_release_binary(&project, "forgectl", &head);
    let out = forgectl(&project, &store, &["claim", "b"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("Claimed b for"), "{text}");
    assert!(!text.contains("release binaries differ"), "{text}");
    let shown = stdout(&forgectl(&project, &store, &["show-feature", "b"]));
    assert!(!shown.contains("Claim override"), "{shown}");

    // select-next --claim goes through the same gate.
    fake_release_binary(&project, "forgectl", "0ldsha0");
    let out = forgectl(&project, &store, &["select-next", "--claim"]);
    let text = stdout(&out);
    assert!(text.contains("release binaries differ from main"), "{text}");
    assert!(!text.contains("Claimed c for"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}
