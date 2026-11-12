//! Blocking client and server wrappers over [`crate::Client`] and [`crate::Server`].
//!
//! Blocking crates (`melt-worker`, `melt-queue`) keep their own thread pools and call into
//! mutual-TLS QUIC through these wrappers without pulling an async runtime into their APIs.
//!
//! An operation the server names as streamed skips the buffered path: its handler gets a [`BodyStream`] and reads
//! the request body in chunks of at most [`STREAM_CHUNK`] bytes, so the server never holds the whole body.
//!
//! An operation the server names as reply-streamed is the other direction: its request is small and buffered, and
//! its handler writes the response through a [`ReplyStream`] in chunks. A blocking client reads it with
//! [`BlockingClient::call_reading`], chunk by chunk, so neither side holds the whole response. A handler that
//! abandons a started response resets the stream, and the client's next read fails.

use std::io::Read;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quinn::RecvStream;

use crate::frame::read_limited;
use crate::server::{Responder, ResponseWriter};
use crate::{
    read_status, Client, Connection, Error, Identity, Peer, RequestHead, Result, Server,
    ServerConnection, TraceContext, Trust, DEFAULT_MAX_BODY, STREAM_CHUNK,
};

/// Stream reset code for a streamed request body the server refused or the client abandoned.
pub const RESET_REFUSED: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingReply {
    pub status: u16,
    pub body: Vec<u8>,
    /// True when this call opened a fresh QUIC connection (on first use or after a disconnect).
    pub reconnected: bool,
}

/// A blocking mutual-TLS QUIC client that caches a connection and reconnects when it closes.
pub struct BlockingClient {
    rt: tokio::runtime::Runtime,
    client: Client,
    addr: SocketAddr,
    server_name: String,
    conn: Mutex<Option<Connection>>,
}

impl BlockingClient {
    pub fn new(
        addr: SocketAddr,
        server_name: impl Into<String>,
        identity: &Identity,
        trust: &Trust,
    ) -> Result<BlockingClient> {
        // One runtime thread drives the QUIC connection between calls and between the chunks of a streamed body,
        // so bytes already written keep moving while the caller reads the next chunk from a slow source.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| Error::Config(format!("runtime: {e}")))?;
        let client = {
            let _guard = rt.enter();
            Client::new(identity, trust)?
        };
        Ok(BlockingClient {
            rt,
            client,
            addr,
            server_name: server_name.into(),
            conn: Mutex::new(None),
        })
    }

    pub fn server_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Close and drop the cached QUIC connection, forcing the next call to reconnect.
    pub fn disconnect(&self) {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(conn) = guard.take() {
            conn.close("client-disconnect");
        }
    }

    /// Perform one request/response call. If no connection is open (or the cached one is closed),
    /// connects first and sets `reconnected = true` on the reply. If an already-open connection
    /// fails during the call, drops it and returns the error so a wake caller sees the disconnect.
    pub fn call(&self, op: &str, trace: &TraceContext, body: &[u8]) -> Result<BlockingReply> {
        let (conn, reconnected) = self.connection()?;
        match self.rt.block_on(conn.call(op, trace, body)) {
            Ok(reply) => Ok(BlockingReply {
                status: reply.status,
                body: reply.body,
                reconnected,
            }),
            Err(err) => {
                self.forget_after_error(reconnected);
                Err(err)
            }
        }
    }

