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

use std::path::{Path, PathBuf};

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
}
