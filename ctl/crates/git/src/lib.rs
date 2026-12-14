use std::io::Read;
use std::process::{Command, Stdio};

pub struct CmdResult {
    pub exit_ok: bool,
    pub stdout: String,
    pub stderr: String,
    /// The process's exit status, when it had one.
    ///
    /// `None` covers the two cases where no status exists to report: the
    /// command never started or could not be waited on, and the process was
    /// killed by a signal (`ExitStatus::code` answers `None` there). A run
    /// step's outcome carries this through, so "exited 1" and "was killed"
    /// stay distinguishable instead of both becoming a bare `false`.
    pub code: Option<i32>,
}

mod worktree_safety;
pub use worktree_safety::{
    git_worktree_changes, git_worktree_has_branch, git_worktree_remove, git_worktree_remove_in,
};

pub fn run(cmd: &str, args: &[&str]) -> CmdResult {
    run_in(cmd, args, None)
}

/// Ceiling on how much of one command's stdout/stderr this reads into
/// memory. Most calls here are small git plumbing (`rev-parse`, branch
/// checks); the exception is `forge-ci` shelling the user's arbitrary CI
/// command through this same function (`sh -c "$ci_command"`) — a verbose
/// test run could genuinely be large, and this exists to stop that (or a
/// runaway/hostile command) from exhausting memory before the caller's own
/// truncation ever gets a chance to run.
const MAX_CAPTURED_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Read from `reader` into a `String`, capped at `cap` bytes — keeps reading
/// (and discarding) past the cap rather than stopping outright, so a command
/// writing more than a pipe buffer past the cap still can't deadlock this
/// waiting on it to exit. Returns the captured text, lossily decoded since a
/// cutoff can land mid-codepoint.
fn read_bounded(mut reader: impl Read, cap: usize) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Run a command, optionally in a specific directory.
///
/// Needed because a feature's branch may be checked out in a worktree, where
/// git refuses to check it out again in the main repo — so gates have to run
/// *in* that worktree rather than switching branches underneath it.
pub fn run_in(cmd: &str, args: &[&str], dir: Option<&str>) -> CmdResult {
    run_in_env(cmd, args, dir, &[])
}

/// `forgectl-sync-all-survives-caller-timeout`: set beside
/// `FORGECTL_CI_REPORT` by a client that reads the report back from
/// [`ci_report_delivery_path`]. flowd then never copies the report of a run
/// in its private clone into the live worktree.
pub const CI_REPORT_DELIVERY_ENV: &str = "FORGECTL_CI_REPORT_DELIVERY";

/// The one value of [`CI_REPORT_DELIVERY_ENV`].
pub const CI_REPORT_DELIVERY_GIT_DIR: &str = "git-dir";

/// Where the report a client named at `live_report` (a path in a checkout) is
/// delivered instead: the same file name under `forgectl-ci-reports/` in that
/// checkout's git directory, which is no part of its working tree. flowd
/// writes it there and forgectl reads it there, so both resolve it here.
/// `None` when the directory of `live_report` is not in a git checkout.
pub fn ci_report_delivery_path(live_report: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = live_report.file_name()?;
    let out = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(live_report.parent()?)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let git_dir = String::from_utf8(out.stdout).ok()?;
    let git_dir = git_dir.trim_end_matches('\n');
    (!git_dir.is_empty()).then(|| {
        std::path::Path::new(git_dir)
            .join("forgectl-ci-reports")
            .join(name)
    })
}

/// [`run_in`], plus extra environment variables set on the child alone.
///
/// Explicit `Command::env` calls, not a mutation of this process's own
/// environment: `std::env::set_var` is process-wide, and `cargo test` runs
/// tests in parallel threads, so two calls racing on the same name would each
/// risk spawning with the other's value. `forge_ci::exec::run_commands` is
/// the caller that needs this — it is how a CI command is told where to
/// write its `FORGECTL_CI_REPORT` — and it needs a value good for exactly one
/// spawn, not a process-global one.
pub fn run_in_env(
    cmd: &str,
    args: &[&str],
    dir: Option<&str>,
    env: &[(String, String)],
) -> CmdResult {
    let mut command = Command::new(cmd);
    command.args(args);
    if let Some(d) = dir {
        command.current_dir(d);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdResult {
                exit_ok: false,
                stdout: String::new(),
                stderr: format!("failed to run {} {}: {}", cmd, args.join(" "), e),
                code: None,
            };
        }
    };

    // Drain both pipes on their own threads, same reason `Command::output()`
    // does internally: a command that writes more than a pipe buffer would
    // otherwise deadlock waiting for it to exit while it waits for the pipe
    // to be read.
    let out = child.stdout.take();
    let err = child.stderr.take();
    let out_thread =
        out.map(|o| std::thread::spawn(move || read_bounded(o, MAX_CAPTURED_OUTPUT_BYTES)));
    let err_thread =
        err.map(|e| std::thread::spawn(move || read_bounded(e, MAX_CAPTURED_OUTPUT_BYTES)));

    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            return CmdResult {
                exit_ok: false,
                stdout: String::new(),
                stderr: format!("failed to wait for {} {}: {}", cmd, args.join(" "), e),
                code: None,
            };
        }
    };

    CmdResult {
        exit_ok: status.success(),
        stdout: out_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default(),
        stderr: err_thread
            .map(|t| t.join().unwrap_or_default())
            .unwrap_or_default(),
        code: status.code(),
    }
}

