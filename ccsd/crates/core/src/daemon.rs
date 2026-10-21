//! The core's local Unix socket daemon.
//!
//! The daemon listens on one pathname socket and speaks the version 1 frame
//! protocol of `ccsd-protocol`. On every accepted connection it reads the
//! peer's kernel credentials and refuses the connection, with an
//! [`ErrorCode::Unauthorized`] frame, unless the peer's UID is in
//! [`Config::allowed_uids`]. Pathname permissions are not relied on. If the
//! credentials cannot be read, the connection is closed without a reply.
//!
//! An authorized connection carries any number of request frames in sequence.
//! Each frame must arrive in full within [`Config::frame_deadline`], measured
//! from its first byte. The daemon answers `Ping` with `Pong`. Any rejected
//! frame gets an `Error` frame and the connection is closed.
//!
//! `KeyCreate`, `KeyInspect`, and `KeySign` act on keys owned by the peer's
//! UID, see [`crate::keys`]. A request for a key the peer does not own gets
//! `Unauthorized`. A request for a missing key gets `UnknownKey`.
//!
//! Not implemented yet: per-peer connection and concurrency limits, and every
//! operation beyond `Ping` and the key operations.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::keys::{KeyError, KeyStore};
use ccsd_peercred::{peer_credentials, PeerCredentials};
use ccsd_protocol::{check_length, ErrorCode, Frame, Message, RequestId, LENGTH_PREFIX_LEN};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// Default time allowed to receive one whole frame, from its first byte.
pub const DEFAULT_FRAME_DEADLINE: Duration = Duration::from_secs(5);

/// Daemon configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Path of the listening socket. Its directory should be owned by the
    /// core's UID. Binding fails if the path already exists.
    pub socket_path: PathBuf,
    /// Peer UIDs allowed to use the socket. An empty set refuses every peer.
    pub allowed_uids: BTreeSet<u32>,
    /// Time allowed to receive one whole frame. Also bounds each reply write.
    pub frame_deadline: Duration,
}

/// A bound daemon, ready to accept connections.
pub struct Daemon {
    listener: UnixListener,
    config: Arc<Config>,
    keys: Arc<KeyStore>,
}

impl Daemon {
    /// Binds the listening socket. Must be called inside a Tokio runtime.
    pub fn bind(config: Config) -> io::Result<Self> {
        let listener = UnixListener::bind(&config.socket_path)?;
        Ok(Self {
            listener,
            config: Arc::new(config),
            keys: Arc::new(KeyStore::default()),
        })
    }

    /// Accepts connections until an accept error occurs. Each connection is
    /// served on its own task.
    pub async fn run(self) -> io::Result<()> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            let config = Arc::clone(&self.config);
            let keys = Arc::clone(&self.keys);
            tokio::spawn(serve_connection(stream, config, keys));
        }
    }
}

const ZERO_REQUEST_ID: RequestId = [0; 16];

async fn serve_connection(mut stream: UnixStream, config: Arc<Config>, keys: Arc<KeyStore>) {
    let peer = match peer_credentials(&stream) {
        Ok(peer) => peer,
        Err(e) => {
            log(format_args!(
                "refused connection: peer credentials unavailable: {e}"
            ));
            return;
        }
    };
    if !config.allowed_uids.contains(&peer.uid) {
        log(format_args!(
            "refused connection: {} is not an allowed UID",
            describe(&peer)
        ));
        let _ = send_error(
            &mut stream,
            &config,
            ZERO_REQUEST_ID,
            ErrorCode::Unauthorized,
        )
        .await;
        return;
    }
    loop {
        let frame = match read_frame(&mut stream, config.frame_deadline).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(ReadError::Io(e)) => {
                log(format_args!("closed {}: {e}", describe(&peer)));
                return;
            }
            Err(ReadError::Refused(code, why)) => {
                log(format_args!(
                    "rejected frame from {}: {why}",
                    describe(&peer)
                ));
                let _ = send_error(&mut stream, &config, ZERO_REQUEST_ID, code).await;
                return;
            }
        };
        let outcome = match frame.message {
            Message::Ping(body) => Ok(Message::Pong(body)),
            Message::KeyCreate => keys
                .create(peer.uid)
                .map(|(key_id, public_key)| Message::KeyInfo { key_id, public_key }),
            Message::KeyInspect(key_id) => keys
                .inspect(peer.uid, &key_id)
                .map(|public_key| Message::KeyInfo { key_id, public_key }),
            Message::KeySign { key_id, message } => keys
                .sign(peer.uid, &key_id, &message)
                .map(Message::Signature),
            Message::Pong(_)
            | Message::KeyInfo { .. }
            | Message::Signature(_)
            | Message::Error(_) => {
                log(format_args!(
                    "rejected frame from {}: message type {} is daemon-to-client only",
                    describe(&peer),
                    frame.message.message_type()
                ));
                let code = ErrorCode::UnexpectedMessage;
                let _ = send_error(&mut stream, &config, frame.request_id, code).await;
                return;
            }
        };
        let reply = match outcome {
            Ok(reply) => reply,
            Err(e) => {
                let code = match e {
                    KeyError::Unknown => ErrorCode::UnknownKey,
                    KeyError::NotOwner => ErrorCode::Unauthorized,
                    KeyError::Unavailable => ErrorCode::Unavailable,
                };
                log(format_args!(
                    "refused key request from {}: {e:?}",
                    describe(&peer)
                ));
                let _ = send_error(&mut stream, &config, frame.request_id, code).await;
                return;
            }
        };
        let reply = Frame {
            request_id: frame.request_id,
            message: reply,
        };
        if write_frame(&mut stream, &config, &reply).await.is_err() {
            return;
        }
    }
}

