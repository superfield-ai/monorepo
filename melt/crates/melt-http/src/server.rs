//! The accept loop. Health endpoints answer before any middleware, so probes need no credentials.
//!
//! A connection is pending from accept until its first request head arrives. A pending
//! connection has two deadlines: the TLS handshake, then the first request head. At most
//! `max_pending_handshakes` connections are pending at once. When the cap is full, a new
//! connection evicts the oldest pending one, so a flood of stalled clients cannot make a real
//! client wait. A response the client stops taking ends after the send timeout (`send`). The
//! defaults are in `docs/design/http.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::HeaderMap;
use http_body_util::BodyExt;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::middleware::{new_ctx, observe};
use crate::send::{send_io, Paced, StreamExecutor};
use crate::{
    empty, is_canonical_path, is_forwardable_path, refusal, text, BoxFuture, Handler, Middleware,
    Next, OwnAnswer, Request, Response, Router, SpanObserver, StatusCode, TlsConfig,
    TrustedProxies,
};

#[derive(Debug)]
pub enum ServerError {
    Io(std::io::Error),
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerError::Io(e) => write!(f, "server io error: {e}"),
        }
    }
}

impl std::error::Error for ServerError {}

type Ready = Arc<dyn Fn() -> bool + Send + Sync>;
type Deep = Arc<dyn Fn() -> BoxFuture<bool> + Send + Sync>;

/// The default bound on the TLS handshake.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The default bound on reading a request head, counted from the end of the handshake.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The default cap on connections that have not yet sent their first request head.
pub const DEFAULT_MAX_PENDING_HANDSHAKES: usize = 256;
/// The default most bytes read and discarded after a connection's last response.
pub const DEFAULT_LINGER_BYTES: u64 = 16 * 1024 * 1024;
/// The default longest the server lingers on a connection after its last response.
pub const DEFAULT_LINGER_TIMEOUT: Duration = Duration::from_secs(5);
/// The default longest a write to the socket may make no progress.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// The default longest an HTTP/2 stream waits for the client to make room. A client makes room in
/// batches, often half its window at once: 3 MiB of a 6 MiB window takes two minutes at 25 KiB
/// each second.
pub const DEFAULT_H2_SEND_TIMEOUT: Duration = Duration::from_secs(180);

/// Which deliberate fault a defeat run injects. Only debug builds have it.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defeat {
    /// [`Server::forward_prefix`] lets a path with a dot segment through.
    PrefixSkipsDotCheck,
}

/// Which paths reach the layers and the health endpoints.
#[derive(Clone, Default)]
struct PathRule {
    forward_prefix: Option<String>,
    #[cfg(debug_assertions)]
    defeat: Option<Defeat>,
}

impl PathRule {
    fn admits(&self, path: &str) -> bool {
        if is_canonical_path(path) {
            return true;
        }
        let Some(prefix) = &self.forward_prefix else {
            return false;
        };
        #[cfg(debug_assertions)]
        if self.defeat == Some(Defeat::PrefixSkipsDotCheck) {
            return path.starts_with(prefix.as_str());
        }
        is_forwardable_path(path, prefix)
    }
}

#[derive(Clone, Copy)]
struct Limits {
    handshake: Duration,
    header_read: Duration,
    linger_bytes: u64,
    linger_timeout: Duration,
    send: Duration,
    h2_send: Duration,
}

pub struct Server {
    router: Router,
    layers: Vec<Middleware>,
    observer: Option<SpanObserver>,
    ready: Ready,
    deep: Option<Deep>,
    tls: Option<TlsConfig>,
    drain: Duration,
    limits: Limits,
    max_pending: usize,
    trusted: Arc<TrustedProxies>,
    paths: PathRule,
    own_headers: Arc<HeaderMap>,
}

impl Server {
    pub fn new(router: Router) -> Server {
        Server {
            router,
            layers: Vec::new(),
            observer: None,
            ready: Arc::new(|| true),
            deep: None,
            tls: None,
            drain: Duration::from_secs(10),
            limits: Limits {
                handshake: DEFAULT_HANDSHAKE_TIMEOUT,
                header_read: DEFAULT_HEADER_READ_TIMEOUT,
                linger_bytes: DEFAULT_LINGER_BYTES,
                linger_timeout: DEFAULT_LINGER_TIMEOUT,
                send: DEFAULT_SEND_TIMEOUT,
                h2_send: DEFAULT_H2_SEND_TIMEOUT,
            },
            max_pending: DEFAULT_MAX_PENDING_HANDSHAKES,
            trusted: Arc::new(TrustedProxies::none()),
            paths: PathRule::default(),
            own_headers: Arc::new(HeaderMap::new()),
        }
    }