/// Run `cmd` with `dir` as its working directory and `env` set on the
/// child, with **stdin, stdout and stderr all inherited** from this process
/// rather than captured — the one thing none of the other functions in this
/// module offer, and the reason this exists as its own function rather than
/// a flag on [`run_in_env`].
///
/// This is for exactly one shape of caller: a forced ssh command
/// (`forgectl git-serve`, `docs/technical/multimaster-forge.md` §7) that is
/// itself the far end of a pipe a git client is already speaking the smart
/// HTTP/ssh wire protocol over. `git upload-pack`/`git receive-pack` must
/// see that pipe directly — buffering it through [`CmdResult`]'s `String`
/// fields the way [`run_in_env`] does would mean holding an entire pack file
/// in memory before relaying a byte of it, and `String` cannot even hold one
/// that is not valid UTF-8, which every nonempty pack is. Returns the exit
/// code alone, because nothing in a forced command reads this process's
/// stdout or stderr as data — the client on the other end of the inherited
/// pipes has already seen whatever `git` wrote there.
pub fn run_inherited_env(
    cmd: &str,
    args: &[&str],
    dir: Option<&str>,
    env: &[(String, String)],
) -> Result<i32, String> {
    let mut command = Command::new(cmd);
    command.args(args);
    if let Some(d) = dir {
        command.current_dir(d);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = command
        .status()
        .map_err(|e| format!("failed to run {} {}: {}", cmd, args.join(" "), e))?;
    Ok(status.code().unwrap_or(1))
}

/// Check out `sha` into a new detached worktree at `path`, from the
/// repository at `repo`.
///
/// Detached and not on a branch because the caller is CI: it is judging one
/// commit, it must not move anybody's branch, and git refuses to check out a
/// branch that is already in another worktree — which is exactly the case for
/// a feature being worked on right now.
pub fn git_worktree_add_detached_in(repo: &str, path: &str, sha: &str) -> CmdResult {
    run_in(
        "git",
        &["worktree", "add", "--detach", path, sha],
        Some(repo),
    )
}

/// Drop the administrative records of worktrees whose directories are gone.
pub fn git_worktree_prune_in(repo: &str) {
    let _ = run_in("git", &["worktree", "prune"], Some(repo));
}

/// The short form of `rev`, resolved in `repo` — which has full access to
/// the object database and refs, unlike a confined CI container whose
/// bind-mounted worktree carries a `.git` file pointing at a gitdir the
/// container cannot see (`git rev-parse` fails there with "not a git
/// repository").
///
/// No dirty check: callers using this (`forge_ci::exec::ci_exec`) resolve a
/// specific already-committed `rev` for a throwaway worktree that does not
/// exist yet — freshly checked out from that exact commit, before any build
/// step runs, so it is clean by construction and there is nothing to check.
/// `None` on any git failure — a caller with nothing trustworthy to hand down
/// should hand down nothing, not a fabricated guess.
pub fn git_rev_parse_short_in(repo: &str, rev: &str) -> Option<String> {
    let short = run_in("git", &["rev-parse", "--short", rev], Some(repo));
    if !short.exit_ok {
        return None;
    }
    let sha = short.stdout.trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

/// The short sha `crates/core/build.rs` would stamp for the checkout at
/// `dir` — `git rev-parse --short HEAD` there, suffixed `-dirty` if `git
/// status --porcelain` there is non-empty. Same two commands, same
/// formatting, as build.rs's own `describe_commit` and
/// `tests/binary_version_stamp.rs`'s own `expected_sha`, just run here
/// (where `dir` is a real, reachable checkout) instead of inside a confined
/// CI container, whose bind-mounted worktree carries a `.git` file pointing
/// at a gitdir the container cannot see.
///
/// This is how a caller building the CI sandbox (`forge_workflow::run_ci`)
/// hands the container's own `cargo build`/`cargo test` an externally
/// derived equivalent of the live check they would otherwise run for
/// themselves — see `FORGE_GIT_COMMIT_OVERRIDE` in both. `None` on any git
/// failure.
///
/// `dir: None` runs in this process's own current directory, same as
/// [`run_in`] — for the branch that runs CI in place (no separate worktree
/// for the feature branch) rather than in a named checkout.
pub fn git_describe_short_in(dir: Option<&str>) -> Option<String> {
    let head = run_in("git", &["rev-parse", "--short", "HEAD"], dir);
    if !head.exit_ok {
        return None;
    }
    let sha = head.stdout.trim().to_string();
    if sha.is_empty() {
        return None;
    }
    let status = run_in("git", &["status", "--porcelain"], dir);
    if !status.exit_ok {
        return None;
    }
    if status.stdout.trim().is_empty() {
        Some(sha)
    } else {
        Some(format!("{sha}-dirty"))
    }
}

/// Tracked paths with uncommitted changes in the checkout at `dir`:
/// modified, staged, deleted or renamed, in the worktree or the index.
///
/// Untracked files are never listed (`--untracked-files=no`), so build output
/// such as `target/` or `.forge-tmp/` cannot appear whether or not it is
/// ignored (`run-ci-refuses-dirty-worktree`). `Err` when git cannot answer:
/// a caller deciding whether CI evidence is honest must not read "git failed"
/// as "clean".
pub fn git_tracked_changes_in(dir: Option<&str>) -> Result<Vec<String>, String> {
    let r = run_in(
        "git",
        &["status", "--porcelain", "--untracked-files=no"],
        dir,
    );
    if !r.exit_ok {
        return Err(format!(
            "git status failed in {}: {}",
            dir.unwrap_or("."),
            r.stderr.trim()
        ));
    }
    Ok(r.stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect())
}

/// Full sha of `HEAD` in the checkout at `dir`. `None` on any git failure.
pub fn git_head_sha_in(dir: Option<&str>) -> Option<String> {
    let r = run_in("git", &["rev-parse", "HEAD"], dir);
    let sha = r.stdout.trim().to_string();
    if r.exit_ok && !sha.is_empty() {
        Some(sha)
    } else {
        None
    }
}

pub fn git_branch_exists(branch: &str) -> bool {
    run("git", &["rev-parse", "--verify", branch]).exit_ok
}

pub fn git_head_sha(branch: &str) -> Option<String> {
    let r = run("git", &["rev-parse", branch]);
    if r.exit_ok {
        Some(r.stdout.trim().to_string())
    } else {
        None
    }
}

pub fn git_is_ancestor(branch: &str, base: &str) -> bool {
    run("git", &["merge-base", "--is-ancestor", branch, base]).exit_ok
}

/// The commit on `base` whose subject is exactly `subject`, if there is one.
///
/// Used to recover merged-ness for a feature whose branch `merge-feature`
/// already deleted: it writes `merge: <id>`, owns that format, and so the
/// subject is a reliable marker. Compared exactly in Rust rather than passed to
/// `--grep`, so a feature id containing regex metacharacters cannot match the
/// wrong commit or none at all.
pub fn git_commit_with_subject(base: &str, subject: &str) -> Option<String> {
    let result = run("git", &["log", "--format=%H %s", base]);
    if !result.exit_ok {
        return None;
    }
    result.stdout.lines().find_map(|line| {
        let (sha, found) = line.split_once(' ')?;
        subject_matches(found, subject).then(|| sha.to_string())
    })
}

/// Whether a commit subject is `subject` in one of three accepted forms:
///
/// 1. exactly `subject`, as `merge-feature` writes it;
/// 2. `subject` followed by one space and a parenthesised note
///    (`merge-marker-accepts-operator-note`): an operator who merges by hand
///    annotates the marker — `merge: <id> (operator override: ...)` — and
///    the landing is no less real for it;
/// 3. `subject` followed by ` in batch <name> (<note>)`, where `<name>` is
///    one word with no spaces (`merge-marker-accepts-batch-subject`):
///    `scripts/integration-batch.sh` lands each member as
///    `merge: <id> in batch <name> (<id>)`.
///
/// Anything else after the subject is a different subject: `merge: <id>-2`,
/// `merge: <id> extra (<id>)` and `merge: <id> in batch <name>` with no note
/// must never be read as `<id>`'s merge.
pub fn subject_matches(found: &str, subject: &str) -> bool {
    if found == subject {
        return true;
    }
    let Some(rest) = found.strip_prefix(subject) else {
        return false;
    };
    let rest = match rest.strip_prefix(" in batch ") {
        Some(batch) => match batch.split_once(' ') {
            Some((name, note)) if !name.is_empty() => note,
            _ => return false,
        },
        None => match rest.strip_prefix(' ') {
            Some(note) => note,
            None => return false,
        },
    };
    rest.starts_with('(') && rest.ends_with(')')
}

pub fn git_branch_ahead(branch: &str, base: &str) -> u32 {
    let r = run(
        "git",
        &["rev-list", "--count", &format!("{}..{}", base, branch)],
    );
    if r.exit_ok {
        r.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    }
}

pub fn git_branch_behind(branch: &str, base: &str) -> u32 {
    let r = run(
        "git",
        &["rev-list", "--count", &format!("{}..{}", branch, base)],
    );
    if r.exit_ok {
        r.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    }
}

pub fn git_merge_dry_run(branch: &str) -> bool {
    let r = run("git", &["merge-tree", "HEAD", branch]);
    r.exit_ok && !r.stdout.contains("CONFLICT")
}

pub fn git_current_branch() -> Option<String> {
    let r = run("git", &["branch", "--show-current"]);
    if r.exit_ok {
        let s = r.stdout.trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    } else {
        None
    }
}

pub fn git_checkout(branch: &str) -> bool {
    run("git", &["checkout", branch]).exit_ok
}

pub fn git_fetch(branch: &str) -> bool {
    run("git", &["fetch", "origin", branch]).exit_ok
}

pub fn git_rebase(base: &str) -> bool {
    run("git", &["rebase", base]).exit_ok
}

pub fn git_rebase_abort() {
    let _ = run("git", &["rebase", "--abort"]);
}

pub fn git_force_push_lease(branch: &str) -> bool {
    run("git", &["push", "--force-with-lease", "origin", branch]).exit_ok
}

pub fn git_delete_branch(branch: &str) -> bool {
    run("git", &["branch", "-D", branch]).exit_ok
}

pub fn git_is_worktree_clean() -> bool {
    run("git", &["status", "--porcelain"]).stdout.is_empty()
}

pub fn git_branch_exists_remote(branch: &str) -> bool {
    run(
        "git",
        &["ls-remote", "--exit-code", "--heads", "origin", branch],
    )
    .exit_ok
}

pub fn git_show_ref_verify(branch: &str) -> bool {
    run(
        "git",
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", branch),
        ],
    )
    .exit_ok
}

/// Path of the worktree holding `branch`, if any.
pub fn git_worktree_for_branch(branch: &str) -> Option<String> {
    git_worktree_list()
        .into_iter()
        .find(|(_, b)| b == branch)
        .map(|(path, _)| path)
}

pub fn git_worktree_list() -> Vec<(String, String)> {
    let r = run("git", &["worktree", "list", "--porcelain"]);
    if !r.exit_ok {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut current_path = String::new();
    let mut current_branch = String::new();
    for line in r.stdout.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current_path = path.to_string();
        } else if let Some(branch) = line.strip_prefix("branch ") {
            // strip refs/heads/ prefix
            current_branch = branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch)
                .to_string();
        } else if line.is_empty() {
            if !current_path.is_empty() && !current_branch.is_empty() {
                result.push((current_path.clone(), current_branch.clone()));
            }
            current_path.clear();
            current_branch.clear();
        }
    }
    if !current_path.is_empty() && !current_branch.is_empty() {
        result.push((current_path, current_branch));
    }
    result
}

