//! TLS for the Postgres connection, with `rustls` (a named exception: melt does not write TLS).
//!
//! Trust is explicit. A `TlsConfig` holds the certificate authority the server's certificate must chain to, given as PEM.
//! There is no fallback to the system roots and no way to turn verification off. A server that does not offer TLS is an
//! error, never a silent downgrade to plain text.

use bytes::BytesMut;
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

/// Lets a test act on the thread that checks a socket, immediately before the `peek`. The hook gets the read timeout
/// the socket has at that moment.
#[cfg(test)]
pub(crate) mod peek_hook {
    use std::cell::RefCell;
    use std::time::Duration;

    type Hook = Box<dyn Fn(Option<Duration>)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Clears the hook when dropped.
    pub(crate) struct Installed;

    pub(crate) fn install(hook: impl Fn(Option<Duration>) + 'static) -> Installed {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        Installed
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            HOOK.with(|h| h.borrow_mut().take());
        }
    }

    pub(super) fn call(read_timeout: Option<Duration>) {
        HOOK.with(|h| {
            if let Some(hook) = h.borrow().as_ref() {
                hook(read_timeout);
            }
        });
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

    pub(crate) fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.tcp().set_nonblocking(on)
    }

    /// True while TLS records wait to reach the socket.
    pub(crate) fn wants_write(&self) -> bool {
        match self {
            Stream::Plain(_) => false,
            Stream::Tls(s) => s.conn.wants_write(),
        }
    }

    /// On a nonblocking socket, write what goes now. Returns how many bytes of `data` were taken, and whether anything
    /// moved. TLS holds taken bytes in its own buffer until the socket accepts them.
    pub(crate) fn try_write(&mut self, data: &[u8]) -> io::Result<(usize, bool)> {
        match self {
            Stream::Plain(s) => {
                if data.is_empty() {
                    return Ok((0, false));
                }
                match s.write(data) {
                    Ok(0) => Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => Ok((n, true)),
                    Err(e) if not_now(&e) => Ok((0, false)),
                    Err(e) => Err(e),
                }
            }
            Stream::Tls(s) => {
                let taken = s.conn.writer().write(data)?;
                let mut moved = taken > 0;
                while s.conn.wants_write() {
                    match s.conn.write_tls(&mut s.sock) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(_) => moved = true,
                        Err(e) if not_now(&e) => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok((taken, moved))
            }
        }
    }

    /// On a nonblocking socket, append what has arrived to `into`. Returns whether anything did. A closed peer is
    /// `UnexpectedEof`.
    pub(crate) fn try_read(&mut self, into: &mut BytesMut) -> io::Result<bool> {
        let before = into.len();
        let mut chunk = [0u8; 16 * 1024];
        match self {
            Stream::Plain(s) => match s.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => into.extend_from_slice(&chunk[..n]),
                Err(e) if not_now(&e) => {}
                Err(e) => return Err(e),
            },
            Stream::Tls(s) => {
                match s.conn.read_tls(&mut s.sock) {
                    // The end of the stream. The reader below reports it once the plaintext is drained.
                    Ok(0) => {}
                    Ok(_) => {
                        s.conn
                            .process_new_packets()
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    }
                    Err(e) if not_now(&e) => {}
                    Err(e) => return Err(e),
                }
                loop {
                    match s.conn.reader().read(&mut chunk) {
                        Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                        Ok(n) => into.extend_from_slice(&chunk[..n]),
                        Err(e) if not_now(&e) => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(into.len() > before)
    }

    pub(crate) fn peer_closed(&self) -> bool {
        let socket = self.tcp();
        // Look at what has arrived, without waiting for more. The socket is in blocking mode, and is again on return.
        // Its read timeout is not touched.
        if socket.set_nonblocking(true).is_err() {
            return true;
        }
        let mut byte = [0u8; 1];
        #[cfg(test)]
        peek_hook::call(socket.read_timeout().ok().flatten());
        let result = socket.peek(&mut byte);
        if socket.set_nonblocking(false).is_err() {
            return true;
        }
        match result {
            Ok(0) => true,
            // Data waiting on an idle connection is a server message nobody asked for. An
            // ErrorResponse ('E') is the server saying goodbye, for example after
            // pg_terminate_backend: it sends FATAL first and closes afterwards, so the socket
            // can look open for a while. Notices and parameter status changes are harmless.
            Ok(_) => byte[0] == b'E',
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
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

/// A nonblocking call that could do nothing yet.
fn not_now(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;

    /// A plain stream over a socket pair, built as `dial` in conn.rs builds the local socket, and the peer's end.
    fn pair() -> (Stream, UnixStream) {
        let (ours, peer) = UnixStream::pair().unwrap();
        (Stream::Plain(TcpStream::from(OwnedFd::from(ours))), peer)
    }

    #[test]
    fn peer_closed_sets_no_timeout_and_returns_on_a_silent_socket() {
        let (stream, _peer) = pair();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = seen.clone();
        let _hook = peek_hook::install(move |t| record.borrow_mut().push(t));
        // With no read timeout, a blocking peek could never return here.
        stream.set_read_timeout(None).unwrap();
        let closed = stream.peer_closed();
        assert_eq!(
            *seen.borrow(),
            [None],
            "a read timeout was set for the peek"
        );
        assert!(!closed);
        assert_eq!(stream.read_timeout().unwrap(), None);

        let five = Some(Duration::from_secs(5));
        stream.set_read_timeout(five).unwrap();
        assert!(!stream.peer_closed());
        assert_eq!(*seen.borrow(), [None, five]);
        assert_eq!(stream.read_timeout().unwrap(), five);
    }

    #[test]
    fn peer_closed_keeps_its_answers() {
        let (stream, peer) = pair();
        drop(peer);
        assert!(stream.peer_closed(), "end of file");

        // A peer that closes with a byte unread gives ECONNRESET on Linux.
        let (mut stream, peer) = pair();
        stream.write_all(b"x").unwrap();
        drop(peer);
        assert!(stream.peer_closed(), "connection reset");

        for (byte, closed) in [(b'E', true), (b'N', false), (b'S', false)] {
            let (stream, mut peer) = pair();
            peer.write_all(&[byte]).unwrap();
            assert_eq!(stream.peer_closed(), closed, "waiting {}", byte as char);
        }
    }
}
