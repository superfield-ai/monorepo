//! `workctl-round-outcomes-honest`, end to end against the built `workctl`.
//!
//! On 23 October 2026 a round that replied DONE naming the previous round's
//! commit, with no new commit, still ran sync and a 17-minute CI run, and the
//! CI failure that would have told the agent what to fix never reached it.
//!
//! The agent is a shell script that does what a mode file says: commit or
//! not, reply DONE or BLOCKED. It keeps every prompt it is given. The forge is
//! a shell script that logs every call. No Docker and no live model.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

const BRANCH: &str = "feature/f";

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
    forge: PathBuf,
    forge_log: PathBuf,
    /// `XDG_STATE_HOME` of every run, so the CI log root is known.
    state: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "workctl-round-outcomes-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let fx = Fixture {
            db: root.join("repo.plan"),
            forge: root.join("fake-forge"),
            forge_log: root.join("forge-calls"),
            state: root.join("state"),
            repo,
            root,
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh(&format!("echo '# fixture' > README.md && git add -A && git commit -qm init && git checkout -qb {BRANCH}"));
        write_executable(
            &fx.forge,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \"$1\" in\nfind-worktree) echo \"$2: no worktree found\" ;;\nesac\nexit 0\n",
                log = fx.forge_log.display()
            ),
        );
        let agent = fx.root.join("agent");
        write_executable(
            &agent,
            &format!(
                "#!/bin/sh\n\
                 [ \"$1\" = --version ] && exit 0\n\
                 n=$(ls '{root}/prompts' 2>/dev/null | wc -l)\n\
                 mkdir -p '{root}/prompts'\n\
                 cat > '{root}/prompts/'$((n + 1))\n\
                 case \"$(cat '{root}/mode')\" in\n\
                 commit) echo \"$n\" >> work.txt; git add work.txt; git commit -qm \"round $n\"; echo \"DONE $(git rev-parse --short HEAD), files: work.txt\" ;;\n\
                 blocked) printf 'Read the docs.\\n\\nBLOCKED: the work needs an owner decision on the %s\\n' \"$(printf 'x%.0s' $(seq 1 150))\" ;;\n\
                 *) echo \"DONE $(git rev-parse --short HEAD), files: work.txt\" ;;\n\
                 esac\n",
                root = fx.root.display()
            ),
        );
        fx.workctl_ok(&[
            "vendor",
            "register",
            "agent",
            "--binary",
            agent.to_str().unwrap(),
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
        let flow = fx.root.join("develop.yaml");
        std::fs::write(&flow, "name: develop\nsteps:\n  - id: build\n    prompt: \"Implement {{feature.id}}.\"\n    expect: text\n").unwrap();
        fx.workctl_ok(&[
            "flow",
            "register",
            "develop",
            "--file",
            flow.to_str().unwrap(),
        ]);
        fx.add_feature(|_| {});
        fx
    }

    fn sh(&self, script: &str) {
        let out = Command::new("sh")
            .args(["-c", script])
            .current_dir(&self.repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "`{script}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(workctl());
        cmd.arg("--db")
            .arg(&self.db)
            .current_dir(&self.repo)
            .env("XDG_STATE_HOME", &self.state);
        cmd
    }

    fn workctl_ok(&self, args: &[&str]) {
        let out = self.command().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "workctl {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn add_feature(&self, edit: impl FnOnce(&mut forge_core::Feature)) {
        let mut db = forge_core::Database::load(&self.db).unwrap_or_default();
        let mut feature = forge_core::Feature {
            id: "f".to_string(),
            problem: "a feature for the round-outcome tests".to_string(),
            branch_name: BRANCH.to_string(),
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
            expected_touchpoints: vec!["work.txt".to_string()],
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
        };
        edit(&mut feature);
        db.features.remove("f");
        db.add_feature(feature);
        db.save(&self.db).unwrap();
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.root.join("mode"), mode).unwrap();
    }

    fn work(&self) -> Output {
        self.command()
            .args([
                "work",
                "--feature",
                "f",
                "--vendor",
                "agent",
                "--flow",
                "develop",
                "--sync",
                "--no-worktree",
                "--debug-no-sandbox",
                "--forge",
            ])
            .arg(&self.forge)
            .output()
            .unwrap()
    }

    fn syncs(&self) -> usize {
        std::fs::read_to_string(&self.forge_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("sync-all"))
            .count()
    }

    fn prompt(&self, n: usize) -> String {
        std::fs::read_to_string(self.root.join("prompts").join(n.to_string())).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match Command::new(path).arg("--version").output() {
            Ok(_) => return,
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("{} must be runnable: {}", path.display(), e),
        }
    }
    panic!("{} never became runnable", path.display());
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The path a `[full reply: <path>]` log note names.
fn reply_path(log: &str) -> PathBuf {
    let start = log
        .find("[full reply: ")
        .expect("the reply line names the full reply")
        + "[full reply: ".len();
    let end = log[start..].find(']').unwrap();
    PathBuf::from(&log[start..start + end])
}

#[test]
fn a_done_round_with_no_new_commit_runs_no_sync_and_a_committing_round_does() {
    let fx = Fixture::new("done-no-commit");
    fx.mode("done");
    let out = fx.work();
    let log = text(&out);
    assert!(
        !out.status.success(),
        "a round that earned nothing must not report success:\n{log}"
    );
    assert!(
        log.contains("no progress: the agent replied DONE with no commit beyond"),
        "{log}"
    );
    assert_eq!(
        fx.syncs(),
        0,
        "no sync and so no CI for a DONE that added no commit:\n{log}"
    );

    fx.mode("commit");
    let out = fx.work();
    let log = text(&out);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("round: new commit"), "{log}");
    assert_eq!(
        fx.syncs(),
        1,
        "a round that committed earns its sync:\n{log}"
    );
}

