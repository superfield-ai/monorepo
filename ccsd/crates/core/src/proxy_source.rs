//! The execution-proxy event source of [ADR 0006](../../../docs/adr/0006-monitoring.md):
//! a bounded stream of typed proxy events, read as a [`LogSource`].
//!
//! # The record format
//!
//! One event is one text line, version 1:
//!
//! ```text
//! ccsd-proxy-event/1 <request_id> <session> <destination> <status> <request_bytes> <response_bytes> <time_ms>\n
//! ```
//!
//! [`ProxyEvent`] is the typed form: a decimal `u64` request id, the 16-byte
//! session id as 32 lowercase hex digits, a destination (a DNS name or IPv4
//! address with an optional port), a decimal HTTP status, two decimal sizes
//! and the Unix time in milliseconds. A record is at most
//! [`MAX_RECORD_BYTES`] including its newline. There is no header, body,
//! authorization or free-text field, so the format has no place to put a
//! credential the proxy injected. The one field of text, the destination, is
//! held to host-name characters and the DNS length limits.
//!
//! That is a bound, not a guarantee. A hostile or buggy writer can still write
//! credential bytes into the stream: into a destination that is syntactically
//! valid (letters, digits, dots, hyphens), or into a record that does not
//! decode at all. So the adapter never trusts the parse. It serves every byte
//! raw, and the scanner reads those bytes. The parse only decides what is
//! counted: a record that does not decode, or is too long, is a counted gap
//! ([`GapKind::MalformedRecord`], [`GapKind::OversizeRecord`]), never a skip,
//! and a gap record carries a position and a count, never the record text.
//!
//! # The bounded queue
//!
//! [`ProxyStream`] is the queue between the writer and the reader. It holds at
//! most a fixed number of bytes. The writer is never paused and never waits:
//! when a push does not fit, the oldest bytes go. Bytes the reader had already
//! acknowledged are dropped for free. Bytes it had not are a loss: a
//! [`GapKind::Overflow`] gap with the dropped byte count, and a count of the
//! events those bytes touched in [`ProxyCoverage`]. The cursor cannot pass the
//! gap until the receipt names it, and [`ProxyCoverage::complete`] is false
//! from then on. A restarted reader opened on the same stream sees the same
//! unacknowledged gaps.
//!
//! # What is not claimed
//!
//! * The transport is `proxy_emit` (the proxy side) and `proxy_receiver` (the
//!   monitor side), a Unix stream socket. Events the proxy could not send
//!   arrive as a loss count and enter the queue through
//!   [`ProxyStream::record_transport_loss`]. Events the proxy wrote that the
//!   monitor died before reading are in no count: only the restarted
//!   monitor's [`GapKind::Restart`] gap covers them.
//! * The queue is in memory. A restart of the process that holds it loses it.
//!   After such a restart a core cursor beyond the new stream is a
//!   [`GapKind::Restart`] gap.
//! * The gap record in core's journal carries bytes lost. The count of events
//!   lost is in [`ProxyCoverage`] and [`DroppedRange`], not in the journal.
//! * An unterminated final record shorter than [`MAX_RECORD_BYTES`] is not
//!   served until its newline arrives, so a writer that dies mid-record leaves
//!   those few bytes unscanned. The source reports lag, not completeness.
//! * IPv6 destinations are malformed records.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};

use crate::log_source::{
    Acked, Batch, Cursor, Defeat, Gap, GapKind, LogSource, Position, Receipt, SourceFault,
    SourceHealth, MAX_BATCH_BYTES, MAX_LAG_SECS, OVERLAP_BYTES,
};

/// The record format version this module reads and writes.
pub const FORMAT_VERSION: u32 = 1;
const TAG: &str = "ccsd-proxy-event/1";

/// The longest record, newline included.
pub const MAX_RECORD_BYTES: usize = 512;

/// The DNS limit for a host name.
const MAX_HOST_BYTES: usize = 253;

