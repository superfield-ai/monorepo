//! `ci-scheduled-and-tag-triggered-runs`: the scheduler against real git
//! repositories and a scripted runner, on an injected clock.

use super::*;
use std::sync::Mutex;

/// Runs nothing: answers by command, and remembers what it was asked.
#[derive(Default)]
struct Scripted {
    seen: Mutex<Vec<Job>>,
}

impl Runner for Scripted {
    fn run(&self, job: &Job) -> RunResult {
        self.seen.lock().unwrap().push(job.clone());
        let broken = job.profile.command.contains("false");
        RunResult {
            outcome: if broken {
                Outcome::Failed
            } else {
                Outcome::Passed
            },
            exit_code: Some(if broken { 1 } else { 0 }),
            output: format!("ran {}\n", job.profile.command),
            detail: String::new(),
        }
    }
}

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    log_root: PathBuf,
}

impl Fixture {
    fn new(profiles: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "--quiet", "-b", "main"]);
        let f = Fixture {
            log_root: tmp.path().join("log"),
            repo,
            _tmp: tmp,
        };
        f.commit(profiles);
        watch(
            &f.log_root,
            WatchedProject {
                project: "proj".into(),
                repo: f.repo.display().to_string(),
                trunk: "main".into(),
                uid: 1000,
            },
        )
        .unwrap();
        f
    }

    fn commit(&self, profiles: &str) -> String {
        std::fs::write(
            self.repo.join(".forgectl.yaml"),
            format!("ci:\n  command: full\n  profiles:\n{profiles}"),
        )
        .unwrap();
        sh(&self.repo, &["add", "."]);
        sh(
            &self.repo,
            &["commit", "--quiet", "--allow-empty", "-m", "c"],
        );
        sh(&self.repo, &["rev-parse", "HEAD"])
    }

    /// Tick at `minute` and run what it returns, as the scheduler thread does.
    fn tick_and_run(&self, minute: u64, runner: &Scripted) -> Vec<TriggeredRunLine> {
        tick(&self.log_root, minute)
            .iter()
            .map(|job| execute(&self.log_root, runner, job))
            .collect()
    }
}

const EVERY_MINUTE: &str =
    "    - name: nightly\n      schedule: 'every 1m'\n      command: 'ci/evals.sh'\n      secrets: ['EVAL_KEY']\n";

#[test]
fn a_profile_every_minute_runs_three_times_in_three_minutes_and_each_run_is_recorded() {
    let f = Fixture::new(EVERY_MINUTE);
    let runner = Scripted::default();
    let start = 29_000_000;
    // First sight starts the clock; nothing is back-filled.
    assert!(f.tick_and_run(start, &runner).is_empty());
    // Several ticks inside one minute fire it once.
    let mut fired = Vec::new();
    for minute in [start + 1, start + 1, start + 2, start + 3, start + 3] {
        fired.extend(f.tick_and_run(minute, &runner));
    }
    assert_eq!(fired.len(), 3, "{fired:?}");
    let recorded = runs_for(&f.log_root, "proj");
    assert_eq!(recorded.len(), 3);
    for (line, minute) in recorded.iter().zip(start + 1..) {
        assert_eq!(line.outcome, "passed");
        assert_eq!(line.due_minute, Some(minute));
        assert_eq!(line.trigger, "schedule every 1m");
        assert_eq!(line.exit_code, Some(0));
        let log = std::fs::read_to_string(&line.log).unwrap();
        assert_eq!(log, "ran ci/evals.sh\n");
    }
    assert_eq!(watched_schedule_count(&f.log_root), 1);
    assert!(keeps_alive(), "a watched schedule keeps flowd up");
}

#[test]
fn removing_the_schedule_stops_every_run() {
    let f = Fixture::new(EVERY_MINUTE);
    let runner = Scripted::default();
    let start = 29_000_000;
    f.tick_and_run(start, &runner);
    assert_eq!(f.tick_and_run(start + 1, &runner).len(), 1);
    f.commit("    - name: docs\n      when_only: ['docs/**']\n      command: light\n");
    for minute in start + 2..start + 6 {
        assert!(f.tick_and_run(minute, &runner).is_empty());
    }
    assert_eq!(watched_schedule_count(&f.log_root), 0);
    assert_eq!(runs_for(&f.log_root, "proj").len(), 1);
}

