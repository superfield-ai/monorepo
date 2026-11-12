use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::QuicServerConfig;
use quinn::{RecvStream, SendStream};
use rustls::server::WebPkiClientVerifier;
use tokio::io::AsyncWriteExt;

use crate::frame::{read_limited, read_request_head, write_response_head};
use crate::identity::provider;
use crate::{Error, Identity, Peer, RequestHead, Result, Trust, ALPN};

/// Reset code sent when a stream breaks the frame layout, for example a missing trace context.
const RESET_PROTOCOL: u32 = 1;

/// The longest a peer may take to finish the QUIC and mutual TLS handshake. A handshake still open at this
/// deadline is dropped, which closes it. Handshakes run concurrently, so a stalled one delays no other.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most streams a peer may hold open on one connection at once.
pub const MAX_STREAMS: u32 = 128;

/// The most unread request bytes the server holds for one connection, across all its streams. QUIC flow
/// control stops the peer from sending more until a handler reads them. With the request heads of at most
/// [`MAX_STREAMS`] open streams, this bounds what a peer that is not yet authorized holds in the server.
pub const CONNECTION_RECEIVE_WINDOW: u32 = 8 * 1024 * 1024;

/// Finished handshakes waiting for `accept`, beyond which a finished handshake waits for room.
const READY_QUEUE: usize = 64;

pub struct Server {
    endpoint: quinn::Endpoint,
    ready: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<ServerConnection>>,
    pump: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl Server {
    /// Listen on `addr`. Clients must present a certificate signed by `trust`.
    pub fn bind(addr: SocketAddr, identity: &Identity, trust: &Trust) -> Result<Server> {
        let (chain, key) = identity.clone_parts();
        let verifier = WebPkiClientVerifier::builder_with_provider(trust.roots.clone(), provider())
            .build()
            .map_err(|e| Error::Config(e.to_string()))?;
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| Error::Config(e.to_string()))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .map_err(|e| Error::Config(e.to_string()))?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let quic =
            QuicServerConfig::try_from(Arc::new(tls)).map_err(|e| Error::Config(e.to_string()))?;
        let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(quic));
        let mut transport = quinn::TransportConfig::default();
        transport.max_concurrent_bidi_streams(MAX_STREAMS.into());
        transport.max_concurrent_uni_streams(0u32.into());
        transport.receive_window(CONNECTION_RECEIVE_WINDOW.into());
        transport.max_idle_timeout(Some(
            Duration::from_secs(30).try_into().expect("idle timeout"),
        ));
        cfg.transport_config(Arc::new(transport));
        let endpoint =
            quinn::Endpoint::server(cfg, addr).map_err(|e| Error::Config(e.to_string()))?;
        let (tx, rx) = tokio::sync::mpsc::channel(READY_QUEUE);
        let pump = tokio::spawn(pump_handshakes(endpoint.clone(), tx));
        Ok(Server {
            endpoint,
            ready: tokio::sync::Mutex::new(rx),
            pump,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint
            .local_addr()
            .expect("bound endpoint has an address")
    }

    /// The next connection whose handshake succeeds. A peer that fails mutual TLS, or does not finish within
    /// [`HANDSHAKE_TIMEOUT`], never appears here.
    pub async fn accept(&self) -> Option<ServerConnection> {
        self.ready.lock().await.recv().await
    }
    /// Run `handler` for every call until `shutdown` completes.
    pub async fn serve<H, Fut>(self, handler: H, shutdown: impl Future<Output = ()>)
    where
        H: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        type Handler = Arc<dyn Fn(Call) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
        let handler: Handler = Arc::new(move |c| Box::pin(handler(c)));
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                conn = self.accept() => {
                    let Some(conn) = conn else { break };
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        while let Ok(Some(call)) = conn.accept_call().await {
                            let handler = handler.clone();
                            tokio::spawn(async move { handler(call).await });
                        }
                    });
                }
            }
        }
        self.endpoint.close(0u32.into(), b"shutdown");
        self.endpoint.wait_idle().await;
    }
}

