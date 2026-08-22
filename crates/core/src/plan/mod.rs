//! The plan store: the ledger as a directory of YAML files under its own git
//! repository, rather than one opaque binary blob.
//!
//! `Database::load` and `Database::save` keep their signatures and delegate
//! here, so nothing above `crates/core/src/db.rs` knows the store changed.
//!
//! Submodules land one per implementation step; only the ones whose files
//! exist are declared, so the tree always compiles.

pub mod git;
pub mod paths;
pub mod schema;
pub mod sidecar;
pub mod yaml;

pub use paths::{bare_dir, is_managed, resolve_plan_path, sibling_plan_path, sidecar_dir};

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::dag;
use crate::db::Database;
use crate::plan::schema::FileRead;
use crate::types::{Feature, GroupChild};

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
/// that keeps `fctl tree-status` from creating a store in an unrelated repo.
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
/// missing store returns an empty `Database` and creates nothing, so `fctl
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
    let store = absolutize(store)?;
    let bare = paths::bare_dir(&store);
    let parent = match bare.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        // A relative store name like `.forgectl.plan` has no parent to speak
        // of; `absolutize` should already have prevented this, so this is a
        // belt to its braces rather than a live path.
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
fn is_live_checkout(store: &Path) -> bool {
    store.join(".git").is_file() && paths::bare_dir(store).join("HEAD").is_file()
}

/// Refuse to create a plan repo underneath a directory that already holds
/// something.
///
/// Raised before the first byte is written, which is the entire point. The
/// case that made it necessary: `mkdir foo.plan && fctl --db foo.plan import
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

/// Make `path` absolute without touching the filesystem.
///
/// `git worktree add` resolves a relative target against the repo it is run
/// in — which here is the *bare* repo, not the caller's directory — so a
/// relative store path would silently check out in the wrong place. Resolving
/// against the process's own directory first is what keeps `--db
/// .forgectl.plan` meaning what it reads as. Deliberately not
/// `fs::canonicalize`: the store does not exist yet at bootstrap time.
fn absolutize(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|e| format!("could not read the current directory: {e}"))?;
    Ok(cwd.join(path))
}

// --- Load ---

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
    pub upgraded: usize,
    pub poison: Option<String>,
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
/// repository must not leave a plan store behind, and `fctl tree-status`
/// running from the Stop hook is exactly that invocation.
///
/// The order of the rest is forced by what depends on what:
///
/// 1. index and read every file, stashing its bytes in the baseline;
/// 2. `plan.yaml` for the project settings;
/// 3. each entity file, dispatching on its declared format version;
/// 4. the sidecars, which restore the derived facts *and the claim lease*;
/// 5. `dag::recompute_status` over every feature — which is step 5 precisely
///    because the claim lease from step 4 is the only input that derives
///    `InProgress`.
///
/// Not one git subprocess anywhere in it. The Stop hook runs `fctl
/// tree-status` under a 15-second timeout and exits 0 on every path, so
/// anything slow or blocking here degrades to trunk protection quietly
/// switching itself off.
pub fn load(store: &Path) -> Result<(Database, StoreState), String> {
    if !store.exists() {
        return Ok((Database::new(), StoreState::default()));
    }

    let mut state = StoreState::default();
    let mut db = Database::new();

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

    for slot in index(store, "features")? {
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
        if db.features.insert(slot.id.clone(), feature).is_some() {
            warn_duplicate("feature", &slot);
        }
    }

    for slot in index(store, "groups")? {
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
        if db.groups.insert(slot.id.clone(), group).is_some() {
            warn_duplicate("group", &slot);
        }
    }

    sidecar::hydrate(store, &mut db);

    let now = now_secs();
    for feature in db.features.values_mut() {
        dag::recompute_status(feature, now);
    }

    Ok((db, state))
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
fn index(store: &Path, kind: &str) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    collect(store, &PathBuf::from(kind), &mut slots)?;
    for month in archive_months(store)? {
        collect(store, &month.join(kind), &mut slots)?;
    }
    Ok(slots)
}

