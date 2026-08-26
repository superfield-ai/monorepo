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
    use super::*;

    use crate::plan::test_support::{lock_process_env, scratch_name};

    /// Build a fixture by running `script` in `dir`.
    ///
    /// The repository variables are cleared for the same reason
    /// [`git::run_with_index`] clears them: `GIT_DIR` and its relatives are
    /// stronger than the directory a `git init` or `git worktree add` names,
    /// so a stray one in this process's environment would build the fixture in
    /// somebody else's repository and leave the assertion below describing a
    /// directory that was never created. These are process-global, and this is
    /// a test binary in which other tests set them.
    fn sh(dir: &Path, script: &str) {
        let mut command = std::process::Command::new("sh");
        for name in git::INHERITED_REPOSITORY_ENV {
            command.env_remove(name);
        }
        let out = command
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

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn in_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        let out = f();
        std::env::set_current_dir(previous).unwrap();
        out
    }

    /// An explicit `--db` must never be second-guessed by git resolution:
    /// standing in a repo that would derive its own sibling store changes
    /// nothing about the store that was named.
    #[test]
    fn an_explicit_store_path_beats_the_repo_it_was_typed_in() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-explicit");
        sh(&root, "git init -qb main");
        let resolved = in_dir(&root, || {
            resolve_plan_path(Some(PathBuf::from("/tmp/explicit.plan")))
        });
        assert_eq!(resolved, PathBuf::from("/tmp/explicit.plan"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A feature's linked worktree and the main checkout are two views of one
    /// project, so they must reach one ledger. Forking a second store here is
    /// the failure the common-dir walk exists to prevent.
    #[test]
    fn a_linked_worktree_and_its_main_checkout_share_one_store() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-worktree");
        let repo = root.join("ctl");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && echo one > tracked.txt && git add -A && git commit -qm init \
             && git worktree add -q ../wt-foo -b feature/w main",
        );
        let wt = root.join("wt-foo");

        let from_main = in_dir(&repo, || resolve_plan_path(None));
        let from_wt = in_dir(&wt, || resolve_plan_path(None));

        let expected = std::fs::canonicalize(&root).unwrap().join("ctl.plan");
        assert_eq!(from_main, expected);
        assert_eq!(
            from_wt, expected,
            "the worktree must resolve to the main checkout's store, not its own"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A `clone --bare` + `worktree add` layout. Two separate things are being
    /// asserted at once and both have bitten before: the anchor is the bare
    /// repo's own directory rather than its parent, and the trailing `.git` is
    /// stripped from the stem, so `proj.git` yields `proj.plan` — never
    /// `proj.git.plan`, and never the parent directory's name.
    #[test]
    fn a_bare_repo_resolves_to_a_sibling_plan_not_a_git_plan() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-bare");
        sh(&root, "git init -qb main --bare proj.git");
        sh(
            &root.join("proj.git"),
            "git worktree add -q ../wt -b checkout",
        );
        let wt = root.join("wt");

        let canonical = std::fs::canonicalize(&root).unwrap();
        let from_wt = in_dir(&wt, || resolve_plan_path(None));
        assert_eq!(
            from_wt,
            canonical.join("proj.plan"),
            "a bare repo must anchor a sibling `proj.plan`"
        );
        assert_ne!(from_wt, canonical.join("proj.git.plan"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two bare repos sharing a parent directory are unrelated projects. The
    /// `.git` strip must not merge them into one store — the collision this
    /// repo already paid for once, in the other direction.
    #[test]
    fn two_sibling_bare_repos_get_distinct_stores() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-siblings");
        sh(
            &root,
            "git init -qb main --bare a.git && git init -qb main --bare b.git",
        );
        sh(
            &root.join("a.git"),
            "git worktree add -q ../a-wt -b checkout",
        );
        sh(
            &root.join("b.git"),
            "git worktree add -q ../b-wt -b checkout",
        );

        let canonical = std::fs::canonicalize(&root).unwrap();
        let from_a = in_dir(&root.join("a-wt"), || resolve_plan_path(None));
        let from_b = in_dir(&root.join("b-wt"), || resolve_plan_path(None));

        assert_eq!(from_a, canonical.join("a.plan"));
        assert_eq!(from_b, canonical.join("b.plan"));
        assert_ne!(from_a, from_b, "sibling bare repos must not share a store");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any git repo there is no anchor, so resolution falls back to
    /// the store named `.forgectl.plan` *here* rather than erroring out — same
    /// shape as the `.forgectl.db` default it replaces.
    ///
    /// "Here" is nailed down to a directory, which is the whole difference
    /// between a default store that works and one that cannot be written: the
    /// bare name went straight to `git -C .forgectl.plan` in a child already
    /// started inside `.forgectl.plan`, so the documented default store of
    /// every non-git project refused every save with no user error involved.
    #[test]
    fn outside_a_git_repo_the_store_is_the_fallback_in_this_directory() {
        let _guard = lock_process_env();
        let dir = scratch("forgectl-plan-paths-non-git");
        let resolved = in_dir(&dir, || resolve_plan_path(None));
        assert_eq!(
            resolved,
            std::fs::canonicalize(&dir)
                .unwrap()
                .join(FALLBACK_STORE_NAME)
        );
        assert!(resolved.is_absolute());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relative `--db` names a store in the directory the command was run
    /// in, and resolution is the last place that is still known.
    ///
    /// The three shapes are the three a human types. Two of them used to reach
    /// git unchanged and fail there — `git -C <store>` runs in a child started
    /// *in* `<store>`, so the path was resolved twice and `forgectl --db ./p
    /// add-feature x` reported the feature added and then `fatal: cannot
    /// change to ./p`. The third, `../x`, is the one family that came out
    /// right anyway, because `../x` read from inside `../x` names `../x` again
    /// — which is exactly why the documented `--db ../ctl.plan` idiom hid the
    /// bug for as long as it did, and why it is pinned here: anchoring must
    /// not quietly send the shape that worked somewhere else.
    #[test]
    fn a_relative_explicit_store_is_anchored_at_the_working_directory() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-relative");
        let canonical = std::fs::canonicalize(&root).unwrap();
        let here = canonical.join("here");
        std::fs::create_dir_all(&here).unwrap();

        let resolve = |named: &str| {
            let named = named.to_string();
            in_dir(&here, || resolve_plan_path(Some(PathBuf::from(named))))
        };

        assert_eq!(resolve("./nested.plan"), here.join("nested.plan"));
        assert_eq!(resolve("nested.plan"), here.join("nested.plan"));
        assert_eq!(
            resolve("../sibling.plan"),
            canonical.join("here/../sibling.plan"),
            "`..` stays a `..`: resolving it lexically is a lie across a symlink"
        );
        for named in ["./nested.plan", "nested.plan", "../sibling.plan"] {
            assert!(
                resolve(named).is_absolute(),
                "`--db {named}` must not reach git as a relative path"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An absolute `--db` is still handed on untouched, `.` segments aside:
    /// every caller that passes one — six subprocess hand-offs, the shell's
    /// argv re-injection, the supervisor spawn — has to keep naming the store
    /// it named before.
    ///
    /// No working directory is set up for this one, and none is locked: an
    /// absolute store is the same store from anywhere, which is the property
    /// under test.
    #[test]
    fn an_absolute_store_survives_anchoring_unchanged() {
        assert_eq!(
            resolve_plan_path(Some(PathBuf::from("/srv/plans/./proj.plan"))),
            PathBuf::from("/srv/plans/proj.plan")
        );
    }

    /// The forge-managed oracle. An empty directory is the case that matters:
    /// under `Path::exists()` it read as managed, which flips `tree-status`
    /// from "not applicable" to "dirty trunk" and blocks session exit.
    #[test]
    fn is_managed_needs_plan_yaml_to_be_a_regular_file() {
        let store = scratch("forgectl-plan-paths-managed");
        assert!(!is_managed(&store), "an empty directory is not a store");
        assert!(
            !is_managed(&store.join("nope")),
            "a missing directory is not a store"
        );

        std::fs::create_dir_all(store.join("plan.yaml")).unwrap();
        assert!(
            !is_managed(&store),
            "a *directory* named plan.yaml is not a store"
        );
        std::fs::remove_dir(store.join("plan.yaml")).unwrap();

        std::fs::write(store.join("plan.yaml"), "format_version: 1\n").unwrap();
        assert!(is_managed(&store));

        let _ = std::fs::remove_dir_all(&store);
    }

    /// The bare repo and the sidecar directory are pure string derivations, and
    /// the one that is easy to get wrong is `bare_dir`: it appends to the
    /// store's *name*, so the result is a sibling `ctl.plan.git` and never a
    /// child `ctl.plan/.git`.
    #[test]
    fn the_bare_repo_and_sidecars_hang_off_the_store_name() {
        let store = Path::new("/home/l/superfield/ctl.plan");
        assert_eq!(
            bare_dir(store),
            Path::new("/home/l/superfield/ctl.plan.git")
        );
        assert_eq!(
            sidecar_dir(store),
            Path::new("/home/l/superfield/ctl.plan.git/forgectl")
        );
        assert_eq!(
            bare_dir(Path::new(".forgectl.plan")),
            Path::new(".forgectl.plan.git"),
            "a relative store stays relative"
        );
    }

    /// The path formula on its own, without a repo to grow around it.
    #[test]
    fn the_sibling_formula_strips_exactly_one_trailing_git() {
        assert_eq!(
            sibling_plan_path(Path::new("/home/l/superfield/ctl")),
            Path::new("/home/l/superfield/ctl.plan")
        );
        assert_eq!(
            sibling_plan_path(Path::new("/srv/git/proj.git")),
            Path::new("/srv/git/proj.plan")
        );
        assert_eq!(
            sibling_plan_path(Path::new("/srv/git/proj.git.git")),
            Path::new("/srv/git/proj.git.plan"),
            "only the last .git comes off"
        );
        assert_eq!(
            sibling_plan_path(Path::new("/srv/git/.git")),
            Path::new("/srv/git/.git.plan"),
            "stripping to an empty stem would name the parent's own directory"
        );
    }

    /// Standing inside the plan store must resolve to that store, not to a
    /// second one named after it.
    ///
    /// The checkout is a git worktree of `<store>.git`, so `--git-common-dir`
    /// there answers the *bare plan repo* and the sibling formula appended
    /// another `.plan`: `cd ctl.plan && forgectl status-summary` reported an empty
    /// ledger from `ctl.plan.plan`, and a mutating command would have
    /// bootstrapped a whole second store beside the real one. Both places a
    /// human ends up when they go looking — the checkout the docs tell agents
    /// to `git -C` into, and the bare repo beside it — are asserted.
    #[test]
    fn resolving_from_inside_the_store_lands_on_that_store() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-inside-store");
        let canonical = std::fs::canonicalize(&root).unwrap();
        let store = canonical.join("ctl.plan");
        crate::plan::bootstrap(&store).expect("bootstrap failed");

        let from_checkout = in_dir(&store, || resolve_plan_path(None));
        assert_eq!(
            from_checkout, store,
            "the plan checkout resolved to a second store"
        );

        let from_bare = in_dir(&bare_dir(&store), || resolve_plan_path(None));
        assert_eq!(
            from_bare, store,
            "the bare plan repo resolved to a second store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The write lock is never a file *in* the store, for any spelling of the
    /// store's path.
    ///
    /// The invariant is the whole reason [`write_lock_path`] appends to the
    /// path instead of rebuilding it from [`Path::file_name`], and the two
    /// ways of getting it wrong are both in this table. The
    /// `file_name`-and-fallback shape this replaced answered
    /// `<store>/.write-lock` for `.` and `..`, which is a dotfile inside a
    /// checkout whose cleanliness a save asserts. A bare append with no trim
    /// answers the same thing for a path a shell completed with a trailing
    /// separator. Either way the lock file's own name comes out as exactly
    /// `.write-lock` — a name that can only mean "inside something" — so that
    /// is what this asserts it never is.
    #[test]
    fn the_write_lock_is_a_sibling_however_the_store_is_spelled() {
        for spelling in [
            "/srv/plans/proj.plan",
            "/srv/plans/proj.plan/",
            "/srv/plans/proj.plan///",
            "proj.plan",
            "nested/deeper/proj.plan",
            ".",
            "..",
        ] {
            let lock = write_lock_path(Path::new(spelling));
            assert_ne!(
                lock.file_name().expect("a lock file always has a name"),
                ".write-lock",
                "the lock for `{spelling}` is a dotfile inside the store: {}",
                lock.display()
            );
        }

        // And for the spellings that name a directory, "not inside" is the
        // stronger statement it sounds like: same parent, name extended.
        for spelling in ["/srv/plans/proj.plan", "/srv/plans/proj.plan/"] {
            let store = Path::new(spelling);
            let lock = write_lock_path(store);
            assert_eq!(
                lock,
                Path::new("/srv/plans/proj.plan.write-lock"),
                "the lock for `{spelling}` is not the store's sibling"
            );
            assert!(
                !lock.starts_with(store),
                "the lock for `{spelling}` is under the store"
            );
        }
    }

    /// The name is not proof on its own. A real code repository that happens
    /// to be called `notes.plan` still gets its own sibling store, because it
    /// has no `refs/heads/plan` for the store test to find.
    #[test]
    fn a_code_repo_merely_named_dot_plan_still_gets_a_sibling_store() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-plan-paths-named-plan");
        let canonical = std::fs::canonicalize(&root).unwrap();
        sh(&root, "git init -qb main --bare notes.plan.git");
        sh(
            &canonical.join("notes.plan.git"),
            "git worktree add -q ../notes.plan -b checkout",
        );

        let resolved = in_dir(&canonical.join("notes.plan"), || resolve_plan_path(None));
        assert_eq!(
            resolved,
            canonical.join("notes.plan.plan"),
            "a repo with no plan branch is a code repo, whatever it is called"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