/// Why a record is not an event. A fault never carries the record's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordFault {
    NotUtf8,
    /// A tag other than version 1.
    Version,
    /// Not exactly the eight fields.
    Fields,
    /// A number that is not plain decimal digits, or does not fit.
    Number,
    Session,
    Destination,
    /// The record is longer than [`MAX_RECORD_BYTES`].
    Oversize,
}

/// One proxied request, as the proxy reports it. Names match `proxy_ops`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyEvent {
    pub request_id: u64,
    pub session_id: [u8; 16],
    /// DNS name or IPv4 address, with an optional `:port`.
    pub destination: String,
    pub status: u16,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub time_ms: u64,
}

fn valid_destination(d: &str) -> bool {
    let (host, port) = match d.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (d, None),
    };
    if let Some(p) = port {
        if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if p.parse::<u32>().map_or(true, |n| n == 0 || n > 65535) {
            return false;
        }
    }
    if host.is_empty() || host.len() > MAX_HOST_BYTES {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn decimal(t: &str) -> Result<u64, RecordFault> {
    if t.is_empty() || t.len() > 20 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RecordFault::Number);
    }
    t.parse().map_err(|_| RecordFault::Number)
}

fn hex16(t: &str) -> Result<[u8; 16], RecordFault> {
    if t.len() != 32 {
        return Err(RecordFault::Session);
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        let pair = &t[2 * i..2 * i + 2];
        if !pair
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RecordFault::Session);
        }
        *o = u8::from_str_radix(pair, 16).map_err(|_| RecordFault::Session)?;
    }
    Ok(out)
}

impl ProxyEvent {
    /// The record, newline included. Refuses a destination the format cannot
    /// carry, so a writer built on this cannot emit a record the reader
    /// would count as malformed.
    pub fn encode(&self) -> Result<Vec<u8>, RecordFault> {
        if !valid_destination(&self.destination) {
            return Err(RecordFault::Destination);
        }
        let mut sess = String::with_capacity(32);
        for b in self.session_id {
            sess.push_str(&format!("{b:02x}"));
        }
        let line = format!(
            "{TAG} {} {sess} {} {} {} {} {}\n",
            self.request_id,
            self.destination,
            self.status,
            self.request_bytes,
            self.response_bytes,
            self.time_ms
        );
        if line.len() > MAX_RECORD_BYTES {
            return Err(RecordFault::Oversize);
        }
        Ok(line.into_bytes())
    }

    /// Decodes one record, with or without its trailing newline.
    pub fn decode(record: &[u8]) -> Result<ProxyEvent, RecordFault> {
        if record.len() > MAX_RECORD_BYTES {
            return Err(RecordFault::Oversize);
        }
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        let text = std::str::from_utf8(record).map_err(|_| RecordFault::NotUtf8)?;
        let f: Vec<&str> = text.split(' ').collect();
        if f.first()
            .is_some_and(|t| t.starts_with("ccsd-proxy-event/"))
            && f[0] != TAG
        {
            return Err(RecordFault::Version);
        }
        if f.len() != 8 || f[0] != TAG {
            return Err(RecordFault::Fields);
        }
        let status = decimal(f[4])?;
        if !(100..=599).contains(&status) {
            return Err(RecordFault::Number);
        }
        if !valid_destination(f[3]) {
            return Err(RecordFault::Destination);
        }
        Ok(ProxyEvent {
            request_id: decimal(f[1])?,
            session_id: hex16(f[2])?,
            destination: f[3].to_string(),
            status: status as u16,
            request_bytes: decimal(f[5])?,
            response_bytes: decimal(f[6])?,
            time_ms: decimal(f[7])?,
        })
    }
}

/// The answer to [`ProxyStream::offer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Accepted,
    /// The queue is full of unacknowledged bytes. Nothing was taken and
    /// nothing was lost: the writer keeps its bytes and tries again.
    Wait,
    /// The bytes can never fit this queue.
    TooLarge,
}

