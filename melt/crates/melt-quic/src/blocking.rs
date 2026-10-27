//! Blocking client and server wrappers over [`crate::Client`] and [`crate::Server`].
//!
//! Blocking crates (`melt-worker`, `melt-queue`) keep their own thread pools and call into
//! mutual-TLS QUIC through these wrappers without pulling an async runtime into their APIs.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use crate::{
    Client, Connection, Error, Identity, Peer, RequestHead, Result, Server, ServerConnection,
    TraceContext, Trust, DEFAULT_MAX_BODY,
};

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
        let rt = tokio::runtime::Builder::new_current_thread()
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
        let (conn, reconnected) = {
            let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
            match guard.as_ref() {
                Some(c) if !c.is_closed() => (c.clone(), false),
                _ => {
                    *guard = None;
                    let fresh = self
                        .rt
                        .block_on(self.client.connect(self.addr, &self.server_name))?;
                    *guard = Some(fresh.clone());
                    (fresh, true)
                }
            }
        };
        match self.rt.block_on(conn.call(op, trace, body)) {
            Ok(reply) => Ok(BlockingReply {
                status: reply.status,
                body: reply.body,
                reconnected,
            }),
            Err(err) => {
                let mut guard = self.conn.lock().unwrap_or_else(|p| p.into_inner());
                if guard.as_ref().is_some_and(|c| c.is_closed()) || !reconnected {
                    *guard = None;
                }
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
        let handler = Arc::new(handler);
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
                            tokio::spawn(async move {
                                while let Ok(Some(mut call)) = conn.accept_call().await {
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

impl Drop for BlockingServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
