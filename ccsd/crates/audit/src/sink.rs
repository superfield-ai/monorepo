//! The sink interface, a write-once local sink and the socket pair that lets a
//! verifier in another process read it.
//!
//! The local sink has no overwrite, truncate or delete that works: the three
//! methods exist so the refusal is testable through the interface. On disk a
//! stream is a 0700 directory that is made 0500 between appends, and an
//! object is created exclusively and made 0400. A user other than the owner
//! (or root) is the stronger arrangement and is not probed here.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// One stream: a store, its incarnation and a stream epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub epoch: u64,
}

impl StreamId {
    fn dir_name(&self) -> String {
        format!(
            "{}-{:020}-{:020}",
            hex(&self.store_id),
            self.incarnation,
            self.epoch
        )
    }

    fn parse(name: &str) -> Option<Self> {
        let mut p = name.split('-');
        let store = unhex(p.next()?)?;
        let incarnation = p.next()?.parse().ok()?;
        let epoch = p.next()?.parse().ok()?;
        if p.next().is_some() {
            return None;
        }
        Some(StreamId {
            store_id: store.try_into().ok()?,
            incarnation,
            epoch,
        })
    }

    pub(crate) fn to_wire(self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[..16].copy_from_slice(&self.store_id);
        b[16..24].copy_from_slice(&self.incarnation.to_le_bytes());
        b[24..].copy_from_slice(&self.epoch.to_le_bytes());
        b
    }

    pub(crate) fn from_wire(b: &[u8]) -> Option<Self> {
        if b.len() != 32 {
            return None;
        }
        Some(StreamId {
            store_id: b[..16].try_into().ok()?,
            incarnation: u64::from_le_bytes(b[16..24].try_into().ok()?),
            epoch: u64::from_le_bytes(b[24..].try_into().ok()?),
        })
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// The object exists with other bytes, or the call asked to change one.
    Immutable,
    /// No such object.
    NotFound,
    /// Larger than the bound.
    TooLarge,
    Io(String),
}

impl From<io::Error> for SinkError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound {
            SinkError::NotFound
        } else {
            SinkError::Io(e.to_string())
        }
    }
}

pub const MAX_OBJECT_BYTES: usize = 2048;

/// Where retained records live. An implementation never lets a retained
/// object change.
pub trait AuditSink {
    /// Retains `bytes` at `(stream, sequence)`. The same bytes again are
    /// accepted (a retry). Other bytes are [`SinkError::Immutable`].
    fn append(&self, stream: StreamId, sequence: u64, bytes: &[u8]) -> Result<(), SinkError>;
    fn read(&self, stream: StreamId, sequence: u64) -> Result<Vec<u8>, SinkError>;
    /// The retained sequences of one stream, ascending.
    fn sequences(&self, stream: StreamId) -> Result<Vec<u64>, SinkError>;
    fn streams(&self) -> Result<Vec<StreamId>, SinkError>;
    /// Always [`SinkError::Immutable`] for a retained object.
    fn overwrite(&self, stream: StreamId, sequence: u64, bytes: &[u8]) -> Result<(), SinkError>;
    fn truncate(&self, stream: StreamId, sequence: u64, len: usize) -> Result<(), SinkError>;
    fn delete(&self, stream: StreamId, sequence: u64) -> Result<(), SinkError>;
}

/// A write-once sink in one directory the sink's own account owns (0700).
pub struct LocalSink {
    root: PathBuf,
}

