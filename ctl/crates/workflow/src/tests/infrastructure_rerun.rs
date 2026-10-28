// `ci-infrastructure-failure-classes-and-per-check-outcomes`: a run lost to a
// named infrastructure class is recorded as interrupted with the class, run
// once more, and both attempts are kept; a second interruption is red and
// names the class. `include!`d into `mod tests` like its siblings, sharing
// the helpers in `sync.rs`.

mod infrastructure_rerun {
    use super::*;
    use crate::{
        attempt_of, ci_step_record, needs_infrastructure_rerun, settle_attempt,
        with_one_infrastructure_rerun,
    };
    use forge_ci::{CiResult, InfrastructureClass};
    use forge_core::plan::results::StepAttempt;
    use forge_core::StepConclusion;

    fn lost(class: Option<InfrastructureClass>, stderr: &str) -> CiResult {
        CiResult {
            green: false,
            stdout: String::new(),
            stderr: stderr.to_string(),
            tests_collected: 0,
            tests_executed: 0,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: Default::default(),
            exit_code: Some(137),
            interrupted: true,
            infrastructure_class: class,
        }
    }

    fn attempt(conclusion: StepConclusion, class: Option<&str>) -> StepAttempt {
        StepAttempt {
            attempt: 1,
            conclusion,
            recorded_at: 1,
            infrastructure_class: class.map(str::to_string),
            run_id: None,
        }
    }

    /// The policy: an attempt lost to a class runs once more, and the second
    /// is handed the first; a second loss does not start a third.
    #[test]
    fn an_attempt_lost_to_an_infrastructure_class_is_run_once_more_and_never_twice() {
        let mut seen: Vec<Vec<StepAttempt>> = Vec::new();
        let msg = with_one_infrastructure_rerun("x", |prior| {
            seen.push(prior.to_vec());
            let n = prior.len() as u32 + 1;
            Ok((
                format!("x: attempt {n}"),
                Some(StepAttempt {
                    attempt: n,
                    ..attempt(StepConclusion::Interrupted, Some("eagain"))
                }),
            ))
        })
        .unwrap();
        assert_eq!(seen.len(), 2, "one rerun, never two");
        assert!(seen[0].is_empty());
        assert_eq!(seen[1].len(), 1);
        assert_eq!(seen[1][0].infrastructure_class.as_deref(), Some("eagain"));
        assert!(msg.contains("x: attempt 1"), "{msg}");
        assert!(
            msg.contains("x: infrastructure failure: eagain: running CI once more"),
            "{msg}"
        );
        assert!(msg.contains("x: attempt 2"), "{msg}");
    }

    /// A green, a plain red, a stopped run (interrupted with no class) and a
    /// path that decided nothing each run once.
    #[test]
    fn a_decided_or_stopped_attempt_is_not_run_again() {
        for first in [
            Some(attempt(StepConclusion::Success, None)),
            Some(attempt(StepConclusion::Failure, None)),
            Some(attempt(StepConclusion::Interrupted, None)),
            None,
        ] {
            let mut calls = 0;
            with_one_infrastructure_rerun("x", |_| {
                calls += 1;
                Ok(("x".to_string(), first.clone()))
            })
            .unwrap();
            assert_eq!(calls, 1, "{first:?}");
        }
    }

    /// A first interruption stays interrupted with its class. The same loss
    /// on the rerun is red, keeps the class, and its log says so.
    #[test]
    fn a_second_interruption_is_red_and_names_its_class() {
        let mut first = lost(Some(InfrastructureClass::Lost), "");
        settle_attempt(&mut first, &[]);
        let first_attempt = attempt_of(&first, 1, 10, Some("run-1".to_string()));
        assert_eq!(first_attempt.conclusion, StepConclusion::Interrupted);
        assert_eq!(first_attempt.infrastructure_class.as_deref(), Some("lost"));
        assert!(needs_infrastructure_rerun(&first_attempt));

        let mut second = lost(Some(InfrastructureClass::Lost), "");
        settle_attempt(&mut second, std::slice::from_ref(&first_attempt));
        assert!(!second.green && !second.interrupted, "{second:?}");
        assert_eq!(second.infrastructure_class, Some(InfrastructureClass::Lost));
        assert!(
            second
                .stderr
                .contains("infrastructure failure: lost: attempt 2 of 2 was lost too"),
            "{}",
            second.stderr
        );
        let second_attempt = attempt_of(&second, 2, 20, Some("run-2".to_string()));
        assert_eq!(second_attempt.conclusion, StepConclusion::Failure);
        assert_eq!(second_attempt.infrastructure_class.as_deref(), Some("lost"));
        assert!(!needs_infrastructure_rerun(&second_attempt));

        // A rerun that is decided keeps its own verdict.
        let mut green = lost(None, "");
        green.green = true;
        green.interrupted = false;
        settle_attempt(&mut green, std::slice::from_ref(&first_attempt));
        assert!(green.green);
    }

