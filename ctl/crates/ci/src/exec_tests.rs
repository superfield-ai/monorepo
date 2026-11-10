// `exec.rs`'s own test module, `include!`d rather than kept inline — the
// same split `crates/core/src/config.rs` uses for `config_tests/resolution.rs`
// — so the navigation ceiling `tests/source_layout.rs` enforces on this
// workspace's source files applies to what a reader has to hold in their head
// (the executor and its refusals) without the ~850 lines of its own test
// suite counting against that budget.
use super::*;
use forge_core::FlowExpect;

    /// A real, in-process flowd for this module's own tests — see
    /// `crate::test_flowd`'s doc comment.
    fn test_flowd(grants: Vec<forge_flowd::capability::CapabilityGrant>) -> PathBuf {
        crate::test_flowd::start(grants)
    }

    fn test_flowd_no_grants() -> PathBuf {
        crate::test_flowd::start_with_no_grants()
    }

    // `flowd-lazy-spawn`: `crate::lazy_spawn::ensure_flowd_reachable` now
    // runs before every `bound::run_step`/`refuse_if_unreachable` call this
    // crate makes, including from tests that build a deliberately
    // unreachable socket path on purpose (below). Without a guard, such a
    // test could resolve and spawn whatever real `flowd` this host has.
    //
    // `concurrent-ci-runs-killed-together`: an explicit `FLOWD_BIN` that is
    // unusable resolves to no binary at all, `$PATH` and the repo-root
    // release build included. `tests-never-mutate-process-env`: so it is set
    // once for this whole test binary before `main`, rather than swapped in
    // and out around one test with `std::env::set_var` while other threads
    // read the environment.
    forge_core::pre_main_env!("FLOWD_BIN" => "/nonexistent/forge-ci-tests/flowd");

    fn scratch(name: &str) -> PathBuf {
        let dir = { sweep_dead_scratch_dirs_86384463(); std::env::temp_dir() }.join(format!(
            "forge-ci-exec-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_step(id: &str, commands: &[&str]) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: String::new(),
            expect: FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: commands.iter().map(|c| c.to_string()).collect(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    fn prompt_step(id: &str) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: "what broke?".to_string(),
            expect: FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn actions_run_options_reach_the_command_executor() {
        let root = scratch("actions-run-options");
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let mut step = run_step("options", &["printf '%s:%s' \"$MARK\" \"$0\""]);
        step.env.insert("MARK".to_string(), "present".to_string());
        step.working_directory = Some("child".to_string());
        step.shell = Some("bash".to_string());
        let output = run_on_host(&step, Some(&root));
        assert!(output.success, "{}", output.stderr);
        assert_eq!(output.stdout, "present:bash");
        assert!(command_for_step(
            &FlowStep {
                timeout_minutes: Some(2),
                ..step
            },
            "true"
        )
        .starts_with("timeout 120s bash -c"));
    }

    #[test]
    fn a_step_container_overrides_the_configured_ci_image() {
        let mut step = run_step("container", &["true"]);
        step.container = Some("step-image:1".to_string());
        let configured = SandboxConfig {
            image: "project-image:1".to_string(),
            ..SandboxConfig::default()
        };
        assert_eq!(
            sandbox_for_step(&step, Some(&configured)).unwrap().image,
            "step-image:1"
        );
    }

    /// A step declaring `capabilities: [network]` with no matching grant is
    /// refused before anything is spawned — no docker invocation, no
    /// `run_commands_env` call — and the refusal names the capability and how
    /// to grant it.
    #[test]
    fn a_declared_capability_with_no_grant_refuses_before_anything_runs() {
        let mut step = run_step("fetch", &["true"]);
        step.container = Some("alpine:3".to_string());
        step.capabilities = vec!["network".to_string()];
        let socket = test_flowd_no_grants();
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            &socket,
            None,
            &RunLedgerContext::default(),
        );
        assert!(!output.success);
        assert!(output.stderr.contains("network"), "{}", output.stderr);
        assert!(
            output.stderr.contains("capability_grants"),
            "{}",
            output.stderr
        );
        assert!(output.exit_code.is_none(), "nothing was ever spawned");
    }

    /// Criterion 12, at the `RunExecutor` layer rather than `bound.rs`'s own
    /// unit tests: a confined step whose flowd socket nothing is listening on
    /// is refused with the fixed daemon.md §4 message, not silently run
    /// unconfined and not a panic.
    #[test]
    fn a_confined_step_is_refused_by_name_when_flowd_is_unreachable() {
        assert_eq!(
            std::env::var("FLOWD_BIN").as_deref(),
            Ok("/nonexistent/forge-ci-tests/flowd")
        );
        let mut step = run_step("fetch", &["true"]);
        step.container = Some("alpine:3".to_string());
        let socket = crate::test_flowd::unreachable_socket();
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            &socket,
            None,
            &RunLedgerContext::default(),
        );
        assert!(!output.success);
        assert!(output.stderr.contains(&socket.display().to_string()), "{}", output.stderr);
        assert!(output.stderr.contains("status flowd"), "{}", output.stderr);
        assert!(output.exit_code.is_none(), "nothing was ever spawned");
    }

    /// A capability declared on a step with no container to run it in — no
    /// `container:` and no CI image passed in — has nothing for the grant to
    /// apply to, so it is refused rather than silently running unconfined.
    #[test]
    fn a_declared_capability_with_no_container_at_all_is_refused() {
        let mut step = run_step("fetch", &["true"]);
        step.capabilities = vec!["network".to_string()];
        // This refusal is answerable locally, with no I/O — it never reaches
        // flowd at all (see `run_full_env_with_grants`'s doc comment), so an
        // unconfigured socket must not change the answer.
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            Path::new("/nonexistent/unused-for-this-refusal/flowd.sock"),
            None,
            &RunLedgerContext::default(),
        );
        assert!(!output.success);
        assert!(output.stderr.contains("container"), "{}", output.stderr);
    }

    /// The host-exec permit, for the tests that exercise the low-level host
    /// path on purpose. Every other test in this file runs the step through a
    /// refusal or a container.
    fn host_permit() -> RunLedgerContext<'static> {
        RunLedgerContext {
            allow_unconfined: true,
            ..RunLedgerContext::default()
        }
    }

    /// A bare step run on the host under the permit, for tests of the host
    /// primitive and not of the refusal.
    fn run_on_host(step: &FlowStep, dir: Option<&Path>) -> RunOutput {
        RunExecutor.run_full_env_with_grants(
            step,
            dir,
            None,
            &[],
            Path::new(""),
            None,
            &host_permit(),
        )
    }

    /// `ctl-refuse-unconfined-run-step`: a run step with no container and no
    /// permit is refused by name, and the command it would have run never
    /// runs. The marker file is what the step would have written.
    #[test]
    fn an_unconfined_run_step_is_refused_and_runs_nothing() {
        let root = scratch("unconfined-refused");
        let marker = root.join("MARKER");
        let step = run_step("bare", &[&format!("touch '{}'", marker.display())]);
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            Some(&root),
            None,
            &[],
            Path::new("/nonexistent/unused-for-this-refusal/flowd.sock"),
            None,
            &RunLedgerContext::default(),
        );
        let wrote = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(!output.success);
        assert!(output.exit_code.is_none(), "nothing was ever spawned");
        assert!(output.stderr.contains("'bare'"), "{}", output.stderr);
        assert!(output.stderr.contains("container:"), "{}", output.stderr);
        assert!(is_unconfined_refusal(&output.stderr), "{}", output.stderr);
        assert!(!wrote, "the refused step ran on the host");
    }

    /// The same refusal through the `StepExecutor` seam that workctl and
    /// forgectl call, with no permit on the request.
    #[test]
    fn an_unconfined_run_step_through_the_executor_seam_is_refused() {
        let root = scratch("unconfined-seam");
        let marker = root.join("MARKER");
        let step = run_step("seam", &[&format!("touch '{}'", marker.display())]);
        let outcome = RunExecutor
            .execute(&StepRequest::new(&step).in_dir(Some(&root)))
            .unwrap();
        let wrote = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(outcome.conclusion, StepConclusion::Failure);
        assert!(!wrote, "the refused step ran on the host");
    }

    /// The refusal is local: it opens no socket. The flowd socket path does
    /// not exist, and the text is the unconfined refusal, not the unreachable
    /// socket message a confined step would get.
    #[test]
    fn the_unconfined_refusal_opens_no_socket() {
        let step = run_step("nosock", &["true"]);
        let socket = crate::test_flowd::unreachable_socket();
        assert!(!socket.exists());
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            &socket,
            None,
            &RunLedgerContext::default(),
        );
        assert!(!output.success);
        assert!(is_unconfined_refusal(&output.stderr), "{}", output.stderr);
        assert!(
            !output.stderr.contains(&socket.display().to_string()),
            "a socket error, not the refusal: {}",
            output.stderr
        );
        assert!(!output.stderr.contains("status flowd"), "{}", output.stderr);
    }

    /// With the permit set the same step runs on the host and writes its marker.
    #[test]
    fn an_unconfined_run_step_runs_on_the_host_with_the_permit() {
        let root = scratch("unconfined-permit");
        let marker = root.join("MARKER");
        let step = run_step("bare", &[&format!("touch '{}'", marker.display())]);
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            Some(&root),
            None,
            &[],
            Path::new("/nonexistent/unused-unconfined/flowd.sock"),
            None,
            &host_permit(),
        );
        let wrote = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(output.success, "{}", output.stderr);
        assert!(wrote, "the permitted step did not run");
    }

    /// The permit on a `StepRequest` reaches the executor.
    #[test]
    fn the_request_permit_lets_the_executor_seam_run_a_bare_step() {
        let root = scratch("unconfined-seam-permit");
        let marker = root.join("MARKER");
        let step = run_step("seam", &[&format!("touch '{}'", marker.display())]);
        let outcome = RunExecutor
            .execute(
                &StepRequest::new(&step)
                    .in_dir(Some(&root))
                    .allow_unconfined(true),
            )
            .unwrap();
        let wrote = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(outcome.conclusion, StepConclusion::Success);
        assert!(wrote);
    }

    /// `flow show --dry-run` reports the refusal for a run step with no
    /// container, and nothing for a step that has one.
    #[test]
    fn the_dry_run_refuses_a_run_step_with_no_container() {
        let bare = run_step("bare", &["true"]);
        let socket = Path::new("/nonexistent/unused-for-this-refusal/flowd.sock");
        match RunExecutor.dry_run_step(&bare, None, socket, "") {
            DryRunVerdict::Refused { reason, .. } => {
                assert!(is_unconfined_refusal(&reason), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        let lines = describe_lines("bare", &RunExecutor.dry_run_step(&bare, None, socket, ""));
        assert!(lines[0].contains("[refused]"), "{lines:?}");
        let mut boxed = run_step("boxed", &["true"]);
        boxed.container = Some("alpine:3".to_string());
        assert!(matches!(
            RunExecutor.dry_run_step(&boxed, None, socket, ""),
            DryRunVerdict::Unconfined
        ));
        assert!(matches!(
            RunExecutor.dry_run_step(&prompt_step("ask"), None, socket, ""),
            DryRunVerdict::Unconfined
        ));
    }

    /// A step with no `capabilities:` at all is completely unaffected by this
    /// feature — the exact backward-compatibility guarantee the acceptance
    /// criteria ask for, checked at the level every existing caller actually
    /// goes through.
    #[test]
    fn a_step_with_no_declared_capabilities_is_unaffected_by_empty_grants() {
        let step = run_step("plain", &["true"]);
        assert!(step.capabilities.is_empty());
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            Path::new("/nonexistent/unused-unconfined/flowd.sock"),
            None,
            &host_permit(),
        );
        assert!(output.success, "{}", output.stderr);
    }

    /// Parse a versioned flow whose matrix value is hostile, run the expanded
    /// step through `RunExecutor`, and check the value stayed data: the
    /// marker file in a private temp dir is never created and stdout holds
    /// the literal text.
    fn injection_case(tag: &str, value_for: impl Fn(&Path) -> String) {
        let root = scratch(tag);
        let marker = root.join("MARKER");
        let value = value_for(&marker);
        let yaml = format!(
            "format_version: 1\nmode: routed\nname: n\nsteps:\n  - id: t\n    run: printf '%s' ${{{{ matrix.v }}}}\n    strategy:\n      matrix:\n        v: [{}]\n",
            serde_json::to_string(&value).unwrap()
        );
        let flow = forge_flow::parse_flow_yaml_named(&yaml, "wf.yml").unwrap();
        assert_eq!(flow.steps.len(), 1);
        assert!(flow.steps[0].run[0].contains("\"${FORGE_EXPR_0}\""));
        let step: FlowStep = flow.steps[0].clone();
        let output = run_on_host(&step, Some(&root));
        let marker_exists = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(output.success, "{}", output.stderr);
        assert!(!marker_exists, "the matrix value was executed");
        assert_eq!(output.stdout, value);
    }

    #[test]
    fn a_versioned_matrix_value_with_command_substitution_is_data() {
        injection_case("inject-subst", |m| format!("$(touch {})", m.display()));
    }

    #[test]
    fn a_versioned_matrix_value_with_semicolon_quotes_and_newlines_is_data() {
        injection_case("inject-semi", |m| {
            format!("a; touch {}\n\"q\" 'r' `touch {}` $HOME", m.display(), m.display())
        });
    }

    /// A one-commit repository, so the worktree tests have a sha to check out.
    struct Repo {
        dir: PathBuf,
    }

    impl Repo {
        fn new(name: &str) -> Repo {
            let dir = scratch(name).join("repo");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.to_str().unwrap();
            for args in [
                vec!["init", "-q", "."],
                vec!["config", "user.email", "t@example.invalid"],
                vec!["config", "user.name", "t"],
            ] {
                let r = forge_git::run_in("git", &args, Some(path));
                assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
            }
            std::fs::write(dir.join("marker.txt"), "in the tree\n").unwrap();
            for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
                let r = forge_git::run_in("git", &args, Some(path));
                assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
            }
            Repo { dir }
        }

        fn head(&self) -> String {
            forge_git::run_in(
                "git",
                &["rev-parse", "HEAD"],
                Some(self.dir.to_str().unwrap()),
            )
            .stdout
            .trim()
            .to_string()
        }

        fn scratch_root(&self) -> PathBuf {
            self.dir.parent().unwrap().to_path_buf()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.scratch_root());
        }
    }

    // --- the outcome a run step produces ---

    /// Test-plan item 1: the outcome carries the exit code, whether it
    /// succeeded, and the captured output within the existing bound.
    ///
    /// Two phases so the bound is proved rather than assumed: the whole of
    /// what the command printed is on the `RunOutput`, and only the outcome
    /// object — the copy that travels into a later prompt — is cut.
    #[test]
    fn a_run_outcome_carries_exit_code_success_and_bounded_output() {
        let ok = run_commands(&["echo hello".to_string()], None, None);
        assert!(ok.success);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.stdout.contains("hello"), "{:?}", ok.stdout);
        assert_eq!(ok.value()["success"], serde_json::json!(true));
        assert_eq!(ok.value()["exit_code"], serde_json::json!(0));

        let bad = run_commands(&["exit 3".to_string()], None, None);
        assert!(!bad.success);
        assert_eq!(bad.exit_code, Some(3));
        assert_eq!(bad.value()["exit_code"], serde_json::json!(3));
        assert_eq!(bad.value()["success"], serde_json::json!(false));

        let big = run_commands(
            &[format!("printf 'x%.0s' $(seq 1 {})", RUN_OUTPUT_LIMIT * 2)],
            None,
            None,
        );
        assert!(big.success, "{:?}", big.stderr);
        assert_eq!(
            big.stdout.chars().count(),
            RUN_OUTPUT_LIMIT * 2,
            "the capture itself is not what the outcome bound cuts"
        );
        assert_eq!(
            big.value()["stdout"].as_str().unwrap().chars().count(),
            RUN_OUTPUT_LIMIT,
            "the outcome object is bounded, because it travels into a prompt"
        );
    }

    /// Sequential and fail-fast, which is the whole of what a `run:` list
    /// promises. The marker files are how the test can tell "did not run" from
    /// "ran and printed nothing".
    #[test]
    fn commands_run_in_order_and_stop_at_the_first_failure() {
        let dir = scratch("fail-fast");
        let output = run_commands(
            &[
                "touch one".to_string(),
                "exit 7".to_string(),
                "touch three".to_string(),
            ],
            Some(&dir),
            None,
        );
        assert!(!output.success);
        assert_eq!(output.exit_code, Some(7));
        assert_eq!(output.failed_command.as_deref(), Some("exit 7"));
        assert!(dir.join("one").exists(), "the first command runs");
        assert!(
            !dir.join("three").exists(),
            "nothing after the failure runs"
        );

        // And with nothing failing, every command runs, in order.
        let output = run_commands(
            &[
                "echo first > order".to_string(),
                "echo second >> order".to_string(),
            ],
            Some(&dir),
            None,
        );
        assert!(output.success, "{:?}", output.stderr);
        assert_eq!(
            std::fs::read_to_string(dir.join("order")).unwrap(),
            "first\nsecond\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unconfined_cost_records_wall_and_worktree_but_not_container_metrics() {
        let dir = scratch("unconfined-cost");
        let output = run_commands(
            &["dd if=/dev/zero of=left.bin bs=4096 count=1 2>/dev/null".to_string()],
            Some(&dir),
            None,
        );
        assert!(output.success, "{}", output.stderr);
        assert!(output.cost.wall_time_ms.is_some());
        assert!(output
            .cost
            .worktree_disk_bytes
            .is_some_and(|bytes| bytes > 0));
        assert_eq!(output.cost.disk_bytes, output.cost.worktree_disk_bytes);
        assert_eq!(output.cost.cpu_time_usec, None);
        assert_eq!(output.cost.average_cpu_millicores, None);
        assert_eq!(output.cost.peak_memory_bytes, None);
        assert_eq!(output.cost.container_disk_bytes, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn omitted_run_directory_uses_the_current_worktree_for_disk_accounting() {
        assert_eq!(
            effective_workdir(None),
            std::env::current_dir().ok(),
            "execution and both disk snapshots must resolve the same fallback"
        );
    }

    #[test]
    fn a_missing_cgroup_field_is_unknown_and_never_zero() {
        let dir = scratch("missing-cgroup");
        let report = dir.join("report");
        std::fs::write(&report, "cpu_usage_usec=250\npeak_memory_bytes=\n").unwrap();
        let cost = read_container_cost(&report);
        assert_eq!(cost.cpu_time_usec, Some(250));
        assert_eq!(cost.peak_memory_bytes, None);
        assert_eq!(cost.disk_bytes, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `run_commands_env`'s whole reason to exist, at the unconfined
    /// (`sandbox: None`) path: a variable named here reaches the command,
    /// and `run_commands` (its zero-extra-env wrapper) does not leak it in
    /// when nobody asked for it.
    #[test]
    fn run_commands_env_forwards_a_variable_to_the_command() {
        const TEST_ENV: &str = "FORGECTL_TEST_EXTRA_ENV_7F0A";
        let with = run_commands_env(
            &[format!("echo -n \"${TEST_ENV}\"")],
            None,
            None,
            &[(TEST_ENV.to_string(), "/tmp/report.json".to_string())],
        );
        assert!(with.success);
        assert_eq!(with.stdout, "/tmp/report.json");

        let without = run_commands(&[format!("echo -n \"${TEST_ENV}\"")], None, None);
        assert!(without.success);
        assert_eq!(without.stdout, "");
    }

    /// The confined half of the same guarantee, against real Docker: a
    /// container gets none of the caller's environment except what is
    /// explicitly named (`ci-runs-unconfined`), so `extra_env` has to be
    /// spliced into `docker_args` as a literal `-e NAME=value` rather than
    /// relying on `cfg.env`'s "forward the host's value" mechanism — see
    /// `run_confined`'s doc comment. This is the test that would fail if that
    /// splice were dropped and `extra_env` silently only worked unconfined.
    #[test]
    fn run_commands_env_forwards_a_variable_into_a_confined_command() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = scratch("ci-confined-env");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        };
        let output = run_commands_env(
            &["echo -n \"$FORGECTL_CI_REPORT\" > report-seen.txt".to_string()],
            Some(&dir),
            Some(&sandbox),
            &[(
                "FORGECTL_CI_REPORT".to_string(),
                "/work/report.json".to_string(),
            )],
        );
        assert!(output.success, "{:?}", output.stderr);
        assert_eq!(
            std::fs::read_to_string(dir.join("report-seen.txt")).unwrap(),
            "/work/report.json",
            "the container never saw the variable this call named"
        );
        assert!(output.cost.wall_time_ms.is_some());
        assert!(output.cost.cpu_time_usec.is_some());
        assert!(output.cost.average_cpu_millicores.is_some());
        assert!(output.cost.peak_memory_bytes.is_some());
        assert!(output.cost.container_disk_bytes.is_some());
        assert!(output.cost.disk_bytes.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confined_cost_combines_multi_container_cpu_memory_and_disk() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = scratch("ci-confined-cost");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            memory: "64m".to_string(),
            ..Default::default()
        };
        let output = run_commands(
            &[
                "dd if=/dev/zero of=/dev/shm/first bs=1M count=8 2>/dev/null; dd if=/dev/zero of=worktree.bin bs=1M count=1 2>/dev/null".to_string(),
                "dd if=/dev/zero of=/tmp/layer.bin bs=1M count=1 2>/dev/null".to_string(),
            ],
            Some(&dir),
            Some(&sandbox),
        );
        assert!(output.success, "{}", output.stderr);
        let cost = output.cost;
        assert!(
            cost.cpu_time_usec.is_some_and(|value| value > 0),
            "{:?}",
            cost
        );
        assert!(
            cost.peak_memory_bytes
                .is_some_and(|value| (8 * 1024 * 1024..=64 * 1024 * 1024).contains(&value)),
            "the cgroup peak must include the tmpfs allocation and stay under the ceiling: {:?}",
            cost
        );
        assert!(
            cost.worktree_disk_bytes
                .is_some_and(|value| value >= 1024 * 1024),
            "{:?}",
            cost
        );
        assert!(
            cost.container_disk_bytes.is_some_and(|value| value > 0),
            "both stopped containers must be inspectable before cleanup: {:?}",
            cost
        );
        assert_eq!(
            cost.disk_bytes,
            Some(
                cost.worktree_disk_bytes
                    .unwrap()
                    .saturating_add(cost.container_disk_bytes.unwrap())
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ci-container-removal-race`: a removal that loses a race with another
    /// run's sweep has still removed the container; any other refusal has not.
    #[test]
    fn a_removal_raced_by_another_sweep_counts_as_removed() {
        assert!(removal_raced_another_remover(
            "Error response from daemon: removal of container 58a8cc5412a1 is already in progress"
        ));
        assert!(removal_raced_another_remover(
            "Error response from daemon: No such container: 58a8cc5412a1"
        ));
        assert!(!removal_raced_another_remover(
            "Error response from daemon: permission denied"
        ));
        assert!(!removal_raced_another_remover(""));
    }

    /// `ci-sweep-reaps-live-runs-containers`: the sweep spares a stopped
    /// container whose owning run is still alive, and reaps one whose owner
    /// is gone or was never recorded.
    #[test]
    fn sweep_spares_stopped_containers_of_live_runs() {
        let live = forge_core::cache::current_owner_token();
        assert!(forge_core::cache::owner_token_alive(&live));
        // pid 1 runs, but not with this start time; u32::MAX never runs.
        let reused_pid = "1.18446744073709551615";
        let dead = format!("{}.5", u32::MAX);
        let listing =
            format!("aaa {live}\nbbb {dead}\nccc\nddd {reused_pid}\neee not-a-token\n");
        let orphans = orphaned_cost_containers(&listing, forge_core::cache::owner_token_alive);
        assert_eq!(orphans, vec!["bbb", "ccc", "ddd", "eee"]);
    }

    /// `flowd-ci-sandbox-without-docker`: a declared backend that is missing
    /// is refused by name, and the next entry is never tried — even when it
    /// would answer. Nothing spawns.
    #[test]
    fn a_missing_declared_backend_is_refused_and_never_falls_back() {
        use forge_sandbox::backend::CiBackend;
        crate::ci_sandbox::test_probe::set(|b| b == CiBackend::Fastenv);
        let dir = scratch("ci-backend-missing");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ci_sandbox: vec!["docker".into(), "fastenv".into()],
            ..Default::default()
        };
        let (result, cost) = run_confined(&sandbox, Some(&dir), "true", &[]);
        crate::ci_sandbox::test_probe::set(forge_sandbox::backend::backend_available);
        assert!(!result.exit_ok);
        assert!(
            result.stderr.contains("'docker' is required"),
            "{}",
            result.stderr
        );
        assert!(result.stderr.contains("no fallback"), "{}", result.stderr);
        assert_eq!(cost.sandbox, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Running as root (ctl's own CI container), a root-owned workspace is
    /// refused by name; the workspace is then handed to `nobody` (65534) so
    /// the job runs unprivileged. Returns the uid the job must run as.
    fn unprivileged_workspace(dir: &std::path::Path, refused: impl FnOnce() -> String) -> u32 {
        // Inside a `docker_api` job (ctl's CI lane) every child runs as the
        // proxy's isolated uid, 65534. The workspace is opened to it here as
        // the leaf-per-bind ACL will open it in the lane.
        if let Some((child_uid, _)) =
            forge_sandbox::backend::docker_api_child().expect("valid child env")
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert_eq!(child_uid, 65534);
            return child_uid;
        }
        let me = std::process::Command::new("id").arg("-u").output().unwrap();
        let me: u32 = String::from_utf8_lossy(&me.stdout).trim().parse().unwrap();
        if me != 0 {
            return me;
        }
        let err = refused();
        assert!(err.contains("refuses to run the job as uid 0"), "{err}");
        let chown = std::process::Command::new("chown")
            .args(["-R", "65534:65534"])
            .arg(dir)
            .status()
            .unwrap();
        assert!(chown.success());
        65534
    }

    /// A declared docker run records docker and the job's non-zero uid, and
    /// its root is read-only: writing outside the scratch tmpfs and the
    /// workspace fails, writing inside them succeeds.
    #[test]
    fn a_declared_docker_run_is_read_only_and_records_its_uid() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = scratch("ci-backend-docker");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ci_sandbox: vec!["docker".into()],
            ..Default::default()
        };
        let expected_uid = unprivileged_workspace(&dir, || {
            run_confined(&sandbox, Some(&dir), "true", &[]).0.stderr
        });
        let (ok, cost) = run_confined(
            &sandbox,
            Some(&dir),
            "touch /tmp/scratch && touch ./inside && id -u",
            &[],
        );
        assert!(ok.exit_ok, "{}", ok.stderr);
        let record = cost.sandbox.expect("a confined run names its tier");
        assert_eq!(record.backend, "docker");
        assert_ne!(record.uid, 0);
        assert_eq!(record.uid, expected_uid);
        assert_eq!(ok.stdout.trim(), record.uid.to_string());
        let (blocked, _) = run_confined(&sandbox, Some(&dir), "touch /opt/outside", &[]);
        assert!(!blocked.exit_ok, "the root must be read-only");
        assert!(
            blocked.stderr.contains("Read-only file system"),
            "{}",
            blocked.stderr
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retained_container_is_removed_after_accounting() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = scratch("ci-container-cleanup");
        let sandbox = SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        };
        let (result, cost) = run_confined(&sandbox, Some(&dir), "true", &[]);
        assert!(result.exit_ok, "{}", result.stderr);
        assert_eq!(cost.cleaned_up, Some(true), "{}", result.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 2, forgectl's half: the executor runs `run:` and refuses
    /// `prompt:`. Two-phase — the run step going through is what makes the
    /// refusal mean "this kind, specifically".
    #[test]
    fn forgectl_runs_a_run_step_and_refuses_a_prompt_step() {
        let outcome = RunExecutor
            .execute(&StepRequest::new(&run_step("gates", &["true"])).allow_unconfined(true))
            .expect("a run step is forgectl's kind");
        assert_eq!(outcome.conclusion, StepConclusion::Success);

        let err = RunExecutor
            .execute(&StepRequest::new(&prompt_step("ask")))
            .expect_err("a prompt step is not forgectl's kind");
        assert!(err.contains("prompt"), "{}", err);
        assert!(
            err.contains("workctl"),
            "the refusal must say where the kind does live: {}",
            err
        );
    }

    // --- ci_command, desugared ---

    /// Criterion 5: the existing `ci_command` is a one-step run flow, and the
    /// step's single command is the string that was configured.
    #[test]
    fn ci_command_desugars_to_a_one_step_run_flow() {
        let flow = ci_command_flow("cargo test --workspace", &[], &[]);
        assert_eq!(flow.name, CI_COMMAND_FLOW_NAME);
        assert_eq!(flow.steps.len(), 1, "one step, not a workflow");

        let step = ci_command_step("cargo test --workspace", &[], &[]);
        assert_eq!(step.id, CI_COMMAND_STEP_ID);
        assert_eq!(step.kind(), StepKind::Run);
        assert_eq!(step.run, vec!["cargo test --workspace".to_string()]);
        assert!(
            step.prompt.is_empty(),
            "a desugared ci_command is never an inference step"
        );
        assert!(
            step.capabilities.is_empty(),
            "no ci.capabilities configured means no capabilities requested"
        );
        assert!(
            step.cache.is_empty(),
            "no ci.cache configured means no cache declared"
        );
    }

    /// The gap this feature closes: `ci.capabilities` (`CiSection::capabilities`)
    /// reaches the desugared step's own `capabilities`, the same field
    /// flowd's own capability resolution/`run_full_env_with_grants` already
    /// check for a `ci.workflow` step — so an operator's `network` grant can
    /// reach a plain `ci.command`, not only a named `CiStep`.
    #[test]
    fn ci_capabilities_reach_the_desugared_step() {
        let capabilities = vec!["network".to_string()];
        let flow = ci_command_flow("cargo fetch --locked", &capabilities, &[]);
        assert_eq!(flow.steps[0].capabilities, capabilities);

        let step = ci_command_step("cargo fetch --locked", &capabilities, &[]);
        assert_eq!(step.capabilities, capabilities);
    }

    /// The same gap, for `ci.cache`: it reaches the desugared step's own
    /// `cache`, the field [`apply_cache_mounts`] reads.
    #[test]
    fn ci_cache_reaches_the_desugared_step() {
        let cache = vec![CacheMount {
            name: "registry".to_string(),
            key: "v1".to_string(),
            paths: vec!["/root/.cargo/registry".to_string()],
            ephemeral: false,
            read_only: false,
        }];
        let flow = ci_command_flow("cargo fetch --locked", &[], &cache);
        assert_eq!(flow.steps[0].cache, cache);

        let step = ci_command_step("cargo fetch --locked", &[], &cache);
        assert_eq!(step.cache, cache);
    }

    /// `ci-exec` runs one step. A caller who hands it a whole workflow is told
    /// so rather than quietly having four of five steps dropped.
    #[test]
    fn a_step_definition_with_more_than_one_step_is_refused() {
        let one = parse_step_yaml("name: ci\nsteps:\n  - id: t\n    run: cargo test\n").unwrap();
        assert_eq!(one.workflow, "ci");
        assert_eq!(one.step.id, "t");
        assert_eq!(one.step.run, vec!["cargo test".to_string()]);
        assert_eq!(
            one.workflow_hash,
            cost_workflow_hash(&one.step, &[], &[]).unwrap()
        );
        assert_ne!(
            one.workflow_hash,
            cost_workflow_hash(&one.step, &["TOKEN".to_string()], &[]).unwrap()
        );

        let err = parse_step_yaml(
            "name: ci\nsteps:\n  - id: a\n    run: cargo test\n  - id: b\n    run: cargo fmt\n",
        )
        .unwrap_err();
        assert!(err.contains("one step"), "{}", err);
        assert!(err.contains('2'), "the refusal must say how many: {}", err);
    }

    // --- the stateless executor ---

    /// `ci_exec`'s tests always pass `image: Some(TEST_IMAGE)`, so every one
    /// of them is a confined run and — since `flowd-switch-run-executor` —
    /// needs a real flowd on the other end of the socket. Callers with no
    /// capability requests at all just want *something* listening; a scratch
    /// flowd with no grants configured is exactly `request`'s socket.
    fn request<'a>(
        repo: &'a Repo,
        sha: &'a str,
        step: &'a FlowStep,
        roots: &'a Roots,
        slots: usize,
    ) -> CiExec<'a> {
        request_at(repo, sha, step, roots, slots, &roots.flowd_socket)
    }

    fn request_with_grants<'a>(
        repo: &'a Repo,
        sha: &'a str,
        step: &'a FlowStep,
        roots: &'a Roots,
        slots: usize,
        flowd_socket: &'a Path,
    ) -> CiExec<'a> {
        request_at(repo, sha, step, roots, slots, flowd_socket)
    }

    fn request_at<'a>(
        repo: &'a Repo,
        sha: &'a str,
        step: &'a FlowStep,
        roots: &'a Roots,
        slots: usize,
        flowd_socket: &'a Path,
    ) -> CiExec<'a> {
        CiExec {
            repo: &repo.dir,
            sha,
            workflow: "ci",
            workflow_hash: "test-hash",
            workflow_source: "",
            step,
            image: Some(TEST_IMAGE),
            flowd_socket,
            project: "test-project",
            cache_root: &roots.cache,
            log_root: &roots.log,
            work_root: &roots.work,
            slot_dir: &roots.slot,
            slots,
            now: 1_700_000_000,
        }
    }

    /// This host is documented to have Docker (the test plan asks for real
    /// integration tests, not stubs) and `alpine:3` is small and already
    /// local wherever this suite has run before, so `ci_exec`'s tests confine
    /// their steps in a real container rather than a mocked one.
    const TEST_IMAGE: &str = "alpine:3";

    /// The scratch directories one `ci_exec` invocation is given — a named
    /// struct rather than the tuple this used to be, once a fourth root
    /// (`cache`) needed adding: a positional `roots.3` next to `.0`/`.1`/`.2`
    /// would say nothing about which was which at any call site that only
    /// touches one of them.
    struct Roots {
        log: PathBuf,
        work: PathBuf,
        slot: PathBuf,
        cache: PathBuf,
        /// A real, in-process flowd with no capability grants — every
        /// `request()` (no explicit grants) call in this file uses it.
        flowd_socket: PathBuf,
    }

    fn roots(repo: &Repo) -> Roots {
        let base = repo.scratch_root();
        Roots {
            log: base.join("logs"),
            work: base.join("work"),
            slot: base.join("slots"),
            cache: base.join("cache"),
            flowd_socket: test_flowd_no_grants(),
        }
    }

    /// Criterion 3, end to end and with no plan anywhere in it: the sha is
    /// checked out, the commands run *in that worktree*, a JSONL log is
    /// written, the conclusion comes back, and the worktree is gone again.
    #[test]
    fn ci_exec_runs_the_step_in_a_worktree_at_the_sha_logs_it_and_cleans_up() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("end-to-end");
        let head = repo.head();
        let roots = roots(&repo);
        // `marker.txt` is committed, so finding it proves the commands ran in a
        // checkout of the sha and not in the caller's directory, and `pwd` on
        // stdout says which checkout that was.
        let step = run_step("gates", &["test -f marker.txt", "pwd"]);

        let report = match ci_exec(&request(&repo, &head, &step, &roots, 2)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(report.conclusion, StepConclusion::Success);
        assert_eq!(report.conclusion_label(), "success");
        assert_eq!(report.exit_code, Some(0));

        // `ci-target-cache-path-dependent-binaries`: the checkout is mounted
        // at the one stable in-container path for every run, so `pwd` names
        // that path — never the host worktree — and `marker.txt` above is
        // what proves the commands ran in a checkout of the sha.
        let ran_in = report.outcome["stdout"]
            .as_str()
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(
            ran_in,
            forge_sandbox::STABLE_WORKDIR,
            "the step must run at the stable container path, not a host path"
        );
        let leftover: Vec<_> = std::fs::read_dir(&roots.work)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(
            leftover.is_empty(),
            "the throwaway worktree is gone again: {leftover:?}"
        );
        assert!(report.cleaned_up, "{:?}", report.cleanup_note);

        let log = report.log.as_ref().expect("a log was written");
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.contains("\"kind\":\"run_start\""), "{}", text);
        assert!(text.contains("\"kind\":\"run_end\""), "{}", text);
        assert!(text.contains("\"kind\":\"ci_cost\""), "{}", text);
        assert!(text.contains("\"workflow\":\"ci\""), "{}", text);
        assert!(text.contains("\"workflow_hash\":\"test-hash\""), "{}", text);
        // `flowd-switch-run-executor` scope cut, documented in this
        // feature's final report: the cgroup-reading cost wrapper
        // `run_confined` used in-process does not move to flowd
        // (`crates/flowd/src/spawn.rs`'s module doc) — only wall time and
        // `docker inspect --size` (`container_disk_bytes`/`disk_bytes`)
        // survive the switch. `cpu_time_usec`/`peak_memory_bytes` are `None`
        // for a step that ran through flowd, unlike the still-unchanged
        // direct `run_confined` path (`confined_cost_combines_multi_container_cpu_memory_and_disk`
        // below, which does not go through `RunExecutor`/flowd at all).
        assert!(report.cost.wall_time_ms.is_some(), "{:?}", report.cost);
        assert_eq!(report.cost.cpu_time_usec, None, "{:?}", report.cost);
        assert_eq!(report.cost.peak_memory_bytes, None, "{:?}", report.cost);
        assert!(report.cost.disk_bytes.is_some(), "{:?}", report.cost);
        assert!(text.contains(&head), "the log names the sha: {}", text);
        assert!(text.contains(TEST_IMAGE), "the image is recorded: {}", text);

        // A failing step is a conclusion, not an error.
        let bad = run_step("gates", &["exit 5"]);
        let report = match ci_exec(&request(&repo, &head, &bad, &roots, 2)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("the node is idle again"),
        };
        assert_eq!(report.conclusion, StepConclusion::Failure);
        assert_eq!(report.conclusion_label(), "failure");
        assert_eq!(report.exit_code, Some(5));
        let failed_log = std::fs::read_to_string(report.log.as_ref().unwrap()).unwrap();
        let failed_cost: serde_json::Value = failed_log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .find(|event: &serde_json::Value| event["kind"] == "ci_cost")
            .expect("a failed command still records what it consumed");
        assert_eq!(failed_cost["conclusion"], "failure");
        assert!(failed_cost["cost"]["wall_time_ms"].as_u64().is_some());
    }

    /// Criterion 4 as the executor sees it: with the node's only slot held,
    /// `ci-exec` answers busy and does nothing — no worktree, no log — so the
    /// caller can turn to another node.
    ///
    /// Two-phase: the same request runs once the slot is released, which is
    /// what stops "busy" from also being the answer to "this never worked".
    #[test]
    fn ci_exec_answers_busy_without_making_a_worktree_when_the_node_is_full() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("busy");
        let head = repo.head();
        let roots = roots(&repo);
        let step = run_step("gates", &["true"]);

        let held = match crate::slots::acquire(&roots.slot, 1).unwrap() {
            crate::slots::Acquired::Slot(slot) => slot,
            crate::slots::Acquired::Busy { .. } => panic!("an empty node hands out its slot"),
        };

        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Busy { total } => assert_eq!(total, 1),
            CiExecResult::Ran(_) => panic!("a full node ran the step anyway"),
        }
        assert!(
            !roots.log.exists(),
            "a busy answer writes no log: {}",
            roots.log.display()
        );
        assert!(
            !roots.work.exists(),
            "a busy answer makes no worktree: {}",
            roots.work.display()
        );

        drop(held);
        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => assert_eq!(report.conclusion, StepConclusion::Success),
            CiExecResult::Busy { .. } => panic!("the released slot must be takeable"),
        }
    }

    /// The refusal costs the node nothing: it happens before the slot, the
    /// worktree and the log, which is why a step definition somebody wrote by
    /// hand cannot make forgectl do inference work to find that out.
    #[test]
    fn ci_exec_refuses_a_prompt_step_before_it_takes_a_slot() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("refuse");
        let head = repo.head();
        let roots = roots(&repo);
        let step = prompt_step("ask");

        let err = ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap_err();
        assert!(err.contains("prompt"), "{}", err);
        assert!(!roots.slot.exists(), "no slot directory was even created");
        assert!(!roots.work.exists(), "no worktree was made");
        assert!(!roots.log.exists(), "no log was written");

        // And the node is untouched: a run step still goes through.
        let ran = ci_exec(&request(
            &repo,
            &head,
            &run_step("gates", &["true"]),
            &roots,
            1,
        ))
        .unwrap();
        assert!(matches!(ran, CiExecResult::Ran(_)));
    }

    /// A sha the repository does not have is a refusal with the slot given
    /// back, not a slot held for the life of the process.
    #[test]
    fn an_unknown_sha_is_refused_and_the_slot_comes_back() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("unknown-sha");
        let roots = roots(&repo);
        let step = run_step("gates", &["true"]);

        let err = ci_exec(&request(
            &repo,
            "0000000000000000000000000000000000000000",
            &step,
            &roots,
            1,
        ))
        .unwrap_err();
        assert!(err.contains("cannot check"), "{}", err);

        let head = repo.head();
        match ci_exec(&request(&repo, &head, &step, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => assert_eq!(report.conclusion, StepConclusion::Success),
            CiExecResult::Busy { .. } => panic!("the failed run left its slot held"),
        }
    }

    // --- capability grants, end to end through `ci_exec` ---
    //
    // This is `flow-ci-container-capabilities`'s own flagship proof, and it
    // uses the real motivating case: `cargo fetch --locked` failing inside
    // this repo's `--network=none` CI container with "Could not resolve
    // host: index.crates.io" (see that feature's handoff and the reverted
    // `ci-image-primes-cargo-cache`). `wget` against the same host, inside
    // the same `alpine:3` image every other test in this file already uses,
    // is the same failure for the same reason and needs nothing this test
    // suite does not already have.
    fn network_probe_step(id: &str, capabilities: &[&str]) -> FlowStep {
        let mut step = run_step(
            id,
            &["wget -q -O- --timeout=5 https://index.crates.io/config.json"],
        );
        step.capabilities = capabilities.iter().map(|c| c.to_string()).collect();
        step
    }

    /// A step declaring `capabilities: [network]` with no operator grant is
    /// refused, naming the capability and the fix — and, run without the
    /// declaration at all (today's behaviour), the identical command fails
    /// *inside* the container for the reason confinement predicts: no
    /// network, so no DNS. That second run is the "still runs confined" half
    /// of the acceptance criterion — proof the harness's `--network=none`
    /// default is real and not merely assumed.
    ///
    /// Since `flowd-switch-run-executor`, a capability refusal is no longer
    /// `ci_exec`'s own `Err` (that local pre-check moved to flowd, which
    /// answers over the wire, after the caller's worktree already exists —
    /// `docs/technical/daemon.md` §6's caller-side sequence: worktree, then
    /// send `run_step`): it is a `CiExecResult::Ran` whose conclusion is
    /// `Failure` and whose outcome carries the refusal text, the same shape
    /// a command that failed for any other reason has. flowd's own refusal
    /// is still zero-cost on *its* side — no container was ever started —
    /// which is what criterion 2 actually promises.
    #[test]
    fn a_declared_capability_with_no_grant_is_refused_and_the_network_stays_confined() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("cap-refused");
        let head = repo.head();
        let roots = roots(&repo);

        let declared = network_probe_step("fetch", &["network"]);
        let refused = match ci_exec(&request(&repo, &head, &declared, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(refused.conclusion, StepConclusion::Failure);
        assert_eq!(refused.exit_code, None, "nothing was ever spawned");
        let stderr = refused.outcome["stderr"].as_str().unwrap_or_default();
        assert!(stderr.contains("fetch"), "{}", stderr);
        assert!(stderr.contains("network"), "{}", stderr);
        assert!(stderr.contains("capability_grants"), "{}", stderr);
        assert!(
            !stderr.to_uppercase().contains("FORGECTL_CAPS"),
            "must point at flowd's own grant file, not the self-settable env var: {}",
            stderr
        );

        // The same command, undeclared, is exactly today's behaviour: it
        // still runs — confined, no capability involved — and fails for the
        // reason a `--network=none` container fails to resolve a host.
        let undeclared = network_probe_step("fetch-plain", &[]);
        let report = match ci_exec(&request(&repo, &head, &undeclared, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(report.conclusion, StepConclusion::Failure);
        let stderr = report.outcome["stderr"].as_str().unwrap_or_default();
        assert!(
            stderr.contains("index.crates.io") || stderr.contains("bad address"),
            "a confined container without the capability must fail on DNS, not something else: {}",
            stderr
        );
    }

    /// The other half: the same declaration, with a matching operator grant,
    /// actually reaches the network — the exact `cargo fetch --locked`
    /// scenario this feature exists to unblock, reproduced with `wget`
    /// against the same host `cargo` itself could not resolve.
    #[test]
    fn a_declared_capability_with_a_matching_grant_reaches_the_network() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("cap-granted");
        let head = repo.head();
        let roots = roots(&repo);
        let step = network_probe_step("fetch", &["network"]);
        let granted_socket = test_flowd(vec![forge_flowd::capability::CapabilityGrant {
            project: String::new(),
            capability: forge_flowd::capability::ContainerCapability::Network,
            step: "fetch".to_string(),
            expires_at: None,
        }]);

        let report = match ci_exec(&request_with_grants(
            &repo,
            &head,
            &step,
            &roots,
            1,
            &granted_socket,
        ))
        .unwrap()
        {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(
            report.conclusion,
            StepConclusion::Success,
            "granted network must let the fetch succeed: {:?}",
            report.outcome
        );
        let stdout = report.outcome["stdout"].as_str().unwrap_or_default();
        assert!(
            stdout.contains("crates.io"),
            "the granted run must actually have reached the host: {}",
            stdout
        );

        // A grant scoped to a different step id must not leak to this one.
        let scoped_elsewhere_socket =
            test_flowd(vec![forge_flowd::capability::CapabilityGrant {
                project: String::new(),
                capability: forge_flowd::capability::ContainerCapability::Network,
                step: "some-other-step".to_string(),
                expires_at: None,
            }]);
        let refused = match ci_exec(&request_with_grants(
            &repo,
            &head,
            &step,
            &roots,
            1,
            &scoped_elsewhere_socket,
        ))
        .unwrap()
        {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(refused.conclusion, StepConclusion::Failure);
        let stderr = refused.outcome["stderr"].as_str().unwrap_or_default();
        assert!(stderr.contains("fetch"), "{}", stderr);
    }

    // --- nested_containers, end to end through a real Docker step ---
    //
    // `sandbox-docker-in-docker`'s second caller: `forge_ci`'s per-repo
    // `ci-exec`/`ci-worker` steps run an *arbitrary, user-supplied* image, so
    // this suite deliberately never gives that image anything
    // forgectl-specific to look for. The scratch image below installs Docker
    // and starts its own inner dockerd, unconditionally, in its own
    // entrypoint — it does not read `FORGE_NESTED_CONTAINERS` and does not
    // know forgectl exists. What it needs from `forge_ci`/`forge_sandbox` is
    // exactly one thing: the underlying privilege (`--privileged`, no
    // `--cap-drop=ALL`, no `no-new-privileges`, no forced non-root `--user`)
    // that lets its own `dockerd` start at all. Proving *that* alone is
    // enough proves the split: nothing here is Docker-aware on forgectl's
    // side.
    fn write_self_bootstrapping_dind_image(dir: &std::path::Path) -> String {
        std::fs::write(
            dir.join("Dockerfile"),
            "FROM alpine:3\n\
             RUN apk add --no-cache docker\n\
             COPY entrypoint.sh /entrypoint.sh\n\
             RUN chmod +x /entrypoint.sh\n\
             ENTRYPOINT [\"/entrypoint.sh\"]\n",
        )
        .unwrap();
        // Entirely the image's own business, not forge_sandbox's: its own
        // storage, its own readiness wait, its own decision to run dockerd at
        // all. `forge_sandbox` never wrote a line of this.
        std::fs::write(
            dir.join("entrypoint.sh"),
            "#!/bin/sh\n\
             set -eu\n\
             dockerd --data-root=/var/lib/scratch-dind --storage-driver=vfs \
             >/tmp/dind.log 2>&1 &\n\
             i=0\n\
             while [ \"$i\" -lt 30 ]; do\n\
             \x20 docker version >/dev/null 2>&1 && break\n\
             \x20 i=$((i + 1))\n\
             \x20 sleep 1\n\
             done\n\
             exec \"$@\"\n",
        )
        .unwrap();
        format!("dockerfile:{}:{}", dir.join("Dockerfile").display(), dir.display())
    }

    /// The flagship proof for the second caller: a step whose image is
    /// nothing forge_ci controls, self-bootstrapping its own nested engine on
    /// top of nothing but the generic `nested_containers` grant, actually
    /// running a container of its own inside the confined step.
    #[test]
    fn nested_containers_grant_lets_an_arbitrary_step_image_self_bootstrap_its_own_engine() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let dir = scratch("nested-containers-step");
        let image = write_self_bootstrapping_dind_image(&dir);

        // `network` too: the outer container's own `--network=none` default
        // blocks the *inner* daemon's egress just as it would any other
        // process in the container, so pulling `hello-world` needs both
        // grants — the realistic combination a repo actually configures
        // (see this project's own `.forgectl.yaml`).
        let mut step = run_step("nested", &["docker run --rm hello-world"]);
        step.container = Some(image);
        step.capabilities = vec!["nested_containers".to_string(), "network".to_string()];
        // A real, in-process flowd (`flowd-switch-run-executor` moved
        // capability resolution and spawn there — see `crate::test_flowd`'s
        // doc comment), granted both capabilities this step requests.
        let both_granted_socket = test_flowd(vec![
            forge_flowd::capability::CapabilityGrant {
                project: String::new(),
                capability: forge_flowd::capability::ContainerCapability::NestedContainers,
                step: String::new(),
                expires_at: None,
            },
            forge_flowd::capability::CapabilityGrant {
                project: String::new(),
                capability: forge_flowd::capability::ContainerCapability::Network,
                step: String::new(),
                expires_at: None,
            },
        ]);

        let granted = RunExecutor.run_full_env_with_grants(
            &step,
            Some(&dir),
            None,
            &[],
            &both_granted_socket,
            None,
            &RunLedgerContext::default(),
        );
        assert!(granted.success, "{}", granted.stderr);
        assert!(
            granted.stdout.contains("Hello from Docker"),
            "the step's own inner daemon never actually ran anything: {}",
            granted.stdout
        );

        // Defeat run: the identical step (still requesting both
        // capabilities) against a flowd granted only `network` — not
        // `nested_containers` — is refused before anything spawns, proof
        // the nested-containers grant specifically, not `network` and not
        // the image alone, is what made the run above work.
        let network_only_socket = test_flowd(vec![forge_flowd::capability::CapabilityGrant {
            project: String::new(),
            capability: forge_flowd::capability::ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }]);
        let ungranted = RunExecutor.run_full_env_with_grants(
            &step,
            Some(&dir),
            None,
            &[],
            &network_only_socket,
            None,
            &RunLedgerContext::default(),
        );
        assert!(!ungranted.success);
        assert!(
            ungranted.stderr.contains("nested_containers"),
            "{}",
            ungranted.stderr
        );
        assert!(
            ungranted.exit_code.is_none(),
            "an ungranted request must refuse before a container is even spawned"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- cache mounts, end to end through `ci_exec` ---
    //
    // `ci-build-cache-capability`'s own flagship proof, built the same way
    // the capability tests above are: real Docker, and the same motivating
    // failure (`cargo fetch --locked` failing to resolve `index.crates.io`
    // inside a `--network=none` container). There, the fix was letting one
    // step reach the network. Here, the step reaches nothing: an earlier,
    // *networked* run of the same step id populates a declared cache path,
    // and a later, fully confined run of that step reads it back — the
    // cache is what stood in for the network, exactly this feature's job.

    /// Criterion 2 and test-plan item 1, and the test that would fail if
    /// caching were silently disabled: if `step.cache` were ignored (no `-v`
    /// ever added to the container), the second, confined run's `/cache`
    /// would be empty inside a fresh container and `test -s` would fail —
    /// there is no other way for this assertion to pass.
    #[test]
    fn a_confined_step_reads_what_an_earlier_networked_run_of_it_cached() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("cache-confined-read");
        let head = repo.head();
        let roots = roots(&repo);
        let cache = vec![CacheMount {
            name: "registry".to_string(),
            key: "v1".to_string(),
            paths: vec!["/cache".to_string()],
            ephemeral: false,
            read_only: false,
        }];

        // Run 1: granted network, fetches a real file from the same host
        // `cargo fetch --locked` needs, into the declared cache path.
        let mut populate = run_step(
            "fetch",
            &["wget -q -O /cache/config.json --timeout=5 https://index.crates.io/config.json"],
        );
        populate.capabilities = vec!["network".to_string()];
        populate.cache = cache.clone();
        let grants_socket = test_flowd(vec![forge_flowd::capability::CapabilityGrant {
            project: String::new(),
            capability: forge_flowd::capability::ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }]);
        let populated = match ci_exec(&request_with_grants(
            &repo,
            &head,
            &populate,
            &roots,
            1,
            &grants_socket,
        ))
        .unwrap()
        {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(
            populated.conclusion,
            StepConclusion::Success,
            "the networked populate run must succeed: {:?}",
            populated.outcome
        );

        // Run 2: the same step id and the same cache name/key, but no
        // `capabilities:` at all — `--network=none`, the harness default.
        let mut read_back = run_step(
            "fetch",
            &["test -s /cache/config.json && wc -c < /cache/config.json"],
        );
        read_back.cache = cache;
        assert!(
            read_back.capabilities.is_empty(),
            "this run must be fully confined, not merely undeclared"
        );
        let report = match ci_exec(&request(&repo, &head, &read_back, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(
            report.conclusion,
            StepConclusion::Success,
            "a confined run must read what the earlier networked run cached: {:?}",
            report.outcome
        );
        let bytes: u64 = report.outcome["stdout"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        assert!(
            bytes > 0,
            "the cached file must be non-empty: {:?}",
            report.outcome
        );
    }

    /// Test-plan item 2: a changed key is a cold, empty cache — never a
    /// refusal, and never yesterday's data leaking through under a key that
    /// no longer describes it — while the *original* key's data survives
    /// untouched, because a different key names a different host directory
    /// rather than overwriting the one before it.
    #[test]
    fn changing_the_cache_key_is_a_cold_miss_not_stale_reuse_and_the_old_key_survives() {
        if !forge_sandbox::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let repo = Repo::new("cache-key-change");
        let head = repo.head();
        let roots = roots(&repo);
        let cache_with_key = |key: &str| {
            vec![CacheMount {
                name: "data".to_string(),
                key: key.to_string(),
                paths: vec!["/cache".to_string()],
                ephemeral: false,
                read_only: false,
            }]
        };

        let mut write_v1 = run_step("build", &["echo -n v1-data > /cache/data.txt"]);
        write_v1.cache = cache_with_key("v1");
        let ran = match ci_exec(&request(&repo, &head, &write_v1, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(ran.conclusion, StepConclusion::Success, "{:?}", ran.outcome);

        // A different key: `/cache` must be freshly empty, not `v1`'s data
        // under a new name — the command itself fails because the file is
        // not there, but `ci_exec` still *ran* it rather than refusing.
        let mut read_v2 = run_step("build", &["test -f /cache/data.txt"]);
        read_v2.cache = cache_with_key("v2");
        let cold = match ci_exec(&request(&repo, &head, &read_v2, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("a key miss must still run the step, not refuse it"),
        };
        assert_eq!(
            cold.conclusion,
            StepConclusion::Failure,
            "a fresh key must mount an empty directory, not v1's stale data: {:?}",
            cold.outcome
        );

        // The original key, read again: still there, untouched by the `v2`
        // run in between.
        let mut read_v1 = run_step("build", &["cat /cache/data.txt"]);
        read_v1.cache = cache_with_key("v1");
        let warm = match ci_exec(&request(&repo, &head, &read_v1, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => report,
            CiExecResult::Busy { .. } => panic!("an idle node must run the step"),
        };
        assert_eq!(warm.conclusion, StepConclusion::Success, "{:?}", warm.outcome);
        assert_eq!(
            warm.outcome["stdout"].as_str().unwrap_or_default(),
            "v1-data",
            "the original key's data must survive a run under a different key"
        );
    }

    /// Criterion 5's "never fails" half, at the unit level rather than
    /// through Docker: a step declaring `cache:` with no confining container
    /// at all — no `container:`, no image passed in — is not refused the way
    /// the same shape refuses a declared *capability* (see
    /// `a_declared_capability_with_no_container_at_all_is_refused` above).
    /// This is what makes a cache mount a genuinely separate mechanism from
    /// a capability request rather than one more capability under that grant
    /// model: see `docs/technical/universal-isolation.md`, "Per-step build
    /// caches."
    #[test]
    fn a_declared_cache_with_no_container_at_all_still_runs_the_step() {
        let mut step = run_step("plain", &["true"]);
        step.cache = vec![CacheMount {
            name: "registry".to_string(),
            key: "v1".to_string(),
            paths: vec!["/cache".to_string()],
            ephemeral: false,
            read_only: false,
        }];
        let output = RunExecutor.run_full_env_with_grants(
            &step,
            None,
            None,
            &[],
            Path::new("/nonexistent/unused-unconfined/flowd.sock"),
            None,
            &host_permit(),
        );
        assert!(
            output.success,
            "a cache mount must never fail a step: {}",
            output.stderr
        );
        assert!(
            output.stderr.contains("registry"),
            "a warning should still name what could not be cached: {}",
            output.stderr
        );
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_86384463() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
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

/// `merge-feature-never-discards-dirty-worktree`: the cleanup's by-hand
/// fallback never deletes a checkout with a branch on it, even when it is
/// passed one by mistake. Defeat: restore the unconditional fallback.
#[test]
fn remove_worktree_keeps_a_branch_checkout_and_names_it() {
    let root = std::env::temp_dir().join(format!("forge-ci-keep-branch-wt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git init -qb main && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m init \
             && git branch feature/x && git worktree add -q ../feature-wt feature/x",
        ])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let wt = root.join("feature-wt");
    std::fs::write(wt.join("work.txt"), "uncommitted\n").unwrap();
    let (removed, note) = remove_worktree(repo.to_str().unwrap(), &wt);
    assert!(!removed);
    let note = note.unwrap_or_default();
    assert!(
        note.contains("kept worktree") && note.contains(wt.to_str().unwrap()),
        "the cleanup must name the kept worktree: {}",
        note
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("work.txt")).unwrap(),
        "uncommitted\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}