    /// Let the layers read every dot-free path under `prefix`, such as `/api/`, byte for byte, so a layer can
    /// forward it unchanged. Such a path may hold empty segments, as in `/api/items/` or `/api//items`. A path with
    /// a `.` or `..` segment, raw or `%2e`-encoded, is still answered 404. The router matches only canonical paths,
    /// so a path this option lets through reaches a layer and never a route. A prefix with no trailing `/` gets one.
    /// A second call replaces the first. A layer that compares [`Request::path`] exactly must expect these spellings
    /// (`docs/design/http.md`, "One path reading").
    pub fn forward_prefix(mut self, prefix: &str) -> Server {
        let mut prefix = prefix.to_string();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        self.paths.forward_prefix = Some(prefix);
        self
    }

    /// Add `headers` to every answer the server makes itself: the health endpoints, the 404 for a refused path, the
    /// router's 404 and 405, and the refusals of melt-http's own middleware. A handler's or an app layer's answer
    /// gets none of them. Each name given replaces any value such an answer already has. The answers hyper writes
    /// for a request it cannot parse do not pass here. A second call replaces the first.
    pub fn own_answer_headers(mut self, headers: HeaderMap) -> Server {
        self.own_headers = Arc::new(headers);
        self
    }

    /// Inject a fault for a defeat run.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn defeat(mut self, defeat: Defeat) -> Server {
        self.paths.defeat = Some(defeat);
        self
    }

    /// Add a middleware. The first one added is the outermost.
    pub fn layer(mut self, m: Middleware) -> Server {
        self.layers.push(m);
        self
    }

    pub fn on_span(mut self, observer: SpanObserver) -> Server {
        self.observer = Some(observer);
        self
    }

    /// `GET /readyz` answers 503 while this returns false. `GET /healthz` always answers 200.
    pub fn ready_when(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Server {
        self.ready = Arc::new(f);
        self
    }

    /// `GET /healthz/deep` answers 200 when this future resolves to true, and 503 when it resolves
    /// to false. Use it for dependencies such as the database. Without it, the path reaches the
    /// router like any other. Like the other probes, it answers before middleware.
    pub fn deep_check<Fut>(mut self, f: impl Fn() -> Fut + Send + Sync + 'static) -> Server
    where
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.deep = Some(Arc::new(move || Box::pin(f())));
        self
    }

    pub fn tls(mut self, tls: TlsConfig) -> Server {
        self.tls = Some(tls);
        self
    }

    /// How long in-flight connections get to finish after shutdown starts.
    pub fn drain_timeout(mut self, d: Duration) -> Server {
        self.drain = d;
        self
    }

    /// How long a client gets to finish the TLS handshake. A client that misses it is dropped.
    pub fn handshake_timeout(mut self, d: Duration) -> Server {
        self.limits.handshake = d;
        self
    }

    /// How long a client gets to send a whole request head. The first head is timed from the
    /// end of the handshake, or from accept without TLS, on HTTP/1.1 and HTTP/2. Each later
    /// HTTP/1.1 head is timed by hyper from when the server starts to read it.
    pub fn header_read_timeout(mut self, d: Duration) -> Server {
        self.limits.header_read = d;
        self
    }

    /// How long a write to the socket may make no progress, on HTTP/1.1 and HTTP/2. A client
    /// that frees no room for this long is cut off: the connection is closed, and its response
    /// body is dropped, which frees whatever the body holds. A body that is slow to produce its
    /// next frame is not cut off. A very slow reader can be: its kernel frees room only in large
    /// steps. The slowest rate each protocol allows is in `docs/design/http.md`, "Stalled
    /// sends". Zero turns this timeout off.
    pub fn send_timeout(mut self, d: Duration) -> Server {
        self.limits.send = d;
        self
    }

    /// How long an HTTP/2 stream waits for the client to make room in its flow-control window.
    /// A client can stop taking one stream while it still reads the connection. After this long
    /// that stream is reset and its response body is dropped. The client shows progress only by
    /// its window updates, so it must read about half its window within this time. Zero turns
    /// this timeout off (`docs/design/http.md`, "Stalled sends").
    pub fn h2_send_timeout(mut self, d: Duration) -> Server {
        self.limits.h2_send = d;
        self
    }

    /// How long and how much the server reads and discards from a client after it has finished
    /// the last response and half-closed. A handler that refuses a request without reading its
    /// body would otherwise close on a client that is still writing, and the client would see a
    /// reset instead of the answer. The linger ends at the first of: the client closes, `bytes`
    /// are discarded, or `timeout` passes. Zero for either turns the linger off.
    pub fn linger(mut self, bytes: u64, timeout: Duration) -> Server {
        self.limits.linger_bytes = bytes;
        self.limits.linger_timeout = timeout;
        self
    }

    /// The most connections that may wait for a handshake or a first request head at once. When
    /// the cap is full, a new connection evicts the oldest pending one. Zero counts as one.
    pub fn max_pending_handshakes(mut self, n: usize) -> Server {
        self.max_pending = n.max(1);
        self
    }

    /// The reverse proxies whose forwarding header sets [`crate::Ctx::client`]. None by default, so the client
    /// address is the TCP peer and every forwarding header is ignored (`docs/design/http.md`, "Client address").
    pub fn trusted_proxies(mut self, trusted: TrustedProxies) -> Server {
        self.trusted = Arc::new(trusted);
        self
    }

    fn build(&self) -> Handler {
        let mut handler = self.router.clone_handler();
        for m in self.layers.iter().rev() {
            let (m, inner) = (m.clone(), handler);
            handler = Arc::new(move |req| m(req, Next(inner.clone())));
        }
        let handler = observe(handler, self.observer.clone());
        if self.own_headers.is_empty() {
            return handler;
        }
        let own = self.own_headers.clone();
        Arc::new(move |req| {
            let (answer, own) = (handler(req), own.clone());
            Box::pin(async move {
                let mut res = answer.await;
                if res.extensions().get::<OwnAnswer>().is_some() {
                    res.headers_mut().extend((*own).clone());
                }
                res
            })
        })
    }

    /// Serve until `shutdown` completes, then stop accepting and drain.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        let handler = self.build();
        let ready = self.ready.clone();
        let deep = self.deep.clone();
        let acceptor = self
            .tls
            .as_ref()
            .map(|t| tokio_rustls::TlsAcceptor::from(t.config.clone()));
        let limits = self.limits;
        let trusted = self.trusted.clone();
        let paths = Arc::new(self.paths.clone());
        let own_headers = self.own_headers.clone();
        let pending = Arc::new(Pending::new(self.max_pending));
        let mut conns = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(a) => a,
                        // A failed accept (for example, out of descriptors) must not end the server.
                        Err(_) => { tokio::time::sleep(Duration::from_millis(50)).await; continue; }
                    };
                    // Admit here, in accept order, so the oldest pending connection is evicted first.
                    let (slot, mut evicted) = pending.admit();
                    let (handler, ready, deep, acceptor, trusted) =
                        (handler.clone(), ready.clone(), deep.clone(), acceptor.clone(), trusted.clone());
                    let (paths, own_headers) = (paths.clone(), own_headers.clone());
                    conns.spawn(async move {
                        let conn = Conn { peer, handler, ready, deep, limits, slot, trusted, paths, own_headers };
                        let stream = send_io(stream, limits.send);
                        match acceptor {
                            Some(a) => {
                                // The slot is still held, so the receiver resolves only on eviction.
                                let tls = tokio::select! {
                                    r = tokio::time::timeout(limits.handshake, a.accept(stream)) => match r {
                                        Ok(Ok(tls)) => tls,
                                        _ => return,
                                    },
                                    _ = &mut evicted => return,
                                };
                                serve_conn(tls, conn, evicted).await;
                            }
                            None => serve_conn(stream, conn, evicted).await,
                        }
                    });
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
        drop(listener);
        let _ = tokio::time::timeout(self.drain, async {
            while conns.join_next().await.is_some() {}
        })
        .await;
        conns.abort_all();
        Ok(())
    }
}

/// The connections that have not yet sent a first request head, oldest first.
struct Pending {
    max: usize,
    inner: Mutex<PendingInner>,
}

struct PendingInner {
    next: u64,
    slots: BTreeMap<u64, oneshot::Sender<()>>,
}

impl Pending {
    fn new(max: usize) -> Pending {
        Pending {
            max,
            inner: Mutex::new(PendingInner {
                next: 0,
                slots: BTreeMap::new(),
            }),
        }
    }

    /// Take a slot, evicting the oldest holders while the cap is full. The receiver gets `Ok`
    /// when this slot is evicted. It gets `Err` when the slot is released after the first head.
    fn admit(self: &Arc<Self>) -> (Arc<Slot>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.slots.len() >= self.max {
            match g.slots.pop_first() {
                Some((_, oldest)) => {
                    let _ = oldest.send(());
                }
                None => break,
            }
        }
        let id = g.next;
        g.next += 1;
        g.slots.insert(id, tx);
        let slot = Slot {
            pending: self.clone(),
            id,
        };
        (Arc::new(slot), rx)
    }

    fn release(&self, id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.slots.remove(&id);
    }
}

/// One pending connection's place in the cap. Dropping it frees the place.
struct Slot {
    pending: Arc<Pending>,
    id: u64,
}

