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
use std::time::{Duration, Instant};

use ccsd_protocol::request::{
    self, AdapterSpec, ClientSupportEntry, Connection, ValidatedRequest, MAX_HEADERS,
    MAX_HEAD_BYTES,
};
use ccsd_protocol::{check_length, Frame, Message, LENGTH_PREFIX_LEN};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::proxy_events::{Counted, EventGuard, EventSink, EventTally};
use zeroize::Zeroizing;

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
        let params = Self::ca_params();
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

    /// The CA's parameters. Its name is fixed so the issuer built from them matches the
    /// certificate `generate` signed.
    fn ca_params() -> CertificateParams {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "ccsd per-run CA");
        params.distinguished_name = dn;
        params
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
        let ca_params = Self::ca_params();
        let ca_key = KeyPair::from_pem(&self.ca_key_pem)?;
        let issuer = Issuer::new(ca_params, ca_key);
        let mut params = CertificateParams::new(vec![host.to_string()])?;
        // The leaf's name differs from the CA's: an OpenSSL client takes a leaf whose
        // subject equals its issuer for a self-signed certificate and refuses the chain.
        let mut leaf_dn = DistinguishedName::new();
        leaf_dn.push(DnType::CommonName, host);
        params.distinguished_name = leaf_dn;
        params.subject_alt_names = vec![SanType::DnsName(host.try_into()?)];
        let leaf_key = KeyPair::generate()?;
        let leaf_cert = params.signed_by(&leaf_key, &issuer)?;
        let cert_der = CertificateDer::from(leaf_cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        Ok((cert_der, key_der))
    }
}

/// Releases held by destination, with each release's own expiry.
type HeldReleases = std::collections::HashMap<String, (Zeroizing<Vec<u8>>, u64)>;

/// One request on its way out: where, the rebuilt message and the credential
/// it carries (kept so the response can be checked for it).
struct Egress<'a> {
    target: &'a str,
    host: &'a str,
    message: Vec<u8>,
    secret: &'a [u8],
}

/// The credential handoff from core to the proxy process.
#[derive(Clone, Default)]
pub struct SecretSource {
    /// Held releases by destination, with the release's own expiry.
    cache: Arc<tokio::sync::Mutex<HeldReleases>>,
}

/// Configuration for the execution proxy service.
#[derive(Clone)]
pub struct ProxyConfig {
    pub core_socket: PathBuf,
    pub session_id: [u8; 16],
    pub vault_path: String,
    pub scopes: Vec<String>,
    pub incarnation_id: [u8; 16],
    /// A fixed credential, for tests and for a proxy that is handed one. In a
    /// proxy process it is empty and `secret_source` supplies the credential.
    pub secret: Vec<u8>,
    /// Where the proxy obtains the credential: core's socket, by
    /// `ReleaseToBroker` (ADR 0008). The credential is held in this process's
    /// memory only, never in an argument, the environment or a file.
    pub secret_source: Option<SecretSource>,
    pub adapter_spec: AdapterSpec,
    pub allowed_destinations: BTreeSet<String>,
    pub upstream_ca_roots: rustls::RootCertStore,
    pub upstream_addr_override: Option<SocketAddr>,
    pub max_buffer: usize,
    pub defeat_framing: bool,
    pub defeat_destination: bool,
    /// Resolves the upstream host. `None` uses the system resolver. Every
    /// answer must be a public address (ADR 0009, E-04) and the transport
    /// connects to one of those addresses, never to the name again.
    pub resolver: Option<Arc<dyn crate::broker::Resolver + Send + Sync>>,
    /// Defeat run: skip the public-address check on resolved upstreams.
    pub defeat_address: bool,
    /// Defeat run: deliver response bytes that carry the credential (E-09).
    pub defeat_reflection: bool,
    pub clock: Option<crate::runtime::Clock>,
    /// The longest the child may take to send one complete request: the head,
    /// then exactly the body its framing names. A slower child is refused.
    pub read_deadline: Duration,
    /// Test-only override. When true, the upstream is reached over plaintext
    /// TCP, and only if `upstream_addr_override` is a loopback address. The
    /// field does not exist unless the `test-plaintext-upstream` feature is on,
    /// which only this crate's own tests enable, so a production build and
    /// configuration cannot reach plaintext. Without the field the upstream is
    /// always TLS with certificate validation, on every port.
    #[cfg(feature = "test-plaintext-upstream")]
    pub plaintext_upstream_for_test: bool,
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
    events: Option<Arc<EventSink>>,
}

impl ProxyServer {
    pub async fn bind(addr: SocketAddr, config: ProxyConfig, ca: PerRunCa) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            config: Arc::new(config),
            ca: Arc::new(ca),
            running: Arc::new(AtomicBool::new(true)),
            events: None,
        })
    }

    /// Reports one `ProxyEvent` per request to the monitor (`proxy_emit`).
    pub fn with_events(mut self, sink: EventSink) -> Self {
        self.events = Some(Arc::new(sink));
        self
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
            let events = self.events.clone();
            tokio::spawn(handle_connection(stream, peer_addr, config, ca, events));
        }
        Ok(())
    }
}