/// Unread bytes the queue dropped in one push, and the records they touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DroppedRange {
    pub seq: u64,
    /// Offset of the first lost byte.
    pub start: u64,
    pub bytes: u64,
    /// Records a lost byte belonged to, a record cut by two pushes once.
    pub events: u64,
    /// A reader has named this range as a gap. Later losses start a new range.
    pub sealed: bool,
}

/// What the source can say about how much of the stream it covered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProxyCoverage {
    pub events_decoded: u64,
    pub malformed_records: u64,
    pub oversize_records: u64,
    pub dropped_bytes: u64,
    pub dropped_events: u64,
    /// False once any byte was lost, or any record would not decode. It never
    /// goes back to true: complete scanning is not claimed after a loss.
    pub complete: bool,
}

struct Inner {
    buf: Vec<u8>,
    /// Stream offset of `buf[0]`.
    base: u64,
    capacity: usize,
    /// Highest offset a reader acknowledged: bytes below it are free to drop.
    acked: u64,
    drops: Vec<DroppedRange>,
    dropped_bytes: u64,
    dropped_events: u64,
    /// The record at the front already had a lost byte counted.
    record_counted: bool,
    last_dropped: Option<u8>,
    next_seq: u64,
    silent: bool,
    /// A pausable queue refuses what does not fit and tells the writer to
    /// wait. It never drops.
    pausable: bool,
    waits: u64,
}

/// The bounded queue between the proxy (writer) and the source (reader).
/// Clone it to hand the writer side to the fixture or a future transport.
#[derive(Clone)]
pub struct ProxyStream {
    inner: Arc<Mutex<Inner>>,
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ProxyStream {
    /// A queue that holds at most `capacity` bytes.
    pub fn new(capacity: usize) -> ProxyStream {
        ProxyStream {
            inner: Arc::new(Mutex::new(Inner {
                buf: Vec::new(),
                base: 0,
                capacity: capacity.max(1),
                acked: 0,
                drops: Vec::new(),
                dropped_bytes: 0,
                dropped_events: 0,
                record_counted: false,
                last_dropped: None,
                next_seq: 0,
                silent: false,
                pausable: false,
                waits: 0,
            })),
        }
    }

    /// A queue whose writer can be told to wait. [`ProxyStream::offer`]
    /// refuses what does not fit and drops nothing. The proxy path is not
    /// pausable: a proxy that waits stalls a workload request.
    pub fn pausable(capacity: usize) -> ProxyStream {
        let s = ProxyStream::new(capacity);
        lock(&s.inner).pausable = true;
        s
    }

    /// Offers bytes to the queue. On a pausable queue a full queue answers
    /// [`Offer::Wait`] and takes nothing. Bytes the reader already
    /// acknowledged are freed first, so a caught-up reader never makes the
    /// writer wait. On an unpausable queue this is [`ProxyStream::push`].
    pub fn offer(&self, bytes: &[u8]) -> Offer {
        let mut g = lock(&self.inner);
        if !g.pausable {
            g.push_bounded(bytes);
            return Offer::Accepted;
        }
        if bytes.len() > g.capacity {
            return Offer::TooLarge;
        }
        if g.buf.len() + bytes.len() > g.capacity {
            let free = (g.acked.saturating_sub(g.base) as usize).min(g.buf.len());
            if free > 0 {
                g.buf.drain(..free);
                g.base += free as u64;
            }
        }
        if g.buf.len() + bytes.len() > g.capacity {
            g.waits += 1;
            return Offer::Wait;
        }
        g.buf.extend_from_slice(bytes);
        Offer::Accepted
    }

    /// How many times a pausable queue told its writer to wait.
    pub fn writer_waits(&self) -> u64 {
        lock(&self.inner).waits
    }

    /// Bytes held now. Never more than the capacity.
    pub fn held_bytes(&self) -> usize {
        lock(&self.inner).buf.len()
    }

    /// Appends bytes. Never blocks and never refuses: what does not fit
    /// pushes the oldest bytes out.
    pub fn push(&self, bytes: &[u8]) {
        let mut g = lock(&self.inner);
        if g.pausable {
            // A writer that ignores the wait is a bug in the writer. The
            // refused bytes are counted, never silently lost.
            drop(g);
            if self.offer(bytes) != Offer::Accepted {
                self.record_transport_loss(1);
            }
            return;
        }
        g.push_bounded(bytes);
    }

    /// Appends one typed event.
    pub fn push_event(&self, e: &ProxyEvent) -> Result<(), RecordFault> {
        self.push(&e.encode()?);
        Ok(())
    }

    /// Records `events` the writer reports it could not send (the transport
    /// was down or full). No byte of them ever reached the queue, so the
    /// range is empty and sits at the frontier: a [`GapKind::Overflow`] gap
    /// with 0 bytes known lost and `events` counted in [`ProxyCoverage`].
    /// Never blocks, and zero events record nothing.
    pub fn record_transport_loss(&self, events: u64) {
        let mut g = lock(&self.inner);
        if events == 0 || g.silent {
            return;
        }
        let start = g.base + g.buf.len() as u64;
        match g.drops.last_mut() {
            Some(d) if !d.sealed && d.start + d.bytes == start => d.events += events,
            _ => {
                let seq = g.seq();
                g.drops.push(DroppedRange {
                    seq,
                    start,
                    bytes: 0,
                    events,
                    sealed: false,
                });
            }
        }
        g.dropped_events += events;
    }

    /// One past the last byte written.
    pub fn frontier(&self) -> u64 {
        let g = lock(&self.inner);
        g.base + g.buf.len() as u64
    }

    /// Dropped ranges no reader has acknowledged yet.
    pub fn unacknowledged_drops(&self) -> Vec<DroppedRange> {
        lock(&self.inner).drops.clone()
    }
}

impl Inner {
    /// Appends in capacity-sized pieces, so a record larger than the queue
    /// never makes the buffer larger than twice its capacity.
    fn push_bounded(&mut self, bytes: &[u8]) {
        for piece in bytes.chunks(self.capacity) {
            self.buf.extend_from_slice(piece);
            if self.buf.len() > self.capacity {
                let n = self.buf.len() - self.capacity;
                self.drop_front(n);
            }
        }
    }

