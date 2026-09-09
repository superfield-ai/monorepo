    use super::*;

    /// A directory that exists but is not a repository: git has an opinion,
    /// and the shim must hand it over rather than swallowing it.
    #[test]
    fn a_failing_command_carries_gits_own_words() {
        let dir = std::env::temp_dir();
        let err = output(&dir, &["rev-parse", "--verify", "refs/heads/no-such-ref"])
            .expect_err("rev-parse of a missing ref should fail");
        assert!(
            err.contains("rev-parse --verify refs/heads/no-such-ref"),
            "the failing command is not named: {err}"
        );
        assert!(
            err.contains(&dir.display().to_string()),
            "the directory is not named: {err}"
        );
    }

    /// `mktree` reading EOF immediately is what makes the bootstrap's empty
    /// tree possible, and it is only true because stdin is `/dev/null`. If
    /// this ever hangs, the shim stopped nulling stdin.
    #[test]
    fn stdin_is_closed_so_mktree_reads_an_empty_tree() {
        let dir = { sweep_dead_scratch_dirs_2fee9c72(); std::env::temp_dir() }.join(format!(
            "forgectl-plan-git-shim-mktree-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        output(&dir, &["init", "-q", "--bare", "."]).unwrap();

        let tree = output(&dir, &["mktree"]).unwrap();
        assert_eq!(
            tree, "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "expected git's well-known empty tree"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The counter is the whole basis of "`forgectl status` spawns nothing against
    /// the plan repo", and a counter that quietly stopped counting would make
    /// that assertion pass by saying nothing. So: it moves, once per call.
    #[test]
    fn every_spawn_is_counted() {
        let dir = std::env::temp_dir();
        let before = spawn_count();
        let _ = run(&dir, &["rev-parse", "--git-dir"]);
        let _ = run(&dir, &["rev-parse", "--git-dir"]);
        assert_eq!(spawn_count(), before + 2);

        // And a call that spawns nothing must not move it.
        let before = spawn_count();
        let _ = arg(Path::new("/tmp/plain"));
        assert_eq!(spawn_count(), before);
    }

    /// The repository variables this test sets, removed again however the
    /// test ends.
    struct InheritedEnv([&'static str; 3]);

    impl InheritedEnv {
        fn set(pairs: [(&'static str, std::path::PathBuf); 3]) -> Self {
            let names = pairs.each_ref().map(|(name, _)| *name);
            for (name, value) in pairs {
                std::env::set_var(name, value);
            }
            InheritedEnv(names)
        }
    }

    impl Drop for InheritedEnv {
        fn drop(&mut self) {
            for name in self.0 {
                std::env::remove_var(name);
            }
        }
    }

    /// `-C <dir>` is not enough on its own, and the environment that proves it
    /// is the one a git hook hands us.
    ///
    /// `GIT_DIR` and friends override `-C`, so a forgectl mutation run from a
    /// `post-commit` hook, a `git rebase -x` or a `git bisect run` used to
    /// stage and commit the *plan store's* files into the **code**
    /// repository — leaving that repo with a commit named after an forgectl
    /// command and a plan path it believed it tracked and could not find, and
    /// leaving the plan store's own change written but never committed. Exit
    /// code 0, no diagnostic.
    ///
    /// The assertion is deliberately about `--absolute-git-dir` rather than
    /// about any forgectl behaviour: it is the shortest question that has a
    /// different answer before and after, and it is the exact question every
    /// other call in this module implicitly asks.
    #[test]
    fn an_inherited_git_dir_cannot_redirect_a_call() {
        let _guard = crate::plan::test_support::lock_process_env();
        let root =
            { sweep_dead_scratch_dirs_2fee9c72(); std::env::temp_dir() }.join(format!("forgectl-plan-git-shim-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let aimed_at = root.join("aimed-at");
        let inherited = root.join("inherited");
        for dir in [&aimed_at, &inherited] {
            std::fs::create_dir_all(dir).unwrap();
            output(dir, &["init", "-q", "."]).unwrap();
        }

        // Removed on the way out by a guard rather than by the three lines
        // that used to follow the call, because these are *process*-global and
        // a panic between setting and unsetting them leaks them into every
        // later git in the run — including the ones that build fixtures for
        // other tests, which would then be built in the repository named here
        // instead of the one they name. The mutex above stops two tests
        // overlapping; only this stops one test poisoning the rest.
        let planted = InheritedEnv::set([
            ("GIT_DIR", inherited.join(".git")),
            ("GIT_WORK_TREE", inherited.clone()),
            ("GIT_INDEX_FILE", inherited.join(".git/index")),
        ]);
        let answered = output(&aimed_at, &["rev-parse", "--absolute-git-dir"]);
        drop(planted);

        let answered = answered.expect("rev-parse must work in a repository");
        assert!(
            answered.starts_with(aimed_at.to_str().unwrap()),
            "`-C` was overridden by the inherited environment: {answered}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The guard on the `-C`/`current_dir` pairing, checked rather than
    /// merely commented.
    ///
    /// It is what makes every other test in the workspace an assertion that no
    /// store path reaches git relative: a resolution that forgot to anchor one
    /// would trip this in whichever test first spawned git against it, instead
    /// of shipping a build whose every save fails at the last step. Debug only,
    /// because that is where `debug_assert!` exists — the fix a user relies on
    /// is the anchoring in `paths::resolve_plan_path`, not this.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "relative directory")]
    fn a_relative_directory_is_refused_in_debug_builds() {
        let _ = run(Path::new("some/store.plan"), &["rev-parse", "--git-dir"]);
    }

    /// `.` is the exception, and it has to keep working: the callers that ask
    /// git about the current directory rather than about a store spell it
    /// exactly that way, and it is the one relative name that means the same
    /// thing after being resolved twice.
    ///
    /// Asked in a repository of this test's own making, and asserted against
    /// *that* repository, because the two weaker versions of this test are
    /// both worthless. Reading whatever directory the test binary happens to
    /// run in is a test of somebody's checkout, and turns the suite red for
    /// the wrong reason. Asserting only "git either answered or complained" is
    /// satisfied by every possible outcome, including the exemption being
    /// deleted and the guard firing in a release build. Naming the repo pins
    /// both halves at once: the guard let `.` through, and git acted on the
    /// current directory rather than on some other one.
    #[test]
    fn the_current_directory_is_still_a_directory_git_may_be_asked_about() {
        let _guard = crate::plan::test_support::lock_process_env();
        let root = { sweep_dead_scratch_dirs_2fee9c72(); std::env::temp_dir() }.join(crate::plan::test_support::scratch_name(
            "forgectl-plan-git-shim-dot",
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        output(&root, &["init", "-q", "."]).unwrap();

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&root).unwrap();
        let asked = run(Path::new("."), &["rev-parse", "--absolute-git-dir"]);
        std::env::set_current_dir(previous).unwrap();

        assert!(asked.ok, "`.` was not asked about at all: {}", asked.stderr);
        let answered = std::fs::canonicalize(asked.stdout.trim()).unwrap();
        assert_eq!(
            answered,
            std::fs::canonicalize(root.join(".git")).unwrap(),
            "`.` reached git as some directory other than the current one"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_non_utf8_path_is_refused_rather_than_mangled() {
        assert_eq!(arg(Path::new("/tmp/plain")).unwrap(), "/tmp/plain");

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
            let err = arg(&bad).expect_err("a non-UTF-8 path should be refused");
            assert!(err.contains("not valid UTF-8"), "{err}");
        }
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_2fee9c72() {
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