async fn handle_connection(
    mut client_stream: TcpStream,
    _peer_addr: SocketAddr,
    config: Arc<ProxyConfig>,
    ca: Arc<PerRunCa>,
    events: Option<Arc<EventSink>>,
) {
    let (_event, tally) = EventGuard::new(events, config.session_id);
    let deadline = Instant::now() + config.read_deadline;
    let (mut buf, head_len) =
        match read_head(&mut client_stream, Vec::new(), &config, deadline).await {
            Ok(v) => v,
            Err(failure) => {
                if let Some(resp) = failure.response() {
                    tally.written(resp);
                    let _ = client_stream.write_all(resp).await;
                }
                return;
            }
        };

    // Check if initial request is HTTP CONNECT
    if buf.starts_with(b"CONNECT ") {
        if buf.len() != head_len {
            // Nothing may follow the CONNECT head before the 200 is sent.
            let resp: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nbytes after the CONNECT head\r\n";
            tally.written(resp);
            let _ = client_stream.write_all(resp).await;
            return;
        }
        handle_connect_tunnel(client_stream, &buf, config, ca, tally).await;
    } else {
        // Direct HTTP/1.1 forward proxy request
        if let Err(failure) =
            read_body(&mut client_stream, &mut buf, head_len, &config, deadline).await
        {
            if let Some(resp) = failure.response() {
                tally.written(resp);
                let _ = client_stream.write_all(resp).await;
            }
            return;
        }
        tally.request_bytes(buf.len());
        tally.raw_request_for_defeat_run(&buf);
        let client_stream = Counted::new(client_stream, tally.clone());
        handle_direct_http(client_stream, &buf, config, tally).await;
    }
}

/// Why a bounded read of one request stopped short.
#[derive(Debug, PartialEq, Eq)]
enum ReadFailure {
    /// The deadline passed before the request was complete.
    Timeout,
    /// The client closed or the socket failed with nothing usable.
    Gone,
}

impl ReadFailure {
    fn response(&self) -> Option<&'static [u8]> {
        match self {
            ReadFailure::Timeout => Some(
                b"HTTP/1.1 408 Request Timeout\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nno complete request arrived in time\r\n",
            ),
            ReadFailure::Gone => None,
        }
    }
}

/// Reads until `\r\n\r\n` ends the head, at most `MAX_HEAD_BYTES` (and at most
/// `max_buffer`) before the terminator, before `deadline`. Returns every byte
/// read so far and the length of the head including its terminator. When the
/// cap is hit with no terminator the bytes are returned with `head_len` equal
/// to their length: the canonical parser then refuses them as too large or
/// malformed, so the refusal has one source. The loop follows the bounded
/// head reader of `crates/fastenv/src/relay.rs` (read in chunks, search the
/// terminator, cap, deadline).
async fn read_head<S: AsyncRead + Unpin>(
    stream: &mut S,
    mut buf: Vec<u8>,
    config: &ProxyConfig,
    deadline: Instant,
) -> Result<(Vec<u8>, usize), ReadFailure> {
    let cap = MAX_HEAD_BYTES.min(config.max_buffer);
    let mut chunk = [0u8; 4096];
    let mut scanned = 0usize;
    loop {
        if let Some(pos) = find_crlfcrlf(&buf, scanned) {
            return Ok((buf, pos + 4));
        }
        scanned = buf.len().saturating_sub(3);
        if buf.len() >= cap {
            let n = buf.len();
            return Ok((buf, n));
        }
        let room = (cap - buf.len()).min(chunk.len());
        let n = read_until(stream, &mut chunk[..room], deadline).await?;
        if n == 0 {
            // Closed before a complete head.
            return Err(ReadFailure::Gone);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_crlfcrlf(buf: &[u8], from: usize) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    (from..=buf.len() - 4).find(|&i| &buf[i..i + 4] == b"\r\n\r\n")
}

async fn read_until<S: AsyncRead + Unpin>(
    stream: &mut S,
    out: &mut [u8],
    deadline: Instant,
) -> Result<usize, ReadFailure> {
    let left = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(left, stream.read(out)).await {
        Err(_) => Err(ReadFailure::Timeout),
        Ok(Err(_)) => Err(ReadFailure::Gone),
        Ok(Ok(n)) => Ok(n),
    }
}

/// What the head says about the body that follows it.
#[derive(Debug, PartialEq, Eq)]
enum Framing {
    None,
    Length(usize),
    Chunked,
    /// Anything ambiguous or unreadable. The bytes go to the canonical parser
    /// as they are, and it refuses them. No body is read.
    Hand,
}

/// Reads the framing fields of a complete head with `httparse`. Only a single
/// `Content-Length` of digits within the adapter cap, or a single
/// `Transfer-Encoding: chunked` alone, names a body. Both together, duplicates,
/// bad values and a head `httparse` cannot read are `Hand`.
fn framing_of(head: &[u8], config: &ProxyConfig) -> Framing {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    if !matches!(req.parse(head), Ok(httparse::Status::Complete(n)) if n == head.len()) {
        return Framing::Hand;
    }
    let mut cl: Vec<&[u8]> = Vec::new();
    let mut te: Vec<&[u8]> = Vec::new();
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            cl.push(h.value);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            te.push(h.value);
        }
    }
    let both = !cl.is_empty() && !te.is_empty();
    if both && !config.defeat_framing {
        return Framing::Hand;
    }
    if te.len() > 1 || cl.len() > 1 {
        return Framing::Hand;
    }
    // With the framing check defeated the canonical parser prefers the
    // chunked body, so the reader does too.
    if let Some(te) = te.first() {
        return if te.eq_ignore_ascii_case(b"chunked") {
            Framing::Chunked
        } else {
            Framing::Hand
        };
    }
    if let Some(cl) = cl.first() {
        if cl.is_empty() || cl.len() > 10 || !cl.iter().all(u8::is_ascii_digit) {
            return Framing::Hand;
        }
        let n = std::str::from_utf8(cl)
            .ok()
            .and_then(|s| s.parse::<usize>().ok());
        return match n {
            Some(n) if n <= config.adapter_spec.max_body => Framing::Length(n),
            _ => Framing::Hand,
        };
    }
    Framing::None
}

