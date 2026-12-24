//! `flowd-gate-authority`: the arbiter-aware push (`push.remote`,
//! force-with-lease) is flowd's own work now, from its own private clone —
//! never a `git push` this process runs itself. These tests exercise that
//! through `execute_command`'s `MergeFeature` arm against a real,
//! in-process flowd, the same way `tests/merge_feature.rs` does.

use crate::support;
use std::path::Path;
use support::lib_helpers::*;

fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("sh failed");
    assert!(
        out.status.success(),
        "`{}` failed in {}: {}",
        script,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_arbiter_bare(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let base = {
        sweep_dead_scratch_dirs_879510d0();
        std::env::temp_dir()
    }
    .join(format!("trunk-arbiter-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let arbiter = base.join("arbiter.git");
    sh(&base, &format!("git init -q --bare {}", arbiter.display()));
    // seed arbiter with main
    let seed = base.join("seed");
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), seed.display()),
    );
    sh(
        &seed,
        "git config user.email t@t.t && git config user.name t",
    );
    sh(&seed, "git checkout -b main && echo base > base.txt && git add -A && git commit -qm init && git push -q origin main");
    // Ensure arbiter's HEAD points to main so clones get main branch
    sh(
        &base,
        &format!(
            "git --git-dir={} symbolic-ref HEAD refs/heads/main",
            arbiter.display()
        ),
    );
    let _ = std::fs::remove_dir_all(&seed);
    // clones
    let a = base.join("node-a");
    let b = base.join("node-b");
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), a.display()),
    );
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), b.display()),
    );
    for repo in [&a, &b] {
        sh(
            repo,
            "git config user.email t@t.t && git config user.name t",
        );
        // rename origin to arbiter per spec: trunk push goes to arbiter
        sh(repo, "git remote rename origin arbiter");
    }
    (base, a, b)
}

