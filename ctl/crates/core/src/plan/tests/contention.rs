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
            // The child's own value, as its argv carried it into the subject. Only a `--skip`
            // that names one of the values this test handed its children counts: the seed
            // commit carries this process's argv, and in the CI lane that argv opens with
            // `--skip` arguments naming other tests (`ctl-lane-coverage`).
            let words: Vec<&str> = subject.split_whitespace().collect();
            let Some(named) = words
                .windows(2)
                .find(|pair| pair[0] == "--skip" && values.iter().any(|v| v == pair[1]))
                .map(|pair| pair[1])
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
