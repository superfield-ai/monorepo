use crate::support;
use support::lib_helpers::*;

#[test]

fn backup_pushes_the_configured_trunk_rather_than_a_hardcoded_main() {
    let _guard = lock_cwd();

    let (repo, origin) = repo_with_named_trunk("forgectl-backup-trunk-test", "trunk");

    let db = db_with_configured_trunk("trunk");

    let report = in_dir(&repo, || backup(&db, None));

    assert_eq!(report.exit_code(), 0, "{}", report.message());

    assert_eq!(report.message(), "pushed origin/trunk");

    let pushed = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "trunk"],
        repo.to_str(),
    );

    assert!(
        pushed.exit_ok && !pushed.stdout.trim().is_empty(),
        "origin should hold the configured trunk, not something called main"
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn backup_pushes_a_named_branch_instead_of_the_trunk() {
    let _guard = lock_cwd();

    let (repo, origin) = repo_with_named_trunk("forgectl-backup-named-test", "trunk");

    sh(

&repo,

"git checkout -qb feature/long && echo work > work.txt && git add -A && git commit -qm work",

);

    let db = db_with_configured_trunk("trunk");

    let report = in_dir(&repo, || backup(&db, Some("feature/long".to_string())));

    assert_eq!(report.exit_code(), 0, "{}", report.message());

    let pushed = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "feature/long"],
        repo.to_str(),
    );

    assert!(
        pushed.exit_ok && !pushed.stdout.trim().is_empty(),
        "origin should hold the branch that was named"
    );

    let trunk_pushed = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "trunk"],
        repo.to_str(),
    );

    assert!(
        trunk_pushed.exit_ok && trunk_pushed.stdout.trim().is_empty(),
        "naming a branch must push that branch and nothing else"
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn backup_refuses_a_refspec_argument_rather_than_deleting_the_remote_branch() {
    let _guard = lock_cwd();

    let (repo, origin) = repo_with_named_trunk("forgectl-backup-refspec-test", "trunk");

    sh(
        &repo,
        "git branch precious && git push -q origin trunk precious",
    );

    let db = db_with_configured_trunk("trunk");

    let report = in_dir(&repo, || {
        backup(&db, Some(":refs/heads/precious".to_string()))
    });

    assert_eq!(report.exit_code(), 1, "a deletion must not report success");

    assert_eq!(
        report.message(),
        "':refs/heads/precious' is not a valid git branch name — nothing was pushed"
    );

    let survived = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "precious"],
        repo.to_str(),
    );

    assert!(
        survived.exit_ok && !survived.stdout.trim().is_empty(),
        "origin/precious was deleted by a command whose job is backing it up"
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn backup_with_no_origin_says_so_plainly_and_fails() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-backup-noorigin-test");

    let db = Database::new();

    let report = in_dir(&repo, || backup(&db, None));

    assert_eq!(report.exit_code(), 1);

    assert_eq!(
        report.message(),
        "no 'origin' remote configured — nothing to push main to"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn backup_surfaces_gits_own_error_text_when_the_push_fails() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-backup-pushfail-test");

    sh(
        &repo,
        "git remote add origin /nonexistent/does-not-exist.git",
    );

    let db = Database::new();

    let report = in_dir(&repo, || backup(&db, None));

    assert_eq!(report.exit_code(), 1);

    let message = report.message();

    assert!(
        message.starts_with("push of main to origin failed: "),
        "unexpected message: {}",
        message
    );

    assert!(
        message.contains("/nonexistent/does-not-exist.git"),
        "git names the remote it could not reach; that text must survive: {}",
        message
    );

    let _ = std::fs::remove_dir_all(&repo);
}
