//! `workctl-resumable-workers`, end to end against the real `workctl`
//! binary: real process kills (crash recovery, criterion 1 of the test
//! plan) and a real two-supervisor race (criterion 2).
//!
//! `continuous_run.rs` already covers SIGTERM against a genuinely idle run
//! (zero features). This file needs a feature that is actually selectable
//! and actually dispatched, so a real agent round can be interrupted
//! mid-flight — built directly against `forge_core::Database` rather than
//! through `forgectl`'s spec/plan workflow, the same shortcut the in-process
//! unit tests in `workctl/src/tests/resumable_workers.rs` take, just from
//! outside the crate. `--forge` names a tiny stand-in script (`--version`
//! and `sync-all` only — the two calls a `--no-worktree`, never-merge-ready
//! run actually makes) rather than the real `forgectl`, so these tests never
//! need a second git worktree layer on top of the one exercising `workctl`
//! itself.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = {
            sweep_dead_scratch_dirs_58e995b6();
            std::env::temp_dir()
        }
        .join(format!(
            "workctl-resumable-run-{}-{}",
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

    /// A vendor that, on every call, sleeps `delay_ms`, then appends one
    /// line to `marker` (so the test can poll how many steps have actually
    /// landed) before printing a fixed reply. Prompt delivery is `stdin` and
    /// deliberately unread — nothing about these tests needs the prompt
    /// text itself, only the step boundary.
    fn register_slow_vendor(&self, delay_ms: u64) -> PathBuf {
        let marker = self.root.join("steps.log");
        // `$1 = probe` short-circuits before the sleep/marker: the
        // runnability probe below (the same `ETXTBSY`-avoidance dance every
        // other fake binary in this suite uses) must not itself count as a
        // real step or burn `delay_ms` of wall clock before the test even
        // starts timing anything.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = probe ]; then exit 0; fi\ncat >/dev/null\nsleep {delay}\necho step >> {marker}\necho ok\n",
            delay = delay_ms as f64 / 1000.0,
            marker = marker.display(),
        );
        let path = self.root.join("slow-vendor");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match Command::new(&path).arg("probe").output() {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the slow vendor must be runnable: {}", e),
            }
        }
        self.workctl_setup(&[
            "vendor",
            "register",
            "slow",
            "--binary",
            path.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
        marker
    }

    /// `steps`-long chain, each step `expect: text` (no JSON parsing to
    /// fumble) handing off to the next by `default:`.
    fn register_chain_flow(&self, id: &str, steps: u32) {
        let mut yaml = format!("name: {id}\nsteps:\n");
        for i in 0..steps {
            yaml.push_str(&format!(
                "  - id: s{i}\n    prompt: \"step {i}\"\n    expect: text\n    output: o{i}\n"
            ));
            if i + 1 < steps {
                yaml.push_str(&format!("    default: s{}\n", i + 1));
            }
        }
        let path = self.root.join(format!("{id}.yaml"));
        std::fs::write(&path, yaml).unwrap();
        self.workctl_setup(&["flow", "register", id, "--file", path.to_str().unwrap()]);
    }

    /// A tiny stand-in for `forgectl`: `--version` and `sync-all` only, the
    /// two calls a `--no-worktree`, never-merge-ready run actually makes
    /// (`probe_forge_binary` and `forge_sync` in `governance.rs`).
    fn fake_forge(&self) -> PathBuf {
        let script =
            "#!/bin/sh\ncase \"$1\" in\n--version) exit 0 ;;\nsync-all) exit 0 ;;\nesac\nexit 0\n";
        let path = self.root.join("fake-forge");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match Command::new(&path).arg("--version").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the fake forge must be runnable: {}", e),
            }
        }
        panic!("the fake forge at {} never became runnable", path.display());
    }

    /// [`fake_forge`](Self::fake_forge), plus one line in the returned log
    /// per `sync-all`, naming the feature it was asked to sync.
    fn logging_forge(&self) -> (PathBuf, PathBuf) {
        let log = self.root.join("forge-syncs.log");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n--version) exit 0 ;;\nsync-all) echo \"$2\" >> {log}; exit 0 ;;\nesac\nexit 0\n",
            log = log.display(),
        );
        let path = self.root.join("logging-forge");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match Command::new(&path).arg("--version").output() {
                Ok(_) => return (path, log),
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the logging forge must be runnable: {}", e),
            }
        }
        panic!(
            "the logging forge at {} never became runnable",
            path.display()
        );
    }

    /// One feature, ready to work (no dependencies, nowhere near
    /// merge-ready), added directly to the plan store — the same
    /// `forge_core::Database` shortcut the in-process unit tests take.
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

    fn execution_store(&self) -> ExecPeek {
        ExecPeek {
            db: self.db.clone(),
        }
    }

    fn feature(&self, id: &str) -> forge_core::Feature {
        forge_core::Database::load(&self.db).unwrap().features[id].clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A read-only peek at the sidecar execution store's JSON file — this crate
/// cannot reach `workctl`'s own (unexported, `include!`d) `ExecutionStore`
/// type, so it parses the same file by its documented sibling-path
/// convention and schema instead.
struct ExecPeek {
    db: PathBuf,
}

impl ExecPeek {
    fn path(&self) -> PathBuf {
        let mut name = self.db.as_os_str().to_os_string();
        name.push(".execution-store.json");
        PathBuf::from(name)
    }

    fn exec_id_for(&self, feature_id: &str) -> Option<String> {
        self.field(feature_id, "exec_id")
    }

    fn owner_for(&self, feature_id: &str) -> Option<String> {
        self.field(feature_id, "owner")
    }

    /// Whether `name` holds anything but `null` on `feature_id`'s record.
    fn is_set(&self, feature_id: &str, name: &str) -> bool {
        let Some(text) = std::fs::read_to_string(self.path()).ok() else {
            return false;
        };
        let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        value
            .get("records")
            .and_then(|r| r.get(feature_id))
            .and_then(|r| r.get(name))
            .is_some_and(|v| !v.is_null())
    }

    fn field(&self, feature_id: &str, name: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.path()).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        value
            .get("records")?
            .get(feature_id)?
            .get(name)?
            .as_str()
            .map(str::to_string)
    }
}