impl Slot {
    fn release(&self) {
        self.pending.release(self.id);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release();
    }
}

struct Conn {
    peer: SocketAddr,
    handler: Handler,
    ready: Ready,
    deep: Option<Deep>,
    limits: Limits,
    slot: Arc<Slot>,
    trusted: Arc<TrustedProxies>,
    paths: Arc<PathRule>,
    own_headers: Arc<HeaderMap>,
}

async fn serve_conn<I>(io: I, conn: Conn, mut evicted: oneshot::Receiver<()>)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let Conn {
        peer,
        handler,
        ready,
        deep,
        limits,
        slot,
        trusted,
        paths,
        own_headers,
    } = conn;
    let started = Arc::new(AtomicBool::new(false));
    let first = started.clone();
    let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let (handler, ready, deep, trusted) = (
            handler.clone(),
            ready.clone(),
            deep.clone(),
            trusted.clone(),
        );
        let (paths, own_headers) = (paths.clone(), own_headers.clone());
        // The first request head has arrived: the connection is no longer pending.
        if !first.swap(true, Ordering::SeqCst) {
            slot.release();
        }
        let wait = limits.h2_send;
        // Only HTTP/2 needs the stream clock. HTTP/1.1 sends one response at a time, so a
        // client that stops taking it blocks the socket.
        let paced = req.version() == http::Version::HTTP_2 && !wait.is_zero();
        let answer = async move {
            let (head, body) = req.into_parts();
            // The one path rule: a path that is not canonical gets 404 here, before the health match, every
            // middleware and the router read it, unless `forward_prefix` admits it to the layers. So all of them
            // read the same string (docs/design/http.md).
            if !paths.admits(head.uri.path()) {
                let mut res = refusal(StatusCode::NOT_FOUND, "not found");
                res.headers_mut().extend((*own_headers).clone());
                return Ok::<_, std::convert::Infallible>(res);
            }
            if head.method == http::Method::GET {
                let probe = match head.uri.path() {
                    "/healthz" => Some(true),
                    "/readyz" => Some(ready()),
                    "/healthz/deep" => match &deep {
                        Some(check) => Some(check().await),
                        None => None,
                    },
                    _ => None,
                };
                if let Some(ok) = probe {
                    let mut res = health(ok);
                    res.headers_mut().extend((*own_headers).clone());
                    return Ok(res);
                }
            }
            let mut ctx = new_ctx(&head.headers, Some(peer));
            ctx.client = Some(trusted.client_address(peer.ip(), &head.headers));
            let fut: BoxFuture<Response> = handler(Request { head, body, ctx });
            Ok(fut.await)
        };
        async move {
            let res: Result<Response, std::convert::Infallible> = answer.await;
            res.map(|res| {
                if paced {
                    res.map(|body| Paced::new(body, wait).boxed())
                } else {
                    res
                }
            })
        }
    });
    let mut builder = Builder::new(StreamExecutor);
    builder
        .http1()
        .half_close(true)
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read);
    // Hyper owns one handle to the io. This one outlives it, so the linger runs on the same
    // socket, or on the same TLS session, after hyper has written the response and shut down.
    let shared = Shared(Arc::new(Mutex::new(io)));
    let kept = shared.clone();
    let conn = builder.serve_connection(TokioIo::new(shared), svc);
    tokio::pin!(conn);
    // hyper times each HTTP/1.1 head, but not the protocol sniff before it or an HTTP/2
    // connection that never sends a request. This deadline covers the first head on both.
    let deadline = tokio::time::sleep(limits.header_read);
    tokio::pin!(deadline);
    tokio::select! {
        r = &mut conn => {
            if r.is_ok() {
                linger(kept, &limits).await;
            }
            return;
        }
        _ = &mut deadline => {
            if !started.load(Ordering::SeqCst) {
                return;
            }
        }
        r = &mut evicted => {
            if r.is_ok() && !started.load(Ordering::SeqCst) {
                return;
            }
        }
    }
    if conn.as_mut().await.is_ok() {
        linger(kept, &limits).await;
    }
}

