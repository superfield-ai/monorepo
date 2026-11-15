//! The configured-file leak source of [ADR 0006](../../../docs/adr/0006-monitoring.md):
//! one agent log file, written by any program, read as a [`LogSource`].
//!
//! [`crate::log_source::SpoolSource`] reads a capture spool whose writer
//! cooperates (numbered segments, never reused). An agent's own log file does
//! not cooperate: it is renamed away, copy-truncated, unlinked, replaced and
//! chmodded by whatever manages it. This adapter keeps the same contract over
//! that file and fails closed on each of those events.
//!
//! Identity. A byte is `(generation, segment, offset)`. A *segment* here is
//! one extent of the file's life, numbered by this adapter and carried in
//! core's cursor. The file at the configured path is tracked by `(dev, inode)`
//! on a held descriptor, never by pathname:
//!
//! * Rename rotation: the path now names another file. The old descriptor is
//!   kept and drained to its end, and only then is the new file read. The
//!   next segment number starts the new file. No bytes are lost, so the
//!   generation does not change.
//! * Truncation and copytruncate: the same file got shorter, or its bytes
//!   before the cursor are not the bytes that were there (the file was cut and
//!   refilled past the cursor). A new segment starts at offset 0, the
//!   generation increments, and a [`GapKind::Truncated`] record is made. The
//!   cursor cannot pass it until the receipt names it.
//! * Unlinked file: the held descriptor still drains. Once it is empty the
//!   source answers [`SourceFault::SourceMissing`] and the cursor stays.
//! * Permission loss: the path refusing a read is
//!   [`SourceFault::PermissionLost`], even with bytes an open descriptor could
//!   still serve. The cursor stays.
//! * Overflow: more than a bounded number of rotated files waiting undrained
//!   drops the oldest with a [`GapKind::SegmentLost`] record. A backlog at the
//!   held limit reports [`SourceHealth::Stale`].
//!
//! Batches follow the shared contract: at most `MAX_BATCH_BYTES` in all, of
//! which the acknowledgeable range is at most `MAX_BATCH_BYTES -
//! OVERLAP_BYTES`, so nothing is acknowledged unscanned. The overlap is kept
//! from the acknowledged bytes in memory, so it also crosses a rotation after
//! the old descriptor is gone. The receipt checks are those of `SpoolSource`.
//!
//! The adapter owns no durable state. On restart it adopts core's cursor and
//! has no memory of the file's earlier identity. It can detect a file shorter
//! than the cursor, and a rewritten tail once the cursor is acknowledged
//! again, but it cannot tell that a file was renamed and replaced by one at
//! least as long while it was down.
//!
//! Not detected, and not claimed: two rotations between one read and the next
//! (the middle file is never seen, so it is not a gap either), bytes appended
//! to a rotated file after its descriptor was dropped, and a truncation that
//! is refilled to the same 64 bytes before the cursor.

use std::fs::{self, File};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::log_source::{
    Acked, Batch, Cursor, Defeat, Gap, GapKind, LogSource, Position, Receipt, SourceFault,
    SourceHealth, Span, MAX_BATCH_BYTES, MAX_LAG_SECS, OVERLAP_BYTES,
};

/// Bytes before the cursor digested to notice a refilled truncation.
const TAIL_CHECK_BYTES: u64 = 64;

/// Rotated files kept open, undrained, before the oldest is dropped as a loss.
pub const DEFAULT_MAX_DRAINING: usize = 8;

fn io(_: std::io::Error) -> SourceFault {
    SourceFault::Unreadable
}

/// One life of the file: a held descriptor and the identity it was opened as.
struct Extent {
    number: u64,
    file: File,
    dev: u64,
    ino: u64,
    /// The length the last scan saw, so a shorter file is noticed.
    seen_len: u64,
}

impl Extent {
    fn len(&self) -> u64 {
        self.file
            .metadata()
            .map(|m| m.len())
            .unwrap_or(self.seen_len)
    }
}

/// The last acknowledged bytes, kept to be the next batch's overlap.
#[derive(Default)]
struct History {
    bytes: Vec<u8>,
    layout: Vec<Span>,
    /// The position just after the last byte held.
    end: Position,
}

struct Served {
    from: Position,
    through: Position,
    digest: [u8; 32],
    range: Vec<u8>,
    layout: Vec<Span>,
}

/// One configured agent log file as a [`LogSource`].
pub struct FileSource {
    source_id: String,
    path: PathBuf,
    generation: u64,
    /// Oldest first. The last is the file the path names now.
    extents: Vec<Extent>,
    cursor: Position,
    served: Option<Served>,
    last_ack: Option<(Position, [u8; 32])>,
    tail: Option<[u8; 32]>,
    history: History,
    missing: bool,
    gaps: Vec<Gap>,
    acknowledged_gaps: Vec<u64>,
    next_gap: u64,
    last_progress_at: u64,
    held_limit: u64,
    lag_threshold_secs: u64,
    max_draining: usize,
    opened: bool,
    defeat: Defeat,
}

