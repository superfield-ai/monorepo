//! `ctl-vendor-breaker-operator-controls`, end to end against the real
//! `workctl` binary: the two commands an operator reaches for during a
//! vendor outage, and the loop's behaviour when every vendor is out or a
//! sidecar store cannot be read.
//!
//! In-process tests (`workctl/src/tests/vendor_policy.rs`,
//! `parking_store.rs`, `continuous.rs`) already drive the stores and the
//! state machine directly. What they cannot show is the part the operator
//! actually touches: that `workctl vendor breaker show`/`reset` and
//! `workctl unpark` exist as commands, exit with the codes a caller
//! branches on, print the numbers that were hand-read out of sidecar JSON
//! on 22 October 2026, and are honoured by a *separate*, already-running
//! `workctl run` process.
//!
//! No Docker, no live model and no real forge: the vendor is a two-line
//! `sh` script, `--forge` is a stand-in that answers `--version` and
//! `sync-all`, and the plan store is seeded through `forge_core::Database`
//! the way `resumable_workers_run.rs` seeds its own.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// The breaker policy spelled out on the command line, so a failing vendor
/// opens for longer than any test here lives: one failure is enough, and it
/// stays open ten minutes.
const ALL_OUT_SPEC: &str = "!failover-after=1;open=600;open-cap=600;backoff=0,down";

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "workctl-breaker-controls-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create scratch repo dir");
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

    /// Run `workctl <args>` against this store and return (exit code,
    /// stdout + stderr).
    fn workctl(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("the workctl binary must be runnable");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.code().unwrap_or(-1), text)
    }

    fn workctl_ok(&self, args: &[&str]) -> String {
        let (code, text) = self.workctl(args);
        assert_eq!(code, 0, "workctl {args:?} must succeed:\n{text}");
        text
    }

    /// Write an executable script and wait until the kernel will run it —
    /// the same `ETXTBSY` dance every other fake binary in this suite does.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match Command::new(&path).arg("--version").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("{} must be runnable: {}", path.display(), e),
            }
        }
        panic!("{} never became runnable", path.display());
    }

    /// `--version` and `sync-all` only: the two calls a `--no-worktree`,
    /// never-merge-ready run makes.
    fn fake_forge(&self) -> PathBuf {
        self.script("fake-forge", "#!/bin/sh\nexit 0\n")
    }

    /// A vendor that always fails the way a reachable-but-refusing provider
    /// does — the 22 October shape, minus the misclassification.
    fn register_failing_vendor(&self, id: &str) {
        let path = self.script(
            &format!("{id}-vendor"),
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\ncat >/dev/null\necho 'connection reset by peer' >&2\nexit 1\n",
        );
        self.workctl_ok(&[
            "vendor",
            "register",
            id,
            "--binary",
            path.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
    }

    /// A vendor that answers, so a round completes and leaves the feature
    /// exactly where it was: one no-progress attempt, which is what parks a
    /// feature as a spin.
    fn register_answering_vendor(&self, id: &str) {
        self.workctl_ok(&[
            "vendor",
            "register",
            id,
            "--binary",
            "echo",
            "--args={prompt}",
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
    }

    fn register_flow(&self, id: &str) {
        let path = self.root.join(format!("{id}.yaml"));
        std::fs::write(
            &path,
            format!("name: {id}\nsteps:\n  - id: only\n    prompt: \"step\"\n    expect: text\n    output: report\n"),
        )
        .unwrap();
        self.workctl_ok(&["flow", "register", id, "--file", path.to_str().unwrap()]);
    }

    /// One feature, ready to work and nowhere near merge-ready, written
    /// straight to the plan store.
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

    fn sidecar(&self, suffix: &str) -> PathBuf {
        let mut name = self.db.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn breaker_file(&self) -> PathBuf {
        self.sidecar(".vendor-breaker.json")
    }

    fn parking_file(&self) -> PathBuf {
        self.sidecar(".parking-store.json")
    }

    /// The parked reasons on disk, by feature id — read as JSON rather than
    /// through `workctl`'s own (unexported) store type, the same way
    /// `resumable_workers_run.rs` peeks at the execution store.
    fn parked(&self) -> Vec<(String, String)> {
        let Ok(text) = std::fs::read_to_string(self.parking_file()) else {
            return Vec::new();
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let mut out: Vec<(String, String)> = value
            .get("records")
            .and_then(|r| r.as_object())
            .map(|records| {
                records
                    .iter()
                    .map(|(id, r)| {
                        (
                            id.clone(),
                            r.get("reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("?")
                                .to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// Spawn a real `workctl run`, with its output going to a file this
    /// test can poll while the process is still alive.
    fn spawn_run(&self, log_name: &str, vendor: &str, extra: &[&str]) -> (Child, PathBuf) {
        let log = self.root.join(log_name);
        let out = std::fs::File::create(&log).unwrap();
        let forge = self.fake_forge();
        let child = Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .arg("run")
            .args([
                "--vendor",
                vendor,
                "--flow",
                "noop",
                "--forge",
                forge.to_str().unwrap(),
                "--no-worktree",
                "--debug-no-sandbox",
                "--idle-timeout",
                "1",
                "--work-timeout",
                "30",
            ])
            .args(extra)
            // `run` refuses `--debug-no-sandbox`; a debug build lets this
            // stand-in vendor through (`unattended-run-refuses-no-sandbox`).
            .env("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX", "1")
            .current_dir(&self.repo)
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(out))
            .spawn()
            .expect("workctl run must be spawnable");
        (child, log)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Wait for `needle` to appear in `log`, failing the test rather than
/// hanging the suite.
fn wait_for_line(log: &Path, needle: &str, deadline: Duration) {
    let started = Instant::now();
    while !read(log).contains(needle) {
        assert!(
            started.elapsed() <= deadline,
            "{:?} never appeared in {} within {:?}:\n{}",
            needle,
            log.display(),
            deadline,
            read(log)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_exit(mut child: Child, deadline: Duration, log: &Path) -> i32 {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            return status.code().unwrap_or(-1);
        }
        if started.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "workctl run did not exit within {:?}:\n{}",
                deadline,
                read(log)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Criterion 1: both commands exist, and they report and clear a breaker a
/// real failing vendor opened — the read and the fix an operator did by
/// hand-editing `<plan>.vendor-breaker.json` on 22 October 2026.
#[test]
fn vendor_breaker_show_reports_a_real_outage_and_reset_closes_it() {
    let fx = Fixture::new("show-and-reset");
    fx.register_failing_vendor("down");
    fx.register_answering_vendor("up");
    fx.register_flow("noop");

    // Open it the way the loop does: a real call to a vendor that fails.
    let (_code, out) = fx.workctl(&["flow", "auto", "noop", "--vendor", ALL_OUT_SPEC]);
    assert!(
        out.contains("vendor exhausted"),
        "the vendor must have failed:\n{out}"
    );
    assert!(fx.breaker_file().exists(), "the breaker is durable");

    let shown = fx.workctl_ok(&["vendor", "breaker", "show"]);
    assert!(shown.contains("down"), "the open vendor is named:\n{shown}");
    assert!(
        shown.contains("open"),
        "and its state is on the page:\n{shown}"
    );
    assert!(
        shown.contains("transport"),
        "with the failure class that opened it:\n{shown}"
    );
    assert!(
        shown.contains(&fx.breaker_file().display().to_string()),
        "and where it lives:\n{shown}"
    );
    assert!(fx
        .workctl_ok(&["vendor", "breaker", "show", "down"])
        .contains("down"));
    assert!(
        fx.workctl_ok(&["vendor", "breaker", "show", "up"])
            .contains("closed"),
        "a vendor that never failed answers closed"
    );

    // An id that is not a vendor at all did not answer anything: refused.
    let (code, text) = fx.workctl(&["vendor", "breaker", "show", "ghost"]);
    assert_eq!(code, forge_core::exit::EXIT_REFUSED, "{text}");
    let (code, text) = fx.workctl(&["vendor", "breaker", "reset", "ghost"]);
    assert_eq!(code, forge_core::exit::EXIT_REFUSED, "{text}");

    let reset = fx.workctl_ok(&["vendor", "breaker", "reset", "down"]);
    assert!(reset.contains("down"), "{reset}");
    assert!(
        reset.contains("transport"),
        "the reset says what it cleared:\n{reset}"
    );
    let after = fx.workctl_ok(&["vendor", "breaker", "show"]);
    assert!(
        !after.contains("open"),
        "the breaker an operator reset is closed:\n{after}"
    );

    // And the vendor is callable again, with no restart of anything.
    let (code, out) = fx.workctl(&["flow", "auto", "noop", "--vendor", "up"]);
    assert_eq!(code, 0, "{out}");
}

/// Criterion 2: `workctl unpark` releases parked features by id and by
/// reason, over records a real `workctl run` wrote.
#[test]
fn unpark_releases_parked_features_by_id_and_by_reason() {
    let fx = Fixture::new("unpark");
    fx.register_answering_vendor("up");
    fx.register_flow("noop");
    fx.add_ready_feature("auth");

    // One bounded run: the vendor answers, nothing the forge can observe
    // moves, and the feature is parked as a spin.
    let (child, log) = fx.spawn_run(
        "run-park.log",
        "up",
        &["--limit", "1", "--max-stalls", "1", "--max-idle", "2"],
    );
    let code = wait_for_exit(child, Duration::from_secs(60), &log);
    assert_ne!(
        code,
        0,
        "a run that gave up on its only feature does not exit 0:\n{}",
        read(&log)
    );
    assert_eq!(
        fx.parked(),
        vec![("auth".to_string(), "Spin".to_string())],
        "the run must have parked something for this test to mean anything:\n{}",
        read(&log)
    );

    // Nothing named: a recovery command does not guess "everything".
    let (code, text) = fx.workctl(&["unpark"]);
    assert_eq!(code, forge_core::exit::EXIT_REFUSED, "{text}");
    assert!(
        text.contains("auth") && text.contains("spin"),
        "it lists what is parked:\n{text}"
    );
    assert_eq!(fx.parked().len(), 1, "and releases nothing");

    // By reason, naming a reason nothing is parked for: refused, nothing
    // touched.
    let (code, _) = fx.workctl(&["unpark", "--reason", "vendor-exhausted"]);
    assert_eq!(code, forge_core::exit::EXIT_REFUSED);
    assert_eq!(fx.parked().len(), 1);

    // By reason, for real.
    let released = fx.workctl_ok(&["unpark", "--reason", "spin"]);
    assert!(released.contains("released auth"), "{released}");
    assert!(fx.parked().is_empty(), "the record is gone");

    // By id, over a record written again by the same shape of run.
    let (child, log) = fx.spawn_run(
        "run-park-2.log",
        "up",
        &["--limit", "1", "--max-stalls", "1", "--max-idle", "2"],
    );
    let _ = wait_for_exit(child, Duration::from_secs(60), &log);
    assert_eq!(fx.parked().len(), 1, "{}", read(&log));
    assert!(fx.workctl_ok(&["unpark", "auth"]).contains("released auth"));
    assert!(fx.parked().is_empty());

    // An id that is not parked: reported, and nothing happened.
    let (code, text) = fx.workctl(&["unpark", "auth"]);
    assert_eq!(code, forge_core::exit::EXIT_REFUSED, "{text}");
    assert!(text.contains("not parked: auth"), "{text}");
}

/// Criterion 3, against the real loop: every vendor out means the run waits
/// and parks nothing. On 22 October one outage parked twelve features one
/// by one, and each had to be released by hand.
#[test]
fn a_run_whose_every_vendor_is_out_waits_and_parks_nothing() {
    let fx = Fixture::new("all-vendors-out");
    fx.register_failing_vendor("down");
    fx.register_flow("noop");
    fx.add_ready_feature("auth");

    // Two units: the first round opens the breaker, and the cycle after it
    // finds the policy empty before it can select anything.
    let (child, log) = fx.spawn_run(
        "run-out.log",
        ALL_OUT_SPEC,
        &["--limit", "2", "--max-idle", "3"],
    );
    let code = wait_for_exit(child, Duration::from_secs(90), &log);
    let out = read(&log);

    assert!(
        out.contains("dispatching auth"),
        "the round must have run:\n{out}"
    );
    assert!(
        out.contains("every vendor in the policy is out"),
        "the loop must say the vendors are out, not that the feature is:\n{out}"
    );
    assert!(out.contains("nothing parked"), "{out}");
    assert!(
        out.contains("workctl vendor breaker reset"),
        "and tell the operator the way out:\n{out}"
    );
    assert!(
        !out.contains("needs an operator"),
        "an outage is not a feature that needs an operator:\n{out}"
    );
    assert_eq!(fx.parked(), Vec::new(), "nothing parked:\n{out}");
    assert_eq!(code, 0, "waiting for a vendor is not a failure:\n{out}");

    // The breaker is open and an operator can see exactly that, which is
    // the whole recovery path: look, then reset.
    assert!(fx
        .workctl_ok(&["vendor", "breaker", "show"])
        .contains("open"));
}

/// Criterion 4, against the real loop: the breaker file is corrupted under
/// a running run, and the run stops with an engineering error naming the
/// file. Nothing is parked. This is the 22 October failure exactly — that
/// file made every unit fail, and the units were blamed, not the file.
#[test]
fn a_breaker_file_that_cannot_be_read_stops_a_running_run_and_names_it() {
    let fx = Fixture::new("breaker-corrupt");
    fx.register_answering_vendor("up");
    fx.register_flow("noop");
    fx.add_ready_feature("auth");
    // Open the breaker first, so the run is parked in its vendors-are-out
    // wait: a feature is ready (something it could park) and no round is
    // running to rewrite the file under the test.
    fx.register_failing_vendor("down");
    let (_code, _out) = fx.workctl(&["flow", "auto", "noop", "--vendor", ALL_OUT_SPEC]);

    let (child, log) = fx.spawn_run("run-corrupt.log", ALL_OUT_SPEC, &[]);
    wait_for_line(
        &log,
        "every vendor in the policy is out",
        Duration::from_secs(30),
    );
    std::fs::write(fx.breaker_file(), "{ not the store schema at all").unwrap();

    let code = wait_for_exit(child, Duration::from_secs(60), &log);
    let out = read(&log);
    assert_eq!(
        code,
        forge_core::exit::EXIT_FAILED,
        "a store this harness wrote and cannot read is a failure:\n{out}"
    );
    assert!(out.contains("engineering error"), "{out}");
    assert!(
        out.contains(&fx.breaker_file().display().to_string()),
        "the file is named so an operator can go straight to it:\n{out}"
    );
    assert!(out.contains("No feature was parked"), "{out}");
    assert_eq!(fx.parked(), Vec::new(), "and none was:\n{out}");
}

/// The parking file gets the same treatment: the record of why features
/// wait is not a file to guess at either.
#[test]
fn a_parking_file_that_cannot_be_read_stops_a_running_run_and_names_it() {
    let fx = Fixture::new("parking-corrupt");
    fx.register_failing_vendor("down");
    fx.register_flow("noop");
    fx.add_ready_feature("auth");
    let (_code, _out) = fx.workctl(&["flow", "auto", "noop", "--vendor", ALL_OUT_SPEC]);

    let (child, log) = fx.spawn_run("run-corrupt.log", ALL_OUT_SPEC, &[]);
    wait_for_line(
        &log,
        "every vendor in the policy is out",
        Duration::from_secs(30),
    );
    std::fs::write(fx.parking_file(), "{ not the store schema at all").unwrap();

    let code = wait_for_exit(child, Duration::from_secs(60), &log);
    let out = read(&log);
    assert_eq!(code, forge_core::exit::EXIT_FAILED, "{out}");
    assert!(
        out.contains(&fx.parking_file().display().to_string()),
        "the file is named:\n{out}"
    );
}

/// Criterion 1's second half, across two real processes: the operator
/// resets a breaker while `workctl run` is waiting on it, and the run picks
/// that up on its next recheck — no restart, no supervisor involved.
#[test]
fn a_reset_from_another_process_releases_a_waiting_run_on_its_next_recheck() {
    let fx = Fixture::new("reset-under-a-run");
    fx.register_failing_vendor("down");
    fx.register_flow("noop");
    fx.add_ready_feature("auth");
    // Open the one vendor's breaker before the loop starts, so the policy
    // it is given is empty from its first cycle. One vendor on purpose: a
    // policy is exhausted only when *every* vendor in it is open.
    let (_code, _out) = fx.workctl(&["flow", "auto", "noop", "--vendor", ALL_OUT_SPEC]);
    assert!(fx
        .workctl_ok(&["vendor", "breaker", "show"])
        .contains("open"));

    let (child, log) = fx.spawn_run(
        "run-reset.log",
        ALL_OUT_SPEC,
        &["--limit", "1", "--max-stalls", "1"],
    );
    wait_for_line(
        &log,
        "every vendor in the policy is out",
        Duration::from_secs(30),
    );
    assert!(
        !read(&log).contains("dispatching auth"),
        "nothing may dispatch while every vendor is out:\n{}",
        read(&log)
    );
    assert_eq!(fx.parked(), Vec::new(), "and nothing may be parked for it");

    // The operator's command, in its own process, against the live store.
    let reset = fx.workctl_ok(&["vendor", "breaker", "reset", "down"]);
    assert!(reset.contains("next recheck"), "{reset}");

    // The waiting run dispatches the feature it was holding, on its own,
    // in the same process it was already running in.
    wait_for_line(&log, "dispatching auth", Duration::from_secs(30));
    let code = wait_for_exit(child, Duration::from_secs(90), &log);
    let out = read(&log);
    assert_eq!(code, 0, "{out}");
    // The round failed again — the vendor is still a failing script — and
    // that is still the vendors' problem, not the feature's.
    assert_eq!(fx.parked(), Vec::new(), "{out}");
}
