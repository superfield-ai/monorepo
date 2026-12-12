//! The external checkpoint (ADR 0031, ADR 0005, ADR 0010).
//!
//! A checkpoint is a short signed record that the store publishes after every
//! vault commit. It is signed by the verifier's key, not core's, and retained
//! outside the host's trust: a restore reads the newest one to prove that the
//! backup is not older than what the store last committed. Core defines the
//! record, the [`CheckpointStore`] interface, the socket client and the
//! framing. The signing service and its sink live in `ccsd-audit`.
//!
//! Each checkpoint names its predecessor's hash, so the retained list is one
//! chain. The service also keeps the live head (sequence and hash) in a
//! directory the sink cannot write. A sink that was put back to an older state
//! shows a shorter chain than the head says, and the service refuses it as
//! stale. Nothing here claims freshness when no checkpoint is reachable.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};

use crate::codec::{self, CodecError, Fields};

pub const CHECKPOINT_VERSION: u64 = 1;
pub const CHECKPOINT_DOMAIN: &[u8] = b"ccsd-checkpoint-v1\0";
pub const MAX_CHECKPOINT_BYTES: usize = 512;
/// The framed request and reply payload bound of the socket pair.
pub const MAX_FRAME: usize = 1024;

/// What a commit publishes. The service adds the sequence and the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointBody {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub vault_counter: u64,
    pub manifest_hash: [u8; 32],
    /// Hash of the governing policy bytes, zeros when there is none.
    pub policy_hash: [u8; 32],
    /// Hash of the roster bytes, zeros when the store has no roster.
    pub roster_hash: [u8; 32],
    pub audit_seq: u64,
    pub audit_head: [u8; 32],
}

impl CheckpointBody {
    pub fn encode(&self) -> Vec<u8> {
        codec::encode(&codec::array(self.fields(0, &[0; 32])))
    }

    fn fields(&self, seq: u64, prev: &[u8; 32]) -> Vec<ciborium::Value> {
        vec![
            codec::uint(CHECKPOINT_VERSION),
            codec::uint(seq),
            codec::bytes(prev),
            codec::bytes(&self.store_id),
            codec::uint(self.incarnation),
            codec::uint(self.vault_counter),
            codec::bytes(&self.manifest_hash),
            codec::bytes(&self.policy_hash),
            codec::bytes(&self.roster_hash),
            codec::uint(self.audit_seq),
            codec::bytes(&self.audit_head),
        ]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let c = Checkpoint::decode(bytes)?;
        if c.seq != 0 || c.prev != [0; 32] {
            return Err(CodecError::Shape);
        }
        Ok(c.body)
    }
}

/// A published checkpoint: the body, its place in the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// 1 for the first checkpoint of a store, then one more each time.
    pub seq: u64,
    /// The hash of the previous signed checkpoint, zeros for the first.
    pub prev: [u8; 32],
    pub body: CheckpointBody,
}

impl Checkpoint {
    pub fn encode(&self) -> Vec<u8> {
        codec::encode(&codec::array(self.body.fields(self.seq, &self.prev)))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let value = codec::decode_canonical(bytes, MAX_CHECKPOINT_BYTES)?;
        let mut f = Fields::new(&value)?;
        if f.u64()? != CHECKPOINT_VERSION {
            return Err(CodecError::Shape);
        }
        let c = Checkpoint {
            seq: f.u64()?,
            prev: f.fixed()?,
            body: CheckpointBody {
                store_id: f.fixed()?,
                incarnation: f.u64()?,
                vault_counter: f.u64()?,
                manifest_hash: f.fixed()?,
                policy_hash: f.fixed()?,
                roster_hash: f.fixed()?,
                audit_seq: f.u64()?,
                audit_head: f.fixed()?,
            },
        };
        f.finish()?;
        Ok(c)
    }
}

/// The domain of a publisher's signature over a [`CheckpointBody`] (ADR 0031,
/// publisher authentication). It differs from [`CHECKPOINT_DOMAIN`], so a
/// publisher signature is never a checkpoint signature.
pub const PUBLISH_DOMAIN: &[u8] = b"ccsd-checkpoint-publish-v1\0";

fn publish_input(body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(PUBLISH_DOMAIN.len() + body.len());
    v.extend_from_slice(PUBLISH_DOMAIN);
    v.extend_from_slice(body);
    v
}

/// Checks a publisher's signature over the encoded body against the pinned key.
pub fn verify_publish(public: &[u8; 32], body: &[u8], signature: &[u8; 64]) -> bool {
    UnparsedPublicKey::new(&ED25519, public)
        .verify(&publish_input(body), signature)
        .is_ok()
}

fn signed_input(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(CHECKPOINT_DOMAIN.len() + bytes.len());
    v.extend_from_slice(CHECKPOINT_DOMAIN);
    v.extend_from_slice(bytes);
    v
}

/// Checkpoint bytes and the verifier's Ed25519 signature over
/// [`CHECKPOINT_DOMAIN`] and the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedCheckpoint {
    pub bytes: Vec<u8>,
    pub signature: [u8; 64],
}