impl FileSource {
    /// `path` is the one configured log file. Nothing is read until
    /// [`LogSource::open`]. `now` starts the lag clock.
    pub fn new(source_id: &str, path: &Path, now: u64, held_limit: u64) -> FileSource {
        FileSource {
            source_id: source_id.to_string(),
            path: path.to_path_buf(),
            generation: 0,
            extents: Vec::new(),
            cursor: Position::default(),
            served: None,
            last_ack: None,
            tail: None,
            history: History::default(),
            missing: false,
            gaps: Vec::new(),
            acknowledged_gaps: Vec::new(),
            next_gap: 0,
            last_progress_at: now,
            held_limit,
            lag_threshold_secs: MAX_LAG_SECS,
            max_draining: DEFAULT_MAX_DRAINING,
            opened: false,
            defeat: Defeat::None,
        }
    }

    pub fn set_lag_threshold(&mut self, secs: u64) {
        self.lag_threshold_secs = secs;
    }

    pub fn set_max_draining(&mut self, n: usize) {
        self.max_draining = n;
    }

    /// Losses the adapter has recorded, in order.
    pub fn gaps(&self) -> &[Gap] {
        &self.gaps
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// `(dev, inode)` of the file the path named at the last scan.
    pub fn identity(&self) -> Option<(u64, u64)> {
        self.extents.last().map(|e| (e.dev, e.ino))
    }

    /// Opens the path. `None` when it names nothing.
    fn open_path(&self) -> Result<Option<(File, fs::Metadata)>, SourceFault> {
        match File::open(&self.path) {
            Ok(f) => {
                let md = f.metadata().map_err(io)?;
                if !md.is_file() {
                    return Err(SourceFault::Unreadable);
                }
                Ok(Some((f, md)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(SourceFault::PermissionLost)
            }
            Err(_) => Err(SourceFault::Unreadable),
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
        self.generation += 1;
    }

    fn forget_stream_behind_cursor(&mut self) {
        self.served = None;
        self.tail = None;
        self.history = History::default();
    }

    /// Looks at the path once: a changed identity is a rotation, a missing
    /// path is remembered, a refused path is a fault.
    fn scan(&mut self) -> Result<(), SourceFault> {
        let Some((file, md)) = self.open_path()? else {
            self.missing = true;
            return Ok(());
        };
        self.missing = false;
        let rotated = match self.extents.last() {
            Some(head) => head.dev != md.dev() || head.ino != md.ino(),
            None => true,
        };
        if rotated {
            // The old descriptor stays in `extents` to be drained first.
            let number = self.extents.last().map_or(1, |h| h.number + 1);
            self.extents.push(Extent {
                number,
                file,
                dev: md.dev(),
                ino: md.ino(),
                seen_len: md.len(),
            });
            self.enforce_draining_cap();
        }
        Ok(())
    }

    /// More rotated files waiting than the bound: the oldest goes, as a
    /// recorded loss when the cursor had not finished it.
    fn enforce_draining_cap(&mut self) {
        while self.extents.len() > self.max_draining + 1 {
            let old = self.extents.remove(0);
            let next = self.extents[0].number;
            if self.cursor.segment <= old.number {
                let unread = if self.cursor.segment == old.number {
                    old.len().saturating_sub(self.cursor.offset)
                } else {
                    old.len()
                };
                self.push_gap(
                    GapKind::SegmentLost,
                    Position {
                        segment: next,
                        offset: 0,
                    },
                    unread,
                );
                self.cursor = Position {
                    segment: next,
                    offset: 0,
                };
                self.forget_stream_behind_cursor();
            }
        }
    }

    /// The head file got shorter, or its bytes before the cursor changed.
    fn check_head(&mut self) {
        if self.defeat == Defeat::SkipFileGapCheck {
            return;
        }
        let Some(head) = self.extents.last() else {
            return;
        };
        let (was, now) = (head.seen_len, head.len());
        if now < was {
            self.on_truncation(was, now);
            return;
        }
        let head_number = head.number;
        if let Some(digest) = self.tail {
            if self.cursor.segment == head_number && self.tail_digest(self.cursor) != Some(digest) {
                self.on_truncation(self.cursor.offset, now);
                return;
            }
        }
        if let Some(h) = self.extents.last_mut() {
            h.seen_len = now;
        }
    }

    /// Opens a new segment on the head file and records what was lost.
    fn on_truncation(&mut self, was_len: u64, new_len: u64) {
        let head = self.extents.last().expect("a head exists");
        let n = head.number;
        let lost = if self.cursor.segment == n {
            was_len.saturating_sub(self.cursor.offset)
        } else {
            was_len
        };
        let start = Position {
            segment: n + 1,
            offset: 0,
        };
        self.push_gap(GapKind::Truncated, start, lost);
        let head = self.extents.last_mut().expect("a head exists");
        head.number = n + 1;
        head.seen_len = new_len;
        if self.cursor.segment == n {
            self.cursor = start;
            self.forget_stream_behind_cursor();
        }
    }

    /// Digest of up to [`TAIL_CHECK_BYTES`] before `at`, inside `at`'s segment.
    fn tail_digest(&self, at: Position) -> Option<[u8; 32]> {
        let ext = self.extents.iter().find(|e| e.number == at.segment)?;
        let take = at.offset.min(TAIL_CHECK_BYTES);
        if take == 0 {
            return None;
        }
        let mut buf = vec![0u8; take as usize];
        ext.file.read_exact_at(&mut buf, at.offset - take).ok()?;
        Some(Sha256::digest(&buf).into())
    }

    fn tail_for_cursor(&self) -> Option<[u8; 32]> {
        match self.extents.last() {
            Some(h) if h.number == self.cursor.segment => self.tail_digest(self.cursor),
            _ => None,
        }
    }

    /// Bytes from `at` to what the held files hold now.
    fn held_from(&self, at: Position) -> u64 {
        self.extents
            .iter()
            .map(|e| {
                if e.number < at.segment {
                    0
                } else if e.number == at.segment {
                    e.len().saturating_sub(at.offset)
                } else {
                    e.len()
                }
            })
            .sum()
    }

    /// Reads up to `want` bytes from `at`, oldest file first.
    fn read_range(
        &self,
        at: Position,
        want: u64,
    ) -> Result<(Vec<u8>, Position, Vec<Span>), SourceFault> {
        let mut bytes = Vec::new();
        let mut layout: Vec<Span> = Vec::new();
        let mut pos = at;
        let mut left = want;
        for ext in &self.extents {
            if left == 0 {
                break;
            }
            if ext.number < at.segment {
                continue;
            }
            let len = ext.len();
            let mut start = if ext.number == at.segment {
                at.offset
            } else {
                0
            };
            if start > len {
                if self.defeat == Defeat::SkipFileGapCheck {
                    start = len;
                } else {
                    return Err(SourceFault::CursorOutOfRange);
                }
            }
            let take = (len - start).min(left);
            if take > 0 {
                let mut buf = vec![0u8; take as usize];
                ext.file.read_exact_at(&mut buf, start).map_err(io)?;
                bytes.extend_from_slice(&buf);
                layout.push((ext.number, start, take));
                left -= take;
            }
            pos = Position {
                segment: ext.number,
                offset: start + take,
            };
        }
        Ok((bytes, pos, layout))
    }

    /// Fully read rotated files are closed. The head never is.
    fn drop_drained(&mut self) {
        while self.extents.len() > 1 {
            let e = &self.extents[0];
            let done = e.number < self.cursor.segment
                || (e.number == self.cursor.segment && self.cursor.offset >= e.len());
            if !done {
                break;
            }
            self.extents.remove(0);
        }
    }

    fn owed_gaps(&self, from: Position, through: Position) -> Vec<Gap> {
        self.gaps
            .iter()
            .filter(|g| !self.acknowledged_gaps.contains(&g.seq))
            .filter(|g| g.at >= from && g.at <= through)
            .copied()
            .collect()
    }

    /// Up to [`OVERLAP_BYTES`] of the head file before the cursor, for a
    /// restart that has no memory of what it acknowledged.
    fn history_from_file(&self, at: Position) -> History {
        let Some(ext) = self.extents.iter().find(|e| e.number == at.segment) else {
            return History::default();
        };
        let take = at.offset.min(OVERLAP_BYTES);
        let mut buf = vec![0u8; take as usize];
        if take == 0 || ext.file.read_exact_at(&mut buf, at.offset - take).is_err() {
            return History {
                end: at,
                ..History::default()
            };
        }
        History {
            bytes: buf,
            layout: vec![(at.segment, at.offset - take, take)],
            end: at,
        }
    }

    fn extend_history(&mut self, from: Position, through: Position) {
        let Some(served) = self.served.as_ref() else {
            return;
        };
        let (mut bytes, mut layout) = if self.history.end == from {
            (
                std::mem::take(&mut self.history.bytes),
                std::mem::take(&mut self.history.layout),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        bytes.extend_from_slice(&served.range);
        layout.extend(served.layout.iter().copied());
        let mut excess = (bytes.len() as u64).saturating_sub(OVERLAP_BYTES);
        bytes.drain(..excess as usize);
        while excess > 0 {
            let (seg, lo, count) = layout[0];
            if count <= excess {
                excess -= count;
                layout.remove(0);
            } else {
                layout[0] = (seg, lo + excess, count - excess);
                excess = 0;
            }
        }
        self.history = History {
            bytes,
            layout,
            end: through,
        };
    }
}

impl LogSource for FileSource {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn open(&mut self, from: Option<&Cursor>) -> Result<Cursor, SourceFault> {
        let (file, md) = self.open_path()?.ok_or(SourceFault::SourceMissing)?;
        self.missing = false;
        let number = match from {
            Some(c) => {
                if c.source != self.source_id {
                    return Err(SourceFault::StaleGeneration);
                }
                // The caller's generation is the authority, as for the spool.
                self.generation = c.generation;
                c.at.segment
            }
            None => 1,
        };
        self.extents = vec![Extent {
            number,
            file,
            dev: md.dev(),
            ino: md.ino(),
            seen_len: md.len(),
        }];
        let start = match from {
            None => Position {
                segment: number,
                offset: 0,
            },
            Some(c) if c.at.offset <= md.len() => c.at,
            // The file is shorter than the cursor: the bytes between are
            // unseen, so this is a loss and not a resume.
            Some(c) => {
                let at = Position {
                    segment: number,
                    offset: md.len(),
                };
                self.push_gap(GapKind::Restart, at, c.at.offset - md.len());
                at
            }
        };
        self.cursor = start;
        self.served = None;
        self.last_ack = None;
        self.history = self.history_from_file(start);
        self.tail = self.tail_for_cursor();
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
        self.scan()?;
        self.check_head();
        // Overlap plus range must fit the scanner's cut, or the tail is
        // acknowledged unscanned.
        let want = max_bytes.min(MAX_BATCH_BYTES - OVERLAP_BYTES);
        let at = self.cursor;
        let (range, through, range_layout) = self.read_range(at, want)?;
        if range.is_empty() && self.missing {
            return Err(SourceFault::SourceMissing);
        }
        let (mut bytes, mut layout) = if self.history.end == at {
            (self.history.bytes.clone(), self.history.layout.clone())
        } else {
            (Vec::new(), Vec::new())
        };
        let overlap = bytes.len();
        let scan_digest: [u8; 32] = Sha256::digest(&range).into();
        bytes.extend_from_slice(&range);
        layout.extend(range_layout.iter().copied());
        let gaps = self.owed_gaps(at, through);
        let held = self.held_from(through);
        self.served = Some(Served {
            from: at,
            through,
            digest: scan_digest,
            range,
            layout: range_layout,
        });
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
        if let Some((through, digest)) = self.last_ack {
            if receipt.through == through && receipt.scan_digest == digest {
                return Ok(Acked {
                    through,
                    replayed: true,
                });
            }
        }
        let Some(served) = self.served.as_ref() else {
            return Err(SourceFault::NothingServed);
        };
        let (from, through, digest) = (served.from, served.through, served.digest);
        if receipt.generation != self.generation {
            return Err(SourceFault::StaleGeneration);
        }
        if receipt.through != through || receipt.scan_digest != digest {
            return Err(SourceFault::ScanNotOfRawBytes);
        }
        if !receipt.incidents_durable && self.defeat != Defeat::AckBeforeDurableIncidents {
            return Err(SourceFault::IncidentsNotDurable);
        }
        let owed: Vec<u64> = self
            .owed_gaps(from, through)
            .iter()
            .map(|g| g.seq)
            .collect();
        if owed.iter().any(|s| !receipt.gaps_acknowledged.contains(s)) {
            return Err(SourceFault::GapNotAcknowledged);
        }
        self.acknowledged_gaps.extend(owed);
        self.extend_history(from, through);
        self.cursor = through;
        self.served = None;
        self.last_ack = Some((through, digest));
        self.drop_drained();
        self.tail = self.tail_for_cursor();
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
        let unseen = match self.open_path() {
            Err(reason) => return SourceHealth::Unavailable { reason },
            Ok(None) => {
                return SourceHealth::Unavailable {
                    reason: SourceFault::SourceMissing,
                }
            }
            Ok(Some((_, md))) => match self.extents.last() {
                Some(h) if h.dev == md.dev() && h.ino == md.ino() => 0,
                _ => md.len(),
            },
        };
        let unacked = self
            .gaps
            .iter()
            .filter(|g| !self.acknowledged_gaps.contains(&g.seq))
            .count() as u64;
        if unacked > 0 {
            return SourceHealth::Gap { gaps: unacked };
        }
        let lag_bytes = self.held_from(self.cursor) + unseen;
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

#[cfg(test)]
#[path = "file_source_tests.rs"]
mod tests;
