//! `workctl flow run <file> --once --log <path> --vendor <id>` against the real
//! binary, with a vendor scripted in sh that appends to counter files. No
//! Docker, no flowd, no network.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const TWO_STEPS: &str = "name: twostep
steps:
  - id: one
    prompt: \"step one\"
    default: two
  - id: two
    prompt: \"step two\"
";

struct Fixture {
    root: PathBuf,
    db: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn workctl() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
}

impl Fixture {
    /// A plan store with one registered vendor, `agent`, scripted in sh.
    fn new(name: &str) -> Self {
        let root = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("flow-run-once-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fx = Fixture {
            db: root.join("plan.store"),
            root,
        };
        // `$1` is the prompt. Step one and the failing prompt answer at once.
        // Step two sleeps, once, until `go` exists, so a test can kill the
        // command while it waits on the vendor.
        let script = format!(
            "#!/bin/sh
case \"$1\" in
  *one*) echo one >> {d}/one.count; echo \"reply one\" ;;
  *two*)
    echo two >> {d}/two.count
    if [ ! -f {d}/go ]; then
      echo $$ > {d}/pid
      touch {d}/two.started
      exec sleep 120
    fi
    echo \"reply two\" ;;
  *fail*) echo fail >> {d}/fail.count; echo boom >&2; exit 3 ;;
  *) echo \"reply\" ;;
esac
",
            d = fx.root.display()
        );
        let path = fx.root.join("agent.sh");
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = fx.workctl(&[
            "vendor",
            "register",
            "agent",
            "--binary",
            path.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "arg",
            "--output",
            "text",
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        fx
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(workctl());
        command.arg("--db").arg(&self.db).args(args);
        command
    }

    fn workctl(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn run_args<'a>(&self, flow: &'a Path, log: &'a Path) -> Vec<String> {
        [
            "flow",
            "run",
            flow.to_str().unwrap(),
            "--once",
            "--log",
            log.to_str().unwrap(),
            "--vendor",
            "agent",
        ]
        .map(String::from)
        .to_vec()
    }

    fn run_once(&self, flow: &Path, log: &Path) -> Output {
        let args = self.run_args(flow, log);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.workctl(&args)
    }

    fn count(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root.join(format!("{name}.count")))
            .map_or(0, |text| text.lines().count())
    }
}

/// Every file under `path` with its bytes, in path order. The plan store is a
/// folder of files.
fn snapshot(path: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(next) = pending.pop() {
        if next.is_dir() {
            for entry in std::fs::read_dir(&next).unwrap() {
                pending.push(entry.unwrap().path());
            }
        } else {
            found.push((next.clone(), std::fs::read(&next).unwrap()));
        }
    }
    found.sort();
    found
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn finished_events(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter(|line| line.contains("\"event\":\"step_finished\""))
        .count()
}

#[test]
fn a_two_step_flow_runs_once_per_step_and_logs_one_finished_event_per_step() {
    let fx = Fixture::new("happy");
    let flow = fx.file("two.yaml", TWO_STEPS);
    let log = fx.root.join("events.jsonl");
    // The setup above wrote the store. From here its bytes must not move.
    let store_before = snapshot(&fx.db);
    assert!(!store_before.is_empty());
    fx.file("go", "");

    let out = fx.run_once(&flow, &log);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(fx.count("one"), 1);
    assert_eq!(fx.count("two"), 1);
    assert_eq!(finished_events(&log), 2);

    assert_eq!(snapshot(&fx.db), store_before, "the plan store changed");
    let listed = fx.workctl(&["flow", "list"]);
    assert!(
        !String::from_utf8_lossy(&listed.stdout).contains("twostep"),
        "flow list shows the flow"
    );

    // A second run over the same log has nothing left to run.
    let again = fx.run_once(&flow, &log);
    assert_eq!(again.status.code(), Some(0), "{}", stderr_of(&again));
    assert_eq!((fx.count("one"), fx.count("two")), (1, 1));
}

#[test]
fn a_vendor_that_exits_non_zero_makes_the_command_exit_1() {
    let fx = Fixture::new("fail");
    let flow = fx.file(
        "fail.yaml",
        "name: f\nsteps:\n  - id: only\n    prompt: \"please fail\"\n",
    );
    let out = fx.run_once(&flow, &fx.root.join("events.jsonl"));
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    assert_eq!(fx.count("fail"), 1);
}

#[test]
fn a_wait_step_is_refused_with_exit_6_by_name_and_the_vendor_never_runs() {
    let fx = Fixture::new("wait");
    let flow = fx.file(
        "wait.yaml",
        "name: w\nsteps:\n  - id: first\n    prompt: \"step one\"\n    default: gate\n  - id: gate\n    wait: ci\n    timeout-minutes: 1\n",
    );
    let log = fx.root.join("events.jsonl");
    let out = fx.run_once(&flow, &log);
    assert_eq!(out.status.code(), Some(6), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("gate"), "{}", stderr_of(&out));
    assert_eq!(fx.count("one"), 0);
    assert!(!log.exists(), "a refused run wrote the log");
}

/// Run to step two, kill the command while the vendor sleeps, then run again.
/// `same_log` false is the defeat run: a fresh log forgets step one.
fn kill_then_run_again(fx: &Fixture, same_log: bool) -> Output {
    let flow = fx.file("two.yaml", TWO_STEPS);
    let log = fx.root.join("events.jsonl");
    let mut child = fx
        .command(
            &fx.run_args(&flow, &log)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = fx.root.join("two.started");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(Instant::now() < deadline, "step two never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // The vendor script outlives its parent. Stop it by the pid it wrote.
    let pid = std::fs::read_to_string(fx.root.join("pid")).unwrap();
    let status = Command::new("kill")
        .args(["-9", pid.trim()])
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::write(fx.root.join("go"), "").unwrap();

    let second = if same_log {
        log
    } else {
        fx.root.join("fresh.jsonl")
    };
    fx.run_once(&flow, &second)
}

#[test]
fn a_command_killed_during_step_two_resumes_without_running_step_one_again() {
    let fx = Fixture::new("kill");
    let out = kill_then_run_again(&fx, true);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(fx.count("one"), 1);
    assert_eq!(fx.count("two"), 2, "step two had no reply, so it ran again");
}

#[test]
fn defeat_run_a_fresh_log_runs_step_one_a_second_time() {
    let fx = Fixture::new("kill-fresh");
    let out = kill_then_run_again(&fx, false);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(fx.count("one"), 2);
}

#[test]
fn an_edited_flow_file_over_the_same_log_is_refused_with_exit_6_and_runs_no_step() {
    let fx = Fixture::new("edited");
    let flow = fx.file("two.yaml", TWO_STEPS);
    let log = fx.root.join("events.jsonl");
    fx.file("go", "");
    assert_eq!(fx.run_once(&flow, &log).status.code(), Some(0));
    let log_before = std::fs::read(&log).unwrap();

    fx.file(
        "two.yaml",
        &TWO_STEPS.replace("step two", "step two, edited"),
    );
    let out = fx.run_once(&flow, &log);
    assert_eq!(out.status.code(), Some(6), "{}", stderr_of(&out));
    assert_eq!((fx.count("one"), fx.count("two")), (1, 1));
    assert_eq!(std::fs::read(&log).unwrap(), log_before);
}
