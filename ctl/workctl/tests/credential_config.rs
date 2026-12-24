//! `workctl-credential-config`, through the real `workctl` binary: where the
//! `claude` login is looked for is decided by
//! `${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml`, then
//! `$CLAUDE_CONFIG_DIR`, then `~/.claude` — and `work --dry-run` resolves it
//! the same way a dispatch does, refusing by name when it is missing.
//!
//! Every scenario runs the child with its own `HOME`, `XDG_CONFIG_HOME` and
//! `CLAUDE_CONFIG_DIR`, so nothing here reads the operator's real login.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workctl() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
}

fn forgectl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("forgectl");
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

const LOGIN: &str = r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#;

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
    home: PathBuf,
    xdg: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "workctl-credential-config-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let home = root.join("home");
        let xdg = root.join("xdg");
        for d in [&repo, &home, &xdg.join("workctl")] {
            std::fs::create_dir_all(d).expect("create scratch dir");
        }
        let fx = Fixture {
            root: root.clone(),
            repo,
            db: root.join("repo.plan"),
            home,
            xdg,
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh("echo '# fixture' > README.md && git add -A && git commit -qm init");
        fx
    }

    fn sh(&self, script: &str) {
        let out = Command::new("sh")
            .args(["-c", script])
            .current_dir(&self.repo)
            .output()
            .expect("run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn setup(&self, bin: PathBuf, args: &[&str]) {
        let out = Command::new(bin)
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .env_remove("FORGECTL_AGENT")
            .output()
            .expect("binary must be runnable");
        assert!(
            out.status.success(),
            "{:?} failed:\n{}\n{}",
            args,
            stdout_of(&out),
            stderr_of(&out)
        );
    }

    /// A feature, and a vendor whose id is `claude` — the id is what selects
    /// the login profile; the binary would fail loudly if ever spawned.
    fn populate(&self) {
        self.setup(
            forgectl(),
            &[
                "add-feature",
                "f",
                "a problem",
                "feature/f",
                "--acceptance-criteria",
                "c",
            ],
        );
        self.setup(
            workctl(),
            &[
                "vendor",
                "register",
                "claude",
                "--binary",
                "false",
                "--prompt-via",
                "stdin",
            ],
        );
        let flow = self.root.join("flow.yaml");
        std::fs::write(
            &flow,
            "name: one\nsteps:\n  - id: s\n    prompt: \"do {{feature.id}}\"\n    expect: text\n",
        )
        .unwrap();
        self.setup(
            workctl(),
            &["flow", "register", "one", "--file", flow.to_str().unwrap()],
        );
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.xdg.join("workctl/config.yaml"), text).unwrap();
    }

    fn write_login(&self, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(".credentials.json"), LOGIN).unwrap();
    }

    /// `work --dry-run` under a controlled environment. `claude_config_dir`
    /// of `None` leaves the variable unset.
    fn dry_run(&self, claude_config_dir: Option<&Path>) -> Output {
        let mut cmd = Command::new(workctl());
        cmd.arg("--db")
            .arg(&self.db)
            .args([
                "work",
                "--dry-run",
                "--no-worktree",
                "--debug-no-sandbox",
                "--vendor",
                "claude",
                "--flow",
                "one",
                "--feature",
                "f",
            ])
            .current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env_remove("FORGECTL_AGENT")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CONFIG_DIR");
        if let Some(dir) = claude_config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        cmd.output().expect("workctl must be runnable")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn all_of(out: &Output) -> String {
    format!("{}{}", stdout_of(out), stderr_of(out))
}

#[test]
fn a_login_only_under_claude_config_dir_is_found_and_named() {
    let fx = Fixture::new("config-dir");
    fx.populate();
    let dir = fx.root.join("claude-work");
    fx.write_login(&dir);
    // Nothing under ~/.claude at all.
    assert!(!fx.home.join(".claude").exists());

    let out = fx.dry_run(Some(&dir));
    assert!(out.status.success(), "{}", all_of(&out));
    let text = stdout_of(&out);
    let file = dir.join(".credentials.json").display().to_string();
    assert!(text.contains(&format!("login:   {file}")), "{text}");
    assert!(text.contains("$CLAUDE_CONFIG_DIR"), "{text}");
    assert!(
        text.contains("do f"),
        "the prompt must still render: {text}"
    );
}

#[test]
fn without_claude_config_dir_the_home_default_is_used() {
    let fx = Fixture::new("home-default");
    fx.populate();
    fx.write_login(&fx.home.join(".claude"));
    let out = fx.dry_run(None);
    assert!(out.status.success(), "{}", all_of(&out));
    let text = stdout_of(&out);
    assert!(
        text.contains(
            &fx.home
                .join(".claude/.credentials.json")
                .display()
                .to_string()
        ),
        "{text}"
    );
    assert!(text.contains("claude CLI default"), "{text}");
}

#[test]
fn a_config_entry_wins_over_claude_config_dir() {
    let fx = Fixture::new("config-entry");
    fx.populate();
    let env_dir = fx.root.join("claude-env");
    fx.write_login(&env_dir);
    let chosen = fx.root.join("logins");
    std::fs::create_dir_all(&chosen).unwrap();
    std::fs::write(chosen.join("claude.json"), LOGIN).unwrap();
    fx.write_config(&format!(
        "credentials:\n  claude:\n    kind: file\n    path: {}\n",
        chosen.join("claude.json").display()
    ));

    let out = fx.dry_run(Some(&env_dir));
    assert!(out.status.success(), "{}", all_of(&out));
    let text = stdout_of(&out);
    assert!(
        text.contains(&chosen.join("claude.json").display().to_string()),
        "{text}"
    );
    assert!(text.contains("credentials.claude in"), "{text}");
    assert!(
        text.contains(&fx.xdg.join("workctl/config.yaml").display().to_string()),
        "{text}"
    );
    assert!(
        !text.contains(&env_dir.display().to_string()),
        "the env dir must lose to the config entry: {text}"
    );
}

#[test]
fn a_missing_login_names_the_source_tried_and_the_config_file() {
    let fx = Fixture::new("missing");
    fx.populate();
    let dir = fx.root.join("nowhere");
    let out = fx.dry_run(Some(&dir));
    assert!(!out.status.success(), "{}", all_of(&out));
    let text = all_of(&out);
    assert!(text.contains("claude login not found"), "{text}");
    assert!(
        text.contains(&dir.join(".credentials.json").display().to_string()),
        "{text}"
    );
    assert!(text.contains("$CLAUDE_CONFIG_DIR"), "{text}");
    assert!(
        text.contains(&fx.xdg.join("workctl/config.yaml").display().to_string()),
        "{text}"
    );
    assert!(text.contains("/login"), "must say what to do: {text}");
}

#[test]
fn an_unknown_source_kind_is_refused_by_name() {
    let fx = Fixture::new("unknown-kind");
    fx.populate();
    fx.write_login(&fx.home.join(".claude"));
    fx.write_config("credentials:\n  claude:\n    kind: keychain\n    path: secret/claude\n");
    let out = fx.dry_run(None);
    assert!(!out.status.success(), "{}", all_of(&out));
    let text = all_of(&out);
    assert!(
        text.contains("unknown credential source kind \"keychain\""),
        "{text}"
    );
    assert!(
        text.contains(&fx.xdg.join("workctl/config.yaml").display().to_string()),
        "{text}"
    );
}

#[test]
fn a_vendor_without_a_login_profile_is_unaffected() {
    let fx = Fixture::new("no-profile");
    fx.populate();
    fx.setup(
        workctl(),
        &[
            "vendor",
            "register",
            "opencode",
            "--binary",
            "false",
            "--prompt-via",
            "stdin",
        ],
    );
    let out = Command::new(workctl())
        .arg("--db")
        .arg(&fx.db)
        .args([
            "work",
            "--dry-run",
            "--no-worktree",
            "--debug-no-sandbox",
            "--vendor",
            "opencode",
            "--flow",
            "one",
            "--feature",
            "f",
        ])
        .current_dir(&fx.repo)
        .env("HOME", &fx.home)
        .env("XDG_CONFIG_HOME", &fx.xdg)
        .env_remove("FORGECTL_AGENT")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", all_of(&out));
    assert!(!stdout_of(&out).contains("login:"), "{}", stdout_of(&out));
}

/// A loopback KV v2 double for the dry-run tests below.
fn vault_double(token: &str, login_json: &str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let token = token.to_string();
    let body_ok = format!(
        r#"{{"data":{{"data":{{"credentials":{}}}}}}}"#,
        serde_json::to_string(login_json).unwrap()
    );
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = vec![0u8; 65536];
            let n = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let authed = head.lines().any(|l| {
                l.to_ascii_lowercase().starts_with("x-vault-token:") && l.ends_with(&token)
            });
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

#[test]
fn a_vault_source_is_fetched_for_the_dry_run_and_leaves_nothing_behind() {
    let fx = Fixture::new("vault-dry-run");
    fx.populate();
    let address = vault_double("s.good", LOGIN);
    fx.write_config(&format!(
        "credentials:\n  claude:\n    kind: vault\n    address: {address}\n    mount: secret\n    path: agents/claude\n    auth:\n      method: token\n      token: s.good\n"
    ));
    let out = fx.dry_run(None);
    assert!(out.status.success(), "{}", all_of(&out));
    let text = stdout_of(&out);
    assert!(
        text.contains("login:   fetched for this dry run and removed again"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "source kind vault (vault {address} secret/agents/claude#credentials)"
        )),
        "{text}"
    );
    assert!(
        !fx.home.join(".claude").exists(),
        "nothing may be written under HOME"
    );
    let dry_dirs: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("workctl-dry-run-login-")
        })
        .filter(|e| e.path().join(".credentials.json").exists())
        .collect();
    assert!(
        dry_dirs.is_empty(),
        "a dry run must remove its fetched login: {dry_dirs:?}"
    );
}

