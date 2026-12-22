//! Branches, commits, and the trunk rule (forge plan §4.1).

use std::path::Path;
use std::process::{Command, Stdio};

use super::ci::ProtectedGreen;
use super::{ForgeError, RepoRef, ReposRoot};

// Plan: platform-forge-branch-and-commit-lists (forge plan §4.1; decision 7; §4.10 Code)
// Intent: an API lists a repository's branches and the commits of one branch. A commit row holds the short id
//         and the subject line, and nothing else.
// Approach: `CommitRow` has exactly those two fields, so no later reader can leak an author, a date or a tree
//           through it. `GitCodeReader` shells out to `git` against the bare repository, as every Platform read
//           does. A route would join `api_catalog.rs` and call this in the worker.
// Status: implemented in the isolated library, untested, not wired. No route serves it.
/// One commit, as the forge shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub short_id: String,
    pub subject: String,
}

/// The length of a short id.
pub const SHORT_ID_LEN: usize = 12;
/// The most rows one read returns.
pub const MAX_ROWS: usize = 200;
/// The longest branch name a read takes.
const MAX_BRANCH_LEN: usize = 200;

impl CommitRow {
    /// The row of a commit, from its full object id and its message. `None` when the id is not hex of at least
    /// [`SHORT_ID_LEN`] characters.
    pub fn of(oid: &str, message: &str) -> Option<CommitRow> {
        if oid.len() < SHORT_ID_LEN || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(CommitRow {
            short_id: oid[..SHORT_ID_LEN].to_ascii_lowercase(),
            subject: message.lines().next().unwrap_or("").trim().to_string(),
        })
    }
}

/// One branch and the commit it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRow {
    /// The short name, such as `feature-x`.
    pub name: String,
    pub head: CommitRow,
}

/// A repository's default branch at one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trunk {
    /// A full ref name, such as `refs/heads/main`.
    pub ref_name: String,
    pub oid: String,
}

/// Reads a pushed repository with no checkout.
pub trait CodeReader {
    /// At most `limit` branches, by name.
    fn branches(&self, repo: &RepoRef, limit: usize) -> Result<Vec<BranchRow>, ForgeError>;
    /// At most `limit` commits of a branch, newest first.
    fn commits(
        &self,
        repo: &RepoRef,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitRow>, ForgeError>;
    /// The full object id a branch names, for a seam that must pin a commit.
    fn head_oid(&self, repo: &RepoRef, branch: &str) -> Result<String, ForgeError>;
    fn trunk(&self, repo: &RepoRef) -> Result<Trunk, ForgeError>;
}

/// Reads bare repositories under the worker's data directory with the `git` program.
#[derive(Debug, Clone)]
pub struct GitCodeReader {
    pub repos: ReposRoot,
}

/// `git` on one bare repository. Every variable that could point it elsewhere is removed, no system or user
/// configuration is read, and a pushed `refs/replace/` ref cannot swap an object.
fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--git-dir")
        .arg(dir)
        .stdin(Stdio::null());
    cmd
}

fn read(mut cmd: Command, code: &'static str) -> Result<String, ForgeError> {
    let out = cmd
        .output()
        .map_err(|e| ForgeError::failed("forge_git_unavailable", e))?;
    if !out.status.success() {
        return Err(ForgeError::failed(
            code,
            String::from_utf8_lossy(&out.stderr).trim(),
        ));
    }
    // A subject line may be any bytes. A row shows what can be shown.
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The commit a full ref names. `show-ref --verify` takes an exact name and no revision expression.
fn ref_oid(dir: &Path, name: &str) -> Result<String, ForgeError> {
    let mut cmd = git(dir);
    cmd.args(["show-ref", "--verify", "--hash", "--", name]);
    let oid = read(cmd, "forge_unknown_branch")?.trim().to_string();
    if !(40..=64).contains(&oid.len()) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ForgeError::failed(
            "forge_unknown_branch",
            format!("{name} names no commit"),
        ));
    }
    Ok(oid)
}