    fn seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn drop_front(&mut self, n: usize) {
        let lost_from = self.acked.saturating_sub(self.base).min(n as u64) as usize;
        let mut events = 0u64;
        for (i, b) in self.buf[..n].iter().enumerate() {
            if i >= lost_from {
                if !self.record_counted {
                    events += 1;
                    self.record_counted = true;
                }
                if *b == b'\n' {
                    self.record_counted = false;
                }
            } else if *b == b'\n' {
                self.record_counted = false;
            }
        }
        self.last_dropped = self.buf[n - 1..n].first().copied();
        let lost = (n - lost_from) as u64;
        if lost > 0 && !self.silent {
            let start = self.base + lost_from as u64;
            match self.drops.last_mut() {
                // Contiguous with a range no reader has named yet: one loss.
                Some(d) if !d.sealed && d.start + d.bytes == start => {
                    d.bytes += lost;
                    d.events += events;
                }
                _ => {
                    let seq = self.seq();
                    self.drops.push(DroppedRange {
                        seq,
                        start,
                        bytes: lost,
                        events,
                        sealed: false,
                    });
                }
            }
            self.dropped_bytes += lost;
            self.dropped_events += events;
        }
        self.buf.drain(..n);
        self.base += n as u64;
    }
}

struct Served {
    through: u64,
    digest: [u8; 32],
    gaps: Vec<Gap>,
    decoded: u64,
    malformed: u64,
    oversize: u64,
    /// Whether the next record's bytes are the tail of a record already
    /// counted.
    resync_after: bool,
}

/// The proxy event stream as a [`LogSource`]. Offsets are in segment 0.
pub struct ProxySource {
    source_id: String,
    stream: ProxyStream,
    generation: u64,
    cursor: u64,
    resync: bool,
    served: Option<Served>,
    last_ack: Option<(Position, [u8; 32])>,
    /// Overflow gaps picked up from the stream and not yet acknowledged.
    drop_gaps: Vec<Gap>,
    /// Parse gaps of the batch last served, keyed by kind and first offset so
    /// a re-read names the same record.
    parse_seqs: BTreeMap<(u8, u64), u64>,
    events: Vec<ProxyEvent>,
    coverage: ProxyCoverage,
    last_progress_at: u64,
    held_limit: u64,
    lag_threshold_secs: u64,
    opened: bool,
    defeat: Defeat,
}

impl ProxySource {
    /// `now` starts the lag clock. `held_limit` is the unread backlog at
    /// which the source reports itself stale.
    pub fn new(source_id: &str, stream: ProxyStream, now: u64, held_limit: u64) -> ProxySource {
        ProxySource {
            source_id: source_id.to_string(),
            stream,
            generation: 0,
            cursor: 0,
            resync: false,
            served: None,
            last_ack: None,
            drop_gaps: Vec::new(),
            parse_seqs: BTreeMap::new(),
            events: Vec::new(),
            coverage: ProxyCoverage {
                complete: true,
                ..ProxyCoverage::default()
            },
            last_progress_at: now,
            held_limit,
            lag_threshold_secs: MAX_LAG_SECS,
            opened: false,
            defeat: Defeat::None,
        }
    }