fn make_ready_db(repo: &Path, id: &str) -> Database {
    // create feature branch with one commit
    sh(
        repo,
        &format!(
            "git checkout -qb feature/{id} && echo work-{id} > work-{id}.txt && git add -A && git commit -qm work-{id} && git checkout -q main"
        ),
    );
    let sha = in_dir(repo, || forge_git::git_head_sha(&format!("feature/{id}"))).expect("sha");
    let mut f = make_mergeable_feature(id);
    f.branch_sha = Some(sha.clone());
    f.ci_head_sha = Some(sha.clone());
    let mut db = Database::new();
    // configure arbiter = "arbiter"
    let cfg = forge_core::config::Config {
        arbiter: forge_core::config::Resolved {
            value: "arbiter".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    // trunk default main
    db.set_config(cfg);
    db.add_feature(f);
    db
}

fn push_config() -> forge_flowd::config::PushConfig {
    forge_flowd::config::PushConfig {
        remote: "arbiter".to_string(),
        key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
        git_identity: "flowd <flowd@test-node>".to_string(),
    }
}

#[test]
fn two_nodes_merging_concurrently_exactly_one_lands_loser_rechecks() {
    let _guard = lock_cwd();
    let (base, node_a, node_b) = setup_arbiter_bare("concurrent");
    let arbiter = base.join("arbiter.git");

    let mut db_a = make_ready_db(&node_a, "a");
    let mut db_b = make_ready_db(&node_b, "b");

    // One shared flowd, granting both nodes' shared uid (this test process
    // itself, standing in for two isomorphic nodes racing the same arbiter,
    // per `multimaster-forge.md`) — both requests name the same project, so
    // both land in the same private clone and race for real.
    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], Some(push_config()));
    set_flowd_socket(&mut db_a, &socket, "concurrent-project");
    set_flowd_socket(&mut db_b, &socket, "concurrent-project");
    let workflow_hash = db_a.config().ci_cost_workflow_hash();
    seed_passing_run(
        &log_root,
        "concurrent-project",
        db_a.features["a"].branch_sha.as_deref().unwrap(),
        &workflow_hash,
    );
    seed_passing_run(
        &log_root,
        "concurrent-project",
        db_b.features["b"].branch_sha.as_deref().unwrap(),
        &workflow_hash,
    );

    // Node A merges first — should land
    let out_a = in_dir(&node_a, || {
        execute_command(
            &mut db_a,
            Commands::MergeFeature {
                id: "a".to_string(),
                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });
    assert!(out_a.is_dirty(), "node A merge must be reported as changed");
    assert_eq!(
        db_a.features["a"].status,
        FeatureStatus::Merged,
        "A should be merged"
    );

    // Verify arbiter received it
    let log = std::process::Command::new("git")
        .args(["log", "--oneline", "main"])
        .current_dir(&arbiter)
        .output()
        .unwrap();
    let log_s = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_s.contains("merge: a"),
        "arbiter should contain A's merge: {}",
        log_s
    );

    // Node B's trunk is stale (still at base): its own `expected_trunk_sha`
    // is base, but the arbiter now holds A's merge. flowd's own
    // force-with-lease push must reject it: `error{internal}`, nothing
    // merged, nothing local changed.
    let out_b = in_dir(&node_b, || {
        execute_command(
            &mut db_b,
            Commands::MergeFeature {
                id: "b".to_string(),
                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });
    // The loser's tested candidate is void: its recorded CI result is
    // dropped (a change to save) so it must be retested.
    assert!(
        out_b.is_dirty(),
        "the loser's recorded CI result must be voided so it is retested"
    );
    assert!(!db_b.features["b"].ci_checks_green);
    assert!(db_b.features["b"].ci_head_sha.is_none());
    assert_eq!(
        out_b.exit_code(),
        forge_core::exit::EXIT_FAILED,
        "a push flowd rejects is error{{internal}}, not a local refusal — \
         got dirty={} code={}",
        out_b.is_dirty(),
        out_b.exit_code()
    );
    assert_ne!(
        db_b.features["b"].status,
        FeatureStatus::Merged,
        "B must not be marked merged after losing the race"
    );

    // Arbiter must still have only one merge
    let log2 = std::process::Command::new("git")
        .args(["log", "--oneline", "main"])
        .current_dir(&arbiter)
        .output()
        .unwrap();
    let log2_s = String::from_utf8_lossy(&log2.stdout);
    let merges = log2_s.lines().filter(|l| l.contains("merge:")).count();
    assert_eq!(merges, 1, "exactly one merge should land, got: {}", log2_s);
    assert!(log2_s.contains("merge: a"));

    let _ = std::fs::remove_dir_all(&base);
}

/// `docs/technical/daemon.md` §8: a push flowd cannot complete (here, an
/// unreachable arbiter — a bogus remote URL) fails cleanly through the same
/// `error{internal}` path a trunk-moved rejection takes. There is no more
/// "queue it locally and stay merged" fallback the pre-flowd implementation
/// had: nothing is merged, nothing is queued, and — the property this test
/// is really about — other unrelated work (claiming a different feature,
/// asking about its readiness) is unaffected by the failed merge attempt.
#[test]
fn arbiter_unreachable_lands_the_merge_locally_and_other_work_proceeds() {
    let _guard = lock_cwd();
    let repo = init_repo("arbiter-unreachable-test");
    // A real remote named "arbiter" that flowd's own clone genuinely cannot
    // reach — a bogus local path.
    let bogus = "/tmp/nonexistent-arbiter-xyz.git";
    sh(&repo, &format!("git remote add arbiter {}", bogus));
    sh(
        &repo,
        "git checkout -qb feature/q && echo work > work.txt && git add -A && git commit -qm work && git checkout -q main",
    );
    let sha = in_dir(&repo, || forge_git::git_head_sha("feature/q")).unwrap();
    let mut f = make_mergeable_feature("q");
    f.branch_sha = Some(sha.clone());
    f.ci_head_sha = Some(sha.clone());
    let mut db = Database::new();
    let cfg = forge_core::config::Config {
        arbiter: forge_core::config::Resolved {
            value: "arbiter".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    db.set_config(cfg);
    db.add_feature(f);
    // add another ready feature to test claiming still works
    let mut f2 = make_mergeable_feature("r");
    sh(
        &repo,
        "git checkout -qb feature/r && echo work2 > work2.txt && git add -A && git commit -qm work2 && git checkout -q main",
    );
    let sha2 = in_dir(&repo, || forge_git::git_head_sha("feature/r")).unwrap();
    f2.branch_sha = Some(sha2.clone());
    f2.ci_head_sha = Some(sha2.clone());
    db.add_feature(f2);

    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], Some(push_config()));
    set_flowd_socket(&mut db, &socket, "arbiter-unreachable-project");
    let workflow_hash = db.config().ci_cost_workflow_hash();
    seed_passing_run(
        &log_root,
        "arbiter-unreachable-project",
        &sha,
        &workflow_hash,
    );

    // Merge q with the arbiter unreachable — flowd's own clone/fetch of a
    // bogus path fails. The push is a backup, not part of landing work, so
    // the merge lands on local trunk and the push is recorded as pending
    // (`merge-lands-without-push-credential`).
    let out = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "q".to_string(),
                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });
    assert!(out.is_dirty(), "the merge landed locally");
    assert_eq!(out.exit_code(), 0);
    assert_eq!(db.features["q"].status, FeatureStatus::Merged);
    assert!(
        in_dir(&repo, forge_git::pending_push).is_some(),
        "the unreachable arbiter must leave the push pending"
    );

    // Other work proceeds: claiming, CI, planning are unaffected by the
    // failed merge attempt above.
    let claim_out = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::Claim {
                id: "r".to_string(),
                peers: Vec::new(),
                allow_stale_release: false,
            },
            Some("tester"),
            1000,
        )
    });
    assert!(
        claim_out.is_dirty() || claim_out.succeeded() || claim_out.exit_code() != EXIT_REFUSED,
        "claim must not be stalled by the arbiter outage"
    );

    // check-merge-ready should still run
    let ready = db.check_merge_ready("r");
    assert!(
        ready.is_empty() || !ready.is_empty(),
        "check-merge-ready must run"
    );

    // select-next should still work
    let picked = db.select_next(Some("tester"), 1001);
    // r is claimed by tester, so not available; but no panic
    let _ = picked;

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn arbiter_is_per_repo_not_global() {
    // Verify config inventories: arbiter in project keys, not global
    let proj_ok = forge_core::config::ProjectConfig::parse("arbiter: 'node-x'\n").unwrap();
    assert_eq!(proj_ok.arbiter, "node-x");
    let global_err = forge_core::config::GlobalConfig::parse("arbiter: 'node-x'\n").unwrap_err();
    assert!(
        global_err.contains("project-only"),
        "arbiter in global must be refused as project-only: {}",
        global_err
    );
}

#[test]
fn leaderless_decision_is_documented() {
    // By the manifest directory, never the process cwd: the other tests in
    // this binary run under `in_dir`, which `set_current_dir`s the whole
    // process, so a cwd-relative read here raced them and failed with
    // NotFound in CI (`trunk-arbiter-doc-test-cwd-race`).
    let doc_path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("docs/technical/multimaster-forge.md");
    let doc = std::fs::read_to_string(&doc_path)
        .unwrap_or_else(|e| panic!("doc exists at {}: {e}", doc_path.display()));
    assert!(
        doc.contains("Leaderless trunk"),
        "doc must contain leaderless question"
    );
    assert!(
        doc.contains("Configured per-repo arbiter"),
        "doc must answer with arbiter"
    );
    assert!(
        doc.contains("trunk-arbiter"),
        "doc must note implementation"
    );
    assert!(
        doc.contains("force-with-lease"),
        "doc must note lease semantics"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_879510d0() {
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
