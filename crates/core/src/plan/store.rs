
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