impl LocalSink {
    /// Opens `root`, creating it 0700. Refuses a directory others can enter.
    pub fn open(root: &Path) -> Result<Self, SinkError> {
        if !root.exists() {
            fs::create_dir_all(root)?;
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        }
        if fs::metadata(root)?.permissions().mode() & 0o077 != 0 {
            return Err(SinkError::Io("sink directory must be 0700".into()));
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    fn stream_dir(&self, s: StreamId) -> PathBuf {
        self.root.join(s.dir_name())
    }

    fn object(&self, s: StreamId, seq: u64) -> PathBuf {
        self.stream_dir(s).join(format!("{seq:020}.rec"))
    }
}

impl AuditSink for LocalSink {
    fn append(&self, stream: StreamId, sequence: u64, bytes: &[u8]) -> Result<(), SinkError> {
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(SinkError::TooLarge);
        }
        let dir = self.stream_dir(stream);
        if !dir.exists() {
            fs::create_dir(&dir)?;
        }
        let path = self.object(stream, sequence);
        if let Ok(existing) = fs::read(&path) {
            return if existing == bytes {
                Ok(())
            } else {
                Err(SinkError::Immutable)
            };
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let r = (|| -> io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&path)?;
            f.write_all(bytes)?;
            f.sync_all()
        })();
        // Closed to change again whatever happened above.
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o500));
        r?;
        Ok(())
    }

    fn read(&self, stream: StreamId, sequence: u64) -> Result<Vec<u8>, SinkError> {
        Ok(fs::read(self.object(stream, sequence))?)
    }

    fn sequences(&self, stream: StreamId) -> Result<Vec<u64>, SinkError> {
        let mut out = BTreeSet::new();
        let dir = match fs::read_dir(self.stream_dir(stream)) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        for e in dir {
            let name = e?.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_suffix(".rec").and_then(|n| n.parse().ok()) {
                out.insert(n);
            }
        }
        Ok(out.into_iter().collect())
    }

    fn streams(&self) -> Result<Vec<StreamId>, SinkError> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.root)? {
            if let Some(s) = StreamId::parse(&e?.file_name().to_string_lossy()) {
                out.push(s);
            }
        }
        out.sort();
        Ok(out)
    }

    fn overwrite(&self, _: StreamId, _: u64, _: &[u8]) -> Result<(), SinkError> {
        Err(SinkError::Immutable)
    }

    fn truncate(&self, _: StreamId, _: u64, _: usize) -> Result<(), SinkError> {
        Err(SinkError::Immutable)
    }

    fn delete(&self, _: StreamId, _: u64) -> Result<(), SinkError> {
        Err(SinkError::Immutable)
    }
}

const OP_APPEND: u8 = 1;
const OP_READ: u8 = 2;
const OP_SEQUENCES: u8 = 3;
const OP_STREAMS: u8 = 4;
const OP_OVERWRITE: u8 = 5;
const OP_TRUNCATE: u8 = 6;
const OP_DELETE: u8 = 7;

const ST_OK: u8 = 0;
const ST_IMMUTABLE: u8 = 1;
const ST_NOT_FOUND: u8 = 2;
const ST_TOO_LARGE: u8 = 3;
const ST_IO: u8 = 4;
const ST_BAD_REQUEST: u8 = 5;

/// Request: op, 32 stream bytes, u64 sequence, u32 length, payload.
/// Reply: status, u32 length, payload.
fn read_request(c: &mut UnixStream) -> io::Result<(u8, Vec<u8>, u64, Vec<u8>)> {
    let mut head = [0u8; 1 + 32 + 8 + 4];
    c.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head[41..45].try_into().unwrap()) as usize;
    if len > MAX_OBJECT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0u8; len];
    c.read_exact(&mut payload)?;
    Ok((
        head[0],
        head[1..33].to_vec(),
        u64::from_le_bytes(head[33..41].try_into().unwrap()),
        payload,
    ))
}

fn reply(c: &mut UnixStream, status: u8, payload: &[u8]) -> io::Result<()> {
    c.write_all(&[status])?;
    c.write_all(&(payload.len() as u32).to_le_bytes())?;
    c.write_all(payload)
}

fn status_of(e: &SinkError) -> u8 {
    match e {
        SinkError::Immutable => ST_IMMUTABLE,
        SinkError::NotFound => ST_NOT_FOUND,
        SinkError::TooLarge => ST_TOO_LARGE,
        SinkError::Io(_) => ST_IO,
    }
}

/// Serves one [`AuditSink`] on a Unix socket, one request per connection.
pub struct SinkServer<S: AuditSink> {
    sink: S,
}

