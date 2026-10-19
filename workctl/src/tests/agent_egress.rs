    // `workctl-agent-egress-proxy`: the claude agent's egress path. Shares
    // `docker_sandbox` with `loop_and_sandbox.rs` through the one `mod tests`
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