    pub fn set_lag_threshold(&mut self, secs: u64) {
        self.lag_threshold_secs = secs;
    }

    /// The events decoded from the batch last served. Replaced by each read.
    pub fn last_events(&self) -> &[ProxyEvent] {
        &self.events
    }

    /// What this source covered so far. Counts of decoded, malformed and
    /// oversize records move when a batch is acknowledged, so a re-read is
    /// not counted twice. Dropped counts are the stream's.
    pub fn coverage(&self) -> ProxyCoverage {
        let g = lock(&self.stream.inner);
        let mut c = self.coverage;
        c.dropped_bytes = g.dropped_bytes;
        c.dropped_events = g.dropped_events;
        c.complete = c.complete
            && g.dropped_bytes == 0
            && g.dropped_events == 0
            && c.malformed_records == 0
            && c.oversize_records == 0;
        c
    }

    fn unacked_gaps(&self, g: &Inner) -> u64 {
        let drops = g
            .drops
            .iter()
            .filter(|d| !self.drop_gaps.iter().any(|x| x.seq == d.seq))
            .count();
        let parse = self.served.as_ref().map_or(0, |s| {
            s.gaps
                .iter()
                .filter(|x| matches!(x.kind, GapKind::MalformedRecord | GapKind::OversizeRecord))
                .count()
        });
        (drops + self.drop_gaps.len() + parse) as u64
    }
}

impl LogSource for ProxySource {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn open(&mut self, from: Option<&Cursor>) -> Result<Cursor, SourceFault> {
        let mut g = lock(&self.stream.inner);
        g.silent = self.defeat == Defeat::DropSilently;
        let frontier = g.base + g.buf.len() as u64;
        let start = match from {
            None => g.base,
            Some(c) => {
                if c.source != self.source_id {
                    return Err(SourceFault::StaleGeneration);
                }
                if c.at.segment != 0 {
                    return Err(SourceFault::ForeignOffsetSpace);
                }
                self.generation = c.generation;
                let at = c.at.offset;
                if at > frontier {
                    // A stream shorter than the cursor: the writer restarted
                    // with a fresh queue. The bytes between are unseen.
                    let seq = g.seq();
                    self.generation += 1;
                    self.drop_gaps.push(Gap {
                        seq,
                        kind: GapKind::Restart,
                        at: Position {
                            segment: 0,
                            offset: frontier,
                        },
                        bytes_lost: at - frontier,
                        generation: self.generation,
                    });
                    frontier
                } else {
                    at
                }
            }
        };
        g.acked = g.acked.max(start);
        self.cursor = start;
        // The byte before the cursor says whether the cursor is mid-record.
        self.resync = if start == 0 {
            false
        } else if start > g.base {
            g.buf[(start - g.base - 1) as usize] != b'\n'
        } else {
            g.last_dropped.is_some_and(|b| b != b'\n')
        };
        self.served = None;
        self.opened = true;
        Ok(Cursor {
            source: self.source_id.clone(),
            generation: self.generation,
            at: Position {
                segment: 0,
                offset: start,
            },
        })
    }

