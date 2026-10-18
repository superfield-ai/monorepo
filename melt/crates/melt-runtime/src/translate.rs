//! Absolute image paths on the unprivileged tier. Design: `docs/design/runtime-unprivileged.md`, "Absolute image
//! paths".
//!
//! There is no mount namespace, so an absolute path a program of the image computes while it runs, such as
//! `/usr/lib/git-core/git-http-backend` or the `/bin/sh` of `system()`, names the host's file. This module gives each
//! service a supervisor that translates those paths into the tree:
//!
//! - [`filter`] is one more seccomp program. It stops each system call that takes a path (`SECCOMP_RET_TRACE`) and
//!   allows every other call.
//! - [`start`] runs in the service between `fork` and `exec`, after Landlock and before seccomp. It forks the
//!   supervisor (twice, so the supervisor is not the service's child), names it with `PR_SET_PTRACER`, and waits
//!   until it is attached with `PTRACE_SEIZE`. Every child, thread, and `vfork` of the service is then traced too.
//! - The supervisor reads each path argument of a stopped call. An absolute path that [`Table::translate`] maps is
//!   written below the tracee's stack pointer, and the argument register is pointed at it. A relative path, and a
//!   host path the tier gave the service, are left alone.
//! - At an exec of a script whose `#!` line names an absolute image path, which the kernel would read by itself,
//!   the supervisor starts the tree's interpreter with the script instead, with the arguments the kernel gives.
//!
//! [`contained_link`] makes each link of the image follow inside the tree, when the layers are merged.
//!
//! The supervisor never runs `exec`, so it needs no binary of its own. It runs after `fork` in a process that had
//! other threads, so it allocates nothing: fixed buffers on its stack, and the [`Table`] built before the `fork`.
//! It is a translation aid, not a boundary. The kernel runs every call under the service's Landlock rules.
//!
//! The supervisor must never widen the service's bounds, and the service is untrusted. So the supervisor is not
//! dumpable from its first instruction, which keeps a process without `CAP_SYS_PTRACE` from attaching to it or
//! writing its memory, and it runs under its own seccomp program ([`supervisor_filter`]) once it is attached.

use std::io;
use std::path::{Path, PathBuf};

use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};

use crate::error::{Error, Result};

/// The longest path the kernel takes, with its NUL.
pub(crate) const PATH_MAX: usize = 4096;

/// How absolute paths map, built before the `fork` and only read after it.
#[derive(Clone, Debug)]
pub(crate) struct Table {
    /// The merged tree: where an image path goes.
    root: Vec<u8>,
    /// Host paths that stay host paths: the tree, the service's own directories, mount sources, `/proc`, `/dev`.
    pass: Vec<Vec<u8>>,
    /// An image path to a host path (a mount's target to its source, `/tmp` to the tmp directory), longest first.
    binds: Vec<(Vec<u8>, Vec<u8>)>,
}

fn bytes(p: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut b = p.as_os_str().as_bytes().to_vec();
    while b.len() > 1 && b.ends_with(b"/") {
        b.pop();
    }
    b
}

/// Whether `path` is `prefix` or below it.
fn under(path: &[u8], prefix: &[u8]) -> bool {
    path.len() >= prefix.len()
        && &path[..prefix.len()] == prefix
        && (path.len() == prefix.len() || path[prefix.len()] == b'/' || prefix == b"/")
}

/// The components of a path, without the empty ones that `//` and a leading `/` leave.
fn components(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|b| *b == b'/').filter(|c| !c.is_empty())
}

