//! `ctl-run-restarts-on-new-build`, end to end against a real, replaceable
//! `workctl` binary.
//!
//! The 22 October 2026 incident: a `workctl run` was still executing a
//! 0.9-era binary that had been deleted from disk and replaced by 0.10.1 the
//! day before. It kept launching sandboxed agents the way the old build did
//! — with no egress proxy — for about nine hours, mislabelled every failure,
//! opened the claude breaker and parked twelve features. Nothing warned.
//!
//! Only a real process can be in that state, and only a real file can be
//! renamed out from under it, so this file does both: it runs the loop from
//! a *copy* of the binary in a scratch directory, replaces that copy the way
//! an install does, and checks what the run then does about it. The in-process
//! unit tests (`workctl/src/tests/unattended.rs`) cover the detection itself
//! against hand-built paths; what they cannot cover is `/proc/self/exe`
//! carrying the kernel's ` (deleted)` marker for this process, which is the
//! signal the incident actually left behind.
//!
//! No Docker and no live model: `--forge` is a two-case shell script and the
//! vendor is `echo`, so this runs in plain `cargo test`.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The build under test, as `cargo` built it: the source a fixture's
/// replaceable copy is made from, and the binary a fixture that never
/// replaces anything runs directly.
fn built_workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// What the replacement binary claims to be. A version and a commit that
/// could not possibly be this build, so "names both builds" is checkable
/// without the test having to know what commit it was built from.
const NEW_BUILD: &str = "9.9.9 (newbuild)";

/// How the build under test names itself, asked rather than assumed: the
/// commit half is baked in at compile time from the git checkout, so the
/// binary is the only thing that knows it. This is the "old build" every
/// run below is started on, and the string its exit line must name.
fn old_build() -> String {
    let out = Command::new(built_workctl())
        .arg("--version")
        .output()
        .expect("the built workctl must answer --version");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .expect("a version line");
    let body = line.strip_prefix("workctl ").unwrap_or(line);
    body.strip_suffix("\u{b7} by superfield.co")
        .unwrap_or(body)
        .trim()
        .to_string()
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
    /// The `workctl` this fixture's run is started from: a private copy for
    /// a test that replaces it, the built binary itself for one that does
    /// not.
    installed: PathBuf,
}

impl Fixture {
    /// A fixture with its own replaceable copy of the binary — 78 MB of
    /// scratch space, so only the tests that actually replace it pay for it.
    fn new(name: &str) -> Self {
        let mut fx = Fixture::borrowing_the_built_binary(name);
        let installed = fx.root.join("bin").join("workctl");
        std::fs::create_dir_all(installed.parent().unwrap()).expect("create bin dir");
        std::fs::copy(built_workctl(), &installed).expect("copy workctl into the fixture");
        wait_until_runnable(&installed);
        fx.installed = installed;
        fx
    }

