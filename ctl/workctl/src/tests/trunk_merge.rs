    // The trunk merge that runs before every forge sync (`trunk_merge.rs`),
    // driven through `run_work` with `--sync`. The agent round is a `run:`
    // step that appends to a log, so the round count is the number of agent
    // rounds. The forge is a shell script that records the head it was asked
    // to sync, which is what `sync-all` records as the CI sha.

    /// Run git in `dir`, asserting success, and return its stdout.
    fn trunk_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn trunk_is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .status()
            .unwrap()
            .success()
    }

    /// A plan store, a repository with `main` and `feature/auth` checked out
    /// in a linked worktree, a fake forge, and the agent round's log.
    struct SyncFixture {
        store: TempStore,
        repo: PathBuf,
        worktree: PathBuf,
        forge: PathBuf,
        recorded_sha: PathBuf,
        rounds: PathBuf,
    }

    impl SyncFixture {
        fn new(name: &str) -> SyncFixture {
            let store = TempStore::new(name);
            let repo = store.dir().join("repo");
            let worktree = store.dir().join("wt-auth");
            std::fs::create_dir_all(&repo).unwrap();
            trunk_git(&repo, &["init", "-q", "-b", "main"]);
            trunk_git(&repo, &["config", "user.name", "workctl test"]);
            trunk_git(&repo, &["config", "user.email", "workctl@test.invalid"]);
            std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
            std::fs::write(repo.join("trunk.txt"), "base\n").unwrap();
            trunk_git(&repo, &["add", "-A"]);
            trunk_git(&repo, &["commit", "-q", "-m", "base"]);
            trunk_git(&repo, &["branch", "feature/auth"]);
            trunk_git(
                &repo,
                &["worktree", "add", "-q", worktree.to_str().unwrap(), "feature/auth"],
            );

            let recorded_sha = store.dir().join("recorded-sha");
            let rounds = store.dir().join("rounds.log");
            let forge = store.dir().join("fake-forgectl");
            let script = format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                 --version) echo fake-forgectl ;;\n\
                 ensure-worktree) exit 0 ;;\n\
                 find-worktree) echo \"$2: {wt}\" ;;\n\
                 sync-all) git -C '{wt}' rev-parse HEAD > '{sha}'; echo 'ci=PASS' ;;\n\
                 *) echo \"unexpected forge call: $*\" >&2; exit 2 ;;\n\
                 esac\n",
                wt = worktree.display(),
                sha = recorded_sha.display(),
            );
            std::fs::write(&forge, script).unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            SyncFixture { store, repo, worktree, forge, recorded_sha, rounds }
        }

        fn db_path(&self) -> PathBuf {
            self.store.path()
        }

        /// A database with the feature, a one-step flow, and a vendor whose
        /// every call is one agent round: it keeps its prompt, logs the round
        /// to `rounds`, commits in the worktree it runs in, and replies DONE,
        /// so the round count is the number of vendor calls. The commit is
        /// what earns the round its sync (`workctl-round-outcomes-honest`).
        fn database(&self) -> Database {
            let mut db = Database::new();
            db.add_feature(work_feature());
            let yaml = "name: rounds\nsteps:\n  - id: round\n    prompt: \"Implement the feature.\"\n    expect: text\n";
            register_yaml(&mut db, "rounds", yaml);
            let script = format!(
                "cat > '{prompt}'; echo round >> '{rounds}'; echo round >> agent.txt; \
                 git add agent.txt && git commit -qm 'agent round' && echo DONE",
                prompt = self.last_prompt().display(),
                rounds = self.rounds.display()
            );
            db.vendor_register(
                "agent",
                "sh",
                vec!["-c".to_string(), script],
                PromptDelivery::Stdin,
                VendorOutput::Text,
                None,
            )
            .unwrap();
            db
        }

        fn work_sync(&self, db: &mut Database) -> CommandOutcome {
            run_work(
                db,
                &self.db_path(),
                WorkArgs {
                    vendor: "agent".into(),
                    flow: "rounds".into(),
                    feature: Some("auth".into()),
                    sync: true,
                    forge: self.forge.to_str().unwrap().into(),
                    worktree: true,
                    allow_unsandboxed: true,
                    max_steps: 5,
                    timeout: 30,
                    verbose: false,
                    dry_run: false,
                },
                TEST_CALLER,
            )
        }

        fn last_prompt(&self) -> PathBuf {
            self.store.dir().join("last-prompt")
        }

        fn round_count(&self) -> usize {
            std::fs::read_to_string(&self.rounds).unwrap_or_default().lines().count()
        }

        fn recorded(&self) -> String {
            std::fs::read_to_string(&self.recorded_sha).unwrap().trim().to_string()
        }

        fn synced(&self) -> bool {
            self.recorded_sha.exists()
        }
    }

    #[test]
    fn work_sync_merges_trunk_into_a_behind_clean_branch_before_ci_with_no_extra_round() {
        let fx = SyncFixture::new("trunk-merge-clean");
        std::fs::write(fx.worktree.join("feature.txt"), "agent work\n").unwrap();
        trunk_git(&fx.worktree, &["add", "feature.txt"]);
        trunk_git(&fx.worktree, &["commit", "-q", "-m", "feature: agent work"]);
        std::fs::write(fx.repo.join("trunk.txt"), "trunk moved\n").unwrap();
        trunk_git(&fx.repo, &["commit", "-q", "-am", "trunk: moved"]);
        let trunk_head = trunk_git(&fx.repo, &["rev-parse", "main"]).trim().to_string();

        let mut db = fx.database();
        let outcome = fx.work_sync(&mut db);

        assert_eq!(outcome.exit_code(), 0, "a clean run must not fail");
        assert_eq!(fx.round_count(), 1, "trunk must be merged without another agent round");
        let recorded = fx.recorded();
        assert!(
            trunk_is_ancestor(&fx.worktree, &trunk_head, &recorded),
            "the sha the forge synced must contain trunk {trunk_head}, got {recorded}"
        );
        assert_eq!(recorded, trunk_git(&fx.worktree, &["rev-parse", "HEAD"]).trim());
        assert_eq!(trunk_git(&fx.worktree, &["status", "--porcelain"]).trim(), "");
        assert!(TrunkConflicts::at(&fx.db_path()).get("auth").unwrap().is_empty());
    }

    /// `workctl-round-outcomes-honest`: a trunk merge that conflicts stops the
    /// sync before CI, and the next round's prompt names the paths, whatever
    /// placeholders the flow uses.
    #[test]
    fn work_sync_stops_before_ci_on_a_conflicting_trunk_merge_and_tells_the_next_round() {
        let fx = SyncFixture::new("trunk-merge-conflict");
        std::fs::write(fx.worktree.join("shared.txt"), "feature side\n").unwrap();
        trunk_git(&fx.worktree, &["commit", "-q", "-am", "feature: shared"]);
        std::fs::write(fx.repo.join("shared.txt"), "trunk side\n").unwrap();
        trunk_git(&fx.repo, &["commit", "-q", "-am", "trunk: shared"]);

        let mut db = fx.database();
        let outcome = fx.work_sync(&mut db);

        assert!(!outcome.succeeded(), "a round whose sync stopped on a conflict must not report success");
        assert_eq!(fx.round_count(), 1);
        assert!(!fx.synced(), "sync-all, and so CI, must not run on a branch that cannot take trunk");
        assert_eq!(trunk_git(&fx.worktree, &["status", "--porcelain"]).trim(), "");

        let feature = db.features["auth"].clone();
        let ctx = PromptContext::new(&db, &fx.db_path(), &feature);
        let blockers = interpolate_feature("{{feature.blockers}}", Some(&ctx)).unwrap();
        assert!(
            blockers.contains("trunk-merge-conflict: shared.txt"),
            "the next round must be told which paths conflict, got:\n{blockers}"
        );

        // The flow's prompt names no placeholder, and the next round is told anyway.
        let _ = fx.work_sync(&mut db);
        let prompt = std::fs::read_to_string(fx.last_prompt()).unwrap();
        assert!(prompt.starts_with("Implement the feature."), "{prompt}");
        assert!(
            prompt.contains("Merging main into the branch conflicts in: shared.txt"),
            "the next round's prompt must name the conflicting paths, got:\n{prompt}"
        );
    }