/// Whether a `..` of `path` would climb above `/`, read as written.
fn climbs(path: &[u8]) -> bool {
    let mut depth: i64 = 0;
    for c in components(path) {
        match c {
            b"." => {}
            b".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

/// `path` with `.` and `..` removed as written, `..` at `/` staying at `/`, into `out`. Returns the length. The
/// result is never longer than `path`.
fn clamp(path: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0;
    for c in components(path) {
        match c {
            b"." => {}
            b".." => {
                while n > 0 && out[n - 1] != b'/' {
                    n -= 1;
                }
                n = n.saturating_sub(1);
            }
            _ => {
                out[n] = b'/';
                out[n + 1..n + 1 + c.len()].copy_from_slice(c);
                n += 1 + c.len();
            }
        }
    }
    if n == 0 {
        out[0] = b'/';
        n = 1;
    }
    n
}

impl Table {
    /// `root` is the tree. `pass` are host paths that stay host paths. `binds` map an image path to a host path.
    pub(crate) fn new(root: &Path, pass: &[PathBuf], binds: &[(PathBuf, PathBuf)]) -> Table {
        let mut pass: Vec<Vec<u8>> = std::iter::once(bytes(root))
            .chain(pass.iter().map(|p| bytes(p)))
            .filter(|p| p.starts_with(b"/") && p.len() > 1)
            .collect();
        pass.sort();
        pass.dedup();
        let mut binds: Vec<(Vec<u8>, Vec<u8>)> = binds
            .iter()
            .map(|(t, s)| (bytes(t), bytes(s)))
            .filter(|(t, s)| t.starts_with(b"/") && t.len() > 1 && s.starts_with(b"/"))
            .collect();
        binds.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
        binds.dedup_by(|a, b| a.0 == b.0);
        Table {
            root: bytes(root),
            pass,
            binds,
        }
    }

    /// Whether `path` is a host path of the tier: at or under one, or one of its ancestors other than `/`. The
    /// ancestors stay host paths because `realpath()` (Rust's `canonicalize`) runs `readlink` on each ancestor of
    /// a path, such as `/home` and `/home/user` for the data directory.
    fn host(&self, path: &[u8]) -> bool {
        let mut trimmed = path;
        while trimmed.len() > 1 && trimmed.ends_with(b"/") {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        self.pass
            .iter()
            .any(|p| under(path, p) || (trimmed != b"/" && under(p, trimmed)))
    }

    /// The host path for `path` (no NUL), written to `out`, or `None` when the path stays as it is: a relative
    /// path, a host path of the tier, or a result too long for the kernel. Allocates nothing.
    pub(crate) fn translate(&self, path: &[u8], out: &mut [u8; PATH_MAX]) -> Option<usize> {
        if path.first() != Some(&b'/') || path.len() >= PATH_MAX {
            return None;
        }
        if self.host(path) {
            return None;
        }
        let mut clamped = [0u8; PATH_MAX];
        let path = if climbs(path) {
            let n = clamp(path, &mut clamped);
            &clamped[..n]
        } else {
            path
        };
        if self.host(path) {
            return None;
        }
        let (prefix, rest): (&[u8], &[u8]) = match self.binds.iter().find(|(t, _)| under(path, t)) {
            Some((t, s)) => (s, &path[t.len()..]),
            None if path == b"/" => (&self.root, b""),
            None => (&self.root, path),
        };
        let n = prefix.len() + rest.len();
        if n >= PATH_MAX {
            return None;
        }
        out[..prefix.len()].copy_from_slice(prefix);
        out[prefix.len()..n].copy_from_slice(rest);
        Some(n)
    }
}

/// The target a link at `at` (its path in the image, relative to the root) gets in the tree, so the kernel
/// follows it inside the tree: an absolute target becomes relative to the link's directory, and a relative target
/// that climbs above the root is clamped at the root, as `..` at `/` stays at `/`. `None` when the target is fine
/// as it is.
pub(crate) fn contained_link(at: &Path, target: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let raw = target.as_os_str().as_bytes();
    if raw.is_empty() {
        return None;
    }
    let dir: Vec<&[u8]> = at
        .parent()
        .map(|p| components(p.as_os_str().as_bytes()).collect())
        .unwrap_or_default();
    let absolute: Vec<u8> = if raw.starts_with(b"/") {
        raw.to_vec()
    } else {
        let mut whole = Vec::new();
        for c in &dir {
            whole.push(b'/');
            whole.extend_from_slice(c);
        }
        whole.push(b'/');
        whole.extend_from_slice(raw);
        if !climbs(&whole) {
            return None;
        }
        whole
    };
    let mut buf = vec![0u8; absolute.len() + 1];
    let n = clamp(&absolute, &mut buf);
    let to: Vec<&[u8]> = components(&buf[..n]).collect();
    let common = dir.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&[u8]> = vec![b".."; dir.len() - common];
    parts.extend(&to[common..]);
    let joined = if parts.is_empty() {
        b".".to_vec()
    } else {
        parts.join(&b"/"[..])
    };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&joined)))
}

/// Whether this host lets a service be traced by its own supervisor, and why not.
pub(crate) fn available() -> std::result::Result<(), String> {
    if !cfg!(target_arch = "x86_64") {
        return Err(format!(
            "absolute image paths are not translated: the path supervisor reads x86_64 registers only, and this \
             CPU is {}",
            std::env::consts::ARCH
        ));
    }
    match std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
        Err(_) => Ok(()),
        // Scope 2 lets only a holder of CAP_SYS_PTRACE attach. The tier drops every capability, even as root with
        // the tier capped, so 2 forbids the supervisor too.
        Ok(v) => match v.trim() {
            "0" | "1" => Ok(()),
            other => Err(format!(
                "absolute image paths are not translated: kernel.yama.ptrace_scope is {other}, which forbids \
                 a process without capabilities to trace its own service; an absolute image path fails with EACCES"
            )),
        },
    }
}

/// Each system call that takes a path, with the argument numbers that are paths. The target text of `symlink`
/// is not a path to look up, so it is not translated.
#[cfg(target_arch = "x86_64")]
const CALLS: &[(i64, &[usize])] = &[
    (libc::SYS_open, &[0]),
    (libc::SYS_creat, &[0]),
    (libc::SYS_openat, &[1]),
    (libc::SYS_openat2, &[1]),
    (libc::SYS_execve, &[0]),
    (libc::SYS_execveat, &[1]),
    (libc::SYS_stat, &[0]),
    (libc::SYS_lstat, &[0]),
    (libc::SYS_newfstatat, &[1]),
    (libc::SYS_statx, &[1]),
    (libc::SYS_statfs, &[0]),
    (libc::SYS_access, &[0]),
    (libc::SYS_faccessat, &[1]),
    (libc::SYS_faccessat2, &[1]),
    (libc::SYS_readlink, &[0]),
    (libc::SYS_readlinkat, &[1]),
    (libc::SYS_chdir, &[0]),
    (libc::SYS_truncate, &[0]),
    (libc::SYS_mkdir, &[0]),
    (libc::SYS_mkdirat, &[1]),
    (libc::SYS_rmdir, &[0]),
    (libc::SYS_unlink, &[0]),
    (libc::SYS_unlinkat, &[1]),
    (libc::SYS_rename, &[0, 1]),
    (libc::SYS_renameat, &[1, 3]),
    (libc::SYS_renameat2, &[1, 3]),
    (libc::SYS_link, &[0, 1]),
    (libc::SYS_linkat, &[1, 3]),
    (libc::SYS_symlink, &[1]),
    (libc::SYS_symlinkat, &[2]),
    (libc::SYS_chmod, &[0]),
    (libc::SYS_fchmodat, &[1]),
    (452, &[1]), // fchmodat2
    (libc::SYS_chown, &[0]),
    (libc::SYS_lchown, &[0]),
    (libc::SYS_fchownat, &[1]),
    (libc::SYS_utime, &[0]),
    (libc::SYS_utimes, &[0]),
    (libc::SYS_futimesat, &[1]),
    (libc::SYS_utimensat, &[1]),
    (libc::SYS_mknod, &[0]),
    (libc::SYS_mknodat, &[1]),
    (libc::SYS_setxattr, &[0]),
    (libc::SYS_lsetxattr, &[0]),
    (libc::SYS_getxattr, &[0]),
    (libc::SYS_lgetxattr, &[0]),
    (libc::SYS_listxattr, &[0]),
    (libc::SYS_llistxattr, &[0]),
    (libc::SYS_removexattr, &[0]),
    (libc::SYS_lremovexattr, &[0]),
    (libc::SYS_inotify_add_watch, &[1]),
    (libc::SYS_name_to_handle_at, &[1]),
    (libc::SYS_uselib, &[0]),
];

