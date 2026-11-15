//! The checkpoint service of ADR 0031: the verifier-side half of the external
//! checkpoint store. It signs each checkpoint with its own key, retains it in
//! the write-once sink and keeps the live head (sequence and hash) in its own
//! 0700 directory. Reading the newest checkpoint checks the whole chain, then
//! compares it with the live head. A sink that was put back to an older state
//! is [`CheckpointError::Stale`], and so is one with retained checkpoints
//! removed.
//!
//! The live head is a plain file in a directory the sink process cannot enter
//! in a two-account deployment. It is not signed: a party that can write both
//! the sink and this directory can roll both back. That is not proven here.

use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ccsd_core::checkpoint::{
    read_request, status_of, write_reply, Checkpoint, CheckpointBody, CheckpointError,
    CheckpointSigner, CheckpointStore, SignedCheckpoint, OP_NEWEST, OP_PUBLISH, ST_INVALID, ST_OK,
};
use sha2::{Digest, Sha256};

use crate::sink::{hex, unhex, AuditSink, SinkError, StreamId};

const HEAD_FILE: &str = "checkpoint.head";

/// The sink stream a store's checkpoints live in. Its store id is derived, so
/// it never collides with the store's audit stream.
pub fn checkpoint_stream(store_id: [u8; 16]) -> StreamId {
    let mut h = Sha256::new();
    h.update(b"ccsd-checkpoint-stream-v1\0");
    h.update(store_id);
    let d: [u8; 32] = h.finalize().into();
    StreamId {
        store_id: d[..16].try_into().unwrap(),
        incarnation: 0,
        epoch: 0,
    }
}

fn sink_err(e: SinkError) -> CheckpointError {
    match e {
        SinkError::Io(_) | SinkError::NotFound => CheckpointError::Unavailable,
        _ => CheckpointError::Invalid,
    }
}

pub struct CheckpointService {
    sink: Box<dyn AuditSink + Send + Sync>,
    signer: CheckpointSigner,
    head_dir: PathBuf,
    lock: Mutex<()>,
    #[cfg(feature = "test-defeat-checkpoint-head")]
    pub skip_head_check: bool,
}

impl CheckpointService {
    /// `head_dir` is created 0700 and holds the live head. It is not the
    /// sink's directory.
    pub fn new(
        sink: Box<dyn AuditSink + Send + Sync>,
        signer: CheckpointSigner,
        head_dir: &Path,
    ) -> io::Result<Self> {
        if !head_dir.exists() {
            fs::create_dir_all(head_dir)?;
            fs::set_permissions(head_dir, fs::Permissions::from_mode(0o700))?;
        }
        if fs::metadata(head_dir)?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("head directory must be 0700"));
        }
        Ok(Self {
            sink,
            signer,
            head_dir: head_dir.to_path_buf(),
            lock: Mutex::new(()),
            #[cfg(feature = "test-defeat-checkpoint-head")]
            skip_head_check: false,
        })
    }

    fn head_path(&self, store_id: [u8; 16]) -> PathBuf {
        self.head_dir
            .join(format!("{HEAD_FILE}.{}", hex(&store_id)))
    }

    fn read_head(&self, store_id: [u8; 16]) -> Result<Option<(u64, [u8; 32])>, CheckpointError> {
        let t = match fs::read_to_string(self.head_path(store_id)) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CheckpointError::Unavailable),
        };
        let mut p = t.trim().split(' ');
        let seq = p.next().and_then(|s| s.parse().ok());
        let hash = p
            .next()
            .and_then(unhex)
            .and_then(|b| <[u8; 32]>::try_from(b).ok());
        match (seq, hash) {
            (Some(s), Some(h)) => Ok(Some((s, h))),
            _ => Err(CheckpointError::Invalid),
        }
    }

    fn write_head(&self, store_id: [u8; 16], seq: u64, hash: [u8; 32]) -> io::Result<()> {
        let path = self.head_path(store_id);
        let tmp = path.with_extension("tmp");
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        io::Write::write_all(&mut f, format!("{seq} {}\n", hex(&hash)).as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)
    }

    /// Checks the retained chain from sequence 1 and the live head. Returns
    /// the newest checkpoint and its object.
    fn verified_newest(
        &self,
        store_id: [u8; 16],
    ) -> Result<Option<(Checkpoint, SignedCheckpoint)>, CheckpointError> {
        let stream = checkpoint_stream(store_id);
        let seqs = self.sink.sequences(stream).map_err(sink_err)?;
        #[cfg_attr(not(feature = "test-defeat-checkpoint-head"), allow(unused_mut))]
        let mut head = self.read_head(store_id)?;
        #[cfg(feature = "test-defeat-checkpoint-head")]
        if self.skip_head_check && seqs.is_empty() {
            return Ok(None);
        }
        let Some(&top) = seqs.last() else {
            // Nothing retained. A head that says otherwise is a wiped sink.
            return match head {
                Some(_) => Err(CheckpointError::Stale),
                None => Ok(None),
            };
        };
        if seqs != (1..=top).collect::<Vec<_>>() {
            return Err(CheckpointError::Invalid);
        }
        let mut prev = [0u8; 32];
        let mut newest = None;
        for seq in 1..=top {
            let obj = self.sink.read(stream, seq).map_err(sink_err)?;
            let s = SignedCheckpoint::from_object(&obj).ok_or(CheckpointError::Invalid)?;
            if !s.verify(&self.signer.public_key()) {
                return Err(CheckpointError::Invalid);
            }
            let c = s.checkpoint().map_err(|_| CheckpointError::Invalid)?;
            if c.seq != seq || c.prev != prev || c.body.store_id != store_id {
                return Err(CheckpointError::Invalid);
            }
            prev = s.hash();
            newest = Some((c, s));
        }
        let (c, s) = newest.expect("top >= 1");
        #[cfg(feature = "test-defeat-checkpoint-head")]
        if self.skip_head_check {
            head = Some((c.seq, s.hash()));
        }
        match head {
            None => Err(CheckpointError::Stale),
            Some((hs, hh)) if hs == c.seq && hh == s.hash() => Ok(Some((c, s))),
            Some((hs, _)) if hs > c.seq => Err(CheckpointError::Stale),
            // The sink is one ahead: the service stopped between the append
            // and the head file. The chain verified, so the head catches up.
            Some((hs, _)) if hs + 1 == c.seq => {
                self.write_head(store_id, c.seq, s.hash())
                    .map_err(|_| CheckpointError::Unavailable)?;
                Ok(Some((c, s)))
            }
            Some(_) => Err(CheckpointError::Invalid),
        }
    }
}

