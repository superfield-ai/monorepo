//! TLS for the Postgres connection, with `rustls` (a named exception: melt does not write TLS).
//!
//! Trust is explicit. A `TlsConfig` holds the certificate authority the server's certificate must chain to, given as PEM.
//! There is no fallback to the system roots and no way to turn verification off. A server that does not offer TLS is an
//! error, never a silent downgrade to plain text.

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub enum TlsError {
    /// The PEM held no certificate, or one that could not be read.
    BadCa(String),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsError::BadCa(m) => write!(f, "certificate authority: {m}"),
        }
    }
}

impl std::error::Error for TlsError {}

/// How to verify a server. Cheap to clone.
#[derive(Clone)]
pub struct TlsConfig {
    pub(crate) config: Arc<ClientConfig>,
    /// The name the certificate must match. When unset, the host being connected to is used.
    pub(crate) server_name: Option<String>,
}

impl TlsConfig {
    /// Trust exactly the certificates in `ca_pem`.
    pub fn from_ca_pem(ca_pem: &[u8]) -> Result<TlsConfig, TlsError> {
        let mut roots = RootCertStore::empty();
        let mut count = 0;
        for cert in CertificateDer::pem_slice_iter(ca_pem) {
            let cert = cert.map_err(|e| TlsError::BadCa(e.to_string()))?;
            roots
                .add(cert)
                .map_err(|e| TlsError::BadCa(e.to_string()))?;
            count += 1;
        }
        if count == 0 {
            return Err(TlsError::BadCa("no certificate found in the PEM".into()));
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TlsError::BadCa(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConfig {
            config: Arc::new(config),
            server_name: None,
        })
    }

    /// Match the certificate against `name` instead of the host address, for a server reached by IP or an alias.
    pub fn with_server_name(mut self, name: &str) -> TlsConfig {
        self.server_name = Some(name.to_string());
        self
    }
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TlsConfig {{ server_name: {:?} }}", self.server_name)
    }
}

/// The socket a `Connection` talks over, plain or wrapped in TLS.
pub(crate) enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
        }
    }

    pub(crate) fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.tcp().read_timeout()
    }

    pub(crate) fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.tcp().set_read_timeout(d)
    }

    pub(crate) fn peer_closed(&self) -> bool {
        let socket = self.tcp();
        let Ok(old_timeout) = socket.read_timeout() else {
            return true;
        };
        if socket
            .set_read_timeout(Some(Duration::from_millis(1)))
            .is_err()
        {
            return true;
        }
        let mut byte = [0u8; 1];
        let result = socket.peek(&mut byte);
        if socket.set_read_timeout(old_timeout).is_err() {
            return true;
        }
        match result {
            Ok(0) => true,
            // Data waiting on an idle connection is a server message nobody asked for. An
            // ErrorResponse ('E') is the server saying goodbye, for example after
            // pg_terminate_backend: it sends FATAL first and closes afterwards, so the socket
            // can look open for a while. Notices and parameter status changes are harmless.
            Ok(_) => byte[0] == b'E',
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                false
            }
            Err(_) => true,
        }
    }

    pub(crate) fn wrap(sock: TcpStream, cfg: &TlsConfig, host: &str) -> io::Result<Stream> {
        let name = cfg.server_name.clone().unwrap_or_else(|| host.to_string());
        let name = ServerName::try_from(name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the server name is not valid for a certificate",
            )
        })?;
        let conn = ClientConnection::new(cfg.config.clone(), name).map_err(io::Error::other)?;
        Ok(Stream::Tls(Box::new(StreamOwned::new(conn, sock))))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}
