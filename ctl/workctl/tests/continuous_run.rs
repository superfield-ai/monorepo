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

use std::path::{Path, PathBuf};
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

impl Fixture {
    /// An executable stand-in, waited on until the kernel will run it.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.root.join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");
        for _ in 0..200 {
            match Command::new(&path).arg("probe").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("{} must be runnable: {}", path.display(), e),
            }
        }
        panic!("{} never became runnable", path.display());
    }

    /// A forge that gives each feature a worktree directory of its own and
    /// has nothing else to say: every other call succeeds.
    fn worktree_forge(&self) -> PathBuf {
        let root = self.root.join("worktrees");
        self.script(
            "worktree-forge",
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n\
                 ensure-worktree) mkdir -p '{root}'/\"$2\"; exit 0 ;;\n\
                 find-worktree) echo \"$2: {root}/$2\" ;;\n\
                 *) exit 0 ;;\nesac\n",
                root = root.display()
            ),
        )
    }

    /// Register the vendor `name`, running `body` after `probe` is answered
    /// and the prompt on stdin is discarded.
    fn register_script_vendor(&self, name: &str, body: &str) {
        let script =
            format!("#!/bin/sh\nif [ \"$1\" = probe ]; then exit 0; fi\ncat >/dev/null\n{body}\n");
        let path = self.script(&format!("{name}-vendor"), &script);
        self.workctl_setup(&[
            "vendor",
            "register",
            name,
            "--binary",
            path.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
    }

    /// A feature ready to work, declaring `src/<id>.rs` and safe to run
    /// beside others.
    fn add_ready_feature(&self, id: &str) {
        let mut db = forge_core::Database::load(&self.db).unwrap_or_default();
        db.add_feature(forge_core::Feature {
            id: id.to_string(),
            problem: "a feature for a real-process test".to_string(),
            branch_name: format!("feature/{id}"),
            status: forge_core::FeatureStatus::Specced,
            archived_at: None,
            acceptance_criteria: vec!["works".to_string()],
            checklist: Vec::new(),
            test_plan: vec!["n/a".to_string()],
            agent_handoff: "n/a".to_string(),
            dependencies: Vec::new(),
            parallel_safe: true,
            parallel_group: None,
            kind: forge_core::FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: vec![format!("src/{id}.rs")],
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            review_verdict: forge_core::GateVerdict::None,
            review_head_sha: None,
            independent_review: None,
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
        });
        db.save(&self.db).expect("seed the ready feature");
    }

    fn claimed(&self, id: &str) -> Option<String> {
        forge_core::Database::load(&self.db)
            .expect("load plan store")
            .features[id]
            .claimed_by
            .clone()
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

/// `workctl run` with a real unconfined stand-in vendor (a debug build lets
/// `--debug-no-sandbox` through, `unattended-run-refuses-no-sandbox`).
fn spawn_unit_run(fx: &Fixture, vendor: &str, forge: &Path, extra_args: &[&str]) -> Child {
    use std::os::unix::process::CommandExt;
    Command::new(workctl())
        .process_group(0)
        .arg("--db")
        .arg(&fx.db)
        .arg("run")
        .args([
            "--vendor",
            vendor,
            "--flow",
            "noop",
            "--forge",
            forge.to_str().unwrap(),
            "--debug-no-sandbox",
            "--idle-timeout",
            "1",
            "--work-timeout",
            "30",
            "--max-stalls",
            "1",
        ])
        .args(extra_args)
        .env("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX", "1")
        .env_remove("CARGO_TARGET_DIR")
        .current_dir(&fx.repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("workctl run must be spawnable")
}

fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) {
    let started = Instant::now();
    while !cond() {
        assert!(
            started.elapsed() <= deadline,
            "condition not observed within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pid_alive(pid: u32) -> bool {
    // A zombie is dead for this purpose: its parent has only to reap it.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.rsplit(") ").next().unwrap_or("").starts_with('Z'))
        .unwrap_or(false)
}

/// The deepest overlap a log of `start` and `end` lines shows.
fn deepest_overlap(log: &Path) -> i32 {
    let (mut depth, mut deepest) = (0, 0);
    for line in std::fs::read_to_string(log).unwrap_or_default().lines() {
        depth += if line.starts_with("start") { 1 } else { -1 };
        deepest = deepest.max(depth);
    }
    deepest
}

/// A real `workctl run --workers 2` holds two agents at once, and a real
/// SIGTERM stops both of them and gives both claims back before the run
/// exits.
#[test]
fn sigterm_with_two_workers_running_stops_both_agents_and_releases_both_claims() {
    let fx = Fixture::new("workers-sigterm");
    fx.register_vendor_and_flow();
    let pids = fx.root.join("agents");
    std::fs::create_dir_all(&pids).unwrap();
    fx.register_script_vendor(
        "hang",
        &format!(
            "echo $$ > '{p}/agent.'$$\npwd > '{p}/cwd.'$$\nexec sleep 120",
            p = pids.display()
        ),
    );
    fx.add_ready_feature("alpha");
    fx.add_ready_feature("beta");
    let forge = fx.worktree_forge();

    let child = spawn_unit_run(&fx, "hang", &forge, &["--workers", "2"]);
    let run_pid = child.id();
    let agents = |pids: &Path| -> Vec<u32> {
        std::fs::read_dir(pids)
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path()).ok()?.trim().parse().ok())
            .collect()
    };
    let cwds = |pids: &Path| -> Vec<String> {
        let mut dirs: Vec<String> = std::fs::read_dir(pids)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("cwd."))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .collect();
        dirs.sort();
        dirs
    };
    wait_until(Duration::from_secs(30), || {
        agents(&pids).len() == 2 && cwds(&pids).len() == 2
    });
    let agents = agents(&pids);
    let worktrees = fx.root.join("worktrees");
    assert_eq!(
        cwds(&pids),
        vec![
            worktrees.join("alpha").display().to_string(),
            worktrees.join("beta").display().to_string()
        ],
        "each agent works in the worktree of its own feature"
    );
    assert!(
        agents.iter().all(|pid| pid_alive(*pid)),
        "both agents run at once"
    );
    assert!(
        fx.claimed("alpha").is_some() && fx.claimed("beta").is_some(),
        "each unit holds its own claim"
    );

    send_sigterm(run_pid);
    let out = wait_for_exit(child, Duration::from_secs(60));
    let said = format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for pid in &agents {
        assert!(!pid_alive(*pid), "agent {pid} outlived the run;\n{said}");
    }
    assert_eq!(
        fx.claimed("alpha"),
        None,
        "alpha's claim outlived the run;\n{said}"
    );
    assert_eq!(
        fx.claimed("beta"),
        None,
        "beta's claim outlived the run;\n{said}"
    );
    assert!(
        !fx.pid_file().exists(),
        "the run removes its own PID file;\n{said}"
    );
}

/// Without `--workers` the run is the serial loop it always was; with
/// `--workers 2` the same two features are in build together.
#[test]
fn workers_defaults_to_one_at_a_time_and_two_overlap() {
    for (extra, deepest) in [(&[][..], 1), (&["--workers", "2"][..], 2)] {
        let fx = Fixture::new(&format!("workers-overlap-{deepest}"));
        fx.register_vendor_and_flow();
        let log = fx.root.join("agents.log");
        fx.register_script_vendor(
            "logged",
            &format!(
                "echo start >> '{log}'\nsleep 1\necho end >> '{log}'\necho ok",
                log = log.display()
            ),
        );
        fx.add_ready_feature("alpha");
        fx.add_ready_feature("beta");
        let forge = fx.worktree_forge();

        let mut args = vec!["--limit", "2"];
        args.extend_from_slice(extra);
        let out = wait_for_exit(
            spawn_unit_run(&fx, "logged", &forge, &args),
            Duration::from_secs(60),
        );
        let said = format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(deepest_overlap(&log), deepest, "{extra:?}\n{said}");
        let starts = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|l| *l == "start")
            .count();
        assert!(starts >= 2, "both features were worked: {said}");
    }
}

/// `--workers` is at least one, is reported by the dry run, and refuses to
/// start several units over one inherited cargo target directory.
#[test]
fn workers_is_validated_and_a_shared_target_dir_is_refused() {
    let fx = Fixture::new("workers-flag");
    fx.register_vendor_and_flow();
    let run = |extra: &[&str], target: Option<&str>| {
        let mut cmd = Command::new(workctl());
        cmd.arg("--db")
            .arg(&fx.db)
            .arg("run")
            .args(["--vendor", "echo", "--flow", "noop", "--forge"])
            .arg(forgectl())
            .args(["--dry-run"])
            .args(extra)
            .env_remove("CARGO_TARGET_DIR")
            .current_dir(&fx.repo);
        if let Some(dir) = target {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        cmd.output()
            .expect("workctl run --dry-run must be runnable")
    };

    let zero = run(&["--workers", "0"], None);
    assert!(!zero.status.success(), "--workers 0 must be refused");

    let default = run(&[], None);
    assert!(default.status.success());
    assert!(String::from_utf8_lossy(&default.stdout).contains("workers: 1"));

    let three = run(&["--workers", "3"], None);
    assert!(three.status.success());
    assert!(String::from_utf8_lossy(&three.stdout).contains("workers: 3"));

    let in_place = run(&["--workers", "2", "--no-worktree"], None);
    assert!(
        !in_place.status.success(),
        "two workers in one checkout must be refused"
    );
    assert!(String::from_utf8_lossy(&in_place.stderr).contains("--no-worktree"));

    let shared = run(&["--workers", "2"], Some("/tmp/one-target"));
    assert!(
        !shared.status.success(),
        "two workers over one CARGO_TARGET_DIR must be refused"
    );
    assert!(String::from_utf8_lossy(&shared.stderr).contains("CARGO_TARGET_DIR"));

    let one = run(&[], Some("/tmp/one-target"));
    assert!(
        one.status.success(),
        "one worker may use a CARGO_TARGET_DIR"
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
