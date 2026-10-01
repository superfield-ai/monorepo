//! Install-profile qualification (`protected-install-profile`,
//! `docs/technical/daemon.md` §9).
//!
//! Two named install profiles exist: `developer` (the same-user path
//! `lazy-spawn.md` §8 calls dogfooding — one uid builds, runs and talks to
//! flowd) and `protected` (`scripts/install-flowd.sh --profile protected`:
//! a dedicated `flowd` service account owns the socket, config, policy and
//! push key, and the worker's uid reaches flowd only through the
//! `flowd-clients` group). The two were previously indistinguishable from
//! the inside: a same-user install could present itself as a protected
//! executor, and nothing downstream could tell.
//!
//! The active profile is a *qualification result*, decided here at startup
//! from the running process's own identity and the files it is about to
//! serve from — never from a config label. `config.yaml`'s `profile:` field
//! only states intent: declaring `protected` turns a failed qualification
//! into a refusal to start, so an operator who asked for the boundary never
//! gets a silent downgrade. Declaring nothing (or `developer`) still runs
//! every check and still reports `protected` when they all pass; a label can
//! lower nothing and raise nothing.
//!
//! [`qualify`] is a pure function of a [`ProcessIdentity`] (ids already
//! looked up, or not) and a [`ProtectedLayout`] (paths), so the unit tests
//! prove both outcomes and the diagnostics text against a temp-filesystem
//! fixture with fabricated ids — no real `flowd` account, no root.
//! [`qualify_real`] is the thin shell `main.rs` calls that performs the NSS
//! lookups and derives the paths from the loaded config.

use forge_flowd_protocol::InstallProfile;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One named protected invariant and, when it did not hold, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileCheck {
    /// Stable name used in diagnostics (`separate_uid`, `push_key_custody`, ...).
    pub name: &'static str,
    /// `None` when the check passed; otherwise one phrase naming what failed.
    pub failure: Option<String>,
}

impl ProfileCheck {
    pub fn passed(&self) -> bool {
        self.failure.is_none()
    }
}

/// The outcome of [`qualify`]: the profile this process actually earned and
/// every check that was run, passed or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualification {
    pub profile: InstallProfile,
    pub checks: Vec<ProfileCheck>,
}

impl Qualification {
    /// The checks that did not hold, in the order they were run.
    pub fn failed(&self) -> impl Iterator<Item = &ProfileCheck> {
        self.checks.iter().filter(|check| !check.passed())
    }

    /// The one startup line naming the active profile and, when protected
    /// qualification failed, each failed check by name.
    pub fn diagnostic_line(&self) -> String {
        match self.profile {
            InstallProfile::Protected => format!(
                "flowd: install profile: protected ({} protected checks passed)",
                self.checks.len()
            ),
            InstallProfile::Developer => {
                let reasons: Vec<String> = self
                    .failed()
                    .map(|check| {
                        format!(
                            "{}: {}",
                            check.name,
                            check.failure.as_deref().unwrap_or("failed")
                        )
                    })
                    .collect();
                format!(
                    "flowd: install profile: developer (protected qualification failed: {})",
                    reasons.join("; ")
                )
            }
        }
    }
}

/// Who this process is and which principals resolved on the host — looked
/// up by [`qualify_real`], fabricated by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub euid: u32,
    /// `uid_of("flowd")`, if that account exists.
    pub flowd_uid: Option<u32>,
    /// `gid_of("flowd")`, if that group exists.
    pub flowd_gid: Option<u32>,
    /// `gid_of("flowd-clients")`, if that group exists.
    pub clients_gid: Option<u32>,
}

/// The files whose custody the protected profile is defined by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedLayout {
    pub config_path: PathBuf,
    pub policy_path: PathBuf,
    /// `/run/flowd/` — the socket's directory.
    pub run_dir: PathBuf,
    /// `/run/flowd/flowd.sock`. May not exist yet at startup (flowd binds it
    /// after this check); when it does exist, its custody is verified.
    pub socket: PathBuf,
    pub push_key: PathBuf,
}