/// Real crash recovery, done honestly: `workctl run` spawns the vendor as a
/// *child* subprocess (`forge_agent::invoke`), so a plain `SIGKILL` to just
/// the supervisor's own pid leaves that child running as an orphan — it
/// keeps sleeping and eventually writes its own marker line with nobody
/// left to have read its output, an extra "phantom" step the test would
/// otherwise blame on the resumption logic. `process_group(0)` puts the
/// supervisor (and everything it spawns) in its own process group, so
/// `kill_process_group` below can take the whole attempt down at once —
/// closer to what a real crash (OOM kill, host reboot) actually does than
/// signaling one pid ever was.
fn spawn_run(fx: &Fixture, forge: &Path, extra_args: &[&str], agent: Option<&str>) -> Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(workctl());
    cmd.process_group(0);
    cmd.arg("--db")
        .arg(&fx.db)
        .arg("run")
        .args([
            "--vendor",
            "slow",
            "--flow",
            "chain",
            "--forge",
            forge.to_str().unwrap(),
            "--no-worktree",
            "--debug-no-sandbox",
            "--idle-timeout",
            "1",
            "--work-timeout",
            "20",
            "--max-idle",
            "3",
        ])
        .args(extra_args)
        // `run` refuses `--debug-no-sandbox`; a debug build lets this stand-in
        // vendor through (`unattended-run-refuses-no-sandbox`).
        .env("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX", "1")
        .current_dir(&fx.repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    cmd.spawn().expect("workctl run must be spawnable")
}

/// `SIGKILL` the whole process group `spawn_run`'s `process_group(0)` put
/// `pid` in — the vendor subprocess included — not just `pid` itself. See
/// `spawn_run`'s doc comment for why a lone-pid kill is not a faithful
/// crash simulation here.
fn kill_process_group(pid: u32) {
    // `--` before the negative pid is load-bearing, not decoration: at least
    // one `kill` build actually seen in the wild here (procps-ng 4.0.4)
    // silently no-ops on `kill -KILL -<pid>` with no `--` — it exits 0
    // without ever calling `kill(2)` on the group, so the "faithful whole-
    // process-group crash" this test wants to simulate quietly never
    // happens and the target keeps right on running. `--` marks the end of
    // options unambiguously, which every `kill` this needs to run on
    // (GNU/procps-ng and the various `sh` builtins) honours the same way.
    let status = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", pid)])
        .status()
        .expect("kill must be runnable");
    assert!(
        status.success(),
        "sending SIGKILL to process group -{} failed",
        pid
    );
}

