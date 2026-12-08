// store.rs — the per-org, content-addressed chunk store and the snapshot manifest.
//
// Hashing is `sha2`, already a dependency of fastenv ("Buy versus build", step 5). The store
// itself is built: it holds state and carries the tenancy rule (steps 1 and 2).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

/// Open for reading, refusing a symlink at the final component (`O_NOFOLLOW`).
pub fn open_nofollow(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{SnapshotError, CHUNK_BYTES};

/// The address of an all-zero chunk. No file is stored for it: a zero chunk is a hole.
pub const ZERO_ADDR: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Whether identical chunks share one file. `Disabled` exists only for the defeat run that proves
/// the storage ratio test would fail without sharing. It is never selected by the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sharing {
    Shared,
    Disabled,
}

static NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Owner {
    org: String,
    canary: String,
}

/// One org's chunk store: `<dir>/OWNER` and `<dir>/<aa>/<rest of the address>`, files mode 0400.
#[derive(Debug)]
pub struct ChunkStore {
    dir: PathBuf,
    sharing: Sharing,
}

impl ChunkStore {
    /// Open the org's store, creating it on first use. It refuses a store that is a symlink or
    /// whose `OWNER` record names another org or canary, so pointing org B at org A's store is
    /// refused here, before any chunk is read.
    pub fn open(dir: &Path, org: &str, canary: &str) -> Result<Self, SnapshotError> {
        Self::open_with(dir, org, canary, Sharing::Shared)
    }

    /// `Sharing::Disabled` exists for the defeat run only.
    #[doc(hidden)]
    pub fn open_with(
        dir: &Path,
        org: &str,
        canary: &str,
        sharing: Sharing,
    ) -> Result<Self, SnapshotError> {
        let want = Owner {
            org: org.to_string(),
            canary: canary.to_string(),
        };
        match fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(SnapshotError::StoreForeign)
            }
            Ok(_) => {}
            Err(_) => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| SnapshotError::io("create the chunk store", e))?;
            }
        }
        let owner_path = dir.join("OWNER");
        let owner_bytes = open_nofollow(&owner_path).and_then(|mut f| {
            let mut b = Vec::new();
            f.read_to_end(&mut b).map(|_| b)
        });
        match owner_bytes {
            Ok(bytes) => {
                let have: Owner =
                    serde_json::from_slice(&bytes).map_err(|_| SnapshotError::StoreForeign)?;
                if have != want {
                    return Err(SnapshotError::StoreForeign);
                }
            }
            Err(_) => {
                // A directory that already holds anything but a missing OWNER is not adopted.
                let empty = fs::read_dir(dir)
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(false);
                if !empty {
                    return Err(SnapshotError::StoreForeign);
                }
                let mut f = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&owner_path)
                    .map_err(|e| SnapshotError::io("write the store owner", e))?;
                f.write_all(&serde_json::to_vec(&want).expect("owner json"))?;
                f.sync_all()?;
            }
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            sharing,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn chunk_path(&self, addr: &str) -> Option<PathBuf> {
        let ok = addr.len() == 64
            && addr
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        ok.then(|| self.dir.join(&addr[..2]).join(&addr[2..]))
    }

    /// Store one chunk and return its address. Returns `(address, newly_written)`.
    pub fn put(&self, bytes: &[u8]) -> Result<(String, bool), SnapshotError> {
        if bytes.iter().all(|&b| b == 0) {
            return Ok((ZERO_ADDR.to_string(), false));
        }
        let mut h = Sha256::new();
        if self.sharing == Sharing::Disabled {
            h.update(b"no-sharing");
            h.update(NONCE.fetch_add(1, Ordering::Relaxed).to_be_bytes());
            h.update(std::process::id().to_be_bytes());
        }
        h.update(bytes);
        let addr = hex::encode(h.finalize());
        let path = self.chunk_path(&addr).expect("a sha256 hex address");
        let shard = path.parent().expect("shard dir");
        match fs::symlink_metadata(shard) {
            Ok(m) if !m.is_dir() => return Err(SnapshotError::StoreForeign),
            Ok(_) => {}
            Err(_) => match fs::DirBuilder::new().mode(0o700).create(shard) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(SnapshotError::io("create a shard", e)),
            },
        }
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => return Ok((addr, false)),
            Ok(_) => return Err(SnapshotError::StoreForeign),
            Err(_) => {}
        }
        let tmp = shard.join(format!(
            ".tmp.{}.{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o400)
            .open(&tmp)
            .map_err(|e| SnapshotError::io("write a chunk", e))?;
        f.write_all(bytes)?;
        // Durable before the manifest names it: a crash must not leave a named, empty chunk.
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &path).map_err(|e| SnapshotError::io("publish a chunk", e))?;
        Ok((addr, true))
    }

    /// Read one chunk. A missing chunk, an invalid address and an address of another org's store
    /// all give the same `ChunkUnavailable`, by the same code path (one failed open).
    pub fn get(&self, addr: &str) -> Result<Vec<u8>, SnapshotError> {
        if addr == ZERO_ADDR {
            return Ok(vec![0u8; CHUNK_BYTES]);
        }
        let path = self.chunk_path(addr).unwrap_or_else(|| self.dir.join("-"));
        let mut f = open_nofollow(&path).map_err(|_| SnapshotError::ChunkUnavailable)?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes)
            .map_err(|_| SnapshotError::ChunkUnavailable)?;
        if self.sharing == Sharing::Shared && hex::encode(Sha256::digest(&bytes)) != addr {
            return Err(SnapshotError::ChunkCorrupt);
        }
        Ok(bytes)
    }

    /// Cut a stream into chunks and store each. Returns the part record and the counts of chunks
    /// written new and chunks that already existed.
    pub fn ingest(
        &self,
        name: &str,
        r: &mut impl Read,
    ) -> Result<(PartRecord, u64, u64), SnapshotError> {
        let mut buf = vec![0u8; CHUNK_BYTES];
        let (mut len, mut new, mut reused) = (0u64, 0u64, 0u64);
        let mut chunks = String::new();
        loop {
            let mut n = 0;
            while n < buf.len() {
                let k = r.read(&mut buf[n..])?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            if n == 0 {
                break;
            }
            let (addr, fresh) = self.put(&buf[..n])?;
            chunks.push_str(&addr);
            len += n as u64;
            if fresh {
                new += 1;
            } else {
                reused += 1;
            }
            if n < buf.len() {
                break;
            }
        }
        Ok((
            PartRecord {
                name: name.to_string(),
                len,
                chunks,
            },
            new,
            reused,
        ))
    }

    /// Write the stream of one part to `out`, verifying every chunk. A zero chunk becomes a hole.
    pub fn restore(&self, part: &PartRecord, out: &mut File) -> Result<(), SnapshotError> {
        let mut left = part.len;
        out.set_len(part.len)?;
        let mut off = 0u64;
        for addr in part.addresses()? {
            let want = left.min(CHUNK_BYTES as u64);
            if want == 0 {
                return Err(SnapshotError::ManifestInvalid);
            }
            if addr != ZERO_ADDR {
                let bytes = self.get(addr)?;
                if bytes.len() as u64 != want {
                    return Err(SnapshotError::ChunkCorrupt);
                }
                use std::os::unix::fs::FileExt;
                out.write_all_at(&bytes, off)?;
            }
            off += want;
            left -= want;
        }
        if left != 0 {
            return Err(SnapshotError::ManifestInvalid);
        }
        Ok(())
    }
}