impl SignedCheckpoint {
    /// The sink object: the bytes then the signature.
    pub fn object(&self) -> Vec<u8> {
        let mut v = self.bytes.clone();
        v.extend_from_slice(&self.signature);
        v
    }

    pub fn from_object(o: &[u8]) -> Option<Self> {
        let at = o.len().checked_sub(64)?;
        Some(Self {
            bytes: o[..at].to_vec(),
            signature: o[at..].try_into().ok()?,
        })
    }

    /// The hash the next checkpoint names as `prev`.
    pub fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(&self.bytes);
        h.update(self.signature);
        h.finalize().into()
    }

    pub fn verify(&self, public: &[u8; 32]) -> bool {
        UnparsedPublicKey::new(&ED25519, public)
            .verify(&signed_input(&self.bytes), &self.signature)
            .is_ok()
    }

    pub fn checkpoint(&self) -> Result<Checkpoint, CodecError> {
        Checkpoint::decode(&self.bytes)
    }
}

/// The verifier's checkpoint signing key. Core never holds it.
pub struct CheckpointSigner {
    pair: Ed25519KeyPair,
}

impl CheckpointSigner {
    pub fn from_seed(seed: &[u8; 32]) -> Result<Self, CheckpointError> {
        let pair =
            Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| CheckpointError::Invalid)?;
        Ok(Self { pair })
    }

    pub fn public_key(&self) -> [u8; 32] {
        let mut k = [0u8; 32];
        k.copy_from_slice(self.pair.public_key().as_ref());
        k
    }

    /// Signs the encoded body as its publisher (core's key, not the verifier's).
    pub fn sign_publish(&self, body: &[u8]) -> [u8; 64] {
        let mut signature = [0u8; 64];
        signature.copy_from_slice(self.pair.sign(&publish_input(body)).as_ref());
        signature
    }

    pub fn sign(&self, c: &Checkpoint) -> SignedCheckpoint {
        let bytes = c.encode();
        let sig = self.pair.sign(&signed_input(&bytes));
        let mut signature = [0u8; 64];
        signature.copy_from_slice(sig.as_ref());
        SignedCheckpoint { bytes, signature }
    }
}

/// Loads core's publisher key from a seed file: 64 hex digits, the file not
/// readable by group or other. Hardened configurations require it (ADR 0031).
pub fn load_publisher_signer(path: &Path) -> Result<CheckpointSigner, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} must not be readable by others (0600)",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let t = text.trim();
    let bad = || format!("{} must hold 64 hex digits", path.display());
    if t.len() != 64 || !t.is_ascii() {
        return Err(bad());
    }
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    CheckpointSigner::from_seed(&seed).map_err(|_| bad())
}

/// Why a checkpoint call failed. Each one refuses a hardened restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointError {
    /// The store or the service could not be reached.
    Unavailable,
    /// The retained list is shorter than the live head: an older state was put
    /// back, or retained checkpoints were removed.
    Stale,
    /// A retained object is forged, reordered, for another store, or the chain
    /// does not link.
    Invalid,
}

/// Where checkpoints are retained and read back. An implementation signs with
/// the verifier's key and never lets a retained checkpoint change.
pub trait CheckpointStore: Send + Sync {
    /// Retains a checkpoint for `body` and returns its sequence.
    fn publish(&self, body: &CheckpointBody) -> Result<u64, CheckpointError>;
    /// The newest checkpoint of `store_id`, checked against the live head.
    /// `Ok(None)` is a store that never published.
    fn newest(&self, store_id: [u8; 16]) -> Result<Option<SignedCheckpoint>, CheckpointError>;
}

/// The configuration that turns checkpoints on.
#[derive(Clone)]
pub struct CheckpointSetup {
    pub store: Arc<dyn CheckpointStore>,
    /// The verifier's pinned public key. Core checks every checkpoint it reads.
    pub verifier_key: [u8; 32],
    /// Hardened: a restore takes freshness from the store only. A caller
    /// supplied counter and `DevelopmentReset` are refused.
    pub hardened: bool,
}

impl std::fmt::Debug for CheckpointSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointSetup")
            .field("hardened", &self.hardened)
            .finish_non_exhaustive()
    }
}

impl CheckpointSetup {
    /// The newest checkpoint of `store_id`, signature and store checked here.
    pub fn newest_verified(
        &self,
        store_id: [u8; 16],
    ) -> Result<Option<Checkpoint>, CheckpointError> {
        let Some(s) = self.store.newest(store_id)? else {
            return Ok(None);
        };
        if !s.verify(&self.verifier_key) {
            return Err(CheckpointError::Invalid);
        }
        let c = s.checkpoint().map_err(|_| CheckpointError::Invalid)?;
        if c.body.store_id != store_id || c.seq == 0 {
            return Err(CheckpointError::Invalid);
        }
        Ok(Some(c))
    }
}

