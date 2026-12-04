//! The one CCSD call fastenv makes: `run-enrolled --out-ccsd` stores a token as a CCSD static secret
//! (`SecretStore`, wire type 58, ccsd ADR 0012) for the uid that runs the command (feature
//! `fastenv-deploy-token-from-ccsd`, docs/service-seam.md, "The native deploy token, as implemented").
//!
//! fastenv links `ccsd-protocol` for the wire format and no other ccsd crate. The token leaves this
//! process only in the request frame. No error here holds it.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use ccsd_protocol::{read_frame, write_frame, Frame, Message, ReadError, RequestId, SecretBytes};
use rustix::net::{sockopt, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

/// How long the connect, and each read and write, may take. A renewal waits no longer than this on a
/// daemon that does not answer.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// A connection to the Unix socket at `socket` whose connect and every read and write give up after
/// [`CALL_TIMEOUT`]. Linux holds a blocking connect while the listener's backlog is full for as long as
/// the send timeout says.
fn connect(socket: &Path) -> io::Result<UnixStream> {
    // The kernel would cut a path at a NUL, or take a leading one as an abstract name.
    if socket.as_os_str().as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "paths must not contain null bytes",
        ));
    }
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    sockopt::set_socket_timeout(&fd, sockopt::Timeout::Send, Some(CALL_TIMEOUT))?;
    rustix::net::connect(&fd, &SocketAddrUnix::new(socket)?)?;
    let stream = UnixStream::from(fd);
    stream.set_read_timeout(Some(CALL_TIMEOUT))?;
    Ok(stream)
}

/// Store `secret` as the next version of the static secret `path`, held for `owner_uid`, through the
/// daemon at `socket`. Returns the version. CCSD stores for a configured administrator only.
pub(crate) fn secret_store(
    socket: &Path,
    owner_uid: u32,
    path: &str,
    secret: &[u8],
) -> Result<u64, String> {
    let unreachable = |e: io::Error| format!("ccsd socket {}: {e}", socket.display());
    let mut request_id = RequestId::default();
    getrandom::fill(&mut request_id).map_err(|_| "no randomness for a request ID".to_owned())?;
    let mut stream = connect(socket).map_err(unreachable)?;
    let request = Frame {
        request_id,
        message: Message::SecretStore {
            owner_uid,
            path: path.to_owned(),
            secret: SecretBytes::new(secret.to_vec()),
        },
    };
    write_frame(&mut stream, &request).map_err(unreachable)?;
    let reply = read_frame(&mut stream).map_err(|e| match e {
        ReadError::Io(e) => unreachable(e),
        ReadError::Decode(e) => format!("ccsd protocol: {e}"),
    })?;
    let refused = |why: String| format!("ccsd refused to store the token at {path}: {why}");
    match reply.message {
        // Checked before the request ID: the daemon answers a frame it could not decode with a zero ID.
        Message::Error(code) => Err(refused(format!("{code:?}"))),
        Message::RuntimeRefused { code, reason } => Err(refused(format!("{reason} (code {code})"))),
        Message::VaultVersion { version } if reply.request_id == request_id => Ok(version),
        // The reply is not printed: nothing says what a wrong one holds.
        _ => Err("ccsd protocol: SecretStore did not get VaultVersion".to_owned()),
    }
}
