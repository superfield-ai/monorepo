//! The checkpoint service of ADR 0031: the verifier-side half of the external
//! checkpoint store. It signs each checkpoint with its own key, retains it in
//! the write-once sink and keeps the live head (sequence and hash) in its own
//! 0700 directory. Reading the newest checkpoint checks the whole chain, then
//! compares it with the live head. A sink that was put back to an older state
//! is [`CheckpointError::Stale`], and so is one with retained checkpoints
//! removed.
//!
//! Publisher authentication (ADR 0031): with a [`PublisherAuth`] the service
//! answers a publish only from the kernel-reported core UID, only when the body
//! carries a signature by the pinned core key, only for the pinned store, and
//! only when the body is within `max_jump` of the newest checkpoint. A read is
//! answered for the core UID and the operator UID. A peer that fails any of
//! these is refused with `ST_DENIED` and nothing is retained.
//!
//! The live head is a plain file in a directory the sink process cannot enter
//! in a two-account deployment. It is not signed: a party that can write both
//! the sink and this directory can roll both back. That is not proven here.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ccsd_core::checkpoint::{
    read_request, status_of, verify_publish, write_reply, Checkpoint, CheckpointBody,
    CheckpointError, CheckpointSigner, CheckpointStore, SignedCheckpoint, OP_NEWEST, OP_PUBLISH,
    OP_PUBLISH_SIGNED, ST_DENIED, ST_INVALID, ST_OK,
};
use sha2::{Digest, Sha256};

use crate::sink::{hex, unhex, AuditSink, SinkError, StreamId};

const HEAD_FILE: &str = "checkpoint.head";

/// The sequence and hash of the newest checkpoint whose chain verified.
type VerifiedPrefix = (u64, [u8; 32]);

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

/// Who may publish and read, and how far a body may move the chain.
#[derive(Debug, Clone, Copy)]
pub struct PublisherAuth {
    /// The only UID that may publish. It may also read.
    pub core_uid: u32,
    /// A second UID that may read the newest checkpoint (the restore operator).
    pub operator_uid: Option<u32>,
    /// Core's pinned Ed25519 publisher key. When set, an unsigned publish and
    /// one signed by any other key are refused.
    pub publisher_key: Option<[u8; 32]>,
    /// The only store ID that may be published, when set.
    pub store_id: Option<[u8; 16]>,
    /// The most a body's counter may exceed the newest checkpoint's, and the
    /// most a fresh chain may start at. The incarnation may rise by one.
    pub max_jump: u64,
}

/// The default of [`PublisherAuth::max_jump`]: far above the commits a
/// store outage of a day produces, far below a poisoned counter.
pub const DEFAULT_MAX_JUMP: u64 = 1024;