/// One stored byte stream: its length and the concatenated 64-hex addresses of its chunks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartRecord {
    pub name: String,
    pub len: u64,
    pub chunks: String,
}

impl PartRecord {
    pub fn addresses(&self) -> Result<Vec<&str>, SnapshotError> {
        if !self.chunks.len().is_multiple_of(64)
            || self.chunks.len() / 64 != (self.len as usize).div_ceil(CHUNK_BYTES)
        {
            return Err(SnapshotError::ManifestInvalid);
        }
        Ok((0..self.chunks.len() / 64)
            .map(|i| &self.chunks[i * 64..(i + 1) * 64])
            .collect())
    }
}

/// A snapshot: which org and boot it belongs to, and the parts it is made of. `digest` covers
/// every other field, so a damaged or hand-edited manifest is refused.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub org: String,
    pub canary: String,
    pub generation: u64,
    pub chunk_bytes: u64,
    pub parts: Vec<PartRecord>,
    pub digest: String,
}

impl Manifest {
    pub fn new(org: &str, canary: &str, generation: u64, parts: Vec<PartRecord>) -> Self {
        let mut m = Self {
            org: org.to_string(),
            canary: canary.to_string(),
            generation,
            chunk_bytes: CHUNK_BYTES as u64,
            parts,
            digest: String::new(),
        };
        m.digest = m.compute_digest();
        m
    }

    fn compute_digest(&self) -> String {
        let mut h = Sha256::new();
        for s in [&self.org, &self.canary] {
            h.update((s.len() as u64).to_be_bytes());
            h.update(s.as_bytes());
        }
        h.update(self.generation.to_be_bytes());
        h.update(self.chunk_bytes.to_be_bytes());
        for p in &self.parts {
            h.update((p.name.len() as u64).to_be_bytes());
            h.update(p.name.as_bytes());
            h.update(p.len.to_be_bytes());
            h.update((p.chunks.len() as u64).to_be_bytes());
            h.update(p.chunks.as_bytes());
        }
        hex::encode(h.finalize())
    }

    /// Write `<dir>/<name>.json` (0600), replacing it atomically.
    pub fn write(&self, dir: &Path, name: &str) -> Result<(), SnapshotError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| SnapshotError::io("create the manifest dir", e))?;
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec(self).expect("manifest json"))?;
        f.sync_all()?;
        fs::rename(&tmp, dir.join(format!("{name}.json")))?;
        Ok(())
    }

    /// Read and check a manifest. It must name this org and canary and carry a valid digest.
    pub fn read(dir: &Path, name: &str, org: &str, canary: &str) -> Result<Self, SnapshotError> {
        let bytes = fs::read(dir.join(format!("{name}.json")))
            .map_err(|_| SnapshotError::NoSnapshot { org: org.into() })?;
        let m: Manifest =
            serde_json::from_slice(&bytes).map_err(|_| SnapshotError::ManifestInvalid)?;
        if m.org != org
            || m.canary != canary
            || m.chunk_bytes != CHUNK_BYTES as u64
            || m.digest != m.compute_digest()
        {
            return Err(SnapshotError::ManifestInvalid);
        }
        Ok(m)
    }

    pub fn part(&self, name: &str) -> Result<&PartRecord, SnapshotError> {
        self.parts
            .iter()
            .find(|p| p.name == name)
            .ok_or(SnapshotError::ManifestInvalid)
    }
}

/// Physical bytes allocated under `dir`: 512-byte blocks the filesystem reports for every file
/// and directory, never the logical length. Sparse holes and shared content count once.
pub fn allocated_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    let m = fs::symlink_metadata(dir)?;
    total += m.blocks() * 512;
    if m.is_dir() {
        for e in fs::read_dir(dir)? {
            total += allocated_bytes(&e?.path())?;
        }
    }
    Ok(total)
}
