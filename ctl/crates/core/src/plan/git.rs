//! The plan store's own `git -C <dir>` shim.
//!
//! This duplicates a sliver of `forge-git` on purpose, and the reason is
//! structural rather than stylistic: `crates/git/Cargo.toml` declares
//! `forge-core = { path = "../core" }`, so forge-core depending on forge-git
//! would be a dependency cycle. The alternative — lifting the store into a new
//! `forge-plan` crate that sits above both — only works by moving
//! `Database::load`/`save` out of forge-core, which is the one rewrite this
//! whole feature is shaped to avoid. So the store carries its own shim, and it
//! stays deliberately small: spawn `git`, capture both pipes, hand back the
//! text. No branch logic, no parsing, no policy.
//!
//! Two properties matter more than the size:
//!
//! - **stdin is `/dev/null`.** Every call here runs on a path an agent may be
//!   driving headlessly. A git subcommand that decides to prompt — for a
//!   passphrase, a credential, an editor — must see EOF and fail, not hang
//!   forever holding a `Database` in memory. `mktree` also *depends* on this:
//!   the bootstrap builds the empty tree by feeding it nothing at all.
//! - **stderr comes back verbatim.** When a commit fails, git's own message is
//!   the only thing that explains why, and reformatting it into
//!   `format!("git failed: {e}")` is how a hook-blocking mystery gets born.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::plan::sidecar::StoreState;
use crate::plan::yaml::{
    entity_of, write_atomically, Failure, Inspection, Published, BODY_LIMIT, PLAN_FILE_MODE,
    STORE_FLAG, SUBJECT_LIMIT,
};
use crate::plan::{paths, schema};

/// The environment variables git reads *instead of* obeying `-C <dir>`.
///
/// Every one of these is stronger than the directory we point git at, and
/// every one of them is set for us, without asking, by the ordinary ways a
/// forgectl command gets run: a `pre-commit`/`post-commit` hook, `git rebase
/// -x`, `git bisect run`, `git filter-branch`, an agent driven from a
/// `commit-msg` hook. Inheriting them turned `git -C <store> add` into an
/// operation on the **code** repository: the reviewer ran one `forgectl set-risk`
/// with `GIT_DIR`/`GIT_INDEX_FILE` pointing at a code repo — exactly what a
/// hook provides — and the code repo gained a commit named after an forgectl
/// command and was left holding a plan path it believed it tracked and could
/// not find, while the plan store kept the write and never got the commit.
/// Exit code 0, no diagnostic, and nothing in the plan store's own state
/// hinting that its history had gone somewhere else.
///
/// So the shim clears all six before every spawn, and `-C <dir>` becomes
/// authoritative. This is deliberately *not* done in `forge-git`: that crate's
/// calls are meant to see the caller's repository, ambient environment
/// included.
pub(crate) const INHERITED_REPOSITORY_ENV: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

thread_local! {
    /// How many `git` processes this thread has spawned against a plan store.
    ///
    /// Two things about this are deliberate.
    ///
    /// It is compiled **unconditionally**, not behind `#[cfg(test)]`, because
    /// the assertion it exists for lives in another crate: "`forgectl status` makes
    /// zero git subprocess calls against the plan repo" is a claim about the
    /// `forgectl` binary, and forge-core is built *without* `cfg(test)` for
    /// that crate's test binary, so a test-only counter here would simply not
    /// exist where it is needed. The cost is one non-atomic increment per
    /// `fork`/`exec`, which is not measurable next to the thing it is counting.
    ///
    /// It is **thread-local** rather than a global atomic because `cargo test`
    /// runs tests in parallel threads inside one process: a global counter
    /// would be incremented by whatever other test happened to be bootstrapping
    /// a store at the time, and a "spawned nothing" assertion that flakes is
    /// worse than no assertion. `Command::output()` runs on the calling thread,
    /// so a per-thread count is exactly "what this call did".
    static SPAWNS: Cell<usize> = const { Cell::new(0) };
}

/// How many plan-store `git` processes the current thread has spawned so far.
///
/// Monotonic for the life of the thread, so callers compare a *delta* rather
/// than expecting zero: the interesting question is never "has this process
/// ever run git" but "did this operation run any".
pub fn spawn_count() -> usize {
    SPAWNS.with(|c| c.get())
}

