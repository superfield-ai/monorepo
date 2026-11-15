//! The leak-source contract of [ADR 0006](../../../docs/adr/0006-monitoring.md),
//! and the privileged raw-spool adapter that implements it.
//!
//! The ADR's conceptual source contract is `open(source_id, cursor)`,
//! `read_batch(max_bytes, deadline)`, `ack(cursor)`, `health` and `close`.
//! [`LogSource`] is that contract, and [`SpoolSource`] is the first adapter:
//! the protected capture spool a runtime writes a workload's output to, read
//! **before** anything redacts it (chapter 7, "Audit and log monitoring";
//! chapter 8, "Log capture, detection, and public redaction").
//!
//! Rules this module keeps, all fail closed:
//!
//! * The adapter is privileged. A spool whose directory any other user can
//!   enter or read, or whose segment files are readable beyond their owner, is
//!   [`SourceFault::NotPrivileged`] and is not read at all. A protected source
//!   that is not protected is not a source.
//! * The redacted public stream is refused by name. A public segment file
//!   (`p*.log`) in the directory, or a cursor whose segment is at or above
//!   [`PUBLIC_SEGMENT_BASE`], is [`SourceFault::RedactedStream`] or
//!   [`SourceFault::ForeignOffsetSpace`]. Scanning already-scrubbed output
//!   cannot detect a leak, so the monitor must never be able to take it by
//!   accident.
//! * Segment numbers are allocated monotonically and never reused by the
//!   writer (chapter 8). The adapter relies on that declared rule across a
//!   restart, where it has no memory of a file's identity, and states it
//!   rather than claiming to detect a writer that breaks it.
//! * A byte has `(generation, segment, offset)` identity. For each segment the
//!   adapter tracks the file's device and inode, not its pathname, so a rename
//!   rotation, a copytruncate or a reused name becomes a new generation with an
//!   explicit gap record and never a silent advance over unseen data.
//! * The adapter owns no durable state. It always serves from the cursor the
//!   caller opened it with, which is core's journaled cursor, so a worker that
//!   dies between a read and an acknowledgment re-reads the same bytes. Replay
//!   is at least once by design; core deduplicates the incidents.
//! * An acknowledgment is earned. It must carry the digest of exactly the raw
//!   bytes the batch served, it must say that the incidents are already
//!   durable, and it must name every recorded loss inside the range. Anything
//!   else leaves the cursor where it was, so the incident is re-scanned
//!   instead of lost.
//!
//! Not implemented here, and not claimed: the signed source registration of
//! ADR 0006 (registration and the mandatory flag are operator configuration,
//! `Config::monitors` and `Config::mandatory_sources`), a wire transport for
//! either stream, any source other than a local spool directory or one configured file
//! (see [`crate::file_source`]), and
//! back-pressure on the writer, which belongs to whoever owns the spool.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Public (redacted) segment numbers start here. A raw cursor can never name
/// one and a public cursor can never name a raw segment, so the two offset
/// spaces are disjoint by construction instead of by convention.
pub const PUBLIC_SEGMENT_BASE: u64 = 1 << 32;

/// The overlap a batch carries before its acknowledgeable range: the longest
/// match the detector declares (ADR 0006), so a credential cut by a chunk
/// boundary is still seen whole.
pub const OVERLAP_BYTES: u64 = ccsd_scanner::MAX_MATCH_BYTES as u64;

/// One batch (ADR 0006).
pub const MAX_BATCH_BYTES: u64 = ccsd_scanner::MAX_BATCH_BYTES as u64;

/// A healthy report older than this counts as unhealthy, and a source lagging
/// longer than this is paused (ADR 0006's proposed mandatory-source threshold).
pub const MAX_LAG_SECS: u64 = 30;

/// A byte position in one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Position {
    pub segment: u64,
    pub offset: u64,
}

/// Where a source resumes: the stream, the capture generation its offsets
/// belong to, and the position. The generation makes a cursor from an earlier
/// capture refusable instead of readable against a rotated or reused file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub source: String,
    pub generation: u64,
    pub at: Position,
}

/// One stretch of one segment inside a batch: `(segment, first offset, count)`.
pub type Span = (u64, u64, u64);

