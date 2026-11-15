//! Builds one [`ProxyEvent`] per proxied request, from nothing but safe facts
//! (`ccsd-m4-proxy-emits-events-to-monitor`).
//!
//! An event is built from the request id, the session id, the destination,
//! the status the client was sent, two sizes and the time. The destination is
//! the `HOST:PORT` string the operator put in `allowed_destinations`, and only
//! once the request's own target matched it. Any other target, including one
//! that fails host-name validation, is recorded under [`REFUSED_DESTINATION`].
//! No header value, request line, path or query is ever passed to this module,
//! so none can reach an event. The status and the response size are read off
//! the bytes the proxy itself writes to the client ([`Counted`]), so a refusal,
//! an error and a forwarded response are all one event, whichever exit the
//! handler takes ([`EventGuard`] emits on drop).

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::proxy_emit::EventEmitter;

/// Where a proxy sends its events, with its defeat switch.
pub struct EventSink {
    pub emitter: Arc<EventEmitter>,
    /// Defeat run: put the request line (method, path, query) into the
    /// event destination, which the secret test must then catch.
    pub defeat_leak_request_line: bool,
}
use crate::proxy_source::ProxyEvent;

/// What an event says for a request whose destination was not one the
/// operator allowed. A valid host name under the reserved `.invalid` TLD.
pub const REFUSED_DESTINATION: &str = "refused.invalid";

#[derive(Default)]
struct Tally {
    destination: Option<String>,
    status: u16,
    request_bytes: u64,
    response_bytes: u64,
    /// A request head was read, so this connection was a request.
    seen: bool,
}

impl Tally {
    fn note_written(&mut self, bytes: &[u8]) {
        self.response_bytes += bytes.len() as u64;
        if self.status == 0 && bytes.len() >= 12 && bytes.starts_with(b"HTTP/1.") {
            let digits = &bytes[9..12];
            if digits.iter().all(u8::is_ascii_digit) {
                self.status = std::str::from_utf8(digits)
                    .ok()
                    .and_then(|d| d.parse().ok())
                    .unwrap_or(0);
            }
        }
    }
}

/// One request's facts, shared by the handler and its [`Counted`] streams.
#[derive(Clone)]
pub struct EventTally {
    inner: Arc<Mutex<Tally>>,
    defeat: bool,
}

impl EventTally {
    fn lock(&self) -> std::sync::MutexGuard<'_, Tally> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A request head was read: this connection counts as a request.
    pub fn request_seen(&self) {
        self.lock().seen = true;
    }

    pub fn request_bytes(&self, n: usize) {
        self.lock().request_bytes = n as u64;
    }

    /// The target the operator allowed and the request matched. Call it only
    /// after the match: it is the one place text from the request is kept.
    pub fn allowed_destination(&self, allowed: &str) {
        self.lock().destination = Some(allowed.to_string());
    }

    /// Defeat run only: with the switch off this does nothing. With it on, the
    /// sanitised tail of the request line becomes the destination.
    pub fn raw_request_for_defeat_run(&self, raw: &[u8]) {
        if !self.defeat {
            return;
        }
        let line = raw.split(|b| *b == b'\r').next().unwrap_or(&[]);
        let leak: String = line
            .iter()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    *b as char
                } else {
                    '-'
                }
            })
            .collect();
        let leak = leak.trim_matches('-');
        let leak = &leak[leak.len().saturating_sub(60)..];
        self.lock().destination = Some(leak.trim_matches('-').to_string());
    }

    /// Records a response the handler wrote without a [`Counted`] stream.
    pub fn written(&self, bytes: &[u8]) {
        self.lock().note_written(bytes);
    }
}

/// Emits the request's one event when the handler ends, by any path.
pub struct EventGuard {
    tally: EventTally,
    sink: Option<Arc<EventSink>>,
    session_id: [u8; 16],
}

impl EventGuard {
    pub fn new(sink: Option<Arc<EventSink>>, session_id: [u8; 16]) -> (EventGuard, EventTally) {
        let defeat = sink.as_ref().is_some_and(|s| s.defeat_leak_request_line);
        let tally = EventTally {
            inner: Arc::new(Mutex::new(Tally::default())),
            defeat,
        };
        (
            EventGuard {
                tally: tally.clone(),
                sink,
                session_id,
            },
            tally,
        )
    }
}

impl Drop for EventGuard {
    fn drop(&mut self) {
        let Some(sink) = &self.sink else { return };
        let emitter = &sink.emitter;
        let t = self.tally.lock();
        if !t.seen && t.status == 0 {
            return;
        }
        let mut event = ProxyEvent {
            request_id: emitter.next_request_id(),
            session_id: self.session_id,
            destination: t
                .destination
                .clone()
                .unwrap_or_else(|| REFUSED_DESTINATION.to_string()),
            status: t.status,
            request_bytes: t.request_bytes,
            response_bytes: t.response_bytes,
            time_ms: EventEmitter::now_ms(),
        };
        // An allowed destination that is not a valid host name cannot be
        // encoded. It is recorded as a refusal, never as the raw bytes.
        if event.encode().is_err() {
            event.destination = REFUSED_DESTINATION.to_string();
        }
        emitter.emit(event);
    }
}

/// A stream that reports every byte the proxy writes to it into the tally.
pub struct Counted<S> {
    inner: S,
    tally: EventTally,
}

impl<S> Counted<S> {
    pub fn new(inner: S, tally: EventTally) -> Counted<S> {
        Counted { inner, tally }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            self.tally.lock().note_written(&buf[..*n]);
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
