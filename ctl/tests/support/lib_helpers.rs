#![allow(dead_code, unused_imports)]

pub use forgectl::config::{Layer, ProjectConfig};
pub use forgectl::exit::{CommandOutcome, EXIT_NOT_APPLICABLE, EXIT_REFUSED};
pub use forgectl::*;
pub use std::path::{Path, PathBuf};

pub fn make_feature(id: &str) -> Feature {
    Feature {
        archived_at: None,
        id: id.to_string(),
        problem: format!("problem {}", id),
        branch_name: format!("feature/{}", id),
        status: FeatureStatus::Proposed,
        acceptance_criteria: vec!["crit 1".to_string()],
        checklist: Vec::new(),
        test_plan: vec!["test 1".to_string()],
        agent_handoff: "do stuff".to_string(),
        dependencies: Vec::new(),
        parallel_safe: false,
        parallel_group: None,
        kind: FeatureKind::Feature,
        risk: 5,
        expected_touchpoints: Vec::new(),
        test_surfaces: Vec::new(),
        branch_sha: None,
        merge_commit: None,
        draft: true,
        mergeable: false,
        branch_behind: false,
        adhoc: false,
        bumped_now: false,
        priority_rank: 0,
        barriers: Vec::new(),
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
        review_verdict: GateVerdict::None,
        review_head_sha: None,
        independent_review: None,
        spec_quality: None,
        ci_output: None,
        adopted_ci_evidence: None,
        superseded_merge_commits: Vec::new(),
    }
}

pub fn make_mergeable_feature(id: &str) -> Feature {
    let mut f = make_feature(id);
    f.status = FeatureStatus::Qa;
    f.branch_sha = Some("abc".to_string());
    f.draft = false;
    f.mergeable = true;
    f.branch_behind = false;
    f.ci_checks_green = true;
    f.ci_tests_executed = 10;
    f.ci_head_sha = Some("abc".to_string());
    f.review_verdict = GateVerdict::Pass;
    f.review_head_sha = Some("abc".to_string());
    f
}

pub fn make_group(id: &str) -> Group {
    Group {
        archived_at: None,
        id: id.to_string(),
        name: format!("Group {}", id),
        goal: format!("goal {}", id),
        children: Vec::new(),
        depends_on: Vec::new(),
        completion: CompletionRule::AllChildrenDone,
        parallelizable: true,
        serialization_reason: None,
        parallel_groups: Vec::new(),
        scout_feature_id: None,
        paths: Vec::new(),
    }
}

pub fn import_test_path(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-import-test-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(".forgectl.plan")
}

pub fn find_one_archived(store: &Path) -> PathBuf {
    let mut found = Vec::new();
    let mut stack = vec![store.join("archive")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path);
            }
        }
    }
    assert_eq!(
        found.len(),
        1,
        "expected exactly one archived file: {found:?}"
    );
    found.pop().unwrap()
}

pub fn db_in(repo: &Path) -> (Database, PathBuf) {
    let config = in_dir(repo, || {
        forge_core::config::resolve_from_process(&forge_core::config::Overrides::default())
            .expect("a repository with no configuration files resolves to the defaults")
    });
    let root = config
        .project_root
        .clone()
        .expect("a git working tree is a project root");
    let mut db = Database::new();
    db.set_config(config);
    (db, root)
}

static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
    CWD.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh")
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

pub fn per_process_root() -> PathBuf {
    {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!("forgectl-lib-tests-{}", std::process::id()))
}

pub fn init_repo(name: &str) -> PathBuf {
    let root = per_process_root().join(name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    sh(
        &root,
        "git init -qb main && git config user.email t@t.t && git config user.name t \
         && git config commit.gpgsign false",
    );
    sh(
        &root,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    root
}

pub fn in_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir).unwrap();
    let out = f();
    std::env::set_current_dir(previous).unwrap();
    out
}

pub fn in_clean_trunk<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let _guard = lock_cwd();
    let repo = init_repo(name);
    let out = in_dir(&repo, f);
    let _ = std::fs::remove_dir_all(&repo);
    out
}

pub fn no_plan_path() -> forge_core::config::Config {
    forge_core::config::Config::default()
}

pub fn plan_path_at(layer: forge_core::config::Layer, path: &str) -> forge_core::config::Config {
    forge_core::config::Config {
        plan_path: forge_core::config::Resolved {
            value: Some(PathBuf::from(path)),
            layer,
        },
        ..Default::default()
    }
}

