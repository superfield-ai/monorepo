//! flowd v2 client — transport-agnostic client interface.
//!
//! This crate defines the client-side API and transport abstraction. It depends
//! only on the protocol crate and TLS primitives, carrying no plan, vendor, or
//! server-side credential dependencies.

use forge_flowd_protocol::{
    CancelResult, ExecutionSpec, GateAction, LeaseRenewal, OperationId, OperationState,
    ProtocolError, Request, Response, ServerInfo,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::ClientConfig as RustlsClientConfig;
use tokio_rustls::rustls::RootCertStore;

/// Transport-agnostic client trait.
///
/// Implementations provide the actual RPC mechanism (gRPC, HTTP/JSON, etc.)
/// while exposing the same typed surface.
#[async_trait::async_trait]
pub trait FlowdClient: Send + Sync {
    /// Get server information (protocol version, build, installation, profiles).
    async fn get_server_info(&self) -> Result<ServerInfo, ClientError>;

    /// Preview a run without starting it (validates spec, resolves grants).
    async fn preview_run(
        &self,
        spec: ExecutionSpec,
    ) -> Result<(OperationId, Vec<String>), ClientError>;

    /// Submit a run for execution.
    async fn submit_run(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
    ) -> Result<OperationId, ClientError>;

    /// Perform a gate action.
    async fn perform_gate(
        &self,
        action: GateAction,
        idempotency_key: String,
    ) -> Result<serde_json::Value, ClientError>;

    /// Get operation state.
    async fn get_operation(&self, operation_id: OperationId)
        -> Result<OperationState, ClientError>;

    /// Watch operation events (long-running stream).
    async fn watch_operation(
        &self,
        operation_id: OperationId,
        from_sequence: u64,
    ) -> Result<
        Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = Result<forge_flowd_protocol::OperationEvent, ClientError>,
                    > + Send,
            >,
        >,
        ClientError,
    >;

    /// Cancel an operation.
    async fn cancel_operation(
        &self,
        operation_id: OperationId,
    ) -> Result<CancelResult, ClientError>;

    /// Renew an operation lease.
    async fn renew_operation_lease(
        &self,
        operation_id: OperationId,
    ) -> Result<LeaseRenewal, ClientError>;

    /// Close the client and release resources.
    async fn close(&self) -> Result<(), ClientError>;
}

/// Client configuration.
#[derive(Debug, Clone)]
pub struct FlowdClientConfig {
    /// The endpoint to connect to.
    pub endpoint: forge_flowd_protocol::Endpoint,
    /// TLS client configuration (mutual auth).
    pub tls_config: RustlsClientConfig,
    /// Request timeout.
    pub request_timeout: std::time::Duration,
    /// Stream idle timeout.
    pub stream_idle_timeout: std::time::Duration,
}

impl Default for FlowdClientConfig {
    fn default() -> Self {
        // Use empty root store - the client is expected to provide proper CA certs
        // via build_mtls_config for mTLS connections
        let root_store = RootCertStore::empty();

        FlowdClientConfig {
            endpoint: forge_flowd_protocol::Endpoint::loopback("installation-42", 7443),
            tls_config: RustlsClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth(),
            request_timeout: std::time::Duration::from_secs(30),
            stream_idle_timeout: std::time::Duration::from_secs(300),
        }
    }
}

/// Client errors.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection closed")]
    ConnectionClosed,
    #[error("timeout")]
    Timeout,
    #[error("invalid response: {0}")]
    InvalidResponse(String),
}

impl From<tokio_rustls::rustls::Error> for ClientError {
    fn from(e: tokio_rustls::rustls::Error) -> Self {
        ClientError::Tls(e.to_string())
    }
}

/// Transport trait — abstracts the underlying RPC mechanism.
///
/// Both gRPC and HTTP/JSON carriers implement this trait.
pub trait Transport: Send + Sync {
    type Connection: AsyncRead + AsyncWrite + Send + Unpin + 'static;

