//! CCSD Execution Proxy transport and guard service (ADR 0008, ADR 0009).
//!
//! The execution proxy terminates TLS for the child process using a per-run CA,
//! parses and validates child HTTP requests using canonical typed request rules,
//! authorizes each request with `ccsd-core` over the Unix domain socket control wire,
//! injects the authorized secret, and forwards to the upstream with TLS verification.

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ccsd_protocol::request::{self, AdapterSpec, ClientSupportEntry, Connection, ValidatedRequest};
use ccsd_protocol::{check_length, Frame, Message, LENGTH_PREFIX_LEN};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Default maximum buffer size for request head and body.
pub const DEFAULT_MAX_BUFFER: usize = 65536;

/// Reauthorization period for active streams.
pub const STREAM_REAUTH_SECS: u64 = 5;

/// Per-run certificate authority for process-scoped TLS termination.
pub struct PerRunCa {
    ca_key_pem: String,
    cert_der: Vec<u8>,
    cert_pem: String,
}

impl PerRunCa {
    /// Generates a fresh in-memory self-signed CA.
    pub fn generate() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let cert_der = cert.der().to_vec();
        let cert_pem = cert.pem();
        let ca_key_pem = key.serialize_pem();
        Ok(Self {
            ca_key_pem,
            cert_der,
            cert_pem,
        })
    }

    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    /// Issues a leaf server certificate for `host` signed by this per-run CA.
    pub fn issue_server_cert(
        &self,
        host: &str,
    ) -> Result<
        (CertificateDer<'static>, PrivateKeyDer<'static>),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_key = KeyPair::from_pem(&self.ca_key_pem)?;
        let issuer = Issuer::new(ca_params, ca_key);
        let mut params = CertificateParams::new(vec![host.to_string()])?;
        params.subject_alt_names = vec![SanType::DnsName(host.try_into()?)];
        let leaf_key = KeyPair::generate()?;
        let leaf_cert = params.signed_by(&leaf_key, &issuer)?;
        let cert_der = CertificateDer::from(leaf_cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        Ok((cert_der, key_der))
    }
}

/// Configuration for the execution proxy service.
#[derive(Clone)]
pub struct ProxyConfig {
    pub core_socket: PathBuf,
    pub session_id: [u8; 16],
    pub vault_path: String,
    pub scopes: Vec<String>,
    pub incarnation_id: [u8; 16],
    pub secret: Vec<u8>,
    pub adapter_spec: AdapterSpec,
    pub allowed_destinations: BTreeSet<String>,
    pub upstream_ca_roots: rustls::RootCertStore,
    pub upstream_addr_override: Option<SocketAddr>,
    pub max_buffer: usize,
    pub defeat_framing: bool,
    pub defeat_destination: bool,
    pub clock: Option<crate::runtime::Clock>,
}

