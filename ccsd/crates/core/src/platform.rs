//! Which host the daemon runs on, and what that host may claim.
//!
//! Linux is the first hardened target. macOS runs a development convenience
//! mode only (`ccsd/docs/DESIGN.md`, "Local process isolation"; plan M6): the
//! kernel's peer credentials come from `LOCAL_PEERCRED` through
//! `ccsd-peercred`, the vault is the software-sealed development profile, and
//! nothing here inherits the Linux hardened claim. This module is pure: every
//! function takes the host as an argument, so Linux CI proves the macOS
//! decisions with a named fake host. The real macOS run is not proven here.

/// The host a daemon runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Linux,
    MacOs,
    Other,
}

/// What the operator asked the daemon to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// The default: software seal, local peer identity, no hardened claim.
    #[default]
    Development,
    /// Operator seal, validated Linux isolation. Not implemented anywhere yet.
    Hardened,
}

/// The one line the daemon prints at start on macOS.
pub const MACOS_BANNER: &str = "macOS development convenience mode: local peer identity \
(LOCAL_PEERCRED), software-sealed-development vault, no Linux isolation. Not hardened. \
Not for production secrets.";

impl Host {
    /// The host this binary was built for.
    pub fn current() -> Host {
        Host::from_os(std::env::consts::OS)
    }

    /// The host named by a `std::env::consts::OS` value.
    pub fn from_os(os: &str) -> Host {
        match os {
            "linux" => Host::Linux,
            "macos" => Host::MacOs,
            _ => Host::Other,
        }
    }

    /// The start-up banner for a development convenience host, if any.
    pub fn banner(self) -> Option<&'static str> {
        (self == Host::MacOs).then_some(MACOS_BANNER)
    }
}

impl Profile {
    /// Parses the `--profile` value.
    pub fn parse(v: &str) -> Result<Profile, String> {
        match v {
            "development" => Ok(Profile::Development),
            "hardened" => Ok(Profile::Hardened),
            other => Err(format!(
                "--profile must be development or hardened, got {other:?}"
            )),
        }
    }
}

/// Refuses a profile the host cannot honestly serve. Names the reason.
pub fn check_profile(host: Host, profile: Profile) -> Result<(), String> {
    if profile == Profile::Development {
        return Ok(());
    }
    #[cfg(feature = "test-defeat-macos-refusal")]
    if host == Host::MacOs {
        return Ok(());
    }
    match host {
        Host::MacOs => Err(
            "--profile hardened is refused on macOS: there is no seccomp, \
network namespace, PID or mount namespace, cgroup or pidfd parity, so macOS runs only \
the development convenience mode"
                .into(),
        ),
        Host::Other => Err(
            "--profile hardened is refused on this platform: only Linux is a \
hardened target"
                .into(),
        ),
        Host::Linux => Err(
            "--profile hardened is not implemented yet: there is no operator \
seal backend or validated isolation installer; run the default development profile"
                .into(),
        ),
    }
}

/// A flag that needs Linux isolation, and the Linux mechanism it needs.
pub const LINUX_ONLY_FLAGS: [(&str, &str); 4] = [
    (
        "--pg-workload",
        "a supervised broker launched under another UID with Linux capabilities",
    ),
    (
        "--proxy-workload",
        "a supervised proxy under a network namespace and enforced egress",
    ),
    (
        "--monitor",
        "a supervised monitor under a Linux UID and capability split",
    ),
    (
        "--fastenv",
        "fastenv's namespaces, cgroup and SO_PEERCRED process binding",
    ),
];

/// Refuses every given flag that depends on Linux isolation when the host is
/// not Linux, naming the flag and the mechanism.
pub fn check_linux_only(host: Host, present: &[&str]) -> Result<(), String> {
    if host == Host::Linux {
        return Ok(());
    }
    for flag in present {
        if let Some((_, why)) = LINUX_ONLY_FLAGS.iter().find(|(f, _)| f == flag) {
            return Err(format!(
                "{flag} is unsupported on {}: it needs {why}",
                match host {
                    Host::MacOs => "macOS",
                    _ => "this platform",
                }
            ));
        }
    }
    Ok(())
}

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

/// Refuses a store directory this process does not own alone.
pub fn check_store_dir(dir: &Path, create: bool) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("--store: cannot create {}: {e}", dir.display()))?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "--store: {} does not exist (use --create-store for a new store)",
            dir.display()
        )),
        Err(e) => Err(format!("--store: cannot read {}: {e}", dir.display())),
        Ok(m) => {
            if !m.is_dir() {
                return Err(format!("--store: {} is not a directory", dir.display()));
            }
            // SAFETY: geteuid has no preconditions.
            let me = unsafe { libc::geteuid() };
            if m.uid() != me {
                return Err(format!(
                    "--store: {} is owned by UID {}, not this process's UID {me}",
                    dir.display(),
                    m.uid()
                ));
            }
            if m.mode() & 0o077 != 0 {
                return Err(format!(
                    "--store: {} has mode {:o}; it must have no group or other access (0700)",
                    dir.display(),
                    m.mode() & 0o7777
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_come_from_the_os_name() {
        assert_eq!(Host::from_os("macos"), Host::MacOs);
        assert_eq!(Host::from_os("linux"), Host::Linux);
        assert_eq!(Host::from_os("windows"), Host::Other);
    }

    #[test]
    fn the_macos_banner_says_development_convenience_and_not_hardened() {
        let b = Host::MacOs.banner().unwrap();
        assert!(b.contains("development convenience") && b.contains("Not hardened"));
        assert!(b.contains("software-sealed-development") && b.contains("LOCAL_PEERCRED"));
        assert!(Host::Linux.banner().is_none());
    }

    #[test]
    fn development_is_allowed_on_every_host() {
        for h in [Host::Linux, Host::MacOs, Host::Other] {
            assert!(check_profile(h, Profile::Development).is_ok());
        }
    }

    #[test]
    fn the_hardened_profile_is_refused_on_macos_by_name() {
        let e = check_profile(Host::MacOs, Profile::Hardened).unwrap_err();
        assert!(e.contains("--profile hardened is refused on macOS"), "{e}");
        assert!(e.contains("seccomp") && e.contains("cgroup") && e.contains("pidfd"));
    }

    #[test]
    fn the_hardened_profile_is_not_implemented_on_linux_either() {
        let e = check_profile(Host::Linux, Profile::Hardened).unwrap_err();
        assert!(e.contains("not implemented"), "{e}");
    }

    #[test]
    fn linux_only_flags_are_refused_on_macos_by_name() {
        for (flag, _) in LINUX_ONLY_FLAGS {
            let e = check_linux_only(Host::MacOs, &["--store", flag]).unwrap_err();
            assert!(
                e.starts_with(&format!("{flag} is unsupported on macOS")),
                "{e}"
            );
            assert!(check_linux_only(Host::Linux, &[flag]).is_ok());
        }
        assert!(check_linux_only(Host::MacOs, &["--store", "--admin"]).is_ok());
    }

    #[test]
    fn profile_values_parse_and_unknown_ones_are_refused() {
        assert_eq!(Profile::parse("development"), Ok(Profile::Development));
        assert_eq!(Profile::parse("hardened"), Ok(Profile::Hardened));
        assert!(Profile::parse("secure").is_err());
    }
}
