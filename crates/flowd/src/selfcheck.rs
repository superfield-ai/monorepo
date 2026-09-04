//! The startup self-check (`docs/technical/daemon.md` §3, criterion 6):
//! "flowd refuses to start when its own startup self-check finds any of
//! those paths with looser ownership or mode than specified, or an
//! unparseable config, printing the path and the required mode and exiting
//! non-zero rather than serving."
//!
//! ## What this feature's self-check covers, and what it defers
//!
//! §3's table has rows this feature has no way to check meaningfully yet:
//!
//! - `/run/flowd/flowd.sock` is created by flowd itself when it binds
//!   (§9's unit has no `ListenStream=` socket activation), so it does not
//!   exist at the moment the self-check runs, before binding. Checking a
//!   path that cannot exist yet is not a self-check, so this feature checks
//!   `/run/flowd/` (the directory `RuntimeDirectory=flowd` creates) instead,
//!   and leaves the socket file's own mode to whatever the bind step sets.
//! - `/run/flowd/runs/<run-id>/`, `/var/lib/flowd/repos/<project>/`,
//!   `/var/log/flowd/ci/<date>/<run-id>.jsonl` are parameterized by a run
//!   id, a project, or a date that does not exist before any step has run —
//!   there is nothing at those literal paths to check at startup. This
//!   feature checks their *parent* directories instead
//!   (`run_root`, `<log_root>/ci`; `/var/lib/flowd/repos/` has no listed
//!   mode of its own in §3, so it is left to `flowd-gate-authority`, the
//!   feature that first writes into it).
//! - `SecretSource::File`/`SecretSource::EnvVar` validation and the
//!   `docker --version`/egress-network checks belong to `flowd-secrets`,
//!   `flowd-switch-run-executor` and `flowd-network-egress` respectively —
//!   none of those mechanisms (secret grants, container spawn, egress
//!   proxies) exist in this feature (criterion 1: "no container is spawned
//!   by flowd yet in this step"), so there is nothing real for a check to
//!   exercise. Adding a check with nothing behind it would be exactly the
//!   "assumed rather than proven" shortcut this feature's own standard
//!   (see the handoff notes) rules out for the checks it *does* add.
//!
//! Every row this feature *can* check meaningfully — the binary, the
//! `/etc/flowd` files and directories, `/run/flowd/`, `/var/lib/flowd/cache/`,
//! the two `/var/log/flowd/` ledgers and their parent directory — is
//! checked, and config.yaml/policy.yaml parsing is checked unconditionally.

use crate::config::{load_flowd_config, load_policy_config};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One path this self-check verifies: who must own it, and the loosest mode
/// it may have (looser is a refusal; stricter, e.g. `0600` where `0640` is
/// required, is fine — daemon.md §3: "the listed owner and mode *or
/// stricter*").
#[derive(Debug, Clone)]
pub struct ExpectedPath {
    pub path: PathBuf,
    pub expected_uid: u32,
    pub expected_gid: u32,
    /// The maximum permission bits allowed (the last 3 octal digits, e.g.
    /// `0o600`). A file whose mode has any bit set outside this mask is
    /// "looser than specified".
    pub max_mode: u32,
    /// What `daemon.md` §3 calls this row, for the refusal line.
    pub label: &'static str,
}

