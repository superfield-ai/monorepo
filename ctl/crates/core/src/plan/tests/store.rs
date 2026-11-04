    use super::*;
    use crate::model::{FeatureKind, FeatureStatus};
    use crate::plan::test_support::{lock_process_env, scratch_name};

    /// An empty commit in `repo`, author and committer both dated `date`.
    ///
    /// `tests-never-mutate-process-env`: the dates go to this one git through
    /// `Command::env`; they used to be `std::env::set_var` on the whole test
    /// process, read by every other test thread's git meanwhile.
    fn commit_dated(repo: &Path, message: &str, date: &str) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["commit", "-q", "--allow-empty", "-m", message])
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .output()
            .expect("git must run");
        assert!(
            out.status.success(),
            "the dated commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Where a [`bootstrap_under_global`] child bootstraps its store.
    const BOOTSTRAP_STORE: &str = "FORGECTL_TEST_BOOTSTRAP_STORE";

    /// Bootstrap `store` in a child copy of `test` whose `GIT_CONFIG_GLOBAL`
    /// is `global`, and require it to succeed.
    ///
    /// `tests-never-mutate-process-env`: the fixture global used to be
    /// `std::env::set_var("GIT_CONFIG_GLOBAL", …)` on this process, which every
    /// other test thread's git read while it was being written. `bootstrap`'s
    /// git inherits the environment, so the child is given it through
    /// `Command::env` instead. The child branches on
    /// [`crate::test_home::is_rerun_of`] into [`bootstrap_child`].
    fn bootstrap_under_global(test: &str, store: &Path, global: &Path) {
        crate::test_home::rerun_with_env(
            test,
            &[
                ("GIT_CONFIG_GLOBAL", Some(global.as_os_str())),
                (BOOTSTRAP_STORE, Some(store.as_os_str())),
            ],
            None,
        );
    }

    /// The child half of [`bootstrap_under_global`]: `true` when this process
    /// is that child, after bootstrapping the store it was given.
    fn bootstrap_child(test: &str) -> bool {
        if !crate::test_home::is_rerun_of(test) {
            return false;
        }
        let store = std::env::var_os(BOOTSTRAP_STORE).expect("the parent names the store");
        bootstrap(Path::new(&store)).expect("bootstrap failed");
        true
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
        const TEST: &str =
            "plan::tests::bootstrap_creates_a_plan_repo_that_a_hostile_global_cannot_break";
        if bootstrap_child(TEST) {
            return;
        }
        let _guard = lock_process_env();
        let root = { sweep_dead_scratch_dirs_c37bc80a(); std::env::temp_dir() }.join(scratch_name("forgectl-plan-bootstrap-test"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let global = root.join("gitconfig-fixture");
        std::fs::write(&global, "[commit]\n\tgpgsign = true\n").unwrap();
        let store = root.join("proj.plan");
        bootstrap_under_global(TEST, &store, &global);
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
        const TEST: &str = "plan::tests::bootstrap_supplies_an_identity_only_when_git_has_none";
        if bootstrap_child(TEST) {
            return;
        }
        let _guard = lock_process_env();
        let root = { sweep_dead_scratch_dirs_c37bc80a(); std::env::temp_dir() }.join(scratch_name("forgectl-plan-bootstrap-identity-test"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let empty = root.join("gitconfig-empty");
        std::fs::write(&empty, "").unwrap();
        let bare = {
            let store = root.join("bare-identity.plan");
            bootstrap_under_global(TEST, &store, &empty);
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
            let store = root.join("human-identity.plan");
            bootstrap_under_global(TEST, &store, &mine);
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
    const PLAN_YAML: &str = "format_version: 5\n\
                             ci_command: 'cargo test --workspace'\n\
                             default_branch: 'trunk'\n";

    /// A scratch store under the system temp directory, emptied first.
    ///
    /// No git repository anywhere in these: `load` runs no subprocesses, and a
    /// fixture that needed one would be quietly disproving that.
    fn scratch(name: &str) -> PathBuf {
        let root = { sweep_dead_scratch_dirs_c37bc80a(); std::env::temp_dir() }.join(scratch_name(&format!("forgectl-plan-load-{}", name)));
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
            "format_version: 5\n\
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
            "format_version: 5\n\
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
    /// The second half is new and matters more than the first. `forgectl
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
    /// It is one map, and the two halves of it are not read the same way. The
    /// archived id is there from the moment the store loads — that is what
    /// keeps `feature_deps_closed` answering and `show-feature` resolving —
    /// but its *body* is not, because a load reads the archive's directory
    /// names and stops. `thaw` is the second half, and this test is the seam
    /// between them: the id, the month and the done-ness before any file is
    /// opened, and the record itself when something asks for it.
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

        let mut db = Database::load(&store).expect("the store must load");

        assert_eq!(db.features.len(), 2, "both trees are one map");
        let shipped = db
            .features
            .get("shipped")
            .expect("an archived feature must resolve by id like any other");
        assert!(
            shipped.status.is_done(),
            "a file in the archive is proof of done-ness on its own"
        );
        assert_eq!(
            shipped.archived_at,
            Some(schema::month_start(2026, 8)),
            "and the month it is filed under comes off the path, not out of the file"
        );
        let dormant = db.completion_fact("shipped").unwrap();
        assert_eq!(
            dormant.resolution,
            schema::CompletionResolution::Month,
            "an unopened archive path establishes only its month"
        );
        assert_eq!(dormant.source, schema::CompletionSource::Unknown);
        assert_eq!(
            db.features["active"].status,
            FeatureStatus::Specced,
            "an active file carries no outcome, so its status is derived like any other"
        );

        db.thaw_feature("shipped")
            .expect("the archived file must be readable on demand");
        let shipped = &db.features["shipped"];
        assert_eq!(shipped.status, FeatureStatus::Merged);
        assert_eq!(shipped.problem, "the problem with shipped");
        assert_eq!(shipped.branch_name, "feature/shipped");
        assert_eq!(
            shipped.archived_at,
            Some(1755820800),
            "and now it carries the instant the file records, not just the month"
        );
        let thawed = db.completion_fact("shipped").unwrap();
        assert_eq!(thawed.completed_at, 1_755_820_800);
        assert_eq!(thawed.resolution, schema::CompletionResolution::Exact);
        assert_eq!(thawed.source, schema::CompletionSource::Established);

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

        let mut db = Database::load(&store).expect("the store must load");
        db.thaw_feature("dropped")
            .expect("the archived file must be readable on demand");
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
                .replace("format_version: 5", "format_version: 99"),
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

    /// One file from the future must not take the plan down with it, even when
    /// what is wrong with it is its *syntax*.
    ///
    /// The reader's options are stricter than YAML on purpose — merge keys,
    /// duplicate keys, YAML 1.1 booleans and unbounded aliases are all refused
    /// — and a v2 writer is under no obligation to avoid any of them. The
    /// version probe used to run with those same options, so a newer file
    /// using one never got as far as being recognised as newer: the probe
    /// failed, a failed probe reads as corruption at our own version, and the
    /// load refused the whole store. `forgectl list-features` printed a caret
    /// diagram and "Refusing to continue", the untouched feature beside it was
    /// unreachable, and the only way back was to hand-edit the store.
    #[test]
    fn a_newer_file_with_syntax_this_reader_refuses_does_not_refuse_the_plan() {
        let store = scratch("newer-bad-syntax");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/untouched.yaml",
            &feature_file("untouched", ""),
        );
        // Plain YAML — an anchor and a merge key — that a v2 writer could
        // legitimately emit and this build's reader rejects by policy.
        put(
            &store,
            "features/futuristic.yaml",
            "format_version: 99\nid: 'futuristic'\ndefaults: &d\n  a: 'x'\nextra:\n  <<: *d\n",
        );

        let (db, state) = load(&store).expect("one future file must not refuse the plan");
        assert!(
            db.features.contains_key("untouched"),
            "the feature that has nothing to do with it must still load"
        );
        assert!(
            !db.features.contains_key("futuristic"),
            "a file this reader cannot make sense of is skipped, not guessed at"
        );
        let poison = state
            .poison
            .expect("and the store must be unwritable while it is there");
        assert!(poison.contains("futuristic.yaml"), "got: {poison}");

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
            "format_version: 5\nid: 'broken'\nrisk: [1, 2\n",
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

        let mut db = Database::load(&store).expect("the store must load");
        assert_eq!(db.ci_command, "cargo test --workspace");
        assert_eq!(db.default_branch, "trunk");
        assert_eq!(db.groups.len(), 2, "both trees are one map for groups too");
        db.thaw_group("e1-core")
            .expect("the archived group must be readable on demand");
        assert_eq!(db.groups["e1-core"].goal, "the goal of e1-core");

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Barriers load from `barriers/<id>.yaml`, a feature's `barriers` key
    /// points at them, and the loaded database schedules accordingly: the
    /// dependent is held until the prerequisite is done — here, archived.
    #[test]
    fn barriers_load_from_their_own_family_and_gate_the_ready_set() {
        let store = scratch("barriers");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/a.yaml", &feature_file("a", ""));
        put(
            &store,
            "features/z.yaml",
            &feature_file("z", "barriers:\n- 'after-a'\n"),
        );
        put(
            &store,
            "barriers/after-a.yaml",
            "format_version: 5\nid: 'after-a'\nname: 'after a'\nprerequisites:\n- 'a'\n\
             condition: 'all-complete'\n",
        );

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(db.barriers.len(), 1);
        assert_eq!(db.features["z"].barriers, vec!["after-a".to_string()]);
        assert!(!db.barrier_complete("after-a"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(!ready.contains(&"z".to_string()), "{ready:?}");
        assert_eq!(db.open_barriers("z"), vec!["after-a".to_string()]);

        // Archive `a`: the barrier completes off the stub alone, with no
        // archived file opened.
        std::fs::remove_file(store.join("features/a.yaml")).unwrap();
        put(
            &store,
            "archive/2026/08/features/a.yaml",
            &feature_file("a", "outcome: 'merged'\ncompleted_at: 1755820800\n"),
        );
        let db = Database::load(&store).expect("the store must load");
        assert!(db.barrier_complete("after-a"));
        assert_eq!(db.ready_features(), vec!["z".to_string()]);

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

    /// **Criterion 4, stated as sharply as a test can state it: the load does
    /// not open a single file under `archive/`.**
    ///
    /// The archived feature's file is not YAML at all. If anything in the load
    /// path ever parses the archive again — an index rebuilt from bodies, a
    /// completion date read back out of a file, a `thaw_all` that crept into
    /// `Database::load` — this test stops compiling a plan out of it and says
    /// so. Nothing else could catch that regression, because a *correct*
    /// archived file makes reading it and not reading it indistinguishable.
    ///
    /// What the load is still expected to know about that feature is
    /// everything the DAG asks of it: that the id exists, that it is done, and
    /// which month it is filed under. All three come out of the path.
    #[test]
    fn the_load_does_not_open_a_single_archived_file() {
        let store = scratch("unread-archive");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        put(
            &store,
            "archive/2026/03/features/shipped.yaml",
            "!!! this is not yaml, and nothing may parse it\n",
        );

        let mut db = Database::load(&store).expect("an unreadable archive is still a plan");

        assert!(
            db.features["shipped"].status.is_done(),
            "presence under archive/ is the whole proof of done-ness"
        );
        assert_eq!(
            db.features["shipped"].archived_at,
            Some(schema::month_start(2026, 3)),
            "and the month comes off the path"
        );
        assert_eq!(
            db.features["open"].problem, "the problem with open",
            "the active half is read in full, as it always was"
        );

        // The one command that genuinely needs the body is the one command
        // that fails, and it fails by name rather than by handing back the
        // stub as though it were the record.
        let err = db
            .thaw_feature("shipped")
            .expect_err("a body that cannot be parsed cannot be produced");
        assert!(
            err.contains("archive/2026/03/features/shipped.yaml"),
            "got: {err}"
        );
        assert!(
            err.contains("the rest of the plan loaded"),
            "the message must not claim the plan failed to load, because it did not: {err}"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// An active feature whose dependency is archived is still ready.
    ///
    /// This is the failure mode that makes "just drop archived records from
    /// the map" wrong, and it is total rather than partial: `feature_deps_closed`
    /// reads an id it cannot find as *not done*, so one archived dependency
    /// takes its dependant out of `select-next` permanently, and a plan whose
    /// first phase has shipped reports that there is nothing to work on.
    ///
    /// The archived file is deliberately unparseable, so that a pass can only
    /// come from the path. A test with a valid file there would still pass if
    /// the load quietly read the whole archive.
    #[test]
    fn an_archived_dependency_still_closes_an_active_features_deps() {
        let store = scratch("archived-dep");
        put(&store, "plan.yaml", PLAN_YAML);
        // `feature_file` writes `dependencies: []`, so the one edge this test
        // is about is patched into the fixture rather than parameterised into
        // the helper for a single caller.
        put(
            &store,
            "features/next.yaml",
            &feature_file("next", "").replace("dependencies: []", "dependencies:\n- 'shipped'"),
        );
        put(
            &store,
            "archive/2026/03/features/shipped.yaml",
            "!!! not yaml\n",
        );

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(
            db.features["next"].dependencies,
            vec!["shipped".to_string()]
        );
        assert!(
            db.feature_deps_closed("next"),
            "a dependency in the archive is a dependency that is done"
        );
        assert_eq!(
            db.select_next(None, 0).as_deref(),
            Some("next"),
            "and so the dependant is selectable"
        );

        let _ = std::fs::remove_dir_all(&store);
    }

    /// The group-shaped copy of the same stall, one level up.
    ///
    /// A group that has shipped is archived, and an active group naming it in
    /// `depends_on` must not be blocked by it. `group_blocked` asks
    /// `group_complete` of the dependency, and `group_complete` of a group
    /// that is not in the map at all answers `false` — so dropping archived
    /// groups blocks every phase that follows a finished one, forever.
    ///
    /// An archived group's stub has no children, which makes `group_complete`
    /// vacuously true of it. That is the right answer and not a lucky one: a
    /// group is only ever archived once every feature beneath it is done, so
    /// there is no open work for an empty child list to be hiding.
    #[test]
    fn an_archived_group_does_not_block_an_active_group_that_depends_on_it() {
        let store = scratch("archived-group-dep");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        put(
            &store,
            "groups/e2.yaml",
            &group_file("e2")
                .replace("children: []", "children:\n- kind: 'feature'\n  id: 'open'")
                .replace("depends_on: []", "depends_on:\n- 'e1'"),
        );
        put(&store, "archive/2026/03/groups/e1.yaml", "!!! not yaml\n");

        let db = Database::load(&store).expect("the store must load");
        assert!(
            db.group_complete("e1"),
            "a group in the archive is a group that finished"
        );
        assert!(
            db.group_blocked("e2").is_empty(),
            "so nothing that depends on it is blocked, got {:?}",
            db.group_blocked("e2")
        );
        assert_eq!(db.select_next(None, 0).as_deref(), Some("open"));

        let _ = std::fs::remove_dir_all(&store);
    }

    /// Selection and the plan views read the active set, and only it.
    ///
    /// Two of them at once because they are two halves of one claim: the
    /// *answers* `select_next` and `ready_features` give never mention an
    /// archived feature, and the *records* behind those answers are the ones
    /// the load actually read. `ready_features` skipping `is_done()` is what
    /// makes the first true and was true before this feature; the stub is what
    /// makes the second true.
    #[test]
    fn select_next_and_the_ready_set_never_offer_an_archived_feature() {
        let store = scratch("active-only-selection");
        put(&store, "plan.yaml", PLAN_YAML);
        put(&store, "features/open.yaml", &feature_file("open", ""));
        for id in ["one", "two", "three"] {
            put(
                &store,
                &format!("archive/2026/03/features/{id}.yaml"),
                &feature_file(id, "outcome: 'merged'\ncompleted_at: 1772000000\n"),
            );
        }

        let db = Database::load(&store).expect("the store must load");
        assert_eq!(db.features.len(), 4, "all four ids resolve");
        assert_eq!(
            db.ready_features(),
            vec!["open".to_string()],
            "but only the open one is work"
        );
        assert_eq!(db.select_next(None, 0).as_deref(), Some("open"));

        let _ = std::fs::remove_dir_all(&store);
    }

    // --- Save ---

    /// A feature with every derived field at rest, so that a test which sets
    /// one is unambiguously the reason it is set.
    fn feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("the problem with {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Specced,
            acceptance_criteria: vec!["it works".to_string()],
            checklist: Vec::new(),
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
            priority_rank: 0,
            barriers: Vec::new(),
            external_dependencies: Vec::new(),
            spec_quality: None,
            branch_sha: None,
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
        }
    }

    /// `ci-flake-audit-and-recheck-log`: a flake audit is one durable record
    /// in the plan store, `flake-audits/<id>.yaml`, committed like any other
    /// plan file, and it loads back whole — the grading receipt, the state
    /// and the recheck log with it.
    #[test]
    fn a_flake_audit_is_saved_to_its_own_family_and_loads_back_whole() {
        use crate::flake_audit::{self, Opening, OpenRequest, Outcome, Receipt, Run};
        let _guard = lock_process_env();
        let root = save_scratch("flake-audit");
        let store = root.join("proj.plan");
        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("repair"));
        let now = 1_793_145_600;
        let mut audit = flake_audit::open(
            OpenRequest {
                id: "store-lock".to_string(),
                test: "binary::store_lock::two_writers".to_string(),
                package: "forgectl".to_string(),
                repair_feature: "repair".to_string(),
                opening: Opening {
                    candidate: None,
                    candidate_sha: "c".to_string(),
                    outcomes: vec![Outcome::Pass, Outcome::Fail],
                    trunk_sha: "t".to_string(),
                    trunk_outcome: Outcome::Pass,
                },
                expires: None,
            },
            &db.features,
            &db.flake_audits,
            now,
        )
        .unwrap();
        let run = |tree: &str, outcome| Run {
            tree: tree.to_string(),
            sha: format!("{tree}-sha"),
            mode: "suite".to_string(),
            iteration: 1,
            outcome,
            duration_ms: 12,
            seed: None,
            resources: [("loadavg".to_string(), "0.5".to_string())].into(),
        };
        audit
            .record_grade(
                Receipt {
                    test: "binary::store_lock::two_writers".to_string(),
                    package: "forgectl".to_string(),
                    repeats: 2,
                    trees: [("trunk".to_string(), "t".to_string())].into(),
                    environment: [("image".to_string(), "monorepo-ci".to_string())].into(),
                    runs: vec![
                        run("candidate", Outcome::Pass),
                        run("trunk", Outcome::Pass),
                        run("trunk", Outcome::Fail),
                        run("trunk", Outcome::Infra),
                    ],
                },
                now,
            )
            .unwrap();
        audit.log_admission("other", "abc123", Some("run-1".to_string()), None, now);
        db.flake_audits.insert(audit.id.clone(), audit.clone());
        db.save(&store).expect("the save writes the audit");
        assert!(store.join("flake-audits/store-lock.yaml").is_file());
        assert_eq!(porcelain(&store), "", "the audit is committed, not left in the checkout");

        let loaded = Database::load(&store).expect("the store loads");
        assert_eq!(loaded.flake_audits.get("store-lock"), Some(&audit));
        assert!(loaded.flake_audits["store-lock"].skip_in_force());

        // A later save that changes nothing else rewrites only the audit.
        let mut db = loaded;
        let before = commits(&store);
        db.flake_audits.get_mut("store-lock").unwrap().retire("gone", now).unwrap();
        db.save(&store).expect("the second save commits");
        assert_eq!(commits(&store), before + 1);
        let reloaded = Database::load(&store).unwrap();
        assert!(!reloaded.flake_audits["store-lock"].is_open());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A scratch root for a save test. Separate from [`scratch`] only in name:
    /// these stores are real git repositories, so the cleanup at the end of
    /// each test has a bare repo and a linked worktree to take with it.
    fn save_scratch(name: &str) -> PathBuf {
        let root = { sweep_dead_scratch_dirs_c37bc80a(); std::env::temp_dir() }.join(scratch_name(&format!("forgectl-plan-save-{}", name)));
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

    /// Criterion 3, two-phase: a save on a node with no key produces an
    /// unsigned commit, and the *same* save on the same store with a node key
    /// configured produces one carrying an ssh signature.
    ///
    /// Both halves are asserted because only the pair distinguishes "the
    /// signing wiring worked" from "these commits were always signed by
    /// somebody's global git config" — the bare repo sets `commit.gpgsign
    /// false`, so a signature can only come from the `-S` this feature adds.
    /// The object header is read directly (`cat-file commit`) rather than
    /// through `%G?`, because `%G?` reports *verification*, and nothing here
    /// verifies anything: see `crate::node::SIGNING_IS_ATTRIBUTION`.
    #[test]
    fn a_plan_commit_is_signed_by_the_node_key_when_there_is_one() {
        let _guard = lock_process_env();
        let root = save_scratch("signed-by-the-node-key");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        let mut config = crate::config::Config::default();
        // Named explicitly rather than left at the default, which is relative
        // and would otherwise be resolved against whatever directory the test
        // binary happens to be standing in.
        config.node_key_path.value = root.join("absent.key");
        db.set_config(config.clone());

        db.add_feature(feature("auth"));
        db.save(&store).expect("the first save creates the store");
        let unsigned = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            !unsigned.contains("gpgsig"),
            "a node with no key must sign nothing:\n{unsigned}"
        );

        let key = root.join("node.key");
        let (identity, created) = crate::node::create(&key, "forgectl plan test").unwrap();
        assert_eq!(created, crate::node::Created::Generated);
        config.node_key_path.value = key;
        db.set_config(config);

        db.add_feature(feature("storage"));
        db.save(&store).expect("the second save commits");
        let signed = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            signed.contains("gpgsig"),
            "the node key must sign this node's plan commits:\n{signed}"
        );
        assert!(
            signed.contains("BEGIN SSH SIGNATURE"),
            "git's native ssh signing is what §7 asks for:\n{signed}"
        );
        assert!(
            identity.public_key.starts_with("ssh-ed25519 "),
            "and the key doing it is the node's own Ed25519 key: {}",
            identity.public_key
        );
        // Attribution is the criterion, so the signature has to name *this*
        // node's key. "A signature exists" would pass with any key on the
        // machine in `user.signingkey`, which is the whole thing §7 is for.
        assert!(
            crate::node::signature_carries_key(&signed, &identity.public_key).unwrap(),
            "the signature has to carry this node's key blob:\n{signed}"
        );
        let (stranger, _) =
            crate::node::create(&root.join("stranger.key"), "another node").unwrap();
        assert!(
            !crate::node::signature_carries_key(&signed, &stranger.public_key).unwrap(),
            "and not another node's, or the assertion above proves nothing:\n{signed}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The other half of the same wiring: a node key git **cannot** sign with
    /// costs the attribution and not the save.
    ///
    /// `record_one_commit` asks for `-S`, git refuses, and the commit is
    /// rebuilt without it. Two-phase in the direction that matters here: the
    /// signer is asserted *on* first (the key file exists, which is all
    /// `Signer::for_config` tests), so a pass cannot come from a save that
    /// never tried to sign — and then the mutation is asserted to have landed
    /// anyway, unsigned. Delete that retry arm and this save returns `Err`.
    #[test]
    fn a_node_key_git_cannot_sign_with_still_saves_unsigned() {
        let _guard = lock_process_env();
        let root = save_scratch("unsignable-node-key");
        let store = root.join("proj.plan");

        let key = root.join("broken.key");
        std::fs::write(&key, "not a key\n").unwrap();

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        let mut config = crate::config::Config::default();
        config.node_key_path.value = key;
        db.set_config(config);
        assert!(
            crate::node::Signer::for_config(db.config()).enabled(),
            "the signer has to be on, or this test asks git to sign nothing"
        );

        db.add_feature(feature("auth"));
        db.save(&store)
            .expect("a key git cannot sign with must not fail the save");

        let recorded = git::output(&store, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(
            !recorded.contains("gpgsig"),
            "the retry drops the signature rather than keeping a broken one:\n{recorded}"
        );
        let reloaded = Database::load(&store).expect("the store is readable");
        assert!(
            reloaded.features.contains_key("auth"),
            "the mutation has to have landed: signing is attribution, not a gate"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **The test this whole feature exists to keep green.**
    ///
    /// Every sync arm — `sync-branch`, `run-ci`, `sync-all`,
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
        commit_dated(&code, "merge: moving", "2021-03-04T12:00:00Z");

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
    /// child `forgectl merge-feature` processes commit to the same store, so this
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
    /// nothing. `forgectl import` is the live case — it builds a plan from a JSON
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
        let newer = written.replace("format_version: 5", "format_version: 99");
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

    /// **Criterion 2, as an equality between two files.**
    ///
    /// Archiving is a move, and the only thing the move is allowed to change
    /// is the two keys that record *that* it happened: `outcome` and
    /// `completed_at`. So the assertion is not "the archived file looks
    /// right", it is that stripping those two lines off the archived file
    /// gives back the active file byte for byte — same order, same quoting,
    /// same prose blocks, same trailing newline. That equality is what makes
    /// the move reversible (see
    /// [`reopening_a_wontfix_feature_returns_it_to_the_active_set`]) and what
    /// lets one glob read the whole of history with one parser.
    ///
    /// The month is 2021-03 and today is not, which is the other half:
    /// `shipped` carries no `merge_commit`, so its date comes from the single
    /// trunk scan for the `merge: <id>` subject `merge-feature` writes. A
    /// feature is filed under the month it shipped in, not the month somebody
    /// got round to archiving it.
    ///
    /// And criterion 1 while we are here: the move and the transition that
    /// caused it are **one** commit, which git reads as a single rename. Said
    /// in the test that is about archiving rather than left to be inherited
    /// from the save tests, so that a second commit creeping into this path is
    /// caught by the thing it would be a regression in.
    #[test]
    fn archiving_a_feature_moves_its_file_and_adds_exactly_two_keys() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-bytes");
        let store = root.join("proj.plan");

        let code = root.join("code");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "."]).unwrap();
        git::output(&code, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        commit_dated(&code, "merge: shipped", "2021-03-04T12:00:00Z");

        let mut db = Database::new();
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");
        let active = std::fs::read_to_string(store.join("features/shipped.yaml"))
            .expect("the active file must be there to compare against");
        let before = commits(&store);

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&code).unwrap();
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        let saved = db.save(&store);
        std::env::set_current_dir(&previous).unwrap();
        saved.expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the transition and the move are one commit, not two"
        );
        // The similarity score is not asserted — two keys were added, so it is
        // not 100 — but the `R` and the pair of paths are exactly the claim.
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("the plan repo must have a HEAD to show");
        let named: Vec<&str> = named.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(named.len(), 1, "one file moved, so one line: {:?}", named);
        let mut columns = named[0].split('\t');
        assert!(
            columns.next().is_some_and(|status| status.starts_with('R')),
            "git must read that one commit as a rename: {}",
            named[0]
        );
        assert_eq!(
            columns.collect::<Vec<_>>(),
            vec![
                "features/shipped.yaml",
                "archive/2021/03/features/shipped.yaml"
            ],
            "and as a rename of exactly this file"
        );

        let archived_path = store.join("archive/2021/03/features/shipped.yaml");
        assert!(
            archived_path.is_file(),
            "the file belongs under the month the merge commit is dated, not today's"
        );
        assert!(
            !store.join("features/shipped.yaml").exists(),
            "and archiving is a move, so nothing is left behind"
        );

        let archived = std::fs::read_to_string(&archived_path).unwrap();
        let added = format!("outcome: 'merged'\ncompleted_at: {}\n", 1_614_859_200u64);
        let stripped = archived.strip_suffix(&added).unwrap_or_else(|| {
            panic!(
                "the archive must add exactly these two keys and add them last:\nwanted \
                 suffix:\n{}\ngot file:\n{}",
                added, archived
            )
        });
        assert_eq!(
            stripped, active,
            "and it must change nothing else — an archived record is the same bytes \
             in a different directory"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save writes the active set and does not so much as read the archive.
    ///
    /// The cost claim in criterion 4 is about the save as much as the load:
    /// the projection covers every record the database holds, so an archived
    /// record left in it would be re-rendered and re-diffed on every
    /// invocation, and one edited feature would put a hundred unchanged
    /// archived paths through `Changes::between`. A record whose body was
    /// never read is not projected at all, which makes "the archive is never
    /// rewritten" a fact about the projection rather than a rule someone has
    /// to keep remembering.
    ///
    /// `--name-status` is the assertion rather than a mtime or a hash because
    /// it is the thing a human reviewing plan history actually sees.
    #[test]
    fn a_save_touches_nothing_in_the_archive() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-untouched");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "shipped")
            .expect("shipped must be somewhere")
            .relative;
        assert!(
            archived.starts_with("archive"),
            "got {}",
            archived.display()
        );
        let frozen = std::fs::read_to_string(store.join(&archived)).unwrap();
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("open").unwrap().problem = "a better problem statement".to_string();
        db.save(&store).expect("the store must save");

        assert_eq!(commits(&store), before + 1);
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        assert_eq!(
            named.trim(),
            "M\tfeatures/open.yaml",
            "one edited feature is one changed path, whatever else the plan remembers"
        );
        assert_eq!(
            std::fs::read_to_string(store.join(&archived)).unwrap(),
            frozen,
            "and the archived file is byte for byte where it was"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reading the whole archive and then saving writes nothing.
    ///
    /// Two claims in one, and the second is the interesting one. Thawing is
    /// safe to do gratuitously — `export` does exactly this — which is only
    /// true if a record that comes back out of a file renders to the same
    /// bytes it came from. If it did not, `forgectl export` would rewrite and
    /// re-commit the entire archive as a side effect of printing it.
    ///
    /// It is also the round trip that criterion 2 rests on, exercised through
    /// the real reader and the real writer rather than through a fixture
    /// either of them agrees with by construction.
    #[test]
    fn thawing_the_whole_archive_and_saving_writes_nothing() {
        let _guard = lock_process_env();
        let root = save_scratch("thaw-noop");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.add_feature(feature("dropped"));
        db.add_group_simple("e1-core", "Core");
        db.assign_feature("shipped", "e1-core").unwrap();
        db.assign_feature("dropped", "e1-core").unwrap();
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let before = commits(&store);
        let files: BTreeMap<PathBuf, String> = index(&store, "features")
            .unwrap()
            .into_iter()
            .chain(index(&store, "groups").unwrap())
            .map(|s| {
                let text = std::fs::read_to_string(store.join(&s.relative)).unwrap();
                (s.relative, text)
            })
            .collect();
        assert!(
            files.keys().all(|p| p.starts_with("archive")),
            "the whole plan should be in the archive by now: {:?}",
            files.keys().collect::<Vec<_>>()
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_all().expect("every archived file must be readable");
        assert_eq!(
            db.features["shipped"].problem, "the problem with shipped",
            "a thawed record is the real record, not the stub"
        );
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before,
            "reading the archive must not rewrite it"
        );
        assert_eq!(porcelain(&store), "", "nor leave the checkout dirty");
        for (relative, text) in &files {
            assert_eq!(
                &std::fs::read_to_string(store.join(relative)).unwrap(),
                text,
                "{} changed",
                relative.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_c37bc80a() {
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

    // --- External dependencies (`forgectl-external-plan-dependency`) ---

    /// A feature file written before format version 5 has no
    /// `external_dependencies` key. It loads, upgraded, waiting on nothing
    /// outside the plan, which is what every feature did before the key.
    #[test]
    fn external_dependency_roundtrip_an_older_file_loads_with_none() {
        let store = scratch("external-older");
        put(&store, "plan.yaml", PLAN_YAML);
        put(
            &store,
            "features/old.yaml",
            &feature_file("old", "").replace("format_version: 5", "format_version: 4"),
        );
        let (db, state) = load(&store).expect("a v4 file must upgrade forward");
        assert_eq!(state.upgraded, 1, "the file is read through the ancestor");
        assert!(db.features["old"].external_dependencies.is_empty());
        assert_eq!(db.ready_features(), vec!["old".to_string()]);
        let _ = std::fs::remove_dir_all(&store);
    }

    /// A save writes the refs and their evidence, and a reload reads both back.
    #[test]
    fn external_dependency_roundtrip_save_and_reload_keeps_the_field() {
        let _guard = lock_process_env();
        let root = save_scratch("external-save");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        let mut f = feature("ui");
        f.external_dependencies = vec![
            crate::types::ExternalDependency::new("web:login-page").unwrap(),
            crate::types::ExternalDependency {
                reference: "melt:deploy-api".to_string(),
                evidence: Some("merged at 1f2e3d".to_string()),
            },
        ];
        db.add_feature(f);
        db.add_feature(feature("plain"));
        db.save(&store).expect("the save must land");

        let text = std::fs::read_to_string(store.join("features/ui.yaml")).unwrap();
        assert!(
            text.contains("external_dependencies:\n- ref: 'web:login-page'\n"),
            "{text}"
        );
        let plain = std::fs::read_to_string(store.join("features/plain.yaml")).unwrap();
        assert!(
            !plain.contains("external_dependencies"),
            "a feature with none writes no key:\n{plain}"
        );

        let db = Database::load(&store).expect("the store must load");
        let back = &db.features["ui"].external_dependencies;
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].reference, "web:login-page");
        assert_eq!(back[0].evidence, None);
        assert_eq!(back[1].reference, "melt:deploy-api");
        assert_eq!(back[1].evidence.as_deref(), Some("merged at 1f2e3d"));
        assert!(!db.ready_features().contains(&"ui".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }
