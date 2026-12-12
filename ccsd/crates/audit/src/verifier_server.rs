//! The verifier as a process the shipper can ask (ADR 0024).
//!
//! The shipper holds no receipt key and is not trusted for retention claims. It
//! names a stream, a sequence and the hash it claims for that record, and this
//! server answers with a receipt only if [`Verifier::request_receipt`] read the
//! record back from the sink. The server stamps `retained_at` with its own
//! clock: the shipper supplies no time. One request per connection.
//!
//! Request: 32 stream bytes, u64 sequence, 32 hash bytes. Reply: a status byte
//! (0 receipt, 1 refused), a u32 length and the payload (the receipt bytes and
//! the 64 signature bytes, or the refusal's text).

use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ccsd_core::receipt::SignedReceipt;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use crate::sink::{unhex, StreamId};
use crate::verifier::{EpochInfo, Verifier};

const REQUEST_LEN: usize = 32 + 8 + 32;
const MAX_REPLY: usize = 4096;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the verifier learns the audit keys of core's stream epochs.
#[derive(Clone)]
pub enum KeySource {
    /// A file of 130 hex digits, read before every request, so an operator can
    /// pin the audit key of a restarted core. Kept for a verifier that has no
    /// route to core. It names one key and no earlier epoch.
    File(PathBuf),
    /// Core's socket (ADR 0032). The verifier asks for the stream epochs with
    /// their keys before each request, and checks the kernel's answer for
    /// who is at the other end: the peer must run under `core_uid`.
    Core { socket: PathBuf, core_uid: u32 },
}

pub struct VerifierServer {
    verifier: Mutex<Verifier>,
    keys: Option<KeySource>,
    allowed_uids: Vec<u32>,
}

/// Asks core for its epochs over `socket`. Refuses unless the kernel says the
/// peer is `core_uid`. Nothing in the answer is believed from any other path.
pub fn fetch_epochs(socket: &Path, core_uid: u32) -> Result<Vec<(StreamId, EpochInfo)>, String> {
    let mut c = UnixStream::connect(socket).map_err(|e| format!("connect core: {e}"))?;
    let t = Some(std::time::Duration::from_secs(10));
    let _ = c.set_read_timeout(t);
    let _ = c.set_write_timeout(t);
    let peer = ccsd_peercred::peer_credentials(&c).map_err(|e| format!("peer of core: {e}"))?;
    if peer.uid != core_uid {
        return Err(format!(
            "the process at the core socket runs as uid {}, not core's {core_uid}",
            peer.uid
        ));
    }
    write_frame(
        &mut c,
        &Frame {
            request_id: [0xe5; 16],
            message: Message::AuditEpochsRequest,
        },
    )
    .map_err(|e| format!("write: {e}"))?;
    match read_frame(&mut c)
        .map_err(|e| format!("read: {e}"))?
        .message
    {
        Message::AuditEpochs { epochs } => Ok(epochs
            .into_iter()
            .map(|e| {
                (
                    StreamId {
                        store_id: e.store_id,
                        incarnation: e.incarnation,
                        epoch: e.epoch,
                    },
                    EpochInfo {
                        audit_key: e.audit_key,
                        prev_head: e.prev_head,
                        records: e.records,
                        head_hash: e.head_hash,
                    },
                )
            })
            .collect()),
        Message::RuntimeRefused { code, reason } => {
            Err(format!("core refused the epochs: {code} {reason}"))
        }
        other => Err(format!("core answered {other:?}")),
    }
}

/// Gives `v` what `keys` names now: the key file's key, or core's epochs
/// read over its checked socket. The receipt path and the alarm thread both
/// call it, so a newer incarnation counts the same in each (review finding R1).
pub fn load_keys(keys: &KeySource, v: &mut Verifier) -> Result<(), String> {
    match keys {
        KeySource::File(f) => {
            let key = std::fs::read_to_string(f)
                .ok()
                .and_then(|t| unhex(t.trim()))
                .and_then(|b| <[u8; 65]>::try_from(b).ok())
                .ok_or("audit key file unreadable")?;
            v.set_audit_key(key);
            Ok(())
        }
        KeySource::Core { socket, core_uid } => v
            .set_epochs(fetch_epochs(socket, *core_uid)?)
            .map_err(|e| format!("{e:?}")),
    }
}

impl VerifierServer {
    pub fn new(verifier: Verifier, keys: Option<KeySource>) -> Self {
        Self {
            verifier: Mutex::new(verifier),
            keys,
            // SAFETY: geteuid has no preconditions.
            allowed_uids: vec![unsafe { libc::geteuid() }],
        }
    }