/// Where a chunked body stands in the bytes read so far.
#[derive(Debug, PartialEq, Eq)]
enum ChunkedState {
    /// The terminating chunk and the empty line are complete at this length.
    Complete(usize),
    NeedMore,
    /// Malformed, over the cap, or trailers. The canonical parser refuses it.
    Invalid,
}

/// Walks chunks with the canonical parser's rules: hex size line of at most
/// eight digits, no extension, no trailers, total at most `cap`.
fn chunked_state(rest: &[u8], cap: usize) -> ChunkedState {
    let mut pos = 0usize;
    let mut total = 0usize;
    loop {
        let b = &rest[pos..];
        let eol = match b.windows(2).position(|w| w == b"\r\n") {
            Some(e) => e,
            None => {
                return if b.len() > 9 {
                    ChunkedState::Invalid
                } else if b
                    .strip_suffix(b"\r")
                    .unwrap_or(b)
                    .iter()
                    .all(u8::is_ascii_hexdigit)
                {
                    ChunkedState::NeedMore
                } else {
                    ChunkedState::Invalid
                };
            }
        };
        let line = &b[..eol];
        if line.is_empty() || line.len() > 8 || !line.iter().all(u8::is_ascii_hexdigit) {
            return ChunkedState::Invalid;
        }
        let n = match std::str::from_utf8(line)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
        {
            Some(n) => n,
            None => return ChunkedState::Invalid,
        };
        pos += eol + 2;
        let b = &rest[pos..];
        if n == 0 {
            return if b.starts_with(b"\r\n") {
                ChunkedState::Complete(pos + 2)
            } else if b.is_empty() || b == b"\r" {
                ChunkedState::NeedMore
            } else {
                ChunkedState::Invalid
            };
        }
        total = total.saturating_add(n);
        if total > cap {
            return ChunkedState::Invalid;
        }
        if b.len() < n + 2 {
            // The data and its CRLF have not all arrived. What has arrived
            // must still be the start of a valid chunk.
            if b.len() > n && b[n] != b'\r' {
                return ChunkedState::Invalid;
            }
            return ChunkedState::NeedMore;
        }
        if &b[n..n + 2] != b"\r\n" {
            return ChunkedState::Invalid;
        }
        pos += n + 2;
    }
}

/// Reads exactly the body the head's framing names, before `deadline`, into
/// `buf` after the head. Bytes beyond the framing, if any arrived with the
/// head, are left in place for the canonical parser to refuse.
async fn read_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
    head_len: usize,
    config: &ProxyConfig,
    deadline: Instant,
) -> Result<(), ReadFailure> {
    if head_len > MAX_HEAD_BYTES || buf.len() < head_len {
        return Ok(());
    }
    let max_body = config.adapter_spec.max_body;
    let framing = framing_of(&buf[..head_len], config);
    let mut chunk = [0u8; 4096];
    match framing {
        Framing::None | Framing::Hand => Ok(()),
        Framing::Length(n) => {
            while buf.len() < head_len + n {
                let room = (head_len + n - buf.len()).min(chunk.len());
                let got = read_until(stream, &mut chunk[..room], deadline).await?;
                if got == 0 {
                    // Closed short. The canonical parser refuses the length mismatch.
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..got]);
            }
            Ok(())
        }
        Framing::Chunked => {
            // Each chunk adds at most 12 bytes of size line and CRLFs, so this
            // bounds the buffer even for one-byte chunks.
            let limit = head_len
                .saturating_add(max_body.saturating_mul(13))
                .saturating_add(64);
            loop {
                match chunked_state(&buf[head_len..], max_body) {
                    ChunkedState::Complete(_) | ChunkedState::Invalid => return Ok(()),
                    ChunkedState::NeedMore => {}
                }
                if buf.len() >= limit {
                    return Ok(());
                }
                let room = (limit - buf.len()).min(chunk.len());
                let got = read_until(stream, &mut chunk[..room], deadline).await?;
                if got == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..got]);
            }
        }
    }
}

