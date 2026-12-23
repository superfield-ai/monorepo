//! `consumer-first-gate`: the first-gate path of a brand-new consumer
//! repository, through the real binary with no flowd configured anywhere.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-consumer-first-{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`{script}`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// An empty consumer repository: one commit, no `.forgectl.yaml`, and an
/// empty operator config, so no flowd is named by any layer.
fn consumer(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t \
         && echo hi > README.md && git add -A && git commit -qm init",
    );
    repo
}

fn forgectl(dir: &Path, root: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .arg("--db")
        .arg(root.join("store"))
        .args(args)
        .current_dir(dir)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_CI_COMMAND")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_string()
}

#[test]
fn bootstrap_ci_lands_a_marked_commit_once() {
    let root = scratch("bootstrap");
    let repo = consumer(&root);
    let out = forgectl(&repo, &root, &[
            "bootstrap-ci",
            "--image",
            "ghcr.io/example/ci@sha256:0000000000000000000000000000000000000000000000000000000000000001",
            "cargo test",
        ]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let body = sh(&repo, "git log -1 --format=%B");
    assert!(
        body.contains("Forgectl-Bootstrap: first-ci-config"),
        "{body}"
    );
    let file = sh(&repo, "git show main:.forgectl.yaml");
    assert!(file.contains("cargo test"), "{file}");

    // Trunk now has a CI definition: a second bootstrap must be refused.
    let again = forgectl(&repo, &root, &["bootstrap-ci", "other"]);
    assert!(!again.status.success());
    assert!(
        text(&again.stderr).contains("already has a CI command"),
        "{}",
        text(&again.stderr)
    );
    assert_eq!(sh(&repo, "git rev-list --count HEAD"), "2");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bootstrap_ci_refuses_off_trunk() {
    let root = scratch("bootstrap-off");
    let repo = consumer(&root);
    sh(&repo, "git checkout -qb side");
    let out = forgectl(&repo, &root, &["bootstrap-ci", "true"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("check out 'main'"),
        "{}",
        text(&out.stderr)
    );
    assert!(!repo.join(".forgectl.yaml").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_default_branch_needs_no_flowd_on_a_node_that_names_none() {
    let root = scratch("trunk");
    let repo = consumer(&root);
    let out = forgectl(&repo, &root, &["set-default-branch", "trunkish"]);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let file = std::fs::read_to_string(repo.join(".forgectl.yaml")).unwrap();
    assert!(file.contains("trunkish"), "{file}");
    let _ = std::fs::remove_dir_all(&root);
}

// ---- `consumer-first-gate-gaps`: the per-user daemon doc section is pinned ----

fn repo_file(rel: &str) -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel),
    )
    .unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Section 9.2 of `docs/technical/daemon.md`, up to the next `###` heading.
fn per_user_daemon_section() -> String {
    let doc = repo_file("docs/technical/daemon.md");
    let start = doc
        .find("### 9.2 The per-user development daemon")
        .expect("daemon.md lost its 9.2 per-user daemon section");
    let rest = &doc[start..];
    let end = rest[4..]
        .find("\n### ")
        .map(|i| i + 4)
        .unwrap_or(rest.len());
    rest[..end].to_string()
}

/// Every `--flag` the section tells the operator to use, with the workctl
/// subcommand it was written after (`workctl run --merge` gives
/// `Some("run")`), or `None` for any other command (forgectl, the installer,
/// flowd). A `forgectl` word or a closing backtick ends a workctl phrase.
fn flags_in(section: &str) -> Vec<(Option<String>, String)> {
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    for line in section.lines() {
        let mut sub: Option<String> = None;
        let mut after_workctl = false;
        for raw in line.split_whitespace() {
            if raw.starts_with('`') {
                sub = None;
                after_workctl = false;
            }
            let word = raw.trim_matches(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'));
            if word == "forgectl" {
                sub = None;
                after_workctl = false;
            } else if word == "workctl" {
                sub = None;
                after_workctl = true;
            } else if after_workctl && !word.starts_with("--") && !word.is_empty() {
                sub = Some(word.to_string());
                after_workctl = false;
            } else if word.starts_with("--") && word.len() > 2 {
                let entry = (sub.clone(), word.to_string());
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
            if raw.ends_with('`') || raw.ends_with("`.") || raw.ends_with("`,") {
                sub = None;
                after_workctl = false;
            }
        }
    }
    out
}

/// The long flags `workctl <sub>` accepts, read from its clap definition
/// (the `Commands::<Sub>` variant in `workctl/src/harness.rs`): workctl is a
/// binary-only crate, so its source is the one definition this test can reach.
fn workctl_flags(sub: &str) -> Vec<String> {
    let src = repo_file("workctl/src/harness.rs");
    let variant: String = sub
        .split('-')
        .map(|p| p[..1].to_uppercase() + &p[1..])
        .collect();
    let start = src
        .find(&format!("\n    {variant} {{\n"))
        .unwrap_or_else(|| panic!("workctl has no `{sub}` command"));
    let body = &src[start + 1..];
    let end = body.find("\n    },").expect("unterminated variant");
    let body = &body[..end];
    let mut flags = Vec::new();
    let mut armed = false;
    for line in body.lines().map(str::trim).skip(1) {
        if line.starts_with("#[arg(") && line.contains("long") {
            armed = true;
        } else if armed && !line.starts_with("#[") && !line.starts_with("//") {
            if let Some((name, _)) = line.split_once(':') {
                flags.push(format!("--{}", name.trim().replace('_', "-")));
            }
            armed = false;
        }
    }
    flags
}

/// Flags in `section` that no command accepts. workctl flags are checked
/// against workctl's own clap definition, every other flag against forgectl,
/// the installer and flowd.
fn unknown_flags(section: &str) -> Vec<String> {
    let installer = repo_file("scripts/install-flowd.sh");
    let flowd_main = repo_file("crates/flowd/src/main.rs");
    let cli = repo_file("src/lib.rs");
    let mut unknown = Vec::new();
    for (sub, flag) in flags_in(section) {
        let known = match &sub {
            Some(sub) => workctl_flags(sub).contains(&flag),
            None => {
                let field = flag.trim_start_matches("--").replace('-', "_");
                installer.contains(&format!("{flag})"))
                    || installer.contains(&format!("{flag}=*)"))
                    || flowd_main.contains(&format!("\"{flag}\""))
                    || cli.contains(&format!("{field}: bool"))
                    // A valued flag clap names explicitly, such as
                    // `bootstrap-ci --include <path>`.
                    || cli.contains(&format!("long = \"{}\"", flag.trim_start_matches("--")))
            }
        };
        if !known {
            unknown.push(flag);
        }
    }
    unknown
}

#[test]
fn the_per_user_daemon_section_names_commands_that_exist() {
    let section = per_user_daemon_section();
    for needle in [
        "install-flowd.sh --profile developer --prefix",
        "flowd --config",
        "FLOWD_BIN=",
        "merge-feature",
        "--no-push",
        "bootstrap-ci",
    ] {
        assert!(section.contains(needle), "9.2 no longer says `{needle}`");
    }

    let installer = repo_file("scripts/install-flowd.sh");
    let cli = repo_file("src/lib.rs");
    assert!(!flags_in(&section).is_empty());
    let unknown = unknown_flags(&section);
    assert!(
        unknown.is_empty(),
        "9.2 tells the operator to use {}; nothing accepts it",
        unknown.join(", ")
    );
    for flag in ["--profile", "--prefix"] {
        assert!(
            installer.contains(&format!("{flag})")),
            "install-flowd.sh no longer accepts {flag}"
        );
    }

    assert!(
        repo_file("crates/ci/src/lazy_spawn.rs").contains("\"FLOWD_BIN\""),
        "lazy spawn no longer reads FLOWD_BIN"
    );
    assert!(cli.contains("BootstrapCi"), "bootstrap-ci is not a command");
}

#[test]
fn the_flag_check_accepts_real_workctl_flags_and_rejects_made_up_ones() {
    // The operator's phrase, and a forgectl flag on the same line.
    let real = "as `workctl run --merge` lands; `forgectl merge-feature --no-push`.";
    assert_eq!(flags_in(real).len(), 2);
    assert!(unknown_flags(real).is_empty(), "{:?}", unknown_flags(real));
    // A made-up flag after `workctl run` or after a forgectl command fails.
    assert_eq!(
        unknown_flags("use `workctl run --merge --made-up-flag` now"),
        ["--made-up-flag"]
    );
    assert_eq!(
        unknown_flags("use `forgectl merge-feature --made-up-flag` now"),
        ["--made-up-flag"]
    );
    // A forgectl-only flag is not excused by workctl's list, and vice versa.
    assert_eq!(unknown_flags("`workctl run --no-push`"), ["--no-push"]);
}

#[test]
fn every_no_flowd_refusal_names_both_the_systemd_and_the_per_user_path() {
    // The client's own unreachable-socket refusal, produced for real.
    let socket = std::env::temp_dir().join(format!("no-such-flowd-{}.sock", std::process::id()));
    let sandbox = forge_core::SandboxConfig::default();
    let args = forge_core::bound::RunStepArgs {
        step_id: "s",
        capabilities: &[],
        secrets: &[],
        sandbox: &sandbox,
        commands: &[],
        workdir: Path::new("/tmp"),
        env: &[],
        cache: &[],
        cache_root: None,
        run_id: "r",
        project: "",
        sha: "",
        workflow_hash: "",
        workflow_source: "",
        group: "",
        traceparent: None,
    };
    let msg = match forge_core::bound::run_step(args, &socket, "forgectl sync-all") {
        Err(forge_core::bound::BoundError::Unreachable(m)) => m,
        other => panic!("expected Unreachable, got {other:?}"),
    };
    assert!(msg.contains("status flowd"), "{msg}");
    assert!(
        msg.contains("install-flowd.sh --profile developer --prefix"),
        "{msg}"
    );
    assert!(msg.contains("flowd --config"), "{msg}");
    assert!(msg.contains("FLOWD_BIN"), "{msg}");

    // The gate client's refusal text, in its source: every "flowd is not
    // running" format string carries both paths.
    let gate = repo_file("src/fragments/gate.rs");
    let sites: Vec<&str> = gate
        .split("\"flowd is not running: {msg}")
        .skip(1)
        .collect();
    assert!(
        !sites.is_empty(),
        "the gate client lost its no-flowd refusal"
    );
    for site in sites {
        let window = &site[..site.len().min(260)];
        // `flowd-refusal-names-real-policy-path`: the status hint is chosen
        // at runtime (`systemctl --user` when a user unit exists), so the
        // source names the function that picks it, not a literal.
        assert!(window.contains("flowd_unit::status_command()"), "{window}");
        assert!(window.contains("DEV_DAEMON_HINT"), "{window}");
    }
}
