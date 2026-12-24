// `tests-never-mutate-process-env`: the `FORGECTL_AGENT` parity test, which
// re-runs itself in child processes with the variable set and removed.
// `include!`d into the same `mod tests` as `sync.rs`, whose helpers it uses.

/// Test-plan item 1, and the regression this whole feature exists to make
/// structurally impossible: a `sync-all`/`run_ci` with `FORGECTL_AGENT` set
/// in the caller's shell and one without return the same ci verdict for the
/// same commit.
///
/// Before confinement the command ran on the host and inherited the
/// caller's whole environment (`AGENTS.md`'s gate warning names this exact
/// variable), so a `ci_command` that reads it — this repository's own
/// `cargo test --workspace` gate is two such tests away from being one —
/// saw a different value depending on who called it. The variable reaches a
/// child copy of this test through `Command::env`, never this process.
#[test]
fn sync_all_returns_the_same_ci_verdict_with_or_without_forgectl_agent_set() {
    const TEST: &str =
        "tests::sync_all_returns_the_same_ci_verdict_with_or_without_forgectl_agent_set";
    if skip_without_docker() {
        return;
    }
    // `tests-never-mutate-process-env`: the caller's `FORGECTL_AGENT` is
    // set (and removed) on a child copy of this test through
    // `Command::env`, never with `std::env::set_var` on this process
    // while other test threads read its environment. Each child runs
    // `run_ci` once and asserts PASS; the parent requires both to pass.
    //
    // The child's cwd is pinned to this crate's directory: otherwise it
    // inherits whatever this process's cwd is at spawn time, which another
    // test may have `set_current_dir`'d into a scratch dir and deleted —
    // and the child's `current_dir()` then fails with NotFound.
    if !forge_core::test_home::is_rerun_of(TEST) {
        let cwd = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
        forge_core::test_home::rerun_with_env(
            TEST,
            &[("FORGECTL_AGENT", Some("ultracode-wave-x".as_ref()))],
            Some(cwd),
        );
        forge_core::test_home::rerun_with_env(TEST, &[("FORGECTL_AGENT", None)], Some(cwd));
        return;
    }
    let _guard = lock_cwd();
    let repo = repo_with_worktree_ahead("forge-workflow-env-parity-test");
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();

    let mut db = Database::new();
    db.add_feature(feature("x", "feature/x"));
    // Green only if the container never saw the variable — the "same
    // command, two verdicts" bug in one line.
    set_ci_command(&mut db, "test -z \"$FORGECTL_AGENT\"");

    let agent = std::env::var("FORGECTL_AGENT").ok();
    let verdict = run_ci(&mut db, "x").unwrap();
    std::env::set_current_dir(&previous).unwrap();

    assert!(
        verdict.contains("ci=PASS"),
        "FORGECTL_AGENT={agent:?} in the caller's shell changed the confined command's verdict: {}",
        verdict
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// `ci-flake-audit-and-recheck-log`: the open flake audits reach the confined
/// CI command as `FORGECTL_FLAKE_AUDITS`, one line of JSON, with `skip` true
/// for an audit whose skip is in force. The command is green only if it saw
/// that value, so a run that dropped it is red.
#[test]
fn run_ci_hands_the_confined_command_the_open_flake_audits() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let repo = repo_with_worktree_ahead("forge-workflow-flake-audits-env-test");
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();

    let mut db = Database::new();
    db.add_feature(feature("x", "feature/x"));
    db.add_feature(feature("repair", "feature/repair"));
    let mut audit = forge_core::flake_audit::open(
        forge_core::flake_audit::OpenRequest {
            id: "lock".to_string(),
            test: "binary::lock::t".to_string(),
            package: "forgectl".to_string(),
            repair_feature: "repair".to_string(),
            opening: forge_core::flake_audit::Opening {
                candidate: None,
                candidate_sha: String::new(),
                outcomes: vec![
                    forge_core::flake_audit::Outcome::Pass,
                    forge_core::flake_audit::Outcome::Fail,
                ],
                trunk_sha: String::new(),
                trunk_outcome: forge_core::flake_audit::Outcome::Pass,
            },
            expires: None,
        },
        &db.features,
        &db.flake_audits,
        now_secs(),
    )
    .unwrap();
    let receipt = forge_core::flake_audit::Receipt::from_json(
        r#"{"test":"binary::lock::t","runs":[
            {"tree":"trunk","mode":"alone","outcome":"pass"},
            {"tree":"trunk","mode":"suite","outcome":"fail"}]}"#,
    )
    .unwrap();
    audit.record_grade(receipt, now_secs()).unwrap();
    db.flake_audits.insert("lock".to_string(), audit);
    set_ci_command(
        &mut db,
        r#"case "$FORGECTL_FLAKE_AUDITS" in *'"id":"lock"'*'"libtest":"lock::t"'*'"skip":true'*) exit 0 ;; *) echo "got: $FORGECTL_FLAKE_AUDITS" >&2; exit 1 ;; esac"#,
    );

    let verdict = run_ci(&mut db, "x").unwrap();
    std::env::set_current_dir(&previous).unwrap();
    assert!(
        verdict.contains("ci=PASS"),
        "the confined command did not see the open audit with its skip: {verdict}"
    );
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}
