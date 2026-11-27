//! No inherited descriptors (`flowd-tenant-isolation-and-merge-lock-leak`).
//!
//! A process started under a caller's `flock(1)` inherits the lock's
//! descriptor, and an advisory lock lives as long as any descriptor on its open
//! file description. A long-lived daemon that keeps one therefore holds its
//! caller's lock after the caller exits. Two helpers close that hole from both
//! ends: the spawner marks everything above stderr close-on-exec before it
//! execs, and the daemon closes whatever is still open above stderr at startup.
//! Both are async-signal-safe: they allocate nothing.

/// `close_range(2)` flag: mark the range close-on-exec instead of closing it.
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;

/// Highest descriptor the fallback loop visits when `close_range` is missing
/// (kernels before 5.9).
const FALLBACK_LIMIT: libc::c_int = 65_536;

fn close_range(flags: libc::c_uint) -> bool {
    // SAFETY: a plain syscall with integer arguments.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            flags,
        )
    };
    rc == 0
}

/// Mark every descriptor above 2 close-on-exec. Safe between `fork` and `exec`
/// (a `pre_exec` hook): the std error-report pipe stays open until the exec.
pub fn mark_inherited_fds_cloexec() {
    if close_range(CLOSE_RANGE_CLOEXEC) {
        return;
    }
    let mut fd = 3;
    while fd < FALLBACK_LIMIT {
        // SAFETY: `fcntl` on an arbitrary integer fd is defined: EBADF at worst.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        fd += 1;
    }
}

/// Close every descriptor above 2 except `keep`, which must be 3 or higher.
/// For a freshly forked process that holds nothing of its own above 2 but
/// `keep`. Async-signal-safe.
pub fn close_inherited_fds_except(keep: libc::c_int) {
    let keep_fd = keep as libc::c_uint;
    // SAFETY: plain syscalls with integer arguments.
    let ranged = unsafe {
        (keep_fd == 3
            || libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, keep_fd - 1, 0u32) == 0)
            && libc::syscall(libc::SYS_close_range, keep_fd + 1, libc::c_uint::MAX, 0u32) == 0
    };
    if ranged {
        return;
    }
    let mut fd = 3;
    while fd < FALLBACK_LIMIT {
        if fd != keep {
            // SAFETY: closing an fd this process does not use; EBADF is ignored.
            unsafe {
                libc::close(fd);
            }
        }
        fd += 1;
    }
}

/// Close every descriptor above 2. Call it first thing in `main`, before the
/// process opens a descriptor of its own.
pub fn close_inherited_fds() {
    if close_range(0) {
        return;
    }
    let mut fd = 3;
    while fd < FALLBACK_LIMIT {
        // SAFETY: closing an fd this process does not use yet; EBADF is ignored.
        unsafe {
            libc::close(fd);
        }
        fd += 1;
    }
}
