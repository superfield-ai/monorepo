//! Unix socket peer credential extraction.
//!
//! Uses `SO_PEERCRED` (Linux), which reports the credentials the kernel
//! recorded when the peer called `connect()`. The UID and GID are kernel
//! evidence and are the basis for authorization. The PID is advisory: a
//! separate `pidfd_open` after `SO_PEERCRED` is not race-free, and PID pinning
//! (`SO_PEERPIDFD` on Linux 6.5+) is not implemented yet. See
//! `ccsd/docs/architecture.md`, section 3.
//!
//! On macOS the same shape is read with `LOCAL_PEERCRED` (the UID and the first
//! group, from the `xucred` the kernel recorded at `connect()`) and
//! `LOCAL_PEERPID` (advisory). That path is development convenience only
//! (`ccsd/docs/DESIGN.md`, "Local process isolation"): there is no pidfd and no
//! Linux isolation claim. The decoding is [`decode_xucred`], pure and compiled
//! everywhere, so a fake credential source proves it on Linux. The `getsockopt`
//! call itself is compiled only for macOS and has not been run on a Mac.
//!
//! Other platforms return [`std::io::ErrorKind::Unsupported`], so callers that
//! require credentials refuse every peer there.

use std::io;
use std::os::fd::AsFd;

/// Kernel-provided credentials of a connected Unix socket peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    /// Effective UID of the peer at `connect()` time.
    pub uid: u32,
    /// Effective GID of the peer at `connect()` time.
    pub gid: u32,
    /// PID of the peer at `connect()` time, or 0 when the peer's PID is not
    /// visible in this PID namespace. Advisory only: the process may have
    /// exited and the PID been reused.
    pub advisory_pid: i32,
}

/// Reads the peer credentials of a connected Unix stream socket.
///
/// Errors when the descriptor is not a connected Unix socket, or on platforms
/// without `SO_PEERCRED`.
#[cfg(target_os = "linux")]
pub fn peer_credentials<Fd: AsFd>(socket: Fd) -> io::Result<PeerCredentials> {
    use std::os::fd::AsRawFd;

    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of `len` bytes, and the
    // descriptor is borrowed for the duration of the call.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SO_PEERCRED returned a short ucred",
        ));
    }
    Ok(PeerCredentials {
        uid: cred.uid,
        gid: cred.gid,
        advisory_pid: cred.pid,
    })
}

/// `XUCRED_VERSION` of `<sys/ucred.h>`: the only layout this crate decodes.
pub const XUCRED_VERSION: u32 = 0;

/// Longest group list in a macOS `xucred` (`XU_NGROUPS`).
pub const XU_NGROUPS: usize = 16;

/// The fields of a macOS `xucred` that [`decode_xucred`] reads.
///
/// A plain copy of the kernel's struct, so a test can build one without a Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Xucred {
    /// `cr_version`: must be [`XUCRED_VERSION`].
    pub version: u32,
    /// `cr_uid`: the effective UID at `connect()` time.
    pub uid: u32,
    /// `cr_ngroups`: how many of `groups` are valid.
    pub ngroups: i16,
    /// `cr_groups`: the first entry is the effective GID.
    pub groups: [u32; XU_NGROUPS],
}

/// Turns what `LOCAL_PEERCRED` and `LOCAL_PEERPID` returned into credentials.
///
/// Fails closed: an unknown layout version or a group count outside `0..=16`
/// is an error, never a guess. With no group, the GID is `u32::MAX`, which no
/// policy names. `pid` is advisory, as on Linux.
pub fn decode_xucred(cred: &Xucred, pid: i32) -> io::Result<PeerCredentials> {
    if cred.version != XUCRED_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LOCAL_PEERCRED returned an xucred of an unknown version",
        ));
    }
    if cred.ngroups < 0 || cred.ngroups as usize > XU_NGROUPS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LOCAL_PEERCRED returned a group count out of range",
        ));
    }
    let gid = if cred.ngroups == 0 {
        u32::MAX
    } else {
        cred.groups[0]
    };
    Ok(PeerCredentials {
        uid: cred.uid,
        gid,
        advisory_pid: pid,
    })
}

/// Reads the peer credentials of a connected Unix stream socket on macOS.
///
/// Development convenience only. Compiled for macOS and not run on a Mac by
/// this repository's CI.
#[cfg(target_os = "macos")]
pub fn peer_credentials<Fd: AsFd>(socket: Fd) -> io::Result<PeerCredentials> {
    use std::os::fd::AsRawFd;

    // SAFETY: both out-parameters are valid for writes of the stated length,
    // and the descriptor is borrowed for the duration of each call.
    unsafe {
        let fd = socket.as_fd().as_raw_fd();
        let mut x: libc::xucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::xucred>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERCRED,
            (&mut x as *mut libc::xucred).cast(),
            &mut len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if len as usize != std::mem::size_of::<libc::xucred>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LOCAL_PEERCRED returned a short xucred",
            ));
        }
        let mut pid: libc::pid_t = 0;
        let mut plen = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut plen,
        ) != 0
        {
            pid = 0;
        }
        let mut groups = [0u32; XU_NGROUPS];
        groups.copy_from_slice(&x.cr_groups[..XU_NGROUPS]);
        decode_xucred(
            &Xucred {
                version: x.cr_version,
                uid: x.cr_uid,
                ngroups: x.cr_ngroups,
                groups,
            },
            pid,
        )
    }
}

/// Reads the peer credentials of a connected Unix stream socket.
///
/// Not implemented on this platform; always fails closed.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn peer_credentials<Fd: AsFd>(_socket: Fd) -> io::Result<PeerCredentials> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credentials are only implemented on Linux",
    ))
}

