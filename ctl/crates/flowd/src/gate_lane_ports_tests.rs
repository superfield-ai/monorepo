// The gate lane on the shared flow driver (`flowd-gate-lane-on-the-flow-driver`,
// design step 14 of `docs/technical/control-flow-design.md`).
//
// Included into `execution.rs`'s test module beside `execution_tests.rs`, whose
// helpers (`harness`, `project`, `manifest_step`, `begin_intent`, the scripted
// runners and supervisors) it reuses. Every test here drives the real engine
// through `begin`, `submit_step`, `cancel_attempt` and `reconcile`; none of them
// looks inside the driver.
//
// The golden fixtures under `tests/gate_lane_golden/` were recorded with
// `RECORD_GOLDEN=1` on the parent commit, before the gate lane moved onto the
// driver. They hold the `AttemptRecord` JSON and the receipt payload's JCS
// bytes of four runs under a fixed clock and fixed ids. A behaviour change shows
// as a diff against them. A fixture regenerated without `RECORD_GOLDEN=1` fails
// `golden_fixtures_were_recorded_and_not_regenerated`.

mod gate_lane_ports {
    use super::*;

    const SEED: [u8; 32] = [7u8; 32];
    const RECORDED_WITH: &str = "RECORD_GOLDEN=1";
    const SESSION: &str = "session-1";

    // --- fixtures ------------------------------------------------------------

    fn fixture_dir() -> PathBuf {
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/gate_lane_golden")
    }

    fn record_mode() -> bool {
        std::env::var("RECORD_GOLDEN").as_deref() == Ok("1")
    }

    fn golden_id(n: u128) -> OperationId {
        serde_json::from_str(&format!("\"00000000-0000-4000-8000-{n:012x}\"")).unwrap()
    }

    fn digest_of(text: &str) -> String {
        forge_flowd_protocol::GateFlowPin::digest_of(text.as_bytes())
    }

    /// The digest that seals a manifest: it binds the parent commit and every
    /// fixture's digest, and only the recording path computes it.
    fn seal(parent: &str, files: &std::collections::BTreeMap<String, String>) -> String {
        let mut text = format!("{RECORDED_WITH}\n{parent}\n");
        for (name, digest) in files {
            text.push_str(&format!("{name}={digest}\n"));
        }
        digest_of(&text)
    }

    // --- a repository whose object ids do not change --------------------------