async fn handle_connect_tunnel(
    mut client_stream: TcpStream,
    initial_data: &[u8],
    config: Arc<ProxyConfig>,
    ca: Arc<PerRunCa>,
    tally: EventTally,
) {
    let header_str = match std::str::from_utf8(initial_data) {
        Ok(s) => s,
        Err(_) => {
            tally.written(b"HTTP/1.1 400 Bad Request\r\n\r\n");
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
        tally.written(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        let _ = client_stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await;
        return;
    }
    let target = parts[1].to_string();
    let host = target.split(':').next().unwrap_or(&target).to_string();

    // Only an operator-allowed target is ever kept for the event.
    if config.allowed_destinations.contains(&target) {
        tally.allowed_destination(&target);
    }

    // Check destination against allowed policy
    if !config.defeat_destination && !config.allowed_destinations.contains(&target) {
        tally.written(b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nDestination not permitted by policy\r\n");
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
        Ok(s) => Counted::new(s, tally.clone()),
        Err(_) => return,
    };

    // Read one HTTP request over TLS: a bounded head, then exactly the body
    // its framing names, whatever the number of TLS records.
    let deadline = Instant::now() + config.read_deadline;
    let (mut req_buf, head_len) =
        match read_head(&mut tls_client, Vec::new(), &config, deadline).await {
            Ok(v) => v,
            Err(failure) => {
                if let Some(resp) = failure.response() {
                    let _ = tls_client.write_all(resp).await;
                }
                return;
            }
        };
    if let Err(failure) =
        read_body(&mut tls_client, &mut req_buf, head_len, &config, deadline).await
    {
        if let Some(resp) = failure.response() {
            let _ = tls_client.write_all(resp).await;
        }
        return;
    }
    let raw_request = &req_buf[..];
    tally.request_bytes(raw_request.len());
    tally.raw_request_for_defeat_run(raw_request);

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

    // Decide the upstream transport before any credential is injected.
    let transport = match plan_upstream(&config) {
        Ok(t) => t,
        Err(why) => {
            let resp = format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = tls_client.write_all(resp.as_bytes()).await;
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
    let slot = ProxySlot::new(&config, auth);
    let secret = match credential(&config, &target).await {
        Ok(s) => s,
        Err(why) => {
            slot.end().await;
            let resp = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = tls_client.write_all(resp.as_bytes()).await;
            return;
        }
    };
    let reconstructed = match vreq.reconstruct(&secret) {
        Ok(b) => b,
        Err(_) => {
            slot.end().await;
            let _ = tls_client
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\n\r\n")
                .await;
            return;
        }
    };

    // Forward to upstream
    forward_to_upstream(
        Egress {
            target: &target,
            host: &host,
            message: reconstructed,
            secret: &secret,
        },
        &mut tls_client,
        &config,
        transport,
        slot,
    )
    .await;
}

async fn handle_direct_http(
    mut client_stream: Counted<TcpStream>,
    initial_data: &[u8],
    config: Arc<ProxyConfig>,
    tally: EventTally,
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
    // Only an operator-allowed target is ever kept for the event.
    if config.allowed_destinations.contains(&target) {
        tally.allowed_destination(&target);
    }
    if !config.defeat_destination && !config.allowed_destinations.contains(&target) {
        let _ = client_stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nDestination not permitted by policy\r\n")
            .await;
        return;
    }

    // Decide the upstream transport before any credential is injected.
    let transport = match plan_upstream(&config) {
        Ok(t) => t,
        Err(why) => {
            let resp = format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = client_stream.write_all(resp.as_bytes()).await;
            return;
        }
    };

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

    let slot = ProxySlot::new(&config, auth);
    let secret = match credential(&config, &target).await {
        Ok(s) => s,
        Err(why) => {
            slot.end().await;
            let resp = format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n");
            let _ = client_stream.write_all(resp.as_bytes()).await;
            return;
        }
    };
    let reconstructed = match vreq.reconstruct(&secret) {
        Ok(b) => b,
        Err(_) => {
            slot.end().await;
            let _ = client_stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\n\r\n")
                .await;
            return;
        }
    };

    forward_to_upstream(
        Egress {
            target: &target,
            host: vreq.host(),
            message: reconstructed,
            secret: &secret,
        },
        &mut client_stream,
        &config,
        transport,
        slot,
    )
    .await;
}

struct ProxyAuthOutcome {
    request_hash: [u8; 32],
    expires_at: u64,
}

/// The longest connect plus TLS handshake may take, before the credential is
/// written. The authorization window can only shorten it.
const UPSTREAM_SETUP_SECS: u64 = STREAM_REAUTH_SECS;

/// One authorized upstream attempt's slot in core. Core holds the slot until
/// it is told the request ended. The guard ends it on every exit path: `end`
/// on the normal path, `Drop` on an early return, a panic, or a cancelled task.
struct ProxySlot {
    core_socket: PathBuf,
    session_id: [u8; 16],
    request_hash: [u8; 32],
    expires_at: u64,
    authorized: std::time::Instant,
    ended: bool,
}

impl ProxySlot {
    fn new(config: &ProxyConfig, auth: ProxyAuthOutcome) -> Self {
        Self {
            core_socket: config.core_socket.clone(),
            session_id: config.session_id,
            request_hash: auth.request_hash,
            expires_at: auth.expires_at,
            authorized: std::time::Instant::now(),
            ended: false,
        }
    }

    /// Releases the slot and waits until core has acknowledged it.
    async fn end(mut self) {
        self.ended = true;
        let _ = end_with_core(&self.core_socket, self.session_id, self.request_hash).await;
    }
}

impl Drop for ProxySlot {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (sock, sid, hash) = (self.core_socket.clone(), self.session_id, self.request_hash);
            rt.spawn(async move {
                let _ = end_with_core(&sock, sid, hash).await;
            });
        }
    }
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
        Message::ProxyRequestAuthorized {
            request_hash,
            expires_at,
            ..
        } => Ok(ProxyAuthOutcome {
            request_hash,
            expires_at,
        }),
        Message::RuntimeRefused { code: _, reason } => Err(reason),
        Message::Error(code) => Err(format!("core error: {code:?}")),
        other => Err(format!("unexpected core reply: {other:?}")),
    }
}

/// How the upstream is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamTransport {
    /// TLS with certificate validation against `upstream_ca_roots`.
    Tls,
    /// Plaintext TCP to a loopback test upstream. Exists only in a build with
    /// the `test-plaintext-upstream` feature.
    #[cfg(feature = "test-plaintext-upstream")]
    PlaintextForTest,
}

/// Chooses the upstream transport for a validated request. The canonical
/// parser accepts only `https` targets, a tunnel, and no other scheme, so every
/// request that reaches here is https and the answer is TLS on every port. The
/// port never decides it. Plaintext is reachable only through the test
/// override, and only toward a loopback address. A refusal here comes before the
/// credential is injected.
fn plan_upstream(config: &ProxyConfig) -> Result<UpstreamTransport, &'static str> {
    #[cfg(feature = "test-plaintext-upstream")]
    if config.plaintext_upstream_for_test {
        return match config.upstream_addr_override {
            Some(addr) if addr.ip().is_loopback() => Ok(UpstreamTransport::PlaintextForTest),
            _ => Err("plaintext upstream is allowed only toward a loopback test address"),
        };
    }
    let _ = config;
    Ok(UpstreamTransport::Tls)
}