/// The `archive/<YYYY>/<MM>` directories, in order, or nothing at all if the
/// store has never archived anything.
fn archive_months(store: &Path) -> Result<Vec<PathBuf>, String> {
    let archive = PathBuf::from("archive");
    let mut months = Vec::new();
    for year in subdirectories(&store.join(&archive))? {
        let year_rel = archive.join(&year);
        for month in subdirectories(&store.join(&year_rel))? {
            months.push(year_rel.join(month));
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

fn warn_duplicate(kind: &str, slot: &Slot) {
    eprintln!(
        "{} '{}' was read twice; {} is the copy that wins. One of the two files is \
         stale — delete it.",
        kind,
        slot.id,
        slot.relative.display()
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
/// 4. **diff**, and re-read from disk every file we mean to overwrite. That
///    re-read is the per-entity replacement for the old whole-file
///    `(mtime, length)` stamp, and it is finer: another process rewriting
///    feature X does not stop us saving our change to feature Y.
/// 5. **short-circuit an empty change set** — after the sidecars, which is
///    where a sync's work actually goes — with no git subprocess of any kind.
/// 6. **write, stage, commit once**, and adopt what was written as the new
///    baseline, so our own write is not a conflict for our next save.
pub fn save(store: &Path, db: &Database, state: &mut StoreState) -> Result<(), String> {
    if !is_live_checkout(store) && bootstrap(store)? == Bootstrapped::Reattached {
        // The checkout was missing, so the `load` that produced `db` read an
        // empty store — but the branch was there the whole time and has just
        // been checked out again, so the store now holds every entity that
        // load could not see. Projecting `db` over that would write an empty
        // `plan.yaml` across the real one and leave the whole ledger as
        // untracked-but-unknown files that the *next* save would then diff
        // against and delete. There is no honest merge to do here and nothing
        // has been lost, so stop: the re-run reads the restored store and does
        // exactly what was asked.
        return Err(format!(
            "the plan checkout at {} was missing and has been restored from {}. \
             This command's plan was loaded before that, so it does not know what \
             the restored store holds and saving it would write over the ledger. \
             Nothing has been changed — re-run this command.",
            store.display(),
            paths::bare_dir(store).display()
        ));
    }

    // The message already names the file and both versions, and says what to
    // do about it; a save has nothing to add to it.
    if let Some(poison) = &state.poison {
        return Err(poison.clone());
    }

    let desired = schema::render(db, &completion_dates(store, db, state))?;
    let change = Changes::between(&state.baseline, &desired);

    // Everything past this line is the part a sync must never reach — and
    // note that the sidecars are still written on the way out of it. A sync's
    // whole product is derived state, and it has to land durably even
    // though — because — none of it belongs in a commit.
    if change.is_empty() {
        return sidecar::write(store, db);
    }

    change.check_for_concurrent_writes(store, &state.baseline)?;
    change.apply(store, &desired)?;
    sidecar::write(store, db)?;
    commit(store, &change)?;

    // Our own write is not a conflict for the next save from this process.
    state.baseline = desired;
    Ok(())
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

    /// Refuse the save if another process has changed one of the entities we
    /// are about to overwrite or delete.
    ///
    /// This is the whole of the concurrency story, and it is deliberately not
    /// a lock: `plan-write-lock` owns waiting, timeouts and stale-lock
    /// recovery. What is owed here is the guarantee the old `(mtime, length)`
    /// stamp gave — a save never silently discards a concurrent writer's work
    /// — and a per-file comparison against the bytes we read at load gives it
    /// at finer granularity, with no lock file, no new dependency and no git
    /// subprocess.
    ///
    /// A path the baseline never held is not checked: a database that was
    /// never loaded has nothing to conflict with, which is the contract
    /// `a_fresh_database_saves_without_a_conflict_check` has always asserted.
    fn check_for_concurrent_writes(
        &self,
        store: &Path,
        baseline: &BTreeMap<PathBuf, String>,
    ) -> Result<(), String> {
        for relative in self.touched() {
            let Some(loaded) = baseline.get(relative) else {
                continue;
            };
            let path = store.join(relative);
            let current = std::fs::read_to_string(&path).unwrap_or_default();
            if &current != loaded {
                return Err(format!(
                    "{} changed on disk since it was loaded — another forgectl or \
                     workctl process has written to it. Refusing to save, because \
                     doing so would discard that work. Re-run this command.",
                    relative.display()
                ));
            }
        }
        Ok(())
    }

    /// Put the projection on disk: every changed file written, every path the
    /// projection dropped removed.
    fn apply(&self, store: &Path, desired: &BTreeMap<PathBuf, String>) -> Result<(), String> {
        for relative in &self.writes {
            let text = desired
                .get(relative)
                .expect("every write comes from the projection it is diffed against");
            write_atomically(&store.join(relative), text)?;
        }
        for relative in &self.deletes {
            let path = store.join(relative);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                // Somebody removing the file we were going to remove has
                // produced the state we wanted; that is not a failure.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("could not remove {}: {}", path.display(), e)),
            }
        }
        Ok(())
    }
}

/// Write one file so that a reader sees either all of it or none of it.
///
/// The temporary lands in the same directory as its target, because `rename`
/// is only atomic within a filesystem, and is `fsync`ed before the rename
/// because a rename that beats its own data to disk yields an empty plan file
/// after a power loss — which the store would then read as a corrupt entity
/// and refuse the whole plan for.
fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no directory to be written into", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no usable file name", path.display()))?;
    let tmp = parent.join(format!(".{}.tmp", name));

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
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!(
            "could not rename {} -> {}: {}",
            tmp.display(),
            path.display(),
            e
        )
    })
}

