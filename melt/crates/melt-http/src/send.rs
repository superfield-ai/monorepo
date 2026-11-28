//! The send path: a response that the client stops taking ends after the send timeout, and body
//! frames go to the socket without a copy (`docs/design/http.md`, "Stalled sends").
//!
//! Two clocks cover a stall. The socket clock is the bought `tokio-io-timeout`: it runs while a
//! write is blocked, on HTTP/1.1 and HTTP/2. The stream clock is melt-http's: an HTTP/2 client can
//! stop taking one stream while it still reads the connection, so no write ever blocks.

use std::future::{poll_fn, Future};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Body as HttpBody, Frame, SizeHint};
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::coop::has_budget_remaining;
use tokio::time::{sleep_until, Instant};
use tokio_io_timeout::TimeoutStream;

use crate::{Body, BoxError, Bytes};

/// The most bytes of a frame that one HTTP/2 stream must get accepted within one stream timeout.
/// A longer frame goes out in slices of this size, which share the frame's memory.
const H2_SLICE: usize = 64 * 1024;

/// The longest either clock is set to, about 136 years. A longer timeout, such as
/// [`Duration::MAX`], would overflow the time it is added to.
const LONGEST: Duration = Duration::from_secs(u32::MAX as u64);

/// An accepted socket under the socket clock.
pub(crate) type SendIo = Pin<Box<TimeoutStream<Socket>>>;

/// Put the socket clock on an accepted connection. It sits under TLS, so it times the bytes the
/// socket really takes. A zero timeout turns it off.
pub(crate) fn send_io(tcp: TcpStream, timeout: Duration) -> SendIo {
    timed(
        Socket {
            tcp,
            blocked: false,
        },
        timeout,
    )
}

/// The socket clock over any transport.
pub(crate) fn timed<S: AsyncRead + AsyncWrite>(
    io: S,
    timeout: Duration,
) -> Pin<Box<TimeoutStream<S>>> {
    let mut io = TimeoutStream::new(io);
    io.set_write_timeout((!timeout.is_zero()).then_some(timeout.min(LONGEST)));
    Box::pin(io)
}

/// The accepted socket, with one correction to what "blocked" means.
///
/// The runtime calls a full socket writable again only after about a third of its send buffer has
/// drained, which can be megabytes. A slow client that is still reading would look stalled. So
/// before this answers `Pending` it offers the bytes to the kernel itself, which takes them as
/// soon as there is any room. `Pending` then means the client freed no room at all.
pub(crate) struct Socket {
    tcp: TcpStream,
    /// The last write found no room.
    blocked: bool,
}

impl Socket {
    fn settle(
        &mut self,
        polled: Poll<io::Result<usize>>,
        offer: impl FnOnce(SockRef<'_>) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        if polled.is_ready() {
            self.blocked = false;
            return polled;
        }
        // A task that has used its turn is told `Pending` too. It yields: nothing is offered,
        // and the socket is not known to be blocked.
        if !has_budget_remaining() {
            return Poll::Pending;
        }
        // An error from the offer shows up on the runtime's next write, so it is not kept.
        match offer(SockRef::from(&self.tcp)) {
            Ok(n) if n > 0 => {
                self.blocked = false;
                Poll::Ready(Ok(n))
            }
            _ => {
                self.blocked = true;
                Poll::Pending
            }
        }
    }
}

impl Drop for Socket {
    /// A connection dropped while the client takes nothing is reset. A plain close would leave
    /// the unsent bytes in the kernel for as long as the client keeps the socket open.
    fn drop(&mut self) {
        if self.blocked {
            let _ = self.tcp.set_zero_linger();
        }
    }
}

impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.tcp).poll_write(cx, data);
        self.settle(polled, |s| s.send(data))
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs);
        self.settle(polled, |s| s.send_vectored(bufs))
    }
    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// When the HTTP/2 stream of this task must have taken its last slice. `None` while the stream
/// waits for its own handler or body.
type Deadline = Arc<Mutex<Option<Instant>>>;

tokio::task_local! {
    static STREAM_DEADLINE: Deadline;
}

/// Hyper's executor. Hyper runs each HTTP/2 stream as one future here, and this ends a stream that
/// passes its deadline. Dropping the future drops the response body and resets that stream alone.
#[derive(Clone, Copy)]
pub(crate) struct StreamExecutor;

impl<F> hyper::rt::Executor<F> for StreamExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, stream: F) {
        let deadline = Deadline::default();
        tokio::spawn(STREAM_DEADLINE.scope(deadline.clone(), until_stalled(stream, deadline)));
    }
}

async fn until_stalled(stream: impl Future<Output = ()>, deadline: Deadline) {
    let mut stream = std::pin::pin!(stream);
    let mut clock = std::pin::pin!(sleep_until(Instant::now()));
    poll_fn(|cx| {
        if stream.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        let Some(at) = *deadline.lock().unwrap_or_else(PoisonError::into_inner) else {
            return Poll::Pending;
        };
        if clock.deadline() != at {
            clock.as_mut().reset(at);
        }
        clock.as_mut().poll(cx)
    })
    .await
}

/// An HTTP/2 response body that runs the stream clock. Hyper asks for the next frame only once the
/// client has made room for the one before, and room for a further one comes only as that drains.
/// So the clock runs from each slice handed over until the next is asked for. It stops while the
/// body itself has nothing to give.
pub(crate) struct Paced {
    inner: Body,
    /// What is left of a data frame longer than [`H2_SLICE`].
    rest: Bytes,
    timeout: Duration,
}

impl Paced {
    pub(crate) fn new(inner: Body, timeout: Duration) -> Paced {
        Paced {
            inner,
            rest: Bytes::new(),
            timeout,
        }
    }

    fn slice(&mut self) -> Frame<Bytes> {
        let n = self.rest.len().min(H2_SLICE);
        Frame::data(self.rest.split_to(n))
    }

    fn clock(&self, running: bool) {
        let at = running
            .then(|| Instant::now().checked_add(self.timeout))
            .flatten();
        // Outside a stream task there is no clock to run.
        let _ =
            STREAM_DEADLINE.try_with(|d| *d.lock().unwrap_or_else(PoisonError::into_inner) = at);
    }
}

impl HttpBody for Paced {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if !self.rest.is_empty() {
            let frame = self.slice();
            self.clock(true);
            return Poll::Ready(Some(Ok(frame)));
        }
        let polled = match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                Ok(data) => {
                    self.rest = data;
                    Poll::Ready(Some(Ok(self.slice())))
                }
                Err(other) => Poll::Ready(Some(Ok(other))),
            },
            other => other,
        };
        self.clock(matches!(&polled, Poll::Ready(Some(Ok(f))) if f.is_data()));
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let inner = self.inner.size_hint();
        let rest = self.rest.len() as u64;
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower().saturating_add(rest));
        if let Some(upper) = inner.upper().and_then(|u| u.checked_add(rest)) {
            hint.set_upper(upper);
        }
        hint
    }
}