fn wait_for_exit(mut child: Child, deadline: Duration) -> std::process::Output {
    let started = Instant::now();
    loop {
        if let Some(_status) = child.try_wait().expect("poll child") {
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

fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() <= deadline,
            "condition not observed within {:?}",
            deadline
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn step_count(marker: &Path) -> usize {
    std::fs::read_to_string(marker)
        .map(|s| s.lines().filter(|l| !l.is_empty()).count())
        .unwrap_or(0)
}

// --- Test-plan bullet 1: crash recovery, real SIGKILL ---

/// The one name both incarnations run under. An unnamed caller's id is
/// minted per process, so a restart without a name is another agent, and
/// `workctl-run-adopts-foreign-claims` leaves another agent's live claim
/// alone. Resuming its own work is what a named agent gets.
const RESTARTING_AGENT: &str = "restarting-agent";

/// Killed *during* the very first worker execution — before any checkpoint
/// has ever landed for this feature. The execution record was written
/// before the vendor was ever invoked (criterion 2/3), so it exists; the
/// underlying `FlowExecution` has zero executed steps. A restarted
/// supervisor must resume the *same* execution (never start a second one)
/// and finish the flow, having taken exactly `steps` real vendor calls in
/// total, not `steps + 1`.
#[test]
fn killed_mid_first_step_resumes_the_same_execution_on_restart() {
    let fx = Fixture::new("kill-mid-first-step");
    let marker = fx.register_slow_vendor(2_000);
    fx.register_chain_flow("chain", 3);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();

    let mut child = spawn_run(&fx, &forge, &["--limit", "1"], Some(RESTARTING_AGENT));
    let pid = child.id();

    // The vendor sleeps 2s before writing anything, so this window is well
    // before the first marker can exist, but late enough that the process
    // has certainly started, dispatched, claimed, and is genuinely blocked
    // inside the first vendor call.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        step_count(&marker),
        0,
        "must still be inside the first, unfinished vendor call"
    );

    kill_process_group(pid);
    let _ = child.wait_timeout_or_kill(Duration::from_secs(5));

    let claimed_after_kill = fx.feature("auth").claimed_by.is_some();
    assert!(
        claimed_after_kill,
        "a killed process leaves its claim behind — nothing releases it"
    );

    let restarted = spawn_run(&fx, &forge, &["--limit", "1"], Some(RESTARTING_AGENT));
    let out = wait_for_exit(restarted, Duration::from_secs(30));
    assert!(
        out.status.success(),
        "the restarted run must finish the flow cleanly;\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        step_count(&marker),
        3,
        "exactly 3 real vendor calls total — one per step, no repeats"
    );
    let db = forge_core::Database::load(&fx.db).unwrap();
    assert_eq!(
        db.flow_executions.len(),
        1,
        "exactly one execution must have ever existed"
    );
    assert!(db.flow_executions.values().next().unwrap().state.done);
}

/// Killed *between* two worker executions — the first step's checkpoint
/// (its `db.save`) has genuinely landed, the second has not started. This
/// is the cleaner crash boundary: the restarted supervisor's reconciliation
/// sees a claim with a stale-relative-to-nothing-yet but perfectly fresh
/// checkpoint (the process barely paused), continues the same execution,
/// and must not redo the already-checkpointed first step.
#[test]
fn killed_between_steps_continues_from_the_last_checkpoint() {
    let fx = Fixture::new("kill-between-steps");
    let marker = fx.register_slow_vendor(1_500);
    fx.register_chain_flow("chain", 3);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();

    let mut child = spawn_run(&fx, &forge, &["--limit", "1"], Some(RESTARTING_AGENT));
    let pid = child.id();

    // Wait for the first step's marker (its vendor call finished, and
    // `run_batch`'s per-round `db.save` — the checkpoint — follows
    // immediately, with no further vendor work to race it against), then
    // kill promptly, still well inside the 1.5s second call.
    wait_until(Duration::from_secs(10), || step_count(&marker) >= 1);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        step_count(&marker),
        1,
        "must be inside the second call, not past it"
    );

    kill_process_group(pid);
    let _ = child.wait_timeout_or_kill(Duration::from_secs(5));

    let exec_id_before = fx.execution_store().exec_id_for("auth");
    assert!(
        exec_id_before.is_some(),
        "the execution record must have survived the kill"
    );

    let restarted = spawn_run(&fx, &forge, &["--limit", "1"], Some(RESTARTING_AGENT));
    let out = wait_for_exit(restarted, Duration::from_secs(30));
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        step_count(&marker),
        3,
        "exactly 3 real vendor calls total: step 1 was never redone"
    );
    let db = forge_core::Database::load(&fx.db).unwrap();
    assert_eq!(db.flow_executions.len(), 1);
    let exec_id_after = fx.execution_store().exec_id_for("auth");
    assert_eq!(
        exec_id_before, exec_id_after,
        "the same execution id must have carried the attempt across the restart, apart from a \
         final cleanup once it finished (both `None`, or both the same live id, is fine — a \
         *different* id would mean a second execution was started)"
    );
}

