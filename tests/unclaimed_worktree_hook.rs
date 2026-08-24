//! What the Stop hook does about a feature worktree nobody has claimed.
//!
//! The failure it exists for: claiming is a side effect of the *pick* —
//! `select-next --claim`, `select-batch --claim`, `tick` — and none of those
//! take a feature id, while `ensure-worktree <id>`, the one command that does,
//! is a git operation that deliberately writes nothing to the ledger. So a
//! feature reached any other way is worked in a worktree while every other
//! session still reads it as free. On 2026-08-24 that ran for the better part
//! of an hour across three features at once, and nothing but an operator
//! reading the store by hand noticed.
//!
//! Shell-level on purpose. What is under test is
//! `claude-plugin/forgectl/scripts/trunk-clean-check.sh` — a script Claude Code
//! runs, whose whole contract is an exit code — and the two `fctl` commands it
//! reads are only correct together with the strings the script matches on.
//! Calling the Rust side directly would test neither the matching nor the
//! script, which is where every part of this feature lives.
//!
//! Every case here is two-phase. A test that only asserts "the hook let the
//! session end" cannot tell a working skip apart from a hook that never fires
//! at all, so each of those first drives the same worktree into the state that
//! *must* be refused and watches it refuse.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The script under test, resolved from this file: `cargo test` promises
/// nothing about the directory it runs us from.
fn hook() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("claude-plugin/forgectl/scripts/trunk-clean-check.sh")
}

