//! `SO_PEERCRED` — `docs/technical/daemon.md` §3: "`SO_PEERCRED` on every
//! accepted connection yields `(uid, gid, pid)`."
//!
//! `std::os::unix::net::UnixStream::peer_cred` is unstable
//! (`peer_credentials_unix_socket`, rust-lang/rust#42839; confirmed against
//! this workspace's toolchain by a scratch `rustc` build during
//! implementation), so this reaches `getsockopt(SOL_SOCKET, SO_PEERCRED)`
//! directly. Linux-only (`libc::ucred` has no portable equivalent), matching
//! every other Linux-specific assumption already in this repo
//! (`crates/sandbox`'s docker invocation, `universal-isolation.md`).

use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;

/// The caller identity `SO_PEERCRED` reports for one accepted connection.
/// `pid` is recorded only (§3) — nothing in this feature keys policy on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    pub gid: u32,
    pub pid: i32,
}

/// OS admission and audit metadata.
///
/// Per `docs/flowd-transports.md` §3, §4.6, and §10:
/// UID, GID/SID, and PID may enrich audit logs or further restrict transport admission
/// (e.g. filesystem socket permissions or group membership), but NEVER manufacture
/// session authority in v2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsAdmissionAudit {
    pub uid: u32,
    pub gid: u32,
    pub pid: i32,
    pub sid: Option<String>,
}

impl OsAdmissionAudit {
    pub fn from_peer_cred(cred: &PeerCred) -> Self {
        Self {
            uid: cred.uid,
            gid: cred.gid,
            pid: cred.pid,
            sid: None,
        }
    }

    /// Whether this OS identity alone manufactures session authority in v2.
    ///
    /// By definition, always `false`: all v2 operations require a valid opaque
    /// scoped session credential.
    pub fn manufactures_session_authority(&self) -> bool {
        false
    }
}

pub fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
    let fd = stream.as_raw_fd();
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `fd` is a valid, open socket for the lifetime of this call
    // (borrowed from `stream`); `cred`/`len` describe a correctly sized
    // `libc::ucred` out-buffer, exactly the getsockopt(2) contract for
    // SO_PEERCRED.
    let ret = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PeerCred {
        uid: cred.uid,
        gid: cred.gid,
        pid: cred.pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socketpair_reports_the_current_processs_own_credentials() {
        // The one thing this can assert without a second process: connecting
        // to yourself reports your own (uid, gid, pid) — proving the
        // getsockopt call actually reads real kernel state rather than, say,
        // returning zeroed/garbage memory unconditionally.
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = peer_cred(&a).unwrap();
        // SAFETY: getuid/getgid/getpid take no arguments and cannot fail.
        let (uid, gid, pid) = unsafe { (libc::getuid(), libc::getgid(), libc::getpid()) };
        assert_eq!(cred.uid, uid);
        assert_eq!(cred.gid, gid);
        assert_eq!(cred.pid, pid);
    }

    #[test]
    fn os_identity_never_manufactures_session_authority() {
        let audit = OsAdmissionAudit {
            uid: 0, // even root
            gid: 0,
            pid: 1,
            sid: Some("S-1-5-18".to_string()),
        };
        assert!(!audit.manufactures_session_authority());
    }
}