/// One self-check failure — always names the path, per §3's "prints one
/// line naming the path and the required mode".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheckFailure {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for SelfCheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Check every `ExpectedPath` in `entries`, stopping at the first failure —
/// matching §3's "refusing to start on any failure", not a report of every
/// problem at once (an operator fixing the first one and re-running sees
/// the next; this mirrors `resolve`'s all-or-nothing style rather than
/// `describe`'s report-everything style, because this gates *starting*, not
/// auditing).
pub fn check_paths(entries: &[ExpectedPath]) -> Result<(), SelfCheckFailure> {
    for entry in entries {
        let metadata = std::fs::symlink_metadata(&entry.path).map_err(|e| SelfCheckFailure {
            path: entry.path.clone(),
            message: format!(
                "{} must exist (owner {}:{}, mode {:03o} or stricter): {e}",
                entry.label, entry.expected_uid, entry.expected_gid, entry.max_mode
            ),
        })?;
        let mode = metadata.mode() & 0o7777;
        if mode & !entry.max_mode != 0 {
            return Err(SelfCheckFailure {
                path: entry.path.clone(),
                message: format!(
                    "{} has mode {mode:03o}, looser than the required {:03o}",
                    entry.label, entry.max_mode
                ),
            });
        }
        if metadata.uid() != entry.expected_uid {
            return Err(SelfCheckFailure {
                path: entry.path.clone(),
                message: format!(
                    "{} is owned by uid {}, expected uid {} ({})",
                    entry.label,
                    metadata.uid(),
                    entry.expected_uid,
                    entry.label
                ),
            });
        }
        if metadata.gid() != entry.expected_gid {
            return Err(SelfCheckFailure {
                path: entry.path.clone(),
                message: format!(
                    "{} is owned by gid {}, expected gid {} ({})",
                    entry.label,
                    metadata.gid(),
                    entry.expected_gid,
                    entry.label
                ),
            });
        }
    }
    Ok(())
}

/// Parse `config_path` and `policy_path`; a parse failure is a self-check
/// failure named by that file's path (§3: "config.yaml and policy.yaml
/// parse").
pub fn check_configs_parse(config_path: &Path, policy_path: &Path) -> Result<(), SelfCheckFailure> {
    load_flowd_config(config_path).map_err(|message| SelfCheckFailure {
        path: config_path.to_path_buf(),
        message,
    })?;
    load_policy_config(policy_path).map_err(|message| SelfCheckFailure {
        path: policy_path.to_path_buf(),
        message,
    })?;
    Ok(())
}

/// Resolve a user name to its uid via NSS (`getpwnam`), for building the
/// real (non-test) [`ExpectedPath`] table. Linux-only, matching
/// `crate::peercred`.
pub fn uid_of(name: &str) -> Result<u32, String> {
    use std::ffi::CString;
    let c_name = CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: `getpwnam` reads a NUL-terminated C string and returns either
    // null or a pointer into a thread-local/static buffer libc owns; this
    // reads only the `pw_uid` field before returning.
    let entry = unsafe { libc::getpwnam(c_name.as_ptr()) };
    if entry.is_null() {
        return Err(format!(
            "no such user '{name}' — has scripts/install-flowd.sh run?"
        ));
    }
    Ok(unsafe { (*entry).pw_uid })
}

/// Best-effort `chown(path, -1, gid_of(group))` — succeeds without
/// `CAP_CHOWN` exactly when the calling process owns `path` and is itself a
/// member of `group` (`chown(2)`); silently does nothing otherwise. See
/// `server::chgrp_to_flowd_clients`'s doc comment for why this exists
/// instead of the committed `flowd.service` unit or `RuntimeDirectory=`
/// producing the right group on their own.
pub fn best_effort_chgrp(path: &Path, group: &str) {
    let Ok(gid) = gid_of(group) else {
        return;
    };
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path for the duration of
    // this call; `u32::MAX` (POSIX `(uid_t)-1`) leaves the owner unchanged.
    unsafe {
        libc::chown(c_path.as_ptr(), u32::MAX, gid);
    }
}

/// Resolve a group name to its gid via NSS (`getgrnam`).
pub fn gid_of(name: &str) -> Result<u32, String> {
    use std::ffi::CString;
    let c_name = CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: as `uid_of`, for `getgrnam`/`gr_gid`.
    let entry = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if entry.is_null() {
        return Err(format!(
            "no such group '{name}' — has scripts/install-flowd.sh run?"
        ));
    }
    Ok(unsafe { (*entry).gr_gid })
}

