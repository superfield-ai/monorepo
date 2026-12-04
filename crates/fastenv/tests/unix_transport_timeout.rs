//! The read timeout of the socket client (`backend::UnixTransport`), over real unix sockets with scripted peers.
//! Feature `melt-scheduler-session-renewal-and-socket-timeout`. Canonical: `docs/service-seam.md`.

use fastenv::backend::{ReadTimeouts, Transport, TransportError, UnixTransport};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(1);
/// The test's own bound on an exchange that should have given up long before.
const WATCHDOG: Duration = Duration::from_secs(30);

struct Socket {
    dir: PathBuf,
    path: PathBuf,
    listener: UnixListener,
}

impl Socket {
    fn bind(name: &str) -> Socket {
        // A short name: a unix socket path is bounded.
        let dir = std::env::temp_dir().join(format!("fet-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        Socket {
            dir,
            path,
            listener,
        }
    }

    fn client(&self) -> UnixTransport {
        UnixTransport::connect(&self.path)
            .unwrap()
            .with_read_timeouts(ReadTimeouts::uniform(WAIT))
    }

    fn accept(&self) -> (BufReader<UnixStream>, UnixStream) {
        let (s, _) = self.listener.accept().unwrap();
        (BufReader::new(s.try_clone().unwrap()), s)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn line_of(r: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

/// `exchange` on a thread of its own, so an exchange that never returns fails the test and does not hang it.
fn exchange(
    mut t: UnixTransport,
    line: &'static str,
) -> (UnixTransport, Result<String, TransportError>, Duration) {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let r = t.exchange(line);
        let _ = done.send((t, r, started.elapsed()));
    });
    wait.recv_timeout(WATCHDOG)
        .expect("the exchange did not return within the test's 30 s watchdog")
}

#[test]
fn a_silent_server_times_out_the_read_as_sent() {
    let socket = Socket::bind("silent");
    let client = socket.client();
    let (mut asked, _open) = socket.accept();
    let (_t, r, took) = exchange(client, "one");
    assert_eq!(line_of(&mut asked), "one");
    let e = r.expect_err("nothing answered");
    assert!(e.sent, "{e:?}");
    assert_eq!(e.message, "no reply within 1 s");
    assert!(took < WAIT + Duration::from_secs(2), "{took:?}");
}

#[test]
fn a_reply_that_trickles_does_not_extend_the_wait() {
    let socket = Socket::bind("trickle");
    let client = socket.client();
    let (mut asked, mut out) = socket.accept();
    std::thread::spawn(move || {
        line_of(&mut asked);
        while out.write_all(b"x").is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let (_t, r, took) = exchange(client, "one");
    let e = r.expect_err("no whole line");
    assert!(e.sent && e.message.starts_with("no reply within"), "{e:?}");
    assert!(took < WAIT + Duration::from_secs(2), "{took:?}");
}

#[test]
fn a_late_reply_is_never_read_by_the_next_call() {
    let socket = Socket::bind("late");
    let client = socket.client();
    let (mut asked, mut out) = socket.accept();
    let (t, r, _) = exchange(client, "first");
    assert!(r.expect_err("not yet answered").sent);
    assert_eq!(line_of(&mut asked), "first");
    out.write_all(b"the reply to first\n").unwrap();

    let (t, r, _) = exchange(t, "second");
    let e = r.expect_err("the late reply is not this call's");
    assert!(!e.sent, "{e:?}");
    drop(t);
    // The connection ends with the late reply unread, which the peer may see as a reset.
    let mut more = String::new();
    let _ = asked.read_line(&mut more);
    assert_eq!(more, "", "the second line was never written");

    let client = socket.client();
    let (mut asked, mut out) = socket.accept();
    let server = std::thread::spawn(move || {
        let got = line_of(&mut asked);
        writeln!(out, "the reply to {got}").unwrap();
    });
    let (_t, r, _) = exchange(client, "third");
    assert_eq!(r.unwrap(), "the reply to third");
    server.join().unwrap();
}
