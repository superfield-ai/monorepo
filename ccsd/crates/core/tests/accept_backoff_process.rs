//! The real `ccsd` keeps serving after its accept loop runs out of file
//! descriptors (feature `ccsd-accept-loop-survives-transient-errors`).
//! Evidence tier: advisory, local, ONE UID.
//!
//! REAL: the `ccsd` binary on a new store, its soft `RLIMIT_NOFILE` lowered
//! with prlimit(2), EMFILE from accept(2), its log and the Unix socket.
//!
//! - `ccsd_survives_emfile_on_accept_and_serves_the_next_connection`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, Frame, Message};

/// Connections held open beyond the limit, at most.
const MAX_HELD: usize = 64;
/// The held exhaustion the log rate limit is measured over.
const EXHAUSTION: Duration = Duration::from_secs(3);

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

struct Daemon {
    dir: tempfile::TempDir,
    child: Child,
}

impl Daemon {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn socket(&self) -> PathBuf {
        self.path("s")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("ccsd.log")).unwrap_or_default()
    }

    /// Lines of the accept loop's transient error log.
    fn accept_lines(&self) -> usize {
        self.log()
            .lines()
            .filter(|l| l.contains("accept failed"))
            .count()
    }

    /// `ccsd` on a new store, listening.
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
        let log = std::fs::File::create(dir.path().join("ccsd.log")).unwrap();
        let uid = me().to_string();
        let child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(dir.path().join("s"))
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(&store)
            .arg("--create-store")
            .arg("--test-software-seal")
            .env_clear()
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut daemon = Daemon { dir, child };
        let started = Instant::now();
        while UnixStream::connect(daemon.socket()).is_err() {
            daemon.assert_alive("before listening");
            assert!(started.elapsed() < Duration::from_secs(300), "no bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn assert_alive(&mut self, when: &str) {
        if let Some(s) = self.child.try_wait().unwrap() {
            panic!("ccsd exited {when}: {s}\n{}", self.log());
        }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// The number of file descriptors ccsd has open.
    fn open_fds(&self) -> u64 {
        std::fs::read_dir(format!("/proc/{}/fd", self.pid()))
            .unwrap()
            .count() as u64
    }

    /// Sets ccsd's soft `RLIMIT_NOFILE` to `soft` and keeps its hard limit.
    fn lower_fd_limit(&self, soft: u64) {
        let mut old = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: reads the limit of our own child into a valid struct.
        let rc =
            unsafe { libc::prlimit(self.pid(), libc::RLIMIT_NOFILE, std::ptr::null(), &mut old) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        let new = libc::rlimit {
            rlim_cur: soft,
            rlim_max: old.rlim_max,
        };
        // SAFETY: sets the limit of our own child from a valid struct.
        let rc =
            unsafe { libc::prlimit(self.pid(), libc::RLIMIT_NOFILE, &new, std::ptr::null_mut()) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    }

    /// A `Ping` on a fresh connection and its reply, tried until `deadline`.
    fn ping_by(&self, deadline: Instant) -> Result<Message, String> {
        let mut last = String::from("no attempt");
        while Instant::now() < deadline {
            match self.ping(deadline) {
                Ok(reply) => return Ok(reply),
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(last)
    }

    fn ping(&self, deadline: Instant) -> Result<Message, String> {
        let mut s = UnixStream::connect(self.socket()).map_err(|e| format!("connect: {e}"))?;
        let left = deadline.saturating_duration_since(Instant::now());
        s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [7; 16],
                message: Message::Ping(b"after EMFILE".to_vec()),
            },
        )
        .map_err(|e| format!("write: {e}"))?;
        read_frame(&mut s)
            .map(|f| f.message)
            .map_err(|e| format!("read: {e}"))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn ccsd_survives_emfile_on_accept_and_serves_the_next_connection() {
    let mut ccsd = Daemon::start();
    assert_eq!(
        ccsd.ping_by(Instant::now() + Duration::from_secs(5)),
        Ok(Message::Pong(b"after EMFILE".to_vec())),
        "{}",
        ccsd.log()
    );

    // Four descriptors to spare, then client connections ccsd accepts and
    // keeps open until accept(2) fails with EMFILE.
    ccsd.lower_fd_limit(ccsd.open_fds() + 4);
    let mut held = Vec::new();
    while !ccsd.log().contains("accept failed: EMFILE") {
        ccsd.assert_alive("while its descriptors ran out");
        assert!(
            held.len() < MAX_HELD,
            "no EMFILE accept line after {MAX_HELD} connections\n{}",
            ccsd.log()
        );
        held.push(UnixStream::connect(ccsd.socket()).unwrap());
        std::thread::sleep(Duration::from_millis(50));
    }
    ccsd.assert_alive("after an EMFILE accept");

    // The loop retries through the exhaustion and logs at most once a second.
    let before = ccsd.accept_lines();
    std::thread::sleep(EXHAUSTION);
    let logged = ccsd.accept_lines() - before;
    assert!(
        logged <= 4,
        "{logged} accept lines in {EXHAUSTION:?}\n{}",
        ccsd.log()
    );
    ccsd.assert_alive("after held exhaustion");

    // Descriptors free up: a fresh connection is served within 5 s.
    drop(held);
    let reply = ccsd.ping_by(Instant::now() + Duration::from_secs(5));
    ccsd.assert_alive("after the held connections closed");
    assert_eq!(
        reply,
        Ok(Message::Pong(b"after EMFILE".to_vec())),
        "{}",
        ccsd.log()
    );
}