enum ReadError {
    Io(io::Error),
    Refused(ErrorCode, String),
}

/// Reads one frame. Returns `Ok(None)` on a clean end of stream between frames.
async fn read_frame(
    stream: &mut UnixStream,
    deadline: Duration,
) -> Result<Option<Frame>, ReadError> {
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    // Waiting for the next frame is not bounded. The deadline starts at its
    // first byte.
    if stream.read(&mut prefix[..1]).await.map_err(ReadError::Io)? == 0 {
        return Ok(None);
    }
    let assemble = async {
        stream
            .read_exact(&mut prefix[1..])
            .await
            .map_err(ReadError::Io)?;
        let len = check_length(prefix).map_err(|e| ReadError::Refused(e.code(), e.to_string()))?;
        let mut payload = vec![0u8; len];
        stream
            .read_exact(&mut payload)
            .await
            .map_err(ReadError::Io)?;
        Frame::decode_payload(&payload).map_err(|e| ReadError::Refused(e.code(), e.to_string()))
    };
    match tokio::time::timeout(deadline, assemble).await {
        Ok(result) => result.map(Some),
        Err(_) => Err(ReadError::Refused(
            ErrorCode::Deadline,
            format!("frame not received within {deadline:?}"),
        )),
    }
}

async fn write_frame(stream: &mut UnixStream, config: &Config, frame: &Frame) -> io::Result<()> {
    let bytes = frame.encode();
    match tokio::time::timeout(config.frame_deadline, stream.write_all(&bytes)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "reply write deadline",
        )),
    }
}

async fn send_error(
    stream: &mut UnixStream,
    config: &Config,
    request_id: RequestId,
    code: ErrorCode,
) -> io::Result<()> {
    let frame = Frame {
        request_id,
        message: Message::Error(code),
    };
    write_frame(stream, config, &frame).await?;
    stream.shutdown().await?;
    drain_peer(stream, config.frame_deadline).await;
    Ok(())
}

/// Most bytes read from a refused peer before the connection is closed anyway.
const DRAIN_LIMIT: usize = 1 << 20;

/// Reads and discards what a refused peer still sends, until it closes or `deadline` passes.
///
/// Closing a socket that holds unread data makes the kernel reset the peer. A client whose request
/// arrives after the refusal would then see a broken pipe or a reset instead of the typed refusal
/// already written. Draining lets the client read the refusal first. The wait and the byte count are bounded.
async fn drain_peer(stream: &mut UnixStream, deadline: Duration) {
    let drain = async {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < DRAIN_LIMIT {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => total += n,
            }
        }
    };
    let _ = tokio::time::timeout(deadline, drain).await;
}

fn describe(peer: &PeerCredentials) -> String {
    format!(
        "peer uid={} gid={} pid={} (pid advisory)",
        peer.uid, peer.gid, peer.advisory_pid
    )
}

fn log(message: std::fmt::Arguments<'_>) {
    eprintln!("ccsd: {message}");
}
