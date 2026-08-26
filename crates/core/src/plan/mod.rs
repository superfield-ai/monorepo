//! The plan store: the ledger as a directory of YAML files under its own git
//! repository, rather than one opaque binary blob.
//!
//! `Database::load` and `Database::save` keep their signatures and delegate
//! here, so nothing above `crates/core/src/db.rs` knows the store changed.
//!
//! Submodules land one per implementation step; only the ones whose files
//! exist are declared, so the tree always compiles.
//!
//! # Concurrency: what a save guarantees, and exactly what it does not
//!
//! Several `forgectl` and `workctl` processes write one store at the same time as
//! a matter of course — `workctl loop` drives a handful of `forgectl` children,
//! agents run in parallel worktrees, and a sync fans out — so this is not a
//! corner case to be waved at. Two things answer it, and they answer different
//! halves.
//!
//! [`save`] holds an `flock` on `<store>.write-lock` across the whole of its
//! work, so **two forgectl processes do not overlap inside one store at all**:
//! the second waits for the first and then runs against what the first left
//! behind. See [`lock`] for the shape of that, and for what it deliberately
//! does not cover: no read path takes it, and nothing holds it from a load
//! through to the save that follows.
//!
//! That lock is **advisory**, and everything below is why the guards it sits
//! on top of are still here rather than retired by it. `flock` excludes the
//! processes that ask for it, which is every build of `forgectl` and `workctl`
//! carrying this code — and *nothing else*. The checkout is a directory a
//! human stands in: an editor writing `features/x.yaml`, a `git -C <store>
//! commit` typed by hand, and an older forgectl still on the machine are all
//! unexcluded writers of the same bytes. So [`still_as_inspected`] and the
//! sidecar read-back are not belt-and-braces on the lock, they are the only
//! thing standing between those writers and a silent overwrite.
//!
//! What is underneath rests on one decision, and every guarantee below is a
//! consequence of it: **a commit's content comes from the projection this save
//! rendered, never from the working tree.** Each written file's blob is hashed
//! out of the temporary this process wrote and nobody else can name (see
//! [`hash_staged`]) and reaches the index through `update-index --cacheinfo`,
//! so no `git add` ever reads the checkout. That one change retires a whole
//! family of failures at once, because while the commit was `git add -A --
//! <path>` every race in a shared directory was also a race in the published
//! history: a losing save committed the winner's bytes under its own subject,
//! and a winning save died outright with "pathspec did not match any files"
//! when a loser's undo removed the file between its `rename` and its stage.
//!
//! On top of that there are four guards, each closing a different window.
//!
//! 1. **Plan files, at read time.** [`Inspection::of`] re-reads every path the
//!    save means to touch and compares it against the bytes this database
//!    loaded. A path somebody else has written — or created under an id we
//!    were about to create — is *contested*: it is left alone, named in the
//!    error, and the entities nobody was contending for are still saved. This
//!    is the per-entity replacement for the old whole-store `(mtime, len)`
//!    stamp, and it is also what keeps a save from writing over a human's
//!    uncommitted edit in the checkout.
//! 2. **Plan files, at write time.** The check above is a check-then-act on
//!    its own: three concurrent `forgectl set-handoff x` processes measured out as
//!    two clean successes, two commits, two different values for one field and
//!    not a word to anybody. So [`still_as_inspected`] re-asks the same
//!    question immediately before each `rename`, with the temporary already
//!    written and flushed, and a save that has been overtaken refuses.
//! 3. **The branch, which is the arbiter.** [`record_one_commit`] publishes
//!    with an exact compare-and-swap on the tip it built on, and before every
//!    rebuild [`taken_from_us`] asks whether the branch's blob for any path
//!    this save is writing has moved since the save began. A tip that moved
//!    without touching our paths is somebody else's entity and we rebuild on
//!    it; a tip that changed a path we are writing is a genuine conflict and
//!    the save is **refused by name**, with the retryable exit code, its
//!    mutation still in the caller's hands. Nothing this save does can replace
//!    a commit that has landed, and nothing it is asked to do can be lost
//!    without somebody being told.
//! 4. **The sidecars.** `derived.json` and `local.json` are merged entry by
//!    entry against what is on disk, published with the same compare-and-swap,
//!    and then **read back**: an entry this process wrote that has since gone
//!    back to its pre-write value was taken by somebody who merged from stale
//!    bytes, and it is re-applied. See [`sidecar::write`]. This is the *only*
//!    guard a sync, a claim or any other empty-change-set save gets, because
//!    those return before guards 1 to 3 ever run.
//!
//! ## Why the disk is written before the branch
//!
//! The checkout is what every `load` reads, so the two have to be kept in
//! agreement, and the order they are written in decides what a crash and a
//! concurrent reader see. This save writes the files first and publishes the
//! commit second, which means the checkout is never *behind* the branch for a
//! path this save touched. Two things follow, and both are why the reverse
//! order — publish, then materialise the checkout from the new tip — was not
//! taken: a process killed between the two would leave a checkout reading as
//! the old value while the branch held the new one, with every later load
//! believing the checkout; and any concurrent save whose conflict check ran
//! inside that same gap would see a file still matching its baseline and
//! conclude, correctly by every test available to it, that nobody had touched
//! the entity.
//!
//! A save that stops after writing therefore owes an undo, and [`reconcile`]
//! is careful about how much of one it is entitled to. It touches only the
//! paths this save actually *published* — not the ones it merely intended,
//! which is how an undo used to revert a file the save had been refused before
//! it ever wrote it — and it decides what belongs on each of them by asking
//! the branch rather than by comparing the file against what we projected.
//! That comparison is what could not work: two agents running the same command
//! project identical bytes, so "the file still holds what I wrote" is equally
//! true of the winner's file, and 28 stores in 30 ended with the checkout
//! permanently disagreeing with `refs/heads/plan`.
//!
//! ## The residual
//!
//! Guards 2 and 4 are built out of a re-read and a `rename`, and POSIX has no
//! conditional rename, so each leaves a window of exactly one syscall: two
//! processes can both re-read, both see what they expect, and both rename.
//! Being one syscall wide is *not* the same as being rare — short processes
//! started together run the same code at the same speed and arrive at the
//! check in phase.
//!
//! What that costs is now bounded, and the bound is the point. Guard 4 answers
//! it with the read-back. For plan files, both writers go on to guard 3, where
//! the branch decides: one publishes and the other is refused by name and
//! reconciled to what the branch holds. So the surviving cost of that window
//! is a *refusal a re-run fixes*, not a lost mutation and not a checkout that
//! disagrees with its branch — which is the guarantee the whole-store stamp
//! this replaced used to give, restored at per-entity granularity.
//!
//! Two residuals are honestly still here, and the write lock keeps both of
//! them to writers it does not exclude. A save that stops for a reason of its
//! own — a full disk, an unwritable repository — while another process is
//! inside that one-syscall window on the same path can put back what it found
//! over bytes that process is about to commit; [`reconcile`] leaves the file
//! alone whenever it has evidence of a contender, but a `Failed` save with no
//! such evidence has nothing to go on. And two writers of the same *sidecar
//! entry* settle on the last one to write, which is the granularity that file
//! has always offered and is not a defect.
//!
//! **What the lock closes, and what stays open.** Between two forgectl
//! processes, that one-syscall window is gone: the second one's conflict check
//! and its `rename` are both on the far side of the first one's release, so
//! "the bytes I checked are the bytes I replace" is true rather than very
//! probable, and a save that would have been refused for losing a race is
//! simply delayed until it can win one. What the lock cannot do anything about
//! is the writer that never asked for it. A human's editor, a hand-typed `git
//! -C <store> commit`, and an older `forgectl` on the same machine still land in
//! that window, and against them the answer is the one it always was: guard 2
//! refuses rather than overwrites, guard 3 lets the branch arbitrate, and
//! guard 4 reads back what it published. The bound is unchanged for them — a
//! refusal a re-run fixes — and the lock is what makes reaching it rare.

pub mod git;
pub(crate) mod lock;
pub mod merge_driver;
pub mod paths;
pub mod results;
pub mod schema;
pub mod sidecar;
pub mod yaml;

pub use paths::{
    bare_dir, is_managed, is_plan_checkout, resolve_plan_path, sibling_plan_path, sidecar_dir,
    write_lock_path,
};

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::dag;
use crate::db::Database;
use crate::plan::schema::FileRead;
use crate::types::{Feature, Group, GroupChild};

/// The branch every plan file lives on.
///
/// Deliberately not `main` or `master`: a store's history shows up in `git
/// log`, in a future refspec and in whatever a human types when they go
/// looking, and `plan` is unmistakable in all three. Nothing derives this and
/// nothing configures it.
pub const PLAN_BRANCH: &str = "plan";

/// The fully-qualified form of [`PLAN_BRANCH`], for plumbing that will not
/// take a short name.
const PLAN_REF: &str = "refs/heads/plan";

/// Subject of the one commit a bootstrap makes. It has an empty tree: the
/// store's first *content* arrives with the save that triggered the bootstrap.
const BOOTSTRAP_SUBJECT: &str = "plan store created by forgectl";

/// What a bootstrap found, and therefore what the save that called it may do
/// next.
///
/// The distinction is not cosmetic. `load` on a store whose checkout is not
/// there returns an *empty* `Database` — that is the long-standing contract
/// that keeps `forgectl tree-status` from creating a store in an unrelated repo.
/// So when a bootstrap discovers that the plan branch was there all along and
/// only the checkout had gone missing, the database the caller is holding was
/// read from nothing while the real ledger sat on the branch. Saying which of
/// the two happened is what lets `save` refuse that projection instead of
/// laying an empty plan over a full one.
#[derive(Debug, PartialEq, Eq)]
pub enum Bootstrapped {
    /// There was no plan repo here, so one was created: an empty root commit
    /// on `refs/heads/plan` and a checkout of it.
    Created,
    /// The plan repo and its branch were already here; only the checkout was
    /// missing, and it has been re-attached to the branch exactly as it was.
    /// Nothing was written to any ref.
    Reattached,
}

/// Create the bare plan repo and check its `plan` branch out at `store` — or,
/// when either half of that already exists, restore whichever half does not.
///
/// Called by the first **mutating** save against a path that is not already a
/// live plan checkout. A read-only invocation never lands here: `load` on a
/// missing store returns an empty `Database` and creates nothing, so `forgectl
/// show-plan` in an unrelated repo cannot leave a plan store behind.
///
/// **This function is idempotent and it never writes over a ref that already
/// resolves.** That is not a nicety, it is the whole safety property, and it
/// was learned the expensive way: the checkout is the disposable-looking half
/// of the store — it holds nothing git does not already have, it sits beside
/// the code repo under an innocuous name, and the docs tell agents the history
/// lives in `<store>.git`. So it gets deleted, or a restore brings back only
/// the bare repo, or a move is followed by `git worktree prune`. If a
/// bootstrap in that state re-ran `mktree` + `commit-tree` + `update-ref`, it
/// would force `refs/heads/plan` back to a fresh empty root commit and orphan
/// the entire ledger, which would survive only in a reflog that expires.
/// Restoring the backup would destroy the thing it was backing up. So:
///
/// - a bare repo that already exists is never `init`ed over destructively (an
///   `init --bare` on an existing repo is in fact a no-op reinitialise, but
///   the check is what makes the rest of the sequence conditional);
/// - a `refs/heads/plan` that already resolves is never rebuilt — no `mktree`,
///   no `commit-tree`, no `update-ref`, no `symbolic-ref`;
/// - a missing checkout is re-attached with `worktree prune` (to clear the
///   registration the deleted directory left behind) and then `worktree add`
///   of the *existing* branch;
/// - and if that re-attach fails, the failure propagates. Failing loudly with
///   the ledger intact is always the better trade than any repair that starts
///   by moving a ref.
///
/// The creating sequence is plumbing rather than porcelain, and the reason is
/// version floor: the obvious `git worktree add --orphan` needs git ≥ 2.42, so
/// instead an empty tree is built with `mktree`, committed with `commit-tree`,
/// and the branch is created by writing the ref directly. That works on every
/// git that has `worktree add` at all.
///
/// Two config settings are written into the bare repo's **local** config, and
/// both are there to survive somebody else's global:
///
/// - `commit.gpgsign false` — a global `commit.gpgsign = true` would otherwise
///   fail every mutation in a headless agent run, where there is no key and no
///   pinentry to ask on.
/// - `core.whitespace -blank-at-eol` — a literal block scalar with a blank
///   interior line emits as an indent-only line, which `git diff --check`
///   flags. Stripping those in the writer was implemented once and proven to
///   corrupt a value containing a spaces-only line, so the cosmetics are
///   handled here instead.
///
/// They are (re)written on both paths, because a store whose bare repo
/// predates this build must end up with the same two guarantees as one created
/// by it. The identity is only written when git cannot already find one, so a
/// human's own `user.name`/`user.email` keeps authoring their plan commits.
pub fn bootstrap(store: &Path) -> Result<Bootstrapped, String> {
    let store = paths::anchored(store.to_path_buf());
    let bare = paths::bare_dir(&store);
    let parent = match bare.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        // A relative store name like `.forgectl.plan` has no parent to speak
        // of. `paths::anchored` has already ruled that out for every store
        // that reached a working directory to be anchored against, so this is
        // a belt to its braces — live only when `current_dir()` itself failed,
        // which is the one case it hands a name back unanchored.
        _ => PathBuf::from("."),
    };

    let bare_arg = git::arg(&bare)?;
    let store_arg = git::arg(&store)?;

    // `HEAD` as a regular file is git's own smallest "there is a repository
    // here": every bare repo has one and nothing else does.
    let repo_exists = bare.join("HEAD").is_file();
    if !repo_exists {
        // Only on the creating path, and only *before* anything is written:
        // `worktree add` will happily take an existing empty directory, but a
        // directory with anything in it is either somebody else's or the
        // wreckage of a store whose bare repo went missing. Rendering 78 plan
        // files into it and discovering that at `git add` leaves an
        // unversioned half-store, which is worse than any error message.
        refuse_an_occupied_store_path(&store)?;
        std::fs::create_dir_all(&parent)
            .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
        git::output(&parent, &["init", "--bare", "-q", bare_arg])?;
    }

    git::output(&bare, &["config", "commit.gpgsign", "false"])?;
    git::output(&bare, &["config", "core.whitespace", "-blank-at-eol"])?;
    if git::run(&bare, &["config", "--get", "user.email"])
        .stdout
        .trim()
        .is_empty()
    {
        git::output(&bare, &["config", "user.name", "forgectl"])?;
        git::output(&bare, &["config", "user.email", "forgectl@localhost"])?;
    }

    // The one branch of this function that may touch a ref, and it is reached
    // only when there is no ref to lose: either a repo we just created, or one
    // whose bootstrap was interrupted between `init` and `update-ref`.
    let branch_exists = git::succeeds(&bare, &["rev-parse", "--verify", "--quiet", PLAN_REF]);
    if !branch_exists {
        let tree = git::output(&bare, &["mktree"])?;
        let commit = git::output(&bare, &["commit-tree", &tree, "-m", BOOTSTRAP_SUBJECT])?;
        git::output(&bare, &["update-ref", PLAN_REF, &commit])?;
        git::output(&bare, &["symbolic-ref", "HEAD", PLAN_REF])?;
    }

    // A checkout that is still registered against a directory that no longer
    // exists makes `worktree add` fail with "missing but already registered
    // worktree"; pruning first is what turns a deleted checkout back into an
    // addable one. `prune` only ever drops entries whose directory is gone, so
    // it cannot disturb a live worktree of this repo.
    git::output(&bare, &["worktree", "prune"])?;
    git::output(
        &bare,
        &["worktree", "add", "--quiet", store_arg, PLAN_BRANCH],
    )?;

    Ok(if branch_exists {
        Bootstrapped::Reattached
    } else {
        Bootstrapped::Created
    })
}

/// Whether `store` is a plan checkout that is attached to its bare repo right
/// now — the one state in which a save has nothing to bootstrap.
///
/// Deliberately *not* `Path::exists()`, which was the old gate and which is
/// true of three states that all need a bootstrap: a bare directory somebody
/// created with the store's name, a checkout whose bare repo went missing, and
/// a full store copied without its `.git`. Under `exists()` every one of them
/// wrote plan files and then died at `git add` with the store already dirty.
///
/// Deliberately not [`paths::is_managed`] either: that answers "was a store
/// ever written here", which is about `plan.yaml` and says nothing about git.
///
/// Two filesystem facts, no subprocess. `.git` being a *file* is what a linked
/// worktree has and what a plain directory, a bare repo and a normal
/// checkout do not; the bare repo's `HEAD` is the other half of the pair. The
/// no-subprocess part is load-bearing: an empty change set — every `sync`
/// arm's whole product — must reach neither git nor this check.
pub(crate) fn is_live_checkout(store: &Path) -> bool {
    store.join(".git").is_file() && paths::bare_dir(store).join("HEAD").is_file()
}

/// Refuse to create a plan repo underneath a directory that already holds
/// something.
///
/// Raised before the first byte is written, which is the entire point. The
/// case that made it necessary: `mkdir foo.plan && forgectl --db foo.plan import
/// ledger.json` used to pass every guard, render and write `plan.yaml` plus
/// every feature, group and archived file, and only then die at `git add -A`
/// with "not a git repository" — leaving a directory full of plan files that
/// no repository, no commit and no later command knows anything about. An
/// empty directory is fine and is deliberately allowed: `git worktree add`
/// takes one, and refusing it would refuse `import` into a path the caller
/// created a moment earlier, which is the exact case that command is for.
fn refuse_an_occupied_store_path(store: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(store) else {
        // Not there at all, or not readable: `worktree add` is the one that
        // gets to have an opinion, and its message will be git's own.
        return Ok(());
    };
    if entries.count() == 0 {
        return Ok(());
    }
    Err(format!(
        "{} already exists and is not a plan store: it holds files, but there is no \
         plan repository at {}. Refusing to write plan files into it, because they \
         would be unversioned and no later command would find them. Move that \
         directory aside, or point --db somewhere else.",
        store.display(),
        paths::bare_dir(store).display()
    ))
}

/// Ask [`refuse_an_occupied_store_path`] once *before* the write lock is taken,
/// so that a path forgectl is about to decline gets no lock file beside it.
///
/// This is the same question `bootstrap` asks, deliberately asked twice, and
/// the duplication buys one specific thing. `lock::hold` creates
/// `<store>.write-lock` before anything has decided whether the store may be
/// written at all — it has to, because the bootstrap that decides is one of
/// the things the lock covers — so a `forgectl --db ~/photos add-feature x` that
/// is correctly refused for pointing at somebody else's directory used to
/// leave `~/photos.write-lock` behind in their home directory. Nothing ever
/// cleaned that up, and it could not safely be cleaned up afterwards either:
/// unlinking a lock file while another process is polling the same inode is
/// how two writers end up holding two different locks and calling it mutual
/// exclusion.
///
/// Asking first costs one `stat` on the ordinary path — a store with a repo
/// behind it skips the `read_dir` entirely — and weakens nothing, because
/// neither answer is acted on as if it were still true later. If the directory
/// fills up after this returns `Ok`, the bootstrap refuses under the lock as
/// it always did. If it is emptied after this refuses, a save that could have
/// worked is refused and the re-run the message asks for does it. What is not
/// possible is the third case: this cannot let a save through that the check
/// under the lock would stop.
fn decline_before_locking(store: &Path) -> Result<(), String> {
    // `HEAD` as a regular file is git's own smallest "there is a repository
    // here", exactly as in `bootstrap`, and a store that has one is a store
    // this question is not about: the lock file belongs beside it.
    if paths::bare_dir(store).join("HEAD").is_file() {
        return Ok(());
    }
    refuse_an_occupied_store_path(store)
}

// --- Load ---

/// Whether a save happened, and — when it did not — whether running the same
/// command again would make it happen.
///
/// This exists so a *caller* can tell the difference, which before it existed
/// nobody could: every failure `save` has ever had went out as one
/// `Err(String)` that `forgectl` printed to stderr before exiting 0. A refused
/// mutation and an applied one were the same event to the plugin's
/// `/forgectl:*` commands, to `workctl`'s six subprocess hand-offs and to the
/// supervisor's restart logic, and the mutation itself existed only in the
/// memory of a process that was about to exit. The distinction is carried here
/// rather than in the error type because `Database::save`'s signature is fixed
/// — the design's MUST NOT list pins it, and widening it would spread a
/// `Result<(), SaveError>` across six subprocess boundaries and ~30 fixtures
/// for a fact two of them need.
///
/// The line between the two arms is not "how bad is it", it is **"is the
/// store's own state the reason"**:
///
/// - [`Refused`](Self::Refused) — another writer got to these entities first,
///   another writer still had the store's write lock when this save's wait ran
///   out, the plan branch moved under a path this save was writing, this save
///   was still rebuilding its commit when it ran out of attempts, or the
///   checkout was restored underneath us. Nothing is wrong with the store,
///   nothing was written over, and the same command run again reads the newer
///   state and applies cleanly. Every message on this path ends by saying so
///   out loud.
/// - [`Failed`](Self::Failed) — the store is at a format this build must not
///   write, its path is occupied by something that is not a plan, `local.json`
///   will not parse, the repository will not write an object or a tree, the
///   disk said no. Re-running changes nothing until a human does something
///   first.
///
/// Contention on the branch tip belongs on the **first** list and used to be
/// on the second, which was not a naming quibble: 23 saves in 2,841 exhausted
/// their rebuilds and reported a code documented as "re-running the command
/// changes nothing", so a caller obeying that documentation did not retry and
/// the mutation was gone. If a re-run is the remedy, the code has to say so.
///
/// Defaults to [`Saved`](Self::Saved) so that a database nobody has saved yet
/// does not read as a failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The last save wrote everything it was asked to.
    #[default]
    Saved,
    /// The last save did not apply, and re-running the command is the fix.
    Refused,
    /// The last save did not apply, and re-running it will not help.
    Failed,
}

/// Exit code for a mutation that was **refused**: another writer got to those
/// entities first, another writer still held the store's write lock when this
/// one stopped waiting for it, or the plan checkout was restored underneath
/// the command. Nothing is wrong with the store, nothing was written over, and
/// running the same command again is the whole fix.
///
/// **Why 4 and 5, and not 1.** The codes `forgectl` already uses mean specific
/// things and none of them is free. `1` is `tree-status`'s *dirty trunk* —
/// `claude-plugin/forgectl/scripts/trunk-clean-check.sh` matches it exactly
/// and blocks the session on it — as well as the import and load failures.
/// `2` is an unparseable `FORGECTL_CAPS`. `3` is a capability refusal, which
/// the workflow skill documents by number. `128` is `tree-status`'s "the
/// question does not apply here". Folding a save failure into `1` would make
/// "the plan did not save" indistinguishable from "trunk has uncommitted
/// work", which is the kind of collision that turns an exit code back into no
/// information at all.
///
/// They live in `forge-core` rather than in either binary because `forgectl` and
/// `workctl` both have to mean the same thing by them: the two hand each other
/// `--db` across six subprocess boundaries, and a caller that learned to retry
/// on 4 from one of them must not get "capability refused" from the other.
pub const EXIT_SAVE_REFUSED: i32 = 4;

/// Exit code for a mutation that **failed**: the store is at a plan format
/// this build must not write, its path is occupied by something that is not a
/// plan, `local.json` will not parse, the plan repository will not write an
/// object, a tree or its own index, the store's write lock cannot be opened or
/// locked at all, or the disk said no. Re-running the
/// command changes nothing until a human does something first. See
/// [`EXIT_SAVE_REFUSED`] for why these two numbers.
///
/// Nothing about *contention* reaches this code. A branch tip that moved, a
/// rebuild budget spent riding out other people's commits, a path another
/// process took between the check and the `rename` — every one of those is a
/// race that a second attempt settles, and every one of them is
/// [`EXIT_SAVE_REFUSED`].
pub const EXIT_SAVE_FAILED: i32 = 5;

impl SaveOutcome {
    /// The exit code a command owes after [`save`] handed it an error.
    ///
    /// Asked only on the failing path, so [`Saved`](Self::Saved) cannot reach
    /// it — and it answers for that case with the failure code rather than
    /// with `0`, deliberately. This function has exactly one thing it must
    /// never do, which is report a lost mutation as a success; making that
    /// unreachable by construction is better than making it a branch somebody
    /// can get wrong later.
    pub fn failure_exit_code(self) -> i32 {
        match self {
            SaveOutcome::Refused => EXIT_SAVE_REFUSED,
            SaveOutcome::Saved | SaveOutcome::Failed => EXIT_SAVE_FAILED,
        }
    }
}

/// One reason a save did not complete, and what a caller should do about it.
///
/// Private, and it stays private: it is the internal spelling that lets the
/// dispositions above survive the walk back up to [`save`], which flattens it
/// into the `Result<(), String>` the public API is pinned to.
#[derive(Debug)]
struct Failure {
    outcome: SaveOutcome,
    message: String,
    /// The paths another forgectl or workctl process was demonstrably writing
    /// at the moment this save stopped.
    ///
    /// Empty for every failure that is nobody's fault but ours — a full disk,
    /// a repository we cannot write, a store at a format we must not touch.
    /// Non-empty only where the *evidence* of a contender is in hand: a path
    /// that changed between the conflict check and the `rename` a microsecond
    /// later, or one the plan branch gained a new blob for while we were
    /// building our commit. [`reconcile`] uses it for one decision and one
    /// only — whether undoing our own write to that entity would be undoing
    /// somebody else's — because with two saves projecting *identical* bytes
    /// there is nothing in the file itself that tells the two apart. See
    /// [`reconcile`]'s third arm.
    contended: Vec<PathBuf>,
}

impl Failure {
    /// Somebody else got here first. Nothing is wrong; re-run the command.
    fn refused(message: impl Into<String>) -> Self {
        Failure {
            outcome: SaveOutcome::Refused,
            message: message.into(),
            contended: Vec::new(),
        }
    }

    /// Somebody else got here first, and these are the paths they were on.
    /// Same disposition as [`refused`](Self::refused) — re-running is the
    /// whole fix — with the evidence attached.
    fn contended(message: impl Into<String>, paths: Vec<PathBuf>) -> Self {
        Failure {
            outcome: SaveOutcome::Refused,
            message: message.into(),
            contended: paths,
        }
    }

    /// Something is wrong with the store, the disk or git. Re-running it will
    /// not help until that is dealt with.
    fn failed(message: impl Into<String>) -> Self {
        Failure {
            outcome: SaveOutcome::Failed,
            message: message.into(),
            contended: Vec::new(),
        }
    }
}

/// Everything a load learned about the store, carried on the `Database` so
/// that the save which follows it can tell what actually changed.
///
/// `baseline` holds the exact text of every file the load read, keyed by its
/// store-relative path — the same keys [`schema::render`] produces, so the two
/// sides of the diff line up with no translation step in between. It is what
/// replaces the old `(mtime, len)` stamp: a save re-reads each file it means
/// to update and refuses the whole write if that file no longer matches, which
/// is the same guarantee at per-entity granularity and at no cost in
/// subprocesses.
///
/// `upgraded` counts the files that arrived at an older format version and
/// were read forward. `poison` is set by the first file that declared a
/// *newer* one: such a file loads, because a version bump must never refuse to
/// load again, but the store it belongs to may no longer be rewritten.
#[derive(Debug, Default)]
pub struct StoreState {
    pub baseline: BTreeMap<PathBuf, String>,
    /// Where this state was read from, so that a later question about an
    /// archived id can open the one file that answers it. See [`thaw_feature`].
    pub root: PathBuf,
    /// The archived entities this load will not project: where each one's
    /// file sits, and its bytes once something has asked to see them.
    ///
    /// Dormancy is deliberately *not* a field on `Feature`. The two look alike
    /// and mean different things: `Feature::archived_at` says "this record
    /// belongs in the archive", which is equally true of one imported from a
    /// JSON envelope with a full body, while this says "this file is not this
    /// save's to write". Only the second may be withheld from the projection,
    /// and conflating them would have `forgectl import` write empty files over
    /// history.
    pub dormant: Dormancy,
    /// The dates the last successful [`save`] filed things under.
    ///
    /// The top rung of the completion-date ladder, and the reason it is a rung
    /// at all is `workctl loop`: it holds one database open across a dozen
    /// saves, and the fallback sources are not stable across them — the plan
    /// repository's own HEAD date moves every time this store commits. Without
    /// a pin, a feature archived by one save is re-dated by the next and its
    /// file walks between months for the rest of the run.
    pub completed: schema::CompletedAt,
    /// The same idea for the two node-local sidecars: what they held when this
    /// database was loaded, so that the save which follows can write the
    /// entries this process changed without writing over the ones another
    /// process changed while it was thinking. See [`sidecar::write`].
    pub sidecars: sidecar::Baseline,
    pub upgraded: usize,
    pub poison: Option<String>,
    /// What the most recent [`save`] against this store did, as a fact a
    /// caller can branch on rather than a sentence it has to read.
    ///
    /// It lives on the store's state and not in the error because
    /// `Database::save` returns `Result<(), String>` and must keep doing so;
    /// see [`SaveOutcome`] for why that constraint is worth honouring and what
    /// the two failing arms mean. Every call to `save` sets it, success
    /// included, so it can never be read as stale news from an earlier one.
    pub last_save: SaveOutcome,
}

/// The archived entities a save must leave exactly where it found them, by
/// id: the features in one map and the groups in the other.
///
/// Two maps keyed by id rather than one keyed by `(kind, id)` because every
/// question asked of this is asked with a `&str` in hand, on a path this
/// feature exists to keep proportional to *open* work. A tuple key has no
/// `Borrow<(&str, &str)>`, so each of those lookups would allocate two
/// `String`s to ask about history.
///
/// [`schema::render`] is handed the whole of it and projects nothing that is
/// in it, which is what makes "an archived file is never rewritten" a property
/// of the projection rather than a rule someone has to remember. The deletes
/// fall out of the same fact: `Changes::between` only removes paths the
/// baseline holds, and [`thaw_feature`] deliberately does not put one there.
#[derive(Debug, Default)]
pub struct Dormancy {
    pub features: BTreeMap<String, DormantFile>,
    pub groups: BTreeMap<String, DormantFile>,
}

/// One archived file the load listed but did not project.
#[derive(Debug)]
pub struct DormantFile {
    /// Where the file sits relative to the store — the path the load read off
    /// the archive's directory names, and the baseline key it will take if
    /// this record is ever woken.
    pub relative: PathBuf,
    /// The file's own bytes, once a [`thaw_feature`] has read them, so that
    /// the [`wake_feature`] which may follow adopts exactly the text the
    /// record in memory was built from rather than re-reading a file that
    /// might have moved underneath it in between.
    text: Option<String>,
}

impl StoreState {
    /// Record that `relative` is written in a format this build does not
    /// produce. The first such file wins: it is the one to name, and a second
    /// message about a second file adds nothing a human would act on
    /// differently.
    fn poison_with(&mut self, relative: &Path, format_version: u32) {
        if self.poison.is_none() {
            self.poison = Some(format!(
                "{} is at plan format version {}, and this forgectl writes version {}. \
                 The plan loaded, but it cannot be written back: rewriting a newer file \
                 at an older version would silently drop whatever this build could not \
                 parse. Upgrade forgectl.",
                relative.display(),
                format_version,
                schema::PLAN_FORMAT_VERSION
            ));
        }
    }
}

/// Read a whole plan store.
///
/// `Database::load` is a delegation to this, and the contract it has always
/// had is the first line of it: a store that does not exist is an empty
/// `Database` and nothing is created. A read-only invocation in an unrelated
/// repository must not leave a plan store behind, and `forgectl tree-status`
/// running from the Stop hook is exactly that invocation.
///
/// The order of the rest is forced by what depends on what:
///
/// 1. list the archive's directories — names only, not one file opened — and
///    put a stub in the map for each id found there;
/// 2. `plan.yaml` for the project settings;
/// 3. read every *active* entity file, dispatching on its declared format
///    version and stashing its bytes in the baseline;
/// 4. the sidecars, which restore the derived facts *and the claim lease*;
/// 5. `dag::recompute_status` over every feature — which is step 5 precisely
///    because the claim lease from step 4 is the only input that derives
///    `InProgress`.
///
/// **Step 1 is what keeps the cost of a load proportional to open work.** A
/// finished feature is still an answer the DAG needs — an active feature is
/// allowed to depend on one, and `feature_deps_closed` reads an id it cannot
/// find as *not done*, which stalls the whole plan — but the only thing it
/// needs to know is that the id is done. Presence under `archive/` is proof
/// of exactly that, because [`schema::FeatureFileV1::from_feature`] refuses to
/// archive a feature with no outcome to record. So the id and its month come
/// out of the path, the body stays on disk, and a store whose archive is
/// larger than its active set costs one `read_dir` per month instead of a
/// parse per file. What needs the body — `show-feature`, `export`,
/// `plan-position`, `reopen` — asks for it by name; see [`thaw_feature`].
///
/// What that does and does not buy, stated plainly so nobody reads more into
/// it: no archived file is opened, parsed or held. The residual cost of
/// history is one stub per archived id — a map entry the DAG passes over — so
/// a load is O(open work) in I/O and still O(total ids) in iteration. Taking
/// the second half as well would mean threading a done-set through every
/// mutually recursive function in `dag.rs`, and a map entry is not worth that.
///
/// Not one git subprocess anywhere in it. The Stop hook runs `forgectl
/// tree-status` under a 15-second timeout and exits 0 on every path, so
/// anything slow or blocking here degrades to trunk protection quietly
/// switching itself off.
pub fn load(store: &Path) -> Result<(Database, StoreState), String> {
    if !store.exists() {
        return Ok((Database::new(), StoreState::default()));
    }

    let mut state = StoreState {
        root: store.to_path_buf(),
        ..StoreState::default()
    };
    let mut db = Database::new();

    // The archive first, and by name only. Doing it before the active set is
    // also what preserves the tie-break the two-tree layout has always had:
    // an id present in both trees resolves to the archived copy, because the
    // archive is where merged-ness is recorded and an active file cannot say
    // anything about it.
    for (slot, at) in archive_slots(store, "features")? {
        db.features
            .insert(slot.id.clone(), Feature::archived_stub(&slot.id, at));
        state.dormant.features.insert(
            slot.id,
            DormantFile {
                relative: slot.relative,
                text: None,
            },
        );
    }
    for (slot, at) in archive_slots(store, "groups")? {
        db.groups
            .insert(slot.id.clone(), Group::archived_stub(&slot.id, at));
        state.dormant.groups.insert(
            slot.id,
            DormantFile {
                relative: slot.relative,
                text: None,
            },
        );
    }

    // `plan.yaml`. Absent is not an error: it is what a store looks like
    // between `bootstrap` and the save that triggered it, and both settings it
    // carries already mean "unset" when empty.
    let plan_rel = PathBuf::from("plan.yaml");
    if let Some(text) = read_into_baseline(store, &plan_rel, &mut state)? {
        let read = schema::read_plan_file(&text).map_err(|d| corruption(&plan_rel, d))?;
        if let Some(file) = accept(read, &plan_rel, &mut state) {
            file.apply(&mut db);
        }
    }

    // `.gitattributes`: not part of the `Database` model at all (nothing here
    // ever calls `.apply()` on it) — this exists only so `state.baseline`
    // agrees with disk the moment this store is loaded, the same reason
    // `plan.yaml` is read this way just above. Without it, every *fresh*
    // `load()` of an already-configured store would see this path as absent
    // from its own baseline while `render()` still wants to write it, and
    // `Inspection::of` would read the file already sitting there (written by
    // whichever save put it there first) as somebody else's concurrent
    // creation — a false conflict on every second load of a healthy store,
    // not a race at all.
    let _ = read_into_baseline(store, &PathBuf::from(".gitattributes"), &mut state)?;

    for slot in index_active(store, "features")? {
        if let Some(winner) = state.dormant.features.get(&slot.id) {
            warn_duplicate("feature", &slot.id, &winner.relative);
            // Into the baseline all the same, and that is what heals the
            // duplicate. The archived copy wins, so nothing is projected at
            // this path; a path the baseline holds and the projection does
            // not is a delete, so the next save removes the stale file rather
            // than leaving it to warn on every invocation forever. Reading it
            // is also what keeps it out of `Inspection`'s "I did not read this
            // and it already exists" arm, which would otherwise contest the
            // whole entity and make a `reopen` of this id impossible.
            read_into_baseline(store, &slot.relative, &mut state)?;
            continue;
        }
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read = schema::read_feature_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        let feature = file
            .into_feature(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.features.insert(slot.id.clone(), feature);
    }

    for slot in index_active(store, "groups")? {
        if let Some(winner) = state.dormant.groups.get(&slot.id) {
            warn_duplicate("group", &slot.id, &winner.relative);
            read_into_baseline(store, &slot.relative, &mut state)?;
            continue;
        }
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read = schema::read_group_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        let group = file
            .into_group(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.groups.insert(slot.id.clone(), group);
    }

    state.sidecars = sidecar::hydrate(store, &mut db)?;

    let now = now_secs();
    for feature in db.features.values_mut() {
        dag::recompute_status(feature, now);
    }

    Ok((db, state))
}

/// Adopt whatever is at `store` right now as `state`'s baseline, so that the
/// save which follows **replaces** the store instead of merging into it.
///
/// A save writes the files its projection wants and deletes the ones the
/// baseline holds and the projection does not. That second half is the whole
/// of "replace", and it is why a database which never loaded — whose baseline
/// is therefore empty — cannot express one: it computes zero deletes, so every
/// entity already on disk survives whatever it is asked to write over it.
/// `forgectl import --force` is exactly that database, built by `serde_json` from
/// an export envelope, and it is the one command that exists for disaster
/// recovery: restoring a backup taken after a feature was deleted used to
/// silently resurrect that feature, while the command's own refusal message
/// promised to "overwrite" the store.
///
/// **This reads bytes, not plan files.** No YAML is parsed, no format version
/// is judged, no id is checked. The store this runs against is by definition
/// one somebody is trying to recover — half-written, at a version this build
/// cannot read, corrupt in a file that has nothing to do with the export — and
/// a replacement that first insists on understanding what it is replacing is
/// no recovery at all. Every file the projection can produce is enumerated the
/// same way [`load`] enumerates them, so the delete set is exactly the set of
/// files this writer owns; anything else in the checkout is somebody else's
/// and is left alone.
///
/// Fetch and merge `branch` from `url` into `store`'s checkout — [`git::pull`]
/// — and then refuse the result if it would leave the plan with a dependency
/// cycle.
///
/// This exists because of a real hole in git's own merge-driver dispatch,
/// established empirically and recorded in [`merge_driver`]'s module docs: a
/// cycle formed by two *different* feature files (A gains a dependency on B
/// in one branch, B gains a dependency on A in the other, neither branch
/// touching the other's file) never produces a content conflict on either
/// path, so no per-file merge driver is ever invoked for it — git merges both
/// files cleanly on its own. [`merge_driver`] can therefore only catch a
/// feature depending on itself; every cycle spanning more than one file has
/// to be caught here, after the fact, over the whole merged graph, which is
/// the only point in the pipeline that ever loads more than one file at once.
///
/// A cycle caught here means git's own opinion of the merge (success, clean,
/// exit 0) disagrees with the plan's — so this is the one case where the
/// merge is unwound after git already accepted it, with `git reset --hard`
/// back to the branch's pre-pull tip (verified end to end: `git merge
/// --abort` looks like the obvious tool but does not work here — by the time
/// this runs, `git pull` has already made a real merge *commit*, `MERGE_HEAD`
/// is already gone, and `merge --abort` fails with "There is no merge to
/// abort"; `reset --hard` is the operation that actually undoes a committed
/// merge). Contrast a driver-level conflict ([`merge_driver::run_driver`]
/// exiting non-zero), which is left exactly as git leaves any failed merge —
/// conflicted, with markers in the working tree — because that is criterion
/// 6's own contract, not a bug to unwind.
pub fn sync_plan_from(store: &Path, url: &str, branch: &str) -> Result<(), String> {
    let bare = paths::bare_dir(store);
    if bare.is_dir() {
        // Best-effort, same reasoning as the call in `attempt`: a sync should
        // not depend on some earlier mutating command having already
        // configured this node's driver.
        let _ = merge_driver::configure(&bare, &merge_driver::this_forgectl_exe());
    }
    // Recorded *before* the pull, not read back from a ref the pull might
    // clear: `git merge --abort` only works while a merge is mid-flight
    // (conflicted, uncommitted) — once `git pull` has made a real merge
    // commit, which is exactly what happens on the success path this
    // function is guarding, `MERGE_HEAD` is already gone and `merge --abort`
    // fails outright ("There is no merge to abort"). Confirmed by running
    // this end to end before trusting the claim: the first version of this
    // function used `merge --abort` here and it did not work. `reset --hard`
    // back to the sha this branch pointed at a moment ago is the operation
    // that actually undoes a *committed* merge, on both the ref and the
    // working tree the caller reads next.
    let before = git::output(store, &["rev-parse", "HEAD"])?;
    git::pull(store, url, branch)?;

    let (db, _state) = load(store)?;
    if let Some(cycle) = first_dependency_cycle(&db) {
        git::output(store, &["reset", "--hard", &before])?;
        return Err(format!(
            "sync from {url} ({branch}) would create a dependency cycle and was \
             refused: {cycle}. The merge has been undone; the plan is unchanged."
        ));
    }
    Ok(())
}

/// The first dependency edge, in feature-id order, whose target can already
/// reach its source — i.e. the edge that closes a cycle — or `None` if the
/// graph is acyclic. Built on [`dag::has_cycle`], which already answers "does
/// `dep` reach `feature_id`" by walking the very edges this checks, so a
/// cycle spanning any number of features and any number of files is found
/// the same way a single self-loop would be.
fn first_dependency_cycle(db: &Database) -> Option<String> {
    let mut ids: Vec<&String> = db.features.keys().collect();
    ids.sort();
    for id in ids {
        let feature = &db.features[id];
        let mut deps = feature.dependencies.clone();
        deps.sort();
        for dep in deps {
            if dag::has_cycle(&db.features, id, &dep) {
                return Some(format!("{id} -> {dep}"));
            }
        }
    }
    None
}

/// The sidecars are adopted too, for the same reason and with the same effect:
/// see [`sidecar::baseline_of`].
pub fn adopt_baseline(store: &Path, state: &mut StoreState) -> Result<(), String> {
    state.baseline.clear();
    read_into_baseline(store, Path::new("plan.yaml"), state)?;
    // Same reasoning as `load`'s own read of this path: it is not part of
    // the `Database` model, but it is part of what `render()` always wants
    // to write, so a baseline that omits it reads the file this very save
    // put there as somebody else's concurrent creation.
    read_into_baseline(store, Path::new(".gitattributes"), state)?;
    for kind in ["features", "groups"] {
        for slot in index(store, kind)? {
            read_into_baseline(store, &slot.relative, state)?;
        }
    }
    state.sidecars = sidecar::baseline_of(store)?;
    Ok(())
}

/// One entity file the index found.
struct Slot {
    /// Where the file sits relative to the store. Also its baseline key, and
    /// the name every diagnostic about it uses — an absolute path in an error
    /// about a plan file tells the reader nothing they did not already know.
    relative: PathBuf,
    /// The file's stem, which *is* the entity's id. The body's own `id` key is
    /// checked against this rather than trusted, so a `git mv` that renamed
    /// the file without renaming the entity is an error rather than a
    /// resurrection under a new id.
    id: String,
}

/// Every `<kind>/*.yaml` in the store, active files first and then the
/// archive, each group sorted by id.
///
/// Order matters twice. Sorting makes the load deterministic where `read_dir`
/// is not, and putting the archive last means that when the same id somehow
/// exists in both trees the archived copy is the one that survives — which is
/// the safe direction, because the archive is where merged-ness is recorded
/// and an active file cannot say anything about it.
///
/// [`load`] no longer uses this: it wants the two trees separately, because it
/// reads one and only lists the other. What is left is [`adopt_baseline`],
/// which must keep enumerating the whole of both — `forgectl import --force`
/// deletes the files its baseline holds and its projection does not, so an
/// archive missing from that baseline is an archive a restore cannot replace.
fn index(store: &Path, kind: &str) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    collect(store, &PathBuf::from(kind), &mut slots)?;
    for (month, _) in archive_months(store)? {
        collect(store, &month.join(kind), &mut slots)?;
    }
    Ok(slots)
}

/// Every `<kind>/*.yaml` in the active set, sorted by id.
fn index_active(store: &Path, kind: &str) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    collect(store, &PathBuf::from(kind), &mut slots)?;
    Ok(slots)
}

/// Every archived `<kind>/*.yaml`, each paired with the first second of the
/// month its path names.
///
/// **Nothing here opens a file.** One `read_dir` for `archive/`, one per year,
/// one per month, and one per month's `<kind>/` — and what comes back is a
/// list of ids and months, which is the whole of what a load needs to know
/// about work that finished. The date is the month's start rather than the
/// instant in the file's `completed_at` key, because that is the resolution
/// the path carries; the exact value arrives with the body when the record is
/// thawed, and until then nothing may write it back.
fn archive_slots(store: &Path, kind: &str) -> Result<Vec<(Slot, u64)>, String> {
    let mut out = Vec::new();
    for (month, at) in archive_months(store)? {
        let mut slots = Vec::new();
        collect(store, &month.join(kind), &mut slots)?;
        out.extend(slots.into_iter().map(|slot| (slot, at)));
    }
    Ok(out)
}

/// The `archive/<YYYY>/<MM>` directories, in order and with each one's month
/// resolved to a timestamp, or nothing at all if the store has never archived
/// anything.
///
/// A directory whose name is not a year or not a month in `1..=12` is not one
/// this writer produced, so it is skipped rather than guessed at — the same
/// answer [`subdirectories`] already gives a name that is not UTF-8. Guessing
/// would be worse than ignoring: a month this code could not name would come
/// back with some fallback date, and the next save would move every file under
/// it into whatever month that date fell in.
fn archive_months(store: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
    let archive = PathBuf::from("archive");
    let mut months = Vec::new();
    for year_name in subdirectories(&store.join(&archive))? {
        let Ok(year) = year_name.parse::<i64>() else {
            continue;
        };
        let year_rel = archive.join(&year_name);
        for month_name in subdirectories(&store.join(&year_rel))? {
            let Ok(month) = month_name.parse::<u32>() else {
                continue;
            };
            if !(1..=12).contains(&month) {
                continue;
            }
            months.push((year_rel.join(month_name), schema::month_start(year, month)));
        }
    }
    Ok(months)
}

/// The sorted names of `dir`'s subdirectories, or an empty list when `dir`
/// does not exist.
fn subdirectories(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in dir_entries(dir)? {
        if !entry.path().is_dir() {
            continue;
        }
        // A directory whose name is not valid UTF-8 cannot be part of an
        // `archive/<YYYY>/<MM>` path this writer produced, so it is somebody
        // else's and is left alone rather than refused.
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Append every `*.yaml` in `<store>/<dir_rel>` to `slots`, sorted by id.
fn collect(store: &Path, dir_rel: &Path, slots: &mut Vec<Slot>) -> Result<(), String> {
    let dir = store.join(dir_rel);
    let mut found = Vec::new();
    for entry in dir_entries(&dir)? {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                format!(
                    "{} has a name that is not valid UTF-8, so the id it claims cannot \
                     be read. Rename it to match the entity inside it.",
                    path.display()
                )
            })?
            .to_string();
        found.push(Slot {
            relative: dir_rel.join(format!("{}.yaml", id)),
            id,
        });
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    slots.append(&mut found);
    Ok(())
}

/// Every entry of `dir`, treating a missing directory as an empty one.
///
/// Every directory in the layout is optional: a store with no groups has no
/// `groups/`, and one that has never archived anything has no `archive/`.
/// Collecting rather than returning the iterator is what lets the missing case
/// be an empty `Vec` instead of a second return type at every call site.
fn dir_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not read {}: {}", dir.display(), e)),
    };
    entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("could not read {}: {}", dir.display(), e))
}

/// Read one file into the baseline and hand back its text, or `None` when the
/// file is not there.
fn read_into_baseline(
    store: &Path,
    relative: &Path,
    state: &mut StoreState,
) -> Result<Option<String>, String> {
    let path = store.join(relative);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            state.baseline.insert(relative.to_path_buf(), text.clone());
            Ok(Some(text))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

// --- Reading an archived record ---

/// Read an archived feature's file and hand back the real record, or `None`
/// when that id is not dormant at all.
///
/// `None` is the answer for an active feature, for one that has already been
/// thawed, and for a database that never loaded — which is what lets every
/// caller thaw unconditionally instead of first asking whether it needs to.
///
/// **A thaw is a read and only a read.** The record stays dormant, so it is
/// still not projected and its bytes are still not in the baseline, and the
/// save that follows leaves the file exactly as it found it. That separation
/// is the whole reason `show-feature`, `plan-position` and `export` may thaw
/// freely: the alternative — adopting the text into the baseline here — makes
/// the record projectable, and a projected record is re-emitted from the model
/// rather than copied, so its file is rewritten to whatever this build's
/// emitter produces. For a file written by an older `format_version`, touched
/// by a human, or moved by the `git mv` criterion 2 promises works, that is a
/// read silently rewriting history — and one whose `completed_at` disagreed
/// with its directory would be *relocated* by an `forgectl export`.
///
/// [`wake_feature`] is the other half, and mutation is what calls it.
pub fn thaw_feature(state: &mut StoreState, id: &str) -> Result<Option<Feature>, String> {
    let Some((relative, text)) = dormant_text(&mut state.dormant.features, &state.root, id)? else {
        return Ok(None);
    };
    let read = schema::read_feature_file(&text).map_err(|d| archive_corruption(&relative, d))?;
    let Some(file) = accept(read, &relative, state) else {
        return Err(illegible_archive("feature", id, &relative));
    };
    let feature = file
        .into_feature(id)
        .map_err(|e| format!("{}: {}", relative.display(), e))?;
    Ok(Some(feature))
}

/// [`thaw_feature`] for a group, on identical terms.
pub fn thaw_group(state: &mut StoreState, id: &str) -> Result<Option<Group>, String> {
    let Some((relative, text)) = dormant_text(&mut state.dormant.groups, &state.root, id)? else {
        return Ok(None);
    };
    let read = schema::read_group_file(&text).map_err(|d| archive_corruption(&relative, d))?;
    let Some(file) = accept(read, &relative, state) else {
        return Err(illegible_archive("group", id, &relative));
    };
    let group = file
        .into_group(id)
        .map_err(|e| format!("{}: {}", relative.display(), e))?;
    Ok(Some(group))
}

/// Give an archived feature back to the save: its file's bytes join the
/// baseline and it stops being dormant, so from here on it is projected like
/// any other record.
///
/// This is what a *mutation* of an archived record needs and what a read of
/// one must not do. Both halves matter and neither is optional. Without the
/// projection the change is written nowhere, silently; without the baseline
/// entry a record that moves out of the archive is written to its new path
/// and never deleted from its old one, which is the same id in two trees at
/// once.
///
/// The bytes adopted are the ones [`thaw_feature`] read, remembered on the
/// dormant record: the caller has always thawed first, and adopting a fresh
/// read instead would put a baseline in the state that no record in memory was
/// ever built from — which is precisely what the conflict check compares
/// against.
pub fn wake_feature(state: &mut StoreState, id: &str) -> Result<(), String> {
    wake(
        &mut state.dormant.features,
        &mut state.baseline,
        &state.root,
        id,
    )
}

/// [`wake_feature`] for a group.
pub fn wake_group(state: &mut StoreState, id: &str) -> Result<(), String> {
    wake(
        &mut state.dormant.groups,
        &mut state.baseline,
        &state.root,
        id,
    )
}

fn wake(
    dormant: &mut BTreeMap<String, DormantFile>,
    baseline: &mut BTreeMap<PathBuf, String>,
    root: &Path,
    id: &str,
) -> Result<(), String> {
    let Some((relative, text)) = dormant_text(dormant, root, id)? else {
        return Ok(());
    };
    dormant.remove(id);
    baseline.insert(relative, text);
    Ok(())
}

/// Every dormant feature id, so a caller that needs all of them — `export`,
/// and `cleanup-worktrees`' search by branch name — can ask for them by name.
pub fn dormant_feature_ids(state: &StoreState) -> Vec<String> {
    state.dormant.features.keys().cloned().collect()
}

/// [`dormant_feature_ids`] for groups. `plan-position` needs the whole of this
/// one: a feature's parent is found by scanning every group's children.
pub fn dormant_group_ids(state: &StoreState) -> Vec<String> {
    state.dormant.groups.keys().cloned().collect()
}

/// The text behind a dormant record, remembered on the record so that a
/// [`wake_feature`] which follows adopts the same bytes rather than re-reading.
///
/// Nothing about the baseline happens here, and that is deliberate: a text in
/// the baseline whose record never made it into the database is a file the
/// next save deletes, because the projection has nothing to put at that path.
/// A thaw that fails must leave the archive exactly as it found it.
fn dormant_text(
    dormant: &mut BTreeMap<String, DormantFile>,
    root: &Path,
    id: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    let Some(record) = dormant.get(id) else {
        return Ok(None);
    };
    if let Some(text) = &record.text {
        return Ok(Some((record.relative.clone(), text.clone())));
    }
    let relative = record.relative.clone();
    let text = read_archived(root, &relative)?;
    if let Some(record) = dormant.get_mut(id) {
        record.text = Some(text.clone());
    }
    Ok(Some((relative, text)))
}

/// One archived file, with the message a missing one deserves: the record is
/// still in git, so it is restored rather than re-created.
fn read_archived(root: &Path, relative: &Path) -> Result<String, String> {
    let path = root.join(relative);
    std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "{} was in the archive when this plan was loaded and cannot be read now: \
             {}. The record is still in git — `git -C {} show HEAD:{}` — so restore it \
             rather than re-creating it under the same id.",
            path.display(),
            e,
            root.display(),
            relative.display()
        )
    })
}

/// The message for an archived file this build cannot make sense of.
///
/// [`accept`] has already said what is wrong with it and poisoned the store
/// against being rewritten; what it cannot do is answer the question the
/// caller asked, and returning a stub in place of the record would answer it
/// with a fabrication.
fn illegible_archive(kind: &str, id: &str, relative: &Path) -> String {
    format!(
        "the archived {} '{}' is in {}, which this forgectl cannot read. Its id and \
         the month it completed in are known from the path, but nothing else about \
         it is — upgrade forgectl to see the record itself.",
        kind,
        id,
        relative.display()
    )
}

/// Fold one version dispatch into the store state, yielding the file to use or
/// `None` for an entity that is to be skipped.
///
/// Three of the four arms load the file. That is criterion 7 taken literally:
/// a file at a newer format version is read by the newest reader this build
/// has, unknown keys ignored, and what it loses is not its contents but the
/// right to be rewritten.
fn accept<T>(read: FileRead<T>, relative: &Path, state: &mut StoreState) -> Option<T> {
    match read {
        FileRead::Current(file) => Some(file),
        FileRead::Upgraded(file) => {
            state.upgraded += 1;
            Some(file)
        }
        FileRead::Newer {
            file,
            format_version,
        } => {
            state.poison_with(relative, format_version);
            Some(file)
        }
        FileRead::Unreadable {
            format_version,
            diagnostic,
        } => {
            eprintln!(
                "{} is at plan format version {} and this forgectl cannot make sense \
                 of it, so it is being skipped. Upgrade forgectl to see it.\n{}",
                relative.display(),
                format_version,
                diagnostic
            );
            state.poison_with(relative, format_version);
            None
        }
    }
}

/// The message for a file that will not parse at a version this build writes.
///
/// It refuses the whole load, and that is the point: src/lib.rs exits 1 on a
/// load error precisely so a half-read plan is never handed to a save, because
/// a save writes what it holds and deletes what it does not.
///
/// The parser's own diagnostic goes underneath, verbatim, caret diagram and
/// all. Collapsing it into a one-line summary throws away the line, the column
/// and the offending text — everything a human needs to fix the file.
fn corruption(relative: &Path, diagnostic: String) -> String {
    format!(
        "{} is not a readable plan file, and it declares a format version this \
         forgectl writes, so it is damaged rather than merely new. Refusing to load \
         the plan: loading half of it and then saving is how the other half gets \
         deleted.\n{}",
        relative.display(),
        diagnostic
    )
}

/// [`corruption`] for a file the load deliberately left unread.
///
/// The wording has to differ, because the situation does. A damaged *active*
/// file refuses the whole load, since a plan read in half and then saved is a
/// plan half deleted. A damaged *archived* file refuses only the command that
/// asked for that record: the plan itself loaded, the DAG has every answer it
/// needs from the path, and no save will write over a file it never read. Say
/// so, rather than telling a human their plan would not load when it plainly
/// did.
fn archive_corruption(relative: &Path, diagnostic: String) -> String {
    format!(
        "{} is in the archive and will not parse, at a format version this forgectl \
         writes — so it is damaged rather than merely new. Only commands that need \
         this one record are refused; the rest of the plan loaded and is unaffected.\n{}",
        relative.display(),
        diagnostic
    )
}

fn warn_duplicate(kind: &str, id: &str, winner: &Path) {
    eprintln!(
        "{} '{}' exists in both the active set and the archive; {} is the copy that \
         wins, and the next save removes the other one.",
        kind,
        id,
        winner.display()
    );
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- Save ---

/// The longest a commit subject may be. `git log --oneline` and every tool
/// that renders a subject truncate somewhere; 72 is where they agree.
const SUBJECT_LIMIT: usize = 72;

/// The longest the argv echoed into a commit body may be.
///
/// A bound rather than a taste: the body is the value of a single `-m`
/// argument, and one `exec` argument over `MAX_ARG_STRLEN` — 128 KiB on Linux
/// — fails the whole `git commit` with `E2BIG`. 4 KiB is far under that and
/// far over any command a human types, so the cap is invisible in practice and
/// the failure it prevents is total. See [`body_of`].
const BODY_LIMIT: usize = 4_096;

/// The flag every forgectl process uses to hand the store to the next one, and
/// the one thing a commit subject is better off not repeating. See
/// [`subject_of`].
const STORE_FLAG: &str = "--db";

/// Write a whole plan store.
///
/// `Database::save` is a delegation to this, and the shape of it is the one
/// idea the whole feature turns on: **nothing here consults a dirty flag to
/// decide what to write.** The database is *projected* onto the exact bytes
/// every plan file ought to hold, and that projection is diffed against the
/// baseline the load captured. Derived state — branch shas, CI counts, review
/// verdicts, claims — is missing from the projection because it is missing
/// from the file types, so the seven sync arms and the two claim arms
/// mechanically produce an empty change set, and an empty change set never
/// reaches git at all. The alternative, auditing forty command arms for
/// whether they set `dirty` honestly, would put the highest-risk regression in
/// this feature behind human vigilance; a projection cannot be wrong that way.
///
/// The order is forced, and each step earns its place:
///
/// 0. **take the store's write lock**, and hold it across every step below.
///    It is taken here rather than deeper down because the step that has to be
///    covered is step 5: an empty change set returns before the conflict scan
///    ever runs, and that is the path every sync, every claim and every CI
///    record takes. It is taken here rather than higher up — around a command,
///    or from load to save — because `forgectl shell` and `workctl loop` hold a
///    database open for minutes while spawning `forgectl` children against the
///    same store, so a lock that spanned a load would be a parent waiting on
///    its own child. See [`lock`].
/// 1. **bootstrap** when the store is not a live plan checkout. A *mutating*
///    command is the first thing that may create a plan repository; reads
///    never do. A bootstrap that turns out to have merely re-attached a
///    checkout to an existing branch stops the save dead — see below.
/// 2. **refuse a poisoned store.** Reading a file from a newer forgectl is
///    fine and required. Writing it back at our version would silently drop
///    whatever we could not parse, so a store holding one is readable and not
///    writable.
/// 3. **project**, which includes deciding which entities are complete, where
///    they go, and what date they carry.
/// 4. **diff**, and re-read from disk every file we mean to touch. That
///    re-read is the per-entity replacement for the old whole-file
///    `(mtime, length)` stamp, and it is finer: another process rewriting
///    feature X does not stop us saving our change to feature Y. The same
///    pass records what each path held, because that is what an undo has to
///    put back.
/// 5. **short-circuit an empty change set** — after the sidecars, which is
///    where a sync's work actually goes — with no git subprocess of any kind.
///    That path never reaches step 4, so its concurrency guard is
///    [`sidecar::write`]'s own: both sidecars are merged entry by entry
///    against what is on disk instead of being rewritten from this process's
///    snapshot of them.
/// 6. **set aside every entity another process has moved underneath us**, and
///    save the rest. A refusal is per entity, not per save: the contested
///    file is left exactly as it is and named in the error, and the entities
///    that were never in dispute are written and committed. That is what
///    stops one contested feature from wedging a long-running process — the
///    rejected mutation stays in the database and would otherwise be in every
///    projection it ever makes again, so an all-or-nothing refusal turns into
///    a permanent one, for entities the user never touched.
/// 7. **write, stage, commit once**, adopting each path into the baseline as
///    it lands so our own write is not a conflict for our next save — and if
///    anything from the write onwards fails, put back exactly what this save
///    touched, baseline included.
pub fn save(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), String> {
    let outcome = match decline_before_locking(store) {
        // A path forgectl will not manage gets no lock file beside it. See
        // [`decline_before_locking`].
        Err(message) => Err(Failure::failed(message)),
        Ok(()) => match lock::hold(store) {
            // Held across the whole of `attempt` and dropped the moment it
            // returns, so a save queues behind a save and nothing queues
            // behind a *load*. See [`lock`] for why the guard is neither wider
            // than this nor narrower: narrower — inside `write_and_commit` —
            // would miss the empty-change-set return below, which is the path
            // every sync, claim and CI record takes and the one that
            // measurably loses writes.
            Ok(guard) => {
                let outcome = attempt(store, db, state);
                drop(guard);
                outcome
            }
            // Waiting out the bound for another writer is a race lost, not a
            // store broken: the same command run again is the whole fix, and
            // it gets the exit code that says so.
            Err(lock::Refusal::Busy(message)) => Err(Failure::refused(message)),
            Err(lock::Refusal::Broken(message)) => Err(Failure::failed(message)),
        },
    };
    // Recorded on every path, the successful one included, so that
    // `last_save` is always about the save that just ran. See [`SaveOutcome`].
    state.last_save = match &outcome {
        Ok(()) => SaveOutcome::Saved,
        Err(failure) => failure.outcome,
    };
    outcome.map_err(|failure| failure.message)
}

/// [`save`] itself, with the disposition of each failure still attached.
///
/// Every `return Err` below says which of the two kinds it is, out loud, at
/// the point where the reason is known — which is the only place it can be
/// decided honestly. Reconstructing it afterwards by matching on the message
/// text would put a second copy of the policy in a regex, and the messages are
/// written for humans and change when a human is confused by one.
fn attempt(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), Failure> {
    if !is_live_checkout(store)
        && bootstrap(store).map_err(Failure::failed)? == Bootstrapped::Reattached
    {
        // The checkout was missing, so the `load` that produced `db` read an
        // empty store — but the branch was there the whole time and has just
        // been checked out again, so the store now holds every entity that
        // load could not see. Projecting `db` over that would write an empty
        // `plan.yaml` across the real one and leave the whole ledger as
        // untracked-but-unknown files that the *next* save would then diff
        // against and delete. There is no honest merge to do here and nothing
        // has been lost, so stop: the re-run reads the restored store and does
        // exactly what was asked.
        // Refused, not failed: nothing is wrong with the store — the ledger
        // is intact and now visible again — and the re-run this message asks
        // for is all it takes.
        return Err(Failure::refused(format!(
            "the plan checkout at {} was missing and has been restored from {}. \
             This command's plan was loaded before that, so it does not know what \
             the restored store holds and saving it would write over the ledger. \
             Nothing has been changed — re-run this command.",
            store.display(),
            paths::bare_dir(store).display()
        )));
    }

    // Best-effort and silent on failure: a node whose local git config could
    // not be written for some reason still gets the rest of this save, and
    // the next mutating command tries again. Run unconditionally, on the
    // already-a-checkout path as much as the just-bootstrapped one, so a
    // store created by a build that predates this feature — or a config a
    // human wiped by hand — self-heals on the next write rather than staying
    // silently unconfigured until somebody notices a sync did nothing.
    let _ = merge_driver::configure(&paths::bare_dir(store), &merge_driver::this_forgectl_exe());

    // The message already names the file and both versions, and says what to
    // do about it; a save has nothing to add to it. Failed rather than
    // refused: re-running against a store this build must not write does the
    // same nothing again, and the remedy in the message is to upgrade.
    if let Some(poison) = &state.poison {
        return Err(Failure::failed(poison.clone()));
    }

    let completed = completion_dates(store, db, state);
    let desired = schema::render(db, &completed, &state.dormant).map_err(Failure::failed)?;
    let change = Changes::between(&state.baseline, &desired);

    // Everything past this line is the part a sync must never reach — and
    // note that the sidecars are still written on the way out of it. A sync's
    // whole product is derived state, and it has to land durably even
    // though — because — none of it belongs in a commit. The concurrency
    // guard for this path is inside that write, per entry, because the one
    // below is on the other side of the return.
    if change.is_empty() {
        state.completed = completed;
        return sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed);
    }

    // One read of every touched path, answering both of the questions the
    // rest of this function has about it: has somebody else moved it since we
    // loaded, and what is in it right now.
    let before = Inspection::of(&change, store, &state.baseline);
    let change = change.minus_contested(&before);

    if change.is_empty() {
        // Every path this save meant to touch is contested, so there is
        // nothing to write and nothing to undo.
        return Err(Failure::refused(before.refusal(false)));
    }

    // A test-only stop, so that a regression test can put a real concurrent
    // writer exactly here — between the conflict check and the write it is
    // supposed to protect. Nothing in a release build reads this.
    pause_for_tests(PAUSE_BEFORE_WRITING);

    // What actually reached the disk, filled in as it lands. A save that
    // stops half way through is entitled to undo *this* and nothing else —
    // the file it never got to is not its to put back, however sure it is
    // about what used to be in it. See [`reconcile`].
    let mut published = Published::default();
    if let Err(failure) =
        write_and_commit(store, db, &change, &desired, &before, state, &mut published)
    {
        return Err(reconcile(
            store, &published, &desired, &before, state, failure,
        ));
    }

    // Pin what this save filed things under, so that the *next* save of this
    // same database resolves the same dates rather than re-running a ladder
    // whose lower rungs have moved underneath it. Committing here changes the
    // plan repository's own HEAD date, which is one of those rungs.
    state.completed = completed;

    if before.contested.is_empty() {
        return Ok(());
    }
    // The uncontested entities are saved and committed; the caller still has
    // to hear that the rest was not, because the mutation it asked for is
    // still only in memory.
    Err(Failure::refused(before.refusal(true)))
}

/// Everything a save does once it has decided what to write: the projection
/// onto disk, the node-local sidecars, and one commit.
///
/// Split out of [`save`] for one reason — so that there is exactly one place
/// to hang the rollback on. A write that dies half way through the set, a
/// sidecar the disk refused, a ref lock held by a git process that has
/// stopped, a repository whose objects we cannot write: they leave the same
/// mess and they all want the same undo.
///
/// The failure that used to dominate this path was `git add` losing the race
/// for the checkout's `index.lock`, which two forgectl processes committing at
/// once produced as a matter of course, since git does not wait for that lock
/// — it exits 128. That one is gone: a save stages into an index of its own
/// (see [`TemporaryIndex`]) and rebuilds its commit when the branch moves, so
/// concurrency now delays a save rather than failing it.
///
/// The order — disk, then sidecars, then the branch — is not an accident of
/// how it was written, and it is worth stating because the obvious
/// alternative is defensible right up until you count the windows. Publishing
/// the commit *first* and then materialising the checkout from it would leave
/// two states nothing recovers from: a process killed in between leaves a
/// checkout that reads as the old value while the branch holds the new one,
/// and every later load believes the checkout — and, worse, any concurrent
/// save whose conflict check runs inside that same gap sees a file that still
/// matches its baseline and concludes, correctly by every test available to
/// it, that nobody has touched the entity. Writing the disk first inverts
/// both: the checkout is never *behind* the branch for a path this save
/// touched, so a crash costs a commit rather than a mutation, and a
/// contender's very first read tells it the truth.
fn write_and_commit(
    store: &Path,
    db: &Database,
    change: &Changes,
    desired: &BTreeMap<PathBuf, String>,
    before: &Inspection,
    state: &mut StoreState,
    published: &mut Published,
) -> Result<(), Failure> {
    // The one step that can refuse rather than fail is the projection: its
    // last act before each `rename` is to re-ask the question the inspection
    // asked, and somebody else having answered it differently in the meantime
    // is not a broken store. Everything after it — the sidecars, git — fails.
    change.apply(store, desired, before, state, published)?;
    sidecar::write(store, db, &mut state.sidecars).map_err(Failure::failed)?;
    // A test-only stop between the write and the commit, so that a test can
    // put another process's *commit* of the same entity exactly here.
    pause_for_tests(PAUSE_BEFORE_COMMITTING);
    commit(
        store,
        published,
        desired,
        before,
        &crate::node::Signer::for_config(db.config()),
    )
}

/// Exactly what this save put into the checkout, and the git object for each
/// of it.
///
/// Two jobs, and they are the two halves of what went wrong before it
/// existed.
///
/// It is the **content of the commit**. The blob for every written path is
/// hashed out of the temporary this save wrote and nobody else can name, so
/// what gets committed is what the projection said, full stop. Staging from
/// the working tree instead — `git add -A -- <path>`, which is how this
/// started — makes the commit's content whatever happens to be on disk at the
/// instant `git add` runs, so every race in a shared checkout became a race
/// in the published history: a loser's commit carrying the winner's bytes
/// under the loser's subject, and a winner's `git add` dying outright with
/// "pathspec did not match any files" because somebody's undo had deleted the
/// file between its write and its stage.
///
/// It is also the **extent of the undo**. `Changes` says what a save intended;
/// this says what it actually did, and only what it actually did may be put
/// back. A rollback driven from the intention reverted files this save had
/// been refused before it ever wrote them — which, when two saves project
/// identical bytes, is precisely the winner's file.
#[derive(Debug, Default)]
struct Published {
    /// Store-relative path and the blob id of the bytes this save published
    /// there, in the order they landed.
    writes: Vec<(PathBuf, String)>,
    /// Store-relative paths this save removed from the checkout.
    deletes: Vec<PathBuf>,
}

impl Published {
    /// Every path this save actually touched, writes first, in a stable
    /// order.
    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.writes
            .iter()
            .map(|(path, _)| path)
            .chain(self.deletes.iter())
    }
}

/// The paths one save intends to touch, and nothing about their contents.
///
/// Split into writes and deletes because git and the rollback treat them
/// differently, and kept as paths rather than as a copy of the bytes because
/// the bytes are already in the projection the caller is holding.
struct Changes {
    /// Paths whose desired bytes differ from the baseline, plus the ones the
    /// baseline has never seen at all.
    writes: Vec<PathBuf>,
    /// Paths the baseline holds that the projection no longer wants. An
    /// archive move is one of these and one write, which is exactly what git
    /// records as a rename.
    deletes: Vec<PathBuf>,
}

impl Changes {
    fn between(baseline: &BTreeMap<PathBuf, String>, desired: &BTreeMap<PathBuf, String>) -> Self {
        let writes = desired
            .iter()
            .filter(|(path, text)| baseline.get(*path) != Some(text))
            .map(|(path, _)| path.clone())
            .collect();
        let deletes = baseline
            .keys()
            .filter(|path| !desired.contains_key(*path))
            .cloned()
            .collect();
        Changes { writes, deletes }
    }

    fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.deletes.is_empty()
    }

    /// Every path this save means to write or delete, in a stable order.
    fn touched(&self) -> impl Iterator<Item = &PathBuf> {
        self.writes.iter().chain(self.deletes.iter())
    }

    /// This change set with every contested entity taken out of it.
    ///
    /// Taken out by *entity*, not by path, and the difference is a real one:
    /// archiving a feature is a write of `archive/<YYYY>/<MM>/features/x.yaml`
    /// and a delete of `features/x.yaml`. If the delete were contested and the
    /// write went ahead anyway, the same id would exist in both trees at once;
    /// the other way round it would exist in neither. Half a move is not a
    /// smaller move, it is a different and wrong one, so both halves stand or
    /// fall together.
    fn minus_contested(self, before: &Inspection) -> Changes {
        if before.contested.is_empty() {
            return self;
        }
        let contested: BTreeSet<(String, String)> = before
            .contested
            .keys()
            .map(|path| entity_of(path))
            .collect();
        let keep = |path: &PathBuf| !contested.contains(&entity_of(path));
        Changes {
            writes: self.writes.into_iter().filter(|p| keep(p)).collect(),
            deletes: self.deletes.into_iter().filter(|p| keep(p)).collect(),
        }
    }

    /// Put the projection on disk: every changed file written, every path the
    /// projection dropped removed — and the baseline moved onto each one as
    /// soon as it lands.
    ///
    /// The per-path adoption is not bookkeeping, it is the difference between
    /// a failure that costs one command and one that costs the rest of the
    /// process's life. `state.baseline` is what the *next* save compares disk
    /// against, so a baseline still holding the pre-write bytes of a file we
    /// have already written reads, on that next save, as "another forgectl
    /// process wrote this" — a refusal aimed at our own bytes, and one that
    /// can never clear, because nothing ever re-reads. Adopting the whole
    /// projection at the end instead, once everything downstream had also
    /// succeeded, is what used to leave that gap: `workctl loop` holds one
    /// Database across fifteen save points and swallows the error at every one
    /// of them, so a single failed commit silently dropped every plan mutation
    /// for the rest of the run.
    ///
    /// Adopting per path is only truthful because the undo puts both halves
    /// back together — see [`reconcile`], which restores the baseline entry
    /// for every path this save published as well as the file.
    fn apply(
        &self,
        store: &Path,
        desired: &BTreeMap<PathBuf, String>,
        before: &Inspection,
        state: &mut StoreState,
        published: &mut Published,
    ) -> Result<(), Failure> {
        // Every temporary this save creates, published or not. Whatever is
        // still here at the end is one the publish never reached, and it is
        // ours to remove — a `rename` leaves nothing behind at the old name,
        // and the name carries this process's pid and a per-call counter (see
        // `temporary_for`), so nothing else can be under it.
        let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
        let outcome = self.publish(store, desired, before, state, published, &mut staged);
        for (_, temporary) in &staged {
            let _ = std::fs::remove_file(temporary);
        }
        outcome
    }

    /// [`apply`](Self::apply) itself, with the temporaries left for the caller
    /// to clean up on every path out.
    ///
    /// The three phases are ordered by what each one costs if it is wrong:
    ///
    /// 1. **Stage and hash, touching nothing anyone can see.** Every write
    ///    goes into a temporary beside its target and every temporary is
    ///    hashed into the object store in one `hash-object`. Doing the hashing
    ///    here — from a file only this process knows the name of — is what
    ///    makes the commit's content *this save's projection* rather than
    ///    whatever the checkout happens to hold when git is next asked. It is
    ///    also free: the bytes are already on the platter because they had to
    ///    be flushed anyway.
    /// 2. **Ask about every path before publishing any of them.** A save that
    ///    is going to be overtaken is overwhelmingly likely to find out here,
    ///    before it has written a single visible byte — which is the state
    ///    with nothing to undo, and therefore the state in which it cannot
    ///    undo somebody else's work by mistake. An archive move is the case
    ///    that makes this worth a whole extra pass: it is a write and a
    ///    delete, and the old order published the write and only then
    ///    discovered that the winner had already taken the delete.
    /// 3. **Publish**, re-asking the same question one syscall before each
    ///    `rename` and each `remove_file`, because phase 2 is a check-then-act
    ///    on its own.
    fn publish(
        &self,
        store: &Path,
        desired: &BTreeMap<PathBuf, String>,
        before: &Inspection,
        state: &mut StoreState,
        published: &mut Published,
        staged: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(), Failure> {
        for relative in &self.writes {
            let text = desired
                .get(relative)
                .expect("every write comes from the projection it is diffed against");
            let path = store.join(relative);
            // The temporary is written and flushed *first*, so that the only
            // thing left between the re-check below and the publish is the
            // `rename` itself. Staging after the re-check would put a file
            // creation, a write and an `fsync` — milliseconds — back inside
            // the window that check exists to close.
            let temporary = stage_atomically(&path, text).map_err(Failure::failed)?;
            staged.push((relative.clone(), temporary));
        }
        let blobs = hash_staged(store, staged).map_err(Failure::failed)?;

        for relative in self.touched() {
            let path = store.join(relative);
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
        }

        for ((relative, temporary), blob) in staged.iter().zip(blobs) {
            let path = store.join(relative);
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
            publish_staged(temporary, &path).map_err(Failure::failed)?;
            let text = desired
                .get(relative)
                .expect("every write comes from the projection it is diffed against");
            state.baseline.insert(relative.clone(), text.clone());
            published.writes.push((relative.clone(), blob));
        }
        for relative in &self.deletes {
            let path = store.join(relative);
            // The same question before a removal, and it matters more here
            // than on a write: a write that loses this race replaces bytes
            // that are still recoverable from the branch, and a delete that
            // loses it takes away a file whose *new* content nobody has seen
            // yet.
            still_as_inspected(&path, before.prior.get(relative))
                .map_err(|taken| Failure::contended(taken, vec![relative.clone()]))?;
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                // Somebody removing the file we were going to remove has
                // produced the state we wanted; that is not a failure.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(Failure::failed(format!(
                        "could not remove {}: {}",
                        path.display(),
                        e
                    )))
                }
            }
            state.baseline.remove(relative);
            published.deletes.push(relative.clone());
        }
        Ok(())
    }
}

/// The mode every plan file is committed with. They are ordinary, non-executable
/// text files and nothing in the store creates any other kind.
const PLAN_FILE_MODE: &str = "100644";

/// Write each staged temporary into the plan repository's object store and
/// hand back its blob id, in the order they were staged.
///
/// One `hash-object` for the whole set, and it is deliberately the *temporary*
/// that is hashed rather than the published file: the temporary's name carries
/// this process's pid and a per-call counter, so no other writer can be inside
/// it, and hashing it before the `rename` puts the commit's content beyond the
/// reach of anything another process does to the checkout afterwards. That is
/// the whole point — the alternative, `git add` reading the working tree at
/// commit time, is what let a losing save commit the winner's bytes under its
/// own subject, and what made a winner's stage fail outright when a loser's
/// undo removed the file underneath it.
///
/// `--no-filters` because a blob must be exactly the bytes the projection
/// rendered. An `autocrlf` or a `text=auto` attribute inherited from a human's
/// configuration would otherwise be free to rewrite the ledger's line endings
/// on the way into git and back out again, which is a very quiet way to make
/// every plan file read as modified for ever.
///
/// Blobs written here for a save that then refuses are unreferenced objects,
/// which cost nothing and are collected in the ordinary way: nothing reads an
/// object no tree points at.
fn hash_staged(store: &Path, staged: &[(PathBuf, PathBuf)]) -> Result<Vec<String>, String> {
    if staged.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["hash-object", "-w", "--no-filters", "--"];
    let names: Vec<&str> = staged
        .iter()
        .map(|(_, temporary)| git::arg(temporary))
        .collect::<Result<_, _>>()?;
    args.extend(names);

    let written = git::output(store, &args)?;
    let blobs: Vec<String> = written
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if blobs.len() != staged.len() {
        return Err(format!(
            "git hash-object answered for {} of the {} files this save wrote, so the commit \
             it would build is not the change that was asked for. Nothing has been \
             committed. git said:\n{}",
            blobs.len(),
            staged.len(),
            written
        ));
    }
    if let Some(odd) = blobs
        .iter()
        .find(|blob| blob.is_empty() || !blob.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(format!(
            "git hash-object answered with {odd:?}, which is not an object id, so this save \
             cannot tell what it would be committing. Nothing has been committed."
        ));
    }
    Ok(blobs)
}

/// The entity a store-relative path belongs to: the directory that says what
/// kind of thing it is, and the id in its file name.
///
/// `features/x.yaml` and `archive/2026/08/features/x.yaml` both answer
/// `("features", "x")`, which is the whole reason this exists — an archive
/// move is two paths for one entity, and [`Changes::minus_contested`] must not
/// take one of them without the other. `plan.yaml` answers `("", "plan")`,
/// which collides with nothing because no entity file lives at the root.
fn entity_of(relative: &Path) -> (String, String) {
    let kind = relative
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let id = relative
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    (kind, id)
}

/// Why one path this save meant to touch has been left alone instead.
#[derive(Debug, PartialEq, Eq)]
enum Contest {
    /// The baseline holds this file and what is on disk no longer matches it.
    /// Somebody wrote to it — or removed it — after we read it.
    Changed,
    /// The baseline never held this file and it is there anyway, so somebody
    /// created it after we read the store. Two processes reaching for the same
    /// new id is the ordinary way into this.
    Created,
}

/// What one pass over the touched paths found, just before the save writes.
///
/// Both of its jobs come out of the same `read_to_string`, which is why they
/// are one structure and one pass rather than two: the read is the expensive
/// part, and doing it twice would also open a window between the check and the
/// bytes it was supposed to be checking.
struct Inspection {
    /// What each touched path held on disk before this save, `None` for one
    /// that was not there.
    ///
    /// This — not `HEAD`, not the projection — is what an undo puts back when
    /// the branch has not moved. See [`reconcile`] for why the distinction is
    /// worth a field.
    prior: BTreeMap<PathBuf, Option<String>>,
    /// The paths another process has moved underneath us, and how. A
    /// `BTreeMap` so a refusal names them in a stable order.
    contested: BTreeMap<PathBuf, Contest>,
    /// The blob the plan branch held for each touched path at the moment this
    /// save started, absent for a path the branch did not track.
    ///
    /// Read once here so that a rollback can answer one question it cannot
    /// answer any other way: *did the branch move under this path while we
    /// ran?* Comparing the branch against [`prior`](Self::prior) at rollback
    /// time does not answer it, because the two legitimately differ whenever a
    /// human has an uncommitted edit in the checkout — which is the entire
    /// reason `prior` exists. Only a before-and-after of the branch itself
    /// distinguishes "the branch always said something else" from "another
    /// forgectl process committed this path while we were working", and those
    /// two want opposite undos: the first wants `prior` back, the second must
    /// not have `prior` written over a commit that has already landed.
    ///
    /// One `ls-tree` for the whole change set, on the save path only — a
    /// change set that is empty (every sync, every claim) returns long before
    /// this runs, so no read-only invocation pays for it.
    branch: BTreeMap<PathBuf, String>,
    /// The commit [`branch`](Self::branch) was read at, and the commit this
    /// save's own commit will name as its parent.
    ///
    /// Read here rather than at commit time so that the blobs and the tip
    /// cannot describe two different moments — a `ls-tree HEAD` straddling
    /// somebody else's `update-ref` would answer for a tree this save never
    /// compared against, which is the one thing the contention check must not
    /// be built on.
    tip: Option<Tip>,
}

impl Inspection {
    /// Read every path `change` means to touch, and decide which of them
    /// another process has taken over.
    ///
    /// This is the *read-time* half of the concurrency story, and it is
    /// deliberately not a lock: [`lock`] is where waiting and its timeout
    /// live, and it excludes only the processes that ask — every build of
    /// `forgectl` and `workctl` carrying it, and nothing a human runs by hand.
    /// This scan is what those unexcluded writers meet. What is owed here is
    /// the guarantee the old `(mtime, length)` stamp gave — a save never
    /// silently discards a concurrent writer's work — and a per-file
    /// comparison against the bytes we read at load gives it at finer
    /// granularity, with no lock file, no new dependency and no git
    /// subprocess.
    ///
    /// On its own it is a check-then-act, and it was one for a while: this
    /// scan runs, and the write it protects happens milliseconds later, after
    /// a render, a diff and an `ls-tree`. A process writing in that gap was
    /// invisible, and three concurrent `forgectl set-handoff x` processes produced
    /// two clean successes, two commits and two different values for one
    /// field, with neither process told. [`still_as_inspected`] is the other
    /// half: the same question, re-asked with the temporary already on disk
    /// and one `rename` left to go. The module header sets out what the two of
    /// them together do and do not guarantee.
    ///
    /// A path the baseline never held is contested when the file is
    /// nevertheless there: "I did not read this and it already exists" is
    /// somebody else's creation, not a fresh one of ours. Without that arm,
    /// two processes adding the same feature id at the same time would both
    /// report success and the second would silently replace the first — which
    /// the whole-store stamp did catch, so leaving it out would have been a
    /// regression from the thing this replaced.
    ///
    /// It is skipped entirely for a database with an **empty** baseline, and
    /// that exception is load-bearing rather than convenient: an empty
    /// baseline means this database read nothing, so it has nothing to
    /// conflict with. `forgectl import` is the live case — it builds a plan from a
    /// JSON export and writes it over whatever is at the target path, on
    /// purpose — and `a_fresh_database_saves_without_a_conflict_check` is the
    /// contract that has always said so.
    fn of(change: &Changes, store: &Path, baseline: &BTreeMap<PathBuf, String>) -> Self {
        let mut prior = BTreeMap::new();
        let mut contested = BTreeMap::new();
        for relative in change.touched() {
            let path = store.join(relative);
            // Unreadable for any reason reads as absent here, and `present`
            // below is what keeps that from being a licence to overwrite: a
            // file we cannot read but that is undeniably there is contested,
            // not ours to take.
            let current = std::fs::read_to_string(&path).ok();
            let present = current.is_some() || path.exists();
            match baseline.get(relative) {
                Some(loaded) if current.as_deref() != Some(loaded.as_str()) => {
                    contested.insert(relative.clone(), Contest::Changed);
                }
                Some(_) => {}
                None if present && !baseline.is_empty() => {
                    contested.insert(relative.clone(), Contest::Created);
                }
                None => {}
            }
            prior.insert(relative.clone(), current);
        }
        let tip = branch_tip(store);
        let branch = match &tip {
            Some(tip) => branch_blobs(store, &tip.commit, change.touched()),
            None => BTreeMap::new(),
        };
        Inspection {
            prior,
            contested,
            branch,
            tip,
        }
    }

    /// The message for the entities that were left alone.
    ///
    /// `the_rest_was_saved` changes the ending and nothing else, and it has to
    /// be said out loud: a partial save that reported only "refusing to save"
    /// would leave a human unable to tell whether their other changes are on
    /// disk or not.
    fn refusal(&self, the_rest_was_saved: bool) -> String {
        let mut lines: Vec<String> = self
            .contested
            .iter()
            .map(|(relative, contest)| match contest {
                Contest::Changed => format!(
                    "{} changed on disk since it was loaded — another forgectl or \
                     workctl process has written to it.",
                    relative.display()
                ),
                Contest::Created => format!(
                    "{} appeared on disk after this plan was loaded — another forgectl \
                     or workctl process created that entity first.",
                    relative.display()
                ),
            })
            .collect();
        lines.push(
            if the_rest_was_saved {
                "Refusing to write over that work, so those entities were left exactly as \
                 they are. Everything else this command changed has been saved and \
                 committed. Re-run this command to apply the rest."
            } else {
                "Refusing to save, because doing so would discard that work. Nothing was \
                 written. Re-run this command."
            }
            .to_string(),
        );
        lines.join("\n")
    }
}

/// Write one file so that a reader sees either all of it or none of it.
///
/// The temporary lands in the same directory as its target, because `rename`
/// is only atomic within a filesystem, and is `fsync`ed before the rename
/// because a rename that beats its own data to disk yields an empty plan file
/// after a power loss — which the store would then read as a corrupt entity
/// and refuse the whole plan for.
///
/// Split into its two halves below because two callers need to do something
/// *between* them — re-read the target and decide whether publishing is still
/// the right thing to do. See [`stage_atomically`].
///
/// Visible to the crate rather than to this module because
/// [`crate::config::update_project`] writes `.forgectl.yaml` outside the
/// store: a config file truncated by a full disk is a repository whose trunk
/// silently became `main`, which is the same failure this exists to prevent.
pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    let staged = stage_atomically(path, text)?;
    publish_staged(&staged, path)
}

/// The first half of [`write_atomically`]: put `text` in a temporary beside
/// `path`, flush it to the platter, and hand back the temporary's name.
///
/// Separated from the publish so that the two writers with a compare-and-swap
/// to do — [`Changes::apply`] for a plan file, [`sidecar::write`] for
/// `derived.json` and `local.json` — can put the expensive part *before* the
/// check rather than after it. Both of them re-read the target immediately
/// before publishing to catch a writer that arrived since they last looked,
/// and the value of that check is entirely a matter of how much runs between
/// it and the `rename`: with the staging in front, what is left is one
/// syscall; with the staging behind, it would be a create, a write and an
/// `fsync`, which on a busy store is milliseconds and is the window the check
/// was supposed to close.
///
/// The caller owns the temporary from here: it must either [`publish_staged`]
/// it or remove it. Nothing else will — the name is unique per process and per
/// call (see [`temporary_for`]), so a leaked one is invisible to every other
/// writer, and also invisible to the commit, which stages by pathspec.
fn stage_atomically(path: &Path, text: &str) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no directory to be written into", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    let tmp = temporary_for(path)?;

    let write = || -> Result<(), String> {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("could not create {}: {}", tmp.display(), e))?;
        file.write_all(text.as_bytes())
            .map_err(|e| format!("could not write {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("could not flush {}: {}", tmp.display(), e))?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// The second half of [`write_atomically`]: move a staged temporary over its
/// target, in one step no reader can see the middle of.
fn publish_staged(staged: &Path, path: &Path) -> Result<(), String> {
    std::fs::rename(staged, path).map_err(|e| {
        let _ = std::fs::remove_file(staged);
        format!(
            "could not rename {} -> {}: {}",
            staged.display(),
            path.display(),
            e
        )
    })
}

/// Re-ask, at the last possible instant, the question [`Inspection::of`] asked
/// at the start of the save: is this path still exactly as we found it?
///
/// This is the write-time half of the concurrency guard, and it exists because
/// the read-time half on its own is a check-then-act. The scan runs, the
/// projection is rendered, the sidecars go down, git is invoked — and the
/// write happens milliseconds later against bytes nobody has looked at since.
/// Three concurrent `forgectl set-handoff x` processes measured out exactly as
/// that shape predicts: two of them exited 0 with no refusal and no error,
/// having written and committed different values for the same field, and only
/// one of those values can exist. Neither process was told, and the ledger has
/// no record that the other ever happened.
///
/// So the answer this gives is not "do I own this entity" — that is
/// [`Inspection::of`]'s question and it has a different shape, keyed on the
/// baseline. This one is narrower and it is about *stability*: whatever was
/// there when we looked must still be there when we publish. A database with
/// an empty baseline (`forgectl import`, which deliberately writes over whatever
/// it finds) is therefore unaffected by this in the ordinary case and still
/// protected in the racing one — it refuses only if somebody writes *during*
/// its save, which is the one case where importing over them would destroy
/// work that was never on disk when the import decided what to write.
///
/// `expected` is `None` only for a path the inspection never read, which
/// cannot happen — it reads the whole change set — and reads as "nothing to
/// compare against, carry on" rather than as an assertion, because a save has
/// no business panicking.
fn still_as_inspected(path: &Path, expected: Option<&Option<String>>) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let now = std::fs::read_to_string(path).ok();
    if &now == expected {
        return Ok(());
    }
    Err(format!(
        "{} was written by another forgectl or workctl process in the moment between \
         this save's conflict check and its own write, so writing it now would discard \
         that work with no record that it ever happened. This command's change has not \
         been applied — re-run this command.",
        path.display()
    ))
}

/// A name for the temporary that no other writer can be using.
///
/// It used to be `.{name}.tmp`, derived from the target alone — which is to
/// say, a path *shared* by every process writing that plan file, which is the
/// same shared-temporary race the old `.forgectl.db.tmp` had and one of the
/// things this feature exists to retire. Two saves reaching the same file both
/// `File::create` it, both write from offset zero into the one inode, and the
/// second `rename` publishes a file that is one process's bytes with the
/// other's tail still hanging off the end. What lands is a plan file that does
/// not parse — and a plan file that does not parse at our own format version
/// refuses the *whole* load, so one torn write locks its owner out of the
/// entire ledger.
///
/// The pid makes the name this process's, and the counter makes it this
/// call's, so two threads of one process cannot collide either. The leading
/// dot and the `.tmp` suffix keep it out of the `*.yaml` index, and staging by
/// pathspec (see [`commit`]) keeps a crashed save's leftover out of the next
/// commit.
fn temporary_for(path: &Path) -> Result<PathBuf, String> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no directory to be written into", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no usable file name", path.display()))?;
    Ok(parent.join(format!(
        ".{}.{}.{}.tmp",
        name,
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )))
}

/// Whether the process `pid` names still exists.
///
/// Asked of the pid inside a staged temporary's name, so that a leftover from
/// a save that was killed mid-publish is not read for ever as "somebody is
/// publishing right now". `/proc` answers it without a `libc` dependency,
/// which is how `crates/supervisor` asks the same kind of question. Where
/// `/proc` is not mounted the answer is that the process is alive, because
/// that is the conservative direction: believing a dead writer is alive costs
/// a bounded wait, and believing a live one is dead costs a lost entry.
fn process_is_alive(pid: u32) -> bool {
    if !Path::new("/proc/self").exists() {
        return true;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

/// The staged temporaries beside `path` that a live process has written and
/// not yet renamed into place or thrown away.
///
/// This is what makes "is anybody in the middle of publishing this file?"
/// answerable across processes without a lock: [`temporary_for`] puts the
/// writer's pid in the name, and the name exists for exactly the span between
/// that writer staging its bytes and disposing of them. A caller that finds
/// none knows that every rename still to come will be decided by a
/// compare-and-swap against what the file holds *now* — see
/// [`sidecar::publish`], which is the one caller and the reason this is here
/// rather than a duration.
///
/// A name that cannot be read as one of ours is skipped rather than counted:
/// the directory belongs to the user as much as to us, and a stray dotfile
/// they left is not a publish in flight.
fn stages_in_flight(path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let prefix = format!(".{name}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            // `.<target>.<pid>.<counter>.tmp`, taken apart from the right
            // because the target's own name has dots in it.
            let Some(rest) = name.strip_prefix(&prefix) else {
                return false;
            };
            let Some(rest) = rest.strip_suffix(".tmp") else {
                return false;
            };
            let Some((pid, _counter)) = rest.rsplit_once('.') else {
                return false;
            };
            pid.parse::<u32>().is_ok_and(process_is_alive)
        })
        .map(|entry| entry.path())
        .collect()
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
struct Tip {
    commit: String,
    tree: String,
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
fn branch_tip(store: &Path) -> Option<Tip> {
    let read = git::run(store, &["rev-parse", "HEAD", "HEAD^{tree}"]);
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
fn branch_blobs<'a>(
    store: &Path,
    revision: &str,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> BTreeMap<PathBuf, String> {
    let specs: Vec<&str> = paths.filter_map(|path| git::arg(path).ok()).collect();
    if specs.is_empty() {
        return BTreeMap::new();
    }
    let mut args = vec!["ls-tree", "-z", revision, "--"];
    args.extend(specs);
    let read = git::run(store, &args);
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
fn branch_content(store: &Path, revision: &str, relative: &Path) -> Option<String> {
    let spec = git::arg(relative).ok()?;
    let read = git::run(store, &["cat-file", "blob", &format!("{revision}:{spec}")]);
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
        git::output_with_index(store, at, &["read-tree", &tip.commit]).map_err(Trouble::Build)?;
    }
    if !published.writes.is_empty() {
        let mut args = vec!["update-index".to_string(), "--add".to_string()];
        for (relative, blob) in &published.writes {
            let name = git::arg(relative).map_err(Trouble::Build)?;
            args.push("--cacheinfo".to_string());
            args.push(format!("{PLAN_FILE_MODE},{blob},{name}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git::output_with_index(store, at, &args).map_err(Trouble::Build)?;
    }
    if !published.deletes.is_empty() {
        let mut args = vec!["update-index", "--force-remove", "--"];
        let names = pathspec(&published.deletes).map_err(Trouble::Build)?;
        args.extend(names);
        git::output_with_index(store, at, &args).map_err(Trouble::Build)?;
    }

    let tree = git::output_with_index(store, at, &["write-tree"]).map_err(Trouble::Build)?;
    if tip.is_some_and(|tip| tip.tree == tree) {
        return Ok(Recorded::Nothing);
    }

    let subject = commit_subject();
    let body = commit_body();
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
    let made = match git::output(store, &args) {
        Ok(made) => made,
        Err(refused) if signer.enabled() => {
            eprintln!("{}", crate::node::Signer::fallback_note(&refused));
            let mut plain = vec!["commit-tree", tree.as_str()];
            if let Some(tip) = tip {
                plain.push("-p");
                plain.push(tip.commit.as_str());
            }
            plain.extend(["-m", subject.as_str(), "-m", body.as_str()]);
            git::output(store, &plain).map_err(Trouble::Build)?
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
    git::output(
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
fn commit(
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
    let touched: Vec<&PathBuf> = published.paths().collect();
    let Ok(names) = touched
        .iter()
        .map(|path| git::arg(path))
        .collect::<Result<Vec<&str>, String>>()
    else {
        return;
    };
    if names.is_empty() {
        return;
    }
    let mut args = vec!["reset", "--quiet", "--"];
    args.extend(names);

    let mut last = String::new();
    for attempt in 1..=INDEX_ADOPTION_ATTEMPTS {
        match git::output(store, &args) {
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
    paths.iter().map(|path| git::arg(path)).collect()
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
fn reconcile(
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
fn commit_subject() -> String {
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
fn subject_of(argv: impl IntoIterator<Item = String>) -> String {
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
fn body_of(argv: impl IntoIterator<Item = String>) -> String {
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

// --- Completion dates ---

/// Decide which entities belong in the archive, and under which month.
///
/// Only placement is decided here; [`schema::render`] does the placing. The
/// split is what lets the date policy be read on its own — and the date policy
/// is the part with an opinion in it.
fn completion_dates(store: &Path, db: &Database, state: &StoreState) -> schema::CompletedAt {
    let mut dates = schema::CompletedAt::default();
    let mut resolver = Dates::new(store, db.effective_default_branch());

    // Sorted, so that the one trunk scan — if it happens at all — is provoked
    // by the same feature every time and a failed run is reproducible.
    let features: BTreeMap<&String, &Feature> = db.features.iter().collect();
    for (id, feature) in features {
        if !feature.status.is_done() {
            continue;
        }
        // A record whose body was never read is not projected, so it has no
        // path to place and needs no date — and a stub is the one thing that
        // could not supply an honest one, carrying the *month* its path names
        // rather than the instant its file records.
        if state.dormant.features.contains_key(id) {
            continue;
        }
        dates
            .features
            .insert(id.clone(), resolver.resolve(id, feature, state));
    }

    // Said once, after the loop, and only about features that were merged: a
    // date nothing could establish is a date this save is about to invent, and
    // the archived file it writes pins it forever. A silent guess is the one
    // outcome a migration must not have.
    if !resolver.guessed.is_empty() {
        eprintln!(
            "No merge date could be found for {}, so {} being filed under a fallback \
             date — and an archived file keeps the date it was filed under, so this \
             is the date {} will have from now on. Merge dates live in the code \
             repository; run this from inside it, or point --db at the store beside \
             it, if these should be filed under the month they actually shipped in.",
            resolver.guessed.join(", "),
            if resolver.guessed.len() == 1 {
                "it is"
            } else {
                "they are"
            },
            if resolver.guessed.len() == 1 {
                "it"
            } else {
                "they"
            },
        );
    }

    let ids: Vec<&String> = db.groups.keys().collect();
    for id in ids {
        if state.dormant.groups.contains_key(id) {
            continue;
        }
        if let Some(at) = group_completion(db, state, id, &dates) {
            dates.groups.insert(id.clone(), at);
        }
    }
    dates
}

/// When a group finished, or `None` while it has not.
///
/// A group is complete when its own `CompletionRule` says so **and** every
/// feature beneath it is already archived, and it carries the latest of their
/// dates. Both halves are derived from content rather than recorded, which is
/// what makes the move reversible: add a new feature to a "finished" group and
/// the group file comes back out of the archive, which is the honest answer
/// rather than a one-way door.
///
/// A group with no features beneath it at all is never archived. `all children
/// done` is vacuously true of an empty group, and a group created a minute ago
/// filing itself under last month's archive is nobody's idea of correct.
fn group_completion(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    dates: &schema::CompletedAt,
) -> Option<u64> {
    if !dag::group_complete(&db.features, &db.groups, group_id) {
        return None;
    }
    let group = db.groups.get(group_id)?;
    let mut beneath = Beneath::default();
    descendant_features(db, state, group_id, &mut BTreeSet::new(), &mut beneath);
    if beneath.is_empty() {
        return None;
    }
    // A group already in the archive keeps the date it was filed under, for
    // the same reason a feature does: re-deriving it every save would walk the
    // file between months whenever one of its children's dates was itself
    // re-derived. It leaves the archive by ceasing to be complete, which is
    // decided above, and not by being re-dated.
    if let Some(at) = group.archived_at {
        return Some(at);
    }
    let mut latest = beneath.sealed.into_iter().max().unwrap_or(0);
    for feature_id in beneath.features {
        // A child that is not in the archive is a child that is not done, and
        // the group cannot be filed under a date that has not happened. A
        // child that *is* archived but whose body was never read answers with
        // the month from its path, which is the resolution this group's own
        // path has anyway.
        let at = dates
            .features
            .get(&feature_id)
            .copied()
            .or_else(|| db.features.get(&feature_id).and_then(|f| f.archived_at))?;
        latest = latest.max(at);
    }
    Some(latest)
}

/// What lies beneath a group, as far as this load can see it.
#[derive(Default)]
struct Beneath {
    /// The features reachable from it, however deeply nested.
    features: BTreeSet<String>,
    /// The dates of the archived sub-groups whose own contents were never
    /// read. Their features are beneath this group too, but their ids are on
    /// disk rather than in memory, and their group's month is the only thing
    /// the walk can learn about them without opening the archive.
    sealed: Vec<u64>,
}

impl Beneath {
    fn is_empty(&self) -> bool {
        self.features.is_empty() && self.sealed.is_empty()
    }
}

/// Every feature reachable from `group_id`, however deeply nested, plus the
/// dates of the archived sub-groups this load did not read.
///
/// The second half is what keeps a *nested* group archivable. An archived
/// sub-group is a stub with no children, so recursing into it finds nothing:
/// a parent whose every descendant sits behind one would come back empty, be
/// read as "a group with no features beneath it", and stay in the active tree
/// forever even though `dag::group_complete` says it is done. Contributing the
/// sub-group's own month instead is both non-empty and right — a parent is
/// filed under the month its last child finished in, and that child's month is
/// what the sub-group is filed under.
///
/// `seen` is not defensive tidiness: `add_child_group` deliberately does not
/// reject a containment cycle (validation reports one, mutation never
/// refuses), so a cycle is a shape this walk can actually be handed.
fn descendant_features(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Beneath,
) {
    if !seen.insert(group_id.to_string()) {
        return;
    }
    let Some(group) = db.groups.get(group_id) else {
        return;
    };
    for child in &group.children {
        match child {
            GroupChild::Feature(id) => {
                out.features.insert(id.clone());
            }
            GroupChild::Group(id) if state.dormant.groups.contains_key(id) => {
                if let Some(at) = db.groups.get(id).and_then(|g| g.archived_at) {
                    out.sealed.push(at);
                }
            }
            GroupChild::Group(id) => descendant_features(db, state, id, seen, out),
        }
    }
}

/// The completion-date policy, and the cache that keeps it cheap.
///
/// Five sources in descending order of how much they actually know:
///
/// 1. the date the last successful save in this process filed the entity
///    under, and
/// 2. the date the record itself carries — read off its archived file, or
///    brought in by an import. Both say the same thing: **an archived file's
///    date never moves**, or the file would migrate between months on every
///    save and the archive would stop being a record. They are two rungs
///    rather than one because they cover different gaps: the second is what a
///    record that has been read remembers, and the first is what a record
///    archived a moment ago by this same process has not had a chance to be
///    told yet;
/// 3. the merge commit's own date, when the feature carries one;
/// 4. one scan of trunk for the `merge: <id>` subject `merge-feature` writes.
///    Only 4 of this repository's 18 merged features carry a `merge_commit`,
///    but all 18 have that subject on trunk, so this is the source that makes
///    a migration land in the right months rather than all in one;
/// 5. the plan repository's own HEAD date, then the clock.
///
/// The scan runs **at most once per save, and only if something needs it**:
/// zero times in the steady state where nothing newly completed, once for all
/// of them at migration.
struct Dates<'a> {
    store: &'a Path,
    trunk: String,
    /// The `merge: <id>` subjects found on trunk. `None` until the first
    /// feature that needs it forces the scan.
    scanned: Option<BTreeMap<String, u64>>,
    /// The plan repository's HEAD date. The outer `Option` is "not looked up
    /// yet"; the inner is "looked up, and there was none".
    head: Option<Option<u64>>,
    now: u64,
    /// The code repository both git-backed sources are asked. The outer
    /// `Option` is "not worked out yet"; the inner is "worked out, and there
    /// is no code repository to ask". See [`code_repo_for`].
    code_repo: Option<Option<PathBuf>>,
    /// Features that were merged and whose merge date nothing could establish,
    /// so that a run which guessed says so instead of filing them silently.
    guessed: Vec<String>,
}

impl<'a> Dates<'a> {
    fn new(store: &'a Path, trunk: &str) -> Self {
        Dates {
            store,
            trunk: trunk.to_string(),
            scanned: None,
            head: None,
            now: now_secs(),
            code_repo: None,
            guessed: Vec::new(),
        }
    }

    fn resolve(&mut self, id: &str, feature: &Feature, state: &StoreState) -> u64 {
        if let Some(at) = state.completed.features.get(id) {
            return *at;
        }
        if let Some(at) = feature.archived_at {
            return at;
        }
        if let Some(repo) = self.code_repo() {
            if let Some(sha) = &feature.merge_commit {
                if let Some(at) = commit_date(&repo, sha) {
                    return at;
                }
            }
            if let Some(at) = self.trunk_scan().get(id).copied() {
                return at;
            }
        }
        // Nothing that *knows* answered. A merged feature has a real merge
        // date somewhere and we did not find it, so the value about to be
        // written is a guess — and rungs 1 and 2 above will pin it forever
        // from the next save on. Say so. A `wontfix` feature is not in that
        // position: there was never a merge, so a fallback date is the only
        // honest answer there is and announcing it would be noise.
        if feature.status == crate::model::FeatureStatus::Merged {
            self.guessed.push(id.to_string());
        }
        if let Some(at) = self.plan_head() {
            return at;
        }
        self.now
    }

    /// The code repository, worked out once and only when something actually
    /// needs a date out of it.
    fn code_repo(&mut self) -> Option<PathBuf> {
        let store = self.store;
        self.code_repo
            .get_or_insert_with(|| code_repo_for(store))
            .clone()
    }

    fn trunk_scan(&mut self) -> &BTreeMap<String, u64> {
        let repo = self.code_repo().unwrap_or_else(|| PathBuf::from("."));
        self.scanned.get_or_insert_with(|| {
            let mut found = BTreeMap::new();
            let result = git::run(&repo, &["log", "--format=%ct %s", &self.trunk, "--"]);
            if !result.ok {
                // No trunk, no repository, a shallow clone: all of them mean
                // "this source has nothing to say", and the next one answers.
                return found;
            }
            for line in result.stdout.lines() {
                let Some((seconds, subject)) = line.split_once(' ') else {
                    continue;
                };
                let Some(id) = subject.trim().strip_prefix("merge: ") else {
                    continue;
                };
                let Ok(at) = seconds.parse::<u64>() else {
                    continue;
                };
                // git logs newest first, so the first sighting of an id is the
                // most recent merge of it, which is the one that landed.
                found.entry(id.trim().to_string()).or_insert(at);
            }
            found
        })
    }

    fn plan_head(&mut self) -> Option<u64> {
        *self
            .head
            .get_or_insert_with(|| commit_date(self.store, "HEAD"))
    }
}

/// The code repository whose history explains this store's completion dates,
/// or `None` when there is not one to consult.
///
/// Both git-backed date sources — the merge commit a feature carries, and the
/// scan of trunk for the `merge: <id>` subject `merge-feature` writes — are
/// questions about the *code* repository, and this used to answer them with
/// `std::env::current_dir()`. That is right only when forgectl happens to be
/// run from inside the code repo, and `--db` exists precisely so it need not
/// be: the supervisor spawn, a cron run, a CI run and every `--db` hand-off
/// can stand anywhere. Run from an empty directory, both sources fail, and
/// every feature being archived for the first time collapses onto the plan
/// repo's own HEAD date — one fabricated timestamp shared by all of them,
/// indistinguishable in the file and in the `archive/<YYYY>/<MM>` path from a
/// real completion date, and pinned permanently the moment it is written,
/// because the next save reads the date back out of the archived file. A
/// migration of eighteen merged features run from the wrong directory files
/// all eighteen under the wrong month and cannot be repaired by re-running it
/// from the right one.
///
/// So the store is asked first, because the store knows: `<store>` is
/// `<repo>.plan` by [`paths::sibling_plan_path`], and that formula inverts.
/// Both spellings the formula collapses are tried, since `proj` and
/// `proj.git` both yield `proj.plan`.
///
/// The current directory is the fallback rather than the rule, and it is kept
/// because it is the only thing that can answer for a store which is *not* a
/// sibling of anything — `forgectl --db /tmp/scratch.plan import ledger.json` run
/// from inside the code repo, which is exactly how a migration is rehearsed.
/// Its answer is a guess about which repository the caller meant, so it comes
/// second; the sibling is a derivation.
///
/// `None` when neither is a git repository, and the callers treat that as "no
/// git-backed source has anything to say" rather than running `git log` in a
/// directory that is not a repository at all.
fn code_repo_for(store: &Path) -> Option<PathBuf> {
    if let Some(name) = store.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = name.strip_suffix(".plan").filter(|s| !s.is_empty()) {
            let parent = store.parent().unwrap_or(Path::new(""));
            for candidate in [parent.join(stem), parent.join(format!("{stem}.git"))] {
                if is_git_repo(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let cwd = std::env::current_dir().ok()?;
    is_git_repo(&cwd).then_some(cwd)
}

/// Whether `dir` exists and git will talk about it.
///
/// The `is_dir` is not redundant: `git -C <missing>` fails with a message
/// about the directory rather than about the repository, and spawning a
/// process to learn what `stat` already knows is a subprocess per candidate on
/// a path that runs during a migration of every archived feature at once.
fn is_git_repo(dir: &Path) -> bool {
    dir.is_dir() && git::run(dir, &["rev-parse", "--git-dir"]).ok
}

/// The committer date of one revision, or `None` if git cannot resolve it.
fn commit_date(dir: &Path, revision: &str) -> Option<u64> {
    let result = git::run(dir, &["log", "-1", "--format=%ct", revision, "--"]);
    if !result.ok {
        return None;
    }
    result.stdout.trim().parse().ok()
}

/// Process-global state the tests in this module have to take turns with.
///
/// Several of them change the current directory (path resolution asks git
/// "where am I") or set `GIT_CONFIG_GLOBAL` (the bootstrap has to be shown
/// beating a hostile global config). Both are per-process, not per-thread, so
/// two of these running at once would read each other's setup — and the
/// symptom would be a commit failing to sign in an unrelated test.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    static PROCESS_ENV: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_process_env() -> MutexGuard<'static, ()> {
        PROCESS_ENV.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A scratch directory name no other *process* can be using.
    ///
    /// These fixtures live under the system temp directory at fixed names, and
    /// every one of them starts by deleting its root. That is fine within one
    /// test binary, where the names are unique — and it is not fine at all
    /// across two, which is the ordinary case here: this repository is worked
    /// on in several worktrees at once, and two agents running the same gate
    /// deleted each other's fixtures mid-save. The symptom was a handful of
    /// `plan::tests::*` failing differently on every run, all of them passing
    /// in isolation, none of them caused by the change under test. Reproduced
    /// deterministically by running two copies of the test binary at once.
    pub(crate) fn scratch_name(name: &str) -> String {
        format!("{}-{}", name, std::process::id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
    use crate::plan::test_support::{lock_process_env, scratch_name};

    /// Restores `GIT_CONFIG_GLOBAL` on the way out, so a panicking test cannot
    /// leave every later git subprocess in the run reading a fixture.
    struct GlobalConfig(Option<std::ffi::OsString>);

    impl GlobalConfig {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("GIT_CONFIG_GLOBAL");
            std::env::set_var("GIT_CONFIG_GLOBAL", path);
            GlobalConfig(previous)
        }
    }

    impl Drop for GlobalConfig {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => std::env::set_var("GIT_CONFIG_GLOBAL", previous),
                None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
            }
        }
    }

    /// The whole bootstrap, run against a global config that would break it if
    /// any of it were left to inherit.
    ///
    /// `commit.gpgsign = true` in the global is not a hypothetical: it is the
    /// standard setup on a machine that signs commits, and under it every
    /// mutation in a headless agent run fails at the commit with no key to
    /// sign with. The local `false` has to win, and `--local` is what proves it
    /// is written in the store rather than merely observed through the global.
    #[test]
    fn bootstrap_creates_a_plan_repo_that_a_hostile_global_cannot_break() {
        let _guard = lock_process_env();
        let root = std::env::temp_dir().join(scratch_name("forgectl-plan-bootstrap-test"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let global = root.join("gitconfig-fixture");
        std::fs::write(&global, "[commit]\n\tgpgsign = true\n").unwrap();
        let _restore = GlobalConfig::set(&global);

        let store = root.join("proj.plan");
        bootstrap(&store).expect("bootstrap failed");
        let bare = paths::bare_dir(&store);

        assert_eq!(
            git::output(&bare, &["config", "--get", "core.bare"]).unwrap(),
            "true",
            "{} is not a bare repository",
            bare.display()
        );
        assert!(
            store.join(".git").is_file(),
            "the checkout's .git must be the linked-worktree *file*, not a directory"
        );
        let log = git::output(&bare, &["log", "--oneline", PLAN_REF]).unwrap();
        assert_eq!(
            log.lines().count(),
            1,
            "expected exactly one bootstrap commit, got:\n{log}"
        );
        assert!(log.contains(BOOTSTRAP_SUBJECT), "unexpected subject: {log}");
        git::output(&store, &["rev-parse", "HEAD"]).expect("the checkout has no HEAD to resolve");
        assert_eq!(
            git::output(&store, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            PLAN_BRANCH,
            "the checkout must be on the plan branch, not main"
        );
        assert_eq!(
            git::output(&bare, &["config", "--local", "--get", "commit.gpgsign"]).unwrap(),
            "false",
            "signing must be disabled in the store's own config"
        );
        assert_eq!(
            git::output(&bare, &["config", "--local", "--get", "core.whitespace"]).unwrap(),
            "-blank-at-eol"
        );
        assert!(
            !is_managed(&store),
            "a bootstrapped store holds no plan.yaml until the save that triggered it writes one"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// With no identity anywhere, git refuses to build a commit at all — so
    /// the conditional `user.name`/`user.email` is what makes a bootstrap work
    /// on a fresh machine, and it must not overwrite a human's own identity
    /// when there is one to inherit.
    #[test]
    fn bootstrap_supplies_an_identity_only_when_git_has_none() {
        let _guard = lock_process_env();
        let root = std::env::temp_dir().join(scratch_name("forgectl-plan-bootstrap-identity-test"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let empty = root.join("gitconfig-empty");
        std::fs::write(&empty, "").unwrap();
        let bare = {
            let _restore = GlobalConfig::set(&empty);
            let store = root.join("bare-identity.plan");
            bootstrap(&store).expect("bootstrap with no global identity failed");
            paths::bare_dir(&store)
        };
        assert_eq!(
            git::output(&bare, &["config", "--local", "--get", "user.email"]).unwrap(),
            "forgectl@localhost"
        );

        let mine = root.join("gitconfig-mine");
        std::fs::write(
            &mine,
            "[user]\n\tname = A Human\n\temail = human@example.com\n",
        )
        .unwrap();
        let bare = {
            let _restore = GlobalConfig::set(&mine);
            let store = root.join("human-identity.plan");
            bootstrap(&store).expect("bootstrap with a global identity failed");
            paths::bare_dir(&store)
        };
        assert!(
            git::run(&bare, &["config", "--local", "--get", "user.email"])
                .stdout
                .trim()
                .is_empty(),
            "an inherited identity must be left alone"
        );
        assert_eq!(
            git::output(&bare, &["log", "-1", "--format=%ae", PLAN_REF]).unwrap(),
            "human@example.com",
            "the bootstrap commit should be authored by the human's own identity"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- Load ---

    /// The project settings every fixture store carries. `trunk` rather than
    /// `main` so that a `plan.yaml` that was actually read is distinguishable
    /// from one that was not.
    const PLAN_YAML: &str = "format_version: 1\n\
                             ci_command: 'cargo test --workspace'\n\
                             default_branch: 'trunk'\n";

    /// A scratch store under the system temp directory, emptied first.
    ///
    /// No git repository anywhere in these: `load` runs no subprocesses, and a
    /// fixture that needed one would be quietly disproving that.
    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(scratch_name(&format!("forgectl-plan-load-{}", name)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn put(store: &Path, relative: &str, text: &str) {
        let path = store.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }

    /// A complete feature file at the current format version, with `extra`
    /// appended so a test can vary exactly one thing about it.
    ///
    /// Written out by hand rather than rendered, because what these tests are
    /// about is reading files somebody else wrote — a fixture produced by our
    /// own writer could only ever prove the writer and the reader agree.
    fn feature_file(id: &str, extra: &str) -> String {
        format!(
            "format_version: 1\n\
             id: '{id}'\n\
             problem: 'the problem with {id}'\n\
             branch_name: 'feature/{id}'\n\
             kind: 'feature'\n\
             risk: 5\n\
             spec_quality: null\n\
             adhoc: false\n\
             bumped_now: false\n\
             parallel_safe: false\n\
             parallel_group: null\n\
             dependencies: []\n\
             acceptance_criteria:\n\
             - 'it works'\n\
             test_plan:\n\
             - 'a test'\n\
             agent_handoff: 'start here'\n\
             expected_touchpoints: []\n\
             test_surfaces: []\n\
             {extra}"
        )
    }

    fn group_file(id: &str) -> String {
        format!(
            "format_version: 1\n\
             id: '{id}'\n\
             name: 'Group {id}'\n\
             goal: 'the goal of {id}'\n\
             children: []\n\
             depends_on: []\n\
             completion:\n\
             \x20 rule: 'all'\n\
             parallelizable: true\n\
             serialization_reason: null\n\
             parallel_groups: []\n\
             scout_feature_id: null\n"
        )
    }

    /// The heir of `persistence_load_missing_file`, and its meaning is
    /// unchanged: a store that is not there is an empty plan, not an error.
    ///
    /// The second half is new and matters more than the first. `forgectl
    /// tree-status` runs from the Stop hook in every repository on the
    /// machine, forge-managed or not; if reading a plan created one, every one
    /// of those repositories would grow a plan store just by being worked in.
    #[test]
    fn loading_a_missing_store_yields_an_empty_database() {
        let root = scratch("missing");
        let store = root.join("never-created.plan");

        let db = Database::load(&store).expect("a missing store is not an error");
        assert!(db.features.is_empty());
        assert!(db.groups.is_empty());
        assert_eq!(db.ci_command, "");
        assert_eq!(db.effective_default_branch(), "main");
        assert!(
            !store.exists(),
            "a read must never bring a store into existence"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Criteria 2 and 3 together: a completed feature lives under
    /// `archive/<YYYY>/<MM>/`, and the map every DAG algorithm and every
    /// `show-feature` looks in is one flat map that does not know the
    /// difference.
    ///
    /// It is one map, and the two halves of it are not read the same way. The
    /// archived id is there from the moment the store loads — that is what
    /// keeps `feature_deps_closed` answering and `show-feature` resolving —
    /// but its *body* is not, because a load reads the archive's directory
    /// names and stops. `thaw` is the second half, and this test is the seam
    /// between them: the id, the month and the done-ness before any file is
    /// opened, and the record itself when something asks for it.
    ///
    /// The status assertion is the other half of the archive decision. Nothing
    /// in the file says `status:`; `Merged` comes back out of the directory the
    /// file sits in plus its `outcome` key, which is what makes the derived
    /// cache genuinely disposable — delete it and you lose branch freshness,
    /// never what shipped.
    #[test]
    fn an_archived_feature_resolves_by_id_like_an_active_one() {
        let store = scratch("archived");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/active.yaml", &feature_file("active", ""));
        put(
            &store,
            "archive/2026/08/features/shipped.yaml",
            &feature_file("shipped", "outcome: 'merged'\ncompleted_at: 1755820800\n"),
        );

        let mut db = Database::load(&store).expect("the store must load");

        assert_eq!(db.features.len(), 2, "both trees are one map");
        let shipped = db
            .features
            .get("shipped")
            .expect("an archived feature must resolve by id like any other");
        assert!(
            shipped.status.is_done(),
            "a file in the archive is proof of done-ness on its own"
        );
        assert_eq!(
            shipped.archived_at,
            Some(schema::month_start(2026, 8)),
            "and the month it is filed under comes off the path, not out of the file"
        );
        assert_eq!(
            db.features["active"].status,
            FeatureStatus::Specced,
            "an active file carries no outcome, so its status is derived like any other"
        );

        db.thaw_feature("shipped")
            .expect("the archived file must be readable on demand");
        let shipped = &db.features["shipped"];
        assert_eq!(shipped.status, FeatureStatus::Merged);
        assert_eq!(shipped.problem, "the problem with shipped");
        assert_eq!(shipped.branch_name, "feature/shipped");
        assert_eq!(
            shipped.archived_at,
            Some(1755820800),
            "and now it carries the instant the file records, not just the month"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Wontfix is a human's decision and no fact about git may overturn it.
    ///
    /// This fixture is the shape that would: acceptance criteria written, no
    /// branch pushed, no claim — everything `recompute_status` needs to call it
    /// `Specced`. It stays `Wontfix` because the outcome arrives before the
    /// recompute and the recompute short-circuits on it.
    #[test]
    fn a_wontfix_feature_is_not_overturned_by_the_recompute() {
        let store = scratch("wontfix");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "archive/2025/11/features/dropped.yaml",
            &feature_file("dropped", "outcome: 'wontfix'\ncompleted_at: 1762000000\n"),
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.thaw_feature("dropped")
            .expect("the archived file must be readable on demand");
        assert_eq!(db.features["dropped"].status, FeatureStatus::Wontfix);

        let _ = std::fs::remove_dir_all(&store);
    }

    /// The ancestor rung, exercised rather than imagined.
    ///
    /// A v0 file is one with no `format_version` key at all — which is what
    /// every file written before the key existed looks like. This one is also
    /// missing `kind`, and comes back with the value every feature written
    /// before that key existed had.
    #[test]
    fn a_v0_file_upgrades_forward_with_its_missing_key_defaulted() {
        let store = scratch("v0");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/ancestor.yaml",
            "id: 'ancestor'\n\
             problem: 'written before the version key existed'\n\
             branch_name: 'feature/ancestor'\n\
             risk: 3\n\
             acceptance_criteria:\n\
             - 'it still loads'\n",
        );

        let (db, state) = load(&store).expect("an ancestor must upgrade forward, not refuse");
        let feature = &db.features["ancestor"];
        assert_eq!(feature.kind, FeatureKind::Feature, "the pre-key default");
        assert_eq!(feature.risk, 3);
        assert_eq!(feature.problem, "written before the version key existed");
        assert_eq!(state.upgraded, 1);
        assert!(
            state.poison.is_none(),
            "an old file is not a poisoned store"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Criterion 7, and the exact inversion of what the old binary header did:
    /// a file from a newer forgectl **loads**.
    ///
    /// The old store refused the whole database on a version it did not
    /// recognise, which is how a forgectl built one commit behind locked its
    /// owner out of their own plan. Here the newest reader this build has reads
    /// what it understands, ignores the two keys it has never heard of, and the
    /// store is marked unwritable instead of unreadable — the file keeps the
    /// right to its contents and loses only the right to be rewritten.
    #[test]
    fn a_newer_format_version_loads_with_its_unknown_keys_ignored() {
        let store = scratch("newer");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/futuristic.yaml",
            &feature_file("futuristic", "blast_radius: 3\nowner: 'a later forgectl'\n")
                .replace("format_version: 1", "format_version: 99"),
        );

        let (db, state) = load(&store).expect("a newer file must load, never refuse");
        let feature = &db.features["futuristic"];
        assert_eq!(feature.problem, "the problem with futuristic");
        assert_eq!(feature.risk, 5);
        assert_eq!(feature.acceptance_criteria, vec!["it works".to_string()]);

        let poison = state
            .poison
            .expect("a newer file must make the store unwritable");
        assert!(poison.contains("futuristic.yaml"), "got: {poison}");
        assert!(poison.contains("99"), "got: {poison}");

        let _ = std::fs::remove_dir_all(&store);
    }

    /// One file from the future must not take the plan down with it, even when
    /// what is wrong with it is its *syntax*.
    ///
    /// The reader's options are stricter than YAML on purpose — merge keys,
    /// duplicate keys, YAML 1.1 booleans and unbounded aliases are all refused
    /// — and a v2 writer is under no obligation to avoid any of them. The
    /// version probe used to run with those same options, so a newer file
    /// using one never got as far as being recognised as newer: the probe
    /// failed, a failed probe reads as corruption at our own version, and the
    /// load refused the whole store. `forgectl list-features` printed a caret
    /// diagram and "Refusing to continue", the untouched feature beside it was
    /// unreachable, and the only way back was to hand-edit the store.
    #[test]
    fn a_newer_file_with_syntax_this_reader_refuses_does_not_refuse_the_plan() {
        let store = scratch("newer-bad-syntax");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/untouched.yaml",
            &feature_file("untouched", ""),
        );
        // Plain YAML — an anchor and a merge key — that a v2 writer could
        // legitimately emit and this build's reader rejects by policy.
        put(
            &store,
            "features/futuristic.yaml",
            "format_version: 2\nid: 'futuristic'\ndefaults: &d\n  a: 'x'\nextra:\n  <<: *d\n",
        );

        let (db, state) = load(&store).expect("one future file must not refuse the plan");
        assert!(
            db.features.contains_key("untouched"),
            "the feature that has nothing to do with it must still load"
        );
        assert!(
            !db.features.contains_key("futuristic"),
            "a file this reader cannot make sense of is skipped, not guessed at"
        );
        let poison = state
            .poison
            .expect("and the store must be unwritable while it is there");
        assert!(poison.contains("futuristic.yaml"), "got: {poison}");

        let _ = std::fs::remove_dir_all(&store);
    }

    /// A file this build claims to write and cannot read is damage, and damage
    /// refuses the whole load rather than producing most of a plan.
    ///
    /// That distinction is the whole safety property: src/lib.rs exits 1 on a
    /// load error, and it does so because a half-read plan handed to a save
    /// writes back the half it has and deletes the half it does not.
    ///
    /// The parser's diagnostic is passed through untouched — the caret diagram
    /// with the line, the column and the offending text is the only part of
    /// the message that tells a human what to fix.
    #[test]
    fn a_corrupt_file_at_our_own_version_refuses_the_whole_load() {
        let store = scratch("corrupt");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/fine.yaml", &feature_file("fine", ""));
        put(
            &store,
            "features/broken.yaml",
            "format_version: 1\nid: 'broken'\nrisk: [1, 2\n",
        );

        let err = load(&store).expect_err("damage must refuse the load");
        assert!(
            err.contains("features/broken.yaml"),
            "the message must name the file: {err}"
        );
        assert!(
            err.contains("-->") && err.contains('^'),
            "the parser's caret diagram must survive verbatim: {err}"
        );
        assert!(
            Database::load(&store).is_err(),
            "and it must refuse through Database::load too, never a partial plan"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Groups take the same path as features, and a store with a `plan.yaml`
    /// is where the project settings come back from.
    #[test]
    fn groups_and_project_settings_load_alongside_the_features() {
        let store = scratch("groups");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "groups/e2-storage.yaml", &group_file("e2-storage"));
        put(
            &store,
            "archive/2026/08/groups/e1-core.yaml",
            &group_file("e1-core").replace(
                "scout_feature_id: null\n",
                "scout_feature_id: null\noutcome: 'merged'\ncompleted_at: 1755820800\n",
            ),
        );

        let mut db = Database::load(&store).expect("the store must load");
        assert_eq!(db.ci_command, "cargo test --workspace");
        assert_eq!(db.default_branch, "trunk");
        assert_eq!(db.groups.len(), 2, "both trees are one map for groups too");
        db.thaw_group("e1-core")
            .expect("the archived group must be readable on demand");
        assert_eq!(db.groups["e1-core"].goal, "the goal of e1-core");

        let _ = std::fs::remove_dir_all(&store);
    }

    /// A `git mv` that renames the file without renaming the entity inside it
    /// would otherwise resurrect the feature under a new id and orphan every
    /// `dependencies` entry pointing at the old one. The redundant `id` key is
    /// what catches it, and the file's *name* is what it is checked against.
    #[test]
    fn a_body_id_that_disagrees_with_the_file_name_refuses_the_load() {
        let store = scratch("renamed");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/new-name.yaml",
            &feature_file("old-name", ""),
        );

        let err = load(&store).expect_err("a renamed file must not load quietly");
        assert!(err.contains("new-name.yaml"), "got: {err}");
        assert!(err.contains("old-name"), "got: {err}");

        let _ = std::fs::remove_dir_all(&store);
    }

    /// **Criterion 4, stated as sharply as a test can state it: the load does
    /// not open a single file under `archive/`.**
    ///
    /// The archived feature's file is not YAML at all. If anything in the load
    /// path ever parses the archive again — an index rebuilt from bodies, a
    /// completion date read back out of a file, a `thaw_all` that crept into
    /// `Database::load` — this test stops compiling a plan out of it and says
    /// so. Nothing else could catch that regression, because a *correct*
    /// archived file makes reading it and not reading it indistinguishable.
    ///
    /// What the load is still expected to know about that feature is
    /// everything the DAG asks of it: that the id exists, that it is done, and
    /// which month it is filed under. All three come out of the path.
    #[test]
    fn the_load_does_not_open_a_single_archived_file() {
        let store = scratch("unread-archive");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        put(
            &store,
            "archive/2026/03/features/shipped.yaml",
            "!!! this is not yaml, and nothing may parse it\n",
        );

        let mut db = Database::load(&store).expect("an unreadable archive is still a plan");

        assert!(
            db.features["shipped"].status.is_done(),
            "presence under archive/ is the whole proof of done-ness"
        );
        assert_eq!(
            db.features["shipped"].archived_at,
            Some(schema::month_start(2026, 3)),
            "and the month comes off the path"
        );
        assert_eq!(
            db.features["open"].problem, "the problem with open",
            "the active half is read in full, as it always was"
        );

        // The one command that genuinely needs the body is the one command
        // that fails, and it fails by name rather than by handing back the
        // stub as though it were the record.
        let err = db
            .thaw_feature("shipped")
            .expect_err("a body that cannot be parsed cannot be produced");
        assert!(
            err.contains("archive/2026/03/features/shipped.yaml"),
            "got: {err}"
        );
        assert!(
            err.contains("the rest of the plan loaded"),
            "the message must not claim the plan failed to load, because it did not: {err}"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// An active feature whose dependency is archived is still ready.
    ///
    /// This is the failure mode that makes "just drop archived records from
    /// the map" wrong, and it is total rather than partial: `feature_deps_closed`
    /// reads an id it cannot find as *not done*, so one archived dependency
    /// takes its dependant out of `select-next` permanently, and a plan whose
    /// first phase has shipped reports that there is nothing to work on.
    ///
    /// The archived file is deliberately unparseable, so that a pass can only
    /// come from the path. A test with a valid file there would still pass if
    /// the load quietly read the whole archive.
    #[test]
    fn an_archived_dependency_still_closes_an_active_features_deps() {
        let store = scratch("archived-dep");
        put(&store, "plan.yaml", PLAN_YAML);
        // `feature_file` writes `dependencies: []`, so the one edge this test
        // is about is patched into the fixture rather than parameterised into
        // the helper for a single caller.
        put(
            &store,
            "features/next.yaml",
            &feature_file("next", "").replace("dependencies: []", "dependencies:\n- 'shipped'"),
        );
        put(
            &store,
            "archive/2026/03/features/shipped.yaml",
            "!!! not yaml\n",
        );

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(
            db.features["next"].dependencies,
            vec!["shipped".to_string()]
        );
        assert!(
            db.feature_deps_closed("next"),
            "a dependency in the archive is a dependency that is done"
        );
        assert_eq!(
            db.select_next(None, 0).as_deref(),
            Some("next"),
            "and so the dependant is selectable"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// The group-shaped copy of the same stall, one level up.
    ///
    /// A group that has shipped is archived, and an active group naming it in
    /// `depends_on` must not be blocked by it. `group_blocked` asks
    /// `group_complete` of the dependency, and `group_complete` of a group
    /// that is not in the map at all answers `false` — so dropping archived
    /// groups blocks every phase that follows a finished one, forever.
    ///
    /// An archived group's stub has no children, which makes `group_complete`
    /// vacuously true of it. That is the right answer and not a lucky one: a
    /// group is only ever archived once every feature beneath it is done, so
    /// there is no open work for an empty child list to be hiding.
    #[test]
    fn an_archived_group_does_not_block_an_active_group_that_depends_on_it() {
        let store = scratch("archived-group-dep");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        put(
            &store,
            "groups/e2.yaml",
            &group_file("e2")
                .replace("children: []", "children:\n- kind: 'feature'\n  id: 'open'")
                .replace("depends_on: []", "depends_on:\n- 'e1'"),
        );
        put(&store, "archive/2026/03/groups/e1.yaml", "!!! not yaml\n");

        let db = Database::load(&store).expect("the store must load");
        assert!(
            db.group_complete("e1"),
            "a group in the archive is a group that finished"
        );
        assert!(
            db.group_blocked("e2").is_empty(),
            "so nothing that depends on it is blocked, got {:?}",
            db.group_blocked("e2")
        );
        assert_eq!(db.select_next(None, 0).as_deref(), Some("open"));

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Selection and the plan views read the active set, and only it.
    ///
    /// Two of them at once because they are two halves of one claim: the
    /// *answers* `select_next` and `ready_features` give never mention an
    /// archived feature, and the *records* behind those answers are the ones
    /// the load actually read. `ready_features` skipping `is_done()` is what
    /// makes the first true and was true before this feature; the stub is what
    /// makes the second true.
    #[test]
    fn select_next_and_the_ready_set_never_offer_an_archived_feature() {
        let store = scratch("active-only-selection");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        for id in ["one", "two", "three"] {
            put(
                &store,
                &format!("archive/2026/03/features/{id}.yaml"),
                &feature_file(id, "outcome: 'merged'\ncompleted_at: 1772000000\n"),
            );
        }

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(db.features.len(), 4, "all four ids resolve");
        assert_eq!(
            db.ready_features(),
            vec!["open".to_string()],
            "but only the open one is work"
        );
        assert_eq!(db.select_next(None, 0).as_deref(), Some("open"));

        let _ = std::fs::remove_dir_all(&store);
    }

    // --- Save ---

    /// A feature with every derived field at rest, so that a test which sets
    /// one is unambiguously the reason it is set.
    fn feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("the problem with {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Specced,
            acceptance_criteria: vec!["it works".to_string()],
            test_plan: vec!["a test".to_string()],
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 3,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            adhoc: false,
            bumped_now: false,
            spec_quality: None,
            branch_sha: None,
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            ci_output: None,
        }
    }

    /// A scratch root for a save test. Separate from [`scratch`] only in name:
    /// these stores are real git repositories, so the cleanup at the end of
    /// each test has a bare repo and a linked worktree to take with it.
    fn save_scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(scratch_name(&format!("forgectl-plan-save-{}", name)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn commits(store: &Path) -> usize {
        git::output(store, &["rev-list", "--count", "HEAD"])
            .expect("the plan repo must have a HEAD to count")
            .parse()
            .expect("rev-list --count prints a number")
    }

    fn porcelain(store: &Path) -> String {
        git::output(store, &["status", "--porcelain"]).expect("git status must work in a checkout")
    }

    /// A save must never leave a branch this repository's own trunk scan could
    /// match by accident, so tests that archive something and do not care
    /// about the date point the scan at a branch that cannot exist.
    const NO_TRUNK: &str = "no-such-trunk-in-a-test";

    /// Criterion 3, two-phase: a save on a node with no key produces an
    /// unsigned commit, and the *same* save on the same store with a node key
    /// configured produces one carrying an ssh signature.
    ///
    /// Both halves are asserted because only the pair distinguishes "the
    /// signing wiring worked" from "these commits were always signed by
    /// somebody's global git config" — the bare repo sets `commit.gpgsign
    /// false`, so a signature can only come from the `-S` this feature adds.
    /// The object header is read directly (`cat-file commit`) rather than
    /// through `%G?`, because `%G?` reports *verification*, and nothing here
    /// verifies anything: see `crate::node::SIGNING_IS_ATTRIBUTION`.
    #[test]
    fn a_plan_commit_is_signed_by_the_node_key_when_there_is_one() {
        let _guard = lock_process_env();
        let root = save_scratch("signed-by-the-node-key");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        let mut config = crate::config::Config::default();
        // Named explicitly rather than left at the default, which is relative
        // and would otherwise be resolved against whatever directory the test
        // binary happens to be standing in.
        config.node_key_path.value = root.join("absent.key");
        db.set_config(config.clone());

        db.add_feature(feature("auth"));
        db.save(&store).expect("the first save creates the store");
        let unsigned = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            !unsigned.contains("gpgsig"),
            "a node with no key must sign nothing:\n{unsigned}"
        );

        let key = root.join("node.key");
        let (identity, created) = crate::node::create(&key, "forgectl plan test").unwrap();
        assert_eq!(created, crate::node::Created::Generated);
        config.node_key_path.value = key;
        db.set_config(config);

        db.add_feature(feature("storage"));
        db.save(&store).expect("the second save commits");
        let signed = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            signed.contains("gpgsig"),
            "the node key must sign this node's plan commits:\n{signed}"
        );
        assert!(
            signed.contains("BEGIN SSH SIGNATURE"),
            "git's native ssh signing is what §7 asks for:\n{signed}"
        );
        assert!(
            identity.public_key.starts_with("ssh-ed25519 "),
            "and the key doing it is the node's own Ed25519 key: {}",
            identity.public_key
        );
        // Attribution is the criterion, so the signature has to name *this*
        // node's key. "A signature exists" would pass with any key on the
        // machine in `user.signingkey`, which is the whole thing §7 is for.
        assert!(
            crate::node::signature_carries_key(&signed, &identity.public_key).unwrap(),
            "the signature has to carry this node's key blob:\n{signed}"
        );
        let (stranger, _) =
            crate::node::create(&root.join("stranger.key"), "another node").unwrap();
        assert!(
            !crate::node::signature_carries_key(&signed, &stranger.public_key).unwrap(),
            "and not another node's, or the assertion above proves nothing:\n{signed}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other half of the same wiring: a node key git **cannot** sign with
    /// costs the attribution and not the save.
    ///
    /// `record_one_commit` asks for `-S`, git refuses, and the commit is
    /// rebuilt without it. Two-phase in the direction that matters here: the
    /// signer is asserted *on* first (the key file exists, which is all
    /// `Signer::for_config` tests), so a pass cannot come from a save that
    /// never tried to sign — and then the mutation is asserted to have landed
    /// anyway, unsigned. Delete that retry arm and this save returns `Err`.
    #[test]
    fn a_node_key_git_cannot_sign_with_still_saves_unsigned() {
        let _guard = lock_process_env();
        let root = save_scratch("unsignable-node-key");
        let store = root.join("proj.plan");

        let key = root.join("broken.key");
        std::fs::write(&key, "not a key\n").unwrap();

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        let mut config = crate::config::Config::default();
        config.node_key_path.value = key;
        db.set_config(config);
        assert!(
            crate::node::Signer::for_config(db.config()).enabled(),
            "the signer has to be on, or this test asks git to sign nothing"
        );

        db.add_feature(feature("auth"));
        db.save(&store)
            .expect("a key git cannot sign with must not fail the save");

        let recorded = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            !recorded.contains("gpgsig"),
            "the retry drops the signature rather than keeping a broken one:\n{recorded}"
        );
        let reloaded = Database::load(&store).expect("the store is readable");
        assert!(
            reloaded.features.contains_key("auth"),
            "the mutation has to have landed: signing is attribution, not a gate"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **The test this whole feature exists to keep green.**
    ///
    /// Every sync arm — `sync-branch`, `run-ci`, `sync-review`, `sync-all`,
    /// `sync-all-features`, `tick`, `auto-loop` — and both claim arms return
    /// `dirty = true` today and call `save`. If any of that reached a plan
    /// file, a single `sync-all-features` would rewrite and commit over
    /// 42 files a human may be mid-edit. Nothing in this test asserts that the
    /// arms behave; it asserts that they *cannot* misbehave, because the
    /// fields they write are not in the file types and so cannot appear in the
    /// projection a save diffs.
    ///
    /// The last third matters as much as the first: the derived values must
    /// still be there after a reload. Not committing them is only acceptable
    /// because they are durable somewhere else.
    #[test]
    fn a_sync_stages_nothing_and_commits_nothing() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("sync-writes-nothing");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        // Something already in the archive, because that is the shape of a
        // real plan and because an archived entity is the one whose
        // completion date a save could be tempted to go and re-resolve. It
        // must not: the date is read back out of the file it is filed under,
        // so a sync over twenty shipped features asks git nothing at all.
        let mut shipped = feature("storage");
        shipped.status = FeatureStatus::Merged;
        db.add_feature(shipped);
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);
        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|slot| slot.id == "storage")
            .expect("the completed feature must be in the store")
            .relative;
        assert!(archived.starts_with("archive"), "{}", archived.display());

        // Exactly what a sync does, and nothing else.
        let mut db = Database::load(&store).expect("the store must load");
        {
            let f = db.get_feature_mut("auth").unwrap();
            f.branch_sha = Some("cafebabe".to_string());
            f.merge_commit = Some("deadbeef".to_string());
            f.draft = true;
            f.mergeable = true;
            f.branch_behind = true;
            f.ci_checks_green = true;
            f.ci_tests_collected = 42;
            f.ci_tests_executed = 41;
            f.ci_head_sha = Some("cafebabe".to_string());
            f.ci_output = Some("1 failed".to_string());
            f.review_verdict = GateVerdict::Pass;
            f.review_head_sha = Some("cafebabe".to_string());
            f.claimed_by = Some("agent-1".to_string());
            f.claimed_at = Some(now_secs());
        }
        db.save(&store).expect("a sync must still save");

        assert_eq!(
            commits(&store),
            before,
            "a sync must produce no commit at all"
        );
        assert_eq!(
            porcelain(&store),
            "",
            "a sync must leave nothing staged and nothing dirty in the checkout"
        );

        let back = Database::load(&store).expect("the store must load");
        let f = &back.features["auth"];
        assert_eq!(f.branch_sha.as_deref(), Some("cafebabe"));
        assert_eq!(f.merge_commit.as_deref(), Some("deadbeef"));
        assert!(f.draft && f.mergeable && f.branch_behind);
        assert!(f.ci_checks_green);
        assert_eq!(f.ci_tests_collected, 42);
        assert_eq!(f.ci_tests_executed, 41);
        assert_eq!(f.ci_head_sha.as_deref(), Some("cafebabe"));
        assert_eq!(f.ci_output.as_deref(), Some("1 failed"));
        assert_eq!(f.review_verdict, GateVerdict::Pass);
        assert_eq!(f.review_head_sha.as_deref(), Some("cafebabe"));
        assert_eq!(f.claimed_by.as_deref(), Some("agent-1"));
        assert!(f.claimed_at.is_some());
        assert_eq!(back.features["storage"].status, FeatureStatus::Merged);
        assert!(
            store.join(&archived).is_file(),
            "and the archived feature has not moved: {}",
            archived.display()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other half of the same guarantee, read off the bytes rather than
    /// off the commit count: no derived field is *in* a plan file, in the
    /// working tree or in the commit, so there is nothing for a merge driver,
    /// a reviewer or a second node to disagree with.
    #[test]
    fn no_derived_field_reaches_the_bytes_on_disk() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("no-derived-bytes");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        let mut f = feature("auth");
        f.status = FeatureStatus::Qa;
        f.branch_sha = Some("cafebabe".to_string());
        f.merge_commit = Some("deadbeef".to_string());
        f.draft = true;
        f.mergeable = true;
        f.branch_behind = true;
        f.ci_checks_green = true;
        f.ci_head_sha = Some("cafebabe".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("cafebabe".to_string());
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(now_secs());
        db.add_feature(f);
        db.save(&store).expect("the store must save");

        let on_disk = std::fs::read_to_string(store.join("features/auth.yaml")).unwrap();
        let committed = git::output(&store, &["show", "HEAD:features/auth.yaml"]).unwrap();
        for text in [&on_disk, &committed] {
            for forbidden in [
                "branch_sha",
                "merge_commit",
                "ci_",
                "draft",
                "mergeable",
                "branch_behind",
                "review_",
                "claimed",
                "status:",
                "cafebabe",
                "deadbeef",
                "agent-1",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "a plan file must not mention {}:\n{}",
                    forbidden,
                    text
                );
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// One mutation, one commit — however many files it moved.
    ///
    /// Five paths change here: `plan.yaml` is edited, a feature is added, a
    /// feature is edited, and a completed feature's file leaves `features/`
    /// for the archive, which is one delete and one create. All of it lands as
    /// a single commit, and git recognises the archive move for what it is:
    /// the whole point of adding exactly two keys to an archived file and
    /// nothing else is that the move stays a rename in every diff that reads
    /// the history.
    ///
    /// The month is not the current one, and that is the second thing this
    /// test pins. `moving` carries no `merge_commit`, so its completion date
    /// comes from the one trunk scan for the `merge: <id>` subject
    /// `merge-feature` writes — which is how a migration files eighteen
    /// already-merged features under the months they actually shipped in
    /// rather than dumping all of them into the month of the import.
    #[test]
    fn one_save_of_five_paths_is_one_commit_and_an_archive_move_is_a_rename() {
        let _guard = lock_process_env();
        let root = save_scratch("five-paths");
        let store = root.join("proj.plan");

        // A code repository with a real merge marker on trunk, dated well
        // before today so that "the scan answered" and "the clock answered"
        // cannot be confused for one another.
        let code = root.join("code");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "."]).unwrap();
        git::output(&code, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        std::env::set_var("GIT_AUTHOR_DATE", "2021-03-04T12:00:00Z");
        std::env::set_var("GIT_COMMITTER_DATE", "2021-03-04T12:00:00Z");
        git::output(
            &code,
            &["commit", "-q", "--allow-empty", "-m", "merge: moving"],
        )
        .unwrap();
        std::env::remove_var("GIT_AUTHOR_DATE");
        std::env::remove_var("GIT_COMMITTER_DATE");

        let mut db = Database::new();
        db.add_feature(feature("moving"));
        db.add_feature(feature("edited"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&code).unwrap();
        let mut db = Database::load(&store).expect("the store must load");
        db.ci_command = "cargo nextest run".to_string();
        db.add_feature(feature("fresh"));
        db.get_feature_mut("edited").unwrap().problem = "a better problem statement".to_string();
        db.get_feature_mut("moving").unwrap().status = FeatureStatus::Merged;
        let saved = db.save(&store);
        std::env::set_current_dir(&previous).unwrap();
        saved.expect("the store must save");

        assert_eq!(commits(&store), before + 1, "one mutation is one commit");
        assert_eq!(porcelain(&store), "", "the checkout must be clean after it");

        let archived = PathBuf::from("archive/2021/03/features/moving.yaml");
        assert!(
            store.join(&archived).is_file(),
            "the completed feature belongs under the month it merged in"
        );
        assert!(
            !store.join("features/moving.yaml").exists(),
            "and must not still be in the active set"
        );

        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        let lines: Vec<&str> = named.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            4,
            "five paths, one of them a rename, is four lines of name-status:\n{}",
            named
        );
        let rename = lines
            .iter()
            .find(|l| l.starts_with('R'))
            .unwrap_or_else(|| {
                panic!(
                    "git did not record the archive move as a rename:\n{}",
                    named
                )
            });
        assert!(
            rename.contains("features/moving.yaml")
                && rename.contains("archive/2021/03/features/moving.yaml"),
            "the rename names the wrong paths: {}",
            rename
        );

        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.ci_command, "cargo nextest run");
        assert_eq!(back.features["moving"].status, FeatureStatus::Merged);
        assert_eq!(
            back.features["edited"].problem,
            "a better problem statement"
        );
        assert!(back.features.contains_key("fresh"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save with nothing to say is a success, not an error and not a commit.
    ///
    /// Worth its own test because the shape underneath is easy to get wrong in
    /// two directions at once: `git commit` on an empty index fails by design,
    /// so a save that staged nothing must return before reaching it — and
    /// "nothing changed" must never reach a human as "commit failed".
    #[test]
    fn a_no_op_save_is_ok_and_commits_nothing() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("no-op");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("auth"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let db = Database::load(&store).expect("the store must load");
        db.save(&store)
            .expect("a save that changes nothing is fine");
        db.save(&store).expect("and stays fine when repeated");

        assert_eq!(commits(&store), before, "an unchanged plan is not a commit");
        assert_eq!(porcelain(&store), "");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The heir of the `(mtime, length)` stamp, and it guards more than the
    /// stamp did.
    ///
    /// First half, unchanged in meaning: a process that loaded, worked, and
    /// then saved must not silently discard what another process wrote in
    /// between. `workctl loop` holds a database open for minutes while its own
    /// child `forgectl merge-feature` processes commit to the same store, so this
    /// is an ordinary event rather than a hypothetical.
    ///
    /// Second half, which the stamp could not do: the refusal is per entity.
    /// A third process whose change is to a *different* feature saves
    /// perfectly happily, and — the assertion that matters — its save leaves
    /// the concurrently-written feature alone rather than reverting it to the
    /// copy it has been holding in memory. That is what the whole-store stamp
    /// got wrong in the other direction: it would have refused this save too.
    #[test]
    fn saving_over_a_concurrent_write_is_refused() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("concurrent");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.add_feature(feature("y"));
        db.save(&store).expect("the first save creates the store");

        // Three processes load the same plan.
        let mut long_running = Database::load(&store).unwrap();
        let mut unrelated = Database::load(&store).unwrap();
        let mut other = Database::load(&store).unwrap();

        // One of them writes something a human cares about.
        other.get_feature_mut("x").unwrap().problem = "the real problem".to_string();
        other.save(&store).expect("the other process saves");

        // The first must not quietly undo it.
        long_running.get_feature_mut("x").unwrap().problem = "a stale idea".to_string();
        let err = long_running
            .save(&store)
            .expect_err("clobbering a concurrent write must be refused");
        assert!(err.contains("changed on disk"), "got: {}", err);
        assert!(
            err.contains("features/x.yaml"),
            "the refusal must name the entity: {}",
            err
        );

        // The third's change is to another entity entirely, and nothing about
        // x is any of its business.
        unrelated.get_feature_mut("y").unwrap().problem = "an unrelated edit".to_string();
        unrelated
            .save(&store)
            .expect("a change to a different entity is not a conflict");

        let back = Database::load(&store).unwrap();
        assert_eq!(
            back.features["x"].problem, "the real problem",
            "the concurrent write must survive both of the saves that followed it"
        );
        assert_eq!(back.features["y"].problem, "an unrelated edit");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Saving repeatedly from one process is normal — `run_flow_auto` saves
    /// after every step — and must never trip the check on this process's own
    /// writes. The baseline a save adopts at the end is what makes it so.
    #[test]
    fn repeated_saves_from_one_process_are_fine() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("repeated");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        for problem in ["first thought", "second thought", "third thought"] {
            db.get_feature_mut("a").unwrap().problem = problem.to_string();
            db.save(&store)
                .expect("a process must be able to save its own work repeatedly");
        }

        assert_eq!(
            commits(&store),
            before + 3,
            "three mutations are three commits, one each"
        );
        let back = Database::load(&store).unwrap();
        assert_eq!(back.features["a"].problem, "third thought");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A database that was never loaded has nothing to conflict with.
    ///
    /// The heir of the same-named test against the blob, and the meaning is
    /// the one it always had: the conflict check compares against what *this*
    /// database read, so a database that read nothing compares against
    /// nothing. `forgectl import` is the live case — it builds a plan from a JSON
    /// export and saves it at a path that may not exist yet, and it must
    /// bootstrap rather than refuse.
    #[test]
    fn a_fresh_database_saves_without_a_conflict_check() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("fresh");
        let store = root.join("never-loaded.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store)
            .expect("a fresh database should save at a path that does not exist");
        assert!(
            is_managed(&store),
            "and the store it bootstrapped is a plan store afterwards"
        );

        // A second never-loaded database writes over the same store without
        // complaint. It also leaves `a` alone: with no baseline there is
        // nothing to say that `a` was ever there, and deleting a file this
        // database never knew about is not a judgement it is in a position to
        // make.
        let mut second = Database::new();
        second.add_feature(feature("b"));
        second
            .save(&store)
            .expect("a second fresh database has nothing to conflict with either");

        let back = Database::load(&store).unwrap();
        assert!(back.features.contains_key("a") && back.features.contains_key("b"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A store holding a file from a newer forgectl loads, and must not be
    /// written back.
    ///
    /// The two halves belong to each other. A version bump never refusing to
    /// load again is criterion 7, and it is what stops a forgectl built one
    /// commit behind locking its owner out of their own plan. But this build
    /// read that file with the reader it has, so what it holds in memory is
    /// the file minus whatever it did not understand — and writing that back
    /// at version 1 would delete the difference without anyone noticing.
    /// Readable and not writable is the only honest combination.
    #[test]
    fn a_store_holding_a_newer_file_refuses_to_be_written() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("poisoned");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let path = store.join("features/a.yaml");
        let written = std::fs::read_to_string(&path).unwrap();
        let newer = written.replace("format_version: 1", "format_version: 99");
        std::fs::write(&path, &newer).unwrap();

        let mut db = Database::load(&store).expect("a newer file must still load");
        db.get_feature_mut("a").unwrap().problem =
            "an edit this build is not entitled to make".to_string();
        let err = db
            .save(&store)
            .expect_err("a store holding a newer file must refuse the write");
        assert!(
            err.contains("features/a.yaml") && err.contains("99"),
            "the refusal must name the file and its version: {}",
            err
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            newer,
            "and must not have touched it"
        );
        assert_eq!(commits(&store), before, "nor committed anything");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A group is archived by its contents, and comes back the same way.
    ///
    /// It follows its features in because a group has no completion of its
    /// own — `group_complete` is a fold over its children — and it follows
    /// them back out because the projection is recomputed from the data every
    /// save rather than remembered. Adding an unfinished feature to a group
    /// that had finished is a thing people do, and the honest answer is that
    /// the group is not finished any more.
    #[test]
    fn a_group_follows_its_features_into_the_archive_and_back() {
        // Every save here spawns git, and two of this module's tests move
        // `GIT_CONFIG_GLOBAL` out from under the process while they run — a
        // commit that lands in that window has no identity to author with.
        let _guard = lock_process_env();
        let root = save_scratch("group-archive");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("done"));
        db.add_group_simple("e1-core", "Core");
        db.assign_feature("done", "e1-core").unwrap();
        db.save(&store).expect("the first save creates the store");
        assert_eq!(
            index(&store, "groups").unwrap()[0].relative,
            PathBuf::from("groups/e1-core.yaml"),
            "an unfinished group is an active file"
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("done").unwrap().status = FeatureStatus::Merged;
        db.save(&store).expect("the store must save");

        let archived = index(&store, "groups").unwrap();
        assert_eq!(archived.len(), 1);
        assert!(
            archived[0].relative.starts_with("archive"),
            "the group follows its only feature into the archive, got {}",
            archived[0].relative.display()
        );

        let mut db = Database::load(&store).expect("the store must load");
        assert_eq!(db.features["done"].status, FeatureStatus::Merged);
        db.add_feature(feature("more-to-do"));
        db.assign_feature("more-to-do", "e1-core").unwrap();
        db.save(&store).expect("the store must save");

        let reopened = index(&store, "groups").unwrap();
        assert_eq!(reopened.len(), 1, "and it is a move, not a copy");
        assert_eq!(
            reopened[0].relative,
            PathBuf::from("groups/e1-core.yaml"),
            "a group with unfinished work in it comes back out of the archive"
        );
        let text = std::fs::read_to_string(store.join("groups/e1-core.yaml")).unwrap();
        assert!(
            !text.contains("outcome") && !text.contains("completed_at"),
            "and it sheds the two keys the archive gave it:\n{}",
            text
        );
        assert_eq!(
            porcelain(&store),
            "",
            "every one of those moves is committed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **Criterion 2, as an equality between two files.**
    ///
    /// Archiving is a move, and the only thing the move is allowed to change
    /// is the two keys that record *that* it happened: `outcome` and
    /// `completed_at`. So the assertion is not "the archived file looks
    /// right", it is that stripping those two lines off the archived file
    /// gives back the active file byte for byte — same order, same quoting,
    /// same prose blocks, same trailing newline. That equality is what makes
    /// the move reversible (see
    /// [`reopening_a_wontfix_feature_returns_it_to_the_active_set`]) and what
    /// lets one glob read the whole of history with one parser.
    ///
    /// The month is 2021-03 and today is not, which is the other half:
    /// `shipped` carries no `merge_commit`, so its date comes from the single
    /// trunk scan for the `merge: <id>` subject `merge-feature` writes. A
    /// feature is filed under the month it shipped in, not the month somebody
    /// got round to archiving it.
    ///
    /// And criterion 1 while we are here: the move and the transition that
    /// caused it are **one** commit, which git reads as a single rename. Said
    /// in the test that is about archiving rather than left to be inherited
    /// from the save tests, so that a second commit creeping into this path is
    /// caught by the thing it would be a regression in.
    #[test]
    fn archiving_a_feature_moves_its_file_and_adds_exactly_two_keys() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-bytes");
        let store = root.join("proj.plan");

        let code = root.join("code");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "."]).unwrap();
        git::output(&code, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        std::env::set_var("GIT_AUTHOR_DATE", "2021-03-04T12:00:00Z");
        std::env::set_var("GIT_COMMITTER_DATE", "2021-03-04T12:00:00Z");
        git::output(
            &code,
            &["commit", "-q", "--allow-empty", "-m", "merge: shipped"],
        )
        .unwrap();
        std::env::remove_var("GIT_AUTHOR_DATE");
        std::env::remove_var("GIT_COMMITTER_DATE");

        let mut db = Database::new();
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");
        let active = std::fs::read_to_string(store.join("features/shipped.yaml"))
            .expect("the active file must be there to compare against");
        let before = commits(&store);

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&code).unwrap();
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        let saved = db.save(&store);
        std::env::set_current_dir(&previous).unwrap();
        saved.expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the transition and the move are one commit, not two"
        );
        // The similarity score is not asserted — two keys were added, so it is
        // not 100 — but the `R` and the pair of paths are exactly the claim.
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("the plan repo must have a HEAD to show");
        let named: Vec<&str> = named.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(named.len(), 1, "one file moved, so one line: {:?}", named);
        let mut columns = named[0].split('\t');
        assert!(
            columns.next().is_some_and(|status| status.starts_with('R')),
            "git must read that one commit as a rename: {}",
            named[0]
        );
        assert_eq!(
            columns.collect::<Vec<_>>(),
            vec![
                "features/shipped.yaml",
                "archive/2021/03/features/shipped.yaml"
            ],
            "and as a rename of exactly this file"
        );

        let archived_path = store.join("archive/2021/03/features/shipped.yaml");
        assert!(
            archived_path.is_file(),
            "the file belongs under the month the merge commit is dated, not today's"
        );
        assert!(
            !store.join("features/shipped.yaml").exists(),
            "and archiving is a move, so nothing is left behind"
        );

        let archived = std::fs::read_to_string(&archived_path).unwrap();
        let added = format!("outcome: 'merged'\ncompleted_at: {}\n", 1_614_859_200u64);
        let stripped = archived.strip_suffix(&added).unwrap_or_else(|| {
            panic!(
                "the archive must add exactly these two keys and add them last:\nwanted \
                 suffix:\n{}\ngot file:\n{}",
                added, archived
            )
        });
        assert_eq!(
            stripped, active,
            "and it must change nothing else — an archived record is the same bytes \
             in a different directory"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save writes the active set and does not so much as read the archive.
    ///
    /// The cost claim in criterion 4 is about the save as much as the load:
    /// the projection covers every record the database holds, so an archived
    /// record left in it would be re-rendered and re-diffed on every
    /// invocation, and one edited feature would put a hundred unchanged
    /// archived paths through `Changes::between`. A record whose body was
    /// never read is not projected at all, which makes "the archive is never
    /// rewritten" a fact about the projection rather than a rule someone has
    /// to keep remembering.
    ///
    /// `--name-status` is the assertion rather than a mtime or a hash because
    /// it is the thing a human reviewing plan history actually sees.
    #[test]
    fn a_save_touches_nothing_in_the_archive() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-untouched");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "shipped")
            .expect("shipped must be somewhere")
            .relative;
        assert!(
            archived.starts_with("archive"),
            "got {}",
            archived.display()
        );
        let frozen = std::fs::read_to_string(store.join(&archived)).unwrap();
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("open").unwrap().problem = "a better problem statement".to_string();
        db.save(&store).expect("the store must save");

        assert_eq!(commits(&store), before + 1);
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        assert_eq!(
            named.trim(),
            "M\tfeatures/open.yaml",
            "one edited feature is one changed path, whatever else the plan remembers"
        );
        assert_eq!(
            std::fs::read_to_string(store.join(&archived)).unwrap(),
            frozen,
            "and the archived file is byte for byte where it was"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reading the whole archive and then saving writes nothing.
    ///
    /// Two claims in one, and the second is the interesting one. Thawing is
    /// safe to do gratuitously — `export` does exactly this — which is only
    /// true if a record that comes back out of a file renders to the same
    /// bytes it came from. If it did not, `forgectl export` would rewrite and
    /// re-commit the entire archive as a side effect of printing it.
    ///
    /// It is also the round trip that criterion 2 rests on, exercised through
    /// the real reader and the real writer rather than through a fixture
    /// either of them agrees with by construction.
    #[test]
    fn thawing_the_whole_archive_and_saving_writes_nothing() {
        let _guard = lock_process_env();
        let root = save_scratch("thaw-noop");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.add_feature(feature("dropped"));
        db.add_group_simple("e1-core", "Core");
        db.assign_feature("shipped", "e1-core").unwrap();
        db.assign_feature("dropped", "e1-core").unwrap();
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let before = commits(&store);
        let files: BTreeMap<PathBuf, String> = index(&store, "features")
            .unwrap()
            .into_iter()
            .chain(index(&store, "groups").unwrap())
            .map(|s| {
                let text = std::fs::read_to_string(store.join(&s.relative)).unwrap();
                (s.relative, text)
            })
            .collect();
        assert!(
            files.keys().all(|p| p.starts_with("archive")),
            "the whole plan should be in the archive by now: {:?}",
            files.keys().collect::<Vec<_>>()
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_all().expect("every archived file must be readable");
        assert_eq!(
            db.features["shipped"].problem, "the problem with shipped",
            "a thawed record is the real record, not the stub"
        );
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before,
            "reading the archive must not rewrite it"
        );
        assert_eq!(porcelain(&store), "", "nor leave the checkout dirty");
        for (relative, text) in &files {
            assert_eq!(
                &std::fs::read_to_string(store.join(relative)).unwrap(),
                text,
                "{} changed",
                relative.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reading the archive must not rewrite it, even when the bytes on disk
    /// are not the ones this build's emitter would produce.
    ///
    /// `thawing_the_whole_archive_and_saving_writes_nothing` cannot see this:
    /// it round-trips bytes the emitter itself just wrote, which is the one
    /// case where render-equality holds by construction. The realistic archive
    /// is not that — a file written by an older `format_version` and read
    /// forward, one a human touched, one moved by the `git mv` criterion 2
    /// promises works. So the fixture here is deliberately hostile: a comment
    /// header no emitter writes, and a `completed_at` that disagrees with the
    /// directory it sits in.
    ///
    /// Both halves matter. If a read admitted the record to the projection,
    /// the first would be silently rewritten and the second would *relocate a
    /// record in history* — `forgectl export` moving a file from one month to
    /// another as a side effect of printing it.
    #[test]
    fn reading_a_hand_written_archived_file_does_not_rewrite_or_move_it() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-hand-written");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        // Rewrite the archived file the way a human or an older writer would
        // have: a comment on top, and a completion instant that says January
        // 2020 while the directory says whatever this run filed it under.
        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        assert!(archived.starts_with("archive"), "{}", archived.display());
        let emitted = std::fs::read_to_string(store.join(&archived)).unwrap();
        let by_hand = format!(
            "# written by hand, and not by this emitter\n{}",
            emitted.replace(
                emitted
                    .rsplit_once("completed_at: ")
                    .expect("an archived file carries a completion instant")
                    .1
                    .trim_end(),
                "1577880000",
            )
        );
        std::fs::write(store.join(&archived), &by_hand).unwrap();
        git::output(&store, &["add", "--", archived.to_str().unwrap()]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a hand-written archive"]).unwrap();
        let before = commits(&store);

        // The whole archive read, and then a save that has a real change of
        // its own to make — the shape `forgectl export` inside a shell session
        // takes, which is where this went wrong.
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_all().expect("every archived file must be readable");
        assert_eq!(
            db.features["dropped"].problem, "the problem with dropped",
            "a thawed record is the real record, not the stub"
        );
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the one change asked for is one commit"
        );
        assert_eq!(
            std::fs::read_to_string(store.join(&archived)).unwrap(),
            by_hand,
            "a read of {} rewrote it",
            archived.display()
        );
        assert!(
            !store.join("archive/2020/01/features/dropped.yaml").exists(),
            "a read relocated a record in history"
        );
        assert_eq!(porcelain(&store), "", "nor left the checkout dirty");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reading an archived record must not throw away the derived facts the
    /// sidecar holds for it.
    ///
    /// `load` hydrates `derived.json` onto the stub, and the plan file carries
    /// none of those fields by construction — that is the whole point of the
    /// split. So a thaw that simply replaces the record with the file's own
    /// zeroes `branch_sha`, the CI results, the review verdict and
    /// `merge_commit`, and `show-feature` on an archived id under-reports a
    /// record whose facts are sitting in the cache all along.
    ///
    /// `merge_commit` is the one that cannot be recovered: the plan file
    /// records the *outcome* and not the sha, and `sync-all-features` skips
    /// anything already done, so nothing would ever put it back.
    #[test]
    fn thawing_an_archived_feature_keeps_the_derived_facts_the_sidecar_holds() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-thaw-derived");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        let f = db.get_feature_mut("shipped").unwrap();
        f.branch_sha = Some("1111111111111111111111111111111111111111".to_string());
        f.merge_commit = Some("2222222222222222222222222222222222222222".to_string());
        f.ci_checks_green = true;
        f.status = FeatureStatus::Merged;
        db.save(&store).expect("the first save archives it");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_feature("shipped").expect("the archive is readable");
        let f = &db.features["shipped"];
        assert_eq!(
            f.problem, "the problem with shipped",
            "the thawed record is the real one"
        );
        assert_eq!(
            f.merge_commit.as_deref(),
            Some("2222222222222222222222222222222222222222"),
            "and the merge sha is the half only the sidecar has"
        );
        assert_eq!(
            f.branch_sha.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert!(f.ci_checks_green, "and the CI verdict came back too");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A mutation of an archived record must not delete its `derived.json`
    /// entry.
    ///
    /// The write consequence of the read above, and it is silent: a thaw that
    /// zeroed the derived half would have `DerivedState::from_database` emit
    /// nothing for that id, the three-way merge in `sidecar::write` would read
    /// that as "this process removed the entry", and the entry would go. The
    /// plan commit would be perfectly correct while the merge sha of an
    /// archived feature was destroyed with no diagnostic anywhere.
    #[test]
    fn a_mutation_of_an_archived_feature_leaves_its_derived_entry_alone() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-mutate-derived");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        let f = db.get_feature_mut("shipped").unwrap();
        f.merge_commit = Some("2222222222222222222222222222222222222222".to_string());
        f.status = FeatureStatus::Merged;
        db.save(&store).expect("the first save archives it");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().agent_handoff = "a new handoff".to_string();
        db.save(&store).expect("the mutating save must land");

        let db = Database::load(&store).expect("the store must load");
        let mut db = db;
        db.thaw_feature("shipped").expect("the archive is readable");
        assert_eq!(
            db.features["shipped"].merge_commit.as_deref(),
            Some("2222222222222222222222222222222222222222"),
            "a mutation of an archived record deleted its cached merge sha"
        );
        assert_eq!(
            db.features["shipped"].agent_handoff, "a new handoff",
            "and the mutation itself has to have landed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An id in both trees is warned about **and cleared up** by the next
    /// save.
    ///
    /// This is what a crash between the two halves of an archive move leaves
    /// behind: the file at its new name and still at its old one. The archived
    /// copy wins the tie-break, so nothing is projected at the active path —
    /// and a path the baseline holds and the projection does not is a delete,
    /// which is why the duplicate has to be *read* even though its record is
    /// thrown away. Skip that read and the store warns on every invocation
    /// for the rest of its life with no command able to clear it.
    #[test]
    fn a_duplicate_of_an_archived_id_is_deleted_by_the_next_save() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-duplicate");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        let stale = store.join("features/dropped.yaml");
        std::fs::copy(store.join(&archived), &stale).unwrap();
        git::output(&store, &["add", "--", "features/dropped.yaml"]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a crash left both files"]).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the store must save");

        assert!(!stale.exists(), "the stale active copy is still there");
        assert!(
            store.join(&archived).is_file(),
            "and the copy that won must be the one that survived"
        );
        assert_eq!(porcelain(&store), "", "with the delete committed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// And a `reopen` of a duplicated id is not refused forever.
    ///
    /// A duplicate the load never read is a path the conflict check reads as
    /// "I did not read this and it already exists" — somebody else's creation
    /// — so `minus_contested` drops the whole entity and the reopen refuses
    /// with "re-run this command". Re-running can never work, because the
    /// condition is static.
    #[test]
    fn a_duplicated_id_can_still_be_reopened() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-duplicate-reopen");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        std::fs::copy(store.join(&archived), store.join("features/dropped.yaml")).unwrap();
        git::output(&store, &["add", "--", "features/dropped.yaml"]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a crash left both files"]).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("a wontfix can reopen");
        db.save(&store).expect("and the reopen must be saveable");

        assert!(
            !store.join(&archived).exists(),
            "the archived copy must have gone"
        );
        let db = Database::load(&store).expect("the store must load");
        assert!(
            !db.features["dropped"].status.is_done(),
            "and the reopen must read back as a reopen, not as {}",
            db.features["dropped"].status
        );
        assert!(
            store.join("features/dropped.yaml").is_file(),
            "with exactly one file, in the active tree"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A group whose every descendant sits behind an archived sub-group is
    /// archived too.
    ///
    /// An archived sub-group is a stub with no children, so walking it for
    /// descendants finds nothing — and "a group with no features beneath it"
    /// is deliberately never archived, because `all children done` is
    /// vacuously true of an empty group. Put the two together without care and
    /// a parent whose whole subtree finished stays in the active tree forever,
    /// on the hot path, with no save able to move it.
    #[test]
    fn a_group_whose_children_are_all_archived_sub_groups_is_archived_too() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-nested-group");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_group_simple("phase", "Phase");
        db.assign_feature("dropped", "phase").unwrap();
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        // The parent is added afterwards, so `phase` is dormant when it is
        // adopted — the shape a replan of finished work always takes.
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.add_group_simple("release", "Release");
        db.get_group_mut("release")
            .unwrap()
            .children
            .push(GroupChild::Group("phase".to_string()));
        db.save(&store).expect("the store must save");

        let filed = index(&store, "groups")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "release")
            .expect("release must be somewhere")
            .relative;
        assert!(
            filed.starts_with("archive"),
            "a group whose whole subtree finished belongs in the archive, not at {}",
            filed.display()
        );
        assert_eq!(
            filed.parent().and_then(|p| p.parent()),
            store
                .join(
                    index(&store, "groups")
                        .unwrap()
                        .into_iter()
                        .find(|s| s.id == "phase")
                        .unwrap()
                        .relative
                )
                .strip_prefix(&store)
                .unwrap()
                .parent()
                .and_then(|p| p.parent()),
            "and under the month its last child finished in"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **Criterion 5's second half: reopening a wontfix feature moves it back.**
    ///
    /// Written through a real save and a fresh load rather than in memory,
    /// because the failure this guards against is invisible from inside the
    /// process that caused it. `load` scans the archive before the active set
    /// so that an id in both trees resolves to the archived copy — the right
    /// tie-break, since only the archive can record an outcome — which means a
    /// reopen whose delete never landed reads back as *still archived*, with
    /// no error anywhere. The only way to see it is to reload.
    ///
    /// The bytes are asserted too, and they are the point of the whole design.
    /// A move that adds two keys on the way in and removes them on the way out
    /// returns the file it started with; if archiving ever normalised,
    /// reformatted or "tidied" a record, this equality is what would break.
    #[test]
    fn reopening_a_wontfix_feature_returns_it_to_the_active_set() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-feature");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_feature(feature("open"));
        db.save(&store).expect("the first save creates the store");
        let original = std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        assert!(
            !store.join("features/dropped.yaml").exists(),
            "it has to actually leave the active set first"
        );
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("wontfix is reopenable");
        assert_eq!(
            db.features["dropped"].status,
            FeatureStatus::Proposed,
            "a reopen hands the feature back at the bottom: the branch, the CI run and \
             the review that would justify anything higher went with the archive"
        );
        db.save(&store).expect("the store must save");

        assert_eq!(commits(&store), before + 1, "one reopen is one commit");
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        let named = named.trim();
        assert!(
            named.starts_with('R')
                && named.contains("features/dropped.yaml")
                && named.contains("archive/"),
            "coming back out is the same rename in the other direction:\n{}",
            named
        );

        let reloaded = Database::load(&store).expect("the store must load again");
        assert_eq!(
            reloaded.features["dropped"].status,
            FeatureStatus::Specced,
            "and on the way back in it is work again, not a stub the archive scan won \
             — `Specced` rather than `Proposed` because `recompute_status` runs over \
             the reloaded record and this one has criteria and a test plan written, \
             which is the whole point of handing it back at the bottom"
        );
        assert_eq!(
            reloaded.features["dropped"].archived_at, None,
            "with nothing left saying where it used to be filed"
        );
        assert!(
            reloaded.ready_features().contains(&"dropped".to_string()),
            "which is what 'back in the active set' means"
        );
        assert_eq!(
            std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap(),
            original,
            "and the file it left with is the file it came back as"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reopening the last finished feature in a group brings the group out
    /// with it, and both moves are one commit.
    ///
    /// The feature-driven counterpart of
    /// [`a_group_follows_its_features_into_the_archive_and_back`], which drives
    /// the same transition by *adding* an unfinished feature. Groups need no
    /// verb of their own because a group's completion is a fold over its
    /// children recomputed on every save, so the reopen of a child is the only
    /// input required.
    ///
    /// One commit and two renames is criterion 1 applied to the reverse
    /// direction: whatever a transition moves, it moves in the commit that
    /// caused it. Two commits here would mean a window in which the plan says
    /// a group is finished and the feature under it is not.
    #[test]
    fn reopening_the_last_open_feature_brings_its_group_out_in_one_commit() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-group");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_group_simple("e1-core", "Core");
        db.assign_feature("dropped", "e1-core").unwrap();
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        assert!(
            index(&store, "groups").unwrap()[0]
                .relative
                .starts_with("archive"),
            "the group follows its only feature in"
        );
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("wontfix is reopenable");
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the group's move belongs in the commit that caused it"
        );
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        let renames: Vec<&str> = named.lines().filter(|l| l.starts_with('R')).collect();
        assert_eq!(
            renames.len(),
            2,
            "the feature and its group, both as renames:\n{}",
            named
        );
        assert_eq!(
            index(&store, "groups").unwrap()[0].relative,
            PathBuf::from("groups/e1-core.yaml"),
            "and the group is back in the active set"
        );
        let text = std::fs::read_to_string(store.join("groups/e1-core.yaml")).unwrap();
        assert!(
            !text.contains("outcome") && !text.contains("completed_at"),
            "having shed the two keys the archive gave it:\n{}",
            text
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A merged feature is refused, and the refusal says why.
    ///
    /// Merged-ness is read back out of git — a `merge_commit`, or the
    /// `merge: <id>` subject on trunk — rather than recorded by anybody, so a
    /// reopened merge would be overturned by the next `recompute_status` and
    /// the record would go straight back into the archive with a status nobody
    /// chose. Criterion 5 asks for wontfix and wontfix is what is offered;
    /// work that follows a merge is a new feature.
    #[test]
    fn reopening_a_merged_feature_is_refused_rather_than_half_done() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-merged");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        db.save(&store).expect("the archiving save must land");
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        let err = db
            .reopen_feature("shipped")
            .expect_err("a merge is not something a plan may un-decide");
        assert!(err.contains("merged"), "got: {err}");
        db.save(&store)
            .expect("a refused reopen still saves cleanly");

        assert_eq!(
            commits(&store),
            before,
            "and the refusal leaves the store exactly as it was"
        );
        assert!(
            index(&store, "features").unwrap()[0]
                .relative
                .starts_with("archive"),
            "with the feature still in the archive"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An archived file's month never moves, however many times the store is
    /// saved afterwards.
    ///
    /// This is the invariant the whole date ladder exists to protect, and it
    /// is worth a test of its own because the sources underneath it are not
    /// stable: the bottom rung is the plan repository's own HEAD date, and
    /// every save moves that. Re-deriving a completion date on each save would
    /// walk a finished feature between months for the rest of the store's
    /// life, and the archive would stop being a record of when things shipped.
    ///
    /// Both halves of the pin are exercised. The first reload leaves the
    /// record dormant, so the month has to come from the path it was found
    /// at; the second thaws it, so the month has to come from the
    /// `completed_at` key the file carries. Neither may consult the clock.
    #[test]
    fn an_archived_feature_keeps_its_month_across_later_saves() {
        let _guard = lock_process_env();
        let root = save_scratch("month-pinned");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.add_feature(feature("open"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let filed = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "shipped")
            .expect("shipped must be somewhere")
            .relative;
        assert!(filed.starts_with("archive"), "got {}", filed.display());

        // Same database, saved again: the pin has to survive within a process
        // as well as across one, because `workctl loop` holds one open across
        // a dozen saves and commits between each of them.
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the second save must land");
        assert_eq!(
            index(&store, "features")
                .unwrap()
                .into_iter()
                .find(|s| s.id == "shipped")
                .unwrap()
                .relative,
            filed,
            "a second save of the same database must not re-file it"
        );

        for thaw in [false, true] {
            let mut db = Database::load(&store).expect("the store must load");
            db.default_branch = NO_TRUNK.to_string();
            if thaw {
                db.thaw_all().expect("the archive must be readable");
            }
            db.get_feature_mut("open").unwrap().risk = if thaw { 7 } else { 8 };
            db.save(&store).expect("the store must save");
            assert_eq!(
                index(&store, "features")
                    .unwrap()
                    .into_iter()
                    .find(|s| s.id == "shipped")
                    .unwrap()
                    .relative,
                filed,
                "the month must hold with thaw = {}",
                thaw
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **Criterion 6: a completion date nothing can establish falls back to
    /// the commit date, not to the clock.**
    ///
    /// The fixture makes the two distinguishable, which is the only hard part.
    /// The plan repository's own first commit is dated years ago, and there is
    /// no merge commit, no `merge: <id>` subject on any branch this store
    /// would scan, and nothing already archived — so every rung above the
    /// bottom of the ladder is empty. A feature filed under 2019-07 came from
    /// the plan's HEAD; a feature filed under this month came from
    /// `now_secs()`, which would be a fabrication indistinguishable from a
    /// real date once it is written down.
    ///
    /// The fallback matters because the alternative designs are both worse:
    /// refusing the save would make an ordinary `set-status` fail on a store
    /// whose git history is merely thin, and guessing "now" would file work
    /// that shipped last year under this month and quietly corrupt the one
    /// query the layout exists to answer.
    #[test]
    fn a_completion_date_nothing_can_establish_comes_from_the_commit_date() {
        let _guard = lock_process_env();
        let root = save_scratch("date-fallback");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        std::env::set_var("GIT_AUTHOR_DATE", "2019-07-15T09:00:00Z");
        std::env::set_var("GIT_COMMITTER_DATE", "2019-07-15T09:00:00Z");
        let created = db.save(&store);
        std::env::remove_var("GIT_AUTHOR_DATE");
        std::env::remove_var("GIT_COMMITTER_DATE");
        created.expect("the first save creates the store");
        assert_eq!(
            commit_date(&store, "HEAD"),
            Some(1_563_181_200),
            "the fixture is only meaningful if the plan's own HEAD is old"
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the store must save");

        assert!(
            store
                .join("archive/2019/07/features/dropped.yaml")
                .is_file(),
            "the plan's own commit date is the last honest answer there is; the \
             archive holds {:?}",
            index(&store, "features")
                .unwrap()
                .into_iter()
                .map(|s| s.relative)
                .collect::<Vec<_>>()
        );
        let text =
            std::fs::read_to_string(store.join("archive/2019/07/features/dropped.yaml")).unwrap();
        assert!(
            text.contains("completed_at: 1563181200"),
            "and the path and the key must agree:\n{}",
            text
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **The store's own backup must not be the thing that destroys it.**
    ///
    /// The checkout is the innocuous-looking half of the store: it sits beside
    /// the code repo, it holds nothing git does not already have, and the docs
    /// tell agents the history lives in the bare repo. So it gets deleted —
    /// by a human tidying up, by a restore that brought back only
    /// `<store>.git`, by a move-and-prune. What must never follow is a
    /// bootstrap that re-inits the surviving repo and force-resets
    /// `refs/heads/plan` to a fresh empty root commit: that orphans the entire
    /// ledger and leaves the real tip reachable only through a reflog that
    /// expires.
    ///
    /// This is the reviewer's scenario verbatim — populate, delete the
    /// checkout only, prune, save — and the assertions are the two that
    /// matter: the branch still has its old tip as an ancestor, and every
    /// entity that was on it is still there.
    #[test]
    fn a_deleted_checkout_is_reattached_and_the_ledger_survives() {
        let _guard = lock_process_env();
        let root = save_scratch("deleted-checkout");
        let store = root.join("proj.plan");
        let bare = paths::bare_dir(&store);

        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = NO_TRUNK.to_string();
        for id in ["auth", "storage", "ui"] {
            db.add_feature(feature(id));
        }
        db.save(&store).expect("the first save creates the store");
        let tip = git::output(&bare, &["rev-parse", PLAN_REF]).unwrap();
        let commits_before = commits(&store);

        // Only the checkout goes. The bare repo — the backup — is untouched,
        // and the prune is what a human or a `git worktree` housekeeping run
        // does next.
        std::fs::remove_dir_all(&store).unwrap();
        git::output(&bare, &["worktree", "prune"]).unwrap();

        // A load of a missing store is an empty database; that has always been
        // the contract. The danger is entirely in the save that follows it.
        let mut db = Database::load(&store).expect("a missing store loads as empty");
        assert!(
            db.features.is_empty(),
            "the checkout is gone, so nothing loaded"
        );
        db.add_feature(feature("newfeat"));
        let refused = db.save(&store);

        assert_eq!(
            git::output(&bare, &["rev-parse", PLAN_REF]).unwrap(),
            tip,
            "the plan branch was moved off the tip that held the whole ledger"
        );
        let err = refused.expect_err(
            "a save whose database was loaded from a checkout that was not there must \
             not be allowed to project an empty plan over a full one",
        );
        assert!(
            err.contains("re-run") || err.contains("Re-run"),
            "the refusal must tell the human what to do: {err}"
        );

        // The re-attach itself must have happened, so that the re-run works.
        assert!(
            store.join(".git").is_file(),
            "the checkout was not re-attached"
        );
        for id in ["auth", "storage", "ui"] {
            assert!(
                store.join(format!("features/{id}.yaml")).is_file(),
                "{id} did not come back with the checkout"
            );
        }

        // And the re-run does exactly what was asked, with nothing lost.
        let mut db = Database::load(&store).expect("the restored store must load");
        assert_eq!(db.features.len(), 3, "every feature is back");
        assert_eq!(
            db.ci_command, "cargo test --workspace",
            "and so are the settings"
        );
        db.add_feature(feature("newfeat"));
        db.save(&store).expect("the re-run must save");

        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features.len(), 4);
        for id in ["auth", "storage", "ui", "newfeat"] {
            assert!(back.features.contains_key(id), "{id} is missing");
        }
        assert_eq!(
            commits(&store),
            commits_before + 1,
            "the history grew by one commit rather than being replaced"
        );
        assert!(
            git::succeeds(&bare, &["merge-base", "--is-ancestor", &tip, PLAN_REF]),
            "the old tip is no longer an ancestor of the plan branch"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A store path that exists but is not a plan repo still has to be
    /// bootstrapped, because "exists" was never the question.
    ///
    /// The empty directory is the case `forgectl import` lives on: a human runs
    /// `mkdir ledger.plan` and then imports into it. Under the old
    /// `!store.exists()` gate that skipped the bootstrap entirely, so the
    /// import rendered and wrote `plan.yaml` and every entity into a directory
    /// with no repository behind it, and only then failed at `git add -A` —
    /// leaving an unversioned half-store that no later command could see.
    #[test]
    fn a_save_into_a_pre_created_empty_directory_bootstraps_it() {
        let _guard = lock_process_env();
        let root = save_scratch("empty-dir");
        let store = root.join("proj.plan");
        std::fs::create_dir_all(&store).unwrap();

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        db.save(&store)
            .expect("an empty directory is a fine place for a store");

        assert!(is_managed(&store), "no plan.yaml was written");
        assert!(
            store.join(".git").is_file(),
            "the checkout was never attached"
        );
        assert_eq!(
            porcelain(&store),
            "",
            "every file the save wrote must be committed, not left loose"
        );
        assert_eq!(
            Database::load(&store).unwrap().features.len(),
            1,
            "the feature must be readable back out of the store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A store named under a directory that does not exist yet is still
    /// created, lock and all.
    ///
    /// The lock is taken before the bootstrap runs — it has to be, since the
    /// bootstrap is part of what it protects — so the first thing a save into
    /// a fresh path does is open a file in a directory nothing has made. What
    /// stops that being a regression is that the directory it needs is the
    /// store's own parent, which is the one the bootstrap was about to create
    /// anyway; the store itself and its bare repo are still untouched until
    /// the bootstrap has decided they may be made.
    #[test]
    fn a_store_named_under_a_directory_that_does_not_exist_is_still_created() {
        let _guard = lock_process_env();
        let root = save_scratch("missing-parent");
        let store = root.join("nested/deeper/proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        db.save(&store)
            .expect("a store may be named under a directory that is not there yet");

        assert!(is_managed(&store), "no plan.yaml was written");
        assert!(
            paths::write_lock_path(&store).is_file(),
            "the write lock must have been made beside the store"
        );
        assert_eq!(
            Database::load(&store).unwrap().features.len(),
            1,
            "the feature must be readable back out of the store"
        );
        assert_eq!(porcelain(&store), "", "the save left the checkout dirty");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other half: a directory that already holds *something* and has no
    /// plan repo behind it is refused before a single byte is written.
    ///
    /// Writing first and discovering at `git add` that there is no repository
    /// is the failure mode this replaces, and the difference that matters is
    /// not the error — both paths error — but what is on disk afterwards.
    #[test]
    fn a_save_into_an_occupied_non_store_directory_writes_nothing() {
        let _guard = lock_process_env();
        let root = save_scratch("occupied-dir");
        let store = root.join("proj.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("notes.txt"), "someone else's directory\n").unwrap();

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        let err = db
            .save(&store)
            .expect_err("a save must not write plan files into a directory it cannot version");

        assert!(err.contains("not a plan store"), "got: {err}");
        assert!(
            err.contains(&store.display().to_string()),
            "the error must name the directory: {err}"
        );
        assert!(
            !store.join("plan.yaml").exists() && !store.join("features").exists(),
            "the refusal came too late: {} holds plan files with no repository",
            store.display()
        );
        assert!(
            store.join("notes.txt").is_file(),
            "and whatever was already there is untouched"
        );
        assert!(
            !paths::bare_dir(&store).exists(),
            "no bare repo should have been created either"
        );
        assert_eq!(
            std::fs::read_dir(&store).unwrap().count(),
            1,
            "the refused save created something inside {}",
            store.display()
        );
        // Nor beside it. Every mutating command takes the store's write lock
        // on its way in, before anything has decided whether the store may be
        // written — so without [`decline_before_locking`] this refusal leaves
        // a `<store>.write-lock` in a directory whose owner forgectl has just
        // said is not its to touch. "Writes nothing" has to mean nothing.
        assert!(
            !paths::write_lock_path(&store).exists(),
            "the refused save left {} behind",
            paths::write_lock_path(&store).display()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An id that is not a plain file name must never reach the filesystem.
    ///
    /// The reproduction, verbatim: `forgectl add-feature '../../pwned' …` rendered
    /// to `features/../../pwned.yaml`, which the atomic write resolved to a
    /// file one level *above* the store — outside the checkout, where `git add
    /// -A` could not see it. The save then reported success and the feature
    /// was gone on the next load; a merely nested `sub/f` stayed inside the
    /// store and was lost the same way, because the index does not recurse.
    ///
    /// Three things are asserted for every shape: the save is refused, nothing
    /// lands outside the store, and the entity that *was* there is untouched.
    #[test]
    fn an_id_that_is_not_a_plain_file_name_refuses_the_whole_save() {
        let _guard = lock_process_env();
        let root = save_scratch("hostile-id");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        for hostile in [
            "../../pwned",
            "../escape",
            "sub/nested",
            "..",
            ".",
            ".hidden",
            "-flag",
            "",
        ] {
            let mut db = Database::load(&store).expect("the store must load");
            let mut bad = feature("placeholder");
            bad.id = hostile.to_string();
            db.features.insert(hostile.to_string(), bad);

            let err = db
                .save(&store)
                .expect_err(&format!("'{hostile}' must not be saveable"));
            assert!(
                err.contains("not a usable feature id"),
                "'{hostile}' was refused for the wrong reason: {err}"
            );
            assert_eq!(commits(&store), before, "'{hostile}' produced a commit");
            assert_eq!(porcelain(&store), "", "'{hostile}' left the checkout dirty");
        }

        // The escape targets, checked by name: one level above the store is
        // where `features/../../pwned.yaml` actually landed.
        assert!(
            !root.join("pwned.yaml").exists(),
            "a file was written above the store at {}",
            root.join("pwned.yaml").display()
        );
        assert!(!root.join("escape.yaml").exists());
        assert!(!store.join("sub").exists());

        let back = Database::load(&store).expect("the store must still load");
        assert_eq!(
            back.features.keys().collect::<Vec<_>>(),
            vec!["auth"],
            "the store must hold exactly what it held before the hostile ids"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A group id is a file name too, and a group's whole save is refused the
    /// same way — checked separately because the two entity kinds render
    /// through different types and only the feature one returns a `Result` of
    /// its own.
    #[test]
    fn a_hostile_group_id_refuses_the_save_as_well() {
        let _guard = lock_process_env();
        let root = save_scratch("hostile-group-id");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_group_simple("e1-core", "Core");
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.add_group_simple("../../pwned", "Escape");
        let err = db
            .save(&store)
            .expect_err("a group id with a traversal in it must not be saveable");
        assert!(err.contains("not a usable group id"), "got: {err}");
        assert!(!root.join("pwned.yaml").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The path git keeps this checkout's index at.
    ///
    /// A linked worktree does not use the bare repo's index; it has its own,
    /// under `<store>.git/worktrees/<name>/`. What wants that directory is the
    /// test that puts an `index.lock` in it — the file a competing forgectl
    /// process used to hold for the few milliseconds it was committing, and
    /// the one a killed one leaves behind for ever.
    fn worktree_git_dir(store: &Path) -> PathBuf {
        PathBuf::from(
            git::output(store, &["rev-parse", "--absolute-git-dir"])
                .expect("a plan checkout knows its own git dir"),
        )
    }

    /// Make the next plan commit in `store` fail, and nothing else.
    ///
    /// It used to be a `pre-commit` hook that exits 1, which stopped working
    /// the day plan commits became plumbing: `write-tree` + `commit-tree` +
    /// `update-ref` run no hooks, deliberately — see `record_one_commit`. So
    /// the stand-in is the branch's own lock file, held the way a git process
    /// that died mid-update holds it. It fails the save at the last step, on
    /// the far side of the write and the stage, which is the half a rollback
    /// exists for; it is the shape of a real failure rather than a synthetic
    /// one; and it fails *without moving the tip*, so the save reports it
    /// instead of rebuilding on it.
    ///
    /// Loose-ref territory, which is what this repository's own bootstrap
    /// creates: a store on a reftable backend would need a different lever.
    fn refuse_every_commit(store: &Path) {
        let lock = paths::bare_dir(store).join("refs/heads/plan.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
    }

    fn allow_commits_again(store: &Path) {
        std::fs::remove_file(paths::bare_dir(store).join("refs/heads/plan.lock")).unwrap();
    }

    /// A save that dies on the way to a commit must leave the process able to
    /// save again.
    ///
    /// This is the highest-traffic failure in the feature and it used to be
    /// permanent. It also used to be *provoked* by an `index.lock`: the design
    /// leaned on git's own index lock to serialise two concurrent commits, but
    /// git does not wait for that lock, it exits 128, so two forgectl
    /// processes committing at the same moment was an ordinary event. That
    /// particular cause is gone — a save stages into an index of its own now,
    /// and `a_held_index_lock_no_longer_stops_a_save` is where that is
    /// pinned — but the failure mode it exposed is not, because a commit can
    /// still fail for reasons of its own: a ref lock held by something that
    /// has stopped, a full disk, a repository we cannot write.
    ///
    /// What went wrong: the failure escaped `save` with `?`, skipping the
    /// rollback, so the projection stayed on disk uncommitted while the
    /// baseline still held the pre-write bytes. Every later save from that
    /// Database then compared our own write against our own stale baseline,
    /// called it another process's work, and refused — for the life of the
    /// process, for every entity, including ones that had never been in
    /// dispute. `workctl loop` holds one Database across fifteen save points
    /// and swallows the error at each one, so the whole run's plan mutations
    /// went silently missing.
    ///
    /// Both halves are asserted, because either one alone would let the bug
    /// back in: nothing is left behind in the checkout, and the very next save
    /// from the same Database succeeds.
    #[cfg(unix)]
    #[test]
    fn a_save_that_cannot_stage_rolls_back_and_does_not_wedge_the_process() {
        let _guard = lock_process_env();
        let root = save_scratch("stage-fails");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();

        refuse_every_commit(&store);
        let err = db
            .save(&store)
            .expect_err("a save that cannot commit has not saved");
        assert!(
            err.contains("plan.lock"),
            "the error must carry git's own words: {err}"
        );
        allow_commits_again(&store);

        assert_eq!(
            porcelain(&store),
            "",
            "the failed save must not leave its projection in the checkout"
        );
        assert_eq!(commits(&store), before, "and must not have committed");

        // The whole point: the same Database, still holding the same mutation,
        // saves.
        db.save(&store)
            .expect("a save after a failed one must not be refused as a concurrent write");
        assert_eq!(commits(&store), before + 1);
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features["a"].problem, "a better problem");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback puts back what was on disk, not what the last commit holds.
    ///
    /// The two are the same thing right up until a human edits a plan file in
    /// the checkout without committing it — which the design explicitly
    /// permits, and which is the entire reason the rollback is not `reset
    /// --hard`. Restoring with `git checkout HEAD -- <path>` replaced their
    /// work-in-progress with the committed text and then said "nothing was
    /// left behind", which is the failure the MUST NOT DO list names in
    /// smaller print.
    ///
    /// The human's edit here is a trailing comment: our writer never emits
    /// one, so its survival cannot be an accident of the projection agreeing
    /// with the file.
    #[cfg(unix)]
    #[test]
    fn a_rollback_restores_the_disk_not_the_last_commit() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-keeps-edits");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");

        // A human, mid-edit, in the checkout.
        let path = store.join("features/a.yaml");
        let committed = std::fs::read_to_string(&path).unwrap();
        let edited = format!("{committed}# my working note, not committed yet\n");
        std::fs::write(&path, &edited).unwrap();

        // A save loaded after that edit, so the edit is its baseline.
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "an agent's idea".to_string();
        refuse_every_commit(&store);
        let err = db.save(&store).expect_err("the hook refuses the commit");
        assert!(
            err.contains("Nothing was left behind"),
            "the rollback must report cleanly here: {err}"
        );
        allow_commits_again(&store);

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            edited,
            "the rollback destroyed a human's uncommitted edit"
        );

        // And the baseline went back with the file, so the next save is not
        // refused as somebody else's write.
        db.save(&store)
            .expect("the same Database must be able to try again");
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features["a"].problem, "an agent's idea");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// One contested entity must not stop everything else from being saved.
    ///
    /// The refused mutation stays in the in-memory Database — nothing removes
    /// it, and nothing can, since `save` takes `&Database` — so the contested
    /// path is in every projection that database ever renders again. An
    /// all-or-nothing refusal therefore is not a refusal of one save, it is a
    /// refusal of all of them: the reviewer's session was refused a `set-risk`
    /// on a *different* feature, with an error naming a file they had never
    /// touched, and every mutation after that was silently discarded.
    ///
    /// So the refusal is per entity. The contested file is left exactly as the
    /// other process wrote it, everything else is written and committed, and
    /// the error names only what was actually left behind.
    #[test]
    fn a_contested_entity_does_not_wedge_the_rest_of_the_plan() {
        let _guard = lock_process_env();
        let root = save_scratch("contested-entity");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.add_feature(feature("y"));
        db.save(&store).expect("the first save creates the store");

        let mut long_running = Database::load(&store).unwrap();
        let mut other = Database::load(&store).unwrap();

        other.get_feature_mut("x").unwrap().problem = "the real problem".to_string();
        other.save(&store).expect("the other process saves");

        long_running.get_feature_mut("x").unwrap().problem = "a stale idea".to_string();
        let err = long_running
            .save(&store)
            .expect_err("clobbering a concurrent write must be refused");
        assert!(err.contains("features/x.yaml"), "got: {err}");
        assert!(
            err.contains("Nothing was written"),
            "with nothing else to save, the whole save is a refusal: {err}"
        );

        // Now a change to an entity nobody is arguing about, from the same
        // Database, which is still holding the rejected one.
        let before = commits(&store);
        long_running.get_feature_mut("y").unwrap().problem = "an unrelated edit".to_string();
        let err = long_running
            .save(&store)
            .expect_err("the rejected mutation is still unsaved, so this is still a refusal");
        assert!(
            err.contains("features/x.yaml") && !err.contains("features/y.yaml"),
            "the refusal must name only what was left behind: {err}"
        );
        assert!(
            err.contains("Everything else this command changed has been saved"),
            "and must say that the rest landed: {err}"
        );

        assert_eq!(commits(&store), before + 1, "the rest is one commit");
        assert_eq!(porcelain(&store), "", "and the checkout is clean after it");
        let back = Database::load(&store).unwrap();
        assert_eq!(
            back.features["y"].problem, "an unrelated edit",
            "the uncontested entity must actually be on disk"
        );
        assert_eq!(
            back.features["x"].problem, "the real problem",
            "and the contested one must still be the other process's work"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two processes reaching for the same new id is a conflict, not a race
    /// one of them wins in silence.
    ///
    /// The per-entity check compares against the bytes we read at load, so a
    /// file the baseline never held had nothing to compare against and was
    /// skipped — which covered deletes and overwrites but left creations
    /// completely unguarded. `forgectl add-feature dup` in one process and the
    /// same id in another meant the second overwrote the first, printed
    /// "Added feature dup" and exited 0. The old whole-store stamp refused
    /// this, so leaving it out was a regression from the thing it replaced.
    #[test]
    fn two_processes_creating_the_same_id_is_a_conflict() {
        let _guard = lock_process_env();
        let root = save_scratch("duplicate-create");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.save(&store).expect("the first save creates the store");

        let mut long_running = Database::load(&store).unwrap();
        let mut other = Database::load(&store).unwrap();

        other.add_feature(feature("dup"));
        other.get_feature_mut("dup").unwrap().problem = "from the other process".to_string();
        other
            .save(&store)
            .expect("the other process gets there first");

        long_running.add_feature(feature("dup"));
        long_running.get_feature_mut("dup").unwrap().problem = "from the shell".to_string();
        let err = long_running
            .save(&store)
            .expect_err("the id was taken while we were holding the plan");
        assert!(err.contains("features/dup.yaml"), "got: {err}");
        assert!(
            err.contains("appeared on disk"),
            "the message must say what actually happened: {err}"
        );

        let back = Database::load(&store).unwrap();
        assert_eq!(
            back.features["dup"].problem, "from the other process",
            "the feature that got there first must survive"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The checkout is a place a human can stand in, and a save must commit
    /// only what it wrote.
    ///
    /// `git add -A -- .` staged the entire working tree, and the design gives
    /// the checkout no `.gitignore` to filter anything out — so a live vim
    /// swap file, a page of working notes and the leftover temporary of a
    /// crashed save were all swept into a commit whose subject named an
    /// unrelated `forgectl set-risk`.
    #[test]
    fn a_save_commits_what_it_wrote_and_nothing_else() {
        let _guard = lock_process_env();
        let root = save_scratch("untracked-left-alone");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.add_feature(feature("b"));
        db.save(&store).expect("the first save creates the store");

        // What a human and a crashed save leave lying about.
        put(&store, "features/scratch.md", "notes to self\n");
        put(&store, "features/.b.yaml.swp", "a live vim swap file\n");
        put(
            &store,
            "features/.a.yaml.12345.0.tmp",
            "a crashed save's leftover\n",
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store).expect("the store must save");

        let named = git::output(&store, &["show", "--name-only", "--format=", "HEAD"])
            .expect("git show must work");
        let touched: Vec<&str> = named.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            touched,
            vec!["features/a.yaml"],
            "the commit must hold this save's own file and no other:\n{named}"
        );

        let status = porcelain(&store);
        for left in [
            "features/scratch.md",
            "features/.b.yaml.swp",
            "features/.a.yaml.12345.0.tmp",
        ] {
            assert!(
                store.join(left).is_file(),
                "{left} must still be where its owner left it"
            );
            assert!(
                status.contains(left),
                "{left} must still be untracked:\n{status}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A plan file git never tracked can still be deleted by a save.
    ///
    /// Staging by pathspec instead of `-- .` brought this hazard with it:
    /// `git add -A -- <path>` is fatal on a pathspec that matches neither the
    /// index nor the working tree, and a delete of an untracked plan file is
    /// exactly that. The load reads it (it is a `*.yaml` in `features/`, so it
    /// is part of the plan whether or not git has heard of it), so the
    /// projection can perfectly well decide it should go — and the save that
    /// decided so must not die with `pathspec did not match any files`,
    /// leaving the process wedged over a file nobody has committed.
    #[test]
    fn deleting_a_plan_file_git_never_tracked_still_saves() {
        let _guard = lock_process_env();
        let root = save_scratch("delete-untracked");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");

        // A feature file that exists but was never committed.
        put(&store, "features/ghost.yaml", &feature_file("ghost", ""));

        let mut db = Database::load(&store).expect("the store must load");
        assert!(db.features.contains_key("ghost"), "the load reads it");
        db.features.remove("ghost");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store)
            .expect("dropping an untracked plan file must save");

        assert!(!store.join("features/ghost.yaml").exists());
        assert_eq!(porcelain(&store), "");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two writers of one plan file must not share a temporary.
    ///
    /// `.{name}.tmp` was derived from the target alone, so every process
    /// writing `features/a.yaml` used the same temporary path — the same
    /// shared-temporary race as the old `.forgectl.db.tmp`, which this feature
    /// exists in part to retire. Two saves `File::create` it, both write from
    /// offset zero into one inode, and the second `rename` publishes one
    /// process's bytes with the other's tail on the end. That file does not
    /// parse, and a plan file that does not parse at our own format version
    /// refuses the entire load.
    ///
    /// The race itself is microseconds wide and not worth pretending to
    /// reproduce, so this pins the two properties that make it impossible: the
    /// name is different every time, and it is not the shared name. The second
    /// assertion is the one with teeth — a target whose shared temporary is
    /// occupied is still perfectly writable.
    #[test]
    fn two_writes_of_one_file_never_share_a_temporary() {
        let root = save_scratch("temporaries");
        let target = root.join("features/a.yaml");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let first = temporary_for(&target).unwrap();
        let second = temporary_for(&target).unwrap();
        assert_ne!(
            first, second,
            "two writes of one file must not name the same temporary"
        );
        assert_eq!(
            first.parent(),
            target.parent(),
            "the temporary must be beside its target, or the rename is not atomic"
        );
        for tmp in [&first, &second] {
            let name = tmp.file_name().unwrap().to_str().unwrap();
            assert!(
                name.starts_with(".a.yaml.") && name.ends_with(".tmp"),
                "the temporary must stay hidden and out of the *.yaml index: {name}"
            );
            assert!(
                name.contains(&std::process::id().to_string()),
                "the temporary must be this process's alone: {name}"
            );
        }

        // The shared name, occupied by something that is not ours — which is
        // all a crashed or concurrent writer has to do to make the old
        // temporary unusable for everyone, forever.
        std::fs::create_dir_all(root.join("features/.a.yaml.tmp")).unwrap();
        write_atomically(&target, "the plan file\n")
            .expect("another writer's temporary is not our problem");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "the plan file\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A staged temporary is how one process tells the others that it is
    /// part-way through publishing, so [`stages_in_flight`] has to see a live
    /// writer's and be unmoved by anything else.
    ///
    /// [`sidecar::publish`] reads that answer as "no rename still to come was
    /// decided before mine landed", and the two directions of a wrong answer
    /// cost different things. Missing a live writer costs a lost entry, which
    /// is the defect the sidecar compare-and-swap exists for. Counting a dead
    /// one costs a wait, every save, for as long as the leftover sits there —
    /// which is why a save killed between staging and renaming must not be
    /// able to slow the store down for ever.
    #[test]
    fn only_a_live_writers_staged_temporary_counts_as_one_in_flight() {
        let root = save_scratch("stages-in-flight");
        let target = root.join("derived.json");
        std::fs::write(&target, "{}\n").unwrap();
        assert!(
            stages_in_flight(&target).is_empty(),
            "nobody has staged anything, so nobody is publishing"
        );

        let ours = temporary_for(&target).unwrap();
        std::fs::write(&ours, "{}").unwrap();
        assert_eq!(
            stages_in_flight(&target),
            vec![ours.clone()],
            "a temporary this process staged is a publish in flight"
        );

        // A stage for a different file is a different file's business, even
        // though it sits in the same directory.
        let other = root.join("local.json");
        let theirs = temporary_for(&other).unwrap();
        std::fs::write(&theirs, "{}").unwrap();
        assert_eq!(
            stages_in_flight(&target),
            vec![ours.clone()],
            "local.json's writer says nothing about derived.json"
        );
        assert_eq!(stages_in_flight(&other), vec![theirs]);

        std::fs::remove_file(&ours).unwrap();
        // Names in the shape of a stage that are not one: the store directory
        // belongs to whoever is standing in it, and an editor's leavings must
        // not read as a writer.
        for stray in [
            ".derived.json.tmp",
            ".derived.json.swp",
            ".derived.json.mine.0.tmp",
        ] {
            std::fs::write(root.join(stray), "").unwrap();
        }
        assert!(
            stages_in_flight(&target).is_empty(),
            "only a name carrying a pid is a stage of ours"
        );

        // The one that would otherwise never clear. No pid is ever this high —
        // Linux caps it far below — so the leftover is unmistakably a dead
        // process's. Asked only where `/proc` can answer; where it cannot,
        // `process_is_alive` says yes on purpose and the wait is bounded
        // instead.
        std::fs::write(root.join(".derived.json.4294967295.0.tmp"), "").unwrap();
        if Path::new("/proc/self").exists() {
            assert!(
                stages_in_flight(&target).is_empty(),
                "a stage abandoned by a dead process must not hold up every later save"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two processes, two different features, one sidecar file.
    ///
    /// `workctl loop` holds a `Database` for minutes while its own `forgectl`
    /// children run against the same store, and every one of those children's
    /// syncs lands in `derived.json` — a file that is rewritten in full on
    /// every save. So the lost update here is the ordinary shape of a
    /// forgectl session, not a race a test had to engineer: B records CI on
    /// `x`, A knows nothing about it, and A's next save is a whole-file
    /// rewrite from a snapshot taken before B existed.
    #[test]
    fn a_sidecar_save_keeps_what_another_process_recorded() {
        let _guard = lock_process_env();
        let root = save_scratch("sidecar-lost-update");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.default_branch = NO_TRUNK.to_string();
        seed.add_feature(feature("x"));
        seed.add_feature(feature("y"));
        seed.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        // A is the long-lived process. It loads and then holds.
        let mut a = Database::load(&store).expect("A loads the store");
        // B is a child of it: `forgectl run-ci x`, which touches nothing but
        // derived state and therefore commits nothing.
        let mut b = Database::load(&store).expect("B loads the store");

        {
            let x = b.get_feature_mut("x").unwrap();
            x.ci_checks_green = true;
            x.ci_head_sha = Some("deadbeef".to_string());
            x.claimed_by = Some("agent-b".to_string());
        }
        b.save(&store).expect("B's sync must save");

        // A now records something about an entirely different feature.
        a.get_feature_mut("y").unwrap().branch_sha = Some("cafe".to_string());
        a.save(&store).expect("A's sync must save");

        let back = Database::load(&store).expect("the store must reload");
        assert!(
            back.features["x"].ci_checks_green,
            "B's CI result on x must survive A's save of y"
        );
        assert_eq!(
            back.features["x"].ci_head_sha.as_deref(),
            Some("deadbeef"),
            "B's CI head sha on x must survive A's save of y"
        );
        assert_eq!(
            back.features["x"].claimed_by.as_deref(),
            Some("agent-b"),
            "B's claim on x must survive A's save of y, or two agents get the same work"
        );
        assert_eq!(
            back.features["y"].branch_sha.as_deref(),
            Some("cafe"),
            "and A's own work must land"
        );
        assert_eq!(
            commits(&store),
            before,
            "neither save touched a plan file, so neither may commit"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The subject has to name the command, and under a `--db` hand-off it
    /// named a path instead.
    ///
    /// Every boundary between forgectl processes passes the store explicitly,
    /// and `forgectl shell` re-injects `--db <path>` in front of every line a human
    /// types, so an absolute path sat between the binary's name and the
    /// subcommand and 72 characters ran out inside it. `git log --oneline` on
    /// such a store was a wall of identical lines with the actual command never
    /// visible on any of them.
    #[test]
    fn the_commit_subject_names_the_command_not_the_store() {
        let argv = |extra: &[&str]| -> Vec<String> {
            let mut v = vec!["/home/l/superfield/ctl/target/debug/forgectl".to_string()];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let store = "/tmp/claude-1003/-drive2-home-lucas-superfield-ctl/9152fa1a/scratch.plan";

        assert_eq!(
            subject_of(argv(&["--db", store, "set-risk", "plan-write-lock", "9"])),
            "forgectl set-risk plan-write-lock 9",
            "the subcommand must survive the store path"
        );
        assert_eq!(
            subject_of(argv(&[
                &format!("--db={store}"),
                "merge-feature",
                "plan-file-format"
            ])),
            "forgectl merge-feature plan-file-format",
            "the `--db=<path>` spelling must be dropped too"
        );
        // `--db` is global, so clap accepts it after the subcommand as well.
        assert_eq!(
            subject_of(argv(&["import", "ledger-v12.json", "--db", store])),
            "forgectl import ledger-v12.json"
        );
        // And a command that never mentions a store is unchanged.
        assert_eq!(
            subject_of(argv(&["bump", "plan-file-format"])),
            "forgectl bump plan-file-format"
        );

        // The body is where the store still gets named: the subject dropped it
        // to buy width, not to hide it.
        let body = body_of(argv(&["--db", store, "set-risk", "plan-write-lock", "9"]));
        assert!(
            body.contains(store),
            "the body must still name the store: {body}"
        );
    }

    /// A body big enough to fail `execve` must not be built.
    ///
    /// The body is the value of a single `-m` argument, and one argument over
    /// Linux's `MAX_ARG_STRLEN` (128 KiB) fails the whole `git commit` with
    /// `E2BIG` — so three `--criterion` values of 60,000 characters each, every
    /// one of them individually acceptable to `forgectl` and to `exec`, together
    /// killed the commit, rolled the save back and lost a change every layer
    /// above had already accepted. `forgectl add-feature` takes a whole problem
    /// statement as an argv value, so this is reachable by typing.
    ///
    /// The second half of the test is the one that would have caught it: it
    /// hands the body to a real `git commit`, which is the thing that used to
    /// refuse it.
    #[test]
    fn a_commit_body_too_big_for_exec_is_never_built() {
        let _guard = lock_process_env();
        let root = save_scratch("huge-argv");
        let store = root.join("proj.plan");

        let criterion = "c".repeat(60_000);
        let argv: Vec<String> = vec![
            "/usr/local/bin/forgectl".to_string(),
            "--db".to_string(),
            store.display().to_string(),
            "set-criteria".to_string(),
            "plan-write-lock".to_string(),
            "--criterion".to_string(),
            criterion.clone(),
            "--criterion".to_string(),
            criterion.clone(),
            "--criterion".to_string(),
            criterion,
        ];

        let body = body_of(argv.clone());
        assert!(
            body.len() < 8 * 1024,
            "the body must be bounded, and it is {} bytes",
            body.len()
        );
        assert!(
            body.contains("(argv truncated)"),
            "a truncated body must say so: {}",
            &body[..200.min(body.len())]
        );
        assert!(
            body.ends_with(&format!("Plan-Format: {}", schema::PLAN_FORMAT_VERSION)),
            "the trailer must survive the cap: {}",
            &body[body.len().saturating_sub(80)..]
        );
        assert!(
            body.starts_with("/usr/local/bin/forgectl --db"),
            "what is kept must be the beginning of the command, not its tail"
        );

        // And git itself must take it. This is the half that fails on the
        // uncapped body, with `Argument list too long (os error 7)`, and it
        // goes through `commit-tree` because that is what a save actually
        // execs — see `record_one_commit`.
        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let tree = git::output(&store, &["rev-parse", "HEAD^{tree}"]).expect("HEAD has a tree");
        git::output(
            &store,
            &[
                "commit-tree",
                &tree,
                "-p",
                "HEAD",
                "-m",
                &subject_of(argv),
                "-m",
                &body,
            ],
        )
        .expect("git must accept a bounded body");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The merge dates live in the code repository, and `--db` exists so that
    /// forgectl need not be standing in it.
    ///
    /// This is the migration hazard, and it is silent in both directions. Run
    /// from anywhere but the code repo — the supervisor spawn, a cron run, a
    /// CI run, any `--db` hand-off — both git-backed sources failed, and every
    /// feature being archived for the first time collapsed onto the plan
    /// repo's own HEAD date: one fabricated timestamp shared by all of them,
    /// indistinguishable in the file and in the `archive/<YYYY>/<MM>` path
    /// from a real completion date. Worse, it is permanent: the next save
    /// reads the date back out of the archived file, so re-running the
    /// migration from the right directory repairs nothing.
    ///
    /// The store knows where the code repo is — it is `<repo>.plan`, and that
    /// formula inverts — so the date must come out right from a directory that
    /// is not a git repository at all.
    #[test]
    fn a_merge_date_is_found_from_the_store_not_from_the_current_directory() {
        let _guard = lock_process_env();
        let root = save_scratch("dates-from-anywhere");
        // The store is the sibling of `proj`, which is the whole point: the
        // code repo is derived from the store's own name.
        let store = root.join("proj.plan");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "."]).unwrap();
        git::output(&code, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        std::env::set_var("GIT_AUTHOR_DATE", "2021-03-04T12:00:00Z");
        std::env::set_var("GIT_COMMITTER_DATE", "2021-03-04T12:00:00Z");
        git::output(
            &code,
            &["commit", "-q", "--allow-empty", "-m", "merge: moving"],
        )
        .unwrap();
        std::env::remove_var("GIT_AUTHOR_DATE");
        std::env::remove_var("GIT_COMMITTER_DATE");

        let mut db = Database::new();
        db.add_feature(feature("moving"));
        db.save(&store).expect("the first save creates the store");

        // A directory that is not a repository and knows nothing about
        // anything — the state a supervisor or cron run is in.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&elsewhere).unwrap();
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("moving").unwrap().status = FeatureStatus::Merged;
        let saved = db.save(&store);
        std::env::set_current_dir(&previous).unwrap();
        saved.expect("the store must save");

        assert!(
            store.join("archive/2021/03/features/moving.yaml").is_file(),
            "the merge date was invented rather than found; the archive holds: {:?}",
            std::fs::read_dir(store.join("archive"))
                .map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A date nothing could establish is announced, because the file about to
    /// be written pins it forever.
    ///
    /// Only for a feature that was *merged*: there is a real merge date for it
    /// somewhere and we failed to find it. A `wontfix` feature was never
    /// merged, so a fallback date is the only honest answer there is and
    /// saying so on every save would be noise.
    #[test]
    fn a_merged_feature_whose_date_nothing_knows_is_reported_rather_than_filed_quietly() {
        let _guard = lock_process_env();
        let root = save_scratch("dates-guessed");
        let store = root.join("proj.plan");
        let state = StoreState::default();

        let mut merged = feature("merged");
        merged.status = FeatureStatus::Merged;
        let mut abandoned = feature("abandoned");
        abandoned.status = FeatureStatus::Wontfix;

        let mut resolver = Dates::new(&store, NO_TRUNK);
        resolver.resolve("merged", &merged, &state);
        resolver.resolve("abandoned", &abandoned, &state);

        assert_eq!(
            resolver.guessed,
            vec!["merged".to_string()],
            "a merged feature with no findable date must be named, and only it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The meeting point every test below uses to decide when the other
    /// process is allowed to move.
    ///
    /// All of them need the same two facts, and no clock can supply either:
    /// that a child has *arrived* at the point that makes the race, and that
    /// it goes no further until this test says so. What was here before was a
    /// flag file the child wrote before its save and a fixed 200ms head start
    /// after it, on the reasoning that the child's remaining journey — some
    /// stat calls, a render, an `ls-tree` — could not possibly take longer
    /// than that. Under `cargo test --workspace` it can: the runner is
    /// saturated, the child is not scheduled inside the margin, and the parent
    /// wins a race the test needs it to lose. The suite then went red because
    /// the machine was busy, which blocked merges that had nothing to do with
    /// the plan store.
    ///
    /// So the child announces itself by connecting here, from inside the
    /// window rather than before it, and [`Rendezvous::wait_for`] returns at
    /// that instant and not a moment earlier or later. The child is then held
    /// on a read that cannot finish until [`Rendezvous::release`] lets go of
    /// this end. Nothing in that ordering is a duration. The only duration
    /// left anywhere near it is [`RENDEZVOUS_TIMEOUT`], which turns a child
    /// that never arrives into a named failure instead of a hung suite.
    ///
    /// It is not, and must not become, a barrier that decides the ordering by
    /// itself: [`Rendezvous::wait_for`] tells the parent that the child is in
    /// the window, and it is the parent's own work between that and
    /// [`Rendezvous::release`] that makes the interleaving the test is about.
    struct Rendezvous {
        path: PathBuf,
        /// Children as they turn up, one per connection. `accept` has no
        /// timeout of its own, so it blocks on a thread and the bound lives on
        /// the receive instead.
        arrivals: std::sync::mpsc::Receiver<std::io::Result<std::os::unix::net::UnixStream>>,
        /// Set to end the accept loop; see [`Rendezvous::stop_listening`].
        closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// The accepted end of every child currently held here. Dropping one
        /// releases that child, so these are kept alive deliberately.
        holding: Vec<std::os::unix::net::UnixStream>,
    }

    /// How often a wait for children looks up from the arrivals channel to
    /// ask whether one of them has died rather than arrived.
    ///
    /// No ordering is timed by this: it is the granularity of a liveness
    /// check, so shrinking it only makes a failure quicker to notice and
    /// growing it only makes one slower. A child that arrives still wakes the
    /// wait immediately, because arrivals come through the channel and not
    /// through this poll.
    const LIVENESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

    /// Whatever a child wrote to its pipes, for a failure message about it.
    ///
    /// Only for a child that has already exited: the pipes are read to the
    /// end, which would otherwise block until it did.
    fn what_it_printed(child: &mut std::process::Child) -> String {
        use std::io::Read;

        let mut said = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            let _ = pipe.read_to_string(&mut said);
        }
        let mut complained = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut complained);
        }
        format!("stdout:\n{said}\nstderr:\n{complained}")
    }

    impl Rendezvous {
        /// Open a rendezvous beside `store`. It has to exist before the first
        /// child is spawned, because connecting to it is how a child says it
        /// has arrived.
        fn beside(store: &Path) -> Self {
            let path = rendezvous_path(store);
            let _ = std::fs::remove_file(&path);
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap_or_else(|e| {
                panic!("the rendezvous socket {} must bind: {e}", path.display())
            });

            let closing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::clone(&closing);
            let (arrived, arrivals) = std::sync::mpsc::channel();
            std::thread::spawn(move || loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop.load(std::sync::atomic::Ordering::SeqCst)
                            || arrived.send(Ok(stream)).is_err()
                        {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = arrived.send(Err(e));
                        return;
                    }
                }
            });

            Self {
                path,
                arrivals,
                closing,
                holding: Vec::new(),
            }
        }

        /// What to put in [`TEST_PAUSE`] so that a child stops in the window
        /// `tag` names and waits here.
        fn pause(&self, tag: &str) -> String {
            format!("{tag}:{}", self.path.display())
        }

        /// Block until every one of `children` is waiting here, and hold them
        /// all.
        ///
        /// The children are named rather than counted because a child that
        /// will never arrive is the one thing this wait cannot distinguish
        /// from a child that has not arrived yet, and it is not a rare
        /// accident: rename one of these tests and its `--exact` filter
        /// matches nothing, so the re-entry runs zero tests and exits 0
        /// without a word. Counting, the parent would sit out
        /// [`RENDEZVOUS_TIMEOUT`] and then blame the socket; holding the
        /// children, it can see the exit, say which child it was, and show
        /// what the child printed. Every one of these tests takes
        /// [`lock_process_env`], so the bounds do not overlap — ten of them
        /// waiting out two minutes each is twenty minutes added to the
        /// `cargo test --workspace` that is this project's CI command.
        ///
        /// A child that has arrived is blocked on a read it cannot finish
        /// until [`Rendezvous::release`], so it cannot exit. Any child that
        /// has exited while this is waiting is therefore a child that never
        /// got here.
        fn wait_for<N: std::fmt::Display>(&mut self, children: &mut [(N, std::process::Child)]) {
            let count = children.len();
            let deadline = std::time::Instant::now() + RENDEZVOUS_TIMEOUT;
            while self.holding.len() < count {
                match self.arrivals.recv_timeout(LIVENESS_INTERVAL) {
                    Ok(arrived) => self
                        .holding
                        .push(arrived.expect("the rendezvous must be able to accept a connection")),
                    // The accept loop has ended, so no further child can ever
                    // be admitted and waiting out the bound would only delay
                    // the same failure. This is its own message because it has
                    // its own cause — a `wait_for` after a `release`, or an
                    // `accept` that failed — and reporting it as a timeout
                    // would name a duration that never elapsed.
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!(
                        "the rendezvous at {} stopped listening with only {} of {count} \
                         processes here",
                        self.path.display(),
                        self.holding.len()
                    ),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        for (name, child) in children.iter_mut() {
                            let Ok(Some(status)) = child.try_wait() else {
                                continue;
                            };
                            panic!(
                                "{name} exited {status} without reaching {}\n{}",
                                self.path.display(),
                                what_it_printed(child)
                            );
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "only {} of {count} processes reached {} within \
                             {RENDEZVOUS_TIMEOUT:?}",
                            self.holding.len(),
                            self.path.display()
                        );
                    }
                }
            }
        }

        /// Let everybody waiting here go, at the same moment, and end the
        /// rendezvous.
        ///
        /// The listener stops too, so nothing can arrive afterwards: a
        /// [`Rendezvous::wait_for`] called after this one would report that
        /// the far end has gone rather than wait for a child that can no
        /// longer be accepted.
        fn release(&mut self) {
            assert!(
                !self.holding.is_empty(),
                "there is nobody at {} to release",
                self.path.display()
            );
            for mut held in std::mem::take(&mut self.holding) {
                // Writing says go; dropping the socket immediately afterwards
                // says the same thing to a child that has not read it yet, and
                // a child treats either as its release.
                let _ = held.write_all(b"go");
            }
            self.stop_listening();
        }

        /// End the accept loop.
        ///
        /// The thread is blocked in `accept`, so it needs one connection of
        /// our own to look at the flag at all; without that it would sit on a
        /// socket nobody will ever dial again for the rest of the run.
        fn stop_listening(&self) {
            self.closing
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&self.path);
        }
    }

    impl Drop for Rendezvous {
        fn drop(&mut self) {
            self.stop_listening();
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Wait at the line: block until the test that spawned this child releases
    /// it.
    ///
    /// The child half of [`Rendezvous`] for the children that stop between
    /// their own statements — after loading and mutating, before saving —
    /// rather than inside one of the windows [`pause_for_tests`] names.
    fn wait_to_be_released(store: &Path) {
        block_until_released(&rendezvous_path(store));
    }

    /// The environment variable that turns a re-run of this test binary into
    /// one of the concurrent savers. See
    /// [`two_processes_saving_different_features_both_land`].
    const CONCURRENT_SAVE: &str = "FORGECTL_TEST_CONCURRENT_SAVE";

    /// Two forgectl processes saving two *different* features into one store
    /// at the same moment must both land.
    ///
    /// This is the defect the per-save index exists for, and it is written
    /// with real processes rather than threads because that is the shape it
    /// actually has in the field: `workctl loop` holds one `Database` open
    /// across fifteen save points while spawning `forgectl` children against the
    /// same store, so two independent processes committing at the same
    /// millisecond is the ordinary case, not the exotic one.
    ///
    /// What it caught before the fix: every process staged into the *one*
    /// index the checkout has, and git does not wait for `index.lock` — it
    /// exits 128 — so most of these saves died at `git add`, and the ones that
    /// got as far as `git commit` swept whatever the others had staged into a
    /// commit whose subject named an unrelated command. Twelve concurrent
    /// saves produced zero surviving features.
    ///
    /// The children are re-entries of the test binary itself, filtered to this
    /// one test and switched into child mode by [`CONCURRENT_SAVE`]. They do
    /// all of their reading and mutating first and then wait at the
    /// [`Rendezvous`], so the part that races is the save and only the save —
    /// and because every one of them is *held* there, "everybody has loaded"
    /// is something this test knows rather than something it hopes.
    #[test]
    fn two_processes_saving_different_features_both_land() {
        // Child mode. Load, mutate, wait at the line, then save — and let a
        // failed save fail this process, which is what the parent reads.
        if let Ok(spec) = std::env::var(CONCURRENT_SAVE) {
            let (store, id) = spec
                .rsplit_once('|')
                .expect("the parent passes <store>|<id>");
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.add_feature(feature(id));

            wait_to_be_released(&store);
            db.save(&store).expect("the child's save must land");
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("concurrent-processes");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("seed"));
        db.save(&store).expect("the first save creates the store");

        let ids = ["p1", "p2", "p3", "p4"];
        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = Vec::new();
        for id in ids {
            let child = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "plan::tests::two_processes_saving_different_features_both_land",
                    "--test-threads",
                    "1",
                ])
                .env(CONCURRENT_SAVE, format!("{}|{}", store.display(), id))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the test binary must be re-runnable");
            children.push((id, child));
        }

        rendezvous.wait_for(&mut children);
        rendezvous.release();

        for (id, child) in children {
            let out = child.wait_with_output().expect("a child must be waitable");
            assert!(
                out.status.success(),
                "the save of {id} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // Both halves matter: the file has to be on disk *and* in the branch,
        // because the failure this replaces left files in one and not the
        // other and called that success.
        let tree = git::output(&store, &["ls-tree", "--name-only", "-r", "HEAD"])
            .expect("the plan branch must be readable");
        let back = Database::load(&store).expect("the store must load");
        for id in ids {
            assert!(
                tree.lines()
                    .any(|line| line == format!("features/{id}.yaml")),
                "features/{id}.yaml never reached the plan branch; it holds:\n{tree}"
            );
            assert!(
                back.features.contains_key(id),
                "the reloaded ledger has lost {id}"
            );
        }
        assert!(
            back.features.contains_key("seed"),
            "a concurrent save reverted a feature that was already committed"
        );
        assert_eq!(
            porcelain(&store),
            "",
            "the checkout must be clean afterwards, not carrying somebody's half-save"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file a human staged in the checkout is not ours to commit.
    ///
    /// The checkout is a directory a human can stand in — the design says so
    /// and the rollback is built around it — and the index is part of what
    /// they are standing in. Staging by pathspec and then committing with no
    /// pathspec fixed only the untracked half of that: `git commit` with
    /// nothing after it commits the *whole index*, so a `git add` a human had
    /// not finished, and a `git rm --cached` they were part way through,
    /// arrived in the next `forgectl set-risk` commit under its message. The
    /// `git rm --cached` case is the destructive one: it removes a live
    /// feature from the branch, and the documented recovery — delete the
    /// checkout, re-attach it from the bare repo — then makes the loss
    /// permanent.
    #[test]
    fn a_save_does_not_commit_what_a_human_staged() {
        let _guard = lock_process_env();
        let root = save_scratch("human-index");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.add_feature(feature("b"));
        db.save(&store).expect("the first save creates the store");

        // A human, half way through something of their own.
        put(&store, "NOTES.md", "what I am doing today\n");
        git::output(&store, &["add", "--", "NOTES.md"]).expect("the human stages their note");
        git::output(
            &store,
            &["rm", "--cached", "--quiet", "--", "features/b.yaml"],
        )
        .expect("the human starts unstaging a feature file");

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store).expect("the store must save");

        let named = git::output(&store, &["show", "--name-only", "--format=", "HEAD"])
            .expect("git show must work");
        let touched: Vec<&str> = named.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            touched,
            vec!["features/a.yaml"],
            "the commit must hold this save's own file and nothing a human staged:\n{named}"
        );

        assert!(
            git::succeeds(&store, &["cat-file", "-e", "HEAD:features/b.yaml"]),
            "a feature the human had merely unstaged has been deleted from the branch"
        );
        let status = porcelain(&store);
        assert!(
            status.contains("A  NOTES.md"),
            "the human's staged file must still be staged, not committed:\n{status}"
        );
        assert!(
            status.contains("D  features/b.yaml"),
            "the human's staging must be left exactly as they left it:\n{status}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save that runs inside a git hook writes to the plan store, not to the
    /// repository whose hook it is.
    ///
    /// `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` *override* `-C <dir>`,
    /// and every `git` a hook, a `git rebase -x` or a `git bisect run` spawns
    /// inherits them. So `forgectl set-risk` from a `post-commit` hook staged and
    /// committed the plan store's files into the **code** repository: the code
    /// repo gained a commit named after an forgectl command and was left holding a
    /// path it believed it tracked and could not find, while the plan store
    /// kept the write and never got the commit — with exit code 0 and no
    /// diagnostic anywhere.
    #[test]
    fn a_save_under_an_inherited_git_dir_still_writes_to_the_plan_store() {
        let _guard = lock_process_env();
        let root = save_scratch("hook-environment");
        let store = root.join("proj.plan");

        // The code repository whose hook we are pretending to be.
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "-b", "main", "."]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(code.join("README.md"), "code\n").unwrap();
        git::output(&code, &["add", "--", "README.md"]).unwrap();
        git::output(&code, &["commit", "-q", "-m", "the code repo's own commit"]).unwrap();
        let code_head = git::output(&code, &["rev-parse", "HEAD"]).unwrap();

        // Exactly what git puts in a hook's environment.
        std::env::set_var("GIT_DIR", code.join(".git"));
        std::env::set_var("GIT_WORK_TREE", &code);
        std::env::set_var("GIT_INDEX_FILE", code.join(".git/index"));
        let mut db = Database::new();
        db.add_feature(feature("a"));
        let created = db.save(&store);
        let mut db2 = Database::load(&store).unwrap_or_default();
        db2.add_feature(feature("b"));
        let second = db2.save(&store);
        std::env::remove_var("GIT_DIR");
        std::env::remove_var("GIT_WORK_TREE");
        std::env::remove_var("GIT_INDEX_FILE");
        created.expect("a save under a hook's environment must still create the store");
        second.expect("a save under a hook's environment must still commit");

        assert_eq!(
            git::output(&code, &["rev-parse", "HEAD"]).unwrap(),
            code_head,
            "the code repository has been committed to by a plan save"
        );
        assert_eq!(
            porcelain(&code),
            "",
            "the code repository has been left dirty by a plan save"
        );
        let tree = git::output(&store, &["ls-tree", "--name-only", "-r", "HEAD"]).unwrap();
        for wanted in ["features/a.yaml", "features/b.yaml"] {
            assert!(
                tree.lines().any(|line| line == wanted),
                "{wanted} never reached the plan branch; it holds:\n{tree}"
            );
        }
        assert_eq!(porcelain(&store), "", "the plan checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An `index.lock` in the checkout no longer stops a save.
    ///
    /// It used to be the single highest-traffic failure in the feature: every
    /// save staged into the checkout's one index, and git does not queue for
    /// that lock, so a competing forgectl process holding it for the few
    /// milliseconds of its own commit made ours fail outright. A save now
    /// stages into an index of its own, so the shared one is never taken and
    /// never waited for — a lock file left behind by a crashed process, which
    /// nothing in this feature is allowed to clean up, is no longer able to
    /// wedge the store either.
    #[test]
    fn a_held_index_lock_no_longer_stops_a_save() {
        let _guard = lock_process_env();
        let root = save_scratch("index-lock-irrelevant");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        // Exactly what a competing `forgectl merge-feature` held while it
        // committed, and exactly what a killed one leaves behind.
        let lock = worktree_git_dir(&store).join("index.lock");
        std::fs::write(&lock, "").unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store)
            .expect("a save must not need the checkout's shared index");
        assert_eq!(commits(&store), before + 1, "the save must have committed");

        std::fs::remove_file(&lock).unwrap();
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features["a"].problem, "a better problem");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Everything a save does between reading the store and calling
    /// [`reconcile`], performed exactly as `save` performs it, so that a test
    /// can put a concurrent event in the middle of it.
    ///
    /// The alternative is to reach the same states through `Database::save`,
    /// and for two of the four arms below there is no way to do that from
    /// outside: they need another process to act *between* this save's write
    /// and its failure, a window that is a millisecond wide and has no seam a
    /// test can hold open. What is simulated here is only the timing; every
    /// byte, file and git object involved is real, and the sequence is the
    /// one `save` runs, in order.
    struct HalfDoneSave {
        desired: BTreeMap<PathBuf, String>,
        published: Published,
        before: Inspection,
    }

    impl HalfDoneSave {
        /// Render `db`, work out what changed, inspect the paths and put the
        /// projection on disk — stopping where `write_and_commit` would go on
        /// to the sidecars and the commit.
        fn upto_the_commit(store: &Path, db: &Database, state: &mut StoreState) -> Self {
            let desired = schema::render(db, &completion_dates(store, db, state), &state.dormant)
                .expect("the projection must render");
            let change = Changes::between(&state.baseline, &desired);
            let before = Inspection::of(&change, store, &state.baseline);
            assert!(
                before.contested.is_empty(),
                "this fixture is for uncontested paths; the contest guard is tested elsewhere"
            );
            let mut published = Published::default();
            change
                .apply(store, &desired, &before, state, &mut published)
                .map_err(|failure| failure.message)
                .expect("the projection must reach the disk");
            HalfDoneSave {
                desired,
                published,
                before,
            }
        }

        /// The undo, with the failure a real commit would have reported.
        fn rolled_back(&self, store: &Path, state: &mut StoreState) -> String {
            self.reconciled(store, state, Failure::failed("the plan commit failed"))
        }

        /// The undo, with a failure of the caller's choosing — so that a test
        /// can say whether this save stopped because another process was
        /// demonstrably on one of its paths, which is the one thing
        /// [`reconcile`] treats differently.
        fn reconciled(&self, store: &Path, state: &mut StoreState, failure: Failure) -> String {
            reconcile(
                store,
                &self.published,
                &self.desired,
                &self.before,
                state,
                failure,
            )
            .message
        }
    }

    /// Move `relative` on the plan branch — to `text`, or out of the tree
    /// entirely — without touching the working file, and without needing the
    /// branch's ref lock.
    ///
    /// This is what another forgectl process looks like from the outside at
    /// the moment its commit lands: the branch has moved, the checkout has not
    /// caught up yet. It writes the loose ref by hand rather than calling
    /// `update-ref` so that it works even while a test is holding
    /// `refs/heads/plan.lock` to keep somebody else's commit from succeeding —
    /// which is exactly the situation
    /// `a_failed_save_does_not_delete_a_file_another_process_committed` needs.
    fn another_process_commits(store: &Path, relative: &str, text: Option<&str>) -> String {
        let tip = git::output(store, &["rev-parse", "HEAD"]).expect("the branch must have a tip");
        match text {
            Some(text) => {
                // `hash-object` reads a file rather than stdin, because the
                // shim gives every git it spawns `/dev/null` for stdin.
                let scratch = store.join(".another-process");
                std::fs::write(&scratch, text).unwrap();
                let blob = git::output(store, &["hash-object", "-w", "--", ".another-process"])
                    .expect("the blob must be writable");
                std::fs::remove_file(&scratch).unwrap();
                git::output(
                    store,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("100644,{blob},{relative}"),
                    ],
                )
                .expect("the index must take the blob");
            }
            None => {
                git::output(store, &["update-index", "--force-remove", "--", relative])
                    .expect("the index must drop the path");
            }
        }
        let tree = git::output(store, &["write-tree"]).expect("the tree must be writable");
        let commit = git::output(
            store,
            &[
                "commit-tree",
                &tree,
                "-p",
                &tip,
                "-m",
                "another process gets there first",
            ],
        )
        .expect("the commit must be writable");
        std::fs::write(
            paths::bare_dir(store).join("refs/heads/plan"),
            format!("{commit}\n"),
        )
        .expect("the branch must be movable");
        commit
    }

    /// Change one entry in a node-local sidecar the way a writer that never
    /// took the store's write lock would: read the JSON, edit it, and rename a
    /// fresh file over it.
    ///
    /// Not a contrivance, and worth being clear about why, because the obvious
    /// version of these tests — a second `db.save` — cannot work any more and
    /// its replacement must not be a weaker test wearing the same name. The
    /// write lock keeps two forgectl processes from ever being inside
    /// [`sidecar::publish`]'s read-modify-write window at the same time, so a
    /// second `save` here would queue behind the held child rather than race
    /// it. What can still be in that window is precisely what the lock does
    /// not exclude — an older `forgectl` build on the same machine, or anything
    /// else editing these files — which is the writer the compare-and-swap and
    /// the read-back are left guarding against, and this is one.
    ///
    /// The staged name deliberately does not look like `.{name}.{pid}.{n}.tmp`:
    /// that shape means "one of ours is publishing right now" to
    /// [`stages_in_flight`], and an outsider is not one of ours.
    fn another_process_records(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("{} must be readable: {e}", path.display()));
        let mut state: serde_json::Value =
            serde_json::from_str(&text).expect("a sidecar holds JSON");
        edit(&mut state);
        let staged = path.with_extension("outsider");
        std::fs::write(
            &staged,
            serde_json::to_string_pretty(&state).expect("the edit must re-render"),
        )
        .expect("the sidecar's directory must be writable");
        std::fs::rename(&staged, path).expect("the sidecar must be replaceable");
    }

    /// A rollback must not revert a file another process has taken over.
    ///
    /// The window is real and small: this save read the path, wrote it, and
    /// then failed — and in between, somebody else wrote it too. Their bytes
    /// are on disk now. Putting *our* remembered version back over them is not
    /// an undo of our work, it is a silent revert of theirs, and the message
    /// underneath used to call it "nothing was left behind". Three concurrent
    /// `set-handoff` commands on one feature ended with two processes
    /// reporting clean success and the final value on disk being neither of
    /// theirs but a third process's rollback bytes.
    #[test]
    fn a_rollback_leaves_a_file_another_process_has_rewritten_alone() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-defers-on-disk");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("x"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let (mut db, mut state) = load(&store).expect("the store must load");
        db.get_feature_mut("x").unwrap().problem = "ours".to_string();
        let half = HalfDoneSave::upto_the_commit(&store, &db, &mut state);

        // Another process, writing the same path after we did.
        let theirs = std::fs::read_to_string(store.join("features/x.yaml"))
            .unwrap()
            .replace("problem: 'ours'", "problem: 'theirs'");
        put(&store, "features/x.yaml", &theirs);

        let report = half.rolled_back(&store, &mut state);

        assert_eq!(
            std::fs::read_to_string(store.join("features/x.yaml")).unwrap(),
            theirs,
            "the rollback reverted another process's write"
        );
        assert!(
            report.contains("no longer holds what this save wrote"),
            "the rollback must say which file it left alone: {report}"
        );
        assert!(
            !report.contains("Nothing was left behind"),
            "the rollback claimed an undo it did not do: {report}"
        );
        assert_eq!(
            Database::load(&store).unwrap().features["x"].problem,
            "theirs"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback must not write over a commit that has already landed.
    ///
    /// Same window as above, one step further along: the other process wrote
    /// *and committed* — and then our disk write landed on top of theirs, so
    /// by content the file is still ours to undo. Restoring what we found
    /// would leave the checkout holding one thing and `refs/heads/plan`
    /// another, for ever: no later save reconciles them, because every save
    /// diffs its projection against what it read from *disk* and never against
    /// the branch, and the documented recovery — delete the checkout,
    /// re-attach it from the bare repo — then resolves it in the branch's
    /// favour, resurrecting a value the user was told had been rolled back.
    ///
    /// So the branch wins, and it is allowed to win only because the bytes
    /// being replaced are provably this save's own write. Compare
    /// `a_rollback_restores_the_disk_not_the_last_commit`, where the branch
    /// also disagrees with `prior` — because a human has an uncommitted edit
    /// in the checkout — and the branch must emphatically *not* win. What
    /// tells the two apart is a before-and-after of the branch's own blob,
    /// which is why [`Inspection`] records it.
    #[test]
    fn a_rollback_defers_to_a_commit_that_landed_while_it_ran() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-defers-to-branch");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("x"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");
        let committed = std::fs::read_to_string(store.join("features/x.yaml")).unwrap();

        let (mut db, mut state) = load(&store).expect("the store must load");
        db.get_feature_mut("x").unwrap().problem = "ours".to_string();
        let half = HalfDoneSave::upto_the_commit(&store, &db, &mut state);

        // Another process commits its own version of the same file. Our write
        // is still the one on disk, so by content the file is ours.
        let theirs = committed.replace("problem: 'the problem with x'", "problem: 'theirs'");
        another_process_commits(&store, "features/x.yaml", Some(&theirs));

        let report = half.rolled_back(&store, &mut state);

        assert_eq!(
            std::fs::read_to_string(store.join("features/x.yaml")).unwrap(),
            theirs,
            "the checkout was left disagreeing with the plan branch"
        );
        assert!(
            report.contains("was committed to the plan branch by another process"),
            "the rollback must say it deferred to the branch: {report}"
        );
        assert!(
            !report.contains("Nothing was left behind"),
            "the rollback claimed an undo it did not do: {report}"
        );

        // And the next save from this same database is refused for that
        // entity rather than quietly rendering our version over theirs.
        db.get_feature_mut("x").unwrap().problem = "ours again".to_string();
        let err = crate::plan::save(&store, &db, &mut state)
            .expect_err("the entity another process took over must be contested");
        assert!(
            err.contains("features/x.yaml"),
            "the refusal must name the file: {err}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same rule when the other process's commit *removed* the file: the
    /// checkout follows the branch rather than resurrecting a path the branch
    /// no longer has.
    ///
    /// This is the archive move seen from the losing side — another process
    /// archived the entity, so `features/x.yaml` is gone from the branch and
    /// its content lives under `archive/`. Putting the file back here would
    /// leave the same id in two places at once, which is precisely the state
    /// `Changes::minus_contested` exists to prevent on the way in.
    #[test]
    fn a_rollback_follows_the_branch_when_another_process_removed_the_file() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-follows-a-removal");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("x"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let (mut db, mut state) = load(&store).expect("the store must load");
        db.get_feature_mut("x").unwrap().problem = "ours".to_string();
        let half = HalfDoneSave::upto_the_commit(&store, &db, &mut state);

        another_process_commits(&store, "features/x.yaml", None);

        let report = half.rolled_back(&store, &mut state);

        assert!(
            !store.join("features/x.yaml").exists(),
            "the rollback put back a file the branch no longer has"
        );
        assert!(
            report.contains("was removed from the plan branch by another process"),
            "the rollback must say why the file is gone: {report}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback does not touch the checkout's index, because a human's
    /// staging lives there and none of this save's does.
    ///
    /// The undo used to start with `git reset --quiet -- <this save's paths>`,
    /// from the days when a save staged into the checkout's one shared index.
    /// It stages into an index of its own now, so that reset had nothing of
    /// ours left to unstage — but it still had somebody else's. A human part
    /// way through a rename has run `git rm --cached features/a.yaml`, which
    /// stages a deletion and leaves the working file exactly as we loaded it,
    /// so nothing marks that path contested and an unrelated `forgectl set-risk`
    /// happily writes it. When that save then failed, the reset put the index
    /// entry back and their half-finished work was gone, with no message about
    /// it at all — the same promise `TemporaryIndex` exists to keep, broken
    /// from the other end.
    #[test]
    fn a_rollback_leaves_a_humans_staging_alone() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-keeps-staging");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("a"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");
        let committed = std::fs::read_to_string(store.join("features/a.yaml")).unwrap();

        // A human, part way through a rename they have not finished.
        git::output(
            &store,
            &["rm", "--cached", "--quiet", "--", "features/a.yaml"],
        )
        .expect("the human unstages a feature file");

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "an agent's idea".to_string();
        refuse_every_commit(&store);
        let err = db
            .save(&store)
            .expect_err("the blocked ref refuses the commit");
        allow_commits_again(&store);
        assert!(
            err.contains("Nothing was left behind"),
            "the rollback is clean here and must say so: {err}"
        );

        let status = porcelain(&store);
        assert!(
            status.contains("D  features/a.yaml"),
            "the rollback destroyed a human's staged deletion:\n{status}"
        );
        assert_eq!(
            std::fs::read_to_string(store.join("features/a.yaml")).unwrap(),
            committed,
            "the working file must still be back the way this save found it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The environment variable that turns a re-run of this test binary into
    /// the save that loses. See
    /// [`a_failed_save_does_not_delete_a_file_another_process_committed`].
    const OVERTAKEN_SAVE: &str = "FORGECTL_TEST_OVERTAKEN_SAVE";

    /// A save that fails must not delete the file another process just
    /// committed — in a real process, against a real branch.
    ///
    /// This is the shape the reviewer reproduced ten times out of ten: four
    /// concurrent `forgectl add-feature dup`, every round ending with
    /// `features/dup.yaml` absent from both the working tree and the ledger
    /// while an average of 1.7 of the four processes printed "Added feature
    /// dup" and exited 0. The mechanism is `prior[features/dup.yaml] = None` —
    /// this save's inspection ran before the winner's write, so as far as it
    /// knows it created that file out of nothing — and a rollback that
    /// believed it therefore called `remove_file` on the winner's committed
    /// work. The branch kept the file, the checkout lost it, `git status`
    /// showed ` D` for ever, and re-attaching the checkout from the bare
    /// repo — the documented recovery — could as easily settle it the
    /// checkout's way, at which point a live feature is gone from the ledger
    /// permanently.
    ///
    /// The choreography is the fiddly part, and every piece of it is load
    /// bearing:
    ///
    /// - The child is a real process, because that is the shape this has in
    ///   the field, and because the two saves must genuinely overlap: the
    ///   child's inspection has to run before the branch moves and its
    ///   rollback after.
    /// - The child is held at [`PAUSE_BEFORE_COMMITTING`], so this test owns
    ///   the moment the branch moves: the child's inspection and its write are
    ///   behind it, its commit is in front of it, and it cannot take a step in
    ///   either direction until it is released. That replaced a
    ///   `core.filesRefLockTimeout` of two seconds and a poll for
    ///   `features/dup.yaml`, which between them asked the child to be slower
    ///   than this test rather than making it wait for it.
    /// - `refs/heads/plan.lock` is still planted before the child starts, and
    ///   still for the same reason: the child's commit has to *fail*, on the
    ///   far side of its write, which is the half a rollback exists for.
    ///   `core.filesRefLockTimeout` is zero so that it fails at once — with
    ///   the release now doing the ordering, nothing is waiting on that lock.
    /// - The winner's commit moves the branch by writing the loose ref
    ///   directly, because the ref lock is deliberately still held.
    ///
    /// The winner's file content differs from the child's on purpose, twice
    /// over: it proves the checkout ends up holding the *branch's* bytes
    /// rather than merely surviving, and it keeps the child's second attempt
    /// from noticing that the branch already holds its exact tree and
    /// reporting success.
    #[test]
    fn a_failed_save_does_not_delete_a_file_another_process_committed() {
        // Child mode: the save that loses. It must fail — its commit is
        // blocked — and it must fail honestly.
        if let Ok(store) = std::env::var(OVERTAKEN_SAVE) {
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.add_feature(feature("dup"));
            db.default_branch = NO_TRUNK.to_string();

            let err = db
                .save(&store)
                .expect_err("the child's commit is blocked and its save must fail");
            assert!(
                err.contains("was committed to the plan branch by another process"),
                "the rollback must report what it deferred to: {err}"
            );
            assert!(
                !err.contains("Nothing was left behind"),
                "the rollback claimed an undo it did not do: {err}"
            );
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("overtaken-rollback");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("seed"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        // Fail the child's commit rather than merely delaying it, and fail it
        // the instant it is attempted: the child is held until this test has
        // moved the branch, so nothing is left for a timeout to arrange.
        git::output(&store, &["config", "core.filesRefLockTimeout", "0"])
            .expect("the store's config must be writable");
        refuse_every_commit(&store);

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the losing save",
            race_child(
                &exe,
                "plan::tests::a_failed_save_does_not_delete_a_file_another_process_committed",
                OVERTAKEN_SAVE,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_COMMITTING),
            ),
        )];

        // Arriving means the child's inspection is behind it, its projection
        // is on the disk, and its commit has not started.
        rendezvous.wait_for(&mut children);

        let written = store.join("features/dup.yaml");
        let theirs = std::fs::read_to_string(&written)
            .expect("the held child must have written its feature file")
            .replace("the problem with dup", "the winner got here first");
        another_process_commits(&store, "features/dup.yaml", Some(&theirs));
        rendezvous.release();

        let [(_, child)] = children;
        let out = child.wait_with_output().expect("a child must be waitable");
        allow_commits_again(&store);
        assert!(
            out.status.success(),
            "the losing save did not behave:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        assert_eq!(
            std::fs::read_to_string(&written).unwrap(),
            theirs,
            "the failed save deleted or reverted the file the winner committed"
        );
        assert_eq!(
            porcelain(&store),
            "",
            "the checkout must agree with the branch afterwards"
        );
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(
            back.features["dup"].problem, "the winner got here first",
            "the winner's feature is not the one the ledger holds"
        );
        assert!(
            back.features.contains_key("seed"),
            "the seed feature was lost as well"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- The write-time half of the concurrency guard ---

    /// Names the store, and puts a child re-entry of this test binary into the
    /// role of the save whose write is overtaken. See [`race_child`].
    const LATE_CONTENTION: &str = "FORGECTL_TEST_LATE_CONTENTION";

    /// Spawn a child re-entry of this test binary, running `test` and nothing
    /// else, in the child mode `variable` switches on and stopped inside the
    /// window `pause` names.
    ///
    /// The child is a real, separate process doing a real save against the
    /// same store — not a thread, and not a hand-written interleaving of the
    /// steps. What is arranged is only *when* it is inside the window under
    /// test, because that window is a few microseconds wide and waiting for a
    /// concurrent writer to land in it by luck is a test that passes forty-nine
    /// runs in fifty and gets deleted by whoever sees the fiftieth.
    fn race_child(
        exe: &Path,
        test: &str,
        variable: &str,
        store: &Path,
        pause: &str,
    ) -> std::process::Child {
        std::process::Command::new(exe)
            .args(["--exact", test, "--test-threads", "1", "--nocapture"])
            .env(variable, store.as_os_str())
            .env(TEST_PAUSE, pause)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the test binary must be re-runnable")
    }

    /// Wait for a race child and hand back what it printed, insisting it
    /// passed its own assertions.
    fn expect_child_to_pass(child: std::process::Child, what: &str) {
        let out = child.wait_with_output().expect("a child must be waitable");
        assert!(
            out.status.success(),
            "{what}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A save whose conflict check passed and whose write was overtaken before
    /// it landed must refuse, not overwrite.
    ///
    /// The defect: `Inspection::of` scanned, and `Changes::apply` wrote
    /// milliseconds later, with nothing in between re-asking the question. Any
    /// process writing in that gap was invisible. Three concurrent `forgectl
    /// set-handoff x` processes against one feature measured out exactly as
    /// that predicts — two of them exiting 0 with no refusal and no error, two
    /// commits touching `features/x.yaml` with different values for the same
    /// field, and only one of those values able to exist. Neither process was
    /// told, and nothing anywhere records that the other change was ever asked
    /// for.
    ///
    /// The child here is the losing process, and it is a real one: it loads,
    /// mutates, and stops between its conflict check and its write while a
    /// second writer changes the same feature and commits it. The child then
    /// has to notice.
    ///
    /// That second writer is deliberately **not** another forgectl process any
    /// more, because it no longer can be: the store's write lock is held
    /// across the whole of the child's save, so a `db.save` here would wait
    /// for the child rather than overlap it. The writers still able to be
    /// inside this window are the ones an advisory lock does not exclude — a
    /// human's editor, a hand-typed `git -C <store>`, an older `forgectl` — and
    /// this test is one of them. That is the whole reason this guard survives
    /// the lock instead of being retired by it.
    ///
    /// What the child must NOT do is the thing it used to do: write `CHILD`
    /// over the committed `PARENT`, commit that on the rebuilt tip, and report
    /// success.
    #[test]
    fn a_write_overtaken_after_the_conflict_check_refuses_instead_of_replacing() {
        if let Ok(store) = std::env::var(LATE_CONTENTION) {
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.features
                .get_mut("x")
                .expect("the seed feature must be there")
                .agent_handoff = "CHILD".to_string();

            let err = db
                .save(&store)
                .expect_err("a save overtaken between its check and its write must refuse");
            assert!(
                err.contains("features/x.yaml") && err.contains("between"),
                "the refusal must name the path and say when it happened: {err}"
            );
            assert!(
                err.contains("re-run this command"),
                "a refusal owes the caller the remedy: {err}"
            );
            assert_eq!(
                db.last_save_outcome(),
                SaveOutcome::Refused,
                "losing a race is a refusal, not a broken store"
            );
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("overtaken-write");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        let mut x = feature("x");
        x.agent_handoff = "SEED".to_string();
        seed.add_feature(x);
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the overtaken save",
            race_child(
                &exe,
                "plan::tests::a_write_overtaken_after_the_conflict_check_refuses_instead_of_replacing",
                LATE_CONTENTION,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_WRITING),
            ),
        )];
        rendezvous.wait_for(&mut children);

        // The winner is a writer that never took the store's write lock, and
        // it has to be one: the lock is what keeps a second *forgectl* process
        // out of this window altogether, so a `db.save` here would queue
        // behind the held child instead of racing it. Who is left in the
        // window is exactly who guard 2 is for — a human's editor, a
        // hand-typed `git -C <store>`, an older build — and this is one of
        // them, writing the file and committing what it wrote.
        let theirs = std::fs::read_to_string(store.join("features/x.yaml"))
            .expect("the seed feature file must be there")
            .replace("SEED", "PARENT");
        std::fs::write(store.join("features/x.yaml"), &theirs)
            .expect("the checkout must be writable");
        another_process_commits(&store, "features/x.yaml", Some(&theirs));
        rendezvous.release();

        let [(_, child)] = children;
        expect_child_to_pass(child, "the overtaken save did not refuse");

        let on_disk = std::fs::read_to_string(store.join("features/x.yaml"))
            .expect("features/x.yaml must still be there");
        assert!(
            on_disk.contains("PARENT") && !on_disk.contains("CHILD"),
            "the overtaken save wrote over the committed change:\n{on_disk}"
        );
        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must still track the feature");
        assert!(
            committed.contains("PARENT") && !committed.contains("CHILD"),
            "the branch holds the overtaken save's value:\n{committed}"
        );
        assert_eq!(
            porcelain(&store),
            "",
            "the refused save left something behind in the checkout"
        );
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(
            back.features["x"].agent_handoff, "PARENT",
            "the reloaded ledger does not hold the value that won"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- The sidecars' compare-and-swap ---

    /// Names the store for the child that pauses inside its `derived.json`
    /// merge.
    const DERIVED_RACE: &str = "FORGECTL_TEST_DERIVED_RACE";

    /// Names the store for the child that pauses inside its `local.json`
    /// merge.
    const LOCAL_RACE: &str = "FORGECTL_TEST_LOCAL_RACE";

    /// A sidecar entry written while another process was merging must survive
    /// that process's write.
    ///
    /// This is the lost update the three-way merge did *not* fix. The merge
    /// answers "which entries are mine to write"; it says nothing about when,
    /// and read-merge-render-rename is a read-modify-write with a window in
    /// the middle. That protected the long-lived process it was written for
    /// and did nothing at all for the shape this store actually runs — several
    /// short-lived `forgectl` children at once, which is the whole `workctl`/sync
    /// fan-out. Ten concurrent `forgectl set-branch` processes lost nine of the
    /// ten branch shas in every round, each exiting 0, with no message and no
    /// git subprocess anywhere near it. The same code path carries the claim
    /// lease, so the same window is six agents each told they hold `f1` and
    /// one record on disk saying otherwise.
    ///
    /// Both saves here are empty-change-set saves — `branch_sha` is derived
    /// state and is in no plan file — so this exercises the path a sync takes,
    /// where the sidecar merge is the *only* concurrency guard there is.
    ///
    /// The child stops between reading `derived.json` and publishing its merge
    /// of it, and a writer that did not take the store's write lock records a
    /// different feature's sha in that gap — see [`another_process_records`]
    /// for why an unlocked writer is now the only kind that can be there. The
    /// child's merge is then computed from bytes that are no longer on disk,
    /// and it must notice and redo it rather than rename over them.
    #[test]
    fn a_derived_entry_written_during_a_merge_survives_it() {
        if let Ok(store) = std::env::var(DERIVED_RACE) {
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.features
                .get_mut("a")
                .expect("feature a must be there")
                .branch_sha = Some("CHILD-SHA".to_string());
            db.save(&store).expect("the child's sidecar save must land");
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("derived-race");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("a"));
        seed.add_feature(feature("b"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the child merging derived.json",
            race_child(
                &exe,
                "plan::tests::a_derived_entry_written_during_a_merge_survives_it",
                DERIVED_RACE,
                &store,
                &rendezvous.pause(&format!("{PAUSE_INSIDE_SIDECAR}-derived.json")),
            ),
        )];
        rendezvous.wait_for(&mut children);

        // A writer that never took the store's write lock — see
        // [`another_process_records`] for why that is the only kind that can
        // still be here.
        another_process_records(&sidecar::derived_path(&store), |state| {
            state["features"]["b"] = serde_json::json!({ "branch_sha": "OTHER-SHA" });
        });
        rendezvous.release();

        let [(_, child)] = children;
        expect_child_to_pass(child, "the child's sidecar save failed");

        let back = Database::load(&store).expect("the store must load");
        assert_eq!(
            back.features["a"].branch_sha.as_deref(),
            Some("CHILD-SHA"),
            "the child's own entry did not survive its own save"
        );
        assert_eq!(
            back.features["b"].branch_sha.as_deref(),
            Some("OTHER-SHA"),
            "the entry written while the child was merging was renamed away by it"
        );
        assert_eq!(
            commits(&store),
            2,
            "a derived-only save must not reach git at all"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same window, on the file that nothing rebuilds.
    ///
    /// `local.json` holds every flow, every execution transcript, the vendors
    /// and the sandbox. It is in no tree, on no ref and in no commit, and
    /// there is no second copy of it anywhere — which is why it gets the
    /// all-or-nothing write and the refusal-rather-than-overwrite treatment
    /// everywhere else in this module. A lost update here is not a stale cache
    /// entry a sync rebuilds; it is a record that never existed. And this is
    /// the file the write lock protects *least*, because it is the one a human
    /// is most likely to have moved aside and put back by hand.
    #[test]
    fn a_local_entry_written_during_a_merge_survives_it() {
        if let Ok(store) = std::env::var(LOCAL_RACE) {
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.remediation_attempts.insert("child".to_string(), 7);
            db.save(&store).expect("the child's sidecar save must land");
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("local-race");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("a"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the child merging local.json",
            race_child(
                &exe,
                "plan::tests::a_local_entry_written_during_a_merge_survives_it",
                LOCAL_RACE,
                &store,
                &rendezvous.pause(&format!("{PAUSE_INSIDE_SIDECAR}-local.json")),
            ),
        )];
        rendezvous.wait_for(&mut children);

        // The same outsider, on the file nothing rebuilds.
        another_process_records(&sidecar::local_path(&store), |state| {
            state["remediation_attempts"]["other"] = serde_json::json!(3);
        });
        rendezvous.release();

        let [(_, child)] = children;
        expect_child_to_pass(child, "the child's sidecar save failed");

        let back = Database::load(&store).expect("the store must load");
        assert_eq!(
            back.remediation_attempts.get("child"),
            Some(&7),
            "the child's own entry did not survive its own save"
        );
        assert_eq!(
            back.remediation_attempts.get("other"),
            Some(&3),
            "the entry written while the child was merging was renamed away by it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Which side of the retryable line each refusal falls on.
    ///
    /// `Database::save` returns one `Result<(), String>` for everything, and
    /// its signature is pinned, so the difference between "somebody beat you
    /// to it, run that again" and "this store cannot be written until a human
    /// does something" is carried out of band on `StoreState`. This pins the
    /// classification itself, because it is the thing `forgectl` and `workctl`
    /// turn into an exit code and the thing a caller decides whether to retry
    /// on: getting it backwards would either send a script into a loop
    /// re-running an impossible command, or make it give up on a race it would
    /// have won on the second try.
    #[test]
    fn a_contested_save_is_retryable_and_an_unwritable_store_is_not() {
        let _guard = lock_process_env();
        let root = save_scratch("outcomes");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.default_branch = NO_TRUNK.to_string();
        db.save(&store).expect("the first save creates the store");
        assert_eq!(
            db.last_save_outcome(),
            SaveOutcome::Saved,
            "a save that landed must not read as a failure"
        );

        let mut long_running = Database::load(&store).expect("the store must load");
        let mut other = Database::load(&store).expect("the store must load");
        other.get_feature_mut("x").unwrap().problem = "theirs".to_string();
        other.save(&store).expect("the other process saves");

        long_running.get_feature_mut("x").unwrap().problem = "stale".to_string();
        long_running
            .save(&store)
            .expect_err("clobbering a concurrent write must be refused");
        assert_eq!(
            long_running.last_save_outcome(),
            SaveOutcome::Refused,
            "losing a race is the retryable kind"
        );

        // A file from a forgectl newer than this one. The store still loads —
        // a version bump must never make a plan unreadable — but writing it
        // back at our version would drop whatever we could not parse, so it is
        // read-only until somebody upgrades. Re-running does not upgrade
        // anything.
        let newer = std::fs::read_to_string(store.join("features/x.yaml"))
            .expect("the feature file must be there")
            .replace("format_version: 1", "format_version: 99");
        std::fs::write(store.join("features/x.yaml"), newer).expect("the store must be writable");

        let mut poisoned = Database::load(&store).expect("a newer file must still load");
        poisoned.get_feature_mut("x").unwrap().problem = "ours".to_string();
        poisoned
            .save(&store)
            .expect_err("a store holding a newer file must not be written");
        assert_eq!(
            poisoned.last_save_outcome(),
            SaveOutcome::Failed,
            "a store this build must not write is not fixed by running the command again"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Names the store and the feature for one member of the fan-outs below.
    const SIDECAR_FANOUT: &str = "FORGECTL_TEST_SIDECAR_FANOUT";

    /// Start one member of the fan-out: a re-entry of this test binary in the
    /// child mode [`SIDECAR_FANOUT`] names, which records one feature's branch
    /// sha and saves — a change set that is empty in the plan files and lands
    /// entirely in `derived.json`.
    ///
    /// `pause` is `None` for a member left to collide however it collides, and
    /// `Some` for a member a test means to hold *inside* its own save.
    fn fanout_child(
        exe: &Path,
        store: &Path,
        id: &str,
        pause: Option<&str>,
    ) -> std::process::Child {
        let mut command = std::process::Command::new(exe);
        command
            .args([
                "--exact",
                "plan::tests::ten_concurrent_processes_lose_no_derived_state",
                "--test-threads",
                "1",
            ])
            .env(SIDECAR_FANOUT, format!("{}|{}", store.display(), id))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(pause) = pause {
            command.env(TEST_PAUSE, pause);
        }
        command
            .spawn()
            .expect("the test binary must be re-runnable")
    }

    /// What the ten children of a fan-out wrote, read back from `store`, and
    /// which of them is missing.
    fn lost_by_the_fanout<'a>(store: &Path, ids: &'a [String]) -> Vec<&'a String> {
        let back = Database::load(store).expect("the store must load");
        ids.iter()
            .filter(|id| back.features[*id].branch_sha.as_deref() != Some(&format!("SHA-{id}")))
            .collect()
    }

    /// Wait for a whole fan-out, insisting every member's own save succeeded.
    fn expect_the_fanout_to_pass(children: Vec<(String, std::process::Child)>) {
        for (id, child) in children {
            let out = child.wait_with_output().expect("a child must be waitable");
            assert!(
                out.status.success(),
                "the save of {id} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// Seed a store with the ten features one fan-out writes.
    fn fanout_store(root: &Path) -> (PathBuf, Vec<String>) {
        let store = root.join("proj.plan");
        let ids: Vec<String> = (1..=10).map(|n| format!("f{n}")).collect();
        let mut seed = Database::new();
        for id in &ids {
            seed.add_feature(feature(id));
        }
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");
        (store, ids)
    }

    /// Ten short-lived processes writing ten different features' derived state
    /// at once must lose none of it.
    ///
    /// This is the reviewer's own measurement, run as a test, and it is the
    /// one that says whether the guarantee is real rather than merely
    /// narrower. Nothing here is forced: no pause, no rendezvous inside the
    /// save, no injected failure. Ten real processes are released together and
    /// left to collide however they collide, which is precisely the shape
    /// `workctl`'s fan-out and every `forgectl` sync produce all day.
    ///
    /// Before the read-back, this lost nine of the ten branch shas in every
    /// round — with every process exiting 0, no message anywhere, and no git
    /// subprocess involved, because a derived-only save never reaches git.
    /// Adding only a compare-and-swap on the publish still lost six to eight
    /// of the ten, which is the measurement that says something more than a
    /// narrower window is needed: ten processes started together run the same
    /// code at the same speed and arrive at the check *in phase*, so the
    /// interleaving it catches is the one that does not happen.
    ///
    /// # Why it went on flaking: what was measured, and what that settles
    ///
    /// Even with the read-back this stayed flaky under oversubscription and
    /// was the last of the concurrency tests that was. The spec recorded it:
    /// six concurrent copies of this binary under twenty-four busy-loops on a
    /// sixteen-core box failed five of thirty-six runs, and none at
    /// `--test-threads 8`.
    ///
    /// **That failure was never reproduced on this box, in either
    /// build**, and everything below has to be read against that.
    /// Thirty-six runs in the same shape pass now — and so do thirty-six runs
    /// of a build with `lock::hold` stubbed out to hand back an unheld guard.
    /// On this box, at this load, passing runs cannot tell the two builds
    /// apart, so no run count settles anything and reaching for a bigger one
    /// would not have helped.
    ///
    /// What *can* be told apart is the contention, by watching the children
    /// rather than counting the runs. Timestamping entry to and exit from
    /// `sidecar`'s `publish` in every child separates the two builds every
    /// time. With the lock stubbed out, all ten enter within five milliseconds
    /// of each other and the last leaves a hundred and sixty milliseconds
    /// after the first entered; twenty-five runs produced upwards of six
    /// hundred publishes abandoned because the bytes they merged from had
    /// already been replaced, and over a hundred entries that were published,
    /// overwritten by another writer, and put back by the read-back repair.
    /// With the lock, the same twenty-five runs produce not one of either, and
    /// in the run whose spans were timestamped no two of the ten publishes
    /// overlapped at all.
    ///
    /// That is enough to answer half of what the spec asked between — a
    /// genuine contention limit in the store, or a fixture that cannot survive
    /// its own concurrency. The fixture is sound, and that is measured, not
    /// inferred: the ten writers really do collide on one file, and their
    /// entries are written and then overwritten — not never written, and not
    /// rolled back — so what kept this test green before the lock was the
    /// read-back repair winning every one of those races.
    ///
    /// The other half is inference and is worth labelling as such. The repair
    /// is the part of this that oversubscription can plausibly reach:
    /// `sidecar`'s `settle` waits out an observable quiet before reading back,
    /// and a process that is not being scheduled turns a wait for the store to
    /// go quiet into a wait that expires. Plausibly — nobody caught it
    /// happening, because no failing run was reproduced to catch it in.
    ///
    /// So: the store's write lock removes the collision rather than improving
    /// the repair. Held across the whole of [`save`], the empty-change-set
    /// path included, it admits the ten writers one at a time and leaves the
    /// repair with nothing to repair — which removes the only mechanism by
    /// which this test has ever been observed to lose an entry. That is
    /// consistent with the lock being what closed the five failures the spec
    /// recorded. It is not proof of it, and this box cannot produce that proof
    /// in either direction.
    ///
    /// # What it is still worth
    ///
    /// Not what it used to be worth. It is no longer the only thing between
    /// this store and a lost entry, and — as the run counts above show — it is
    /// no longer able to fail on demand when the mechanism is taken away. What
    /// it still says, and what nothing else says, is that the guarantee holds
    /// for ten *real* processes with nothing about their interleaving forced:
    /// that is the end-to-end measurement, and a test that forces an ordering
    /// cannot make it. That the lock is what it now rests on is pinned
    /// deterministically next door, in
    /// [`a_sidecar_only_save_holds_the_lock_while_it_publishes`].
    #[test]
    fn ten_concurrent_processes_lose_no_derived_state() {
        if let Ok(spec) = std::env::var(SIDECAR_FANOUT) {
            let (store, id) = spec
                .rsplit_once('|')
                .expect("the parent passes <store>|<id>");
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.features
                .get_mut(id)
                .expect("the child's feature must be there")
                .branch_sha = Some(format!("SHA-{id}"));

            // Everything above is done before anybody is released, so what
            // races is the save and only the save.
            wait_to_be_released(&store);
            db.save(&store).expect("the child's sidecar save must land");
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("sidecar-fanout");
        let (store, ids) = fanout_store(&root);
        let before = commits(&store);

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children: Vec<(String, std::process::Child)> = ids
            .iter()
            .map(|id| (id.clone(), fanout_child(&exe, &store, id, None)))
            .collect();

        rendezvous.wait_for(&mut children);
        rendezvous.release();
        expect_the_fanout_to_pass(children);

        let lost = lost_by_the_fanout(&store, &ids);
        assert!(
            lost.is_empty(),
            "{} of {} concurrent writes were lost: {:?}",
            lost.len(),
            ids.len(),
            lost
        );
        assert_eq!(
            commits(&store),
            before,
            "derived state must never reach git, however many processes write it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save whose change set is empty holds the store shut for as long as it
    /// is *writing* its sidecars, not merely for as long as it takes to
    /// acquire — and that, not the sidecar's read-back repair, is why the
    /// fan-out above now loses nothing.
    ///
    /// **The defeat only this test catches.** In [`attempt`], the
    /// empty-change-set return hands off to `sidecar::write` with the guard
    /// [`save`] took still alive. The comment sitting on that return is where
    /// the wrong idea about it comes from: it says the concurrency guard for
    /// this path is the per-entry one inside the write, which is true and is
    /// not the whole of it. Act on the half — release the store's guard on the
    /// line before the hand-off — and the *acquire* is untouched, so every
    /// neighbour still passes. Measured: with that release inserted,
    /// `cargo test -p forge-core --lib` reported 351 passed and 1 failed, the
    /// one being this test, and the rest of the workspace passed unchanged.
    /// Re-run alone against that same build it failed three times of three.
    ///
    /// Why the neighbours cannot see it, which is worth stating rather than
    /// assuming:
    ///
    /// - [`a_save_with_nothing_to_commit_still_waits_for_the_lock`] pins the
    ///   *acquire* on this same empty-change-set path, but its holder is
    ///   [`hold_on_another_thread`] — a bare [`lock::hold`], not a save — so
    ///   what [`save`] does with its own guard cannot reach it.
    /// - [`a_second_writer_waits_for_the_first_rather_than_writing_past_it`]
    ///   and [`a_killed_holder_frees_the_lock_and_leaves_its_work_to_be_found`]
    ///   do hold from inside a real save, but they hold at
    ///   [`PAUSE_BEFORE_COMMITTING`], which lives in `write_and_commit` — on
    ///   the far side of the empty-change-set return. Only a save with
    ///   something to commit ever arrives there.
    ///
    /// So the holder here has to be what it is: a real process making a real
    /// sidecar-only save, stopped inside `sidecar`'s `publish` itself. It is
    /// one member of the fan-out above, started by the same [`fanout_child`],
    /// so what is being held is the empty change set that every sync, claim
    /// and CI record produces. Both halves are asserted —
    /// this process refused while the child is inside `publish`, and the
    /// child's own entry landing once it is let go — and the refusal is the
    /// discriminating half: a store with no exclusion in it at all would
    /// satisfy the second.
    ///
    /// **One child and not ten.** This began as the whole fan-out held on one
    /// member, on the theory that the other nine queued behind it and that
    /// their draining was a second thing being asserted. Instrumented — a
    /// `try_wait` sweep over the other nine at the moment the held one is
    /// reached, twenty consecutive runs — the number still running was 0,
    /// 1, 3, 4, 5, 7, 8 or 9 depending on the run, and was zero in four of the
    /// twenty. There is no reliable queue there, so the nine bought nine
    /// spawns and no assertion. The held child is the whole of the evidence,
    /// and it is all that is spawned now.
    ///
    /// The establishing save is not decoration: run uncontended, this
    /// database's change set has to actually be empty, or the guard being
    /// queued for below would be the one on a path this test is not about.
    #[test]
    fn a_sidecar_only_save_holds_the_lock_while_it_publishes() {
        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("sidecar-only-lock");
        let (store, ids) = fanout_store(&root);
        let before = commits(&store);
        let written = &ids[..1];

        // The writer the store is asked about below, and the establishing half
        // of the question it is asked.
        let idle = Database::load(&store).expect("the store must load");
        idle.save(&store)
            .expect("a save with nothing to commit must still succeed");
        assert_eq!(
            commits(&store),
            before,
            "this save was supposed to have an empty change set, and it committed"
        );

        let mut gate = Rendezvous::beside(&store);
        // A second meeting point, because one cannot serve both halves: the
        // child stops at `gate` *before* its save and inside `mid_save`
        // *during* it, and releasing a rendezvous ends it.
        let mut mid_save = Rendezvous::beside(&root.join("mid-save"));
        let held_at = mid_save.pause(&format!("{PAUSE_INSIDE_SIDECAR}-derived.json"));

        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = vec![(
            written[0].clone(),
            fanout_child(&exe, &store, &written[0], Some(&held_at)),
        )];

        gate.wait_for(&mut children);
        let held = children[0].1.id();
        gate.release();

        // Returns when the child is inside `publish`, which it reaches through
        // `sidecar::write`, which it reaches through `save` — which took the
        // store's guard on the way in and, if this test is passing, has not
        // let go of it.
        mid_save.wait_for(&mut children);

        let report = idle
            .save(&store)
            .expect_err("a store somebody is inside must not be written past");
        assert!(
            report.contains(&format!("pid {held}")),
            "the refusal must name the sidecar-only writer it queued behind ({held}): {report}"
        );
        assert_eq!(
            idle.last_save_outcome(),
            SaveOutcome::Refused,
            "queueing behind a live writer is retryable, not a broken store"
        );

        mid_save.release();
        expect_the_fanout_to_pass(children);

        let lost = lost_by_the_fanout(&store, written);
        assert!(
            lost.is_empty(),
            "the held writer's own entry never landed: {lost:?}"
        );
        assert_eq!(
            commits(&store),
            before,
            "nothing in this test ever had anything to commit"
        );
        assert_eq!(
            divergence(&store),
            "",
            "the checkout must be clean after both writers have queued through it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- The branch as the arbiter: same-entity contention ---

    /// Names the store and this child's value for the fan-outs below, as
    /// `<store>|<value>`.
    const SAME_ENTITY: &str = "FORGECTL_TEST_SAME_ENTITY";

    /// Load, wait at the line, save, and exit with the code a real forgectl
    /// would have exited with.
    ///
    /// The exit code is the whole point of the shape: these tests are about
    /// what a *caller* is told, and a caller is told an integer. `save`
    /// returning an error and `last_save_outcome` saying `Refused` is what
    /// `forgectl` turns into 4, so the children do the same translation and the
    /// parent reads exit codes rather than strings.
    fn race_to_save(spec: &str, mutate: impl FnOnce(&mut Database, &str)) -> ! {
        let (store, value) = spec
            .rsplit_once('|')
            .expect("the parent passes <store>|<value>");
        let store = PathBuf::from(store);
        let mut db = Database::load(&store).expect("the child must load the store");
        mutate(&mut db, value);

        // Everything above happens before anybody is released, so what races
        // is the save and only the save.
        wait_to_be_released(&store);

        match db.save(&store) {
            Ok(()) => std::process::exit(0),
            Err(report) => {
                eprintln!("{report}");
                std::process::exit(db.last_save_outcome().failure_exit_code());
            }
        }
    }

    /// Start one member of a fan-out: a re-entry of this test binary, filtered
    /// to `test` and switched into child mode by [`SAME_ENTITY`].
    ///
    /// `--skip <value>` is a real libtest flag that skips nothing here (no
    /// test name contains a value), and it is passed for one reason: it puts
    /// the child's value into its own argv, which is where
    /// [`commit_subject`] reads from. That is what lets
    /// `a_commit_subject_describes_the_content_of_its_own_commit` compare a
    /// commit's message against the commit's tree.
    fn fan_out_child(exe: &Path, test: &str, store: &Path, value: &str) -> std::process::Child {
        std::process::Command::new(exe)
            .args(["--skip", value, "--exact", test, "--test-threads", "1"])
            .env(SAME_ENTITY, format!("{}|{}", store.display(), value))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the test binary must be re-runnable")
    }

    /// Wait for a fan-out and hand back each child's exit code, in the order
    /// the values were given.
    fn collect_codes(children: Vec<(String, std::process::Child)>) -> Vec<(String, i32)> {
        children
            .into_iter()
            .map(|(value, child)| {
                let out = child.wait_with_output().expect("a child must be waitable");
                let code = out.status.code().unwrap_or_else(|| {
                    panic!(
                        "the child for {value} did not exit normally:\n{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    )
                });
                assert_ne!(
                    code,
                    101,
                    "the child for {value} panicked:\n{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                (value, code)
            })
            .collect()
    }

    /// What the plan branch holds for `relative` at every commit it has, most
    /// recent first.
    fn every_committed_version(store: &Path, relative: &str) -> Vec<String> {
        git::output(store, &["rev-list", "HEAD"])
            .expect("the plan branch must be walkable")
            .lines()
            .filter_map(|commit| {
                let read = git::run(
                    store,
                    &["cat-file", "blob", &format!("{commit}:{relative}")],
                );
                read.ok.then_some(read.stdout)
            })
            .collect()
    }

    /// Every path the store's checkout and its branch disagree about, as one
    /// string — empty when they agree, which is the only acceptable state for
    /// a checkout nobody is editing.
    fn divergence(store: &Path) -> String {
        porcelain(store)
    }

    /// Two saves projecting **identical** bytes for one entity must not leave
    /// the checkout disagreeing with the branch.
    ///
    /// This is the one the reviewer measured at 28 diverged stores in 30 runs,
    /// and the reason it was invisible for so long is that every other test
    /// modelled the other process writing *different* bytes. Two agents
    /// running the same command — or the re-run that a refusal message itself
    /// asks for — project byte-identical files, and the undo used to decide
    /// what it owned by comparing the file on disk against what it had
    /// projected. With identical bytes that comparison says "still mine" about
    /// the *winner's* file, so the loser put its remembered `prior` back over
    /// a change that had already been committed. Worse, the loser was refused
    /// one syscall before its own `rename`, so it had never written that path
    /// at all: the undo was of a write that never happened, over a commit that
    /// had. `forgectl show-feature` then answered with the pre-race value for
    /// ever, because every read loads from the checkout.
    ///
    /// The assertions are the four places the answer has to be the same, and
    /// they are all four here because the failure was that they disagreed:
    /// the branch, the file, a fresh load, and `git status`.
    #[test]
    fn two_saves_of_identical_bytes_leave_the_checkout_agreeing_with_the_branch() {
        if let Ok(spec) = std::env::var(SAME_ENTITY) {
            race_to_save(&spec, |db, _| {
                // The same mutation in both children, to the byte.
                db.get_feature_mut("x").expect("the seed feature").risk = 8;
            });
        }

        let _guard = lock_process_env();
        let root = save_scratch("identical-bytes");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("x"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children: Vec<(String, std::process::Child)> = ["one", "two"]
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    fan_out_child(
                        &exe,
                        "plan::tests::two_saves_of_identical_bytes_leave_the_checkout_agreeing_with_the_branch",
                        &store,
                        name,
                    ),
                )
            })
            .collect();
        rendezvous.wait_for(&mut children);
        rendezvous.release();
        let codes = collect_codes(children);

        let saved = codes.iter().filter(|(_, code)| *code == 0).count();
        assert_eq!(
            saved, 1,
            "exactly one of two identical saves may report success: {codes:?}"
        );
        for (name, code) in &codes {
            assert!(
                *code == 0 || *code == EXIT_SAVE_REFUSED,
                "{name} exited {code}; losing a race is retryable, not terminal"
            );
        }

        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature");
        let on_disk = std::fs::read_to_string(store.join("features/x.yaml"))
            .expect("the checkout must still have the feature");
        assert!(
            committed.contains("risk: 8"),
            "the winner's value is not on the branch:\n{committed}"
        );
        assert_eq!(
            on_disk, committed,
            "the checkout disagrees with the plan branch"
        );
        assert_eq!(
            Database::load(&store)
                .expect("the store must load")
                .features["x"]
                .risk,
            8,
            "a fresh load answers with the pre-race value"
        );
        assert_eq!(
            divergence(&store),
            "",
            "the checkout must be clean afterwards"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Several processes saving the **same** entity at once: every mutation
    /// that was reported as saved is in the history, and every mutation that
    /// is not in the history was reported as not saved.
    ///
    /// That sentence is the guarantee, and it is the one that narrowed. On
    /// main the whole-store `(mtime, length)` stamp *refused* the second save;
    /// for a while this store lost it instead — twenty rounds of three
    /// concurrent `set-handoff` on one feature produced 33 exits of 0, 20
    /// commits and 13 mutations gone, each with a success message and no
    /// record anywhere that it had been asked for. A silent loss where there
    /// used to be a refusal is not an acceptable trade at any width of window.
    ///
    /// The branch is what arbitrates now: before a save publishes its commit
    /// it asks whether the branch's blob for any path it is writing has moved
    /// since it started, and a save that has been overtaken on its own entity
    /// is refused by name with the retryable code. Nothing here is forced —
    /// no pause, no rendezvous inside the save — the children are released
    /// together and left to collide however they collide.
    #[test]
    fn concurrent_saves_of_one_entity_are_refused_rather_than_lost() {
        if let Ok(spec) = std::env::var(SAME_ENTITY) {
            race_to_save(&spec, |db, value| {
                db.get_feature_mut("x")
                    .expect("the seed feature")
                    .agent_handoff = value.to_string();
            });
        }

        let _guard = lock_process_env();
        let root = save_scratch("same-entity-fanout");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        let mut x = feature("x");
        x.agent_handoff = "SEED".to_string();
        seed.add_feature(x);
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let values: Vec<String> = (1..=5).map(|n| format!("handoff-{n}")).collect();
        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children: Vec<(String, std::process::Child)> = values
            .iter()
            .map(|value| {
                (
                    value.clone(),
                    fan_out_child(
                        &exe,
                        "plan::tests::concurrent_saves_of_one_entity_are_refused_rather_than_lost",
                        &store,
                        value,
                    ),
                )
            })
            .collect();
        rendezvous.wait_for(&mut children);
        rendezvous.release();
        let codes = collect_codes(children);

        let history = every_committed_version(&store, "features/x.yaml");
        for (value, code) in &codes {
            let in_history = history.iter().any(|text| text.contains(value));
            if *code == 0 {
                assert!(
                    in_history,
                    "{value} exited 0 but no commit on the plan branch holds it; \
                     that is a mutation lost in silence. codes: {codes:?}"
                );
            } else {
                assert_eq!(
                    *code, EXIT_SAVE_REFUSED,
                    "{value} exited {code}; contention is retryable, not terminal"
                );
            }
        }
        assert!(
            codes.iter().any(|(_, code)| *code == 0),
            "not one of five concurrent saves landed: {codes:?}"
        );

        // And the store is in one piece: the branch, the checkout and a fresh
        // load all answer with the same value.
        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature");
        assert_eq!(
            std::fs::read_to_string(store.join("features/x.yaml")).unwrap(),
            committed,
            "the checkout disagrees with the plan branch"
        );
        let back = Database::load(&store).expect("the store must load");
        assert!(
            committed.contains(&back.features["x"].agent_handoff),
            "a fresh load does not answer with what the branch holds"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Four identical `add-feature` calls at once must leave the feature
    /// somewhere.
    ///
    /// Nineteen rounds in twenty used to create it **nowhere**: the winner
    /// died on `git add -A -- features/dup.yaml` with "pathspec did not match
    /// any files", because a losing process's undo had removed the file
    /// between the winner's `rename` and its stage — and the loser believed it
    /// owned that file because the bytes on disk were byte-identical to its
    /// own projection. Both halves of that are gone: the commit is built from
    /// the projection, so there is no pathspec left to miss, and an undo
    /// touches only paths its own save actually published and defers to the
    /// branch and to a named contender before it touches even those.
    #[test]
    fn four_identical_add_feature_calls_leave_the_feature_behind() {
        if let Ok(spec) = std::env::var(SAME_ENTITY) {
            race_to_save(&spec, |db, _| {
                db.add_feature(feature("dup"));
                db.default_branch = NO_TRUNK.to_string();
            });
        }

        let _guard = lock_process_env();
        let root = save_scratch("identical-adds");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.add_feature(feature("seed"));
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children: Vec<(String, std::process::Child)> = (1..=4)
            .map(|n| {
                let name = format!("adder-{n}");
                let child = fan_out_child(
                    &exe,
                    "plan::tests::four_identical_add_feature_calls_leave_the_feature_behind",
                    &store,
                    &name,
                );
                (name, child)
            })
            .collect();
        rendezvous.wait_for(&mut children);
        rendezvous.release();
        let codes = collect_codes(children);

        for (name, code) in &codes {
            assert!(
                *code == 0 || *code == EXIT_SAVE_REFUSED,
                "{name} exited {code}; two processes reaching for one id is retryable"
            );
        }
        assert!(
            codes.iter().any(|(_, code)| *code == 0),
            "not one of four identical adds landed: {codes:?}"
        );

        assert!(
            branch_content(&store, "HEAD", Path::new("features/dup.yaml")).is_some(),
            "the feature reached nobody's branch"
        );
        assert!(
            store.join("features/dup.yaml").is_file(),
            "the feature is on the branch but not in the checkout"
        );
        let back = Database::load(&store).expect("the store must load");
        assert!(
            back.features.contains_key("dup"),
            "a fresh load cannot see the feature four processes created"
        );
        assert!(
            back.features.contains_key("seed"),
            "the seed feature was lost along the way"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A commit's subject must describe the content of that commit.
    ///
    /// It did not, and the mechanism is the one this whole change is about:
    /// the subject is built from *this process's* argv while the content came
    /// from `git add` reading the working tree, so a save that had been
    /// overtaken between its write and its stage committed somebody else's
    /// bytes under its own message. Measured at three rounds in twenty:
    /// `SUBJECT SAYS 'P1-R3' CONTENT IS 'P3-R3'` — a history that actively
    /// misreports what happened, which is worse than a gap in it.
    ///
    /// Each child's value is in its own argv (see [`fan_out_child`]) and
    /// therefore in the subject of any commit it makes, so every commit on the
    /// branch can be checked against its own tree.
    #[test]
    fn a_commit_subject_describes_the_content_of_its_own_commit() {
        if let Ok(spec) = std::env::var(SAME_ENTITY) {
            race_to_save(&spec, |db, value| {
                db.get_feature_mut("x")
                    .expect("the seed feature")
                    .agent_handoff = value.to_string();
            });
        }

        let _guard = lock_process_env();
        let root = save_scratch("honest-subjects");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        let mut x = feature("x");
        x.agent_handoff = "SEED".to_string();
        seed.add_feature(x);
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let values: Vec<String> = (1..=4).map(|n| format!("said-{n}")).collect();
        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children: Vec<(String, std::process::Child)> = values
            .iter()
            .map(|value| {
                (
                    value.clone(),
                    fan_out_child(
                        &exe,
                        "plan::tests::a_commit_subject_describes_the_content_of_its_own_commit",
                        &store,
                        value,
                    ),
                )
            })
            .collect();
        rendezvous.wait_for(&mut children);
        rendezvous.release();
        let codes = collect_codes(children);

        let mut checked = 0;
        for commit in git::output(&store, &["rev-list", "HEAD"])
            .expect("the plan branch must be walkable")
            .lines()
        {
            let subject = git::output(&store, &["log", "-1", "--format=%s", commit])
                .expect("every commit has a subject");
            // The child's own value, as its argv carried it into the subject.
            let Some(named) = subject
                .split_whitespace()
                .skip_while(|word| *word != "--skip")
                .nth(1)
            else {
                continue;
            };
            let content = git::run(
                &store,
                &["cat-file", "blob", &format!("{commit}:features/x.yaml")],
            );
            assert!(
                content.ok,
                "the commit whose subject is {subject:?} does not hold features/x.yaml"
            );
            assert!(
                content.stdout.contains(named),
                "the commit whose subject names {named:?} holds something else:\n{}",
                content.stdout
            );
            checked += 1;
        }
        assert!(
            checked > 0,
            "no commit on the branch names a value, so nothing was checked: {codes:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Names the store for the child that stops between its write and its
    /// commit.
    const LATE_COMMIT: &str = "FORGECTL_TEST_LATE_COMMIT";

    /// A commit that lands on our entity while we are building ours must
    /// refuse us, not be replaced by us — deterministically, with two real
    /// processes.
    ///
    /// The fan-outs above provoke this by racing; this one holds the window
    /// open and asserts what a caller is told, because the window is a few
    /// milliseconds wide and "it did not happen in this run" is not the same
    /// as "it cannot happen". The child stops after its projection has reached
    /// the disk and before its commit; this test — a genuinely separate
    /// second writer — loads, mutates the same feature and commits while the
    /// child is stopped.
    ///
    /// What the child must not do is what it used to do: rebuild its commit on
    /// the new tip, stage the same path from the working tree, and publish a
    /// commit that quietly replaces the value that had already landed.
    #[test]
    fn a_commit_on_our_entity_while_we_commit_refuses_us_rather_than_being_replaced() {
        if let Ok(store) = std::env::var(LATE_COMMIT) {
            let store = PathBuf::from(store);
            let mut db = Database::load(&store).expect("the child must load the store");
            db.get_feature_mut("x")
                .expect("the seed feature")
                .agent_handoff = "CHILD".to_string();

            let err = db
                .save(&store)
                .expect_err("a save overtaken on the branch must refuse");
            assert!(
                err.contains("features/x.yaml"),
                "the refusal must name the entity: {err}"
            );
            assert!(
                err.contains("re-run this command"),
                "a refusal owes the caller the remedy: {err}"
            );
            assert_eq!(
                db.last_save_outcome(),
                SaveOutcome::Refused,
                "being overtaken on the branch is retryable, not a broken store"
            );
            return;
        }

        let _guard = lock_process_env();
        let root = save_scratch("late-commit");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        let mut x = feature("x");
        x.agent_handoff = "SEED".to_string();
        seed.add_feature(x);
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the overtaken save",
            race_child(
                &exe,
                "plan::tests::a_commit_on_our_entity_while_we_commit_refuses_us_rather_than_being_replaced",
                LATE_COMMIT,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_COMMITTING),
            ),
        )];
        rendezvous.wait_for(&mut children);

        // A writer the lock does not exclude, for the reason spelled out in
        // [`a_write_overtaken_after_the_conflict_check_refuses_instead_of_replacing`].
        // Only the *branch* has to move here: the child has already put its own
        // bytes in the checkout and is being held on the far side of them, so
        // what it has to notice is a commit rather than a file.
        let theirs = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature")
            .replace("SEED", "PARENT");
        another_process_commits(&store, "features/x.yaml", Some(&theirs));
        rendezvous.release();

        let [(_, child)] = children;
        expect_child_to_pass(child, "the overtaken save did not refuse");

        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature");
        assert!(
            committed.contains("PARENT") && !committed.contains("CHILD"),
            "the overtaken save replaced a commit that had already landed:\n{committed}"
        );
        assert_eq!(
            std::fs::read_to_string(store.join("features/x.yaml")).unwrap(),
            committed,
            "the checkout was left disagreeing with the plan branch"
        );
        assert_eq!(
            Database::load(&store).unwrap().features["x"].agent_handoff,
            "PARENT",
            "a fresh load does not answer with the value that won"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    // --- The store's write lock ---

    /// Names the store for a child that takes the store's write lock and is
    /// then held inside it, half way through a mutation of feature `x`.
    ///
    /// Shared by the three tests below the way [`SAME_ENTITY`] is shared:
    /// each re-entry is filtered to one test, so the variable only says
    /// "you are the child" and the `--exact` filter says which child.
    const LOCK_HOLDER: &str = "FORGECTL_TEST_LOCK_HOLDER";

    /// The child half of those three: load, change `x`, save — and stop
    /// *inside* the save, at [`PAUSE_BEFORE_COMMITTING`], where the lock is
    /// held, the projection is already on disk and the commit has not started.
    ///
    /// That stopping point is chosen and not convenient. A pause placed
    /// between taking the lock and starting the work would hold a lock with
    /// nothing under it, and a test that killed the holder there would prove
    /// only that an idle lock is released. Here the store is genuinely half
    /// published when the holder dies, which is the state the next writer has
    /// to deal with.
    fn hold_the_lock_mid_save(store: &str) -> ! {
        let store = PathBuf::from(store);
        let mut db = Database::load(&store).expect("the child must load the store");
        db.get_feature_mut("x")
            .expect("the seed feature")
            .agent_handoff = "CHILD".to_string();
        match db.save(&store) {
            Ok(()) => std::process::exit(0),
            Err(report) => {
                eprintln!("{report}");
                std::process::exit(db.last_save_outcome().failure_exit_code());
            }
        }
    }

    /// A store holding one feature `x`, saved and committed, ready for a
    /// contended second write.
    fn seeded_store(root: &Path) -> PathBuf {
        let store = root.join("proj.plan");
        let mut seed = Database::new();
        let mut x = feature("x");
        x.agent_handoff = "SEED".to_string();
        seed.add_feature(x);
        seed.default_branch = NO_TRUNK.to_string();
        seed.save(&store).expect("the first save creates the store");
        store
    }

    /// Spin until `ready`, so that a test never asserts about a thread that
    /// has not started yet.
    ///
    /// Not a substitute for the [`Rendezvous`]: it is used only where the
    /// thing being waited for is a flag inside this process, and the bound is
    /// there so that a thread that never runs fails the test rather than
    /// hanging the run.
    fn wait_until_set(ready: &std::sync::atomic::AtomicBool, what: &str) {
        let deadline = std::time::Instant::now() + RENDEZVOUS_TIMEOUT;
        while !ready.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "{what} within {RENDEZVOUS_TIMEOUT:?}"
            );
            std::thread::sleep(LIVENESS_INTERVAL);
        }
    }

    /// How long a save in these tests is allowed to queue before it gives up.
    ///
    /// Short because every test that sets it arranges a lock that is *not*
    /// going to be released while the save waits, so all of this is dead
    /// waiting; not shorter than this because the same machine may be running
    /// three worktrees' suites at once and a queue that gets starved for half
    /// a second is not a failure. Nothing is measured against it except as a
    /// lower bound — see the wait test below — so a slow machine can only make
    /// these tests pass more emphatically.
    const SHORTENED_WAIT_MS: u64 = 500;

    /// Hold `store`'s write lock on another thread of this process until the
    /// returned flag is set, and hand back the thread to join.
    ///
    /// A thread and not a child process, and that is the whole point of it:
    /// [`lock`]'s re-entrancy registry is per *thread*, so a second thread has
    /// to queue on the `flock` exactly as a second process would, and a test
    /// that used a child could not tell a per-thread registry from a
    /// per-process one. The flag is a flag rather than a [`Rendezvous`]
    /// because both ends are inside this process.
    fn hold_on_another_thread(
        store: &Path,
    ) -> (
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let holding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let letting_go = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = std::sync::Arc::clone(&holding);
        let let_go = std::sync::Arc::clone(&letting_go);
        let theirs = store.to_path_buf();
        let thread = std::thread::spawn(move || {
            let guard = lock::hold(&theirs).expect("an unheld store must lock");
            held.store(true, std::sync::atomic::Ordering::SeqCst);
            wait_until_set(&let_go, "the holding thread must be told to let go");
            drop(guard);
        });
        wait_until_set(
            &holding,
            "the other thread must take the store's write lock",
        );
        (thread, letting_go)
    }

    /// A second writer waits for the first rather than writing past it, and is
    /// told who it waited for.
    ///
    /// **What makes this evidence about the lock**, because the first version
    /// of it was not. That version spawned the waiter on a thread and asserted
    /// it had not finished yet, which is a scheduling window: it passes
    /// whether or not there is a lock, because a save that ran straight
    /// through would very often not have finished either. Every other
    /// assertion in it was satisfied by the pre-existing conflict guard, which
    /// refuses this same mutation with or without mutual exclusion. A green
    /// light like that is worth nothing.
    ///
    /// What replaces it is two facts a lock-less save cannot produce:
    ///
    /// 1. the save takes **at least** [`SHORTENED_WAIT_MS`] to come back. That
    ///    is a lower bound, not a window — the poll loop cannot report a busy
    ///    store before its deadline passes — so it says the save queued rather
    ///    than raced, and no scheduling luck can make it true of a save that
    ///    never waited.
    /// 2. it comes back **naming the process it queued behind**. Without a
    ///    lock there is nobody to name and no timeout to report: the save
    ///    would run its conflict check against the half-published tree and
    ///    refuse on *that*, which is a different message and an instant one.
    ///
    /// The rest of the test is the part that makes the refusal acceptable, and
    /// it is kept exactly as it was: the holder's work is what the store ends
    /// up holding, the waiter's stale projection is nowhere, and the mutation
    /// the waiter was carrying still applies from a fresh load. Those are good
    /// assertions; they are just not assertions about the lock.
    ///
    /// The child takes the lock and is held at [`PAUSE_BEFORE_COMMITTING`], so
    /// its write to `features/x.yaml` is on disk and its commit is not. This
    /// test's database was loaded before any of that, so it is the stale
    /// writer.
    #[test]
    fn a_second_writer_waits_for_the_first_rather_than_writing_past_it() {
        if let Ok(store) = std::env::var(LOCK_HOLDER) {
            hold_the_lock_mid_save(&store);
        }

        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-waits");
        let store = seeded_store(&root);
        let before = commits(&store);

        // Loaded before the child exists, so this database's baseline is the
        // seed: exactly the long-running process the module header describes.
        let mut stale = Database::load(&store).expect("the waiting writer must load the store");
        stale
            .get_feature_mut("x")
            .expect("the seed feature")
            .agent_handoff = "PARENT".to_string();

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the lock holder",
            race_child(
                &exe,
                "plan::tests::a_second_writer_waits_for_the_first_rather_than_writing_past_it",
                LOCK_HOLDER,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_COMMITTING),
            ),
        )];
        rendezvous.wait_for(&mut children);
        let holder = children[0].1.id();

        let started = std::time::Instant::now();
        let report = stale
            .save(&store)
            .expect_err("a store somebody else is inside must not be written past");
        let queued_for = started.elapsed();

        assert!(
            queued_for >= std::time::Duration::from_millis(SHORTENED_WAIT_MS),
            "the second writer came back in {queued_for:?}, so it never waited for anybody"
        );
        assert!(
            report.contains(&format!("pid {holder}")),
            "the refusal must name the process it queued behind ({holder}): {report}"
        );
        assert_eq!(
            stale.last_save_outcome(),
            SaveOutcome::Refused,
            "queueing and losing is retryable, not a broken store"
        );
        assert_eq!(
            commits(&store),
            before,
            "a save that never got the lock must not have committed"
        );
        assert!(
            !std::fs::read_to_string(store.join("features/x.yaml"))
                .expect("the held child's write must be there")
                .contains("PARENT"),
            "the waiter published its stale projection over the holder's"
        );

        // Let the holder finish. Its commit is the one the store gets.
        rendezvous.release();
        let [(_, child)] = children;
        expect_child_to_pass(child, "the lock holder's own save failed");

        // With the lock free the same stale writer gets in — and is refused
        // again, by the guard that was always going to refuse it, for the
        // reason that was always the real one: what it loaded has moved.
        let report = stale
            .save(&store)
            .expect_err("a save whose entity moved while it waited must refuse");
        assert!(
            report.contains("features/x.yaml"),
            "the refusal must name what moved underneath it: {report}"
        );
        assert!(
            report.contains("Re-run this command"),
            "a refusal owes the caller the remedy: {report}"
        );
        assert_eq!(
            stale.last_save_outcome(),
            SaveOutcome::Refused,
            "losing to a writer that got there first is retryable"
        );

        // The holder's work is what the store holds, whole: one commit, and
        // no trace of the waiter's stale projection anywhere.
        assert_eq!(
            commits(&store),
            before + 1,
            "exactly one of the two writers may have committed"
        );
        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature");
        assert!(
            committed.contains("CHILD") && !committed.contains("PARENT"),
            "the waiter published its stale projection over the holder's:\n{committed}"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        // And the refusal is worth what it says it is: the mutation the waiter
        // was carrying still applies, from a load that can see the holder's.
        let mut again = Database::load(&store).expect("the store must load");
        again
            .get_feature_mut("x")
            .expect("the seed feature")
            .agent_handoff = "PARENT".to_string();
        again
            .save(&store)
            .expect("the re-run the refusal asks for must land");
        assert_eq!(
            Database::load(&store).unwrap().features["x"].agent_handoff,
            "PARENT",
            "the mutation that was refused could not be re-applied, so it was lost after all"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A holder that is killed mid-publish leaves the lock free, and leaves
    /// its half-published work where the next writer can see it.
    ///
    /// The lock is an `flock`, so the kernel drops it when the last descriptor
    /// on it closes — which happens on a `SIGKILL` exactly as on an orderly
    /// exit, and on a panic and an OOM kill too. That is the whole of the
    /// crash story, and it is why there is no stale-lock detection anywhere in
    /// [`lock`]: a liveness check that decided somebody else's lock was stale
    /// and broke it would be two writers in the window, arrived at the long
    /// way round.
    ///
    /// The holder is killed at [`PAUSE_BEFORE_COMMITTING`] rather than
    /// somewhere idle, so the store is genuinely half published when it dies:
    /// `features/x.yaml` holds `CHILD` in the checkout and the branch has
    /// never heard of it.
    ///
    /// **Why it takes the lock twice.** The first version of this test only
    /// asserted the save *after* the kill, and success alone cannot tell "the
    /// lock was released" from "there was never a lock": with the acquire
    /// stubbed out the whole thing passed verbatim, so its green light was not
    /// evidence for the criterion it was the only evidence for. So the same
    /// save is made twice against the same holder. Before the kill it must be
    /// **refused**, naming the child; after the kill it must **succeed**. No
    /// stub satisfies both — an acquire that always succeeds fails the first,
    /// one that always refuses fails the second — and only a real lock that is
    /// really released on death satisfies them together.
    ///
    /// The wait is shortened so that a lock which was *not* released fails
    /// this test in [`SHORTENED_WAIT_MS`] rather than after the real bound,
    /// and fails it saying who it thinks is holding it.
    #[test]
    fn a_killed_holder_frees_the_lock_and_leaves_its_work_to_be_found() {
        if let Ok(store) = std::env::var(LOCK_HOLDER) {
            hold_the_lock_mid_save(&store);
        }

        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-killed-holder");
        let store = seeded_store(&root);
        let before = commits(&store);

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the holder that is about to die",
            race_child(
                &exe,
                "plan::tests::a_killed_holder_frees_the_lock_and_leaves_its_work_to_be_found",
                LOCK_HOLDER,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_COMMITTING),
            ),
        )];
        rendezvous.wait_for(&mut children);

        assert!(
            std::fs::read_to_string(store.join("features/x.yaml"))
                .expect("the held child must have written its feature file")
                .contains("CHILD"),
            "the holder has to be genuinely half way through, or this proves nothing"
        );

        // Half of the pair: while the holder is alive the lock is genuinely
        // its own, and this save cannot have it. Without this the test below
        // is satisfied by a store that was never locked at all.
        let holder = children[0].1.id();
        let mut blocked = Database::load(&store).expect("the store must load");
        blocked.get_feature_mut("x").expect("the seed feature").risk = 8;
        let report = blocked
            .save(&store)
            .expect_err("the holder is alive and holding, so this save must not get in");
        assert!(
            report.contains(&format!("pid {holder}")),
            "the refusal must name the live holder ({holder}): {report}"
        );
        assert_eq!(
            blocked.last_save_outcome(),
            SaveOutcome::Refused,
            "queueing behind a live writer is retryable, not a broken store"
        );
        assert_eq!(
            commits(&store),
            before,
            "the refused save committed while somebody else held the lock"
        );

        let [(_, mut child)] = children;
        child.kill().expect("the holder must be killable");
        let status = child.wait().expect("a killed child must be reapable");
        assert!(
            !status.success(),
            "the holder exited on its own rather than being killed mid-publish"
        );

        // The next writer. It is a fresh load, because that is what the next
        // command is, and what it loads is the checkout — which now holds the
        // dead process's write.
        let mut next = Database::load(&store).expect("the store must load after a crash");
        assert_eq!(
            next.features["x"].agent_handoff, "CHILD",
            "a load reads the checkout, so the half-published write is what it sees"
        );
        next.get_feature_mut("x").expect("the seed feature").risk = 9;
        // The other half of the pair. The same acquire that was refused a
        // moment ago must now go through, and within the same shortened wait —
        // the kernel dropped the `flock` when the killed process's last
        // descriptor closed, and nothing in [`lock`] had to notice.
        next.save(&store)
            .expect("a lock whose holder died is free, and needs nothing broken to say so");

        assert_eq!(
            commits(&store),
            before + 1,
            "the next writer's commit is the only one this store gained"
        );
        let committed = branch_content(&store, "HEAD", Path::new("features/x.yaml"))
            .expect("the branch must track the feature");
        assert!(
            committed.contains("CHILD") && committed.contains("risk: 9"),
            "the crashed writer's work reached the branch only if the next save carried it:\n\
             {committed}"
        );
        assert_eq!(
            divergence(&store),
            "",
            "the crash left the checkout disagreeing with the branch"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A waiter that runs out of patience says which process is ahead of it.
    ///
    /// The acceptance criterion asks for the report, and the report is worth
    /// nothing if it can name the wrong process. A bare pid does exactly that
    /// twice over: pid numbers are reused, and a record that nothing clears on
    /// release goes on naming its writer long after that writer has finished.
    /// So the holder writes its pid *and* the start time the kernel gives that
    /// pid, and it is named only when both still match — the same pairing
    /// `workctl`'s `SupervisorPids` uses before it signals anything.
    ///
    /// The unit tests in [`lock`] pin the rejecting half of that. This one
    /// pins the accepting half against a real held lock: the pid in the
    /// message has to be the child this test spawned.
    #[test]
    fn a_waiter_that_gives_up_says_which_process_is_ahead_of_it() {
        if let Ok(store) = std::env::var(LOCK_HOLDER) {
            hold_the_lock_mid_save(&store);
        }

        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-holder-named");
        let store = seeded_store(&root);
        let before = commits(&store);

        let mut rendezvous = Rendezvous::beside(&store);
        let exe = std::env::current_exe().expect("a test binary knows its own path");
        let mut children = [(
            "the lock holder",
            race_child(
                &exe,
                "plan::tests::a_waiter_that_gives_up_says_which_process_is_ahead_of_it",
                LOCK_HOLDER,
                &store,
                &rendezvous.pause(PAUSE_BEFORE_COMMITTING),
            ),
        )];
        rendezvous.wait_for(&mut children);
        let holder = children[0].1.id();

        let mut waiter = Database::load(&store).expect("the waiter must load the store");
        waiter.get_feature_mut("x").expect("the seed feature").risk = 9;
        let report = waiter
            .save(&store)
            .expect_err("a store somebody else is writing must not be written past");

        assert!(
            report.contains(&format!("pid {holder}")),
            "the waiter must name the process it queued behind ({holder}): {report}"
        );
        assert!(
            report.contains("re-run this command"),
            "a refusal owes the caller the remedy: {report}"
        );
        assert_eq!(
            waiter.last_save_outcome(),
            SaveOutcome::Refused,
            "waiting out a busy store is retryable, not a broken store"
        );
        assert_eq!(
            commits(&store),
            before,
            "a save that never got the lock must not have written anything"
        );

        rendezvous.release();
        let [(_, child)] = children;
        expect_child_to_pass(child, "the lock holder's own save failed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two saves in one process, and a save nested inside a guard that same
    /// thread is already holding, must both go through.
    ///
    /// `flock` conflicts between two descriptors of one process exactly as it
    /// does between two processes, so an unconditional acquire in `save`
    /// would let a caller queue behind itself — and the failure would not be a
    /// deadlock anybody could read, it would be a save that sat out the whole
    /// wait and then reported that the process in its way was the one asking.
    /// Nothing nested calls `save` today; this is what keeps that from being a
    /// rule the next person has to know.
    ///
    /// The wait is shortened to [`SHORTENED_WAIT_MS`] so that a regression is
    /// a refusal in half a second rather than a test binary that sits out the
    /// real minute and has to be killed.
    #[test]
    fn a_save_that_re_enters_the_lock_does_not_queue_behind_itself() {
        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-reentrant-save");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.default_branch = NO_TRUNK.to_string();
        db.save(&store).expect("the first save creates the store");

        // The shape `forgectl import` has: adopt what is on disk as the baseline
        // and save again, both in the one process.
        db.adopt_store_baseline(&store)
            .expect("the baseline must be adoptable");
        db.get_feature_mut("a").expect("the seed feature").risk = 7;
        db.save(&store)
            .expect("a second save in one process must not queue behind the first");

        // And the case a future caller could reach: a save made while this
        // thread already holds the store's guard.
        let held = lock::hold(&store).expect("an unheld store must lock");
        db.get_feature_mut("a").expect("the seed feature").risk = 3;
        db.save(&store)
            .expect("a save nested inside a guard this thread holds must not queue behind it");
        drop(held);

        assert_eq!(
            Database::load(&store).unwrap().features["a"].risk,
            3,
            "the nested save reported success without landing"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two *threads* of one process still take turns on a store.
    ///
    /// [`lock`]'s re-entrancy registry is per thread and its doc comment says
    /// that distinction "is the whole correctness of it" — and nothing tested
    /// it. Widening it to a process-wide set passes every other test in this
    /// module and in [`lock`]: the second thread finds the store already
    /// registered, is handed a guard that releases nothing, and runs its save
    /// alongside the first with no mutual exclusion whatsoever. That is the
    /// `workctl loop` shape, and it would have been silent.
    ///
    /// So the holder here is a thread rather than a child process, which is
    /// the only arrangement that can tell the two registries apart. The
    /// refusal names *this very process*, which is exactly right and is also
    /// the message the per-thread registry exists to keep a re-entrant caller
    /// from ever seeing about itself.
    ///
    /// The wait is shortened so that a registry that has gone missing
    /// altogether — the other regression — is a refusal in
    /// [`SHORTENED_WAIT_MS`] rather than a minute.
    #[test]
    fn two_threads_of_one_process_still_take_turns_on_a_store() {
        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-two-threads");
        let store = seeded_store(&root);
        let before = commits(&store);

        let (holder, letting_go) = hold_on_another_thread(&store);

        let mut second = Database::load(&store).expect("the second writer must load the store");
        second.get_feature_mut("x").expect("the seed feature").risk = 9;
        let report = second
            .save(&store)
            .expect_err("another thread of this process is holding the store");
        assert!(
            report.contains(&format!("pid {}", std::process::id())),
            "the holder is this very process and the message must say so: {report}"
        );
        assert_eq!(
            second.last_save_outcome(),
            SaveOutcome::Refused,
            "queueing behind another thread is retryable, not a broken store"
        );
        assert_eq!(
            commits(&store),
            before,
            "the refused save committed while the other thread held the lock"
        );

        letting_go.store(true, std::sync::atomic::Ordering::SeqCst);
        holder.join().expect("the holding thread must not panic");

        // And the refusal was the lock and nothing else: the same save, on the
        // same database, lands the moment the other thread lets go.
        second
            .save(&store)
            .expect("a released lock is a free lock, whichever thread released it");
        assert_eq!(
            Database::load(&store).unwrap().features["x"].risk,
            9,
            "the save that was allowed in reported success without landing"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save with nothing to commit still waits for the lock.
    ///
    /// This pins the *position* of the guard rather than its existence, and
    /// the position is the whole reason [`save`] takes it where it does. A
    /// save whose change set is empty returns before the conflict scan ever
    /// runs — it writes both sidecars and stops — and that early return is
    /// what every sync arm, both claim arms and every CI record actually do.
    /// The obvious narrower placement, inside `write_and_commit`, leaves
    /// exactly that path unlocked, which is to say it leaves the busiest path
    /// in the tool unlocked while looking correct everywhere a test that
    /// commits something would look.
    ///
    /// The empty change set is established rather than assumed: the first save
    /// here runs uncontended and must add no commit.
    #[test]
    fn a_save_with_nothing_to_commit_still_waits_for_the_lock() {
        let _guard = lock_process_env();
        let _wait = lock::LockWait::of(SHORTENED_WAIT_MS);
        let root = save_scratch("lock-empty-change");
        let store = seeded_store(&root);
        let before = commits(&store);

        let idle = Database::load(&store).expect("the store must load");
        idle.save(&store)
            .expect("a save with nothing to commit must still succeed");
        assert_eq!(
            commits(&store),
            before,
            "this save was supposed to have an empty change set, and it committed"
        );

        let (holder, letting_go) = hold_on_another_thread(&store);

        let report = idle
            .save(&store)
            .expect_err("an empty change set is still a save, and the store is somebody else's");
        assert!(
            report.contains(&format!("pid {}", std::process::id())),
            "the refusal must name the holder it queued behind: {report}"
        );
        assert_eq!(
            idle.last_save_outcome(),
            SaveOutcome::Refused,
            "queueing behind a live holder is retryable, not a broken store"
        );

        letting_go.store(true, std::sync::atomic::Ordering::SeqCst);
        holder.join().expect("the holding thread must not panic");

        idle.save(&store)
            .expect("a released lock is a free lock, sidecars and all");
        assert_eq!(
            commits(&store),
            before,
            "nothing in this test ever had anything to commit"
        );
        assert_eq!(divergence(&store), "", "the checkout must be clean");

        let _ = std::fs::remove_dir_all(&root);
    }
}