    /// The cached connection, or a fresh one (`true`) when none is open.
    fn connection(&self) -> Result<(Connection, bool)> {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(c) if !c.is_closed() => Ok((c.clone(), false)),
            _ => {
                *guard = None;
                let fresh = self
                    .rt
                    .block_on(self.client.connect(self.addr, &self.server_name))?;
                *guard = Some(fresh.clone());
                Ok((fresh, true))
            }
        }
    }

    fn forget_after_error(&self, reconnected: bool) {
        let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if guard.as_ref().is_some_and(|c| c.is_closed()) || !reconnected {
            *guard = None;
        }
    }

    /// One call whose request body is `head` followed by everything `body` yields, sent in chunks of at most
    /// [`STREAM_CHUNK`] bytes. The body is never held whole. Each chunk is written under its own short
    /// `block_on`, so other calls on the same connection keep running while `body` is read.
    ///
    /// The server may refuse before it has read the body. Its reply is still read and returned, even though the
    /// rest of the body was not sent. A failed read of `body` resets the stream and returns the error, so the
    /// server sees an incomplete body and stores nothing. Never resent: the caller decides whether to retry.
    pub fn call_streaming(
        &self,
        op: &str,
        trace: &TraceContext,
        head: &[u8],
        body: &mut dyn Read,
    ) -> Result<BlockingReply> {
        let (conn, reconnected) = self.connection()?;
        let result = self.stream_on(&conn, op, trace, head, body);
        match result {
            Ok((status, body)) => Ok(BlockingReply {
                status,
                body,
                reconnected,
            }),
            Err(err) => {
                self.forget_after_error(reconnected);
                Err(err)
            }
        }
    }

    fn stream_on(
        &self,
        conn: &Connection,
        op: &str,
        trace: &TraceContext,
        head: &[u8],
        body: &mut dyn Read,
    ) -> Result<(u16, Vec<u8>)> {
        let (mut send, mut recv) = self.rt.block_on(conn.start(op, trace))?.into_streams();
        // A write fails once the server stops reading. Its reply then says why, so it is read below.
        let mut refused = self.rt.block_on(send.write_all(head)).is_err();
        let mut buf = vec![0u8; STREAM_CHUNK];
        while !refused {
            let n = match body.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = send.reset(RESET_REFUSED.into());
                    let _ = recv.stop(RESET_REFUSED.into());
                    return Err(Error::Closed(format!("request body: {e}")));
                }
            };
            if n == 0 {
                break;
            }
            refused = self.rt.block_on(send.write_all(&buf[..n])).is_err();
        }
        if !refused {
            send.finish().map_err(|e| Error::Closed(e.to_string()))?;
        }
        self.rt.block_on(async {
            let status = read_status(&mut recv).await?;
            let reply = read_limited(&mut recv, DEFAULT_MAX_BODY).await?;
            Ok((status, reply))
        })
    }

    /// One call with a small buffered request and a response read in chunks: the status is read here, the body
    /// through the returned [`ReplyReader`]. Never resent. The response is never held whole.
    pub fn call_reading(
        &self,
        op: &str,
        trace: &TraceContext,
        body: &[u8],
    ) -> Result<ReplyReader<'_>> {
        let (conn, reconnected) = self.connection()?;
        let opened = self.rt.block_on(async {
            let (mut send, mut recv) = conn.start(op, trace).await?.into_streams();
            send.write_all(body)
                .await
                .map_err(|e| Error::Closed(e.to_string()))?;
            send.finish().map_err(|e| Error::Closed(e.to_string()))?;
            let status = read_status(&mut recv).await?;
            Ok::<_, Error>((status, recv))
        });
        match opened {
            Ok((status, recv)) => Ok(ReplyReader {
                client: self,
                recv,
                status,
                reconnected,
                ended: false,
            }),
            Err(err) => {
                self.forget_after_error(reconnected);
                Err(err)
            }
        }
    }

    /// Perform one request/response call, retrying once with a fresh connection if a cached
    /// idle connection was closed by the peer between calls.
    pub fn call_retrying(
        &self,
        op: &str,
        trace: &TraceContext,
        body: &[u8],
    ) -> Result<BlockingReply> {
        let had_cached = self
            .conn
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|c| !c.is_closed());
        match self.call(op, trace, body) {
            Ok(reply) => Ok(reply),
            Err(_) if had_cached => self.call(op, trace, body),
            Err(err) => Err(err),
        }
    }
}

/// The request body of a streamed call, read from a blocking thread in chunks of at most [`STREAM_CHUNK`] bytes.
pub struct BodyStream {
    recv: RecvStream,
    rt: tokio::runtime::Handle,
    ended: bool,
}