/// Why a stretch of the stream is not there. Every one is recorded with its
/// position, and the count of bytes lost where it is knowable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapKind {
    /// The segment file got shorter: a truncation or a copytruncate rotation.
    Truncated = 1,
    /// A segment the cursor had not passed is gone.
    SegmentLost = 2,
    /// The file at that segment number is a different file now.
    IdentityChanged = 3,
    /// A restart found the spool shorter than the cursor.
    Restart = 4,
    /// A bounded event queue dropped its oldest unread bytes because the
    /// reader was slower than the writer (`crate::proxy_source`).
    Overflow = 5,
    /// Records of an event stream that do not decode as the typed format.
    /// Their bytes are still served and scanned.
    MalformedRecord = 6,
    /// Records longer than the format's bound. Their bytes are still served
    /// and scanned.
    OversizeRecord = 7,
}

impl GapKind {
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(c: u8) -> Option<GapKind> {
        Some(match c {
            1 => GapKind::Truncated,
            2 => GapKind::SegmentLost,
            3 => GapKind::IdentityChanged,
            4 => GapKind::Restart,
            5 => GapKind::Overflow,
            6 => GapKind::MalformedRecord,
            7 => GapKind::OversizeRecord,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            GapKind::Truncated => "truncated",
            GapKind::SegmentLost => "segment-lost",
            GapKind::IdentityChanged => "identity-changed",
            GapKind::Restart => "restart",
            GapKind::Overflow => "overflow",
            GapKind::MalformedRecord => "malformed-record",
            GapKind::OversizeRecord => "oversize-record",
        }
    }
}

/// One recorded loss. `seq` is the record id an acknowledgment must name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub seq: u64,
    pub kind: GapKind,
    /// The position the loss is at: nothing is stored between the byte before
    /// it and the byte at it.
    pub at: Position,
    /// Bytes known lost, or 0 when the count is not knowable.
    pub bytes_lost: u64,
    /// The generation the loss opened.
    pub generation: u64,
}

/// One bounded read of the protected raw stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub source: String,
    pub generation: u64,
    /// The position the acknowledgeable range starts at.
    pub from: Position,
    /// One past the last byte of the acknowledgeable range.
    pub through: Position,
    /// `overlap` bytes already acknowledged, then the bytes of
    /// `[from, through)`. A match that starts in the overlap maps to the
    /// position it really has, which is before `from`.
    pub bytes: Vec<u8>,
    pub overlap: usize,
    /// Which segment each stretch of `bytes` came from, in stream order.
    pub layout: Vec<Span>,
    /// Losses inside the range, and at its start. An acknowledgment must name
    /// each one.
    pub gaps: Vec<Gap>,
    /// SHA-256 of exactly the bytes of `[from, through)`. The receipt presents
    /// it back, so a scan of anything else cannot acknowledge this range.
    pub scan_digest: [u8; 32],
    /// Raw bytes written and not yet acknowledged, after this batch.
    pub held_bytes: u64,
    pub end_of_stream: bool,
}

impl Batch {
    /// The position of byte `i` of [`Batch::bytes`]. Index 0 is the first
    /// overlap byte.
    pub fn position_of(&self, i: usize) -> Position {
        let mut left = i as u64;
        for (segment, lo, count) in &self.layout {
            if left < *count {
                return Position {
                    segment: *segment,
                    offset: lo + left,
                };
            }
            left -= count;
        }
        self.through
    }

    /// The bytes of the acknowledgeable range, without the overlap.
    pub fn range_bytes(&self) -> &[u8] {
        &self.bytes[self.overlap..]
    }
}

/// What the caller durably stored, and the digest of exactly the raw bytes it
/// scanned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub through: Position,
    pub generation: u64,
    pub scan_digest: [u8; 32],
    pub detector_version: u32,
    pub incidents: usize,
    /// True only when the incidents reached durable storage before this call.
    pub incidents_durable: bool,
    /// Record ids of every gap inside the range. A gap the receipt does not
    /// name refuses the acknowledgment.
    pub gaps_acknowledged: Vec<u64>,
}

/// What an acknowledgment moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acked {
    pub through: Position,
    /// The same range with the same receipt, answered from the record.
    pub replayed: bool,
}

