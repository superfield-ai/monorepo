// ns/landlock.rs — the Landlock file ruleset a fastenv job runs under (I-6).
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3, I-6
//   - crates/fastenv/docs/rootless-design.md evidence 2 and 3 (the spike ruleset)
//
// Landlock is the second file layer inside the mount namespace, never an
// isolation tier on its own. Inside the job's root the ruleset grants read
// and execute on "/" and full access on the writable mounts (the workspace,
// read-write caches, /tmp, and the /dev nodes). A kernel with Landlock ABI 0
// cannot install it, and the probe refuses (defeat run 9).
//
// The kernel ABI is defined here, not taken from a crate: three syscalls and
// two structs (linux/landlock.h). libc 0.2 carries the syscall numbers only.

use std::ffi::CString;

pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const ACCESS_FS_REFER: u64 = 1 << 13;
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const CREATE_RULESET_VERSION: u32 = 1 << 0;
const RULE_PATH_BENEATH: u32 = 1;

/// Rights that apply to a regular file, the only ones a rule on a file may
/// carry (the kernel refuses directory rights there with EINVAL).
const FILE_RIGHTS: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_WRITE_FILE | ACCESS_FS_READ_FILE;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock ABI version the kernel reports, or the errno when it has
/// none (ENOSYS without the LSM, EOPNOTSUPP when it is disabled at boot).
pub fn abi() -> Result<i32, i32> {
    // SAFETY: the version query takes a null attr and size 0.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if rc < 0 {
        Err(super::errno())
    } else if rc == 0 {
        Err(libc::EOPNOTSUPP)
    } else {
        Ok(rc as i32)
    }
}

/// Every filesystem right the given ABI handles.
pub fn handled_for(abi: i32) -> u64 {
    let mut handled = (1 << 13) - 1;
    if abi >= 2 {
        handled |= ACCESS_FS_REFER;
    }
    if abi >= 3 {
        handled |= ACCESS_FS_TRUNCATE;
    }
    handled
}

/// Read and execute, and nothing that writes.
pub const READ_EXEC: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;

/// One path and the rights granted beneath it.
#[derive(Debug, Clone)]
pub struct Rule {
    pub path: CString,
    pub access: u64,
    /// The path is a file, not a directory, so only file rights apply.
    pub is_file: bool,
}

/// A ruleset prepared before fork, so installing it needs no allocation.
#[derive(Debug, Clone)]
pub struct Ruleset {
    pub rules: Vec<Rule>,
}

use super::{Failure, Step};

impl Ruleset {
    /// Create the ruleset, add every rule, and restrict the calling thread.
    /// `no_new_privs` must already be set.
    ///
    /// Async-signal-safe: syscalls only, on memory built before fork.
    pub fn install(&self) -> Result<i32, Failure> {
        let abi = abi().map_err(|e| (Step::LandlockAbi, e))?;
        let handled = handled_for(abi);
        let attr = RulesetAttr {
            handled_access_fs: handled,
        };
        // SAFETY: attr is a valid landlock_ruleset_attr of the given size.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if fd < 0 {
            return Err((Step::LandlockRuleset, super::errno()));
        }
        let fd = fd as i32;
        let result = self.add_and_restrict(fd, handled);
        // SAFETY: fd is the ruleset fd created above.
        unsafe { libc::close(fd) };
        result.map(|()| abi)
    }

    fn add_and_restrict(&self, ruleset: i32, handled: u64) -> Result<(), Failure> {
        for rule in &self.rules {
            // SAFETY: rule.path is a valid NUL-terminated string.
            let pfd = unsafe { libc::open(rule.path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if pfd < 0 {
                return Err((Step::LandlockRulePath, super::errno()));
            }
            let mut access = rule.access & handled;
            if rule.is_file {
                access &= FILE_RIGHTS | ACCESS_FS_TRUNCATE;
            }
            let pb = PathBeneathAttr {
                allowed_access: access,
                parent_fd: pfd,
            };
            // SAFETY: pb is a valid landlock_path_beneath_attr.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset,
                    RULE_PATH_BENEATH,
                    &pb as *const PathBeneathAttr,
                    0u32,
                )
            };
            let err = super::errno();
            // SAFETY: pfd was opened above.
            unsafe { libc::close(pfd) };
            if rc < 0 {
                return Err((Step::LandlockAddRule, err));
            }
        }
        // SAFETY: ruleset is a valid ruleset fd.
        let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) };
        if rc < 0 {
            return Err((Step::LandlockRestrict, super::errno()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handled_rights_grow_with_the_abi() {
        assert_eq!(handled_for(1), (1 << 13) - 1);
        assert_ne!(handled_for(2) & ACCESS_FS_REFER, 0);
        assert_eq!(handled_for(2) & ACCESS_FS_TRUNCATE, 0);
        assert_ne!(handled_for(4) & ACCESS_FS_TRUNCATE, 0);
    }

    #[test]
    fn read_exec_grants_no_write_right() {
        let writes = ACCESS_FS_WRITE_FILE
            | ACCESS_FS_REMOVE_DIR
            | ACCESS_FS_REMOVE_FILE
            | ACCESS_FS_MAKE_REG
            | ACCESS_FS_MAKE_DIR
            | ACCESS_FS_MAKE_SYM
            | ACCESS_FS_TRUNCATE;
        assert_eq!(READ_EXEC & writes, 0);
    }
}
