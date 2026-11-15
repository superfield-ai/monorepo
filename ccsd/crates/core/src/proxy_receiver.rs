//! The monitor side of the event transport (`ccsd-m4-proxy-emits-events-to-monitor`).
//!
//! The monitor process binds a Unix stream socket and feeds every received
//! line into [`ProxyStream::push`], so [`ProxySource`](crate::proxy_source::ProxySource)
//! scans the same raw bytes the proxy wrote. The receiver never trusts the
//! parse. A line is pushed whole and unchanged, whether or not it decodes, so a
//! hostile writer's bytes are scanned and a record that does not decode is a
//! counted gap in the source (`MalformedRecord`).
//!
//! The one exception is a control line (`proxy_emit.rs`):
//!
//! * `ccsd-proxy-lost/1 <count>` is the proxy's count of events it could not
//!   send. It is not pushed. It becomes [`ProxyStream::record_transport_loss`].
//! * `ccsd-proxy-bye/1` marks the connection's end as clean.
//!
//! # The socket
//!
//! The socket is created with mode 0600 under the monitor's own UID (the
//! process umask is tightened across the bind, then the mode is set again). The
//! parent directory must not be writable by group or others. Every accepted
//! peer's kernel UID is read (`SO_PEERCRED`) and a peer that is not the
//! allowed UID is closed unread and counted. A stale socket file left by a
//! killed monitor is removed first, and only when it is a socket this UID owns.
//!
//! # Not claimed
//!
//! A socket at mode 0600 owned by the monitor UID can be connected to only by
//! that UID (and root). A `ccsd-proxy` under a different broker UID cannot
//! reach it, so a cross-UID deployment needs an operator-set group or ACL that
//! this module does not create. It is proven only with the proxy and the
//! monitor under one UID.

use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::proxy_emit::{BYE_LINE, LOST_TAG};
use crate::proxy_source::{ProxyStream, MAX_RECORD_BYTES};

/// What the transport knows about the proxy's connection.
#[derive(Default)]
pub struct ProxyLink {
    connections: AtomicUsize,
    /// A connection ended without the clean line and no new one has arrived.
    unclean_down: AtomicBool,
    /// Peers refused by the UID check.
    rejected: AtomicU64,
    /// Events the proxy reported it could not send.
    lost_reported: AtomicU64,
}

impl ProxyLink {
    /// The proxy was connected and went away without saying goodbye.
    pub fn is_down(&self) -> bool {
        self.unclean_down.load(Ordering::SeqCst) && self.connections.load(Ordering::SeqCst) == 0
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn rejected_peers(&self) -> u64 {
        self.rejected.load(Ordering::SeqCst)
    }

    pub fn lost_reported(&self) -> u64 {
        self.lost_reported.load(Ordering::SeqCst)
    }
}

/// Binds `path` and serves it on helper threads. `allowed_uid` is the only
/// peer UID accepted. Returns once the socket is listening.
pub fn spawn(
    path: &Path,
    allowed_uid: u32,
    stream: ProxyStream,
) -> std::io::Result<Arc<ProxyLink>> {
    let listener = bind_private(path)?;
    let link = Arc::new(ProxyLink::default());
    let l = Arc::clone(&link);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let ok = ccsd_peercred::peer_credentials(&conn)
                .map(|c| c.uid == allowed_uid)
                .unwrap_or(false);
            if !ok {
                l.rejected.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            l.connections.fetch_add(1, Ordering::SeqCst);
            l.unclean_down.store(false, Ordering::SeqCst);
            let (l, stream) = (Arc::clone(&l), stream.clone());
            std::thread::spawn(move || {
                let clean = serve(conn, &stream, &l);
                if !clean {
                    l.unclean_down.store(true, Ordering::SeqCst);
                }
                l.connections.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    Ok(link)
}

fn bind_private(path: &Path) -> std::io::Result<UnixListener> {
    let err = |m: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, m);
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    if let Some(dir) = path.parent() {
        let m = std::fs::metadata(dir)?;
        if m.mode() & 0o022 != 0 {
            return Err(err(format!(
                "{} is writable by group or others",
                dir.display()
            )));
        }
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() || m.uid() != me {
            return Err(err(format!(
                "{} exists and is not a socket owned by this UID",
                path.display()
            )));
        }
        std::fs::remove_file(path)?;
    }
    // SAFETY: umask has no preconditions. Called once at start, before any
    // helper thread of this module exists.
    let old = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    // SAFETY: restores the value returned above.
    unsafe { libc::umask(old) };
    let listener = bound?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Reads one connection to its end. Returns true when it ended cleanly.
fn serve(mut conn: UnixStream, stream: &ProxyStream, link: &ProxyLink) -> bool {
    let mut pending: Vec<u8> = Vec::new();
    // The bytes of a record already pushed in pieces are not a control line.
    let mut mid_record = false;
    let mut clean = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&buf[..n]);
        while let Some(i) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=i).collect();
            if mid_record {
                stream.push(&line);
                mid_record = false;
            } else if line == BYE_LINE.as_bytes() {
                clean = true;
            } else if let Some(n) = lost_count(&line) {
                link.lost_reported.fetch_add(n, Ordering::SeqCst);
                stream.record_transport_loss(n);
            } else {
                stream.push(&line);
            }
        }
        // An unterminated run past the record bound is pushed as it is, so
        // the queue's own oversize accounting names it.
        if pending.len() > MAX_RECORD_BYTES {
            stream.push(&pending);
            pending.clear();
            mid_record = true;
        }
    }
    if !pending.is_empty() {
        // The writer died mid-record: end it, so the cut record is one
        // counted malformed record, never glued to the next connection's.
        pending.push(b'\n');
        stream.push(&pending);
    }
    clean
}

/// The count in a loss line, or None when the line is anything else.
fn lost_count(line: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(line).ok()?.strip_suffix('\n')?;
    let n = text.strip_prefix(LOST_TAG)?.strip_prefix(' ')?;
    if n.is_empty() || n.len() > 19 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loss_line_is_exact() {
        assert_eq!(lost_count(b"ccsd-proxy-lost/1 12\n"), Some(12));
        assert_eq!(lost_count(b"ccsd-proxy-lost/1 12 \n"), None);
        assert_eq!(lost_count(b"ccsd-proxy-lost/1 -1\n"), None);
        assert_eq!(lost_count(b"ccsd-proxy-lost/1\n"), None);
        assert_eq!(lost_count(b"ccsd-proxy-lost/2 1\n"), None);
    }
}
