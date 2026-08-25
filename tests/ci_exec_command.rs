//! `fctl ci-exec` as a caller over ssh meets it: the real binary, a repository
//! with no plan store anywhere near it, and the step definition on stdin.
//!
//! The library tests in `forge_ci::exec` already cover what the executor does.
//! What only the process can show is the property the whole command exists for
//! — that it answers **without a plan**. So every test here runs in a scratch
//! git repository that has never been `fctl`-managed, and asserts afterwards
//! that none appeared: `git rev-parse` for the tree, a directory listing for
//! the store. A library call cannot make that claim, because the decision it
//! rests on is the position of one arm inside `run()`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// From `forge_core::exit`: 6 is a refusal — checked, said no, did nothing.
/// Repeated as a literal because 6 is the part a dispatcher depends on.
const REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("forgectl-ci-exec-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A one-commit repository, and the three node-local directories `ci-exec`
/// writes in. Nothing here is a plan store, and nothing creates one.
struct Node {
    root: PathBuf,
}

impl Node {
    fn new(name: &str) -> Node {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "."]);
        git(&repo, &["config", "user.email", "t@example.invalid"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("marker.txt"), "committed\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        Node { root }
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn head(&self) -> String {
        String::from_utf8_lossy(&git(&self.repo(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string()
    }

    /// The flags a local caller would otherwise get from this node's config.
    /// Named explicitly so the test's temp directory is the only thing touched.
    fn roots(&self) -> Vec<String> {
        vec![
            "--log-root".to_string(),
            self.root.join("logs").display().to_string(),
            "--work-root".to_string(),
            self.root.join("work").display().to_string(),
            "--slot-dir".to_string(),
            self.root.join("slots").display().to_string(),
        ]
    }

    /// Run `fctl ci-exec …` from inside the repository, with `definition` piped
    /// in on stdin — which is exactly the shape
    /// `ssh node 'cd repo && fctl ci-exec --sha … --step -' < step.yaml` takes.
    fn ci_exec(&self, definition: &str, extra: &[&str]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fctl"))
            .arg("ci-exec")
            .args(extra)
            .args(self.roots())
            .current_dir(self.repo())
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT")
            .env_remove("FORGECTL_DB")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the fctl binary must be runnable");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(definition.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// What this test file exists to assert: no plan store was created, here or
    /// at the sibling path `--db` defaults to.
    fn assert_no_plan_store(&self) {
        for candidate in [
            self.repo().join("plan.yaml"),
            self.root.join("repo.plan"),
            self.root.join("repo.plan.git"),
        ] {
            assert!(
                !candidate.exists(),
                "ci-exec created {}, so it is not stateless",
                candidate.display()
            );
        }
        // `git status` stays empty too: a run that committed anything into the
        // repository would show here. (The store-consulted check lives on the
        // caller, in `assert_never_looked_for_a_plan`, because only the process
        // output can show it.)
        let status = git(&self.repo(), &["status", "--porcelain"]);
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "ci-exec left the repository dirty: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The command never went looking for a plan, either.
///
/// `run()` prints `No plan found at <path> — starting from an empty one.` on
/// stderr just before it loads the store, for every command that reaches that
/// far. `ci-exec` is answered above it, so the line is absent — and its absence
/// is the only externally visible proof of *where* the arm sits, which no
/// library test can give.
fn assert_never_looked_for_a_plan(out: &Output) {
    assert!(
        !stderr(out).contains("No plan found"),
        "ci-exec reached the store load: {}",
        stderr(out)
    );
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

/// Criterion 6: one machine can be handed `(sha, step, image)` over a pipe and
/// answer, with nothing of this project's bookkeeping on it.
///
/// Two phases, because a green answer alone cannot tell "it ran the step" from
/// "it never looked": the passing step's own command is `test -f marker.txt`
/// against a file that only exists inside a checkout of the sha, and the second
/// phase makes the same call produce `failure`.
#[test]
fn a_node_with_no_plan_runs_a_step_from_stdin_and_says_what_it_concluded() {
    let node = Node::new("stdin");
    let head = node.head();

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run:\n      - test -f marker.txt\n      - echo ok\n",
        &[
            "--sha",
            &head,
            "--step",
            "-",
            "--image",
            "ghcr.io/example/ci:1",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("conclusion=success"),
        "stdout={}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains(&head),
        "the answer names the sha it judged: {}",
        stdout(&out)
    );
    // The banner names the build on stderr and the answer is on stdout; a
    // caller redirecting stdout must get only the answer.
    assert!(
        !stdout(&out).contains("superfield"),
        "the version banner must stay off stdout: {}",
        stdout(&out)
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);

    // A red step is an answer, not an error: exit 0 with the conclusion on
    // stdout, the same reading `run-ci` makes of a failing gate.
    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: exit 5\n",
        &["--sha", &head, "--step", "-"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=failure"),
        "stdout={}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("exit=5"), "stdout={}", stdout(&out));
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// The JSON form, which is what the pull worker in a later phase reads. Same
/// two conclusions, and the fields a scheduler needs to record a result.
///
/// The step's command is `pwd`, so the report also settles *where* it ran: the
/// answer has to be under `--work-root` and not the repository the caller was
/// standing in. Running in the caller's own directory would pass every other
/// assertion in this file — `marker.txt` is committed, so it is present in both
/// places — which is why the check is a path comparison and not a file test.
#[test]
fn the_json_report_carries_the_conclusion_and_where_the_log_went() {
    let node = Node::new("json");
    let head = node.head();
    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: pwd\n",
        &["--sha", &head, "--step", "-", "--json"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(stdout(&out).trim())
        .unwrap_or_else(|e| panic!("stdout is not JSON ({}): {}", e, stdout(&out)));
    assert_eq!(report["ran"], serde_json::json!(true));
    assert_eq!(report["conclusion"], serde_json::json!("success"));
    assert_eq!(report["sha"], serde_json::json!(head));
    assert_eq!(report["step"], serde_json::json!("gates"));
    assert_eq!(report["exit_code"], serde_json::json!(0));
    assert_eq!(report["cleaned_up"], serde_json::json!(true));

    // Where it ran: a throwaway worktree under --work-root, which is neither
    // the repository nor anywhere the caller was standing.
    let work_root = node.root.join("work");
    let ran_in = report["outcome"]["stdout"]
        .as_str()
        .expect("the outcome carries what the command printed")
        .trim()
        .to_string();
    assert!(
        Path::new(&ran_in).starts_with(&work_root),
        "the step ran in {} rather than under the work root {}",
        ran_in,
        work_root.display()
    );
    assert_ne!(
        Path::new(&ran_in).canonicalize().ok(),
        node.repo().canonicalize().ok(),
        "the step ran in the caller's repository instead of a worktree of the sha"
    );
    assert!(
        !Path::new(&ran_in).exists(),
        "the throwaway worktree {} is still on disk",
        ran_in
    );

    let log = report["log"].as_str().expect("a log path");
    let text = std::fs::read_to_string(log).expect("the log the report names exists");
    assert!(text.contains("\"kind\":\"run_end\""), "{}", text);
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 2 at the command line: forgectl refuses a prompt step, and says
/// where that kind lives instead of failing obscurely.
#[test]
fn a_prompt_step_is_refused_with_the_kind_named() {
    let node = Node::new("prompt");
    let head = node.head();
    let out = node.ci_exec(
        "name: t\nsteps:\n  - id: ask\n    prompt: what broke?\n",
        &["--sha", &head, "--step", "-"],
    );
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    let said = stderr(&out);
    assert!(said.contains("prompt"), "{}", said);
    assert!(said.contains("workctl"), "{}", said);
    assert!(
        !node.root.join("logs").exists() && !node.root.join("work").exists(),
        "a refused step must cost the node nothing"
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 3, stated as a refusal so it cannot rot: naming a plan store is an
/// error rather than an ignored flag, because a caller who passed one believes
/// something about this command that is not true.
#[test]
fn naming_a_plan_store_is_refused() {
    let node = Node::new("db-flag");
    let head = node.head();
    let store = node.root.join("some-plan");
    let out = Command::new(env!("CARGO_BIN_EXE_fctl"))
        .arg("--db")
        .arg(&store)
        .args(["ci-exec", "--sha", &head, "--step", "-"])
        .current_dir(node.repo())
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .output()
        .expect("the fctl binary must be runnable");
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    assert!(stderr(&out).contains("no --db"), "{}", stderr(&out));
    assert!(
        !store.exists(),
        "the refusal must not have bootstrapped {}",
        store.display()
    );
}

/// Criterion 4 through the process: with the node's one slot already held by
/// another `ci-exec`, the second answers busy immediately and exits 6, so a
/// dispatcher can turn to a different node. Two-phase — the same call succeeds
/// once the holder is gone.
#[test]
fn a_full_node_answers_busy_and_the_slot_comes_back() {
    let node = Node::new("busy");
    let head = node.head();
    let definition = "name: ci\nsteps:\n  - id: gates\n    run: sleep 5\n";

    let mut holder = Command::new(env!("CARGO_BIN_EXE_fctl"))
        .arg("ci-exec")
        .args(["--sha", &head, "--step", "-", "--slots", "1"])
        .args(node.roots())
        .current_dir(node.repo())
        .env_remove("FORGECTL_AGENT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the fctl binary must be runnable");
    holder
        .stdin
        .as_mut()
        .unwrap()
        .write_all(definition.as_bytes())
        .unwrap();
    drop(holder.stdin.take());

    // Wait for the slot to actually be held before asking for it: otherwise a
    // `busy` here could just mean the holder had not started yet, and a
    // `success` could mean it had already finished.
    let slot = node.root.join("slots").join("slot-0");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if std::fs::read_to_string(&slot)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(slot.exists(), "the holder never took a slot");

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &["--sha", &head, "--step", "-", "--slots", "1"],
    );
    assert_eq!(
        out.status.code(),
        Some(REFUSED),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert!(stdout(&out).contains("busy 1/1"), "stdout={}", stdout(&out));

    let held = holder.wait_with_output().unwrap();
    assert_eq!(held.status.code(), Some(0), "stderr={}", stderr(&held));

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &["--sha", &head, "--step", "-", "--slots", "1"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=success"),
        "the slot must come back when its holder exits: {}",
        stdout(&out)
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}
