    // `workctl-vendor-login-profiles`: which login a vendor runs on. Shares
    // `docker_sandbox` with `loop_and_sandbox.rs` through the one `mod tests`
    // these files are included into.

    /// A registered vendor names its harness and login; an unregistered id
    /// is its own harness with no named login, so the id alone never picks
    /// a profile.
    #[test]
    fn a_registered_vendor_names_its_harness_and_login() {
        let mut db = forge_core::Database::new();
        db.vendor_register(
            "claude-sd",
            "claude",
            vec![],
            forge_core::PromptDelivery::Stdin,
            forge_core::VendorOutput::Text,
            None,
        )
        .unwrap();
        db.vendor_set_login(
            "claude-sd",
            Some("claude".to_string()),
            Some("claude-sd".to_string()),
        )
        .unwrap();
        assert_eq!(
            login_identity(&db, "claude-sd"),
            ("claude".to_string(), Some("claude-sd".to_string()))
        );
        assert_eq!(login_identity(&db, "claude"), ("claude".to_string(), None));
    }

    /// `workctl-vendor-login-profiles`: two claude vendors on one node, each
    /// naming its own login, mount their own host file under the same fixed
    /// config dir; a login that names no entry is refused by name.
    #[test]
    fn two_claude_vendors_mount_their_own_logins() {
        let base = std::env::temp_dir().join(format!("workctl-two-logins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let xdg = base.join("xdg");
        std::fs::create_dir_all(xdg.join("workctl")).unwrap();
        for dir in [".claude-sd", ".claude-lg"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
            std::fs::write(
                home.join(dir).join(".credentials.json"),
                r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#,
            )
            .unwrap();
        }
        std::fs::write(
            xdg.join("workctl/config.yaml"),
            "credentials:\n  claude-sd:\n    kind: file\n    path: ~/.claude-sd/.credentials.json\n  \
             claude-lg:\n    kind: file\n    path: ~/.claude-lg/.credentials.json\n",
        )
        .unwrap();
        let home_s = home.display().to_string();
        let xdg_s = xdg.display().to_string();
        let env = move |name: &str| match name {
            "HOME" => Some(home_s.clone()),
            "XDG_CONFIG_HOME" => Some(xdg_s.clone()),
            _ => None,
        };
        let config = docker_sandbox("agent:1");

        let sd = login_sandbox_config_with(&config, "claude", Some("claude-sd"), &env)
            .unwrap()
            .docker_args
            .join(" ");
        let lg = login_sandbox_config_with(&config, "claude", Some("claude-lg"), &env)
            .unwrap()
            .docker_args
            .join(" ");
        let mount = |dir: &str| {
            format!(
                "{}:/home/forge-login/.claude/.credentials.json:ro",
                home.join(dir).join(".credentials.json").display()
            )
        };
        assert!(sd.contains(&mount(".claude-sd")), "got: {}", sd);
        assert!(!sd.contains(&mount(".claude-lg")), "got: {}", sd);
        assert!(lg.contains(&mount(".claude-lg")), "got: {}", lg);
        assert!(!lg.contains(&mount(".claude-sd")), "got: {}", lg);
        for argv in [&sd, &lg] {
            assert!(argv.contains("CLAUDE_CONFIG_DIR=/home/forge-login/.claude"), "got: {}", argv);
        }

        let err = login_sandbox_config_with(&config, "claude", Some("claude-work"), &env).unwrap_err();
        assert!(err.contains("login profile claude-work"), "got: {}", err);
        let _ = std::fs::remove_dir_all(&base);
    }