    fn read_batch(&mut self, max_bytes: u64) -> Result<Batch, SourceFault> {
        if !self.opened {
            return Err(SourceFault::Closed);
        }
        let want = max_bytes.min(MAX_BATCH_BYTES - OVERLAP_BYTES) as usize;
        let mut g = lock(&self.stream.inner);
        g.silent = self.defeat == Defeat::DropSilently;
        // Losses since the last read become gaps, each named once.
        let mut fresh = Vec::new();
        for d in g.drops.iter_mut().filter(|d| !d.sealed) {
            d.sealed = true;
            fresh.push(*d);
        }
        for d in fresh {
            self.generation += 1;
            self.drop_gaps.push(Gap {
                seq: d.seq,
                kind: GapKind::Overflow,
                at: Position {
                    segment: 0,
                    offset: d.start,
                },
                bytes_lost: d.bytes,
                generation: self.generation,
            });
        }
        if self.cursor < g.base {
            // Everything between was dropped. Under a defeat run nothing
            // recorded it, and the cursor moves over it silently.
            self.cursor = g.base;
            self.resync = g.last_dropped.is_some_and(|b| b != b'\n');
        }
        let start = self.cursor;
        let held_all = (g.base + g.buf.len() as u64) - start;
        let rel = (start - g.base) as usize;
        let window = &g.buf[rel..rel + (held_all as usize).min(want)];
        let range_len = match window.iter().rposition(|b| *b == b'\n') {
            Some(i) => i + 1,
            // No newline yet: an unfinished record waits, a record already past
            // the bound is served whole and counted as oversize.
            None if window.len() >= MAX_RECORD_BYTES => window.len(),
            None => 0,
        };
        let range: Vec<u8> = window[..range_len].to_vec();
        let silent = self.defeat == Defeat::DropSilently;

        let mut events = Vec::new();
        let (mut malformed, mut oversize) = (0u64, 0u64);
        let (mut first_malformed, mut first_oversize) = (None, None);
        let (mut malformed_bytes, mut oversize_bytes) = (0u64, 0u64);
        let mut resync = self.resync;
        let mut pos = 0usize;
        for line in range.split_inclusive(|b| *b == b'\n') {
            let at = start + pos as u64;
            pos += line.len();
            let terminated = line.last() == Some(&b'\n');
            if resync {
                resync = !terminated;
                continue;
            }
            if !terminated || line.len() > MAX_RECORD_BYTES {
                oversize += 1;
                oversize_bytes += line.len() as u64;
                first_oversize.get_or_insert(at);
                resync = !terminated;
                continue;
            }
            match ProxyEvent::decode(line) {
                Ok(e) => events.push(e),
                Err(_) => {
                    malformed += 1;
                    malformed_bytes += line.len() as u64;
                    first_malformed.get_or_insert(at);
                }
            }
        }

        let mut gaps = self.drop_gaps.clone();
        for (kind, first, bytes) in [
            (GapKind::MalformedRecord, first_malformed, malformed_bytes),
            (GapKind::OversizeRecord, first_oversize, oversize_bytes),
        ] {
            let Some(at) = first else { continue };
            if silent {
                continue;
            }
            let seq = match self.parse_seqs.get(&(kind.code(), at)) {
                Some(s) => *s,
                None => {
                    let s = g.seq();
                    self.parse_seqs.insert((kind.code(), at), s);
                    s
                }
            };
            gaps.push(Gap {
                seq,
                kind,
                at: Position {
                    segment: 0,
                    offset: at,
                },
                bytes_lost: bytes,
                generation: self.generation,
            });
        }

        if silent {
            (malformed, oversize) = (0, 0);
        }
        let overlap = (start - g.base).min(OVERLAP_BYTES) as usize;
        let mut bytes = g.buf[rel - overlap..rel].to_vec();
        bytes.extend_from_slice(&range);
        let digest: [u8; 32] = Sha256::digest(&range).into();
        let through = start + range_len as u64;
        let held = (g.base + g.buf.len() as u64) - through;
        self.served = Some(Served {
            through,
            digest,
            gaps: gaps.clone(),
            decoded: events.len() as u64,
            malformed,
            oversize,
            resync_after: resync,
        });
        self.events = events;
        Ok(Batch {
            source: self.source_id.clone(),
            generation: self.generation,
            from: Position {
                segment: 0,
                offset: start,
            },
            through: Position {
                segment: 0,
                offset: through,
            },
            layout: vec![(0, start - overlap as u64, bytes.len() as u64)],
            bytes,
            overlap,
            gaps,
            scan_digest: digest,
            held_bytes: held,
            end_of_stream: held == 0,
        })
    }

