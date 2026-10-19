// `sync-all-reports-pass-on-red-ledger` — `include!`d into the same
// `mod tests` as `sync.rs`, sharing its helpers.

    /// The feature exactly as `run_ci` leaves it after a CI command that
    /// exited non-zero and wrote no `FORGECTL_CI_REPORT`: not green, stamped
    /// with the commit it ran against and the run that recorded it, both test
    /// counts at 0. These are the facts flowd's ledger line carries.
    fn after_red_ci(sha: &str) -> Database {
        let mut db = Database::new();
        let mut f = feature("x", "feature/x");
        f.branch_sha = Some(sha.to_string());
        f.ci_checks_green = false;
        f.ci_head_sha = Some(sha.to_string());
        f.ci_run_id = Some("3698740-0-ci".to_string());
        db.add_feature(f);
        db
    }

    /// On 2026-10-15 sync-all printed `review=pass` for a run whose ledger
    /// line had exit_code 101: the review gate judged only test counts, and
    /// zero counts read as "no signal".
    #[test]
    fn review_of_a_red_ci_run_fails_and_names_the_run() {
        let sha = "be869312aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut db = after_red_ci(sha);

        let msg = sync_review(&mut db, "x").unwrap();

        assert_eq!(
            msg, "x: review=fail sha=be869312 ci=FAIL run=3698740-0-ci",
            "the printed verdict must match the red CI result"
        );
        assert_eq!(db.features["x"].review_verdict, GateVerdict::Fail);
    }

    /// A red result recorded for an older commit says nothing about this one,
    /// so the review falls back to the test-count reading.
    #[test]
    fn red_ci_on_another_commit_does_not_fail_this_review() {
        let mut db = after_red_ci("1111111111111111111111111111111111111111");
        db.features.get_mut("x").unwrap().branch_sha =
            Some("2222222222222222222222222222222222222222".to_string());

        let msg = sync_review(&mut db, "x").unwrap();

        assert_eq!(msg, "x: review=pass sha=22222222");
    }
