// `job_driver.rs`'s test module, `include!`d like `workflow_tests.rs`.
// A fake step executor stands in for docker and flowd; git is real.
use super::*;
use std::collections::BTreeSet;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "forge-jd-{}-{}-{:?}",
        name,
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Env {
    root: PathBuf,
    repo: PathBuf,
    sha: String,
}

impl Env {
    fn new(name: &str) -> Env {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let path = repo.to_str().unwrap();
        for args in [
            vec!["init", "-q", "."],
            vec!["config", "user.email", "t@example.invalid"],
            vec!["config", "user.name", "t"],
        ] {
            assert!(forge_git::run_in("git", &args, Some(path)).exit_ok);
        }
        std::fs::write(repo.join("marker.txt"), "x\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
            assert!(forge_git::run_in("git", &args, Some(path)).exit_ok);
        }
        let sha = forge_git::run_in("git", &["rev-parse", "HEAD"], Some(path))
            .stdout
            .trim()
            .to_string();
        Env { root, repo, sha }
    }

    fn run(
        &self,
        text: &str,
        exec: &mut dyn JobStepExecutor,
    ) -> Result<CiExecResult, String> {
        let work = self.root.join("work");
        let slots = self.root.join("slots");
        let cache = self.root.join("cache");
        let run_dir = self.root.join("run");
        let req = JobWorkflowRequest {
            repo: &self.repo,
            sha: &self.sha,
            workflow: "wf.yaml",
            text,
            workflow_hash: "hash1",
            image: None,
            flowd_socket: Path::new(""),
            project: "",
            cache_root: &cache,
            work_root: &work,
            slot_dir: &slots,
            slots: 2,
            run_dir: &run_dir,
            now: 0,
        };
        run_job_workflow_with(&req, exec)
    }

    fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

type Hook = Box<dyn FnMut(&StepContext<'_>)>;

#[derive(Default)]
struct Fake {
    /// (job, attempt, dir, reservation key), one per executed step.
    calls: Vec<(String, u32, PathBuf, String)>,
    /// Step ids run, in order.
    step_ids: Vec<String>,
    /// job -> (file, bytes) written into the workspace when its step runs.
    writes: BTreeMap<String, (String, String)>,
    /// What a consumer found at `out.txt` when its step ran.
    seen: BTreeMap<String, String>,
    fail_steps: BTreeSet<String>,
    panic_job: Option<String>,
    hooks: BTreeMap<String, Hook>,
}

impl JobStepExecutor for Fake {
    fn run_step(&mut self, ctx: &StepContext<'_>, step: &FlowStep) -> StepResult {
        if self.panic_job.as_deref() == Some(ctx.job) {
            panic!("simulated crash in {}", ctx.job);
        }
        self.calls.push((
            ctx.job.to_string(),
            ctx.attempt,
            ctx.dir.to_path_buf(),
            ctx.reservation_key.to_string(),
        ));
        self.step_ids.push(step.id.clone());
        if let Ok(t) = std::fs::read_to_string(ctx.dir.join("out.txt")) {
            self.seen.insert(ctx.job.to_string(), t);
        }
        if let Some((f, c)) = self.writes.get(ctx.job) {
            std::fs::write(ctx.dir.join(f), c).unwrap();
        }
        if let Some(h) = self.hooks.get_mut(ctx.job) {
            h(ctx);
        }
        let ok = !self.fail_steps.contains(&step.id);
        StepResult {
            success: ok,
            detail: if ok { String::new() } else { "boom".into() },
            cost: RunCost::default(),
        }
    }
}

impl Fake {
    fn jobs_run(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for (j, ..) in &self.calls {
            if v.last() != Some(j) {
                v.push(j.clone());
            }
        }
        v
    }
}

const AB: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  a:
    outputs: [out.txt]
    steps:
      - {id: a1, run: echo a}
  b:
    needs: [a]
    inputs:
      - {name: out.txt, from: a}
    steps:
      - {id: b1, run: echo b}
"#;

const ABM: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  a:
    outputs: [out.txt]
    steps:
      - {id: a1, run: echo a}
  mid:
    needs: [a]
    steps:
      - {id: m1, run: echo m}
  b:
    needs: [a, mid]
    inputs:
      - {name: out.txt, from: a}
    steps:
      - {id: b1, run: echo b}
"#;

const FAILING: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  a:
    steps:
      - {id: a1, run: echo a}
      - {id: a2, run: echo a2}
  b:
    needs: [a]
    steps:
      - {id: b1, run: echo b}
  clean:
    needs: [a]
    if: always()
    steps:
      - {id: c1, run: echo c}
"#;

fn report(r: Result<CiExecResult, String>) -> Box<CiExecReport> {
    match r.unwrap() {
        CiExecResult::Ran(r) => r,
        CiExecResult::Busy { total } => panic!("busy {total}"),
    }
}

fn ab_fake() -> Fake {
    let mut f = Fake::default();
    f.writes
        .insert("a".into(), ("out.txt".into(), "payload".into()));
    f
}

#[test]
fn a_then_b_runs_in_order_in_distinct_workspaces_and_reservations() {
    let env = Env::new("order");
    let mut fake = ab_fake();
    let r = report(env.run(AB, &mut fake));
    assert!(r.conclusion.is_success(), "{}", r.outcome);
    assert_eq!(fake.jobs_run(), ["a", "b"]);
    assert_eq!(fake.calls.len(), 2);
    assert_ne!(fake.calls[0].2, fake.calls[1].2, "workspaces must differ");
    assert_ne!(fake.calls[0].3, fake.calls[1].3, "reservations must differ");
    assert_eq!(fake.seen.get("b").map(String::as_str), Some("payload"));
    // The state file reads as a JobRunState with both jobs done.
    let text = std::fs::read_to_string(env.run_dir().join(STATE_FILE)).unwrap();
    let st: JobRunState = serde_json::from_str(&text).unwrap();
    assert!(st.states.values().all(|s| *s == JobState::Succeeded));
    assert!(!env.run_dir().join(format!("{STATE_FILE}.tmp")).exists());
}

#[test]
fn a_changed_stored_byte_fails_the_consumer_before_its_steps() {
    let env = Env::new("digest");
    let mut fake = ab_fake();
    let store = store_path(&env.run_dir(), "a", "out.txt");
    fake.hooks.insert(
        "mid".into(),
        Box::new(move |_| {
            let mut bytes = std::fs::read(&store).unwrap();
            bytes[0] ^= 1;
            std::fs::write(&store, bytes).unwrap();
        }),
    );
    fake.writes
        .insert("a".into(), ("out.txt".into(), "payload".into()));
    let r = report(env.run(ABM, &mut fake));
    assert!(!r.conclusion.is_success());
    assert!(
        !fake.step_ids.contains(&"b1".to_string()),
        "b's steps ran: {:?}",
        fake.step_ids
    );
    let note = r.outcome["notes"]["b#1"].as_str().unwrap_or_default();
    assert!(note.contains("failed digest check"), "{}", r.outcome);
}

#[test]
fn a_crash_leaves_the_job_in_flight_and_the_restart_requeues_it_as_attempt_two() {
    let env = Env::new("restart");
    let mut first = ab_fake();
    first.panic_job = Some("b".into());
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = env.run(AB, &mut first);
    }));
    assert!(crashed.is_err(), "the fake must have panicked");
    let text = std::fs::read_to_string(env.run_dir().join(STATE_FILE)).unwrap();
    let st: JobRunState = serde_json::from_str(&text).unwrap();
    assert_eq!(st.states["a"], JobState::Succeeded);
    assert_eq!(st.states["b"], JobState::Admitted { attempt: 1 });

    let mut second = ab_fake();
    let r = report(env.run(AB, &mut second));
    assert!(r.conclusion.is_success(), "{}", r.outcome);
    assert_eq!(second.jobs_run(), ["b"], "a must not run again");
    assert_eq!(second.calls[0].1, 2, "b reruns as attempt 2");
    assert_eq!(second.seen.get("b").map(String::as_str), Some("payload"));
}

#[test]
fn a_failed_job_cancels_its_dependents_but_cleanup_still_runs() {
    let env = Env::new("failure");
    let mut fake = Fake::default();
    fake.fail_steps.insert("a1".into());
    let r = report(env.run(FAILING, &mut fake));
    assert!(!r.conclusion.is_success());
    assert_eq!(fake.jobs_run(), ["a", "clean"]);
    assert!(
        !fake.step_ids.contains(&"a2".to_string()),
        "steps stop at the first failure"
    );
    let text = std::fs::read_to_string(env.run_dir().join(STATE_FILE)).unwrap();
    let st: JobRunState = serde_json::from_str(&text).unwrap();
    assert_eq!(st.states["b"], JobState::Blocked { by: "a".into() });
    assert!(!st.attempts.contains_key("b"), "b was never admitted");
    assert_eq!(r.outcome["result"], "Failure");
}