    /// Establish a new connection.
    fn connect(
        &self,
        config: &FlowdClientConfig,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Connection, ClientError>> + Send>>;

    /// Send a request and receive a response (unary).
    fn unary(
        &self,
        conn: &mut Self::Connection,
        request: Request,
    ) -> Pin<Box<dyn Future<Output = Result<Response, ClientError>> + Send>>;

    /// Send a request and receive a stream of responses (server streaming).
    #[allow(clippy::type_complexity)]
    fn server_stream(
        &self,
        conn: &mut Self::Connection,
        request: Request,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Pin<
                            Box<
                                dyn tokio_stream::Stream<
                                        Item = Result<
                                            forge_flowd_protocol::OperationEvent,
                                            ClientError,
                                        >,
                                    > + Send,
                            >,
                        >,
                        ClientError,
                    >,
                > + Send,
        >,
    >;
}

/// Build a TLS client config for mutual authentication.
///
/// Loads client certificate and key from the session credential source,
/// and server CA from the trust source.
pub fn build_mtls_config(
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
    ca_cert_pem: &[u8],
) -> Result<RustlsClientConfig, ClientError> {
    let cert = rustls_pemfile::certs(&mut std::io::Cursor::new(client_cert_pem))?
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key = rustls_pemfile::pkcs8_private_keys(&mut std::io::Cursor::new(client_key_pem))?
        .into_iter()
        .next()
        .ok_or_else(|| ClientError::Tls("no private key found".to_string()))?;
    let key = PrivateKeyDer::Pkcs8(key.into());
    let ca = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_cert_pem))?;

    let mut root_store = RootCertStore::empty();
    for c in ca {
        root_store.add(CertificateDer::from(c))?;
    }

    let config = RustlsClientConfig::builder()
        .with_root_certificates(root_store)
        .with_client_auth_cert(cert, key)?;

    Ok(config)
}

/// A simple request/response codec for framed JSON over TLS/TCP.
///
/// Used by the HTTP/JSON carrier for the prototype.
pub mod json_codec {
    use super::*;
    use bytes::{Buf, BufMut};
    use tokio_util::codec::{Decoder, Encoder, Framed};

    const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

    #[derive(Debug)]
    pub struct JsonFrameCodec;

    impl Encoder<Request> for JsonFrameCodec {
        type Error = ClientError;

        fn encode(&mut self, item: Request, dst: &mut bytes::BytesMut) -> Result<(), Self::Error> {
            let json = serde_json::to_vec(&item)?;
            if json.len() > MAX_FRAME_BYTES {
                return Err(ClientError::Protocol(ProtocolError::MessageTooLarge(
                    format!(
                        "request frame {} bytes exceeds {} limit",
                        json.len(),
                        MAX_FRAME_BYTES
                    ),
                )));
            }
            dst.put_u32(json.len() as u32);
            dst.extend_from_slice(&json);
            Ok(())
        }
    }

    impl Decoder for JsonFrameCodec {
        type Item = Response;
        type Error = ClientError;

        fn decode(&mut self, src: &mut bytes::BytesMut) -> Result<Option<Self::Item>, Self::Error> {
            if src.len() < 4 {
                return Ok(None);
            }
            let len = u32::from_be_bytes([src[0], src[1], src[2], src[3]]) as usize;
            if len > MAX_FRAME_BYTES {
                return Err(ClientError::Protocol(ProtocolError::MessageTooLarge(
                    format!(
                        "response frame {} bytes exceeds {} limit",
                        len, MAX_FRAME_BYTES
                    ),
                )));
            }
            if src.len() < 4 + len {
                return Ok(None);
            }
            let json = &src[4..4 + len];
            let resp = serde_json::from_slice(json)?;
            src.advance(4 + len);
            Ok(Some(resp))
        }
    }

    pub type JsonFramed<T> = Framed<T, JsonFrameCodec>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_default_constructs() {
        let config = FlowdClientConfig::default();
        assert_eq!(config.endpoint.installation, "installation-42");
        assert_eq!(config.request_timeout.as_secs(), 30);
    }

    #[test]
    fn build_mtls_config_requires_valid_pem() {
        let result = build_mtls_config(b"not a cert", b"not a key", b"not a ca");
        assert!(result.is_err());
    }
}