/// What a source can honestly say about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceHealth {
    /// Reading and acknowledging inside the threshold.
    Fresh { lag_bytes: u64 },
    /// A recorded loss has not been acknowledged. Coverage is not complete.
    Gap { gaps: u64 },
    /// Over the mandatory-source threshold, or the spool bound is full.
    /// Resumable, and distinct from an incident freeze, which never lifts.
    Stale { lag_bytes: u64, lag_secs: u64 },
    /// The source cannot be read at all.
    Unavailable { reason: SourceFault },
}

impl SourceHealth {
    pub fn is_healthy(&self) -> bool {
        matches!(self, SourceHealth::Fresh { .. })
    }
}

/// Why a source call was refused. Each is a fail-closed answer, never a
/// best-effort continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFault {
    /// The spool directory or a segment file is readable beyond its owner, or
    /// is owned by another user. A protected source must be protected.
    NotPrivileged,
    /// The directory holds the redacted public stream, not the raw spool.
    RedactedStream,
    /// A cursor or receipt names a segment of the other stream's number space.
    ForeignOffsetSpace,
    /// The cursor is from another capture generation, or the file at its
    /// segment is a different file now.
    StaleGeneration,
    /// The cursor is past the end of the stream, or behind the acknowledged
    /// one.
    CursorOutOfRange,
    /// The receipt's digest is not the digest of the raw bytes served: a scan
    /// of redacted output, of a replayed range, or of another position.
    ScanNotOfRawBytes,
    /// The acknowledgment came before the incidents were durable.
    IncidentsNotDurable,
    /// A recorded loss inside the range was not named by its record id.
    GapNotAcknowledged,
    /// Acknowledging a range that was never served.
    NothingServed,
    /// The spool is gone, or the operating system refused a read.
    Unreadable,
    /// The source is closed.
    Closed,
    /// A file source's path no longer names a file and nothing is left to
    /// drain from its held descriptors. The cursor does not move.
    SourceMissing,
    /// A file source's path refuses the monitor's read permission. The cursor
    /// does not move, even over bytes an open descriptor could still serve.
    PermissionLost,
    /// A capture adapter was pointed at a file of another layout than the one
    /// it declares, or a source type this build has no adapter for.
    UnsupportedSource,
}

impl std::fmt::Display for SourceFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            SourceFault::NotPrivileged => "not-privileged",
            SourceFault::RedactedStream => "redacted-stream",
            SourceFault::ForeignOffsetSpace => "foreign-offset-space",
            SourceFault::StaleGeneration => "stale-generation",
            SourceFault::CursorOutOfRange => "cursor-out-of-range",
            SourceFault::ScanNotOfRawBytes => "scan-not-of-raw-bytes",
            SourceFault::IncidentsNotDurable => "incidents-not-durable",
            SourceFault::GapNotAcknowledged => "gap-not-acknowledged",
            SourceFault::NothingServed => "nothing-served",
            SourceFault::Unreadable => "unreadable",
            SourceFault::Closed => "closed",
            SourceFault::SourceMissing => "source-missing",
            SourceFault::PermissionLost => "permission-lost",
            SourceFault::UnsupportedSource => "unsupported-source",
        };
        f.write_str(s)
    }
}

/// A safeguard switched off to show what it prevents. Test-only: no shipped
/// path constructs anything but [`Defeat::None`], and each variant exists so a
/// defeat run can fail the acceptance case it protects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Let the adapter take the redacted public stream as its raw source, the
    /// way reusing an ordinary public log reader would.
    AcceptRedactedStream,
    /// Let an acknowledgment through whose incidents are not durable yet.
    AckBeforeDurableIncidents,
    /// Let a file source skip its truncation and rewrite check, the way a
    /// reader that trusts the offset and the pathname would.
    SkipFileGapCheck,
    /// Let an event-stream source lose bytes and records without recording
    /// them, the way a queue that drops silently would.
    DropSilently,
    /// Let a source report fresh while it lags past its threshold, the way a
    /// monitor that never checks its own lag would.
    IgnoreLag,
}

/// The source contract of ADR 0006. An adapter is a compiled-in module, never
/// a dynamically loaded plugin (architecture guardrail 7).
pub trait LogSource {
    /// The registered source id. Core's cursor and health are keyed by it.
    fn source_id(&self) -> &str;