/// Return the absolute root of the repository containing the current
/// directory, including when called from a linked worktree.
pub fn git_repo_root() -> Option<String> {
    let result = run("git", &["rev-parse", "--show-toplevel"]);
    if result.exit_ok {
        let root = result.stdout.trim();
        if !root.is_empty() {
            return Some(root.to_string());
        }
    }
    None
}

pub fn git_worktree_prune() {
    let _ = run("git", &["worktree", "prune"]);
}

pub fn git_worktree_create(path: &str, branch: &str, base: &str) -> bool {
    let out = run("git", &["worktree", "add", path, "-b", branch, base]);
    if out.exit_ok {
        record_worktree(path);
    } else {
        println!("git_worktree_create error: {}", out.stderr);
    }
    out.exit_ok
}

pub fn git_worktree_attach(path: &str, branch: &str) -> bool {
    let ok = run("git", &["worktree", "add", path, branch]).exit_ok;
    if ok {
        record_worktree(path);
    }
    ok
}

/// Create a linked worktree at `path` whose checkout is limited to `patterns`.
///
/// `base` is `Some(trunk)` to create `branch` from it, `None` to attach an
/// existing `branch`. The tree is added with `--no-checkout` so no file of an
/// excluded path is ever written, then non-cone sparse patterns are set (cone
/// mode cannot express a glob such as `crates/*/src`) and the files are
/// materialised. The sparse state lives in the worktree's own admin directory
/// under the main `.git`, so `git worktree remove` takes it with it.
pub fn git_worktree_add_sparse(
    path: &str,
    branch: &str,
    base: Option<&str>,
    patterns: &[String],
) -> Result<(), String> {
    let args: Vec<&str> = match base {
        Some(base) => vec!["worktree", "add", "--no-checkout", path, "-b", branch, base],
        None => vec!["worktree", "add", "--no-checkout", path, branch],
    };
    let added = run("git", &args);
    if !added.exit_ok {
        return Err(added.stderr.trim().to_string());
    }
    record_worktree(path);
    let mut set = vec!["sparse-checkout", "set", "--no-cone", "--"];
    set.extend(patterns.iter().map(|p| p.as_str()));
    let set = run_in("git", &set, Some(path));
    if !set.exit_ok {
        let _ = run("git", &["worktree", "remove", "--force", path]);
        return Err(set.stderr.trim().to_string());
    }
    let checkout = run_in("git", &["checkout", "-q", "--", "."], Some(path));
    let checkout = if checkout.exit_ok {
        checkout
    } else {
        run_in("git", &["read-tree", "-mu", "HEAD"], Some(path))
    };
    if !checkout.exit_ok {
        let _ = run("git", &["worktree", "remove", "--force", path]);
        return Err(checkout.stderr.trim().to_string());
    }
    Ok(())
}

/// Whether the worktree at `dir` has a sparse checkout in force.
pub fn git_sparse_checkout_enabled_in(dir: &str) -> bool {
    let r = run_in(
        "git",
        &["config", "--get", "core.sparseCheckout"],
        Some(dir),
    );
    r.exit_ok && r.stdout.trim() == "true"
}

/// Turn the sparse checkout of the worktree at `dir` off, restoring every
/// tracked file.
pub fn git_sparse_checkout_disable_in(dir: &str) -> bool {
    run_in("git", &["sparse-checkout", "disable"], Some(dir)).exit_ok
}

/// Delete a local branch, freeing it from a linked worktree first if that is
/// the only reason `git branch -d` refuses.
///
/// `git branch -d <branch>` refuses whenever `<branch>` is checked out in
/// *any* worktree, not only the one this process happens to be running in —
/// confirmed by hand: `merge-feature`'s own post-merge `git branch -d` used
/// to be run with its result silently discarded, on the assumption that a
/// branch is always free to delete once its merge has landed, which is only
/// true when no `ensure-worktree` checkout of it is still around. A feature
/// worked in its own linked worktree (`workctl loop --worktree`, the normal
/// path) merges cleanly — the commit is already part of the branch's history
/// in the shared object database — but the branch name itself then lingers
/// forever, because nothing ever retries the delete once the worktree that
/// was blocking it is gone. The worktree is freed only through
/// [`git_worktree_remove`], which keeps it when it has uncommitted or
/// untracked changes: those live only in the worktree's directory, not in the
/// branch or the object database, so a merge has not preserved them. A kept
/// worktree keeps its branch too (the delete is deferred), and a later
/// `cleanup-worktrees` finishes both once the worktree is clean. On
/// 2026-10-15 the old `--force` removal destroyed a worker's uncommitted test
/// edits during a merge.
pub fn git_branch_delete_freeing_worktree(branch: &str) -> bool {
    if run("git", &["branch", "-d", branch]).exit_ok {
        return true;
    }
    for (path, wt_branch) in git_worktree_list() {
        if wt_branch == branch {
            git_worktree_remove(&path);
        }
    }
    run("git", &["branch", "-d", branch]).exit_ok
}

pub fn git_commit_empty(msg: &str) -> bool {
    run("git", &["commit", "--allow-empty", "-m", msg]).exit_ok
}

// --- Capture: bringing working-tree work into a branch ---
//
// `git_commit_empty` above exists for gate bookkeeping and deliberately stays
// as it is; committing real content is a separate operation with separate
// failure modes, so it gets its own functions rather than a widened flag.

/// Working-tree changes as porcelain lines (`XY path`), empty when clean.
///
/// Ignored files are absent: `git status --porcelain` omits them without
/// `--ignored`, which is what keeps a deliberately ignored `.forgectl.db` out
/// of anything built on top of this.
pub fn git_status_porcelain() -> Vec<String> {
    git_status_porcelain_for(&[])
}

/// As above, limited to `pathspecs`. Empty means the whole tree.
///
/// Asking git to apply the pathspecs is the point: matching them by string
/// prefix in the caller gets renames, directories and globs subtly wrong, and
/// the caller would then report a different set than the one it committed.
pub fn git_status_porcelain_for(pathspecs: &[String]) -> Vec<String> {
    let mut args: Vec<&str> = vec!["status", "--porcelain"];
    if !pathspecs.is_empty() {
        args.push("--");
        for p in pathspecs {
            args.push(p);
        }
    }
    let r = run("git", &args);
    if !r.exit_ok {
        return Vec::new();
    }
    r.stdout.lines().map(|l| l.to_string()).collect()
}

/// Paths git would stage, derived from porcelain output. Rename entries
/// (`R  old -> new`) report the destination, which is the path that exists.
pub fn git_dirty_paths() -> Vec<String> {
    git_dirty_paths_for(&[])
}

pub fn git_dirty_paths_for(pathspecs: &[String]) -> Vec<String> {
    git_status_porcelain_for(pathspecs)
        .iter()
        .filter_map(|line| line.get(3..))
        .map(|path| match path.split_once(" -> ") {
            Some((_, dest)) => dest.to_string(),
            None => path.trim_matches('"').to_string(),
        })
        .collect()
}

/// Stage changes. Empty `pathspecs` stages everything tracked *and* untracked;
/// otherwise only the paths given. `.gitignore` is honoured either way — this
/// never passes `--force`.
pub fn git_add(pathspecs: &[String]) -> bool {
    let mut args: Vec<&str> = vec!["add", "--"];
    if pathspecs.is_empty() {
        args = vec!["add", "-A", "--", "."];
    } else {
        for p in pathspecs {
            args.push(p);
        }
    }
    run("git", &args).exit_ok
}

