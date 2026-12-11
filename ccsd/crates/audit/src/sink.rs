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
use std::time::{Duration, Instant};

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

/// Most sequences one [`AuditSink::sequences_from`] answer carries: 512 KiB on
/// the wire, under the 1 MiB a [`RemoteSink`] reply may be. (Review finding
/// R2 and C4, 11 December 2026: the whole list of a stream past 131,072
/// records was over the bound, so every caller failed for good.)
pub const MAX_SEQUENCES_PAGE: usize = 65_536;

/// What a stream holds, in two numbers: the end of the run from 1 and the
/// highest sequence. Equal when the stream has no gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// The longest run 1, 2, ... retained. Zero when 1 is not retained.
    pub contiguous: u64,
    /// The highest sequence retained. Zero when the stream is empty.
    pub highest: u64,
}

impl Span {
    fn of(ascending: impl IntoIterator<Item = u64>) -> Self {
        let mut s = Span::default();
        for n in ascending {
            if n == s.contiguous + 1 {
                s.contiguous = n;
            }
            s.highest = n;
        }
        s
    }
}

/// Where retained records live. An implementation never lets a retained
/// object change.
pub trait AuditSink {
    /// Retains `bytes` at `(stream, sequence)`. The same bytes again are
    /// accepted (a retry). Other bytes are [`SinkError::Immutable`].
    fn append(&self, stream: StreamId, sequence: u64, bytes: &[u8]) -> Result<(), SinkError>;
    /// Retains `records` at `first`, `first + 1`, and so on, and returns only
    /// once every one of them is durable. On an error none is acknowledged: a
    /// caller repeats the whole batch, and an object already retained with the
    /// same bytes is accepted again. A cut batch leaves a contiguous prefix.
    fn append_batch(
        &self,
        stream: StreamId,
        first: u64,
        records: &[Vec<u8>],
    ) -> Result<(), SinkError> {
        for (i, r) in records.iter().enumerate() {
            let seq = first.checked_add(i as u64).ok_or(SinkError::TooLarge)?;
            self.append(stream, seq, r)?;
        }
        Ok(())
    }
    fn read(&self, stream: StreamId, sequence: u64) -> Result<Vec<u8>, SinkError>;
    /// Up to `count` objects from `first` on, stopping at the first one that
    /// is not retained. An empty answer means `first` is not retained.
    fn read_batch(
        &self,
        stream: StreamId,
        first: u64,
        count: usize,
    ) -> Result<Vec<Vec<u8>>, SinkError> {
        let mut out = Vec::new();
        for n in first..first.saturating_add(count as u64) {
            match self.read(stream, n) {
                Ok(o) => out.push(o),
                Err(SinkError::NotFound) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }
    /// Up to `max` retained sequences of one stream from `start` on,
    /// ascending. A caller never asks for more than
    /// [`MAX_SEQUENCES_PAGE`] at once.
    fn sequences_from(
        &self,
        stream: StreamId,
        start: u64,
        max: usize,
    ) -> Result<Vec<u64>, SinkError>;
    /// The run from 1 and the highest sequence, in one bounded answer.
    fn span(&self, stream: StreamId) -> Result<Span, SinkError> {
        Ok(Span::of(self.sequences(stream)?))
    }
    /// Every retained sequence of one stream, ascending, read a page at a
    /// time. For tests and tools: a service asks for [`Self::span`].
    fn sequences(&self, stream: StreamId) -> Result<Vec<u64>, SinkError> {
        let mut all = Vec::new();
        let mut start = 0;
        loop {
            let page = self.sequences_from(stream, start, MAX_SEQUENCES_PAGE)?;
            let Some(&last) = page.last() else { break };
            all.extend(page);
            match last.checked_add(1) {
                Some(n) => start = n,
                None => break,
            }
        }
        Ok(all)
    }
    fn streams(&self) -> Result<Vec<StreamId>, SinkError>;
    /// Always [`SinkError::Immutable`] for a retained object.
    fn overwrite(&self, stream: StreamId, sequence: u64, bytes: &[u8]) -> Result<(), SinkError>;
    fn truncate(&self, stream: StreamId, sequence: u64, len: usize) -> Result<(), SinkError>;
    fn delete(&self, stream: StreamId, sequence: u64) -> Result<(), SinkError>;
}

/// A write-once sink in one directory the sink's own account owns (0700).
pub struct LocalSink {
    root: PathBuf,
    /// Test-only: milliseconds a batch waits after its bytes are written and
    /// before they are made durable and published, so a test can kill the sink
    /// between the write and the fsync.
    #[cfg(feature = "test-sink-fsync-faults")]
    pub stall_before_durable_ms: u64,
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
            #[cfg(feature = "test-sink-fsync-faults")]
            stall_before_durable_ms: 0,
        })
    }

    fn stream_dir(&self, s: StreamId) -> PathBuf {
        self.root.join(s.dir_name())
    }

    fn object(&self, s: StreamId, seq: u64) -> PathBuf {
        self.stream_dir(s).join(format!("{seq:020}.rec"))
    }

    /// Every retained sequence of one stream, ascending, from the directory.
    fn listing(&self, stream: StreamId) -> Result<BTreeSet<u64>, SinkError> {
        let mut out = BTreeSet::new();
        let dir = match fs::read_dir(self.stream_dir(stream)) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in dir {
            let name = e?.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_suffix(".rec").and_then(|n| n.parse().ok()) {
                out.insert(n);
            }
        }
        Ok(out)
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

    /// One batch, one durable commit. Each record is written under a
    /// temporary name, every file and then the directory is fsynced, and only
    /// then are the records renamed to their names in sequence order. A name
    /// ending `.rec` therefore always names durable bytes, a kill at any point
    /// leaves a contiguous prefix, and the caller is answered after the last
    /// rename is durable.
    fn append_batch(
        &self,
        stream: StreamId,
        first: u64,
        records: &[Vec<u8>],
    ) -> Result<(), SinkError> {
        if records.iter().any(|r| r.len() > MAX_OBJECT_BYTES)
            || first.checked_add(records.len() as u64).is_none()
        {
            return Err(SinkError::TooLarge);
        }
        let dir = self.stream_dir(stream);
        if !dir.exists() {
            fs::create_dir(&dir)?;
        }
        let mut todo: Vec<(u64, &Vec<u8>)> = Vec::new();
        for (i, bytes) in records.iter().enumerate() {
            let seq = first + i as u64;
            match fs::read(self.object(stream, seq)) {
                Ok(existing) if existing == *bytes => {}
                Ok(_) => return Err(SinkError::Immutable),
                Err(_) => todo.push((seq, bytes)),
            }
        }
        if todo.is_empty() {
            return Ok(());
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let r = (|| -> io::Result<()> {
            let mut files = Vec::with_capacity(todo.len());
            for (seq, bytes) in &todo {
                let tmp = dir.join(format!("{seq:020}.tmp"));
                // A leftover of a batch that was cut short.
                let _ = fs::remove_file(&tmp);
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o400)
                    .open(&tmp)?;
                f.write_all(bytes)?;
                files.push(f);
            }
            #[cfg(feature = "test-sink-fsync-faults")]
            std::thread::sleep(std::time::Duration::from_millis(
                self.stall_before_durable_ms,
            ));
            sync_all_parallel(&files)?;
            fs::File::open(&dir)?.sync_all()?;
            for (seq, _) in &todo {
                fs::rename(
                    dir.join(format!("{seq:020}.tmp")),
                    self.object(stream, *seq),
                )?;
            }
            fs::File::open(&dir)?.sync_all()
        })();
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o500));
        r?;
        Ok(())
    }

    fn read(&self, stream: StreamId, sequence: u64) -> Result<Vec<u8>, SinkError> {
        Ok(fs::read(self.object(stream, sequence))?)
    }

    fn sequences_from(
        &self,
        stream: StreamId,
        start: u64,
        max: usize,
    ) -> Result<Vec<u64>, SinkError> {
        Ok(self
            .listing(stream)?
            .range(start..)
            .take(max.min(MAX_SEQUENCES_PAGE))
            .copied()
            .collect())
    }

    fn span(&self, stream: StreamId) -> Result<Span, SinkError> {
        Ok(Span::of(self.listing(stream)?))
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

/// Threads that fsync one batch's files together.
const SYNC_THREADS: usize = 16;

/// Fsyncs every file. The fsyncs run at once, so the filesystem makes them
/// durable in a few journal commits and not one commit each: one at a time a
/// 256-record batch took 256 commits (measured 8 times slower on the
/// developer host). Returns once every file is durable, or at the first error.
fn sync_all_parallel(files: &[fs::File]) -> io::Result<()> {
    if files.len() <= 1 {
        return files.iter().try_for_each(|f| f.sync_all());
    }
    let per = files.len().div_ceil(SYNC_THREADS);
    std::thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(per)
            .map(|chunk| s.spawn(move || chunk.iter().try_for_each(|f| f.sync_all())))
            .collect();
        let mut result = Ok(());
        for h in handles {
            let r = h
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("fsync thread panicked")));
            if result.is_ok() {
                result = r;
            }
        }
        result
    })
}