impl ProxyConfig {
    pub fn now(&self) -> u64 {
        match &self.clock {
            Some(c) => c(),
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
}

/// Execution proxy server.
pub struct ProxyServer {
    listener: TcpListener,
    config: Arc<ProxyConfig>,
    ca: Arc<PerRunCa>,
    running: Arc<AtomicBool>,
}

impl ProxyServer {
    pub async fn bind(addr: SocketAddr, config: ProxyConfig, ca: PerRunCa) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            config: Arc::new(config),
            ca: Arc::new(ca),
            running: Arc::new(AtomicBool::new(true)),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn run(self) -> io::Result<()> {
        while self.running.load(Ordering::Relaxed) {
            let (stream, peer_addr) = match self.listener.accept().await {
                Ok(conn) => conn,
                Err(_) => break,
            };
            let config = Arc::clone(&self.config);
            let ca = Arc::clone(&self.ca);
            tokio::spawn(handle_connection(stream, peer_addr, config, ca));
        }
        Ok(())
    }
}

async fn handle_connection(
    mut client_stream: TcpStream,
    _peer_addr: SocketAddr,
    config: Arc<ProxyConfig>,
    ca: Arc<PerRunCa>,
) {
    let mut buf = vec![0u8; config.max_buffer];
    let n = match client_stream.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let initial_data = &buf[..n];

    // Check if initial request is HTTP CONNECT
    if initial_data.starts_with(b"CONNECT ") {
        handle_connect_tunnel(client_stream, initial_data, config, ca).await;
    } else {
        // Direct HTTP/1.1 forward proxy request
        handle_direct_http(client_stream, initial_data, config).await;
    }
}

async fn handle_connect_tunnel(
    mut client_stream: TcpStream,
    initial_data: &[u8],
    config: Arc<ProxyConfig>,
    ca: Arc<PerRunCa>,
) {
    let header_str = match std::str::from_utf8(initial_data) {
        Ok(s) => s,
        Err(_) => {
            let _ = client_stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .await;
            return;
        }
    };
    let first_line = match header_str.lines().next() {
        Some(l) => l,
        None => return,
    };
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "CONNECT" {
        let _ = client_stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await;
        return;
    }
    let target = parts[1].to_string();
    let host = target.split(':').next().unwrap_or(&target).to_string();

    // Check destination against allowed policy
    if !config.defeat_destination && !config.allowed_destinations.contains(&target) {
        let _ = client_stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nDestination not permitted by policy\r\n")
            .await;
        return;
    }

    // Acknowledge CONNECT
    if client_stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }

    // Issue leaf cert for target host and start TLS acceptor
    let (cert_der, key_der) = match ca.issue_server_cert(&host) {
        Ok(res) => res,
        Err(_) => return,
    };
    let mut server_config = match rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
    {
        Ok(sc) => sc,
        Err(_) => return,
    };
    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    let mut tls_client = match acceptor.accept(client_stream).await {
        Ok(s) => s,
        Err(_) => return,
    };

    // Read HTTP request over TLS
    let mut req_buf = vec![0u8; config.max_buffer];
    let req_len = match tls_client.read(&mut req_buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let raw_request = &req_buf[..req_len];

    let conn = Connection {
        tunnel_target: Some(target.clone()),
        sni: Some(host.clone()),
    };

    let parse_res = if config.defeat_framing {
        request::parse_defeat_framing(&config.adapter_spec, &conn, raw_request)
    } else {
        request::parse(&config.adapter_spec, &conn, raw_request)
    };

    let vreq = match parse_res {
        Ok(r) => r,
        Err(reject) => {
            let status = reject.http_status();
            let msg = reject.message();
            let body = format!("HTTP/1.1 {status} {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{msg}", reject_phrase(status));
            let _ = tls_client.write_all(body.as_bytes()).await;
            return;
        }
    };

    // Authorize with core
    let now = config.now();
    let auth = match authorize_with_core(
        &config.core_socket,
        config.session_id,
        &config.vault_path,
        &config.scopes,
        &vreq,
        config.incarnation_id,
        now,
    )
    .await
    {
        Ok(auth) => auth,
        Err(why) => {
            let resp = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = tls_client.write_all(resp.as_bytes()).await;
            return;
        }
    };

    // Reconstruct request with authorized secret
    let reconstructed = match vreq.reconstruct(&config.secret) {
        Ok(b) => b,
        Err(_) => {
            let _ = tls_client
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\n\r\n")
                .await;
            return;
        }
    };

    // Forward to upstream
    forward_to_upstream(
        &target,
        &host,
        reconstructed,
        &mut tls_client,
        &config,
        auth.request_hash,
    )
    .await;
}

async fn handle_direct_http(
    mut client_stream: TcpStream,
    initial_data: &[u8],
    config: Arc<ProxyConfig>,
) {
    let conn = Connection {
        tunnel_target: None,
        sni: None,
    };
    let parse_res = if config.defeat_framing {
        request::parse_defeat_framing(&config.adapter_spec, &conn, initial_data)
    } else {
        request::parse(&config.adapter_spec, &conn, initial_data)
    };

    let vreq = match parse_res {
        Ok(r) => r,
        Err(reject) => {
            let status = reject.http_status();
            let msg = reject.message();
            let body = format!("HTTP/1.1 {status} {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{msg}", reject_phrase(status));
            let _ = client_stream.write_all(body.as_bytes()).await;
            return;
        }
    };

    let target = format!("{}:{}", vreq.host(), vreq.port());
    if !config.defeat_destination && !config.allowed_destinations.contains(&target) {
        let _ = client_stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nDestination not permitted by policy\r\n")
            .await;
        return;
    }

    let now = config.now();
    let auth = match authorize_with_core(
        &config.core_socket,
        config.session_id,
        &config.vault_path,
        &config.scopes,
        &vreq,
        config.incarnation_id,
        now,
    )
    .await
    {
        Ok(auth) => auth,
        Err(why) => {
            let resp = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = client_stream.write_all(resp.as_bytes()).await;
            return;
        }
    };

    let reconstructed = match vreq.reconstruct(&config.secret) {
        Ok(b) => b,
        Err(_) => {
            let _ = client_stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\n\r\n")
                .await;
            return;
        }
    };

    forward_to_upstream(
        &target,
        vreq.host(),
        reconstructed,
        &mut client_stream,
        &config,
        auth.request_hash,
    )
    .await;
}

struct ProxyAuthOutcome {
    request_hash: [u8; 32],
}

async fn authorize_with_core(
    core_socket: &PathBuf,
    session_id: [u8; 16],
    path: &str,
    scopes: &[String],
    request: &ValidatedRequest,
    incarnation_id: [u8; 16],
    observed_at: u64,
) -> Result<ProxyAuthOutcome, String> {
    let mut stream = UnixStream::connect(core_socket)
        .await
        .map_err(|e| format!("cannot connect to core socket: {e}"))?;

    let req_id = [1u8; 16];
    let frame = Frame {
        request_id: req_id,
        message: Message::AuthorizeProxyRequest {
            session_id,
            path: path.to_string(),
            scopes: scopes.to_vec(),
            request: request.clone(),
            incarnation_id,
            observed_at,
        },
    };
    let frame_bytes = frame.encode();
    stream
        .write_all(&frame_bytes)
        .await
        .map_err(|e| format!("cannot write frame: {e}"))?;

    // Read reply frame
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    stream
        .read_exact(&mut prefix)
        .await
        .map_err(|e| format!("cannot read prefix: {e}"))?;
    let len = check_length(prefix).map_err(|e| format!("invalid length: {e}"))?;
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|e| format!("cannot read payload: {e}"))?;
    let reply = Frame::decode_payload(&payload).map_err(|e| format!("decode error: {e}"))?;

    match reply.message {
        Message::ProxyRequestAuthorized { request_hash, .. } => {
            Ok(ProxyAuthOutcome { request_hash })
        }
        Message::RuntimeRefused { code: _, reason } => Err(reason),
        Message::Error(code) => Err(format!("core error: {code:?}")),
        other => Err(format!("unexpected core reply: {other:?}")),
    }
}

async fn forward_to_upstream<S>(
    target: &str,
    host: &str,
    reconstructed: Vec<u8>,
    client: &mut S,
    config: &ProxyConfig,
    request_hash: [u8; 32],
) where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    // If target port is 443 or TLS roots configured, perform TLS
    let port = target
        .split(':')
        .nth(1)
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(443);

