//! Landlock, by its three system calls, for the unprivileged tier (`docs/design/runtime-unprivileged.md`).
//!
//! A [`Policy`] is plain data: the paths a service may reach with which rights, and the TCP ports it may bind and
//! connect to. [`build`] turns it into a ruleset descriptor in the parent, and [`restrict`] applies that descriptor
//! to the child between `fork` and `exec`. Every right the policy does not grant is denied, because the ruleset
//! handles all file rights and both TCP rights. TCP rules need Landlock ABI 4 (Linux 6.7), so an older kernel
//! cannot offer this tier (`abi` is checked by the tier probe).

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

// The numbers are the same on x86_64 and aarch64.
const SYS_CREATE_RULESET: libc::c_long = 444;
const SYS_ADD_RULE: libc::c_long = 445;
const SYS_RESTRICT_SELF: libc::c_long = 446;

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const RULE_NET_PORT: u32 = 2;

pub(crate) const FS_EXECUTE: u64 = 1 << 0;
pub(crate) const FS_WRITE_FILE: u64 = 1 << 1;
pub(crate) const FS_READ_FILE: u64 = 1 << 2;
pub(crate) const FS_READ_DIR: u64 = 1 << 3;
pub(crate) const FS_TRUNCATE: u64 = 1 << 14;
/// Every file right of ABI 3 and 4: bits 0 to 14.
pub(crate) const FS_ALL: u64 = (1 << 15) - 1;
/// Look at a tree and run programs from it. Nothing that changes it.
pub(crate) const FS_READ: u64 = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;
/// For a device file such as `/dev/null`.
pub(crate) const FS_DEVICE: u64 = FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE;

pub(crate) const NET_BIND_TCP: u64 = 1 << 0;
pub(crate) const NET_CONNECT_TCP: u64 = 1 << 1;

/// The oldest ABI that has TCP rules.
pub(crate) const MIN_ABI: u32 = 4;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
struct NetPortAttr {
    allowed_access: u64,
    port: u64,
}

/// What a confined service may reach.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    /// Paths that must exist, with the rights they grant to everything beneath them.
    pub paths: Vec<(PathBuf, u64)>,
    /// Paths granted only if they exist on this host (`/dev/null`, and the like).
    pub optional: Vec<(PathBuf, u64)>,
    /// Ports the service may bind. Port 0 lets it ask the kernel for a random port.
    pub tcp_bind: Vec<u16>,
    /// Ports the service may connect to.
    pub tcp_connect: Vec<u16>,
}

impl Policy {
    /// The rights this policy grants over `path`, summed over every rule at or above it.
    #[cfg(test)]
    pub fn rights_at(&self, path: &std::path::Path) -> u64 {
        self.paths
            .iter()
            .chain(&self.optional)
            .filter(|(p, _)| path.starts_with(p))
            .fold(0, |acc, (_, r)| acc | r)
    }
}

fn syscall_err(r: libc::c_long) -> io::Result<libc::c_long> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// The Landlock ABI version of the running kernel.
pub(crate) fn abi() -> io::Result<u32> {
    // SAFETY: a null attribute with the version flag only asks for the ABI number.
    let r = unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    syscall_err(r).map(|v| v as u32)
}

/// Make a ruleset that handles every file right and both TCP rights, and add the policy's rules to it.
pub(crate) fn build(policy: &Policy) -> io::Result<OwnedFd> {
    let attr = RulesetAttr {
        handled_access_fs: FS_ALL,
        handled_access_net: NET_BIND_TCP | NET_CONNECT_TCP,
    };
    // SAFETY: `attr` is a valid, fully initialised attribute of the size passed.
    let fd = syscall_err(unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    })?;
    // SAFETY: the kernel returned a new descriptor that nobody else owns.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let add_path = |path: &PathBuf, rights: u64, required: bool| -> io::Result<()> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))?;
        // SAFETY: a valid C string; O_PATH opens without reading.
        let pfd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if pfd < 0 {
            let e = io::Error::last_os_error();
            if !required && e.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(io::Error::new(
                e.kind(),
                format!("landlock rule for {}: {e}", path.display()),
            ));
        }
        // SAFETY: `pfd` is a new descriptor that nobody else owns.
        let pfd = unsafe { OwnedFd::from_raw_fd(pfd) };
        let rule = PathBeneathAttr {
            allowed_access: rights,
            parent_fd: pfd.as_raw_fd(),
        };
        // SAFETY: a valid ruleset, rule type, and rule attribute.
        syscall_err(unsafe {
            libc::syscall(
                SYS_ADD_RULE,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &rule as *const PathBeneathAttr,
                0u32,
            )
        })
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("landlock rule for {}: {e}", path.display()),
            )
        })?;
        Ok(())
    };
    for (p, r) in &policy.paths {
        add_path(p, *r, true)?;
    }
    for (p, r) in &policy.optional {
        add_path(p, *r, false)?;
    }
    let add_port = |port: u16, access: u64| -> io::Result<()> {
        let rule = NetPortAttr {
            allowed_access: access,
            port: port as u64,
        };
        // SAFETY: a valid ruleset, rule type, and rule attribute.
        syscall_err(unsafe {
            libc::syscall(
                SYS_ADD_RULE,
                ruleset.as_raw_fd(),
                RULE_NET_PORT,
                &rule as *const NetPortAttr,
                0u32,
            )
        })?;
        Ok(())
    };
    for p in &policy.tcp_bind {
        add_port(*p, NET_BIND_TCP)?;
    }
    for p in &policy.tcp_connect {
        add_port(*p, NET_CONNECT_TCP)?;
    }
    Ok(ruleset)
}

/// Confine the calling thread (and what it forks) to the ruleset. `no_new_privs` must already be set. This makes
/// system calls only, so it is safe between `fork` and `exec`.
pub(crate) fn restrict(ruleset: i32) -> io::Result<()> {
    // SAFETY: a ruleset descriptor and no flags.
    syscall_err(unsafe { libc::syscall(SYS_RESTRICT_SELF, ruleset, 0u32) }).map(|_| ())
}
