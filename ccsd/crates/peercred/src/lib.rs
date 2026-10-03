//! Unix socket peer credential extraction.
//!
//! Uses `SO_PEERCRED` (Linux), which reports the credentials the kernel
//! recorded when the peer called `connect()`. The UID and GID are kernel
//! evidence and are the basis for authorization. The PID is advisory: a
//! separate `pidfd_open` after `SO_PEERCRED` is not race-free, and PID pinning
//! (`SO_PEERPIDFD` on Linux 6.5+) is not implemented yet. See
//! `ccsd/docs/architecture.md`, section 3.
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

/// Reads the peer credentials of a connected Unix stream socket.
///
/// Not implemented on this platform; always fails closed.
#[cfg(not(target_os = "linux"))]
pub fn peer_credentials<Fd: AsFd>(_socket: Fd) -> io::Result<PeerCredentials> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credentials are only implemented on Linux",
    ))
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
        let probe = std::env::temp_dir().join(format!("credd-peercred-{}", std::process::id()));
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
