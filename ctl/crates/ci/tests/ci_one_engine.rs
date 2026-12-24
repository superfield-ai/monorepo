//! CI runs on the one engine (`control-flow-design.md`, step 13, R3, R4, R10).
//!
//! * Every step a job workflow runs is one `run` command and one reply in
//!   `events.jsonl`, and the log folded through `reduce` gives the job states
//!   and attempt numbers the run reported.
//! * `forge-ci` has no engine of its own: no `job_driver` module, no
//!   `ci_exec_workflow`, and no call to the scheduler's `admit` or `report`.
//!
//! The defeat run for the first test: replace the driver call in
//! `forge_flow::run_jobs` with a direct call of the port. The log then holds
//! no command and no reply for the step, and the first test fails.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_ci::exec::{CiExecResult, RunCost};
use forge_ci::fan_out_host::{
    run_job_workflow_with, JobWorkflowRequest, StepContext, StepRunPort, EVENT_LOG,
};
use forge_flow::event_log::Entry;
use forge_flow::reduce::{Command, Event};
use forge_flow::{replay_jobs, FileLog, LogStore, PortCall, PortReply};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const WF: &str = r#"
format_version: 1
mode: scheduled
name: one-engine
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

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
    sha: String,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = std::env::temp_dir().join(format!(
            "forge-ci-one-engine-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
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
        Scratch { root, repo, sha }
    }

    fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    fn run(&self, port: &mut dyn StepRunPort) -> serde_json::Value {
        let work = self.root.join("work");
        let slots = self.root.join("slots");
        let cache = self.root.join("cache");
        let run_dir = self.run_dir();
        let req = JobWorkflowRequest {
            repo: &self.repo,
            sha: &self.sha,
            workflow: "wf.yaml",
            text: WF,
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
        match run_job_workflow_with(&req, port).unwrap() {
            CiExecResult::Ran(report) => report.outcome,
            CiExecResult::Busy { total } => panic!("busy {total}"),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Runs every step, writes the artifact the workflow declares, and fails the
/// steps it is told to.
#[derive(Default)]
struct Fake {
    /// (job, attempt, step), one per step the port was asked to run.
    asked: Vec<Asked>,
    fail: Vec<&'static str>,
}

impl StepRunPort for Fake {
    fn run(&mut self, ctx: &StepContext<'_>, call: &PortCall<'_>) -> (PortReply, RunCost) {
        self.asked
            .push((ctx.job.to_string(), ctx.attempt, call.step.id.clone()));
        if ctx.job == "a" {
            std::fs::write(ctx.dir.join("out.txt"), "payload").unwrap();
        }
        let reply = if self.fail.contains(&call.step.id.as_str()) {
            PortReply::Failed {
                reason: "boom".into(),
            }
        } else {
            PortReply::Finished {
                reply: String::new(),
                spend: Default::default(),
                node: None,
            }
        };
        (reply, RunCost::default())
    }
}

/// The identity the host gives a run in its log.
fn identity(scratch: &Scratch) -> String {
    format!("{}:hash1", scratch.sha)
}

/// A job, its attempt, and a step.
type Asked = (String, u32, String);

/// For every `run_step` command in the log, the reply events recorded under
/// the same key. Returns (job, attempt, step) of each command, and the
/// replies per key.
fn commands_and_replies(scratch: &Scratch) -> (Vec<Asked>, BTreeMap<String, usize>) {
    let records = FileLog::new(scratch.run_dir().join(EVENT_LOG))
        .replay()
        .unwrap();
    let id = identity(scratch);
    let job_of = |exec_id: &str| {
        forge_flow::fan_out::parse_section_id(&id, exec_id).expect("a section of this run")
    };
    let mut commands = Vec::new();
    let mut replies: BTreeMap<String, usize> = BTreeMap::new();
    for record in &records {
        match &record.entry {
            Entry::Command(Command::RunStep { key }) => {
                let (job, attempt) = job_of(&key.exec_id);
                commands.push((job, attempt, key.step_id.clone()));
            }
            Entry::Event(Event::StepFinished { key, .. }) => {
                let (job, attempt) = job_of(&key.exec_id);
                *replies
                    .entry(format!("{job}#{attempt}/{}", key.step_id))
                    .or_default() += 1;
            }
            _ => {}
        }
    }
    (commands, replies)
}

fn non_synthetic(all: &[Asked]) -> Vec<Asked> {
    all.iter()
        .filter(|(_, _, step)| !forge_flow::fan_out::is_synthetic(step))
        .cloned()
        .collect()
}

fn check_the_log_is_the_run(passing: bool) {
    let scratch = Scratch::new(if passing { "green" } else { "red" });
    let mut fake = Fake::default();
    if !passing {
        fake.fail.push("c1");
    }
    let outcome = scratch.run(&mut fake);

    // One command and one reply per executed step: the two lists are the same
    // list, and each key was answered exactly once.
    let (commands, replies) = commands_and_replies(&scratch);
    assert!(!commands.is_empty(), "the log holds the run's commands");
    for (job, attempt, step) in &commands {
        assert_eq!(
            replies.get(&format!("{job}#{attempt}/{step}")),
            Some(&1),
            "step {step} of {job}#{attempt} has one command and one reply"
        );
    }
    assert_eq!(
        commands.len(),
        replies.values().sum::<usize>(),
        "no reply without a command"
    );
    // Every step the port was asked to run is in the log, and nothing else is.
    assert_eq!(non_synthetic(&commands), fake.asked);

    // Folded through reduce, the log gives the job states and attempt numbers
    // the run reported.
    let text = std::fs::read_to_string(scratch.run_dir().join(EVENT_LOG)).unwrap();
    assert!(text.lines().count() > commands.len(), "events and commands");
    let graph = forge_flow::parse_job_workflow(WF, "wf.yaml").unwrap();
    let records = FileLog::new(scratch.run_dir().join(EVENT_LOG))
        .replay()
        .unwrap();
    let (sched, _) = replay_jobs(graph, &identity(&scratch), &records).unwrap();
    let jobs = outcome["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 5);
    for job in jobs {
        let id = job["job"].as_str().unwrap();
        let state = format!("{:?}", sched.job_state(id).unwrap());
        assert_eq!(job["state"], state.as_str(), "state of {id}");
        let attempt = sched.state().attempts.get(id).copied().unwrap_or(0);
        assert_eq!(job["attempt"], attempt, "attempt of {id}");
    }
    assert_eq!(outcome["success"], passing);
}

#[test]
fn the_log_has_one_command_and_one_reply_per_step_and_folds_to_the_reported_states() {
    check_the_log_is_the_run(true);
    check_the_log_is_the_run(false);
}

#[test]
fn a_resumed_run_keeps_the_first_attempt_in_the_log() {
    let scratch = Scratch::new("resume");
    let mut first = Fake::default();
    let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        struct Crash(Fake);
        impl StepRunPort for Crash {
            fn run(&mut self, ctx: &StepContext<'_>, call: &PortCall<'_>) -> (PortReply, RunCost) {
                if ctx.job == "c" {
                    panic!("simulated crash");
                }
                self.0.run(ctx, call)
            }
        }
        let _ = scratch.run(&mut Crash(std::mem::take(&mut first)));
    }));
    assert!(crash.is_err());
    let mut second = Fake::default();
    let outcome = scratch.run(&mut second);
    assert_eq!(outcome["success"], true);
    let c = outcome["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job"] == "c")
        .unwrap();
    assert_eq!(c["attempt"], 2, "the in-flight job reruns as attempt two");
    assert!(
        second
            .asked
            .iter()
            .all(|(job, _, _)| job != "a" && job != "b"),
        "finished jobs are not run again: {:?}",
        second.asked
    );
    // Both attempts of c are in the one log.
    let (commands, _) = commands_and_replies(&scratch);
    let attempts: Vec<u32> = commands
        .iter()
        .filter(|(job, _, step)| job == "c" && step == "__enter")
        .map(|(_, attempt, _)| *attempt)
        .collect();
    assert_eq!(attempts, [1, 2]);
}

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// The source with its comment lines taken out, so a doc may name what the
/// code must not call.
fn code_of(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn forge_ci_has_no_engine_of_its_own() {
    let ci_src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
    let workflow_src =
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../workflow/src");
    assert!(
        !ci_src.join("job_driver.rs").exists(),
        "forge_ci has no job_driver module"
    );
    let mut files = Vec::new();
    rust_files(&ci_src, &mut files);
    rust_files(&workflow_src, &mut files);
    assert!(files.len() > 20, "the scan reads the sources");
    let lib = code_of(&ci_src.join("lib.rs"));
    assert!(!lib.contains("mod job_driver"), "no job_driver module");
    let mut seen = Vec::new();
    for file in &files {
        let code = code_of(file);
        for banned in [
            "fn ci_exec_workflow",
            "ci_exec_workflow(",
            "JobScheduler::admit",
            "JobScheduler::report",
            "sched.admit(",
            "sched.report(",
            "scheduler.admit(",
            "scheduler.report(",
        ] {
            if code.contains(banned) {
                seen.push(format!("{} holds `{banned}`", file.display()));
            }
        }
        // The scheduler is the engine's. Nothing here names it.
        if code.contains("JobScheduler") {
            seen.push(format!("{} names JobScheduler", file.display()));
        }
    }
    assert!(seen.is_empty(), "{}", seen.join("\n"));
}