    /// Opens the source at `from`, or at the start of what is retained when
    /// the caller has no cursor. Returns the position reading will start at.
    fn open(&mut self, from: Option<&Cursor>) -> Result<Cursor, SourceFault>;

    /// Reads at most `max_bytes` of the acknowledgeable range, plus the
    /// overlap before it. Always serves from the open cursor: an unacknowledged
    /// batch is served again.
    fn read_batch(&mut self, max_bytes: u64) -> Result<Batch, SourceFault>;

    /// Moves the cursor, if the receipt earns it.
    fn ack(&mut self, receipt: &Receipt) -> Result<Acked, SourceFault>;

    /// What the source can say about itself at `now` (seconds).
    fn health(&self, now: u64) -> SourceHealth;

    fn close(&mut self);

    /// The caller made progress at `now`, which is what a lag threshold is
    /// measured from. A source that keeps no lag clock ignores it.
    fn note_progress(&mut self, _now: u64) {}

    /// Test-only. Switches off one safeguard to show what it prevents. No
    /// shipped path calls this, and the default does nothing.
    fn set_defeat(&mut self, _d: Defeat) {}
}

// ---- the privileged raw-spool adapter ---------------------------------------

/// One segment file, as the adapter knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SegmentFile {
    number: u64,
    len: u64,
    dev: u64,
    ino: u64,
    /// `b's'` for a raw segment. `b'p'` only ever appears under a defeat run,
    /// where the adapter was told to take the public stream.
    kind: u8,
}

/// A capture spool on local files: `<root>/<incarnation>/s{number:020}.log`,
/// each file `0600` under `0700` directories.
///
/// The layout is the one chapter 8's capture writes, and this adapter reads it
/// as a format: CCSD links no sibling crate (`docs/engineering-strategy.md`
/// section 3, `scripts/product-deps.toml`), so it speaks the spool's file
/// layout the way it speaks OCI or OTLP elsewhere. Nothing here requires the
/// writer to be any particular program.
pub struct SpoolSource {
    source_id: String,
    dir: PathBuf,
    generation: u64,
    /// Segment number to what the adapter last saw of that file.
    segments: BTreeMap<u64, SegmentFile>,
    /// The position the next batch is served from: core's durable cursor.
    cursor: Position,
    /// The last batch served, for the acknowledgment to be checked against.
    served: Option<(Position, Position, [u8; 32])>,
    /// The receipt of the last acknowledgment, so a lost reply is answered
    /// from the record instead of refused.
    last_ack: Option<(Position, [u8; 32])>,
    /// Digest of the bytes immediately before the cursor, the last time they
    /// were read. A copytruncate that is refilled past its old length looks
    /// like an append by length and identity alone; this catches it.
    tail: Option<[u8; 32]>,
    gaps: Vec<Gap>,
    acknowledged_gaps: Vec<u64>,
    next_gap: u64,
    last_progress_at: u64,
    /// Unacknowledged bytes this source may hold before it reports stale. The
    /// spool bound of the writer, as the reader sees it.
    held_limit: u64,
    lag_threshold_secs: u64,
    opened: bool,
    defeat: Defeat,
}

fn io(_: std::io::Error) -> SourceFault {
    SourceFault::Unreadable
}

/// How many bytes before the cursor are digested to notice that the stream
/// behind it was rewritten.
const TAIL_CHECK_BYTES: u64 = 64;

/// A directory only its owner may enter, read or write. Anything else is not a
/// protected spool.
fn owner_only_dir(path: &Path) -> Result<(), SourceFault> {
    let md = fs::metadata(path).map_err(|_| SourceFault::Unreadable)?;
    if !md.is_dir() {
        return Err(SourceFault::Unreadable);
    }
    if md.mode() & 0o077 != 0 || md.uid() != unsafe { libc::getuid() } {
        return Err(SourceFault::NotPrivileged);
    }
    Ok(())
}

