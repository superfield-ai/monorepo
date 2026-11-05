//! Large worker payloads streamed to the API server under the claim token (`docs/design/scheduler.md`,
//! "Worker payload handoff").
//!
//! A worker holds no database credentials (WORKER-P-001), and a queue row carries opaque references only
//! (TQ-P-002), so a file a worker makes reaches the API server through one streamed `worker.payload` call. The
//! task row never holds the bytes: the app stores them through its [`PayloadSink`], and `complete` stays small.
//!
//! Stream layout (integers big-endian):
//!
//! ```text
//! body = header_len:u32 | header (JSON, at most MAX_HEADER bytes) | payload bytes until the stream ends
//! header = { tenant, agent_type, worker_id, incarnation, task_id, token, name, length, sha256 }
//! ```
//!
//! The sink sees one [`PayloadSink::begin`], then writes of at most [`melt_quic::STREAM_CHUNK`] bytes, then exactly
//! one of [`PayloadUpload::commit`] or [`PayloadUpload::abort`]. Bytes are visible to the app only after commit.
//! [`PayloadSink::discard_uncommitted`] runs before the API server serves, so a crash mid-stream leaves nothing.
//!
//! The other direction, `worker.payload_read`, streams a stored payload from the API server to the worker that
//! holds the live claim of the task. The request is small and buffered. The response is streamed:
//!
//! ```text
//! request  = { tenant, agent_type, worker_id, incarnation, task_id, token, name, sha256? }   (JSON)
//! response = header_len:u32 | header (JSON, at most MAX_HEADER bytes) | payload bytes until the stream ends
//! header   = { name, length, sha256 }
//! ```
//!
//! The app serves the bytes through its [`PayloadSource`]. A refusal is a JSON reply before any byte is sent. A
//! stream whose bytes do not match the header's length and SHA-256, or whose claim is lost mid-stream, is reset:
//! the worker's read fails and it must discard what it got.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Largest header frame the API server reads.
pub const MAX_HEADER: usize = 4096;
/// Default bound on one payload's declared and counted length.
pub const DEFAULT_MAX_PAYLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Default count of body bytes between two claim re-checks.
pub const DEFAULT_RECHECK_BYTES: u64 = 1024 * 1024;
/// Default cap on payload streams open at once on one API server.
pub const DEFAULT_MAX_PAYLOAD_STREAMS: usize = 8;

/// Limits the API server applies to `worker.payload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadLimits {
    /// A declared length over this is refused with 413 before any body byte is read. Counted bytes over it, or
    /// over the declared length, stop the stream.
    pub max_bytes: u64,
    /// The claim token is proven again after every `recheck_bytes` body bytes and once after the last byte.
    pub recheck_bytes: u64,
    /// Payload streams open at once. One more is refused with 503 `payload_streams_busy`.
    pub max_streams: usize,
}

impl Default for PayloadLimits {
    fn default() -> Self {
        PayloadLimits {
            max_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            recheck_bytes: DEFAULT_RECHECK_BYTES,
            max_streams: DEFAULT_MAX_PAYLOAD_STREAMS,
        }
    }
}

/// Which stored payload a stream fills: one name per task. A task's payload is committed at most once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PayloadKey {
    pub tenant: String,
    pub agent_type: String,
    pub task_id: String,
    /// The app's label for this payload, such as `document`. `[a-z0-9][a-z0-9_.-]{0,63}`.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// A payload under this key was already committed. Its bytes are unchanged.
    AlreadyCommitted,
    Io(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::AlreadyCommitted => write!(f, "payload already committed"),
            SinkError::Io(m) => write!(f, "payload sink: {m}"),
        }
    }
}

impl std::error::Error for SinkError {}

impl From<std::io::Error> for SinkError {
    fn from(e: std::io::Error) -> Self {
        SinkError::Io(e.to_string())
    }
}

/// Where an app keeps worker payloads. The app implements it. Melt never chooses the storage.
pub trait PayloadSink: Send + Sync {
    /// Start staging a payload. Nothing is visible under `key` until the upload commits.
    fn begin(&self, key: &PayloadKey) -> Result<Box<dyn PayloadUpload>, SinkError>;
    /// Whether a payload was committed under `key`.
    fn is_committed(&self, key: &PayloadKey) -> Result<bool, SinkError>;
    /// Remove every staged and uncommitted payload, such as one left by a crash mid-stream. Returns how many.
    fn discard_uncommitted(&self) -> Result<u64, SinkError>;
}

