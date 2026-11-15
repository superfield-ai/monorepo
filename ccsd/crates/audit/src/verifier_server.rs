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

use crate::sink::{unhex, StreamId};
use crate::verifier::Verifier;

const REQUEST_LEN: usize = 32 + 8 + 32;
const MAX_REPLY: usize = 4096;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub struct VerifierServer {
    verifier: Mutex<Verifier>,
    /// A file of 130 hex digits, read before every request, so an operator can
    /// pin the audit key of a restarted core.
    key_file: Option<PathBuf>,
}

impl VerifierServer {
    pub fn new(verifier: Verifier, key_file: Option<PathBuf>) -> Self {
        Self {
            verifier: Mutex::new(verifier),
            key_file,
        }
    }

    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let mut req = [0u8; REQUEST_LEN];
        c.read_exact(&mut req)?;
        let stream = StreamId::from_wire(&req[..32]).ok_or(io::ErrorKind::InvalidData)?;
        let seq = u64::from_le_bytes(req[32..40].try_into().unwrap());
        let hash: [u8; 32] = req[40..].try_into().unwrap();
        let mut v = self.verifier.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(f) = &self.key_file {
            let key = std::fs::read_to_string(f)
                .ok()
                .and_then(|t| unhex(t.trim()))
                .and_then(|b| <[u8; 65]>::try_from(b).ok());
            match key {
                Some(k) => v.set_audit_key(k),
                None => return reply(c, 1, b"audit key file unreadable"),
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

    /// Serves until the listener fails. The caller binds the socket 0600.
    pub fn serve(&self, listener: &UnixListener) -> io::Result<()> {
        for conn in listener.incoming() {
            let mut c = conn?;
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let _ = self.handle(&mut c);
        }
        Ok(())
    }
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