    fn git_fixed(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "golden")
            .env("GIT_AUTHOR_EMAIL", "golden@flowd")
            .env("GIT_COMMITTER_NAME", "golden")
            .env("GIT_COMMITTER_EMAIL", "golden@flowd")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00+0000")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00+0000")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// An upstream repository with fixed authors and dates, whose trunk holds
    /// the gate flow file for `steps`, and the bare clone flowd keeps of it
    /// under `repos/ctl`. The project registers the repository as
    /// `golden://repo`, which the clone rewrites to the upstream path, so no
    /// scratch path reaches the manifest. Returns the source object id.
    fn golden_repo(root: &Path, steps: &[(&str, &str)]) -> String {
        let upstream = root.join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        git_fixed(&upstream, &["init", "-b", "main"]);
        std::fs::write(upstream.join("README.md"), "# golden\n").unwrap();
        git_fixed(&upstream, &["add", "README.md"]);
        git_fixed(&upstream, &["commit", "-m", "initial"]);
        let (text, _pin) = forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, steps);
        std::fs::create_dir_all(upstream.join(".forgectl")).unwrap();
        std::fs::write(upstream.join(GATE_FLOW_PATH), text).unwrap();
        git_fixed(&upstream, &["add", GATE_FLOW_PATH]);
        git_fixed(&upstream, &["commit", "-m", "gate flow"]);
        let oid = git_fixed(&upstream, &["rev-parse", "HEAD"]);
        let repos = root.join("repos");
        std::fs::create_dir_all(&repos).unwrap();
        let clone = repos.join("ctl");
        git_fixed(
            &repos,
            &[
                "clone",
                "--bare",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git_fixed(
            &clone,
            &[
                "config",
                &format!("url.{}.insteadOf", upstream.display()),
                "golden://repo",
            ],
        );
        oid
    }

    // --- runners ---------------------------------------------------------------

    /// A runner that answers by the command's prefix and counts every call:
    /// `pass-*` exits 0, `fail-*` exits 1, `limit-*` exhausts the output budget.
    #[derive(Debug, Default)]
    struct GoldenRunner {
        calls: Mutex<Vec<String>>,
    }

    impl GoldenRunner {
        fn calls_of(&self, command: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.as_str() == command)
                .count()
        }

        fn total(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl AttemptStepRuntime for GoldenRunner {
        fn run(
            &self,
            command: &str,
            _workspace: &Path,
            _sandbox: &SandboxConfig,
            _env: &[(String, String)],
            _label: &str,
            _max_output_bytes: u64,
        ) -> Result<StepRun, String> {
            self.calls.lock().unwrap().push(command.to_string());
            let run = |exit_code, stdout: &str, failed: Option<&str>, exhausted| StepRun {
                exit_code,
                stdout: stdout.to_string(),
                stderr: String::new(),
                failed_command: failed.map(str::to_string),
                output_exhausted: exhausted,
            };
            Ok(if command.starts_with("fail-") {
                run(Some(1), "", Some(command), false)
            } else if command.starts_with("limit-") {
                run(None, "x", None, true)
            } else {
                run(Some(0), "ok\n", None, false)
            })
        }
    }

    fn engine_over(
        root: &Path,
        durable: Arc<DurableStore>,
        steps: &[(&str, &str)],
        runner: Arc<dyn AttemptStepRuntime>,
        supervisor: Arc<dyn crate::attempt_state::RuntimeSupervisor>,
    ) -> AttemptEngine {
        let manifest_steps: Vec<ManifestStep> =
            steps.iter().map(|(id, cmd)| manifest_step(id, cmd)).collect();
        let mut projects = HashMap::new();
        projects.insert(
            "ctl".to_string(),
            project("ctl", "golden://repo", manifest_steps),
        );
        AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
            .with_step_runner(runner)
            .with_runtime_supervisor(supervisor)
            .with_docker_probe(Arc::new(|| true))
            .with_clock(Arc::new(|| 1000))
            .with_receipt_key(Arc::new(
                crate::receipt::ReceiptKey::from_seed(&SEED, "golden-key", "golden-node").unwrap(),
            ))
    }

    fn fresh_durable() -> Arc<DurableStore> {
        Arc::new(
            DurableStore::new_in_memory(
                "installation-1",
                forge_flowd_proto_grpc::DurableConfig::default(),
            )
            .unwrap(),
        )
    }

    fn submit_step_as(
        engine: &AttemptEngine,
        id: OperationId,
        step: &str,
    ) -> Result<StepSubmissionOutcome, ProtocolError> {
        engine.submit_step(&SubmitStepIntent {
            execution_id: id,
            step_id: step.to_string(),
            session_id: SESSION.to_string(),
            now: 1001,
            operation_id: None,
        })
    }

    fn begin_golden(engine: &AttemptEngine, oid: &str, id: OperationId) -> BeginExecutionOutcome {
        engine
            .begin(&begin_intent("ctl", oid, vec![]), id, golden_id(0xffff))
            .expect("begin")
    }

    // --- the four golden runs ----------------------------------------------------

    /// One finished run: the engine that ran it, so a later test can read its log.
    struct GoldenRun {
        name: &'static str,
        root: PathBuf,
        engine: Arc<AttemptEngine>,
        id: OperationId,
    }

    impl GoldenRun {
        fn record(&self) -> AttemptRecord {
            self.engine.get_attempt(self.id).unwrap()
        }

        /// The record as the fixture holds it: the scratch run root and the
        /// process id in the runtime name are the only host-dependent text.
        fn record_text(&self) -> String {
            let run_root = self.root.join("runs");
            serde_json::to_string_pretty(&self.record())
                .unwrap()
                .replace(run_root.to_str().unwrap(), "<RUN_ROOT>")
                .replace(
                    &format!("flowd-pid-{}-", std::process::id()),
                    "flowd-pid-<PID>-",
                )
        }

        fn receipt_text(&self) -> Option<String> {
            self.record().receipt.map(|r| {
                format!(
                    "{}\n{}\n",
                    r.canonical_payload_json().unwrap(),
                    r.signature
                )
            })
        }
    }

    impl Drop for GoldenRun {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    const THREE: [(&str, &str); 3] = [("a", "pass-a"), ("b", "pass-b"), ("c", "pass-c")];

    fn run_passing() -> GoldenRun {
        let root = scratch_root("golden-pass");
        let oid = golden_repo(&root, &THREE);
        let runner = Arc::new(GoldenRunner::default());
        let engine = engine_over(
            &root,
            fresh_durable(),
            &THREE,
            runner.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(1);
        begin_golden(&engine, &oid, id);
        for step in ["a", "b", "c"] {
            submit_step_as(&engine, id, step).unwrap();
        }
        assert_eq!(runner.total(), 3);
        GoldenRun {
            name: "passing_three_steps",
            root,
            engine: Arc::new(engine),
            id,
        }
    }

    fn run_failing_second() -> GoldenRun {
        let root = scratch_root("golden-fail");
        let steps = [("a", "pass-a"), ("b", "fail-b"), ("c", "pass-c")];
        let oid = golden_repo(&root, &steps);
        let runner = Arc::new(GoldenRunner::default());
        let engine = engine_over(
            &root,
            fresh_durable(),
            &steps,
            runner.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(2);
        begin_golden(&engine, &oid, id);
        submit_step_as(&engine, id, "a").unwrap();
        let out = submit_step_as(&engine, id, "b").unwrap();
        assert_eq!(out.step_status, AttemptStepStatus::Failed);
        assert_eq!(runner.calls_of("pass-c"), 0, "step c never runs");
        GoldenRun {
            name: "failing_second_step",
            root,
            engine: Arc::new(engine),
            id,
        }
    }

    fn run_output_limit() -> GoldenRun {
        let root = scratch_root("golden-limit");
        let steps = [("a", "pass-a"), ("b", "limit-b"), ("c", "pass-c")];
        let oid = golden_repo(&root, &steps);
        let engine = engine_over(
            &root,
            fresh_durable(),
            &steps,
            Arc::new(GoldenRunner::default()),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(3);
        begin_golden(&engine, &oid, id);
        submit_step_as(&engine, id, "a").unwrap();
        let err = submit_step_as(&engine, id, "b").unwrap_err();
        assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{err:?}");
        assert!(err.to_string().contains("OUTPUT_LIMIT_EXCEEDED"), "{err}");
        GoldenRun {
            name: "output_limit_stop",
            root,
            engine: Arc::new(engine),
            id,
        }
    }

    fn run_cancelled() -> GoldenRun {
        let root = scratch_root("golden-cancel");
        let steps = [("a", "hold-a"), ("b", "pass-b")];
        let oid = golden_repo(&root, &steps);
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let supervisor = Arc::new(KillingSupervisor {
            killed: Arc::clone(&killed),
            terminations: std::sync::atomic::AtomicUsize::new(0),
        });
        let (started_tx, started_rx) = mpsc::channel();
        let engine = Arc::new(engine_over(
            &root,
            fresh_durable(),
            &steps,
            Arc::new(KillableRunner {
                started: started_tx,
                killed: Arc::clone(&killed),
            }),
            supervisor,
        ));
        let id = golden_id(4);
        begin_golden(&engine, &oid, id);
        let run_engine = Arc::clone(&engine);
        let run = std::thread::spawn(move || submit_step_as(&run_engine, id, "a"));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("timed out after 120s waiting for step `a` to start running");
        let cancelled = engine.cancel_attempt(id).unwrap();
        assert!(
            matches!(
                cancelled,
                AttemptStatus::Cancelled | AttemptStatus::RunningStep
            ),
            "{cancelled:?}"
        );
        let out = run.join().unwrap().unwrap();
        assert_eq!(out.attempt_status, AttemptStatus::Cancelled);
        GoldenRun {
            name: "cancelled_attempt",
            root,
            engine,
            id,
        }
    }

    fn four_runs() -> Vec<GoldenRun> {
        vec![
            run_passing(),
            run_failing_second(),
            run_cancelled(),
            run_output_limit(),
        ]
    }

    // --- golden equality ----------------------------------------------------------

    fn first_difference(want: &str, got: &str) -> String {
        for (n, (w, g)) in want.lines().zip(got.lines()).enumerate() {
            if w != g {
                return format!("line {}:\n  fixture: {w}\n  now:     {g}", n + 1);
            }
        }
        format!(
            "one text is a prefix of the other ({} lines against {})",
            want.lines().count(),
            got.lines().count()
        )
    }

    /// Record the fixtures (`RECORD_GOLDEN=1`, run on the parent commit), or
    /// compare the four runs with the recorded ones.
    #[test]
    fn golden_equality_attempt_records_and_receipt_bytes_equal_the_parent_commits() {
        let runs = four_runs();
        let mut files = std::collections::BTreeMap::new();
        for run in &runs {
            files.insert(format!("{}.record.json", run.name), run.record_text());
            if let Some(receipt) = run.receipt_text() {
                files.insert(format!("{}.receipt.txt", run.name), receipt);
            }
        }
        let dir = fixture_dir();
        if record_mode() {
            std::fs::create_dir_all(&dir).unwrap();
            let parent = git(Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()), &["rev-parse", "HEAD"]);
            let mut digests = std::collections::BTreeMap::new();
            for (name, text) in &files {
                std::fs::write(dir.join(name), text).unwrap();
                digests.insert(name.clone(), digest_of(text));
            }
            let manifest = serde_json::json!({
                "parent_commit": parent,
                "recorded_with": RECORDED_WITH,
                "seal": seal(&parent, &digests),
                "files": digests,
            });
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap() + "\n",
            )
            .unwrap();
            return;
        }
        for (name, now) in &files {
            let want = std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| {
                panic!("fixture {name} is missing ({e}); record it on the parent commit with RECORD_GOLDEN=1")
            });
            assert!(
                &want == now,
                "{name} differs from the parent commit's fixture: {}",
                first_difference(&want, now)
            );
        }
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        let recorded: Vec<&String> = manifest["files"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        let have: Vec<&String> = files.keys().collect();
        assert_eq!(recorded, have, "the runs and the recorded fixtures differ");
    }

    /// A fixture changed or added without `RECORD_GOLDEN=1` fails here: the
    /// manifest's digests and seal are written only by the recording path, and
    /// its parent commit must be in this checkout's history.
    #[test]
    fn golden_fixtures_were_recorded_and_not_regenerated() {
        if record_mode() {
            return;
        }
        let dir = fixture_dir();
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["recorded_with"], RECORDED_WITH);
        let parent = manifest["parent_commit"].as_str().unwrap().to_string();
        assert!(
            parent.len() == 40 && parent.chars().all(|c| c.is_ascii_hexdigit()),
            "parent commit {parent:?} is not a commit id"
        );
        let mut digests = std::collections::BTreeMap::new();
        for (name, digest) in manifest["files"].as_object().unwrap() {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            assert_eq!(
                digest.as_str().unwrap(),
                digest_of(&text),
                "fixture {name} was changed after it was recorded: record it again on the parent \
                 commit with RECORD_GOLDEN=1, never by hand"
            );
            digests.insert(name.clone(), digest.as_str().unwrap().to_string());
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                name == "manifest.json" || digests.contains_key(&name),
                "fixture {name} is not in the manifest: it was added without RECORD_GOLDEN=1"
            );
        }
        assert_eq!(
            manifest["seal"].as_str().unwrap(),
            seal(&parent, &digests),
            "the manifest was not written by the recording path"
        );
        let ancestor = Command::new("git")
            .args(["merge-base", "--is-ancestor", &parent, "HEAD"])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .status();
        // Exit 1 is "not an ancestor". Any other failure means the history is
        // not available here (no git, a shallow clone), which proves nothing.
        if let Ok(status) = ancestor {
            assert!(
                status.code() != Some(1),
                "the recorded parent commit {parent} is not an ancestor of this checkout"
            );
        }
    }

    // --- the log is the record of the sequence -------------------------------------

    use forge_flow_model::types::StepConclusion;

    fn log_lines(engine: &AttemptEngine, id: OperationId) -> usize {
        let path = engine.durable().attempt_log_path(&id).unwrap();
        std::fs::read_to_string(path)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }

    /// The attempt's state as a fold of its event log, beside its record.
    fn folded(engine: &AttemptEngine, id: OperationId) -> (forge_flow_model::reduce::ExecState, AttemptRecord) {
        let record = engine.get_attempt(id).unwrap();
        let flow = gate_flow(&record).unwrap();
        let records = engine.gate_log(id).unwrap().replay().unwrap();
        (forge_flow_model::event_log::fold(&flow, &records), record)
    }

    /// The fold of the log and the stored record agree on every step's status
    /// and on how the attempt ended, down to the cause a failure carries.
    fn assert_fold_matches_record(
        state: &forge_flow_model::reduce::ExecState,
        record: &AttemptRecord,
    ) {
        for step in &record.steps {
            let folded = state
                .flow
                .executed
                .iter()
                .find(|e| e.step_id == step.step_id)
                .map(|e| e.conclusion.clone());
            let want = match step.status {
                AttemptStepStatus::Succeeded => Some(StepConclusion::Success),
                AttemptStepStatus::Failed => Some(StepConclusion::Failure),
                AttemptStepStatus::Skipped | AttemptStepStatus::Pending => None,
                other => panic!("fold of the log: step {} ended as {other:?}", step.step_id),
            };
            assert_eq!(
                folded, want,
                "fold of the log disagrees with the record on step {}",
                step.step_id
            );
        }
        let folded_passed = state.closed
            && state.flow.executed.len() == record.steps.len()
            && state
                .flow
                .executed
                .iter()
                .all(|e| e.conclusion == StepConclusion::Success);
        assert_eq!(
            folded_passed,
            record.lifecycle == Some(AttemptState::Succeeded),
            "fold of the log disagrees with the record on whether the attempt passed"
        );
        let cause = state
            .flow
            .executed
            .iter()
            .find(|e| e.conclusion != StepConclusion::Success)
            .map(|e| {
                serde_json::from_str::<serde_json::Value>(&e.response).unwrap()["cause"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            });
        assert_eq!(
            cause.as_deref(),
            record.stop_cause.as_ref().map(StopCause::as_str),
            "fold of the log disagrees with the record on the cause"
        );
    }

    #[test]
    fn state_is_a_fold_of_the_event_log_for_each_golden_run() {
        for run in four_runs() {
            let (state, record) = folded(&run.engine, run.id);
            assert_fold_matches_record(&state, &record);
            // The log is the sequence: each step's issue is in it.
            assert!(state.started, "{}: the log has no Started", run.name);
        }
    }

    /// Defeat run: a log that drops the append holding a step's result leaves
    /// a fold that cannot match the record.
    #[test]
    #[should_panic(expected = "fold of the log")]
    fn defeat_a_log_that_drops_the_result_append_breaks_the_fold() {
        let root = scratch_root("defeat-fold");
        let steps = [("a", "pass-a")];
        let oid = golden_repo(&root, &steps);
        let engine = engine_over(
            &root,
            fresh_durable(),
            &steps,
            Arc::new(GoldenRunner::default()),
            Arc::new(FakeSupervisor::new()),
        );
        engine.gate_hooks.lock().unwrap().drop_result_append = true;
        let id = golden_id(20);
        begin_golden(&engine, &oid, id);
        submit_step_as(&engine, id, "a").unwrap();
        let (state, record) = folded(&engine, id);
        assert_eq!(record.lifecycle, Some(AttemptState::Succeeded));
        assert_fold_matches_record(&state, &record);
    }

    // --- sequencing is the reducer's -------------------------------------------------

    #[test]
    fn out_of_order_submit_is_stale_and_appends_no_event() {
        let root = scratch_root("out-of-order");
        let oid = golden_repo(&root, &THREE);
        let runner = Arc::new(GoldenRunner::default());
        let engine = engine_over(
            &root,
            fresh_durable(),
            &THREE,
            runner.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(30);
        begin_golden(&engine, &oid, id);
        let lines = log_lines(&engine, id);
        assert!(lines > 0, "begin wrote the first event");
        let before = serde_json::to_string(&engine.get_attempt(id).unwrap()).unwrap();
        let err = submit_step_as(&engine, id, "b").unwrap_err();
        assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
        assert!(
            err.to_string().contains("only the next manifest step is accepted"),
            "{err}"
        );
        assert_eq!(log_lines(&engine, id), lines, "a refused step appends nothing");
        assert_eq!(
            serde_json::to_string(&engine.get_attempt(id).unwrap()).unwrap(),
            before
        );
        assert_eq!(runner.total(), 0);
        submit_step_as(&engine, id, "a").expect("the right step is accepted");
        // A step already done is not the next one either.
        let err = submit_step_as(&engine, id, "a").unwrap_err();
        assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
        assert_eq!(runner.calls_of("pass-a"), 1);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_refused_step_is_one_port_call_and_is_never_retried() {
        let root = scratch_root("refused-once");
        let id = me();
        let (profiles, projects, oid, _) = secret_project(
            &root,
            identity_profile("refused-once", id.uid, id.gid),
            Some("egress"),
        );
        let mut h = harness(projects, root.join("repos"), root.join("runs"));
        h.engine = h.engine.with_execution_profiles(profiles);
        let exec = started(&h, &oid);
        let err = submit(&h, exec, "a", 1001).unwrap_err();
        // The same stop and the same text as when flowd made this check itself.
        assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{err:?}");
        assert!(err.to_string().contains("allow_network_with_secrets"), "{err}");
        assert_eq!(
            h.engine.gate_port_calls.load(Ordering::SeqCst),
            1,
            "a refusal is one port call"
        );
        assert!(h.runner.calls().is_empty(), "nothing ran");
        let record = h.engine.get_attempt(exec).unwrap();
        assert_eq!(record.lifecycle, Some(AttemptState::Failed));
        assert_eq!(record.stop_cause, Some(StopCause::StepFailed));
        assert!(record
            .failure_reason
            .as_deref()
            .unwrap()
            .contains("allow_network_with_secrets"));
        // The log holds the refusal as the step's conclusion.
        let (state, _) = folded(&h.engine, exec);
        assert_eq!(state.flow.executed.len(), 1);
        assert_eq!(state.flow.executed[0].conclusion, StepConclusion::Refused);
        // Resubmitting does not try the port again.
        let again = submit(&h, exec, "a", 1002).unwrap_err();
        assert!(matches!(again, ProtocolError::StalePrecondition(_)), "{again:?}");
        assert_eq!(h.engine.gate_port_calls.load(Ordering::SeqCst), 1);
        std::fs::remove_dir_all(&root).ok();
    }

    // --- restart ---------------------------------------------------------------------

    /// A daemon crashed while step `b` ran: the log has the issue of `b` and no
    /// result, and the record says `Running(b)`.
    fn crashed_while_b_runs(root: &Path) -> (Arc<DurableStore>, OperationId) {
        let oid = golden_repo(root, &THREE);
        let durable = fresh_durable();
        let runner = Arc::new(GoldenRunner::default());
        let engine = engine_over(
            root,
            Arc::clone(&durable),
            &THREE,
            runner.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(40);
        begin_golden(&engine, &oid, id);
        submit_step_as(&engine, id, "a").unwrap();
        let mut record = engine.get_attempt(id).unwrap();
        engine
            .advance(&mut record, AttemptState::Running { step: 1 }, 1001)
            .unwrap();
        record.steps[1].status = AttemptStepStatus::Running;
        durable.save_attempt(&record).unwrap();
        assert_eq!(runner.total(), 1);
        drop(engine);
        (durable, id)
    }

    fn restarted_engine(
        root: &Path,
        durable: Arc<DurableStore>,
        runner: Arc<GoldenRunner>,
        inspection: crate::runtime_identity::RuntimeInspection,
        budget: u64,
    ) -> AttemptEngine {
        let supervisor = Arc::new(FakeSupervisor::new());
        supervisor.inspect_as(inspection);
        engine_over(root, durable, &THREE, runner, supervisor).with_reconcile_budget(budget)
    }

    /// With the lifecycle `Running(b)` and the issue of `b` in the log, a
    /// restarted engine reissues `b` under its key. The port adopts it by its
    /// runtime name: the runner is not called, and the attempt cannot pass.
    fn no_second_spawn(inspection: crate::runtime_identity::RuntimeInspection, drop_adoption: bool) {
        use crate::runtime_identity::RuntimeInspection;
        let root = scratch_root("no-second-spawn");
        let (durable, id) = crashed_while_b_runs(&root);
        let runner = Arc::new(GoldenRunner::default());
        let budget = if inspection == RuntimeInspection::Undeterminable { 0 } else { 300 };
        let engine = restarted_engine(&root, durable, runner.clone(), inspection, budget);
        engine.gate_hooks.lock().unwrap().drop_adoption = drop_adoption;
        assert_eq!(engine.reconcile().unwrap(), 1);

        assert_eq!(
            runner.calls_of("pass-b"),
            0,
            "runner call count of step b after restart ({inspection:?})"
        );
        assert_eq!(runner.total(), 0, "no step runs again");
        let record = engine.get_attempt(id).unwrap();
        assert!(
            matches!(
                record.lifecycle,
                Some(AttemptState::Failed) | Some(AttemptState::Unknown)
            ),
            "{inspection:?}: {:?}",
            record.lifecycle
        );
        assert_ne!(record.lifecycle, Some(AttemptState::Succeeded));
        assert!(record.receipt.is_none(), "no receipt for a lost step");
        assert!(!record.state().may_emit_success());
        // The log holds the lost step's conclusion when the port found one.
        let (state, _) = folded(&engine, id);
        let b = state.flow.executed.iter().find(|e| e.step_id == "b");
        match inspection {
            RuntimeInspection::Undeterminable | RuntimeInspection::Running => {
                assert!(b.is_none(), "no conclusion is invented for a step that may be running");
                assert_eq!(state.in_flight.len(), 1);
            }
            _ => {
                let b = b.expect("the port's answer is in the log");
                assert_eq!(b.conclusion, StepConclusion::Failure);
                assert_ne!(state.flow.executed.last().unwrap().conclusion, StepConclusion::Success);
            }
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn restart_never_spawns_a_step_a_second_time_when_its_runtime_is_absent() {
        no_second_spawn(crate::runtime_identity::RuntimeInspection::Absent, false);
    }

    #[test]
    fn restart_never_spawns_a_step_a_second_time_when_its_runtime_exited_clean() {
        no_second_spawn(crate::runtime_identity::RuntimeInspection::Exited(Some(0)), false);
    }

    #[test]
    fn restart_never_spawns_a_step_a_second_time_when_its_runtime_exited_failed() {
        no_second_spawn(crate::runtime_identity::RuntimeInspection::Exited(Some(3)), false);
    }

    #[test]
    fn restart_never_spawns_a_step_a_second_time_when_its_runtime_is_undeterminable() {
        no_second_spawn(crate::runtime_identity::RuntimeInspection::Undeterminable, false);
    }

    /// Defeat run: a port that drops the adoption check spawns step b again,
    /// and the runner call count the test asserts is 1.
    #[test]
    #[should_panic(expected = "runner call count of step b")]
    fn restart_defeat_a_port_without_the_adoption_check_spawns_the_step_again() {
        no_second_spawn(crate::runtime_identity::RuntimeInspection::Absent, true);
    }

    #[test]
    fn restart_resumes_between_steps_and_never_runs_a_finished_step_again() {
        let root = scratch_root("restart-resume");
        let oid = golden_repo(&root, &THREE);
        let durable = fresh_durable();
        let runner_a = Arc::new(GoldenRunner::default());
        let engine_a = engine_over(
            &root,
            Arc::clone(&durable),
            &THREE,
            runner_a.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(50);
        begin_golden(&engine_a, &oid, id);
        submit_step_as(&engine_a, id, "a").unwrap();
        assert_eq!(runner_a.calls_of("pass-a"), 1);
        drop(engine_a);

        let runner_b = Arc::new(GoldenRunner::default());
        let engine_b = engine_over(
            &root,
            durable,
            &THREE,
            runner_b.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        assert_eq!(engine_b.reconcile().unwrap(), 1);
        let record = engine_b.get_attempt(id).unwrap();
        assert!(
            matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: true, .. })),
            "{:?}",
            record.lifecycle
        );
        // The finished step is not the next one, and is not run again.
        let err = submit_step_as(&engine_b, id, "a").unwrap_err();
        assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
        submit_step_as(&engine_b, id, "b").unwrap();
        let out = submit_step_as(&engine_b, id, "c").unwrap();
        assert_eq!(out.attempt_status, AttemptStatus::Succeeded);
        assert_eq!(runner_a.calls_of("pass-a"), 1, "step a ran once, before the restart");
        assert_eq!(runner_b.calls_of("pass-a"), 0, "step a is not run again after it");
        assert_eq!(runner_b.total(), 2);
        let (state, record) = folded(&engine_b, id);
        assert_fold_matches_record(&state, &record);
        assert!(record.receipt.is_some());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn restart_stops_a_live_record_with_no_event_log_as_interrupted_and_frees_its_slot() {
        for running in [false, true] {
            let root = scratch_root("restart-cutover");
            let oid = golden_repo(&root, &THREE);
            let durable = fresh_durable();
            let engine_a = engine_over(
                &root,
                Arc::clone(&durable),
                &THREE,
                Arc::new(GoldenRunner::default()),
                Arc::new(FakeSupervisor::new()),
            );
            let id = golden_id(60);
            begin_golden(&engine_a, &oid, id);
            if running {
                let mut record = engine_a.get_attempt(id).unwrap();
                engine_a
                    .advance(&mut record, AttemptState::Running { step: 0 }, 1001)
                    .unwrap();
                durable.save_attempt(&record).unwrap();
            }
            drop(engine_a);
            // A record written before the log existed.
            std::fs::remove_file(durable.attempt_log_path(&id).unwrap()).unwrap();

            let runner = Arc::new(GoldenRunner::default());
            let supervisor = Arc::new(FakeSupervisor::new());
            supervisor.inspect_as(crate::runtime_identity::RuntimeInspection::Absent);
            let engine = engine_over(&root, durable, &THREE, runner.clone(), supervisor);
            assert_eq!(engine.reconcile().unwrap(), 1);
            let record = engine.get_attempt(id).unwrap();
            assert_eq!(record.lifecycle, Some(AttemptState::Failed), "running={running}");
            assert_eq!(record.stop_cause, Some(StopCause::Interrupted));
            assert_eq!(runner.total(), 0);
            // The slot is free: a new attempt for the project is admitted.
            engine
                .begin(&begin_intent("ctl", &oid, vec![]), golden_id(61), golden_id(62))
                .expect("the slot was freed");
            std::fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn restart_returns_a_terminal_record_with_no_event_log_unchanged() {
        let root = scratch_root("restart-terminal");
        let oid = golden_repo(&root, &THREE);
        let durable = fresh_durable();
        let engine_a = engine_over(
            &root,
            Arc::clone(&durable),
            &THREE,
            Arc::new(GoldenRunner::default()),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(70);
        begin_golden(&engine_a, &oid, id);
        assert_eq!(engine_a.cancel_attempt(id).unwrap(), AttemptStatus::Cancelled);
        let before = serde_json::to_string(&engine_a.get_attempt(id).unwrap()).unwrap();
        drop(engine_a);
        std::fs::remove_file(durable.attempt_log_path(&id).unwrap()).unwrap();

        let engine = engine_over(
            &root,
            durable,
            &THREE,
            Arc::new(GoldenRunner::default()),
            Arc::new(FakeSupervisor::new()),
        );
        engine.reconcile().unwrap();
        assert_eq!(
            serde_json::to_string(&engine.get_attempt(id).unwrap()).unwrap(),
            before
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn restart_does_not_continue_a_ready_record_the_log_disagrees_with() {
        let root = scratch_root("restart-disagree");
        let oid = golden_repo(&root, &THREE);
        let durable = fresh_durable();
        let engine_a = engine_over(
            &root,
            Arc::clone(&durable),
            &THREE,
            Arc::new(GoldenRunner::default()),
            Arc::new(FakeSupervisor::new()),
        );
        let id = golden_id(80);
        begin_golden(&engine_a, &oid, id);
        // The record is made to stand at step 1 while the log is at step 0.
        let mut record = engine_a.get_attempt(id).unwrap();
        record.steps[0].status = AttemptStepStatus::Succeeded;
        record.lifecycle = Some(AttemptState::Ready { next_step: 1 });
        durable.save_attempt(&record).unwrap();
        drop(engine_a);
        let runner = Arc::new(GoldenRunner::default());
        let engine = engine_over(
            &root,
            durable,
            &THREE,
            runner.clone(),
            Arc::new(FakeSupervisor::new()),
        );
        engine.reconcile().unwrap();
        let record = engine.get_attempt(id).unwrap();
        assert_eq!(record.lifecycle, Some(AttemptState::Failed));
        assert_eq!(record.stop_cause, Some(StopCause::Interrupted));
        assert_eq!(runner.total(), 0);
        std::fs::remove_dir_all(&root).ok();
    }

    // --- no second engine in flowd ------------------------------------------------------

    fn source_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "tests") {
                    continue;
                }
                source_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs")
                && !path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("_tests.rs"))
            {
                out.push(path);
            }
        }
    }

    /// The lines of `text` that choose a step with the record's own scan.
    fn step_choosers(text: &str) -> Vec<String> {
        text.lines()
            .enumerate()
            .filter(|(_, l)| l.contains("next_step_index"))
            .map(|(n, l)| format!("line {}: {}", n + 1, l.trim()))
            .collect()
    }

    #[test]
    fn the_checker_reports_a_file_that_chooses_the_next_step_itself() {
        assert_eq!(step_choosers("let i = record.next_step_index();").len(), 1);
        assert!(step_choosers("let i = driver.current();").is_empty());
    }

    /// No engine in flowd: no source file outside the tests picks the step to
    /// run, and the driver call is the only caller of the step runner.
    #[test]
    fn no_engine_in_flowd_only_the_driver_call_picks_and_runs_steps() {
        let mut files = Vec::new();
        source_files(&Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src"), &mut files);
        assert!(files.len() > 20, "the scan found {} files", files.len());
        let mut runner_sites: Vec<(String, usize)> = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            let name = file.file_name().unwrap().to_string_lossy().to_string();
            let found = step_choosers(&text);
            assert!(
                found.is_empty(),
                "{name} picks the next step itself, which is the reducer's job:\n{}",
                found.join("\n")
            );
            let sites = text.matches("step_runner.run(").count();
            if sites > 0 {
                runner_sites.push((name, sites));
            }
        }
        runner_sites.sort();
        // The confined builder runs one image build; the gate port runs steps.
        assert_eq!(
            runner_sites,
            vec![
                ("execution.rs".to_string(), 1),
                ("gate_lane_ports.rs".to_string(), 1)
            ],
            "the step runner has an unexpected caller"
        );
        let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
        let exec = std::fs::read_to_string(src.join("execution.rs")).unwrap();
        let site = exec.find("step_runner.run(").unwrap();
        let builder = exec.find("fn run_confined_builder").unwrap();
        let backend = exec.find("impl ExecutionBackend for AttemptEngine").unwrap();
        assert!(
            builder < site && site < backend,
            "execution.rs may call the runner only from the confined builder"
        );
        let ports = std::fs::read_to_string(src.join("gate_lane_ports.rs")).unwrap();
        let site = ports.find("step_runner.run(").unwrap();
        assert!(
            ports.find("fn spawn(").unwrap() < site,
            "the gate port calls the runner from spawn only"
        );
        // The port is built in exactly two places, each beside a driver call.
        let built: usize = files
            .iter()
            .map(|f| std::fs::read_to_string(f).unwrap().matches("GateRunPort::new(").count())
            .sum();
        assert_eq!(built, 2, "the gate port is built at an unexpected place");
        let driven: usize = files
            .iter()
            .map(|f| std::fs::read_to_string(f).unwrap().matches(".drive_gate_step(").count())
            .sum();
        assert_eq!(driven, 2, "the driver is called from an unexpected place");
    }
}
