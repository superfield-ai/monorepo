//! `execute_command`'s `MergeFeature` arm, against a real, in-process flowd
//! (`flowd-gate-authority`): the merge commit and the push are flowd's own
//! work now, in flowd's own private clone, never a `git merge`/`git push`
//! this process runs itself. See `tests/gate_authority.rs` for the CLI-level
//! (real `forgectl` subprocess) proof of the same mechanism, including the
//! defeat test the feature's own test plan names first.

use crate::support;
use support::lib_helpers::*;

fn push_config(remote: &str) -> forge_flowd::config::PushConfig {
    forge_flowd::config::PushConfig {
        remote: remote.to_string(),
        key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
        git_identity: "flowd <flowd@test-node>".to_string(),
    }
}

#[test]

fn merge_feature_pushes_trunk_when_origin_is_configured() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-push-test", "a");

    let origin = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-push-test-origin.git");

    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(&origin, "git symbolic-ref HEAD refs/heads/main");
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    sh(&repo, "git push -q origin main");

    let head_sha = db.features["a"].branch_sha.clone().unwrap();
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let (socket, log_root) =
        start_scratch_flowd_granting(&["merge-feature"], Some(push_config("origin")));
    set_flowd_socket(&mut db, &socket, "merge-push-test");
    seed_passing_run(&log_root, "merge-push-test", &head_sha, &workflow_hash);

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
                batch: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let remote_main = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "main"],
        repo.to_str(),
    );

    assert!(
        remote_main.exit_ok && !remote_main.stdout.trim().is_empty(),
        "origin should have received the pushed main branch"
    );

    let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));
    assert!(branch_gone, "feature branch should be deleted after merge");

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn merge_feature_releases_the_claim() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-claim-test", "a");

    if let Some(f) = db.get_feature_mut("a") {
        f.claimed_by = Some("agent-1".to_string());

        f.claimed_at = Some(1_000);
    }

    // `--no-push` never advances shared trunk, so flowd's role for it is
    // policy-plus-audit only (this arm's own doc comment) — no run-ledger
    // seeding, no push config needed, just the policy grant.
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-claim-test");

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
                batch: false,
            },
            None,
            1_000,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    assert_eq!(
        db.features["a"].claimed_by, None,
        "a merged feature must not still name a holder"
    );

    assert_eq!(db.features["a"].claimed_at, None);

    assert_eq!(claim_state(&db.features["a"], 1_000), ClaimState::Unclaimed);

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn merge_feature_no_push_flag_skips_push_even_with_origin() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-nopush-test", "a");

    let origin = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-nopush-test-origin.git");

    sh(&repo, &format!("git init -q --bare {}", origin.display()));

    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );

    // `--no-push`: policy-plus-audit only, same as `merge_feature_releases_the_claim`.
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-nopush-test");

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
                batch: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let remote_refs = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap()],
        repo.to_str(),
    );

    assert!(
        remote_refs.exit_ok && remote_refs.stdout.trim().is_empty(),
        "--no-push must not push anything, but origin has: {}",
        remote_refs.stdout
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

/// `merge-lands-without-push-credential`: a node with no `push:` configured
/// still lands the merge on the local trunk; the push is recorded as pending.
#[test]

fn merge_feature_without_a_push_config_still_lands_on_local_trunk() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-no-push-config-test", "a");

    let head_sha = db.features["a"].branch_sha.clone().unwrap();
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-no-push-config-test");
    seed_passing_run(
        &log_root,
        "merge-no-push-config-test",
        &head_sha,
        &workflow_hash,
    );

    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });

    assert!(outcome.is_dirty(), "the merge landed locally");
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(
        db.features["a"].status,
        FeatureStatus::Merged,
        "a missing push: section must not block the merge"
    );
    let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));
    assert!(branch_gone, "the merged branch is deleted");

    let _ = std::fs::remove_dir_all(&repo);
}

/// The test plan's own line: "flowd stopped: forgectl merge-feature refuses
/// by name; nothing is merged." No local fallback, ever — the client refuses
/// the moment the socket does not answer, before any git command runs.
#[test]