/// One staged payload. Exactly one of `commit` or `abort` ends it.
pub trait PayloadUpload: Send {
    /// Append one chunk, at most [`melt_quic::STREAM_CHUNK`] bytes.
    fn write(&mut self, chunk: &[u8]) -> Result<(), SinkError>;
    /// Make the payload visible under its key, atomically. [`SinkError::AlreadyCommitted`] if one is there.
    fn commit(self: Box<Self>) -> Result<(), SinkError>;
    /// Drop the staged bytes.
    fn abort(self: Box<Self>);
}

/// One stored payload as a [`PayloadSource`] serves it: the length and SHA-256 it declares before the first byte,
/// and the bytes. The API server checks the bytes against both as they stream.
pub struct StoredPayload {
    pub length: u64,
    /// 64 lowercase hex characters.
    pub sha256: String,
    pub body: Box<dyn Read + Send>,
}

/// Where an app serves payloads to workers from (`worker.payload_read`). The app implements it, and decides which
/// bytes a task may read: the key names the task whose live claim the worker proved, and the name it asked for.
pub trait PayloadSource: Send + Sync {
    /// The payload the app gives task `key.task_id` under `key.name`, or `None` when there is none.
    fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError>;
}

/// Payload names a sink can use as a path segment.
pub fn valid_payload_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.' | b'-')
        })
}

fn valid_task_segment(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 64
        && task_id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

/// The reference sink: staged bytes in `<root>/staging`, committed payloads at `<root>/committed/<task>/<name>`.
/// A commit is a hard link, which refuses an existing target, so a second commit never replaces the first.
pub struct FsPayloadSink {
    root: PathBuf,
    seq: AtomicU64,
}

impl FsPayloadSink {
    pub fn new(root: impl Into<PathBuf>) -> Result<FsPayloadSink, SinkError> {
        let root = root.into();
        fs::create_dir_all(root.join("staging"))?;
        fs::create_dir_all(root.join("committed"))?;
        Ok(FsPayloadSink {
            root,
            seq: AtomicU64::new(0),
        })
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root.join("staging")
    }

    /// Where a committed payload lives. It exists only after commit.
    pub fn committed_path(&self, key: &PayloadKey) -> PathBuf {
        self.root
            .join("committed")
            .join(&key.task_id)
            .join(&key.name)
    }

    /// Bytes staged and not yet committed or aborted.
    pub fn staged_bytes(&self) -> u64 {
        fs::read_dir(self.staging_dir())
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0)
    }

    fn check(key: &PayloadKey) -> Result<(), SinkError> {
        if !valid_task_segment(&key.task_id) || !valid_payload_name(&key.name) {
            return Err(SinkError::Io("bad payload key".into()));
        }
        Ok(())
    }
}

struct FsUpload {
    file: File,
    staged: PathBuf,
    target: PathBuf,
}

impl PayloadSink for FsPayloadSink {
    fn begin(&self, key: &PayloadKey) -> Result<Box<dyn PayloadUpload>, SinkError> {
        Self::check(key)?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staged = self.staging_dir().join(format!(
            "{}.{}.{}.{}.{}",
            key.task_id,
            key.name,
            std::process::id(),
            nanos,
            self.seq.fetch_add(1, Ordering::SeqCst)
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        Ok(Box::new(FsUpload {
            file,
            staged,
            target: self.committed_path(key),
        }))
    }

    fn is_committed(&self, key: &PayloadKey) -> Result<bool, SinkError> {
        Self::check(key)?;
        Ok(self.committed_path(key).exists())
    }

    fn discard_uncommitted(&self) -> Result<u64, SinkError> {
        let mut removed = 0;
        for entry in fs::read_dir(self.staging_dir())? {
            let entry = entry?;
            fs::remove_file(entry.path())?;
            removed += 1;
        }
        Ok(removed)
    }
}

/// The reference source serves what the reference sink committed: `<root>/committed/<task>/<name>`. It hashes the
/// file once to declare its SHA-256, then opens it again for the bytes. A file changed between the two fails the
/// read at the API server's hash check.
impl PayloadSource for FsPayloadSink {
    fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
        Self::check(key)?;
        let path = self.committed_path(key);
        let mut file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        let mut buf = vec![0u8; melt_quic::STREAM_CHUNK];
        let mut length = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            length += n as u64;
            sha2::Digest::update(&mut hasher, &buf[..n]);
        }
        let sha256 = sha2::Digest::finalize(hasher)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok(Some(StoredPayload {
            length,
            sha256,
            body: Box::new(File::open(&path)?),
        }))
    }
}