/// Stage what changed and record it as exactly one commit.
///
/// `add -A` rather than a pathspec list because the checkout is the store's
/// alone: anything in it that git does not already have is something a save
/// put there. The `diff --cached --quiet` guard afterwards is not redundant —
/// a human may have committed our exact change from inside the checkout
/// between the write and the stage, and "nothing to commit" must read as
/// success rather than as a failed commit.
fn commit(store: &Path, change: &Changes) -> Result<(), String> {
    git::output(store, &["add", "-A", "--", "."])?;
    if git::succeeds(store, &["diff", "--cached", "--quiet"]) {
        return Ok(());
    }
    let subject = commit_subject();
    let body = commit_body();
    match git::output(store, &["commit", "-q", "-m", &subject, "-m", &body]) {
        Ok(_) => Ok(()),
        Err(failure) => Err(rollback(store, change, failure)),
    }
}

/// Undo a failed commit by restoring only the paths this save wrote.
///
/// Emphatically not `reset --hard` or `clean -fd`: the checkout is a working
/// tree a human may be editing, and a save that fails is no licence to delete
/// their uncommitted work. Every path here is one this save itself created,
/// overwrote or removed, so putting each back is exactly as much undo as we
/// are entitled to.
fn rollback(store: &Path, change: &Changes, failure: String) -> String {
    let mut trouble = Vec::new();
    for relative in change.touched() {
        let Ok(arg) = git::arg(relative) else {
            continue;
        };
        if git::succeeds(store, &["cat-file", "-e", &format!("HEAD:{}", arg)]) {
            // In the last commit: check it out and both the index entry and
            // the working file go back to what they were.
            if let Err(e) = git::output(store, &["checkout", "HEAD", "--", arg]) {
                trouble.push(e);
            }
        } else {
            // Ours entirely: unstage it, then remove it.
            let _ = git::output(
                store,
                &[
                    "rm",
                    "--cached",
                    "--quiet",
                    "--force",
                    "--ignore-unmatch",
                    "--",
                    arg,
                ],
            );
            let path = store.join(relative);
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    trouble.push(format!("could not remove {}: {}", path.display(), e));
                }
            }
        }
    }
    if trouble.is_empty() {
        return format!(
            "{}\nNothing was left behind: every file this save wrote has been put back \
             the way it was.",
            failure
        );
    }
    format!(
        "{}\nWorse, undoing it did not fully work either, so {} may hold files this save \
         wrote:\n{}",
        failure,
        store.display(),
        trouble.join("\n")
    )
}