/// Commit what is staged. Fails when nothing is staged, rather than creating an
/// empty commit — that is `git_commit_empty`'s job and conflating them would
/// let a no-op capture report success.
pub fn git_commit(msg: &str) -> bool {
    run("git", &["commit", "-m", msg]).exit_ok
}

/// Create `branch` at HEAD and switch to it, carrying uncommitted changes.
pub fn git_switch_new_branch(branch: &str) -> bool {
    run("git", &["switch", "-c", branch]).exit_ok
}

/// True when the current directory is a linked worktree rather than the main
/// checkout. `--git-dir` and `--git-common-dir` agree only in the main one.
pub fn git_is_linked_worktree() -> bool {
    let dir = run("git", &["rev-parse", "--absolute-git-dir"]);
    let common = run(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    if !dir.exit_ok || !common.exit_ok {
        return false;
    }
    dir.stdout.trim() != common.stdout.trim()
}

/// Where a landed-but-unpushed trunk is recorded: one file in the repository's
/// common git directory, shared by every linked worktree
/// (`merge-lands-without-push-credential`).
fn pending_push_path() -> Option<std::path::PathBuf> {
    let common = run(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    if !common.exit_ok {
        return None;
    }
    Some(std::path::PathBuf::from(common.stdout.trim()).join("forgectl-push-pending"))
}

/// Record that `trunk` holds `sha` locally and the push of it is pending.
/// One line, `<trunk>\t<sha>\t<cause>`; a later landing replaces it.
pub fn record_pending_push(trunk: &str, sha: &str, cause: &str) -> Result<(), String> {
    let path = pending_push_path().ok_or("not inside a git repository")?;
    let cause = cause.lines().next().unwrap_or_default();
    std::fs::write(&path, format!("{trunk}\t{sha}\t{cause}\n")).map_err(|e| e.to_string())
}

/// The recorded pending push as `(trunk, sha, cause)`, if there is one.
pub fn pending_push() -> Option<(String, String, String)> {
    let text = std::fs::read_to_string(pending_push_path()?).ok()?;
    let mut parts = text.trim_end().splitn(3, '\t');
    Some((
        parts.next()?.to_string(),
        parts.next()?.to_string(),
        parts.next().unwrap_or_default().to_string(),
    ))
}

/// Clear the pending-push record. Absent is not an error.
pub fn clear_pending_push() {
    if let Some(path) = pending_push_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// The multi-step git operation currently in progress, if any. Capturing on
/// top of a half-finished merge or rebase would commit conflict markers and
/// strand the operation, so callers refuse instead.
pub fn git_operation_in_progress() -> Option<&'static str> {
    let git_dir = run("git", &["rev-parse", "--absolute-git-dir"]);
    if !git_dir.exit_ok {
        return None;
    }
    let dir = std::path::PathBuf::from(git_dir.stdout.trim());
    for (marker, name) in [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
    ] {
        if dir.join(marker).exists() {
            return Some(name);
        }
    }
    None
}

/// What one push to `origin` did.
///
/// Richer than a `bool` because the callers disagree about what to make of
/// each case: `merge-feature` treats a refused push as a footnote on a merge
/// that already succeeded locally, while `backup` treats it as the command
/// failing outright — and both have to be able to repeat what git said rather
/// than inventing a message of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// The branch reached `origin`.
    Pushed,
    /// There is no `origin` remote to push to. Deliberately distinct from a
    /// push that ran and was refused: the old plugin hook treated the two the
    /// same and stayed silent, which read as the push having succeeded.
    NoRemote,
    /// git ran and refused. Carries git's own stderr, trimmed.
    Failed(String),
    /// The arbiter remote was unreachable — network, missing path, or refused
    /// connection. Distinct from `Failed` because the merge must queue rather
    /// than being reported as a generic push failure, and must not stall
    /// claiming, CI or planning.
    Unreachable(String),
    /// The remote trunk moved since the expected SHA — compare-and-swap failed.
    /// The loser's push must not overwrite the winner; report and re-check.
    Stale(String),
    /// The name is not one git would accept as a branch, so no push ran.
    ///
    /// Separate from `Failed` because git never saw it: the argument was
    /// refused on the way in. That is the point — in `git push` a branch name
    /// sits in *refspec* position, where `:refs/heads/x` means delete `x` on
    /// the remote and exits 0 having done it, so a name that is not a branch
    /// name must never reach git at all.
    InvalidBranch,
}

/// Push `branch` to `origin`, setting it as the upstream.
///
/// The one push in the tree. `merge-feature`'s automatic push of the trunk and
/// `backup`'s manual one both come through here, so the two cannot come to
/// disagree about what pushing a branch means — a second spelling elsewhere is
/// how the argv, the `origin` precheck and the error handling drift apart.
pub fn git_push_to_origin(branch: &str) -> PushOutcome {
    // The name is checked before anything else because of what the push
    // argument actually is: git reads it as a refspec, not as a branch. An
    // empty source side — `:refs/heads/x` — is git's spelling for deleting
    // `x` on the remote, and git exits 0 having deleted it, which this
    // function would otherwise report as a successful push. A command whose
    // whole job is backing a branch up has to be incapable of destroying one
    // instead, so anything git would not accept as a branch name is turned
    // away here rather than handed on.
    if !git_is_valid_branch_name(branch) {
        return PushOutcome::InvalidBranch;
    }
    if !git_has_remote("origin") {
        return PushOutcome::NoRemote;
    }
    // Spelled out on both sides for the same reason: a fully qualified
    // refspec can only ever mean "put this local branch on the remote under
    // the same name", so even if the check above were ever loosened, the argv
    // itself still cannot be read as a deletion or as an option.
    let refspec = format!("refs/heads/{}:refs/heads/{}", branch, branch);
    let push = run("git", &["push", "-u", "origin", &refspec]);
    if push.exit_ok {
        PushOutcome::Pushed
    } else {
        PushOutcome::Failed(push.stderr.trim().to_string())
    }
}

/// Whether git itself would accept `name` as a branch name.
///
/// Asked of `git check-ref-format` rather than approximated in Rust: the rule
/// is git's, it has grown over the years, and a near-miss reimplementation of
/// it is a hole in the very thing it is guarding. The config layer's own
/// `trunk` check is a different, narrower thing — it catches the shapes that
/// misfire in `git checkout` and `git merge`, where a bad name merely fails.
pub fn git_is_valid_branch_name(name: &str) -> bool {
    let neutral_dir = std::env::temp_dir();
    run_in(
        "git",
        &["check-ref-format", "--branch", name],
        neutral_dir.to_str(),
    )
    .exit_ok
}

/// Whether `branch` reached `origin`, for the caller that only wants the
/// verdict. Expressed on top of [`git_push_to_origin`] so that this stays one
/// push path rather than becoming a second copy of the same argv.
pub fn git_push(branch: &str) -> bool {
    matches!(git_push_to_origin(branch), PushOutcome::Pushed)
}

/// Whether `name` is a configured remote. `merge-feature` uses this to decide
/// whether to push at all — the old plugin hook stayed silent when there was
/// no origin, which read as the push having succeeded.
pub fn git_has_remote(name: &str) -> bool {
    run("git", &["remote", "get-url", name]).exit_ok
}

/// Whether `err` looks like an unreachable arbiter (network, missing path).
pub fn is_unreachable_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("could not resolve")
        || lower.contains("unable to access")
        || lower.contains("could not read")
        || lower.contains("connection refused")
        || lower.contains("connection timed out")
        || lower.contains("no such file")
        || lower.contains("does not appear to be a git repository")
        || lower.contains("fatal: not a git repository")
        || lower.contains("network is unreachable")
}

fn is_stale_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("stale info")
}

