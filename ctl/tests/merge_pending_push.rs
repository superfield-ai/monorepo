//! `merge-lands-without-push-credential`: a missing or unusable push
//! credential, or a failed push, never blocks `merge-feature`. The merge lands
//! on the local trunk, the push is recorded as pending, the command succeeds,
//! and `forgectl backup` is the retry. Work-related refusals still refuse.
//!
//! Every test runs against a real in-process flowd, a throwaway repo, and a
//! throwaway bare remote. Nothing here touches the operator's flowd.

use crate::support;
use support::lib_helpers::*;

fn push_config(remote: &str, key: &str) -> forge_flowd::config::PushConfig {
    forge_flowd::config::PushConfig {
        remote: remote.to_string(),
        key: PathBuf::from(key),
        git_identity: "flowd <flowd@test-node>".to_string(),
    }
}

fn merge(db: &mut Database, repo: &Path) -> CommandOutcome {
    in_dir(repo, || {
        execute_command(
            db,
            Commands::MergeFeature {
                id: "a".to_string(),
                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    })
}

fn bare_origin(repo: &Path, suffix: &str) -> PathBuf {
    let origin = repo.parent().unwrap().join(format!(
        "{}-{suffix}.git",
        repo.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&origin);
    sh(repo, &format!("git init -q --bare {}", origin.display()));
    sh(&origin, "git symbolic-ref HEAD refs/heads/main");
    sh(repo, &format!("git remote add origin {}", origin.display()));
    sh(repo, "git push -q origin main");
    origin
}

/// A flowd for project `project` with a passing run seeded for the feature.
fn flowd_for(
    db: &mut Database,
    project: &str,
    push: Option<forge_flowd::config::PushConfig>,
    seed_run: bool,
) {
    let head_sha = db.features["a"].branch_sha.clone().unwrap();
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], push);
    set_flowd_socket(db, &socket, project);
    if seed_run {
        seed_passing_run(&log_root, project, &head_sha, &workflow_hash);
    }
}

fn local_main(repo: &Path) -> String {
    in_dir(repo, || forge_git::git_head_sha("main")).unwrap()
}

fn remote_main(origin: &Path) -> String {
    let out = forge_git::run_in(
        "git",
        &["rev-parse", "main"],
        Some(origin.to_str().unwrap()),
    );
    out.stdout.trim().to_string()
}

fn assert_landed_locally(db: &Database, repo: &Path, before: &str) {
    assert_eq!(db.features["a"].status, FeatureStatus::Merged);
    assert_ne!(local_main(repo), before, "local trunk must have advanced");
    assert!(in_dir(repo, || !forge_git::git_branch_exists("feature/a")));
}

#[test]
fn no_push_section_lands_locally_records_pending_and_succeeds() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-pending-no-section", "a");
    let origin = bare_origin(&repo, "origin");
    flowd_for(&mut db, "pending-no-section", None, true);
    let before = local_main(&repo);

    let outcome = merge(&mut db, &repo);

    assert_eq!(outcome.exit_code(), 0);
    assert!(outcome.is_dirty());
    assert_landed_locally(&db, &repo, &before);
    let pending = in_dir(&repo, forge_git::pending_push).expect("push must be recorded pending");
    assert_eq!(pending.0, "main");
    assert_eq!(pending.1, local_main(&repo));
    assert_eq!(remote_main(&origin), before, "nothing may have been pushed");

    // `forgectl backup` is the retry: it pushes the trunk and clears the record.
    let backup = in_dir(&repo, || {
        execute_command(&mut db, Commands::Backup { branch: None }, None, 0)
    });
    assert_eq!(backup.exit_code(), 0);
    assert_eq!(remote_main(&origin), local_main(&repo));
    assert!(in_dir(&repo, forge_git::pending_push).is_none());

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&origin);
}

#[test]
fn an_unusable_ssh_push_key_lands_locally_and_names_the_key_path() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-pending-bad-key", "a");
    // An ssh-shaped remote: the key is the credential, and it is not a file.
    sh(&repo, "git remote add origin git@example.invalid:o/r.git");
    let key = "/nonexistent/forgectl-test-push-key";
    flowd_for(
        &mut db,
        "pending-bad-key",
        Some(push_config("origin", key)),
        true,
    );
    let before = local_main(&repo);

    let outcome = merge(&mut db, &repo);

    assert_eq!(outcome.exit_code(), 0);
    assert_landed_locally(&db, &repo, &before);
    let pending = in_dir(&repo, forge_git::pending_push).expect("push must be recorded pending");
    assert!(
        pending.2.contains(key),
        "cause must name the key: {}",
        pending.2
    );
    assert!(!pending.2.contains('\n'));

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn a_failed_push_lands_locally_and_leaves_the_remote_untouched() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-pending-failed-push", "a");
    let origin = bare_origin(&repo, "origin");
    // The remote refuses every update, whatever git version is in use.
    let hook = origin.join("hooks").join("pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    sh(&origin, "chmod +x hooks/pre-receive");
    flowd_for(
        &mut db,
        "pending-failed-push",
        Some(push_config(
            "origin",
            "/nonexistent/unused-for-local-remotes",
        )),
        true,
    );
    let before = local_main(&repo);

    let outcome = merge(&mut db, &repo);

    assert_eq!(outcome.exit_code(), 0);
    assert_landed_locally(&db, &repo, &before);
    assert!(in_dir(&repo, forge_git::pending_push).is_some());
    assert_eq!(remote_main(&origin), before, "the remote must be unchanged");

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&origin);
}

#[test]
fn a_missing_run_ledger_line_still_refuses_without_a_push_section() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-pending-no-ledger", "a");
    flowd_for(&mut db, "pending-no-ledger", None, false);
    let before = local_main(&repo);

    let outcome = merge(&mut db, &repo);

    assert_ne!(outcome.exit_code(), 0);
    assert!(!outcome.is_dirty());
    assert_eq!(local_main(&repo), before);
    assert_ne!(db.features["a"].status, FeatureStatus::Merged);
    assert!(in_dir(&repo, forge_git::pending_push).is_none());

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn a_successful_push_records_nothing_pending() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-pending-success", "a");
    let origin = bare_origin(&repo, "origin");
    flowd_for(
        &mut db,
        "pending-success",
        Some(push_config(
            "origin",
            "/nonexistent/unused-for-local-remotes",
        )),
        true,
    );

    let outcome = merge(&mut db, &repo);

    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(db.features["a"].status, FeatureStatus::Merged);
    assert_eq!(remote_main(&origin), local_main(&repo));
    assert!(in_dir(&repo, forge_git::pending_push).is_none());

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&origin);
}