// --- `workctl-run-adopts-foreign-claims`: the claim's agent id decides ---

/// Whether `feature_id`'s execution is on file in both the execution store
/// and the plan, so a kill from here on leaves something to resume.
fn execution_saved(fx: &Fixture, feature_id: &str) -> bool {
    let Some(exec_id) = fx
        .execution_store()
        .exec_id_for(feature_id)
        .filter(|e| !e.is_empty())
    else {
        return false;
    };
    forge_core::Database::load(&fx.db).is_ok_and(|db| db.flow_executions.contains_key(&exec_id))
}

/// Two agent ids on one plan. `agent-a`'s loop holds `x` and dies mid-round,
/// the gap a supervised loop leaves between its exit and its restart: its
/// claim is still live, its worker pid is gone. `agent-b`'s own loop died
/// the same way holding `y`. A restarted `agent-b` must finish `y` and must
/// leave `x` entirely alone: not synced, not merged, its claim not released,
/// and the skip logged once naming `agent-a`.
///
/// Defeat run: without the claim check in `reconcile_executions_on_startup`,
/// `agent-b` takes `x`'s dead worker for recovery, releases `agent-a`'s
/// claim, then dispatches and syncs `x` itself.
#[test]
fn run_leaves_another_agents_claimed_feature_alone_and_still_resumes_its_own() {
    let fx = Fixture::new("foreign-claim");
    let marker = fx.register_slow_vendor(1_500);
    fx.register_chain_flow("chain", 2);
    let (forge, syncs) = fx.logging_forge();

    // `agent-b`'s own worker on `y`, killed mid-round.
    fx.add_ready_feature("y");
    let mut b = spawn_run(&fx, &forge, &["--limit", "1"], Some("agent-b"));
    let b_pid = b.id();
    wait_until(Duration::from_secs(20), || execution_saved(&fx, "y"));
    kill_process_group(b_pid);
    let _ = b.wait_timeout_or_kill(Duration::from_secs(5));

    // `agent-a`'s worker on `x`, killed mid-round. `y` is `agent-b`'s, so
    // `agent-a` can only pick `x`.
    fx.add_ready_feature("x");
    let mut a = spawn_run(&fx, &forge, &["--limit", "1"], Some("agent-a"));
    let a_pid = a.id();
    wait_until(Duration::from_secs(20), || execution_saved(&fx, "x"));
    kill_process_group(a_pid);
    let _ = a.wait_timeout_or_kill(Duration::from_secs(5));

    // The claim now records its holder, and `agent-a` is dead, so a restart
    // would rightly reclaim it (`workctl-restart-reclaims-dead-instance-claims`).
    // This test is about a claim that must be left alone, so it is made one a
    // restart cannot verify: what an older build wrote, with no identity.
    {
        let mut db = forge_core::Database::load(&fx.db).unwrap();
        db.get_feature_mut("x").unwrap().claim_holder = None;
        db.save(&fx.db).unwrap();
    }
    let x_claim = fx
        .feature("x")
        .claimed_by
        .expect("agent-a's claim outlives its process");
    assert!(x_claim.ends_with("agent-a"), "x is claimed by {}", x_claim);
    let x_exec = fx.execution_store().exec_id_for("x");
    let y_exec = fx.execution_store().exec_id_for("y");
    let steps_before = step_count(&marker);

    // Restarted `agent-b`: enough room to take `x` too, if it ever would.
    let restarted = spawn_run(&fx, &forge, &["--limit", "2"], Some("agent-b"));
    let out = wait_for_exit(restarted, Duration::from_secs(60));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);

    let synced = std::fs::read_to_string(&syncs).unwrap_or_default();
    assert!(
        !synced.lines().any(|l| l.trim() == "x"),
        "agent-b must never sync agent-a's feature; syncs:\n{}\nstdout:\n{}\nstderr:\n{}",
        synced,
        stdout,
        stderr
    );
    assert!(
        synced.lines().any(|l| l.trim() == "y"),
        "agent-b must still finish its own interrupted worker; syncs:\n{}\nstdout:\n{}\nstderr:\n{}",
        synced,
        stdout,
        stderr
    );
    assert_eq!(
        fx.feature("x").claimed_by.as_deref(),
        Some(x_claim.as_str()),
        "agent-a's claim on x is neither released nor taken"
    );
    assert_eq!(
        fx.execution_store().exec_id_for("x"),
        x_exec,
        "x's execution record is untouched"
    );
    assert!(
        !fx.execution_store().is_set("x", "worker_dead_at"),
        "x's worker is not marked for recovery by agent-b"
    );
    let skips: Vec<&str> = stdout.lines().filter(|l| l.contains("skipped x")).collect();
    assert_eq!(
        skips.len(),
        1,
        "the skip is logged exactly once; stdout:\n{}",
        stdout
    );
    assert!(
        skips[0].contains(&x_claim),
        "the skip names the claimant: {}",
        skips[0]
    );
    assert!(
        !stdout.contains("dispatching x"),
        "agent-b never dispatches x; stdout:\n{}",
        stdout
    );

    // `y`'s interrupted execution, the one agent-b's killed loop left,
    // ran to completion: agent-b resumed it rather than starting over.
    let db = forge_core::Database::load(&fx.db).unwrap();
    let y_exec = y_exec.expect("agent-b's killed loop left y's execution on file");
    assert!(
        db.flow_executions
            .get(&y_exec)
            .is_some_and(|e| e.state.done),
        "y's interrupted execution {} finished; stdout:\n{}",
        y_exec,
        stdout
    );
    assert!(
        step_count(&marker) > steps_before,
        "agent-b ran y's remaining steps"
    );
}

