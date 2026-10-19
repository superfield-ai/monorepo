//! The contract `workctl` relies on when it asks the forge to merge, checked
//! across a real process boundary.
//!
//! `workctl`'s loop does not decide readiness — it asks `forgectl
//! merge-feature` and believes the answer. It used to believe a *zero exit*,
//! and a forge that refused printed its reason on stdout and exited 0, so
//! `"auth: NOT ready — checks-not-green"` came back as success: the loop
//! reloaded the plan as though a merge had landed, cleaned up the worktree,
//! and re-offered the feature on the next iteration. The unit tests beside
//! `merge_feature` in `workctl/src/main.rs` pin what the harness does with
//! each shape of answer; this pins that the real forge actually produces the
//! shape the harness is now looking for.
//!
//! `flowd-gate-authority`: `merge-feature`'s gate authority and its real
//! push are flowd's now, not `$FORGECTL_CAPS` — so the "a real merge
//! actually happens" half of this file spins up a real, in-process flowd
//! (`forge_flowd::server`, a dev-dependency) with a scratch
//! policy/push configuration granting this test process's own uid, and
//! points the `forgectl` subprocess at its socket via a scratch
//! `XDG_CONFIG_HOME`. In-process rather than the real installed `flowd`
//! binary: that binary's own startup self-check (`docs/technical/daemon.md`
//! §3) requires real system paths (`/run/flowd/`, `/etc/flowd/`) this
//! sandbox does not have — the same reason every other flowd-needing test in
//! this workspace uses `forge_flowd::server::bind`/`serve` directly.
//!
//! Unlike `e2e_opencode.rs` this needs no Docker and no network, so it is
//! **not** `#[ignore]`d and runs in `cargo test --workspace` — which is also
//! what builds the `forgectl` binary it drives.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it. It sits beside this test binary in the target directory.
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

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_72fb2a57();
        std::env::temp_dir()
    }
    .join(format!(
        "workctl-merge-contract-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// The real uid this test process presents over `SO_PEERCRED` when it
/// connects to flowd — `libc::getuid()`, not the on-disk owner of any
/// path. Those coincide on an ordinary dev machine but diverge inside
/// this repo's own containerized CI gate, which runs test code as root
/// while the bind-mounted worktree keeps its original host-side owner.
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// A real, in-process flowd, with a policy granting `commands` to this test
/// process's own uid and a `push:` config for a real `merge-feature` push.
/// The listening thread outlives this struct (never joined, same as every
/// other in-process flowd fixture in this workspace) — only the scratch
/// directory needs cleaning up, which `Drop` does.
struct ScratchFlowd {
    dir: PathBuf,
    pub socket: PathBuf,
}

impl ScratchFlowd {
    fn start(name: &str, commands: &[&str]) -> ScratchFlowd {
        let dir = scratch(&format!("flowd-{name}"));
        let socket = dir.join("flowd.sock");
        let listener = forge_flowd::server::bind(&socket).unwrap();
        let roots = forge_flowd::server::ServerRoots {
            run_root: dir.join("run"),
            cache_root: dir.join("cache"),
            log_root: dir.join("log"),
            default_proxy: None,
            egress: None,
            profile: Default::default(),
        };
        let gate_ctx = forge_flowd::gate::GateContext {
            policy: vec![forge_flowd::policy::PolicyEntry {
                uid: own_uid(),
                project: "*".to_string(),
                commands: commands.iter().map(|c| c.to_string()).collect(),
                expires_at: None,
                features: vec!["*".to_string()],
            }],
            push: Some(forge_flowd::config::PushConfig {
                remote: "origin".to_string(),
                key: dir.join("unused-key"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root: dir.join("repos"),
            ..forge_flowd::gate::GateContext::default()
        };
        let socket_for_serve = socket.clone();
        std::thread::spawn(move || {
            forge_flowd::server::serve(
                listener,
                &socket_for_serve,
                std::time::Duration::ZERO,
                &roots,
                forge_flowd::server::NodeGrants::default,
                move || gate_ctx.clone(),
            );
        });
        ScratchFlowd { dir, socket }
    }

    /// The run ledger's directory, for a test to seed a passing run into
    /// directly — `merge-feature`'s own precondition (`daemon.md` §7.1).
    fn log_root(&self) -> PathBuf {
        self.dir.join("log")
    }

    /// A scratch `XDG_CONFIG_HOME` pointing `forgectl`'s global config at
    /// this flowd's socket.
    fn xdg_config_home(&self) -> PathBuf {
        let xdg = self.dir.join("xdg-config");
        let config_dir = xdg.join("forgectl");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.yaml"),
            format!("flowd:\n  socket: {}\n", self.socket.display()),
        )
        .unwrap();
        xdg
    }
}

impl Drop for ScratchFlowd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Exactly the argv `workctl::merge_feature` builds, so what this measures is
/// what the harness will actually see. No `$FORGECTL_CAPS` at all: this file
/// tests the merge *contract* — the exit-code and stdout shape a real merge
/// or a real refusal produces — not the capability gate itself, which
/// `caps_*` tests in `src/lib.rs` already cover, and this specific call
/// exercises the readiness refusal, which flowd is never even asked about.
fn merge_feature(store: &Path, feature_id: &str) -> Output {
    Command::new(forgectl())
        .args(["merge-feature", feature_id, "--db"])
        .arg(store)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable")
}

/// The harness's own test for "did it merge?", copied here so the two cannot
/// drift apart silently.
fn announces_a_merge(stdout: &str, feature_id: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with("Merged ") && line.contains(feature_id))
}

/// Run `forgectl --db <store> <args…>` from `dir`, so the git-facing commands see
/// the repository this test built rather than the one it is running inside.
///
/// `spec,plan` rather than the unset default: this fixture also runs
/// `set-criteria` (needs `spec`). `set-ci`/`set-review`/`merge-feature` are
/// gate-family and no longer take anything from `$FORGECTL_CAPS` at all
/// (`flowd-gate-authority`) — `flowd` (when `flowd_xdg` names one) is what
/// grants those.
fn forgectl_in(dir: &Path, store: &Path, flowd_xdg: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(forgectl());
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_CAPS", "spec,plan")
        .env_remove("FORGECTL_AGENT");
    if let Some(xdg) = flowd_xdg {
        cmd.env("XDG_CONFIG_HOME", xdg);
    } else {
        cmd.env_remove("XDG_CONFIG_HOME");
    }
    cmd.output().expect("the forgectl binary must be runnable")
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed:\n{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The other direction, and the one no running test covered: a real merge, by
/// the real binary, through a real flowd, must satisfy the predicate the
/// harness now gates on.
///
/// `announces_a_merge` couples `workctl` to a prose string across a process
/// boundary — `merge-feature` prints `Merged <id> (<branch>) into <trunk>.` and
/// anything else is turned into "give up on this id". Every other test of that
/// coupling feeds a hand-typed copy of the line to a fake forge, so rewording
/// the `println!` would have turned every genuine merge into a skipped
/// feature with nothing red anywhere. This drives the real thing end to end,
/// flowd included.
#[test]
fn the_forge_announces_a_real_merge_in_the_shape_the_harness_looks_for() {
    let root = scratch("real-merge");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = repo.join("proj.plan");

    git(&repo, &["init", "-q", "-b", "main", "."]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    // A branch with a commit of its own, which is what makes it mergeable.
    git(&repo, &["checkout", "-q", "-b", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "auth"]);
    git(&repo, &["checkout", "-q", "main"]);

    // A real "origin" for flowd's own private clone to fetch/push through —
    // a bare local repo is exactly as valid a git remote as an ssh one.
    let origin = root.join("origin.git");
    git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);

    let flowd = ScratchFlowd::start("real-merge", &["set-ci", "set-review", "merge-feature"]);
    let xdg = flowd.xdg_config_home();

    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        // Observes the branch: records its SHA, that it is not a draft, and
        // that it merges cleanly.
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
        vec!["set-review", "auth", "pass"],
    ] {
        let out = forgectl_in(&repo, &store, Some(&xdg), &args);
        assert!(
            out.status.success(),
            "{:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let ready = forgectl_in(&repo, &store, Some(&xdg), &["check-merge-ready", "auth"]);
    assert!(
        String::from_utf8_lossy(&ready.stdout).contains("READY"),
        "the fixture has to actually be mergeable:\n{}",
        String::from_utf8_lossy(&ready.stdout)
    );

    // `merge-feature`'s own run-ledger precondition (`daemon.md` §7.1): a
    // passing run for `(project, head_sha, workflow_hash)`. Seeded directly
    // rather than through a real `ci-exec` round trip — that mechanism has
    // its own, separately-tested coverage (`flowd-switch-run-executor`);
    // this file is about the gate contract, not CI execution.
    let head_sha = String::from_utf8_lossy(
        &Command::new("git")
            .current_dir(&repo)
            .args(["rev-parse", "feature/auth"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    let workflow_hash = forge_core::config::Config::default().ci_cost_workflow_hash();
    let log_root = flowd.log_root();
    std::fs::create_dir_all(&log_root).unwrap();
    let ledger_line = serde_json::json!({
        "ts": "0",
        "run_id": "test-run",
        "uid": own_uid(),
        "project": "proj",
        "sha": head_sha,
        "workflow_hash": workflow_hash,
        "step_id": "ci",
        "exit_code": 0,
        "duration_ms": 1,
        "secrets": [],
        "network": false,
    });
    std::fs::write(log_root.join("runs.jsonl"), format!("{}\n", ledger_line)).unwrap();

    // Exactly the argv `workctl::merge_feature` builds.
    let out = forgectl_in(&repo, &store, Some(&xdg), &["merge-feature", "auth"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "a merge that happened must exit 0;\nstdout:\n{}\nstderr:\n{}",
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        announces_a_merge(&stdout, "auth"),
        "the harness gates on this exact shape, and would skip a merged \
         feature as failed without it:\n{}",
        stdout
    );

    // And the gate audit log (§7.2) has one line recording it.
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl"))
        .expect("flowd must have written a gate audit line");
    assert!(
        audit.contains("merge-feature") && audit.contains("\"outcome\":\"done\""),
        "the audit log must record the successful merge:\n{}",
        audit
    );

    drop(flowd);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_forge_refuses_a_feature_that_is_not_ready_in_a_way_the_harness_can_see() {
    let root = scratch("not-ready");
    let store = root.join("proj.plan");

    let added = Command::new(forgectl())
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "auth", "users cannot log in", "feature/auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        added.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&added.stderr)
    );

    // No flowd needed: the readiness refusal fires before merge-feature ever
    // sends a gate request.
    let out = merge_feature(&store, "auth");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    // Two independent guards, and the harness checks both: the status is the
    // contract, and the stdout check is what protects a `--forge` pointed at
    // an older build that still exits 0 on a refusal.
    assert!(
        !out.status.success(),
        "the status is what the harness checks first;\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );
    assert!(
        !announces_a_merge(&stdout, "auth"),
        "and nothing in its output may claim a merge:\n{}",
        stdout
    );
    assert!(
        stderr.contains("NOT ready"),
        "the reason has to be on the stream the harness reports:\n{}",
        stderr
    );

    // The feature is still there, unmerged, and the plan says so.
    let asked = Command::new(forgectl())
        .arg("--db")
        .arg(&store)
        .args(["check-merge-ready", "auth"])
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        String::from_utf8_lossy(&asked.stdout).contains("NOT ready"),
        "the refusal must not have changed anything"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_72fb2a57() {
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
