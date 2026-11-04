// Split out of `tests/sync.rs` purely to stay under this workspace's
// per-file navigation ceiling (`tests/source_layout.rs`, `MAX_SOURCE_LINES`)
// — `include!`d into the same `mod tests` block as `sync.rs` (see
// `crate::tests`), so it shares that module's helpers (`feature`,
// `repo_with_worktree`, `sh`, `set_ci_command`, `lock_cwd`/`CWD`, ...)
// without duplicating them, and in particular shares the *same* `CWD` mutex
// — a second, independent mutex here would let one of these tests race a
// `sync.rs` test that also mutates the process's own working directory.

/// The whole reason `run-ci-command-not-worktree-scoped` exists: `run_ci`
/// used to read `ci.command` only from `Database::effective_ci_command`
/// — this process's own resolved config, commonly the *coordinator's*
/// main checkout — never from the target feature's own worktree, even
/// though `ci_command` itself already runs *inside* that worktree. A
/// feature that changed its own `.forgectl.yaml` `ci.command` (as
/// `eng-plan-tests` did) therefore had that change silently ignored by
/// `run-ci`/`sync-all` invoked from anywhere else — exactly the gap that
/// let a broken CI image go unnoticed until a feature invoked correctly
/// from its own worktree hit it directly.
///
/// `feature/x`'s own `.forgectl.yaml`, committed only in its worktree,
/// sets a *different* `ci.command` than the caller's own resolved
/// config below — one that prints a marker line the caller's command
/// does not, so the two are observably distinguishable from the run's
/// output rather than from prose. The run executes in a private clone of
/// the sha (`run-ci-private-clone`), so its output, not a file, is what
/// survives it. Pre-fix this fails (the caller's command runs,
/// `ran-worktree-command` is never printed); post-fix the worktree's own
/// command runs instead.
#[test]
fn run_ci_reads_ci_command_from_the_feature_worktree_not_the_caller_config() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let repo = repo_with_worktree_ahead("forge-workflow-ci-command-worktree-scope-test");
    let previous = std::env::current_dir().unwrap();

    sh(
        &repo.join("../wt-x"),
        "printf 'ci:\\n  command: \"echo ran-worktree-command\"\\n' \
         > .forgectl.yaml && git add -A && git commit -qm 'feature ci command'",
    );

    std::env::set_current_dir(&repo).unwrap();
    let mut db = Database::new();
    db.add_feature(feature("x", "feature/x"));
    // The caller's own resolved config — what a coordinator sitting in
    // the main checkout, still on trunk, would read for `ci.command`
    // before `feature/x`'s change has merged.
    set_ci_command(&mut db, "echo ran-caller-command");

    let msg = run_ci(&mut db, "x").unwrap();
    std::env::set_current_dir(&previous).unwrap();

    assert!(msg.contains("ci=PASS"), "{}", msg);
    assert!(db.features["x"].ci_checks_green);
    assert!(
        ci_printed(&db, "x", "ran-worktree-command"),
        "the feature worktree's own ci.command should have run: {msg}"
    );
    assert!(
        !ci_printed(&db, "x", "ran-caller-command"),
        "the caller's ci.command must not have run instead of the worktree's own: {msg}"
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// The other half of `run-ci-command-not-worktree-scoped`'s test plan: a
/// branch that exists but has no *linked* worktree
/// (`git_worktree_for_branch` returns `None`, the `None` arm of
/// `match &worktree` further down in `run_ci` — the branch is checked
/// out in place instead) has no other checkout to prefer `ci.command`
/// from, and must keep resolving it exactly as it always did: from the
/// caller's own resolved config. This is the fallback the worktree-aware
/// fix must not break.
#[test]
fn run_ci_falls_back_to_the_callers_ci_command_when_the_branch_has_no_worktree() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let root = std::env::temp_dir().join(format!(
        "forge-workflow-ci-command-no-worktree-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    sh(
        &root,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &root,
        "echo ok > marker.txt && git add -A && git commit -qm init",
    );
    // No `git worktree add`: `feature/x` exists only as a branch ref, so
    // `git_worktree_for_branch` returns `None`. It carries one commit ahead
    // of trunk, since a branch with nothing ahead is answered `NO-CHANGE`
    // before any command runs.
    sh(
        &root,
        "git checkout -qb feature/x && echo change > change.txt && git add -A \
         && git commit -qm change && git checkout -q main",
    );

    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&root).unwrap();

    let mut db = Database::new();
    db.add_feature(feature("x", "feature/x"));
    set_ci_command(&mut db, "echo ran-callers-command");

    let msg = run_ci(&mut db, "x").unwrap();
    std::env::set_current_dir(&previous).unwrap();

    assert!(msg.contains("ci=PASS"), "{}", msg);
    assert!(db.features["x"].ci_checks_green);
    assert!(
        ci_printed(&db, "x", "ran-callers-command"),
        "the caller's own ci.command should still run when there is no worktree to \
         prefer instead: {msg}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
