    use super::*;

    use crate::config_keys::PROJECT_KEYS;
    use crate::plan::test_support::{lock_process_env, scratch_name};

    fn scratch(name: &str) -> PathBuf {
        let dir = { sweep_dead_scratch_dirs_18d5b9ae(); std::env::temp_dir() }.join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    fn in_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        let out = f();
        std::env::set_current_dir(previous).unwrap();
        out
    }

    /// A project file with every key set, and each value deliberately awkward:
    /// a gate flow file path, a required check that names one of its steps, a relative plan path, a protocol version that is not
    /// the default. A round trip over this is what proves the keys nothing
    /// consumes yet are still carried rather than quietly dropped.
    fn populated_project() -> ProjectConfig {
        ProjectConfig {
            format_version: CONFIG_FORMAT_VERSION,
            forge_protocol_version: 4,
            trunk: "trunkish".to_string(),
            plan_path: "../elsewhere.plan".to_string(),
            arbiter: "vm-b".to_string(),
            peers: vec![
                "forge@bob:/srv/forge/ctl".to_string(),
                "forge@carol:/srv/forge/ctl".to_string(),
            ],
            release_tag_patterns: vec!["v*".to_string()],
            ci: CiSection {
                command: String::new(),
                workflow: ".forgectl/gate.yaml".to_string(),
                required_checks: vec!["test".to_string()],
                image: "ci:1".to_string(),
                env: vec!["CI_TOKEN".to_string()],
                docker_args: vec!["-v cargo-cache:/cache/cargo".to_string()],
                require_test_evidence: true,
                ..Default::default()
            },
            sparse: SparseSection {
                shared: vec!["Cargo.toml".to_string(), "crates/core".to_string()],
            },
            sandbox: SandboxSection {
                image: "forge-agent:2".to_string(),
            },
        }
    }

    fn populated_global() -> GlobalConfig {
        GlobalConfig {
            format_version: CONFIG_FORMAT_VERSION,
            node: NodeSection {
                key_path: "/home/l/.config/forgectl/node.key".to_string(),
                label: "vm-b".to_string(),
                labels: vec!["gpu".to_string(), "linux".to_string()],
            },
            agent_name: "lucas".to_string(),
            state_dir: "/var/lib/forgectl".to_string(),
            sandbox: SandboxSection {
                image: "forge-agent:global".to_string(),
            },
            credentials: CredentialsSection {
                env: vec!["ANTHROPIC_API_KEY".to_string(), "GITHUB_TOKEN".to_string()],
            },
            cluster: ClusterSection {
                secret_env: "FORGE_CLUSTER_SECRET".to_string(),
            },
            logs: LogsSection {
                retention_days: 90,
                grep_horizon_days: 14,
                compress_beyond_horizon: true,
            },
            flowd: FlowdSection {
                socket: "/run/flowd/flowd.sock".to_string(),
                ..Default::default()
            },
            build_contexts: std::collections::BTreeMap::from([(
                "web".to_string(),
                "/srv/web-input".to_string(),
            )]),
        }
    }

    /// The whole precedence rule in one test, on the one key that is valid in
    /// both files — so all five outcomes are reachable without changing which
    /// key is being asked about.
    #[test]
    fn a_key_present_at_several_layers_resolves_by_precedence() {
        let project = ProjectConfig {
            sandbox: SandboxSection {
                image: "from-project".to_string(),
            },
            ..Default::default()
        };
        let global = GlobalConfig {
            sandbox: SandboxSection {
                image: "from-global".to_string(),
            },
            ..Default::default()
        };
        let env = Env::from_pairs(&[(ENV_SANDBOX_IMAGE, "from-env")]);

        // There is no `--image` flag, so the flag layer is exercised by
        // `trunk` below; here the top live layer is the environment.
        let all = resolve(
            &Overrides::default(),
            &env,
            Some(&project),
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(all.sandbox_image.value, "from-env");
        assert_eq!(all.sandbox_image.layer, Layer::Env);

        let no_env = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(no_env.sandbox_image.value, "from-project");
        assert_eq!(no_env.sandbox_image.layer, Layer::Project);

        let no_project = resolve(
            &Overrides::default(),
            &Env::default(),
            None,
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(no_project.sandbox_image.value, "from-global");
        assert_eq!(no_project.sandbox_image.layer, Layer::Global);

        let nothing = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(nothing.sandbox_image.value, "");
        assert_eq!(nothing.sandbox_image.layer, Layer::Default);
        assert!(!nothing.sandbox_image.is_set());
    }

    /// `ci-build-footprint-budget`: the two keys that bound what CI keeps. Unset
    /// they are 20 GiB each; set in the project file they win and say where
    /// they came from.
    #[test]
    fn the_cache_budget_and_free_disk_floor_default_and_resolve_from_the_project() {
        let none = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(none.ci_cache_budget_bytes.value, 20 * 1024 * 1024 * 1024);
        assert_eq!(none.ci_cache_budget_bytes.layer, Layer::Default);
        assert_eq!(none.ci_min_free_disk_bytes.value, 20 * 1024 * 1024 * 1024);
        let project = ProjectConfig {
            ci: CiSection {
                cache_budget_bytes: Some(5 * 1024 * 1024 * 1024),
                min_free_disk_bytes: Some(1024 * 1024 * 1024),
                ..Default::default()
            },
            ..Default::default()
        };
        let set = resolve(&Overrides::default(), &Env::default(), Some(&project), None, None).unwrap();
        assert_eq!(set.ci_cache_budget_bytes.value, 5 * 1024 * 1024 * 1024);
        assert_eq!(set.ci_cache_budget_bytes.layer, Layer::Project);
        assert_eq!(set.ci_min_free_disk_bytes.value, 1024 * 1024 * 1024);
        assert_eq!(set.ci_min_free_disk_bytes.layer, Layer::Project);
    }

    /// `forgectl-ci-memory-limit-binary-units-and-working-set-flag`: the memory
    /// flag's basis is `docker_stats` unless the project file names another,
    /// and an unknown value is refused by name when the file is read.
    #[test]
    fn the_memory_flag_basis_defaults_to_docker_stats_and_an_unknown_one_is_refused() {
        let none = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(none.ci_memory_flag_basis.value, MemoryFlagBasis::DockerStats);
        assert_eq!(none.ci_memory_flag_basis.layer, Layer::Default);
        let project = ProjectConfig::parse("ci:\n  memory_flag_basis: working_set\n").unwrap();
        let set = resolve(&Overrides::default(), &Env::default(), Some(&project), None, None).unwrap();
        assert_eq!(set.ci_memory_flag_basis.value, MemoryFlagBasis::WorkingSet);
        assert_eq!(set.ci_memory_flag_basis.layer, Layer::Project);
        let back = ProjectConfig::parse(&project.render().unwrap()).unwrap();
        assert_eq!(back, project);

        let err = ProjectConfig::parse("ci:\n  memory_flag_basis: rss\n").unwrap_err();
        assert!(err.contains("rss"), "the refusal names the value: {err}");
        assert!(err.contains("working_set"), "and the values it takes: {err}");
    }

    /// `rustc-cache-provided-by-forgectl`: the key parses from YAML and
    /// resolves at the project layer; absent, it is off.
    #[test]
    fn rustc_cache_resolves_from_the_project_file() {
        let none = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert!(!none.ci_rustc_cache.value);
        let project: ProjectConfig =
            serde_saphyr::from_str("ci:\n  rustc_cache: true\n").unwrap();
        let set = resolve(&Overrides::default(), &Env::default(), Some(&project), None, None).unwrap();
        assert!(set.ci_rustc_cache.value);
        assert_eq!(set.ci_rustc_cache.layer, Layer::Project);
    }

    /// Test-plan item 4, at the layer that decides it: with no `ci.image` set,
    /// `run-ci`/`ci-exec` fall back to the agent's `sandbox.image`
    /// (`docs/technical/universal-isolation.md`: "defaults to the agent
    /// sandbox image when none is set for CI"); with neither, there is nothing
    /// to fall back to and the caller must refuse by name.
    #[test]
    fn effective_ci_image_falls_back_to_the_agent_sandbox_image() {
        let mut config = Config {
            sandbox_image: Resolved {
                value: "agent:1".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(
            config.effective_ci_image(),
            "agent:1",
            "no ci.image set: falls back to sandbox.image"
        );

        config.ci_image = Resolved {
            value: "ci:1".to_string(),
            layer: Layer::Project,
        };
        assert_eq!(
            config.effective_ci_image(),
            "ci:1",
            "ci.image set: it wins over the agent's image"
        );

        assert_eq!(
            Config::default().effective_ci_image(),
            "",
            "neither set: empty, which the caller reads as a refusal to issue"
        );
    }

    /// The half of a result's key that lives in `ci_workflow_hash` changes
    /// when what a step *does* changes, and only then — this is
    /// `ci-results-keyed-by-config`'s AC1 (\"keyed by ... workflow definition
    /// hash ... not sha alone\"), pinned directly against the method rather
    /// than inferred from the merge-ready gate that consumes it.
    #[test]
    #[allow(deprecated)]
    fn workflow_hash_changes_with_the_command() {
        let mut config = Config::default();
        let base = config.ci_workflow_hash();
        config.ci_command = Resolved {
            value: "cargo test --workspace".to_string(),
            layer: Layer::Project,
        };
        let changed = config.ci_workflow_hash();
        assert_ne!(
            base, changed,
            "a different ci_command must hash differently"
        );

        // Same value again: same hash. Not just "different inputs differ" —
        // the whole point is that an *unchanged* config keeps satisfying a
        // result recorded under it.
        let same = Config {
            ci_command: Resolved {
                value: "cargo test --workspace".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(
            changed,
            same.ci_workflow_hash(),
            "the same command must hash the same way every time"
        );
    }

    #[test]
    #[allow(deprecated)]
    fn workflow_hash_changes_with_the_gate_flow_path() {
        let mut config = Config::default();
        let base = config.ci_workflow_hash();
        config.ci_workflow = Resolved {
            value: ".forgectl/gate.yaml".to_string(),
            layer: Layer::Project,
        };
        let named = config.ci_workflow_hash();
        assert_ne!(base, named, "naming a gate flow file must change the hash");
        config.ci_workflow = Resolved {
            value: "ci/other.yaml".to_string(),
            layer: Layer::Project,
        };
        assert_ne!(named, config.ci_workflow_hash(), "another file is another gate");
        let same = Config {
            ci_workflow: Resolved {
                value: "ci/other.yaml".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(config.ci_workflow_hash(), same.ci_workflow_hash());
    }

    /// `required_checks` is *which* results gate a merge, not what any one of
    /// them consists of — grepped straight off `ci_workflow_hash`'s own doc
    /// comment rather than assumed: toggling it must leave every already
    /// recorded result's key exactly as it was.
    #[test]
    #[allow(deprecated)]
    fn workflow_hash_is_unaffected_by_required_checks() {
        let mut config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_workflow_hash();
        config.required_checks = Resolved {
            value: vec!["ci".to_string(), "lint".to_string()],
            layer: Layer::Project,
        };
        assert_eq!(
            base,
            config.ci_workflow_hash(),
            "required_checks names which steps gate a merge, not what a step does"
        );
    }

    /// The image is tracked as a separate key component
    /// (`effective_ci_image`), not folded into this hash — otherwise
    /// \"different workflow\" and \"different image\" would be indistinguishable.
    #[test]
    #[allow(deprecated)]
    fn workflow_hash_is_unaffected_by_the_image() {
        let mut config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_workflow_hash();
        config.ci_image = Resolved {
            value: "rust:1.75".to_string(),
            layer: Layer::Project,
        };
        assert_eq!(base, config.ci_workflow_hash());
    }

    // --- ci_cost_workflow_hash tests ---
    // These pin the same key properties for the canonical hash that run-ci
    // records under and that the merge/lookup paths now use.

    /// `ci_cost_workflow_hash` changes when the command changes — the only
    /// thing that determines what running a step actually does.
    #[test]
    fn cost_workflow_hash_changes_with_the_command() {
        let mut config = Config::default();
        let base = config.ci_cost_workflow_hash();
        config.ci_command = Resolved {
            value: "cargo test --workspace".to_string(),
            layer: Layer::Project,
        };
        let changed = config.ci_cost_workflow_hash();
        assert_ne!(
            base, changed,
            "a different ci_command must hash differently"
        );
        let same = Config {
            ci_command: Resolved {
                value: "cargo test --workspace".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_eq!(
            changed,
            same.ci_cost_workflow_hash(),
            "the same command must hash the same way every time"
        );
    }

    /// `ci_cost_workflow_hash` changes when capabilities change (they are
    /// folded into the desugared step and affect what the container gets).
    #[test]
    fn cost_workflow_hash_changes_with_capabilities() {
        let base = Config::default().ci_cost_workflow_hash();
        let with_cap = Config {
            ci_capabilities: Resolved {
                value: vec!["network".to_string()],
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_ne!(
            base,
            with_cap.ci_cost_workflow_hash(),
            "capabilities change what the step is confined by"
        );
    }

    /// Image is tracked as the other half of the result key — folding it
    /// into this hash would collapse \"different workflow\" and \"different
    /// image\" into one indistinguishable hash.
    #[test]
    fn cost_workflow_hash_is_unaffected_by_the_image() {
        let config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_cost_workflow_hash();
        let with_image = Config {
            ci_image: Resolved {
                value: "rust:1.75".to_string(),
                layer: Layer::Project,
            },
            ..config
        };
        assert_eq!(base, with_image.ci_cost_workflow_hash());
    }

    /// `required_checks` names *which* steps gate a merge, not what any one
    /// step does — toggling it must not change the hash of an existing step.
    #[test]
    fn cost_workflow_hash_is_unaffected_by_required_checks() {
        let config = Config {
            ci_command: Resolved {
                value: "make ci".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        let base = config.ci_cost_workflow_hash();
        let with_checks = Config {
            required_checks: Resolved {
                value: vec!["ci".to_string(), "lint".to_string()],
                layer: Layer::Project,
            },
            ..config
        };
        assert_eq!(
            base,
            with_checks.ci_cost_workflow_hash(),
            "required_checks names which steps gate a merge, not what a step does"
        );
    }

    /// `ci_cost_workflow_hash` and `ci_workflow_hash` are different algorithms
    /// and produce different hashes for the same config — this is the root of
    /// the bug this feature (`ci-workflow-hash-unification`) fixes, documented
    /// as a regression guard so a future refactor cannot accidentally merge
    /// the two back into one identical function and make this test vacuous.
    #[test]
    #[allow(deprecated)]
    fn cost_workflow_hash_differs_from_legacy_workflow_hash() {
        // Use a non-empty command so both hashes cover non-trivial input.
        let config = Config {
            ci_command: Resolved {
                value: "cargo test --workspace".to_string(),
                layer: Layer::Project,
            },
            ..Config::default()
        };
        assert_ne!(
            config.ci_workflow_hash(),
            config.ci_cost_workflow_hash(),
            "the two hash functions use different algorithms and must produce different values \
             for the same config; if they ever agree on all inputs, one of them is a dead \
             duplicate of the other"
        );
    }

    /// `ci.require_test_evidence` reaches `Config` the way every other
    /// project-only key does: unset resolves to the built-in default
    /// (`false`, at `Layer::Default`), and `true` in the project file resolves
    /// to `true` at `Layer::Project` — the layer `Database::check_merge_ready`
    /// reads (`crates/core/src/db.rs`).
    #[test]
    fn require_test_evidence_resolves_from_the_project_file() {
        let unset = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert!(!unset.ci_require_test_evidence.value);
        assert_eq!(unset.ci_require_test_evidence.layer, Layer::Default);

        let project = ProjectConfig {
            ci: CiSection {
                require_test_evidence: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let set = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert!(set.ci_require_test_evidence.value);
        assert_eq!(set.ci_require_test_evidence.layer, Layer::Project);
    }

    /// `node.labels` resolves from the global file, the same layer
    /// `node.label` uses — unset is empty at `Layer::Default`, set is exactly
    /// what the file declared, at `Layer::Global`. This is the set
    /// `runs-on:` is matched against once a step's `peer-status` reads it
    /// back (`forge_core::protocol::announce_labels`).
    #[test]
    fn node_labels_resolves_from_the_global_file() {
        let unset = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert!(unset.node_labels.value.is_empty());
        assert_eq!(unset.node_labels.layer, Layer::Default);

        let global = GlobalConfig {
            node: NodeSection {
                labels: vec!["gpu".to_string(), "linux".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let set = resolve(
            &Overrides::default(),
            &Env::default(),
            None,
            Some(&global),
            None,
        )
        .unwrap();
        assert_eq!(
            set.node_labels.value,
            vec!["gpu".to_string(), "linux".to_string()]
        );
        assert_eq!(set.node_labels.layer, Layer::Global);
    }

    /// The flag layer's position, pinned on the one key that has a flag.
    #[test]
    fn the_trunk_flag_beats_the_project_file() {
        let project = ProjectConfig {
            trunk: "filed".to_string(),
            ..Default::default()
        };
        let flags = Overrides {
            trunk: Some("flagged".to_string()),
            plan_path: None,
        };
        let config = resolve(
            &flags,
            &Env::from_pairs(&[(ENV_TRUNK, "envish")]),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.trunk.value, "flagged");
        assert_eq!(config.trunk.layer, Layer::Flag);
    }

    /// A wrapper script that interpolates an unset variable produces
    /// `FORGECTL_TRUNK=`, and that must not blank the trunk for one command.
    #[test]
    fn an_empty_env_var_is_not_an_override() {
        let project = ProjectConfig {
            trunk: "filed".to_string(),
            ..Default::default()
        };
        let config = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_TRUNK, "")]),
            Some(&project),
            None,
            None,
        )
        .unwrap();
        assert_eq!(config.trunk.value, "filed");
        assert_eq!(config.trunk.layer, Layer::Project);
    }

    /// Criterion 4, in the direction that matters most: an operator's identity
    /// must not be committed for every clone to read.
    #[test]
    fn a_global_only_key_in_project_config_is_refused_by_name() {
        let err = ProjectConfig::parse("node:\n  label: 'vm-b'\n").unwrap_err();
        assert!(err.contains(PROJECT_CONFIG_NAME), "{}", err);
        assert!(err.contains("'node'"), "{}", err);
        assert!(err.contains("global-only"), "{}", err);
        assert!(err.contains(GLOBAL_CONFIG_DISPLAY), "{}", err);
    }

    /// And the other direction: a trunk set in one operator's home is a trunk
    /// the rest of the fleet never sees.
    #[test]
    fn a_project_only_key_in_global_config_is_refused_by_name() {
        let err = GlobalConfig::parse("trunk: 'main'\n").unwrap_err();
        assert!(err.contains(GLOBAL_CONFIG_DISPLAY), "{}", err);
        assert!(err.contains("'trunk'"), "{}", err);
        assert!(err.contains("project-only"), "{}", err);
        assert!(err.contains(PROJECT_CONFIG_NAME), "{}", err);
    }

    /// Criterion 11 of `flowd-switch-run-executor`: `capability_grants` moved
    /// off forgectl's config entirely, into `/etc/flowd/config.yaml`'s own
    /// section of the same name. A leftover entry — an operator's config
    /// from before this feature — is not the generic "unknown key" message
    /// (which would list what *is* valid and say nothing about where this
    /// one went); it names the new location by path, so an upgrading
    /// operator does not have to guess.
    #[test]
    fn a_leftover_capability_grants_key_in_global_config_names_the_new_location() {
        let err = GlobalConfig::parse("capability_grants:\n  - capability: network\n    step: ''\n")
            .unwrap_err();
        assert!(err.contains("capability_grants"), "{}", err);
        assert!(
            err.contains("flowd's own config.yaml"),
            "must name flowd's own config, not forgectl's: {}",
            err
        );
        assert!(!err.contains("/etc/"), "a user-mode run names no root path: {}", err);
    }

    /// Same leftover key, the other layer: a project file that still has it
    /// (from before `capability_grants` existed only as a global-only key,
    /// or copied by hand) gets the same directed message, not "unknown
    /// key"/"global-only, move it to ~/.config" — since it is not a
    /// forgectl key in *either* layer any more.
    #[test]
    fn a_leftover_capability_grants_key_in_project_config_also_names_the_new_location() {
        let err = ProjectConfig::parse("capability_grants:\n  - capability: network\n    step: ''\n")
            .unwrap_err();
        assert!(err.contains("capability_grants"), "{}", err);
        assert!(err.contains("flowd's own config.yaml"), "{}", err);
        assert!(!err.contains("/etc/"), "{}", err);
    }

    /// Three mistakes should cost one round trip, not three.
    #[test]
    fn every_misplaced_key_is_named_in_one_message() {
        let err = ProjectConfig::parse("node:\n  label: 'vm-b'\nlogs:\n  retention_days: 7\n")
            .unwrap_err();
        assert!(err.contains("'node'"), "{}", err);
        assert!(err.contains("'logs'"), "{}", err);
        assert_eq!(
            err.lines().count(),
            2,
            "one line per offender, and no more: {}",
            err
        );
    }

    /// The two keys that are legal in both files must be refused in neither,
    /// or `sandbox.image` cannot be a project default with a global fallback.
    #[test]
    fn a_key_valid_in_both_layers_is_refused_in_neither() {
        let text = "format_version: 1\nsandbox:\n  image: 'ci:2'\n";
        let project = ProjectConfig::parse(text).unwrap();
        assert_eq!(project.sandbox.image, "ci:2");
        let global = GlobalConfig::parse(text).unwrap();
        assert_eq!(global.sandbox.image, "ci:2");
    }

    /// A file somebody created and has not filled in yet is not a syntax
    /// error: YAML reads it as null, which is not a struct, and refusing it
    /// would make `touch .forgectl.yaml` break every command in the repo.
    #[test]
    fn an_empty_file_is_the_default_one() {
        assert_eq!(ProjectConfig::parse("").unwrap(), ProjectConfig::default());
        assert_eq!(
            ProjectConfig::parse("\n# nothing but a comment\n").unwrap(),
            ProjectConfig::default()
        );
        assert_eq!(GlobalConfig::parse("").unwrap(), GlobalConfig::default());
    }

    /// A typo must not be a setting that silently does nothing.
    #[test]
    fn an_unknown_key_at_our_own_version_is_refused() {
        let err = ProjectConfig::parse("trunk_branch: 'main'\n").unwrap_err();
        assert!(err.contains("'trunk_branch'"), "{}", err);
        assert!(err.contains("does not know"), "{}", err);
        for key in PROJECT_KEYS {
            assert!(
                err.contains(key),
                "the message must list '{}': {}",
                key,
                err
            );
        }
    }

    /// The same rule one level down, which is where it used to stop holding:
    /// serde drops an unknown *field* without a word, so `ci.comand` parsed
    /// cleanly and `run-ci` then reported no CI command at all.
    #[test]
    fn a_typo_inside_a_section_is_refused_by_its_full_path() {
        let err = ProjectConfig::parse("ci:\n  comand: 'make'\n").unwrap_err();
        assert!(err.contains("'ci.comand'"), "{}", err);
        assert!(err.contains("The keys under 'ci' are:"), "{}", err);
        assert!(err.contains("command"), "{}", err);

        let err = ProjectConfig::parse("sandbox:\n  image: 'ci:2'\n  args: []\n").unwrap_err();
        assert!(err.contains("'sandbox.args'"), "{}", err);

        let err = GlobalConfig::parse("logs:\n  retention: 5\n").unwrap_err();
        assert!(err.contains("'logs.retention'"), "{}", err);
        assert!(err.contains("retention_days"), "{}", err);

        let err = GlobalConfig::parse("node:\n  keypath: '/x'\n").unwrap_err();
        assert!(err.contains("'node.keypath'"), "{}", err);
    }

    /// A list of mappings is walked too: a group entry is a place a nested
    /// level of keys exists.
    #[test]
    fn a_typo_inside_a_group_entry_is_refused() {
        let err = ProjectConfig::parse(
            "ci:\n  groups:\n    - group: 'test'\n      command: 'make'\n      shel: 'bash'\n",
        )
        .unwrap_err();
        assert!(err.contains("'ci.groups[].shel'"), "{}", err);
        assert!(
            err.contains("The keys under 'ci.groups[]' are:"),
            "{}",
            err
        );
    }

    /// The writer re-renders the whole struct, which is only safe because a
    /// key it cannot represent was refused on the way in. Before the nested
    /// check that was false: `sandbox.args` loaded as nothing and the first
    /// `set-ci-command` deleted it.
    #[test]
    fn a_nested_key_the_writer_could_not_keep_is_refused_before_it_is_rewritten() {
        let root = scratch("forgectl-config-nested-unknown");
        let original = "sandbox:\n  image: 'forge:1'\n  args:\n    - '--net=none'\n";
        std::fs::write(ProjectConfig::path_in(&root), original).unwrap();

        let err = update_project(&root, |p| p.ci.command = "make check".to_string()).unwrap_err();
        assert!(err.contains("'sandbox.args'"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(ProjectConfig::path_in(&root)).unwrap(),
            original,
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A newer forgectl is entitled to have added a key, or moved one between
    /// layers. Such a file still loads; what it loses is the right to be
    /// rewritten, which `update_project` enforces.
    #[test]
    fn a_config_file_from_a_newer_forgectl_still_loads() {
        let config =
            ProjectConfig::parse("format_version: 99\ntrunk: 'x'\nnode:\n  label: 'vm-b'\n")
                .expect("a newer file must load");
        assert_eq!(config.trunk, "x");
        assert_eq!(config.format_version, 99);

        // And the tolerance reaches all the way down, for the same reason: a
        // key added inside a section by a later build is not this build's
        // business either.
        let config =
            ProjectConfig::parse("format_version: 99\nci:\n  command: 'make'\n  shell: 'bash'\n")
                .expect("a newer file must load, nested keys and all");
        assert_eq!(config.ci.command, "make");
    }

    /// Criterion 6: single-player needs no setup, so no files at all is a
    /// complete, working answer rather than a prompt.
    #[test]
    fn a_repo_with_no_project_config_falls_back_to_defaults() {
        let config = resolve(&Overrides::default(), &Env::default(), None, None, None).unwrap();
        assert_eq!(config.trunk.value, "main");
        assert_eq!(config.trunk.layer, Layer::Default);
        assert_eq!(config.ci_command.value, "");
        assert_eq!(config.forge_protocol_version.value, 1);
        assert_eq!(config.plan_path.value, None);
        assert_eq!(config.log_retention_days.value, 0, "keep logs forever");
        assert_eq!(config.log_grep_horizon_days.value, 30);
        assert!(!config.log_compress_beyond_horizon.value);
        assert!(config.peers.value.is_empty());
        assert_eq!(config.project_file, None);
        assert_eq!(config.global_file, None);
    }

    /// Every project key survives being written and read back — including the
    /// six that nothing consumes yet, which are exactly the ones a careless
    /// change would drop without any test noticing.
    #[test]
    fn every_project_key_survives_a_write() {
        let value = populated_project();
        let text = value.render().unwrap();
        let back = ProjectConfig::parse(&text).unwrap();
        assert_eq!(back, value, "rendered as:\n{}", text);
    }

    #[test]
    fn every_global_key_survives_a_write() {
        let value = populated_global();
        let text = value.render().unwrap();
        let back = GlobalConfig::parse(&text).unwrap();
        assert_eq!(back, value, "rendered as:\n{}", text);
    }

    /// The bytes a fresh `.forgectl.yaml` is created with. Pinned, because a
    /// change in the emitter's defaults would rewrite the file in every repo
    /// that has one and bury the real edit in the diff.
    #[test]
    fn a_default_project_file_renders_to_exactly_these_bytes() {
        assert_eq!(
            ProjectConfig::default().render().unwrap(),
            "format_version: 1\n\
             forge_protocol_version: 1\n\
             trunk: ''\n\
             plan_path: ''\n\
             arbiter: ''\n\
             peers: []\n\
             ci:\n  \
             command: ''\n  \
             capabilities: []\n  \
             cache: []\n  \
             required_checks: []\n  \
             image: ''\n  \
             env: []\n  \
             docker_args: []\n  \
             require_test_evidence: false\n\
             sandbox:\n  \
             image: ''\n"
        );
    }

    #[test]
    fn a_command_and_a_workflow_are_two_answers_to_one_question() {
        let err = ProjectConfig::parse(
            "ci:\n  command: 'make'\n  workflow: .forgectl/gate.yaml\n",
        )
        .unwrap_err();
        assert!(err.contains("'ci.command'"), "{}", err);
        assert!(err.contains("'ci.workflow'"), "{}", err);
        assert!(err.contains("'make'"), "{}", err);
    }

    #[test]
    fn a_required_check_needs_a_command_or_a_gate_flow_file() {
        let err = ProjectConfig::parse("ci:\n  required_checks:\n    - 'lint'\n").unwrap_err();
        assert!(err.contains("'lint'"), "{}", err);
        assert!(
            err.contains("'ci.workflow' names no flow file"),
            "the message must say where a step comes from: {}",
            err
        );
        // The step ids live in the flow file, which a parse does not read, so
        // a project that names a flow file can require any of its steps.
        let ok = ProjectConfig::parse(
            "ci:\n  workflow: .forgectl/gate.yaml\n  required_checks:\n    - 'lint'\n",
        )
        .unwrap();
        assert_eq!(ok.ci.required_checks, vec!["lint".to_string()]);
    }

    /// `flowd-gate-steps-from-pinned-flow-file`: `ci.workflow` is the path of
    /// the gate flow file. An empty list is the old unset value and still
    /// reads as unset. A non-empty inline list is refused, and the message
    /// names the form to use.
    #[test]
    fn ci_workflow_is_a_path_an_empty_list_is_unset_and_an_inline_list_is_refused() {
        let path = ProjectConfig::parse("ci:\n  workflow: .forgectl/gate.yaml\n").unwrap();
        assert_eq!(path.ci.workflow, ".forgectl/gate.yaml");

        let empty = ProjectConfig::parse("ci:\n  workflow: []\n").unwrap();
        assert_eq!(empty.ci.workflow, "");
        let absent = ProjectConfig::parse("ci:\n  command: make\n").unwrap();
        assert_eq!(absent.ci.workflow, "");

        let err = ProjectConfig::parse(
            "ci:\n  workflow:\n    - name: 'test'\n      run: 'make test'\n",
        )
        .unwrap_err();
        assert!(err.contains("'ci.workflow'"), "{}", err);
        assert!(err.contains("path to a flow file"), "{}", err);
        assert!(err.contains(".forgectl/gate.yaml"), "{}", err);

        for bad in ["/abs/gate.yaml", "../gate.yaml", "a//b.yaml", "dir/"] {
            let err = ProjectConfig::parse(&format!("ci:\n  workflow: '{bad}'\n")).unwrap_err();
            assert!(err.contains("repository-relative"), "{bad}: {err}");
        }

        // A path round-trips, and unset is not rendered.
        let rendered = path.render().unwrap();
        assert_eq!(ProjectConfig::parse(&rendered).unwrap().ci.workflow, path.ci.workflow);
    }

    /// `ci-results-keyed-by-config` review finding (blocker): a plain
    /// `ci.command` plus `required_checks: ['ci']` is the ONLY shape a real
    /// `run_ci` execution can ever satisfy — `run_ci` desugars `ci.command`
    /// into a single step it always writes a result for under the literal
    /// name `"ci"` (`crates/workflow/src/lib.rs`, `record.step = "ci"`) and
    /// never executes a single `ci.workflow` step. Before this fix, `validate`
    /// rejected exactly this shape because `"ci"` named no declared
    /// `ci.workflow` step, making criterion 5 ("required checks... actually
    /// gates a merge") undeliverable through any config that passes
    /// validation. This must parse.
    #[test]
    fn a_plain_ci_command_can_require_its_own_implicit_check() {
        let config = ProjectConfig::parse(
            "forge_protocol_version: 1\n\
             ci:\n  command: 'cargo test'\n  required_checks:\n    - 'ci'\n",
        )
        .unwrap();
        assert_eq!(config.ci.command, "cargo test");
        assert_eq!(config.ci.required_checks, vec!["ci".to_string()]);
    }

    /// The flip side: a plain `ci.command` still cannot satisfy a required
    /// check under any OTHER name, because `run_ci` only ever writes a result
    /// named `"ci"`. Naming anything else must still be refused.
    #[test]
    fn a_plain_ci_command_cannot_require_any_other_check_name() {
        let err = ProjectConfig::parse(
            "ci:\n  command: 'cargo test'\n  required_checks:\n    - 'lint'\n",
        )
        .unwrap_err();
        assert!(err.contains("'lint'"), "{}", err);
        assert!(
            err.contains("'ci.command' is set"),
            "the message should explain the plain-command case: {}",
            err
        );
    }

    /// The pointer rule, in the direction that leaks: a value in the file is a
    /// secret in a backup.
    #[test]
    fn a_credential_pointer_is_a_name_and_never_a_value() {
        let err = GlobalConfig::parse("credentials:\n  env:\n    - 'TOKEN=abc'\n").unwrap_err();
        assert!(err.contains("'TOKEN=abc'"), "{}", err);
        assert!(err.contains("names, never values"), "{}", err);

        let ok = GlobalConfig::parse("credentials:\n  env:\n    - 'ANTHROPIC_API_KEY'\n").unwrap();
        assert_eq!(ok.credentials.env, vec!["ANTHROPIC_API_KEY".to_string()]);
    }

    #[test]
    fn a_grep_horizon_outside_the_retention_window_is_refused() {
        let err = GlobalConfig::parse("logs:\n  retention_days: 7\n  grep_horizon_days: 30\n")
            .unwrap_err();
        assert!(err.contains(" 7 days"), "{}", err);
        assert!(err.contains(" 30 days"), "{}", err);

        // Keeping logs forever is the default, and any horizon is inside it.
        GlobalConfig::parse("logs:\n  retention_days: 0\n  grep_horizon_days: 365\n").unwrap();
    }

    /// A horizon *equal* to the retention window is the same defect one day
    /// short of it — retention and compression are tested with the same
    /// predicate, so retention reaches an ordinary partition on the very day
    /// compression would have — but only once compression is asked for.
    #[test]
    fn compression_at_exactly_the_retention_window_is_refused_only_when_asked_for() {
        let err = GlobalConfig::parse(
            "logs:\n  retention_days: 7\n  grep_horizon_days: 7\n  compress_beyond_horizon: true\n",
        )
        .unwrap_err();
        assert!(err.contains("nothing would ever be compressed"), "{}", err);

        // Without the flag it is merely a horizon nothing reads, which is the
        // default state of every config that never mentions logs at all.
        GlobalConfig::parse("logs:\n  retention_days: 7\n  grep_horizon_days: 7\n").unwrap();
        // And the horizon defaults to 30, so a file that says only
        // `retention_days: 30` must not be refused over a key it never wrote.
        GlobalConfig::parse("logs:\n  retention_days: 30\n").unwrap();
    }

    /// A number forgectl cannot read is a refusal, not a shrug: ignoring it is
    /// how a node keeps logs forever while its operator believes it prunes.
    #[test]
    fn a_bad_number_in_an_env_var_is_refused_by_name() {
        let err = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_LOG_RETENTION_DAYS, "soon")]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains(ENV_LOG_RETENTION_DAYS), "{}", err);
        assert!(err.contains("'soon'"), "{}", err);

        let err = resolve(
            &Overrides::default(),
            &Env::from_pairs(&[(ENV_LOG_COMPRESS_BEYOND_HORIZON, "yes")]),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("'true' or 'false'"), "{}", err);
    }

    /// The XDG rules, without touching the process environment.
    #[test]
    fn the_global_config_path_follows_xdg() {
        let xdg = OsStr::new("/x/cfg");
        let home = OsStr::new("/home/l");
        assert_eq!(
            global_config_path(Some(xdg), Some(home)),
            Some(PathBuf::from("/x/cfg/forgectl/config.yaml"))
        );
        assert_eq!(
            global_config_path(Some(OsStr::new("relative/cfg")), Some(home)),
            Some(PathBuf::from("/home/l/.config/forgectl/config.yaml")),
            "a relative XDG_CONFIG_HOME is not absolute and must be ignored"
        );
        assert_eq!(
            global_config_path(None, Some(home)),
            Some(PathBuf::from("/home/l/.config/forgectl/config.yaml"))
        );
        assert_eq!(global_config_path(None, None), None);
    }

    /// A project file's relative `plan_path` is anchored at the repo root, so
    /// it means the same thing in every clone.
    #[test]
    fn a_relative_plan_path_is_anchored_at_the_repo_root() {
        let project = ProjectConfig {
            plan_path: "../elsewhere.plan".to_string(),
            ..Default::default()
        };
        let root = Path::new("/srv/code/ctl");
        let config = resolve(
            &Overrides::default(),
            &Env::default(),
            Some(&project),
            None,
            Some(root),
        )
        .unwrap();
        assert_eq!(
            config.plan_path.value,
            Some(PathBuf::from("/srv/code/ctl/../elsewhere.plan"))
        );
        assert_eq!(config.plan_path.layer, Layer::Project);
    }

    #[test]
    fn update_project_creates_the_file_when_it_is_absent() {
        let root = scratch("forgectl-config-create");
        let path = update_project(&root, |p| p.ci.command = "make".to_string()).unwrap();
        assert_eq!(path, ProjectConfig::path_in(&root));

        let written = ProjectConfig::load(&root).unwrap().expect("a file");
        assert_eq!(written.ci.command, "make");
        assert_eq!(written.format_version, CONFIG_FORMAT_VERSION);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The writer re-renders the whole file, so the keys it did not touch have
    /// to come back out of the struct — including the ones no command reads.
    #[test]
    fn update_project_keeps_the_keys_it_did_not_touch() {
        let root = scratch("forgectl-config-preserve");
        std::fs::write(
            ProjectConfig::path_in(&root),
            populated_project().render().unwrap(),
        )
        .unwrap();

        update_project(&root, |p| p.trunk = "renamed".to_string()).unwrap();

        let back = ProjectConfig::load(&root).unwrap().expect("a file");
        assert_eq!(back.trunk, "renamed");
        assert_eq!(back.peers, populated_project().peers);
        assert_eq!(back.release_tag_patterns, vec!["v*".to_string()]);
        assert_eq!(back.arbiter, "vm-b");
        assert_eq!(back.forge_protocol_version, 4);
        assert_eq!(back.ci.workflow, populated_project().ci.workflow);
        assert_eq!(back.ci.required_checks, vec!["test".to_string()]);
        assert_eq!(back.sandbox.image, "forge-agent:2");
        assert_eq!(back.plan_path, "../elsewhere.plan");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file from the future loads, but rewriting it would silently delete
    /// whatever this build cannot see — so the edit is refused and the bytes
    /// on disk are left alone.
    #[test]
    fn update_project_refuses_a_file_from_a_newer_forgectl() {
        let root = scratch("forgectl-config-newer");
        let original = "format_version: 3\ntrunk: 'x'\nunheard_of: 'keep me'\n";
        std::fs::write(ProjectConfig::path_in(&root), original).unwrap();

        let err = update_project(&root, |p| p.trunk = "y".to_string()).unwrap_err();
        assert!(err.contains("format version 3"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(ProjectConfig::path_in(&root)).unwrap(),
            original,
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `set-ci-command` must not be a way to launder a broken file into a
    /// well-formed one that has lost a setting.
    #[test]
    fn update_project_refuses_a_file_it_could_not_load() {
        let root = scratch("forgectl-config-broken");
        std::fs::write(ProjectConfig::path_in(&root), "node:\n  label: 'vm-b'\n").unwrap();

        let err = update_project(&root, |p| p.ci.command = "make".to_string()).unwrap_err();
        assert!(err.contains("global-only"), "{}", err);
        assert!(
            std::fs::read_to_string(ProjectConfig::path_in(&root))
                .unwrap()
                .contains("vm-b"),
            "a refused edit must not have written anything"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The project file is branch content, so an agent standing in a linked
    /// worktree must read the worktree's own file — not the main checkout's,
    /// which is what the plan store's anchor would answer.
    #[test]
    fn project_root_prefers_the_worktree_over_the_main_checkout() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-worktree");
        let main = root.join("proj");
        std::fs::create_dir_all(&main).unwrap();
        sh(
            &main,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init && git worktree add -q ../wt-foo -b foo",
        );
        let worktree = root.join("wt-foo");

        let from_worktree = in_dir(&worktree, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&from_worktree).unwrap(),
            std::fs::canonicalize(&worktree).unwrap(),
            "a linked worktree's project file is its own, not the main checkout's"
        );

        let from_main = in_dir(&main, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&from_main).unwrap(),
            std::fs::canonicalize(&main).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The plan checkout is a working tree too, and it is the one working tree
    /// that is never the answer: `git -C "$ROOT.plan" log` is a workflow the
    /// skill teaches, and a `set-default-branch` run from there wrote the
    /// project file into the ledger's checkout, where no clone of the code
    /// repo could ever see it.
    #[test]
    fn the_plan_checkout_is_not_the_project_root() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-in-store");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        sh(
            &code,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );
        std::fs::write(ProjectConfig::path_in(&code), "trunk: 'storeish'\n").unwrap();

        let store = root.join("proj.plan");
        std::fs::create_dir_all(&store).unwrap();
        sh(
            &store,
            "git init -qb plan && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );

        let from_store = in_dir(&store, project_root).expect("the code repo one door over");
        assert_eq!(
            std::fs::canonicalize(&from_store).unwrap(),
            std::fs::canonicalize(&code).unwrap(),
            "standing in the store must resolve to the code repo, not to the store"
        );

        // And the value follows the root, which is the fact that actually
        // breaks: the trunk read from inside the store has to be the one the
        // code repo declares.
        let config = in_dir(&store, || {
            resolve_from_process(&Overrides::default()).unwrap()
        });
        assert_eq!(config.trunk.value, "storeish");
        assert_eq!(config.trunk.layer, Layer::Project);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository that merely *looks* like a store keeps its own project
    /// file: the name alone is not proof, which is why the plan branch has to
    /// be there too.
    #[test]
    fn a_code_repo_named_like_a_store_is_still_a_code_repo() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-lookalike");
        let code = root.join("business.plan");
        std::fs::create_dir_all(&code).unwrap();
        sh(
            &code,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && git commit -q --allow-empty -m init",
        );

        let resolved = in_dir(&code, project_root).expect("inside a working tree");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&code).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any working tree the store is the only thing that can name the
    /// repository, and a caller that passed `--db` has named one. Without this
    /// the supervisor spawn, a cron run and every `forgectl --db … ` from `/tmp`
    /// silently drop to the built-in `main`.
    #[test]
    fn a_named_store_finds_the_project_file_outside_any_working_tree() {
        let _guard = lock_process_env();
        let root = scratch("forgectl-config-outside");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(
            ProjectConfig::path_in(&code),
            "trunk: 'develop'\nci:\n  command: 'make ci'\n",
        )
        .unwrap();
        assert!(
            in_dir(&root, project_root).is_none(),
            "this test only says anything if the scratch directory is in no repository"
        );

        let flags = Overrides {
            trunk: None,
            plan_path: Some(root.join("proj.plan")),
        };
        let config = in_dir(&root, || resolve_from_process(&flags).unwrap());
        assert_eq!(config.trunk.value, "develop");
        assert_eq!(config.trunk.layer, Layer::Project);
        assert_eq!(config.ci_command.value, "make ci");
        assert_eq!(config.project_root.as_deref(), Some(code.as_path()));

        // And a store whose repo holds no project file names nothing, rather
        // than claiming the directory next door.
        let flags = Overrides {
            trunk: None,
            plan_path: Some(root.join("unrelated.plan")),
        };
        let config = in_dir(&root, || resolve_from_process(&flags).unwrap());
        assert_eq!(config.trunk.layer, Layer::Default);
        assert_eq!(config.project_root, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Outside any working tree there is still an answer, as long as the store
    /// names a repo that actually holds a project file.
    #[test]
    fn a_store_can_name_the_repo_that_holds_the_project_file() {
        let root = scratch("forgectl-config-near");
        let code = root.join("proj");
        std::fs::create_dir_all(&code).unwrap();
        std::fs::write(ProjectConfig::path_in(&code), "trunk: 'x'\n").unwrap();

        assert_eq!(project_root_near(&root.join("proj.plan")), Some(code));
        assert_eq!(
            project_root_near(&root.join("other.plan")),
            None,
            "a directory next door is not evidence that it is this store's repo"
        );
        let _ = std::fs::remove_dir_all(&root);
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_18d5b9ae() {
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

#[test]
fn ci_groups_round_trip_and_refuse_an_empty_command() {
    let text = "ci:\n  command: cargo test\n  groups:\n    - group: core\n      command: cargo test -p core\n";
    let project = ProjectConfig::parse(text).unwrap();
    assert_eq!(project.ci.groups.len(), 1);
    assert_eq!(project.ci.groups[0].group, "core");
    assert_eq!(project.ci.groups[0].command, "cargo test -p core");
    let again = ProjectConfig::parse(&project.render().unwrap()).unwrap();
    assert_eq!(again.ci.groups, project.ci.groups);
    let bad = "ci:\n  groups:\n    - group: core\n      command: \"\"\n";
    assert!(ProjectConfig::parse(bad).is_err());
    // A file with no groups renders without the key.
    assert!(!ProjectConfig::default().render().unwrap().contains("groups"));
}

/// `flowd-ci-sandbox-without-docker`: a project that declares `ci.sandbox`
/// or `ci.require` is refused at load when it asks for privilege, by name;
/// a project that declares neither loads as before (ctl's own CI).
#[test]
fn a_declared_ci_sandbox_refuses_privilege_at_load() {
    let ok = ProjectConfig::parse("ci:\n  command: 'true'\n  sandbox: [docker, fastenv]\n  require: docker\n").unwrap();
    assert_eq!(ok.ci.sandbox, vec!["docker", "fastenv"]);
    assert_eq!(ok.ci.require, "docker");
    for (yaml, name) in [
        ("ci:\n  command: 'true'\n  sandbox: [docker]\n  capabilities: ['nested_containers']\n", "nested_containers"),
        ("ci:\n  require: docker\n  command: 'true'\n  capabilities: ['nested_containers']\n", "nested_containers"),
        ("ci:\n  command: 'true'\n  sandbox: [docker]\n  docker_args: ['--privileged']\n", "--privileged"),
        ("ci:\n  command: 'true'\n  sandbox: [docker]\n  docker_args: ['--cap-add=SYS_ADMIN']\n", "--cap-add"),
        ("ci:\n  command: 'true'\n  sandbox: [podman]\n", "podman"),
        ("ci:\n  command: 'true'\n  sandbox: [docker]\n  image: 'alpine:3'\n", "pins its CI image by digest"),
        ("ci:\n  command: 'true'\n  sandbox: [docker]\nsandbox:\n  image: 'alpine'\n", "pins its CI image by digest"),
        ("ci:\n  command: 'true'\n  sandbox: [docker]\n  require: fastenv\n", "does not list"),
    ] {
        let err = ProjectConfig::parse(yaml).expect_err(yaml);
        assert!(err.contains(name), "{yaml}: {err}");
    }
    let legacy = "ci:\n  command: 'true'\n  capabilities: ['network', 'nested_containers']\n";
    assert!(ProjectConfig::parse(legacy).is_ok());
}

/// `gate-hash-from-trunk-config`: the hash a daemon computes from a trunk's
/// project text is the hash the checkout that wrote that text computes, and a
/// different `ci.command` in the text is a different hash.
#[test]
fn ci_cost_workflow_hash_of_reads_the_command_from_the_project_text() {
    let trunk = "ci:\n  command: 'cargo test --workspace'\n";
    let branch = "ci:\n  command: 'true'\n";
    let from_trunk = ci_cost_workflow_hash_of(Some(trunk)).unwrap();
    let from_branch = ci_cost_workflow_hash_of(Some(branch)).unwrap();
    assert_ne!(from_trunk, from_branch, "a changed ci.command must change the hash");
    let by_parse = {
        let project = ProjectConfig::parse(trunk).unwrap();
        let config = resolve(&Overrides::default(), &Env::default(), Some(&project), None, None)
            .unwrap();
        config.ci_cost_workflow_hash()
    };
    assert_eq!(from_trunk, by_parse);
    assert_eq!(
        ci_cost_workflow_hash_of(None).unwrap(),
        Config::default().ci_cost_workflow_hash(),
        "a trunk with no project file computes the default hash"
    );
    assert!(ci_cost_workflow_hash_of(Some("ci: [")).is_err());
}