/// Read and discard what the client still sends, so closing does not reset the connection
/// before the client has read the answer. A TCP close with unread data in the receive buffer
/// sends a reset, which can destroy the response in flight. Hyper has already written the
/// response and shut down the write half. This ends at EOF, an error, the byte bound, or the
/// deadline, whichever is first.
async fn linger<I>(mut io: Shared<I>, limits: &Limits)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if limits.linger_bytes == 0 || limits.linger_timeout.is_zero() {
        return;
    }
    let drain = async {
        // Hyper has shut down already after a clean finish. Doing it again is harmless.
        let _ = io.shutdown().await;
        let mut left = limits.linger_bytes;
        let mut buf = vec![0u8; 16 * 1024];
        while left > 0 {
            match io.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => left = left.saturating_sub(n as u64),
            }
        }
    };
    let _ = tokio::time::timeout(limits.linger_timeout, drain).await;
}

/// An io that two owners share. Hyper uses one clone. The linger uses the other.
struct Shared<I>(Arc<Mutex<I>>);

impl<I> Clone for Shared<I> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<I: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Shared<I> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        std::pin::Pin::new(&mut *g).poll_read(cx, buf)
    }
}

impl<I: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Shared<I> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        std::pin::Pin::new(&mut *g).poll_write(cx, data)
    }
    // Both vectored calls must pass through. Without them hyper copies every body frame into
    // its own buffer before the write.
    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        std::pin::Pin::new(&mut *g).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.is_write_vectored()
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        std::pin::Pin::new(&mut *g).poll_flush(cx)
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        std::pin::Pin::new(&mut *g).poll_shutdown(cx)
    }
}

fn health(ok: bool) -> Response {
    if ok {
        text(StatusCode::OK, "ok")
    } else {
        let mut res = http::Response::new(empty());
        *res.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        res
    }
}

#[cfg(test)]
mod tests {
    //! The whole server path, from the accepted socket to hyper, with a recorder on top that notes
    //! the address of every byte written.

    use std::io::IoSlice;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use http_body_util::{Empty, StreamBody};
    use hyper::body::Frame;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use super::*;
    use crate::send::timed;
    use crate::{BoxError, Bytes};
    use hyper_util::rt::TokioExecutor;

    /// The address and length of each run of bytes the transport took.
    type Writes = Arc<Mutex<Vec<(usize, usize)>>>;

    struct Recorder<I>(I, Writes);

    impl<I: AsyncRead + Unpin> AsyncRead for Recorder<I> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<I> Recorder<I> {
        fn note(&self, bufs: &[IoSlice<'_>], polled: &Poll<std::io::Result<usize>>) {
            let Poll::Ready(Ok(mut left)) = polled else {
                return;
            };
            let mut writes = self.1.lock().unwrap();
            for b in bufs {
                let n = b.len().min(left);
                if n > 0 {
                    writes.push((b.as_ptr() as usize, n));
                }
                left -= n;
            }
        }
    }