/// The commit's subject, built from this process's own argv.
///
/// Free, because a save runs inside the process that was asked to do the
/// mutating: `fctl merge-feature plan-file-format`, `workctl loop --max 5`.
/// The result is a plan history a human can read without cross-referencing
/// anything, and it costs no plumbing anywhere else — no caller passes a
/// message down, so no caller changes.
///
/// Control characters are flattened to spaces because an argument may hold
/// one and a subject with a newline in it is two subjects to git.
fn commit_subject() -> String {
    let mut words: Vec<String> = Vec::new();
    for (position, argument) in std::env::args().enumerate() {
        // argv[0] is a path; its last component is the name a human knows.
        words.push(if position == 0 {
            Path::new(&argument)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("forgectl")
                .to_string()
        } else {
            argument
        });
    }
    let line = printable(&words.join(" "));
    let subject: String = line.trim().chars().take(SUBJECT_LIMIT).collect();
    let subject = subject.trim_end().to_string();
    if subject.is_empty() {
        return "forgectl updated the plan".to_string();
    }
    subject
}

/// The commit's body: the argv in full, since the subject is truncated, and
/// the format version, so a future reader of this history knows which reader
/// wrote it without opening a file.
fn commit_body() -> String {
    let argv: Vec<String> = std::env::args().map(|a| printable(&a)).collect();
    format!(
        "{}\n\nPlan-Format: {}",
        argv.join(" "),
        schema::PLAN_FORMAT_VERSION
    )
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
        dates
            .features
            .insert(id.clone(), resolver.resolve(id, feature, state));
    }

    let ids: Vec<&String> = db.groups.keys().collect();
    for id in ids {
        if let Some(at) = group_completion(db, id, &dates) {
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
fn group_completion(db: &Database, group_id: &str, dates: &schema::CompletedAt) -> Option<u64> {
    if !dag::group_complete(&db.features, &db.groups, group_id) {
        return None;
    }
    let mut beneath = BTreeSet::new();
    descendant_features(db, group_id, &mut BTreeSet::new(), &mut beneath);
    if beneath.is_empty() {
        return None;
    }
    let mut latest = 0;
    for feature_id in beneath {
        // A child that is not in the archive is a child that is not done, and
        // the group cannot be filed under a date that has not happened.
        let at = dates.features.get(&feature_id)?;
        latest = latest.max(*at);
    }
    Some(latest)
}

/// Every feature reachable from `group_id`, however deeply nested.
///
/// `seen` is not defensive tidiness: `add_child_group` deliberately does not
/// reject a containment cycle (validation reports one, mutation never
/// refuses), so a cycle is a shape this walk can actually be handed.
fn descendant_features(
    db: &Database,
    group_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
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
                out.insert(id.clone());
            }
            GroupChild::Group(id) => descendant_features(db, id, seen, out),
        }
    }
}

/// The completion-date policy, and the cache that keeps it cheap.
///
/// Four sources in descending order of how much they actually know:
///
/// 1. the date the entity is *already* archived under — an archived file's
///    date never moves, or the file would migrate between months on every
///    save and the archive would stop being a record;
/// 2. the merge commit's own date, when the feature carries one;
/// 3. one scan of trunk for the `merge: <id>` subject `merge-feature` writes.
///    Only 4 of this repository's 18 merged features carry a `merge_commit`,
///    but all 18 have that subject on trunk, so this is the source that makes
///    a migration land in the right months rather than all in one;
/// 4. the plan repository's own HEAD date, then the clock.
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
    code_repo: PathBuf,
}

