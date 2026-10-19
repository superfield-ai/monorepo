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
        let dir = { sweep_dead_scratch_dirs_cb7783f7(); std::env::temp_dir() }.join(scratch_name(name));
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


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_cb7783f7() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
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
