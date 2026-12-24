//! Branches, commits, and the trunk rule (forge plan §4.1).

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use super::ci::ProtectedGreen;
use super::{ForgeError, RepoRef, ReposRoot};

// Plan: platform-forge-branch-and-commit-lists (forge plan §4.1; decision 7; §4.10 Code)
// Intent: an API lists a repository's branches and the commits of one branch. A commit row holds the short id
//         and the subject line, and nothing else.
// Approach: `CommitRow` has exactly those two fields, so no later reader can leak an author, a date or a tree
//           through it. `GitCodeReader` shells out to `git` against the bare repository, as every Platform read
//           does. Each list is a page: it answers a cursor when more rows follow. A commit list's cursor pins the
//           head it began at, so a push between two pages neither repeats nor hides a commit.
// Status: implemented, compile only, untested. `src/forge_worker.rs` serves it when the forge is on.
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
/// The deepest commit a list reads to.
const MAX_SKIP: usize = 1_000_000;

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

/// One page of a list. `next` is the cursor of the page after it, or `None` at the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing<T> {
    pub rows: Vec<T>,
    pub next: Option<String>,
}

/// Reads a pushed repository with no checkout.
pub trait CodeReader {
    /// At most `limit` branches in name order, after the branch `after`.
    fn branches(
        &self,
        repo: &RepoRef,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<BranchRow>, ForgeError>;
    /// At most `limit` commits of a branch, newest first, from the cursor `after`.
    fn commits(
        &self,
        repo: &RepoRef,
        branch: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<CommitRow>, ForgeError>;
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

/// The commit and the offset a commit list's cursor names: `<short id of the pinned head>.<rows already read>`. The
/// commit must still be on the branch whose head is `head`, so a cursor never reads a commit the branch does not hold.
fn pinned(dir: &Path, head: &str, cursor: &str) -> Result<(String, usize), ForgeError> {
    let stale = || ForgeError::failed("forge_stale_cursor", "read the list again from its start");
    let (short, skip) = cursor.split_once('.').ok_or_else(stale)?;
    let skip = skip
        .parse::<usize>()
        .ok()
        .filter(|n| *n <= MAX_SKIP)
        .ok_or_else(stale)?;
    if short.len() != SHORT_ID_LEN || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(stale());
    }
    let mut cmd = git(dir);
    cmd.args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{short}^{{commit}}"));
    let oid = read(cmd, "forge_stale_cursor")
        .map_err(|_| stale())?
        .trim()
        .to_string();
    let mut cmd = git(dir);
    cmd.args(["merge-base", "--is-ancestor", &oid, head]);
    read(cmd, "forge_stale_cursor").map_err(|_| stale())?;
    Ok((oid, skip))
}

impl GitCodeReader {
    /// The rows of these commits, by full object id. A commit the repository no longer holds has no row.
    pub fn commit_rows(
        &self,
        repo: &RepoRef,
        oids: &[String],
    ) -> Result<BTreeMap<String, CommitRow>, ForgeError> {
        let wanted: Vec<&String> = oids
            .iter()
            .filter(|oid| {
                (40..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .take(MAX_ROWS)
            .collect();
        if wanted.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut cmd = git(&self.repos.dir(repo)?);
        cmd.args(["log", "--no-show-signature", "--no-color", "--no-notes"])
            .args([
                "--no-walk=unsorted",
                "--ignore-missing",
                "--format=%H%x00%s",
            ])
            .args(&wanted)
            .arg("--");
        let text = read(cmd, "forge_unreadable_repository")?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let (oid, subject) = line.split_once('\0')?;
                Some((oid.to_string(), CommitRow::of(oid, subject)?))
            })
            .collect())
    }

    /// The commit where `head_oid` left `trunk_oid`. Two commits with no common ancestor are a refusal.
    pub fn fork_oid(
        &self,
        repo: &RepoRef,
        trunk_oid: &str,
        head_oid: &str,
    ) -> Result<String, ForgeError> {
        let mut cmd = git(&self.repos.dir(repo)?);
        cmd.args(["merge-base", trunk_oid, head_oid]);
        let oid = read(cmd, "forge_no_common_ancestor")?;
        Ok(oid.trim().to_string())
    }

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
    fn branches(
        &self,
        repo: &RepoRef,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<BranchRow>, ForgeError> {
        let limit = limit.clamp(1, MAX_ROWS);
        let mut cmd = git(&self.repos.dir(repo)?);
        // Git sorts by full ref name, which is the order of the cursor.
        cmd.arg("for-each-ref")
            .arg("--format=%(refname)%00%(objectname)%00%(contents:subject)")
            .arg("refs/heads/");
        let text = read(cmd, "forge_unreadable_repository")?;
        let mut rows: Vec<BranchRow> = text
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\0');
                let name = parts.next()?.strip_prefix("refs/heads/")?.to_string();
                let head = CommitRow::of(parts.next()?, parts.next().unwrap_or(""))?;
                Some(BranchRow { name, head })
            })
            .filter(|row| after.is_none_or(|after| row.name.as_str() > after))
            .take(limit + 1)
            .collect();
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = rows.last().filter(|_| more).map(|row| row.name.clone());
        Ok(Listing { rows, next })
    }

    fn commits(
        &self,
        repo: &RepoRef,
        branch: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<CommitRow>, ForgeError> {
        let limit = limit.clamp(1, MAX_ROWS);
        let (dir, head) = self.branch(repo, branch)?;
        let (oid, skip) = match after {
            None => (head, 0),
            Some(cursor) => pinned(&dir, &head, cursor)?,
        };
        let mut cmd = git(&dir);
        cmd.args(["log", "--no-show-signature", "--no-color", "--no-notes"])
            .arg(format!("--max-count={}", limit + 1))
            .arg(format!("--skip={skip}"))
            .arg("--format=%H%x00%s")
            .arg(&oid)
            .arg("--");
        let text = read(cmd, "forge_unreadable_repository")?;
        let mut rows: Vec<CommitRow> = text
            .lines()
            .filter_map(|line| {
                let (oid, subject) = line.split_once('\0')?;
                CommitRow::of(oid, subject)
            })
            .collect();
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = more.then(|| format!("{}.{}", &oid[..SHORT_ID_LEN], skip + limit));
        Ok(Listing { rows, next })
    }

    fn head_oid(&self, repo: &RepoRef, branch: &str) -> Result<String, ForgeError> {
        Ok(self.branch(repo, branch)?.1)
    }

    fn trunk(&self, repo: &RepoRef) -> Result<Trunk, ForgeError> {
        trunk_of(&self.repos.dir(repo)?)
    }
}

/// The default branch of the repository at `dir`.
pub fn trunk_of(dir: &Path) -> Result<Trunk, ForgeError> {
    let mut cmd = git(dir);
    cmd.args(["symbolic-ref", "-q", "HEAD"]);
    let ref_name = read(cmd, "forge_no_default_branch")?.trim().to_string();
    if !ref_name.starts_with("refs/heads/") {
        return Err(ForgeError::failed("forge_no_default_branch", ref_name));
    }
    let oid = ref_oid(dir, &ref_name)?;
    Ok(Trunk { ref_name, oid })
}

// Plan: platform-forge-trunk-rule (forge plan §4.1 "Trunk rule" and "Gap"; §7: canon lets a fast-forward push to
//       a protected ref land)
// Intent: only a queue landing moves trunk.
// Approach: the `pre-receive` hook (`src/refs.rs`) asks this rule for every update, when the forge is on for the
//           repository. A push to the default branch is refused even when it is a fast-forward. The one push that
//           passes creates a trunk that does not exist yet. An empty repository has no other way to begin: "Platform
//           creates an empty remote first; the agent clones it and makes the first commit" (`platform/docs/prd.md`),
//           and "Creating a protected ref that does not exist yet also lands" (`platform/docs/architecture.md`,
//           "Protected refs", rule 1). It passes no protection by. There is no trunk to protect, the caller may
//           already push, and a push can never delete trunk to create it again.
//           A queue landing does not go through `receive-pack`. It is the compare-and-swap of
//           `queue::SharpEngine::land`, and it holds a `ProtectedGreen` for the very commit it moves trunk to.
// Status: implemented, wired and tested (`platform/tests/forge_landing.rs`). Off for every repository the forge does not name.
/// What is trying to move a ref.
#[derive(Debug, Clone, Copy)]
pub enum RefMover<'a> {
    /// A Git push, from any principal. `creates` is true only when the repository holds no such ref now.
    Push { creates: bool },
    /// The queue, landing the commit `to`, whose run a protected receipt made green.
    QueueLanding {
        green: &'a ProtectedGreen,
        to: &'a str,
    },
}

/// Why trunk did not move.
pub const TRUNK_MOVES_ONLY_BY_QUEUE: &str = "trunk_moves_only_by_queue_landing";
/// Why a landing moved nothing.
pub const LANDING_IS_NOT_THE_GREEN: &str = "landing_is_not_the_green_commit_on_trunk";

/// Decide one update of `ref_name` in a repository whose default branch is `trunk_ref`. `Err` names the refusal.
/// A push to any other ref passes here and stays under the existing protected ref rules.
pub fn trunk_rule(
    trunk_ref: &str,
    ref_name: &str,
    mover: RefMover<'_>,
) -> Result<(), &'static str> {
    match mover {
        RefMover::QueueLanding { green, to }
            if ref_name == trunk_ref && green.commit_oid() == to =>
        {
            Ok(())
        }
        RefMover::QueueLanding { .. } => Err(LANDING_IS_NOT_THE_GREEN),
        RefMover::Push { creates: false } if ref_name == trunk_ref => {
            Err(TRUNK_MOVES_ONLY_BY_QUEUE)
        }
        RefMover::Push { .. } => Ok(()),
    }
}

