//! Where the plan store lives, and how every binary agrees on it.
//!
//! `--db` did not change meaning: it still names *the store*. It just names a
//! directory now — the checkout `P`, a linked worktree on branch `plan` — and
//! everything else is derived from it by one rule each, with nothing
//! configurable in between:
//!
//! ```text
//! P                     the plan checkout (branch `plan`)
//! P + ".git"            the bare plan repo
//! P + ".git/forgectl/"  node-local sidecars, in no tree and no ref
//! ```
//!
//! When `--db` is absent the store is a **sibling of the code repo's anchor**,
//! named `<stem>.plan`. Two things follow from "sibling", and both are
//! structural rather than promised:
//!
//! - The checkout can never be inside the code worktree, so `capture`,
//!   `tree-status`, `git add -A` and the Stop hook cannot see plan churn. A
//!   store nested under the repo would need a `.gitignore` entry to be the only
//!   thing standing between a `sync-all-features` and a 42-file commit in the
//!   *code* repo.
//! - `pid_file_path(P)` still yields a sibling `ctl.plan.supervisor.pid`, so
//!   workctl's supervisor needs no change at all.
//!
//! | Context | P |
//! |---|---|
//! | repo at `/home/l/superfield/ctl` | `/home/l/superfield/ctl.plan` |
//! | linked worktree `/home/l/superfield/wt-foo` | `/home/l/superfield/ctl.plan` |
//! | bare repo `/srv/git/proj.git` | `/srv/git/proj.plan` |
//! | **inside the store** `/home/l/superfield/ctl.plan` | itself |
//! | not a git repo | `<cwd>/.forgectl.plan` |
//! | explicit `--db /tmp/x` | `/tmp/x` |
//! | explicit `--db ./x` | `<cwd>/x` |
//!
//! The `.git` strip in the third row is the subtle one: without it a bare
//! `proj.git` would anchor a store called `proj.git.plan`, and with a naive
//! "strip the whole extension" it would collide with a sibling `proj` checkout.
//! Strip exactly the trailing `.git` and nothing else, and sibling bare repos
//! `a.git` and `b.git` still get distinct `a.plan` and `b.plan`.
//!
//! Every P in that table is **absolute**, and the last two rows are why: the
//! store is handed to `git -C <store>` by a child process that is also started
//! *in* `<store>`, so a relative name is resolved twice and names a directory
//! that is not there. See [`anchored`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::plan::git;

/// The store's name when there is no git repo to anchor on.
///
/// A bare name, like the `.forgectl.db` default it replaces: outside a repo
/// there is no root to be a sibling *of*, so "here" is the only honest answer.
/// [`anchored`] then pins which "here" that was, so the name reaching git is
/// a directory rather than a wish about the working directory of whatever
/// process reads it next.
pub const FALLBACK_STORE_NAME: &str = ".forgectl.plan";

/// Resolve the plan store for this invocation. Shared by `forgectl` and `workctl`
/// so the two can never disagree about which ledger they are editing.
///
/// An explicit `--db` always wins — every existing caller that already passes
/// one (six subprocess hand-offs, the shell's argv re-injection, the
/// supervisor spawn) still gets the store it named, and no git resolution
/// second-guesses it.
///
/// **This is where a store path becomes absolute**, and it is the last point
/// at which anything knows the working directory the path was meant relative
/// to. Every store path in the process comes through here —
/// `config::plan_store_path` is a call to it — so no consumer downstream has
/// to wonder, and `git.rs` keeps its deliberate `-C` *and* `current_dir`
/// pairing exactly as written. See [`anchored`] for what that pairing does to
/// a relative name. `plan::bootstrap` calls [`anchored`] again on the way past;
/// that is a no-op for every path that came through here, and it is kept
/// because `bootstrap` is `pub` and can be handed a store this function never
/// saw — which is how the tests reach it.
pub fn resolve_plan_path(explicit: Option<PathBuf>) -> PathBuf {
    let named = match explicit {
        Some(path) => path,
        None => match repo_anchor() {
            // The store is a git repository too, so standing inside it anchors
            // on *it* rather than on the code repo. `store_at_anchor` catches
            // that; everything else is a sibling of the code repo.
            Some(root) => store_at_anchor(&root).unwrap_or_else(|| sibling_plan_path(&root)),
            None => PathBuf::from(FALLBACK_STORE_NAME),
        },
    };
    anchored(named)
}

