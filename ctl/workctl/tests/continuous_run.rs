//! `workctl run`'s SIGTERM handling, end to end against the real binary.
//!
//! `run_continuous`'s own unit tests (`workctl/src/tests/continuous.rs`)
//! drive the state machine directly with an injected `AtomicBool` rather
//! than a real signal, deliberately: `install_sigterm_handler` installs a
//! process-wide `signal(2)` handler, and doing that from inside a unit test
//! would affect every other test in the same binary running in parallel —
//! the identical ambient-global trap `caller_identity`'s doc comment
//! already warns about for `$FORGECTL_AGENT`. A real SIGTERM against a real
//! signal handler needs a real, separate process, so this file spawns the
//! actual `workctl` binary and sends it one.
//!
//! No Docker and no live model needed — `--forge` points at the real,
//! locally-built `forgectl`, and the vendor is `echo` — so unlike
//! `e2e_opencode.rs` this runs in plain `cargo test --workspace`.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it — it sits beside this test binary in the target directory, the same
/// lookup `standalone.rs`/`merge_contract.rs` already use.
fn forgectl() -> PathBuf {
    let mut path = std::path::PathBuf::from(env!("CARGO_BIN_EXE_workctl"));
    path.set_file_name(format!("forgectl{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = {
            sweep_dead_scratch_dirs_1823eb05();
            std::env::temp_dir()
        }
        .join(format!(
            "workctl-continuous-run-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create scratch root");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let fx = Fixture {
            root: root.clone(),
            repo,
            db: root.join("repo.plan"),
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh("echo '# fixture' > README.md && git add -A && git commit -qm init");
        fx
    }

    fn sh(&self, script: &str) {
        let out = Command::new("sh")
            .args(["-c", script])
            .current_dir(&self.repo)
            .output()
            .expect("run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn workctl_setup(&self, args: &[&str]) {
        let out = Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("the workctl binary must be runnable");
        assert!(
            out.status.success(),
            "workctl {:?} failed during setup:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A working vendor (`echo`, always present) and a one-step flow —
    /// everything `run` needs before it ever looks at whether there is
    /// anything ready.
    fn register_vendor_and_flow(&self) {
        self.workctl_setup(&[
            "vendor",
            "register",
            "echo",
            "--binary",
            "echo",
            "--args={prompt}",
            "--prompt-via",
            "arg",
            "--output",
            "text",
        ]);
        let flow = self.root.join("noop.yaml");
        std::fs::write(
            &flow,
            "name: noop\nsteps:\n  - id: only\n    prompt: \"hi\"\n    expect: text\n    output: report\n",
        )
        .expect("write flow yaml");
        self.workctl_setup(&["flow", "register", "noop", "--file", flow.to_str().unwrap()]);
    }

    /// Whether the plan store holds any claim at all — the store starts
    /// with zero features in these tests (see their own doc comments), so
    /// this is a real assertion (something could have been invented and
    /// claimed) rather than trivially true.
    fn nothing_is_claimed(&self) -> bool {
        let db = forge_core::Database::load(&self.db).expect("load plan store");
        db.features.values().all(|f| f.claimed_by.is_none())
    }

    fn pid_file(&self) -> PathBuf {
        let mut name = self.db.as_os_str().to_os_string();
        name.push(".supervisor.pid");
        PathBuf::from(name)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Spawn `workctl run`, piping its output so it can be inspected after the
/// child exits rather than interleaving with the test harness's own.
fn spawn_run(fx: &Fixture, extra_args: &[&str]) -> Child {
    let mut cmd = Command::new(workctl());
    cmd.arg("--db")
        .arg(&fx.db)
        .arg("run")
        .args([
            "--vendor",
            "echo",
            "--flow",
            "noop",
            "--forge",
            forgectl().to_str().unwrap(),
            // Short so the test doesn't have to wait long to be sure the
            // process is genuinely idle/WAIT-ing rather than still starting
            // up when the signal arrives.
            "--idle-timeout",
            "1",
        ])
        .args(extra_args)
        .current_dir(&fx.repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn().expect("workctl run must be spawnable")
}

fn send_sigterm(pid: u32) {
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill must be runnable");
    assert!(status.success(), "sending SIGTERM to {} failed", pid);
}

/// Wait for `child` to exit, force-killing it and failing the test rather
/// than hanging the suite if it does not within `deadline` — a stuck
/// signal handler here would otherwise block `cargo test` indefinitely.
fn wait_for_exit(mut child: Child, deadline: Duration) -> std::process::Output {
    let started = Instant::now();
    loop {
        if let Some(_status) = child.try_wait().expect("poll child") {
            break;
        }
        if started.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "workctl run did not exit within {:?} of SIGTERM — signal handling is broken",
                deadline
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect output")
}

#[test]
fn sigterm_while_idle_shuts_down_cleanly_with_no_orphaned_claim() {
    // Zero features: the plan store exists, but nothing in it is ever
    // selectable, so the run is genuinely idle (WAIT) for its entire life —
    // exactly the state SIGTERM most needs to interrupt cleanly, and the
    // one this test's timing assertion below depends on.
    let fx = Fixture::new("sigterm-idle");
    fx.register_vendor_and_flow();

    let child = spawn_run(&fx, &[]);
    let pid = child.id();

    // Give it a moment to actually start and reach the idle WAIT loop —
    // generous relative to the process's own startup cost, not load-bearing
    // beyond that: `--idle-timeout 1` means it will have logged "no ready
    // work" and be sleeping well within this window on any sane machine.
    std::thread::sleep(Duration::from_millis(400));

    assert!(
        fx.pid_file().exists(),
        "the supervisor should have written its PID file by now"
    );

    let started = Instant::now();
    send_sigterm(pid);
    let out = wait_for_exit(child, Duration::from_secs(5));
    let shutdown_took = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    assert!(
        out.status.success(),
        "a clean SIGTERM shutdown with nothing having gone wrong should exit 0;\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    assert!(
        stdout.contains("no ready work"),
        "the fixture's feature must never have been selectable, so the loop should have been \
         genuinely idle:\n{}",
        stdout
    );
    assert!(
        stdout.contains("shutting down"),
        "the SIGTERM must have been noticed and reported, not just silently killed:\n{}",
        stdout
    );
    assert!(
        shutdown_took < Duration::from_secs(2),
        "shutdown must be prompt (bounded by the 100ms poll interval, not the 1s idle-timeout \
         or any longer wait): took {:?}",
        shutdown_took
    );
    assert!(
        !fx.pid_file().exists(),
        "a clean shutdown must remove its own PID file"
    );
    assert!(
        fx.nothing_is_claimed(),
        "SIGTERM must not have left anything claimed on the way out"
    );
}

#[test]
fn supervisor_stop_delivers_the_same_sigterm() {
    let fx = Fixture::new("sigterm-via-stop");
    fx.register_vendor_and_flow();

    let child = spawn_run(&fx, &[]);
    std::thread::sleep(Duration::from_millis(400));

    let stop = Command::new(workctl())
        .arg("--db")
        .arg(&fx.db)
        .args(["supervisor", "stop"])
        .current_dir(&fx.repo)
        .output()
        .expect("workctl supervisor stop must be runnable");
    // `supervisor stop` reports non-zero on a successful signal-and-stop —
    // pre-existing, unrelated to this feature — so the signal having
    // actually been sent is what this checks, not the exit code.
    assert!(
        String::from_utf8_lossy(&stop.stdout).contains("Sent SIGTERM to supervisor"),
        "stop should report that it signaled the supervisor;\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr)
    );

    let out = wait_for_exit(child, Duration::from_secs(5));
    assert!(
        out.status.success(),
        "the run this stop targeted must itself have shut down cleanly;\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !fx.pid_file().exists(),
        "the PID file should be gone once the run it named has exited"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1823eb05() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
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

/// `unattended-run-refuses-no-sandbox`: `workctl run` is the loop nobody
/// watches, so `--debug-no-sandbox` is refused by name before the loop writes its
/// PID file, selects, claims or starts anything.
#[test]
fn unattended_run_refuses_no_sandbox_by_name() {
    let fx = Fixture::new("refuses-no-sandbox");
    fx.register_vendor_and_flow();

    let mut cmd = Command::new(workctl());
    cmd.arg("--db")
        .arg(&fx.db)
        .arg("run")
        .args(["--vendor", "echo", "--flow", "noop", "--forge"])
        .arg(forgectl())
        .args([
            "--debug-no-sandbox",
            "--idle-timeout",
            "1",
            "--max-idle",
            "1",
        ])
        .env_remove("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX")
        .current_dir(&fx.repo);
    let out = cmd.output().expect("workctl run must be runnable");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    assert!(
        !out.status.success(),
        "an unattended run with --debug-no-sandbox must be refused;\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("workctl run refuses --debug-no-sandbox"),
        "the refusal must name the flag:\n{stderr}"
    );
    assert!(
        !stdout.contains("no ready work") && !fx.pid_file().exists(),
        "the loop must never have started:\n{stdout}"
    );
}

/// `workctl-debug-no-sandbox`: owner decision 22 October 2026. `--no-sandbox`
/// is retired on every command that had it, and only a hidden
/// `--debug-no-sandbox` remains, for debugging. Parsing stops at an unknown
/// argument before `--help` is reached, so `<flag> --help` exiting 0 proves
/// the flag parses and exiting non-zero proves it does not.
#[test]
fn the_retired_no_sandbox_flag_is_unknown_and_the_debug_flag_is_hidden() {
    for sub in ["work", "loop", "run"] {
        let retired = Command::new(workctl())
            .args([sub, "--no-sandbox", "--help"])
            .output()
            .expect("workctl must be runnable");
        let stderr = String::from_utf8_lossy(&retired.stderr).into_owned();
        assert!(
            !retired.status.success() && stderr.contains("unexpected argument '--no-sandbox'"),
            "`workctl {sub} --no-sandbox` must be refused as unknown:\n{stderr}"
        );
        assert!(
            !stderr.contains("debug-no-sandbox"),
            "the refusal must not suggest the hidden flag:\n{stderr}"
        );
        assert!(
            stderr.contains("workctl sandbox set"),
            "the refusal must name how to set a sandbox:\n{stderr}"
        );

        let debug = Command::new(workctl())
            .args([sub, "--debug-no-sandbox", "--help"])
            .output()
            .expect("workctl must be runnable");
        let help = String::from_utf8_lossy(&debug.stdout).into_owned();
        assert!(
            debug.status.success(),
            "`workctl {sub} --debug-no-sandbox` must parse:\n{}",
            String::from_utf8_lossy(&debug.stderr)
        );
        assert!(
            !help.contains("no-sandbox"),
            "`workctl {sub} --help` must not list a sandbox bypass:\n{help}"
        );
    }
}

/// The same unattended run with an agent sandbox configured starts: it
/// passes the guard, reaches the idle loop and exits on `--max-idle`.
#[test]
fn the_same_run_sandboxed_starts() {
    let fx = Fixture::new("sandboxed-starts");
    fx.register_vendor_and_flow();
    fx.workctl_setup(&["sandbox", "set", "--image", "agent:1"]);

    let child = spawn_run(&fx, &["--max-idle", "1"]);
    let out = wait_for_exit(child, Duration::from_secs(20));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    assert!(
        out.status.success(),
        "a sandboxed unattended run must start;\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("no ready work"),
        "the sandboxed run must have reached its loop:\n{stdout}"
    );
}