async fn forward_to_upstream<S>(
    egress: Egress<'_>,
    client: &mut S,
    config: &ProxyConfig,
    transport: UpstreamTransport,
    slot: ProxySlot,
) where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    forward_attempt(egress, client, config, transport, &slot).await;
    slot.end().await;
}

async fn forward_attempt<S>(
    egress: Egress<'_>,
    client: &mut S,
    config: &ProxyConfig,
    transport: UpstreamTransport,
    slot: &ProxySlot,
) where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let Egress {
        target,
        host,
        message: reconstructed,
        secret,
    } = egress;
    // Connect and handshake share one budget: the setup limit, cut to what is
    // left of the authorization window.
    let left = slot.expires_at.saturating_sub(config.now());
    let budget = Duration::from_secs(left.min(UPSTREAM_SETUP_SECS));
    let setup_deadline = tokio::time::Instant::now() + budget;
    if budget.is_zero() {
        let _ = client
            .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\nAuthorization expired")
            .await;
        return;
    }
    let connect_addr = match tokio::time::timeout_at(
        setup_deadline,
        resolve_validated(config, target),
    )
    .await
    {
        Ok(Ok(addr)) => addr,
        Ok(Err(why)) => {
            let _ = client
                    .write_all(
                        format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nRefused: {why}\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            return;
        }
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\nUpstream resolution timed out")
                .await;
            return;
        }
    };
    let upstream_tcp =
        match tokio::time::timeout_at(setup_deadline, TcpStream::connect(connect_addr)).await {
            Ok(Ok(t)) => t,
            Err(_) => {
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\nUpstream connect timed out")
                    .await;
                return;
            }
            Ok(Err(e)) => {
                let _ = client
                    .write_all(
                        format!("HTTP/1.1 502 Bad Gateway\r\n\r\nCannot connect upstream: {e}")
                            .as_bytes(),
                    )
                    .await;
                return;
            }
        };

    match transport {
        UpstreamTransport::Tls => {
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
            let mut tls_upstream = match tokio::time::timeout_at(
                setup_deadline,
                connector.connect(server_name, upstream_tcp),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Err(_) => {
                    let _ = client
                        .write_all(
                            b"HTTP/1.1 504 Gateway Timeout\r\n\r\nUpstream TLS handshake timed out",
                        )
                        .await;
                    return;
                }
                Ok(Err(e)) => {
                    // TLS Trust Failure
                    let _ = client
                        .write_all(format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\n\r\nUpstream TLS trust failure: {e}").as_bytes())
                        .await;
                    return;
                }
            };

            if config.now() >= slot.expires_at {
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\nAuthorization expired")
                    .await;
                return;
            }
            if tls_upstream.write_all(&reconstructed).await.is_err() {
                return;
            }
            let _ = copy_stream(&mut tls_upstream, client, config, slot, secret).await;
        }
        #[cfg(feature = "test-plaintext-upstream")]
        UpstreamTransport::PlaintextForTest => {
            let mut tcp_stream = upstream_tcp;
            if config.now() >= slot.expires_at {
                let _ = client
                    .write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\nAuthorization expired")
                    .await;
                return;
            }
            if tcp_stream.write_all(&reconstructed).await.is_err() {
                return;
            }
            let _ = copy_stream(&mut tcp_stream, client, config, slot, secret).await;
        }
    }
}

