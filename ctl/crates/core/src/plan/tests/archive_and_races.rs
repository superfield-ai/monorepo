    /// Reading the archive must not rewrite it, even when the bytes on disk
    /// are not the ones this build's emitter would produce.
    ///
    /// `thawing_the_whole_archive_and_saving_writes_nothing` cannot see this:
    /// it round-trips bytes the emitter itself just wrote, which is the one
    /// case where render-equality holds by construction. The realistic archive
    /// is not that — a file written by an older `format_version` and read
    /// forward, one a human touched, one moved by the `git mv` criterion 2
    /// promises works. So the fixture here is deliberately hostile: a comment
    /// header no emitter writes, and a `completed_at` that disagrees with the
    /// directory it sits in.
    ///
    /// Both halves matter. If a read admitted the record to the projection,
    /// the first would be silently rewritten and the second would *relocate a
    /// record in history* — `forgectl export` moving a file from one month to
    /// another as a side effect of printing it.
    #[test]
    fn reading_a_hand_written_archived_file_does_not_rewrite_or_move_it() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-hand-written");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        // Rewrite the archived file the way a human or an older writer would
        // have: a comment on top, and a completion instant that says January
        // 2020 while the directory says whatever this run filed it under.
        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        assert!(archived.starts_with("archive"), "{}", archived.display());
        let emitted = std::fs::read_to_string(store.join(&archived)).unwrap();
        let by_hand = format!(
            "# written by hand, and not by this emitter\n{}",
            emitted.replace(
                emitted
                    .rsplit_once("completed_at: ")
                    .expect("an archived file carries a completion instant")
                    .1
                    .trim_end(),
                "1577880000",
            )
        );
        std::fs::write(store.join(&archived), &by_hand).unwrap();
        git::output(&store, &["add", "--", archived.to_str().unwrap()]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a hand-written archive"]).unwrap();
        let before = commits(&store);

        // The whole archive read, and then a save that has a real change of
        // its own to make — the shape `forgectl export` inside a shell session
        // takes, which is where this went wrong.
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_all().expect("every archived file must be readable");
        assert_eq!(
            db.features["dropped"].problem, "the problem with dropped",
            "a thawed record is the real record, not the stub"
        );
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the one change asked for is one commit"
        );
        assert_eq!(
            std::fs::read_to_string(store.join(&archived)).unwrap(),
            by_hand,
            "a read of {} rewrote it",
            archived.display()
        );
        assert!(
            !store.join("archive/2020/01/features/dropped.yaml").exists(),
            "a read relocated a record in history"
        );
        assert_eq!(porcelain(&store), "", "nor left the checkout dirty");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reading an archived record must not throw away the derived facts the
    /// sidecar holds for it.
    ///
    /// `load` hydrates `derived.json` onto the stub, and the plan file carries
    /// none of those fields by construction — that is the whole point of the
    /// split. So a thaw that simply replaces the record with the file's own
    /// zeroes `branch_sha`, the CI results, the review verdict and
    /// `merge_commit`, and `show-feature` on an archived id under-reports a
    /// record whose facts are sitting in the cache all along.
    ///
    /// `merge_commit` is the one that cannot be recovered: the plan file
    /// records the *outcome* and not the sha, and `sync-all-features` skips
    /// anything already done, so nothing would ever put it back.
    #[test]
    fn thawing_an_archived_feature_keeps_the_derived_facts_the_sidecar_holds() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-thaw-derived");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        let f = db.get_feature_mut("shipped").unwrap();
        f.branch_sha = Some("1111111111111111111111111111111111111111".to_string());
        f.merge_commit = Some("2222222222222222222222222222222222222222".to_string());
        f.ci_checks_green = true;
        f.status = FeatureStatus::Merged;
        db.save(&store).expect("the first save archives it");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.thaw_feature("shipped").expect("the archive is readable");
        let f = &db.features["shipped"];
        assert_eq!(
            f.problem, "the problem with shipped",
            "the thawed record is the real one"
        );
        assert_eq!(
            f.merge_commit.as_deref(),
            Some("2222222222222222222222222222222222222222"),
            "and the merge sha is the half only the sidecar has"
        );
        assert_eq!(
            f.branch_sha.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert!(f.ci_checks_green, "and the CI verdict came back too");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A mutation of an archived record must not delete its `derived.json`
    /// entry.
    ///
    /// The write consequence of the read above, and it is silent: a thaw that
    /// zeroed the derived half would have `DerivedState::from_database` emit
    /// nothing for that id, the three-way merge in `sidecar::write` would read
    /// that as "this process removed the entry", and the entry would go. The
    /// plan commit would be perfectly correct while the merge sha of an
    /// archived feature was destroyed with no diagnostic anywhere.
    #[test]
    fn a_mutation_of_an_archived_feature_leaves_its_derived_entry_alone() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-mutate-derived");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        let f = db.get_feature_mut("shipped").unwrap();
        f.merge_commit = Some("2222222222222222222222222222222222222222".to_string());
        f.status = FeatureStatus::Merged;
        db.save(&store).expect("the first save archives it");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().agent_handoff = "a new handoff".to_string();
        db.save(&store).expect("the mutating save must land");

        let db = Database::load(&store).expect("the store must load");
        let mut db = db;
        db.thaw_feature("shipped").expect("the archive is readable");
        assert_eq!(
            db.features["shipped"].merge_commit.as_deref(),
            Some("2222222222222222222222222222222222222222"),
            "a mutation of an archived record deleted its cached merge sha"
        );
        assert_eq!(
            db.features["shipped"].agent_handoff, "a new handoff",
            "and the mutation itself has to have landed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An id in both trees is warned about **and cleared up** by the next
    /// save.
    ///
    /// This is what a crash between the two halves of an archive move leaves
    /// behind: the file at its new name and still at its old one. The archived
    /// copy wins the tie-break, so nothing is projected at the active path —
    /// and a path the baseline holds and the projection does not is a delete,
    /// which is why the duplicate has to be *read* even though its record is
    /// thrown away. Skip that read and the store warns on every invocation
    /// for the rest of its life with no command able to clear it.
    #[test]
    fn a_duplicate_of_an_archived_id_is_deleted_by_the_next_save() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-duplicate");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        let stale = store.join("features/dropped.yaml");
        std::fs::copy(store.join(&archived), &stale).unwrap();
        git::output(&store, &["add", "--", "features/dropped.yaml"]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a crash left both files"]).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the store must save");

        assert!(!stale.exists(), "the stale active copy is still there");
        assert!(
            store.join(&archived).is_file(),
            "and the copy that won must be the one that survived"
        );
        assert_eq!(porcelain(&store), "", "with the delete committed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// And a `reopen` of a duplicated id is not refused forever.
    ///
    /// A duplicate the load never read is a path the conflict check reads as
    /// "I did not read this and it already exists" — somebody else's creation
    /// — so `minus_contested` drops the whole entity and the reopen refuses
    /// with "re-run this command". Re-running can never work, because the
    /// condition is static.
    #[test]
    fn a_duplicated_id_can_still_be_reopened() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-duplicate-reopen");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("open"));
        db.add_feature(feature("dropped"));
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        let archived = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "dropped")
            .expect("dropped must be somewhere")
            .relative;
        std::fs::copy(store.join(&archived), store.join("features/dropped.yaml")).unwrap();
        git::output(&store, &["add", "--", "features/dropped.yaml"]).unwrap();
        git::output(&store, &["commit", "-q", "-m", "a crash left both files"]).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("a wontfix can reopen");
        db.save(&store).expect("and the reopen must be saveable");

        assert!(
            !store.join(&archived).exists(),
            "the archived copy must have gone"
        );
        let db = Database::load(&store).expect("the store must load");
        assert!(
            !db.features["dropped"].status.is_done(),
            "and the reopen must read back as a reopen, not as {}",
            db.features["dropped"].status
        );
        assert!(
            store.join("features/dropped.yaml").is_file(),
            "with exactly one file, in the active tree"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A group whose every descendant sits behind an archived sub-group is
    /// archived too.
    ///
    /// An archived sub-group is a stub with no children, so walking it for
    /// descendants finds nothing — and "a group with no features beneath it"
    /// is deliberately never archived, because `all children done` is
    /// vacuously true of an empty group. Put the two together without care and
    /// a parent whose whole subtree finished stays in the active tree forever,
    /// on the hot path, with no save able to move it.
    #[test]
    fn a_group_whose_children_are_all_archived_sub_groups_is_archived_too() {
        let _guard = lock_process_env();
        let root = save_scratch("archive-nested-group");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_group_simple("phase", "Phase");
        db.assign_feature("dropped", "phase").unwrap();
        db.save(&store).expect("the first save creates the store");
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");

        // The parent is added afterwards, so `phase` is dormant when it is
        // adopted — the shape a replan of finished work always takes.
        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.add_group_simple("release", "Release");
        db.get_group_mut("release")
            .unwrap()
            .children
            .push(GroupChild::Group("phase".to_string()));
        db.save(&store).expect("the store must save");

        let filed = index(&store, "groups")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "release")
            .expect("release must be somewhere")
            .relative;
        assert!(
            filed.starts_with("archive"),
            "a group whose whole subtree finished belongs in the archive, not at {}",
            filed.display()
        );
        assert_eq!(
            filed.parent().and_then(|p| p.parent()),
            store
                .join(
                    index(&store, "groups")
                        .unwrap()
                        .into_iter()
                        .find(|s| s.id == "phase")
                        .unwrap()
                        .relative
                )
                .strip_prefix(&store)
                .unwrap()
                .parent()
                .and_then(|p| p.parent()),
            "and under the month its last child finished in"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **Criterion 5's second half: reopening a wontfix feature moves it back.**
    ///
    /// Written through a real save and a fresh load rather than in memory,
    /// because the failure this guards against is invisible from inside the
    /// process that caused it. `load` scans the archive before the active set
    /// so that an id in both trees resolves to the archived copy — the right
    /// tie-break, since only the archive can record an outcome — which means a
    /// reopen whose delete never landed reads back as *still archived*, with
    /// no error anywhere. The only way to see it is to reload.
    ///
    /// The bytes are asserted too, and they are the point of the whole design.
    /// A move that adds two keys on the way in and removes them on the way out
    /// returns the file it started with; if archiving ever normalised,
    /// reformatted or "tidied" a record, this equality is what would break.
    #[test]
    fn reopening_a_wontfix_feature_returns_it_to_the_active_set() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-feature");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_feature(feature("open"));
        db.save(&store).expect("the first save creates the store");
        let original = std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap();

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        assert!(
            !store.join("features/dropped.yaml").exists(),
            "it has to actually leave the active set first"
        );
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("wontfix is reopenable");
        assert_eq!(
            db.features["dropped"].status,
            FeatureStatus::Proposed,
            "a reopen hands the feature back at the bottom: the branch, the CI run and \
             the review that would justify anything higher went with the archive"
        );
        db.save(&store).expect("the store must save");

        assert_eq!(commits(&store), before + 1, "one reopen is one commit");
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        let named = named.trim();
        assert!(
            named.starts_with('R')
                && named.contains("features/dropped.yaml")
                && named.contains("archive/"),
            "coming back out is the same rename in the other direction:\n{}",
            named
        );

        let reloaded = Database::load(&store).expect("the store must load again");
        assert_eq!(
            reloaded.features["dropped"].status,
            FeatureStatus::Specced,
            "and on the way back in it is work again, not a stub the archive scan won \
             — `Specced` rather than `Proposed` because `recompute_status` runs over \
             the reloaded record and this one has criteria and a test plan written, \
             which is the whole point of handing it back at the bottom"
        );
        assert_eq!(
            reloaded.features["dropped"].archived_at, None,
            "with nothing left saying where it used to be filed"
        );
        assert!(
            reloaded.ready_features().contains(&"dropped".to_string()),
            "which is what 'back in the active set' means"
        );
        assert_eq!(
            std::fs::read_to_string(store.join("features/dropped.yaml")).unwrap(),
            original,
            "and the file it left with is the file it came back as"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Reopening the last finished feature in a group brings the group out
    /// with it, and both moves are one commit.
    ///
    /// The feature-driven counterpart of
    /// [`a_group_follows_its_features_into_the_archive_and_back`], which drives
    /// the same transition by *adding* an unfinished feature. Groups need no
    /// verb of their own because a group's completion is a fold over its
    /// children recomputed on every save, so the reopen of a child is the only
    /// input required.
    ///
    /// One commit and two renames is criterion 1 applied to the reverse
    /// direction: whatever a transition moves, it moves in the commit that
    /// caused it. Two commits here would mean a window in which the plan says
    /// a group is finished and the feature under it is not.
    #[test]
    fn reopening_the_last_open_feature_brings_its_group_out_in_one_commit() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-group");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("dropped"));
        db.add_group_simple("e1-core", "Core");
        db.assign_feature("dropped", "e1-core").unwrap();
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        assert!(
            index(&store, "groups").unwrap()[0]
                .relative
                .starts_with("archive"),
            "the group follows its only feature in"
        );
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.reopen_feature("dropped").expect("wontfix is reopenable");
        db.save(&store).expect("the store must save");

        assert_eq!(
            commits(&store),
            before + 1,
            "the group's move belongs in the commit that caused it"
        );
        let named = git::output(
            &store,
            &["show", "--name-status", "-M", "--format=", "HEAD"],
        )
        .expect("git show must work");
        let renames: Vec<&str> = named.lines().filter(|l| l.starts_with('R')).collect();
        assert_eq!(
            renames.len(),
            2,
            "the feature and its group, both as renames:\n{}",
            named
        );
        assert_eq!(
            index(&store, "groups").unwrap()[0].relative,
            PathBuf::from("groups/e1-core.yaml"),
            "and the group is back in the active set"
        );
        let text = std::fs::read_to_string(store.join("groups/e1-core.yaml")).unwrap();
        assert!(
            !text.contains("outcome") && !text.contains("completed_at"),
            "having shed the two keys the archive gave it:\n{}",
            text
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A merged feature is refused, and the refusal says why.
    ///
    /// Merged-ness is read back out of git — a `merge_commit`, or the
    /// `merge: <id>` subject on trunk — rather than recorded by anybody, so a
    /// reopened merge would be overturned by the next `recompute_status` and
    /// the record would go straight back into the archive with a status nobody
    /// chose. Criterion 5 asks for wontfix and wontfix is what is offered;
    /// work that follows a merge is a new feature.
    #[test]
    fn reopening_a_merged_feature_is_refused_rather_than_half_done() {
        let _guard = lock_process_env();
        let root = save_scratch("reopen-merged");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Merged;
        db.save(&store).expect("the archiving save must land");
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        let err = db
            .reopen_feature("shipped")
            .expect_err("a merge is not something a plan may un-decide");
        assert!(err.contains("merged"), "got: {err}");
        db.save(&store)
            .expect("a refused reopen still saves cleanly");

        assert_eq!(
            commits(&store),
            before,
            "and the refusal leaves the store exactly as it was"
        );
        assert!(
            index(&store, "features").unwrap()[0]
                .relative
                .starts_with("archive"),
            "with the feature still in the archive"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An archived file's month never moves, however many times the store is
    /// saved afterwards.
    ///
    /// This is the invariant the whole date ladder exists to protect, and it
    /// is worth a test of its own because the sources underneath it are not
    /// stable: the bottom rung is the plan repository's own HEAD date, and
    /// every save moves that. Re-deriving a completion date on each save would
    /// walk a finished feature between months for the rest of the store's
    /// life, and the archive would stop being a record of when things shipped.
    ///
    /// Both halves of the pin are exercised. The first reload leaves the
    /// record dormant, so the month has to come from the path it was found
    /// at; the second thaws it, so the month has to come from the
    /// `completed_at` key the file carries. Neither may consult the clock.
    #[test]
    fn an_archived_feature_keeps_its_month_across_later_saves() {
        let _guard = lock_process_env();
        let root = save_scratch("month-pinned");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("shipped"));
        db.add_feature(feature("open"));
        db.save(&store).expect("the first save creates the store");

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("shipped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the archiving save must land");
        let filed = index(&store, "features")
            .unwrap()
            .into_iter()
            .find(|s| s.id == "shipped")
            .expect("shipped must be somewhere")
            .relative;
        assert!(filed.starts_with("archive"), "got {}", filed.display());

        // Same database, saved again: the pin has to survive within a process
        // as well as across one, because `workctl loop` holds one open across
        // a dozen saves and commits between each of them.
        db.get_feature_mut("open").unwrap().risk = 9;
        db.save(&store).expect("the second save must land");
        assert_eq!(
            index(&store, "features")
                .unwrap()
                .into_iter()
                .find(|s| s.id == "shipped")
                .unwrap()
                .relative,
            filed,
            "a second save of the same database must not re-file it"
        );

        for thaw in [false, true] {
            let mut db = Database::load(&store).expect("the store must load");
            db.default_branch = NO_TRUNK.to_string();
            if thaw {
                db.thaw_all().expect("the archive must be readable");
            }
            db.get_feature_mut("open").unwrap().risk = if thaw { 7 } else { 8 };
            db.save(&store).expect("the store must save");
            assert_eq!(
                index(&store, "features")
                    .unwrap()
                    .into_iter()
                    .find(|s| s.id == "shipped")
                    .unwrap()
                    .relative,
                filed,
                "the month must hold with thaw = {}",
                thaw
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **Criterion 6: a completion date nothing can establish falls back to
    /// the commit date, not to the clock.**
    ///
    /// The fixture makes the two distinguishable, which is the only hard part.
    /// The plan repository's own first commit is dated years ago, and there is
    /// no merge commit, no `merge: <id>` subject on any branch this store
    /// would scan, and nothing already archived — so every rung above the
    /// bottom of the ladder is empty. A feature filed under 2019-07 came from
    /// the plan's HEAD; a feature filed under this month came from
    /// `now_secs()`, which would be a fabrication indistinguishable from a
    /// real date once it is written down.
    ///
    /// The fallback matters because the alternative designs are both worse:
    /// refusing the save would make an ordinary `set-status` fail on a store
    /// whose git history is merely thin, and guessing "now" would file work
    /// that shipped last year under this month and quietly corrupt the one
    /// query the layout exists to answer.
    #[test]
    fn a_completion_date_nothing_can_establish_comes_from_the_commit_date() {
        const TEST: &str =
            "plan::tests::a_completion_date_nothing_can_establish_comes_from_the_commit_date";
        const STORE: &str = "FORGECTL_TEST_DATED_STORE";
        // Child mode: the first save, its commit dated through the environment
        // the parent gave this process alone. `tests-never-mutate-process-env`:
        // the dates used to be set on the whole test process.
        if crate::test_home::is_rerun_of(TEST) {
            let store = PathBuf::from(std::env::var_os(STORE).expect("the parent names the store"));
            let mut db = Database::new();
            db.default_branch = NO_TRUNK.to_string();
            db.add_feature(feature("dropped"));
            db.save(&store).expect("the first save creates the store");
            return;
        }
        let _guard = lock_process_env();
        let root = save_scratch("date-fallback");
        let store = root.join("proj.plan");

        let date = std::ffi::OsStr::new("2019-07-15T09:00:00Z");
        crate::test_home::rerun_with_env(
            TEST,
            &[
                ("GIT_AUTHOR_DATE", Some(date)),
                ("GIT_COMMITTER_DATE", Some(date)),
                (STORE, Some(store.as_os_str())),
            ],
            None,
        );
        assert_eq!(
            commit_date(&store, "HEAD"),
            Some(1_563_181_200),
            "the fixture is only meaningful if the plan's own HEAD is old"
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.default_branch = NO_TRUNK.to_string();
        db.get_feature_mut("dropped").unwrap().status = FeatureStatus::Wontfix;
        db.save(&store).expect("the store must save");

        assert!(
            store
                .join("archive/2019/07/features/dropped.yaml")
                .is_file(),
            "the plan's own commit date is the last honest answer there is; the \
             archive holds {:?}",
            index(&store, "features")
                .unwrap()
                .into_iter()
                .map(|s| s.relative)
                .collect::<Vec<_>>()
        );
        let text =
            std::fs::read_to_string(store.join("archive/2019/07/features/dropped.yaml")).unwrap();
        assert!(
            text.contains("completed_at: 1563181200"),
            "and the path and the key must agree:\n{}",
            text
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
    /// The empty directory is the case `forgectl import` lives on: a human runs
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

    /// A store named under a directory that does not exist yet is still
    /// created, lock and all.
    ///
    /// The lock is taken before the bootstrap runs — it has to be, since the
    /// bootstrap is part of what it protects — so the first thing a save into
    /// a fresh path does is open a file in a directory nothing has made. What
    /// stops that being a regression is that the directory it needs is the
    /// store's own parent, which is the one the bootstrap was about to create
    /// anyway; the store itself and its bare repo are still untouched until
    /// the bootstrap has decided they may be made.
    #[test]
    fn a_store_named_under_a_directory_that_does_not_exist_is_still_created() {
        let _guard = lock_process_env();
        let root = save_scratch("missing-parent");
        let store = root.join("nested/deeper/proj.plan");

        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("auth"));
        db.save(&store)
            .expect("a store may be named under a directory that is not there yet");

        assert!(is_managed(&store), "no plan.yaml was written");
        assert!(
            paths::write_lock_path(&store).is_file(),
            "the write lock must have been made beside the store"
        );
        assert_eq!(
            Database::load(&store).unwrap().features.len(),
            1,
            "the feature must be readable back out of the store"
        );
        assert_eq!(porcelain(&store), "", "the save left the checkout dirty");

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
        assert_eq!(
            std::fs::read_dir(&store).unwrap().count(),
            1,
            "the refused save created something inside {}",
            store.display()
        );
        // Nor beside it. Every mutating command takes the store's write lock
        // on its way in, before anything has decided whether the store may be
        // written — so without [`decline_before_locking`] this refusal leaves
        // a `<store>.write-lock` in a directory whose owner forgectl has just
        // said is not its to touch. "Writes nothing" has to mean nothing.
        assert!(
            !paths::write_lock_path(&store).exists(),
            "the refused save left {} behind",
            paths::write_lock_path(&store).display()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An id that is not a plain file name must never reach the filesystem.
    ///
    /// The reproduction, verbatim: `forgectl add-feature '../../pwned' …` rendered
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

    /// The path git keeps this checkout's index at.
    ///
    /// A linked worktree does not use the bare repo's index; it has its own,
    /// under `<store>.git/worktrees/<name>/`. What wants that directory is the
    /// test that puts an `index.lock` in it — the file a competing forgectl
    /// process used to hold for the few milliseconds it was committing, and
    /// the one a killed one leaves behind for ever.
    fn worktree_git_dir(store: &Path) -> PathBuf {
        PathBuf::from(
            git::output(store, &["rev-parse", "--absolute-git-dir"])
                .expect("a plan checkout knows its own git dir"),
        )
    }

    /// Make the next plan commit in `store` fail, and nothing else.
    ///
    /// It used to be a `pre-commit` hook that exits 1, which stopped working
    /// the day plan commits became plumbing: `write-tree` + `commit-tree` +
    /// `update-ref` run no hooks, deliberately — see `record_one_commit`. So
    /// the stand-in is the branch's own lock file, held the way a git process
    /// that died mid-update holds it. It fails the save at the last step, on
    /// the far side of the write and the stage, which is the half a rollback
    /// exists for; it is the shape of a real failure rather than a synthetic
    /// one; and it fails *without moving the tip*, so the save reports it
    /// instead of rebuilding on it.
    ///
    /// Loose-ref territory, which is what this repository's own bootstrap
    /// creates: a store on a reftable backend would need a different lever.
    fn refuse_every_commit(store: &Path) {
        let lock = paths::bare_dir(store).join("refs/heads/plan.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
    }

    fn allow_commits_again(store: &Path) {
        std::fs::remove_file(paths::bare_dir(store).join("refs/heads/plan.lock")).unwrap();
    }

    /// A save that dies on the way to a commit must leave the process able to
    /// save again.
    ///
    /// This is the highest-traffic failure in the feature and it used to be
    /// permanent. It also used to be *provoked* by an `index.lock`: the design
    /// leaned on git's own index lock to serialise two concurrent commits, but
    /// git does not wait for that lock, it exits 128, so two forgectl
    /// processes committing at the same moment was an ordinary event. That
    /// particular cause is gone — a save stages into an index of its own now,
    /// and `a_held_index_lock_no_longer_stops_a_save` is where that is
    /// pinned — but the failure mode it exposed is not, because a commit can
    /// still fail for reasons of its own: a ref lock held by something that
    /// has stopped, a full disk, a repository we cannot write.
    ///
    /// What went wrong: the failure escaped `save` with `?`, skipping the
    /// rollback, so the projection stayed on disk uncommitted while the
    /// baseline still held the pre-write bytes. Every later save from that
    /// Database then compared our own write against our own stale baseline,
    /// called it another process's work, and refused — for the life of the
    /// process, for every entity, including ones that had never been in
    /// dispute. `workctl loop` holds one Database across fifteen save points
    /// and swallows the error at each one, so the whole run's plan mutations
    /// went silently missing.
    ///
    /// Both halves are asserted, because either one alone would let the bug
    /// back in: nothing is left behind in the checkout, and the very next save
    /// from the same Database succeeds.
    #[cfg(unix)]
    #[test]
    fn a_save_that_cannot_stage_rolls_back_and_does_not_wedge_the_process() {
        let _guard = lock_process_env();
        let root = save_scratch("stage-fails");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();

        refuse_every_commit(&store);
        let err = db
            .save(&store)
            .expect_err("a save that cannot commit has not saved");
        assert!(
            err.contains("plan.lock"),
            "the error must carry git's own words: {err}"
        );
        allow_commits_again(&store);

        assert_eq!(
            porcelain(&store),
            "",
            "the failed save must not leave its projection in the checkout"
        );
        assert_eq!(commits(&store), before, "and must not have committed");

        // The whole point: the same Database, still holding the same mutation,
        // saves.
        db.save(&store)
            .expect("a save after a failed one must not be refused as a concurrent write");
        assert_eq!(commits(&store), before + 1);
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features["a"].problem, "a better problem");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback puts back what was on disk, not what the last commit holds.
    ///
    /// The two are the same thing right up until a human edits a plan file in
    /// the checkout without committing it — which the design explicitly
    /// permits, and which is the entire reason the rollback is not `reset
    /// --hard`. Restoring with `git checkout HEAD -- <path>` replaced their
    /// work-in-progress with the committed text and then said "nothing was
    /// left behind", which is the failure the MUST NOT DO list names in
    /// smaller print.
    ///
    /// The human's edit here is a trailing comment: our writer never emits
    /// one, so its survival cannot be an accident of the projection agreeing
    /// with the file.
    #[cfg(unix)]
    #[test]
    fn a_rollback_restores_the_disk_not_the_last_commit() {
        let _guard = lock_process_env();
        let root = save_scratch("rollback-keeps-edits");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");

        // A human, mid-edit, in the checkout.
        let path = store.join("features/a.yaml");
        let committed = std::fs::read_to_string(&path).unwrap();
        let edited = format!("{committed}# my working note, not committed yet\n");
        std::fs::write(&path, &edited).unwrap();

        // A save loaded after that edit, so the edit is its baseline.
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "an agent's idea".to_string();
        refuse_every_commit(&store);
        let err = db.save(&store).expect_err("the hook refuses the commit");
        assert!(
            err.contains("Nothing was left behind"),
            "the rollback must report cleanly here: {err}"
        );
        allow_commits_again(&store);

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            edited,
            "the rollback destroyed a human's uncommitted edit"
        );

        // And the baseline went back with the file, so the next save is not
        // refused as somebody else's write.
        db.save(&store)
            .expect("the same Database must be able to try again");
        let back = Database::load(&store).expect("the store must load");
        assert_eq!(back.features["a"].problem, "an agent's idea");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// One contested entity must not stop everything else from being saved.
    ///
    /// The refused mutation stays in the in-memory Database — nothing removes
    /// it, and nothing can, since `save` takes `&Database` — so the contested
    /// path is in every projection that database ever renders again. An
    /// all-or-nothing refusal therefore is not a refusal of one save, it is a
    /// refusal of all of them: the reviewer's session was refused a `set-risk`
    /// on a *different* feature, with an error naming a file they had never
    /// touched, and every mutation after that was silently discarded.
    ///
    /// So the refusal is per entity. The contested file is left exactly as the
    /// other process wrote it, everything else is written and committed, and
    /// the error names only what was actually left behind.
    #[test]
    fn a_contested_entity_does_not_wedge_the_rest_of_the_plan() {
        let _guard = lock_process_env();
        let root = save_scratch("contested-entity");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.add_feature(feature("y"));
        db.save(&store).expect("the first save creates the store");

        let mut long_running = Database::load(&store).unwrap();
        let mut other = Database::load(&store).unwrap();

        other.get_feature_mut("x").unwrap().problem = "the real problem".to_string();
        other.save(&store).expect("the other process saves");

        long_running.get_feature_mut("x").unwrap().problem = "a stale idea".to_string();
        let err = long_running
            .save(&store)
            .expect_err("clobbering a concurrent write must be refused");
        assert!(err.contains("features/x.yaml"), "got: {err}");
        assert!(
            err.contains("Nothing was written"),
            "with nothing else to save, the whole save is a refusal: {err}"
        );

        // Now a change to an entity nobody is arguing about, from the same
        // Database, which is still holding the rejected one.
        let before = commits(&store);
        long_running.get_feature_mut("y").unwrap().problem = "an unrelated edit".to_string();
        let err = long_running
            .save(&store)
            .expect_err("the rejected mutation is still unsaved, so this is still a refusal");
        assert!(
            err.contains("features/x.yaml") && !err.contains("features/y.yaml"),
            "the refusal must name only what was left behind: {err}"
        );
        assert!(
            err.contains("Everything else this command changed has been saved"),
            "and must say that the rest landed: {err}"
        );

        assert_eq!(commits(&store), before + 1, "the rest is one commit");
        assert_eq!(porcelain(&store), "", "and the checkout is clean after it");
        let back = Database::load(&store).unwrap();
        assert_eq!(
            back.features["y"].problem, "an unrelated edit",
            "the uncontested entity must actually be on disk"
        );
        assert_eq!(
            back.features["x"].problem, "the real problem",
            "and the contested one must still be the other process's work"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two processes reaching for the same new id is a conflict, not a race
    /// one of them wins in silence.
    ///
    /// The per-entity check compares against the bytes we read at load, so a
    /// file the baseline never held had nothing to compare against and was
    /// skipped — which covered deletes and overwrites but left creations
    /// completely unguarded. `forgectl add-feature dup` in one process and the
    /// same id in another meant the second overwrote the first, printed
    /// "Added feature dup" and exited 0. The old whole-store stamp refused
    /// this, so leaving it out was a regression from the thing it replaced.
    #[test]
    fn two_processes_creating_the_same_id_is_a_conflict() {
        let _guard = lock_process_env();
        let root = save_scratch("duplicate-create");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("x"));
        db.save(&store).expect("the first save creates the store");

        let mut long_running = Database::load(&store).unwrap();
        let mut other = Database::load(&store).unwrap();

        other.add_feature(feature("dup"));
        other.get_feature_mut("dup").unwrap().problem = "from the other process".to_string();
        other
            .save(&store)
            .expect("the other process gets there first");

        long_running.add_feature(feature("dup"));
        long_running.get_feature_mut("dup").unwrap().problem = "from the shell".to_string();
        let err = long_running
            .save(&store)
            .expect_err("the id was taken while we were holding the plan");
        assert!(err.contains("features/dup.yaml"), "got: {err}");
        assert!(
            err.contains("appeared on disk"),
            "the message must say what actually happened: {err}"
        );

        let back = Database::load(&store).unwrap();
        assert_eq!(
            back.features["dup"].problem, "from the other process",
            "the feature that got there first must survive"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The checkout is a place a human can stand in, and a save must commit
    /// only what it wrote.
    ///
    /// `git add -A -- .` staged the entire working tree, and the design gives
    /// the checkout no `.gitignore` to filter anything out — so a live vim
    /// swap file, a page of working notes and the leftover temporary of a
    /// crashed save were all swept into a commit whose subject named an
    /// unrelated `forgectl set-risk`.
    #[test]
    fn a_save_commits_what_it_wrote_and_nothing_else() {
        let _guard = lock_process_env();
        let root = save_scratch("untracked-left-alone");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.add_feature(feature("b"));
        db.save(&store).expect("the first save creates the store");

        // What a human and a crashed save leave lying about.
        put(&store, "features/scratch.md", "notes to self\n");
        put(&store, "features/.b.yaml.swp", "a live vim swap file\n");
        put(
            &store,
            "features/.a.yaml.12345.0.tmp",
            "a crashed save's leftover\n",
        );

        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store).expect("the store must save");

        let named = git::output(&store, &["show", "--name-only", "--format=", "HEAD"])
            .expect("git show must work");
        let touched: Vec<&str> = named.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            touched,
            vec!["features/a.yaml"],
            "the commit must hold this save's own file and no other:\n{named}"
        );

        let status = porcelain(&store);
        for left in [
            "features/scratch.md",
            "features/.b.yaml.swp",
            "features/.a.yaml.12345.0.tmp",
        ] {
            assert!(
                store.join(left).is_file(),
                "{left} must still be where its owner left it"
            );
            assert!(
                status.contains(left),
                "{left} must still be untracked:\n{status}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A plan file git never tracked can still be deleted by a save.
    ///
    /// Staging by pathspec instead of `-- .` brought this hazard with it:
    /// `git add -A -- <path>` is fatal on a pathspec that matches neither the
    /// index nor the working tree, and a delete of an untracked plan file is
    /// exactly that. The load reads it (it is a `*.yaml` in `features/`, so it
    /// is part of the plan whether or not git has heard of it), so the
    /// projection can perfectly well decide it should go — and the save that
    /// decided so must not die with `pathspec did not match any files`,
    /// leaving the process wedged over a file nobody has committed.
    #[test]
    fn deleting_a_plan_file_git_never_tracked_still_saves() {
        let _guard = lock_process_env();
        let root = save_scratch("delete-untracked");
        let store = root.join("proj.plan");

        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");

        // A feature file that exists but was never committed.
        put(&store, "features/ghost.yaml", &feature_file("ghost", ""));

        let mut db = Database::load(&store).expect("the store must load");
        assert!(db.features.contains_key("ghost"), "the load reads it");
        db.features.remove("ghost");
        db.get_feature_mut("a").unwrap().problem = "a better problem".to_string();
        db.save(&store)
            .expect("dropping an untracked plan file must save");

        assert!(!store.join("features/ghost.yaml").exists());
        assert_eq!(porcelain(&store), "");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two writers of one plan file must not share a temporary.
    ///
    /// `.{name}.tmp` was derived from the target alone, so every process
    /// writing `features/a.yaml` used the same temporary path — the same
    /// shared-temporary race as the old `.forgectl.db.tmp`, which this feature
    /// exists in part to retire. Two saves `File::create` it, both write from
    /// offset zero into one inode, and the second `rename` publishes one
    /// process's bytes with the other's tail on the end. That file does not
    /// parse, and a plan file that does not parse at our own format version
    /// refuses the entire load.
    ///
    /// The race itself is microseconds wide and not worth pretending to
    /// reproduce, so this pins the two properties that make it impossible: the
    /// name is different every time, and it is not the shared name. The second
    /// assertion is the one with teeth — a target whose shared temporary is
    /// occupied is still perfectly writable.
    #[test]
    fn two_writes_of_one_file_never_share_a_temporary() {
        let root = save_scratch("temporaries");
        let target = root.join("features/a.yaml");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        let first = temporary_for(&target).unwrap();
        let second = temporary_for(&target).unwrap();
        assert_ne!(
            first, second,
            "two writes of one file must not name the same temporary"
        );
        assert_eq!(
            first.parent(),
            target.parent(),
            "the temporary must be beside its target, or the rename is not atomic"
        );
        for tmp in [&first, &second] {
            let name = tmp.file_name().unwrap().to_str().unwrap();
            assert!(
                name.starts_with(".a.yaml.") && name.ends_with(".tmp"),
                "the temporary must stay hidden and out of the *.yaml index: {name}"
            );
            assert!(
                name.contains(&std::process::id().to_string()),
                "the temporary must be this process's alone: {name}"
            );
        }

        // The shared name, occupied by something that is not ours — which is
        // all a crashed or concurrent writer has to do to make the old
        // temporary unusable for everyone, forever.
        std::fs::create_dir_all(root.join("features/.a.yaml.tmp")).unwrap();
        write_atomically(&target, "the plan file\n")
            .expect("another writer's temporary is not our problem");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "the plan file\n");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A staged temporary is how one process tells the others that it is
    /// part-way through publishing, so [`stages_in_flight`] has to see a live
    /// writer's and be unmoved by anything else.
    ///
    /// [`sidecar::publish`] reads that answer as "no rename still to come was
    /// decided before mine landed", and the two directions of a wrong answer
    /// cost different things. Missing a live writer costs a lost entry, which
    /// is the defect the sidecar compare-and-swap exists for. Counting a dead
    /// one costs a wait, every save, for as long as the leftover sits there —
    /// which is why a save killed between staging and renaming must not be
    /// able to slow the store down for ever.
    #[test]
    fn only_a_live_writers_staged_temporary_counts_as_one_in_flight() {
        let root = save_scratch("stages-in-flight");
        let target = root.join("derived.json");
        std::fs::write(&target, "{}\n").unwrap();
        assert!(
            stages_in_flight(&target).is_empty(),
            "nobody has staged anything, so nobody is publishing"
        );

        let ours = temporary_for(&target).unwrap();
        std::fs::write(&ours, "{}").unwrap();
        assert_eq!(
            stages_in_flight(&target),
            vec![ours.clone()],
            "a temporary this process staged is a publish in flight"
        );

        // A stage for a different file is a different file's business, even
        // though it sits in the same directory.
        let other = root.join("local.json");
        let theirs = temporary_for(&other).unwrap();
        std::fs::write(&theirs, "{}").unwrap();
        assert_eq!(
            stages_in_flight(&target),
            vec![ours.clone()],
            "local.json's writer says nothing about derived.json"
        );
        assert_eq!(stages_in_flight(&other), vec![theirs]);

        std::fs::remove_file(&ours).unwrap();
        // Names in the shape of a stage that are not one: the store directory
        // belongs to whoever is standing in it, and an editor's leavings must
        // not read as a writer.
        for stray in [
            ".derived.json.tmp",
            ".derived.json.swp",
            ".derived.json.mine.0.tmp",
        ] {
            std::fs::write(root.join(stray), "").unwrap();
        }
        assert!(
            stages_in_flight(&target).is_empty(),
            "only a name carrying a pid is a stage of ours"
        );

        // The one that would otherwise never clear. No pid is ever this high —
        // Linux caps it far below — so the leftover is unmistakably a dead
        // process's. Asked only where `/proc` can answer; where it cannot,
        // `process_is_alive` says yes on purpose and the wait is bounded
        // instead.
        std::fs::write(root.join(".derived.json.4294967295.0.tmp"), "").unwrap();
        if Path::new("/proc/self").exists() {
            assert!(
                stages_in_flight(&target).is_empty(),
                "a stage abandoned by a dead process must not hold up every later save"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two processes, two different features, one sidecar file.
    ///
    /// `workctl loop` holds a `Database` for minutes while its own `forgectl`
    /// children run against the same store, and every one of those children's
    /// syncs lands in `derived.json` — a file that is rewritten in full on
    /// every save. So the lost update here is the ordinary shape of a
    /// forgectl session, not a race a test had to engineer: B records CI on
    /// `x`, A knows nothing about it, and A's next save is a whole-file
    /// rewrite from a snapshot taken before B existed.
    #[test]
    fn a_sidecar_save_keeps_what_another_process_recorded() {
        let _guard = lock_process_env();
        let root = save_scratch("sidecar-lost-update");
        let store = root.join("proj.plan");

        let mut seed = Database::new();
        seed.default_branch = NO_TRUNK.to_string();
        seed.add_feature(feature("x"));
        seed.add_feature(feature("y"));
        seed.save(&store).expect("the first save creates the store");
        let before = commits(&store);

        // A is the long-lived process. It loads and then holds.
        let mut a = Database::load(&store).expect("A loads the store");
        // B is a child of it: `forgectl run-ci x`, which touches nothing but
        // derived state and therefore commits nothing.
        let mut b = Database::load(&store).expect("B loads the store");

        {
            let x = b.get_feature_mut("x").unwrap();
            x.ci_checks_green = true;
            x.ci_head_sha = Some("deadbeef".to_string());
            x.claimed_by = Some("agent-b".to_string());
        }
        b.save(&store).expect("B's sync must save");

        // A now records something about an entirely different feature.
        a.get_feature_mut("y").unwrap().branch_sha = Some("cafe".to_string());
        a.save(&store).expect("A's sync must save");

        let back = Database::load(&store).expect("the store must reload");
        assert!(
            back.features["x"].ci_checks_green,
            "B's CI result on x must survive A's save of y"
        );
        assert_eq!(
            back.features["x"].ci_head_sha.as_deref(),
            Some("deadbeef"),
            "B's CI head sha on x must survive A's save of y"
        );
        assert_eq!(
            back.features["x"].claimed_by.as_deref(),
            Some("agent-b"),
            "B's claim on x must survive A's save of y, or two agents get the same work"
        );
        assert_eq!(
            back.features["y"].branch_sha.as_deref(),
            Some("cafe"),
            "and A's own work must land"
        );
        assert_eq!(
            commits(&store),
            before,
            "neither save touched a plan file, so neither may commit"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The subject has to name the command, and under a `--db` hand-off it
    /// named a path instead.
    ///
    /// Every boundary between forgectl processes passes the store explicitly,
    /// and `forgectl shell` re-injects `--db <path>` in front of every line a human
    /// types, so an absolute path sat between the binary's name and the
    /// subcommand and 72 characters ran out inside it. `git log --oneline` on
    /// such a store was a wall of identical lines with the actual command never
    /// visible on any of them.
    #[test]
    fn the_commit_subject_names_the_command_not_the_store() {
        let argv = |extra: &[&str]| -> Vec<String> {
            let mut v = vec!["/home/l/superfield/ctl/target/debug/forgectl".to_string()];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let store = "/tmp/claude-1003/-drive2-home-lucas-superfield-ctl/9152fa1a/scratch.plan";

        assert_eq!(
            subject_of(argv(&["--db", store, "set-risk", "plan-write-lock", "9"])),
            "forgectl set-risk plan-write-lock 9",
            "the subcommand must survive the store path"
        );
        assert_eq!(
            subject_of(argv(&[
                &format!("--db={store}"),
                "merge-feature",
                "plan-file-format"
            ])),
            "forgectl merge-feature plan-file-format",
            "the `--db=<path>` spelling must be dropped too"
        );
        // `--db` is global, so clap accepts it after the subcommand as well.
        assert_eq!(
            subject_of(argv(&["import", "ledger-v12.json", "--db", store])),
            "forgectl import ledger-v12.json"
        );
        // And a command that never mentions a store is unchanged.
        assert_eq!(
            subject_of(argv(&["bump", "plan-file-format"])),
            "forgectl bump plan-file-format"
        );

        // The body is where the store still gets named: the subject dropped it
        // to buy width, not to hide it.
        let body = body_of(argv(&["--db", store, "set-risk", "plan-write-lock", "9"]));
        assert!(
            body.contains(store),
            "the body must still name the store: {body}"
        );
    }

    /// A body big enough to fail `execve` must not be built.
    ///
    /// The body is the value of a single `-m` argument, and one argument over
    /// Linux's `MAX_ARG_STRLEN` (128 KiB) fails the whole `git commit` with
    /// `E2BIG` — so three `--criterion` values of 60,000 characters each, every
    /// one of them individually acceptable to `forgectl` and to `exec`, together
    /// killed the commit, rolled the save back and lost a change every layer
    /// above had already accepted. `forgectl add-feature` takes a whole problem
    /// statement as an argv value, so this is reachable by typing.
    ///
    /// The second half of the test is the one that would have caught it: it
    /// hands the body to a real `git commit`, which is the thing that used to
    /// refuse it.
    #[test]
    fn a_commit_body_too_big_for_exec_is_never_built() {
        let _guard = lock_process_env();
        let root = save_scratch("huge-argv");
        let store = root.join("proj.plan");

        let criterion = "c".repeat(60_000);
        let argv: Vec<String> = vec![
            "/usr/local/bin/forgectl".to_string(),
            "--db".to_string(),
            store.display().to_string(),
            "set-criteria".to_string(),
            "plan-write-lock".to_string(),
            "--criterion".to_string(),
            criterion.clone(),
            "--criterion".to_string(),
            criterion.clone(),
            "--criterion".to_string(),
            criterion,
        ];

        let body = body_of(argv.clone());
        assert!(
            body.len() < 8 * 1024,
            "the body must be bounded, and it is {} bytes",
            body.len()
        );
        assert!(
            body.contains("(argv truncated)"),
            "a truncated body must say so: {}",
            &body[..200.min(body.len())]
        );
        assert!(
            body.ends_with(&format!("Plan-Format: {}", schema::PLAN_FORMAT_VERSION)),
            "the trailer must survive the cap: {}",
            &body[body.len().saturating_sub(80)..]
        );
        assert!(
            body.starts_with("/usr/local/bin/forgectl --db"),
            "what is kept must be the beginning of the command, not its tail"
        );

        // And git itself must take it. This is the half that fails on the
        // uncapped body, with `Argument list too long (os error 7)`, and it
        // goes through `commit-tree` because that is what a save actually
        // execs — see `record_one_commit`.
        let mut db = Database::new();
        db.add_feature(feature("a"));
        db.save(&store).expect("the first save creates the store");
        let tree = git::output(&store, &["rev-parse", "HEAD^{tree}"]).expect("HEAD has a tree");
        git::output(
            &store,
            &[
                "commit-tree",
                &tree,
                "-p",
                "HEAD",
                "-m",
                &subject_of(argv),
                "-m",
                &body,
            ],
        )
        .expect("git must accept a bounded body");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The merge dates live in the code repository, and `--db` exists so that
    /// forgectl need not be standing in it.
    ///
    /// This is the migration hazard, and it is silent in both directions. Run
    /// from anywhere but the code repo — the supervisor spawn, a cron run, a
    /// CI run, any `--db` hand-off — both git-backed sources failed, and every
    /// feature being archived for the first time collapsed onto the plan
    /// repo's own HEAD date: one fabricated timestamp shared by all of them,
    /// indistinguishable in the file and in the `archive/<YYYY>/<MM>` path
    /// from a real completion date. Worse, it is permanent: the next save
    /// reads the date back out of the archived file, so re-running the
    /// migration from the right directory repairs nothing.
    ///
    /// The store knows where the code repo is — it is `<repo>.plan`, and that
    /// formula inverts — so the date must come out right from a directory that
    /// is not a git repository at all.
    #[test]
    fn a_merge_date_is_found_from_the_store_not_from_the_current_directory() {
        let _guard = lock_process_env();
        let root = save_scratch("dates-from-anywhere");
        // The store is the sibling of `proj`, which is the whole point: the
        // code repo is derived from the store's own name.
        let store = root.join("proj.plan");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        git::output(&code, &["init", "-q", "."]).unwrap();
        git::output(&code, &["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        git::output(&code, &["config", "user.name", "test"]).unwrap();
        git::output(&code, &["config", "user.email", "test@localhost"]).unwrap();
        git::output(&code, &["config", "commit.gpgsign", "false"]).unwrap();
        commit_dated(&code, "merge: moving", "2021-03-04T12:00:00Z");

        let mut db = Database::new();
        db.add_feature(feature("moving"));
        db.save(&store).expect("the first save creates the store");

        // A directory that is not a repository and knows nothing about
        // anything — the state a supervisor or cron run is in.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&elsewhere).unwrap();
        let mut db = Database::load(&store).expect("the store must load");
        db.get_feature_mut("moving").unwrap().status = FeatureStatus::Merged;
        let saved = db.save(&store);
        std::env::set_current_dir(&previous).unwrap();
        saved.expect("the store must save");

        assert!(
            store.join("archive/2021/03/features/moving.yaml").is_file(),
            "the merge date was invented rather than found; the archive holds: {:?}",
            std::fs::read_dir(store.join("archive"))
                .map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A date nothing could establish is announced, because the file about to
    /// be written pins it forever.
    ///
    /// Only for a feature that was *merged*: there is a real merge date for it
    /// somewhere and we failed to find it. A `wontfix` feature was never
    /// merged, so a fallback date is the only honest answer there is and
    /// saying so on every save would be noise.
    #[test]
    fn a_merged_feature_whose_date_nothing_knows_is_reported_rather_than_filed_quietly() {
        let _guard = lock_process_env();
        let root = save_scratch("dates-guessed");
        let store = root.join("proj.plan");
        let state = StoreState::default();

        let mut merged = feature("merged");
        merged.status = FeatureStatus::Merged;
        let mut abandoned = feature("abandoned");
        abandoned.status = FeatureStatus::Wontfix;

        let mut resolver = Dates::new(&store, NO_TRUNK);
        resolver.resolve("merged", &merged, &state);
        resolver.resolve("abandoned", &abandoned, &state);

        assert_eq!(
            resolver.guessed,
            vec!["merged".to_string()],
            "a merged feature with no findable date must be named, and only it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The meeting point every test below uses to decide when the other
    /// process is allowed to move.
    ///
    /// All of them need the same two facts, and no clock can supply either:
    /// that a child has *arrived* at the point that makes the race, and that
    /// it goes no further until this test says so. What was here before was a
    /// flag file the child wrote before its save and a fixed 200ms head start
    /// after it, on the reasoning that the child's remaining journey — some
    /// stat calls, a render, an `ls-tree` — could not possibly take longer
    /// than that. Under `cargo test --workspace` it can: the runner is
    /// saturated, the child is not scheduled inside the margin, and the parent
    /// wins a race the test needs it to lose. The suite then went red because
    /// the machine was busy, which blocked merges that had nothing to do with
    /// the plan store.
    ///
    /// So the child announces itself by connecting here, from inside the
    /// window rather than before it, and [`Rendezvous::wait_for`] returns at
    /// that instant and not a moment earlier or later. The child is then held
    /// on a read that cannot finish until [`Rendezvous::release`] lets go of
    /// this end. Nothing in that ordering is a duration. The only duration
    /// left anywhere near it is [`RENDEZVOUS_TIMEOUT`], which turns a child
    /// that never arrives into a named failure instead of a hung suite.
    ///
    /// It is not, and must not become, a barrier that decides the ordering by
    /// itself: [`Rendezvous::wait_for`] tells the parent that the child is in
    /// the window, and it is the parent's own work between that and
    /// [`Rendezvous::release`] that makes the interleaving the test is about.
    struct Rendezvous {
        path: PathBuf,
        /// Children as they turn up, one per connection. `accept` has no
        /// timeout of its own, so it blocks on a thread and the bound lives on
        /// the receive instead.
        arrivals: std::sync::mpsc::Receiver<std::io::Result<std::os::unix::net::UnixStream>>,
        /// Set to end the accept loop; see [`Rendezvous::stop_listening`].
        closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// The accepted end of every child currently held here. Dropping one
        /// releases that child, so these are kept alive deliberately.
        holding: Vec<std::os::unix::net::UnixStream>,
    }

    /// How often a wait for children looks up from the arrivals channel to
    /// ask whether one of them has died rather than arrived.
    ///
    /// No ordering is timed by this: it is the granularity of a liveness
    /// check, so shrinking it only makes a failure quicker to notice and
    /// growing it only makes one slower. A child that arrives still wakes the
    /// wait immediately, because arrivals come through the channel and not
    /// through this poll.
    const LIVENESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