/// The store `path` names, said from the filesystem root.
///
/// A relative store is not merely untidy, it does not work at all. Every plan
/// operation runs `git -C <store>` in a child started with `current_dir(store)`
/// — both, deliberately, and for a reason [`git::run_with_index`] spells out —
/// so a relative name is resolved twice, once by the operating system and once
/// by git from inside the directory it just landed in. `forgectl --db ./p
/// add-feature x` printed "Added feature x" and then `fatal: cannot change to
/// ./p`, with the whole save rolled back. Nothing was corrupted and nothing was
/// written either, and the store had looked perfectly healthy up to that point
/// because reads never take that path.
///
/// It is not only a user-typed path that lands here: outside a git repo
/// [`FALLBACK_STORE_NAME`] is relative by design, so *every* write to the
/// documented default store of a non-git project failed with no user error
/// involved. The documented `../ctl.plan` idiom survived only by coincidence —
/// from inside the store, `../ctl.plan` names the store again.
///
/// There is a second way a relative store goes wrong, and it is why
/// `plan::bootstrap` and `plan::TemporaryIndex::beside` call this rather than
/// keeping the private `absolutize` they used to share: `git worktree add`
/// resolves a relative target against the repository it is run in, which there
/// is the *bare* repo and not the caller's directory, so a relative store
/// checked out somewhere nobody named. Two helpers doing this one job is one
/// too many — they had drifted to two different answers for an unreadable
/// working directory — so this is the only one.
///
/// Deliberately not `canonicalize`, on two counts. It insists the path already
/// exists, and the first write to a store is exactly the moment it does not —
/// bootstrapping is a mutating command's job. And it resolves symlinks, so a
/// store reached through a symlinked checkout would come back under a name its
/// owner never typed, which two derivations then read the wrong answer out of:
/// `plan::code_repo_for` inverts [`sibling_plan_path`] to find the code repo
/// beside the store, and `forge_ci`'s CI log root is named after the store's
/// own stem. Joining the working directory is the same anchoring `config.rs`
/// already does for a project file's relative `plan_path` — against the file
/// that declared it, because that is the directory *that* layer meant.
///
/// The `components()` round-trip drops `.` segments and duplicate separators,
/// so `--db ./p` names `/here/p` rather than `/here/./p` in every message and
/// every hand-off. `..` is left standing: resolving it lexically is a lie
/// across a symlinked directory, and git is perfectly happy to be pointed at
/// one.
pub(crate) fn anchored(path: PathBuf) -> PathBuf {
    let absolute = if path.is_absolute() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            // The working directory has been deleted out from under this
            // process, so there is no anchor to be had and no absolute answer
            // to give. Hand back what was named and let git say what it thinks
            // of it: every spawn from such a process is about to fail on its
            // own inherited directory anyway, and a panic in the layer whose
            // whole job is to report failures kindly would replace git's
            // message with a backtrace. This is the sole case in which a
            // relative path leaves here, and it is one of the two exemptions
            // `git::run_with_index`'s guard makes for exactly that reason.
            Err(_) => return path,
        }
    };
    absolute.components().collect()
}

/// The store an anchor *is*, when the anchor turns out to be a plan repo
/// rather than a code repo.
///
/// The plan checkout is a git worktree of `<store>.git`, so `git rev-parse
/// --git-common-dir` inside it answers `<store>.git` and the sibling formula
/// then appends another `.plan`: `cd ctl.plan && forgectl status-summary` resolved
/// to `ctl.plan.plan` and reported an empty ledger, and `forgectl add-feature`
/// there would have bootstrapped a whole second, disconnected plan repository
/// beside the real one — the same "a worktree never forks a second store"
/// failure the common-dir walk exists to prevent, in the one directory the
/// SKILL.md now teaches agents to visit (`git -C "$ROOT.plan" log`).
///
/// Two facts have to line up before an anchor is claimed as a store, because
/// the name alone is not proof: a genuine code repository may be called
/// `whatever.plan.git`. The name must end in `.plan.git`, *and* the repo must
/// already hold `refs/heads/plan` — the branch this tool writes and nothing
/// else does. The git call is why the name is checked first: it runs only for
/// the handful of directories that could possibly be a store, so the ordinary
/// resolution still costs exactly one `rev-parse`.
///
/// Deliberately not `is_managed()` as the second fact. A checkout that has
/// been deleted has no `plan.yaml` to find, and the bare repo — where somebody
/// recovering from exactly that stands — has never had one; falling back to
/// `<store>.plan` there is the wedge case rather than the safe one.
fn store_at_anchor(anchor: &Path) -> Option<PathBuf> {
    let stem = anchor.file_name()?.to_str()?.strip_suffix(".git")?;
    if !stem.ends_with(".plan") {
        return None;
    }
    let plan_ref = format!("refs/heads/{}", crate::plan::PLAN_BRANCH);
    if !git::run(anchor, &["rev-parse", "--verify", "--quiet", &plan_ref]).ok {
        return None;
    }
    Some(anchor.parent().unwrap_or(Path::new("")).join(stem))
}

