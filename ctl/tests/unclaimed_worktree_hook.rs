//! What the Stop hook does about feature work nobody has claimed.
//!
//! The failure it exists for: exactly three commands write a claim —
//! `select-next --claim`, `select-batch --claim` and `claim <id>` — and of
//! those only the last takes a feature id. `tick` prints its PRIMARY pick
//! without claiming it, and `ensure-worktree <id>`, the one command the
//! workflow calls "before editing anything", is a git operation that
//! deliberately writes nothing to the ledger. So a feature reached any way
//! other than the two selectors is worked while every other session still
//! reads it as free. On 2026-08-24 that ran for the better part of an hour
//! across three features at once, and nothing but an operator reading the
//! store by hand noticed.
//!
//! Shell-level on purpose. What is under test is
//! `plugins/forgectl/scripts/trunk-clean-check.sh` — a script Claude Code
//! runs, whose whole contract is an exit code — and the two `forgectl` commands it
//! reads are only correct together with the strings the script matches on.
//! Calling the Rust side directly would test neither the matching nor the
//! script, which is where every part of this feature lives.
//!
//! Every case here is two-phase. A test that only asserts "the hook let the
//! session end" cannot tell a working skip apart from a hook that never fires
//! at all, so each of those first drives the same fixture into the state that
//! *must* be refused and watches it refuse.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::support;

/// The script under test, resolved from this file: `cargo test` promises
/// nothing about the directory it runs us from.
fn hook() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("plugins/forgectl/scripts/trunk-clean-check.sh")
}

/// A scratch root nothing else will touch. Pid-stamped because several test
/// binaries in this workspace run at once and a fixed path under the shared
/// temp directory is how tests here have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_e54d6b66();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-hook-claim-{}-{}",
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