#[test]
fn a_blocked_reply_runs_no_sync_and_its_full_reply_is_kept_where_the_log_and_status_say() {
    let fx = Fixture::new("blocked");
    fx.mode("blocked");
    let out = fx.work();
    let log = text(&out);
    assert!(!out.status.success(), "{log}");
    assert!(
        log.contains("no progress: the agent replied BLOCKED: the work needs an owner decision"),
        "{log}"
    );
    assert_eq!(fx.syncs(), 0, "a BLOCKED round must not sync:\n{log}");

    let path = reply_path(&log);
    let reply = std::fs::read_to_string(&path).unwrap();
    assert!(
        reply.contains(&"x".repeat(150)),
        "the stored reply is the whole reply, not the log's first line"
    );
    assert!(reply.starts_with("Read the docs."), "{reply}");

    let status = fx.command().arg("status").output().unwrap();
    let status = text(&status);
    assert!(status.contains("Last replies:"), "{status}");
    assert!(
        status.contains(&path.display().to_string()),
        "workctl status must name the reply's path:\n{status}"
    );
}

#[test]
fn a_run_round_with_no_new_commit_counts_toward_the_no_progress_limit_and_starts_no_ci() {
    let fx = Fixture::new("run-no-commit");
    fx.mode("done");
    let out = fx
        .command()
        .args([
            "run",
            "--vendor",
            "agent",
            "--flow",
            "develop",
            "--no-worktree",
            "--debug-no-sandbox",
            "--max-stalls",
            "1",
            "--idle-timeout",
            "1",
            "--work-timeout",
            "60",
            "--limit",
            "1",
            "--max-idle",
            "2",
            "--forge",
        ])
        .arg(&fx.forge)
        .env("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX", "1")
        .output()
        .unwrap();
    let log = text(&out);
    assert!(
        log.contains("[run] f made no progress (1/1): no progress: the agent replied DONE with no commit beyond"),
        "the round must count toward the no-progress limit:\n{log}"
    );
    assert!(log.contains("[run] f needs an operator"), "{log}");
    assert_eq!(fx.syncs(), 0, "no sync and so no CI:\n{log}");
}

#[test]
fn the_next_round_after_a_ci_failure_is_told_the_failing_test_and_its_assertion() {
    let fx = Fixture::new("ci-failure");
    let run = "20261023T220505Z-f";
    let day = fx
        .state
        .join("forgectl")
        .join("repo")
        .join("logs")
        .join("ci")
        .join("2026")
        .join("10")
        .join("23");
    std::fs::create_dir_all(&day).unwrap();
    let mut body = String::new();
    // Compile noise first, as a real run has: past the 4000 characters
    // `ci_output` keeps, so the failure is only in the log.
    for n in 0..200 {
        body.push_str(&serde_json::json!({"kind": "stdout", "line": format!("   Compiling crate-{n} v0.1.0")}).to_string());
        body.push('\n');
    }
    for line in [
        "test plugin_version_check::this_repository_satisfies_the_invariant ... FAILED",
        "failures:",
        "---- plugin_version_check::this_repository_satisfies_the_invariant stdout ----",
        "thread 'plugin_version_check::this_repository_satisfies_the_invariant' panicked at ctl/tests/plugin_version_check.rs:477:5:",
        "bump \"version\" in plugins/forgectl/.claude-plugin/plugin.json",
        "test result: FAILED. 430 passed; 1 failed",
    ] {
        body.push_str(&serde_json::json!({"kind": "stdout", "line": line}).to_string());
        body.push('\n');
    }
    std::fs::write(day.join(format!("{run}.jsonl")), body).unwrap();
    fx.add_feature(|f| {
        f.ci_run_id = Some(run.to_string());
        f.ci_head_sha = Some("a7f814d2bd4542a6".to_string());
        f.ci_output = Some("   Compiling crate-0 v0.1.0\n".to_string());
    });

    fx.mode("commit");
    let out = fx.work();
    let log = text(&out);
    let prompt = fx.prompt(1);
    assert!(prompt.starts_with("Implement f."), "{prompt}\n{log}");
    assert!(
        prompt.contains("CI failed on a7f814d2bd45"),
        "{prompt}\n{log}"
    );
    assert!(
        prompt.contains("- plugin_version_check::this_repository_satisfies_the_invariant"),
        "the failing test's name must be in the next round's prompt:\n{prompt}"
    );
    assert!(
        prompt.contains("panicked at ctl/tests/plugin_version_check.rs:477:5"),
        "{prompt}"
    );
    assert!(
        prompt.contains("bump \"version\" in plugins/forgectl/.claude-plugin/plugin.json"),
        "{prompt}"
    );
}