/// The code repo's anchor directory — the main checkout's root, or a bare
/// repo's own directory — reached from anywhere inside it, including a linked
/// worktree. `None` outside a git repo.
///
/// `forgectl ensure-worktree` checks features out into linked git worktrees, and
/// resolving a bare relative default there used to load an empty database and
/// let the next mutating command silently fork a second, disconnected plan.
/// Going through git's common dir finds the main checkout root from any
/// worktree, so every worktree shares the one real store.
fn repo_anchor() -> Option<PathBuf> {
    let result = git::run(
        Path::new("."),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    if !result.ok {
        return None;
    }
    let common_dir = result.stdout.trim();
    if common_dir.is_empty() {
        return None;
    }
    let common_path = Path::new(common_dir);
    // A non-bare checkout's common-dir is a ".git" directory one level
    // under the repo root, so climb out of it. A bare repo (the shared
    // object store in a `clone --bare` + `worktree add` layout) has no
    // such subdirectory to climb out of — its common-dir *is* the repo
    // root already. Taking `.parent()` unconditionally would anchor
    // bare-repo worktrees one level too high, next to whatever sibling
    // bare repos happen to share that parent directory, and collide
    // the plan store across unrelated projects.
    let anchor = if common_path.file_name().is_some_and(|n| n == ".git") {
        common_path.parent()
    } else {
        Some(common_path)
    };
    anchor.map(Path::to_path_buf)
}

/// Whether a working tree is the *plan* checkout rather than a code repo.
///
/// The same two facts [`store_at_anchor`] insists on, asked of the checkout
/// itself instead of the bare repo behind it: the directory is named
/// `<x>.plan`, and the repository it belongs to already holds
/// `refs/heads/plan`. Neither fact alone is proof — a genuine code repository
/// may be called `whatever.plan`, and a code repo may have a branch called
/// `plan` — and the cheap one is checked first, so the git call runs only for
/// the handful of directories that could possibly be a store.
///
/// `resolve_plan_path` needs this indirectly, through `store_at_anchor`, so
/// that `cd ctl.plan && forgectl status-summary` reads the real ledger.
/// `config::project_root` needs it directly and for the mirror-image reason:
/// the plan checkout is a working tree, so `git rev-parse --show-toplevel`
/// there answers *it*, and the project layer would be read out of — and
/// `set-default-branch` written into — the ledger's own checkout instead of
/// the code repo one directory over.
pub fn is_plan_checkout(root: &Path) -> bool {
    let Some(name) = root.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !name.ends_with(".plan") {
        return false;
    }
    let plan_ref = format!("refs/heads/{}", crate::plan::PLAN_BRANCH);
    git::run(root, &["rev-parse", "--verify", "--quiet", &plan_ref]).ok
}

/// The store that belongs to a code repo anchored at `root`: its sibling
/// `<stem>.plan`, where `stem` is `root`'s own name with a trailing `.git`
/// removed.
///
/// The strip is what keeps a bare `proj.git` from anchoring `proj.git.plan`,
/// and it is deliberately the *only* thing removed — `proj.git` and a sibling
/// `proj` would then both want `proj.plan`, but that pair cannot coexist in one
/// directory as two different repos anyway, whereas `a.git` and `b.git` (which
/// very much can) stay distinct.
pub fn sibling_plan_path(root: &Path) -> PathBuf {
    let parent = root.parent().unwrap_or(Path::new(""));
    match root.file_name() {
        Some(name) => match name.to_str() {
            Some(text) => {
                let stem = text
                    .strip_suffix(".git")
                    .filter(|s| !s.is_empty())
                    .unwrap_or(text);
                parent.join(format!("{stem}.plan"))
            }
            // A non-UTF-8 repo name cannot be pattern-matched for the suffix,
            // but it can still be *appended to* losslessly, which keeps the
            // one-store-per-repo guarantee even where the strip is skipped.
            None => {
                let mut stem = OsString::from(name);
                stem.push(".plan");
                parent.join(stem)
            }
        },
        // `root` is a filesystem root, or empty: there is no name to be a
        // sibling of, so fall back to naming the store inside it.
        None => root.join(FALLBACK_STORE_NAME),
    }
}

/// The bare plan repo for a store: always the store's path with `.git`
/// appended. Nothing derives it any other way and nothing configures it.
pub fn bare_dir(store: &Path) -> PathBuf {
    let parent = store.parent().unwrap_or(Path::new(""));
    match store.file_name() {
        Some(name) => {
            let mut bare = OsString::from(name);
            bare.push(".git");
            parent.join(bare)
        }
        None => store.join(".git"),
    }
}

/// The file whose `flock` makes one process at a time the writer of `store`:
/// always the store's own path with `.write-lock` appended.
///
/// A sibling, built the way `workctl` builds `<store>.supervisor.pid`, and the
/// choice is not cosmetic. The lock has to be taken before a save knows
/// whether the store may be written at all — before the bootstrap, which is
/// what refuses a path that turns out to be somebody else's directory.
/// Anything under [`sidecar_dir`] would therefore have to create the bare
/// repository's directory first, leaving a repo on a path forgectl was about
/// to decline to touch. A sibling needs only the parent a store on this path
/// needs anyway.
///
/// **Why this appends to the whole path rather than taking [`Path::file_name`]
/// the way [`bare_dir`] does, and why that is not a tidy-up waiting to
/// happen.** `file_name` answers `None` for `.`, `..` and `/`, so that shape
/// needs a fallback arm — and the only thing such an arm can name is a path
/// *inside* the store. The store is a git checkout whose cleanliness a save
/// asserts and a human reads, so a lock file living in it leaves that checkout
/// permanently dirty; the arm that was here did exactly that. Appending has no
/// arm to get wrong. `workctl` builds `<store>.supervisor.pid` by appending to
/// the whole path too, and has never had a branch to get wrong either.
///
/// Trailing separators go first, because a shell completing `--db ../ctl.plan`
/// leaves one on the end and a bare append would then produce
/// `../ctl.plan/.write-lock` — the file inside the checkout that this shape
/// exists to make unreachable.
pub fn write_lock_path(store: &Path) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let spelled = store.as_os_str().as_bytes();
    let named = match spelled.iter().rposition(|byte| *byte != b'/') {
        Some(last) => &spelled[..=last],
        // Separators all the way down, or nothing at all. `/` has no sibling
        // under any scheme, here or in `workctl`, and a store cannot be there
        // anyway: `resolve_plan_path` never yields it and `is_managed` would
        // want `/plan.yaml`.
        None => spelled,
    };
    let mut lock = named.to_vec();
    lock.extend_from_slice(b".write-lock");
    PathBuf::from(OsString::from_vec(lock))
}