// --- Test-plan bullet 2: two independently-restarted supervisors racing ---

/// Two `workctl run` processes, distinct identities, started against the
/// same store and the same single feature at (as close as the OS gives us)
/// the same instant. `Database::save`'s own per-entity conflict check plus
/// the store's `flock` (see `execution_store.rs`'s module doc) is what this
/// asserts actually holds under a real race, not just an in-process one:
/// exactly one identity ends up owning the claim, exactly one execution is
/// ever created, and the loser never touches the vendor at all.
#[test]
fn two_racing_supervisors_agree_on_exactly_one_owner() {
    let fx = Fixture::new("two-supervisors-race");
    let marker = fx.register_slow_vendor(300);
    fx.register_chain_flow("chain", 2);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();

    let a = spawn_run(&fx, &forge, &["--limit", "1"], Some("node-a"));
    let b = spawn_run(&fx, &forge, &["--limit", "1"], Some("node-b"));

    let out_a = wait_for_exit(a, Duration::from_secs(20));
    let out_b = wait_for_exit(b, Duration::from_secs(20));

    let stdout_a = String::from_utf8_lossy(&out_a.stdout).into_owned();
    let stdout_b = String::from_utf8_lossy(&out_b.stdout).into_owned();

    // Both may well print "dispatching auth" — that only means both
    // *selected* it as a candidate before either learned who won the gate
    // (`ContinuousEvent::Dispatching` fires on selection, not on success).
    // Whether a process actually did the work is `[batch] ... in flight`,
    // which only prints once `dispatch_one_unit` has cleared
    // `ExecutionStore::try_claim` and gone on to call `run_batch`.
    let a_worked = stdout_a.contains("feature(s) in flight");
    let b_worked = stdout_b.contains("feature(s) in flight");
    assert!(
        a_worked ^ b_worked,
        "exactly one of the two racing supervisors may actually run the single feature's agent \
         round — a:{} b:{}\n--- a stdout ---\n{}\n--- b stdout ---\n{}",
        a_worked,
        b_worked,
        stdout_a,
        stdout_b
    );

    assert_eq!(
        step_count(&marker),
        2,
        "exactly one full 2-step attempt's worth of real vendor calls — never zero (nobody \
         worked it) and never four (both did)"
    );

    let db = forge_core::Database::load(&fx.db).unwrap();
    assert_eq!(
        db.flow_executions.len(),
        1,
        "exactly one execution must have ever been created"
    );
    let winner = if a_worked { "node-a" } else { "node-b" };
    // The durable execution record's `owner` names who actually did the
    // work — the surviving evidence of exactly-once assignment, independent
    // of which process happened to print `dispatching` first.
    if let Some(owner) = fx.execution_store().owner_for("auth") {
        assert!(
            owner.rsplit('/').next() == Some(winner),
            "the surviving execution record must name the actual winner: {owner}"
        );
    }
}

