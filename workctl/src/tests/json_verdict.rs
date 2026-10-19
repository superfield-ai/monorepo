    // The expect: json reask: the one follow-up turn a prose reply gets, and
    // what the round does with that follow-up's answer.

    /// A stand-in claude that answers its first turn with prose and names a
    /// session. It is not named `claude`: that harness has a login profile, and
    /// a run under it refuses on a host with no claude login, as CI is. It
    /// names the `--resume` flag itself instead. A resumed turn (`--resume` in argv) answers with the verdict
    /// object when `verdict_on_resume` is set, and with prose otherwise. Every
    /// call is logged, so a test can count the turns.
    fn session_claude(db: &mut Database, log: &Path, verdict_on_resume: bool) {
        let resumed = if verdict_on_resume {
            r#"{\"done\": true, \"unmet\": [], \"files\": []}"#
        } else {
            "Still prose, no object."
        };
        let script = format!(
            r#"echo "$0 $*" >> '{log}'; case "$0 $*" in *--resume*) printf '%s' '{{"result":"{resumed}","session_id":"s1"}}';; *) printf '%s' '{{"result":"The work is committed, here is what I did.","session_id":"s1"}}';; esac"#,
            log = log.display(),
        );
        db.vendor_register(
            "stub",
            "sh",
            vec!["-c".to_string(), script],
            PromptDelivery::Stdin,
            VendorOutput::JsonField("result".to_string()),
            Some("is_error".to_string()),
        )
        .unwrap();
        db.vendors.get_mut("stub").unwrap().resume_flag = Some("--resume".to_string());
    }

    /// The 2026-10-19 ctx-retention-export round: the agent answered with prose
    /// and no JSON object. workctl must ask once more in the same session, take
    /// that verdict, advance, and run sync.
    #[test]
    fn a_prose_reply_to_a_json_step_is_asked_once_more_in_the_same_session() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("json-reask-same-session");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let turns = store.dir().join("vendor-turns");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: verdict\nsteps:\n  - id: report\n    prompt: report\n    expect: json\n    output: report\n").unwrap();
        db.register_flow("verdict", &flow.name, None, "", flow.steps);
        session_claude(&mut db, &turns, true);
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "stub".into(), flow: "verdict".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 30, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(outcome.succeeded(), "the follow-up verdict must complete the round");
        let turn_log = std::fs::read_to_string(&turns).unwrap();
        let calls: Vec<&str> = turn_log.lines().collect();
        assert_eq!(calls.len(), 2, "one first turn and one follow-up: {turn_log}");
        assert!(calls[1].contains("--resume s1"), "the follow-up must resume the session: {turn_log}");
        let forge_calls = std::fs::read_to_string(log).unwrap();
        assert!(forge_calls.contains("sync-all auth"), "the round must reach forge sync: {forge_calls}");
        let saved = Database::load(&db_path).unwrap();
        let exec = saved.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "the step must advance on the follow-up reply");
        let report: serde_json::Value = serde_json::from_str(&exec.state.variables["report"]).unwrap();
        assert_eq!(report["done"], serde_json::json!(true));
    }

    /// When the follow-up is prose too, the round stays unclean: the step does
    /// not advance and the round fails. The work the agent committed is still
    /// synced, so CI runs on it.
    #[test]
    fn a_follow_up_that_is_still_prose_leaves_the_round_unclean_and_syncs_the_work() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("json-reask-still-prose");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let turns = store.dir().join("vendor-turns");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: verdict\nsteps:\n  - id: report\n    prompt: report\n    expect: json\n    output: report\n").unwrap();
        db.register_flow("verdict", &flow.name, None, "", flow.steps);
        session_claude(&mut db, &turns, false);
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "stub".into(), flow: "verdict".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 30, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(!outcome.succeeded(), "a second prose reply must not complete the round");
        let turn_log = std::fs::read_to_string(&turns).unwrap();
        assert_eq!(turn_log.lines().count(), 2, "the follow-up is asked exactly once: {turn_log}");
        let forge_calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(forge_calls.contains("sync-all auth"), "the committed work must still be synced: {forge_calls}");
        let saved = Database::load(&db_path).unwrap();
        let exec = saved.flow_executions.values().next().unwrap();
        assert!(!exec.state.done, "the step must not advance on prose");
    }