pub fn plan_fixture() -> Database {
    let mut db = Database::new();
    db.add_feature(make_feature("base"));
    let mut dependent = make_feature("dependent");
    dependent.dependencies = vec!["base".to_string()];
    db.add_feature(dependent);
    let mut g = make_group("g1");
    g.children.push(GroupChild::Feature("base".to_string()));
    g.children
        .push(GroupChild::Feature("dependent".to_string()));
    db.add_group(g);
    db
}

pub fn repo_with_ready_feature(name: &str, id: &str) -> (PathBuf, Database) {
    let repo = init_repo(name);
    sh(&repo, &format!(
        "git checkout -qb feature/{id} && echo work > work.txt && git add -A && git commit -qm work && git checkout -q main"
    ));
    let real_sha = in_dir(&repo, || forge_git::git_head_sha(&format!("feature/{id}")))
        .expect("feature branch must have a resolvable tip");
    let mut f = make_mergeable_feature(id);
    f.branch_sha = Some(real_sha.clone());
    f.ci_head_sha = Some(real_sha.clone());
    f.review_head_sha = Some(real_sha);
    let mut db = Database::new();
    db.add_feature(f);
    (repo, db)
}

pub fn repo_with_named_trunk(name: &str, trunk: &str) -> (PathBuf, PathBuf) {
    let repo = init_repo(name);
    sh(&repo, &format!("git branch -m main {}", trunk));
    let origin = repo.parent().unwrap().join(format!("{}-origin.git", name));
    let _ = std::fs::remove_dir_all(&origin);
    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    (repo, origin)
}

pub fn db_with_configured_trunk(trunk: &str) -> Database {
    let mut db = Database::new();
    db.set_config(forge_core::config::Config {
        trunk: forge_core::config::Resolved {
            value: trunk.to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    });
    db
}

pub fn scratch_store(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-oracle-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("store.plan")
}

pub fn plan_commit_count(store: &Path) -> usize {
    let bare = forge_core::plan::bare_dir(store);
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&bare)
        .current_dir(&bare)
        .args(["log", "--oneline", "refs/heads/plan"])
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git log failed in {}: {}",
        bare.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).lines().count()
}