impl CheckpointStore for CheckpointService {
    fn publish(&self, body: &CheckpointBody) -> Result<u64, CheckpointError> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let (seq, prev) = match self.verified_newest(body.store_id) {
            Ok(Some((c, s))) => {
                // The counter never moves back: the newest checkpoint is what a
                // restore trusts, so a lower one would let an older backup pass.
                // A later incarnation (a restore) may start lower. The same
                // position needs the same manifest (a retry), else it is a fork.
                // An older incarnation keeps publishing until fenced out: its
                // checkpoints are retained, and its lower counters are refused.
                // (Review finding, ADR 0031.)
                let b = &body;
                let w = &c.body;
                if b.incarnation < w.incarnation && b.vault_counter < w.vault_counter {
                    return Err(CheckpointError::Stale);
                }
                if b.incarnation == w.incarnation {
                    if b.vault_counter < w.vault_counter {
                        return Err(CheckpointError::Stale);
                    }
                    if b.vault_counter == w.vault_counter && b.manifest_hash != w.manifest_hash {
                        return Err(CheckpointError::Invalid);
                    }
                }
                (c.seq + 1, s.hash())
            }
            Ok(None) => (1, [0; 32]),
            // Nothing is added to a chain that is stale or forged.
            Err(e) => return Err(e),
        };
        let signed = self.signer.sign(&Checkpoint {
            seq,
            prev,
            body: *body,
        });
        self.sink
            .append(checkpoint_stream(body.store_id), seq, &signed.object())
            .map_err(sink_err)?;
        self.write_head(body.store_id, seq, signed.hash())
            .map_err(|_| CheckpointError::Unavailable)?;
        Ok(seq)
    }

    fn newest(&self, store_id: [u8; 16]) -> Result<Option<SignedCheckpoint>, CheckpointError> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        Ok(self.verified_newest(store_id)?.map(|(_, s)| s))
    }
}

impl CheckpointService {
    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let (op, payload) = read_request(c)?;
        match op {
            OP_PUBLISH => match CheckpointBody::decode(&payload) {
                Err(_) => write_reply(c, ST_INVALID, &[]),
                Ok(b) => match self.publish(&b) {
                    Ok(seq) => write_reply(c, ST_OK, &seq.to_le_bytes()),
                    Err(e) => write_reply(c, status_of(e), &[]),
                },
            },
            OP_NEWEST => match <[u8; 16]>::try_from(payload.as_slice()) {
                Err(_) => write_reply(c, ST_INVALID, &[]),
                Ok(id) => match self.newest(id) {
                    Ok(Some(s)) => write_reply(c, ST_OK, &s.object()),
                    Ok(None) => write_reply(c, ST_OK, &[]),
                    Err(e) => write_reply(c, status_of(e), &[]),
                },
            },
            _ => write_reply(c, ST_INVALID, &[]),
        }
    }

    /// Serves one request per connection until the listener fails. The caller
    /// binds the socket 0600.
    pub fn serve(&self, listener: &UnixListener) -> io::Result<()> {
        for conn in listener.incoming() {
            let mut c = conn?;
            let t = Some(std::time::Duration::from_secs(5));
            let _ = c.set_read_timeout(t);
            let _ = c.set_write_timeout(t);
            let _ = self.handle(&mut c);
        }
        Ok(())
    }
}