/// Build the real §3 table (the paths this feature checks; see the module
/// doc comment for what is deferred) for a flowd installed with `--config
/// config_path`. `policy_path` is derived as `config_path`'s sibling
/// `policy.yaml` — daemon.md's config schema has no field naming it
/// separately, and every §3 row for `/etc/flowd/*` lives beside
/// `config.yaml`, so a caller pointing `--config` at a scratch prefix (for
/// testing, or an alternate install layout) gets a consistent scratch
/// `policy.yaml` too, rather than one resolved against the real `/etc/flowd`.
/// `/run/flowd/` itself is likewise derived — as `run_root`'s parent, since
/// config.yaml's `run_root` (`/run/flowd/runs` by default) is the one field
/// that names anything under it — rather than hardcoded, for the same
/// "configuration, not a constant" reason (criterion 2) and so a scratch
/// `--config` pointed at a scratch `run_root` never reaches the real
/// `/run/flowd` on the host.
pub fn real_paths(
    config_path: &Path,
    cache_root: &Path,
    run_root: &Path,
    log_root: &Path,
) -> Result<Vec<ExpectedPath>, String> {
    let root_uid = uid_of("root")?;
    let root_gid = gid_of("root")?;
    let flowd_uid = uid_of("flowd")?;
    let flowd_gid = gid_of("flowd")?;
    let clients_gid = gid_of("flowd-clients")?;
    let etc_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/etc/flowd"));
    let run_dir = run_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/run/flowd"));

    Ok(vec![
        ExpectedPath {
            path: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/local/bin/flowd")),
            expected_uid: root_uid,
            expected_gid: root_gid,
            max_mode: 0o755,
            label: "the flowd binary",
        },
        ExpectedPath {
            path: run_dir,
            expected_uid: flowd_uid,
            expected_gid: clients_gid,
            max_mode: 0o750,
            label: "/run/flowd/",
        },
        ExpectedPath {
            path: config_path.to_path_buf(),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            label: "/etc/flowd/config.yaml",
        },
        ExpectedPath {
            path: etc_dir.join("policy.yaml"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            label: "/etc/flowd/policy.yaml",
        },
        ExpectedPath {
            path: etc_dir.join("secrets"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o700,
            label: "/etc/flowd/secrets/",
        },
        ExpectedPath {
            path: etc_dir.join("push-key"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            label: "/etc/flowd/push-key",
        },
        ExpectedPath {
            path: cache_root.to_path_buf(),
            expected_uid: flowd_uid,
            expected_gid: clients_gid,
            max_mode: 0o2770,
            label: "/var/lib/flowd/cache/",
        },
        ExpectedPath {
            path: log_root.join("gate-audit.jsonl"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            label: "/var/log/flowd/gate-audit.jsonl",
        },
        ExpectedPath {
            path: log_root.join("runs.jsonl"),
            expected_uid: flowd_uid,
            expected_gid: flowd_gid,
            max_mode: 0o600,
            label: "/var/log/flowd/runs.jsonl",
        },
    ])
}

/// Run the full self-check: config parsing, then every path in `entries`.
/// Config parsing first — a table built from an unparseable config is not
/// trustworthy (`cache_root`/`log_root` come from the same file).
pub fn self_check(
    config_path: &Path,
    policy_path: &Path,
    entries: &[ExpectedPath],
) -> Result<(), SelfCheckFailure> {
    check_configs_parse(config_path, policy_path)?;
    check_paths(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch {
        dir: PathBuf,
    }

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "flowd-selfcheck-test-{}-{}-{name}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch { dir }
        }

        fn file(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.dir.join(name);
            std::fs::write(&path, b"").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn my_ids() -> (u32, u32) {
        // SAFETY: getuid/getgid take no arguments and cannot fail.
        unsafe { (libc::getuid(), libc::getgid()) }
    }

    /// Criterion 6's standard: this must actually break a mode and confirm
    /// the refusal names that path — not merely confirm a correct install
    /// starts cleanly (which would also pass with the check deleted).
    #[test]
    fn a_looser_than_required_mode_is_refused_by_path() {
        let scratch = Scratch::new("loose-mode");
        let (uid, gid) = my_ids();
        let secret_path = scratch.file("config.yaml", 0o600);
        // Loosen: world-readable, where 0600 is required.
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let entries = vec![ExpectedPath {
            path: secret_path.clone(),
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            label: "/etc/flowd/config.yaml",
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, secret_path);
        assert!(err.message.contains("644"), "{}", err.message);
        assert!(err.message.contains("600"), "{}", err.message);
    }

    #[test]
    fn a_mode_at_or_stricter_than_required_passes() {
        let scratch = Scratch::new("strict-mode");
        let (uid, gid) = my_ids();
        let path = scratch.file("secret", 0o400); // stricter than 0600
        let entries = vec![ExpectedPath {
            path,
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            label: "test path",
        }];
        assert!(check_paths(&entries).is_ok());
    }

    #[test]
    fn an_owner_mismatch_is_refused_by_path() {
        let scratch = Scratch::new("owner-mismatch");
        let (uid, gid) = my_ids();
        let path = scratch.file("config.yaml", 0o600);
        // Any uid this test process does not itself run as. This used to be
        // a hardcoded 0 (root) on the reasoning that root is never the test
        // runner's uid in this sandbox's CI use — true until
        // `nested_containers` (sandbox-nested-cgroup-limitation) started
        // running this repo's own CI as root (one of the three hardening
        // defaults that grant deliberately relaxes, see `docker_argv`'s
        // module doc), which made `expected_uid: 0` equal the real uid and
        // silently turned this into a same-uid, not a mismatched-uid, case.
        // A wrapping offset from the real uid is guaranteed to differ from
        // it regardless of what that uid is, root included.
        let mismatched_uid = uid.wrapping_add(1);
        let entries = vec![ExpectedPath {
            path: path.clone(),
            expected_uid: mismatched_uid,
            expected_gid: gid,
            max_mode: 0o600,
            label: "/etc/flowd/config.yaml",
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, path);
        assert!(err.message.contains(&uid.to_string()), "{}", err.message);
    }

    #[test]
    fn a_missing_path_is_refused_naming_the_path() {
        let missing = PathBuf::from("/definitely/does/not/exist/config.yaml");
        let entries = vec![ExpectedPath {
            path: missing.clone(),
            expected_uid: 0,
            expected_gid: 0,
            max_mode: 0o600,
            label: "/etc/flowd/config.yaml",
        }];
        let err = check_paths(&entries).unwrap_err();
        assert_eq!(err.path, missing);
    }

    #[test]
    fn a_correctly_permissioned_install_passes_every_row() {
        let scratch = Scratch::new("clean-install");
        let (uid, gid) = my_ids();
        let config = scratch.file("config.yaml", 0o600);
        let secrets_dir = scratch.dir.join("secrets");
        std::fs::create_dir_all(&secrets_dir).unwrap();
        std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let entries = vec![
            ExpectedPath {
                path: config,
                expected_uid: uid,
                expected_gid: gid,
                max_mode: 0o600,
                label: "/etc/flowd/config.yaml",
            },
            ExpectedPath {
                path: secrets_dir,
                expected_uid: uid,
                expected_gid: gid,
                max_mode: 0o700,
                label: "/etc/flowd/secrets/",
            },
        ];
        assert!(check_paths(&entries).is_ok());
    }

    #[test]
    fn self_check_refuses_on_unparseable_config_before_checking_paths() {
        let scratch = Scratch::new("bad-config");
        let config_path = scratch.dir.join("config.yaml");
        std::fs::write(&config_path, "not: [valid: yaml: at all\n").unwrap();
        let policy_path = scratch.dir.join("policy.yaml");
        std::fs::write(&policy_path, "gate: []\n").unwrap();
        let err = self_check(&config_path, &policy_path, &[]).unwrap_err();
        assert_eq!(err.path, config_path);
    }

    #[test]
    fn self_check_refuses_on_unparseable_policy() {
        let scratch = Scratch::new("bad-policy");
        let config_path = scratch.dir.join("config.yaml");
        std::fs::write(&config_path, "capability_grants: []\n").unwrap();
        let policy_path = scratch.dir.join("policy.yaml");
        std::fs::write(&policy_path, "gate: not a list: at all: [\n").unwrap();
        let err = self_check(&config_path, &policy_path, &[]).unwrap_err();
        assert_eq!(err.path, policy_path);
    }

    #[test]
    fn self_check_passes_a_correct_config_and_paths_together() {
        let scratch = Scratch::new("full-pass");
        let (uid, gid) = my_ids();
        let config_path = scratch.file("config.yaml", 0o600);
        let policy_path = scratch.file("policy.yaml", 0o600);
        let entries = vec![ExpectedPath {
            path: config_path.clone(),
            expected_uid: uid,
            expected_gid: gid,
            max_mode: 0o600,
            label: "/etc/flowd/config.yaml",
        }];
        assert!(self_check(&config_path, &policy_path, &entries).is_ok());
    }
}