pub struct CheckpointService {
    sink: Box<dyn AuditSink + Send + Sync>,
    signer: CheckpointSigner,
    head_dir: PathBuf,
    lock: Mutex<()>,
    /// Per store: the sequence and hash of the newest checkpoint whose chain
    /// from 1 verified. A publish or a read verifies only what is past it.
    /// (Review finding R2 and C4, 11 December 2026: each call re-read and
    /// re-verified the whole chain.)
    verified: Mutex<HashMap<[u8; 16], VerifiedPrefix>>,
    auth: Option<PublisherAuth>,
    #[cfg(feature = "test-defeat-checkpoint-head")]
    pub skip_head_check: bool,
    #[cfg(feature = "test-defeat-checkpoint-auth")]
    pub skip_peer_check: bool,
    #[cfg(feature = "test-defeat-checkpoint-auth")]
    pub skip_signature_check: bool,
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
            verified: Mutex::new(HashMap::new()),
            auth: None,
            #[cfg(feature = "test-defeat-checkpoint-head")]
            skip_head_check: false,
            #[cfg(feature = "test-defeat-checkpoint-auth")]
            skip_peer_check: false,
            #[cfg(feature = "test-defeat-checkpoint-auth")]
            skip_signature_check: false,
        })
    }

    /// Turns publisher authentication on for [`Self::serve`].
    pub fn with_auth(mut self, auth: PublisherAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// A body that moves the chain further than the journal could have.
    fn jump_too_far(&self, b: &CheckpointBody, newest: Option<&Checkpoint>) -> bool {
        let Some(a) = &self.auth else { return false };
        match newest {
            None => b.vault_counter > a.max_jump || b.incarnation > a.max_jump,
            Some(c) => {
                b.incarnation > c.body.incarnation.saturating_add(1)
                    || b.vault_counter > c.body.vault_counter.saturating_add(a.max_jump)
            }
        }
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

    /// Checks the retained chain from sequence 1 to `top`. The part below the
    /// verified prefix is not read again: the prefix's own object is read back
    /// and must hash the same. Returns the checkpoint at `top` and its object.
    fn verify_chain(
        &self,
        store_id: [u8; 16],
        top: u64,
    ) -> Result<(Checkpoint, SignedCheckpoint), CheckpointError> {
        let stream = checkpoint_stream(store_id);
        let key = self.signer.public_key();
        let mut verified = self.verified.lock().unwrap_or_else(|p| p.into_inner());
        let mut newest = None;
        if let Some(&(seq, hash)) = verified.get(&store_id) {
            if seq <= top {
                let obj = self.sink.read(stream, seq).map_err(sink_err)?;
                if let Some(s) = SignedCheckpoint::from_object(&obj).filter(|s| s.hash() == hash) {
                    let c = s.checkpoint().map_err(|_| CheckpointError::Invalid)?;
                    newest = Some((c, s));
                }
            }
        }
        if newest.is_none() {
            verified.remove(&store_id);
        }
        let (mut done, mut prev) = newest
            .as_ref()
            .map_or((0, [0u8; 32]), |(c, s): &(Checkpoint, SignedCheckpoint)| {
                (c.seq, s.hash())
            });
        while done < top {
            let want = usize::try_from(top - done).unwrap_or(usize::MAX).min(256);
            let objs = self
                .sink
                .read_batch(stream, done + 1, want)
                .map_err(sink_err)?;
            if objs.is_empty() {
                return Err(sink_err(SinkError::NotFound));
            }
            for obj in objs {
                let seq = done + 1;
                let s = SignedCheckpoint::from_object(&obj).ok_or(CheckpointError::Invalid)?;
                if !s.verify(&key) {
                    return Err(CheckpointError::Invalid);
                }
                let c = s.checkpoint().map_err(|_| CheckpointError::Invalid)?;
                if c.seq != seq || c.prev != prev || c.body.store_id != store_id {
                    return Err(CheckpointError::Invalid);
                }
                prev = s.hash();
                done = seq;
                verified.insert(store_id, (done, prev));
                newest = Some((c, s));
            }
        }
        newest.ok_or(CheckpointError::Invalid)
    }

    /// Checks the retained chain from sequence 1 and the live head. Returns
    /// the newest checkpoint and its object.
    fn verified_newest(
        &self,
        store_id: [u8; 16],
    ) -> Result<Option<(Checkpoint, SignedCheckpoint)>, CheckpointError> {
        let stream = checkpoint_stream(store_id);
        // One bounded answer, however long the chain is.
        let span = self.sink.span(stream).map_err(sink_err)?;
        #[cfg_attr(not(feature = "test-defeat-checkpoint-head"), allow(unused_mut))]
        let mut head = self.read_head(store_id)?;
        #[cfg(feature = "test-defeat-checkpoint-head")]
        if self.skip_head_check && span.highest == 0 {
            return Ok(None);
        }
        let top = span.highest;
        if top == 0 {
            // Nothing retained. A head that says otherwise is a wiped sink.
            return match head {
                Some(_) => Err(CheckpointError::Stale),
                None => Ok(None),
            };
        }
        if span.contiguous != top {
            return Err(CheckpointError::Invalid);
        }
        let (c, s) = self.verify_chain(store_id, top)?;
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
                // Once a later incarnation has published, an older one is
                // refused whatever its counter: an old writer that keeps
                // committing until it is fenced out would otherwise become
                // newest, make the restored store's backups stale and let its
                // own superseded lineage restore as a second copy of the new
                // incarnation (review of 11 December 2026, finding C2, ADR
                // 0031). Its commits stand and stay unpublished.
                if self.jump_too_far(body, Some(&c)) {
                    return Err(CheckpointError::Invalid);
                }
                let b = &body;
                let w = &c.body;
                if b.incarnation < w.incarnation {
                    return Err(CheckpointError::Stale);
                }
                // With publisher authentication (the hardened store) a later
                // incarnation must also move the counter forward. A proven
                // restore starts at the backup's counter plus one, which is
                // above the newest, so only a reset would start lower, and a
                // reset would let every old backup pass as fresh (review of
                // 11 December 2026, finding C1).
                if self.auth.is_some()
                    && b.incarnation > w.incarnation
                    && b.vault_counter <= w.vault_counter
                {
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
            Ok(None) => {
                if self.jump_too_far(body, None) {
                    return Err(CheckpointError::Invalid);
                }
                (1, [0; 32])
            }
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
    fn peer_allowed(&self, uid: Option<u32>, publish: bool) -> bool {
        let Some(a) = &self.auth else { return true };
        #[cfg(feature = "test-defeat-checkpoint-auth")]
        if self.skip_peer_check {
            return true;
        }
        match uid {
            None => false,
            Some(u) if u == a.core_uid => true,
            Some(u) => !publish && a.operator_uid == Some(u),
        }
    }

    /// Splits a signed publish payload and checks the signature, the store and
    /// the pinned key. Returns the body bytes.
    fn authenticated_body<'a>(&self, op: u8, payload: &'a [u8]) -> Option<&'a [u8]> {
        // No pinned key: a signed publish is read without checking the
        // signature, so a plain service works with a signing core.
        let key = self.auth.and_then(|a| a.publisher_key);
        let Some(key) = key else {
            return if op == OP_PUBLISH_SIGNED {
                payload.get(..payload.len().checked_sub(64)?)
            } else {
                Some(payload)
            };
        };
        #[cfg(feature = "test-defeat-checkpoint-auth")]
        if self.skip_signature_check {
            return Some(
                payload
                    .get(..payload.len().saturating_sub(64))
                    .unwrap_or(payload),
            );
        }
        if op != OP_PUBLISH_SIGNED {
            return None;
        }
        let at = payload.len().checked_sub(64)?;
        let sig: [u8; 64] = payload[at..].try_into().ok()?;
        verify_publish(&key, &payload[..at], &sig).then_some(&payload[..at])
    }

    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let uid = ccsd_peercred::peer_credentials(&*c).ok().map(|p| p.uid);
        let (op, payload) = read_request(c)?;
        match op {
            OP_PUBLISH | OP_PUBLISH_SIGNED => {
                if !self.peer_allowed(uid, true) {
                    return write_reply(c, ST_DENIED, &[]);
                }
                let Some(body) = self.authenticated_body(op, &payload) else {
                    return write_reply(c, ST_DENIED, &[]);
                };
                match CheckpointBody::decode(body) {
                    Err(_) => write_reply(c, ST_INVALID, &[]),
                    Ok(b) => {
                        if self
                            .auth
                            .is_some_and(|a| a.store_id.is_some_and(|s| s != b.store_id))
                        {
                            return write_reply(c, ST_DENIED, &[]);
                        }
                        match self.publish(&b) {
                            Ok(seq) => write_reply(c, ST_OK, &seq.to_le_bytes()),
                            Err(e) => write_reply(c, status_of(e), &[]),
                        }
                    }
                }
            }
            OP_NEWEST => {
                if !self.peer_allowed(uid, false) {
                    return write_reply(c, ST_DENIED, &[]);
                }
                match <[u8; 16]>::try_from(payload.as_slice()) {
                    Err(_) => write_reply(c, ST_INVALID, &[]),
                    Ok(id) => match self.newest(id) {
                        Ok(Some(s)) => write_reply(c, ST_OK, &s.object()),
                        Ok(None) => write_reply(c, ST_OK, &[]),
                        Err(e) => write_reply(c, status_of(e), &[]),
                    },
                }
            }
            _ => write_reply(c, ST_INVALID, &[]),
        }
    }

    /// Serves one request per connection until the listener fails. The caller
    /// binds the socket 0600 with `ccsd_peercred::bind_private`.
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