    /// A fixture that runs the binary where cargo built it. For a test that
    /// never replaces it, a copy would prove nothing and cost 78 MB.
    fn borrowing_the_built_binary(name: &str) -> Self {
        let root = {
            sweep_dead_scratch_dirs_7c41f0a2();
            std::env::temp_dir()
        }
        .join(format!(
            "workctl-build-replaced-{}-{}",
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
            installed: built_workctl(),
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh("echo '# fixture' > README.md && git add -A && git commit -qm init");
        fx.register_vendor_and_flow();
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

    /// Setup runs through whichever binary this fixture is pointed at, so a
    /// test only ever depends on that one file being the build under test.
    fn workctl_setup(&self, args: &[&str]) {
        let out = Command::new(&self.installed)
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("the copied workctl must be runnable");
        assert!(
            out.status.success(),
            "workctl {:?} failed during setup:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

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

    /// A stand-in for `forgectl`: `--version` and `sync-all`, the two calls a
    /// `--no-worktree`, never-merge-ready run makes. Same shape, and there
    /// for the same reason, as `resumable_workers_run.rs`'s `fake_forge`.
    fn fake_forge(&self) -> PathBuf {
        let path = self.root.join("fake-forge");
        write_executable(&path, "#!/bin/sh\nexit 0\n");
        wait_until_runnable(&path);
        path
    }

    /// Replace the running binary the way an install does: write the new
    /// file beside it, then rename over the top. The rename unlinks the
    /// inode the live process is executing, which is what makes
    /// `/proc/self/exe` read `… (deleted)` — writing over the file in place
    /// is not an option anyway, since the kernel refuses it with `ETXTBSY`.
    fn install_new_build(&self) {
        let staged = self.root.join("bin").join("workctl.staged");
        write_executable(
            &staged,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'workctl {NEW_BUILD} \u{b7} by superfield.co'; fi\nexit 0\n"
            ),
        );
        wait_until_runnable(&staged);
        std::fs::rename(&staged, &self.installed).expect("rename the new build into place");
    }

    /// One feature, ready to work and nowhere near merge-ready, added
    /// straight to the plan store — the same `forge_core::Database`
    /// shortcut `resumable_workers_run.rs` takes.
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

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).expect("write the script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

/// A file this process just wrote or copied can still be held open for
/// writing by the OS, which answers `ETXTBSY` (26) to an `execve`. Every
/// other test in this suite that builds a binary to run does the same wait.
fn wait_until_runnable(path: &Path) {
    for _ in 0..200 {
        match Command::new(path).arg("--version").output() {
            Ok(_) => return,
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("{} must be runnable: {}", path.display(), e),
        }
    }
    panic!("{} never became runnable", path.display());
}

/// Whether the check is left on (`Restored`) or switched off for a defeat
/// run (`Defeated`). The switch is debug-build-only, so no release can be
/// told to keep dispatching from a build that is no longer installed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Check {
    Restored,
    Defeated,
}

/// `workctl run` from the fixture's own copy of the binary.
///
/// `--limit 1` stops it as soon as it completes one unit of work, so a run
/// that *keeps* dispatching (the defeat run) still ends promptly instead of
/// idling out. `--idle-timeout 5` is load-bearing: it gives
/// [`run_through_a_replacement`] a wide window in which the loop is
/// provably asleep, so the replacement and the ready feature both land
/// before the next cycle looks at either. `--max-idle 6` is the backstop
/// that fails the test loudly rather than hanging the suite.
fn spawn_run(fx: &Fixture, forge: &Path, check: Check) -> Child {
    let mut cmd = Command::new(&fx.installed);
    cmd.arg("--db")
        .arg(&fx.db)
        .arg("run")
        .args([
            "--vendor",
            "echo",
            "--flow",
            "noop",
            "--forge",
            forge.to_str().unwrap(),
            "--no-worktree",
            "--debug-no-sandbox",
            "--idle-timeout",
            "5",
            "--work-timeout",
            "20",
            "--limit",
            "1",
            "--max-idle",
            "6",
        ])
        // `run` refuses `--debug-no-sandbox`; a debug build lets this stand-in
        // vendor through (`unattended-run-refuses-no-sandbox`).
        .env("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX", "1")
        .env_remove("WORKCTL_DEBUG_IGNORE_BUILD_REPLACED")
        .current_dir(&fx.repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if check == Check::Defeated {
        cmd.env("WORKCTL_DEBUG_IGNORE_BUILD_REPLACED", "1");
    }
    cmd.spawn().expect("workctl run must be spawnable")
}

fn wait_for_exit(mut child: Child, deadline: Duration) -> std::process::Output {
    let started = Instant::now();
    loop {
        if child.try_wait().expect("poll child").is_some() {
            break;
        }
        if started.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("workctl run did not exit within {:?}", deadline);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect output")
}

/// Poll until `cond`, failing rather than hanging the suite.
fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) {
    let started = Instant::now();
    while !cond() {
        assert!(
            started.elapsed() <= deadline,
            "condition was not observed within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct RunResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl RunResult {
    fn report(&self) -> String {
        format!(
            "exit {:?}\nstdout:\n{}\nstderr:\n{}",
            self.code, self.stdout, self.stderr
        )
    }
}

/// The incident, start to finish: a run reaches its idle recheck on the
/// build it was started from, that build is replaced underneath it, and work
/// it could dispatch appears straight afterwards.
///
/// Ready work is seeded *after* the replacement on purpose. It is the only
/// way to tell "stopped dispatching" from "had nothing to dispatch": with
/// the check on, the feature must be left alone; with it off (the defeat
/// run) the same feature must be picked up by the stale build, which is the
/// nine hours of 22 October in miniature.
fn run_through_a_replacement(fx: &Fixture, check: Check) -> RunResult {
    let forge = fx.fake_forge();
    let child = spawn_run(fx, &forge, check);
    // Wait for the run to be genuinely resident: its PID file exists and it
    // has reported at least one idle recheck.
    wait_until(Duration::from_secs(20), || fx.pid_file().exists());
    // Well inside the first 5s idle sleep, and well past the start of it:
    // both changes below land while the loop is not looking at either.
    std::thread::sleep(Duration::from_millis(1_500));

    // The binary first, the work second. Either order lands in the same
    // sleep, and this one is the safe one if the loop does wake early: the
    // build check sits at the top of the cycle, ahead of selection.
    fx.install_new_build();
    fx.add_ready_feature("auth");

    let out = wait_for_exit(child, Duration::from_secs(45));
    RunResult {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Criterion 1: a run whose binary is replaced stops dispatching and exits
/// with a distinct code naming the old build and the new one.
#[test]
fn a_replaced_binary_stops_dispatching_and_exits_naming_both_builds() {
    let fx = Fixture::new("stops");
    let run = run_through_a_replacement(&fx, Check::Restored);

    assert_eq!(
        run.code,
        Some(7),
        "a replaced build must exit on its own code, not 0, 1 or 6: {}",
        run.report()
    );
    assert!(
        run.stdout.contains("no longer the installed build"),
        "the run must say why it stopped: {}",
        run.report()
    );
    // Both builds, by name: the one still executing, as it names itself,
    // and whatever the replacement says it is.
    assert!(
        run.stdout.contains(&old_build()),
        "the line must name the build still running ({}): {}",
        old_build(),
        run.report()
    );
    assert!(
        run.stdout.contains(NEW_BUILD),
        "the line must name the build now installed: {}",
        run.report()
    );
    assert!(
        run.stdout.contains("no ready work"),
        "the run must have reached its idle recheck before the replacement: {}",
        run.report()
    );
    assert!(
        !run.stdout.contains("dispatching auth"),
        "the feature seeded after the replacement must never have been dispatched: {}",
        run.report()
    );
    assert!(
        !fx.pid_file().exists(),
        "the record must be gone so a supervisor's restart is not refused as a second runner"
    );
    let db = forge_core::Database::load(&fx.db).expect("load plan store");
    assert_eq!(
        db.features["auth"].claimed_by, None,
        "stopping must not have left a claim behind"
    );
}

/// The defeat run the test plan calls for, with its restore beside it:
/// disabled, the same replacement is ignored and the stale build goes right
/// on dispatching — which is exactly the defect, reproduced. Switched back
/// on, the same scenario stops.
#[test]
fn the_defeat_run_keeps_dispatching_from_the_stale_build() {
    let defeated = Fixture::new("defeat");
    let run = run_through_a_replacement(&defeated, Check::Defeated);

    assert!(
        run.stdout.contains("dispatching auth"),
        "with the check off, the stale build must keep dispatching — that is the defect: {}",
        run.report()
    );
    assert_ne!(
        run.code,
        Some(7),
        "with the check off, nothing may stop the run: {}",
        run.report()
    );
    assert!(
        !run.stdout.contains("no longer the installed build"),
        "with the check off there is nothing to report: {}",
        run.report()
    );
    assert!(
        run.stdout.contains("reached --limit 1"),
        "the defeated run must have ended on its own bound, having done the work: {}",
        run.report()
    );
    drop(defeated);

    // Restored: the identical scenario, with the switch gone.
    let restored = Fixture::new("defeat-restored");
    let run = run_through_a_replacement(&restored, Check::Restored);
    assert_eq!(
        run.code,
        Some(7),
        "the check must be back on: {}",
        run.report()
    );
    assert!(
        !run.stdout.contains("dispatching auth"),
        "restored, the stale build must not dispatch: {}",
        run.report()
    );
}

/// Criterion 2: `workctl status` shows the runner's build next to the
/// installed one and flags a mismatch — against a live runner, which is the
/// only state in which the question has an answer.
///
/// The runner here is a live process the test owns rather than a real
/// `workctl run`: the sidecar's build line is what `status` reads, and a
/// hand-written one is the only way to pin a build that is *not* this one
/// without a second build of workctl to install.
#[test]
fn status_shows_both_builds_and_flags_the_mismatch() {
    // Never replaces the binary, so it runs the built one in place.
    let fx = Fixture::borrowing_the_built_binary("status");
    let mut runner = Command::new("sh")
        .args(["-c", "sleep 60"])
        .spawn()
        .expect("a stand-in runner process");

    let status = |fx: &Fixture, json: bool| -> String {
        let mut cmd = Command::new(&fx.installed);
        cmd.arg("--db").arg(&fx.db).arg("status");
        if json {
            cmd.arg("--json");
        }
        let out = cmd
            .current_dir(&fx.repo)
            .output()
            .expect("workctl status must run");
        assert!(
            out.status.success(),
            "status must never fail: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // A live runner on a build that is not the installed one.
    std::fs::write(
        fx.pid_file(),
        format!("{}:\nbuild=0.9.0 (deadbee)\n", runner.id()),
    )
    .expect("write the supervisor sidecar");
    let table = status(&fx, false);
    assert!(table.contains("Builds:"), "{table}");
    assert!(
        table.contains("0.9.0 (deadbee)"),
        "the runner's build: {table}"
    );
    assert!(
        table.contains(env!("CARGO_PKG_VERSION")),
        "the installed build: {table}"
    );
    assert!(
        table.contains("MISMATCH"),
        "the mismatch must be flagged: {table}"
    );
    let json: serde_json::Value = serde_json::from_str(&status(&fx, true)).expect("status --json");
    assert_eq!(json["builds"]["runner"], "0.9.0 (deadbee)");
    assert_eq!(json["builds"]["mismatch"], true);
    assert!(
        json["builds"]["installed"]
            .as_str()
            .unwrap()
            .starts_with(env!("CARGO_PKG_VERSION")),
        "{json}"
    );

    // The same live runner, on the installed build: no mismatch.
    let installed = json["builds"]["installed"].as_str().unwrap().to_string();
    std::fs::write(
        fx.pid_file(),
        format!("{}:\nbuild={installed}\n", runner.id()),
    )
    .expect("rewrite the supervisor sidecar");
    let json: serde_json::Value = serde_json::from_str(&status(&fx, true)).expect("status --json");
    assert_eq!(json["builds"]["mismatch"], false, "{json}");
    assert_eq!(json["builds"]["runner"], installed.as_str());

    // No runner at all: nothing to compare, and nothing flagged.
    let _ = runner.kill();
    let _ = runner.wait();
    let _ = std::fs::remove_file(fx.pid_file());
    let json: serde_json::Value = serde_json::from_str(&status(&fx, true)).expect("status --json");
    assert_eq!(json["builds"]["runner"], serde_json::Value::Null, "{json}");
    assert_eq!(json["builds"]["mismatch"], false, "{json}");
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7c41f0a2() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("workctl-build-replaced-") {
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
                if pid > 1 && Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