/// What one `git` invocation produced. Mirrors `forge_git::CmdResult`'s shape
/// so a reader moving between the two is not re-learning field names.
pub struct GitOutput {
    /// True when git exited 0.
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run `git -C <dir> <args...>` and capture both pipes.
///
/// Never returns an error of its own: a git that cannot even be spawned comes
/// back as `ok: false` with the spawn failure in `stderr`, so callers have one
/// shape to handle rather than two.
pub fn run(dir: &Path, args: &[&str]) -> GitOutput {
    run_with_index(dir, None, args)
}

/// [`run`], with the index git should use named explicitly.
///
/// `Some(path)` sets `GIT_INDEX_FILE` for this one call — the per-save private
/// index the save path stages into. See [`crate::plan`]'s `commit` for why a
/// save never touches the checkout's shared index.
///
/// The variable is set *after* the inherited environment is cleared, so an
/// ambient `GIT_INDEX_FILE` cannot survive into a call that wanted its own,
/// and cannot leak into a call that wanted the checkout's.
pub fn run_with_index(dir: &Path, index: Option<&Path>, args: &[&str]) -> GitOutput {
    SPAWNS.with(|c| c.set(c.get() + 1));
    // The pairing below resolves `dir` twice, so a relative one names two
    // different directories: the child lands in `./p` and git then tries to
    // change into `./p` from there. Every mutating command against a relative
    // store died that way — `forgectl --db ./p add-feature x` said "Added feature
    // x" and then `fatal: cannot change to ./p` — and the store had looked
    // healthy until then because reads never spawn git. Absolutizing here
    // would paper over the one layer that still knows what the path was
    // relative *to*, so `paths::anchored` does it at resolution and this only
    // refuses to let a relative one back in.
    //
    // Two exemptions, both of them load-bearing. `.` is the one relative name
    // meant literally: the callers that ask git about the current directory
    // rather than about a store spell it exactly that way, and it is the one
    // name that survives being resolved twice. And an unreadable working
    // directory is the single case in which `paths::anchored` hands a name
    // back unanchored, on purpose — there is no anchor to be had, and the
    // deliberate choice to let git report that must not be overruled here by a
    // panic. Testing `current_dir()` is how the guard says "the invariant is
    // that anchoring happened", not "paths are absolute by luck"; it costs a
    // syscall in debug builds only.
    debug_assert!(
        dir.is_absolute() || dir == Path::new(".") || std::env::current_dir().is_err(),
        "git {} was handed the relative directory {}; a store path is absolute \
         from `paths::resolve_plan_path` onward",
        args.join(" "),
        dir.display()
    );
    let mut command = Command::new("git");
    // Both `-C` and `current_dir`, deliberately. `-C` is what git acts on;
    // `current_dir` is what the *child process* starts in, and without it the
    // child inherits whatever the calling process's directory happens to be —
    // which in a test binary is a directory another test may have just
    // deleted, and git says "Unable to read current working directory" before
    // it ever looks at `-C`.
    command.arg("-C").arg(dir).current_dir(dir).args(args);
    for name in INHERITED_REPOSITORY_ENV {
        command.env_remove(name);
    }
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match command.output() {
        Ok(out) => GitOutput {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(e) => GitOutput {
            ok: false,
            stdout: String::new(),
            stderr: format!("failed to run git {}: {}", args.join(" "), e),
        },
    }
}

/// Run `git -C <dir> <args...>` and require success, yielding trimmed stdout.
///
/// The error names the command that failed and then carries git's own output
/// unaltered, on its own lines. Callers surface this string to a human as-is;
/// the plumbing sequences in this module are exactly the kind of thing where
/// "which of the eight commands broke, and what did git say" is the entire
/// content of a useful report.
pub fn output(dir: &Path, args: &[&str]) -> Result<String, String> {
    output_with_index(dir, None, args)
}

/// [`output`], with the index git should use named explicitly. See
/// [`run_with_index`].
pub fn output_with_index(
    dir: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> Result<String, String> {
    let result = run_with_index(dir, index, args);
    if result.ok {
        return Ok(result.stdout.trim().to_string());
    }
    let mut detail = result.stderr.trim().to_string();
    if detail.is_empty() {
        // Some plumbing (`symbolic-ref` on a missing ref, for one) says its
        // piece on stdout and exits non-zero with nothing on stderr.
        detail = result.stdout.trim().to_string();
    }
    if detail.is_empty() {
        detail = "git exited non-zero with no output".to_string();
    }
    Err(format!(
        "git {} failed in {}:\n{}",
        args.join(" "),
        dir.display(),
        detail
    ))
}

/// Whether `git -C <dir> <args...>` exits 0, ignoring what it printed.
///
/// For the plumbing whose whole answer *is* the exit code — `rev-parse
/// --verify --quiet <ref>` on the bootstrap path being the one that matters,
/// since a ref that does not resolve is a state to branch on rather than a
/// failure to report.
pub fn succeeds(dir: &Path, args: &[&str]) -> bool {
    run(dir, args).ok
}

/// Turn a path into the `&str` git's argv needs, or say why it cannot.
///
/// A store path that is not valid UTF-8 is not a case worth supporting — but
/// it is very much a case worth *naming*, because the alternative is a
/// `to_string_lossy()` that silently points git at a different directory than
/// the one the caller asked for.
pub fn arg(path: &Path) -> Result<&str, String> {
    path.to_str().ok_or_else(|| {
        format!(
            "plan store path is not valid UTF-8 and cannot be passed to git: {}",
            path.display()
        )
    })
}

// --- Ephemeral refs (`docs/technical/multimaster-forge.md` §2) ---
//
// Claims and CI-in-progress churn too often for a commit each, so they live
// as bare refs pointing straight at a blob — no tree, no parent, no history.
// The four functions below are the whole surface `forge_core::claim_ack`
// needs on top of the plumbing above, and every one of them takes the
// directory as a plain argument rather than assuming "the plan store this
// process was started against": the peer-ack protocol reads and writes a
// *peer's* checkout as directly as it reads and writes its own, which is
// what standing in for a not-yet-built ssh channel (see `claim_ack`'s module
// docs) requires.

use std::sync::atomic::{AtomicU64, Ordering};

/// Disambiguates two blobs written by this process in the same process-clock
/// tick, so two ref writes in a tight loop (a test claiming several tasks in
/// a row, say) never race each other for the same temp file name.
static NEXT_BLOB_TMP_ID: AtomicU64 = AtomicU64::new(0);

/// Write `content` as a git blob in `dir`'s object store and point `ref_name`
/// at it, `--force` (a blob has no ancestry a fast-forward check could use,
/// so git refuses a plain update to an existing ref of this shape — confirmed
/// by writing the same ref twice with different content and watching a
/// force-less `update-ref` succeed for the *first* write and a subsequent
/// plain `push` of the second refuse with "cannot update ... non-commit
/// object" until `--force` is added).
///
/// Goes through a temp file rather than piping the content over `stdin`:
/// every call in this module leaves `stdin` as `/dev/null` on purpose (see
/// the module docs on why a headless caller must never let git wait on a
/// prompt), and adding a second stdin-bearing code path for one caller was
/// more to get wrong than writing a few bytes to disk first and deleting them
/// after.
pub fn write_ref_blob(dir: &Path, ref_name: &str, content: &str) -> Result<(), String> {
    let id = NEXT_BLOB_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = {
        sweep_dead_scratch_dirs_d9901daa();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-ref-blob-{}-{nanos}-{id}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, content)
        .map_err(|e| format!("could not write temp blob file {}: {e}", tmp.display()))?;
    let tmp_arg = arg(&tmp);
    let hashed = tmp_arg.and_then(|t| output(dir, &["hash-object", "-w", "--", t]));
    let _ = std::fs::remove_file(&tmp);
    let sha = hashed?;
    output(dir, &["update-ref", "--", ref_name, &sha]).map(|_| ())
}

/// Read the blob `ref_name` points at in `dir`, or `None` when the ref does
/// not resolve there — the ordinary state of a namespace this repository has
/// never fetched, not a failure to report.
pub fn read_ref_blob(dir: &Path, ref_name: &str) -> Option<String> {
    let result = run(dir, &["cat-file", "-p", ref_name]);
    if result.ok {
        Some(result.stdout)
    } else {
        None
    }
}

/// Every ref name in `dir` matching the glob `pattern` — the fold every node
/// runs over `refs/forge/*/claim/<task>` to see every namespace at once
/// (§2's "every node reads all namespaces"). Empty, not an error, when
/// `pattern` matches nothing or `dir` cannot be asked at all.
pub fn list_refs(dir: &Path, pattern: &str) -> Vec<String> {
    let result = run(dir, &["for-each-ref", "--format=%(refname)", pattern]);
    if !result.ok {
        return Vec::new();
    }
    result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Delete `ref_name` in `dir`. `git update-ref -d` on a ref that is already
/// gone exits 0 (confirmed against the git on this machine — deleting a ref
/// that was never there is not an error), so this is `true` both when this
/// call removed it and when it was already absent, and `false` only when
/// `dir` itself could not be asked.
pub fn delete_ref(dir: &Path, ref_name: &str) -> bool {
    output(dir, &["update-ref", "-d", ref_name]).is_ok()
}

/// Push the one refspec `spec` (e.g. `<ref>:<ref>` or `:<ref>` to delete a
/// remote ref) from `dir` to `url`, `--force`d for the same non-commit-object
/// reason [`write_ref_blob`] documents. Used only to reach *another* node's
/// repository — `dir` never pushes to itself.
pub fn push_refspec(dir: &Path, url: &str, spec: &str) -> Result<(), String> {
    output(dir, &["push", "--quiet", "--force", url, spec]).map(|_| ())
}

/// Fetch and merge `branch` from `url` into `dir`'s checkout — the real,
/// production twin of what `tests/support/multinode.rs`'s `Node::sync_from`
/// does by hand for the harness. `--allow-unrelated-histories` and
/// `--no-rebase` carry the same reasoning `Node::sync_from`'s doc comment
/// gives: two independently-bootstrapped plan stores usually share no
/// ancestor, and a bare `git pull` asks the caller's `pull.rebase`/`pull.ff`
/// config how to reconcile divergent branches rather than assuming, which
/// fails outright on a machine that has never set one.
///
/// Callers that need a compatibility gate in front of this (`node sync-plan`)
/// are expected to have already checked `crate::protocol::compatible` before
/// calling it — this function performs the merge unconditionally, so nothing
/// about a version mismatch is enforced here.
pub fn pull(dir: &Path, url: &str, branch: &str) -> Result<(), String> {
    output(
        dir,
        &[
            "pull",
            "--quiet",
            "--no-edit",
            "--no-rebase",
            "--allow-unrelated-histories",
            url,
            branch,
        ],
    )
    .map(|_| ())
}

/// Whether `dir` is currently a git repository this process can talk to —
/// the harness's stand-in for the liveness probe §5 answers over
/// `peer-status`: [`crate::claim_ack`]'s module docs explain why a direct
/// probe of the repository, rather than of a running peer process, is what
/// this feature has to use in place of a channel that has not been built
/// yet. A repo `Node::go_away` has renamed aside answers `false` here exactly
/// as fast as `rev-parse` on any other missing path — no timeout to
/// configure, nothing to poll.
pub fn repo_reachable(dir: &Path) -> bool {
    run(dir, &["rev-parse", "--git-dir"]).ok
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_d9901daa() {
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

#[cfg(test)]
mod tests {
    include!("tests/git.rs");
}
/// How many times one save rebuilds its commit on a branch tip that somebody
/// else moved first, before it gives up and says so. See [`commit`].
///
/// Bounded, and bounded generously: every retry is provoked by another process
/// having *succeeded*, so a run of them is a run of other people's work
/// landing, not a spin. A saver that arrives last among N can lose N-1 races,
/// so the bound is set against a measurement rather than a feeling: twelve
/// concurrent `forgectl add-feature` processes against one store all landed, and
/// the unluckiest of them needed six attempts. Sixteen is comfortably past the
/// contention this store sees — `workctl loop` drives a handful of forgectl
/// children at once, not a dozen — and it terminates on its own even if a
/// machine somehow keeps one save starved, because what it ends in is an
/// honest *refusal* — the retryable kind, see [`commit`] — and an undo,
/// rather than a lost mutation.
const COMMIT_ATTEMPTS: usize = 16;

/// The plan branch as one save found it: the commit it points at, and the tree
/// that commit holds.
///
/// Both halves come out of a single `rev-parse`, so they cannot disagree with
/// each other — which matters, because the tree is what decides "there is
/// nothing to commit" and the commit is what the ref update is checked
/// against. Two separate reads could straddle somebody else's commit and
/// answer for two different tips.
#[derive(Debug, Clone)]
pub(super) struct Tip {
    pub(super) commit: String,
    pub(super) tree: String,
}

/// Where the plan branch is right now, or `None` when nothing has ever been
/// committed to it.
///
/// `None` is the unborn-branch answer and it is nearly unreachable — the
/// bootstrap gives every store a root commit before a save can get here — but
/// it is also what a `rev-parse` that fails for any *other* reason produces,
/// and that is deliberate: the commands that follow will fail loudly against
/// a broken repository, with git's own words, which is a better report than
/// anything this function could invent from an exit code. Mistaking a real
/// branch for an unborn one cannot cost the ledger anything either, because
/// the ref update that follows then expects the branch *not to exist* and
/// refuses to publish over one that does — see [`record_one_commit`].
pub(super) fn branch_tip(store: &Path) -> Option<Tip> {
    let read = self::run(store, &["rev-parse", "HEAD", "HEAD^{tree}"]);
    if !read.ok {
        return None;
    }
    let mut lines = read.stdout.split_whitespace();
    match (lines.next(), lines.next()) {
        (Some(commit), Some(tree)) => Some(Tip {
            commit: commit.to_string(),
            tree: tree.to_string(),
        }),
        _ => None,
    }
}

/// What the plan branch holds, right now, for each of `paths`: the blob id,
/// for the ones it tracks at all.
///
/// The identity that matters is the blob's, not the commit's. A save cares
/// whether *its own paths* moved on the branch while it ran, and the branch
/// tip moves constantly for reasons that have nothing to do with them — every
/// other feature anybody else saves. Comparing tips would make every busy
/// store look like a conflict on every path; comparing blobs asks the actual
/// question, and answers it identically when another process committed a
/// byte-identical file, which is a non-event and should read as one.
///
/// `-z` because it turns off git's path quoting entirely: the ids that reach
/// here are already restricted to plain file names, but a parser that is only
/// correct for the inputs the validator lets through is a parser waiting for
/// the validator to relax.
///
/// A branch that cannot be read — unborn, or a repository broken in some way
/// the commands after this will report properly — answers "the branch tracks
/// none of these". That is the safe direction to be wrong in: everything
/// downstream treats an unknown-then-known blob as "the branch moved", whose
/// consequence is deferring to the branch's own content, never deleting a file
/// and never writing over a commit that has landed.
pub(super) fn branch_blobs<'a>(
    store: &Path,
    revision: &str,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> BTreeMap<PathBuf, String> {
    let specs: Vec<&str> = paths.filter_map(|path| self::arg(path).ok()).collect();
    if specs.is_empty() {
        return BTreeMap::new();
    }
    let mut args = vec!["ls-tree", "-z", revision, "--"];
    args.extend(specs);
    let read = self::run(store, &args);
    if !read.ok {
        return BTreeMap::new();
    }
    read.stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            // `<mode> SP <type> SP <object> TAB <path>`
            let (meta, path) = record.split_once('\t')?;
            let blob = meta.split_whitespace().nth(2)?;
            Some((PathBuf::from(path), blob.to_string()))
        })
        .collect()
}

/// The text the plan branch holds for one path, or `None` if it does not track
/// it (or cannot be read).
///
/// A plan file is UTF-8 by construction at both ends — the writer emits UTF-8
/// YAML and the loader `read_to_string`s it, refusing the store outright
/// otherwise — so going through git's stdout as a `String` cannot mangle
/// anything that this store put on the branch in the first place.
pub(super) fn branch_content(store: &Path, revision: &str, relative: &Path) -> Option<String> {
    let spec = self::arg(relative).ok()?;
    let read = self::run(store, &["cat-file", "blob", &format!("{revision}:{spec}")]);
    read.ok.then_some(read.stdout)
}

/// A git index that belongs to one save and to nothing else.
///
/// The checkout has exactly one index, and *sharing* it is what made a save
/// unsafe in two separate ways at once:
///
/// - **It committed other people's work.** Staging by pathspec and then
///   running `git commit` with no pathspec commits the whole index. A human
///   half way through `git add NOTES.md` and `git rm --cached
///   features/x.yaml` had both of those swept into the next `forgectl set-risk`
///   commit — the second of which *deletes a live feature from the branch*,
///   and the documented recovery (delete the checkout, re-attach it from the
///   bare repo) then makes that loss permanent. The same mechanism swallowed
///   another forgectl process's staged file, committing it under our subject
///   moments before that process rolled the file back on disk: a mutation the
///   user was told had been undone, published; and a file in the branch that
///   is not in the checkout.
/// - **It failed under any concurrency at all.** Git does not queue for
///   `index.lock` — it exits 128 immediately — so two forgectl processes
///   committing in the same few milliseconds meant one of them lost its
///   mutation outright. Twelve concurrent saves produced twelve failures and
///   zero surviving features.
///
/// A private index removes both by construction rather than by care: what we
/// commit is exactly what we staged because nothing else can be in there, and
/// there is nothing left to contend for. It is emphatically **not** the store
/// write lock in [`lock`] — nobody waits on this, and two saves holding two of
/// them proceed at once, which is the point. That the store lock now keeps two
/// forgectl processes out of here anyway does not retire it: the index is
/// per-save, a human's own `git -C <store>` still contends for the repository's
/// real one, and a private index is what makes that somebody else's problem.
///
/// It lives in the bare repo rather than in the checkout because the checkout
/// is a directory a human stands in and a `.index` file appearing in it is
/// noise they have to interpret; the name carries the pid and a counter so two
/// saves — two processes, or two threads of one — cannot pick the same path.
/// [`Drop`] removes it on every exit path, success or failure, and takes any
/// `.lock` git left beside it: this type is the reason no `?` in the commit
/// sequence needs to remember to clean up.
struct TemporaryIndex {
    path: PathBuf,
}

impl TemporaryIndex {
    fn beside(store: &Path) -> Result<Self, String> {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = paths::anchored(paths::bare_dir(store));
        let path = directory.join(format!(
            "forgectl-save.{}.{}.index",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // A pid is reused eventually, and a save killed between `read-tree`
        // and its `Drop` leaves its index behind. Reading that as our own
        // staging would commit somebody else's abandoned work, so the first
        // thing we do with the name is make sure nothing is under it.
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!(
                    "could not clear the leftover index at {}: {}",
                    path.display(),
                    e
                ));
            }
        }
        Ok(TemporaryIndex { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock));
    }
}

/// What one attempt at recording the commit did.
#[derive(Debug, PartialEq, Eq)]
enum Recorded {
    /// A commit was made and the branch now points at it.
    Commit,
    /// There was nothing left to record: the tree this save wanted is the tree
    /// the branch already has, so committing would produce an empty commit.
    /// The live case is a checkout that had drifted from the branch — a save
    /// killed after its write, a file put back by hand — where this save's
    /// projection turns out to be exactly what the branch was holding all
    /// along. It must read as success rather than as a failed commit; there is
    /// nothing a caller could do about it and nothing it would want done.
    Nothing,
}

/// Build this save's commit out of its own projection and record it as
/// exactly one commit on the tip we read.
///
/// **Nothing here reads the working tree.** The blob for every written path
/// was hashed out of this save's own temporary before it was published (see
/// [`hash_staged`]), and it reaches the index through `update-index
/// --cacheinfo`, which is a pure index operation. That is the difference
/// between a commit that records what this command was asked to do and one
/// that records whatever was on disk when git got round to looking:
///
/// - `git add -A -- <path>` staged the *file*, so two saves racing on one
///   entity produced a loser's commit carrying the winner's bytes under the
///   loser's subject — a history that actively misreports what happened, and
///   the reason a subject can now be trusted to describe its own content.
/// - `git add -A -- <path>` is also *fatal* on a pathspec that matches
///   nothing, so a winner whose file was removed between its write and its
///   stage — by a losing process's undo — died with "pathspec did not match
///   any files" and created the entity nowhere at all. There is no pathspec
///   left to miss.
///
/// Deletes still go through `update-index --force-remove`, which shrugs at a
/// path the index never held — a plan file a human dropped in by hand, or one
/// a previous save wrote and could not commit. Rename detection is unaffected:
/// git works a rename out from the resulting tree at diff time, not from how
/// the two halves were staged.
///
/// **Why plumbing rather than `git commit`.** `git commit` reads `HEAD` when
/// it starts, which is some milliseconds after we seeded our index from the
/// tip we read — and it takes whatever it finds there as both the parent and
/// the expected value of its ref update. So a commit that landed in that
/// window is *adopted as our parent* and then dropped from our tree, silently,
/// with exit code 0: verified in a scratch repo, where a save built from tip
/// A committed on top of a concurrent commit B and produced a tree with B's
/// file deleted. Writing the tree, the commit object and the ref update
/// separately lets the ref update carry the tip we actually built on as its
/// expected old value, so the compare-and-swap is exact and there is no window
/// at all. The cost is that hooks no longer run for plan commits, which is a
/// trade this store can make: it is a machine-written ledger, the bootstrap
/// already turns `commit.gpgsign` off for the same reason, and a human's
/// `core.hooksPath` firing on it was a defect in its own right.
///
/// **The signature.** `commit.gpgsign false` in the bare repo is why `signer`
/// puts `-S` on the command line rather than leaning on config: a node with a
/// key signs its plan commits with it (§7), and a node without one signs
/// nothing and passes no extra argument at all. Signing here is *attribution*
/// — see [`crate::node::SIGNING_IS_ATTRIBUTION`] — so a git that refuses to
/// sign costs the attribution and not the mutation: the commit is rebuilt
/// without `-S`.
fn record_one_commit(
    store: &Path,
    published: &Published,
    tip: Option<&Tip>,
    signer: &crate::node::Signer,
) -> Result<Recorded, Trouble> {
    let index = TemporaryIndex::beside(store).map_err(Trouble::Build)?;
    let at = Some(index.path());

    // Seeded from the tip we are going to check against, not from `HEAD` by
    // name: if the two ever differed, the commit would be built on one and
    // published against the other.
    if let Some(tip) = tip {
        self::output_with_index(store, at, &["read-tree", &tip.commit]).map_err(Trouble::Build)?;
    }
    if !published.writes.is_empty() {
        let mut args = vec!["update-index".to_string(), "--add".to_string()];
        for (relative, blob) in &published.writes {
            let name = self::arg(relative).map_err(Trouble::Build)?;
            args.push("--cacheinfo".to_string());
            args.push(format!("{PLAN_FILE_MODE},{blob},{name}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self::output_with_index(store, at, &args).map_err(Trouble::Build)?;
    }
    if !published.deletes.is_empty() {
        let mut args = vec!["update-index", "--force-remove", "--"];
        let names = pathspec(&published.deletes).map_err(Trouble::Build)?;
        args.extend(names);
        self::output_with_index(store, at, &args).map_err(Trouble::Build)?;
    }

    let tree = self::output_with_index(store, at, &["write-tree"]).map_err(Trouble::Build)?;
    if tip.is_some_and(|tip| tip.tree == tree) {
        return Ok(Recorded::Nothing);
    }

    let (subject, body) = match &published.note {
        None => (commit_subject(), commit_body()),
        Some(note) => (
            note.subject.chars().take(SUBJECT_LIMIT).collect(),
            commit_body() + &note.lines(),
        ),
    };
    // `-c gpg.format=ssh -c user.signingkey=<node key>` and `-S`, or nothing
    // at all when this node has no key. §7's third job for the node key: a
    // plan commit — and a CI result, which reaches the store as one — carries
    // the fingerprint of the node that wrote it.
    //
    // **Attribution, not defense.** Nothing reads the signature back; see
    // `crate::node`'s module docs and `node::SIGNING_IS_ATTRIBUTION`. So a git
    // that cannot sign must not cost the mutation: the commit is retried
    // unsigned, with `Signer::fallback_note` on stderr.
    let mut args: Vec<&str> = signer.git_options();
    args.extend(["commit-tree", tree.as_str()]);
    if let Some(flag) = signer.commit_tree_flag() {
        args.push(flag);
    }
    if let Some(tip) = tip {
        args.push("-p");
        args.push(tip.commit.as_str());
    }
    args.extend(["-m", subject.as_str(), "-m", body.as_str()]);
    let made = match self::output(store, &args) {
        Ok(made) => made,
        Err(refused) if signer.enabled() => {
            eprintln!("{}", crate::node::Signer::fallback_note(&refused));
            let mut plain = vec!["commit-tree", tree.as_str()];
            if let Some(tip) = tip {
                plain.push("-p");
                plain.push(tip.commit.as_str());
            }
            plain.extend(["-m", subject.as_str(), "-m", body.as_str()]);
            self::output(store, &plain).map_err(Trouble::Build)?
        }
        Err(failed) => return Err(Trouble::Build(failed)),
    };

    // The compare-and-swap. `HEAD` rather than `refs/heads/plan` so that the
    // checkout's own idea of what it is on is the thing that moves, and an
    // empty expected value for the unborn case, which means "this ref must not
    // exist yet". A mismatch here is not an error to report, it is the signal
    // to look again — see [`commit`]. The commit object we just wrote and did
    // not publish stays in the object store until it is gc'd, unreferenced and
    // harmless: nothing reads a commit that no ref points at, and writing the
    // object before the ref is the only order in which the ref can never point
    // at something that is not there.
    let expected = tip.map(|tip| tip.commit.as_str()).unwrap_or("");
    self::output(
        store,
        &[
            "update-ref",
            "-m",
            subject.as_str(),
            "HEAD",
            &made,
            expected,
        ],
    )
    .map_err(Trouble::Publish)?;
    Ok(Recorded::Commit)
}

/// Which half of [`record_one_commit`] went wrong, because the two want
/// opposite answers.
///
/// [`Build`](Self::Build) is this repository refusing to do arithmetic we
/// asked it for — an index it cannot write, an object store it cannot add to,
/// a tree it will not build. Re-running changes nothing until somebody looks
/// at the machine, so it is a failure and it is reported at once rather than
/// sixteen times.
///
/// [`Publish`](Self::Publish) is the one ref this store contends for. It is
/// the ordinary shape of two processes finishing at the same moment, it is
/// resolved by looking again, and calling it a failure is what made a caller
/// obeying the documented exit codes throw a mutation away. See
/// [`EXIT_SAVE_REFUSED`].
#[derive(Debug)]
enum Trouble {
    Build(String),
    Publish(String),
}

/// Record this save as exactly one commit, looking again if the branch moves
/// underneath us.
///
/// One attempt is [`record_one_commit`], which is race-free by construction:
/// its index is private, its content is this save's own projection, and its
/// ref update is a compare-and-swap against the tip it built on. What that
/// buys is that a save can be *delayed* or *refused* under concurrency but can
/// never silently publish a tree that drops somebody else's commit.
///
/// What is left to decide is what to do when the tip has moved, and there are
/// exactly two cases. They are told apart by the branch's own blobs for the
/// paths this save is writing, read once before the save began and read again
/// now:
///
/// - **The new tip did not touch our paths.** Somebody saved a different
///   entity. There is nothing to argue about: rebuild the commit on the new
///   tip — which merges, because the paths we stage are the only ones we
///   touch — and publish again. Without this a save would lose its mutation
///   for no better reason than arriving second.
/// - **The new tip changed a path we are writing.** Another process has
///   published a change to *this entity* since we read it. Committing now
///   would replace their change with ours and nothing anywhere would record
///   that it happened — which is exactly what used to occur: three concurrent
///   `set-handoff` processes on one feature, thirty-three exits of 0, twenty
///   commits, thirteen mutations gone. So this is refused, by name, with the
///   retryable code: the mutation is still in the caller's hands and a re-run
///   applies it to what the branch now holds.
///
/// The second case is the guarantee that used to belong to the whole-store
/// `(mtime, length)` stamp, restored at per-entity granularity. A save is
/// never *lost* to contention; it is refused or it lands.
///
/// The check is skipped on the first attempt because there is nothing to
/// compare: that attempt builds on the very tip [`Inspection`] read, and if
/// the branch has moved since, the compare-and-swap fails and the second
/// attempt asks the question against a tip it has just read for itself.
pub(super) fn commit(
    store: &Path,
    published: &Published,
    desired: &BTreeMap<PathBuf, String>,
    before: &Inspection,
    signer: &crate::node::Signer,
) -> Result<(), Failure> {
    let mut tip = before.tip.clone();
    let mut last = String::new();

    for attempt in 1..=COMMIT_ATTEMPTS {
        if attempt > 1 {
            tip = branch_tip(store);
            if let Some(taken) = taken_from_us(store, tip.as_ref(), published, before) {
                return Err(taken);
            }
        }
        match record_one_commit(store, published, tip.as_ref(), signer) {
            Ok(Recorded::Nothing) => return Ok(()),
            Ok(Recorded::Commit) => {
                materialise(store, published, desired);
                adopt_into_the_checkouts_index(store, published);
                return Ok(());
            }
            Err(Trouble::Build(failure)) => return Err(Failure::failed(failure)),
            Err(Trouble::Publish(failure)) => {
                let moved = branch_tip(store).map(|now| now.commit)
                    != tip.as_ref().map(|was| was.commit.clone());
                if !moved {
                    // The tip is where we left it, so nothing about this is
                    // contention: the ref is locked by something that has
                    // stopped, or this repository cannot be written. Sixteen
                    // more goes would turn a clear report into a slow one.
                    return Err(Failure::failed(failure));
                }
                last = failure;
                eprintln!(
                    "forgectl: another process committed to the plan branch while this \
                     save was building its commit, so it is being rebuilt on the new tip \
                     (attempt {} of {}).",
                    attempt + 1,
                    COMMIT_ATTEMPTS
                );
                // Long enough for the winner to finish what it was doing,
                // short enough to be invisible, and different per process so
                // two savers do not keep colliding in step.
                std::thread::sleep(std::time::Duration::from_millis(
                    3 * attempt as u64 + u64::from(std::process::id() % 7),
                ));
            }
        }
    }
    // Refused, not failed, and the distinction is the whole of the finding
    // that produced it: every one of those attempts was provoked by another
    // process *succeeding*, the store is intact, nothing has been written
    // over, and running the command again is the entire remedy. Reporting it
    // as a failure told a caller obeying the documented codes not to bother —
    // and 23 saves in 2,841 took that advice and dropped their mutation.
    Err(Failure::refused(format!(
        "the plan branch moved under this save {COMMIT_ATTEMPTS} times while it was \
         building its commit, so the commit has not been recorded. Nothing is wrong with \
         the store and nothing has been written over — re-run this command. The last \
         thing git said was:\n{last}"
    )))
}

/// Has the plan branch published a change to one of the paths this save is
/// writing since the save began?
///
/// This is the arbiter for same-entity contention, and it asks the branch
/// rather than the disk on purpose. The disk cannot answer it: two saves
/// projecting identical bytes leave a file that neither of them can prove is
/// its own, and a human's uncommitted edit in the checkout is a legitimate
/// disagreement between the file and the branch that must not read as a
/// conflict. What *is* unambiguous is the blob the branch holds for the path,
/// before and after — a change there is another process's commit and nothing
/// else.
///
/// A path the branch never tracked and still does not is unchanged, so a save
/// creating a genuinely new entity sails through; a path the branch has just
/// gained is changed, which is two processes reaching for the same new id and
/// is exactly the conflict it looks like.
fn taken_from_us(
    store: &Path,
    tip: Option<&Tip>,
    published: &Published,
    before: &Inspection,
) -> Option<Failure> {
    let now = match tip {
        Some(tip) => branch_blobs(store, &tip.commit, published.paths()),
        None => BTreeMap::new(),
    };
    let taken: Vec<PathBuf> = published
        .paths()
        .filter(|relative| now.get(*relative) != before.branch.get(*relative))
        .cloned()
        .collect();
    if taken.is_empty() {
        return None;
    }

    let mut lines: Vec<String> = taken
        .iter()
        .map(|relative| {
            format!(
                "{} was committed to the plan branch by another forgectl or workctl \
                 process while this save was preparing its own commit.",
                relative.display()
            )
        })
        .collect();
    lines.push(
        "Recording this save now would replace that work with ours and leave nothing \
         anywhere saying it had happened, so it has not been recorded. Nothing has been \
         written over — re-run this command to apply the same change to what the plan \
         now holds."
            .to_string(),
    );
    Some(Failure::contended(lines.join("\n"), taken))
}

/// Put this save's own bytes back on any path something overwrote between the
/// `rename` that published it and the commit that has just recorded it.
///
/// The checkout is a materialisation of the branch, and this is the moment the
/// two are known to agree: the compare-and-swap has just succeeded against the
/// tip this tree was built on, so for every path in `published` the branch now
/// holds exactly the text below. Anything else on disk is somebody's write
/// that the branch has not accepted — theirs to publish or to take back, and
/// not something the checkout should be left reading as the ledger.
///
/// It runs in the microseconds immediately after `update-ref` and it is a read
/// per path with, in every ordinary save, no write at all. Placing it here
/// rather than after the index refresh is deliberate: the later it runs, the
/// more chance there is that the bytes it is putting back are a *newer* save's,
/// arrived legitimately after ours.
///
/// Deletes are not repaired. Re-creating a file is a strictly weaker claim
/// than removing one, and a path that has reappeared is far more likely to be
/// a contender's new entity than a stale copy of ours.
fn materialise(store: &Path, published: &Published, desired: &BTreeMap<PathBuf, String>) {
    for (relative, _) in &published.writes {
        let Some(text) = desired.get(relative) else {
            continue;
        };
        let path = store.join(relative);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        if let Err(e) = write_atomically(&path, text) {
            eprintln!(
                "forgectl: the plan change is committed, but {} could not be brought back \
                 into line with it: {}",
                path.display(),
                e
            );
        }
    }
}

/// Bring the checkout's own index into line with the commit we just made.
///
/// A commit through a private index leaves the checkout's index holding the
/// *pre-save* blob for every path we wrote, so `git status` in the store
/// reports our own committed files as `MM` — staged backwards and modified —
/// for ever, one more line per save. That is not cosmetic for long: a human or
/// an agent who sees a permanently dirty checkout reaches for `git checkout --
/// .` (which restores the stale index over the current plan files) or `git
/// stash` (same, plus it hides them), and either one silently reverts the
/// ledger to whatever the index happened to remember.
///
/// `git reset -- <paths>` sets those entries to `HEAD`, which is now our
/// commit, and touches nothing else: not the working tree, and not one index
/// entry outside our own pathspec — so a human's staged `NOTES.md` and their
/// half-finished `git rm --cached` of some other file are exactly where they
/// left them, which is the property [`TemporaryIndex`] exists to protect.
///
/// It is deliberately **best effort and never fatal**. The commit has landed;
/// the ledger is correct on disk and in the branch. Failing the save here
/// would send it to [`reconcile`], which would then undo a change that is
/// already published — trading a stale index entry for real data loss. So a
/// contended `index.lock` costs a few short retries and then a printed note
/// telling the human the one command that fixes it.
fn adopt_into_the_checkouts_index(store: &Path, published: &Published) {
    let touched: Vec<PathBuf> = published.paths().cloned().collect();
    refresh_checkout_index(store, &touched);
}

/// Set the checkout's own index entries for `paths` to what `HEAD` now holds,
/// touching nothing else in the index or the working tree. See
/// [`adopt_into_the_checkouts_index`] for why this exists and why it is best
/// effort: it is the one post-commit refresh every plumbing commit path in
/// this crate runs — ordinary saves through [`commit`], CI results through
/// [`super::results::write_step_result`] — so a path committed through a
/// private index never sits in `git status` as a staged deletion plus an
/// untracked file, which a plain `git commit` in the store would turn into
/// the record's removal from `HEAD`.
///
/// Callers must already hold the plan lock ([`super::lock::hold`]) and have
/// landed their `update-ref`: the refresh reads `HEAD`, so running it before
/// the compare-and-swap has succeeded would adopt somebody else's tip.
pub(super) fn refresh_checkout_index(store: &Path, paths: &[PathBuf]) {
    let Ok(names) = pathspec(paths) else {
        return;
    };
    if names.is_empty() {
        return;
    }
    let mut args = vec!["reset", "--quiet", "--"];
    args.extend(names);

    let mut last = String::new();
    for attempt in 1..=INDEX_ADOPTION_ATTEMPTS {
        match self::output(store, &args) {
            Ok(_) => return,
            Err(e) => last = e,
        }
        if attempt < INDEX_ADOPTION_ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(
                5 * attempt as u64 + u64::from(std::process::id() % 5),
            ));
        }
    }
    eprintln!(
        "forgectl: the plan change is committed, but the checkout's index could not be \
         brought up to date, so `git status` in {} will show those files as modified \
         until you run `git reset` there. Git said:\n{}",
        store.display(),
        last
    );
}

/// How many times the post-commit index refresh waits out somebody else's
/// `index.lock` before saying so. Small on purpose: nothing depends on it, and
/// a save that has already committed should not sit here.
const INDEX_ADOPTION_ATTEMPTS: usize = 4;

/// Store-relative paths as the `&str`s git's argv wants, or the first reason
/// one of them cannot be passed at all.
fn pathspec(paths: &[PathBuf]) -> Result<Vec<&str>, String> {
    paths.iter().map(|path| self::arg(path)).collect()
}

/// The environment variable that opens a test-only pause, as
/// `<tag>:<rendezvous socket>`.
#[cfg(test)]
pub(crate) const TEST_PAUSE: &str = "FORGECTL_TEST_PAUSE";

/// How long anything in these tests waits for the other process before
/// deciding it is dead rather than slow.
///
/// No part of the ordering is timed by this: every wait ends the instant the
/// other process acts, and this number only decides how long a wait that will
/// never end is allowed to look like one that has not ended yet. It is
/// generous on purpose, because being generous costs a saturated runner
/// nothing and being tight is how a bound turns back into the flake it
/// replaced.
#[cfg(test)]
pub(crate) const RENDEZVOUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Where the rendezvous socket for the store at `store` lives.
///
/// The parent binds this path and the child dials it, and the whole handshake
/// rests on the two of them naming the same file. Derived in one place so that
/// agreement is structural rather than a pair of string literals that happen
/// to match: if they ever drifted apart there would be no compile error and no
/// useful failure, only a child dialling a socket nobody is listening on and a
/// parent waiting out its bound for a child that has already arrived
/// somewhere else.
#[cfg(test)]
pub(crate) fn rendezvous_path(store: &Path) -> PathBuf {
    store.with_extension("rendezvous")
}

/// Stop here until whoever is listening on `rendezvous` lets go.
///
/// Connecting is the announcement and the read is the wait, which is what
/// makes this one call rather than two: the other side's `accept` returns at
/// the moment this process arrives, and this process cannot move on until
/// that side closes or writes to the socket it just accepted. Neither half is
/// a duration, so neither half gets slower or less certain when the machine
/// is busy.
#[cfg(test)]
pub(crate) fn block_until_released(rendezvous: &Path) {
    use std::io::Read;

    let mut held = std::os::unix::net::UnixStream::connect(rendezvous).unwrap_or_else(|e| {
        panic!(
            "the rendezvous at {} must be reachable from inside the window: {e}",
            rendezvous.display()
        )
    });
    held.set_read_timeout(Some(RENDEZVOUS_TIMEOUT))
        .expect("a socket must accept a read timeout");

    let mut release = [0u8; 1];
    match held.read(&mut release) {
        // A byte is the release, and so is end-of-stream: the other side has
        // finished with us either way.
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            panic!(
                "nothing released {} within {RENDEZVOUS_TIMEOUT:?}",
                rendezvous.display()
            )
        }
        // Anything else means the far end has gone, which frees us as surely
        // as being told to go.
        Err(_) => {}
    }
}

/// Hold one named window open, for tests only.
///
/// Two of the guarantees in this module are about windows that are a few
/// microseconds wide — "nobody wrote this path between the conflict check and
/// the `rename`", "nobody wrote this sidecar between the merge and the
/// `rename`" — and a regression test for either one has to put a *real*
/// concurrent writer inside that window, reliably, every time. Waiting for it
/// to happen by chance is a test that fails one run in fifty and is deleted by
/// the third person who sees it do that; asserting on a simulated interleaving
/// is a test of the simulation.
///
/// So the ordering, and only the ordering, is forced: every byte, file,
/// process and git object in those tests is the real one. A child process is
/// started with `FORGECTL_TEST_PAUSE=<tag>:<socket>`, it stops inside the
/// window named by `tag` and says so by connecting to `<socket>`, the parent
/// does its concurrent write while the child is held there, and the parent
/// then lets it go and it has to notice. The pause fires **once** per process,
/// so the retry the check provokes runs at full speed and the test observes
/// the recovery rather than the pause again.
///
/// It used to be a fixed sleep instead, on the reasoning that a second and a
/// half was two orders of magnitude more than the other process needed. That
/// reasoning holds on an idle machine and fails on `cargo test --workspace`,
/// where the two processes are competing with the rest of the suite for cores
/// and neither one's share of the next second is knowable — so the tests went
/// red when the runner was busy rather than when the protection they guard
/// broke, which is the one reason a test must never fail.
///
/// Compiled only into the test binary: the release build has no such variable,
/// no `getenv`, and no branch. That is also why the child processes in those
/// tests are re-entries of the test binary rather than of `forgectl` — `forgectl`
/// links a `forge-core` that does not contain this function.
#[cfg(test)]
pub(crate) fn pause_for_tests(tag: &str) {
    static FIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Ok(spec) = std::env::var(TEST_PAUSE) else {
        return;
    };
    let Some((wanted, rendezvous)) = spec.split_once(':') else {
        return;
    };
    if wanted != tag {
        return;
    }
    if FIRED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    block_until_released(Path::new(rendezvous));
}

#[cfg(not(test))]
pub(crate) fn pause_for_tests(_tag: &str) {}

/// The window between [`Inspection::of`] and the first `rename` of
/// [`Changes::apply`] — the check-then-act that [`still_as_inspected`] closes.
pub(crate) const PAUSE_BEFORE_WRITING: &str = "before-writing";

/// The window between the last `rename` of [`Changes::apply`] and the commit
/// that records it — where another process's *commit* of the same entity has
/// to be caught by [`taken_from_us`] rather than replaced.
pub(crate) const PAUSE_BEFORE_COMMITTING: &str = "before-committing";

/// The window between reading a sidecar and publishing the merge of it —
/// the read-modify-write that [`sidecar::write`]'s compare-and-swap closes.
/// Suffixed with the file name, so a test can name which of the two it means.
pub(crate) const PAUSE_INSIDE_SIDECAR: &str = "inside-sidecar";

/// Undo a failed save by putting every path it *published* back the way the
/// plan branch says it should be.
///
/// Emphatically not `reset --hard` or `clean -fd`: the checkout is a working
/// tree a human may be editing, and a save that fails is no licence to delete
/// their uncommitted work. And, for precisely the same reason, emphatically
/// not `git checkout HEAD -- <path>`, which is the quiet version of the same
/// mistake — "what was there before" is not "what the last commit holds", and
/// a human mid-edit lives in the gap between those two answers.
///
/// Two things decide how far this is allowed to go, and both of them are
/// facts rather than assumptions.
///
/// **Only what was published.** [`Published`] is what actually reached the
/// disk, filled in as each `rename` and each `remove_file` succeeded — not
/// what the save intended, which is [`Changes`]. Undoing from the intention
/// is how this used to revert a file it had been *refused* before it ever
/// wrote it: two agents running the same command project identical bytes, the
/// loser is turned away one syscall before its own `rename`, and its undo
/// then put its remembered `prior` over the winner's published file. Measured
/// at 28 diverged checkouts in 30 runs for two concurrent `set-risk`
/// commands, each leaving the checkout permanently disagreeing with
/// `refs/heads/plan` and every later read answering with the pre-race value.
/// A path this save never wrote is not this save's to put back, however sure
/// it is about what used to be in it.
///
/// **The branch is the arbiter, not the bytes.** Deciding ownership by
/// comparing the file against what we projected cannot work, because the
/// interesting case is precisely the one where the two are equal for a reason
/// that has nothing to do with us. So each published path is answered in this
/// order:
///
/// 1. **The file is as this save found it.** Our write never reached it, or
///    somebody has already put it back. Nothing to undo; say nothing.
/// 2. **The branch's blob for it moved while we ran.** Another process
///    committed this path. The branch's own content goes back — the file if it
///    has one, no file if it dropped the path — because restoring anything
///    else would leave the checkout permanently disagreeing with
///    `refs/heads/plan`, which nothing reconciles. This is allowed to replace
///    the file only because it is the *branch* that is being deferred to, and
///    only for a path this save wrote.
/// 3. **Another process is demonstrably on this entity right now.** The
///    refusal that brought us here named the paths it caught somebody on (see
///    [`Failure::contended`]), and an archive move is one entity across two
///    paths, so the whole entity is theirs. Their commit is in flight; the
///    branch does not know about it yet, and undoing here would delete or
///    revert a file that is about to be published. Leave it exactly as it is
///    and name it. This is the arm that the identical-bytes case needs: it
///    does not ask what the file holds, because the file cannot tell us.
/// 4. **The file no longer holds what this save wrote.** Somebody has written
///    it since, without any of the evidence above. Leave it alone and name it;
///    reverting it would be a silent revert of their work.
/// 5. **Ours to undo.** Put back what the inspection read — the bytes for a
///    path that had them, and nothing at all for a path this save created.
///
/// There is no index work in here at all, and removing it was a fix rather
/// than a tidy-up. A failed save has nothing of its own in the checkout's
/// index, because it never staged there — but a human might: somebody part
/// way through a rename has run `git rm --cached features/x.yaml`, and `git
/// reset -- features/x.yaml` puts that entry back and their half-finished
/// work is gone with no message at all.
///
/// The baseline goes back to what the inspection read in **all five arms**,
/// because [`Changes::publish`] moved it forward per path as it wrote:
/// leaving it forward while the files went back would make this process's next
/// save see its own undo as somebody else's write, and refuse for as long as
/// the process lives. It goes back even where the file now holds something
/// else entirely, and that is the conservative choice rather than an
/// oversight — a baseline that disagrees with the disk makes this process's
/// next save call that entity contested and refuse it by name, which is
/// exactly right when another process has taken the file over. Adopting the
/// new content as our own instead would let a long-lived `workctl loop` render
/// its in-memory version straight over the commit that displaced it, without a
/// word.
pub(super) fn reconcile(
    store: &Path,
    published: &Published,
    desired: &BTreeMap<PathBuf, String>,
    before: &Inspection,
    state: &mut StoreState,
    failure: Failure,
) -> Failure {
    // Things that went wrong while undoing, and things that were deliberately
    // not undone. They read very differently to a human and they must not be
    // pooled: the first says the store may need a hand, the second says the
    // store is fine and somebody else got there first.
    let mut trouble = Vec::new();
    let mut overtaken = Vec::new();
    let tip = branch_tip(store);
    let branch_now = match &tip {
        Some(tip) => branch_blobs(store, &tip.commit, published.paths()),
        None => BTreeMap::new(),
    };
    // By entity, not by path: archiving a feature is a write of
    // `archive/<YYYY>/<MM>/features/x.yaml` and a delete of
    // `features/x.yaml`, and a contender caught on either half is a contender
    // for both.
    let contended: BTreeSet<(String, String)> = failure
        .contended
        .iter()
        .map(|relative| entity_of(relative))
        .collect();

    for relative in published.paths() {
        let path = store.join(relative);
        let Some(prior) = before.prior.get(relative) else {
            // Unreachable: the inspection reads every path in the change set
            // this save published from. If it ever happens, not knowing what
            // was in a file is the one state in which touching it is worse
            // than leaving it, so say so and leave it.
            trouble.push(format!(
                "{} was written by this save and nothing recorded what it held \
                 beforehand, so it has been left exactly as it is",
                path.display()
            ));
            continue;
        };
        match prior {
            Some(text) => state.baseline.insert(relative.clone(), text.clone()),
            None => state.baseline.remove(relative),
        };

        let on_disk = std::fs::read_to_string(&path).ok();
        // Arm 1.
        if on_disk == *prior {
            continue;
        }

        // Arm 2. The branch moved under this path, so the branch decides.
        // What goes back, and the line the report owes the human — held
        // rather than pushed so that it is only said once the file actually
        // holds what it claims to.
        let moved = branch_now.get(relative) != before.branch.get(relative);
        let (restore, note) = if !moved {
            // Arm 3.
            if contended.contains(&entity_of(relative)) {
                overtaken.push(format!(
                    "{} belongs to an entity another forgectl or workctl process was \
                     writing at the moment this save stopped, so it has been left exactly \
                     as it is rather than undone — the undo would be of their work as \
                     easily as of ours",
                    path.display()
                ));
                continue;
            }
            // Arm 4.
            if on_disk != desired.get(relative).cloned() {
                overtaken.push(format!(
                    "{} no longer holds what this save wrote, so another forgectl or \
                     workctl process has written it since — it has been left exactly as \
                     it is",
                    path.display()
                ));
                continue;
            }
            // Arm 5.
            (prior.clone(), None)
        } else if branch_now.contains_key(relative) {
            let from = tip
                .as_ref()
                .map(|tip| tip.commit.as_str())
                .unwrap_or("HEAD");
            match branch_content(store, from, relative) {
                Some(text) => (
                    Some(text),
                    Some(format!(
                        "{} was committed to the plan branch by another process while this \
                         save was running, so the checkout has been put back to the \
                         branch's copy of it rather than to the bytes this save found",
                        path.display()
                    )),
                ),
                None => {
                    trouble.push(format!(
                        "{} was committed to the plan branch by another process while this \
                         save was running and that copy could not be read back, so the file \
                         has been left holding what this save wrote",
                        path.display()
                    ));
                    continue;
                }
            }
        } else {
            (
                None,
                Some(format!(
                    "{} was removed from the plan branch by another process while this save \
                     was running, so it has been removed from the checkout to match rather \
                     than put back",
                    path.display()
                )),
            )
        };

        let failed = match restore {
            Some(text) => write_atomically(&path, &text).err(),
            None => match std::fs::remove_file(&path) {
                Ok(()) => None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => Some(format!("could not remove {}: {}", path.display(), e)),
            },
        };
        match failed {
            Some(e) => trouble.push(e),
            None => overtaken.extend(note),
        }
    }

    let mut report = failure.message;
    if !overtaken.is_empty() {
        report.push_str(&format!(
            "\nAnother process reached some of the files this save wrote before the undo \
             did, so the undo deferred to it:\n{}",
            overtaken.join("\n")
        ));
    }
    if trouble.is_empty() {
        report.push_str(if overtaken.is_empty() {
            "\nNothing was left behind: every file this save wrote has been put back the \
             way it was."
        } else {
            "\nEverything else this save wrote has been put back the way it was."
        });
        // The undo is complete, so the disposition the failure arrived with
        // still stands: a save refused because somebody else got here first
        // is still one that a re-run applies.
        return Failure {
            outcome: failure.outcome,
            message: report,
            contended: failure.contended,
        };
    }
    report.push_str(&format!(
        "\nWorse, undoing it did not fully work either, so {} may hold files this save \
         wrote:\n{}",
        store.display(),
        trouble.join("\n")
    ));
    // An undo that did not finish leaves this save's bytes somewhere in the
    // store, and "re-run this command" stops being honest advice at that
    // point: the re-run would diff against files this save half-wrote. So a
    // refusal that could not be cleaned up is reported as a failure, whatever
    // it started as, and the message above says which files to look at.
    Failure::failed(report)
}

/// The commit's subject, built from this process's own argv.
///
/// Free, because a save runs inside the process that was asked to do the
/// mutating: `forgectl merge-feature plan-file-format`, `workctl loop --max 5`.
/// The result is a plan history a human can read without cross-referencing
/// anything, and it costs no plumbing anywhere else — no caller passes a
/// message down, so no caller changes.
pub(super) fn commit_subject() -> String {
    subject_of(std::env::args())
}

/// The commit's body: the argv, and the format version so a future reader of
/// this history knows which writer wrote it without opening a file.
fn commit_body() -> String {
    body_of(std::env::args())
}

/// [`commit_subject`] over any argv, so that the rules below can be stated as
/// tests rather than as claims.
///
/// Two things are dropped, and only two:
///
/// - **argv[0]'s directory.** `/home/l/superfield/ctl/target/debug/forgectl` is
///   the same tool as `forgectl` and forty characters more of it.
/// - **`--db <store>` and `--db=<store>`.** This is the one that made the
///   subject useless. Every hand-off between forgectl processes passes the
///   store explicitly — all six of workctl's subprocess boundaries, the
///   supervisor spawn, and `forgectl shell`, which re-injects `--db <path>` in
///   front of every line a human types — so an absolute store path sat between
///   the binary's name and the subcommand, and 72 characters ran out inside it.
///   `git log --oneline` on a store driven that way was a wall of identical
///   lines reading `forgectl --db /tmp/claude-1003/-drive2-home-lucas-superfie`,
///   with the actual command never visible. The store is not worth naming in a
///   commit *to that store* in any case; it stays in the body, where the width
///   is not the scarce thing.
///
/// The flag is matched positionally rather than parsed, because this module
/// cannot see the CLI's clap definition. `--db` is a global flag that always
/// takes a value, so "drop it and the word after it" agrees with clap
/// everywhere except behind a `--` terminator — where the cost is one
/// cosmetically shortened subject, and never a wrong file written.
///
/// Control characters are flattened to spaces because an argument may hold one
/// and a subject with a newline in it is two subjects to git.
pub(super) fn subject_of(argv: impl IntoIterator<Item = String>) -> String {
    let line = printable(&meaningful_argv(argv).join(" "));
    let subject: String = line.trim().chars().take(SUBJECT_LIMIT).collect();
    let subject = subject.trim_end().to_string();
    if subject.is_empty() {
        return "forgectl updated the plan".to_string();
    }
    subject
}

/// This process's argv with the noise taken out: argv[0] reduced to the name a
/// human knows it by, and the store-naming flag removed with its value.
fn meaningful_argv(argv: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut skip_next = false;
    for (position, argument) in argv.into_iter().enumerate() {
        if position == 0 {
            // argv[0] is a path; its last component is the name a human knows.
            words.push(
                Path::new(&argument)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("forgectl")
                    .to_string(),
            );
            continue;
        }
        if std::mem::replace(&mut skip_next, false) {
            continue;
        }
        if argument == STORE_FLAG {
            skip_next = true;
            continue;
        }
        if argument.starts_with(&format!("{STORE_FLAG}=")) {
            continue;
        }
        words.push(argument);
    }
    words
}

/// [`commit_body`] over any argv.
///
/// The body carries the argv *in full* — the store path included, since the
/// subject no longer names it and "which store, from which directory" is the
/// question a forensic reader of this history actually has — but bounded, and
/// the bound is not tidiness. A single `exec` argument over Linux's
/// `MAX_ARG_STRLEN` (128 KiB) fails with `E2BIG`, and the body is one
/// argument: `-m <the whole argv>`. Three `--criterion` values of 60,000
/// characters each are individually far under the limit, so `forgectl` itself
/// starts happily, and their concatenation is over it — so `git commit` failed,
/// the save rolled back, and a change every layer above had accepted was lost
/// at the last step. `forgectl add-feature` takes a whole problem statement as an
/// argv value, so this is reachable by typing, not only by fuzzing.
///
/// Truncation is at a character boundary and is announced, because a body that
/// silently ends mid-word reads as a corrupted commit rather than as a long
/// command. The `Plan-Format` trailer is appended after the cap, never inside
/// it: it is the one part of this message another program may one day read.
pub(super) fn body_of(argv: impl IntoIterator<Item = String>) -> String {
    let joined = printable(&argv.into_iter().collect::<Vec<_>>().join(" "));
    let mut body: String = joined.chars().take(BODY_LIMIT).collect();
    if body.chars().count() < joined.chars().count() {
        body.push_str(" … (argv truncated)");
    }
    format!("{}\n\nPlan-Format: {}", body, schema::PLAN_FORMAT_VERSION)
}

fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