/// Where node-local sidecars (`derived.json`, `local.json`) live: inside the
/// bare repo's directory, which is in no tree and no ref.
///
/// This is why the checkout contains no gitignored files and no `.gitignore` at
/// all. `git status` in the checkout never sees these, `git add -A` cannot
/// stage them even by accident, and a future `clone`/`fetch` never transfers
/// them — so no single ignore rule is what stands between a sync and a commit
/// full of derived state.
pub fn sidecar_dir(store: &Path) -> PathBuf {
    bare_dir(store).join("forgectl")
}

/// Whether `store` is a plan store this tool manages.
///
/// Emphatically **not** `Path::exists()`, which is true for an empty directory
/// and for a directory someone happened to create with the store's name. The
/// three `tree-status` oracles in the CLI hang off this answer, and getting it
/// wrong flips the Stop hook from exit 128 (not applicable) to exit 1 (dirty
/// trunk), which blocks session exit in every non-forgectl repo on the machine.
/// `plan.yaml` being a regular file is the narrowest fact that means "a store
/// was actually written here".
pub fn is_managed(store: &Path) -> bool {
    store.join("plan.yaml").is_file()
}

#[cfg(test)]
mod tests {
    include!("tests/paths.rs");
}
/// The branch every plan file lives on.
///
/// Deliberately not `main` or `master`: a store's history shows up in `git
/// log`, in a future refspec and in whatever a human types when they go
/// looking, and `plan` is unmistakable in all three. Nothing derives this and
/// nothing configures it.
pub const PLAN_BRANCH: &str = "plan";

/// The fully-qualified form of [`PLAN_BRANCH`], for plumbing that will not
/// take a short name.
pub(super) const PLAN_REF: &str = "refs/heads/plan";

/// Subject of the one commit a bootstrap makes. It has an empty tree: the
/// store's first *content* arrives with the save that triggered the bootstrap.
pub(super) const BOOTSTRAP_SUBJECT: &str = "plan store created by forgectl";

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
    let store = self::anchored(store.to_path_buf());
    let bare = self::bare_dir(&store);
    let parent = match bare.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        // A relative store name like `.forgectl.plan` has no parent to speak
        // of. `self::anchored` has already ruled that out for every store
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
/// Deliberately not [`self::is_managed`] either: that answers "was a store
/// ever written here", which is about `plan.yaml` and says nothing about git.
///
/// Two filesystem facts, no subprocess. `.git` being a *file* is what a linked
/// worktree has and what a plain directory, a bare repo and a normal
/// checkout do not; the bare repo's `HEAD` is the other half of the pair. The
/// no-subprocess part is load-bearing: an empty change set — every `sync`
/// arm's whole product — must reach neither git nor this check.
pub(crate) fn is_live_checkout(store: &Path) -> bool {
    store.join(".git").is_file() && self::bare_dir(store).join("HEAD").is_file()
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
        self::bare_dir(store).display()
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
pub(super) fn decline_before_locking(store: &Path) -> Result<(), String> {
    // `HEAD` as a regular file is git's own smallest "there is a repository
    // here", exactly as in `bootstrap`, and a store that has one is a store
    // this question is not about: the lock file belongs beside it.
    if self::bare_dir(store).join("HEAD").is_file() {
        return Ok(());
    }
    refuse_an_occupied_store_path(store)
}
