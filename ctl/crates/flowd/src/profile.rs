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
//! looked up, or not), a [`ProtectedLayout`] (paths) and a [`HostView`]
//! (how a path's owner and mode are read). Production wires
//! [`RealHost`] (`symlink_metadata`) and real NSS lookups through
//! [`qualify_real`]; the unit tests supply a fabricated host, so every test
//! is deterministic whether it runs as root, as an unprivileged user, or on
//! a host that happens to have a `flowd` account.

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
            // `closed_account::qualify` prints its own line, and `qualify` here never earns that profile.
            InstallProfile::Developer | InstallProfile::ProtectedClosedAccount => {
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
    /// The socket's directory, `run_root`'s parent.
    pub run_dir: PathBuf,
    /// The socket. May not exist yet at startup (flowd binds it
    /// after this check); when it does exist, its custody is verified.
    pub socket: PathBuf,
    pub push_key: PathBuf,
}

impl ProtectedLayout {
    /// Derive the layout the same way `crate::selfcheck::real_paths` does:
    /// `policy.yaml` and `push-key` are `config.yaml`'s siblings, and
    /// the socket's directory is `run_root`'s parent.
    pub fn from_config(config_path: &Path, run_root: &Path, socket: &Path) -> Self {
        let etc_dir = crate::selfcheck::sibling_dir(config_path);
        let run_dir = crate::selfcheck::sibling_dir(run_root);
        ProtectedLayout {
            config_path: config_path.to_path_buf(),
            policy_path: etc_dir.join("policy.yaml"),
            run_dir,
            socket: socket.to_path_buf(),
            push_key: etc_dir.join("push-key"),
        }
    }
}

/// What the qualifier needs to know about one path: its owner, group,
/// permission bits and whether it is a symlink. `None` from
/// [`HostView::stat`] means the path does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathStat {
    pub uid: u32,
    pub gid: u32,
    /// The permission bits (`st_mode & 0o7777`).
    pub mode: u32,
    pub is_symlink: bool,
}

/// How [`qualify`] reads the filesystem. Production is [`RealHost`]; tests
/// supply a fabricated table so the outcome never depends on who is
/// running the test suite.
pub trait HostView {
    fn stat(&self, path: &Path) -> Option<PathStat>;
}

/// The real filesystem, via `symlink_metadata` (never following a symlink,
/// so a key that is a link is seen as one).
#[derive(Debug, Clone, Copy, Default)]
pub struct RealHost;

impl HostView for RealHost {
    fn stat(&self, path: &Path) -> Option<PathStat> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        Some(PathStat {
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode() & 0o7777,
            is_symlink: metadata.file_type().is_symlink(),
        })
    }
}