/// Binds a Unix listener at `path` with no window in which the socket is
/// reachable by another account. The socket is bound inside a fresh 0700
/// directory next to `path`, set 0600, then renamed to `path`. No process-wide
/// umask is touched, so it is safe beside other threads.
///
/// Only a dead socket at `path` is replaced: one whose connect is refused. A
/// live listener, a symlink, a regular file or anything else is an error, and
/// nothing is removed (review of 11 December 2026, finding I5).
pub fn bind_private(path: &std::path::Path) -> io::Result<std::os::unix::net::UnixListener> {
    bind_private_group(path, None)
}

/// Whether `path` is free to bind over: absent, or a socket nobody listens on.
fn replaceable(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !m.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        ));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("{} is a live socket", path.display()),
        )),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!(
                "{} is a socket this process cannot probe: {e}",
                path.display()
            ),
        )),
    }
}

/// [`bind_private`] that may open the socket to one group (ADR 0038): with
/// `Some(gid)` the socket is given that group and mode 0660 while it is still
/// inside the private 0700 directory, so the chown and chmod never act on a
/// path another account can replace. A group this process cannot set is an
/// error, and no socket is left at `path`. `None` is mode 0600.
pub fn bind_private_group(
    path: &std::path::Path,
    gid: Option<u32>,
) -> io::Result<std::os::unix::net::UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    // One private directory per call, so two binds in one process never meet.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    replaceable(path)?;
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = parent.join(format!(".b{}.{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let inner = dir.join("s");
    let result = (|| {
        let listener = std::os::unix::net::UnixListener::bind(&inner)?;
        let mode = match gid {
            Some(g) => {
                std::os::unix::fs::chown(&inner, None, Some(g))?;
                0o660
            }
            None => 0o600,
        };
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(mode))?;
        // Checked again right before the rename, which replaces a dead socket
        // in one step and never removes anything first.
        replaceable(path)?;
        std::fs::rename(&inner, path)?;
        Ok(listener)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_private_bind_is_0600_reachable_and_leaves_no_directory() {
        let d = std::env::temp_dir().join(format!("pc-bind-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("x.sock");
        let l = bind_private(&sock).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _c = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        let (_s, _) = l.accept().unwrap();
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "only the socket remains: {names:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_group_bind_is_0660_to_that_group() {
        use std::os::unix::fs::MetadataExt;
        let d = std::env::temp_dir().join(format!("pc-bind-g-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("x.sock");
        // SAFETY: getegid has no preconditions.
        let gid = unsafe { libc::getegid() };
        let _l = bind_private_group(&sock, Some(gid)).unwrap();
        let meta = std::fs::metadata(&sock).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(meta.gid(), gid);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Finding I5: a dead socket is replaced, a live one, a regular file and a
    /// symlink are refused and left as they were.
    #[test]
    fn only_a_dead_socket_at_the_target_is_replaced() {
        let d = std::env::temp_dir().join(format!("pc-bind-r-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("x.sock");
        let live = bind_private(&sock).unwrap();
        let e = bind_private(&sock).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
        let _c = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        drop(live);
        // The listener is closed and its file stays: a dead socket.
        let _again = bind_private(&sock).unwrap();
        let file = d.join("f");
        std::fs::write(&file, b"keep").unwrap();
        let e = bind_private(&file).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
        let link = d.join("l");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(bind_private(&link).is_err());
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_group_this_process_cannot_set_leaves_no_socket() {
        let d = std::env::temp_dir().join(format!("pc-bind-bad-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("x.sock");
        // A GID this account does not belong to. The CI image refuses uid 0,
        // which could set any group.
        assert!(bind_private_group(&sock, Some(u32::MAX - 7)).is_err());
        assert!(std::fs::read_dir(&d).unwrap().next().is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod xucred_tests {
    use super::*;

    fn x(version: u32, uid: u32, ngroups: i16, first: u32) -> Xucred {
        let mut groups = [7u32; XU_NGROUPS];
        groups[0] = first;
        Xucred {
            version,
            uid,
            ngroups,
            groups,
        }
    }

    #[test]
    fn decodes_uid_first_group_and_advisory_pid() {
        let c = decode_xucred(&x(0, 501, 3, 20), 4242).unwrap();
        assert_eq!((c.uid, c.gid, c.advisory_pid), (501, 20, 4242));
    }

    #[test]
    fn no_group_is_a_gid_no_policy_names() {
        assert_eq!(decode_xucred(&x(0, 501, 0, 20), 0).unwrap().gid, u32::MAX);
    }

    #[test]
    fn an_unknown_version_or_bad_count_fails_closed() {
        for bad in [x(1, 501, 1, 20), x(0, 501, -1, 20), x(0, 501, 17, 20)] {
            let e = decode_xucred(&bad, 1).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        }
    }

    /// The Linux path is untouched: this build still reads `SO_PEERCRED`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_still_uses_so_peercred() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(
            peer_credentials(&a).unwrap().advisory_pid,
            std::process::id() as i32
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;

    #[test]
    fn reports_own_credentials_for_socketpair() {
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = peer_credentials(&a).unwrap();
        // A file this process creates is owned by its effective UID and GID.
        let probe = std::env::temp_dir().join(format!("ccsd-peercred-{}", std::process::id()));
        std::fs::write(&probe, b"").unwrap();
        let meta = std::fs::metadata(&probe).unwrap();
        std::fs::remove_file(&probe).unwrap();
        assert_eq!(cred.uid, meta.uid());
        assert_eq!(cred.advisory_pid, std::process::id() as i32);
    }

    #[test]
    fn fails_on_a_descriptor_that_is_not_a_socket() {
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(peer_credentials(&file).is_err());
    }
}