/// The credential for one request. A fixed `secret` is used as is. With a
/// `secret_source`, core releases it over its socket (`ReleaseToBroker`) when
/// none is held for this destination or the held one is past its own expiry.
async fn credential(config: &ProxyConfig, target: &str) -> Result<Zeroizing<Vec<u8>>, String> {
    let Some(src) = &config.secret_source else {
        return Ok(Zeroizing::new(config.secret.clone()));
    };
    let now = config.now();
    let mut cache = src.cache.lock().await;
    if let Some((s, exp)) = cache.get(target) {
        if now < *exp {
            return Ok(s.clone());
        }
    }
    cache.remove(target);
    let mut stream = UnixStream::connect(&config.core_socket)
        .await
        .map_err(|e| format!("cannot connect to core socket: {e}"))?;
    let frame = Frame {
        request_id: [4u8; 16],
        message: Message::ReleaseToBroker {
            session_id: config.session_id,
            path: config.vault_path.clone(),
            scopes: config.scopes.clone(),
            destination: Some(target.to_string()),
            incarnation_id: config.incarnation_id,
            observed_at: now,
        },
    };
    stream
        .write_all(&frame.encode())
        .await
        .map_err(|e| format!("cannot write frame: {e}"))?;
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
    match Frame::decode_payload(&payload)
        .map_err(|e| format!("decode error: {e}"))?
        .message
    {
        Message::BrokerRelease {
            secret, expires_at, ..
        } => {
            let secret = Zeroizing::new(secret);
            cache.insert(target.to_string(), (secret.clone(), expires_at));
            Ok(secret)
        }
        Message::RuntimeRefused { reason, .. } => Err(reason),
        _ => Err("unexpected core reply".into()),
    }
}

/// Resolves `target` (`host:port`) and returns the one address to dial. Every
/// answer must be public, so a name that also answers a private, loopback,
/// link-local or metadata address is refused whole, and the connection goes to
/// the address that was checked, never to the name again. A configured
/// `upstream_addr_override` with no resolver is the fixed test pin and skips
/// resolution.
async fn resolve_validated(config: &ProxyConfig, target: &str) -> Result<SocketAddr, String> {
    if config.resolver.is_none() {
        if let Some(addr) = config.upstream_addr_override {
            return Ok(addr);
        }
    }
    let (host, port) = target
        .rsplit_once(':')
        .and_then(|(h, p)| p.parse::<u16>().ok().map(|p| (h.to_string(), p)))
        .ok_or_else(|| "destination has no port".to_string())?;
    let resolver = config.resolver.clone();
    let name = host.clone();
    let ips = tokio::task::spawn_blocking(move || match resolver {
        Some(r) => r.resolve(&name).map_err(|_| ()),
        None => std::net::ToSocketAddrs::to_socket_addrs(&(name.as_str(), port))
            .map(|it| it.map(|a| a.ip()).collect::<Vec<_>>())
            .map_err(|_| ()),
    })
    .await
    .map_err(|_| "destination resolution failed".to_string())?
    .map_err(|()| "destination resolution failed".to_string())?;
    if ips.is_empty() {
        return Err("destination resolution failed".into());
    }
    if !config.defeat_address && !ips.iter().all(|ip| crate::broker::is_public_address(*ip)) {
        return Err("destination address is not public".into());
    }
    match config.upstream_addr_override {
        Some(addr) => Ok(addr),
        None => Ok(SocketAddr::new(ips[0], port)),
    }
}

/// Finds `needle` in `hay`. An empty needle never matches.
fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

async fn copy_stream<U, C>(
    upstream: &mut U,
    client: &mut C,
    config: &ProxyConfig,
    slot: &ProxySlot,
    secret: &[u8],
) -> io::Result<()>
where
    U: AsyncReadExt + AsyncWriteExt + Unpin,
    C: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let mut buf = vec![0u8; 8192];
    let mut last_reauth = slot.authorized;
    // Bytes held back because they could begin the credential. The guard
    // delivers nothing it has not compared with the credential, so a value
    // split across reads is caught too (ADR 0008 step 4, E-09).
    let guard = !secret.is_empty() && !config.defeat_reflection;
    let mut held: Vec<u8> = Vec::new();
    loop {
        // Check if stream needs reauthorization
        if last_reauth.elapsed() >= Duration::from_secs(STREAM_REAUTH_SECS) {
            let now = config.now();
            if reauth_with_core(
                &config.core_socket,
                config.session_id,
                slot.request_hash,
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
            // The held tail is shorter than the credential, so it cannot hold it.
            client.write_all(&held).await?;
            break;
        }
        if !guard {
            client.write_all(&buf[..n]).await?;
            continue;
        }
        held.extend_from_slice(&buf[..n]);
        if contains_bytes(&held, secret) {
            // Reflection: cut the stream, deliver none of the held bytes.
            return Ok(());
        }
        // Keep only a tail that could be the start of the credential.
        let keep = (1..secret.len().min(held.len() + 1))
            .rev()
            .find(|k| held[held.len() - k..] == secret[..*k])
            .unwrap_or(0);
        let out = held.len() - keep;
        if out > 0 {
            client.write_all(&held[..out]).await?;
            held.drain(..out);
        }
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
    if stream.write_all(&frame.encode()).await.is_err() {
        return Ok(());
    }
    // Wait for core's reply so the slot is free when this returns.
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut prefix)).await;
    Ok(())
}

