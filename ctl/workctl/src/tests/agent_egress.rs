    // `workctl-agent-egress-proxy`: the claude agent's egress path. Shares
    // `docker_sandbox` with `agent_sandbox.rs` through the one `mod tests`
    // these files are included into.

    fn claude_login_home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("workctl-egress-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#,
        )
        .unwrap();
        home
    }

    fn claude_apply(
        config: &forge_core::SandboxConfig,
        home: &Path,
        provision: &ProvisionEgress<'_>,
    ) -> Result<forge_core::SandboxConfig, String> {
        let profile = forge_agent::presets::auth_profile("claude").unwrap();
        let home = home.display().to_string();
        apply_login_with(config, &profile, &move |n| (n == "HOME").then(|| home.clone()), provision)
    }

    /// `workctl-agent-egress-proxy`: `workctl sandbox set --image
    /// forge-agent-claude` leaves the network unset, and the claude login
    /// profile then gets workctl's own egress path — the internal network
    /// for its host set, bound to the proxy plan — not `none` and not an
    /// open bridge.
    #[test]
    fn an_unset_network_gives_the_claude_agent_the_provisioned_egress_path() {
        let home = claude_login_home("set");
        let scoped = claude_apply(&docker_sandbox("forge-agent-claude"), &home, &fake_egress).unwrap();
        let hosts = forge_agent::presets::auth_profile("claude").unwrap().egress_hosts;
        assert_eq!(scoped.network, forge_sandbox::egress_proxy::egress_network_name(&hosts));
        assert_eq!(effective_network(&scoped), scoped.network);
        let args = scoped.docker_args.join(" ");
        assert!(args.contains("HTTPS_PROXY=http://172.30.0.1:40000"), "{args}");
        assert!(args.contains("--dns=172.30.0.1"), "{args}");
        assert!(args.contains("forge.egress-policy=fnv1a64:"), "{args}");
        assert!(args.contains("forge.egress-allow=api.anthropic.com"), "{args}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The defeat run: with the proxy gone, or a network no proxy is bound
    /// to, the login-profile network check refuses the sandbox. `none`
    /// stays a deliberate choice and is not provisioned.
    #[test]
    fn without_the_proxy_the_login_profile_network_check_refuses() {
        let home = claude_login_home("defeat");
        let no_proxy = |_: &[String]| -> Result<_, String> { Err("cannot listen for the egress proxy".into()) };
        let err = claude_apply(&docker_sandbox("forge-agent-claude"), &home, &no_proxy).unwrap_err();
        assert!(err.contains("egress proxy"), "{err}");

        let mut unbound = docker_sandbox("forge-agent-claude");
        unbound.network = "some-user-network".into();
        let err = claude_apply(&unbound, &home, &fake_egress).unwrap_err();
        assert!(err.contains("not bound to an egress policy proxy"), "{err}");

        let mut bridge = docker_sandbox("forge-agent-claude");
        bridge.network = "bridge".into();
        let err = claude_apply(&bridge, &home, &fake_egress).unwrap_err();
        assert!(err.contains("limits egress to"), "{err}");

        let mut none = docker_sandbox("forge-agent-claude");
        none.network = "none".into();
        let scoped = claude_apply(&none, &home, &fake_egress).unwrap();
        assert_eq!(effective_network(&scoped), "none");
        assert!(!scoped.docker_args.join(" ").contains("HTTPS_PROXY"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A missing login refuses before any network or proxy is provisioned.
    #[test]
    fn a_missing_login_refuses_before_provisioning() {
        let home = claude_login_home("nologin");
        std::fs::remove_file(home.join(".claude/.credentials.json")).unwrap();
        let provisioned = std::cell::Cell::new(false);
        let watch = |h: &[String]| {
            provisioned.set(true);
            fake_egress(h)
        };
        let err = claude_apply(&docker_sandbox("forge-agent-claude"), &home, &watch).unwrap_err();
        assert!(err.contains("login not found"), "{err}");
        assert!(!provisioned.get());
        let _ = std::fs::remove_dir_all(&home);
    }

    // `workctl-sandbox-builds-rust`: package-registry hosts an operator adds
    // to the vendor login's allow list, and the host cargo registry mount.

    const CRATES_IO: [&str; 2] = ["index.crates.io", "static.crates.io"];

    fn with_crates_io(mut config: forge_core::SandboxConfig) -> forge_core::SandboxConfig {
        config.egress_hosts = CRATES_IO.iter().map(|h| h.to_string()).collect();
        config
    }

    /// The proxy is provisioned for the vendor's hosts plus the added ones,
    /// and the label and network name follow that set. Dropping the added
    /// hosts is the defeat run: the proxy then names the vendor hosts alone,
    /// so a CONNECT to a registry is answered 403.
    #[test]
    fn added_egress_hosts_widen_the_proxy_allow_list_and_nothing_else() {
        let home = claude_login_home("added");
        let seen = std::cell::RefCell::new(Vec::new());
        let watch = |h: &[String]| {
            seen.replace(h.to_vec());
            fake_egress(h)
        };
        let vendor = forge_agent::presets::auth_profile("claude").unwrap().egress_hosts;

        let scoped = claude_apply(&with_crates_io(docker_sandbox("forge-agent-claude")), &home, &watch).unwrap();
        let mut want = vendor.clone();
        want.extend(CRATES_IO.iter().map(|h| h.to_string()));
        assert_eq!(*seen.borrow(), want);
        assert_eq!(scoped.network, forge_sandbox::egress_proxy::egress_network_name(&want));
        let args = scoped.docker_args.join(" ");
        assert!(args.contains("index.crates.io,static.crates.io"), "{args}");

        // A name given twice, or in another case, is one host.
        let mut dup = with_crates_io(docker_sandbox("forge-agent-claude"));
        dup.egress_hosts.push("API.anthropic.com".into());
        claude_apply(&dup, &home, &watch).unwrap();
        assert_eq!(*seen.borrow(), want);

        let tunnels = |hosts: &[String], target: &str| {
            let allowed = forge_sandbox::egress_proxy::normalize_hosts(hosts);
            let head = format!("CONNECT {target}:443 HTTP/1.1\r\n\r\n");
            matches!(
                forge_sandbox::egress_proxy::decide(&head, &allowed),
                forge_sandbox::egress_proxy::Decision::Tunnel(_)
            )
        };
        assert!(tunnels(&want, "index.crates.io"));
        assert!(!tunnels(&want, "registry.npmjs.org"), "an unnamed host must stay refused");

        claude_apply(&docker_sandbox("forge-agent-claude"), &home, &watch).unwrap();
        assert_eq!(*seen.borrow(), vendor);
        assert!(
            !tunnels(&vendor, "index.crates.io"),
            "a registry the operator did not add must stay refused"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `sandbox set --egress-host` stores bare names, normalized, and refuses
    /// anything the proxy could never match.
    #[test]
    fn sandbox_set_stores_added_hosts_and_refuses_a_url() {
        let set = |hosts: &[&str]| SandboxCommands::Set {
            image: "agent:1".into(),
            docker_args: Vec::new(),
            env: Vec::new(),
            network: None,
            cpus: None,
            memory: None,
            pids: None,
            nested_containers: false,
            egress_hosts: hosts.iter().map(|h| h.to_string()).collect(),
            cargo_registry: false,
            agent_backend: None,
        };
        let mut db = Database::new();
        assert!(execute_sandbox(&mut db, set(&["Index.Crates.IO.", "static.crates.io"])).is_dirty());
        assert_eq!(db.sandbox.egress_hosts, vec!["index.crates.io", "static.crates.io"]);
        for bad in ["https://index.crates.io", "index.crates.io:443", "*.crates.io", "localhost", ""] {
            let mut db = Database::new();
            assert!(!execute_sandbox(&mut db, set(&[bad])).is_dirty(), "{bad:?} was accepted");
            assert!(!db.sandbox.is_configured());
        }
    }

    /// The registry is mounted read-only under a private, writable
    /// CARGO_HOME; a config without one mounts nothing.
    #[test]
    fn the_cargo_registry_mounts_read_only_under_a_private_cargo_home() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-cargo-registry");
        let plain = docker_sandbox("agent:1");
        let argv = docker_wrapper(&plain, &wt).unwrap().join(" ");
        assert!(!argv.contains("CARGO_HOME="), "{argv}");

        let registry = repo.parent().unwrap().join("registry");
        std::fs::create_dir_all(&registry).unwrap();
        let config = forge_core::SandboxConfig {
            cargo_registry: registry.display().to_string(),
            ..plain
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        let joined = argv.join(" ");
        assert!(
            joined.contains(&format!("-v {}:/forge-cargo/registry:ro", registry.display())),
            "{joined}"
        );
        assert!(joined.contains("--tmpfs /forge-cargo:rw,exec,mode=1777"), "{joined}");
        assert!(joined.contains("-e CARGO_HOME=/forge-cargo"), "{joined}");
        // Every flag sits before the image.
        let image = argv.iter().position(|a| a == "agent:1").unwrap();
        assert!(argv.iter().position(|a| a == "CARGO_HOME=/forge-cargo").unwrap() < image);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `--cargo-registry` resolves `$CARGO_HOME/registry`, else
    /// `~/.cargo/registry`, and refuses one that does not exist.
    #[test]
    fn the_host_cargo_registry_follows_cargo_home_then_home() {
        let root = std::env::temp_dir().join(format!("workctl-cargo-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("ch/registry")).unwrap();
        std::fs::create_dir_all(root.join("home/.cargo/registry")).unwrap();
        let ch = root.join("ch").display().to_string();
        let home = root.join("home").display().to_string();
        let both = |n: &str| match n {
            "CARGO_HOME" => Some(ch.clone()),
            "HOME" => Some(home.clone()),
            _ => None,
        };
        assert_eq!(host_cargo_registry(&both).unwrap(), root.join("ch/registry").canonicalize().unwrap());
        let home_only = |n: &str| (n == "HOME").then(|| home.clone());
        assert_eq!(
            host_cargo_registry(&home_only).unwrap(),
            root.join("home/.cargo/registry").canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root.join("home/.cargo")).unwrap();
        let err = host_cargo_registry(&home_only).unwrap_err();
        assert!(err.contains("no cargo registry"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The test plan against the real internet, through the real path:
    /// `apply_login_with` provisions workctl's proxy, `docker_wrapper` adds
    /// the registry mount, and a `rust` container runs on the result.
    ///
    /// - With the crates.io hosts added, a CONNECT to `index.crates.io`
    ///   succeeds, one to `example.com` is refused, and `cargo fetch` works.
    /// - Defeat run: without them, `cargo fetch` fails inside the container.
    /// - With the host registry mounted and no registry egress, an offline
    ///   build of a crate the host already has succeeds.
    ///
    /// Run by hand: `cargo test -p workctl real_registry -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs internet, docker, the rust image and a host cargo registry holding cfg-if"]
    fn real_registry_egress_and_cargo_registry_mount() {
        let home = claude_login_home("real");
        let (repo, wt) = repo_with_worktree("workctl-sandbox-real-registry");
        let run = |config: &forge_core::SandboxConfig, script: &str| -> (bool, String) {
            let scoped = claude_apply(config, &home, &forge_sandbox::egress_proxy::provision).unwrap();
            let mut argv = docker_wrapper(&scoped, &wt).unwrap();
            argv.pop(); // {cmd}
            argv.extend(["sh".into(), "-c".into(), script.into()]);
            let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            eprintln!("--- {script}\n{text}");
            (out.status.success(), text)
        };
        // The private HOME is the one directory the container's uid owns.
        let project = "cd \"$HOME\" && cargo new -q --vcs none probe && cd probe \
                       && printf 'cfg-if = \"1\"\\n' >> Cargo.toml";
        let rust = docker_sandbox("rust:latest");

        let (ok, out) = run(
            &with_crates_io(rust.clone()),
            &format!(
                "curl -sS -m 10 -o /dev/null -w 'allowed=%{{http_code}}\\n' https://index.crates.io/config.json; \
                 curl -sS -m 10 -o /dev/null https://example.com 2>&1; echo other=$?; \
                 {project} && cargo fetch && echo fetched=ok"
            ),
        );
        assert!(ok, "{out}");
        assert!(out.contains("allowed=200"), "{out}");
        assert!(out.contains("403") && !out.contains("other=0"), "{out}");
        assert!(out.contains("fetched=ok"), "{out}");

        let (ok, out) = run(&rust, &format!("{project} && cargo fetch && echo fetched=ok"));
        assert!(!ok && !out.contains("fetched=ok"), "the defeat run fetched: {out}");

        let registry = host_cargo_registry(&forge_agent::credentials::process_env).unwrap();
        let mounted = forge_core::SandboxConfig {
            cargo_registry: registry.display().to_string(),
            ..rust
        };
        let (ok, out) = run(
            &mounted,
            &format!(
                "{project} && cargo generate-lockfile --offline && cargo build --offline -q \
                 && cargo build -q && echo built=ok"
            ),
        );
        assert!(ok && out.contains("built=ok"), "{out}");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `ctl-sandboxed-run-e2e-gate`'s second finding: `sandbox set` replaces
    /// the whole sandbox, and until this notice existed the two build grants
    /// went with it in silence. The wording is asserted here; the real
    /// binary's real output is asserted in `tests/e2e_sandbox_run.rs`.
    #[test]
    fn a_set_that_drops_a_stored_build_grant_says_what_it_removed_and_how_to_keep_it() {
        let stored = forge_core::SandboxConfig {
            egress_hosts: vec!["index.crates.io".into(), "static.crates.io".into()],
            cargo_registry: "/host/.cargo/registry".into(),
            ..docker_sandbox("agent:1")
        };
        // Canon's command minus the two build flags: what the operator ran.
        let bare = docker_sandbox("agent:1");
        let note = dropped_build_access_note(&stored, &bare).join("\n");
        assert!(note.contains("REMOVES build access"), "{note}");
        assert!(note.contains("index.crates.io, static.crates.io"), "{note}");
        assert!(note.contains("403 from the egress proxy"), "{note}");
        assert!(
            note.contains("--egress-host index.crates.io --egress-host static.crates.io"),
            "{note}"
        );
        assert!(note.contains("cargo registry removed: /host/.cargo/registry"), "{note}");
        assert!(note.contains("keep it: re-run with --cargo-registry"), "{note}");

        // One grant at a time: only the one actually dropped is named.
        let keeps_hosts = forge_core::SandboxConfig {
            egress_hosts: stored.egress_hosts.clone(),
            ..docker_sandbox("agent:1")
        };
        let note = dropped_build_access_note(&stored, &keeps_hosts).join("\n");
        assert!(!note.contains("egress hosts removed"), "{note}");
        assert!(note.contains("cargo registry removed"), "{note}");

        // Case and a trailing dot are the same host to `build_access`, so
        // re-stating canon's hosts in any spelling `set` accepts says nothing.
        let restated = forge_core::SandboxConfig {
            egress_hosts: vec!["Index.Crates.IO".into(), "static.crates.io".into()],
            cargo_registry: stored.cargo_registry.clone(),
            ..docker_sandbox("agent:1")
        };
        assert!(dropped_build_access_note(&stored, &restated).is_empty());
        // And a first-ever `set` has nothing to remove.
        assert!(dropped_build_access_note(&forge_core::SandboxConfig::default(), &stored).is_empty());
    }