#[cfg(not(target_arch = "x86_64"))]
const CALLS: &[(i64, &[usize])] = &[];

/// The seccomp program that stops each path system call for the supervisor and allows every other call.
pub(crate) fn filter() -> Result<BpfProgram> {
    let bad = |e: seccompiler::BackendError| Error::Invalid(format!("path seccomp filter: {e}"));
    let arch = TargetArch::try_from(std::env::consts::ARCH)
        .map_err(|_| Error::Unsupported(format!("no seccomp for {}", std::env::consts::ARCH)))?;
    let rules = CALLS.iter().map(|(nr, _)| (*nr, Vec::new())).collect();
    let f = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Trace(0), arch)
        .map_err(bad)?;
    f.try_into().map_err(bad)
}

/// The `ptrace` requests the supervisor makes once it is attached. Every other request, such as `PTRACE_ATTACH`
/// or `PTRACE_SEIZE` of another process, kills it.
#[cfg(target_arch = "x86_64")]
const SUPERVISOR_PTRACE: &[u64] = &[
    2,      // PTRACE_PEEKDATA
    5,      // PTRACE_POKEDATA
    7,      // PTRACE_CONT
    12,     // PTRACE_GETREGS
    13,     // PTRACE_SETREGS
    0x4208, // PTRACE_LISTEN
];

/// The supervisor's own seccomp program, installed once it is attached: exactly the calls it makes from then on,
/// and `ptrace` only with [`SUPERVISOR_PTRACE`]. Any other call kills it, and `PTRACE_O_EXITKILL` then kills the
/// service. It never calls `process_vm_writev`, `execve`, `socket`, or `ptrace` to attach. Built before the `fork`.
#[cfg(target_arch = "x86_64")]
pub(crate) fn supervisor_filter() -> Result<BpfProgram> {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};
    use std::collections::BTreeMap;
    let bad =
        |e: seccompiler::BackendError| Error::Invalid(format!("supervisor seccomp filter: {e}"));
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for nr in [
        libc::SYS_wait4,
        libc::SYS_waitid,
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_close,
        libc::SYS_open,
        libc::SYS_openat,
        libc::SYS_access,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_rt_sigreturn,
        libc::SYS_restart_syscall,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ] {
        rules.insert(nr, Vec::new());
    }
    let ptrace = SUPERVISOR_PTRACE
        .iter()
        .map(|req| {
            let c = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, *req)
                .map_err(bad)?;
            SeccompRule::new(vec![c]).map_err(bad)
        })
        .collect::<Result<Vec<_>>>()?;
    rules.insert(libc::SYS_ptrace, ptrace);
    let f = SeccompFilter::new(
        rules,
        SeccompAction::KillProcess,
        SeccompAction::Allow,
        TargetArch::x86_64,
    )
    .map_err(bad)?;
    f.try_into().map_err(bad)
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn supervisor_filter() -> Result<BpfProgram> {
    Err(Error::Unsupported(format!(
        "no path supervisor for {}",
        std::env::consts::ARCH
    )))
}

/// The address `len` bytes below `top`, or `None` when that would pass address 0. The supervisor then leaves the
/// path as it was.
fn below(top: u64, len: u64) -> Option<u64> {
    top.checked_sub(len)
}

/// Start the supervisor of the calling process and wait until it is attached. Called between `fork` and `exec`,
/// after Landlock and before seccomp. `own` is [`supervisor_filter`], which the supervisor installs once it is
/// attached and before the service runs on.
///
/// # Safety
///
/// Only between `fork` and `exec`, in the child: it forks, and the supervisor never returns.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn start(table: &Table, own: &BpfProgram) -> io::Result<()> {
    trace::start(table, own)
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) unsafe fn start(_table: &Table, _own: &BpfProgram) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(target_arch = "x86_64")]
mod trace {
    //! The supervisor. Every function here runs after `fork` and allocates nothing.

    use super::{below, Table, CALLS, PATH_MAX};
    use seccompiler::BpfProgram;
    use std::io;

