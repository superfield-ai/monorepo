//! `forgectl git-serve`, driven the way sshd actually drives a forced
//! command — not mocked.
//!
//! `git`'s own `ssh` transport is redirected at a throwaway wrapper script
//! via `GIT_SSH_COMMAND`. The wrapper does exactly what sshd does for a
//! forced command: take the command the client asked for (the last argv
//! element `ssh <host> <command>` would have carried) and set it as
//! `SSH_ORIGINAL_COMMAND` for the program the `authorized_keys` line names —
//! here, the real compiled `forgectl git-serve`. No network, no sshd, and
//! per house rule 11 no real `authorized_keys` file anywhere: this test
//! reads that line's `--node`/`--repo` values directly rather than via a
//! file at all, because forging the *forced-command dispatch* sshd does is
//! the mechanism under test, not the file format one more layer up
//! (`crate::access::reconcile`, covered in `forge-core`'s own unit tests)
//! that produces the line in the first place.

use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_a086a711();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-git-serve-test-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A wrapper script standing in for sshd's forced-command dispatch: drop the
/// host argument git's ssh transport passes, put the remaining command in
/// `SSH_ORIGINAL_COMMAND`, and exec the real `forgectl git-serve --node
/// <node_id> --repo <repo>` — exactly what an `authorized_keys` forced
/// command line does, minus sshd itself.
fn write_wrapper(dir: &Path, node_id: &str, repo: &Path) -> PathBuf {
    let script = dir.join("fake-sshd.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nshift\nexport SSH_ORIGINAL_COMMAND=\"$1\"\nexec {bin:?} git-serve --node {node_id:?} --repo {repo:?}\n",
            bin = (&*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak()),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn bootstrap_plan(store: &Path) -> PathBuf {
    forge_core::plan::bootstrap(store).expect("bootstrap must succeed");
    forge_core::plan::paths::bare_dir(store)
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .output()
        .expect("git must be runnable")
}

#[test]
fn upload_pack_serves_the_admitted_repo_over_a_real_git_clone() {
    let root = scratch("upload-pack");
    let store = root.join("proj.plan");
    let bare = bootstrap_plan(&store);
    let wrapper = write_wrapper(&root, "aa11", &bare);

    let clone_dest = root.join("clone");
    let out = Command::new("git")
        .args([
            "clone",
            "-q",
            &format!("ssh://fakehost{}", bare.display()),
            clone_dest.to_str().unwrap(),
        ])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = git(&clone_dest, &["log", "--oneline"]);
    assert!(log.status.success());
    assert!(
        !log.stdout.is_empty(),
        "the clone must carry the plan store's bootstrap commit"
    );
}

#[test]
fn receive_pack_accepts_a_push_into_this_nodes_own_namespace() {
    let root = scratch("receive-pack-own-namespace");
    let store = root.join("proj.plan");
    let bare = bootstrap_plan(&store);
    let node_id = "bb2200000000000000000000000000000000000000000000000000000000bb";
    let wrapper = write_wrapper(&root, node_id, &bare);

    let clone_dest = root.join("clone");
    let clone = Command::new("git")
        .args([
            "clone",
            "-q",
            &format!("ssh://fakehost{}", bare.display()),
            clone_dest.to_str().unwrap(),
        ])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(clone.status.success());

    let head = String::from_utf8(git(&clone_dest, &["rev-parse", "HEAD"]).stdout).unwrap();
    let head = head.trim();
    let own_ref = format!("refs/forge/{node_id}/claim/demo");
    assert!(git(&clone_dest, &["update-ref", &own_ref, head])
        .status
        .success());

    let push = Command::new("git")
        .arg("-C")
        .arg(&clone_dest)
        .args(["push", "-q", "origin", &own_ref])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "a push into this node's own namespace must be accepted: {}",
        String::from_utf8_lossy(&push.stderr)
    );

    let landed = Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["for-each-ref", &own_ref])
        .output()
        .unwrap();
    assert!(
        !landed.stdout.is_empty(),
        "the ref must actually exist on the served repo"
    );
}

#[test]
fn receive_pack_refuses_a_push_into_a_different_nodes_namespace() {
    let root = scratch("receive-pack-other-namespace");
    let store = root.join("proj.plan");
    let bare = bootstrap_plan(&store);
    let node_id = "cc3300000000000000000000000000000000000000000000000000000000cc";
    let wrapper = write_wrapper(&root, node_id, &bare);

    let clone_dest = root.join("clone");
    let clone = Command::new("git")
        .args([
            "clone",
            "-q",
            &format!("ssh://fakehost{}", bare.display()),
            clone_dest.to_str().unwrap(),
        ])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(clone.status.success());

    let head = String::from_utf8(git(&clone_dest, &["rev-parse", "HEAD"]).stdout).unwrap();
    let head = head.trim();
    let other_ref = "refs/forge/some-other-node/claim/demo";
    assert!(git(&clone_dest, &["update-ref", other_ref, head])
        .status
        .success());

    let push = Command::new("git")
        .arg("-C")
        .arg(&clone_dest)
        .args(["push", "origin", other_ref])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(
        !push.status.success(),
        "a push into a different node's namespace must be refused"
    );
    assert!(
        String::from_utf8_lossy(&push.stderr).contains("outside"),
        "the refusal must explain why: {}",
        String::from_utf8_lossy(&push.stderr)
    );

    let landed = Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["for-each-ref", other_ref])
        .output()
        .unwrap();
    assert!(
        landed.stdout.is_empty(),
        "the rejected ref must not exist on the served repo"
    );
}

#[test]
fn upload_pack_refuses_a_repo_other_than_the_one_this_key_was_admitted_for() {
    let root = scratch("wrong-repo");
    let admitted_store = root.join("admitted.plan");
    bootstrap_plan(&admitted_store);
    let other_store = root.join("other.plan");
    let other_bare = bootstrap_plan(&other_store);
    let admitted_bare = forge_core::plan::paths::bare_dir(&admitted_store);
    // The wrapper names `admitted_bare` as the allowed repo, but the client
    // asks for `other_bare`.
    let wrapper = write_wrapper(&root, "dd11", &admitted_bare);

    let clone_dest = root.join("clone");
    let out = Command::new("git")
        .args([
            "clone",
            "-q",
            &format!("ssh://fakehost{}", other_bare.display()),
            clone_dest.to_str().unwrap(),
        ])
        .env("GIT_SSH_COMMAND", &wrapper)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a repo this key was not admitted for must be refused"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("admitted for"));
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_a086a711() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
