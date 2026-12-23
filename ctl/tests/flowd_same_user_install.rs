//! `flowd-same-user-install`: `scripts/install-flowd.sh` with no profile is a
//! same-user install. It needs no root and no prefix, writes only under
//! `HOME` and the XDG directories, puts flowd, forgectl and workctl in
//! `~/.local/bin`, and installs a systemd `--user` unit. The protected
//! profile is reachable only with a named `--reason`.
//!
//! Every run here points `HOME` and `XDG_*` at a fixture directory and puts
//! a `systemctl` shim first on `PATH` that only records its argv, so nothing
//! touches the real user's install or systemd manager.

use forge_core::config::{FlowdLayout, XdgEnv};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn is_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// The unprivileged uid the script runs as when this test runs as root.
const UNPRIVILEGED: &str = "65534";

/// The uid the installed files must belong to: the invoking user, which is
/// [`UNPRIVILEGED`] when the suite itself runs as root.
fn installing_uid() -> u32 {
    if is_root() {
        UNPRIVILEGED.parse().unwrap()
    } else {
        // SAFETY: no arguments, cannot fail.
        unsafe { libc::geteuid() }
    }
}

fn installer() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("scripts/install-flowd.sh")
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    cache_home: PathBuf,
    state_home: PathBuf,
    runtime_dir: PathBuf,
    shim_dir: PathBuf,
    systemctl_log: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        // Under the temp dir, as tests/release_set.rs does: an unprivileged
        // uid must be able to reach it when the suite runs as root.
        let root = std::env::temp_dir().join(format!(
            "flowd-same-user-install-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let fixture = Fixture {
            config_home: root.join("xdg-config"),
            cache_home: root.join("xdg-cache"),
            state_home: root.join("xdg-state"),
            runtime_dir: root.join("xdg-runtime"),
            shim_dir: root.join("shim"),
            systemctl_log: root.join("systemctl.argv"),
            home,
            root,
        };
        std::fs::create_dir_all(&fixture.home).unwrap();
        std::fs::create_dir_all(&fixture.runtime_dir).unwrap();
        std::fs::create_dir_all(&fixture.shim_dir).unwrap();
        let shim = fixture.shim_dir.join("systemctl");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n",
                fixture.systemctl_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        fixture
    }

    /// The layout flowd itself resolves for this fixture's environment.
    fn layout(&self) -> FlowdLayout {
        FlowdLayout::user(&XdgEnv {
            config_home: Some(self.config_home.as_os_str()),
            runtime_dir: Some(self.runtime_dir.as_os_str()),
            cache_home: Some(self.cache_home.as_os_str()),
            state_home: Some(self.state_home.as_os_str()),
            home: Some(self.home.as_os_str()),
        })
        .unwrap()
    }

    /// Run the installer as a normal user would. As root (ctl's CI container
    /// keeps root): first prove the same-user install refuses root by name,
    /// then hand the fixture to an unprivileged uid and run it under
    /// `setpriv`. No way to drop privileges fails the test; it never skips.
    fn run(&self, args: &[&str]) -> Output {
        if !is_root() {
            return self.run_as(args, None);
        }
        let as_root = self.run_as(args, None);
        assert!(
            !as_root.status.success()
                && String::from_utf8_lossy(&as_root.stderr)
                    .contains("refusing to run the same-user install as root"),
            "root was not refused: {}",
            text(&as_root)
        );
        assert!(
            Command::new("setpriv")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success()),
            "running as root and `setpriv` is unavailable: cannot run install-flowd.sh as an \
             unprivileged user, so this test cannot cover the same-user install"
        );
        let chown = Command::new("chown")
            .args(["-R", &format!("{UNPRIVILEGED}:{UNPRIVILEGED}")])
            .arg(&self.root)
            .status()
            .unwrap();
        assert!(chown.success(), "cannot chown {}", self.root.display());
        self.run_as(args, Some(UNPRIVILEGED))
    }

    /// Like [`Fixture::run`] for a command that must refuse before any uid
    /// check (argument errors, dry runs of the protected profile).
    fn run_plain(&self, args: &[&str]) -> Output {
        self.run_as(args, None)
    }

    fn run_as(&self, args: &[&str], drop_to: Option<&str>) -> Output {
        let path = format!(
            "{}:{}",
            self.shim_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = match drop_to {
            Some(uid) => {
                let mut c = Command::new("setpriv");
                c.args([
                    &format!("--reuid={uid}"),
                    &format!("--regid={uid}"),
                    "--clear-groups",
                    "bash",
                ]);
                c
            }
            None => Command::new("bash"),
        };
        cmd.arg(installer())
            .args(args)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .output()
            .expect("run install-flowd.sh")
    }

    /// Stand-in release binaries: the installer only copies them.
    fn fake_release_dir(&self) -> PathBuf {
        let dir = self.root.join("release");
        std::fs::create_dir_all(&dir).unwrap();
        for tool in ["flowd", "forgectl", "workctl"] {
            let path = dir.join(tool);
            std::fs::write(&path, format!("#!/bin/sh\necho {tool}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    fn allowed_roots(&self) -> [&Path; 5] {
        [
            &self.home,
            &self.config_home,
            &self.cache_home,
            &self.state_home,
            &self.runtime_dir,
        ]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `plan: <kind> <path> <owner> <mode>` → (kind, path). Paths hold no spaces
/// in this fixture.
fn plan_paths(stdout: &str) -> Vec<(String, PathBuf)> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.strip_prefix("plan: ")?.split(' ');
            let kind = parts.next()?;
            if !matches!(kind, "binary" | "dir" | "file" | "unit") {
                return None;
            }
            Some((kind.to_string(), PathBuf::from(parts.next()?)))
        })
        .collect()
}

#[test]
fn default_dry_run_is_the_user_profile_and_lists_only_home_and_xdg_paths() {
    let fixture = Fixture::new("dry");
    let output = fixture.run(&["--dry-run"]);
    assert!(output.status.success(), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(
        stdout.lines().next(),
        Some("plan: profile user"),
        "{stdout}"
    );
    assert!(!stdout.contains("plan: group "), "{stdout}");
    assert!(!stdout.contains(" root:"), "{stdout}");

    let paths = plan_paths(&stdout);
    assert!(paths.len() >= 15, "{stdout}");
    for (_, path) in &paths {
        assert!(
            fixture.allowed_roots().iter().any(|r| path.starts_with(r)),
            "{} is outside HOME and the XDG directories",
            path.display()
        );
    }
    // The plan is the layout flowd resolves with no --config.
    let layout = fixture.layout();
    let listed = |p: &Path| paths.iter().any(|(_, q)| q == p);
    for path in [
        &layout.config,
        &layout.policy,
        &layout.cache_root,
        &layout.log_root,
        &layout.repos_root,
        &layout.run_root,
        &layout.socket.parent().unwrap().to_path_buf(),
    ] {
        assert!(listed(path), "{} missing from {stdout}", path.display());
    }
    let bin = fixture.home.join(".local/bin");
    for tool in ["flowd", "forgectl", "workctl"] {
        assert!(listed(&bin.join(tool)), "{tool} missing from {stdout}");
    }
    assert!(listed(
        &fixture.config_home.join("systemd/user/flowd.service")
    ));
    assert!(
        !fixture.systemctl_log.exists(),
        "a dry run calls no systemctl"
    );
}

#[test]
fn default_install_writes_binaries_user_unit_and_xdg_layout_as_the_invoking_user() {
    let fixture = Fixture::new("real");
    let release = fixture.fake_release_dir();
    let flowd = release.join("flowd");
    let output = fixture.run(&["--binary", flowd.to_str().unwrap()]);
    assert!(output.status.success(), "{}", text(&output));

    let uid = installing_uid();
    let layout = fixture.layout();
    let bin = fixture.home.join(".local/bin");
    let unit = fixture.config_home.join("systemd/user/flowd.service");
    for (path, mode) in [
        (bin.join("flowd"), 0o755),
        (bin.join("forgectl"), 0o755),
        (bin.join("workctl"), 0o755),
        (layout.config.clone(), 0o600),
        (layout.policy.clone(), 0o600),
        (layout.cache_root.clone(), 0o700),
        (layout.log_root.join("runs.jsonl"), 0o600),
        (layout.repos_root.clone(), 0o700),
        (layout.run_root.clone(), 0o700),
        (unit.clone(), 0o644),
    ] {
        let metadata = std::fs::metadata(&path)
            .unwrap_or_else(|e| panic!("{}: {e}\n{}", path.display(), text(&output)));
        assert_eq!(metadata.uid(), uid, "{}", path.display());
        assert_eq!(metadata.mode() & 0o7777, mode, "{}", path.display());
    }

    let unit_text = std::fs::read_to_string(&unit).unwrap();
    assert!(
        unit_text.contains("ExecStart=%h/.local/bin/flowd"),
        "{unit_text}"
    );
    assert!(!unit_text.contains("User="), "{unit_text}");
    assert!(!unit_text.contains("CAP_"), "{unit_text}");
    assert!(unit_text.contains("WantedBy=default.target"), "{unit_text}");

    let config = std::fs::read_to_string(&layout.config).unwrap();
    assert!(config.contains("\nprofile: developer\n"), "{config}");

    // The shim saw a reload and nothing that enables or starts the unit.
    let calls = std::fs::read_to_string(&fixture.systemctl_log).unwrap();
    assert_eq!(calls.trim(), "--user daemon-reload", "{calls}");

    // Re-running keeps an existing config.
    std::fs::write(&layout.config, "profile: developer\n# kept\n").unwrap();
    let again = fixture.run(&["--binary", flowd.to_str().unwrap()]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(std::fs::read_to_string(&layout.config)
        .unwrap()
        .contains("# kept"));
}

#[test]
fn protected_is_an_opt_in_that_requires_a_named_reason() {
    let fixture = Fixture::new("protected");
    let refused = fixture.run_plain(&["--dry-run", "--profile", "protected"]);
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("requires --reason"),
        "{}",
        text(&refused)
    );

    let allowed = fixture.run_plain(&[
        "--dry-run",
        "--profile",
        "protected",
        "--reason",
        "shared CI host",
    ]);
    assert!(allowed.status.success(), "{}", text(&allowed));
    assert!(String::from_utf8_lossy(&allowed.stdout).starts_with("plan: profile protected\n"));
}

/// `ctl-unprivileged-by-default`: `--system` is the named way to ask for the
/// system layout. It is `--profile protected`, reason and all.
#[test]
fn the_system_flag_is_the_protected_opt_in() {
    let fixture = Fixture::new("system");
    let refused = fixture.run_plain(&["--dry-run", "--system"]);
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--system (--profile protected)"),
        "{}",
        text(&refused)
    );

    let allowed = fixture.run_plain(&["--dry-run", "--system", "--reason", "shared CI host"]);
    assert!(allowed.status.success(), "{}", text(&allowed));
    let plan = String::from_utf8_lossy(&allowed.stdout).to_string();
    assert!(plan.starts_with("plan: profile protected\n"), "{plan}");
    assert!(plan.contains(" /etc/flowd/config.yaml "), "{plan}");
}

#[test]
fn the_user_install_takes_no_prefix() {
    let fixture = Fixture::new("prefix");
    let output = fixture.run_plain(&["--dry-run", "--prefix", "/scratch"]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
}