    const PTRACE_PEEKDATA: libc::c_long = 2;
    const PTRACE_POKEDATA: libc::c_long = 5;
    const PTRACE_CONT: libc::c_long = 7;
    const PTRACE_GETREGS: libc::c_long = 12;
    const PTRACE_SETREGS: libc::c_long = 13;
    const PTRACE_SEIZE: libc::c_long = 0x4206;
    const PTRACE_LISTEN: libc::c_long = 0x4208;
    const PTRACE_O_TRACEFORK: libc::c_long = 0x2;
    const PTRACE_O_TRACEVFORK: libc::c_long = 0x4;
    const PTRACE_O_TRACECLONE: libc::c_long = 0x8;
    const PTRACE_O_TRACEEXEC: libc::c_long = 0x10;
    const PTRACE_O_TRACESECCOMP: libc::c_long = 0x80;
    const PTRACE_O_EXITKILL: libc::c_long = 0x10_0000;
    const PTRACE_EVENT_SECCOMP: i32 = 7;
    const PTRACE_EVENT_STOP: i32 = 128;
    const PR_SET_PTRACER: libc::c_int = 0x5961_6d61;
    const SYS_CLOSE_RANGE: libc::c_long = 436;
    /// Below the stack pointer, past the 128-byte red zone, with room to spare. A signal frame that the kernel
    /// builds there while the call is restarted (`SA_RESTART`) overwrites the path: see "What still escapes".
    const BELOW_STACK: u64 = 256;
    /// `openat2`'s `struct open_how`: `resolve` is its third 8-byte field.
    const OPEN_HOW_RESOLVE: u64 = 16;

    fn ptrace(req: libc::c_long, pid: i32, addr: u64, data: u64) -> libc::c_long {
        // SAFETY: the raw ptrace call reads or writes only the tracee, and `data` for PEEKDATA and GETREGS is a
        // pointer to a buffer of the right size that the caller owns.
        unsafe { libc::syscall(libc::SYS_ptrace, req, pid, addr, data) }
    }

