//! The user each CCSD role of `melt init-host` runs as, and every refusal of one.
//!
//! A role's user is the `user` of its `start` entry, else `users.core` for core and `users.service` for the seal
//! service, else the calling user. The first two are asked for by name, so a user that cannot be used is refused and
//! never replaced by the caller.
//!
//! Canonical doc: "The CCSD roles under their own users" in `melt/docs/design/deploy.md`.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::cred_stage::{CORE, SEAL};
use crate::cred::settings::{Settings, Start};

const CAP_KILL: u32 = 5;
/// What starting a process as another user takes.
const START_CAPS: [(u32, &str); 2] = [(7, "CAP_SETUID"), (6, "CAP_SETGID")];
/// The kernel reads this id as "leave it as it is", so a process given it would keep the caller's.
const NO_CHANGE: u32 = u32::MAX;

/// TEST SEAM (debug builds only): the effective capability set, in hex. It passes no check of the kernel's.
#[cfg(debug_assertions)]
const TEST_CAPS: &str = "MELT_TEST_CRED_CAPS";
/// TEST SEAM (debug builds only): `PATH=UID` lines, each the owner of one path.
#[cfg(debug_assertions)]
const TEST_OWNERS: &str = "MELT_TEST_CRED_OWNERS";

/// The user and group a role's process gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
}

/// What the refusals read of this process and this host.
pub struct Facts {
    pub me: Account,
    /// The effective capabilities. None when they cannot be read.
    caps: u64,
    owners: Vec<(PathBuf, u32)>,
}

