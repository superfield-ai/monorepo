use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::QuicClientConfig;
use quinn::{RecvStream, SendStream};

use crate::frame::{read_limited, read_response_head, write_request_head};
use crate::identity::provider;
use crate::{Error, Identity, RequestHead, Result, TraceContext, Trust, ALPN, DEFAULT_MAX_BODY};

pub struct Client {
    endpoint: quinn::Endpoint,
}

impl Client {
    /// A client that presents `identity` and trusts only `trust`.
    pub fn new(identity: &Identity, trust: &Trust) -> Result<Client> {
        let (chain, key) = identity.clone_parts();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| Error::Config(e.to_string()))?
            .with_root_certificates(trust.roots.clone())
            .with_client_auth_cert(chain, key)
            .map_err(|e| Error::Config(e.to_string()))?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let quic =
            QuicClientConfig::try_from(Arc::new(tls)).map_err(|e| Error::Config(e.to_string()))?;
        let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(10)));
        transport.max_idle_timeout(Some(
            Duration::from_secs(30).try_into().expect("idle timeout"),
        ));
        cfg.transport_config(Arc::new(transport));
        let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().expect("socket address"))
            .map_err(|e| Error::Config(e.to_string()))?;
        endpoint.set_default_client_config(cfg);
        Ok(Client { endpoint })
    }

    /// Connect and verify the server certificate against `server_name`.
    pub async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Connection> {
        let conn = self
            .endpoint
            .connect(addr, server_name)
            .map_err(|e| Error::Connect(e.to_string()))?
            .await
            .map_err(|e| Error::Connect(e.to_string()))?;
        Ok(Connection { conn })
    }
}

#[derive(Clone)]
pub struct Connection {
    conn: quinn::Connection,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Connection {
    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    pub fn close(&self, reason: &str) {
        self.conn.close(0u32.into(), reason.as_bytes());
    }

    /// One request and one response, both held in memory (up to `DEFAULT_MAX_BODY`).
    pub async fn call(&self, op: &str, trace: &TraceContext, body: &[u8]) -> Result<Reply> {
        let mut out = self.start(op, trace).await?;
        out.send
            .write_all(body)
            .await
            .map_err(|e| Error::Closed(e.to_string()))?;
        out.finish_request()?;
        let status = out.status().await?;
        let body = read_limited(&mut out.recv, DEFAULT_MAX_BODY).await?;
        Ok(Reply { status, body })
    }

    /// Open a call for a streamed request or response. The header frame is already sent.
    pub async fn start(&self, op: &str, trace: &TraceContext) -> Result<OutCall> {
        let (mut send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|e| Error::Closed(e.to_string()))?;
        let head = RequestHead {
            trace: trace.child(),
            op: op.to_string(),
        };
        write_request_head(&mut send, &head).await?;
        Ok(OutCall { send, recv })
    }
}

pub struct OutCall {
    send: SendStream,
    recv: RecvStream,
}

impl OutCall {
    /// Stream the request body into this writer.
    pub fn request(&mut self) -> &mut SendStream {
        &mut self.send
    }

    /// Separate the two directions, so one task can write the request while another reads the reply.
    /// Read the status frame from the receiver with `read_status`.
    pub fn into_streams(self) -> (SendStream, RecvStream) {
        (self.send, self.recv)
    }

    /// Mark the end of the request body.
    pub fn finish_request(&mut self) -> Result<()> {
        self.send.finish().map_err(|e| Error::Closed(e.to_string()))
    }

    /// Wait for the response status frame.
    pub async fn status(&mut self) -> Result<u16> {
        read_response_head(&mut self.recv).await
    }

    /// The response body as a stream, after `status` has returned.
    pub fn response(&mut self) -> &mut RecvStream {
        &mut self.recv
    }
}

/// Read the response status frame from the receiving half of `OutCall::into_streams`.
pub async fn read_status(recv: &mut RecvStream) -> Result<u16> {
    read_response_head(recv).await
}