    fn errno() -> i32 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    }

    unsafe fn write_all(fd: i32, buf: &[u8]) -> bool {
        let mut done = 0;
        while done < buf.len() {
            let r = libc::write(fd, buf[done..].as_ptr().cast(), buf.len() - done);
            if r < 0 && errno() == libc::EINTR {
                continue;
            }
            if r <= 0 {
                return false;
            }
            done += r as usize;
        }
        true
    }

    unsafe fn read_exact(fd: i32, buf: &mut [u8]) -> bool {
        let mut done = 0;
        while done < buf.len() {
            let r = libc::read(fd, buf[done..].as_mut_ptr().cast(), buf.len() - done);
            if r < 0 && errno() == libc::EINTR {
                continue;
            }
            if r <= 0 {
                return false;
            }
            done += r as usize;
        }
        true
    }

    unsafe fn read_i32(fd: i32) -> io::Result<i32> {
        let mut b = [0u8; 4];
        if read_exact(fd, &mut b) {
            Ok(i32::from_ne_bytes(b))
        } else {
            Err(io::Error::from_raw_os_error(libc::ECHILD))
        }
    }

    pub(super) unsafe fn start(table: &Table, own: &BpfProgram) -> io::Result<()> {
        let tracee = libc::getpid();
        let mut up = [0i32; 2];
        let mut down = [0i32; 2];
        if libc::pipe2(up.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::pipe2(down.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            let e = io::Error::last_os_error();
            libc::close(up[0]);
            libc::close(up[1]);
            return Err(e);
        }
        let middle = libc::fork();
        if middle == 0 {
            // Not dumpable before the supervisor exists: it inherits this from its first instruction. A process
            // without CAP_SYS_PTRACE can then neither attach to it nor read or write its memory, whatever Yama says.
            if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
                let msg = -errno();
                write_all(up[1], &msg.to_ne_bytes());
                libc::_exit(0);
            }
            let g = libc::fork();
            if g == 0 {
                supervise(tracee, up[1], down[0], table, own);
            }
            let msg = if g < 0 { -errno() } else { g };
            write_all(up[1], &msg.to_ne_bytes());
            libc::_exit(0);
        }
        libc::close(up[1]);
        libc::close(down[0]);
        let outcome = if middle < 0 {
            Err(io::Error::last_os_error())
        } else {
            let got = read_i32(up[0]);
            libc::waitpid(middle, std::ptr::null_mut(), 0);
            got.and_then(|g| {
                if g < 0 {
                    return Err(io::Error::from_raw_os_error(-g));
                }
                // Without Yama this fails with EINVAL, and the attach needs no exception.
                libc::prctl(PR_SET_PTRACER, g as libc::c_ulong, 0, 0, 0);
                if !write_all(down[1], &[1]) {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                match read_i32(up[0])? {
                    0 => Ok(()),
                    e => Err(io::Error::from_raw_os_error(e)),
                }
            })
        };
        libc::close(up[0]);
        libc::close(down[1]);
        outcome
    }

    /// The supervisor's whole life. It keeps only its two pipes, attaches, and then serves stops until no
    /// traced process is left.
    unsafe fn supervise(tracee: i32, up: i32, down: i32, table: &Table, own: &BpfProgram) -> ! {
        if libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) != 0 {
            libc::_exit(1);
        }
        let (lo, hi) = if up < down { (up, down) } else { (down, up) };
        if lo > 0 {
            libc::syscall(SYS_CLOSE_RANGE, 0u32, (lo - 1) as u32, 0u32);
        }
        if hi > lo + 1 {
            libc::syscall(SYS_CLOSE_RANGE, (lo + 1) as u32, (hi - 1) as u32, 0u32);
        }
        libc::syscall(SYS_CLOSE_RANGE, (hi + 1) as u32, u32::MAX, 0u32);
        // A graceful stop, or a signal to the whole process group, reaches only the service. SIGKILL ends this.
        for sig in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGPIPE,
            libc::SIGTERM,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGALRM,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
        ] {
            libc::signal(sig, libc::SIG_IGN);
        }
        libc::prctl(
            libc::PR_SET_NAME,
            c"melt-paths".as_ptr() as libc::c_ulong,
            0,
            0,
            0,
        );
        let mut go = [0u8; 1];
        if !read_exact(down, &mut go) {
            libc::_exit(1);
        }
        let options = PTRACE_O_TRACESECCOMP
            | PTRACE_O_TRACEFORK
            | PTRACE_O_TRACEVFORK
            | PTRACE_O_TRACECLONE
            | PTRACE_O_TRACEEXEC
            | PTRACE_O_EXITKILL;
        let r = ptrace(PTRACE_SEIZE, tracee, 0, options as u64);
        let mut answer: i32 = if r == 0 { 0 } else { errno() };
        // Its own filter, before the service runs on: no_new_privs is already set, so no capability is needed.
        if answer == 0 {
            if let Err(e) = seccompiler::apply_filter(own) {
                answer = match e {
                    seccompiler::Error::Seccomp(e) | seccompiler::Error::Prctl(e) => {
                        e.raw_os_error().unwrap_or(libc::EPERM)
                    }
                    _ => libc::EINVAL,
                };
            }
        }
        write_all(up, &answer.to_ne_bytes());
        libc::close(up);
        libc::close(down);
        if answer != 0 {
            libc::_exit(1);
        }
        serve(table)
    }

    unsafe fn serve(table: &Table) -> ! {
        let mut bufs = Buffers::new();
        loop {
            let mut status = 0;
            let pid = libc::waitpid(-1, &mut status, libc::__WALL);
            if pid < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                // ECHILD: no traced process is left.
                libc::_exit(0);
            }
            if !libc::WIFSTOPPED(status) {
                continue;
            }
            let sig = libc::WSTOPSIG(status);
            let mut inject = 0;
            match status >> 16 {
                PTRACE_EVENT_SECCOMP => rewrite(pid, table, &mut bufs),
                PTRACE_EVENT_STOP => {
                    if matches!(
                        sig,
                        libc::SIGSTOP | libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU
                    ) {
                        // A group stop: stay stopped until SIGCONT, as an untraced process would.
                        ptrace(PTRACE_LISTEN, pid, 0, 0);
                        continue;
                    }
                }
                // A signal on its way to the tracee: deliver it.
                0 => inject = sig,
                // fork, vfork, clone, exec: nothing to do.
                _ => {}
            }
            ptrace(PTRACE_CONT, pid, 0, inject as u64);
        }
    }

    fn arg(regs: &libc::user_regs_struct, i: usize) -> u64 {
        match i {
            0 => regs.rdi,
            1 => regs.rsi,
            2 => regs.rdx,
            3 => regs.r10,
            4 => regs.r8,
            _ => regs.r9,
        }
    }

    fn set_arg(regs: &mut libc::user_regs_struct, i: usize, v: u64) {
        match i {
            0 => regs.rdi = v,
            1 => regs.rsi = v,
            2 => regs.rdx = v,
            3 => regs.r10 = v,
            4 => regs.r8 = v,
            _ => regs.r9 = v,
        }
    }

    /// The NUL-terminated string at `addr` in the tracee, into `buf`, if it is an absolute path that fits.
    fn read_path(pid: i32, addr: u64, buf: &mut [u8; PATH_MAX]) -> Option<usize> {
        read_str(pid, addr, buf, true)
    }

    /// The NUL-terminated string at `addr` in the tracee, into `buf`, if it fits. With `absolute`, only a string
    /// that starts with `/`: the first word read tells, so a relative path costs one call.
    fn read_str(pid: i32, addr: u64, buf: &mut [u8; PATH_MAX], absolute: bool) -> Option<usize> {
        let mut n = 0;
        let mut at = addr & !7;
        let mut skip = (addr & 7) as usize;
        loop {
            let mut word: u64 = 0;
            if ptrace(PTRACE_PEEKDATA, pid, at, &mut word as *mut u64 as u64) != 0 {
                return None;
            }
            for &b in &word.to_ne_bytes()[skip..] {
                if b == 0 {
                    return Some(n);
                }
                if (absolute && n == 0 && b != b'/') || n == PATH_MAX - 1 {
                    return None;
                }
                buf[n] = b;
                n += 1;
            }
            skip = 0;
            at += 8;
        }
    }

    /// Write `s` and a NUL at the 8-aligned `addr` in the tracee.
    fn write_path(pid: i32, addr: u64, s: &[u8]) -> bool {
        let words = s.len() / 8 + 1;
        for w in 0..words {
            let mut b = [0u8; 8];
            let from = w * 8;
            let to = (from + 8).min(s.len());
            if from < to {
                b[..to - from].copy_from_slice(&s[from..to]);
            }
            if ptrace(
                PTRACE_POKEDATA,
                pid,
                addr + (from as u64),
                u64::from_ne_bytes(b),
            ) != 0
            {
                return false;
            }
        }
        true
    }

    /// The fixed buffers the supervisor works in, made once on its stack.
    pub(super) struct Buffers {
        path: [u8; PATH_MAX],
        out: [u8; PATH_MAX],
        file: [u8; PATH_MAX + 1],
    }

    impl Buffers {
        fn new() -> Buffers {
            Buffers {
                path: [0; PATH_MAX],
                out: [0; PATH_MAX],
                file: [0; PATH_MAX + 1],
            }
        }
    }

    /// Write `s` with a NUL below `*scratch`, and move `*scratch` down past it. The address, or `None`, also when
    /// the room below `*scratch` runs out.
    fn push(pid: i32, scratch: &mut u64, s: &[u8]) -> Option<u64> {
        let at = below(*scratch, ((s.len() / 8 + 1) * 8) as u64)?;
        *scratch = at;
        write_path(pid, at, s).then_some(at)
    }

    /// The 8-byte word at `addr` in the tracee.
    fn peek(pid: i32, addr: u64) -> Option<u64> {
        let mut w: u64 = 0;
        (ptrace(PTRACE_PEEKDATA, pid, addr, &mut w as *mut u64 as u64) == 0).then_some(w)
    }

    fn rewrite(pid: i32, table: &Table, b: &mut Buffers) {
        // SAFETY: user_regs_struct is plain integers.
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        if ptrace(PTRACE_GETREGS, pid, 0, &mut regs as *mut _ as u64) != 0 {
            return;
        }
        let nr = regs.orig_rax as i64;
        let Some((_, args)) = CALLS.iter().find(|(n, _)| *n == nr) else {
            return;
        };
        if nr == libc::SYS_openat2 {
            // RESOLVE_IN_ROOT reads an absolute path from the directory descriptor, and RESOLVE_BENEATH refuses
            // it. Either way the path is not a path from `/`, so it stays as written. An unreadable `open_how`
            // also stays: the kernel fails the call with EFAULT.
            let how = regs.rdx;
            match how.checked_add(OPEN_HOW_RESOLVE).and_then(|a| peek(pid, a)) {
                Some(r) if r & (libc::RESOLVE_IN_ROOT | libc::RESOLVE_BENEATH) == 0 => {}
                _ => return,
            }
        }
        let exec = nr == libc::SYS_execve || nr == libc::SYS_execveat;
        let original = regs;
        // 0 when the stack pointer is too low: every push below it then fails, and the paths stay.
        let mut scratch = below(regs.rsp, BELOW_STACK).map_or(0, |a| a & !15);
        let mut changed = false;
        // For an exec: the file the kernel will open, as a host path.
        let mut file_len = 0;
        for &i in args.iter() {
            let ptr = arg(&regs, i);
            if ptr == 0 {
                continue;
            }
            let Some(n) = read_path(pid, ptr, &mut b.path) else {
                continue;
            };
            match table.translate(&b.path[..n], &mut b.out) {
                Some(m) => {
                    let Some(at) = push(pid, &mut scratch, &b.out[..m]) else {
                        continue;
                    };
                    set_arg(&mut regs, i, at);
                    changed = true;
                    b.file[..m].copy_from_slice(&b.out[..m]);
                    file_len = m;
                }
                None => {
                    b.file[..n].copy_from_slice(&b.path[..n]);
                    file_len = n;
                }
            }
        }
        if exec {
            if file_len == 0 {
                file_len = relative_exec(pid, &original, nr, b);
            }
            if file_len > 0
                && script(
                    pid,
                    &mut regs,
                    &original,
                    table,
                    nr,
                    file_len,
                    &mut scratch,
                    b,
                )
            {
                changed = true;
            }
        }
        if changed {
            ptrace(PTRACE_SETREGS, pid, 0, &regs as *const _ as u64);
        }
    }

    /// For an exec of a relative path, the file through `/proc/<pid>/cwd` (or the directory descriptor of
    /// `execveat`), into `b.file`. Returns its length, or 0.
    fn relative_exec(pid: i32, regs: &libc::user_regs_struct, nr: i64, b: &mut Buffers) -> usize {
        let (ptr, dirfd) = if nr == libc::SYS_execve {
            (regs.rdi, libc::AT_FDCWD)
        } else {
            (regs.rsi, regs.rdi as i32)
        };
        let Some(n) = read_str(pid, ptr, &mut b.path, false) else {
            return 0;
        };
        if n == 0 || b.path[0] == b'/' {
            return 0;
        }
        let mut len = 0;
        let mut put = |s: &[u8], f: &mut [u8; PATH_MAX + 1]| {
            if len + s.len() < PATH_MAX {
                f[len..len + s.len()].copy_from_slice(s);
            }
            len += s.len();
        };
        let mut digits = [0u8; 12];
        put(b"/proc/", &mut b.file);
        put(decimal(pid as i64, &mut digits), &mut b.file);
        if dirfd == libc::AT_FDCWD {
            put(b"/cwd/", &mut b.file);
        } else {
            put(b"/fd/", &mut b.file);
            put(decimal(dirfd as i64, &mut digits), &mut b.file);
            put(b"/", &mut b.file);
        }
        put(&b.path[..n], &mut b.file);
        if len >= PATH_MAX {
            0
        } else {
            len
        }
    }

    fn decimal(mut v: i64, buf: &mut [u8; 12]) -> &[u8] {
        if v < 0 {
            return b"-1";
        }
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                return &buf[i..];
            }
        }
    }

    /// An exec of a script whose `#!` line names an absolute image path. The kernel reads that line itself and
    /// would open the host's interpreter, so the call is changed to start the tree's interpreter with the script
    /// as its argument, the way the kernel would: `argv` becomes the interpreter as written, its one optional
    /// argument, the path the caller passed, and the caller's `argv[1..]`. Only a file the caller may execute is
    /// treated so. Returns whether `regs` changed.
    #[allow(clippy::too_many_arguments)]
    fn script(
        pid: i32,
        regs: &mut libc::user_regs_struct,
        original: &libc::user_regs_struct,
        table: &Table,
        nr: i64,
        file_len: usize,
        scratch: &mut u64,
        b: &mut Buffers,
    ) -> bool {
        let (path_idx, argv_idx) = if nr == libc::SYS_execve {
            (0, 1)
        } else {
            (1, 2)
        };
        b.file[file_len] = 0;
        let name = b.file.as_ptr().cast::<libc::c_char>();
        // SAFETY: `name` is NUL-terminated, and every buffer passed is ours and large enough.
        let n = unsafe {
            if libc::faccessat(libc::AT_FDCWD, name, libc::X_OK, libc::AT_EACCESS) != 0 {
                return false;
            }
            // O_NONBLOCK: an executable FIFO that the service made passes the X_OK check, and a blocking open would
            // wait for a writer forever, which would stop every traced process. The file type is checked next.
            let fd = libc::open(
                name,
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK,
            );
            if fd < 0 {
                return false;
            }
            let mut st: libc::stat = std::mem::zeroed();
            let regular =
                libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFREG;
            let n = if regular {
                libc::read(fd, b.path.as_mut_ptr().cast(), super::BINPRM)
            } else {
                -1
            };
            libc::close(fd);
            n
        };
        if n <= 0 {
            return false;
        }
        let head = &b.path[..n as usize];
        let Some((interp, opt)) = super::shebang(head) else {
            return false;
        };
        let Some(m) = table.translate(interp, &mut b.out) else {
            return false;
        };
        // The caller's argv[1..], read back word by word below.
        let old = arg(original, argv_idx);
        let mut argc: u64 = 0;
        if old != 0 {
            loop {
                let mut w: u64 = 0;
                if ptrace(
                    PTRACE_PEEKDATA,
                    pid,
                    old + 8 * argc,
                    &mut w as *mut u64 as u64,
                ) != 0
                {
                    return false;
                }
                if w == 0 {
                    break;
                }
                argc += 1;
                if argc > 1 << 16 {
                    return false;
                }
            }
        }
        let Some(new_path) = push(pid, scratch, &b.out[..m]) else {
            return false;
        };
        let Some(argv0) = push(pid, scratch, interp) else {
            return false;
        };
        let opt_at = match opt {
            Some(o) => match push(pid, scratch, o) {
                Some(a) => Some(a),
                None => return false,
            },
            None => None,
        };
        let script_at = arg(original, path_idx);
        let entries = 2 + u64::from(opt_at.is_some()) + argc.saturating_sub(1) + 1;
        let Some(array) = below(*scratch, 8 * entries) else {
            return false;
        };
        *scratch = array;
        let mut at = array;
        let mut put = |w: u64| {
            let ok = ptrace(PTRACE_POKEDATA, pid, at, w) == 0;
            at += 8;
            ok
        };
        let mut ok = put(argv0);
        if let Some(o) = opt_at {
            ok &= put(o);
        }
        ok &= put(script_at);
        for i in 1..argc {
            let Some(w) = peek(pid, old + 8 * i) else {
                return false;
            };
            ok &= put(w);
        }
        ok &= put(0);
        if !ok {
            return false;
        }
        set_arg(regs, path_idx, new_path);
        set_arg(regs, argv_idx, array);
        true
    }
}