/// Push `branch` to `remote` with `--force-with-lease` against `expected_sha`.
///
/// The expected SHA is the trunk tip before the local merge — the value the
/// remote must still hold for the push to succeed. If the remote moved, this
/// returns `Stale` rather than overwriting the winner.
pub fn git_push_with_lease(remote: &str, branch: &str, expected_sha: &str) -> PushOutcome {
    if !git_is_valid_branch_name(branch) {
        return PushOutcome::InvalidBranch;
    }
    if !git_has_remote(remote) {
        return PushOutcome::NoRemote;
    }
    let refspec = format!("refs/heads/{}:refs/heads/{}", branch, branch);
    let lease = format!("--force-with-lease=refs/heads/{}:{}", branch, expected_sha);
    let push = run("git", &["push", &lease, remote, &refspec]);
    if push.exit_ok {
        return PushOutcome::Pushed;
    }
    let msg = push.stderr.trim().to_string();
    if is_unreachable_error(&msg) {
        return PushOutcome::Unreachable(msg);
    }
    if is_stale_error(&msg) {
        return PushOutcome::Stale(msg);
    }
    PushOutcome::Failed(msg)
}

/// Fetch `branch` from `remote` into `FETCH_HEAD`.
pub fn git_fetch_branch(remote: &str, branch: &str) -> bool {
    run("git", &["fetch", remote, branch]).exit_ok
}

/// Queue a merge that could not reach the arbiter.
///
/// Writes a small file under `.git/forgectl/arbiter-queue/<id>` so the merge
/// is not lost and can be retried with `forgectl backup`. The file is per-repo
/// data, not per-install, and `claim`/`ci`/`planning` never read it.
pub fn queue_arbiter_merge(feature_id: &str, trunk: &str, remote: &str, reason: &str) {
    let git_dir = run("git", &["rev-parse", "--absolute-git-dir"]);
    if !git_dir.exit_ok {
        return;
    }
    let dir = std::path::PathBuf::from(git_dir.stdout.trim()).join("forgectl/arbiter-queue");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(feature_id);
    let content = format!(
        "feature: {}\ntrunk: {}\nremote: {}\nreason: {}\nqueued_at: {}\n",
        feature_id,
        trunk,
        remote,
        reason.lines().next().unwrap_or(reason),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    );
    let _ = std::fs::write(path, content);
}

/// List queued arbiter merges (ids).
pub fn queued_arbiter_merges() -> Vec<String> {
    let git_dir = run("git", &["rev-parse", "--absolute-git-dir"]);
    if !git_dir.exit_ok {
        return Vec::new();
    }
    let dir = std::path::PathBuf::from(git_dir.stdout.trim()).join("forgectl/arbiter-queue");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect()
}

/// Words a failed `merge-feature` carries so the caller can react without
/// parsing prose: the destination moved, so the tested candidate is void.
pub const RETEST_REQUIRED_MARKER: &str = "retest required";
/// Words a failed `merge-feature` carries when a push may or may not have
/// landed. The caller must inspect the destination, never retry blind.
pub const PUSH_UNKNOWN_MARKER: &str = "outcome Unknown";

/// The argv (after `git`) of the one compare-and-swap ref update: push the
/// exact object `oid` to `dest_ref`, succeeding only while the remote still
/// holds `expected_old`. The source side is the full object id, never a
/// branch name, so what lands is exactly the candidate that was verified.
pub fn cas_push_args(remote: &str, oid: &str, dest_ref: &str, expected_old: &str) -> Vec<String> {
    vec![
        "push".to_string(),
        format!("--force-with-lease={dest_ref}:{expected_old}"),
        remote.to_string(),
        format!("{oid}:{dest_ref}"),
    ]
}

/// The object id a `git ls-remote <remote> <ref>` reply names for `dest_ref`
/// exactly. `None` when the reply holds no such ref.
pub fn parse_ls_remote(out: &str, dest_ref: &str) -> Option<String> {
    out.lines().find_map(|line| {
        let mut it = line.split_whitespace();
        let oid = it.next()?;
        (it.next()? == dest_ref).then(|| oid.to_string())
    })
}

/// What an inspection of the destination says about a push whose reply was
/// lost or which reported failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationState {
    /// The destination holds the pushed object: the push landed.
    Landed,
    /// The destination still holds the expected old object: nothing landed.
    Untouched,
    /// The destination holds some other object: it moved under us.
    Moved(String),
    /// The destination could not be read: the outcome is not known.
    Unknown,
}