    let connect_addr = match config.upstream_addr_override {
        Some(addr) => addr.to_string(),
        None => target.to_string(),
    };
    let upstream_tcp = match TcpStream::connect(&connect_addr).await {
        Ok(t) => t,
        Err(e) => {
            let _ = client
                .write_all(
                    format!("HTTP/1.1 502 Bad Gateway\r\n\r\nCannot connect upstream: {e}")
                        .as_bytes(),
                )
                .await;
            return;
        }
    };

    if port == 443 {
        // TLS upstream
        let server_name = match ServerName::try_from(host.to_string()) {
            Ok(sn) => sn,
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\nInvalid server name")
                    .await;
                return;
            }
        };
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(config.upstream_ca_roots.clone())
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_config));
        let mut tls_upstream = match connector.connect(server_name, upstream_tcp).await {
            Ok(s) => s,
            Err(e) => {
                // TLS Trust Failure
                let _ = client
                    .write_all(format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\n\r\nUpstream TLS trust failure: {e}").as_bytes())
                    .await;
                return;
            }
        };

        if tls_upstream.write_all(&reconstructed).await.is_err() {
            return;
        }
        let _ = copy_stream(&mut tls_upstream, client, config, request_hash).await;
    } else {
        // Plain TCP upstream
        let mut tcp_stream = upstream_tcp;
        if tcp_stream.write_all(&reconstructed).await.is_err() {
            return;
        }
        let _ = copy_stream(&mut tcp_stream, client, config, request_hash).await;
    }

    // End proxy request in core
    let _ = end_with_core(&config.core_socket, config.session_id, request_hash).await;
}