    impl<I: AsyncWrite + Unpin> AsyncWrite for Recorder<I> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let polled = Pin::new(&mut self.0).poll_write(cx, data);
            self.note(&[IoSlice::new(data)], &polled);
            polled
        }
        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let polled = Pin::new(&mut self.0).poll_write_vectored(cx, bufs);
            self.note(bufs, &polled);
            polled
        }
        fn is_write_vectored(&self) -> bool {
            self.0.is_write_vectored()
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    const FRAME: usize = 256 * 1024;
    const FRAMES: usize = 32;
    /// The largest DATA frame a client takes unless it asks for more. hyper's client does not.
    const H2_DATA_FRAME: usize = 16 * 1024;
    /// h2 0.4 fills its first write to 256 bytes: the 9-byte frame header, then the payload.
    const H2_COPIED_PER_DATA_FRAME: usize = 256 - 9;

    /// Download `frames` through the server and return what the transport was handed.
    async fn writes_of(frames: Arc<Vec<Bytes>>, h2: bool, declared: bool) -> Vec<(usize, usize)> {
        let router = Router::new().get("/file", move |_req| {
            let frames = frames.clone();
            async move {
                let total: usize = frames.iter().map(Bytes::len).sum();
                let parts = (0..frames.len())
                    .map(move |i| Ok::<_, BoxError>(Frame::data(frames[i].clone())));
                let body = StreamBody::new(futures_util::stream::iter(parts)).boxed();
                let mut res = http::Response::new(body);
                if declared {
                    res.headers_mut()
                        .insert(http::header::CONTENT_LENGTH, total.into());
                }
                res
            }
        });
        let server = Server::new(router);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let writes = Writes::default();
        let recorded = writes.clone();
        let serving = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let (slot, evicted) = Arc::new(Pending::new(1)).admit();
            let conn = Conn {
                peer,
                handler: server.build(),
                ready: server.ready.clone(),
                deep: None,
                limits: server.limits,
                slot,
                trusted: server.trusted.clone(),
                paths: Arc::new(server.paths.clone()),
                own_headers: server.own_headers.clone(),
            };
            let io = Recorder(send_io(stream, conn.limits.send), recorded);
            serve_conn(io, conn, evicted).await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = http::Request::get("http://t/file")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let body = if h2 {
            let (mut send, c) = hyper::client::conn::http2::handshake(
                hyper_util::rt::TokioExecutor::new(),
                TokioIo::new(tcp),
            )
            .await
            .unwrap();
            tokio::spawn(c);
            let res = send.send_request(req).await.unwrap();
            res.into_body().collect().await.unwrap()
        } else {
            let (mut send, c) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
                .await
                .unwrap();
            tokio::spawn(c);
            let res = send.send_request(req).await.unwrap();
            res.into_body().collect().await.unwrap()
        };
        assert_eq!(body.to_bytes().len(), FRAME * FRAMES);
        serving.abort();
        let writes = writes.lock().unwrap();
        writes.clone()
    }

    #[tokio::test]
    async fn a_streamed_bodys_frames_reach_the_socket_without_a_copy() {
        for (name, h2, declared) in [
            ("HTTP/1.1 with a length", false, true),
            ("HTTP/1.1 chunked", false, false),
            ("HTTP/2", true, false),
        ] {
            let frames: Arc<Vec<Bytes>> = Arc::new(
                (0..FRAMES)
                    .map(|i| Bytes::from(vec![i as u8; FRAME]))
                    .collect(),
            );
            let writes = writes_of(frames.clone(), h2, declared).await;
            // The frames are still alive here, so no other buffer can sit at their addresses.
            let from_frames: usize = writes
                .iter()
                .filter(|&&(at, len)| {
                    frames.iter().any(|f| {
                        let start = f.as_ptr() as usize;
                        at >= start && at + len <= start + f.len()
                    })
                })
                .map(|&(_, len)| len)
                .sum();
            // h2 copies the first bytes of each DATA frame beside the frame header, so one write
            // carries both. It copies no more than that, and allocates nothing for it.
            // Flow control may split a DATA frame, so one more is allowed for each body frame.
            let copied = if h2 {
                (FRAME * FRAMES / H2_DATA_FRAME + FRAMES) * H2_COPIED_PER_DATA_FRAME
            } else {
                0
            };
            assert!(
                from_frames >= FRAME * FRAMES - copied && from_frames <= FRAME * FRAMES,
                "{name}: {from_frames} of {} body bytes written from the frames' own memory",
                FRAME * FRAMES
            );
        }
    }

    const MIB: usize = 1024 * 1024;

    /// A server at its default settings on an in-memory connection. Returns the client's end.
    /// Both timeouts run on tokio's clock, which a paused test moves.
    async fn at_the_defaults(
        file: usize,
        held: Arc<tokio::sync::Semaphore>,
    ) -> tokio::io::DuplexStream {
        let router = Router::new().get("/file", move |_req| {
            let held = held.clone();
            async move {
                let slot = held.try_acquire_owned().unwrap();
                let frame = Bytes::from(vec![b'x'; 64 * 1024]);
                let parts = (0..file / frame.len()).map(move |_| {
                    // The body owns the slot, so dropping the body frees it.
                    let _held = &slot;
                    Ok::<_, BoxError>(Frame::data(frame.clone()))
                });
                http::Response::new(StreamBody::new(futures_util::stream::iter(parts)).boxed())
            }
        });
        let server = Server::new(router);
        let (client, accepted) = tokio::io::duplex(64 * 1024);
        let (slot, evicted) = Arc::new(Pending::new(1)).admit();
        let conn = Conn {
            peer: "127.0.0.1:1".parse().unwrap(),
            handler: server.build(),
            ready: server.ready.clone(),
            deep: None,
            limits: server.limits,
            slot,
            trusted: server.trusted.clone(),
            paths: Arc::new(server.paths.clone()),
            own_headers: server.own_headers.clone(),
        };
        let io = timed(accepted, conn.limits.send);
        tokio::spawn(serve_conn(io, conn, evicted));
        client
    }

    const WINDOW: usize = 6 * MIB;

    /// The client grants room as seldom as a browser does: only once it has read half of its
    /// 6 MiB window, which takes 123 seconds at 25 KiB each second. 100 MiB takes 68 minutes,
    /// on a simulated clock.
    #[tokio::test(start_paused = true)]
    async fn at_the_defaults_a_25_kib_per_second_h2_client_finishes_a_100_mib_download() {
        const RATE: f64 = 25.0 * 1024.0;
        let held = Arc::new(tokio::sync::Semaphore::new(1));
        let io = at_the_defaults(100 * MIB, held).await;
        let (send, connection) = h2::client::Builder::new()
            .initial_window_size(WINDOW as u32)
            .initial_connection_window_size(WINDOW as u32)
            .handshake::<_, Bytes>(io)
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::get("http://t/file").body(()).unwrap();
        let mut send = send.ready().await.unwrap();
        let (response, _) = send.send_request(request, true).unwrap();
        let started = tokio::time::Instant::now();
        let mut body = response.await.unwrap().into_body();
        let (mut total, mut read, mut grants) = (0, 0, 0);
        while let Some(data) = body.data().await {
            let n = data
                .expect("a client that keeps reading is not cut off")
                .len();
            total += n;
            read += n;
            tokio::time::sleep(Duration::from_secs_f64(n as f64 / RATE)).await;
            if read >= WINDOW / 2 {
                body.flow_control().release_capacity(read).unwrap();
                read = 0;
                grants += 1;
            }
        }
        assert_eq!(total, 100 * MIB);
        assert_eq!(grants, 33, "one grant for each 3 MiB");
        assert!(started.elapsed() >= Duration::from_secs(4096));
    }

    #[tokio::test(start_paused = true)]
    async fn at_the_defaults_a_stalled_h2_stream_is_cut_off_after_the_h2_send_timeout() {
        let held = Arc::new(tokio::sync::Semaphore::new(1));
        let io = at_the_defaults(100 * MIB, held.clone()).await;
        let (mut send, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(WINDOW as u32)
            .initial_connection_window_size(WINDOW as u32)
            .handshake(TokioIo::new(io))
            .await
            .unwrap();
        tokio::spawn(connection);
        let request = http::Request::get("http://t/file")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let started = tokio::time::Instant::now();
        let _stalled = send.send_request(request).await.unwrap();
        let _freed = held.acquire().await.unwrap();
        let took = started.elapsed();
        assert!(
            took >= crate::DEFAULT_H2_SEND_TIMEOUT
                && took < crate::DEFAULT_H2_SEND_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
    }
}