impl<'a> Dates<'a> {
    fn new(store: &'a Path, trunk: &str) -> Self {
        Dates {
            store,
            trunk: trunk.to_string(),
            scanned: None,
            head: None,
            now: now_secs(),
            // The process is running in the code repository — that is where
            // its `--db` was resolved from and where every other git command
            // forgectl runs goes.
            code_repo: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }

    fn resolve(&mut self, id: &str, feature: &Feature, state: &StoreState) -> u64 {
        if let Some(at) = archived_completion(state, "features", id) {
            return at;
        }
        if let Some(sha) = &feature.merge_commit {
            if let Some(at) = commit_date(&self.code_repo, sha) {
                return at;
            }
        }
        if let Some(at) = self.trunk_scan().get(id).copied() {
            return at;
        }
        if let Some(at) = self.plan_head() {
            return at;
        }
        self.now
    }

    fn trunk_scan(&mut self) -> &BTreeMap<String, u64> {
        self.scanned.get_or_insert_with(|| {
            let mut found = BTreeMap::new();
            let result = git::run(
                &self.code_repo,
                &["log", "--format=%ct %s", &self.trunk, "--"],
            );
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

/// The committer date of one revision, or `None` if git cannot resolve it.
fn commit_date(dir: &Path, revision: &str) -> Option<u64> {
    let result = git::run(dir, &["log", "-1", "--format=%ct", revision, "--"]);
    if !result.ok {
        return None;
    }
    result.stdout.trim().parse().ok()
}

/// The `completed_at` an entity is already archived under, read back out of
/// the file the load captured.
///
/// Read from the baseline rather than from the `Database`, because the model
/// has no field for it: completion dates live in the archived file and the
/// path derived from it, and nowhere else. Re-resolving one every save would
/// walk a feature between months whenever a fallback source changed its mind.
fn archived_completion(state: &StoreState, kind: &str, id: &str) -> Option<u64> {
    let suffix = PathBuf::from(kind).join(format!("{}.yaml", id));
    for (relative, text) in &state.baseline {
        if !relative.starts_with("archive") || !relative.ends_with(&suffix) {
            continue;
        }
        let probe: CompletionProbe = yaml::parse(text).ok()?;
        return probe.completed_at;
    }
    None
}

/// Just enough of any archived file to read the date it was filed under.
///
/// Deliberately not the whole `FeatureFileV1`/`GroupFileV1` pair: one probe
/// serves both, and a file that is at a version we cannot fully read still
/// answers this question.
#[derive(Debug, Default, Deserialize)]
struct CompletionProbe {
    #[serde(default)]
    completed_at: Option<u64>,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
    use crate::plan::test_support::lock_process_env;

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
        let root = std::env::temp_dir().join("forgectl-plan-bootstrap-test");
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
        let root = std::env::temp_dir().join("forgectl-plan-bootstrap-identity-test");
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
        let root = std::env::temp_dir().join(format!("forgectl-plan-load-{}", name));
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
    /// The second half is new and matters more than the first. `fctl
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

        let db = Database::load(&store).expect("the store must load");

        assert_eq!(db.features.len(), 2, "both trees are one map");
        let shipped = db
            .features
            .get("shipped")
            .expect("an archived feature must resolve by id like any other");
        assert_eq!(shipped.status, FeatureStatus::Merged);
        assert_eq!(shipped.problem, "the problem with shipped");
        assert_eq!(shipped.branch_name, "feature/shipped");
        assert_eq!(
            db.features["active"].status,
            FeatureStatus::Specced,
            "an active file carries no outcome, so its status is derived like any other"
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

        let db = Database::load(&store).expect("the store must load");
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

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(db.ci_command, "cargo test --workspace");
        assert_eq!(db.default_branch, "trunk");
        assert_eq!(db.groups.len(), 2, "both trees are one map for groups too");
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

    // --- Save ---

    /// A feature with every derived field at rest, so that a test which sets
    /// one is unambiguously the reason it is set.
    fn feature(id: &str) -> Feature {
        Feature {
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
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            ci_output: None,
        }
    }

    /// A scratch root for a save test. Separate from [`scratch`] only in name:
    /// these stores are real git repositories, so the cleanup at the end of
    /// each test has a bare repo and a linked worktree to take with it.
    fn save_scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("forgectl-plan-save-{}", name));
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
    /// child `fctl merge-feature` processes commit to the same store, so this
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
    /// nothing. `fctl import` is the live case — it builds a plan from a JSON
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
    /// The empty directory is the case `fctl import` lives on: a human runs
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

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An id that is not a plain file name must never reach the filesystem.
    ///
    /// The reproduction, verbatim: `fctl add-feature '../../pwned' …` rendered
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
}