impl SpoolSource {
    /// `dir` holds the raw segment files of one capture. `now` starts the lag
    /// clock. The directory is checked before any byte is read.
    pub fn open_dir(
        source_id: &str,
        dir: &Path,
        now: u64,
        held_limit: u64,
    ) -> Result<SpoolSource, SourceFault> {
        owner_only_dir(dir)?;
        let mut s = SpoolSource {
            source_id: source_id.to_string(),
            dir: dir.to_path_buf(),
            generation: 0,
            segments: BTreeMap::new(),
            cursor: Position::default(),
            served: None,
            last_ack: None,
            tail: None,
            gaps: Vec::new(),
            acknowledged_gaps: Vec::new(),
            next_gap: 0,
            last_progress_at: now,
            held_limit,
            lag_threshold_secs: MAX_LAG_SECS,
            opened: false,
            defeat: Defeat::None,
        };
        s.scan_dir()?;
        Ok(s)
    }

    /// Test-only. Opens with one safeguard already switched off, so a defeat
    /// run can show what that safeguard prevents. No shipped path calls this.
    pub fn open_dir_defeated(
        source_id: &str,
        dir: &Path,
        now: u64,
        held_limit: u64,
        defeat: Defeat,
    ) -> Result<SpoolSource, SourceFault> {
        owner_only_dir(dir)?;
        let mut s = SpoolSource {
            source_id: source_id.to_string(),
            dir: dir.to_path_buf(),
            generation: 0,
            segments: BTreeMap::new(),
            cursor: Position::default(),
            served: None,
            last_ack: None,
            tail: None,
            gaps: Vec::new(),
            acknowledged_gaps: Vec::new(),
            next_gap: 0,
            last_progress_at: now,
            held_limit,
            lag_threshold_secs: MAX_LAG_SECS,
            opened: false,
            defeat,
        };
        s.scan_dir()?;
        Ok(s)
    }

    pub fn set_lag_threshold(&mut self, secs: u64) {
        self.lag_threshold_secs = secs;
    }