/// Move trunk from `from` to `to`, or change nothing. `to` must already be in the repository and must contain `from`,
/// so a landing is a fast-forward. Trunk that is at `to` already is a landing that was repeated.
pub(super) fn land_on_trunk(
    dir: &Path,
    from: &str,
    to: &str,
    green: &ProtectedGreen,
) -> Result<(), ForgeError> {
    let trunk = trunk_of(dir)?;
    trunk_rule(
        &trunk.ref_name,
        &trunk.ref_name,
        RefMover::QueueLanding { green, to },
    )
    .map_err(|why| ForgeError::failed("forge_landing_refused", why))?;
    if trunk.oid == to {
        return Ok(());
    }
    if trunk.oid != from {
        return Err(moved_since());
    }
    require_descends(dir, from, to)?;
    let mut cmd = git(dir);
    cmd.args(["update-ref", "-m", "forge queue landing", "--"])
        .args([trunk.ref_name.as_str(), to, from]);
    read(cmd, "forge_trunk_moved").map_err(|_| moved_since())?;
    Ok(())
}

fn moved_since() -> ForgeError {
    ForgeError::failed(
        "forge_trunk_moved",
        "trunk is not where the candidate began, so compose the candidate again",
    )
}

/// Refuse a candidate the repository does not hold, or that leaves out some of trunk.
pub(super) fn require_descends(dir: &Path, from: &str, to: &str) -> Result<(), ForgeError> {
    let full =
        |oid: &str| (40..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit());
    let missing = || {
        ForgeError::failed(
            "forge_candidate_not_on_superfield_remote",
            "push the candidate's branch to the Superfield remote",
        )
    };
    if !full(from) || !full(to) {
        return Err(missing());
    }
    let mut cmd = git(dir);
    cmd.args(["cat-file", "-e"]).arg(format!("{to}^{{commit}}"));
    read(cmd, "forge_candidate_not_on_superfield_remote").map_err(|_| missing())?;
    let mut cmd = git(dir);
    cmd.args(["merge-base", "--is-ancestor", from, to]);
    read(cmd, "forge_trunk_moved").map_err(|_| moved_since())?;
    Ok(())
}