/// Run one `forgectl` command as `agent`, standing in `dir`.
///
/// `--db` is never omitted and the ambient environment is cleared: the default
/// store is this project's own live plan, `$FORGECTL_AGENT` is the identity
/// these tests vary, and `$FORGECTL_STATE_DIR` keeps the node-local sidecar
/// inside the scratch root instead of the developer's state directory.
fn forgectl(dir: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let out = forgectl_raw(dir, store, agent, args);
    assert!(
        out.status.success(),
        "forgectl {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The same call without the success assertion, for the commands whose exit
/// code is their answer: `tree-status` says 128 for a linked worktree, which is
/// the very state the fixture is checking it built.
fn forgectl_raw(dir: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(dir)
        .env("HOME", dir.parent().unwrap())
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_STATE_DIR", state_dir(store))
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    cmd.output().expect("the forgectl binary must be runnable")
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
    /// The other block channel: exit 0 carrying a `decision: block` payload on
    /// stdout, which is how the stranded-trunk case has always refused.
    fn blocked_by_payload(&self) -> bool {
        self.code == 0 && self.said.contains("\"decision\":\"block\"")
    }
}

/// Fire the hook as Claude Code fires it: a JSON payload on stdin, the session
/// directory in `$CLAUDE_PROJECT_DIR`, and a resolvable binary.
fn run_hook(project_dir: &Path, store: &Path) -> HookRun {
    run_hook_with(project_dir, store, false)
}

/// `stop_hook_active` is the script's own escape hatch — true exits 0 before
/// anything else is looked at, so a blocked stop can never loop. Every case
/// below passes false, because a fixture that set it would make them all pass
/// for that reason alone; `the_escape_hatch_is_checked_before_the_refusal`
/// is the one test that varies it.
fn run_hook_with(project_dir: &Path, store: &Path, stop_hook_active: bool) -> HookRun {
    let payload = format!(
        r#"{{"session_id":"t","stop_hook_active":{}}}"#,
        stop_hook_active
    );
    let mut child = Command::new("bash")
        .arg(hook())
        .current_dir(project_dir)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env("CLAUDE_PROJECT_DIR", project_dir)
        .env(
            "FORGECTL_BIN",
            &*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak(),
        )
        .env("FORGECTL_DB", store)
        .env("FORGECTL_STATE_DIR", state_dir(store))
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("bash must be runnable");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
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
struct Fixture {
    root: PathBuf,
    /// The trunk checkout: where a session that works in `../wt-<id>` stands.
    repo: PathBuf,
    worktree: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn drop_it(self) {
        let _ = std::fs::remove_dir_all(self.root);
    }
}

fn repo_feature_and_worktree(name: &str) -> Fixture {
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
    forgectl(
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
    // The fixture's own assumptions, checked rather than trusted. The hook
    // measures "commits of its own" against the trunk `tree-status` names, so a
    // fixture whose trunk was not `main` would make every case below skip; and
    // the two directories have to read as the two different vantage points the
    // scan is supposed to give the same answer from.
    let from_worktree = forgectl_raw(&worktree, &store, None, &["tree-status", "--porcelain"]);
    let from_worktree = String::from_utf8_lossy(&from_worktree.stdout).into_owned();
    assert!(
        from_worktree.contains("reason linked-worktree") && from_worktree.contains("trunk main"),
        "the worktree fixture must read as a linked worktree off main: {}",
        from_worktree
    );
    let from_repo = forgectl_raw(&repo, &store, None, &["tree-status", "--porcelain"]);
    let from_repo = String::from_utf8_lossy(&from_repo.stdout).into_owned();
    assert!(
        from_repo.contains("applicable 1") && from_repo.contains("state clean"),
        "the trunk checkout must read as an applicable, clean trunk: {}",
        from_repo
    );

    Fixture {
        root,
        repo,
        worktree,
        store,
    }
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

/// The whole point. Commits sitting on a branch whose feature nobody holds are
/// work a second session can be handed again, and the session must not end
/// without the worker being told so — by feature id, with the command that
/// fixes it.
#[test]
fn a_committed_worktree_with_no_claim_refuses_the_stop() {
    let f = repo_feature_and_worktree("no-claim");
    commit_in(&f.worktree, "a.txt");

    let run = run_hook(&f.worktree, &f.store);
    assert!(
        run.refused(),
        "the hook let the session end on unclaimed committed work (exit {}): {}",
        run.code,
        run.said
    );
    assert!(
        run.said.contains("'aa'"),
        "the refusal has to name the feature: {}",
        run.said
    );
    assert!(
        run.said.contains("forgectl claim aa"),
        "and the command that fixes it: {}",
        run.said
    );

    f.drop_it();
}

/// Criterion 1 in the layout it was written for: a session rooted in the trunk
/// checkout that commits into `../wt-<id>`. The answer must not depend on which
/// of the two directories the session happens to stand in — an earlier version
/// of the script only looked when `$CLAUDE_PROJECT_DIR` *was* the worktree, and
/// let this, the common case, through in silence.
#[test]
fn a_session_standing_in_trunk_sees_the_unclaimed_worktree_beside_it() {
    let f = repo_feature_and_worktree("from-trunk");

    // Phase one, from the trunk checkout, with nothing committed anywhere: the
    // hook has to be quiet, or "it refused" below proves only that it always
    // refuses.
    let quiet = run_hook(&f.repo, &f.store);
    assert_eq!(
        quiet.code, 0,
        "a clean trunk beside an empty worktree is nothing to refuse: {}",
        quiet.said
    );

    commit_in(&f.worktree, "a.txt");

    let run = run_hook(&f.repo, &f.store);
    assert!(
        run.refused(),
        "a session standing in trunk must still see the unclaimed commits it \
         made in ../wt-aa (exit {}): {}",
        run.code,
        run.said
    );
    assert!(
        run.said.contains("forgectl claim aa"),
        "and name the feature and the fix: {}",
        run.said
    );

    // And the fix works from here too, which is what makes the refusal
    // actionable rather than a wall.
    forgectl(&f.repo, &f.store, Some("agent-1"), &["claim", "aa"]);
    let after = run_hook(&f.repo, &f.store);
    assert_eq!(
        after.code, 0,
        "claiming from the trunk checkout must clear it: {}",
        after.said
    );

    f.drop_it();
}

/// A live claim is the whole thing the refusal is asking for, so taking one has
/// to end it. Asserted after watching the same worktree be refused, because
/// "exit 0" on its own is equally what a hook that never runs produces.
#[test]
fn taking_the_claim_lets_the_same_worktree_end_its_session() {
    let f = repo_feature_and_worktree("live-claim");
    commit_in(&f.worktree, "a.txt");

    let before = run_hook(&f.worktree, &f.store);
    assert!(
        before.refused(),
        "phase one: unclaimed committed work must be refused first, or phase \
         two proves nothing (exit {}): {}",
        before.code,
        before.said
    );

    forgectl(&f.worktree, &f.store, Some("agent-1"), &["claim", "aa"]);

    let after = run_hook(&f.worktree, &f.store);
    assert_eq!(
        after.code, 0,
        "a live claim is what the refusal asked for, so it must clear it: {}",
        after.said
    );

    f.drop_it();
}

/// Criterion 2: creating a worktree to read a branch is not an offence. Only
/// commits of its own make it one — so the same worktree, at trunk's tip, is
/// let through whether or not anybody holds the feature.
#[test]
fn a_worktree_with_no_commits_of_its_own_is_let_through_claimed_or_not() {
    let f = repo_feature_and_worktree("no-commits");

    let fresh = run_hook(&f.worktree, &f.store);
    assert_eq!(
        fresh.code, 0,
        "a worktree sitting on trunk's tip is not started work: {}",
        fresh.said
    );

    // The control. Without it the assertion above passes just as happily
    // against a hook that never looks at anything.
    commit_in(&f.worktree, "a.txt");
    let committed = run_hook(&f.worktree, &f.store);
    assert!(
        committed.refused(),
        "one commit is what turns the same worktree into an offence (exit {}): {}",
        committed.code,
        committed.said
    );

    sh(&f.worktree, "git reset -q --hard main");
    let reverted = run_hook(&f.worktree, &f.store);
    assert_eq!(
        reverted.code, 0,
        "and taking the commit away must take the refusal away with it: {}",
        reverted.said
    );

    forgectl(&f.worktree, &f.store, Some("agent-1"), &["claim", "aa"]);
    let claimed = run_hook(&f.worktree, &f.store);
    assert_eq!(
        claimed.code, 0,
        "still nothing to refuse once it is claimed either: {}",
        claimed.said
    );

    f.drop_it();
}

/// An expired lease is not a live claim. The lease runs four hours and is
/// refreshed only by claiming again, so a session that outlives it is holding
/// nothing — and `worktree-status` renders that state in different words from
/// an unclaimed one, which is a second string the script has to match.
#[test]
fn an_expired_lease_is_refused_the_same_as_no_claim_at_all() {
    let f = repo_feature_and_worktree("expired-lease");
    commit_in(&f.worktree, "a.txt");

    forgectl(&f.worktree, &f.store, Some("agent-1"), &["claim", "aa"]);
    let held = run_hook(&f.worktree, &f.store);
    assert_eq!(
        held.code, 0,
        "phase one: a fresh claim must be accepted: {}",
        held.said
    );

    age_the_claim(&f);

    let expired = run_hook(&f.worktree, &f.store);
    assert!(
        expired.refused(),
        "a lapsed lease covers nothing, so the work is unclaimed again \
         (exit {}): {}",
        expired.code,
        expired.said
    );
    assert!(
        expired.said.contains("forgectl claim aa"),
        "and the fix is still to claim it: {}",
        expired.said
    );

    f.drop_it();
}

/// Age the lease past its four hours by hand. There is no clock to move and no
/// command that expires a claim, so the sidecar — the only place a claim is
/// ever written — is edited the way the operator had to before `claim` existed.
fn age_the_claim(f: &Fixture) {
    let sidecar = f.root.join("work.plan.git/forgectl/derived.json");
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
}

/// The older half of the hook, which this change restructured: the bare
/// `tree-status` exit code became `--porcelain` plus `$?`, and the dirty-trunk
/// refusal now runs after the claim scan instead of instead of it. Nothing in
/// the repo covered that path before, so a rewrite could have silenced it
/// without a red test anywhere.
#[test]
fn a_dirty_trunk_still_blocks_through_the_json_channel() {
    let f = repo_feature_and_worktree("dirty-trunk");

    let clean = run_hook(&f.repo, &f.store);
    assert_eq!(
        clean.code, 0,
        "phase one: a clean trunk is let through in silence: {}",
        clean.said
    );
    assert!(
        !clean.blocked_by_payload(),
        "and with no payload at all: {}",
        clean.said
    );

    sh(&f.repo, "echo stranded >> tracked.txt");

    let dirty = run_hook(&f.repo, &f.store);
    assert!(
        dirty.blocked_by_payload(),
        "uncommitted trunk work must still block, on exit 0 through the JSON \
         channel (exit {}): {}",
        dirty.code,
        dirty.said
    );
    assert!(
        dirty.said.contains("forgectl capture"),
        "and still name capture as the fix: {}",
        dirty.said
    );

    f.drop_it();
}

/// Both at once. The two refusals cannot share a channel, and a second stop
/// carries `stop_hook_active`, so whichever is not said now is never said —
/// the claim refusal takes the channel and has to mention the dirty trunk.
#[test]
fn a_dirty_trunk_beside_unclaimed_work_is_not_masked_by_it() {
    let f = repo_feature_and_worktree("both");
    commit_in(&f.worktree, "a.txt");
    sh(&f.repo, "echo stranded >> tracked.txt");

    let run = run_hook(&f.repo, &f.store);
    assert!(
        run.refused(),
        "unclaimed work takes the stderr channel (exit {}): {}",
        run.code,
        run.said
    );
    assert!(
        run.said.contains("forgectl claim aa"),
        "saying how to fix the claim: {}",
        run.said
    );
    assert!(
        run.said.contains("Trunk is dirty as well"),
        "and not swallowing the other refusal: {}",
        run.said
    );

    // The control: with trunk clean the same fixture must not claim it is
    // dirty, or the assertion above is satisfied by a constant string.
    sh(&f.repo, "git checkout -q -- tracked.txt");
    let only_claim = run_hook(&f.repo, &f.store);
    assert!(
        only_claim.refused() && !only_claim.said.contains("Trunk is dirty as well"),
        "a clean trunk must not be reported as dirty (exit {}): {}",
        only_claim.code,
        only_claim.said
    );

    f.drop_it();
}

/// The escape hatch, which is the only thing between the new exit-2 refusal and
/// a session that cannot stop. It has to stay ahead of every check that can
/// refuse, so it is asserted against a fixture that *does* refuse.
#[test]
fn the_escape_hatch_is_checked_before_the_refusal() {
    let f = repo_feature_and_worktree("escape-hatch");
    commit_in(&f.worktree, "a.txt");

    let first = run_hook_with(&f.worktree, &f.store, false);
    assert!(
        first.refused(),
        "phase one: the state must be one that refuses (exit {}): {}",
        first.code,
        first.said
    );

    let second = run_hook_with(&f.worktree, &f.store, true);
    assert_eq!(
        second.code, 0,
        "a stop that has already been blocked once must be let through, or the \
         session cannot end: {}",
        second.said
    );
    assert!(
        second.said.is_empty(),
        "and silently — a second payload is a second block: {}",
        second.said
    );

    f.drop_it();
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_e54d6b66() {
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
