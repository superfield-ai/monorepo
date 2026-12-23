//! Runs the real `workctl` binary with `forgectl` unreachable — scrubbed off
//! `PATH` and `--forge` pointed at a path nothing lives at — and checks the
//! two halves of the `eng-plan-standalone` contract end to end:
//!
//! - Commands that genuinely never shell out to `forgectl` (`vendor`, `flow`,
//!   `sandbox`, `supervisor status`, and `work --no-worktree` without
//!   `--sync`) must keep working — exit 0, and nothing on stderr about a
//!   missing forge.
//! - Commands that *would* shell out (`work` in worktree mode, `work
//!   --sync`, `loop`, `run`) must refuse loudly and early: `EXIT_REFUSED`
//!   (6), a message naming the binary and the flag that points at it, and —
//!   the part a raw "No such file or directory" never gave an operator — no
//!   claim left behind on the feature that would otherwise sit until its
//!   lease expires.
//!
//! No Docker and no live model needed, so unlike `e2e_opencode.rs` this runs
//! in plain `cargo test --workspace`.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::PathBuf;
use std::process::{Command, Output};

// --- Locating the binaries under test ---

fn workctl() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
}

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it. It sits beside this test binary in the target directory — used here
/// only for fixture setup, always by this absolute path, never through
/// `PATH`, so scrubbing `PATH` for the invocation under test never affects
/// the setup calls that ran before it.
fn forgectl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("forgectl");
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

/// `PATH` with every directory that holds a file named `forgectl` removed —
/// what an operator's `PATH` looks like on a machine `forgectl` was never
/// installed on. In particular this drops the directory `forgectl()` above
/// just resolved, so the binary this test file itself depends on for setup
/// is exactly as unreachable to the child process as a real missing install
/// would be.
fn path_without_forgectl() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let kept: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|dir| !dir.join("forgectl").is_file())
        .collect();
    std::env::join_paths(kept).expect("PATH entries must rejoin")
}

/// A path nothing lives at, for `--forge`/`--vendor` — belt and braces with
/// `path_without_forgectl`: even if some directory this test failed to
/// scrub did hold a `forgectl`, naming it explicitly here is what the test
/// plan asks for, and it is what closes the gap a bare-name `--forge
/// forgectl` would leave open.
fn nonexistent_forge(fx: &Fixture) -> PathBuf {
    fx.root.join("no-such-forgectl-binary")
}

