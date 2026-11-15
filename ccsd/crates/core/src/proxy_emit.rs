//! The proxy side of the event transport (`ccsd-m4-proxy-emits-events-to-monitor`).
//!
//! `ccsd-proxy` hands each finished request to an [`EventEmitter`] as one
//! [`ProxyEvent`] (`proxy_source.rs`). The emitter owns one helper thread that
//! writes the records to the Unix stream socket the monitor listens on
//! (`proxy_receiver.rs`). The wire is the version 1 record lines and two
//! control lines:
//!
//! ```text
//! ccsd-proxy-lost/1 <count>\n    events the proxy could not send since the last report
//! ccsd-proxy-bye/1\n             a clean shutdown: the transport going quiet is not a fault
//! ```
//!
//! # Never in the request path
//!
//! [`EventEmitter::emit`] is a `try_send` into a bounded channel. It never
//! blocks, never waits for the monitor and never fails the request. A full
//! channel, an absent monitor, a refused connect, a write that times out or a
//! broken socket each add to one counter. The helper thread reports that
//! counter as a `lost` line the next time it holds a working connection, before
//! any further event, so the monitor records the loss as a gap
//! (`ProxyStream::record_transport_loss`). A loss is counted, never skipped.
//!
//! # What this cannot count
//!
//! Records that were written successfully into the kernel's socket buffer and
//! then discarded because the monitor died before reading them are in no count
//! here. The proxy cannot see them. They fall to the restarted monitor's
//! `Restart` gap (core's cursor is past the new, empty queue).

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::proxy_source::ProxyEvent;

/// The control line prefix that carries a count of events not sent.
pub const LOST_TAG: &str = "ccsd-proxy-lost/1";
/// The control line a proxy sends on a clean shutdown.
pub const BYE_LINE: &str = "ccsd-proxy-bye/1\n";

/// Events waiting for the helper thread. A full channel counts as a loss.
const QUEUE: usize = 1024;
/// The longest the helper waits for the monitor to take one write.
const WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// How often an idle helper retries a connection while a loss is unreported.
const RETRY: Duration = Duration::from_millis(100);

enum Msg {
    Event(ProxyEvent),
    Bye,
}

/// Non-blocking sender of proxy events to the monitor's socket.
pub struct EventEmitter {
    tx: SyncSender<Msg>,
    /// Events not sent and not yet reported to the monitor.
    unreported: Arc<AtomicU64>,
    next_id: AtomicU64,
    helper: Mutex<Option<JoinHandle<()>>>,
    /// Defeat run: leave the loss uncounted.
    #[cfg(feature = "test-plaintext-upstream")]
    skip_count: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl EventEmitter {
    /// Starts the helper. The connection is made lazily and repeatedly, so a
    /// monitor that is not up yet is not an error.
    pub fn connect(path: PathBuf) -> EventEmitter {
        Self::start(path, false)
    }

    /// Defeat run: the emitter does not count what it cannot send, so the
    /// loss is silent. Present only in test builds.
    #[cfg(feature = "test-plaintext-upstream")]
    pub fn connect_defeat_skip_drop_counter(path: PathBuf) -> EventEmitter {
        Self::start(path, true)
    }

    #[allow(unused_variables)]
    fn start(path: PathBuf, skip_count: bool) -> EventEmitter {
        let (tx, rx) = sync_channel::<Msg>(QUEUE);
        let unreported = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&unreported);
        let helper = std::thread::spawn(move || {
            let mut conn: Option<UnixStream> = None;
            let count = |n: u64| {
                #[cfg(feature = "test-plaintext-upstream")]
                if skip_count {
                    return;
                }
                counter.fetch_add(n, Ordering::SeqCst);
            };
            loop {
                let msg = match rx.recv_timeout(RETRY) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                let bye = matches!(msg, Some(Msg::Bye));
                if msg.is_none() && counter.load(Ordering::SeqCst) == 0 {
                    continue;
                }
                if conn.is_none() {
                    conn = open(&path);
                }
                let Some(c) = conn.as_mut() else {
                    if let Some(Msg::Event(_)) = msg {
                        count(1);
                    }
                    if bye {
                        return;
                    }
                    continue;
                };
                // Report the loss first, so the gap sits before later events.
                let owed = counter.swap(0, Ordering::SeqCst);
                if owed > 0
                    && c.write_all(format!("{LOST_TAG} {owed}\n").as_bytes())
                        .is_err()
                {
                    counter.fetch_add(owed, Ordering::SeqCst);
                    conn = None;
                    if let Some(Msg::Event(_)) = msg {
                        count(1);
                    }
                    continue;
                }
                match msg {
                    Some(Msg::Event(e)) => {
                        let ok = match e.encode() {
                            Ok(line) => c.write_all(&line).is_ok(),
                            Err(_) => false,
                        };
                        if !ok {
                            // A partial write leaves a cut record: end it with
                            // the socket. The monitor counts the cut record.
                            count(1);
                            conn = None;
                        }
                    }
                    Some(Msg::Bye) => {
                        let _ = c.write_all(BYE_LINE.as_bytes());
                        return;
                    }
                    None => {}
                }
            }
        });
        EventEmitter {
            tx,
            unreported,
            next_id: AtomicU64::new(1),
            helper: Mutex::new(Some(helper)),
            #[cfg(feature = "test-plaintext-upstream")]
            skip_count,
        }
    }

    /// The next request id. Ids are this process's own counter.
    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Queues one event. Never blocks and never fails the caller.
    pub fn emit(&self, event: ProxyEvent) {
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            self.tx.try_send(Msg::Event(event))
        {
            #[cfg(feature = "test-plaintext-upstream")]
            if self.skip_count {
                return;
            }
            self.unreported.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The current time, for the event's `time_ms`.
    pub fn now_ms() -> u64 {
        now_ms()
    }

    /// Events not sent and not yet reported to a monitor.
    pub fn unreported(&self) -> u64 {
        self.unreported.load(Ordering::SeqCst)
    }

    /// Sends the clean-shutdown line when a monitor is reachable, and waits a
    /// bounded time for the helper. Never blocks longer than one second.
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Msg::Bye);
        let handle = self.helper.lock().ok().and_then(|mut h| h.take());
        if let Some(h) = handle {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

fn open(path: &PathBuf) -> Option<UnixStream> {
    let s = UnixStream::connect(path).ok()?;
    s.set_write_timeout(Some(WRITE_TIMEOUT)).ok()?;
    Some(s)
}