impl BodyStream {
    /// Read the next piece of the body into `buf`, at most [`STREAM_CHUNK`] bytes. `Ok(0)` is the end of the body.
    /// An error means the client reset the stream or the connection was lost: the body is incomplete.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.ended {
            return Ok(0);
        }
        let len = buf.len().min(STREAM_CHUNK);
        match self.rt.block_on(self.recv.read(&mut buf[..len])) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => {
                self.ended = true;
                Ok(0)
            }
            Err(e) => {
                self.ended = true;
                Err(Error::Closed(e.to_string()))
            }
        }
    }

    /// Fill `buf` exactly, for a fixed-size frame at the start of the body.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut at = 0;
        while at < buf.len() {
            let n = self.read_chunk(&mut buf[at..])?;
            if n == 0 {
                return Err(Error::Protocol("streamed body ended early"));
            }
            at += n;
        }
        Ok(())
    }

    /// True once the end of the body was read.
    pub fn is_ended(&self) -> bool {
        self.ended
    }

    /// Refuse the rest of the body. The client's next write fails and it reads the reply instead.
    pub fn stop(&mut self) {
        if !self.ended {
            let _ = self.recv.stop(RESET_REFUSED.into());
            self.ended = true;
        }
    }
}

/// The response of a [`BlockingClient::call_reading`] call, read in chunks of at most [`STREAM_CHUNK`] bytes.
/// Dropping it before the end refuses the rest (`STOP_SENDING`).
pub struct ReplyReader<'a> {
    client: &'a BlockingClient,
    recv: RecvStream,
    status: u16,
    reconnected: bool,
    ended: bool,
}

impl ReplyReader<'_> {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// True when this call opened a fresh QUIC connection.
    pub fn reconnected(&self) -> bool {
        self.reconnected
    }

    /// Read the next piece of the response body, at most [`STREAM_CHUNK`] bytes. `Ok(0)` is the end. An error means
    /// the server reset the stream or the connection was lost: the body is incomplete.
    pub fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.ended {
            return Ok(0);
        }
        let len = buf.len().min(STREAM_CHUNK);
        match self.client.rt.block_on(self.recv.read(&mut buf[..len])) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => {
                self.ended = true;
                Ok(0)
            }
            Err(e) => {
                self.ended = true;
                Err(Error::Closed(e.to_string()))
            }
        }
    }

    /// Fill `buf` exactly, for a fixed-size frame at the start of the body.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut at = 0;
        while at < buf.len() {
            let n = self.read_chunk(&mut buf[at..])?;
            if n == 0 {
                return Err(Error::Protocol("streamed reply ended early"));
            }
            at += n;
        }
        Ok(())
    }

    /// The rest of the body, refusing more than `max` bytes. For a small reply such as a refusal.
    pub fn read_to_limit(mut self, max: usize) -> Result<Vec<u8>> {
        let client = self.client;
        let body = client.rt.block_on(read_limited(&mut self.recv, max));
        self.ended = true;
        body
    }
}

impl Read for ReplyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_chunk(buf).map_err(std::io::Error::other)
    }
}

impl Drop for ReplyReader<'_> {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.recv.stop(RESET_REFUSED.into());
        }
    }
}

/// The response of a reply-streamed call, written from a blocking thread. Either [`ReplyStream::respond`] once,
/// or [`ReplyStream::start`], any number of [`ReplyStream::write`] and one [`ReplyStream::finish`]. A response
/// dropped before it ended, or ended with [`ReplyStream::reset`], resets the stream, so the client never takes
/// part of a body as the whole.
pub struct ReplyStream {
    rt: tokio::runtime::Handle,
    state: ReplyState,
}

enum ReplyState {
    Unsent(Responder),
    Started(ResponseWriter),
    Ended,
}

impl ReplyStream {
    /// Send a whole small response, such as a refusal. Only before [`ReplyStream::start`].
    pub fn respond(&mut self, status: u16, body: &[u8]) -> Result<()> {
        match std::mem::replace(&mut self.state, ReplyState::Ended) {
            ReplyState::Unsent(r) => self.rt.block_on(r.respond(status, body)),
            other => {
                self.state = other;
                Err(Error::Protocol("reply already started"))
            }
        }
    }

    /// Send the status frame. The body follows with [`ReplyStream::write`].
    pub fn start(&mut self, status: u16) -> Result<()> {
        match std::mem::replace(&mut self.state, ReplyState::Ended) {
            ReplyState::Unsent(r) => {
                self.state = ReplyState::Started(self.rt.block_on(r.start(status))?);
                Ok(())
            }
            other => {
                self.state = other;
                Err(Error::Protocol("reply already started"))
            }
        }
    }