const OP_APPEND: u8 = 1;
const OP_READ: u8 = 2;
#[cfg(feature = "test-defeat-sink-whole-list")]
const OP_SEQUENCES: u8 = 3;
const OP_STREAMS: u8 = 4;
const OP_OVERWRITE: u8 = 5;
const OP_TRUNCATE: u8 = 6;
const OP_DELETE: u8 = 7;
const OP_APPEND_BATCH: u8 = 8;
const OP_READ_BATCH: u8 = 9;
/// Up to a u32 count of sequences from the request's sequence on.
const OP_SEQUENCES_FROM: u8 = 10;
/// The stream's [`Span`]: two u64, the run from 1 and the highest.
const OP_SPAN: u8 = 11;
/// Most records one batch request carries.
pub const MAX_BATCH: usize = 256;
const MAX_BATCH_BYTES: usize = MAX_BATCH * (MAX_OBJECT_BYTES + 4);

const ST_OK: u8 = 0;
const ST_IMMUTABLE: u8 = 1;
const ST_NOT_FOUND: u8 = 2;
const ST_TOO_LARGE: u8 = 3;
const ST_IO: u8 = 4;
const ST_BAD_REQUEST: u8 = 5;

/// How long a server waits for one whole request.
pub(crate) const REQUEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Fills `buf` before `end`. The read timeout is set to the time left before
/// each read, so a peer that trickles one byte at a time cannot hold a
/// single-threaded server past the deadline (review of 11 December 2026,
/// finding R3: a per-read timeout alone let 5 bytes hold the sink 20 s).
pub(crate) fn read_by(
    c: &mut UnixStream,
    buf: &mut [u8],
    end: std::time::Instant,
) -> io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        c.set_read_timeout(Some(left))?;
        match c.read(&mut buf[got..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Request: op, 32 stream bytes, u64 sequence, u32 length, payload.
/// Reply: status, u32 length, payload.
fn read_request(c: &mut UnixStream) -> io::Result<(u8, Vec<u8>, u64, Vec<u8>)> {
    let end = std::time::Instant::now() + REQUEST_DEADLINE;
    let mut head = [0u8; 1 + 32 + 8 + 4];
    read_by(c, &mut head, end)?;
    let len = u32::from_le_bytes(head[41..45].try_into().unwrap()) as usize;
    let limit = if head[0] == OP_APPEND_BATCH {
        MAX_BATCH_BYTES
    } else {
        MAX_OBJECT_BYTES
    };
    if len > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0u8; len];
    read_by(c, &mut payload, end)?;
    Ok((
        head[0],
        head[1..33].to_vec(),
        u64::from_le_bytes(head[33..41].try_into().unwrap()),
        payload,
    ))
}

/// A batch payload is each record as a u32 length and its bytes.
pub(crate) fn split_batch(mut p: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    while !p.is_empty() {
        let n = u32::from_le_bytes(p.get(..4)?.try_into().ok()?) as usize;
        out.push(p.get(4..4 + n)?.to_vec());
        p = &p[4 + n..];
        if out.len() > MAX_BATCH {
            return None;
        }
    }
    Some(out)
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
    /// Test-only defeat: a batch is answered before it is made durable.
    #[cfg(feature = "test-sink-fsync-faults")]
    pub ack_before_durable: bool,
}

impl<S: AuditSink> SinkServer<S> {
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            #[cfg(feature = "test-sink-fsync-faults")]
            ack_before_durable: false,
        }
    }

    fn handle(&self, c: &mut UnixStream) -> io::Result<()> {
        let (op, stream, seq, payload) = read_request(c)?;
        let Some(s) = StreamId::from_wire(&stream) else {
            return reply(c, ST_BAD_REQUEST, &[]);
        };
        if op == OP_APPEND_BATCH {
            let Some(records) = split_batch(&payload) else {
                return reply(c, ST_BAD_REQUEST, &[]);
            };
            #[cfg(feature = "test-sink-fsync-faults")]
            if self.ack_before_durable {
                reply(c, ST_OK, &[])?;
                let _ = self.sink.append_batch(s, seq, &records);
                return Ok(());
            }
            return match self.sink.append_batch(s, seq, &records) {
                Ok(()) => reply(c, ST_OK, &[]),
                Err(e) => reply(c, status_of(&e), &[]),
            };
        }
        if op == OP_READ_BATCH {
            let count = payload
                .get(..4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map_or(0, |b| u32::from_le_bytes(b) as usize)
                .min(MAX_BATCH);
            return match self.sink.read_batch(s, seq, count) {
                Ok(objs) => {
                    let mut p = Vec::new();
                    for o in &objs {
                        p.extend_from_slice(&(o.len() as u32).to_le_bytes());
                        p.extend_from_slice(o);
                    }
                    reply(c, ST_OK, &p)
                }
                Err(e) => reply(c, status_of(&e), &[]),
            };
        }
        let r: Result<Vec<u8>, SinkError> = match op {
            OP_APPEND => self.sink.append(s, seq, &payload).map(|_| vec![]),
            OP_READ => self.sink.read(s, seq),
            // Op 3 answered a stream's whole list, which a long stream made
            // larger than a reply may be. It is answered only in the defeat
            // build of `tests/sink_paging.rs`.
            #[cfg(feature = "test-defeat-sink-whole-list")]
            OP_SEQUENCES => self
                .sink
                .sequences(s)
                .map(|v| v.iter().flat_map(|n| n.to_le_bytes()).collect()),
            OP_SEQUENCES_FROM => {
                let max = payload
                    .get(..4)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map_or(0, |b| u32::from_le_bytes(b) as usize)
                    .min(MAX_SEQUENCES_PAGE);
                self.sink
                    .sequences_from(s, seq, max)
                    .map(|v| v.iter().flat_map(|n| n.to_le_bytes()).collect())
            }
            OP_SPAN => self.sink.span(s).map(|p| {
                let mut b = p.contiguous.to_le_bytes().to_vec();
                b.extend_from_slice(&p.highest.to_le_bytes());
                b
            }),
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

/// The longest a [`RemoteSink`] call may take, the answer included. A sink
/// that stalls is then an error, and a caller holding a lock lets it go.
/// (Review finding C4, 11 December 2026: a call had no deadline, so a stalled
/// sink held the checkpoint service's lock.)
pub const DEFAULT_CALL_DEADLINE: Duration = Duration::from_secs(30);

/// The most bytes one reply may carry.
const MAX_REPLY_BYTES: usize = 1 << 20;

/// An [`AuditSink`] reached over a socket.
///
/// Before it sends a byte, every call checks the kernel's answer for who is at
/// the other end: the peer must run as the sink's UID. A process that bound the
/// sink path first is refused, so it cannot serve records the real sink never
/// kept (review finding R4). The sink's UID is this process's own effective UID
/// unless [`RemoteSink::with_sink_uid`] names another.
pub struct RemoteSink {
    socket: PathBuf,
    sink_uid: u32,
    /// Test-only (feature `test-defeat-sink-peer-check`): the peer UID is not
    /// compared, the defeat run of `tests/sink_peer_auth_process.rs`.
    #[cfg(feature = "test-defeat-sink-peer-check")]
    pub skip_peer_check: bool,
    deadline: Duration,
    /// Test-only defeat: [`AuditSink::span`] and
    /// [`AuditSink::sequences_from`] read the stream's whole list in one reply,
    /// as before the review finding.
    #[cfg(feature = "test-defeat-sink-whole-list")]
    pub whole_list: bool,
}

/// Reads `buf` full by `deadline`, however slowly the peer sends.
fn read_exact_by(c: &mut UnixStream, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        c.set_read_timeout(Some(left))?;
        match c.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl RemoteSink {
    pub fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
            // SAFETY: geteuid has no preconditions.
            sink_uid: unsafe { libc::geteuid() },
            #[cfg(feature = "test-defeat-sink-peer-check")]
            skip_peer_check: false,
            deadline: DEFAULT_CALL_DEADLINE,
            #[cfg(feature = "test-defeat-sink-whole-list")]
            whole_list: false,
        }
    }

    /// The sink runs as `uid` (a deployment with a sink account of its own).
    pub fn with_sink_uid(mut self, uid: u32) -> Self {
        self.sink_uid = uid;
        self
    }

    fn check_peer(&self, c: &UnixStream) -> Result<(), SinkError> {
        #[cfg(feature = "test-defeat-sink-peer-check")]
        if self.skip_peer_check {
            return Ok(());
        }
        let peer = ccsd_peercred::peer_credentials(c)
            .map_err(|e| SinkError::Io(format!("peer of the sink: {e}")))?;
        if peer.uid != self.sink_uid {
            return Err(SinkError::Io(format!(
                "the process at the sink socket runs as uid {}, not the sink's {}",
                peer.uid, self.sink_uid
            )));
        }
        Ok(())
    }

    /// Sets how long one call may take in all.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    fn call(&self, op: u8, s: StreamId, seq: u64, payload: &[u8]) -> Result<Vec<u8>, SinkError> {
        let deadline = Instant::now() + self.deadline;
        let mut c = UnixStream::connect(&self.socket)?;
        self.check_peer(&c)?;
        let mut req = vec![op];
        req.extend_from_slice(&s.to_wire());
        req.extend_from_slice(&seq.to_le_bytes());
        req.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        req.extend_from_slice(payload);
        c.set_write_timeout(Some(self.deadline))?;
        c.write_all(&req)?;
        let mut head = [0u8; 5];
        read_exact_by(&mut c, &mut head, deadline)?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        if len > MAX_REPLY_BYTES {
            return Err(SinkError::TooLarge);
        }
        let mut body = vec![0u8; len];
        read_exact_by(&mut c, &mut body, deadline)?;
        match head[0] {
            ST_OK => Ok(body),
            ST_IMMUTABLE => Err(SinkError::Immutable),
            ST_NOT_FOUND => Err(SinkError::NotFound),
            ST_TOO_LARGE => Err(SinkError::TooLarge),
            other => Err(SinkError::Io(format!("sink status {other}"))),
        }
    }
}

#[cfg(feature = "test-defeat-sink-whole-list")]
impl RemoteSink {
    fn read_whole_list(&self, s: StreamId) -> Result<Vec<u64>, SinkError> {
        let b = self.call(OP_SEQUENCES, s, 0, &[])?;
        Ok(b.as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect())
    }
}

impl AuditSink for RemoteSink {
    fn append(&self, s: StreamId, seq: u64, bytes: &[u8]) -> Result<(), SinkError> {
        self.call(OP_APPEND, s, seq, bytes).map(|_| ())
    }

    fn append_batch(&self, s: StreamId, first: u64, records: &[Vec<u8>]) -> Result<(), SinkError> {
        let mut payload = Vec::new();
        for r in records {
            payload.extend_from_slice(&(r.len() as u32).to_le_bytes());
            payload.extend_from_slice(r);
        }
        self.call(OP_APPEND_BATCH, s, first, &payload).map(|_| ())
    }

    fn read(&self, s: StreamId, seq: u64) -> Result<Vec<u8>, SinkError> {
        self.call(OP_READ, s, seq, &[])
    }

    fn read_batch(&self, s: StreamId, first: u64, count: usize) -> Result<Vec<Vec<u8>>, SinkError> {
        let n = count.min(MAX_BATCH) as u32;
        let b = self.call(OP_READ_BATCH, s, first, &n.to_le_bytes())?;
        split_batch(&b).ok_or_else(|| SinkError::Io("malformed batch reply".into()))
    }

    fn sequences_from(&self, s: StreamId, start: u64, max: usize) -> Result<Vec<u64>, SinkError> {
        #[cfg(feature = "test-defeat-sink-whole-list")]
        if self.whole_list {
            return Ok(self
                .read_whole_list(s)?
                .into_iter()
                .filter(|n| *n >= start)
                .take(max)
                .collect());
        }
        let n = max.min(MAX_SEQUENCES_PAGE) as u32;
        let b = self.call(OP_SEQUENCES_FROM, s, start, &n.to_le_bytes())?;
        Ok(b.as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect())
    }

    fn span(&self, s: StreamId) -> Result<Span, SinkError> {
        #[cfg(feature = "test-defeat-sink-whole-list")]
        if self.whole_list {
            return Ok(Span::of(self.read_whole_list(s)?));
        }
        let b = self.call(OP_SPAN, s, 0, &[])?;
        let n = |i: usize| -> Result<u64, SinkError> {
            b.get(i..i + 8)
                .and_then(|x| <[u8; 8]>::try_from(x).ok())
                .map(u64::from_le_bytes)
                .ok_or_else(|| SinkError::Io("malformed span reply".into()))
        };
        Ok(Span {
            contiguous: n(0)?,
            highest: n(8)?,
        })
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
