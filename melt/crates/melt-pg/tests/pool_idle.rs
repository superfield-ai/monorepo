//! The pool closes a connection idle past its timeout and one older than its maximum lifetime, and never one in use.
//! A fake local server that answers the startup with `AuthenticationOk` counts the sockets it holds. A test clock moves
//! time by hand, so only the background-thread test waits, and it waits about three seconds.

use melt_core::Redacted;
use melt_pg::{Clock, ConnectOptions, Pool, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_LIFETIME};
use std::io::Read;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server {
    dir: PathBuf,
    live: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
}

impl Server {
    fn start(tag: &str) -> Server {
        let dir = std::env::temp_dir().join(format!("mpgi-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = UnixListener::bind(dir.join(".s.PGSQL.6549")).unwrap();
        let live = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::new(AtomicUsize::new(0));
        let (l, a) = (live.clone(), accepted.clone());
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let (l, a) = (l.clone(), a.clone());
                l.fetch_add(1, Ordering::SeqCst);
                a.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut len = [0u8; 4];
                    if sock.read_exact(&mut len).is_ok() {
                        let mut rest = vec![0u8; u32::from_be_bytes(len) as usize - 4];
                        let _ = sock.read_exact(&mut rest);
                        // AuthenticationOk, then ReadyForQuery idle.
                        let _ =
                            sock.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I']);
                        let mut buf = [0u8; 256];
                        while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
                    }
                    l.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Server {
            dir,
            live,
            accepted,
        }
    }

    fn options(&self) -> ConnectOptions {
        ConnectOptions {
            host: self.dir.display().to_string(),
            port: 6549,
            user: "app".into(),
            password: Redacted::new(String::new()),
            database: "appdb".into(),
            timeout: Some(Duration::from_secs(5)),
            statement_timeout: None,
        }
    }

    /// Sockets the server still holds, after giving it up to two seconds to see a close.
    fn live_settled(&self, want: usize) -> usize {
        let end = Instant::now() + Duration::from_secs(2);
        while self.live.load(Ordering::SeqCst) != want && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.live.load(Ordering::SeqCst)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A clock that moves only when the test says so.
fn test_clock() -> (Clock, Arc<Mutex<Duration>>) {
    let base = Instant::now();
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let o = offset.clone();
    (Arc::new(move || base + *o.lock().unwrap()), offset)
}

fn advance(offset: &Arc<Mutex<Duration>>, d: Duration) {
    *offset.lock().unwrap() += d;
}

const WAIT: Duration = Duration::from_secs(2);

#[test]
fn defaults_are_sixty_seconds_idle_and_thirty_minutes_lifetime() {
    assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(60));
    assert_eq!(DEFAULT_MAX_LIFETIME, Duration::from_secs(30 * 60));
}

#[test]
fn an_idle_connection_closes_past_the_timeout_and_the_next_get_opens_a_new_one() {
    let srv = Server::start("idle");
    let (clock, t) = test_clock();
    let pool = Pool::new(srv.options(), 2)
        .idle_timeout(Some(Duration::from_secs(1)))
        .with_clock(clock);
    drop(pool.get(WAIT).unwrap());
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.live_settled(1), 1);

    advance(&t, Duration::from_millis(900));
    pool.sweep();
    assert_eq!(pool.open(), 1, "not yet idle for a full timeout");

    advance(&t, Duration::from_secs(2));
    pool.sweep();
    assert_eq!(pool.open(), 0);
    assert_eq!(srv.live_settled(0), 0, "the socket is closed");

    let again = pool.get(WAIT).unwrap();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2, "a new connection");
    drop(again);
}

#[test]
fn checkout_alone_retires_an_expired_idle_connection() {
    let srv = Server::start("checkout");
    let (clock, t) = test_clock();
    let pool = Pool::new(srv.options(), 1)
        .idle_timeout(Some(Duration::from_secs(1)))
        .with_clock(clock);
    drop(pool.get(WAIT).unwrap());
    advance(&t, Duration::from_secs(3));
    let c = pool.get(WAIT).unwrap();
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2);
    assert_eq!(pool.open(), 1);
    drop(c);
    assert_eq!(srv.live_settled(1), 1, "the expired one was closed");
}

/// The defeat run: with no idle timeout the same sequence leaves the connection open.
#[test]
fn without_a_timeout_an_idle_connection_stays_open() {
    let srv = Server::start("defeat");
    let (clock, t) = test_clock();
    let pool = Pool::new(srv.options(), 2)
        .idle_timeout(None)
        .max_lifetime(None)
        .with_clock(clock);
    drop(pool.get(WAIT).unwrap());
    advance(&t, Duration::from_secs(3 * 3600));
    pool.sweep();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.live_settled(0), 1, "still open");
    drop(pool.get(WAIT).unwrap());
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 1, "and reused");
}

#[test]
fn a_busy_connection_is_never_closed_by_a_sweep() {
    let srv = Server::start("busy");
    let (clock, t) = test_clock();
    let pool = Pool::new(srv.options(), 2)
        .idle_timeout(Some(Duration::from_secs(1)))
        .max_lifetime(Some(Duration::from_secs(5)))
        .with_clock(clock);
    let busy = pool.get(WAIT).unwrap();
    advance(&t, Duration::from_secs(60));
    pool.sweep();
    pool.sweep();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.live_settled(1), 1, "in use, so still open");
    assert!(!busy.is_broken());
    // It is old past the lifetime, so it closes when returned, not before.
    drop(busy);
    assert_eq!(pool.open(), 0);
    assert_eq!(srv.live_settled(0), 0);
}

#[test]
fn a_connection_older_than_the_lifetime_is_closed_when_returned_not_reused() {
    let srv = Server::start("life");
    let (clock, t) = test_clock();
    let pool = Pool::new(srv.options(), 1)
        .idle_timeout(None)
        .max_lifetime(Some(Duration::from_secs(10)))
        .with_clock(clock);
    let c = pool.get(WAIT).unwrap();
    advance(&t, Duration::from_secs(11));
    drop(c);
    assert_eq!(pool.open(), 0, "closed on return");
    assert_eq!(srv.live_settled(0), 0);
    drop(pool.get(WAIT).unwrap());
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2);

    // A young connection is reused, and its age counts from when it opened, not from its last use.
    advance(&t, Duration::from_secs(4));
    drop(pool.get(WAIT).unwrap());
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2, "reused while young");
    advance(&t, Duration::from_secs(7));
    drop(pool.get(WAIT).unwrap());
    assert_eq!(
        srv.accepted.load(Ordering::SeqCst),
        3,
        "retired for age at checkout"
    );
}

#[test]
fn the_background_thread_closes_an_idle_connection_in_real_time() {
    let srv = Server::start("real");
    let pool = Pool::new(srv.options(), 2).idle_timeout(Some(Duration::from_secs(1)));
    drop(pool.get(WAIT).unwrap());
    assert_eq!(srv.live_settled(1), 1);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(pool.open(), 0, "no connection open 3 s after the last use");
    assert_eq!(srv.live_settled(0), 0);
    drop(pool.get(WAIT).unwrap());
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2);
}