#[test]
fn a_broken_command_is_recorded_as_a_failed_run() {
    let f =
        Fixture::new("    - name: nightly\n      schedule: 'every 1m'\n      command: 'false'\n");
    let runner = Scripted::default();
    f.tick_and_run(29_000_000, &runner);
    let fired = f.tick_and_run(29_000_001, &runner);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].outcome, "failed");
    assert!(fired[0].needs_attention());
    assert_eq!(runs_for(&f.log_root, "proj")[0].exit_code, Some(1));
}

#[test]
fn a_due_minute_flowd_slept_through_is_recorded_as_missed_and_not_run_late() {
    let f = Fixture::new("    - name: nightly\n      schedule: 'every 5m'\n      command: evals\n");
    let runner = Scripted::default();
    let start = 29_000_000; // a multiple of 5
    f.tick_and_run(start, &runner);
    // Down from start until start+12: 5 and 10 were due and passed.
    let fired = f.tick_and_run(start + 13, &runner);
    assert!(fired.is_empty(), "{fired:?}");
    let missed = runs_for(&f.log_root, "proj");
    assert_eq!(missed.len(), 1);
    assert_eq!(missed[0].outcome, "missed");
    assert_eq!(missed[0].due_minute, Some(start + 10));
    assert!(
        missed[0].detail.starts_with("2 scheduled run(s)"),
        "{}",
        missed[0].detail
    );
    // The next slot runs on time again.
    assert_eq!(f.tick_and_run(start + 15, &runner).len(), 1);
}

#[test]
fn a_pushed_matching_tag_runs_the_tag_profile_once() {
    let f = Fixture::new(
        "    - name: publish\n      on_tag: 'v*'\n      command: publish\n    - name: other\n      on_tag: 'evals/*'\n      command: other\n",
    );
    let runner = Scripted::default();
    let sha = sh(&f.repo, &["rev-parse", "HEAD"]);
    let repo = f.repo.display().to_string();
    queue_tag(&f.log_root, "proj", &repo, 1000, "v0.6.0", &sha);
    // The same push reported twice is still one run.
    queue_tag(&f.log_root, "proj", &repo, 1000, "v0.6.0", &sha);
    let fired = f.tick_and_run(29_000_000, &runner);
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0].profile, "publish");
    assert_eq!(fired[0].trigger, "tag v0.6.0");
    assert_eq!(fired[0].sha, sha);
    assert!(f.tick_and_run(29_000_001, &runner).is_empty());
    // A tag no profile matches runs nothing.
    queue_tag(&f.log_root, "proj", &repo, 1000, "release-1", &sha);
    assert!(f.tick_and_run(29_000_002, &runner).is_empty());
}

#[test]
fn a_triggered_run_asks_for_its_secrets_by_name_and_forwards_no_environment() {
    let f = Fixture::new(EVERY_MINUTE);
    f.tick_and_run(29_000_000, &Scripted::default());
    let job = tick(&f.log_root, 29_000_001).remove(0);
    let request = step_request(
        &job,
        forge_core::SandboxConfig {
            image: "img".into(),
            ..Default::default()
        },
        Path::new("/w"),
        Path::new("/c"),
    );
    assert_eq!(request.secrets, vec!["EVAL_KEY".to_string()]);
    assert!(request.env.is_empty(), "{:?}", request.env);
    assert!(request.sandbox.unwrap().env.is_empty());
    assert_eq!(request.commands, vec!["ci/evals.sh".to_string()]);
    assert_eq!(request.project, "proj");
    assert_eq!(request.sha.len(), 40);
}

#[test]
fn watching_refuses_a_path_that_is_not_a_repository() {
    let tmp = tempfile::tempdir().unwrap();
    for repo in ["relative/path", tmp.path().to_str().unwrap()] {
        let err = watch(
            tmp.path(),
            WatchedProject {
                project: "p".into(),
                repo: repo.into(),
                trunk: "main".into(),
                uid: 1,
            },
        )
        .unwrap_err();
        assert!(
            err.contains("not an absolute path to a git repository"),
            "{err}"
        );
    }
}