impl Facts {
    pub fn here() -> Facts {
        #[allow(unused_mut)]
        let mut facts = Facts {
            // SAFETY: neither call has a precondition.
            me: unsafe {
                Account {
                    uid: libc::geteuid(),
                    gid: libc::getegid(),
                }
            },
            caps: status_field("self", "CapEff")
                .and_then(|v| u64::from_str_radix(&v, 16).ok())
                .unwrap_or(0),
            owners: Vec::new(),
        };
        #[cfg(debug_assertions)]
        {
            if let Ok(caps) = std::env::var(TEST_CAPS) {
                facts.caps = u64::from_str_radix(&caps, 16).unwrap_or(0);
            }
            facts.owners = std::env::var(TEST_OWNERS)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.rsplit_once('='))
                .filter_map(|(path, uid)| Some((path.into(), uid.parse().ok()?)))
                .collect();
        }
        facts
    }

    fn holds(&self, cap: u32) -> bool {
        self.caps & (1 << cap) != 0
    }

    /// The owner of `path`, not following a link.
    fn owner(&self, path: &Path) -> io::Result<u32> {
        match self.owners.iter().find(|(p, _)| p == path) {
            Some((_, uid)) => Ok(*uid),
            None => std::fs::symlink_metadata(path).map(|m| m.uid()),
        }
    }

    /// The account `entry` asks for, or `None` when it asks for none and so runs as the caller. The account of the
    /// caller needs no entry in the user database and no capability: the process already is it.
    pub fn account(&self, settings: &Settings, entry: &Start) -> Result<Option<Account>, String> {
        let (key, uid, gid) = match (entry.user, entry.role.as_str()) {
            (Some((uid, gid)), _) => ("its user in start", uid, gid),
            (None, CORE) if settings.users_core.is_some() => {
                ("users.core", settings.users_core.unwrap_or_default(), None)
            }
            (None, SEAL) if settings.users_service.is_some() => (
                "users.service",
                settings.users_service.unwrap_or_default(),
                None,
            ),
            _ => return Ok(None),
        };
        let role = &entry.role;
        if uid == 0 || gid == Some(0) {
            let what = if uid == 0 { "user" } else { "group" };
            return Err(format!(
                "{role}: {key} names root's {what} (0), and no CCSD role runs with it"
            ));
        }
        if uid == NO_CHANGE || gid == Some(NO_CHANGE) {
            return Err(format!("{role}: {key} names {NO_CHANGE}, which is no user"));
        }
        if uid == self.me.uid && gid.is_none_or(|g| g == self.me.gid) {
            return Ok(Some(self.me));
        }
        let own_gid = primary_group(uid)
            .map_err(|e| format!("{role}: cannot look up UID {uid} ({key}): {e}"))?
            .ok_or_else(|| {
                format!(
                    "{role}: {key} is UID {uid}, and this host has no such user. Melt makes none"
                )
            })?;
        let gid = gid.unwrap_or(own_gid);
        if gid == 0 {
            return Err(format!(
                "{role}: the group of UID {uid} ({key}) is root's (0), and no CCSD role runs with it: give UID:GID"
            ));
        }
        let missing: Vec<&str> = START_CAPS
            .iter()
            .filter(|(cap, _)| !self.holds(*cap))
            .map(|(_, name)| *name)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "{role} is to run as UID {uid}, GID {gid} ({key}), which needs {} on the calling account (UID {}), and it does not hold {}",
                START_CAPS.map(|(_, name)| name).join(" and "),
                self.me.uid,
                missing.join(" and ")
            ));
        }
        Ok(Some(Account { uid, gid }))
    }

    /// Whether `account` is a user Melt makes no directory for.
    pub fn is_other(&self, account: Option<Account>) -> bool {
        account.is_some_and(|a| a.uid != self.me.uid)
    }

    /// Refuses the settings file `role` could not read as `account`: a reader takes only its own file or root's, and
    /// the caller has read it too.
    pub fn settings_file(&self, role: &str, file: &Path, account: Account) -> Result<(), String> {
        match self.owner(file) {
            Ok(0) => Ok(()),
            Ok(uid) => Err(format!(
                "{role} runs as UID {}, and {} belongs to UID {uid}: root must own the settings of a role under another user",
                account.uid,
                file.display()
            )),
            Err(e) => Err(format!("{role}: cannot read {}: {e}", file.display())),
        }
    }

    /// Refuses a directory, named by its `key`, that is missing or that is not the role's own.
    pub fn directory(
        &self,
        role: &str,
        key: &str,
        dir: &Path,
        account: Account,
    ) -> Result<(), String> {
        let (at, uid) = (dir.display(), account.uid);
        let refuse = |why: String| {
            Err(format!(
                "{role} runs as UID {uid}, and {key} {at} {why}. Melt makes no directory for another user"
            ))
        };
        match std::fs::symlink_metadata(dir) {
            Err(e) => return refuse(format!("cannot be used: {e}")),
            Ok(m) if !m.is_dir() => return refuse("is not a directory".into()),
            Ok(_) => {}
        }
        match self.owner(dir) {
            Ok(owner) if owner == uid => Ok(()),
            Ok(owner) => refuse(format!("belongs to UID {owner}")),
            Err(e) => refuse(format!("cannot be used: {e}")),
        }
    }

    /// Refuses to stop a process this account may not signal.
    pub fn may_stop(&self, role: &str, pid: i32, uid: u32) -> Result<(), String> {
        if uid == self.me.uid || self.holds(CAP_KILL) {
            return Ok(());
        }
        Err(format!(
            "{role} (pid {pid}) runs as UID {uid}, and stopping it needs CAP_KILL on the calling account (UID {})",
            self.me.uid
        ))
    }
}

/// The primary group of `uid` in the host's user database. `None` when it holds no such user.
fn primary_group(uid: u32) -> io::Result<Option<u32>> {
    // SAFETY: `passwd` is plain data, and all zeroes is a value of it.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut text = vec![0u8; 64 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: each pointer is to a live local, and the length is the buffer's.
    let error = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            text.as_mut_ptr().cast(),
            text.len(),
            &mut found,
        )
    };
    match error {
        0 => Ok((!found.is_null()).then_some(entry.pw_gid)),
        // What libc may say instead of "not found".
        libc::ENOENT | libc::ESRCH => Ok(None),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

/// The real UID of `pid`. The owner of `/proc/<pid>` is root's for a process that allows no dump.
pub fn uid_of(pid: i32) -> Option<u32> {
    status_field(&pid.to_string(), "Uid")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn status_field(pid: &str, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(|v| v.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_role_of_another_user_is_stopped_only_with_cap_kill() {
        let mut facts = Facts {
            me: Account {
                uid: 1000,
                gid: 1000,
            },
            caps: 0,
            owners: Vec::new(),
        };
        assert_eq!(facts.may_stop("core", 7, 1000), Ok(()));
        let refused = facts.may_stop("core", 7, 991).unwrap_err();
        for part in ["core", "pid 7", "UID 991", "CAP_KILL"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        facts.caps = 1 << CAP_KILL;
        assert_eq!(facts.may_stop("core", 7, 991), Ok(()));
    }
}