fn reject_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

/// Returns the explicit supported client and refusal matrix.
pub fn supported_client_matrix() -> &'static [ClientSupportEntry] {
    request::supported_client_matrix()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    fn cfg(max_body: usize, deadline: Duration) -> ProxyConfig {
        ProxyConfig {
            core_socket: PathBuf::from("/nonexistent"),
            session_id: [0; 16],
            vault_path: String::new(),
            scopes: vec![],
            incarnation_id: [0; 16],
            secret: vec![],
            secret_source: None,
            adapter_spec: AdapterSpec {
                name: "t".into(),
                methods: vec!["GET".into(), "POST".into()],
                auth_header: "authorization".into(),
                auth_prefix: "Bearer ".into(),
                extra_auth_fields: vec![],
                forbidden_headers: vec![],
                forbidden_query_params: vec![],
                max_body,
                allow_empty_segments: false,
                body_selector: None,
                operations: vec![],
            },
            allowed_destinations: BTreeSet::new(),
            upstream_ca_roots: rustls::RootCertStore::empty(),
            upstream_addr_override: None,
            max_buffer: DEFAULT_MAX_BUFFER,
            defeat_framing: false,
            defeat_destination: false,
            clock: None,
            read_deadline: deadline,
            resolver: None,
            defeat_address: false,
            defeat_reflection: false,
            #[cfg(feature = "test-plaintext-upstream")]
            plaintext_upstream_for_test: false,
        }
    }

    /// Feeds `parts` to a reader with a pause between them, then reads one
    /// request the way the proxy does and returns the bytes it collected.
    async fn read_split(
        parts: Vec<Vec<u8>>,
        config: &ProxyConfig,
        hold_open: bool,
    ) -> Result<Vec<u8>, ReadFailure> {
        let (mut client, mut server) = duplex(1 << 16);
        let writer = tokio::spawn(async move {
            for p in parts {
                client.write_all(&p).await.unwrap();
                client.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            if hold_open {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        let deadline = Instant::now() + config.read_deadline;
        let res = async {
            let (mut buf, head_len) = read_head(&mut server, Vec::new(), config, deadline).await?;
            read_body(&mut server, &mut buf, head_len, config, deadline).await?;
            Ok(buf)
        }
        .await;
        writer.abort();
        res
    }

    const CL_REQ: &[u8] =
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\n\r\nhello";
    const CHUNKED_REQ: &[u8] = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n3\r\nabc\r\n0\r\n\r\n";

    #[tokio::test]
    async fn content_length_request_split_at_every_boundary_is_whole() {
        let c = cfg(4096, Duration::from_secs(5));
        for i in 1..CL_REQ.len() {
            let parts = vec![CL_REQ[..i].to_vec(), CL_REQ[i..].to_vec()];
            let got = read_split(parts, &c, true).await.unwrap();
            assert_eq!(got, CL_REQ, "split at {i}");
        }
    }

    #[tokio::test]
    async fn chunked_request_split_at_every_boundary_is_whole() {
        let c = cfg(4096, Duration::from_secs(5));
        for i in 1..CHUNKED_REQ.len() {
            let parts = vec![CHUNKED_REQ[..i].to_vec(), CHUNKED_REQ[i..].to_vec()];
            let got = read_split(parts, &c, true).await.unwrap();
            assert_eq!(got, CHUNKED_REQ, "split at {i}");
        }
    }

    #[tokio::test]
    async fn byte_at_a_time_request_is_whole() {
        let c = cfg(4096, Duration::from_secs(10));
        let parts = CL_REQ.iter().map(|b| vec![*b]).collect();
        assert_eq!(read_split(parts, &c, true).await.unwrap(), CL_REQ);
        let parts = CHUNKED_REQ.iter().map(|b| vec![*b]).collect();
        assert_eq!(read_split(parts, &c, true).await.unwrap(), CHUNKED_REQ);
    }

    #[tokio::test]
    async fn reader_stops_after_the_framed_body_and_reads_no_more() {
        // Nothing follows the body, so a reader that waited for more would hit
        // the deadline. It returns at once because the framing is satisfied.
        let c = cfg(4096, Duration::from_secs(5));
        let t = Instant::now();
        read_split(vec![CL_REQ.to_vec()], &c, true).await.unwrap();
        read_split(vec![CHUNKED_REQ.to_vec()], &c, true)
            .await
            .unwrap();
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn short_deadline_on_a_stalled_head_is_a_timeout() {
        let c = cfg(4096, Duration::from_millis(150));
        let r = read_split(
            vec![b"POST /v1/chat HTTP/1.1\r\nHost: a".to_vec()],
            &c,
            true,
        )
        .await;
        assert_eq!(r, Err(ReadFailure::Timeout));
    }

    #[tokio::test]
    async fn short_deadline_on_a_stalled_body_is_a_timeout() {
        let c = cfg(4096, Duration::from_millis(150));
        let head = b"POST /v1/chat HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhe".to_vec();
        assert_eq!(
            read_split(vec![head], &c, true).await,
            Err(ReadFailure::Timeout)
        );
        let chunked =
            b"POST /v1/chat HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhe"
                .to_vec();
        assert_eq!(
            read_split(vec![chunked], &c, true).await,
            Err(ReadFailure::Timeout)
        );
    }

    #[tokio::test]
    async fn a_head_with_no_terminator_is_capped_and_left_to_the_parser() {
        let c = cfg(4096, Duration::from_secs(5));
        let mut huge = b"GET / HTTP/1.1\r\nX: ".to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES * 2));
        let got = read_split(vec![huge], &c, true).await.unwrap();
        assert!(got.len() <= MAX_HEAD_BYTES, "read {} bytes", got.len());
        let conn = Connection {
            tunnel_target: Some("a.test:443".into()),
            sni: Some("a.test".into()),
        };
        assert!(request::parse(&c.adapter_spec, &conn, &got).is_err());
    }

    #[tokio::test]
    async fn a_body_over_the_cap_is_not_read() {
        let c = cfg(8, Duration::from_millis(300));
        let req = b"POST /v1/chat HTTP/1.1\r\nHost: a\r\nContent-Length: 9999\r\n\r\n".to_vec();
        // Framing is Hand: the reader returns the head at once and the
        // canonical parser refuses it as too large.
        let got = read_split(vec![req.clone()], &c, true).await.unwrap();
        assert_eq!(got, req);
        let mut chunked =
            b"POST /v1/chat HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        chunked.extend_from_slice(b"ffff\r\n");
        let got = read_split(vec![chunked.clone()], &c, true).await.unwrap();
        assert_eq!(got, chunked);
    }

    #[tokio::test]
    async fn ambiguous_framing_is_handed_to_the_parser_and_refused() {
        let c = cfg(4096, Duration::from_secs(5));
        let both = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec();
        let dup = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let conn = Connection {
            tunnel_target: Some("api.example.test:443".into()),
            sni: Some("api.example.test".into()),
        };
        for req in [both, dup] {
            let got = read_split(vec![req.clone()], &c, true).await.unwrap();
            assert_eq!(got, req);
            assert!(request::parse(&c.adapter_spec, &conn, &got).is_err());
        }
    }

    #[test]
    fn chunked_state_matches_the_canonical_rules() {
        assert_eq!(
            chunked_state(b"5\r\nhello\r\n0\r\n\r\n", 100),
            ChunkedState::Complete(15)
        );
        assert_eq!(chunked_state(b"5\r\nhel", 100), ChunkedState::NeedMore);
        assert_eq!(chunked_state(b"0\r\n", 100), ChunkedState::NeedMore);
        assert_eq!(
            chunked_state(b"0\r\nX: y\r\n\r\n", 100),
            ChunkedState::Invalid
        );
        assert_eq!(chunked_state(b"zz\r\n", 100), ChunkedState::Invalid);
        assert_eq!(
            chunked_state(b"5;ext\r\nhello\r\n", 100),
            ChunkedState::Invalid
        );
        assert_eq!(chunked_state(b"5\r\nhelloXX", 100), ChunkedState::Invalid);
        assert_eq!(chunked_state(b"a\r\n", 5), ChunkedState::Invalid);
        assert_eq!(chunked_state(b"123456789012", 100), ChunkedState::Invalid);
    }

    #[cfg(not(feature = "test-plaintext-upstream"))]
    #[test]
    fn without_the_test_feature_the_transport_is_always_tls() {
        let c = cfg(8, Duration::from_secs(1));
        assert_eq!(plan_upstream(&c), Ok(UpstreamTransport::Tls));
    }

    #[cfg(feature = "test-plaintext-upstream")]
    #[test]
    fn plaintext_needs_the_flag_and_a_loopback_address() {
        let mut c = cfg(8, Duration::from_secs(1));
        assert_eq!(plan_upstream(&c), Ok(UpstreamTransport::Tls));
        c.upstream_addr_override = Some("127.0.0.1:8443".parse().unwrap());
        assert_eq!(plan_upstream(&c), Ok(UpstreamTransport::Tls));
        c.plaintext_upstream_for_test = true;
        assert_eq!(plan_upstream(&c), Ok(UpstreamTransport::PlaintextForTest));
        c.upstream_addr_override = Some("192.0.2.1:8443".parse().unwrap());
        assert!(plan_upstream(&c).is_err());
        c.upstream_addr_override = None;
        assert!(plan_upstream(&c).is_err());
    }
}