fn merge_feature_refuses_cleanly_when_flowd_is_not_running() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-flowd-down-test", "a");
    set_flowd_socket(
        &mut db,
        &unreachable_flowd_socket(),
        "merge-flowd-down-test",
    );

    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });

    assert!(
        !outcome.is_dirty(),
        "a merge that never reached flowd must not be reported as a change"
    );
    assert_eq!(outcome.exit_code(), forge_core::exit::EXIT_REFUSED);

    assert_ne!(db.features["a"].status, FeatureStatus::Merged);

    let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));
    assert!(
        branch_still_there,
        "nothing was merged; nothing should be deleted"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn merge_feature_refuses_when_the_branch_moved_since_the_gate_ran() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-race-test", "a");

    let gated_sha = db.features["a"].branch_sha.clone();

    // The race: a commit lands on `feature/a` that `db` never gated.

    sh(
        &repo,
        "git checkout -q feature/a && echo race > race.txt && git add -A && \
         git commit -qm race && git checkout -q main",
    );

    let raced_sha = in_dir(&repo, || forge_git::git_head_sha("feature/a")).unwrap();

    assert_ne!(
        gated_sha,
        Some(raced_sha),
        "the race must actually move the branch tip"
    );

    // No flowd needed at all: the re-verify check refuses before this arm
    // ever sends a gate request.

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
                batch: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(!dirty, "a refused merge must not be reported as a change");

    assert_ne!(
        db.features["a"].status,
        FeatureStatus::Merged,
        "the ungated commit must not have been merged"
    );

    let main_log = in_dir(&repo, || {
        forge_git::run("git", &["log", "--oneline", "-1", "main"]).stdout
    });

    assert!(
        !main_log.contains("merge: a"),
        "trunk must not have advanced: {}",
        main_log
    );

    let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));

    assert!(
        branch_still_there,
        "a refused merge must not delete the feature branch"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

/// `ci-cache-auto-reclaim`: merging a feature removes its worktree, and the
/// per-checkout cache partition that worktree served goes with it, at once and
/// reported, while a live checkout's partition and a pre-marker partition of
/// unknown origin are left alone.
#[test]
fn merge_feature_reclaims_the_cache_partition_of_the_worktree_it_removes() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-reclaim-test", "a");
    let state = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-reclaim-state");
    let _ = std::fs::remove_dir_all(&state);
    std::fs::create_dir_all(&state).unwrap();
    let mut cfg = db.config().clone();
    cfg.state_dir.value = state.clone();
    db.set_config(cfg);
    // The project name, which names the node root, is set with the socket.
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-reclaim-test");
    let cache_root = forge_ci::log::node_root(db.config()).join("cache");

    let worktree = repo.parent().unwrap().join("forgectl-lib-merge-reclaim-wt");
    let _ = std::fs::remove_dir_all(&worktree);
    sh(
        &repo,
        &format!("git worktree add -q {} feature/a", worktree.display()),
    );
    let live = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-reclaim-live");
    std::fs::create_dir_all(&live).unwrap();
    let mounts = vec![forge_core::CacheMount {
        name: "target".to_string(),
        key: String::new(),
        paths: vec!["/workspace/target".to_string()],
        ephemeral: false,
        read_only: false,
    }];
    let partition_of = |wt: &Path| -> PathBuf {
        let prepared =
            forge_core::cache::prepare_mounts_in(&cache_root, "ci", &mounts, wt, "/workspace")
                .unwrap();
        let dir = cache_root.join(prepared.partitions[0].split_once('=').unwrap().1);
        std::fs::write(dir.join("p0").join("artifact"), vec![0u8; 8192]).unwrap();
        dir
    };
    let mine = partition_of(&worktree);
    let others = partition_of(&live);
    let unmarked = cache_root.join("ci/target/_/checkout-0000000000000000");
    std::fs::create_dir_all(unmarked.join("p0")).unwrap();
    assert!(mine.exists() && others.exists());

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),
                no_push: true,
                batch: false,
            },
            None,
            1_000,
        )
        .is_dirty()
    });
    assert!(dirty);
    assert_eq!(db.features["a"].status, FeatureStatus::Merged);
    assert!(
        !worktree.exists(),
        "the merge removes the feature's worktree"
    );
    assert!(
        !mine.exists(),
        "the removed worktree's partition must be reclaimed by the merge"
    );
    assert!(others.exists(), "a live checkout's partition is untouched");
    assert!(unmarked.exists(), "a pre-marker partition is never removed");

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&live);
}