    fn ack(&mut self, receipt: &Receipt) -> Result<Acked, SourceFault> {
        if !self.opened {
            return Err(SourceFault::Closed);
        }
        if receipt.through.segment != 0 {
            return Err(SourceFault::ForeignOffsetSpace);
        }
        if let Some((through, digest)) = self.last_ack {
            if receipt.through == through && receipt.scan_digest == digest {
                return Ok(Acked {
                    through,
                    replayed: true,
                });
            }
        }
        let Some(s) = self.served.as_ref() else {
            return Err(SourceFault::NothingServed);
        };
        if receipt.generation != self.generation {
            return Err(SourceFault::StaleGeneration);
        }
        if receipt.through.offset != s.through || receipt.scan_digest != s.digest {
            return Err(SourceFault::ScanNotOfRawBytes);
        }
        if !receipt.incidents_durable {
            return Err(SourceFault::IncidentsNotDurable);
        }
        if s.gaps
            .iter()
            .any(|x| !receipt.gaps_acknowledged.contains(&x.seq))
        {
            return Err(SourceFault::GapNotAcknowledged);
        }
        let s = self.served.take().expect("checked above");
        let mut g = lock(&self.stream.inner);
        let named: Vec<u64> = s.gaps.iter().map(|x| x.seq).collect();
        g.drops.retain(|d| !named.contains(&d.seq));
        self.drop_gaps.retain(|x| !named.contains(&x.seq));
        self.parse_seqs.retain(|(_, at), _| *at >= s.through);
        g.acked = g.acked.max(s.through);
        self.cursor = s.through;
        self.resync = s.resync_after;
        self.coverage.events_decoded += s.decoded;
        self.coverage.malformed_records += s.malformed;
        self.coverage.oversize_records += s.oversize;
        let through = Position {
            segment: 0,
            offset: s.through,
        };
        self.last_ack = Some((through, s.digest));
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
        let g = lock(&self.stream.inner);
        let gaps = self.unacked_gaps(&g);
        if gaps > 0 {
            return SourceHealth::Gap { gaps };
        }
        let lag_bytes = (g.base + g.buf.len() as u64).saturating_sub(self.cursor);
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
        lock(&self.stream.inner).silent = d == Defeat::DropSilently;
    }
}

#[cfg(test)]
#[path = "proxy_source_tests.rs"]
mod tests;