/// A scratch root nothing else will touch. Pid-stamped because several test
/// binaries in this workspace run at once and a fixed path under the shared
/// temp directory is how tests here have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-unclaimed-hook-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("failed to run shell");
    assert!(
        out.status.success(),
        "`{}` failed: {}{}",
        script,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run one `fctl` command as `agent`, standing in `dir`.
///
/// `--db` is never omitted and the ambient environment is cleared: the default
/// store is this project's own live plan, `$FORGECTL_AGENT` is the identity
/// these tests vary, and `$FORGECTL_STATE_DIR` keeps the node-local sidecar
/// inside the scratch root instead of the developer's state directory.
fn fctl(dir: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let out = fctl_raw(dir, store, agent, args);
    assert!(
        out.status.success(),
        "fctl {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The same call without the success assertion, for the commands whose exit
/// code is their answer: `tree-status` says 128 for a linked worktree, which is
/// the very state the fixture is checking it built.
fn fctl_raw(dir: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fctl"));
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_STATE_DIR", state_dir(store));
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    cmd.output().expect("the fctl binary must be runnable")
}

fn state_dir(store: &Path) -> PathBuf {
    store
        .parent()
        .expect("the store always sits inside the scratch root")
        .join("state")
}

/// What one Stop-hook invocation did: its exit code, and everything it said on
/// either stream.
struct HookRun {
    code: i32,
    said: String,
}

impl HookRun {
    fn refused(&self) -> bool {
        self.code != 0
    }
}

/// Fire the hook as Claude Code fires it: a JSON payload on stdin, the session
/// directory in `$CLAUDE_PROJECT_DIR`, and a resolvable binary.
///
/// `stop_hook_active` is false because true is the script's own escape hatch —
/// it exits 0 immediately so a blocked stop can never loop — and a fixture that
/// set it would make every case below pass for that reason alone.
fn run_hook(project_dir: &Path, store: &Path) -> HookRun {
    let mut child = Command::new("bash")
        .arg(hook())
        .current_dir(project_dir)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env("CLAUDE_PROJECT_DIR", project_dir)
        .env("FORGECTL_BIN", env!("CARGO_BIN_EXE_fctl"))
        .env("FORGECTL_DB", store)
        .env("FORGECTL_STATE_DIR", state_dir(store))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("bash must be runnable");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"session_id":"t","stop_hook_active":false}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut said = String::from_utf8_lossy(&out.stdout).into_owned();
    said.push_str(&String::from_utf8_lossy(&out.stderr));
    HookRun {
        code: out.status.code().unwrap_or(-1),
        said,
    }
}

/// A trunk repository with one feature in the plan, and a linked worktree
/// standing on that feature's branch at trunk's tip — exactly what
/// `ensure-worktree` leaves behind, and with nothing claimed.
///
/// Returns `(scratch root, worktree path, store path)`.
fn repo_feature_and_worktree(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );

    let store = root.join("work.plan");
    fctl(
        &root,
        &store,
        None,
        &[
            "add-feature",
            "aa",
            "the thing being worked",
            "feature/aa",
            "--risk",
            "3",
        ],
    );

    let worktree = root.join("wt-aa");
    sh(
        &repo,
        &format!(
            "git worktree add -q -b feature/aa {} main",
            worktree.display()
        ),
    );
    // The fixture's own assumption, checked rather than trusted: the hook
    // measures "commits of its own" against the trunk `tree-status` names, so a
    // fixture whose trunk was not `main` would make every case below skip.
    let porcelain = fctl_raw(&worktree, &store, None, &["tree-status", "--porcelain"]);
    let porcelain = String::from_utf8_lossy(&porcelain.stdout).into_owned();
    assert!(
        porcelain.contains("reason linked-worktree") && porcelain.contains("trunk main"),
        "the worktree fixture must read as a linked worktree off main: {}",
        porcelain
    );

    (root, worktree, store)
}

/// Commit something in the worktree, so the branch carries work of its own.
fn commit_in(worktree: &Path, file: &str) {
    sh(
        worktree,
        &format!(
            "git config user.email t@t.t && git config user.name t && \
             echo work > {file} && git add -A && git commit -qm 'do the thing'"
        ),
    );
}

/// The whole point. Commits sitting in a worktree whose feature nobody holds
/// are work a second session can be handed again, and the session must not end
/// without the worker being told so — by feature id, with the command that
/// fixes it.
#[test]
fn a_committed_worktree_with_no_claim_refuses_the_stop() {
    let (root, worktree, store) = repo_feature_and_worktree("no-claim");
    commit_in(&worktree, "a.txt");

    let run = run_hook(&worktree, &store);
    assert!(
        run.refused(),
        "the hook let the session end on unclaimed committed work (exit {}): {}",
        run.code,
        run.said
    );
    assert!(
        run.said.contains("aa"),
        "the refusal has to name the feature: {}",
        run.said
    );
    assert!(
        run.said.contains("fctl claim aa"),
        "and the command that fixes it: {}",
        run.said
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A live claim is the whole thing the refusal is asking for, so taking one has
/// to end it. Asserted after watching the same worktree be refused, because
/// "exit 0" on its own is equally what a hook that never runs produces.
#[test]
fn taking_the_claim_lets_the_same_worktree_end_its_session() {
    let (root, worktree, store) = repo_feature_and_worktree("live-claim");
    commit_in(&worktree, "a.txt");

    let before = run_hook(&worktree, &store);
    assert!(
        before.refused(),
        "phase one: unclaimed committed work must be refused first, or phase \
         two proves nothing (exit {}): {}",
        before.code,
        before.said
    );

    fctl(&worktree, &store, Some("agent-1"), &["claim", "aa"]);

    let after = run_hook(&worktree, &store);
    assert_eq!(
        after.code, 0,
        "a live claim is what the refusal asked for, so it must clear it: {}",
        after.said
    );

    let _ = std::fs::remove_dir_all(root);
}

/// Criterion 2: creating a worktree to read a branch is not an offence. Only
/// commits of its own make it one — so the same worktree, at trunk's tip, is
/// let through whether or not anybody holds the feature.
#[test]
fn a_worktree_with_no_commits_of_its_own_is_let_through_claimed_or_not() {
    let (root, worktree, store) = repo_feature_and_worktree("no-commits");

    let fresh = run_hook(&worktree, &store);
    assert_eq!(
        fresh.code, 0,
        "a worktree sitting on trunk's tip is not started work: {}",
        fresh.said
    );

    // The control. Without it the assertion above passes just as happily
    // against a hook that never looks at anything.
    commit_in(&worktree, "a.txt");
    let committed = run_hook(&worktree, &store);
    assert!(
        committed.refused(),
        "one commit is what turns the same worktree into an offence (exit {}): {}",
        committed.code,
        committed.said
    );

    sh(&worktree, "git reset -q --hard main");
    let reverted = run_hook(&worktree, &store);
    assert_eq!(
        reverted.code, 0,
        "and taking the commit away must take the refusal away with it: {}",
        reverted.said
    );

    fctl(&worktree, &store, Some("agent-1"), &["claim", "aa"]);
    let claimed = run_hook(&worktree, &store);
    assert_eq!(
        claimed.code, 0,
        "still nothing to refuse once it is claimed either: {}",
        claimed.said
    );

    let _ = std::fs::remove_dir_all(root);
}

/// An expired lease is not a live claim. The lease runs four hours and is
/// refreshed only by claiming again, so a session that outlives it is holding
/// nothing — and `worktree-status` renders that state in different words from
/// an unclaimed one, which is a second string the script has to match.
#[test]
fn an_expired_lease_is_refused_the_same_as_no_claim_at_all() {
    let (root, worktree, store) = repo_feature_and_worktree("expired-lease");
    commit_in(&worktree, "a.txt");

    fctl(&worktree, &store, Some("agent-1"), &["claim", "aa"]);
    let held = run_hook(&worktree, &store);
    assert_eq!(
        held.code, 0,
        "phase one: a fresh claim must be accepted: {}",
        held.said
    );

    // Age the lease past its four hours by hand. There is no clock to move and
    // no command that expires a claim, so the sidecar — the only place a claim
    // is ever written — is edited the way the operator had to before `claim`
    // existed.
    let sidecar = root.join("work.plan.git/forgectl/derived.json");
    let text = std::fs::read_to_string(&sidecar)
        .unwrap_or_else(|e| panic!("no sidecar at {}: {}", sidecar.display(), e));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let long_ago = now - 9 * 3600;
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut aged = false;
    fn age(value: &mut serde_json::Value, long_ago: u64, aged: &mut bool) {
        match value {
            serde_json::Value::Object(map) => {
                if map.contains_key("claimed_at") {
                    map.insert("claimed_at".to_string(), serde_json::json!(long_ago));
                    *aged = true;
                }
                for v in map.values_mut() {
                    age(v, long_ago, aged);
                }
            }
            serde_json::Value::Array(items) => {
                for v in items {
                    age(v, long_ago, aged);
                }
            }
            _ => {}
        }
    }
    age(&mut value, long_ago, &mut aged);
    assert!(aged, "the claim must be recorded somewhere in {}", text);
    std::fs::write(&sidecar, serde_json::to_string(&value).unwrap()).unwrap();

    let expired = run_hook(&worktree, &store);
    assert!(
        expired.refused(),
        "a lapsed lease covers nothing, so the work is unclaimed again \
         (exit {}): {}",
        expired.code,
        expired.said
    );
    assert!(
        expired.said.contains("fctl claim aa"),
        "and the fix is still to claim it: {}",
        expired.said
    );

    let _ = std::fs::remove_dir_all(root);
}
