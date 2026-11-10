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
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gate_lane_golden")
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
            let parent = git(Path::new(env!("CARGO_MANIFEST_DIR")), &["rev-parse", "HEAD"]);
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
            .current_dir(env!("CARGO_MANIFEST_DIR"))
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
}