impl ProtectedLayout {
    /// Derive the layout the same way `crate::selfcheck::real_paths` does:
    /// `policy.yaml` and `push-key` are `config.yaml`'s siblings, and
    /// `/run/flowd/` is `run_root`'s parent.
    pub fn from_config(config_path: &Path, run_root: &Path, socket: &Path) -> Self {
        let etc_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/etc/flowd"));
        let run_dir = run_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/run/flowd"));
        ProtectedLayout {
            config_path: config_path.to_path_buf(),
            policy_path: etc_dir.join("policy.yaml"),
            run_dir,
            socket: socket.to_path_buf(),
            push_key: etc_dir.join("push-key"),
        }
    }
}

/// Decide the active install profile. `Protected` iff every check passes.
pub fn qualify(identity: &ProcessIdentity, layout: &ProtectedLayout) -> Qualification {
    let mut checks = Vec::new();

    // 1. A separate, non-root service account is running this process.
    checks.push(ProfileCheck {
        name: "separate_uid",
        failure: match identity.flowd_uid {
            None => Some("no `flowd` system account resolves on this host".to_string()),
            Some(0) => Some("the `flowd` account is root (uid 0)".to_string()),
            Some(uid) if uid != identity.euid => Some(format!(
                "running as uid {}, not the `flowd` account (uid {uid})",
                identity.euid
            )),
            Some(_) if identity.euid == 0 => Some("running as root".to_string()),
            Some(_) => None,
        },
    });

    // 2. Both groups the protected layout is expressed in exist.
    checks.push(ProfileCheck {
        name: "service_groups",
        failure: match (identity.flowd_gid, identity.clients_gid) {
            (Some(_), Some(_)) => None,
            (None, Some(_)) => Some("group `flowd` does not resolve".to_string()),
            (Some(_), None) => Some("group `flowd-clients` does not resolve".to_string()),
            (None, None) => Some("groups `flowd` and `flowd-clients` do not resolve".to_string()),
        },
    });

    let owner = identity.flowd_uid;
    let flowd_gid = identity.flowd_gid;
    let clients_gid = identity.clients_gid;

    // 3-7. Custody of the socket directory, the socket, config, policy and
    // the push key: owned by the service account, no looser than §3's mode.
    checks.push(ProfileCheck {
        name: "socket_dir_custody",
        failure: custody(
            &layout.run_dir,
            "/run/flowd/",
            owner,
            clients_gid,
            0o750,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "socket_custody",
        failure: custody(
            &layout.socket,
            "/run/flowd/flowd.sock",
            owner,
            clients_gid,
            0o660,
            false,
        ),
    });
    checks.push(ProfileCheck {
        name: "config_custody",
        failure: custody(
            &layout.config_path,
            "/etc/flowd/config.yaml",
            owner,
            flowd_gid,
            0o600,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "policy_custody",
        failure: custody(
            &layout.policy_path,
            "/etc/flowd/policy.yaml",
            owner,
            flowd_gid,
            0o600,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "push_key_custody",
        failure: custody(
            &layout.push_key,
            "/etc/flowd/push-key",
            owner,
            flowd_gid,
            0o600,
            true,
        ),
    });

    // 8. The worker (any `flowd-clients` member other than `flowd` itself)
    // has no path to the runtime socket except through the socket's own
    // group, and no path at all to the push key: nothing world-accessible
    // on the way to the socket, nothing group- or world-readable on the key.
    checks.push(ProfileCheck {
        name: "worker_isolation",
        failure: worker_isolation(layout, clients_gid),
    });

    let profile = if checks.iter().all(ProfileCheck::passed) {
        InstallProfile::Protected
    } else {
        InstallProfile::Developer
    };
    Qualification { profile, checks }
}

/// `None` when `path` exists (or is allowed to be absent), is owned by
/// `owner:group`, and has no permission bit outside `max_mode`.
fn custody(
    path: &Path,
    label: &str,
    owner: Option<u32>,
    group: Option<u32>,
    max_mode: u32,
    must_exist: bool,
) -> Option<String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) if !must_exist => return None,
        Err(e) => return Some(format!("{label} ({}) must exist: {e}", path.display())),
    };
    let (Some(owner), Some(group)) = (owner, group) else {
        return Some(format!(
            "{label} ownership cannot be verified without the `flowd` account and groups"
        ));
    };
    let mode = metadata.mode() & 0o7777;
    if mode & !max_mode != 0 {
        return Some(format!(
            "{label} has mode {mode:04o}, looser than {max_mode:04o}"
        ));
    }
    if metadata.uid() != owner {
        return Some(format!(
            "{label} is owned by uid {}, expected the `flowd` account (uid {owner})",
            metadata.uid()
        ));
    }
    if metadata.gid() != group {
        return Some(format!(
            "{label} has gid {}, expected gid {group}",
            metadata.gid()
        ));
    }
    None
}

