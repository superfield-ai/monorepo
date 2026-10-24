//! The bind race in [`super::claim_unix_socket`] (`flowd-test-flakes-and-idle-start`).
//!
//! The kernel creates a socket file at `bind()` and accepts connections only
//! from `listen()`. Before the claim lock, a second claimant that arrived in
//! that gap saw a path that existed and refused connections, took the live
//! winner for a stale leftover, unlinked its path and bound its own, so two
//! claimants both won. These tests force that interleaving without sleeps:
//! a raw socket is bound but not yet listening while the "binder" holds the
//! claim lock, exactly the state a claimant in the gap is in.

use super::{claim_inner, claim_unix_socket, ClaimError, ClaimLock, ClaimStep};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "claim-lock-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn sock(&self) -> PathBuf {
        self.0.join("flowd.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A unix socket bound to `path` that is NOT listening yet.
struct RawBound(libc::c_int);

impl RawBound {
    fn bind(path: &Path) -> RawBound {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "socket(2) failed");
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < addr.sun_path.len());
        for (i, b) in bytes.iter().enumerate() {
            addr.sun_path[i] = *b as libc::c_char;
        }
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "bind(2) failed: {}", std::io::Error::last_os_error());
        RawBound(fd)
    }
    fn listen(&self) {
        assert_eq!(unsafe { libc::listen(self.0, 8) }, 0, "listen(2) failed");
    }
}

impl Drop for RawBound {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

#[test]
fn a_binder_between_bind_and_listen_is_not_taken_for_stale_and_not_unlinked() {
    let dir = Scratch::new("setting-up");
    let path = dir.sock();

    // The winner: holds the claim lock, has bound, has not listened yet.
    let winner_lock = ClaimLock::try_acquire(&path).unwrap().expect("free lock");
    let winner = RawBound::bind(&path);
    let ino_before = std::fs::metadata(&path).unwrap().ino();

    // A second claimant arrives now. It must not probe, unlink or rebind.
    let rival = claim_inner(&path, false);
    assert!(
        matches!(rival, Err(ClaimStep::Busy)),
        "a claimant must back off while the winner is between bind and listen"
    );
    let ino_after = std::fs::metadata(&path)
        .expect("the winner's socket file must still exist")
        .ino();
    assert_eq!(ino_before, ino_after, "the winner's path was replaced");

    // The winner finishes setting up. Now the rival loses cleanly.
    winner.listen();
    drop(winner_lock);
    let rival = claim_unix_socket(&path);
    assert!(
        matches!(rival, Err(ClaimError::AlreadyServing)),
        "{rival:?}"
    );
    assert_eq!(ino_before, std::fs::metadata(&path).unwrap().ino());
}

#[test]
fn a_crashed_claimants_leftover_path_is_still_recovered_once_the_lock_is_free() {
    let dir = Scratch::new("stale-after-crash");
    let path = dir.sock();
    {
        // Bound, never listened, owner gone: a genuine stale leftover. The
        // lock died with its holder (here it was never held at all).
        let _gone = RawBound::bind(&path);
    }
    assert!(path.exists());
    let claimed = claim_unix_socket(&path);
    assert!(claimed.is_ok(), "{claimed:?}");
}

#[test]
fn the_claim_lock_is_exclusive_while_held_and_released_on_drop() {
    let dir = Scratch::new("lock-exclusive");
    let path = dir.sock();
    let held = ClaimLock::try_acquire(&path).unwrap().expect("free lock");
    assert!(ClaimLock::try_acquire(&path).unwrap().is_none());
    drop(held);
    // A test elsewhere in this binary that spawns a process forks while the
    // lock file is open; the child holds a copy of the descriptor, and with it
    // the flock, until its `exec` closes it. Retry for that window only.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let reacquired = loop {
        match ClaimLock::try_acquire(&path).unwrap() {
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            other => break other,
        }
    };
    assert!(reacquired.is_some());
}
