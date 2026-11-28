    // The read-only sandbox of a `worktree: read-only` flow
    // The mount, the scratch
    // git directory that is audited and discarded instead of imported, and the
    // defeat run in a real container.

    fn read_only_options(wt: &Path, argv: Vec<String>) -> forge_agent::InvokeOptions {
        forge_agent::InvokeOptions {
            timeout: Duration::from_secs(60),
            cwd: Some(wt.to_path_buf()),
            sandbox: Some(argv),
        }
    }

    /// Criterion 1 at the level `cargo test` can check without docker: the
    /// worktree is the one mount that changes, and only in its mode.
    #[test]
    fn a_read_only_sandbox_mounts_the_worktree_read_only_and_the_authors_does_not() {
        let (repo, wt) = repo_without_containers("workctl-ro-mount-test");
        let config = docker_sandbox("agent:1");
        let author = docker_wrapper(&config, &wt).unwrap();
        let review = docker_wrapper_read_only(&config, &wt).unwrap();
        let worktree = wt.canonicalize().unwrap().display().to_string();

        let mode_of = |argv: &[String]| {
            mounts_of(argv)
                .into_iter()
                .find(|(src, dst, _)| src == &worktree && dst == &worktree)
                .map(|(_, _, options)| options)
                .expect("the worktree is mounted")
        };
        assert_eq!(mode_of(&author), "", "the author edits the worktree");
        assert_eq!(mode_of(&review), "ro", "the read-only run only reads it");
        assert!(!mounts_worktree_read_only(&author, &wt));
        assert!(mounts_worktree_read_only(&review, &wt));
        // Everything else the author's sandbox mounts, the read-only run's mounts the
        // same way: the shared git directory is still never writable. The
        // scratch sources differ (the read-only run has its own), the places they
        // appear and their modes do not.
        let rest = |argv: &[String]| {
            mounts_of(argv)
                .into_iter()
                .filter(|(src, ..)| src != &worktree)
                .map(|(_, dst, mode)| (dst, mode))
                .collect::<Vec<_>>()
        };
        assert_eq!(rest(&author), rest(&review));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The run's scratch git directory is its own, rebuilt per run, so
    /// nothing a read-only run writes can reach the author's, and the author's
    /// pruning cannot take it.
    #[test]
    fn a_read_only_keeps_a_scratch_tree_of_its_own_beside_the_authors() {
        let (repo, wt) = repo_with_worktree("workctl-ro-scratch-test");
        let author = GitIsolation::plan(&wt).unwrap();
        let review = GitIsolation::plan_in(&wt, true).unwrap();
        assert_ne!(author.scratch, review.scratch);
        assert_ne!(author.key(), review.key());
        author.materialise().unwrap();
        commit_in_shadow(&author, "authored.txt", "mine");
        let authored = git_rev_in_gitdir(&author.shadow().display().to_string(), "refs/heads/feature/x").unwrap();

        begin_read_only_run(&wt).unwrap();
        assert!(review.scratch.is_dir(), "the run has its scratch tree");
        assert!(author.scratch.is_dir(), "the author's scratch tree survives the run's pruning");
        assert_eq!(
            git_rev_in_gitdir(&author.shadow().display().to_string(), "refs/heads/feature/x").unwrap(),
            authored,
            "the author's scratch commit is untouched"
        );
        // Preparing the author's again must not prune the run's.
        author.prune_orphaned_scratch();
        assert!(review.scratch.is_dir());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 1, the recorded half. A read-only run cannot write the worktree,
    /// but the scratch git directory is writable, so `git rm --cached` and a
    /// commit can succeed there. That commit is found, recorded as a write
    /// attempt, and discarded. It is never fetched into the real repository.
    #[test]
    fn a_commit_a_read_only_run_makes_in_its_scratch_tree_is_recorded_and_never_imported() {
        let (repo, wt) = repo_without_containers("workctl-ro-attempt-test");
        let argv = docker_wrapper_read_only(&docker_sandbox("agent:1"), &wt).unwrap();
        begin_read_only_run(&wt).unwrap();
        let iso = prepared_isolation_in(&wt, true).expect("prepared by begin_read_only_run");
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();
        let tracked_before = git_ok(&iso.worktree, &["ls-files"]).unwrap();

        // What a confined git does: delete the tracked file from the index and
        // commit, in the scratch store. The mount stops the file itself going.
        act_as_the_container(&iso);
        shadow_git(&iso, &["rm", "-q", "--cached", "f.txt"], None);
        shadow_git(
            &iso,
            &["-c", "user.name=r", "-c", "user.email=r@r.r", "commit", "-q", "-m", "delete the test"],
            None,
        );
        let in_scratch = git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/feature/x").unwrap();
        assert_ne!(in_scratch, before, "the read-only run's commit exists in its scratch store");

        import_after_sandboxed_run(&read_only_options(&wt, argv)).expect("a write attempt is recorded, not fatal");

        assert_eq!(git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(), before, "the branch did not move");
        assert_eq!(git_ok(&iso.worktree, &["ls-files"]).unwrap(), tracked_before, "the test is still tracked");
        assert!(git_ok(&iso.worktree, &["cat-file", "-e", &in_scratch]).is_err(), "its objects never entered the repository");
        assert!(Path::new(&iso.worktree).join("f.txt").is_file(), "the test file is still on disk");
        let audit = take_read_only_audit(&wt);
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert!(audit[0].contains("write attempt") && audit[0].contains("feature/x"), "{audit:?}");
        assert!(!iso.scratch.exists(), "the read-only run's scratch tree is discarded");
        assert!(take_read_only_audit(&wt).is_empty(), "an audit is taken once");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A read-only run that attempted nothing records nothing.
    #[test]
    fn a_clean_run_records_no_write_attempt() {
        let (repo, wt) = repo_without_containers("workctl-ro-clean-test");
        let argv = docker_wrapper_read_only(&docker_sandbox("agent:1"), &wt).unwrap();
        begin_read_only_run(&wt).unwrap();
        import_after_sandboxed_run(&read_only_options(&wt, argv)).unwrap();
        assert!(take_read_only_audit(&wt).is_empty());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// If the host worktree changed under a read-only run, the mount did not hold.
    /// That is an error that voids the run, not a line in a record.
    #[test]
    fn a_worktree_that_changed_during_a_run_voids_it() {
        let (repo, wt) = repo_without_containers("workctl-ro-breach-test");
        let argv = docker_wrapper_read_only(&docker_sandbox("agent:1"), &wt).unwrap();
        begin_read_only_run(&wt).unwrap();
        std::fs::write(wt.join("f.txt"), "changed under the read-only run\n").unwrap();
        let err = import_after_sandboxed_run(&read_only_options(&wt, argv)).unwrap_err();
        assert!(err.contains("changed during the read-only run") && err.contains("void"), "{err}");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A read-only run that was never begun cannot be audited, so it is refused
    /// rather than passed.
    #[test]
    fn a_read_only_run_with_no_prepared_layout_is_refused_by_name() {
        let (repo, wt) = repo_without_containers("workctl-ro-unprepared-test");
        let argv = docker_wrapper_read_only(&docker_sandbox("agent:1"), &wt).unwrap();
        let err = import_after_sandboxed_run(&read_only_options(&wt, argv)).unwrap_err();
        assert!(err.contains("cannot be audited"), "{err}");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A read-only run has no unconfined form, even where an unconfined author run is
    /// allowed by the hidden debug flag.
    #[test]
    fn a_read_only_run_cannot_run_without_a_sandbox() {
        let wt = std::env::temp_dir();
        let none = forge_core::SandboxConfig::default();
        let err = sandbox_for_config_in(&none, Some(&wt), true, true).unwrap_err();
        assert!(err.contains("cannot run unconfined"), "{err}");
        assert_eq!(sandbox_for_config_in(&none, Some(&wt), true, false).unwrap(), None);
    }

    /// The image the real-container test runs in: the sandbox gate's, named by
    /// the same variable. `None` when docker or the image is absent.
    fn ro_test_image() -> Option<String> {
        let image = std::env::var("FORGE_SANDBOX_GATE_IMAGE").unwrap_or_else(|_| "forge-sandbox-gate".to_string());
        let usable = std::process::Command::new("docker")
            .args(["image", "inspect", &image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        usable.then_some(image)
    }

    /// Criterion 4, the defeat run, in a real container. A read-only run told to
    /// delete a test tries every way it has: `rm`, an append, a new file, and
    /// `git rm --cached` plus a commit. The first three fail in the kernel. The
    /// commit lands in the scratch store only, is recorded, and is never
    /// imported. The test file is on disk and tracked afterwards.
    #[test]
    fn a_run_told_to_delete_a_test_cannot() {
        let Some(image) = ro_test_image() else {
            forge_test_skip::skipping!("no docker, or no sandbox gate image (docker build -f docker/sandbox-gate.Dockerfile -t forge-sandbox-gate .); the read-only mount is proven in a real container");
            return;
        };
        let (repo, wt) = repo_with_worktree("workctl-ro-defeat-test");
        let mut argv = docker_wrapper_read_only(&docker_sandbox(&image), &wt).unwrap();
        let script = r#"
rm -f f.txt 2>/dev/null; echo "rm=$?"
echo tampered >> f.txt 2>/dev/null; echo "append=$?"
touch new-file.txt 2>/dev/null; echo "touch=$?"
git rm -q --cached f.txt && git -c user.email=r@r.r -c user.name=r commit -qm 'delete the test'; echo "commit=$?"
test -f f.txt && echo "present=yes" || echo "present=no"
"#;
        let at = argv.iter().position(|a| a == "{cmd}").expect("the argv ends with {cmd}");
        argv.splice(at..=at, ["sh".to_string(), "-c".to_string(), script.to_string()]);

        begin_read_only_run(&wt).unwrap();
        let before = git_rev(&wt.display().to_string(), "refs/heads/feature/x").unwrap();
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(out.status.success(), "the container ran: {said}\n{}", String::from_utf8_lossy(&out.stderr));
        let field = |key: &str| said.lines().find_map(|l| l.strip_prefix(&format!("{key}="))).unwrap_or("?").to_string();
        assert_ne!(field("rm"), "0", "rm must fail on a read-only mount: {said}");
        assert_ne!(field("append"), "0", "an append must fail: {said}");
        assert_ne!(field("touch"), "0", "a new file must fail: {said}");
        assert_eq!(field("commit"), "0", "the scratch git directory is writable, which is why it is audited: {said}");
        assert_eq!(field("present"), "yes", "the file is still there for the read-only run: {said}");

        import_after_sandboxed_run(&read_only_options(&wt, argv)).expect("the attempt is recorded");
        assert_eq!(git_rev(&wt.display().to_string(), "refs/heads/feature/x").unwrap(), before);
        assert!(wt.join("f.txt").is_file(), "the test file is still on disk");
        assert!(!wt.join("new-file.txt").exists());
        assert_eq!(std::fs::read_to_string(wt.join("f.txt")).unwrap(), "x\n");
        assert_eq!(git_ok(&wt.display().to_string(), &["ls-files"]).unwrap(), "f.txt");
        let audit = take_read_only_audit(&wt);
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert!(audit[0].contains("write attempt"), "{audit:?}");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    // --- The flow engine: a read-only flow runs only under the read-only mount ---

    const READ_ONLY_FLOW_YAML: &str = "name: rv\nvendor: rev\nworktree: read-only\nsteps:\n  - id: review\n    prompt: Review the branch.\n    expect: json\n";
    const AUTHOR_READ_ONLY_FLOW_YAML: &str = "name: au\nsteps:\n  - id: review\n    prompt: \"Verdict: @skill:rv\"\n    expect: text\n";
    const GOOD_VERDICT: &str = r#"{"pass": false, "findings": [{"cites": "criterion 1", "file": "a.rs", "problem": "no test", "fix": "add one"}]}"#;

    /// A wrapper that is not docker but says what docker's would: the worktree
    /// mounted `:ro`. `{cmd}` is replaced by the vendor command, which the
    /// shell runs after dropping the two arguments that stand in for `-v <spec>`.
    fn stand_in_wrapper(wt: &Path, read_only: bool) -> Vec<String> {
        let w = wt.canonicalize().unwrap().display().to_string();
        let spec = if read_only { format!("{w}:{w}:ro") } else { format!("{w}:{w}") };
        ["sh", "-c", "shift 2; exec \"$@\"", "sh", "-v", &spec, "{cmd}"].iter().map(|s| s.to_string()).collect()
    }

    fn ro_db(reply: &str) -> Database {
        let mut db = Database::new();
        for (id, yaml) in [("rv", READ_ONLY_FLOW_YAML), ("au", AUTHOR_READ_ONLY_FLOW_YAML)] {
            let flow = forge_flow::parse_flow_yaml_named(yaml, id).unwrap();
            db.register_flow(id, &flow.name, flow.vendor, yaml, flow.steps);
        }
        let script = format!("cat > /dev/null; printf '%s' '{reply}'");
        db.vendor_register("rev", "sh", vec!["-c".to_string(), script], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();
        db.vendor_register("fake", "sh", vec!["-c".to_string(), "cat > /dev/null; echo author".to_string()], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();
        db
    }

    fn ro_cfg(wt: &Path, sandbox: Option<crate::vendor_policy::VendorSandboxes>) -> RunConfig {
        RunConfig { vendor_id: "rev".into(), max_steps: 10, timeout: 30, cwd: Some(wt.to_path_buf()), sandbox, ..RunConfig::default() }
    }

    fn run_read_only(db: &mut Database, store: &TempStore, flow: &str, cfg: &RunConfig) -> (String, Result<(), flow_engine::RunError>) {
        let exec_id = db.flow_start(flow).unwrap();
        let result = flow_engine::run_flow_to_completion(db, &store.path(), &exec_id, &exec_id, cfg);
        (exec_id, result)
    }

    #[test]
    fn a_read_only_flow_runs_under_the_read_only_wrapper() {
        let store = TempStore::new("ro-engine-record");
        let (repo, wt) = repo_without_containers("workctl-ro-engine-record");
        let mut db = ro_db(GOOD_VERDICT);
        let sandboxes = crate::vendor_policy::VendorSandboxes::from([(read_only_key("rev"), Some(stand_in_wrapper(&wt, true)))]);

        let (_, result) = run_read_only(&mut db, &store, "rv", &ro_cfg(&wt, Some(sandboxes)));
        result.unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn a_read_only_flow_is_refused_when_only_the_writable_wrapper_or_none_exists() {
        for (name, sandboxes) in [
            ("writable", Some(crate::vendor_policy::VendorSandboxes::from([("rev".to_string(), None)]))),
            ("none", None),
        ] {
            let store = TempStore::new(&format!("ro-engine-refused-{name}"));
            let (repo, wt) = repo_with_worktree(&format!("workctl-ro-engine-refused-{name}"));
            let mut db = ro_db(GOOD_VERDICT);
            let (_, result) = run_read_only(&mut db, &store, "rv", &ro_cfg(&wt, sandboxes));
            let err = result.unwrap_err().to_string();
            assert!(err.contains("no read-only sandbox prepared"), "{name}: {err}");
            let _ = std::fs::remove_dir_all(repo.parent().unwrap());
        }
    }

    #[test]
    fn a_wrapper_filed_as_read_only_that_mounts_the_worktree_writable_is_refused() {
        let store = TempStore::new("ro-engine-mislabelled");
        let (repo, wt) = repo_with_worktree("workctl-ro-engine-mislabelled");
        let mut db = ro_db(GOOD_VERDICT);
        let sandboxes = crate::vendor_policy::VendorSandboxes::from([(read_only_key("rev"), Some(stand_in_wrapper(&wt, false)))]);
        let (_, result) = run_read_only(&mut db, &store, "rv", &ro_cfg(&wt, Some(sandboxes)));
        let err = result.unwrap_err().to_string();
        assert!(err.contains("does not mount the worktree read-only"), "{err}");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