#[test]
fn an_unreachable_or_refusing_vault_stops_the_dry_run_naming_the_source() {
    let fx = Fixture::new("vault-refused");
    fx.populate();
    let address = vault_double("s.good", LOGIN);
    fx.write_config(&format!(
        "credentials:\n  claude:\n    kind: vault\n    address: {address}\n    mount: secret\n    path: agents/claude\n    auth:\n      method: token\n      token: s.wrong\n"
    ));
    let out = fx.dry_run(None);
    assert!(!out.status.success(), "{}", all_of(&out));
    let text = all_of(&out);
    assert!(
        text.contains(&format!("vault {address} secret/agents/claude#credentials")),
        "{text}"
    );
    assert!(text.contains("refused the read (HTTP 403)"), "{text}");

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    fx.write_config(&format!(
        "credentials:\n  claude:\n    kind: vault\n    address: {dead}\n    mount: secret\n    path: agents/claude\n    auth:\n      method: token\n      token: s.good\n"
    ));
    let out = fx.dry_run(None);
    assert!(!out.status.success(), "{}", all_of(&out));
    let text = all_of(&out);
    assert!(
        text.contains(&format!("vault {dead} secret/agents/claude#credentials"))
            && text.contains("cannot connect"),
        "{text}"
    );
}

#[test]
fn a_ccsd_source_fails_closed_naming_the_socket() {
    let fx = Fixture::new("ccsd");
    fx.populate();
    let socket = fx.root.join("ccsd.sock");
    fx.write_config(&format!(
        "credentials:\n  claude:\n    kind: ccsd\n    socket: {}\n    secret: claude-login\n",
        socket.display()
    ));
    let out = fx.dry_run(None);
    assert!(!out.status.success(), "{}", all_of(&out));
    let text = all_of(&out);
    assert!(
        text.contains("ccsd") && text.contains("ccsd.sock") && text.contains("unreachable"),
        "{text}"
    );
}