/// Decide the active install profile. `Protected` iff every check passes.
pub fn qualify(
    identity: &ProcessIdentity,
    layout: &ProtectedLayout,
    host: &dyn HostView,
) -> Qualification {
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
            host,
            &layout.run_dir,
            &format!("{}/", layout.run_dir.display()),
            owner,
            clients_gid,
            0o750,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "socket_custody",
        failure: custody(
            host,
            &layout.socket,
            &layout.socket.display().to_string(),
            owner,
            clients_gid,
            0o660,
            false,
        ),
    });
    checks.push(ProfileCheck {
        name: "config_custody",
        failure: custody(
            host,
            &layout.config_path,
            &layout.config_path.display().to_string(),
            owner,
            flowd_gid,
            0o600,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "policy_custody",
        failure: custody(
            host,
            &layout.policy_path,
            &layout.policy_path.display().to_string(),
            owner,
            flowd_gid,
            0o600,
            true,
        ),
    });
    checks.push(ProfileCheck {
        name: "push_key_custody",
        failure: custody(
            host,
            &layout.push_key,
            &layout.push_key.display().to_string(),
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
        failure: worker_isolation(host, layout, clients_gid),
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
    host: &dyn HostView,
    path: &Path,
    label: &str,
    owner: Option<u32>,
    group: Option<u32>,
    max_mode: u32,
    must_exist: bool,
) -> Option<String> {
    let stat = match host.stat(path) {
        Some(stat) => stat,
        None if !must_exist => return None,
        None => return Some(format!("{label} ({}) must exist", path.display())),
    };
    let (Some(owner), Some(group)) = (owner, group) else {
        return Some(format!(
            "{label} ownership cannot be verified without the `flowd` account and groups"
        ));
    };
    if stat.mode & !max_mode != 0 {
        return Some(format!(
            "{label} has mode {:04o}, looser than {max_mode:04o}",
            stat.mode
        ));
    }
    if stat.uid != owner {
        return Some(format!(
            "{label} is owned by uid {}, expected the `flowd` account (uid {owner})",
            stat.uid
        ));
    }
    if stat.gid != group {
        return Some(format!(
            "{label} has gid {}, expected gid {group}",
            stat.gid
        ));
    }
    None
}

fn worker_isolation(
    host: &dyn HostView,
    layout: &ProtectedLayout,
    clients_gid: Option<u32>,
) -> Option<String> {
    let mut problems = Vec::new();
    if let Some(stat) = host.stat(&layout.run_dir) {
        if stat.mode & 0o007 != 0 {
            problems.push(format!("{}/ is world-accessible", layout.run_dir.display()));
        }
    }
    if let Some(stat) = host.stat(&layout.socket) {
        if stat.mode & 0o007 != 0 {
            problems.push(format!("{} is world-accessible", layout.socket.display()));
        }
    }
    match host.stat(&layout.push_key) {
        Some(stat) => {
            if stat.mode & 0o077 != 0 {
                problems.push(format!(
                    "{} is readable beyond its owner",
                    layout.push_key.display()
                ));
            }
            if clients_gid.is_some_and(|gid| stat.gid == gid) {
                problems.push(format!(
                    "{} belongs to the worker group",
                    layout.push_key.display()
                ));
            }
            if stat.is_symlink {
                problems.push(format!("{} is a symlink", layout.push_key.display()));
            }
        }
        None => problems.push(format!("{} is missing", layout.push_key.display())),
    }
    if problems.is_empty() {
        None
    } else {
        Some(problems.join(", "))
    }
}

/// Resolve the real process identity via NSS and qualify the layout the
/// loaded config describes against the real filesystem. Never fails: an
/// unresolved account is simply a failed `separate_uid` check, which is the
/// developer profile by name.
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
        &RealHost,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Fabricated ids: nothing here is this process's uid or gid, so the
    /// outcome is the same under root, under an ordinary user, and on a
    /// host that really has a `flowd` account.
    const FLOWD_UID: u32 = 4242;
    const FLOWD_GID: u32 = 4242;
    const CLIENTS_GID: u32 = 4243;

    /// An in-memory host: a path table the tests edit directly.
    #[derive(Default)]
    struct FakeHost {
        paths: HashMap<PathBuf, PathStat>,
    }

    impl FakeHost {
        fn set(&mut self, path: &Path, uid: u32, gid: u32, mode: u32) {
            self.paths.insert(
                path.to_path_buf(),
                PathStat {
                    uid,
                    gid,
                    mode,
                    is_symlink: false,
                },
            );
        }

        fn mode(&mut self, path: &Path, mode: u32) {
            self.paths.get_mut(path).expect("path in fixture").mode = mode;
        }

        fn gid(&mut self, path: &Path, gid: u32) {
            self.paths.get_mut(path).expect("path in fixture").gid = gid;
        }

        fn remove(&mut self, path: &Path) {
            self.paths.remove(path);
        }
    }

    impl HostView for FakeHost {
        fn stat(&self, path: &Path) -> Option<PathStat> {
            self.paths.get(path).copied()
        }
    }

    fn layout() -> ProtectedLayout {
        ProtectedLayout::from_config(
            Path::new("/etc/flowd/config.yaml"),
            Path::new("/run/flowd/runs"),
            Path::new("/run/flowd/flowd.sock"),
        )
    }

    /// A complete protected layout at exactly §3's modes, owned by the
    /// fabricated `flowd` account, with an identity that says this process
    /// *is* that account.
    fn protected_fixture() -> (ProcessIdentity, ProtectedLayout, FakeHost) {
        let layout = layout();
        let mut host = FakeHost::default();
        host.set(&layout.run_dir, FLOWD_UID, CLIENTS_GID, 0o750);
        host.set(&layout.config_path, FLOWD_UID, FLOWD_GID, 0o600);
        host.set(&layout.policy_path, FLOWD_UID, FLOWD_GID, 0o600);
        host.set(&layout.push_key, FLOWD_UID, FLOWD_GID, 0o600);
        let identity = ProcessIdentity {
            euid: FLOWD_UID,
            flowd_uid: Some(FLOWD_UID),
            flowd_gid: Some(FLOWD_GID),
            clients_gid: Some(CLIENTS_GID),
        };
        (identity, layout, host)
    }

    fn failed_names(q: &Qualification) -> Vec<&'static str> {
        q.failed().map(|c| c.name).collect()
    }

    #[test]
    fn a_compliant_layout_run_as_the_flowd_account_qualifies_as_protected() {
        let (identity, layout, host) = protected_fixture();
        let q = qualify(&identity, &layout, &host);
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
        let layout = layout();
        assert_eq!(layout.policy_path, PathBuf::from("/etc/flowd/policy.yaml"));
        assert_eq!(layout.push_key, PathBuf::from("/etc/flowd/push-key"));
        assert_eq!(layout.run_dir, PathBuf::from("/run/flowd"));
    }

    /// The same-user dogfood install: no `flowd` account anywhere, every
    /// path owned by the one user. Every ownership check fails by name and
    /// the profile is developer.
    #[test]
    fn a_same_user_install_reports_developer_and_names_every_failed_check() {
        let (_, layout, mut host) = protected_fixture();
        for path in [
            &layout.run_dir,
            &layout.config_path,
            &layout.policy_path,
            &layout.push_key,
        ] {
            host.paths.get_mut(path).unwrap().uid = 1000;
            host.paths.get_mut(path).unwrap().gid = 1000;
        }
        let identity = ProcessIdentity {
            euid: 1000,
            flowd_uid: None,
            flowd_gid: None,
            clients_gid: None,
        };
        let q = qualify(&identity, &layout, &host);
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
        assert!(
            line.contains(
                "push_key_custody: /etc/flowd/push-key ownership cannot be verified without \
                 the `flowd` account and groups"
            ),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn running_as_a_different_uid_than_the_flowd_account_fails_separate_uid() {
        let (identity, layout, host) = protected_fixture();
        let identity = ProcessIdentity {
            euid: 1000,
            ..identity
        };
        let q = qualify(&identity, &layout, &host);
        assert_eq!(q.profile, InstallProfile::Developer);
        assert_eq!(failed_names(&q), vec!["separate_uid"]);
        assert_eq!(
            q.checks[0].failure.as_deref(),
            Some("running as uid 1000, not the `flowd` account (uid 4242)")
        );
    }

    #[test]
    fn a_root_flowd_account_is_not_protected() {
        let (identity, layout, host) = protected_fixture();
        let identity = ProcessIdentity {
            euid: 0,
            flowd_uid: Some(0),
            ..identity
        };
        let q = qualify(&identity, &layout, &host);
        assert_eq!(failed_names(&q)[0], "separate_uid");
        assert_eq!(
            q.checks[0].failure.as_deref(),
            Some("the `flowd` account is root (uid 0)")
        );
    }

    #[test]
    fn a_missing_group_fails_service_groups_by_name() {
        let (identity, layout, host) = protected_fixture();
        let identity = ProcessIdentity {
            clients_gid: None,
            ..identity
        };
        let q = qualify(&identity, &layout, &host);
        assert!(q
            .diagnostic_line()
            .contains("service_groups: group `flowd-clients` does not resolve"));
    }

    #[test]
    fn a_group_readable_push_key_fails_custody_and_worker_isolation() {
        let (identity, layout, mut host) = protected_fixture();
        host.mode(&layout.push_key, 0o640);
        let q = qualify(&identity, &layout, &host);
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
        let (identity, layout, mut host) = protected_fixture();
        host.gid(&layout.push_key, CLIENTS_GID);
        let q = qualify(&identity, &layout, &host);
        assert_eq!(
            failed_names(&q),
            vec!["push_key_custody", "worker_isolation"]
        );
        let line = q.diagnostic_line();
        assert!(
            line.contains("push_key_custody: /etc/flowd/push-key has gid 4243, expected gid 4242"),
            "{line}"
        );
        assert!(
            line.contains("/etc/flowd/push-key belongs to the worker group"),
            "{line}"
        );
    }

    #[test]
    fn a_symlinked_push_key_fails_worker_isolation() {
        let (identity, layout, mut host) = protected_fixture();
        host.paths.get_mut(&layout.push_key).unwrap().is_symlink = true;
        let q = qualify(&identity, &layout, &host);
        assert_eq!(failed_names(&q), vec!["worker_isolation"]);
        assert!(q
            .diagnostic_line()
            .contains("worker_isolation: /etc/flowd/push-key is a symlink"));
    }

    #[test]
    fn a_world_accessible_socket_dir_fails_socket_dir_custody_and_worker_isolation() {
        let (identity, layout, mut host) = protected_fixture();
        host.mode(&layout.run_dir, 0o755);
        let q = qualify(&identity, &layout, &host);
        assert_eq!(
            failed_names(&q),
            vec!["socket_dir_custody", "worker_isolation"]
        );
        assert!(q
            .diagnostic_line()
            .contains("worker_isolation: /run/flowd/ is world-accessible"));
    }

    #[test]
    fn a_socket_dir_owned_by_another_uid_fails_socket_dir_custody() {
        let (identity, layout, mut host) = protected_fixture();
        host.paths.get_mut(&layout.run_dir).unwrap().uid = 1000;
        let q = qualify(&identity, &layout, &host);
        assert_eq!(failed_names(&q), vec!["socket_dir_custody"]);
        assert!(q.diagnostic_line().contains(
            "socket_dir_custody: /run/flowd/ is owned by uid 1000, expected the `flowd` \
             account (uid 4242)"
        ));
    }

    /// A same-user install that does not qualify for protected names the
    /// files it checked, which are under its own tree, and no system path
    /// (`flowd-xdg-default-paths`).
    #[test]
    fn a_user_layout_failure_names_the_user_paths_never_the_system_ones() {
        let (identity, _, host) = protected_fixture();
        let layout = ProtectedLayout::from_config(
            Path::new("/home/u/.config/flowd/config.yaml"),
            Path::new("/home/u/.local/state/flowd/run/runs"),
            Path::new("/home/u/.local/state/flowd/run/flowd.sock"),
        );
        let q = qualify(&identity, &layout, &host);
        assert_eq!(q.profile, InstallProfile::Developer);
        let line = q.diagnostic_line();
        assert!(line.contains("/home/u/.config/flowd/push-key"), "{line}");
        assert!(!line.contains("/etc/flowd"), "{line}");
        assert!(!line.contains("/run/flowd"), "{line}");
    }

    #[test]
    fn a_loose_config_or_policy_fails_by_name() {
        let (identity, layout, mut host) = protected_fixture();
        host.mode(&layout.config_path, 0o644);
        host.mode(&layout.policy_path, 0o660);
        let q = qualify(&identity, &layout, &host);
        assert_eq!(failed_names(&q), vec!["config_custody", "policy_custody"]);
        assert!(q
            .diagnostic_line()
            .contains("config_custody: /etc/flowd/config.yaml has mode 0644, looser than 0600"));
    }

    /// The socket does not exist before flowd binds it, so its absence is
    /// not a failure; a stale one with a loose mode is.
    #[test]
    fn socket_is_checked_only_when_present() {
        let (identity, layout, mut host) = protected_fixture();
        assert!(host.stat(&layout.socket).is_none());
        assert_eq!(
            qualify(&identity, &layout, &host).profile,
            InstallProfile::Protected
        );
        host.set(&layout.socket, FLOWD_UID, CLIENTS_GID, 0o660);
        assert_eq!(
            qualify(&identity, &layout, &host).profile,
            InstallProfile::Protected
        );
        host.mode(&layout.socket, 0o666);
        let q = qualify(&identity, &layout, &host);
        assert_eq!(failed_names(&q), vec!["socket_custody", "worker_isolation"]);
    }

    #[test]
    fn a_missing_push_key_or_config_fails_by_name() {
        let (identity, layout, mut host) = protected_fixture();
        host.remove(&layout.push_key);
        host.remove(&layout.config_path);
        let q = qualify(&identity, &layout, &host);
        assert_eq!(
            failed_names(&q),
            vec!["config_custody", "push_key_custody", "worker_isolation"]
        );
        let line = q.diagnostic_line();
        assert!(
            line.contains(
                "config_custody: /etc/flowd/config.yaml (/etc/flowd/config.yaml) must exist"
            ),
            "{line}"
        );
        assert!(line.contains("/etc/flowd/push-key is missing"), "{line}");
    }

    /// `RealHost` reads what is actually on disk, in the shape the fake
    /// provides: proven on a file this process creates, with no assumption
    /// about which uid that is.
    #[test]
    fn real_host_reports_owner_mode_and_symlink_of_a_real_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "flowd-profile-realhost-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("key");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        let expected = std::fs::metadata(&file).unwrap();
        let stat = RealHost.stat(&file).unwrap();
        assert_eq!(stat.uid, expected.uid());
        assert_eq!(stat.gid, expected.gid());
        assert_eq!(stat.mode, 0o640);
        assert!(!stat.is_symlink);
        assert!(RealHost.stat(&link).unwrap().is_symlink);
        assert!(RealHost.stat(&dir.join("absent")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `qualify_real` on whatever host runs this suite: the result is
    /// developer unless this process really is a non-root `flowd` account,
    /// which no test environment of this repo is.
    #[test]
    fn qualify_real_on_a_non_flowd_process_reports_developer() {
        // SAFETY: no arguments, cannot fail.
        let euid = unsafe { libc::geteuid() };
        let flowd_uid = crate::selfcheck::uid_of("flowd").ok();
        if flowd_uid == Some(euid) && euid != 0 {
            forge_test_skip::skipping!(
                "this process runs as the flowd user, which is a flowd process"
            );
            return;
        }
        let q = qualify_real(
            Path::new("/nonexistent/etc/flowd/config.yaml"),
            Path::new("/nonexistent/run/flowd/runs"),
            Path::new("/nonexistent/run/flowd/flowd.sock"),
        );
        assert_eq!(q.profile, InstallProfile::Developer);
        assert_eq!(q.failed().next().unwrap().name, "separate_uid");
    }
}