#[test]
fn only_a_versioned_scheduled_job_workflow_passes_the_gate() {
    let env = Env::new("gate");
    let mut fake = Fake::default();
    let legacy = "ci:\n  workflow:\n    - name: build\n      run: cargo build\n";
    let plain = "id: s\nrun: echo hi\n";
    let unversioned = "mode: scheduled\njobs:\n  a:\n    steps:\n      - {id: a, run: x}\n";
    for text in [legacy, plain, unversioned] {
        let err = env.run(text, &mut fake).unwrap_err();
        assert!(err.contains("not a job workflow"), "{err}");
    }
    assert!(fake.calls.is_empty());
    assert!(!env.run_dir().exists(), "a refusal leaves no run directory");
}

// ---- golden capture (design step 13) ----
// One fixed job workflow, sha, and clock, run through a fake executor. The
// outcome JSON and the job evidence are compared to a fixture captured before
// the driver became a fan-out host.

const GOLDEN_WF: &str = r#"
format_version: 1
mode: scheduled
name: gold
jobs:
  a:
    outputs: [out.txt]
    steps:
      - {id: a1, run: echo a}
      - {id: a2, run: echo a2}
  b:
    needs: [a]
    inputs:
      - {name: out.txt, from: a}
    steps:
      - {id: b1, run: echo b}
  c:
    needs: [a]
    steps:
      - {id: c1, run: echo c}
  d:
    needs: [b, c]
    steps:
      - {id: d1, run: echo d}
  clean:
    needs: [d]
    if: always()
    steps:
      - {id: z1, run: echo z}
"#;

/// A receipt's attempt and execution ids are fresh uuids and its signature
/// covers them.
fn redact(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if k == "attempt_id"
                    || k == "signature"
                    || (k == "execution_id" && x != "run-1")
                {
                    *x = serde_json::json!("<redacted>");
                } else {
                    redact(x);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(redact),
        _ => {}
    }
}

fn golden_json(passing: bool) -> serde_json::Value {
    let env = Env::new(if passing { "golden-ok" } else { "golden-red" });
    let mut fake = Fake::default();
    fake.writes
        .insert("a".into(), ("out.txt".into(), "payload".into()));
    if !passing {
        fake.fail_steps.insert("c1".into());
    }
    let work = env.root.join("work");
    let slots = env.root.join("slots");
    let cache = env.root.join("cache");
    let run_dir = env.root.join("job-runs").join("run-1");
    let req = JobWorkflowRequest {
        repo: &env.repo,
        sha: &env.sha,
        workflow: "wf.yaml",
        text: GOLDEN_WF,
        workflow_hash: "wfhash",
        image: None,
        flowd_socket: Path::new(""),
        project: "",
        cache_root: &cache,
        work_root: &work,
        slot_dir: &slots,
        slots: 2,
        run_dir: &run_dir,
        now: 100,
    };
    let r = report(run_job_workflow_with(&req, &mut fake));
    let (graph, state) = load_run_state(&req).unwrap();
    let key = forge_core::receipt_key::ReceiptKey::from_seed(&[7u8; 32], "rk-golden", "node")
        .unwrap();
    let store = env.root.join("proj.plan");
    forge_core::plan::bootstrap(&store).unwrap();
    forge_core::executor_trust::trust_executor(
        &store,
        "proj",
        forge_flowd_protocol::TrustedExecutor {
            key_id: key.key_id().to_string(),
            public_key: key.public_key_hex(),
            allowed_profiles: Vec::new(),
        },
        &forge_core::node::Signer::default(),
    )
    .unwrap();
    // The evidence names a fixed commit: the scratch repo's own differs per run.
    let run = crate::job_evidence_producer::FinishedRun {
        sha: "c0ffee0000000000000000000000000000000001",
        workflow_hash: req.workflow_hash,
        execution_id: "run-1",
        started_at: 100,
        finished_at: 150,
    };
    let evidence =
        crate::job_evidence_producer::job_evidence_for_run(&store, Some(&key), &run, &graph, &state)
            .expect("evidence is owed");
    let mut evidence = serde_json::to_value(&evidence).unwrap();
    redact(&mut evidence);
    let json = serde_json::json!({
        "conclusion_success": r.conclusion.is_success(),
        "exit_code": r.exit_code,
        "outcome": r.outcome,
        "evidence": evidence,
    });
    // The scratch root and the commit differ per run: name them.
    let text = json
        .to_string()
        .replace(env.root.to_str().unwrap(), "<root>")
        .replace(&env.sha, "<sha>");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn golden_capture() {
    let got = serde_json::json!({ "green": golden_json(true), "red": golden_json(false) });
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/job_run_golden.json");
    if std::env::var("JOB_RUN_GOLDEN_WRITE").is_ok() {
        std::fs::write(&path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
    }
    let want: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(got, want);
}
