//! `protected-install-profile`: the installer's two named profiles and the
//! daemon's refusal to let a config label stand in for qualification.
//!
//! Nothing here needs root or docker. `scripts/install-flowd.sh --dry-run`
//! renders the plan for either profile without touching the host; the
//! developer profile installs for real under a scratch `--prefix` as the
//! current user; and the real `flowd` binary, pointed at that install with
//! `profile: protected` written into its config, refuses to start before it
//! ever reaches docker — the self-check and qualification both run first.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn installer() -> PathBuf {
    repo_root().join("scripts/install-flowd.sh")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "flowd-install-profile-itest-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dry_run(args: &[&str]) -> Vec<String> {
    let output = Command::new("bash")
        .arg(installer())
        .arg("--dry-run")
        .args(args)
        .output()
        .expect("run install-flowd.sh --dry-run");
    assert!(
        output.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn protected_dry_run_plans_account_groups_custody_paths_and_units() {
    let plan = dry_run(&["--profile", "protected", "--reason", "shared CI host"]);
    assert_eq!(plan[0], "plan: profile protected");
    for expected in [
        "plan: group flowd-clients system",
        "plan: group flowd system",
        "plan: user flowd system nologin groups=docker,flowd-clients",
        "plan: binary /usr/local/bin/flowd root:root 0755",
        "plan: dir /run/flowd flowd:flowd-clients 0750",
        "plan: file /etc/flowd/config.yaml flowd:flowd 0600",
        "plan: file /etc/flowd/policy.yaml flowd:flowd 0600",
        "plan: dir /etc/flowd/secrets flowd:flowd 0700",
        "plan: key /etc/flowd/push-key flowd:flowd 0600",
        "plan: dir /var/lib/flowd/cache flowd:flowd-clients 2770",
        "plan: file /var/log/flowd/runs.jsonl flowd:flowd 0600",
        "plan: unit /etc/systemd/system/flowd.service root:root 0644",
        "plan: unit /etc/systemd/system/flowd-watchdog.service root:root 0644",
        "plan: binary /usr/local/bin/flowd-watchdog root:root 0755",
        "plan: dir /var/lib/flowd/watchdog flowd:flowd 0700",
        "plan: dir /var/lib/flowd/context flowd:flowd 0700",
        "plan: dir /var/lib/flowd/durable flowd:flowd 0700",
    ] {
        assert!(
            plan.iter().any(|line| line == expected),
            "missing {expected:?} in {plan:#?}"
        );
    }
}

#[test]
fn developer_dry_run_plans_no_account_and_no_units_under_the_prefix() {
    let plan = dry_run(&["--profile", "developer", "--prefix", "/scratch"]);
    assert_eq!(plan[0], "plan: profile developer");
    assert!(plan
        .iter()
        .any(|l| l.contains("same-user; no account created")));
    assert!(!plan.iter().any(|l| l.starts_with("plan: group ")));
    assert!(!plan.iter().any(|l| l.starts_with("plan: unit ")));
    assert!(plan
        .iter()
        .any(|l| l.starts_with("plan: key /scratch/etc/flowd/push-key ")));
    assert!(!plan.iter().any(|l| l.contains(" flowd:")), "{plan:#?}");
}

#[test]
fn installer_rejects_an_unknown_profile_and_a_developer_install_without_prefix() {
    let unknown = Command::new("bash")
        .arg(installer())
        .args(["--dry-run", "--profile", "isolated"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown --profile"));

    let no_prefix = Command::new("bash")
        .arg(installer())
        .args(["--dry-run", "--profile", "developer"])
        .output()
        .unwrap();
    assert_eq!(no_prefix.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&no_prefix.stderr).contains("requires --prefix"));
}

/// Runs the installer for real as the current user into a scratch prefix.
fn developer_install(scratch: &Scratch) -> PathBuf {
    let prefix = scratch.0.join("root");
    let output = Command::new("bash")
        .arg(installer())
        .args(["--profile", "developer", "--prefix"])
        .arg(&prefix)
        .arg("--binary")
        .arg(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .output()
        .expect("run the developer install");
    assert!(
        output.status.success(),
        "developer install failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    prefix
}

#[test]
fn developer_install_lays_out_the_table_as_the_current_user() {
    use std::os::unix::fs::MetadataExt;
    let scratch = Scratch::new("layout");
    let prefix = developer_install(&scratch);
    // SAFETY: no arguments, cannot fail.
    let uid = unsafe { libc::geteuid() };
    for (rel, mode) in [
        ("run/flowd", 0o750),
        ("etc/flowd", 0o700),
        ("etc/flowd/config.yaml", 0o600),
        ("etc/flowd/policy.yaml", 0o600),
        ("etc/flowd/secrets", 0o700),
        ("etc/flowd/push-key", 0o600),
        ("var/lib/flowd/cache", 0o2770),
        ("var/lib/flowd/context", 0o700),
        ("var/lib/flowd/durable", 0o700),
        ("var/log/flowd/runs.jsonl", 0o600),
        ("var/log/flowd/gate-audit.jsonl", 0o600),
    ] {
        let metadata = std::fs::metadata(prefix.join(rel)).unwrap();
        assert_eq!(metadata.mode() & 0o7777, mode, "{rel}");
        assert_eq!(metadata.uid(), uid, "{rel}");
    }
    assert!(!prefix.join("etc/systemd/system/flowd.service").exists());
    let config = std::fs::read_to_string(prefix.join("etc/flowd/config.yaml")).unwrap();
    assert!(config.contains("\nprofile: developer\n"), "{config}");
    // flowd refuses to start without its durable store: the seeded config
    // names the roots the installer just laid out, never the host's.
    for key in ["durable_root", "context_root", "repos_root"] {
        let dir = key.trim_end_matches("_root");
        let line = format!("\n{key}: {}/var/lib/flowd/{dir}\n", prefix.display());
        assert!(config.contains(&line), "{line:?} in {config}");
    }
}

/// The acceptance criterion that a label alone proves nothing: writing
/// `profile: protected` into a same-user install's config makes the real
/// binary refuse to start, naming the active profile and the failed checks,
/// rather than report protected.
#[test]
fn a_same_user_install_declaring_protected_refuses_to_start_by_name() {
    let scratch = Scratch::new("declared");
    let prefix = developer_install(&scratch);
    let config_path = prefix.join("etc/flowd/config.yaml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        config.replace("profile: developer", "profile: protected"),
    )
    .unwrap();

    let output = Command::new(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .arg("--config")
        .arg(&config_path)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run the real flowd binary");
    assert!(
        !output.status.success(),
        "a declared-but-unqualified protected install must refuse"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "flowd: install profile: developer (protected qualification failed: separate_uid: "
        ),
        "{stderr}"
    );
    assert!(
        stderr
            .contains("config.yaml declares `profile: protected` but this install did not qualify"),
        "{stderr}"
    );
    assert!(!prefix.join("run/flowd/flowd.sock").exists());
}
