//! The plan store: the ledger as a directory of YAML files under its own git
//! repository, rather than one opaque bincode blob.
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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::dag;
use crate::db::Database;
use crate::plan::schema::FileRead;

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

/// Create the bare plan repo and check its `plan` branch out at `store`.
///
/// Called by the first **mutating** save against a path that does not exist. A
/// read-only invocation never lands here: `load` on a missing store returns an
/// empty `Database` and creates nothing, so `fctl show-plan` in an unrelated
/// repo cannot leave a plan store behind.
///
/// The sequence is plumbing rather than porcelain, and the reason is version
/// floor: the obvious `git worktree add --orphan` needs git ≥ 2.42, so instead
/// an empty tree is built with `mktree`, committed with `commit-tree`, and the
/// branch is created by writing the ref directly. That works on every git that
/// has `worktree add` at all.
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
/// The identity is only written when git cannot already find one, so a human's
/// own `user.name`/`user.email` keeps authoring their plan commits.
pub fn bootstrap(store: &Path) -> Result<(), String> {
    let store = absolutize(store)?;
    let bare = paths::bare_dir(&store);
    let parent = match bare.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        // A relative store name like `.forgectl.plan` has no parent to speak
        // of; `absolutize` should already have prevented this, so this is a
        // belt to its braces rather than a live path.
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent)
        .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;

    let bare_arg = git::arg(&bare)?;
    let store_arg = git::arg(&store)?;

    git::output(&parent, &["init", "--bare", "-q", bare_arg])?;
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

    let tree = git::output(&bare, &["mktree"])?;
    let commit = git::output(&bare, &["commit-tree", &tree, "-m", BOOTSTRAP_SUBJECT])?;
    git::output(&bare, &["update-ref", PLAN_REF, &commit])?;
    git::output(&bare, &["symbolic-ref", "HEAD", PLAN_REF])?;
    git::output(
        &bare,
        &["worktree", "add", "--quiet", store_arg, PLAN_BRANCH],
    )?;
    Ok(())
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
    use crate::model::{FeatureKind, FeatureStatus};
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

    /// Criterion 7, and the exact inversion of what the bincode header did:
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
}