    /// The UIDs whose requests are answered (the shipper's account). Every
    /// other peer is refused before its request is handled. The default is this
    /// process's own effective UID. With the socket open to a group
    /// (`--socket-gid`), the group decides who may connect and this list
    /// decides who is answered.
    pub fn with_allowed_uids(mut self, uids: Vec<u32>) -> Self {
        self.allowed_uids = uids;
        self
    }

    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let mut req = [0u8; REQUEST_LEN];
        // One whole-request deadline, not one per read (finding R3).
        let end = std::time::Instant::now() + crate::sink::REQUEST_DEADLINE;
        crate::sink::read_by(c, &mut req, end)?;
        let stream = StreamId::from_wire(&req[..32]).ok_or(io::ErrorKind::InvalidData)?;
        let seq = u64::from_le_bytes(req[32..40].try_into().unwrap());
        let hash: [u8; 32] = req[40..].try_into().unwrap();
        let mut v = self.verifier.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(keys) = &self.keys {
            if let Err(e) = load_keys(keys, &mut v) {
                return reply(c, 1, e.as_bytes());
            }
        }
        match v.request_receipt(stream, seq, hash, now_secs()) {
            Ok(r) => {
                let mut p = r.bytes;
                p.extend_from_slice(&r.signature);
                reply(c, 0, &p)
            }
            Err(e) => reply(c, 1, format!("{e:?}").as_bytes()),
        }
    }

    /// Serves until the listener fails. The caller binds the socket 0600, or
    /// 0660 to a group. Only a peer whose kernel UID is allowed is answered.
    pub fn serve(&self, listener: &UnixListener) -> io::Result<()> {
        for conn in listener.incoming() {
            let mut c = conn?;
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let _ = c.set_write_timeout(Some(std::time::Duration::from_secs(5)));
            match ccsd_peercred::peer_credentials(&c) {
                Ok(p) if self.allowed_uids.contains(&p.uid) => {
                    let _ = self.handle(&mut c);
                }
                Ok(p) => refuse(&mut c, &format!("peer uid {} is not allowed", p.uid)),
                Err(e) => refuse(&mut c, &format!("peer credentials: {e}")),
            }
        }
        Ok(())
    }
}

/// Refuses a peer with no request handled. The reason is written first, then
/// the request is drained (bounded), so closing with unread bytes does not
/// reset the connection before the peer reads the reason.
fn refuse(c: &mut UnixStream, why: &str) {
    let _ = reply(c, 1, why.as_bytes());
    let _ = c.shutdown(std::net::Shutdown::Write);
    let _ = c.read(&mut [0u8; REQUEST_LEN]);
}

fn reply(c: &mut UnixStream, status: u8, payload: &[u8]) -> io::Result<()> {
    c.write_all(&[status])?;
    c.write_all(&(payload.len() as u32).to_le_bytes())?;
    c.write_all(payload)
}

/// A verifier reached over its socket.
pub struct RemoteVerifier {
    socket: PathBuf,
}

impl RemoteVerifier {
    pub fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
        }
    }

    /// A receipt, or the reason the verifier signed none.
    pub fn request(
        &self,
        stream: StreamId,
        sequence: u64,
        claimed: [u8; 32],
    ) -> Result<SignedReceipt, String> {
        let mut c = UnixStream::connect(&self.socket).map_err(|e| format!("connect: {e}"))?;
        let t = Some(std::time::Duration::from_secs(10));
        let _ = c.set_read_timeout(t);
        let _ = c.set_write_timeout(t);
        let mut req = Vec::with_capacity(REQUEST_LEN);
        req.extend_from_slice(&stream.to_wire());
        req.extend_from_slice(&sequence.to_le_bytes());
        req.extend_from_slice(&claimed);
        c.write_all(&req).map_err(|e| format!("write: {e}"))?;
        let mut head = [0u8; 5];
        c.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        if len > MAX_REPLY {
            return Err("reply too long".into());
        }
        let mut body = vec![0u8; len];
        c.read_exact(&mut body).map_err(|e| format!("read: {e}"))?;
        if head[0] != 0 {
            return Err(format!(
                "verifier refused: {}",
                String::from_utf8_lossy(&body)
            ));
        }
        let at = body.len().checked_sub(64).ok_or("short receipt")?;
        Ok(SignedReceipt {
            signature: body[at..].try_into().map_err(|_| "short signature")?,
            bytes: body[..at].to_vec(),
        })
    }
}