    /// Losses the adapter has recorded, in order.
    pub fn gaps(&self) -> &[Gap] {
        &self.gaps
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// One past the last byte the spool holds.
    pub fn frontier(&self) -> Position {
        match self.segments.values().next_back() {
            Some(s) => Position {
                segment: s.number,
                offset: s.len,
            },
            None => Position::default(),
        }
    }

    fn path_of(&self, seg: &SegmentFile) -> PathBuf {
        let n = seg.number;
        self.dir.join(format!("{}{n:020}.log", seg.kind as char))
    }

    /// Reads the directory. A public segment file refuses the whole source by
    /// name: this adapter reads raw spools, and a redacted stream is not one.
    fn scan_dir(&mut self) -> Result<(), SourceFault> {
        let mut found: BTreeMap<u64, SegmentFile> = BTreeMap::new();
        let accept_public = self.defeat == Defeat::AcceptRedactedStream;
        for entry in fs::read_dir(&self.dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let (kind, number) = match parse_segment(&name) {
                Some((b's', n)) => (b's', n),
                Some((b'p', n)) if accept_public => (b'p', n),
                Some((b'p', _)) => return Err(SourceFault::RedactedStream),
                _ => continue,
            };
            let md = entry.metadata().map_err(io)?;
            if !md.is_file() {
                continue;
            }
            if md.mode() & 0o077 != 0 || md.uid() != unsafe { libc::getuid() } {
                return Err(SourceFault::NotPrivileged);
            }
            if number >= PUBLIC_SEGMENT_BASE && !accept_public {
                return Err(SourceFault::ForeignOffsetSpace);
            }
            found.insert(
                number,
                SegmentFile {
                    number,
                    len: md.len(),
                    dev: md.dev(),
                    ino: md.ino(),
                    kind,
                },
            );
        }
        // What changed since the last look. Each change that can hide a byte
        // opens a new generation and records a gap.
        let mut losses: Vec<(GapKind, Position, u64)> = Vec::new();
        for (number, was) in &self.segments {
            let at_end = Position {
                segment: *number,
                offset: was.len,
            };
            let at_start = Position {
                segment: *number,
                offset: 0,
            };
            match found.get(number) {
                None if at_end > self.cursor => {
                    losses.push((GapKind::SegmentLost, at_start, was.len));
                }
                None => {}
                Some(now) if now.dev != was.dev || now.ino != was.ino => {
                    losses.push((GapKind::IdentityChanged, at_start, was.len));
                }
                Some(now) if now.len < was.len => {
                    losses.push((
                        GapKind::Truncated,
                        Position {
                            segment: *number,
                            offset: now.len,
                        },
                        was.len - now.len,
                    ));
                }
                Some(_) => {}
            }
        }
        let changed = !losses.is_empty();
        for (kind, at, lost) in losses {
            self.push_gap(kind, at, lost);
        }
        self.segments = found;
        if changed {
            self.generation += 1;
            // The cursor cannot stay past what the spool now holds.
            let frontier = self.frontier();
            if self.cursor > frontier {
                self.cursor = frontier;
            }
        }
        Ok(())
    }

    /// Digest of up to [`TAIL_CHECK_BYTES`] immediately before `at`, inside
    /// `at`'s own segment. `None` when there are none, or the file is gone.
    fn tail_digest(&self, at: Position) -> Option<[u8; 32]> {
        let seg = self.segments.get(&at.segment)?;
        let take = at.offset.min(TAIL_CHECK_BYTES);
        if take == 0 {
            return None;
        }
        let mut f = fs::File::open(self.path_of(seg)).ok()?;
        f.seek(SeekFrom::Start(at.offset - take)).ok()?;
        let mut buf = vec![0u8; take as usize];
        f.read_exact(&mut buf).ok()?;
        Some(Sha256::digest(&buf).into())
    }

    /// Notices that the bytes before the cursor are not the bytes that were
    /// there: a truncation that was refilled. The loss is recorded and the
    /// cursor goes back to the start of the segment, because everything the
    /// new content put before it is unseen.
    fn check_tail(&mut self) {
        let Some(was) = self.tail else { return };
        match self.tail_digest(self.cursor) {
            Some(now) if now == was => {}
            _ => {
                self.push_gap(
                    GapKind::Truncated,
                    Position {
                        segment: self.cursor.segment,
                        offset: 0,
                    },
                    self.cursor.offset,
                );
                self.generation += 1;
                self.cursor = Position {
                    segment: self.cursor.segment,
                    offset: 0,
                };
                self.tail = None;
                self.served = None;
            }
        }
    }

    fn push_gap(&mut self, kind: GapKind, at: Position, bytes_lost: u64) {
        let seq = self.next_gap;
        self.next_gap += 1;
        self.gaps.push(Gap {
            seq,
            kind,
            at,
            bytes_lost,
            generation: self.generation + 1,
        });
    }

    /// Bytes from `at` to what the files hold right now. [`SpoolSource::health`]
    /// uses this instead of the recorded lengths, so a gate reads the lag the
    /// spool really has and not the lag of the last read.
    fn held_on_disk(&self, at: Position) -> u64 {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut held = 0u64;
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some((b's', number)) = parse_segment(&name.to_string_lossy()) else {
                continue;
            };
            let Ok(md) = entry.metadata() else { continue };
            held += if number < at.segment {
                0
            } else if number == at.segment {
                md.len().saturating_sub(at.offset)
            } else {
                md.len()
            };
        }
        held
    }

    /// Bytes from `at` to the frontier, as the last directory scan saw it.
    fn held_from(&self, at: Position) -> u64 {
        self.segments
            .values()
            .map(|s| {
                if s.number < at.segment {
                    0
                } else if s.number == at.segment {
                    s.len.saturating_sub(at.offset)
                } else {
                    s.len
                }
            })
            .sum()
    }

    /// Reads `want` bytes of the stream starting at `at`, following rotation.
    fn read_from(
        &self,
        at: Position,
        want: u64,
    ) -> Result<(Vec<u8>, Position, Vec<Span>), SourceFault> {
        let mut bytes = Vec::new();
        let mut layout: Vec<Span> = Vec::new();
        let mut pos = at;
        let mut left = want;
        let numbers: Vec<u64> = self.segments.keys().copied().collect();
        for number in numbers {
            if left == 0 {
                break;
            }
            let seg = self.segments[&number];
            if number < pos.segment {
                continue;
            }
            let start = if number == pos.segment { pos.offset } else { 0 };
            if start > seg.len {
                return Err(SourceFault::CursorOutOfRange);
            }
            let take = (seg.len - start).min(left);
            if take > 0 {
                let mut f = fs::File::open(self.path_of(&seg)).map_err(io)?;
                let md = f.metadata().map_err(io)?;
                if md.dev() != seg.dev || md.ino() != seg.ino {
                    return Err(SourceFault::StaleGeneration);
                }
                f.seek(SeekFrom::Start(start)).map_err(io)?;
                let mut buf = vec![0u8; take as usize];
                f.read_exact(&mut buf).map_err(io)?;
                bytes.extend_from_slice(&buf);
                layout.push((number, start, take));
                left -= take;
            }
            pos = Position {
                segment: number,
                offset: start + take,
            };
        }
        Ok((bytes, pos, layout))
    }

