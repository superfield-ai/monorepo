//! `merge-marker-accepts-batch-subject`, through the real binary against a
//! scratch repository: `scripts/integration-batch.sh` lands each member on
//! trunk with the subject `merge: <id> in batch <name> (<id>)`, and
//! `forgectl sync-branch <id>` must read that commit as the feature's merge.
//! Ancestry alone cannot: a landed branch is 0 ahead, the same as one cut
//! from trunk with nothing on it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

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

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// A scratch repo whose plan store holds feature `x` on `feature/x`, claimed
/// by `worker`, with one commit on the branch landed on `main` by a merge
/// commit whose subject is `subject`.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
    xdg: PathBuf,
    landed: String,
}

impl Fixture {
    fn new(name: &str, subject: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "forgectl-sync-branch-batch-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "start\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let (socket, _log_root) = start_scratch_flowd_granting(&[], None);
        let mut fx = Fixture {
            store: root.join("proj.plan"),
            xdg: xdg_config_home_for(&socket),
            root,
            repo,
            landed: String::new(),
        };
        fx.ok(None, &["add-feature", "x", "the work", "feature/x"]);
        fx.ok(None, &["set-criteria", "x", "--criterion", "it works"]);
        fx.ok(Some("worker"), &["claim", "x"]);

        git(&fx.repo, &["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(fx.repo.join("x.rs"), "work\n").unwrap();
        git(&fx.repo, &["add", "-A"]);
        git(&fx.repo, &["commit", "-q", "-m", "x"]);
        git(&fx.repo, &["checkout", "-q", "main"]);
        git(
            &fx.repo,
            &["merge", "-q", "--no-ff", "-m", subject, "feature/x"],
        );
        fx.landed = git(&fx.repo, &["rev-parse", "main"]);
        fx
    }

    fn run(&self, agent: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args)
            .env_remove("FORGECTL_AGENT")
            .env("XDG_CONFIG_HOME", &self.xdg);
        if let Some(agent) = agent {
            cmd.env("FORGECTL_AGENT", agent);
        }
        cmd.output().unwrap()
    }

    fn ok(&self, agent: Option<&str>, args: &[&str]) -> String {
        let o = self.run(agent, args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        text(&o)
    }

    fn feature(&self) -> serde_json::Value {
        let o = self.run(None, &["export"]);
        assert!(o.status.success(), "export: {}", text(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        v["db"]["features"]["x"].clone()
    }

    /// `sync-branch x`, then the checks every batch-landing case shares:
    /// Merged, the landing commit recorded, the claim gone, main unmoved.
    fn sync_reads_merged(&self) {
        let synced = self.ok(None, &["sync-branch", "x"]);
        assert_eq!(git(&self.repo, &["rev-parse", "main"]), self.landed);

        let shown = self.ok(None, &["show-feature", "x"]);
        assert!(shown.contains("Status: merged\n"), "{synced}\n{shown}");
        assert!(!shown.contains("Claim: claimed"), "{shown}");
        let f = self.feature();
        assert_eq!(f["merge_commit"], self.landed.as_str(), "{f}");
        assert!(f["claimed_by"].is_null(), "{f}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Criterion 3: the branch still exists, 0 ahead of trunk; the batch subject
/// is the only thing that says it landed.
#[test]
fn sync_branch_reads_a_batch_landing_as_merged_and_releases_the_claim() {
    let fx = Fixture::new("kept", "merge: x in batch b (x)");
    fx.sync_reads_merged();
}

/// The same landing after the batch script deleted the member branch.
#[test]
fn sync_branch_reads_a_batch_landing_as_merged_when_the_branch_is_gone() {
    let fx = Fixture::new("gone", "merge: x in batch 2026-12-14b (x)");
    git(&fx.repo, &["branch", "-q", "-D", "feature/x"]);
    fx.sync_reads_merged();
}

/// Criterion 4, end to end: the operator-note form still lands the feature.
#[test]
fn sync_branch_still_reads_an_operator_note_landing_as_merged() {
    let fx = Fixture::new("note", "merge: x (operator override: y)");
    fx.sync_reads_merged();
}

/// A batch subject for a longer id is not this feature's merge.
#[test]
fn sync_branch_does_not_read_another_ids_batch_landing() {
    let fx = Fixture::new("other", "merge: x-2 in batch b (x-2)");
    fx.ok(None, &["sync-branch", "x"]);
    let f = fx.feature();
    assert!(f["merge_commit"].is_null(), "{f}");
    assert_ne!(f["status"], "Merged", "{f}");
}
