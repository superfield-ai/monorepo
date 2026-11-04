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
        const TEST: &str =
            "plan::tests::a_save_under_an_inherited_git_dir_still_writes_to_the_plan_store";
        const STORE: &str = "FORGECTL_TEST_HOOK_ENV_STORE";
        // Child mode: both saves, under the hook environment the parent gave
        // this process alone. `tests-never-mutate-process-env`: that
        // environment used to be set on the whole test process, where every
        // other test thread's git read it too.
        if crate::test_home::is_rerun_of(TEST) {
            let store = PathBuf::from(std::env::var_os(STORE).expect("the parent names the store"));
            let mut db = Database::new();
            db.add_feature(feature("a"));
            db.save(&store)
                .expect("a save under a hook's environment must still create the store");
            let mut db2 = Database::load(&store).unwrap_or_default();
            db2.add_feature(feature("b"));
            db2.save(&store)
                .expect("a save under a hook's environment must still commit");
            return;
        }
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

        // Exactly what git puts in a hook's environment, given to the child
        // that makes the saves.
        let git_dir = code.join(".git");
        let index = code.join(".git/index");
        crate::test_home::rerun_with_env(
            TEST,
            &[
                ("GIT_DIR", Some(git_dir.as_os_str())),
                ("GIT_WORK_TREE", Some(code.as_os_str())),
                ("GIT_INDEX_FILE", Some(index.as_os_str())),
                (STORE, Some(store.as_os_str())),
            ],
            None,
        );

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
            .replace("format_version: 5", "format_version: 99");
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