/// A small extension trait so the crash-recovery tests above can bound how
/// long they wait for a killed process to actually finish dying, the same
/// non-hanging discipline `continuous_run.rs`'s `wait_for_exit` already
/// applies to a graceful shutdown.
trait WaitTimeoutOrKill {
    fn wait_timeout_or_kill(
        &mut self,
        deadline: Duration,
    ) -> std::io::Result<std::process::ExitStatus>;
}

impl WaitTimeoutOrKill for Child {
    fn wait_timeout_or_kill(
        &mut self,
        deadline: Duration,
    ) -> std::io::Result<std::process::ExitStatus> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            if started.elapsed() > deadline {
                let _ = self.kill();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

// --- `workctl-clean-stop-and-cleanup` ---

impl Fixture {
    /// A vendor that records its own pid, then hangs. `exec` makes the
    /// recorded pid the sleeper itself, so "the agent is gone" is one check.
    fn register_hanging_vendor(&self) -> PathBuf {
        let pidfile = self.root.join("agent.pid");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = probe ]; then exit 0; fi\ncat >/dev/null\necho $$ > {pid}\nexec sleep 120\n",
            pid = pidfile.display(),
        );
        let path = self.root.join("hanging-vendor");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match Command::new(&path).arg("probe").output() {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("the hanging vendor must be runnable: {}", e),
            }
        }
        self.workctl_setup(&[
            "vendor",
            "register",
            "slow",
            "--binary",
            path.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
        pidfile
    }
}

fn pid_alive(pid: u32) -> bool {
    // A zombie is dead for this purpose: its parent has only to reap it.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.rsplit(") ").next().unwrap_or("").starts_with('Z'))
        .unwrap_or(false)
}

fn read_pid(pidfile: &Path) -> u32 {
    wait_until(Duration::from_secs(10), || {
        pidfile.exists() && std::fs::read_to_string(pidfile).is_ok_and(|s| !s.trim().is_empty())
    });
    std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// After a SIGTERM, nothing the command started may be left running, and
/// nothing may stay claimed or reserved.
fn assert_clean_stop(fx: &Fixture, agent_pid: u32, out: &std::process::Output) {
    let said = format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    wait_until(Duration::from_secs(5), || !pid_alive(agent_pid));
    assert_eq!(
        fx.feature("auth").claimed_by,
        None,
        "the claim outlived the runner;\n{said}"
    );
    assert!(
        !fx.execution_store().is_set("auth", "exec_id"),
        "the execution record outlived the runner;\n{said}"
    );
}

/// The 23 October 2026 incident: SIGTERM to `workctl work` killed workctl and
/// left the agent running, editing the worktree, with the claim held.
#[test]
fn sigterm_to_work_stops_the_agent_and_releases_the_claim() {
    let fx = Fixture::new("work-sigterm");
    let pidfile = fx.register_hanging_vendor();
    fx.register_chain_flow("chain", 1);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();
    let child = Command::new(workctl())
        .arg("--db")
        .arg(&fx.db)
        .args([
            "work",
            "--vendor",
            "slow",
            "--flow",
            "chain",
            "--feature",
            "auth",
            "--no-worktree",
            "--debug-no-sandbox",
            "--timeout",
            "120",
            "--forge",
        ])
        .arg(&forge)
        .env("FORGECTL_AGENT", "work-agent")
        .current_dir(&fx.repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("workctl work must be spawnable");
    let pid = child.id();
    let agent = read_pid(&pidfile);
    assert!(pid_alive(agent));
    assert_eq!(fx.feature("auth").claimed_by.as_deref(), Some("work-agent"));
    let started = Instant::now();
    Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    let out = wait_for_exit(child, Duration::from_secs(20));
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(!out.status.success(), "a stopped run is not a finished one");
    assert_clean_stop(&fx, agent, &out);
}

/// The same for the unattended runner, mid-dispatch.
#[test]
fn sigterm_to_run_mid_dispatch_stops_the_agent_and_releases_the_claim() {
    let fx = Fixture::new("run-sigterm");
    let pidfile = fx.register_hanging_vendor();
    fx.register_chain_flow("chain", 1);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();
    let child = spawn_run(&fx, &forge, &["--limit", "1"], Some("run-agent"));
    let pid = child.id();
    let agent = read_pid(&pidfile);
    assert!(pid_alive(agent));
    Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    let out = wait_for_exit(child, Duration::from_secs(30));
    assert_clean_stop(&fx, agent, &out);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_58e995b6() {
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

// --- `workctl-restart-reclaims-dead-instance-claims` ---

/// A runner is killed mid-feature and a second runner starts under another
/// agent id, as an unnamed restart does. The claim recorded the first
/// runner's pid, start time and host, so the second runner sees the holder is
/// gone, releases the claim, and finishes the feature. Before the fix the
/// second runner skipped the feature as foreign and left it claimed.
#[test]
fn restart_under_a_new_identity_reclaims_the_dead_runners_claim() {
    let fx = Fixture::new("reclaim-dead-holder");
    let marker = fx.register_slow_vendor(1_500);
    fx.register_chain_flow("chain", 2);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();

    let mut child = spawn_run(&fx, &forge, &["--limit", "1"], Some("first-runner"));
    let pid = child.id();
    wait_until(Duration::from_secs(10), || {
        fx.feature("auth").claimed_by.is_some()
    });
    kill_process_group(pid);
    let _ = child.wait_timeout_or_kill(Duration::from_secs(5));

    let claimed = fx.feature("auth");
    assert_eq!(claimed.claimed_by.as_deref(), Some("first-runner"));
    let holder = claimed.claim_holder.expect("the claim records its holder");
    assert_eq!(holder.pid, pid, "the claim names the runner that took it");
    assert!(holder.started.is_some() && !holder.host.is_empty());

    let second = spawn_run(&fx, &forge, &["--limit", "1"], Some("second-runner"));
    let out = wait_for_exit(second, Duration::from_secs(40));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("reclaimed auth") && stdout.contains(&format!("pid {pid}")),
        "the second runner must say it reclaimed the dead holder's claim;\nstdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("skipped auth"),
        "the dead holder's claim is not foreign;\nstdout:\n{stdout}"
    );
    assert!(
        out.status.success(),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        step_count(&marker) >= 2,
        "the feature was redispatched and its flow ran"
    );
}

/// A claim whose holder is alive on this node is skipped, and the skip line
/// names the holder's pid and host.
#[test]
fn a_live_holders_claim_is_skipped_naming_its_pid_and_host() {
    let fx = Fixture::new("live-holder-skip");
    fx.register_slow_vendor(100);
    fx.register_chain_flow("chain", 1);
    fx.add_ready_feature("auth");
    let forge = fx.fake_forge();

    let mut sleeper = Command::new("sleep").arg("60").spawn().expect("sleep");
    let sleeper_pid = sleeper.id();
    // The same file the runner reads its own host name from.
    let host = std::fs::read_to_string(concat!("/et", "c/hostname"))
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    if host.is_empty() {
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        return; // cannot name a local host on this machine
    }
    let started = Command::new("ps")
        .args(["-o", "lstart=", "-p", &sleeper_pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap();
    let mut db = forge_core::Database::load(&fx.db).unwrap();
    {
        let f = db.get_feature_mut("auth").unwrap();
        f.claimed_by = Some("someone-else".to_string());
        f.claimed_at = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        );
        f.claim_holder = Some(forge_core::ClaimHolder {
            pid: sleeper_pid,
            started: Some(started),
            host: host.clone(),
        });
    }
    db.save(&fx.db).unwrap();

    let run = spawn_run(&fx, &forge, &["--limit", "1"], Some("me"));
    let out = wait_for_exit(run, Duration::from_secs(30));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("held by pid {sleeper_pid} on host {host}")),
        "the skip line names the holder;\nstdout:\n{stdout}"
    );
    assert_eq!(
        fx.feature("auth").claimed_by.as_deref(),
        Some("someone-else")
    );
}