impl GitCodeReader {
    fn branch(
        &self,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<(std::path::PathBuf, String), ForgeError> {
        if branch.is_empty()
            || branch.len() > MAX_BRANCH_LEN
            || branch.starts_with('-')
            || branch.chars().any(char::is_control)
        {
            return Err(ForgeError::failed(
                "forge_invalid_branch",
                format!("{branch:?}"),
            ));
        }
        let dir = self.repos.dir(repo)?;
        let oid = ref_oid(&dir, &format!("refs/heads/{branch}"))?;
        Ok((dir, oid))
    }
}

impl CodeReader for GitCodeReader {
    fn branches(&self, repo: &RepoRef, limit: usize) -> Result<Vec<BranchRow>, ForgeError> {
        let mut cmd = git(&self.repos.dir(repo)?);
        cmd.arg("for-each-ref")
            .arg(format!("--count={}", limit.clamp(1, MAX_ROWS)))
            .arg("--format=%(refname)%00%(objectname)%00%(contents:subject)")
            .arg("refs/heads/");
        let text = read(cmd, "forge_unreadable_repository")?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\0');
                let name = parts.next()?.strip_prefix("refs/heads/")?.to_string();
                let head = CommitRow::of(parts.next()?, parts.next().unwrap_or(""))?;
                Some(BranchRow { name, head })
            })
            .collect())
    }

    fn commits(
        &self,
        repo: &RepoRef,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitRow>, ForgeError> {
        let (dir, oid) = self.branch(repo, branch)?;
        let mut cmd = git(&dir);
        cmd.args(["log", "--no-show-signature", "--no-color", "--no-notes"])
            .arg(format!("--max-count={}", limit.clamp(1, MAX_ROWS)))
            .arg("--format=%H%x00%s")
            .arg(&oid)
            .arg("--");
        let text = read(cmd, "forge_unreadable_repository")?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let (oid, subject) = line.split_once('\0')?;
                CommitRow::of(oid, subject)
            })
            .collect())
    }

    fn head_oid(&self, repo: &RepoRef, branch: &str) -> Result<String, ForgeError> {
        Ok(self.branch(repo, branch)?.1)
    }

    fn trunk(&self, repo: &RepoRef) -> Result<Trunk, ForgeError> {
        let dir = self.repos.dir(repo)?;
        let mut cmd = git(&dir);
        cmd.args(["symbolic-ref", "-q", "HEAD"]);
        let ref_name = read(cmd, "forge_no_default_branch")?.trim().to_string();
        if !ref_name.starts_with("refs/heads/") {
            return Err(ForgeError::failed("forge_no_default_branch", ref_name));
        }
        let oid = ref_oid(&dir, &ref_name)?;
        Ok(Trunk { ref_name, oid })
    }
}

// Plan: platform-forge-trunk-rule (forge plan §4.1 "Trunk rule" and "Gap"; §7: canon lets a fast-forward push to
//       a protected ref land)
// Intent: only a queue landing moves trunk.
// Approach: `refs.rs`'s `pre-receive` check would ask this rule for every update. A push to the default branch is
//           refused even when it is a fast-forward. A queue landing does not go through `receive-pack` at all: it
//           is a compare-and-swap the queue makes, holding a `ProtectedGreen`. The first push that creates trunk
//           in an empty repository needs its own answer from the feature: under this rule nobody can make it.
// Status: the rule is implemented in the isolated library, untested, not wired. `refs.rs` does not call it, and a
//         fast-forward push to trunk still lands. `ProtectedGreen` has no value, so no `QueueLanding` can be made.
/// What is trying to move a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefMover {
    /// A Git push, from any principal.
    Push,
    /// The queue, landing a candidate whose run a protected receipt made green.
    QueueLanding { green: ProtectedGreen },
}

/// Why trunk did not move.
pub const TRUNK_MOVES_ONLY_BY_QUEUE: &str = "trunk_moves_only_by_queue_landing";

/// Decide one update of `ref_name` in a repository whose default branch is `trunk_ref`. `Err` names the refusal.
/// Any other ref passes here and stays under the existing protected ref rules.
pub fn trunk_rule(trunk_ref: &str, ref_name: &str, mover: &RefMover) -> Result<(), &'static str> {
    match mover {
        RefMover::QueueLanding { green } => match *green {},
        RefMover::Push if ref_name == trunk_ref => Err(TRUNK_MOVES_ONLY_BY_QUEUE),
        RefMover::Push => Ok(()),
    }
}
