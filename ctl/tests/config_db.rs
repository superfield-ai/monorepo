use crate::support;
use support::lib_helpers::*;

#[test]

fn set_default_branch_writes_the_project_file_and_not_the_database() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-set-default-branch-test");

    let (mut db, root) = db_in(&repo);
    let mut cfg = db.config().clone();
    cfg.flowd_socket.layer = forge_core::config::Layer::Global;
    db.set_config(cfg);

    in_dir(&repo, || {
        let _ = execute_command(
            &mut db,
            Commands::SetDefaultBranch {
                branch: "master".to_string(),
            },
            None,
            0,
        );
    });

    assert_eq!(
        db.default_branch, "",
        "the setter must not write the plan store's copy"
    );

    let written = ProjectConfig::load(&root)
        .expect("the file it just wrote must parse")
        .expect("the file must exist");

    assert_eq!(written.trunk, "master");

    // And the next invocation — on this host or any other clone — reads it

    // back out of the file rather than out of anybody's ledger.

    let reread = in_dir(&repo, || {
        forge_core::config::resolve_from_process(&forge_core::config::Overrides::default()).unwrap()
    });

    assert_eq!(reread.trunk.value, "master");

    assert_eq!(reread.trunk.layer, Layer::Project);

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn set_ci_command_writes_the_project_file() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-set-ci-command-test");

    let (mut db, root) = db_in(&repo);
    let mut cfg = db.config().clone();
    cfg.flowd_socket.layer = forge_core::config::Layer::Global;
    db.set_config(cfg);

    in_dir(&repo, || {
        let _ = execute_command(
            &mut db,
            Commands::SetCiCommand {
                command: "docker run --rm -v .:/w -w /w myimage ci.sh".to_string(),
            },
            None,
            0,
        );
    });

    assert_eq!(db.ci_command, "");

    let written = ProjectConfig::load(&root).unwrap().unwrap();

    assert_eq!(
        written.ci.command,
        "docker run --rm -v .:/w -w /w myimage ci.sh"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn setting_a_value_clears_the_deprecated_copy_in_the_plan_store() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-config-migration-test");

    let (mut db, _root) = db_in(&repo);
    let mut cfg = db.config().clone();
    cfg.flowd_socket.layer = forge_core::config::Layer::Global;
    db.set_config(cfg);

    db.default_branch = "old".to_string();

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::SetDefaultBranch {
                branch: "new".to_string(),
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty, "the store has a stale copy to clear, so it is dirty");

    assert_eq!(db.default_branch, "");

    assert_eq!(db.effective_default_branch(), "new");

    // The second time there is nothing left to migrate, so the command

    // touches the file and leaves the store entirely alone.

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::SetDefaultBranch {
                branch: "newer".to_string(),
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(!dirty, "nothing in the store changed, so nothing to save");

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn a_shown_value_says_which_layer_it_came_from() {
    let config = forge_core::config::Config {
        project_file: Some(PathBuf::from("/w/.forgectl.yaml")),

        global_file: Some(PathBuf::from("/h/.config/forgectl/config.yaml")),

        ..Default::default()
    };

    assert_eq!(
        provenance(&TRUNK_KEY, "master", Layer::Flag, &config),
        "trunk 'master' came from the --trunk flag."
    );

    assert_eq!(
        provenance(&TRUNK_KEY, "master", Layer::Env, &config),
        "trunk 'master' came from $FORGECTL_TRUNK."
    );

    assert_eq!(
        provenance(&TRUNK_KEY, "master", Layer::Project, &config),
        "trunk 'master' came from /w/.forgectl.yaml."
    );

    assert_eq!(
        provenance(&CI_COMMAND_KEY, "make", Layer::Global, &config),
        "ci.command 'make' came from /h/.config/forgectl/config.yaml."
    );

    assert_eq!(
        provenance(&TRUNK_KEY, "main", Layer::Default, &config),
        "trunk 'main' is the built-in default; no layer sets it."
    );

    // The deprecated layer is the one that has to say what to do about it,

    // and the command it prints has to be pasteable — which is why a CI

    // command full of spaces comes back quoted.

    assert_eq!(
        provenance(&TRUNK_KEY, "master", Layer::PlanStore, &config),
        "trunk 'master' came from plan.yaml in the plan store, which is deprecated. \
         Move it into .forgectl.yaml with: forgectl set-default-branch master"
    );

    assert!(provenance(
        &CI_COMMAND_KEY,
        "cargo test --workspace",
        Layer::PlanStore,
        &config
    )
    .ends_with("with: forgectl set-ci-command 'cargo test --workspace'"));
}

#[test]

fn explicit_db_wins_over_git_resolution() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-explicit-db-test");

    let resolved = in_dir(&repo, || {
        resolve_db_path(&plan_path_at(Layer::Flag, "/tmp/explicit.plan"))
    });

    assert_eq!(resolved, PathBuf::from("/tmp/explicit.plan"));

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn explicit_db_wins_over_the_project_files_plan_path() {
    use forge_core::config::{Env, Overrides, ProjectConfig};

    let project = ProjectConfig {
        plan_path: "../filed.plan".to_string(),

        ..Default::default()
    };

    let root = Path::new("/srv/code/proj");

    let resolve = |flags: Overrides, env: Env| {
        forge_core::config::resolve(&flags, &env, Some(&project), None, Some(root)).unwrap()
    };

    let filed = resolve(Overrides::default(), Env::default());

    assert_eq!(filed.plan_path.layer, Layer::Project);

    assert_eq!(
        resolve_db_path(&filed),
        PathBuf::from("/srv/code/proj/../filed.plan")
    );

    let envish = resolve(
        Overrides::default(),
        Env::from_pairs(&[("FORGECTL_DB", "/tmp/envish.plan")]),
    );

    assert_eq!(envish.plan_path.layer, Layer::Env);

    assert_eq!(resolve_db_path(&envish), PathBuf::from("/tmp/envish.plan"));

    let flagged = resolve(
        Overrides {
            trunk: None,

            plan_path: Some(PathBuf::from("/tmp/explicit.plan")),
        },
        Env::from_pairs(&[("FORGECTL_DB", "/tmp/envish.plan")]),
    );

    assert_eq!(flagged.plan_path.layer, Layer::Flag);

    assert_eq!(
        resolve_db_path(&flagged),
        PathBuf::from("/tmp/explicit.plan"),
        "the flag has to beat both the environment and the file"
    );
}

#[test]

fn the_project_files_plan_path_beats_the_sibling_derivation() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-plan-path-test");

    std::fs::write(
        repo.join(forge_core::config::PROJECT_CONFIG_NAME),
        "plan_path: '../custom.plan'\n",
    )
    .unwrap();

    let (config, derived) = in_dir(&repo, || {
        let config =
            forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())
                .unwrap();

        let derived = resolve_db_path(&no_plan_path());

        (config, derived)
    });

    let root = config.project_root.clone().unwrap();

    assert_eq!(config.plan_path.layer, Layer::Project);

    assert_eq!(resolve_db_path(&config), root.join("../custom.plan"));

    assert_ne!(
        resolve_db_path(&config),
        derived,
        "naming the store must actually displace the derived sibling"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn linked_worktree_resolves_to_the_main_checkouts_database() {
    let _guard = lock_cwd();

    let repo = init_repo("forgectl-lib-worktree-db-test");

    let wt = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-worktree-db-test-wt");

    // The worktree lives beside the repo rather than inside it, so

    // `init_repo`'s own cleanup does not reach it: one run that fails

    // before the removal at the end leaves the directory behind, and

    // `git worktree add` then refuses on every later run on that machine.

    // Cleared up front, the way `init_repo` clears the repo.

    let _ = std::fs::remove_dir_all(&wt);

    sh(
        &repo,
        "git worktree add -q ../forgectl-lib-worktree-db-test-wt -b feature/w main",
    );

    let from_main = in_dir(&repo, || resolve_db_path(&no_plan_path()));

    let from_wt = in_dir(&wt, || resolve_db_path(&no_plan_path()));

    let expected = std::fs::canonicalize(repo.parent().unwrap())
        .unwrap()
        .join("forgectl-lib-worktree-db-test.plan");

    assert_eq!(from_main, expected);

    assert_eq!(
        from_wt, expected,
        "the worktree must resolve to the main checkout's store, not its own"
    );

    let _ = std::fs::remove_dir_all(&wt);

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn bare_repo_worktree_anchors_on_the_bare_dir_not_its_parent() {
    let _guard = lock_cwd();

    let root = {
        sweep_dead_scratch_dirs_7bf88253();
        std::env::temp_dir()
    }
    .join(format!("forgectl-lib-bare-db-test-{}", std::process::id()));

    let _ = std::fs::remove_dir_all(&root);

    std::fs::create_dir_all(&root).unwrap();

    let bare = root.join("proj.git");

    sh(&root, "git init -qb main --bare proj.git");

    sh(&bare, "git worktree add -q ../wt -b main-checkout");

    let wt = root.join("wt");

    let expected = std::fs::canonicalize(&root).unwrap().join("proj.plan");

    let from_wt = in_dir(&wt, || resolve_db_path(&no_plan_path()));

    assert_eq!(
        from_wt, expected,
        "must anchor on the bare repo itself, not one level above it"
    );

    assert_ne!(
        from_wt,
        std::fs::canonicalize(&root).unwrap().join("proj.git.plan"),
        "the trailing .git must come off the stem"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]

fn non_git_directory_falls_back_to_the_default_store_in_that_directory() {
    let _guard = lock_cwd();

    let dir = {
        sweep_dead_scratch_dirs_7bf88253();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-non-git-db-test-{}",
        std::process::id()
    ));

    let _ = std::fs::remove_dir_all(&dir);

    std::fs::create_dir_all(&dir).unwrap();

    let resolved = in_dir(&dir, || resolve_db_path(&no_plan_path()));

    assert_eq!(
        resolved,
        std::fs::canonicalize(&dir).unwrap().join(".forgectl.plan")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]

fn an_unmanaged_store_path_reports_no_database_and_exit_128() {
    let store = scratch_store("unmanaged");

    let parent = store.parent().unwrap().to_path_buf();

    // Nothing there at all: the resolved sibling of a code repo that has

    // never been forge-managed.

    assert!(!forge_core::plan::is_managed(&store));

    // The trap `exists()` falls into: a directory sits at the store path

    // but holds no plan. Bootstrapping passes through this state, and so

    // does any stray directory a human or another tool left behind.

    std::fs::create_dir_all(&store).unwrap();

    assert!(
        store.exists(),
        "the fixture is only interesting if it exists"
    );

    assert!(
        !forge_core::plan::is_managed(&store),
        "an empty directory is not a plan — this is the exists() bug"
    );

    // A directory whose plan.yaml is itself a directory is not a plan

    // either: the check is "regular file", not "path present".

    std::fs::create_dir_all(store.join("plan.yaml")).unwrap();

    assert!(!forge_core::plan::is_managed(&store));

    std::fs::remove_dir_all(store.join("plan.yaml")).unwrap();

    // And a real store, written by a real save, is.

    let _ = std::fs::remove_dir_all(&store);

    Database::new().save(&store).unwrap();

    assert!(forge_core::plan::is_managed(&store));

    // The half of the contract that lives in the report: whichever way the

    // oracle answers, "no database" has to come out as 128 and never 1.

    let absent = TreeReport {
        trunk: "main".to_string(),

        branch: Some("main".to_string()),

        dirty: Vec::new(),

        not_applicable: Some(NotApplicable::NoDatabase),
    };

    assert_eq!(absent.exit_code(), 128);

    assert_eq!(absent.state(), "not-applicable");

    assert_eq!(
        absent.not_applicable.as_ref().unwrap().token(),
        "no-database"
    );

    // A managed repo with uncommitted work is the case 128 must not be

    // confused with — that one is a 1, and it is the one that blocks.

    let dirty = TreeReport {
        trunk: "main".to_string(),

        branch: Some("main".to_string()),

        dirty: vec![("src/lib.rs".to_string(), Vec::new())],

        not_applicable: None,
    };

    assert_eq!(dirty.exit_code(), 1);

    let _ = std::fs::remove_dir_all(&parent);
}

#[test]

fn neither_a_bare_directory_nor_a_plain_repo_looks_forge_managed() {
    let _guard = lock_cwd();

    let scratch = {
        sweep_dead_scratch_dirs_7bf88253();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-oracle-scratch-{}",
        std::process::id()
    ));

    let _ = std::fs::remove_dir_all(&scratch);

    std::fs::create_dir_all(&scratch).unwrap();

    let resolved = in_dir(&scratch, || resolve_db_path(&no_plan_path()));

    assert_eq!(
        resolved,
        std::fs::canonicalize(&scratch)
            .unwrap()
            .join(".forgectl.plan")
    );

    // Asked from here rather than from inside `scratch`: a resolved store

    // path names one directory, so every question about it has one answer

    // wherever it is asked. While the fallback was the bare name, this

    // oracle answered about whichever directory the caller happened to

    // stand in.

    assert!(
        !forge_core::plan::is_managed(&resolved),
        "a scratch directory is not forge-managed"
    );

    let repo = init_repo("forgectl-lib-oracle-repo");

    let resolved = in_dir(&repo, || resolve_db_path(&no_plan_path()));

    assert!(
        !forge_core::plan::is_managed(&resolved),
        "a git repo with no plan store is not forge-managed: {}",
        resolved.display()
    );

    let _ = std::fs::remove_dir_all(&scratch);

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn add_feature_with_no_store_bootstraps_it_and_commits_once() {
    let store = scratch_store("add-feature");

    let parent = store.parent().unwrap().to_path_buf();

    // Loading a store that is not there creates nothing.

    let mut db = Database::load(&store).unwrap();

    assert!(!store.exists());

    let dirty = execute_command(
        &mut db,
        Commands::AddFeature {
            id: "a".to_string(),

            problem: "p".to_string(),

            branch_name: "feature/a".to_string(),

            status: FeatureStatus::Proposed,

            acceptance_criteria: vec!["c".to_string()],

            test_plan: vec!["t".to_string()],

            agent_handoff: String::new(),

            kind: FeatureKind::Feature,

            risk: 5,

            touchpoints: Vec::new(),

            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    )
    .is_dirty();

    assert!(dirty, "add-feature must ask to be saved");

    db.save(&store).unwrap();

    assert!(forge_core::plan::is_managed(&store));

    assert!(store.join("features/a.yaml").is_file());

    // Two: the bootstrap's own empty initial commit, then this one.

    assert_eq!(plan_commit_count(&store), 2);

    let _ = std::fs::remove_dir_all(&parent);
}

#[test]

fn add_feature_refuses_an_id_that_is_not_a_file_name() {
    let mut db = Database::new();

    for hostile in ["../../pwned", "sub/nested", "..", ".hidden", "-flag"] {
        let dirty = execute_command(
            &mut db,
            Commands::AddFeature {
                id: hostile.to_string(),

                problem: "p".to_string(),

                branch_name: "feature/x".to_string(),

                status: FeatureStatus::Proposed,

                acceptance_criteria: vec!["c".to_string()],

                test_plan: vec!["t".to_string()],

                agent_handoff: String::new(),

                kind: FeatureKind::Feature,

                risk: 5,

                touchpoints: Vec::new(),

                test_surfaces: Vec::new(),
                removed_safety_flag: None,
            },
            None,
            0,
        )
        .is_dirty();

        assert!(!dirty, "'{hostile}' must not ask to be saved");

        assert!(
            db.features.is_empty(),
            "'{hostile}' was added to the database anyway"
        );
    }

    // And the ordinary kebab-case id every real feature uses still works.

    let dirty = execute_command(
        &mut db,
        Commands::AddFeature {
            id: "plan-file-format".to_string(),

            problem: "p".to_string(),

            branch_name: "feature/plan-file-format".to_string(),

            status: FeatureStatus::Proposed,

            acceptance_criteria: vec!["c".to_string()],

            test_plan: vec!["t".to_string()],

            agent_handoff: String::new(),

            kind: FeatureKind::Feature,

            risk: 5,

            touchpoints: Vec::new(),

            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    )
    .is_dirty();

    assert!(dirty);

    assert!(db.features.contains_key("plan-file-format"));
}

#[test]

fn add_group_refuses_an_id_that_is_not_a_file_name() {
    let mut db = Database::new();

    let dirty = execute_command(
        &mut db,
        Commands::AddGroup {
            id: "../../pwned".to_string(),

            name: "Escape".to_string(),

            goal: "g".to_string(),

            completion: "all".to_string(),

            n_of_m: None,
        },
        None,
        0,
    )
    .is_dirty();

    assert!(!dirty, "a hostile group id must not ask to be saved");

    assert!(db.groups.is_empty());
}

#[test]

fn status_makes_no_git_calls_against_the_plan_repo() {
    let store = scratch_store("status");

    let parent = store.parent().unwrap().to_path_buf();

    let mut seed = Database::new();

    seed.add_feature(make_feature("a"));

    seed.save(&store).unwrap();

    let before = forge_core::plan::git::spawn_count();

    let mut db = Database::load_with_config(&store, forge_core::config::Config::default()).unwrap();

    let dirty = execute_command(&mut db, Commands::StatusSummary, None, 0).is_dirty();

    assert!(!dirty, "a status summary must not ask to be saved");

    assert_eq!(
        forge_core::plan::git::spawn_count(),
        before,
        "loading a store and printing status spawned git against the plan repo"
    );

    let _ = std::fs::remove_dir_all(&parent);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7bf88253() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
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
