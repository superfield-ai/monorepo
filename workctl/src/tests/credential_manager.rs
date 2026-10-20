    // `workctl-credential-manager`: a login fetched from a credential manager
    // is mounted from the run's own login directory and removed with the run.
    // Shares `repo_with_worktree`/`docker_sandbox` with `loop_and_sandbox.rs`
    // through the one `mod tests` these files are included into.

    /// A loopback KV v2 double: one token, one secret, `Connection: close`.
    fn vault_double(token: &str, login_json: &str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let token = token.to_string();
        let body_ok = serde_json::json!({"data": {"data": {"credentials": login_json}}}).to_string();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let authed = head.lines().any(|l| l.to_ascii_lowercase().starts_with("x-vault-token:") && l.ends_with(&token));
                let (status, body) = if authed {
                    (200, body_ok.clone())
                } else {
                    (403, r#"{"errors":["permission denied"]}"#.to_string())
                };
                let _ = stream.write_all(
                    format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                );
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        address
    }

    /// `workctl-credential-manager` criterion 4, at the sandbox level: a
    /// login fetched from a manager is mounted from the run's own login
    /// directory under the shared git directory, never from HOME, the agent
    /// is told where it is, and dropping the run's lease removes it.
    #[test]
    fn a_managed_login_is_mounted_from_the_runs_login_directory_and_removed_after() {
        let (repo, wt) = repo_with_worktree("workctl-managed-login");
        let root = repo.parent().unwrap().to_path_buf();
        let home = root.join("home");
        let xdg = root.join("xdg");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(xdg.join("workctl")).unwrap();
        let address = vault_double("s.good", r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#);
        std::fs::write(
            xdg.join("workctl/config.yaml"),
            format!(
                "credentials:\n  claude:\n    kind: vault\n    address: {address}\n    mount: secret\n    path: agents/claude\n    auth:\n      method: token\n      token: s.good\n"
            ),
        )
        .unwrap();
        let home_s = home.display().to_string();
        let xdg_s = xdg.display().to_string();
        let env = move |name: &str| match name {
            "HOME" => Some(home_s.clone()),
            "XDG_CONFIG_HOME" => Some(xdg_s.clone()),
            _ => None,
        };

        let (scoped, lease) =
            login_sandbox_config_for_run(&docker_sandbox("agent:1"), "claude", None, &env, &wt).unwrap();
        let lease = lease.expect("a vault source yields a run lease");
        let expected_dir = repo.canonicalize().unwrap().join(".git").join(LOGIN_DIR);
        assert!(
            lease.path().starts_with(&expected_dir),
            "fetched login {} must sit under {}",
            lease.path().display(),
            expected_dir.display()
        );
        assert!(lease.path().is_file());
        let joined = scoped.docker_args.join(" ");
        assert!(
            joined.contains(&format!("-v {}:{}/.claude/.credentials.json:ro", lease.path().display(), forge_sandbox::LOGIN_HOME)),
            "got: {joined}"
        );
        assert!(joined.contains(&format!("-e CLAUDE_CONFIG_DIR={}/.claude", forge_sandbox::LOGIN_HOME)), "got: {joined}");
        assert!(!joined.contains(&home.display().to_string()), "HOME must not be mounted or consulted: {joined}");
        assert!(!home.join(".claude").exists(), "nothing may be written under HOME");

        let path = lease.path().to_path_buf();
        drop(lease);
        assert!(!path.exists(), "the fetched login must be removed when the run's lease drops");
        assert!(!path.parent().unwrap().exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Criterion 5: a manager that refuses stops the run before any file or
    /// argv exists, and the message names the source and the config file.
    #[test]
    fn a_refusing_manager_stops_the_run_naming_the_source() {
        let (repo, wt) = repo_with_worktree("workctl-managed-login-refused");
        let root = repo.parent().unwrap().to_path_buf();
        let xdg = root.join("xdg");
        std::fs::create_dir_all(xdg.join("workctl")).unwrap();
        let address = vault_double("s.good", "{}");
        std::fs::write(
            xdg.join("workctl/config.yaml"),
            format!(
                "credentials:\n  claude:\n    kind: vault\n    address: {address}\n    mount: secret\n    path: agents/claude\n    auth:\n      method: token\n      token: s.wrong\n"
            ),
        )
        .unwrap();
        let home_s = root.display().to_string();
        let xdg_s = xdg.display().to_string();
        let env = move |name: &str| match name {
            "HOME" => Some(home_s.clone()),
            "XDG_CONFIG_HOME" => Some(xdg_s.clone()),
            _ => None,
        };
        let err = login_sandbox_config_for_run(&docker_sandbox("agent:1"), "claude", None, &env, &wt).unwrap_err();
        assert!(err.contains(&format!("vault {address} secret/agents/claude#credentials")), "{err}");
        assert!(err.contains("refused the read (HTTP 403)"), "{err}");
        assert!(!repo.join(".git").join(LOGIN_DIR).exists(), "no login directory may be left behind");
        let _ = std::fs::remove_dir_all(&root);
    }

