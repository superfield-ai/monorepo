    use super::*;
    use forge_core::{Feature, FeatureKind, FeatureStatus, GateVerdict};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// For every `CapabilityGrant::Network` in `capability_grants`, a
    /// matching `NetworkGrant` at the same step scope — see
    /// `crates/ci/src/test_flowd.rs`'s identical helper one layer down for
    /// why: `flowd-network-egress` made a bare `network` capability grant
    /// insufficient on its own, and every real-network test in this file
    /// predates that feature and already expects a granted step to reach
    /// the real network. `proxy: ""` deliberately — see that same helper's
    /// doc comment: an empty `HTTP_PROXY`/`HTTPS_PROXY` is treated as "no
    /// proxy" by every proxy-aware tool this repository's tests exercise,
    /// where a plausible-but-unreachable placeholder address is not (it
    /// broke a `dockerd` registry pull the first time this used one).
    fn network_grants_mirroring(
        capability_grants: &[forge_flowd::capability::CapabilityGrant],
    ) -> Vec<forge_flowd::network::NetworkGrant> {
        capability_grants
            .iter()
            .filter(|g| {
                matches!(g.capability, forge_flowd::capability::ContainerCapability::Network)
            })
            .map(|g| forge_flowd::network::NetworkGrant {
                step: g.step.clone(),
                // `Some("")`, not `None` — `NetworkGrant::proxy` is now
                // optional (`flowd-network-egress-self-provisioned`), where
                // `None` means "use flowd's own self-provisioned proxy", a
                // real listener this fixture never starts. `Some(String::new())`
                // preserves this helper's own pre-existing trick byte for
                // byte (see its own doc comment above).
                proxy: Some(String::new()),
                allow: vec![],
            })
            .collect()
    }

    /// A real, in-process flowd on a scratch socket, for this file's own
    /// capability/cache end-to-end tests — see `crates/ci/src/test_flowd.rs`
    /// for the identical pattern one layer down. `egress_network: "bridge"`
    /// for the same reason that fixture uses it: these tests want a granted
    /// step to reach the real internet, not an operator-provisioned
    /// egress-only network this test host was never asked to create.
    fn test_flowd(grants: Vec<forge_flowd::capability::CapabilityGrant>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-workflow-test-flowd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket_path = dir.join("flowd.sock");
        let listener = forge_flowd::server::bind(&socket_path).unwrap();
        let roots = forge_flowd::server::ServerRoots {
            run_root: dir.join("run"),
            cache_root: dir.join("cache"),
            log_root: dir.join("log"),
            default_proxy: None,
        };
        let socket_path_for_serve = socket_path.clone();
        let network_grants = network_grants_mirroring(&grants);
        let node_grants = forge_flowd::server::NodeGrants {
            capability_grants: grants,
            network_grants,
            egress_network: "bridge".to_string(),
            secret_grants: Vec::new(),
        };
        std::thread::spawn(move || {
            // `Duration::ZERO` disables `flowd-lazy-spawn`'s idle self-exit
            // (`crate::server::serve`'s own doc comment) — this test double
            // must keep serving for the whole test binary's lifetime.
            forge_flowd::server::serve(
                listener,
                &socket_path_for_serve,
                std::time::Duration::ZERO,
                &roots,
                move || node_grants.clone(),
                forge_flowd::gate::GateContext::default,
            );
        });
        socket_path
    }

    fn test_flowd_no_grants() -> PathBuf {
        test_flowd(Vec::new())
    }

    /// These tests drive git through the *process* working directory, which is
    /// global state, so they must not run concurrently with each other.
    static CWD: Mutex<()> = Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        // A panicking test poisons the lock; the guarded state is just cwd, so
        // recovering is correct here rather than cascading failures.
        CWD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn skip_without_docker() -> bool {
        if forge_sandbox::docker_available() {
            return false;
        }
        eprintln!("skipping: no docker on this host");
        true
    }

    fn sh(dir: &Path, script: &str) {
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

    fn feature(id: &str, branch: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: branch.to_string(),
            status: FeatureStatus::Specced,
            acceptance_criteria: Vec::new(),
            checklist: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    /// `feature`, plus every field `check_merge_ready` checks that `run_ci`
    /// does not touch — so a test exercising the CI-derived reasons
    /// (`ci-report-missing`, `tests-did-not-execute`) does not also trip over
    /// `draft`, `acceptance-criteria-empty`, `review-fail` or a `branch_sha`/
    /// `review_head_sha` mismatch. `branch_sha` is a fictitious value rather
    /// than one read out of git: `run_ci` only ever copies it into
    /// `ci_head_sha`, never validates it, and the point here is a feature
    /// that would be merge-ready but for whatever the test's `ci_command`
    /// reports.
    fn merge_ready_feature(id: &str, branch: &str) -> Feature {
        let mut f = feature(id, branch);
        f.acceptance_criteria = vec!["it works".to_string()];
        f.branch_sha = Some("deadbeef".to_string());
        f.draft = false;
        f.mergeable = true;
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("deadbeef".to_string());
        f
    }

    /// Configure the CI command the way a committed `.forgectl.yaml` does.
    ///
    /// Since the configuration split, `run_ci` reads
    /// `Database::effective_ci_command`, and the project file is the layer
    /// that answers it in every real repository — so that is the layer these
    /// tests set. `Database::ci_command` is still consulted underneath, but it
    /// is the deprecated copy nothing writes any more, and a test that went on
    /// setting it would be exercising the path being retired.
    /// This host is documented to have Docker (`ci-runs-unconfined`'s test
    /// plan asks for real integration tests, not stubs), and `alpine:3` is
    /// small and already local wherever this suite has run before — so every
    /// `run_ci` test below runs a real, confined container rather than a
    /// mocked one.
    const TEST_CI_IMAGE: &str = "alpine:3";

    /// Every caller runs confined (`sandbox_image` above), so this needs
    /// somewhere real to send the run_step request — a scratch flowd with no
    /// grants at all, exactly what an operator who has configured nothing
    /// gets.
    fn set_ci_command(db: &mut Database, command: &str) {
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: command.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
    }

    /// [`set_ci_command`], but with an explicit `image` (e.g. a `dockerfile:`
    /// spec) in place of the plain [`TEST_CI_IMAGE`] reference — for tests
    /// that need `run_ci` to actually build a Dockerfile rather than pull an
    /// already-built one. `flowd-switch-run-executor` routes the confined
    /// `ci.command` run itself through flowd (`RunExecutor::run_full_env_with_grants`),
    /// so this also points `flowd_socket` at a real, no-grants, in-process
    /// flowd (see [`test_flowd_no_grants`]) — a `dockerfile:` image build
    /// still happens locally (`forge_sandbox::resolve_image_in`, unaffected
    /// by that switch), but the run itself now needs something listening on
    /// the other end.
    fn set_ci_command_with_image(db: &mut Database, command: &str, image: &str) {
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: command.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: image.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
    }

    /// [`set_ci_command`], plus the two-file split `ci-command-network-grant`
    /// adds: `capabilities` is the project layer's `ci.capabilities` (what
    /// the desugared `ci.command` step requests) and `flowd_socket` names a
    /// real flowd (see [`test_flowd`]) holding this node's own
    /// `capability_grants` — the operator's node-local grant, moved off
    /// forgectl's own config entirely by `flowd-switch-run-executor`
    /// (`docs/technical/daemon.md` §10). `Config` is the already-resolved
    /// view `run_ci` reads regardless of which layer a value came from, so a
    /// test can set both at once here.
    fn set_ci_command_with_capabilities(
        db: &mut Database,
        command: &str,
        capabilities: &[&str],
        flowd_socket: &Path,
    ) {
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: command.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_capabilities: forge_core::config::Resolved {
                value: capabilities.iter().map(|c| c.to_string()).collect(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: flowd_socket.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
    }

    /// [`set_ci_command_with_capabilities`], plus `ci.cache` — the desugared
    /// `ci.command` step's own persistent-cache declaration (`CiSection::cache`).
    /// `cache_root` is not set here: `run_ci` always derives it as
    /// `<node_root>/cache`, and `node_root` is anchored on `state_dir`, which
    /// every caller of this helper leaves at its relative default —
    /// `.forgectl.state` under whatever the process's cwd is when `run_ci`
    /// runs, which is `repo` for every test in this file. Two `run_ci` calls
    /// made without changing directory in between therefore share one cache
    /// root, which is exactly the "populate, then read back" shape the cache
    /// tests below need.
    fn set_ci_command_with_cache(
        db: &mut Database,
        command: &str,
        capabilities: &[&str],
        flowd_socket: &Path,
        cache: Vec<forge_core::CacheMount>,
    ) {
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: command.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_capabilities: forge_core::config::Resolved {
                value: capabilities.iter().map(|c| c.to_string()).collect(),
                layer: forge_core::config::Layer::Project,
            },
            ci_cache: forge_core::config::Resolved {
                value: cache,
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: flowd_socket.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
    }

    /// Build a repo on `main` plus a worktree holding `feature/x`, and return
    /// the repo root. The caller must run from inside it.
    ///
    /// The process id is part of the name because the first thing this does is
    /// delete the directory: two test binaries running at once would otherwise
    /// remove each other's fixture mid-test, which is the documented cause of
    /// the intermittent `plan::tests` failures.
    fn repo_with_worktree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(
            &repo,
            "echo ok > marker.txt && git add -A && git commit -qm init",
        );
        sh(&repo, "git worktree add -q ../wt-x -b feature/x main");
        repo
    }

    /// Regression: git refuses to check out a branch already held by a worktree.
    /// `run_ci` used to `git checkout` the branch in the main repo, so CI never
    /// ran for exactly the features being actively worked on — and
    /// `sync_all_feature` swallowed the error, leaving no trace.
    #[test]
    fn ci_runs_inside_the_worktree_holding_the_branch() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-worktree-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // Passes only in the worktree: the file exists solely on feature/x.
        sh(
            &repo.join("../wt-x"),
            "echo hi > only-in-worktree.txt && git add -A && git commit -qm wt",
        );
        set_ci_command(&mut db, "test -f only-in-worktree.txt");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            msg.contains("ci=PASS"),
            "CI should have run in the worktree, got: {}",
            msg
        );
        assert!(
            msg.contains("in="),
            "should report where it ran, got: {}",
            msg
        );
        assert!(db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression for `run-ci-dockerfile-cwd-resolution`: `run_ci` used to
    /// resolve a `dockerfile:` image spec via `forge_sandbox::resolve_image`
    /// *before* branching on where the feature's branch actually lives, so
    /// the Dockerfile was read relative to the *calling process's* CWD —
    /// commonly the main checkout, the documented, normal place to invoke
    /// `run-ci` from — rather than the feature's own worktree, even though
    /// `ci_command` itself correctly runs inside that worktree. A feature
    /// that edits `ci/Dockerfile` on its own branch therefore got silently
    /// built from whatever `ci/Dockerfile` main happened to have, not its
    /// own — exactly the false-positive `sandbox-docker-in-docker` hit.
    ///
    /// main and `feature/x` each carry a *different* `ci/Dockerfile` at the
    /// same path — main's builds a plain image, feature/x's additionally
    /// bakes `/feature-marker.txt` into it — and `ci_command` checks for
    /// that marker. `run_ci` is invoked with the process CWD set to `repo`
    /// (main), never `../wt-x`, so this fails against the pre-fix code
    /// (image built from main's Dockerfile, no marker, `ci=FAIL`) and
    /// passes against the fix (image built from feature/x's Dockerfile via
    /// the worktree, marker present, `ci=PASS`) — proving image resolution
    /// and command execution agree on which directory's content they use.
    #[test]
    fn run_ci_builds_the_dockerfile_from_the_feature_worktree_not_the_caller_cwd() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-dockerfile-cwd-test");
        let previous = std::env::current_dir().unwrap();

        // main's ci/Dockerfile: builds, but never bakes the marker in.
        sh(
            &repo,
            "mkdir -p ci && printf 'FROM alpine:3\\n' > ci/Dockerfile && \
             git add -A && git commit -qm 'main dockerfile'",
        );
        // feature/x's ci/Dockerfile, committed only in the worktree: same
        // path, different content — the marker `ci_command` looks for.
        sh(
            &repo.join("../wt-x"),
            "mkdir -p ci && printf 'FROM alpine:3\\nRUN touch /feature-marker.txt\\n' \
             > ci/Dockerfile && git add -A && git commit -qm 'feature dockerfile'",
        );

        std::env::set_current_dir(&repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command_with_image(&mut db, "test -f /feature-marker.txt", "dockerfile:ci/Dockerfile");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            msg.contains("ci=PASS"),
            "CI should have built the image from feature/x's own worktree \
             Dockerfile (which bakes in /feature-marker.txt), not main's — got: {}",
            msg
        );
        assert!(db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The whole reason `run-ci-command-not-worktree-scoped` exists: `run_ci`
    /// used to read `ci.command` only from `Database::effective_ci_command`
    /// — this process's own resolved config, commonly the *coordinator's*
    /// main checkout — never from the target feature's own worktree, even
    /// though `ci_command` itself already runs *inside* that worktree. A
    /// feature that changed its own `.forgectl.yaml` `ci.command` (as
    /// `eng-plan-tests` did) therefore had that change silently ignored by
    /// `run-ci`/`sync-all` invoked from anywhere else — exactly the gap that
    /// let a broken CI image go unnoticed until a feature invoked correctly
    /// from its own worktree hit it directly.
    ///
    /// `feature/x`'s own `.forgectl.yaml`, committed only in its worktree,
    /// sets a *different* `ci.command` than the caller's own resolved
    /// config below — one that touches a marker file the caller's command
    /// does not, so the two are observably distinguishable from the run's
    /// side effects rather than from prose. Pre-fix this fails (the
    /// caller's command runs, `ran-worktree-command.marker` never appears);
    /// post-fix the worktree's own command runs instead.
    #[test]
    fn run_ci_reads_ci_command_from_the_feature_worktree_not_the_caller_config() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-command-worktree-scope-test");
        let previous = std::env::current_dir().unwrap();

        sh(
            &repo.join("../wt-x"),
            "printf 'ci:\\n  command: \"touch ran-worktree-command.marker\"\\n' \
             > .forgectl.yaml && git add -A && git commit -qm 'feature ci command'",
        );

        std::env::set_current_dir(&repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // The caller's own resolved config — what a coordinator sitting in
        // the main checkout, still on trunk, would read for `ci.command`
        // before `feature/x`'s change has merged.
        set_ci_command(&mut db, "touch ran-caller-command.marker");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "{}", msg);
        assert!(db.features["x"].ci_checks_green);
        assert!(
            repo.join("../wt-x/ran-worktree-command.marker").exists(),
            "the feature worktree's own ci.command should have run"
        );
        assert!(
            !repo.join("../wt-x/ran-caller-command.marker").exists(),
            "the caller's ci.command must not have run instead of the worktree's own"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The other half of `run-ci-command-not-worktree-scoped`'s test plan: a
    /// branch that exists but has no *linked* worktree
    /// (`git_worktree_for_branch` returns `None`, the `None` arm of
    /// `match &worktree` further down in `run_ci` — the branch is checked
    /// out in place instead) has no other checkout to prefer `ci.command`
    /// from, and must keep resolving it exactly as it always did: from the
    /// caller's own resolved config. This is the fallback the worktree-aware
    /// fix must not break.
    #[test]
    fn run_ci_falls_back_to_the_callers_ci_command_when_the_branch_has_no_worktree() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let root = std::env::temp_dir().join(format!(
            "forge-workflow-ci-command-no-worktree-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &root,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        sh(
            &root,
            "echo ok > marker.txt && git add -A && git commit -qm init",
        );
        // No `git worktree add`: `feature/x` exists only as a branch ref, so
        // `git_worktree_for_branch` returns `None`.
        sh(&root, "git branch feature/x");

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&root).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "touch ran-callers-command.marker");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "{}", msg);
        assert!(db.features["x"].ci_checks_green);
        assert!(
            root.join("ran-callers-command.marker").exists(),
            "the caller's own ci.command should still run when there is no worktree to \
             prefer instead"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-command-network-grant`'s whole reason to exist, proven against the
    /// real path `forgectl run-ci`/`sync-all` actually take for a plain
    /// `ci.command` — not the synthetic `FlowStep` `forge_ci::exec`'s own
    /// tests build by hand for `ci.workflow`/`ci-exec`. Same host
    /// (`index.crates.io`), same real confined Docker container, same
    /// flowd's own capability-resolution machinery
    /// `flow-ci-container-capabilities` built — but reached this time from
    /// `run_ci` through `ci.command`, which is the gap this feature closes:
    /// before this feature `ci_command_step` hardcoded `capabilities:
    /// Vec::new()`, so no operator grant could ever reach a plain
    /// `ci.command`, however it was configured.
    ///
    /// Three runs, same probe command
    /// (`wget … https://index.crates.io/config.json`, the literal host this
    /// repository's own `cargo fetch --locked` gate fails to reach):
    /// - `ci.capabilities: [network]` declared, nothing granted — refused
    ///   before anything is spawned, same all-or-nothing rule a `ci.workflow`
    ///   step already gets.
    /// - Nothing declared at all — today's behaviour, unchanged: the
    ///   confined container has no network, so the same command fails on
    ///   DNS, exactly as it always has. This is the "no silent behaviour
    ///   change for an operator who has not opted in" half of the
    ///   acceptance criteria.
    /// - `ci.capabilities: [network]` declared, and a matching operator
    ///   `capability_grants` entry — the command actually reaches the host
    ///   and goes green. This is the fix.
    #[test]
    fn a_network_grant_reaches_the_desugared_ci_command_and_ungranted_still_fails_confined() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-command-network-grant-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let probe = "wget -q -O- --timeout=5 https://index.crates.io/config.json";

        // Declared but not granted: refused before anything runs.
        let mut db_refused = Database::new();
        db_refused.add_feature(feature("x", "feature/x"));
        set_ci_command_with_capabilities(
            &mut db_refused,
            probe,
            &["network"],
            &test_flowd_no_grants(),
        );
        let refused_msg = run_ci(&mut db_refused, "x").unwrap();

        // Undeclared entirely: exactly today's behaviour. The confined
        // container really has no network, so the same probe fails on DNS —
        // proof this feature does not weaken the default for anyone who has
        // not opted in.
        let mut db_confined = Database::new();
        db_confined.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db_confined, probe);
        let confined_msg = run_ci(&mut db_confined, "x").unwrap();

        // Declared, and granted: the fix. The operator's `network` grant
        // reaches the desugared `ci.command` step and the fetch actually
        // succeeds inside the real confined container.
        let mut db_granted = Database::new();
        db_granted.add_feature(feature("x", "feature/x"));
        let granted_socket = test_flowd(vec![forge_flowd::capability::CapabilityGrant {
            capability: forge_flowd::capability::ContainerCapability::Network,
            step: String::new(),
        }]);
        set_ci_command_with_capabilities(&mut db_granted, probe, &["network"], &granted_socket);
        let granted_msg = run_ci(&mut db_granted, "x").unwrap();
        let granted_green = db_granted.features["x"].ci_checks_green;

        std::env::set_current_dir(&previous).unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());

        assert!(
            refused_msg.contains("ci=FAIL"),
            "a declared-but-ungranted capability must refuse the run: {}",
            refused_msg
        );
        assert!(
            refused_msg.contains("capability_grants"),
            "the refusal must name the config key that would grant it: {}",
            refused_msg
        );
        assert!(
            !refused_msg.to_uppercase().contains("FORGECTL_CAPS"),
            "must point at the node-local grant file, not the self-settable env var: {}",
            refused_msg
        );

        assert!(
            confined_msg.contains("ci=FAIL"),
            "no capability declared and none granted must still fail confined: {}",
            confined_msg
        );
        assert!(
            confined_msg.contains("index.crates.io") || confined_msg.contains("bad address"),
            "must fail on DNS/resolution, the signature of --network=none, not something \
             else: {}",
            confined_msg
        );

        assert!(
            granted_msg.contains("ci=PASS"),
            "a matching network grant must let the desugared ci.command reach the host: {}",
            granted_msg
        );
        assert!(granted_green);
    }

    /// `ci-build-cache-capability`'s own flagship proof, through the real
    /// `forgectl run-ci`/`sync-all` path (`forge_workflow::run_ci`) rather
    /// than the lower-level `ci_exec` `crates/ci/src/exec_tests.rs` already
    /// covers for `ci.workflow` steps — this is the gap that mattered before
    /// this feature, since `ci.command` is what almost every real project
    /// (including this one) actually configures.
    ///
    /// Two `run_ci` calls, same repo, same `ci.cache` declaration, no cwd
    /// change in between (see [`set_ci_command_with_cache`]): the first,
    /// granted network, fetches a real file from `index.crates.io` into the
    /// declared cache path; the second, with no capabilities declared at
    /// all — fully confined, `--network=none` — reads it back and goes
    /// green. If `ci.cache` reached nothing (the plumbing this test exists to
    /// prove; the mount mechanism itself is `exec_tests.rs`'s job), the
    /// second run's `/cache` would be empty inside a fresh container and
    /// this would fail the exact way this repository's own `cargo fetch
    /// --locked` gate fails without it.
    #[test]
    fn ci_cache_reaches_the_desugared_ci_command_and_survives_a_confined_run() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-cache-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let cache = vec![forge_core::CacheMount {
            name: "registry".to_string(),
            key: "v1".to_string(),
            paths: vec!["/cache".to_string()],
        }];

        let mut db_populate = Database::new();
        db_populate.add_feature(feature("x", "feature/x"));
        let granted_socket = test_flowd(vec![forge_flowd::capability::CapabilityGrant {
            capability: forge_flowd::capability::ContainerCapability::Network,
            step: String::new(),
        }]);
        set_ci_command_with_cache(
            &mut db_populate,
            "wget -q -O /cache/config.json --timeout=5 https://index.crates.io/config.json",
            &["network"],
            &granted_socket,
            cache.clone(),
        );
        let populate_msg = run_ci(&mut db_populate, "x").unwrap();

        let mut db_read = Database::new();
        db_read.add_feature(feature("x", "feature/x"));
        set_ci_command_with_cache(
            &mut db_read,
            "test -s /cache/config.json",
            &[],
            &test_flowd_no_grants(),
            cache,
        );
        let read_msg = run_ci(&mut db_read, "x").unwrap();
        let read_green = db_read.features["x"].ci_checks_green;

        std::env::set_current_dir(&previous).unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());

        assert!(
            populate_msg.contains("ci=PASS"),
            "the networked populate run must succeed: {}",
            populate_msg
        );
        assert!(
            read_msg.contains("ci=PASS"),
            "a fully confined run must read what the earlier networked run cached via \
             ci.cache: {}",
            read_msg
        );
        assert!(read_green);
    }

    /// Test-plan item 1, and the regression this whole feature exists to make
    /// structurally impossible: a `sync-all`/`run_ci` with `FORGECTL_AGENT` set
    /// in the caller's shell and one without return the same ci verdict for the
    /// same commit.
    ///
    /// Before confinement the command ran on the host and inherited the
    /// caller's whole environment (`AGENTS.md`'s gate warning names this exact
    /// variable), so a `ci_command` that reads it — this repository's own
    /// `cargo test --workspace` gate is two such tests away from being one —
    /// saw a different value depending on who called it. Guarded by
    /// `lock_cwd()`, the same mutex every other `cwd`-mutating test in this
    /// module takes, so mutating the process's own `FORGECTL_AGENT` here cannot
    /// race a concurrently running test in this binary.
    #[test]
    fn sync_all_returns_the_same_ci_verdict_with_or_without_forgectl_agent_set() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-env-parity-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // Green only if the container never saw the variable — the "same
        // command, two verdicts" bug in one line.
        set_ci_command(&mut db, "test -z \"$FORGECTL_AGENT\"");

        // SAFETY (of the test, not the language): serialized with every other
        // test in this module via `_guard`, so no other test observes this
        // process's environment while it is set.
        std::env::set_var("FORGECTL_AGENT", "ultracode-wave-x");
        let with_agent = run_ci(&mut db, "x").unwrap();
        std::env::remove_var("FORGECTL_AGENT");
        let without_agent = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            with_agent.contains("ci=PASS"),
            "FORGECTL_AGENT in the caller's shell leaked into the confined command: {}",
            with_agent
        );
        assert!(without_agent.contains("ci=PASS"), "got: {}", without_agent);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression: `draft` used to be `ahead > 0 && !merged`, so a branch
    /// earned "draft" precisely by having the commits that make it worth
    /// merging — and it was this very sync that set it, so the merge gate could
    /// never pass. A branch is a draft only while it has no work of its own.
    /// A merged branch reports `ahead == 0` exactly as a branch freshly cut
    /// from trunk does, so ancestry alone cannot tell them apart. The
    /// `merge: <id>` commit is what distinguishes them, and it must be
    /// consulted even while the branch still exists — an earlier version only
    /// looked for it once the branch was deleted, and left a merged feature
    /// reading as in-progress.
    #[test]
    fn a_merged_branch_that_still_exists_derives_merged() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-merged-live-branch");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        // Merge the way merge-feature does, but leave the branch in place.
        sh(&repo, "git merge feature/x --no-ff -m 'merge: x'");

        sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(status, FeatureStatus::Merged, "merged branch not derived");
        assert!(marker.is_some(), "merge commit not recorded");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The inverse, and the reason `ahead > 0` guards the ancestry fallback: a
    /// branch sitting on trunk with nothing on it is an ancestor of trunk, and
    /// must not be mistaken for merged work.
    #[test]
    fn an_empty_branch_on_trunk_is_never_merged() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-empty-branch-not-merged");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_ne!(status, FeatureStatus::Merged);
        assert!(marker.is_none(), "recorded a merge for an empty branch");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The backfill path: merge-feature deleted the branch, and trunk is the
    /// only remaining record. This is what recovers a status a schema wipe ate.
    #[test]
    fn a_deleted_branch_recovers_merged_from_the_trunk_commit() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-deleted-branch-backfill");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        sh(&repo, "git merge feature/x --no-ff -m 'merge: x'");
        sh(
            &repo,
            "git worktree remove ../wt-x --force && git branch -D feature/x",
        );

        let report = sync_branch(&mut db, "x").unwrap();
        let (status, marker) = (
            db.features["x"].status,
            db.features["x"].merge_commit.clone(),
        );
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(status, FeatureStatus::Merged, "{}", report);
        assert!(marker.is_some(), "merge commit not recovered from trunk");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn a_branch_with_commits_is_not_a_draft() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-draft-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));

        // Fresh branch, no commits of its own yet.
        sync_branch(&mut db, "x").unwrap();
        assert!(db.features["x"].draft, "an empty branch is still a draft");

        // The agent commits something.
        sh(
            &repo.join("../wt-x"),
            "echo work > done.txt && git add -A && git commit -qm work",
        );
        sync_branch(&mut db, "x").unwrap();
        let draft = db.features["x"].draft;
        std::env::set_current_dir(&previous).unwrap();

        assert!(!draft, "a branch with commits must not be marked draft");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `sync_branch` derives status as it goes and reports the change in its
    /// own message. The claim is what separates `specced` from `in-progress`:
    /// an empty branch is not evidence of work, so linking one on its own must
    /// not advance the status.
    #[test]
    fn sync_branch_derives_status_and_reports_the_change() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-derive-status-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        assert_eq!(db.features["x"].status, FeatureStatus::Specced);

        let unclaimed = sync_branch(&mut db, "x").unwrap();
        assert_eq!(
            db.features["x"].status,
            FeatureStatus::Specced,
            "an empty branch nobody holds is a branch that was cut, not work in flight"
        );
        assert!(
            !unclaimed.contains("status:"),
            "nothing changed, so nothing should be reported: {}",
            unclaimed
        );

        let f = db.features.get_mut("x").unwrap();
        f.claimed_by = Some("agent-1".to_string());
        f.claimed_at = Some(now_secs());
        let claimed = sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(
            db.features["x"].status,
            FeatureStatus::InProgress,
            "a claim is what says somebody is working, commits or not"
        );
        assert!(
            claimed.contains("status: specced -> in-progress"),
            "got: {}",
            claimed
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A branch that is gone and never landed leaves no pointer behind. This
    /// path used to write nothing at all, so deleting the branch was not a way
    /// to correct a record that pointed at it.
    #[test]
    fn sync_branch_clears_a_stale_pointer_when_the_branch_is_gone() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-gone-branch-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/does-not-exist"));
        let f = db.features.get_mut("x").unwrap();
        f.branch_sha = Some("deadbeef".to_string());
        f.draft = true;
        f.status = FeatureStatus::InProgress;
        // Specced rather than proposed once the pointer is gone: with no
        // criteria and no branch the first arm of the ladder correctly answers
        // `proposed`, which is a different case from the one under test.
        f.acceptance_criteria = vec!["it works".to_string()];

        let msg = sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(
            db.features["x"].branch_sha, None,
            "the pointer is stale, not history"
        );
        assert!(!db.features["x"].draft);
        assert_eq!(db.features["x"].status, FeatureStatus::Specced);
        assert!(
            msg.contains("cleared the stale branch pointer"),
            "got: {}",
            msg
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// CI output is kept so a failure can be handed back to the agent that
    /// caused it. Without it, a retry prompt is byte-identical to the first.
    #[test]
    fn ci_output_is_recorded_on_the_feature() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-output-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "echo 'FAILED test_login: expected 200'; exit 1");

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let out = db.features["x"].ci_output.as_deref().unwrap_or("");
        assert!(
            out.contains("expected 200"),
            "CI output was not kept: {:?}",
            out
        );
        assert!(!db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 2: a `ci_command` that tries to reach the plan store, the
    /// host state dir, or a sibling worktree cannot — the container gets one
    /// bind mount, the worktree the branch was checked out into, and nothing
    /// else (criterion 4).
    ///
    /// Two-phase per path, the way the rest of this feature's tests are: the
    /// same `ls` finds the file when it is run unconfined (proving the marker
    /// really is there, at the path the command is looking for) and fails to
    /// find it once `run_ci` confines the command — so the failure demonstrates
    /// containment rather than a typo in the test.
    #[test]
    fn a_ci_command_cannot_reach_the_plan_store_the_state_dir_or_a_sibling_worktree() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-confinement-boundary-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        // A second worktree, sibling to the one `feature/x` runs in — the
        // repository's other branches, criterion 4's third named thing.
        sh(
            &repo,
            "git worktree add -q ../wt-sibling -b feature/sibling main",
        );
        std::fs::write(repo.join("../wt-sibling/sibling-marker.txt"), "x").unwrap();

        // A plan store and a state dir, both outside the worktree.
        let store = repo.parent().unwrap().join("repo.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan-marker.txt"), "x").unwrap();
        let state = repo.parent().unwrap().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("state-marker.txt"), "x").unwrap();

        for (label, path) in [
            ("the plan store", store.join("plan-marker.txt")),
            ("the state dir", state.join("state-marker.txt")),
            (
                "a sibling worktree",
                repo.parent().unwrap().join("wt-sibling/sibling-marker.txt"),
            ),
        ] {
            // Unconfined: the marker really is there, at exactly this path —
            // otherwise a failure below would prove nothing.
            assert!(
                path.is_file(),
                "{} marker missing on the host: {:?}",
                label,
                path
            );

            let mut db = Database::new();
            db.add_feature(feature("x", "feature/x"));
            set_ci_command(&mut db, &format!("test -f {}", path.display()));
            let msg = run_ci(&mut db, "x").unwrap();
            assert!(
                !msg.contains("ci=PASS"),
                "a confined command could see {}: {}",
                label,
                msg
            );
        }

        std::env::set_current_dir(&previous).unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 3: a `ci_command` that runs a binary the image does not
    /// contain fails, rather than finding the host's copy. `cargo` is on this
    /// host (it is building this very workspace) and not in `alpine:3`, which
    /// ships no toolchain at all — so this is real evidence of containment,
    /// not a command chosen to fail on general principle.
    #[test]
    fn a_ci_command_cannot_find_a_binary_the_image_does_not_contain() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        assert!(
            std::process::Command::new("cargo")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false),
            "this test host is documented to have cargo; if this fails, the assertion below \
             proves nothing"
        );

        let repo = repo_with_worktree("forge-workflow-missing-binary-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "cargo --version");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            !msg.contains("ci=PASS"),
            "the confined command found a `cargo` it should not have: {}",
            msg
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The cache-mount escape hatch (`ci.docker_args`,
    /// `docs/technical/universal-isolation.md`'s "a cache mount is not
    /// optional ergonomics") is a real, working path to a bind mount
    /// `docker_argv` does not build by default — proved by mounting a host
    /// directory the default confinement (proved absent above and in
    /// `a_ci_command_cannot_reach_the_plan_store_the_state_dir_or_a_sibling_worktree`)
    /// could not otherwise reach, and reading a marker back out of it.
    #[test]
    fn ci_docker_args_can_mount_an_extra_host_directory() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-docker-args-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let cache = repo.parent().unwrap().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("cache-marker.txt"), "x").unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "test -f /cache/cache-marker.txt".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_docker_args: forge_core::config::Resolved {
                value: vec!["-v".to_string(), format!("{}:/cache", cache.display())],
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "got: {}", msg);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Retention is enforced by forgectl itself, on the occasion the log root
    /// last grew, rather than by a cron job running `find -delete`.
    ///
    /// The one test in this crate that configures a policy, deliberately:
    /// `enforce_log_policy` applies it once per process, so a second test
    /// setting one would race this for the single pass.
    #[test]
    fn a_ci_run_applies_the_configured_retention_policy_itself() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-retention-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        // A partition from well outside any plausible window, written the same
        // way a run would have written it a fortnight ago.
        let store = repo.parent().unwrap().join("repo.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan.yaml"), "features: {}\n").unwrap();

        let root = state.join("repo").join("logs").join("ci");
        let stale = now_secs() - 14 * 86_400;
        let old = forge_ci::log::RunLog::open(&root, "x", stale).unwrap();
        old.event("run_start", stale, serde_json::json!({}))
            .unwrap();
        let old_day = old.path().parent().unwrap().to_path_buf();
        assert!(old_day.is_dir());

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            log_retention_days: forge_core::config::Resolved {
                value: 3,
                layer: forge_core::config::Layer::Global,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            // A prune refuses to run against a database with no plan behind
            // it, because such a database sees no gate verdicts and would find
            // every partition unreferenced. A real `forgectl` always has one.
            store_path: Some(store.clone()),
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            !old_day.exists(),
            "the stale partition survived a run that had a retention policy"
        );
        assert!(msg.contains("retention: 1 partition(s) removed"), "{}", msg);
        // And the run that just happened is still there to read. Every record
        // of it carries the run id, so a search for that finds the whole run
        // rather than one line of it.
        let fresh = db.features["x"].ci_run_id.clone().unwrap();
        let found = forge_ci::log::grep(&root, &fresh).unwrap();
        assert!(
            !found.matches.is_empty() && found.matches.iter().all(|hit| hit.run_id == fresh),
            "retention took the log of the run that triggered it: {:?}",
            found
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The whole point of the layout, exercised end to end through the one
    /// function every CI path goes through: a run writes a JSONL file into the
    /// partition for the day it started, one record per printed line, and
    /// stamps the feature with the id that names it.
    #[test]
    fn run_ci_writes_a_partitioned_log_and_stamps_the_run_id() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-log-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "echo 'first line'; echo 'second line'; echo oops >&2".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            // Absolute, so nothing here depends on the directory the test
            // happens to be standing in.
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let run_id = db.features["x"]
            .ci_run_id
            .clone()
            .expect("the run should have stamped its id on the feature");
        let day = forge_ci::log::run_day(&run_id).unwrap();
        let root = state.join("repo").join("logs").join("ci");
        let path = root
            .join(format!("{:04}", day.0))
            .join(format!("{:02}", day.1))
            .join(format!("{:02}", day.2))
            .join(format!("{}.jsonl", run_id));
        assert!(path.is_file(), "no log at {:?} (message was {})", path, msg);
        assert!(msg.contains(&format!("log={}", path.display())), "{}", msg);

        let text = std::fs::read_to_string(&path).unwrap();
        let kinds: Vec<String> = text
            .lines()
            .map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                record["kind"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "run_start",
                "stdout",
                "stdout",
                "stderr",
                "run_end",
                "ci_cost"
            ],
            "one record per printed line, bracketed by the run: {}",
            text
        );
        let cost: serde_json::Value = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .find(|record: &serde_json::Value| record["kind"] == "ci_cost")
            .unwrap();
        assert_eq!(cost["key"]["workflow"], "ci");
        assert_eq!(cost["key"]["step"], "ci");
        assert_eq!(cost["key"]["image"], TEST_CI_IMAGE);
        let parsed = forge_ci::exec::parse_step_yaml(
            "name: ci\nsteps:\n  - id: ci\n    run: echo 'first line'; echo 'second line'; echo oops >&2\n",
        )
        .unwrap();
        assert_eq!(
            cost["key"]["workflow_hash"],
            parsed.workflow_hash,
            "local run-ci and stateless dispatch must key identical work together"
        );
        assert!(cost["cost"]["wall_time_ms"].as_u64().is_some());
        for field in ["cpu_time_usec", "peak_memory_bytes", "disk_bytes"] {
            assert!(cost["cost"].get(field).is_some(), "missing {}: {}", field, cost);
        }
        // Greppable as written, with no tooling — the criterion the layout is
        // built around.
        assert!(text.contains("second line"), "{}", text);

        // And the search finds it, which is the same question asked through
        // the command. Two hits, not one, and deliberately so: the pattern is
        // matched against the raw record exactly as `grep -r` matches it, so
        // the `run_start` record that carries the command text answers too.
        let found = forge_ci::log::grep(&root, "second line").unwrap();
        let hits = found.matches;
        assert_eq!(hits.len(), 2, "{:?}", hits);
        assert!(hits.iter().all(|hit| hit.run_id == run_id));
        assert_eq!(hits[0].kind, "run_start");
        assert_eq!(hits[1].kind, "stdout");
        assert_eq!(hits[1].line, "second line");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Whether this process can write through a mode that forbids it.
    fn permissions_are_enforced() -> bool {
        let probe =
            std::env::temp_dir().join(format!("forge-workflow-perm-{}", std::process::id()));
        let _ = std::fs::remove_file(&probe);
        std::fs::write(&probe, "x").unwrap();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&probe, mode).unwrap();
        let enforced = std::fs::OpenOptions::new()
            .append(true)
            .open(&probe)
            .is_err();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        let _ = std::fs::set_permissions(&probe, mode);
        let _ = std::fs::remove_file(&probe);
        enforced
    }

    /// Recursively find the first `*.jsonl` file under `dir`, or `None` if the
    /// tree does not exist yet or holds none. Used to catch a run's log file
    /// the moment `RunLog::open` creates it, without knowing its name (the run
    /// id) ahead of time.
    fn find_jsonl(dir: &Path) -> Option<PathBuf> {
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find_jsonl(&path) {
                    return Some(found);
                }
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                return Some(path);
            }
        }
        None
    }

    /// A log the run could not finish writing is named as incomplete rather
    /// than reported as though it were whole.
    ///
    /// The feature is about to claim this file as the evidence behind its
    /// verdict, so a disk that filled up half way through has to show up in the
    /// message. Still not fatal: the gate's answer matters more than the record
    /// of it.
    ///
    /// Before `ci-runs-unconfined` this sabotaged the log from *inside* the CI
    /// command (`chmod -w` on the log path, run as the command itself) — which
    /// depended on the command being able to reach a path outside its own
    /// worktree. Confinement makes that reach structurally impossible (the
    /// same property test-plan item 2 checks directly), so the run-log write
    /// itself is now sabotaged from the host, racing a background thread
    /// against `run_ci`: the log file is created (empty), on the host, before
    /// the confined command is even spawned, so the racer only has to win
    /// against however long the confined command then runs for — not against
    /// any part of Docker's own startup. The CI command below is a `sleep`
    /// long enough that the race is not close in practice.
    #[test]
    fn a_log_that_could_not_be_finished_is_reported_as_incomplete() {
        if skip_without_docker() {
            return;
        }
        // Root writes through a mode that forbids it, which would make this
        // vacuous rather than failing.
        if !permissions_are_enforced() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-log-broken-test");
        let state = repo.parent().unwrap().join("state");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                // The log file is created on the host before this command is
                // even spawned (see the doc comment above), so the racer only
                // has to notice the file and make it read-only before this
                // `sleep` returns and `run_ci` tries to append. Finding an
                // already-created file is a tight, no-sleep poll loop below —
                // typically sub-millisecond — so five whole seconds is a wide
                // margin even under a busy host, at a small fixed cost to
                // this test's runtime.
                value: "sleep 5".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            state_dir: forge_core::config::Resolved {
                value: state.clone(),
                layer: forge_core::config::Layer::Global,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        let log_root = state.join("repo").join("logs").join("ci");
        let racer = {
            let log_root = log_root.clone();
            std::thread::spawn(move || {
                // Finding the file (created eagerly, on the host, before the
                // command is spawned) never needs to wait on Docker at all,
                // so this deadline is generous for the unrelated case of a
                // loaded host being slow to schedule this thread at all — not
                // for the sabotage race itself, which the CI command's
                // `sleep` duration above is what actually guards.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if let Some(path) = find_jsonl(&log_root) {
                        let mut mode = std::fs::metadata(&path).unwrap().permissions();
                        mode.set_readonly(true);
                        let _ = std::fs::set_permissions(&path, mode);
                        return true;
                    }
                    std::thread::yield_now();
                }
                false
            })
        };

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        assert!(racer.join().unwrap(), "the racer never found a log file");

        assert!(
            msg.contains("incomplete: cannot append to"),
            "a log that could not be written was reported as whole: {}",
            msg
        );
        // And the run itself still answered, which is the point of the failure
        // being a note rather than an error.
        assert!(msg.contains("ci=PASS"), "{}", msg);

        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&state)
            .status();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression: `truncate` sliced bytes, so any multi-byte character landing
    /// on the cut panicked. CI output is arbitrary program output.
    #[test]
    fn truncate_cuts_on_character_boundaries() {
        let s = "é".repeat(100);
        let out = truncate(&s, 10);
        assert_eq!(out.chars().count(), 10 + 3, "10 chars plus the ellipsis");
        assert!(out.starts_with("éé"));
        // Short input is returned untouched.
        assert_eq!(truncate("short", 100), "short");
    }

    /// Failures must appear in the output rather than being dropped.
    #[test]
    fn sync_all_reports_gate_failures_instead_of_dropping_them() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-sync-report-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // No ci_command configured, so the CI gate errors.
        let report = sync_all_feature(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();

        let msgs = &report.messages;
        assert_eq!(msgs.len(), 3, "every gate should report: {:?}", msgs);
        assert!(
            msgs.iter()
                .any(|m| m.contains("ci FAILED") && m.contains("no ci_command")),
            "the CI failure should be visible, got: {:?}",
            msgs
        );
        assert!(
            !report.every_gate_ran(),
            "and the caller must be able to see it without reading prose: {:?}",
            msgs
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Test-plan item 4's other half, and item 5's "no gate is recorded": a
    /// `ci_command` with no image anywhere to resolve is refused by name,
    /// before a worktree exists or a log is opened — not run on the host as if
    /// that were confined.
    #[test]
    fn run_ci_refuses_by_name_when_no_image_is_configured_anywhere() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-no-image-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // `ci_command` configured, deliberately no `sandbox.image`/`ci.image`:
        // the point is the image check, not the command check above it.
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ..Default::default()
        });

        let err = run_ci(&mut db, "x").unwrap_err();
        std::env::set_current_dir(&previous).unwrap();

        assert!(err.contains("sandbox.image"), "{}", err);
        assert!(err.contains("ci.image"), "{}", err);
        assert!(
            err.contains("no unconfined fallback"),
            "the refusal must say there is no fallback: {}",
            err
        );
        assert!(!db.features["x"].ci_checks_green);
        assert!(
            db.features["x"].ci_run_id.is_none(),
            "a refusal must not stamp a run id, since no run happened"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A feature whose branch does not exist yet is the ordinary state of
    /// everything in a fresh plan. Every gate that applies to it ran, so
    /// `sync-all-features` over such a plan must not come back red.
    #[test]
    fn a_feature_with_no_branch_yet_fails_no_gate() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-sync-no-branch");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("unstarted", "feature/never-created"));
        set_ci_command(&mut db, "true");
        let report = sync_all_feature(&mut db, "unstarted");
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            report.every_gate_ran(),
            "nothing here is broken: {:?}",
            report.messages
        );
        assert!(
            report
                .messages
                .iter()
                .any(|m| m.contains("review skipped: no branch yet")),
            "and the skip is still said out loud: {:?}",
            report.messages
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `run_ci` must stamp which commit it actually ran against, so a later
    /// rebase can be told apart from the commit the green verdict is about.
    #[test]
    fn run_ci_stamps_ci_head_sha_to_branch_sha() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-head-sha-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        sync_branch(&mut db, "x").unwrap();
        let branch_sha = db.features["x"].branch_sha.clone();
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green);
        assert_eq!(
            db.features["x"].ci_head_sha, branch_sha,
            "ci_head_sha should record the commit CI actually ran against"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 1 and the test plan's first item, end to end through the
    /// real `run_ci`: a `ci_command` that writes a `FORGECTL_CI_REPORT` gets
    /// its counts onto the feature, and `check_merge_ready` sees them.
    #[test]
    fn run_ci_reads_a_written_report_onto_the_feature() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-report-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(
            &mut db,
            &format!(
                "echo '{{\"collected\": 9, \"executed\": 9}}' > \"${}\"",
                forge_ci::CI_REPORT_ENV
            ),
        );

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green, "{}", msg);
        assert_eq!(db.features["x"].ci_tests_collected, 9);
        assert_eq!(db.features["x"].ci_tests_executed, 9);
        assert!(
            !db.check_merge_ready("x").contains(&"tests-did-not-execute"),
            "9 of 9 executed must not read as a failure"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3, the regression guard, driven through the real `run_ci`
    /// rather than asserted against hand-set fields: `ci_command = 'true'`
    /// writes no report, and with `ci.require_test_evidence` at its default
    /// (unset, i.e. `false`) that still merges — every one of the plan's
    /// existing features, unconfigured, must keep merging exactly like this.
    #[test]
    fn run_ci_true_with_no_report_still_merges_by_default() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-true-default-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(db.features["x"].ci_checks_green);
        assert_eq!(db.features["x"].ci_tests_collected, 0);
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "unknown evidence must not block a merge by default"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `ci-results-keyed-by-config`, end to end through the real `run_ci`:
    /// with `ci.required_checks` set, a real run writes a config-keyed result
    /// file into a real plan store, and `check_merge_ready` — reading that
    /// file rather than the legacy `ci_checks_green` field — is satisfied by
    /// it. Then the project's `ci_command` changes (the whole scenario the
    /// test plan's first two unit-test items ask for) and the *same*
    /// already-recorded result no longer satisfies the gate, because it
    /// belongs to a workflow-hash key that no longer exists: `run_ci` has to
    /// run again under the new configuration before `check_merge_ready`
    /// clears.
    #[test]
    fn run_ci_writes_a_keyed_result_that_a_config_change_invalidates() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-keyed-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let store = repo.parent().unwrap().join("proj.plan");
        Database::new()
            .save(&store)
            .expect("bootstrap the plan store");

        // A commit on the branch itself: `repo_with_worktree` cuts
        // `feature/x` from `main` with nothing on it yet, which
        // `sync_branch` below would read as `draft` (zero commits ahead).
        sh(
            &repo.join("../wt-x"),
            "echo work > work.txt && git add -A && git commit -qm work",
        );

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            required_checks: forge_core::config::Resolved {
                value: vec!["ci".to_string()],
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            store_path: Some(store.clone()),
            ..Default::default()
        });

        sync_branch(&mut db, "x").unwrap();
        // `sync_branch` reads the real branch tip from git, which is not the
        // fictitious sha `merge_ready_feature` set; carry it onto
        // `review_head_sha` too so this test's only variable is the CI gate,
        // exactly as `run_ci_stamps_ci_head_sha_to_branch_sha` does above.
        let branch_sha = db.features["x"].branch_sha.clone();
        db.get_feature_mut("x").unwrap().review_head_sha = branch_sha;
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "the run itself must be green"
        );
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "a real run's own key must satisfy the required check it just recorded"
        );

        // The config changes — a different `ci_command` — without a new run.
        // The file `run_ci` just wrote is untouched and still on disk; it
        // simply stops being *this* configuration's result.
        let mut changed = db.config().clone();
        changed.ci_command = forge_core::config::Resolved {
            value: "false".to_string(),
            layer: forge_core::config::Layer::Project,
        };
        db.set_config(changed);
        assert!(
            db.check_merge_ready("x")
                .contains(&"required-check-missing"),
            "a changed ci_command must not inherit the old run's green result"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Review finding (blocker): the test above builds `Config` directly in
    /// Rust, which never exercises `ProjectConfig::parse`/`validate` and so
    /// could not have caught that a real `.forgectl.yaml` with `ci.command`
    /// set and `required_checks: ['ci']` — the only shape `run_ci` can ever
    /// satisfy — used to fail validation outright (`ci.required_checks` names
    /// a step no `ci.workflow` declares, and `command`/`workflow` are
    /// mutually exclusive). This test starts from the literal YAML text a
    /// project commits, parses and resolves it exactly as `forgectl` does,
    /// and only then runs `run_ci` and checks the gate — so a regression that
    /// reintroduces the validation rejection fails *this* test even though
    /// `run_ci_writes_a_keyed_result_that_a_config_change_invalidates` above
    /// would keep passing.
    #[test]
    fn a_real_forgectl_yaml_with_required_checks_ci_validates_and_gates() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-real-yaml-required-check-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let store = repo.parent().unwrap().join("proj.plan");
        Database::new()
            .save(&store)
            .expect("bootstrap the plan store");

        sh(
            &repo.join("../wt-x"),
            "echo work > work.txt && git add -A && git commit -qm work",
        );

        // The literal text a project would commit at `.forgectl.yaml`. No
        // `ci.workflow` step named `ci` exists here — `command` and
        // `workflow` are mutually exclusive — so this parses only because
        // `"ci"` is the one check name a plain `ci.command` can satisfy.
        let yaml = format!(
            "forge_protocol_version: 1\n\
             ci:\n  \
             command: 'true'\n  \
             required_checks:\n    - 'ci'\n\
             sandbox:\n  image: '{TEST_CI_IMAGE}'\n"
        );
        let project = forge_core::config::ProjectConfig::parse(&yaml)
            .expect("a plain ci.command plus required_checks: ['ci'] must validate");
        let mut config = forge_core::config::resolve(
            &forge_core::config::Overrides::default(),
            &forge_core::config::Env::default(),
            Some(&project),
            None,
            None,
        )
        .expect("resolving a validated project config must not fail");
        config.store_path = Some(store.clone());

        config.flowd_socket = forge_core::config::Resolved {
            value: test_flowd_no_grants(),
            layer: forge_core::config::Layer::Global,
        };
        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(config);

        sync_branch(&mut db, "x").unwrap();
        let branch_sha = db.features["x"].branch_sha.clone();
        db.get_feature_mut("x").unwrap().review_head_sha = branch_sha;
        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "the run itself must be green"
        );
        assert_eq!(
            db.check_merge_ready("x"),
            Vec::<&str>::new(),
            "a real run_ci execution, under a real validated .forgectl.yaml, must satisfy \
             the required check it names"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 4, and the hazard this feature is named for:
    /// `ci_command = 'true'` reads as merge-ready today because it satisfies
    /// every gate — with `ci.require_test_evidence: true`, the same run is
    /// blocked, and the reason names the missing report rather than the
    /// feature.
    #[test]
    fn run_ci_true_is_blocked_when_evidence_is_required() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-true-required-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        db.set_config(forge_core::config::Config {
            ci_command: forge_core::config::Resolved {
                value: "true".to_string(),
                layer: forge_core::config::Layer::Project,
            },
            sandbox_image: forge_core::config::Resolved {
                value: TEST_CI_IMAGE.to_string(),
                layer: forge_core::config::Layer::Project,
            },
            ci_require_test_evidence: forge_core::config::Resolved {
                value: true,
                layer: forge_core::config::Layer::Project,
            },
            flowd_socket: forge_core::config::Resolved {
                value: test_flowd_no_grants(),
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(
            db.features["x"].ci_checks_green,
            "ci_command='true' is green"
        );
        let reasons = db.check_merge_ready("x");
        assert!(reasons.contains(&"ci-report-missing"), "got: {:?}", reasons);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 5: `dag.rs:233`'s `collected > 0 && executed == 0` guard,
    /// reached by a real run rather than remaining dead code — a report that
    /// claims tests were collected but none executed.
    #[test]
    fn run_ci_report_of_collected_but_none_executed_blocks_the_merge() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-none-executed-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(merge_ready_feature("x", "feature/x"));
        set_ci_command(
            &mut db,
            &format!(
                "echo '{{\"collected\": 10, \"executed\": 0}}' > \"${}\"",
                forge_ci::CI_REPORT_ENV
            ),
        );

        run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(db.features["x"].ci_tests_collected, 10);
        assert_eq!(db.features["x"].ci_tests_executed, 0);
        assert!(
            db.check_merge_ready("x").contains(&"tests-did-not-execute"),
            "collected > 0 && executed == 0 must block, driven through a real run"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The gap this closes: a rebase moves `branch_sha` forward, but until CI
    /// runs again `ci_head_sha` still points at the old commit — that mismatch
    /// is what makes the staleness detectable by `check_merge_ready`.
    #[test]
    fn sync_branch_alone_leaves_ci_head_sha_pointing_at_the_old_commit() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-stale-sync-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        sync_branch(&mut db, "x").unwrap();
        run_ci(&mut db, "x").unwrap();
        let ci_head_sha_before = db.features["x"].ci_head_sha.clone();

        // A new commit lands on the branch (e.g. a rebase), but CI is not
        // re-run — only the branch sync happens.
        sh(
            &repo.join("../wt-x"),
            "echo more > more.txt && git add -A && git commit -qm more",
        );
        sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let branch_sha_after = db.features["x"].branch_sha.clone();
        assert_ne!(
            branch_sha_after, ci_head_sha_before,
            "the new commit should have moved branch_sha"
        );
        assert_eq!(
            db.features["x"].ci_head_sha, ci_head_sha_before,
            "ci_head_sha must not move without CI actually running again"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