pub fn ci_log_fixture(name: &str) -> (PathBuf, PathBuf) {
    let state = {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!("forgectl-ci-cmd-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&state);
    let root = state.join("logs").join("ci");
    for (at, line) in [
        (1_787_408_130u64, "thread 'x' panicked at plan/mod.rs:412"),
        (1_787_494_530, "all good here"),
    ] {
        let log = forge_ci::log::RunLog::open(&root, "flaky", at).unwrap();
        log.output("stdout", at, line).unwrap();
    }
    (state, root)
}

pub fn footer_families() -> std::collections::BTreeMap<String, Capability> {
    let mut out = std::collections::BTreeMap::new();
    let mut family: Option<Capability> = None;
    for line in capability_footer_lines(&parse_caps(None).unwrap(), None) {
        match line.strip_prefix("  ") {
            Some(rest) if !rest.starts_with("  ") => {
                family = Capability::parse(rest.split(' ').next().unwrap_or(""));
            }
            _ => {
                let Some(cap) = family else { continue };
                for name in line.split(',') {
                    let name = name.trim();
                    if !name.is_empty() {
                        out.insert(name.to_string(), cap);
                    }
                }
            }
        }
    }
    out
}

pub fn footer_heading(lines: &[String], cap: Capability) -> String {
    lines
        .iter()
        .find(|l| l.starts_with(&format!("  {} ", cap.as_str())))
        .unwrap_or_else(|| panic!("the footer has no {} heading", cap.as_str()))
        .clone()
}

pub fn every_gated_command() -> Vec<Commands> {
    vec![
        Commands::AddDependency {
            feature: "a".into(),
            depends_on: "b".into(),
        },
        Commands::RemoveDependency {
            feature: "a".into(),
            depends_on: "b".into(),
        },
        Commands::SetParallelSafe {
            id: "a".into(),
            safe: true,
        },
        Commands::SetParallelGroup {
            id: "a".into(),
            group: None,
        },
        Commands::GroupRemoveFeature {
            group_id: "g".into(),
            feature_id: "a".into(),
        },
        Commands::GroupRemoveChild {
            parent_id: "g".into(),
            child_id: "h".into(),
        },
        Commands::SetGroupDepends {
            group_id: "g".into(),
            depends_on: "h".into(),
        },
        Commands::RemoveGroupDepends {
            group_id: "g".into(),
            depends_on: "h".into(),
        },
        Commands::SetGroupParallel {
            group_id: "g".into(),
            parallel: true,
        },
        Commands::SetGroupScoutFeature {
            group_id: "g".into(),
            feature_id: None,
        },
        Commands::AddParallelGroup {
            group_id: "g".into(),
            group_name: "p".into(),
            feature_ids: vec![],
        },
        Commands::RemoveParallelGroup {
            group_id: "g".into(),
            group_name: "p".into(),
        },
        Commands::Bump { id: "a".into() },
        Commands::BumpNow { id: "a".into() },
        Commands::ClearBumpNow { id: "a".into() },
        Commands::SetPriorityRank {
            id: "a".into(),
            rank: -1,
        },
        Commands::AddBarrier {
            id: "m".into(),
            name: "M".into(),
            from_group: None,
            prerequisite: vec!["a".into()],
        },
        Commands::SetFeatureBarrier {
            feature: "a".into(),
            barrier: "m".into(),
        },
        Commands::RemoveFeatureBarrier {
            feature: "a".into(),
            barrier: "m".into(),
        },
        Commands::Reopen { id: "a".into() },
        Commands::AdhocIntegrate {
            id: "a".into(),
            group: "g".into(),
        },
        Commands::RemoveFeature { id: "a".into() },
        Commands::AddFeature {
            id: "a".into(),
            problem: "p".into(),
            branch_name: "feature/a".into(),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec![],
            test_plan: vec![],
            agent_handoff: String::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            touchpoints: vec![],
            test_surfaces: vec![],
        },
        Commands::AddGroup {
            id: "g".into(),
            name: "G".into(),
            goal: "goal".into(),
            completion: "all".into(),
            n_of_m: None,
        },
        Commands::SetGroupName {
            id: "g".into(),
            name: "G2".into(),
        },
        Commands::SetGroupGoal {
            id: "g".into(),
            goal: "goal2".into(),
        },
        Commands::SetGroupCompletion {
            id: "g".into(),
            completion: "all".into(),
            n_of_m: None,
        },
        Commands::SetGroupPaths {
            group_id: "g".into(),
            paths: vec!["src/**".into()],
        },
        Commands::GroupAddFeature {
            group_id: "g".into(),
            feature_id: "a".into(),
        },
        Commands::GroupAddChild {
            parent_id: "g".into(),
            child_id: "h".into(),
        },
        Commands::AdhocStart {
            id: "a".into(),
            branch: "feature/a".into(),
        },
        Commands::Capture {
            id: "a".into(),
            message: None,
            push: false,
            dry_run: true,
            pathspecs: vec![],
        },
        Commands::SetGroupSerializationReason {
            group_id: "g".into(),
            reason: Some("why".into()),
        },
        Commands::SetCriteria {
            id: "a".into(),
            criteria: vec!["c".into()],
        },
        Commands::SetTestPlan {
            id: "a".into(),
            steps: vec!["t".into()],
        },
        Commands::SetHandoff {
            id: "a".into(),
            handoff: "h".into(),
        },
        Commands::SetProblem {
            id: "a".into(),
            problem: "p".into(),
        },
        Commands::SetKind {
            id: "a".into(),
            kind: FeatureKind::Feature,
        },
        Commands::SetRisk {
            id: "a".into(),
            risk: 3,
        },
        Commands::SetSpecQuality {
            id: "a".into(),
            quality: Some("full".into()),
        },
        Commands::SetTouchpoints {
            id: "a".into(),
            touchpoints: vec!["src/lib.rs".into()],
        },
        Commands::SetTestSurfaces {
            id: "a".into(),
            surfaces: vec!["unit".into()],
        },
        Commands::AddChecklistGroup {
            feature_id: "a".into(),
            group_id: "g".into(),
            title: "Ship checklist".into(),
            ordering: ChecklistOrdering::Unordered,
        },
        Commands::AddChecklistItem {
            feature_id: "a".into(),
            group_id: "g".into(),
            item_id: "i".into(),
            text: "do the thing".into(),
        },
        Commands::SetCi {
            id: "a".into(),
            green: Some(true),
            collected: None,
            executed: None,
        },
        Commands::SetReview {
            id: "a".into(),
            verdict: GateVerdict::Pass,
            verdict_file: None,
            sha: None,
        },
        Commands::MergeFeature {
            id: "a".into(),
            no_push: false,
        },
        Commands::AdoptMerged {
            id: "a".into(),
            commit: "c28b560".into(),
            ci_exit: None,
            replace: None,
        },
        Commands::ReleaseTag {
            group: "web".into(),
            tag_version: "1.0.0".into(),
            sha: None,
        },
        Commands::SetDefaultBranch {
            branch: "trunkish".into(),
        },
        Commands::Import {
            path: Some(PathBuf::from("backup.json")),
            force: true,
        },
    ]
}

// --- `flowd-gate-authority`: a real, in-process flowd for gate-family tests ---
//
// `execute_command`'s `MergeFeature` arm (and `send_gate` for the other four
// gate-family commands) now talks to flowd over its real unix-socket
// protocol — there is no local capability check left for these tests to
// bypass. This section is the one place that mechanism lives for every test
// in this crate's `tests/` directory that needs a gate-family command to
// actually be granted.

/// The real uid this test process presents over `SO_PEERCRED` when it
/// connects to flowd — `libc::getuid()`, not the on-disk owner of any
/// path. Those coincide on an ordinary dev machine but diverge inside
/// this repo's own containerized CI gate, which runs test code as root
/// while the bind-mounted worktree keeps its original host-side owner.
pub fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// A real, in-process flowd whose `policy.yaml` grants `commands` (project
/// `"*"`, features `["*"]`) to this test process's own uid, and whose
/// `push:` config is `push` (`None` means this node cannot perform a real
/// `merge-feature` push at all — flowd refuses naming that, which is itself
/// a scenario worth testing). Returns the socket path.
pub fn start_scratch_flowd_granting(
    commands: &[&str],
    push: Option<forge_flowd::config::PushConfig>,
) -> (PathBuf, PathBuf) {
    let dir = {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    start_scratch_flowd_in(&dir, commands, push)
}

/// [`start_scratch_flowd_granting`] in a directory the caller chose, so the
/// socket path (`<dir>/flowd.sock`) is known before the daemon exists.
pub fn start_scratch_flowd_in(
    dir: &Path,
    commands: &[&str],
    push: Option<forge_flowd::config::PushConfig>,
) -> (PathBuf, PathBuf) {
    let dir = dir.to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("flowd.sock");
    let log_root = dir.join("log");
    let listener = forge_flowd::server::bind(&socket_path).unwrap();
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: log_root.clone(),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let gate_ctx = forge_flowd::gate::GateContext {
        policy: vec![forge_flowd::policy::PolicyEntry {
            uid: own_uid(),
            project: "*".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        push,
        repos_root: dir.join("repos"),
        ..forge_flowd::gate::GateContext::default()
    };
    let socket_path_for_serve = socket_path.clone();
    std::thread::spawn(move || {
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            forge_flowd::server::NodeGrants::default,
            move || gate_ctx.clone(),
        );
    });
    (socket_path, log_root)
}

/// A socket path nothing is listening on — for a test proving the
/// "flowd unreachable" refusal specifically, with no server ever started.
pub fn unreachable_flowd_socket() -> PathBuf {
    {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-flowd-unreachable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

/// A scratch `XDG_CONFIG_HOME` whose `forgectl/config.yaml` points at
/// `socket` — for a spawned `forgectl` subprocess (as opposed to
/// [`set_flowd_socket`], for a `Database` this process holds directly).
pub fn xdg_config_home_for(socket: &Path) -> PathBuf {
    let xdg = {
        sweep_dead_scratch_dirs_b72f05f2();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-lib-xdg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let config_dir = xdg.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    xdg
}

/// Point `db`'s configuration at `socket`, and give it a stable `project`
/// name (`gate_project_name`'s source, `<name>.plan`'s stem) — needed
/// because `Database::new()`'s default `Config` has no `store_path` at all,
/// which would otherwise make every gate request's `project` field empty.
pub fn set_flowd_socket(db: &mut Database, socket: &Path, project: &str) {
    let mut config = db.config().clone();
    config.flowd_socket = forge_core::config::Resolved {
        value: socket.to_path_buf(),
        layer: forge_core::config::Layer::Global,
    };
    config.store_path = Some(PathBuf::from(format!("{project}.plan")));
    db.set_config(config);
}

/// Append one passing run-ledger line to `log_root`'s `runs.jsonl` —
/// `merge-feature`'s own precondition (`docs/technical/daemon.md` §7.1):
/// flowd requires a run-ledger match for `(project, head_sha,
/// workflow_hash)` before it will perform a real push. Tests that exercise
/// `merge-feature`'s push path (not `--no-push`, which needs no ledger line)
/// call this to simulate "CI already ran under flowd and passed."
pub fn seed_passing_run(log_root: &Path, project: &str, sha: &str, workflow_hash: &str) {
    forge_flowd::ledger::append(
        log_root,
        &forge_flowd::ledger::RunLedgerLine {
            ts: forge_flowd::ledger::now_ts(),
            run_id: format!("test-run-{}", std::process::id()),
            uid: own_uid(),
            project: project.to_string(),
            sha: sha.to_string(),
            workflow_hash: workflow_hash.to_string(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: forge_flowd::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        },
    )
    .unwrap();
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_b72f05f2() {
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