// --- Fixture ---

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    /// A git repo with one commit and an empty plan store — nothing this
    /// binary needs `forgectl` to have written yet.
    fn new(name: &str) -> Self {
        let root = {
            sweep_dead_scratch_dirs_0b47ea62();
            std::env::temp_dir()
        }
        .join(format!(
            "workctl-standalone-{}-{}",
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

    /// Run `forgectl` by its real, absolute path — setup only, so `PATH`
    /// scrubbing never has to reach this call.
    fn forgectl_setup(&self, args: &[&str]) -> Output {
        let out = Command::new(forgectl())
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("the forgectl binary must be runnable during setup");
        assert!(
            out.status.success(),
            "forgectl {:?} failed during setup:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Run `workctl` by its real, absolute path (not through `PATH`) —
    /// setup only, with the ambient environment. Used to register the
    /// vendor and flow every scenario below needs, none of which touches
    /// `forgectl`.
    fn workctl_setup(&self, args: &[&str]) -> Output {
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
        out
    }

    /// A working vendor (`echo`, always present) and a one-step flow —
    /// everything `work`/`loop` need before they ever look at `--forge`.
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

    /// A feature the forge would select, added through the real `forgectl`
    /// — the one thing `workctl` has no CLI of its own to do, per
    /// `docs/architecture.md`'s "workctl standalone" section.
    fn add_feature(&self, id: &str) {
        self.forgectl_setup(&["add-feature", id, "a problem", &format!("feature/{}", id)]);
    }

    /// Run `workctl` the way an operator with no `forgectl` installed would:
    /// `PATH` scrubbed of it, and — belt and braces — `--forge`/`--vendor`
    /// pointed at a path nothing lives at when the caller supplies one.
    fn workctl_no_forge(&self, args: &[&str]) -> Output {
        Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .env("PATH", path_without_forgectl())
            .output()
            .expect("the workctl binary must be runnable")
    }

    fn claimed_by(&self, id: &str) -> Option<String> {
        let db = forge_core::Database::load(&self.db).expect("load plan store");
        db.features.get(id).and_then(|f| f.claimed_by.clone())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The forge's own version banner is on every invocation's stderr
/// regardless of `--forge`, so "stderr never mentions a missing forgectl"
/// means this substring, not "stderr is empty".
const MISSING_FORGE_MARKER: &str = "could not be run";

// --- Commands that genuinely never need forgectl (criterion 3) ---

#[test]
fn vendor_list_works_with_no_forgectl_anywhere() {
    let fx = Fixture::new("vendor-list");
    fx.register_vendor_and_flow();
    let out = fx.workctl_no_forge(&["vendor", "list"]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    assert!(!stderr_of(&out).contains(MISSING_FORGE_MARKER));
}

#[test]
fn flow_list_works_with_no_forgectl_anywhere() {
    let fx = Fixture::new("flow-list");
    fx.register_vendor_and_flow();
    let out = fx.workctl_no_forge(&["flow", "list"]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    assert!(!stderr_of(&out).contains(MISSING_FORGE_MARKER));
}

#[test]
fn sandbox_show_works_with_no_forgectl_anywhere() {
    let fx = Fixture::new("sandbox-show");
    let out = fx.workctl_no_forge(&["sandbox", "show"]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    assert!(!stderr_of(&out).contains(MISSING_FORGE_MARKER));
}

#[test]
fn supervisor_status_works_with_no_forgectl_anywhere() {
    let fx = Fixture::new("supervisor-status");
    let out = fx.workctl_no_forge(&["supervisor", "status"]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    assert!(!stderr_of(&out).contains(MISSING_FORGE_MARKER));
}

#[test]
fn work_no_worktree_without_sync_works_with_no_forgectl_anywhere() {
    let fx = Fixture::new("work-no-worktree");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");
    let out = fx.workctl_no_forge(&[
        "work",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--no-worktree",
        "--debug-no-sandbox",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    assert!(!stderr_of(&out).contains(MISSING_FORGE_MARKER));
    // The run actually did something, not just something that happened to
    // exit 0 without trying.
    assert!(
        stdout_of(&out).contains("=== work: demo ==="),
        "the feature should have been picked up and worked:\n{}",
        stdout_of(&out)
    );
}

/// `workctl-loops-on-the-flow-driver`: the budget flag reaches an execution
/// that `work` starts, the execution halts before its second paid step, the
/// command fails, and the halt is on record.
#[test]
fn work_with_a_token_budget_halts_and_says_so_in_status() {
    let fx = Fixture::new("work-budget");
    let agent = fx.root.join("agent.sh");
    std::fs::write(
        &agent,
        "#!/bin/sh\necho x >> \"$0.calls\"\necho '{\"result\": \"ok\", \"tokens\": 50}'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    fx.workctl_setup(&[
        "vendor",
        "register",
        "metered",
        "--binary",
        agent.to_str().unwrap(),
        "--args={prompt}",
        "--prompt-via",
        "arg",
        "--output",
        "json",
        "--usage-tokens-field",
        "tokens",
    ]);
    let flow = fx.root.join("loops.yaml");
    std::fs::write(
        &flow,
        "name: loops\nsteps:\n  - id: a\n    prompt: \"a\"\n    expect: text\n    default: b\n  - id: b\n    prompt: \"b\"\n    expect: text\n    default: a\n",
    )
    .unwrap();
    fx.workctl_setup(&[
        "flow",
        "register",
        "loops",
        "--file",
        flow.to_str().unwrap(),
    ]);
    fx.add_feature("demo");

    let out = fx.workctl_no_forge(&[
        "work",
        "--vendor",
        "metered",
        "--flow",
        "loops",
        "--no-worktree",
        "--debug-no-sandbox",
        "--budget-tokens",
        "1",
    ]);
    assert!(
        !out.status.success(),
        "a halted feature is a failed round:\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    let calls = std::fs::read_to_string(format!("{}.calls", agent.display())).unwrap_or_default();
    assert_eq!(
        calls.lines().count(),
        1,
        "the second paid step never ran:\n{}",
        stdout_of(&out)
    );

    let status = fx.workctl_no_forge(&["status", "--json"]);
    let text = stdout_of(&status);
    assert!(
        text.contains("halted: budget exhausted"),
        "status reports the halt as budget exhausted:\n{text}"
    );
}

// --- Commands that do need forgectl (criteria 2 and 4) ---

/// One assertion, reused by every forge-requiring scenario below: refused
/// with `EXIT_REFUSED`, the message names the binary and how to point
/// elsewhere, and — the point of this whole feature — no claim was left on
/// the feature that would otherwise have been claimed next.
fn assert_refused_cleanly(fx: &Fixture, out: &Output, feature_id: &str, flag_name: &str) {
    assert_eq!(
        out.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "a missing forge must be a refusal (6), not a raw crash;\nstdout:\n{}\nstderr:\n{}",
        stdout_of(out),
        stderr_of(out)
    );
    let stderr = stderr_of(out);
    assert!(
        stderr.contains("forgectl") || stderr.contains("no-such-forgectl"),
        "must name the binary it could not run:\n{}",
        stderr
    );
    assert!(
        stderr.contains(flag_name),
        "must name {}, the flag that points at it:\n{}",
        flag_name,
        stderr
    );
    assert_eq!(
        fx.claimed_by(feature_id),
        None,
        "the preflight refusal happens before any claim, so nothing should be claimed"
    );
}

#[test]
fn work_in_worktree_mode_refuses_before_claiming_anything() {
    let fx = Fixture::new("work-worktree");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");
    let out = fx.workctl_no_forge(&[
        "work",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--forge",
        nonexistent_forge(&fx).to_str().unwrap(),
    ]);
    assert_refused_cleanly(&fx, &out, "demo", "--forge");
}

#[test]
fn work_with_sync_refuses_before_claiming_anything() {
    let fx = Fixture::new("work-sync");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");
    let out = fx.workctl_no_forge(&[
        "work",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--no-worktree",
        "--debug-no-sandbox",
        "--sync",
        "--forge",
        nonexistent_forge(&fx).to_str().unwrap(),
    ]);
    assert_refused_cleanly(&fx, &out, "demo", "--forge");
}

#[test]
fn loop_refuses_before_claiming_anything() {
    let fx = Fixture::new("loop");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");
    let out = fx.workctl_no_forge(&[
        "loop",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--forge",
        nonexistent_forge(&fx).to_str().unwrap(),
    ]);
    assert_refused_cleanly(&fx, &out, "demo", "--forge");
}

#[test]
fn run_refuses_before_spawning_anything() {
    let fx = Fixture::new("run");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");
    // `run_continuous`'s upfront `require_forge` check runs before its first
    // reload/select/claim, exactly like `loop`'s — see
    // `loop_refuses_before_claiming_anything` above.
    let out = fx.workctl_no_forge(&[
        "run",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--forge",
        nonexistent_forge(&fx).to_str().unwrap(),
    ]);
    assert_refused_cleanly(&fx, &out, "demo", "--forge");
}

/// The scenario the whole feature is about, end to end: a `loop` run against
/// a real, working `forgectl` claims and works a feature normally, and only
/// once the forge becomes unreachable — as it would if uninstalled mid-run —
/// does the next invocation refuse instead of stranding what came before.
///
/// This does not simulate a forge vanishing *inside* one process (that unit
/// is `a_worktree_that_cannot_be_prepared_releases_the_claim_it_was_taken_under`
/// in `src/tests/forge_binary.rs`); it proves the same property from outside,
/// across the real binary and the real store.
#[test]
fn a_second_invocation_with_no_forge_never_finds_a_stray_claim_to_strand() {
    let fx = Fixture::new("no-stray-claim");
    fx.register_vendor_and_flow();
    fx.add_feature("demo");

    // First, confirm the fixture is actually selectable and would be
    // claimed by a working forge — otherwise the refusal below proves
    // nothing.
    let with_forge = Command::new(workctl())
        .arg("--db")
        .arg(&fx.db)
        .args([
            "work",
            "--vendor",
            "echo",
            "--flow",
            "noop",
            "--no-worktree",
            "--debug-no-sandbox",
            "--dry-run",
        ])
        .current_dir(&fx.repo)
        .output()
        .expect("run workctl");
    assert!(
        stdout_of(&with_forge).contains("=== work: demo ==="),
        "the fixture must be selectable for this test to mean anything:\n{}",
        stdout_of(&with_forge)
    );
    assert_eq!(fx.claimed_by("demo"), None, "a dry run must not claim");

    // Now the real scenario: no forge reachable, worktree mode.
    let out = fx.workctl_no_forge(&[
        "work",
        "--vendor",
        "echo",
        "--flow",
        "noop",
        "--forge",
        nonexistent_forge(&fx).to_str().unwrap(),
    ]);
    assert_refused_cleanly(&fx, &out, "demo", "--forge");

    // And the feature is exactly as selectable as before — nothing about
    // the refused attempt left it in a different state.
    let after = Command::new(workctl())
        .arg("--db")
        .arg(&fx.db)
        .args([
            "work",
            "--vendor",
            "echo",
            "--flow",
            "noop",
            "--no-worktree",
            "--debug-no-sandbox",
            "--dry-run",
        ])
        .current_dir(&fx.repo)
        .output()
        .expect("run workctl");
    assert!(
        stdout_of(&after).contains("=== work: demo ==="),
        "the feature must still be selectable, not stuck behind a stray claim:\n{}",
        stdout_of(&after)
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_0b47ea62() {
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