impl PayloadUpload for FsUpload {
    fn write(&mut self, chunk: &[u8]) -> Result<(), SinkError> {
        self.file.write_all(chunk)?;
        Ok(())
    }

    fn commit(self: Box<Self>) -> Result<(), SinkError> {
        let FsUpload {
            file,
            staged,
            target,
        } = *self;
        let result = (|| {
            file.sync_all()?;
            drop(file);
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir)?;
            }
            match fs::hard_link(&staged, &target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(SinkError::AlreadyCommitted)
                }
                Err(e) => return Err(e.into()),
            }
            if let Some(dir) = target.parent() {
                let _ = File::open(dir).and_then(|d| d.sync_all());
            }
            Ok(())
        })();
        let _ = fs::remove_file(&staged);
        result
    }

    fn abort(self: Box<Self>) {
        let staged = self.staged.clone();
        drop(self);
        let _ = fs::remove_file(staged);
    }
}

/// Encode the header frame of a `worker.payload` body.
pub fn encode_header(header: &serde_json::Value) -> Vec<u8> {
    let json = header.to_string().into_bytes();
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out
}

/// True when `path` holds no file.
pub fn dir_is_empty(path: &Path) -> bool {
    fs::read_dir(path)
        .map(|mut it| it.next().is_none())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> PayloadKey {
        PayloadKey {
            tenant: "t".into(),
            agent_type: "coder".into(),
            task_id: "550e8400-e29b-41d4-a716-446655440000".into(),
            name: name.into(),
        }
    }

    fn root(tag: &str) -> PathBuf {
        let parent = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp")))
            .unwrap_or_else(std::env::temp_dir);
        parent.join(format!("melt-queue-sink-{tag}-{}", std::process::id()))
    }

    #[test]
    fn names_are_path_safe() {
        for good in ["document", "a", "doc.v2", "x_y-z", "0"] {
            assert!(valid_payload_name(good), "{good}");
        }
        for bad in ["", ".hidden", "../x", "a/b", "Doc", &"a".repeat(65), "-x"] {
            assert!(!valid_payload_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_commit_is_visible_once_and_an_abort_leaves_nothing() {
        let dir = root("unit");
        let _ = fs::remove_dir_all(&dir);
        let sink = FsPayloadSink::new(&dir).unwrap();
        let mut up = sink.begin(&key("doc")).unwrap();
        up.write(b"hello").unwrap();
        assert!(!sink.is_committed(&key("doc")).unwrap());
        up.commit().unwrap();
        assert_eq!(
            fs::read(sink.committed_path(&key("doc"))).unwrap(),
            b"hello"
        );
        let mut again = sink.begin(&key("doc")).unwrap();
        again.write(b"other").unwrap();
        assert_eq!(again.commit(), Err(SinkError::AlreadyCommitted));
        assert_eq!(
            fs::read(sink.committed_path(&key("doc"))).unwrap(),
            b"hello"
        );
        let mut dropped = sink.begin(&key("other")).unwrap();
        dropped.write(b"x").unwrap();
        dropped.abort();
        assert!(dir_is_empty(&sink.staging_dir()));
        let mut left = sink.begin(&key("left")).unwrap();
        left.write(b"crash").unwrap();
        std::mem::forget(left);
        assert_eq!(sink.discard_uncommitted().unwrap(), 1);
        assert!(dir_is_empty(&sink.staging_dir()));
        let _ = fs::remove_dir_all(&dir);
    }
}