impl<S: AuditSink> SinkServer<S> {
    pub fn new(sink: S) -> Self {
        Self { sink }
    }

    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let (op, stream, seq, payload) = read_request(c)?;
        let Some(s) = StreamId::from_wire(&stream) else {
            return reply(c, ST_BAD_REQUEST, &[]);
        };
        let r: Result<Vec<u8>, SinkError> = match op {
            OP_APPEND => self.sink.append(s, seq, &payload).map(|_| vec![]),
            OP_READ => self.sink.read(s, seq),
            OP_SEQUENCES => self
                .sink
                .sequences(s)
                .map(|v| v.iter().flat_map(|n| n.to_le_bytes()).collect()),
            OP_STREAMS => self
                .sink
                .streams()
                .map(|v| v.iter().flat_map(|s| s.to_wire()).collect()),
            OP_OVERWRITE => self.sink.overwrite(s, seq, &payload).map(|_| vec![]),
            OP_TRUNCATE => self.sink.truncate(s, seq, payload.len()).map(|_| vec![]),
            OP_DELETE => self.sink.delete(s, seq).map(|_| vec![]),
            _ => return reply(c, ST_BAD_REQUEST, &[]),
        };
        match r {
            Ok(p) => reply(c, ST_OK, &p),
            Err(e) => reply(c, status_of(&e), &[]),
        }
    }

    /// Serves until the listener fails. The caller binds the socket 0600.
    pub fn serve(&self, listener: &UnixListener) -> io::Result<()> {
        for conn in listener.incoming() {
            let mut c = conn?;
            // One thread serves every peer, so a peer that stalls must not
            // hold it. (Review finding: an idle connection stopped retention.)
            let t = Some(std::time::Duration::from_secs(5));
            let _ = c.set_read_timeout(t);
            let _ = c.set_write_timeout(t);
            let _ = self.handle(&mut c);
        }
        Ok(())
    }
}

/// An [`AuditSink`] reached over a socket.
pub struct RemoteSink {
    socket: PathBuf,
}

impl RemoteSink {
    pub fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
        }
    }

    fn call(&self, op: u8, s: StreamId, seq: u64, payload: &[u8]) -> Result<Vec<u8>, SinkError> {
        let mut c = UnixStream::connect(&self.socket)?;
        let mut req = vec![op];
        req.extend_from_slice(&s.to_wire());
        req.extend_from_slice(&seq.to_le_bytes());
        req.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        req.extend_from_slice(payload);
        c.write_all(&req)?;
        let mut head = [0u8; 5];
        c.read_exact(&mut head)?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        if len > 1 << 20 {
            return Err(SinkError::TooLarge);
        }
        let mut body = vec![0u8; len];
        c.read_exact(&mut body)?;
        match head[0] {
            ST_OK => Ok(body),
            ST_IMMUTABLE => Err(SinkError::Immutable),
            ST_NOT_FOUND => Err(SinkError::NotFound),
            ST_TOO_LARGE => Err(SinkError::TooLarge),
            other => Err(SinkError::Io(format!("sink status {other}"))),
        }
    }
}

impl AuditSink for RemoteSink {
    fn append(&self, s: StreamId, seq: u64, bytes: &[u8]) -> Result<(), SinkError> {
        self.call(OP_APPEND, s, seq, bytes).map(|_| ())
    }

    fn read(&self, s: StreamId, seq: u64) -> Result<Vec<u8>, SinkError> {
        self.call(OP_READ, s, seq, &[])
    }

    fn sequences(&self, s: StreamId) -> Result<Vec<u64>, SinkError> {
        let b = self.call(OP_SEQUENCES, s, 0, &[])?;
        Ok(b.as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect())
    }

    fn streams(&self) -> Result<Vec<StreamId>, SinkError> {
        let zero = StreamId {
            store_id: [0; 16],
            incarnation: 0,
            epoch: 0,
        };
        let b = self.call(OP_STREAMS, zero, 0, &[])?;
        Ok(b.as_chunks::<32>()
            .0
            .iter()
            .filter_map(|c| StreamId::from_wire(c))
            .collect())
    }

    fn overwrite(&self, s: StreamId, seq: u64, bytes: &[u8]) -> Result<(), SinkError> {
        self.call(OP_OVERWRITE, s, seq, bytes).map(|_| ())
    }

    fn truncate(&self, s: StreamId, seq: u64, len: usize) -> Result<(), SinkError> {
        self.call(OP_TRUNCATE, s, seq, &vec![0u8; len.min(MAX_OBJECT_BYTES)])
            .map(|_| ())
    }

    fn delete(&self, s: StreamId, seq: u64) -> Result<(), SinkError> {
        self.call(OP_DELETE, s, seq, &[]).map(|_| ())
    }
}