    /// Where the overlap starts: up to [`OVERLAP_BYTES`] before `at`, inside
    /// the bytes the spool still holds.
    fn overlap_start(&self, at: Position) -> Position {
        let mut want = OVERLAP_BYTES;
        let mut out = at;
        for number in self.segments.keys().rev() {
            let seg = self.segments[number];
            if seg.number > at.segment {
                continue;
            }
            let end = if seg.number == at.segment {
                at.offset
            } else {
                seg.len
            };
            let back = end.min(want);
            out = Position {
                segment: seg.number,
                offset: end - back,
            };
            want -= back;
            if want == 0 {
                break;
            }
        }
        out
    }
}

/// `s00000000000000000001.log` to `(b's', 1)`.
fn parse_segment(name: &str) -> Option<(u8, u64)> {
    let rest = name.strip_suffix(".log")?;
    let kind = *rest.as_bytes().first()?;
    if kind != b's' && kind != b'p' {
        return None;
    }
    let digits = &rest[1..];
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((kind, digits.parse().ok()?))
}

impl LogSource for SpoolSource {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn open(&mut self, from: Option<&Cursor>) -> Result<Cursor, SourceFault> {
        self.scan_dir()?;
        let start = match from {
            None => self
                .segments
                .keys()
                .next()
                .map(|n| Position {
                    segment: *n,
                    offset: 0,
                })
                .unwrap_or_default(),
            Some(c) => {
                if c.source != self.source_id {
                    return Err(SourceFault::StaleGeneration);
                }
                if c.at.segment >= PUBLIC_SEGMENT_BASE {
                    return Err(SourceFault::ForeignOffsetSpace);
                }
                // The caller's generation is the authority: a fresh worker
                // has no history, so it adopts the durable one and only ever
                // increments it. Within a session the generation is then
                // pinned, and a receipt from another one is refused.
                self.generation = c.generation;
                match self.segments.get(&c.at.segment).copied() {
                    Some(s) if c.at.offset <= s.len => c.at,
                    // The file at that segment is shorter than the cursor.
                    // The bytes between are unseen, so this is a loss, not a
                    // resume.
                    Some(s) => {
                        self.push_gap(
                            GapKind::Restart,
                            Position {
                                segment: c.at.segment,
                                offset: s.len,
                            },
                            c.at.offset - s.len,
                        );
                        self.generation += 1;
                        Position {
                            segment: c.at.segment,
                            offset: s.len,
                        }
                    }
                    // Nothing is retained yet: the cursor still stands.
                    None if self.segments.is_empty() => c.at,
                    // The segment the cursor names is gone.
                    None => {
                        self.push_gap(GapKind::Restart, c.at, 0);
                        self.generation += 1;
                        self.segments
                            .keys()
                            .next()
                            .map(|n| Position {
                                segment: *n,
                                offset: 0,
                            })
                            .unwrap_or_default()
                    }
                }
            }
        };
        self.cursor = start;
        self.served = None;
        self.tail = self.tail_digest(start);
        self.opened = true;
        Ok(Cursor {
            source: self.source_id.clone(),
            generation: self.generation,
            at: start,
        })
    }

