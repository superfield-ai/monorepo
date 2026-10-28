// `path-scoped-ci`: the gate's half, run against real git (no Docker needed).
// `include!`d into the same `mod tests` as `sync.rs`, sharing its helpers.

const SCOPED_MANIFEST: &str = "ci:\\n  command: test-all\\n  groups:\\n    - group: core\\n      command: test-core\\n    - group: web\\n      command: test-web\\n";

fn scoped_db(name: &str, manifest: &str) -> (Database, PathBuf, PathBuf) {
    let repo = repo_with_worktree(name);
    sh(
        &repo,
        &format!(
            "printf '{}' > .forgectl.yaml && git add -A && git commit -qm manifest",
            manifest
        ),
    );
    let wt = repo.join("../wt-x");
    sh(
        &wt,
        "mkdir -p crates/core && echo 1 > crates/core/a.rs && git add -A && git commit -qm change",
    );
    let sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let store = repo.join("../proj.plan");
    let mut db = Database::new();
    let mut f = feature("x", "feature/x");
    f.branch_sha = Some(sha);
    db.add_feature(f);
    db.add_group_simple("core", "core");
    db.add_group_simple("web", "web");
    db.get_group_mut("core").unwrap().paths = vec!["crates/core".to_string()];
    {
        let web = db.get_group_mut("web").unwrap();
        web.paths = vec!["web".to_string()];
        web.depends_on = vec!["core".to_string()];
    }
    db.set_config(forge_core::config::Config {
        sandbox_image: forge_core::config::Resolved {
            value: TEST_CI_IMAGE.to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ci_command: forge_core::config::Resolved {
            value: "touch ran-default".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        flowd_socket: forge_core::config::Resolved {
            value: test_flowd_no_grants(),
            layer: forge_core::config::Layer::Global,
        },
        store_path: Some(store.clone()),
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db.save(&store).expect("bootstrap store");
    (db, repo, store)
}

fn record_selection(db: &Database, store: &Path, selection: Vec<forge_core::ci_queue::CiSelection>) {
    let sha = db.features["x"].branch_sha.clone().unwrap();
    let record = forge_core::plan::results::StepResultFile {
        format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
        sha,
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
        step: "ci".to_string(),
        conclusion: forge_core::StepConclusion::Success,
        tests_collected: 0,
        tests_executed: 0,
        tests_skipped: 0,
        recorded_at: 1,
        receipt: None,
        selection,
        profile: None,
        job_evidence: None,
        sandbox: None,
        prefetch: None,
        package_selection: None,
        trace_id: None,
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: Vec::new(),
        infrastructure_class: None,
        attempts: Vec::new(),
    };
    forge_core::plan::results::write_step_result(store, &record).expect("write result");
}

fn sel(group: &str, command: &str) -> forge_core::ci_queue::CiSelection {
    forge_core::ci_queue::CiSelection {
        group: Some(group.to_string()),
        command: command.to_string(),
        reason: "test".to_string(),
    }
}

/// Runs the gate from inside `repo` and puts the working directory back on drop, panic or not.
///
/// The gate asks `git worktree list` for the feature's worktree before it falls back to the
/// configured project root, and that list belongs to whichever repository the process is
/// standing in. Standing in the fixture's own repository makes the answer the fixture's, so a
/// working directory another test left behind cannot change it (`ctl-lane-coverage`: these two
/// gate tests were skipped in the CI lane for an `Invalid symmetric difference expression`).
struct StandIn(PathBuf);

impl StandIn {
    fn in_repo(repo: &Path) -> Self {
        let previous = std::env::current_dir().unwrap_or_else(|_| repo.to_path_buf());
        std::env::set_current_dir(repo).unwrap();
        StandIn(previous)
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[test]
fn gate_rejects_a_scoped_result_that_omits_a_dependent() {
    let _guard = lock_cwd();
    let (db, repo, store) = scoped_db("forge-workflow-scope-omit", SCOPED_MANIFEST);
    let _stand_in = StandIn::in_repo(&repo);
    // crates/core changed, so web (which depends on core) must have run.
    record_selection(&db, &store, vec![sel("core", "test-core")]);
    let err = verify_recorded_selection(&db, "x").unwrap_err();
    assert!(err.contains("omits test-web"), "{err}");
}

#[test]
fn gate_accepts_the_selection_the_pinned_manifest_makes() {
    let _guard = lock_cwd();
    let (db, repo, store) = scoped_db("forge-workflow-scope-accept", SCOPED_MANIFEST);
    let _stand_in = StandIn::in_repo(&repo);
    record_selection(
        &db,
        &store,
        vec![sel("core", "test-core"), sel("web", "test-web")],
    );
    verify_recorded_selection(&db, "x").expect("matching selection is accepted");
}

#[test]
fn gate_rejects_a_missing_record_when_the_manifest_is_scoped() {
    let _guard = lock_cwd();
    let (db, _repo, _store) = scoped_db("forge-workflow-scope-missing", SCOPED_MANIFEST);
    assert!(verify_recorded_selection(&db, "x").is_err());
}

#[test]
fn the_candidates_own_manifest_cannot_shrink_the_selection() {
    let _guard = lock_cwd();
    let (db, repo, store) = scoped_db("forge-workflow-scope-pinned", SCOPED_MANIFEST);
    // The candidate rewrites its own .forgectl.yaml to a single command.
    sh(
        &repo.join("../wt-x"),
        "printf 'ci:\\n  command: true\\n' > .forgectl.yaml && git add -A && git commit -qm weaken",
    );
    let sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo.join("../wt-x"))
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let mut db = db;
    db.features.get_mut("x").unwrap().branch_sha = Some(sha);
    record_selection(
        &db,
        &store,
        vec![forge_core::ci_queue::CiSelection {
            group: None,
            command: "true".to_string(),
            reason: "candidate".to_string(),
        }],
    );
    assert!(verify_recorded_selection(&db, "x").is_err());
}

#[test]
fn an_unscoped_manifest_is_not_gated() {
    let _guard = lock_cwd();
    let (db, _repo, _store) =
        scoped_db("forge-workflow-scope-off", "ci:\\n  command: test-all\\n");
    verify_recorded_selection(&db, "x").expect("no groups pinned means no selection to check");
}

/// End to end: a diff under `crates/core` runs the core command and, through
/// the declared dependency, the web command. It does not run the default.
/// The record names each command and why, and the gate accepts it.
#[test]
fn run_ci_runs_the_touched_group_and_its_dependent_and_records_why() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let manifest = "ci:\\n  command: touch ran-default\\n  groups:\\n    - group: core\\n      command: touch ran-core\\n    - group: web\\n      command: touch ran-web\\n";
    let (mut db, repo, store) = scoped_db("forge-workflow-scope-e2e", manifest);
    let wt = repo.join("../wt-x");
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();
    let msg = run_ci(&mut db, "x");
    std::env::set_current_dir(&previous).unwrap();
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS"), "{msg}");
    assert!(msg.contains("depends on core"), "{msg}");
    assert!(wt.join("ran-core").exists());
    assert!(wt.join("ran-web").exists());
    assert!(!wt.join("ran-default").exists());
    verify_recorded_selection(&db, "x").expect("recorded selection matches");
    let sha = db.features["x"].branch_sha.clone().unwrap();
    let key = forge_core::plan::results::ResultKey {
        sha,
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
    };
    let record = forge_core::plan::results::read_step_result(&store, &key, "ci").unwrap();
    let commands: Vec<&str> = record.selection.iter().map(|s| s.command.as_str()).collect();
    assert_eq!(commands, ["touch ran-core", "touch ran-web"]);
    assert!(record.selection.iter().all(|s| !s.reason.is_empty()));
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// A diff no group owns runs the default command alone.
#[test]
fn run_ci_runs_the_default_when_the_diff_touches_no_group() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let manifest = "ci:\\n  command: touch ran-default\\n  groups:\\n    - group: core\\n      command: touch ran-core\\n";
    let (mut db, repo, _store) = scoped_db("forge-workflow-scope-default", manifest);
    let wt = repo.join("../wt-x");
    sh(
        &wt,
        "git rm -qr crates && echo hi > NOTES.md && git add -A && git commit -qm unowned",
    );
    let sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    db.features.get_mut("x").unwrap().branch_sha = Some(sha);
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();
    let msg = run_ci(&mut db, "x");
    std::env::set_current_dir(&previous).unwrap();
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS"), "{msg}");
    assert!(wt.join("ran-default").exists());
    assert!(!wt.join("ran-core").exists());
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

// --- `ci-docs-only-profile`: a lighter command when the whole diff is docs ---

// Written with `std::fs::write`, not through `printf '...'`: the commands
// carry single quotes of their own.
const PROFILED_MANIFEST: &str = "ci:\n  command: touch ran-full && printf '{\"collected\":9,\"executed\":9}' > \"$FORGECTL_CI_REPORT\"\n  profiles:\n    - name: docs\n      when_only: [\"docs/**\"]\n      command: touch ran-docs && printf '{\"collected\":3,\"executed\":3}' > \"$FORGECTL_CI_REPORT\"\n";

/// A repository whose trunk carries [`PROFILED_MANIFEST`] and whose feature
/// branch changes exactly `files` (created as one-line text files); no group
/// commands, so the profile path is the one in play.
fn profiled_db(name: &str, files: &[&str]) -> (Database, PathBuf, PathBuf) {
    let repo = repo_with_worktree(name);
    std::fs::write(repo.join(".forgectl.yaml"), PROFILED_MANIFEST).unwrap();
    sh(&repo, "git add -A && git commit -qm manifest");
    let wt = repo.join("../wt-x");
    let mut script = String::from("true");
    for file in files {
        script.push_str(&format!(" && mkdir -p $(dirname {file}) && echo text > {file}"));
    }
    script.push_str(" && git add -A && git commit -qm change");
    sh(&wt, &script);
    let sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&wt)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let store = repo.join("../proj.plan");
    let mut db = Database::new();
    let mut f = feature("x", "feature/x");
    f.branch_sha = Some(sha);
    db.add_feature(f);
    db.set_config(forge_core::config::Config {
        sandbox_image: forge_core::config::Resolved {
            value: TEST_CI_IMAGE.to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ci_command: forge_core::config::Resolved {
            // The full command as the manifest states it: the sync path reads it
            // from the resolved config, the profiles from trunk's file.
            value: "touch ran-full && printf '{\"collected\":9,\"executed\":9}' > \"$FORGECTL_CI_REPORT\""
                .to_string(),
            layer: forge_core::config::Layer::Project,
        },
        flowd_socket: forge_core::config::Resolved {
            value: test_flowd_no_grants(),
            layer: forge_core::config::Layer::Global,
        },
        store_path: Some(store.clone()),
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db.save(&store).expect("bootstrap store");
    (db, repo, store)
}

fn recorded_ci(db: &Database, store: &Path) -> forge_core::plan::results::StepResultFile {
    let key = forge_core::plan::results::ResultKey {
        sha: db.features["x"].branch_sha.clone().unwrap(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
    };
    forge_core::plan::results::read_step_result(store, &key, "ci").expect("a recorded CI result")
}

#[test]
fn a_docs_only_branch_runs_the_docs_profile_and_records_it_with_its_own_test_count() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let (mut db, repo, store) =
        profiled_db("forge-workflow-profile-docs", &["docs/a.md", "docs/deep/b.md"]);
    let wt = repo.join("../wt-x");
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();
    let msg = run_ci(&mut db, "x");
    std::env::set_current_dir(&previous).unwrap();
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS"), "{msg}");
    assert!(msg.contains("profile=docs"), "{msg}");
    assert!(wt.join("ran-docs").exists(), "the light command ran");
    assert!(!wt.join("ran-full").exists(), "the full command did not");
    let record = recorded_ci(&db, &store);
    assert_eq!(record.profile.as_deref(), Some("docs"));
    // `flowd-ci-sandbox-without-docker`: the recorded run names its tier.
    let tier = record.sandbox.clone().expect("a confined run records its backend");
    assert_eq!(tier.backend, "docker");
    assert!(recorded_ci_sandbox_label(&db, "x").starts_with("sandbox=docker uid="));
    assert_eq!(record.tests_executed, 3, "the light profile reports its own count");
    assert_eq!(db.features["x"].ci_tests_executed, 3);
    assert_eq!(recorded_ci_profile(&db, "x").as_deref(), Some("docs"));
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn a_branch_touching_docs_and_anything_else_runs_the_full_command() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let (mut db, repo, store) =
        profiled_db("forge-workflow-profile-mixed", &["docs/a.md", "src/lib.rs"]);
    let wt = repo.join("../wt-x");
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();
    let msg = run_ci(&mut db, "x");
    std::env::set_current_dir(&previous).unwrap();
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS"), "{msg}");
    assert!(!msg.contains("profile="), "{msg}");
    assert!(wt.join("ran-full").exists());
    assert!(!wt.join("ran-docs").exists());
    let record = recorded_ci(&db, &store);
    assert_eq!(record.profile, None);
    assert_eq!(record.tests_executed, 9);
    assert_eq!(recorded_ci_profile(&db, "x"), None);
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// `flowd-ci-sandbox-without-docker`: `show-feature`'s CI line names the
/// backend and job uid/gid of the recorded run, and says so when no record
/// names one.
#[test]
fn the_recorded_sandbox_label_names_the_backend_and_the_job_uid() {
    let (db, repo, store) = profiled_db("forge-workflow-sandbox-label", &["src/a.rs"]);
    assert_eq!(recorded_ci_sandbox_label(&db, "x"), "sandbox=unrecorded");
    let write = |sandbox| {
        let record = forge_core::plan::results::StepResultFile {
            format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
            sha: db.features["x"].branch_sha.clone().unwrap(),
            workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: db.config().ci_cost_workflow_hash(),
            image: db.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: forge_core::StepConclusion::Success,
            tests_collected: 1,
            tests_executed: 1,
        tests_skipped: 0,
            recorded_at: 1,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: None,
            sandbox,
            prefetch: None,
            package_selection: None,
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        };
        forge_core::plan::results::write_step_result(&store, &record).unwrap();
    };
    write(Some(forge_core::ci_backend::SandboxRecord {
        backend: "docker".to_string(),
        uid: 1003,
        gid: 1004,
    }));
    assert_eq!(
        recorded_ci_sandbox_label(&db, "x"),
        "sandbox=docker uid=1003 gid=1004"
    );
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}