fn worker_isolation(layout: &ProtectedLayout, clients_gid: Option<u32>) -> Option<String> {
    let mut problems = Vec::new();
    if let Ok(metadata) = std::fs::symlink_metadata(&layout.run_dir) {
        if metadata.mode() & 0o007 != 0 {
            problems.push("/run/flowd/ is world-accessible".to_string());
        }
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&layout.socket) {
        if metadata.mode() & 0o007 != 0 {
            problems.push("/run/flowd/flowd.sock is world-accessible".to_string());
        }
    }
    match std::fs::symlink_metadata(&layout.push_key) {
        Ok(metadata) => {
            if metadata.mode() & 0o077 != 0 {
                problems.push("/etc/flowd/push-key is readable beyond its owner".to_string());
            }
            if clients_gid.is_some_and(|gid| metadata.gid() == gid) {
                problems.push("/etc/flowd/push-key belongs to the worker group".to_string());
            }
            if metadata.file_type().is_symlink() {
                problems.push("/etc/flowd/push-key is a symlink".to_string());
            }
        }
        Err(_) => problems.push("/etc/flowd/push-key is missing".to_string()),
    }
    if problems.is_empty() {
        None
    } else {
        Some(problems.join(", "))
    }
}

/// Resolve the real process identity via NSS and qualify the layout the
/// loaded config describes. Never fails: an unresolved account is simply a
/// failed `separate_uid` check, which is the developer profile by name.
pub fn qualify_real(config_path: &Path, run_root: &Path, socket: &Path) -> Qualification {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let identity = ProcessIdentity {
        euid,
        flowd_uid: crate::selfcheck::uid_of("flowd").ok(),
        flowd_gid: crate::selfcheck::gid_of("flowd").ok(),
        clients_gid: crate::selfcheck::gid_of("flowd-clients").ok(),
    };
    qualify(
        &identity,
        &ProtectedLayout::from_config(config_path, run_root, socket),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        dir: PathBuf,
        layout: ProtectedLayout,
        identity: ProcessIdentity,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A supplementary gid of this process other than its primary gid, when
    /// one exists — lets the fixture give `flowd-clients` a distinct gid.
    fn other_gid(primary: u32) -> u32 {
        let mut groups = vec![0 as libc::gid_t; 128];
        // SAFETY: `groups` is a writable buffer of the length passed.
        let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        if n > 0 {
            groups.truncate(n as usize);
            if let Some(gid) = groups.iter().copied().find(|gid| *gid != primary) {
                return gid;
            }
        }
        primary
    }

    /// A complete protected layout owned by the current process at exactly
    /// §3's modes, with an identity that says this process *is* `flowd`.
    fn protected_fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "flowd-profile-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let etc = dir.join("etc/flowd");
        let run_dir = dir.join("run/flowd");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(run_dir.join("runs")).unwrap();
        // SAFETY: both calls take no arguments and cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let clients_gid = other_gid(gid);

        for name in ["config.yaml", "policy.yaml", "push-key"] {
            let path = etc.join(name);
            std::fs::write(&path, b"").unwrap();
            set_mode(&path, 0o600);
        }
        set_mode(&etc, 0o700);
        std::os::unix::fs::chown(&run_dir, None, Some(clients_gid)).unwrap();
        set_mode(&run_dir, 0o750);

        let layout = ProtectedLayout::from_config(
            &etc.join("config.yaml"),
            &run_dir.join("runs"),
            &run_dir.join("flowd.sock"),
        );
        let identity = ProcessIdentity {
            euid: uid,
            flowd_uid: Some(uid),
            flowd_gid: Some(gid),
            clients_gid: Some(clients_gid),
        };
        Fixture {
            dir,
            layout,
            identity,
        }
    }

    fn failed_names(q: &Qualification) -> Vec<&'static str> {
        q.failed().map(|c| c.name).collect()
    }

    #[test]
    fn a_compliant_layout_run_as_the_flowd_account_qualifies_as_protected() {
        let f = protected_fixture("pass");
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(failed_names(&q), Vec::<&str>::new(), "{q:?}");
        assert_eq!(q.profile, InstallProfile::Protected);
        assert_eq!(q.checks.len(), 8);
        assert_eq!(
            q.diagnostic_line(),
            "flowd: install profile: protected (8 protected checks passed)"
        );
    }

    #[test]
    fn layout_from_config_derives_siblings_and_run_dir() {
        let layout = ProtectedLayout::from_config(
            Path::new("/etc/flowd/config.yaml"),
            Path::new("/run/flowd/runs"),
            Path::new("/run/flowd/flowd.sock"),
        );
        assert_eq!(layout.policy_path, PathBuf::from("/etc/flowd/policy.yaml"));
        assert_eq!(layout.push_key, PathBuf::from("/etc/flowd/push-key"));
        assert_eq!(layout.run_dir, PathBuf::from("/run/flowd"));
    }

    /// The same-user dogfood install: no `flowd` account anywhere. Every
    /// ownership check fails by name and the profile is developer.
    #[test]
    fn a_same_user_install_reports_developer_and_names_every_failed_check() {
        let f = protected_fixture("dogfood");
        let identity = ProcessIdentity {
            euid: f.identity.euid,
            flowd_uid: None,
            flowd_gid: None,
            clients_gid: None,
        };
        let q = qualify(&identity, &f.layout);
        assert_eq!(q.profile, InstallProfile::Developer);
        assert_eq!(
            failed_names(&q),
            vec![
                "separate_uid",
                "service_groups",
                "socket_dir_custody",
                "config_custody",
                "policy_custody",
                "push_key_custody",
            ]
        );
        let line = q.diagnostic_line();
        assert!(
            line.starts_with("flowd: install profile: developer (protected qualification failed: "),
            "{line}"
        );
        assert!(
            line.contains("separate_uid: no `flowd` system account resolves on this host"),
            "{line}"
        );
        assert!(line.contains("push_key_custody:"), "{line}");
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn running_as_a_different_uid_than_the_flowd_account_fails_separate_uid() {
        let f = protected_fixture("other-uid");
        let identity = ProcessIdentity {
            flowd_uid: Some(f.identity.euid.wrapping_add(1)),
            ..f.identity
        };
        let q = qualify(&identity, &f.layout);
        assert_eq!(q.profile, InstallProfile::Developer);
        assert!(failed_names(&q).contains(&"separate_uid"));
        let failure = q.failed().next().unwrap().failure.clone().unwrap();
        assert!(failure.contains("not the `flowd` account"), "{failure}");
    }

    #[test]
    fn a_root_flowd_account_is_not_protected() {
        let f = protected_fixture("root");
        let identity = ProcessIdentity {
            euid: 0,
            flowd_uid: Some(0),
            ..f.identity
        };
        let q = qualify(&identity, &f.layout);
        assert_eq!(failed_names(&q)[0], "separate_uid");
        assert_eq!(
            q.checks[0].failure.as_deref(),
            Some("the `flowd` account is root (uid 0)")
        );
    }

    #[test]
    fn a_group_readable_push_key_fails_custody_and_worker_isolation() {
        let f = protected_fixture("push-key-mode");
        set_mode(&f.layout.push_key, 0o640);
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(q.profile, InstallProfile::Developer);
        assert_eq!(
            failed_names(&q),
            vec!["push_key_custody", "worker_isolation"]
        );
        let line = q.diagnostic_line();
        assert!(
            line.contains("push_key_custody: /etc/flowd/push-key has mode 0640, looser than 0600"),
            "{line}"
        );
        assert!(
            line.contains("worker_isolation: /etc/flowd/push-key is readable beyond its owner"),
            "{line}"
        );
    }

    #[test]
    fn a_push_key_owned_by_the_worker_group_fails_worker_isolation() {
        let f = protected_fixture("push-key-group");
        if f.identity.clients_gid == f.identity.flowd_gid {
            // This process belongs to a single group, so the fixture cannot
            // tell the two groups apart; nothing to prove here.
            return;
        }
        std::os::unix::fs::chown(&f.layout.push_key, None, f.identity.clients_gid).unwrap();
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(
            failed_names(&q),
            vec!["push_key_custody", "worker_isolation"]
        );
        assert!(q
            .diagnostic_line()
            .contains("/etc/flowd/push-key belongs to the worker group"));
    }

    #[test]
    fn a_world_accessible_socket_dir_fails_socket_dir_custody_and_worker_isolation() {
        let f = protected_fixture("run-dir");
        set_mode(&f.layout.run_dir, 0o755);
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(
            failed_names(&q),
            vec!["socket_dir_custody", "worker_isolation"]
        );
        assert!(q
            .diagnostic_line()
            .contains("worker_isolation: /run/flowd/ is world-accessible"));
    }

    #[test]
    fn a_loose_config_or_policy_fails_by_name() {
        let f = protected_fixture("config-mode");
        set_mode(&f.layout.config_path, 0o644);
        set_mode(&f.layout.policy_path, 0o660);
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(failed_names(&q), vec!["config_custody", "policy_custody"]);
        assert!(q
            .diagnostic_line()
            .contains("config_custody: /etc/flowd/config.yaml has mode 0644, looser than 0600"));
    }

    /// The socket does not exist before flowd binds it, so its absence is
    /// not a failure; a stale one with a loose mode is.
    #[test]
    fn socket_is_checked_only_when_present() {
        let f = protected_fixture("socket");
        assert!(!f.layout.socket.exists());
        assert_eq!(
            qualify(&f.identity, &f.layout).profile,
            InstallProfile::Protected
        );
        std::fs::write(&f.layout.socket, b"").unwrap();
        std::os::unix::fs::chown(&f.layout.socket, None, f.identity.clients_gid).unwrap();
        set_mode(&f.layout.socket, 0o660);
        assert_eq!(
            qualify(&f.identity, &f.layout).profile,
            InstallProfile::Protected
        );
        set_mode(&f.layout.socket, 0o666);
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(failed_names(&q), vec!["socket_custody", "worker_isolation"]);
    }

    #[test]
    fn a_missing_push_key_fails_custody_and_worker_isolation() {
        let f = protected_fixture("no-push-key");
        std::fs::remove_file(&f.layout.push_key).unwrap();
        let q = qualify(&f.identity, &f.layout);
        assert_eq!(
            failed_names(&q),
            vec!["push_key_custody", "worker_isolation"]
        );
        assert!(q
            .diagnostic_line()
            .contains("/etc/flowd/push-key is missing"));
    }

    /// `qualify_real` on this development host: there is no `flowd`
    /// account running this test, so the real path reports developer.
    #[test]
    fn qualify_real_on_a_same_user_host_reports_developer() {
        let f = protected_fixture("real");
        let q = qualify_real(
            &f.layout.config_path,
            &f.layout.run_dir.join("runs"),
            &f.layout.socket,
        );
        // Whatever this host's account table says, this process is not
        // running as a `flowd` service account.
        let flowd_uid = crate::selfcheck::uid_of("flowd").ok();
        if flowd_uid != Some(f.identity.euid) {
            assert_eq!(q.profile, InstallProfile::Developer);
            assert!(!q.diagnostic_line().contains("protected ("));
        }
    }
}