    fn read_batch(&mut self, max_bytes: u64) -> Result<Batch, SourceFault> {
        if !self.opened {
            return Err(SourceFault::Closed);
        }
        self.scan_dir()?;
        self.check_tail();
        // Overlap plus range must fit the scanner's cut, or the tail is acknowledged unscanned.
        let want = max_bytes.min(MAX_BATCH_BYTES - OVERLAP_BYTES);
        let at = self.cursor;
        let overlap_at = self.overlap_start(at);
        let (mut bytes, _, mut layout) = self.read_from(
            overlap_at,
            OVERLAP_BYTES.min(
                self.held_from(overlap_at)
                    .saturating_sub(self.held_from(at)),
            ),
        )?;
        let overlap = bytes.len();
        let (range, through, range_layout) = self.read_from(at, want)?;
        let scan_digest: [u8; 32] = Sha256::digest(&range).into();
        bytes.extend_from_slice(&range);
        layout.extend(range_layout);
        let gaps: Vec<Gap> = self
            .gaps
            .iter()
            .filter(|g| !self.acknowledged_gaps.contains(&g.seq))
            .filter(|g| g.at >= at && g.at <= through)
            .copied()
            .collect();
        self.served = Some((at, through, scan_digest));
        let held = self.held_from(through);
        Ok(Batch {
            source: self.source_id.clone(),
            generation: self.generation,
            from: at,
            through,
            bytes,
            overlap,
            layout,
            gaps,
            scan_digest,
            held_bytes: held,
            end_of_stream: held == 0,
        })
    }

    fn ack(&mut self, receipt: &Receipt) -> Result<Acked, SourceFault> {
        if !self.opened {
            return Err(SourceFault::Closed);
        }
        if receipt.through.segment >= PUBLIC_SEGMENT_BASE {
            return Err(SourceFault::ForeignOffsetSpace);
        }
        if let Some((through, digest)) = self.last_ack {
            if receipt.through == through && receipt.scan_digest == digest {
                // A lost reply. Answered from the record, not refused and not
                // applied twice.
                return Ok(Acked {
                    through,
                    replayed: true,
                });
            }
        }
        let Some((from, through, digest)) = self.served else {
            return Err(SourceFault::NothingServed);
        };
        if receipt.generation != self.generation {
            return Err(SourceFault::StaleGeneration);
        }
        if receipt.through != through || receipt.scan_digest != digest {
            // A receipt over redacted output, a replayed range or another
            // position. The cursor does not move, so the range is re-scanned.
            return Err(SourceFault::ScanNotOfRawBytes);
        }
        if !receipt.incidents_durable && self.defeat != Defeat::AckBeforeDurableIncidents {
            return Err(SourceFault::IncidentsNotDurable);
        }
        let owed: Vec<u64> = self
            .gaps
            .iter()
            .filter(|g| !self.acknowledged_gaps.contains(&g.seq))
            .filter(|g| g.at >= from && g.at <= through)
            .map(|g| g.seq)
            .collect();
        if owed.iter().any(|s| !receipt.gaps_acknowledged.contains(s)) {
            return Err(SourceFault::GapNotAcknowledged);
        }
        self.acknowledged_gaps.extend(owed);
        self.cursor = through;
        self.served = None;
        self.last_ack = Some((through, digest));
        self.tail = self.tail_digest(through);
        Ok(Acked {
            through,
            replayed: false,
        })
    }

    fn health(&self, now: u64) -> SourceHealth {
        if !self.opened {
            return SourceHealth::Unavailable {
                reason: SourceFault::Closed,
            };
        }
        if let Err(reason) = owner_only_dir(&self.dir) {
            return SourceHealth::Unavailable { reason };
        }
        let unacked_gaps = self
            .gaps
            .iter()
            .filter(|g| !self.acknowledged_gaps.contains(&g.seq))
            .count() as u64;
        if unacked_gaps > 0 {
            return SourceHealth::Gap { gaps: unacked_gaps };
        }
        let lag_bytes = self.held_on_disk(self.cursor);
        let lag_secs = now.saturating_sub(self.last_progress_at);
        if self.defeat != Defeat::IgnoreLag
            && (lag_bytes >= self.held_limit
                || (lag_bytes > 0 && lag_secs > self.lag_threshold_secs))
        {
            return SourceHealth::Stale {
                lag_bytes,
                lag_secs,
            };
        }
        SourceHealth::Fresh { lag_bytes }
    }

    fn close(&mut self) {
        self.opened = false;
        self.served = None;
    }

    fn note_progress(&mut self, now: u64) {
        self.last_progress_at = now;
    }

    fn set_defeat(&mut self, d: Defeat) {
        self.defeat = d;
    }
}