    /// Defeat run, through the record `run_ci` writes: the same EAGAIN log is
    /// an interrupted `eagain` record that earns a rerun with the classifier,
    /// and a plain `failure` record with no class and no rerun without it.
    #[test]
    fn defeat_without_the_eagain_classifier_the_run_is_recorded_plain_red() {
        let log = "awk: write failure (Resource temporarily unavailable)";
        let without: Vec<forge_ci::Classifier> = forge_ci::CLASSIFIERS
            .iter()
            .copied()
            .filter(|(c, _)| *c != InfrastructureClass::Eagain)
            .collect();
        let root = std::env::temp_dir().join(format!(
            "forge-wf-defeat-{}-{:?}",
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
            image: "img".to_string(),
        };
        let recorded = |table: &[forge_ci::Classifier]| {
            let class =
                forge_ci::classify_infrastructure_failure_with(table, false, Some(2), log, 0);
            let mut ci = lost(class, log);
            ci.exit_code = Some(2);
            ci.interrupted = class.is_some();
            settle_attempt(&mut ci, &[]);
            let record = ci_step_record(
                &store,
                &key,
                &ci,
                2,
                1,
                &[],
                None,
                (None, &root, "main"),
            );
            (record, attempt_of(&ci, 1, 2, None))
        };
        let (with, with_attempt) = recorded(forge_ci::CLASSIFIERS);
        assert_eq!(with.conclusion, StepConclusion::Interrupted);
        assert_eq!(with.infrastructure_class.as_deref(), Some("eagain"));
        assert!(needs_infrastructure_rerun(&with_attempt));

        let (plain, plain_attempt) = recorded(&without);
        assert_eq!(plain.conclusion, StepConclusion::Failure);
        assert_eq!(plain.infrastructure_class, None);
        assert!(!needs_infrastructure_rerun(&plain_attempt));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// End to end through the real `run_ci`: a command the kernel kills with
    /// no report is interrupted (`lost`), run once more, lost again, and so
    /// recorded red with the class. The step result keeps both attempts, each
    /// with its own run log. Starts containers, so it is listed in
    /// ci/not-run-in-ci.tsv.
    #[test]
    fn run_ci_reruns_a_lost_run_once_and_records_the_second_loss_red_with_both_attempts() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-infra-rerun-test");
        let state = repo.parent().unwrap().join("state");
        let store = repo.parent().unwrap().join("proj.plan");
        Database::new().save(&store).expect("bootstrap the plan store");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "echo attempt; exit 137".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            store_path: Some(store.clone()),
            ..Default::default()
        });
        sync_branch(&mut db, "x").unwrap();

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=INTERRUPTED(lost)"), "{msg}");
        assert!(
            msg.contains("x: infrastructure failure: lost: running CI once more"),
            "{msg}"
        );
        assert!(msg.contains("ci=FAIL(infrastructure lost)"), "{msg}");
        let f = &db.features["x"];
        assert!(!f.ci_checks_green && !f.ci_interrupted, "the second loss is red");
        assert_eq!(f.ci_infrastructure_class.as_deref(), Some("lost"));

        let record = crate::scope::recorded_ci_result(&db, "x").expect("a recorded ci result");
        assert_eq!(record.conclusion, StepConclusion::Failure);
        assert_eq!(record.infrastructure_class.as_deref(), Some("lost"));
        let attempts = &record.attempts;
        assert_eq!(attempts.len(), 2, "{attempts:?}");
        assert_eq!(
            (attempts[0].attempt, &attempts[0].conclusion),
            (1, &StepConclusion::Interrupted)
        );
        assert_eq!(
            (attempts[1].attempt, &attempts[1].conclusion),
            (2, &StepConclusion::Failure)
        );
        for a in attempts {
            assert_eq!(a.infrastructure_class.as_deref(), Some("lost"));
        }
        let (first, second) = (
            attempts[0].run_id.clone().expect("first attempt's log"),
            attempts[1].run_id.clone().expect("second attempt's log"),
        );
        assert_ne!(first, second, "each attempt keeps its own log");
        assert_eq!(f.ci_run_id.as_deref(), Some(second.as_str()));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
}
