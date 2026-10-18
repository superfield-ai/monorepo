//! `release-hygiene-gate`, at the command surface, as amended by
//! `path-binaries-only-code`: no binary is compared with trunk at claim
//! time. A `target/release` build at another commit used to refuse every
//! claim after every merge; work on a branch must not halt because the
//! install or a build is behind trunk. Real binary, scratch project and
//! store.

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
    crate::support::forgectl()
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
    crate::support::write_executable_atomic(
        &path,
        format!("#!/bin/sh\necho '{name} 0.0.0 ({sha}) · by test'\n").as_bytes(),
    );
}

#[test]
fn a_release_build_behind_trunk_never_refuses_a_claim() {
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

    // A forgectl under target/release built at another commit, dirty too.
    fake_release_binary(&project, "forgectl", "0ldsha0-dirty");
    for args in [&["claim", "a"][..], &["select-next", "--claim"][..]] {
        let out = forgectl(&project, &store, args);
        let text = stdout(&out);
        assert!(out.status.success(), "{args:?}: {text}");
        assert!(text.contains("Claimed"), "{args:?}: {text}");
        assert!(!text.contains("release binaries differ"), "{text}");
        assert!(!text.contains("--allow-stale-release"), "{text}");
    }
    let shown = stdout(&forgectl(&project, &store, &["show-feature", "a"]));
    assert!(!shown.contains("Claim override"), "{shown}");
    let _ = std::fs::remove_dir_all(&root);
}