async fn copy_stream<U, C>(
    upstream: &mut U,
    client: &mut C,
    config: &ProxyConfig,
    request_hash: [u8; 32],
) -> io::Result<()>
where
    U: AsyncReadExt + AsyncWriteExt + Unpin,
    C: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let mut buf = vec![0u8; 8192];
    let mut last_reauth = std::time::Instant::now();
    loop {
        // Check if stream needs reauthorization
        if last_reauth.elapsed() >= Duration::from_secs(STREAM_REAUTH_SECS) {
            let now = config.now();
            if reauth_with_core(
                &config.core_socket,
                config.session_id,
                request_hash,
                config.incarnation_id,
                now,
            )
            .await
            .is_err()
            {
                // Reauthorization failed: cut stream immediately!
                return Ok(());
            }
            last_reauth = std::time::Instant::now();
        }

        let read_future = upstream.read(&mut buf);
        let n = match tokio::time::timeout(Duration::from_secs(1), read_future).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_) => continue, // timeout to check reauthorization interval
        };
        if n == 0 {
            break;
        }
        client.write_all(&buf[..n]).await?;
    }
    Ok(())
}

async fn reauth_with_core(
    core_socket: &PathBuf,
    session_id: [u8; 16],
    request_hash: [u8; 32],
    incarnation_id: [u8; 16],
    observed_at: u64,
) -> Result<(), String> {
    let mut stream = UnixStream::connect(core_socket)
        .await
        .map_err(|e| format!("connect error: {e}"))?;
    let frame = Frame {
        request_id: [2u8; 16],
        message: Message::ReauthorizeProxyStream {
            session_id,
            request_hash,
            incarnation_id,
            observed_at,
        },
    };
    stream
        .write_all(&frame.encode())
        .await
        .map_err(|e| format!("write error: {e}"))?;

    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    stream
        .read_exact(&mut prefix)
        .await
        .map_err(|e| format!("prefix error: {e}"))?;
    let len = check_length(prefix).map_err(|e| format!("len error: {e}"))?;
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|e| format!("payload error: {e}"))?;
    let reply = Frame::decode_payload(&payload).map_err(|e| format!("decode error: {e}"))?;

    match reply.message {
        Message::ProxyRequestAuthorized { .. } => Ok(()),
        Message::RuntimeRefused { code: _, reason } => Err(reason),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

async fn end_with_core(
    core_socket: &PathBuf,
    session_id: [u8; 16],
    request_hash: [u8; 32],
) -> Result<(), String> {
    let mut stream = match UnixStream::connect(core_socket).await {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };
    let frame = Frame {
        request_id: [3u8; 16],
        message: Message::EndProxyRequest {
            session_id,
            request_hash,
        },
    };
    let _ = stream.write_all(&frame.encode()).await;
    Ok(())
}

fn reject_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

/// Returns the explicit supported client and refusal matrix.
pub fn supported_client_matrix() -> &'static [ClientSupportEntry] {
    request::supported_client_matrix()
}