/// `merge-feature-checks-merged-tree`: a green verdict for a commit that does
/// not contain the current trunk tip is refused, and the branch merges once it
/// is rebased and the rerun verdict contains trunk.
#[test]

fn merge_feature_refuses_a_verdict_that_lacks_trunk_then_merges_after_rebase() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-verdict-trunk-test", "a");

    // Trunk moves after the verdict was recorded at the branch head.
    sh(
        &repo,
        "echo more > more.txt && git add -A && git commit -qm trunk-moves",
    );

    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-verdict-trunk-test");

    let refused = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
                batch: false,
            },
            None,
            0,
        )
    });

    assert!(!refused.is_dirty());
    assert_eq!(refused.exit_code(), EXIT_REFUSED);
    assert_ne!(db.features["a"].status, FeatureStatus::Merged);

    // Rebase onto trunk, then the rerun verdict is for the rebased head.
    sh(
        &repo,
        "git checkout -q feature/a && git rebase -q main && git checkout -q main",
    );
    let rebased = in_dir(&repo, || forge_git::git_head_sha("feature/a"))
        .expect("rebased feature branch must have a tip");
    {
        let f = db.features.get_mut("a").unwrap();
        f.branch_sha = Some(rebased.clone());
        f.ci_head_sha = Some(rebased.clone());
    }

    let merged = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
                batch: false,
            },
            None,
            0,
        )
    });

    assert!(merged.is_dirty());
    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let _ = std::fs::remove_dir_all(&repo);
}