/// Classify one destination observation against a push of `new_oid` over
/// `expected_old`. `observed` is `None` when the inspection itself failed.
pub fn classify_destination(
    observed: Option<&str>,
    new_oid: &str,
    expected_old: &str,
) -> DestinationState {
    match observed {
        Some(o) if o == new_oid => DestinationState::Landed,
        Some(o) if o == expected_old => DestinationState::Untouched,
        Some(o) => DestinationState::Moved(o.to_string()),
        None => DestinationState::Unknown,
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1e26de7f() {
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

/// `build-cleanup-scope-own-repo-only`: whether the checkout at `dir` has
/// uncommitted or untracked changes. A checkout git cannot answer for counts
/// as dirty, so its build output is kept.
pub fn worktree_dirty(dir: &std::path::Path) -> bool {
    let Some(d) = dir.to_str() else {
        return true;
    };
    let r = run_in(
        "git",
        &["status", "--porcelain", "--untracked-files=all"],
        Some(d),
    );
    !r.exit_ok || !r.stdout.trim().is_empty()
}

/// This checkout's git common dir, absolute.
pub fn git_common_dir() -> Option<std::path::PathBuf> {
    let r = run(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    r.exit_ok
        .then(|| std::path::PathBuf::from(r.stdout.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

/// The ledger of worktrees forgectl created, in the repo's common dir; the
/// same name as `forge_core::build_cleanup::WORKTREE_LEDGER`, which reads it
/// as proof a removed worktree's leftover `target/` is this repo's own.
const WORKTREE_LEDGER: &str = "forgectl-worktrees";

/// Append `path` (made absolute) to `common`'s worktree ledger.
pub fn record_worktree_in(common: &std::path::Path, path: &std::path::Path) {
    use std::io::Write;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(common.join(WORKTREE_LEDGER))
    {
        let _ = writeln!(f, "{}", path.display());
    }
}

/// Record the branch head before `merge-feature` deletes the branch.  The
/// tab-separated suffix is deliberately append-only and remains compatible
/// with the original path-only ledger format.
pub fn record_merged_worktree_in(common: &std::path::Path, path: &std::path::Path, head: &str) {
    use std::io::Write;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(common.join(WORKTREE_LEDGER))
    {
        let _ = writeln!(f, "{}\t{}", path.display(), head);
    }
}

fn record_worktree(path: &str) {
    if let Some(common) = git_common_dir() {
        record_worktree_in(&common, std::path::Path::new(path));
    }
}

pub fn record_merged_worktree(path: &str, head: &str) {
    if let Some(common) = git_common_dir() {
        record_merged_worktree_in(&common, std::path::Path::new(path), head);
    }
}

/// `superfield-build-cleanup`: how the branch checked out at `dir` reaches
/// trunk. Read-only git queries; the decision of what to delete stays in
/// `forge_core::build_cleanup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrunkReach {
    /// The head is in trunk through a merge commit (not on trunk's
    /// first-parent line): merged.
    MergeCommit,
    /// The head is on trunk's first-parent line: a fresh branch, or a
    /// fast-forward merge, which git cannot tell apart.
    FirstParent { branch: String },
    /// Anything else: commits trunk lacks, trunk itself, a detached head, no
    /// trunk found, or a git error.
    NotReached,
}

/// Whether the branch checked out at `dir` is merged into trunk with a merge
/// commit ([`TrunkReach::MergeCommit`]).
pub fn merged_into_trunk(dir: &std::path::Path) -> bool {
    trunk_reach(dir) == TrunkReach::MergeCommit
}

/// Classify the branch checked out at `dir` against its repository's trunk:
/// what `origin/HEAD` names, else a local `main`, else `master`.
pub fn trunk_reach(dir: &std::path::Path) -> TrunkReach {
    let Some(d) = dir.to_str() else {
        return TrunkReach::NotReached;
    };
    let git = |args: &[&str]| -> Option<String> {
        let r = run_in("git", args, Some(d));
        r.exit_ok.then(|| r.stdout.trim().to_string())
    };
    let has_branch =
        |b: &str| git(&["rev-parse", "-q", "--verify", &format!("refs/heads/{b}")]).is_some();
    let Some(branch) = git(&["symbolic-ref", "-q", "--short", "HEAD"]) else {
        return TrunkReach::NotReached; // detached
    };
    let from_origin = git(&["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
        .and_then(|r| r.strip_prefix("origin/").map(str::to_string))
        .filter(|b| has_branch(b));
    let Some(trunk) = from_origin.or_else(|| {
        ["main", "master"]
            .into_iter()
            .find(|b| has_branch(b))
            .map(str::to_string)
    }) else {
        return TrunkReach::NotReached;
    };
    if branch == trunk {
        return TrunkReach::NotReached;
    }
    let Some(head) = git(&["rev-parse", "-q", "--verify", "HEAD^{commit}"]) else {
        return TrunkReach::NotReached;
    };
    if git(&["merge-base", "--is-ancestor", &head, &trunk]).is_none() {
        return TrunkReach::NotReached;
    }
    let Some(first_parent) = git(&["rev-list", "--first-parent", &trunk]) else {
        return TrunkReach::NotReached;
    };
    if first_parent.lines().any(|sha| sha == head) {
        TrunkReach::FirstParent { branch }
    } else {
        TrunkReach::MergeCommit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    // These functions read the process's current directory, so tests that move
    // it have to run one at a time.
    static CWD: Mutex<()> = Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        CWD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .expect("failed to run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repo on `main` with one commit, a .gitignore covering `*.db`, and a
    /// dirty working tree: one modified tracked file, one untracked file, and
    /// one ignored file.
    /// A scratch directory name no other *process* can be using: these
    /// fixtures live at fixed paths under the system temp directory and each
    /// deletes its root on the way in, so two copies of this test binary —
    /// two worktrees of this repository running the same gate at once — would
    /// otherwise delete each other's.
    fn scratch_name(name: &str) -> String {
        format!("{}-{}", name, std::process::id())
    }

    fn dirty_repo(name: &str) -> PathBuf {
        let root = {
            sweep_dead_scratch_dirs_1e26de7f();
            std::env::temp_dir()
        }
        .join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(&root, "echo one > tracked.txt && echo '*.db' > .gitignore && git add -A && git commit -qm init");
        sh(
            &root,
            "echo two >> tracked.txt && echo new > untracked.txt && echo x > ignored.db",
        );
        root
    }

    /// The backfill path for a branch `merge-feature` already deleted: trunk
    /// still carries the commit it wrote, and its subject is the marker.
    #[test]
    fn git_commit_with_subject_finds_the_merge_commit_by_exact_subject() {
        let _guard = lock_cwd();
        let root = {
            sweep_dead_scratch_dirs_1e26de7f();
            std::env::temp_dir()
        }
        .join(scratch_name("fg-subject-find"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(&root, "git commit -q --allow-empty -m init");
        sh(&root, "git commit -q --allow-empty -m 'merge: show-plan'");
        sh(&root, "git commit -q --allow-empty -m 'later work'");
        in_repo(&root, || {
            let found = git_commit_with_subject("main", "merge: show-plan");
            assert!(found.is_some(), "did not find the merge commit");

            // A prefix must not match: 'merge: show' is not 'merge: show-plan',
            // and treating it as one would attribute another feature's merge.
            assert!(git_commit_with_subject("main", "merge: show").is_none());
            assert!(git_commit_with_subject("main", "merge: never-merged").is_none());
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `merge-marker-accepts-batch-subject`: the subject
    /// `scripts/integration-batch.sh` writes for each member is that
    /// member's merge.
    #[test]
    fn subject_matches_accepts_a_batch_landing_subject() {
        assert!(subject_matches(
            "merge: x in batch 2026-12-14b (x)",
            "merge: x"
        ));
        assert!(subject_matches(
            "merge: ccsd-secret-sync-between-stores in batch 2026-12-14b (ccsd-secret-sync-between-stores)",
            "merge: ccsd-secret-sync-between-stores"
        ));
    }

    /// A longer id in a batch subject is another feature's merge.
    #[test]
    fn subject_matches_refuses_a_longer_id_in_a_batch_subject() {
        assert!(!subject_matches("merge: x-2 in batch b (x-2)", "merge: x"));
    }

    /// A batch subject with no parenthesised note is not the marker.
    #[test]
    fn subject_matches_refuses_a_batch_subject_with_no_note() {
        assert!(!subject_matches("merge: x in batch b", "merge: x"));
        assert!(!subject_matches("merge: x in batch  (x)", "merge: x"));
        assert!(!subject_matches("merge: x in batch b c (x)", "merge: x"));
    }

    /// Words other than `in batch <name>` before the note are not the marker.
    #[test]
    fn subject_matches_refuses_extra_words_before_a_note() {
        assert!(!subject_matches("merge: x extra (x)", "merge: x"));
    }

    /// The operator-note form still matches beside the batch form.
    #[test]
    fn subject_matches_still_accepts_an_operator_note() {
        assert!(subject_matches(
            "merge: x (operator override: y)",
            "merge: x"
        ));
    }

    /// `merge-marker-accepts-operator-note`: an operator's annotated marker
    /// is the feature's merge; a longer id or trailing words are not.
    #[test]
    fn git_commit_with_subject_accepts_a_parenthesised_operator_note_and_nothing_else() {
        assert!(subject_matches("merge: cf", "merge: cf"));
        assert!(subject_matches(
            "merge: cf (operator override: CI red from stale-path cache bug, see x)",
            "merge: cf"
        ));
        assert!(!subject_matches("merge: cf-2", "merge: cf"));
        assert!(!subject_matches("merge: cf extra words", "merge: cf"));
        assert!(!subject_matches("merge: cf (unterminated", "merge: cf"));
        assert!(!subject_matches("merge: cf(note)", "merge: cf"));
        assert!(!subject_matches("merge: c", "merge: cf"));

        let _guard = lock_cwd();
        let root = {
            sweep_dead_scratch_dirs_1e26de7f();
            std::env::temp_dir()
        }
        .join(scratch_name("fg-subject-note"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(&root, "git commit -q --allow-empty -m init");
        sh(
            &root,
            "git commit -q --allow-empty -m 'merge: cf-2' && git commit -q --allow-empty -m 'merge: cf (operator override: by hand)'",
        );
        in_repo(&root, || {
            let found = git_commit_with_subject("main", "merge: cf").expect("the annotated marker");
            let subject = run("git", &["log", "-1", "--format=%s", &found]).stdout;
            assert!(
                subject.trim().ends_with("(operator override: by hand)"),
                "{subject}"
            );
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Feature ids are not sanitised, so a subject must be compared literally
    /// rather than handed to `--grep`, where metacharacters would change the
    /// match.
    #[test]
    fn git_commit_with_subject_treats_regex_metacharacters_literally() {
        let _guard = lock_cwd();
        let root = {
            sweep_dead_scratch_dirs_1e26de7f();
            std::env::temp_dir()
        }
        .join(scratch_name("fg-subject-regex"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(&root, "git commit -q --allow-empty -m init");
        sh(&root, "git commit -q --allow-empty -m 'merge: a.b'");
        in_repo(&root, || {
            assert!(git_commit_with_subject("main", "merge: a.b").is_some());
            // '.' as a regex would match 'a.b'; as a literal it must not.
            assert!(git_commit_with_subject("main", "merge: axb").is_none());
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    fn in_repo<T>(repo: &Path, f: impl FnOnce() -> T) -> T {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(repo).unwrap();
        let out = f();
        std::env::set_current_dir(previous).unwrap();
        out
    }

    /// An ignored file must never reach a commit. The motivating case is a
    /// deliberately ignored `.forgectl.db`: staging it would commit local plan
    /// state that the repo has decided not to track.
    #[test]
    fn dirty_paths_and_add_skip_ignored_files() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-ignored-test");
        let (paths, committed) = in_repo(&repo, || {
            let paths = git_dirty_paths();
            assert!(git_add(&[]), "git add failed");
            assert!(
                git_commit("capture\n\nforgectl-feature: t\n"),
                "git commit failed"
            );
            let listed = run("git", &["show", "--name-only", "--format=", "HEAD"]).stdout;
            (paths, listed)
        });
        assert!(
            paths.contains(&"tracked.txt".to_string()),
            "got {:?}",
            paths
        );
        assert!(
            paths.contains(&"untracked.txt".to_string()),
            "got {:?}",
            paths
        );
        assert!(
            !paths.iter().any(|p| p.ends_with(".db")),
            "ignored file leaked: {:?}",
            paths
        );
        assert!(
            !committed.contains("ignored.db"),
            "ignored file was committed: {}",
            committed
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Pathspec filtering is git's job: matching by string prefix in the caller
    /// gets directories and globs wrong, and the caller would then report a
    /// different set than the one it staged.
    #[test]
    fn dirty_paths_for_applies_pathspecs() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-pathspec-test");
        let (all, only) = in_repo(&repo, || {
            (
                git_dirty_paths(),
                git_dirty_paths_for(&["untracked.txt".to_string()]),
            )
        });
        assert_eq!(all.len(), 2, "got {:?}", all);
        assert_eq!(only, vec!["untracked.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `git_commit` must fail rather than produce an empty commit when nothing
    /// is staged — conflating the two would let a no-op capture report success.
    #[test]
    fn commit_fails_when_nothing_is_staged() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-empty-commit-test");
        let ok = in_repo(&repo, || {
            sh(&repo, "git stash -q -u");
            let ok = git_commit("nothing here");
            sh(&repo, "git stash pop -q");
            ok
        });
        assert!(!ok, "committing with nothing staged should fail");
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Switching with `-c` carries uncommitted changes onto the new branch,
    /// which is what lets capture move work off trunk without a stash dance.
    #[test]
    fn switch_new_branch_carries_uncommitted_changes() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-switch-test");
        let (branch, still_dirty) = in_repo(&repo, || {
            assert!(git_switch_new_branch("feature/x"), "switch failed");
            (git_current_branch(), git_dirty_paths())
        });
        assert_eq!(branch.as_deref(), Some("feature/x"));
        assert_eq!(
            still_dirty.len(),
            2,
            "changes should have come along: {:?}",
            still_dirty
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Capturing on top of a half-finished merge would commit its intermediate
    /// state and strand the operation, so it has to be detectable.
    #[test]
    fn operation_in_progress_detects_a_conflicted_merge() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-inprogress-test");
        let (clean_state, merging) = in_repo(&repo, || {
            sh(&repo, "git checkout -q -- . && git clean -qfd");
            let clean_state = git_operation_in_progress();
            sh(
                &repo,
                "git switch -qc other && echo other > tracked.txt && git commit -qam other",
            );
            sh(
                &repo,
                "git switch -qc main2 main && echo main > tracked.txt && git commit -qam main",
            );
            let _ = std::process::Command::new("git")
                .args(["merge", "other"])
                .current_dir(&repo)
                .output();
            (clean_state, git_operation_in_progress())
        });
        assert_eq!(
            clean_state, None,
            "a clean repo has no operation in progress"
        );
        assert_eq!(
            merging,
            Some("merge"),
            "a conflicted merge should be detected"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// `merge-feature` uses this to decide whether pushing trunk is even
    /// possible, so a repo with no `origin` configured has to read as such
    /// rather than as a push that silently succeeded.
    #[test]
    fn has_remote_reflects_whether_origin_is_configured() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-has-remote-test");
        let without = in_repo(&repo, || git_has_remote("origin"));
        sh(
            &repo,
            "git remote add origin /nonexistent/does-not-matter.git",
        );
        let with = in_repo(&repo, || git_has_remote("origin"));
        assert!(!without, "a fresh repo has no origin remote");
        assert!(with, "a configured origin should be detected");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn read_bounded_returns_full_content_under_the_cap() {
        assert_eq!(
            read_bounded(std::io::Cursor::new(b"hello".to_vec()), 1024),
            "hello"
        );
    }

    #[test]
    fn read_bounded_caps_captured_bytes() {
        let s = read_bounded(std::io::Cursor::new(vec![b'x'; 200]), 100);
        assert_eq!(s.len(), 100, "captured content must not exceed the cap");
    }

    /// `run_in` shells out `forge-ci`'s CI command via `sh -c`, so a verbose
    /// or runaway CI command producing output past a pipe buffer must neither
    /// deadlock (the reason both pipes are drained on their own threads) nor
    /// grow this process's memory without bound (the reason that draining is
    /// capped).
    #[test]
    fn run_in_does_not_deadlock_or_unbound_memory_on_large_output() {
        let r = run(
            "sh",
            &[
                "-c",
                "for i in $(seq 1 20000); do echo 'padding line for pipe buffer'; done",
            ],
        );
        assert!(r.exit_ok);
        assert!(
            r.stdout.len() > 65_536,
            "expected output past a pipe buffer, got {}",
            r.stdout.len()
        );
        assert!(
            r.stdout.len() <= MAX_CAPTURED_OUTPUT_BYTES,
            "captured output must respect the cap, got {}",
            r.stdout.len()
        );
    }

    /// `run_in_env`'s whole reason to exist: the named variable reaches the
    /// child even though nothing set it in this test process's own
    /// environment. Per-spawn, not global — see the function's doc comment on
    /// why `std::env::set_var` was rejected for this.
    #[test]
    fn run_in_env_sets_a_variable_the_process_never_had() {
        let name = "FORGECTL_CI_REPORT_TEST_VAR";
        assert!(
            std::env::var(name).is_err(),
            "test variable must not already be set in this process"
        );
        let r = run_in_env(
            "sh",
            &["-c", "echo -n \"$FORGECTL_CI_REPORT_TEST_VAR\""],
            None,
            &[(name.to_string(), "hello-from-env".to_string())],
        );
        assert!(r.exit_ok);
        assert_eq!(r.stdout, "hello-from-env");

        // And run_in itself — the zero-extra-env case — must not leak it in.
        let plain = run_in(
            "sh",
            &["-c", "echo -n \"$FORGECTL_CI_REPORT_TEST_VAR\""],
            None,
        );
        assert!(plain.exit_ok);
        assert_eq!(plain.stdout, "");
    }

    /// `run_inherited_env`'s exit code is the whole of its contract with a
    /// caller that never reads its stdout/stderr as data (`forgectl
    /// git-serve` — see the function's doc comment).
    #[test]
    fn run_inherited_env_relays_the_exit_code() {
        let code = run_inherited_env("sh", &["-c", "exit 7"], None, &[]).unwrap();
        assert_eq!(code, 7);
    }

    /// The one thing `run_inherited_env` shares with `run_in_env`: the named
    /// variable reaches the child even though this test process never had
    /// it. Checked through a file rather than stdout, since stdout here is
    /// inherited, not captured.
    #[test]
    fn run_inherited_env_sets_a_variable_the_process_never_had() {
        let name = "FORGECTL_INHERITED_ENV_TEST_VAR";
        assert!(
            std::env::var(name).is_err(),
            "test variable must not already be set in this process"
        );
        let dir = {
            sweep_dead_scratch_dirs_1e26de7f();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-git-run-inherited-env-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out_file = dir.join("out.txt");
        let code = run_inherited_env(
            "sh",
            &[
                "-c",
                "echo -n \"$FORGECTL_INHERITED_ENV_TEST_VAR\" > \"$1\"",
                "_",
                out_file.to_str().unwrap(),
            ],
            None,
            &[(name.to_string(), "reached-the-child".to_string())],
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            std::fs::read_to_string(&out_file).unwrap(),
            "reached-the-child"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The main checkout and a linked worktree must be distinguishable: capture
    /// commits trunk's working tree, which only exists in the main checkout.
    #[test]
    fn linked_worktree_is_distinguishable_from_the_main_checkout() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-worktree-test");
        sh(&repo, "git stash -q -u && git worktree add -q ../forge-git-worktree-test-wt -b feature/w main");
        let main_says = in_repo(&repo, git_is_linked_worktree);
        let wt = repo.parent().unwrap().join("forge-git-worktree-test-wt");
        let wt_says = in_repo(&wt, git_is_linked_worktree);
        assert!(!main_says, "the main checkout is not a linked worktree");
        assert!(wt_says, "a linked worktree should report as one");
        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The shared push path's happy case, against a bare repo created beside
    /// the work repo — never a real remote.
    #[test]
    fn push_to_origin_reports_a_branch_that_reached_a_real_remote() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-push-origin-test");
        let origin = repo
            .parent()
            .unwrap()
            .join("forge-git-push-origin-test-origin.git");
        let _ = std::fs::remove_dir_all(&origin);
        sh(&repo, &format!("git init -q --bare {}", origin.display()));
        sh(
            &repo,
            &format!("git remote add origin {}", origin.display()),
        );

        let outcome = in_repo(&repo, || git_push_to_origin("main"));

        assert_eq!(outcome, PushOutcome::Pushed);
        let refs = run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "main"],
            repo.to_str(),
        );
        assert!(
            refs.exit_ok && !refs.stdout.trim().is_empty(),
            "origin should hold the pushed branch"
        );
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// A push argument is a *refspec*, and `:refs/heads/x` is git's spelling
    /// for deleting `x` on the remote — which git does, and exits 0 doing.
    /// So the branch that a backup was asked to save has to still be on the
    /// remote afterwards, and the caller has to be told that nothing was
    /// pushed rather than that the push landed.
    #[test]
    fn push_to_origin_refuses_a_refspec_instead_of_deleting_the_remote_branch() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-push-refspec-test");
        let origin = repo
            .parent()
            .unwrap()
            .join("forge-git-push-refspec-test-origin.git");
        let _ = std::fs::remove_dir_all(&origin);
        sh(&repo, &format!("git init -q --bare {}", origin.display()));
        sh(
            &repo,
            &format!("git remote add origin {}", origin.display()),
        );
        sh(
            &repo,
            "git branch precious && git push -q origin main precious",
        );

        let outcome = in_repo(&repo, || git_push_to_origin(":refs/heads/precious"));

        assert_eq!(outcome, PushOutcome::InvalidBranch);
        let refs = run_in(
            "git",
            &["ls-remote", origin.to_str().unwrap(), "precious"],
            repo.to_str(),
        );
        assert!(
            refs.exit_ok && !refs.stdout.trim().is_empty(),
            "the remote branch a backup was pointed at must survive it"
        );
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// The same guard, over the other shape a stray argument takes: anything
    /// beginning with `-` is an option to git, not a branch. Nothing here can
    /// reach `git push`, so none of these can turn a push into some other
    /// command.
    #[test]
    fn push_to_origin_refuses_names_git_would_not_accept_as_branches() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-push-badname-test");
        sh(
            &repo,
            "git remote add origin /nonexistent/does-not-exist.git",
        );

        for name in [
            ":refs/heads/precious",
            "--receive-pack=/bin/false",
            "-x",
            "main branch",
            "",
        ] {
            assert!(
                !git_is_valid_branch_name(name),
                "'{}' must not pass as a branch name",
                name
            );
            assert_eq!(
                in_repo(&repo, || git_push_to_origin(name)),
                PushOutcome::InvalidBranch,
                "'{}' reached git",
                name
            );
        }
        // The names that must keep working, checked in the same place so the
        // guard cannot be tightened into refusing ordinary branches.
        for name in ["main", "feature/forgectl-backup-command", "v1.0"] {
            assert!(
                git_is_valid_branch_name(name),
                "'{}' is an ordinary branch name and must pass",
                name
            );
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// No remote at all is its own outcome, not a failure with a made-up
    /// message: the callers word it differently, and only one of them treats
    /// it as an error.
    #[test]
    fn push_to_origin_distinguishes_a_missing_remote_from_a_refused_push() {
        let _guard = lock_cwd();
        let repo = dirty_repo("forge-git-push-noremote-test");

        let missing = in_repo(&repo, || git_push_to_origin("main"));
        sh(
            &repo,
            "git remote add origin /nonexistent/does-not-exist.git",
        );
        let refused = in_repo(&repo, || git_push_to_origin("main"));

        assert_eq!(missing, PushOutcome::NoRemote);
        match refused {
            PushOutcome::Failed(err) => assert!(
                !err.is_empty(),
                "a refused push must carry git's own words, not an empty string"
            ),
            other => panic!("a push to a nonexistent remote should fail: {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&repo);
    }
}

#[cfg(test)]
mod conditional_push_tests {
    use super::*;

    #[test]
    fn cas_args_push_the_exact_object_with_the_expected_old_ref() {
        let a = cas_push_args("arbiter", "abc123", "refs/heads/main", "old999");
        assert_eq!(
            a,
            vec![
                "push",
                "--force-with-lease=refs/heads/main:old999",
                "arbiter",
                "abc123:refs/heads/main"
            ]
        );
    }

    #[test]
    fn ls_remote_parse_matches_the_exact_ref_only() {
        let out = "1111\trefs/heads/main-old\n2222\trefs/heads/main\n";
        assert_eq!(
            parse_ls_remote(out, "refs/heads/main").as_deref(),
            Some("2222")
        );
        assert_eq!(parse_ls_remote("", "refs/heads/main"), None);
    }

    #[test]
    fn destination_classification_has_four_distinct_states() {
        assert_eq!(
            classify_destination(Some("n"), "n", "o"),
            DestinationState::Landed
        );
        assert_eq!(
            classify_destination(Some("o"), "n", "o"),
            DestinationState::Untouched
        );
        assert_eq!(
            classify_destination(Some("x"), "n", "o"),
            DestinationState::Moved("x".into())
        );
        assert_eq!(
            classify_destination(None, "n", "o"),
            DestinationState::Unknown
        );
    }
}

#[cfg(test)]
mod trunk_reach_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {st:?}");
    }

    fn commit(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", file]);
    }

    /// `build-cleanup-scope-own-repo-only`: `worktree_dirty` sees an edit
    /// and an untracked file, and the ledger records a worktree path.
    #[test]
    fn worktree_dirty_and_the_worktree_ledger() {
        let base: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-scratch")
            .join(format!("wt-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let repo = std::fs::canonicalize(&base).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a");
        assert!(!worktree_dirty(&repo));
        std::fs::write(repo.join("a"), "edited").unwrap();
        assert!(worktree_dirty(&repo), "an edit is dirty");
        git(&repo, &["checkout", "-q", "--", "a"]);
        std::fs::write(repo.join("new"), "x").unwrap();
        assert!(worktree_dirty(&repo), "an untracked file is dirty");
        assert!(
            worktree_dirty(&repo.join("missing")),
            "unanswerable is dirty"
        );
        let common = repo.join(".git");
        record_worktree_in(&common, &repo);
        let ledger = std::fs::read_to_string(common.join(WORKTREE_LEDGER)).unwrap();
        assert_eq!(ledger, format!("{}\n", repo.display()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `superfield-build-cleanup`: the real git queries against real
    /// worktrees — a merge-commit-merged branch, a live branch, a fresh
    /// branch on trunk's first-parent line, and trunk itself.
    #[test]
    fn trunk_reach_tells_merged_live_and_first_parent_branches_apart() {
        // Under this crate's build tree in $HOME, not the system temp dir.
        let base: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-scratch")
            .join(format!("trunk-reach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = std::fs::canonicalize(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a");
        let add = |name: &str| {
            let p = repo.parent().unwrap().join(name);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    name,
                    p.to_str().unwrap(),
                    "main",
                ],
            );
            p
        };
        let merged = add("merged");
        commit(&merged, "m");
        let live = add("live");
        commit(&live, "l");
        let fresh = add("fresh");
        git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "merged"]);
        commit(&repo, "b");

        assert_eq!(trunk_reach(&merged), TrunkReach::MergeCommit);
        assert!(merged_into_trunk(&merged));
        assert_eq!(trunk_reach(&live), TrunkReach::NotReached);
        assert!(!merged_into_trunk(&live));
        assert_eq!(
            trunk_reach(&fresh),
            TrunkReach::FirstParent {
                branch: "fresh".into()
            }
        );
        assert!(!merged_into_trunk(&fresh));
        assert_eq!(trunk_reach(&repo), TrunkReach::NotReached, "trunk itself");
        let _ = std::fs::remove_dir_all(&base);
    }
}