    /// Append one piece of the body. An error means the client is gone: the response is abandoned.
    pub fn write(&mut self, chunk: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let ReplyState::Started(w) = &mut self.state else {
            return Err(Error::Protocol("reply not started"));
        };
        let written = self.rt.block_on(w.write_all(chunk));
        if let Err(e) = written {
            self.reset();
            return Err(Error::Closed(e.to_string()));
        }
        Ok(())
    }

    /// End the body and wait until the client has received it.
    pub fn finish(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.state, ReplyState::Ended) {
            ReplyState::Started(w) => self.rt.block_on(w.finish()),
            other => {
                self.state = other;
                Err(Error::Protocol("reply not started"))
            }
        }
    }

    /// Abandon the response. The client sees a reset stream, never a complete body.
    pub fn reset(&mut self) {
        match std::mem::replace(&mut self.state, ReplyState::Ended) {
            ReplyState::Unsent(r) => r.reset(RESET_REFUSED),
            ReplyState::Started(w) => w.reset(RESET_REFUSED),
            ReplyState::Ended => {}
        }
    }

    /// True once the status frame of a streamed body was sent.
    pub fn is_started(&self) -> bool {
        matches!(self.state, ReplyState::Started(_))
    }
}

impl Drop for ReplyStream {
    fn drop(&mut self) {
        self.reset();
    }
}

type BufferedHandler = dyn Fn(Peer, RequestHead, Vec<u8>) -> (u16, Vec<u8>) + Send + Sync;
type StreamedHandler = dyn Fn(Peer, RequestHead, &mut BodyStream) -> (u16, Vec<u8>) + Send + Sync;
type ReplyStreamedHandler = dyn Fn(Peer, RequestHead, Vec<u8>, &mut ReplyStream) + Send + Sync;
type StreamedOps = dyn Fn(&str) -> bool + Send + Sync;
type AdmitCheck =
    dyn Fn(&Peer, &RequestHead) -> std::result::Result<(), (u16, Vec<u8>)> + Send + Sync;

/// How long a refused call's reply may take to reach the peer before the server drops the stream anyway.
const REFUSAL_DEADLINE: Duration = Duration::from_secs(10);

/// Which handler serves which operation on a [`BlockingServer`]. Every operation not named as streamed in one
/// direction keeps the buffered path and its [`DEFAULT_MAX_BODY`] cap.
pub struct Routes {
    buffered: Arc<BufferedHandler>,
    streamed_ops: Arc<StreamedOps>,
    streamed: Arc<StreamedHandler>,
    reply_ops: Arc<StreamedOps>,
    reply: Arc<ReplyStreamedHandler>,
    admit: Arc<AdmitCheck>,
}

impl Routes {
    pub fn new<H>(handler: H) -> Routes
    where
        H: Fn(Peer, RequestHead, Vec<u8>) -> (u16, Vec<u8>) + Send + Sync + 'static,
    {
        Routes {
            buffered: Arc::new(handler),
            streamed_ops: Arc::new(|_: &str| false),
            streamed: Arc::new(|_: Peer, _: RequestHead, _: &mut BodyStream| (404, Vec::new())),
            reply_ops: Arc::new(|_: &str| false),
            reply: Arc::new(|_: Peer, _: RequestHead, _: Vec<u8>, _: &mut ReplyStream| {}),
            admit: Arc::new(|_: &Peer, _: &RequestHead| Ok(())),
        }
    }

    /// Check every call's peer before any of its body is read. `check` sees the proven peer and the request head.
    /// A call it refuses gets the returned status and body as its reply, its body is never read, and no handler
    /// runs. The check runs on each call, so a peer removed from the allowed set is refused from its next call on,
    /// even on a connection it already holds. Without this, every peer that passes mutual TLS is admitted.
    pub fn admit<A>(mut self, check: A) -> Routes
    where
        A: Fn(&Peer, &RequestHead) -> std::result::Result<(), (u16, Vec<u8>)>
            + Send
            + Sync
            + 'static,
    {
        self.admit = Arc::new(check);
        self
    }

    /// Operations for which `ops` is true go to `handler` with their request body unread.
    pub fn streamed_request<P, S>(mut self, ops: P, handler: S) -> Routes
    where
        P: Fn(&str) -> bool + Send + Sync + 'static,
        S: Fn(Peer, RequestHead, &mut BodyStream) -> (u16, Vec<u8>) + Send + Sync + 'static,
    {
        self.streamed_ops = Arc::new(ops);
        self.streamed = Arc::new(handler);
        self
    }

