//! The pool closes a connection idle past its timeout and one older than its maximum lifetime, and never one in use.
//! A fake local server that answers the startup with `AuthenticationOk` counts the sockets it holds. A test clock moves
//! time by hand, so only the background-thread test waits, and it waits about three seconds.

use crate::tls::peek_hook;
use crate::{
    Clock, ConnectOptions, PgError, Pool, Pooled, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_LIFETIME,
};
use melt_core::Redacted;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server {
    dir: PathBuf,
    live: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
    /// The server's end of every accepted socket, oldest first.
    socks: Arc<Mutex<Vec<UnixStream>>>,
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
        let socks = Arc::new(Mutex::new(Vec::new()));
        let kept = socks.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let (l, a) = (l.clone(), a.clone());
                // Kept before the reply, so the socket is listed once the client has connected.
                kept.lock().unwrap().push(sock.try_clone().unwrap());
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
            socks,
        }
    }

    /// End the `n` oldest accepted sockets. The client sees the end of file as soon as this returns.
    fn end_oldest(&self, n: usize) {
        for sock in self.socks.lock().unwrap().iter().take(n) {
            sock.shutdown(Shutdown::Both).unwrap();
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

/// A pool where nothing expires and no reaper thread runs, so only a checkout or a return takes the lock.
fn quiet_pool(srv: &Server, max: usize) -> Pool {
    Pool::new(srv.options(), max).idle_timeout(None)
}

/// Open `n` connections at once and return them all to the idle list, oldest first.
fn fill(pool: &Pool, n: usize) {
    let held: Vec<_> = (0..n).map(|_| pool.get(WAIT).unwrap()).collect();
    for conn in held {
        drop(conn);
    }
}

/// From inside its first socket check on this thread, report on `entered` and stop until `release` speaks.
fn stop_in_first_check(entered: Sender<()>, release: Receiver<()>) -> peek_hook::Installed {
    let first = std::cell::Cell::new(true);
    peek_hook::install(move |_| {
        if first.replace(false) {
            entered.send(()).unwrap();
            let _ = release.recv();
        }
    })
}

/// A thread that checks out with `wait`, stops in its socket check and, once released, returns the result.
/// Comes back when the thread is inside the check.
fn checkout_stopped_in_its_check(
    pool: &Pool,
    wait: Duration,
) -> (std::thread::JoinHandle<Result<Pooled, PgError>>, Sender<()>) {
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    let pool = pool.clone();
    let thread = std::thread::spawn(move || {
        let _hook = stop_in_first_check(entered_tx, release_rx);
        pool.get(wait)
    });
    entered.recv().expect("the checkout checks a socket");
    (thread, release)
}

#[test]
fn a_checkout_checks_the_socket_with_the_pool_lock_free() {
    let srv = Server::start("lockfree");
    let pool = quiet_pool(&srv, 2);
    drop(pool.get(WAIT).unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (record, watched) = (seen.clone(), pool.clone());
    let _hook = peek_hook::install(move |_| {
        record
            .lock()
            .unwrap()
            .push(watched.0.state.try_lock().is_ok());
    });
    drop(pool.get(WAIT).unwrap());
    assert_eq!(*seen.lock().unwrap(), [true]);
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn a_checkout_in_its_check_blocks_no_other_use_of_the_pool() {
    let srv = Server::start("noblock");
    let pool = quiet_pool(&srv, 3);
    let held = pool.get(WAIT).unwrap();
    fill(&pool, 2);
    let (a, release) = checkout_stopped_in_its_check(&pool, WAIT);
    if pool.0.state.try_lock().is_err() {
        release.send(()).unwrap();
        panic!("the pool lock is held during the socket check");
    }
    assert_eq!(pool.open(), 3, "the connection under check is counted");
    let other = pool.get(Duration::ZERO).unwrap();
    drop(held);
    pool.sweep();
    assert_eq!(pool.open(), 3);
    drop(other);
    release.send(()).unwrap();
    assert!(a.join().unwrap().is_ok());
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 3);
}

#[test]
fn a_checkout_keeps_its_deadline_while_another_checks() {
    let srv = Server::start("deadline");
    let pool = quiet_pool(&srv, 1);
    fill(&pool, 1);
    let (a, release) = checkout_stopped_in_its_check(&pool, WAIT);
    if pool.0.state.try_lock().is_err() {
        release.send(()).unwrap();
        panic!("the pool lock is held during the socket check");
    }
    let e = pool.get(Duration::ZERO).err().expect("no slot is free");
    assert!(e.to_string().contains("timed out"), "{e}");
    release.send(()).unwrap();
    assert!(a.join().unwrap().is_ok());
}

#[test]
fn one_checkout_retires_every_dead_connection_and_opens_one() {
    let srv = Server::start("alldead");
    let pool = quiet_pool(&srv, 3);
    fill(&pool, 3);
    srv.end_oldest(3);
    let c = pool.get(Duration::ZERO).unwrap();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 4);
    drop(c);

    let srv = Server::start("onealive");
    let pool = quiet_pool(&srv, 3);
    fill(&pool, 3);
    srv.end_oldest(2);
    let c = pool.get(Duration::ZERO).unwrap();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 3, "none opened");
    drop(c);
}

#[test]
fn dead_connections_found_at_once_never_take_the_pool_over_max() {
    let srv = Server::start("atonce");
    let pool = quiet_pool(&srv, 3);
    fill(&pool, 3);
    srv.end_oldest(3);
    let check_out_and_return = |pool: Pool| {
        let c = pool.get(Duration::MAX);
        let open = pool.open();
        (c.map(drop), open)
    };
    let (entered_tx, entered) = channel();
    let mut releases = Vec::new();
    let mut threads = Vec::new();
    for _ in 0..3 {
        let (release, release_rx) = channel();
        releases.push(release);
        let (pool, entered_tx) = (pool.clone(), entered_tx.clone());
        threads.push(std::thread::spawn(move || {
            let _hook = stop_in_first_check(entered_tx, release_rx);
            check_out_and_return(pool)
        }));
    }
    for _ in 0..3 {
        entered.recv().unwrap();
    }
    let fourth = pool.clone();
    threads.push(std::thread::spawn(move || check_out_and_return(fourth)));
    for release in releases {
        release.send(()).unwrap();
    }
    for thread in threads {
        let (result, open) = thread.join().unwrap();
        result.unwrap();
        assert!(open <= 3, "{open} open");
    }
    let held: Vec<_> = (0..3).map(|_| pool.get(Duration::ZERO).unwrap()).collect();
    assert_eq!(pool.open(), 3);
    assert!(pool.get(Duration::ZERO).is_err());
    drop(held);
}

#[test]
fn a_retired_connection_gives_its_slot_to_the_checkout_then_to_a_waiter() {
    let srv = Server::start("handover");
    let pool = quiet_pool(&srv, 1);
    fill(&pool, 1);
    srv.end_oldest(1);
    let (a, release) = checkout_stopped_in_its_check(&pool, Duration::ZERO);
    let waiter = pool.clone();
    let b = std::thread::spawn(move || waiter.get(Duration::MAX).map(drop));
    release.send(()).unwrap();
    let a = a.join().unwrap().expect("a zero wait still replaces it");
    drop(a);
    b.join().unwrap().unwrap();
    assert_eq!(pool.open(), 1);
    assert_eq!(srv.accepted.load(Ordering::SeqCst), 2);
}