/// `forgectl-merge-feature-spawns-flowd-like-run-ci`: a flowd that exited for
/// being idle is started by the gate path before the first connect, the way
/// `run-ci` starts it. The stand-in spawn binds a scratch flowd at the
/// configured socket only when the socket is cold. Defeat: with the spawn step
/// that does nothing (the old behaviour), the same request refuses with
/// `flowd is not running`.
#[test]
fn merge_feature_gate_starts_a_stopped_flowd_before_connecting() {
    let _guard = lock_cwd();

    let dir = std::env::temp_dir().join(format!(
        "forgectl-lib-merge-lazy-spawn-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("flowd.sock");
    let (_repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-lazy-spawn-test", "a");
    set_flowd_socket(&mut db, &socket, "merge-lazy-spawn-test");
    let args = serde_json::json!({"no_push": true});

    // Old behaviour: no spawn step, so the cold socket is refused by name.
    let old = send_gate_with_spawn(db.config(), "merge-feature", "a", args.clone(), |_| {
        forge_ci::lazy_spawn::SpawnOutcome::NoBinary
    });
    let refusal = old.expect_err("a cold socket with no spawn must refuse");
    assert!(
        refusal.message().contains("flowd is not running"),
        "got: {}",
        refusal.message()
    );
    assert_eq!(refusal.exit_code(), forge_core::exit::EXIT_REFUSED);

    // New behaviour: the spawn step runs once, against the configured socket,
    // after the first refused connect, and the request is then served.
    let mut calls = 0;
    let started_dir = dir.clone();
    let served = send_gate_with_spawn(db.config(), "merge-feature", "a", args, |path| {
        calls += 1;
        assert_eq!(path, socket.as_path());
        start_scratch_flowd_in(&started_dir, &["merge-feature"], None);
        forge_ci::lazy_spawn::SpawnOutcome::Spawned
    });
    assert!(
        served.is_ok(),
        "got: {:?}",
        served.err().map(|f| f.message().to_string())
    );
    assert_eq!(calls, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `build-output-owned-by-worktree`: the real binary, a repo with one
/// mergeable feature `a`, a scratch `HOME` whose build root and ledger no other
/// test shares, and worktrees that build under it.
struct Builds {
    root: PathBuf,
    repo: PathBuf,
    xdg: PathBuf,
}

impl Drop for Builds {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Builds {
    fn new(name: &str) -> Builds {
        let root = std::env::temp_dir().join(format!(
            "forgectl-merge-builds-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n",
        )
        .unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git commit -q --allow-empty -m init",
        );
        sh(
            &repo,
            "git checkout -qb feature/a && echo a > a.txt && git add -A && git commit -qm a \
             && git checkout -q main",
        );
        let (socket, _) = start_scratch_flowd_granting(&["merge-feature"], None);
        let xdg = xdg_config_home_for(&socket);
        let builds = Builds { root, repo, xdg };
        for args in [
            vec![
                "add-feature",
                "a",
                "work",
                "feature/a",
                "--acceptance-criteria",
                "it works",
            ],
            vec![
                "complete-checklist-item",
                "a",
                "legacy-acceptance-criteria",
                "legacy-1",
                "--evidence",
                "tested",
            ],
            vec!["sync-branch", "a"],
            vec!["set-ci", "a", "--green", "true", "--executed", "1"],
        ] {
            builds.ok(&args);
        }
        builds
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        support::forgectl()
            .current_dir(&self.repo)
            .arg("--db")
            .arg(self.root.join("proj.plan"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env_remove("FORGECTL_AGENT")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.status.success(), "{args:?}: {said}");
        said
    }

    /// A worktree of the repo on a new branch, or on `feature/a`.
    fn worktree(&self, name: &str, branch: &str) -> PathBuf {
        let tree = self.root.join("trees").join(name);
        let new = if branch == "feature/a" { "" } else { "-b" };
        sh(
            &self.repo,
            &format!("git worktree add -q {} {new} {branch}", tree.display()),
        );
        tree
    }

    fn build_dir(&self, name: &str) -> PathBuf {
        let dir = self.root.join("home/tmp/monorepo-ci-user").join(name);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/artifact"), "x").unwrap();
        dir
    }

    fn register(&self, worktree: &Path, dir: &Path) -> std::process::Output {
        self.run(&[
            "build-output",
            "register",
            "--worktree",
            worktree.to_str().unwrap(),
            dir.to_str().unwrap(),
        ])
    }

    fn ledger(&self) -> Vec<forge_core::build_output::OwnerRecord> {
        let path = self
            .root
            .join("home/tmp/superfield-worktrees/repo/build-outputs.jsonl");
        forge_core::build_output::read_ledger(&path).unwrap()
    }

    /// What the landing said about `dir`, one item per line.
    fn reasons(said: &str, dir: &Path) -> Vec<String> {
        let start = format!("  build output {}: ", dir.display());
        said.lines()
            .filter_map(|l| l.strip_prefix(&start))
            .map(str::to_string)
            .collect()
    }
}

#[test]
fn register_worktree_names_the_branchs_feature_or_the_worktree_and_refuses_a_foreign_path() {
    let b = Builds::new("register");
    let adhoc = b.worktree("adhoc-1", "adhoc/one");
    let of_a = b.worktree("wt-a", "feature/a");
    let (adhoc_dir, a_dir) = (b.build_dir("adhoc-1"), b.build_dir("wt-a"));
    assert!(b.register(&adhoc, &adhoc_dir).status.success());
    assert!(b.register(&of_a, &a_dir).status.success());
    let records = b.ledger();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].feature, "worktree-adhoc-1");
    assert_eq!(records[0].worktree.as_deref(), Some(adhoc.as_path()));
    assert_eq!(records[0].owner, adhoc.display().to_string());
    assert_eq!(records[0].dir, adhoc_dir);
    assert_eq!(records[1].feature, "a");
    assert_eq!(records[1].worktree, None);
    assert_eq!(records[1].dir, a_dir);

    // Again: exit 0, and the records are as they were.
    assert!(b.register(&adhoc, &a_dir).status.success());
    assert_eq!(b.ledger(), records);

    // Another repo, a dir inside a worktree, a plain dir, and no dir at all.
    let other = b.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    sh(&other, "git init -qb main");
    let inside = adhoc.join("sub");
    let plain = b.root.join("plain");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    let dir = b.build_dir("refused");
    for path in [other, inside, plain, b.root.join("absent")] {
        let o = b.register(&path, &dir);
        assert_eq!(o.status.code(), Some(6), "{}: {o:?}", path.display());
        assert_eq!(b.ledger(), records, "{}", path.display());
    }
}

/// Defeat run: remove the `release_landed` call from the `--no-push` arm of
/// `merge-feature`, and the landed feature's dir stays.
#[test]
fn a_single_landing_frees_its_dir_and_a_gone_worktrees_dir_and_keeps_a_live_ones() {
    let b = Builds::new("landing");
    let (landed_tree, gone_tree, live_tree) = (
        b.worktree("wt-a", "feature/a"),
        b.worktree("gone", "adhoc/gone"),
        b.worktree("live", "adhoc/live"),
    );
    let (landed, gone, live) = (
        b.build_dir("wt-a"),
        b.build_dir("gone"),
        b.build_dir("live"),
    );
    for (tree, dir) in [
        (&landed_tree, &landed),
        (&gone_tree, &gone),
        (&live_tree, &live),
    ] {
        assert!(b.register(tree, dir).status.success());
    }
    sh(
        &b.repo,
        &format!("git worktree remove {}", gone_tree.display()),
    );

    let said = b.ok(&["merge-feature", "a", "--no-push"]);
    assert!(!landed.exists(), "the landed feature's dir: {said}");
    assert!(!gone.exists(), "the gone worktree's dir: {said}");
    assert!(live.join("target/artifact").exists(), "{said}");
    assert_eq!(
        Builds::reasons(&said, &landed),
        vec!["freed 1 bytes"],
        "{said}"
    );
    assert_eq!(
        Builds::reasons(&said, &gone),
        vec!["freed 1 bytes"],
        "{said}"
    );
    let kept = Builds::reasons(&said, &live);
    assert_eq!(kept.len(), 1, "{said}");
    assert!(kept[0].starts_with("kept: its worktree"), "{said}");
    let left = b.ledger();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].dir, live);
}

/// A tree that this user cannot delete: a read-only directory deeper than
/// `PATH_MAX`, so no `chmod` by path reaches it.
#[test]
fn a_dir_that_cannot_be_removed_whole_changes_no_exit_code() {
    use std::os::unix::fs::PermissionsExt;
    let b = Builds::new("partial");
    let tree = b.worktree("wt-a", "feature/a");
    let dir = b.build_dir("wt-a");
    assert!(b.register(&tree, &dir).status.success());
    let chain = |base: &Path| (0..15).fold(base.to_path_buf(), |p, _| p.join("d".repeat(200)));
    let deep = chain(&dir.join("cache"));
    std::fs::create_dir_all(&deep).unwrap();
    let locked = chain(&b.root.join("half")).join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("file"), "x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::rename(b.root.join("half"), deep.join("half")).unwrap();

    let landing = b.run(&["merge-feature", "a", "--no-push"]);
    let again = b.run(&["build-output", "release"]);
    let records = b.ledger();
    let artifact_left = dir.join("target/artifact").exists();
    // Bring the deep half back within reach, so the scratch dir can go.
    std::fs::rename(deep.join("half"), b.root.join("half")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    let said = String::from_utf8_lossy(&landing.stdout).into_owned();
    assert!(landing.status.success(), "{landing:?}");
    let reasons = Builds::reasons(&said, &dir);
    assert_eq!(reasons.len(), 1, "{said}");
    assert!(
        reasons[0].starts_with("freed 1 bytes, kept its record: 1 path(s) could not be removed"),
        "{said}"
    );
    assert!(
        reasons[0].contains(deep.join("half").to_str().unwrap()),
        "{said}"
    );
    assert!(!artifact_left, "what can go is gone");
    assert_eq!(records.len(), 1, "the record stays");
    assert_eq!(again.status.code(), Some(0), "{again:?}");
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("could not be removed"),
        "{again:?}"
    );
}