/// Take every incoming connection and run its handshake in a task of its own under [`HANDSHAKE_TIMEOUT`], so a
/// peer that never finishes holds up only itself. Finished connections go to `ready`.
async fn pump_handshakes(
    endpoint: quinn::Endpoint,
    ready: tokio::sync::mpsc::Sender<ServerConnection>,
) {
    while let Some(incoming) = endpoint.accept().await {
        let ready = ready.clone();
        tokio::spawn(async move {
            // A handshake that fails or misses the deadline is dropped here, which closes it.
            let Ok(Ok(conn)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await else {
                return;
            };
            // The handshake verified the chain, so an absent identity is a bug, not a peer.
            let Some(peer) = Peer::from_connection(&conn) else {
                conn.close(RESET_PROTOCOL.into(), b"no identity");
                return;
            };
            let _ = ready.send(ServerConnection { conn, peer }).await;
        });
    }
}

#[derive(Clone)]
pub struct ServerConnection {
    conn: quinn::Connection,
    peer: Peer,
}

impl ServerConnection {
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    pub fn close(&self, reason: &str) {
        self.conn.close(0u32.into(), reason.as_bytes());
    }

    /// The next call on this connection, or `None` when the peer closed it. A stream with a bad
    /// header is reset and skipped.
    pub async fn accept_call(&self) -> Result<Option<Call>> {
        loop {
            let (send, mut recv) = match self.conn.accept_bi().await {
                Ok(s) => s,
                Err(quinn::ConnectionError::ApplicationClosed(_))
                | Err(quinn::ConnectionError::ConnectionClosed(_))
                | Err(quinn::ConnectionError::LocallyClosed) => return Ok(None),
                Err(e) => return Err(Error::Closed(e.to_string())),
            };
            match read_request_head(&mut recv).await {
                Ok(head) => {
                    return Ok(Some(Call {
                        head,
                        peer: self.peer.clone(),
                        send,
                        recv,
                    }))
                }
                Err(_) => {
                    let mut send = send;
                    let _ = send.reset(RESET_PROTOCOL.into());
                    let _ = recv.stop(RESET_PROTOCOL.into());
                }
            }
        }
    }
}

/// One request, with its response still to send.
pub struct Call {
    pub head: RequestHead,
    pub peer: Peer,
    send: SendStream,
    recv: RecvStream,
}

impl Call {
    /// The request body as a stream.
    pub fn body(&mut self) -> &mut RecvStream {
        &mut self.recv
    }

    /// The whole request body, refusing more than `max` bytes.
    pub async fn read_body(&mut self, max: usize) -> Result<Vec<u8>> {
        read_limited(&mut self.recv, max).await
    }

    /// Send a complete response and end the stream.
    pub async fn respond(self, status: u16, body: &[u8]) -> Result<()> {
        Responder { send: self.send }.respond(status, body).await
    }

    /// Send the status frame and return a writer for a streamed body.
    pub async fn start_response(self, status: u16) -> Result<ResponseWriter> {
        Responder { send: self.send }.start(status).await
    }

    /// Separate the request body from the response, so one task can read the body
    /// while another writes the response.
    pub fn split(self) -> (RecvStream, Responder) {
        (self.recv, Responder { send: self.send })
    }
}

/// The response half of a call.
pub struct Responder {
    send: SendStream,
}

impl Responder {
    pub async fn respond(self, status: u16, body: &[u8]) -> Result<()> {
        let mut w = self.start(status).await?;
        w.write_all(body)
            .await
            .map_err(|e| Error::Closed(e.to_string()))?;
        w.finish().await
    }

    pub async fn start(mut self, status: u16) -> Result<ResponseWriter> {
        write_response_head(&mut self.send, status).await?;
        Ok(ResponseWriter { send: self.send })
    }

    /// Abandon the response: the peer sees a reset stream, not a reply.
    pub fn reset(mut self, code: u32) {
        let _ = self.send.reset(code.into());
    }
}

pub struct ResponseWriter {
    send: SendStream,
}

impl tokio::io::AsyncWrite for ResponseWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }
    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

impl ResponseWriter {
    /// Abandon a started response: the peer's next read fails, so it never takes what it got as the whole body.
    pub fn reset(mut self, code: u32) {
        let _ = self.send.reset(code.into());
    }

    /// End the response and wait until the peer has received it.
    pub async fn finish(mut self) -> Result<()> {
        self.send
            .finish()
            .map_err(|e| Error::Closed(e.to_string()))?;
        self.send
            .stopped()
            .await
            .map_err(|e| Error::Closed(e.to_string()))?;
        Ok(())
    }
}