    /// Operations for which `ops` is true go to `handler` with their buffered request and a [`ReplyStream`].
    pub fn streamed_reply<P, R>(mut self, ops: P, handler: R) -> Routes
    where
        P: Fn(&str) -> bool + Send + Sync + 'static,
        R: Fn(Peer, RequestHead, Vec<u8>, &mut ReplyStream) + Send + Sync + 'static,
    {
        self.reply_ops = Arc::new(ops);
        self.reply = Arc::new(handler);
        self
    }
}

/// A blocking mutual-TLS QUIC server that dispatches each stream call onto a blocking worker thread.
pub struct BlockingServer {
    local_addr: SocketAddr,
    connections: Arc<Mutex<Vec<ServerConnection>>>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BlockingServer {
    pub fn bind<H>(
        addr: SocketAddr,
        identity: &Identity,
        trust: &Trust,
        handler: H,
    ) -> Result<BlockingServer>
    where
        H: Fn(Peer, RequestHead, Vec<u8>) -> (u16, Vec<u8>) + Send + Sync + 'static,
    {
        BlockingServer::bind_streaming(
            addr,
            identity,
            trust,
            handler,
            |_: &str| false,
            |_: Peer, _: RequestHead, _: &mut BodyStream| (404, Vec::new()),
        )
    }

    /// Like [`BlockingServer::bind`], but an operation for which `streamed` is true goes to `stream_handler`
    /// with its body unread. Every other operation keeps the buffered path and its [`DEFAULT_MAX_BODY`] cap.
    /// A body the stream handler did not read to the end is refused (`STOP_SENDING`) before the reply is sent.
    pub fn bind_streaming<H, P, S>(
        addr: SocketAddr,
        identity: &Identity,
        trust: &Trust,
        handler: H,
        streamed: P,
        stream_handler: S,
    ) -> Result<BlockingServer>
    where
        H: Fn(Peer, RequestHead, Vec<u8>) -> (u16, Vec<u8>) + Send + Sync + 'static,
        P: Fn(&str) -> bool + Send + Sync + 'static,
        S: Fn(Peer, RequestHead, &mut BodyStream) -> (u16, Vec<u8>) + Send + Sync + 'static,
    {
        BlockingServer::bind_routes(
            addr,
            identity,
            trust,
            Routes::new(handler).streamed_request(streamed, stream_handler),
        )
    }

    /// Bind with every route in `routes`: buffered, streamed request and streamed reply.
    pub fn bind_routes(
        addr: SocketAddr,
        identity: &Identity,
        trust: &Trust,
        routes: Routes,
    ) -> Result<BlockingServer> {
        let Routes {
            buffered: handler,
            streamed_ops: streamed,
            streamed: stream_handler,
            reply_ops,
            reply: reply_handler,
            admit,
        } = routes;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| Error::Config(format!("runtime: {e}")))?;
        let server = {
            let _guard = rt.enter();
            Server::bind(addr, identity, trust)?
        };
        let local_addr = server.local_addr();
        let connections: Arc<Mutex<Vec<ServerConnection>>> = Arc::new(Mutex::new(Vec::new()));
        let conns_for_loop = Arc::clone(&connections);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let thread = std::thread::spawn(move || {
            rt.block_on(async move {
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        accepted = server.accept() => {
                            let Some(conn) = accepted else { break };
                            {
                                let mut list = conns_for_loop.lock().unwrap_or_else(|p| p.into_inner());
                                list.retain(|c| !c.is_closed());
                                list.push(conn.clone());
                            }
                            let handler = Arc::clone(&handler);
                            let streamed = Arc::clone(&streamed);
                            let stream_handler = Arc::clone(&stream_handler);
                            let reply_ops = Arc::clone(&reply_ops);
                            let reply_handler = Arc::clone(&reply_handler);
                            let admit = Arc::clone(&admit);
                            tokio::spawn(async move {
                                while let Ok(Some(mut call)) = conn.accept_call().await {
                                    // Only the request head has been read. A refused peer's body never is.
                                    if let Err((status, body)) = admit(&call.peer, &call.head) {
                                        let stop_first = streamed(&call.head.op);
                                        tokio::spawn(refuse(call, status, body, stop_first));
                                        continue;
                                    }
                                    if reply_ops(&call.head.op) {
                                        tokio::spawn(serve_reply_streamed(call, Arc::clone(&reply_handler)));
                                        continue;
                                    }
                                    if streamed(&call.head.op) {
                                        tokio::spawn(serve_streamed(call, Arc::clone(&stream_handler)));
                                        continue;
                                    }
                                    let handler = Arc::clone(&handler);
                                    tokio::spawn(async move {
                                        let Ok(body) = call.read_body(DEFAULT_MAX_BODY).await else {
                                            return;
                                        };
                                        let peer = call.peer.clone();
                                        let head = call.head.clone();
                                        let Ok((status, resp)) = tokio::task::spawn_blocking(move || {
                                            handler(peer, head, body)
                                        }).await else {
                                            return;
                                        };
                                        let _ = call.respond(status, &resp).await;
                                    });
                                }
                            });
                        }
                    }
                }
                let list = conns_for_loop
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .drain(..)
                    .collect::<Vec<_>>();
                for conn in list {
                    conn.close("shutdown");
                }
            });
        });

        Ok(BlockingServer {
            local_addr,
            connections,
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Close all active QUIC connections from the peer with `fingerprint`.
    pub fn close_peer_connections(&self, fingerprint: &str) -> usize {
        let mut list = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|c| !c.is_closed());
        let mut closed = 0;
        for conn in list.iter() {
            if conn.peer().fingerprint == fingerprint {
                conn.close("peer-reset");
                closed += 1;
            }
        }
        list.retain(|c| !c.is_closed());
        closed
    }

    /// Close all active QUIC connections on this server without stopping the listener.
    pub fn close_all_connections(&self) -> usize {
        let mut list = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|c| !c.is_closed());
        let count = list.len();
        for conn in list.drain(..) {
            conn.close("server-reset");
        }
        count
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.close_all_connections();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answer a call the admit check refused, without reading its body. A streamed-request client expects the server
/// to stop reading and still reads the reply, so its body is stopped first. A buffered client reads the reply only
/// after it has sent its whole body, so the reply goes first and the body is stopped once the reply has arrived or
/// [`REFUSAL_DEADLINE`] has passed. Either way the unread body is discarded, never held.
async fn refuse(call: crate::Call, status: u16, body: Vec<u8>, stop_first: bool) {
    let (mut recv, responder) = call.split();
    if stop_first {
        let _ = recv.stop(RESET_REFUSED.into());
    }
    let _ = tokio::time::timeout(REFUSAL_DEADLINE, responder.respond(status, &body)).await;
    let _ = recv.stop(RESET_REFUSED.into());
}

/// Run one streamed call on a blocking thread and send its reply.
async fn serve_streamed(call: crate::Call, handler: Arc<StreamedHandler>) {
    let peer = call.peer.clone();
    let head = call.head.clone();
    let (recv, responder) = call.split();
    let rt = tokio::runtime::Handle::current();
    let Ok((status, resp)) = tokio::task::spawn_blocking(move || {
        let mut body = BodyStream {
            recv,
            rt,
            ended: false,
        };
        let reply = handler(peer, head, &mut body);
        body.stop();
        reply
    })
    .await
    else {
        return;
    };
    let _ = responder.respond(status, &resp).await;
}

/// Read one reply-streamed call's small request, then run its handler on a blocking thread. A response the handler
/// did not end is reset when its [`ReplyStream`] drops.
async fn serve_reply_streamed(mut call: crate::Call, handler: Arc<ReplyStreamedHandler>) {
    let Ok(body) = call.read_body(DEFAULT_MAX_BODY).await else {
        return;
    };
    let peer = call.peer.clone();
    let head = call.head.clone();
    let (_recv, responder) = call.split();
    let rt = tokio::runtime::Handle::current();
    let _ = tokio::task::spawn_blocking(move || {
        let mut reply = ReplyStream {
            rt,
            state: ReplyState::Unsent(responder),
        };
        handler(peer, head, body, &mut reply);
    })
    .await;
}

impl Drop for BlockingServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
