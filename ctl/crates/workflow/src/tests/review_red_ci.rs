// `sync-all-reports-pass-on-red-ledger` — `include!`d into the same
// `mod tests` as `sync.rs`, sharing its helpers.

    /// The fold `run_ci` applies to each command's result keeps the lost
    /// outcome `forge_ci` classified, so it reaches the feature record.
    #[test]
    fn a_lost_executor_survives_the_fold_into_the_run_result() {
        let empty = || forge_ci::CiResult {
            green: true,
            stdout: String::new(),
            stderr: String::new(),
            tests_collected: 0,
            tests_executed: 0,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: Default::default(),
            exit_code: None,
            interrupted: false,
            infrastructure_class: None,
        };
        let stderr = "flowd protocol error: flowd did not send a response on the established \
                      connection (failed to fill whole buffer)";
        let mut ci = empty();
        let one = forge_ci::CiResult {
            green: false,
            stderr: stderr.to_string(),
            interrupted: forge_ci::outcome_was_interrupted(false, None, stderr, 0),
            infrastructure_class: None,
            ..empty()
        };
        absorb_command_result(&mut ci, one);
        assert!(!ci.green);
        assert!(ci.interrupted, "the lost executor was dropped");
    }

    /// `ctl-sandbox-build-prunes-live-run-tags`: a run whose sandbox image was
    /// missing at container start reaches the step result as interrupted,
    /// with the cause naming the tag, never as a failure.
    #[test]
    fn a_missing_sandbox_image_is_recorded_as_interrupted_naming_the_tag() {
        let tag = "forge-sandbox/bf66aca867ef997a:latest";
        // A stand-in for the container engine's output, so it runs on the host
        // under the unconfined permit (`ctl-refuse-unconfined-run-step`).
        let one = forge_ci::run_ci_script_in_with_grants_env(
            &format!("echo 'docker: Error response from daemon: No such image: {tag}' >&2; exit 125"),
            None,
            None,
            &[],
            std::path::Path::new(""),
            Some(&forge_ci::exec::RunLedgerContext {
                allow_unconfined: true,
                ..Default::default()
            }),
            &[],
            None,
            &[],
        );
        let mut ci = forge_ci::CiResult {
            green: true,
            stdout: String::new(),
            stderr: String::new(),
            tests_collected: 0,
            tests_executed: 0,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: Default::default(),
            exit_code: None,
            interrupted: false,
            infrastructure_class: None,
        };
        absorb_command_result(&mut ci, one);
        assert!(!ci.green && ci.interrupted, "{ci:?}");
        assert!(ci.stderr.contains(&forge_ci::missing_image_cause(tag)), "{}", ci.stderr);
        let root = std::env::temp_dir().join(format!(
            "forge-wf-missing-image-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("proj.plan");
        forge_core::plan::bootstrap(&store).unwrap();
        let key = forge_core::plan::results::ResultKey {
            sha: "c0ffee0000000000000000000000000000000002".to_string(),
            workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: "wh".to_string(),
            image: "forge-sandbox/bf66aca867ef997a".to_string(),
        };
        let record = crate::ci_step_record(
            &store,
            &key,
            &ci,
            1_000,
            995,
            &[],
            None,
            (None, std::path::Path::new("/nonexistent-repo"), "main"),
        );
        assert_eq!(record.conclusion, forge_core::StepConclusion::Interrupted);
        // `ci-infrastructure-failure-classes-and-per-check-outcomes`: a lost
        // image is a named class, so it earns the one rerun, and a second
        // loss is red with the class.
        assert_eq!(record.infrastructure_class.as_deref(), Some("sandbox_image"));
        let first = crate::attempt_of(&ci, 1, 1_000, None);
        assert!(crate::needs_infrastructure_rerun(&first));
        let mut again = ci.clone();
        crate::settle_attempt(&mut again, std::slice::from_ref(&first));
        assert!(!again.green && !again.interrupted, "{again:?}");
        assert_eq!(
            again.infrastructure_class,
            Some(forge_ci::InfrastructureClass::SandboxImage)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