pub const OP_PUBLISH: u8 = 1;
pub const OP_NEWEST: u8 = 2;
/// A publish with the publisher's signature: the encoded body then 64 bytes.
pub const OP_PUBLISH_SIGNED: u8 = 3;
pub const ST_OK: u8 = 0;
pub const ST_STALE: u8 = 1;
pub const ST_INVALID: u8 = 2;
pub const ST_UNAVAILABLE: u8 = 3;
/// The peer is not the configured core UID, or the publish is unsigned or
/// signed by a key that is not pinned. Nothing was retained.
pub const ST_DENIED: u8 = 4;

pub fn status_of(e: CheckpointError) -> u8 {
    match e {
        CheckpointError::Stale => ST_STALE,
        CheckpointError::Invalid => ST_INVALID,
        CheckpointError::Unavailable => ST_UNAVAILABLE,
    }
}

/// Reads one request: an op byte, a u32 length and the payload.
pub fn read_request(c: &mut UnixStream) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    c.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0u8; len];
    c.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// Writes one reply: a status byte, a u32 length and the payload.
pub fn write_reply(c: &mut UnixStream, status: u8, payload: &[u8]) -> io::Result<()> {
    c.write_all(&[status])?;
    c.write_all(&(payload.len() as u32).to_le_bytes())?;
    c.write_all(payload)
}

/// A [`CheckpointStore`] reached over a Unix socket (`ccsd-checkpoint-store`).
/// One request per connection, with a read and write deadline. A service that
/// is down or silent is [`CheckpointError::Unavailable`].
pub struct RemoteCheckpointStore {
    socket: PathBuf,
    /// Core's publisher key. With it every publish is signed.
    publisher: Option<Arc<CheckpointSigner>>,
    /// The service's UID. With it nothing is sent to a socket the kernel says
    /// another UID listens on (review of 11 December 2026, finding C3).
    peer_uid: Option<u32>,
}

const DEADLINE: Duration = Duration::from_secs(5);

impl RemoteCheckpointStore {
    pub fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
            publisher: None,
            peer_uid: None,
        }
    }

    /// Talks only to a service whose kernel-reported UID is `uid`. A socket
    /// held by any other UID is [`CheckpointError::Invalid`] and is sent
    /// nothing.
    pub fn with_peer_uid(mut self, uid: u32) -> Self {
        self.peer_uid = Some(uid);
        self
    }

    /// Signs every publish with `signer`, the key the service pins.
    pub fn with_publisher(mut self, signer: Arc<CheckpointSigner>) -> Self {
        self.publisher = Some(signer);
        self
    }

    fn call(&self, op: u8, payload: &[u8]) -> Result<Vec<u8>, CheckpointError> {
        let un = |_| CheckpointError::Unavailable;
        let mut c = UnixStream::connect(&self.socket).map_err(un)?;
        if let Some(want) = self.peer_uid {
            match ccsd_peercred::peer_credentials(&c) {
                Ok(p) if p.uid == want => {}
                _ => return Err(CheckpointError::Invalid),
            }
        }
        c.set_read_timeout(Some(DEADLINE)).map_err(un)?;
        c.set_write_timeout(Some(DEADLINE)).map_err(un)?;
        let mut req = vec![op];
        req.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        req.extend_from_slice(payload);
        c.write_all(&req).map_err(un)?;
        let mut head = [0u8; 5];
        c.read_exact(&mut head).map_err(un)?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(CheckpointError::Invalid);
        }
        let mut body = vec![0u8; len];
        c.read_exact(&mut body).map_err(un)?;
        match head[0] {
            ST_OK => Ok(body),
            ST_STALE => Err(CheckpointError::Stale),
            ST_INVALID | ST_DENIED => Err(CheckpointError::Invalid),
            _ => Err(CheckpointError::Unavailable),
        }
    }
}

impl CheckpointStore for RemoteCheckpointStore {
    fn publish(&self, body: &CheckpointBody) -> Result<u64, CheckpointError> {
        let enc = body.encode();
        let r = match &self.publisher {
            None => self.call(OP_PUBLISH, &enc)?,
            Some(s) => {
                let mut p = enc.clone();
                p.extend_from_slice(&s.sign_publish(&enc));
                self.call(OP_PUBLISH_SIGNED, &p)?
            }
        };
        Ok(u64::from_le_bytes(
            r.try_into().map_err(|_| CheckpointError::Invalid)?,
        ))
    }

    fn newest(&self, store_id: [u8; 16]) -> Result<Option<SignedCheckpoint>, CheckpointError> {
        let r = self.call(OP_NEWEST, &store_id)?;
        if r.is_empty() {
            return Ok(None);
        }
        SignedCheckpoint::from_object(&r)
            .map(Some)
            .ok_or(CheckpointError::Invalid)
    }
}

/// Hash of `bytes`, or zeros for none. Used for the policy and roster hashes.
pub fn hash_or_zero(bytes: Option<&[u8]>) -> [u8; 32] {
    bytes.map_or([0; 32], |b| Sha256::digest(b).into())
}
