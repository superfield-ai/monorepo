//! Accept errors that end a listener and accept errors that pass (feature
//! `ccsd-accept-loop-survives-transient-errors`).
//!
//! The core daemon ([`crate::daemon::Daemon::run`]) and the database broker
//! ([`crate::pg_broker::PgBroker::run`]) sort every accept error with
//! [`transient`]. A transient error is a per-call condition of Linux
//! `accept(2)`: the listening socket is still good, and a later accept succeeds
//! once file descriptors or memory free up. The loop then waits by
//! [`Backoff`] and accepts again, and connections it already accepted keep
//! being served. Any other error ends the loop.

use std::fmt;
use std::io;
use std::time::{Duration, Instant};

/// The first wait after an accept error.
pub const FIRST_WAIT: Duration = Duration::from_millis(10);
/// The longest wait between two accepts that fail in a row.
pub const MAX_WAIT: Duration = Duration::from_millis(1000);
/// At most one log line per this interval while accept errors repeat.
pub const LOG_INTERVAL: Duration = Duration::from_secs(1);

/// The transient errors and their names.
const TRANSIENT: [(i32, &str); 9] = [
    (libc::EMFILE, "EMFILE"),
    (libc::ENFILE, "ENFILE"),
    (libc::ENOBUFS, "ENOBUFS"),
    (libc::ENOMEM, "ENOMEM"),
    (libc::ECONNABORTED, "ECONNABORTED"),
    (libc::ECONNRESET, "ECONNRESET"),
    (libc::EPROTO, "EPROTO"),
    (libc::EPERM, "EPERM"),
    (libc::EINTR, "EINTR"),
];

/// Whether an accept error leaves the listener good: EMFILE, ENFILE, ENOBUFS,
/// ENOMEM, ECONNABORTED, ECONNRESET, EPROTO, EPERM or EINTR. Every other
/// error, and an error with no OS code, is fatal.
pub fn transient(e: &io::Error) -> bool {
    name(e).is_some()
}

/// The errno name of a transient error.
fn name(e: &io::Error) -> Option<&'static str> {
    let code = e.raw_os_error()?;
    TRANSIENT.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

/// The wait after each accept error in a row: 10 ms, doubled each time, at
/// most 1 s. [`Backoff::reset`] starts it at 10 ms again.
#[derive(Debug, Clone)]
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: FIRST_WAIT }
    }
}

impl Backoff {
    /// The wait to use now. Doubles the one after it, up to [`MAX_WAIT`].
    pub fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(MAX_WAIT);
        wait
    }

    /// Back to [`FIRST_WAIT`].
    pub fn reset(&mut self) {
        self.next = FIRST_WAIT;
    }
}

/// The state one accept loop keeps between accepts: its backoff and when it
/// last logged.
#[derive(Debug, Default)]
pub struct AcceptRetry {
    backoff: Backoff,
    last_log: Option<Instant>,
    quiet: u64,
}

impl AcceptRetry {
    /// A connection was accepted: the next error waits [`FIRST_WAIT`] again.
    pub fn accepted(&mut self) {
        self.backoff.reset();
    }

    /// Handles one accept error. A fatal error comes back as `Err`. A
    /// transient error logs at most one line per [`LOG_INTERVAL`] through
    /// `log`, waits the backoff, and returns `Ok`, so the loop accepts again.
    pub async fn failed(
        &mut self,
        e: io::Error,
        log: &(dyn Fn(fmt::Arguments<'_>) + Send + Sync),
    ) -> io::Result<()> {
        let Some(errno) = name(&e) else {
            return Err(e);
        };
        let wait = self.backoff.next_wait();
        let now = Instant::now();
        if self
            .last_log
            .is_none_or(|t| now.duration_since(t) >= LOG_INTERVAL)
        {
            log(format_args!(
                "accept failed: {errno} ({e}), retrying in {} ms ({} more since the last line)",
                wait.as_millis(),
                self.quiet
            ));
            self.last_log = Some(now);
            self.quiet = 0;
        } else {
            self.quiet += 1;
        }
        tokio::time::sleep(wait).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    #[test]
    fn accept_errors_sort_into_transient_and_fatal() {
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::ECONNRESET,
            libc::EPROTO,
            libc::EPERM,
            libc::EINTR,
        ] {
            assert!(transient(&os(code)), "{code} must be transient");
        }
        for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EOPNOTSUPP] {
            assert!(!transient(&os(code)), "{code} must be fatal");
        }
        assert!(!transient(&io::Error::other("no os code")));
    }

    #[test]
    fn accept_backoff_doubles_from_10_ms_caps_at_1_s_and_resets() {
        let mut b = Backoff::default();
        let waits: Vec<u128> = (0..9).map(|_| b.next_wait().as_millis()).collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 320, 640, 1000, 1000]);
        b.reset();
        assert_eq!(b.next_wait(), Duration::from_millis(10));
        assert_eq!(b.next_wait(), Duration::from_millis(20));
    }

    #[tokio::test]
    async fn accept_retry_returns_fatal_errors_and_rate_limits_its_log() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = {
            let lines = std::sync::Arc::clone(&lines);
            move |a: fmt::Arguments<'_>| lines.lock().unwrap().push(a.to_string())
        };
        let mut retry = AcceptRetry::default();
        let fatal = retry.failed(os(libc::EBADF), &sink).await.unwrap_err();
        assert_eq!(fatal.raw_os_error(), Some(libc::EBADF));
        // Five errors in a row inside the first second log one line.
        for _ in 0..5 {
            retry.failed(os(libc::EMFILE), &sink).await.unwrap();
        }
        assert_eq!(lines.lock().unwrap().len(), 1);
        assert!(lines.lock().unwrap()[0].contains("EMFILE"));
        assert!(lines.lock().unwrap()[0].contains("retrying in 10 ms"));
        retry.accepted();
        retry.failed(os(libc::EMFILE), &sink).await.unwrap();
        // 10 + 20 + 40 + 80 + 160 ms passed, then 10 ms again after the reset:
        // still inside the first second, so still one line.
        assert_eq!(lines.lock().unwrap().len(), 1);
    }
}