/// The kernel reads this many bytes of a script for its `#!` line.
const BINPRM: usize = 256;

/// The interpreter and its one optional argument of a `#!` line, as the kernel reads them: after `#!`, blanks are
/// skipped, the interpreter runs to the next blank, and the rest of the line, trimmed, is one argument. `None`
/// for a file that is not a script, or a line the kernel would refuse.
fn shebang(head: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let rest = head.strip_prefix(b"#!")?;
    let line = match rest.iter().position(|c| *c == b'\n') {
        Some(end) => &rest[..end],
        // The whole file was read, and it has no line break.
        None if head.len() < BINPRM => rest,
        None => return None,
    };
    let blank = |c: &u8| *c == b' ' || *c == b'\t';
    let start = line.iter().position(|c| !blank(c))?;
    let line = &line[start..];
    let end = line.iter().position(blank).unwrap_or(line.len());
    let (interp, tail) = line.split_at(end);
    if interp.contains(&0) {
        return None;
    }
    let tail = match tail.iter().position(|c| !blank(c)) {
        Some(s) => &tail[s..],
        None => &[],
    };
    let tail_end = tail.iter().rposition(|c| !blank(c)).map_or(0, |e| e + 1);
    let arg = &tail[..tail_end];
    Some((interp, (!arg.is_empty()).then_some(arg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        Table::new(
            Path::new("/c/root/"),
            &[
                "/c/data".into(),
                "/c/tmp".into(),
                "/host/vol".into(),
                "/proc".into(),
                "/dev".into(),
            ],
            &[
                ("/tmp".into(), "/c/tmp".into()),
                ("/vol".into(), "/host/vol".into()),
                ("/vol/inner".into(), "/host/inner".into()),
            ],
        )
    }

    fn t(p: &str) -> Option<String> {
        let mut out = [0u8; PATH_MAX];
        table()
            .translate(p.as_bytes(), &mut out)
            .map(|n| String::from_utf8(out[..n].to_vec()).unwrap())
    }

    #[test]
    fn an_image_path_goes_into_the_tree() {
        assert_eq!(
            t("/usr/lib/git-core/git-http-backend").as_deref(),
            Some("/c/root/usr/lib/git-core/git-http-backend")
        );
        assert_eq!(t("/bin/sh").as_deref(), Some("/c/root/bin/sh"));
        assert_eq!(t("/").as_deref(), Some("/c/root"));
        assert_eq!(t("/etc/").as_deref(), Some("/c/root/etc/"));
    }

    #[test]
    fn a_host_path_of_the_tier_and_a_relative_path_stay() {
        for p in [
            "/c/root",
            "/c/root/bin/sh",
            "/c/data/x",
            "/c/tmp",
            "/host/vol/f",
            "/proc/self/exe",
            "/dev/null",
            "relative/path",
            "",
        ] {
            assert_eq!(t(p), None, "{p}");
        }
        // A prefix is a whole component: /procfoo is an image path.
        assert_eq!(t("/procfoo").as_deref(), Some("/c/root/procfoo"));
        assert_eq!(t("/c/rootx").as_deref(), Some("/c/root/c/rootx"));
    }

    #[test]
    fn the_ancestors_of_a_host_path_stay_so_realpath_can_walk_them() {
        for p in ["/c", "/c/", "/host"] {
            assert_eq!(t(p), None, "{p}");
        }
        // Only the ancestors themselves: their other children are image paths, and so is `/`.
        assert_eq!(t("/c/other").as_deref(), Some("/c/root/c/other"));
        assert_eq!(t("/host/x").as_deref(), Some("/c/root/host/x"));
        assert_eq!(t("/").as_deref(), Some("/c/root"));
    }

    #[test]
    fn binds_map_a_target_to_its_source_and_the_longest_wins() {
        assert_eq!(t("/tmp/x").as_deref(), Some("/c/tmp/x"));
        assert_eq!(t("/tmp").as_deref(), Some("/c/tmp"));
        assert_eq!(t("/vol/a").as_deref(), Some("/host/vol/a"));
        assert_eq!(t("/vol/inner/a").as_deref(), Some("/host/inner/a"));
        assert_eq!(t("/tmpx").as_deref(), Some("/c/root/tmpx"));
    }

    #[test]
    fn dot_dot_never_climbs_above_the_image_root() {
        assert_eq!(t("/../etc/passwd").as_deref(), Some("/c/root/etc/passwd"));
        assert_eq!(t("/a/../../../etc").as_deref(), Some("/c/root/etc"));
        assert_eq!(t("/..").as_deref(), Some("/c/root"));
        // Within the image, `..` is left for the kernel, which follows the tree's links.
        assert_eq!(
            t("/usr/lib/../bin/x").as_deref(),
            Some("/c/root/usr/lib/../bin/x")
        );
    }

    #[test]
    fn a_result_too_long_for_the_kernel_is_left_alone() {
        let long = format!("/{}", "a".repeat(PATH_MAX - 4));
        assert_eq!(t(&long), None);
    }

    fn link(at: &str, target: &str) -> Option<String> {
        contained_link(Path::new(at), Path::new(target)).map(|p| p.display().to_string())
    }

    #[test]
    fn an_absolute_link_becomes_relative_to_its_own_directory() {
        assert_eq!(
            link("etc/alternatives/editor", "/usr/bin/vim").as_deref(),
            Some("../../usr/bin/vim")
        );
        assert_eq!(link("lib64", "/usr/lib64").as_deref(), Some("usr/lib64"));
        assert_eq!(link("usr/bin/sh", "/usr/bin/dash").as_deref(), Some("dash"));
        assert_eq!(link("etc/root", "/").as_deref(), Some(".."));
        assert_eq!(link("top", "/").as_deref(), Some("."));
        assert_eq!(
            link("a/b", "/../../x/./y").as_deref(),
            Some("../x/y"),
            "`..` at / stays at /"
        );
    }

    #[test]
    fn a_relative_link_is_kept_unless_it_climbs_above_the_root() {
        assert_eq!(link("usr/lib/x", "../share/y"), None);
        assert_eq!(link("lib", "usr/lib"), None);
        assert_eq!(
            link("a/b", "../../../../etc/passwd").as_deref(),
            Some("../etc/passwd")
        );
        assert_eq!(link("a/b", ""), None);
    }

    #[test]
    fn a_shebang_line_is_read_as_the_kernel_reads_it() {
        let s = |h: &str| {
            shebang(h.as_bytes()).map(|(i, a)| {
                (
                    String::from_utf8(i.to_vec()).unwrap(),
                    a.map(|a| String::from_utf8(a.to_vec()).unwrap()),
                )
            })
        };
        assert_eq!(s("#!/bin/sh\nexec x\n"), Some(("/bin/sh".into(), None)));
        assert_eq!(
            s("#! /usr/bin/env  python3 -u \n"),
            Some(("/usr/bin/env".into(), Some("python3 -u".into())))
        );
        assert_eq!(s("#!/bin/sh"), Some(("/bin/sh".into(), None)));
        assert_eq!(s("#!\n"), None);
        assert_eq!(s("\x7fELF"), None);
        assert_eq!(
            s(&format!("#!/{}", "a".repeat(300))),
            None,
            "no line break in the head"
        );
    }

    #[test]
    fn the_filter_compiles() {
        let p = filter().unwrap();
        assert!(!p.is_empty() && p.len() < 4096);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_supervisors_own_filter_compiles_and_never_allows_attach_or_memory_writes() {
        let p = supervisor_filter().unwrap();
        assert!(!p.is_empty() && p.len() < 4096);
        for req in [
            libc::PTRACE_ATTACH as u64,
            libc::PTRACE_SEIZE as u64,
            libc::PTRACE_POKEUSER as u64,
        ] {
            assert!(!SUPERVISOR_PTRACE.contains(&req), "{req}");
        }
    }

    #[test]
    fn scratch_space_that_would_pass_address_zero_is_refused() {
        assert_eq!(below(4096, 256), Some(3840));
        assert_eq!(below(256, 256), Some(0));
        assert_eq!(below(255, 256), None);
        assert_eq!(below(0, 8), None);
    }
}
