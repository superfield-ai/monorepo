//! `forgectl adopt-merged`, driven through the real binary against a real git
//! repository: the trunk-ancestry check is a git question, so only a process
//! running in a repo can show it refusing and accepting.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EXIT_REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-adopt-merged-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {:?}: {:?}", args, o);
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn forgectl(repo: &Path, store: &Path, caps: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forgectl"));
    cmd.current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT");
    if let Some(c) = caps {
        cmd.env("FORGECTL_CAPS", c);
    }
    cmd.output().unwrap()
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn feature_yaml(store: &Path, id: &str) -> String {
    std::fs::read_to_string(store.join(format!("features/{id}.yaml"))).unwrap_or_default()
}

/// A repo whose `main` holds `on_trunk`, and a side branch holding `off_trunk`.
fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "external merge"],
    );
    let on_trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "side"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "unmerged"]);
    let off_trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    let store = root.join("proj.plan");
    for (id, branch) in [("ext", "ext"), ("dependent", "dep")] {
        let o = forgectl(
            &repo,
            &store,
            Some("plan"),
            &["add-feature", id, "work", branch],
        );
        assert!(o.status.success(), "add-feature: {}", out(&o));
    }
    let o = forgectl(
        &repo,
        &store,
        Some("replan"),
        &["add-dependency", "dependent", "--depends-on", "ext"],
    );
    assert!(o.status.success(), "add-dependency: {}", out(&o));
    (root, repo, store, on_trunk, off_trunk)
}

#[test]
fn adopt_merged_refuses_an_off_trunk_sha_and_adopts_one_on_trunk() {
    let (root, repo, store, on_trunk, off_trunk) = setup("flow");
    let before = feature_yaml(&store, "ext");

    let refused = forgectl(
        &repo,
        &store,
        None,
        &["adopt-merged", "ext", "--commit", &off_trunk],
    );
    assert_eq!(
        refused.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&refused)
    );
    assert!(out(&refused).contains("not-on-trunk"), "{}", out(&refused));
    assert_eq!(before, feature_yaml(&store, "ext"));

    let unknown = forgectl(
        &repo,
        &store,
        None,
        &["adopt-merged", "ghost", "--commit", &on_trunk],
    );
    assert_eq!(
        unknown.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&unknown)
    );
    assert!(
        out(&unknown).contains("unknown-feature"),
        "{}",
        out(&unknown)
    );

    let adopted = forgectl(
        &repo,
        &store,
        None,
        &[
            "adopt-merged",
            "ext",
            "--commit",
            &on_trunk[..7],
            "--ci-exit",
            "2",
        ],
    );
    assert!(adopted.status.success(), "{}", out(&adopted));
    assert!(out(&adopted).contains("advisory"), "{}", out(&adopted));

    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(shown.contains("Status: merged"), "{shown}");
    assert!(shown.contains("adopted: external CI exit 2"), "{shown}");

    let ready = out(&forgectl(
        &repo,
        &store,
        None,
        &["check-merge-ready", "ext"],
    ));
    assert!(ready.contains("already-done"), "{ready}");

    let again = forgectl(
        &repo,
        &store,
        None,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    assert!(again.status.success(), "idempotent: {}", out(&again));

    let status = forgectl(&repo, &store, None, &["set-status", "ext", "merged"]);
    assert_eq!(status.status.code(), Some(EXIT_REFUSED), "{}", out(&status));

    let dep = out(&forgectl(
        &repo,
        &store,
        None,
        &["show-feature", "dependent"],
    ));
    let next = out(&forgectl(&repo, &store, None, &["select-next"]));
    assert!(
        next.contains("dependent"),
        "dependent unblocks: {next}\n{dep}"
    );

    let _ = std::fs::remove_dir_all(root);
}
