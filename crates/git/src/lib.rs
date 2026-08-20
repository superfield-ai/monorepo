use std::process::Command;

pub struct CmdResult {
    pub exit_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run(cmd: &str, args: &[&str]) -> CmdResult {
    run_in(cmd, args, None)
}

/// Run a command, optionally in a specific directory.
///
/// Needed because a feature's branch may be checked out in a worktree, where
/// git refuses to check it out again in the main repo — so gates have to run
/// *in* that worktree rather than switching branches underneath it.
pub fn run_in(cmd: &str, args: &[&str], dir: Option<&str>) -> CmdResult {
    let mut command = Command::new(cmd);
    command.args(args);
    if let Some(d) = dir {
        command.current_dir(d);
    }
    let output = command
        .output()
        .map_err(|e| format!("failed to run {} {}: {}", cmd, args.join(" "), e));
    match output {
        Ok(o) => CmdResult {
            exit_ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        },
        Err(e) => CmdResult {
            exit_ok: false,
            stdout: String::new(),
            stderr: e,
        },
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
        if s.is_empty() { None } else { Some(s) }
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
    run("git", &["ls-remote", "--exit-code", "--heads", "origin", branch]).exit_ok
}

pub fn git_show_ref_verify(branch: &str) -> bool {
    run("git", &["show-ref", "--verify", "--quiet", &format!("refs/heads/{}", branch)]).exit_ok
}

/// Path of the worktree holding `branch`, if any.
pub fn git_worktree_for_branch(branch: &str) -> Option<String> {
    git_worktree_list().into_iter()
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
            current_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch).to_string();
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

pub fn git_worktree_remove(path: &str) -> bool {
    run("git", &["worktree", "remove", "--force", path]).exit_ok
}

pub fn git_worktree_prune() {
    let _ = run("git", &["worktree", "prune"]);
}

pub fn git_worktree_create(path: &str, branch: &str, base: &str) -> bool {
    run("git", &["worktree", "add", path, "-b", branch, base]).exit_ok
}

pub fn git_commit_empty(msg: &str) -> bool {
    run("git", &["commit", "--allow-empty", "-m", msg]).exit_ok
}
