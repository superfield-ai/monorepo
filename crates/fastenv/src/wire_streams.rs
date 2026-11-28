// wire_streams.rs — the server half of `Backend::events` and `Backend::logs`:
// bounded, cancellable, authorized replay streams over the version 1 socket
// (feature `fastenv-wire-event-log-streams`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Runtime contract, version 1", "The
//     wire event and log streams, as implemented")
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md
//
// A request and its reply are one line each, so a stream gets a connection of
// its own: the open request is the first line on it, the reply says what was
// opened, and every line after it is a frame. The client cancels by closing
// its write half, which is also what a client that dies does, so no cancel
// opcode is needed and a vanished reader frees its stream.
//
// Rules this file keeps:
//   - A stream is scoped. An event stream serves one principal's own scope,
//     and the principal comes from the gate, never from the line. A log stream
//     names an incarnation, and which principal and service that incarnation
//     belongs to is the journal's record (`socket_grant::check_scope`).
//   - Authority is rechecked for the life of the stream, not only at the open:
//     before every batch the token, the pinned sender, the enrollment, the
//     revocations, the expiry and the grant are checked again
//     (`Authority::recheck_read`). A stream whose authority has gone ends with
//     `grant-revoked` instead of carrying one more byte.
//   - A stream is bounded twice over. The number open per principal is capped,
//     and each one reserves its buffer from the admission ledger before it
//     writes a frame, so a reader that stalls holds a charged, finite amount
//     and is released when it ends.
//   - A stalled reader is never served by discarding. The server stops reading
//     its source when the outbox is full, keeps the cursor where it is, and
//     resumes if the reader drains; past the stream's deadline the stream ends
//     and the reader resumes a new one at its own durable cursor. One reader
//     stalling never blocks another: each stream is its own connection and its
//     own thread, and no write ever blocks.
//   - A loss is explicit. An event cursor behind retention is
//     `gap { snapshot_revision, earliest_cursor }`; a public log position
//     behind retention or rotation is a `log_gap` naming the earliest position
//     still retained. Nothing silently resumes somewhere else.
//   - No raw byte leaves here. The log feed only ever calls
//     `Pipeline::read_public`, which opens the public stream's own files; the
//     two offset spaces are disjoint, so a raw position presented to a log
//     stream is refused by name (`unknown-public-segment`) and never answered
//     with the public bytes that happen to sit at that number.
//
// Not implemented here, and not claimed: the collector exporter of chapter 8
// (`fastenv-runtime-telemetry`), the monitor subscription (that is CCSD's and
// is reached only through `log_pipeline::Pipeline::enroll_monitor`, never
// through a wire stream), and `exec`'s stdout and stderr streams.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::{
    Cursor, IncarnationId, LogChunk, LogCursor, Refusal, Scope, StreamEnd, StreamItem,
    DEFAULT_STREAM_BUFFER, MAX_FRAME_BYTES, MAX_STREAM_BUFFER,
};
use crate::journal::{EventPage, Journal, JournalError};
use crate::log_pipeline::{
    GapRecord, Pipeline, PipelineError, PublicLogCursor, ScopedStreams, StreamIntent,
};
use crate::quota::admission::{Class, Kind, Ledger, ReserveRequest, Resources};
use crate::socket_grant::AdmittedAuthority;

/// The most streams one principal may hold open at once (the contract's
/// per-principal stream bound).
pub const MAX_STREAMS_PER_PRINCIPAL: usize = 16;
/// The longest a stream may stay open. A reader that wants more opens another
/// one at its own cursor.
pub const MAX_STREAM_DEADLINE: Duration = Duration::from_secs(600);
/// The default, when a reader asks for none.
pub const DEFAULT_STREAM_DEADLINE: Duration = Duration::from_secs(300);
/// How many bytes of encoded frames the server holds for one reader before it
/// stops reading the source. Charged to the grant as network buffer.
pub const DEFAULT_OUTBOX_BYTES: u64 = 64 * 1024;
/// How often the authority behind an open stream is checked again.
pub const DEFAULT_RECHECK_EVERY: Duration = Duration::from_millis(250);
/// How long one poll of the connection waits before the loop turns again.
const TICK: Duration = Duration::from_millis(25);
/// How long a stream that has ended goes on trying to deliver its last frame
/// and its end frame to a reader that has not been draining. It is a bound on
/// how long an ended stream holds its connection, and a reader that resumes
/// reading inside it learns why its stream ended instead of seeing only the
/// connection close.
const END_GRACE: Duration = Duration::from_secs(2);
/// How many recorded losses one gap frame names. A capture with more than
/// this says so by the count, never by a frame without a bound.
const MAX_RECORDED_GAPS: usize = 32;

/// Refusal reasons this file adds. The canon names none of them; each is a
/// refusal, so the direction is the safe one.
pub const STREAM_LIMIT: &str = "stream-limit";
pub const STREAM_BUDGET: &str = "stream-budget";
pub const STREAM_FIELD_UNKNOWN: &str = "stream-field-unknown";
pub const STREAM_NOT_SERVED: &str = "stream-not-served";

fn refuse(field: &str, reason: &str) -> Refusal {
    Refusal::new(field, reason, None)
}

// ---- what a caller asked for -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Events,
    Logs,
}

impl StreamKind {
    pub fn name(self) -> &'static str {
        match self {
            StreamKind::Events => "events",
            StreamKind::Logs => "logs",
        }
    }

    /// The query name that opens it, or `None` for any other query.
    pub fn of_query(q: &str) -> Option<StreamKind> {
        match q {
            "events" => Some(StreamKind::Events),
            "logs" => Some(StreamKind::Logs),
            _ => None,
        }
    }
}

/// One parsed stream open. Every field is refused by name, and nothing here is
/// authority: the principal is the gate's.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamOpen {
    pub kind: StreamKind,
    /// The scope an event stream is narrowed to.
    pub scope: Option<Scope>,
    /// The incarnation a log stream reads, and the optional narrowing of an
    /// event stream.
    pub incarnation: Option<IncarnationId>,
    pub after: Cursor,
    /// A position in the public stream's offset space. `segment: 0` is the
    /// start of what is retained: public segments are numbered from
    /// `log_pipeline::PUBLIC_SEGMENT_BASE`, so 0 names none of them.
    pub from: Option<LogCursor>,
    pub redaction_version: Option<String>,
    pub buffer: usize,
    pub deadline: Duration,
}

const OPEN_KEYS: &[&str] = &[
    "protocol",
    "query",
    "scope",
    "incarnation",
    "after",
    "from",
    "redaction_version",
    "stream",
];
const STREAM_KEYS: &[&str] = &["buffer", "deadline_ms"];

impl StreamOpen {
    /// Parse one open line. The token is already gone: the gate took it.
    pub fn parse(req: &Value) -> Result<StreamOpen, Refusal> {
        let top = req
            .as_object()
            .ok_or_else(|| refuse("request", STREAM_FIELD_UNKNOWN))?;
        for k in top.keys() {
            if !OPEN_KEYS.contains(&k.as_str()) {
                return Err(refuse(k, STREAM_FIELD_UNKNOWN));
            }
        }
        // The stream kind is the verb the gate's one reader names, not a second read of `query`.
        let verb =
            crate::socket_grant::verb_of(req).map_err(|_| refuse("query", STREAM_FIELD_UNKNOWN))?;
        let kind = verb
            .query()
            .and_then(StreamKind::of_query)
            .ok_or_else(|| refuse("query", STREAM_FIELD_UNKNOWN))?;
        let scope = match top.get("scope") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<Scope>(v.clone())
                    .map_err(|e| Refusal::new("scope", &e.to_string(), None))?,
            ),
        };
        let incarnation = match top.get("incarnation") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<IncarnationId>(v.clone())
                    .map_err(|e| Refusal::new("incarnation", &e.to_string(), None))?,
            ),
        };
        let after = match top.get("after") {
            None | Some(Value::Null) => Cursor(0),
            Some(v) => Cursor(
                v.as_u64()
                    .ok_or_else(|| refuse("after", STREAM_FIELD_UNKNOWN))?,
            ),
        };
        let from = match top.get("from") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<LogCursor>(v.clone())
                    .map_err(|e| Refusal::new("from", &e.to_string(), None))?,
            ),
        };
        let mut buffer = DEFAULT_STREAM_BUFFER;
        let mut deadline = DEFAULT_STREAM_DEADLINE;
        match top.get("stream") {
            None | Some(Value::Null) => {}
            Some(Value::Object(s)) => {
                for k in s.keys() {
                    if !STREAM_KEYS.contains(&k.as_str()) {
                        return Err(refuse(k, STREAM_FIELD_UNKNOWN));
                    }
                }
                if let Some(b) = s.get("buffer") {
                    buffer = b
                        .as_u64()
                        .ok_or_else(|| refuse("stream.buffer", STREAM_FIELD_UNKNOWN))?
                        as usize;
                }
                if let Some(d) = s.get("deadline_ms") {
                    deadline = Duration::from_millis(
                        d.as_u64()
                            .ok_or_else(|| refuse("stream.deadline_ms", STREAM_FIELD_UNKNOWN))?,
                    );
                }
            }
            Some(_) => return Err(refuse("stream", STREAM_FIELD_UNKNOWN)),
        }
        if kind == StreamKind::Events && scope.is_none() {
            return Err(refuse(
                "scope",
                "an event stream names the scope it replays",
            ));
        }
        if kind == StreamKind::Logs && incarnation.is_none() {
            return Err(refuse(
                "incarnation",
                "a log stream names the incarnation it reads",
            ));
        }
        Ok(StreamOpen {
            kind,
            scope,
            incarnation,
            after,
            from,
            redaction_version: top
                .get("redaction_version")
                .and_then(Value::as_str)
                .map(str::to_owned),
            // Both bounds are the server's. A request for more is clamped, not
            // refused: the reply says what it got.
            buffer: buffer.clamp(1, MAX_STREAM_BUFFER),
            deadline: deadline.clamp(TICK, MAX_STREAM_DEADLINE),
        })
    }
}

// ---- the registry ------------------------------------------------------------

/// The bounds one daemon puts on its streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub max_per_principal: usize,
    pub outbox_bytes: u64,
    pub recheck_every: Duration,
}

impl Default for Bounds {
    fn default() -> Bounds {
        Bounds {
            max_per_principal: MAX_STREAMS_PER_PRINCIPAL,
            outbox_bytes: DEFAULT_OUTBOX_BYTES,
            recheck_every: DEFAULT_RECHECK_EVERY,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Reg {
    next: u64,
    open: BTreeMap<u64, String>,
}

/// Every stream this daemon holds open, and the capacity each one is charged.
#[derive(Debug)]
pub struct Streams {
    ledger: Arc<Ledger>,
    node: String,
    bounds: Bounds,
    reg: Mutex<Reg>,
}

/// One open stream's slot and its charge. Dropping it releases both, so a
/// stream that ends any way at all — cancelled, revoked, deadline, a thread
/// that panicked — gives its capacity back.
#[derive(Debug)]
pub struct Slot {
    streams: Arc<Streams>,
    id: u64,
    holder: String,
}

impl Slot {
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.streams.ledger.release_uncgrouped(&self.holder);
        self.streams
            .reg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open
            .remove(&self.id);
    }
}

impl Streams {
    pub fn new(ledger: Arc<Ledger>, node: &str, bounds: Bounds) -> Arc<Streams> {
        Arc::new(Streams {
            ledger,
            node: node.to_owned(),
            bounds,
            reg: Mutex::new(Reg::default()),
        })
    }

    pub fn bounds(&self) -> Bounds {
        self.bounds
    }

    /// How many streams `principal` holds open now.
    pub fn open_for(&self, principal: &str) -> usize {
        self.reg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open
            .values()
            .filter(|p| p.as_str() == principal)
            .count()
    }

    /// Take a slot for one stream: the per-principal bound first, then the
    /// buffer charged to the grant. A refusal takes neither.
    pub fn take(self: &Arc<Self>, principal: &str) -> Result<Slot, Refusal> {
        let id = {
            let mut g = self.reg.lock().unwrap_or_else(|p| p.into_inner());
            if g.open.values().filter(|p| p.as_str() == principal).count()
                >= self.bounds.max_per_principal
            {
                return Err(Refusal::new(
                    "stream",
                    &format!(
                        "{STREAM_LIMIT}: {principal} already holds {} open streams",
                        self.bounds.max_per_principal
                    ),
                    Some("stream"),
                ));
            }
            g.next += 1;
            let id = g.next;
            g.open.insert(id, principal.to_owned());
            id
        };
        let holder = format!("stream:{id}");
        let amount = Resources {
            streams: 1,
            network_buffer_bytes: self.bounds.outbox_bytes,
            ..Resources::default()
        };
        match self.ledger.reserve(ReserveRequest {
            holder: holder.clone(),
            node: self.node.clone(),
            kind: Kind::Stream,
            class: Class::Work,
            amount,
        }) {
            Ok(_) => Ok(Slot {
                streams: Arc::clone(self),
                id,
                holder,
            }),
            Err(e) => {
                self.reg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .open
                    .remove(&id);
                Err(Refusal::new(
                    "stream",
                    &format!("{STREAM_BUDGET}: {e}"),
                    Some("stream"),
                ))
            }
        }
    }
}

// ---- the sources -------------------------------------------------------------

/// What one turn of a source produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// Item frames. An empty batch means "nothing new yet", and the stream
    /// stays open until its deadline.
    Frames(Vec<Value>),
    /// An explicit loss. It is the last thing the reader sees: it reconciles a
    /// snapshot and opens another stream at the position named here.
    Gap(Value),
    /// The source has no more and never will.
    Done(String),
    Failed(Refusal),
}

/// The event stream's source: the durable journal, replayed from a cursor.
pub struct EventFeed {
    journal: Arc<Journal>,
    principal: String,
    scope: Option<Scope>,
    incarnation: Option<IncarnationId>,
    at: Cursor,
    /// The defeat switch drops the narrowing; see [`Defeat`].
    #[cfg(debug_assertions)]
    scoped: bool,
}

impl EventFeed {
    pub fn new(
        journal: Arc<Journal>,
        principal: &str,
        scope: Option<Scope>,
        incarnation: Option<IncarnationId>,
        after: Cursor,
    ) -> EventFeed {
        EventFeed {
            journal,
            principal: principal.to_owned(),
            scope,
            incarnation,
            at: after,
            #[cfg(debug_assertions)]
            scoped: true,
        }
    }

    pub fn cursor(&self) -> Cursor {
        self.at
    }

    fn next(&mut self, id: u64, limit: usize) -> Progress {
        // Defeated, the narrowing is dropped on both axes at once: the stream
        // reads the whole domain sequence, whoever it belongs to.
        #[cfg(debug_assertions)]
        let page = if self.scoped {
            self.journal.events_scoped(
                &self.principal,
                self.scope.as_ref(),
                self.incarnation.as_ref(),
                self.at,
                limit,
            )
        } else {
            self.journal.any_events(self.at, limit)
        };
        #[cfg(not(debug_assertions))]
        let page = self.journal.events_scoped(
            &self.principal,
            self.scope.as_ref(),
            self.incarnation.as_ref(),
            self.at,
            limit,
        );
        match page {
            Ok(EventPage::Events { events, next }) => {
                let frames = events
                    .iter()
                    .map(|e| item_frame(id, e, None))
                    .collect::<Vec<Value>>();
                self.at = next;
                Progress::Frames(frames)
            }
            Ok(EventPage::Gap {
                snapshot_revision,
                earliest_cursor,
            }) => Progress::Gap(json!({
                "stream": id,
                "gap": {
                    "snapshot_revision": snapshot_revision,
                    "earliest_cursor": earliest_cursor,
                },
            })),
            Err(JournalError::CursorAhead) => Progress::Failed(Refusal::new(
                "after",
                "cursor-ahead: the cursor is past the head of the event sequence",
                None,
            )),
            Err(e) => Progress::Failed(
                e.refusal()
                    .unwrap_or_else(|| Refusal::new("events", &e.to_string(), None)),
            ),
        }
    }
}

/// The log stream's source: the redacted public stream of one incarnation.
/// Nothing here can reach a raw byte: `read_public` opens the public stream's
/// own files, and a raw position names no public segment.
pub struct LogFeed {
    pipeline: Arc<Pipeline>,
    incarnation: IncarnationId,
    at: Option<LogCursor>,
    redaction_version: Option<String>,
    max_bytes: u64,
}

impl LogFeed {
    pub fn new(
        pipeline: Arc<Pipeline>,
        incarnation: &IncarnationId,
        from: Option<LogCursor>,
        redaction_version: Option<String>,
        max_bytes: u64,
    ) -> LogFeed {
        LogFeed {
            pipeline,
            incarnation: incarnation.clone(),
            // `segment: 0` is not a public segment number, so it is the
            // request's way of saying "the start of what is retained".
            at: from.filter(|c| c.segment != 0),
            redaction_version,
            max_bytes,
        }
    }

    /// The position the next read resumes at, once one has happened.
    pub fn cursor(&self) -> Option<LogCursor> {
        self.at
    }

    /// Publish whatever may be published, then read the next batch. Publishing
    /// in the reader's own turn is what bounds the public stream: it prunes
    /// behind both durable cursors, and a reader that retention has overtaken
    /// is refused by name and given the earliest position still retained.
    fn next(&mut self, id: u64) -> Progress {
        let inc = self.incarnation.clone();
        // A capture that is closed and fully published has nothing to do here.
        match self.pipeline.publish(&inc) {
            Ok(_) => {}
            Err(PipelineError::CaptureReleased { .. }) => {}
            Err(e) => return Progress::Failed(e.refusal()),
        }
        let version = match &self.redaction_version {
            Some(v) => v.clone(),
            None => self.pipeline.redaction_version().to_owned(),
        };
        // A reader that named no position asked for the start of what is
        // retained, and that is resolved after publishing, not before: the
        // publication that just ran may have pruned the position an earlier
        // turn would have given it, and a reader is never handed a position
        // that is already gone.
        let start = match self.at {
            Some(c) => c,
            None => match self.pipeline.public_start(&inc) {
                Some(c) => c.position,
                None => {
                    return Progress::Failed(
                        PipelineError::UnknownIncarnation {
                            incarnation: inc.to_string(),
                        }
                        .refusal(),
                    )
                }
            },
        };
        let from = PublicLogCursor {
            incarnation: inc.clone(),
            position: start,
            redaction_version: version,
        };
        let batch = match self.pipeline.read_public(&from, self.max_bytes) {
            Ok(b) => b,
            // Retention or rotation removed what this reader asked for. The
            // position it may resume at is named, and no other bytes are
            // served in place of the ones it wanted.
            Err(PipelineError::PublicPruned { earliest }) => {
                return Progress::Gap(log_gap_frame(
                    id,
                    "public-pruned",
                    start,
                    0,
                    earliest,
                    &self.recorded(),
                ))
            }
            Err(e) => return Progress::Failed(e.refusal()),
        };
        self.at = Some(batch.through);
        let mut frames = Vec::new();
        if !batch.text.is_empty() {
            frames.push(item_frame(
                id,
                &LogChunk {
                    incarnation: inc.clone(),
                    at: batch.at,
                    text: batch.text,
                },
                Some(batch.through),
            ));
        }
        if batch.end_of_stream && frames.is_empty() {
            return Progress::Done("the capture is closed and fully published".to_owned());
        }
        Progress::Frames(frames)
    }

    /// Every loss the capture recorded, as positions and counts. It is what
    /// is missing from what this reader was served; it carries no bytes of
    /// what was lost, and never an excerpt.
    fn recorded(&self) -> Vec<GapRecord> {
        let mut g = self.pipeline.gaps(&self.incarnation);
        g.truncate(MAX_RECORDED_GAPS);
        g
    }
}

fn item_frame(id: u64, item: &impl serde::Serialize, through: Option<LogCursor>) -> Value {
    let mut v = json!({ "stream": id, "item": item });
    if let Some(t) = through {
        v["through"] = json!(t);
    }
    v
}

fn log_gap_frame(
    id: u64,
    kind: &str,
    at: LogCursor,
    bytes_lost: u64,
    earliest: LogCursor,
    recorded: &[GapRecord],
) -> Value {
    json!({
        "stream": id,
        "log_gap": {
            "kind": kind,
            "at": at,
            "bytes_lost": bytes_lost,
            "earliest": earliest,
            // What the capture itself recorded as lost, by kind and position.
            // Counts and positions only: never a byte of what was lost.
            "recorded": recorded
                .iter()
                .map(|g| json!({
                    "kind": g.kind.name(),
                    "at": g.at,
                    "bytes_lost": g.bytes_lost,
                }))
                .collect::<Vec<Value>>(),
        },
    })
}

fn end_frame(id: u64, reason: StreamEnd, note: &str) -> Value {
    let name = match reason {
        StreamEnd::Cancelled => "cancelled",
        StreamEnd::Deadline => "deadline",
        StreamEnd::Lagged => "lagged",
        StreamEnd::Closed => "closed",
        StreamEnd::Revoked => "revoked",
        StreamEnd::Failed => "failed",
    };
    json!({ "stream": id, "end": { "reason": name, "note": note } })
}

/// The reply that opens a stream.
pub fn open_reply(id: u64, open: &StreamOpen, resume: &Value) -> Value {
    json!({"ok": true, "result": {"stream": {
        "id": id,
        "kind": open.kind.name(),
        "buffer": open.buffer,
        "deadline_ms": u64::try_from(open.deadline.as_millis()).unwrap_or(u64::MAX),
        "resume": resume,
    }}})
}

// ---- the defeat switch -------------------------------------------------------

/// A switch that turns one protection off so a test can show it is
/// load-bearing. It exists only when debug assertions are on.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Drop the mid-flight authority check: the open is admitted once and the
    /// stream then keeps answering from the source, the way a long-lived
    /// subscription that authorizes at subscribe time behaves. A token revoked
    /// while the stream is open goes on being served.
    NoRecheck,
    /// Drop the scope and principal narrowing of the event feed: the stream
    /// reads the whole domain event sequence instead of the caller's own
    /// scope, the way a shared tail of one journal does.
    NoScope,
}

// ---- the loop ----------------------------------------------------------------

/// What a finished stream did, for the daemon's own log and for a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub id: u64,
    pub reason: StreamEnd,
    pub note: String,
    pub frames: u64,
    /// How many turns stopped reading the source because the reader had not
    /// drained what it already had.
    pub backpressured: u64,
}

enum Feed {
    Events(EventFeed),
    Logs(LogFeed),
}

/// Serve one open stream on its own connection until it ends. It never blocks
/// on the reader: a connection that is not being drained stops the source and
/// the stream ends at its deadline.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    socket: UnixStream,
    slot: Slot,
    open: &StreamOpen,
    feed_events: Option<EventFeed>,
    feed_logs: Option<LogFeed>,
    recheck: Box<dyn Fn() -> Result<(), Refusal> + Send>,
    bounds: Bounds,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> io::Result<Served> {
    let id = slot.id();
    let mut feed = match (feed_events, feed_logs) {
        (Some(e), _) => Feed::Events(e),
        (_, Some(l)) => Feed::Logs(l),
        _ => {
            return Err(io::Error::other("a stream with no source"));
        }
    };
    #[cfg(debug_assertions)]
    if defeat == Defeat::NoScope {
        if let Feed::Events(e) = &mut feed {
            e.scoped = false;
        }
    }
    socket.set_nonblocking(true)?;
    let mut out = Outbox::new(socket, bounds.outbox_bytes);
    let started = Instant::now();
    let mut last_check = Instant::now();
    let mut frames = 0u64;
    let mut backpressured = 0u64;
    let mut ending: Option<(StreamEnd, String)> = None;
    // A stream that is catching up turns again at once; one that has caught up
    // waits a tick, so an idle stream costs nothing and a replay is not paced
    // by the tick.
    let mut more = false;

    loop {
        if ending.is_none() {
            if started.elapsed() >= open.deadline {
                ending = Some((
                    StreamEnd::Deadline,
                    format!(
                        "the stream's {} ms deadline passed",
                        open.deadline.as_millis()
                    ),
                ));
            } else if last_check.elapsed() >= bounds.recheck_every {
                last_check = Instant::now();
                #[cfg(debug_assertions)]
                let checked = if defeat == Defeat::NoRecheck {
                    Ok(())
                } else {
                    recheck()
                };
                #[cfg(not(debug_assertions))]
                let checked = recheck();
                if let Err(r) = checked {
                    ending = Some((StreamEnd::Revoked, r.reason.clone()));
                }
            }
        }
        // The reader's end of the connection: EOF, a hangup, or any byte at
        // all is a cancel. A stream connection carries no further requests.
        match out.poll(if more { Duration::ZERO } else { TICK })? {
            Peer::Cancelled if ending.is_none() => {
                ending = Some((StreamEnd::Cancelled, "the reader closed its end".to_owned()));
            }
            Peer::Cancelled => {}
            Peer::Open => {}
            Peer::Gone => {
                // Nothing can be told to a connection that is gone.
                return Ok(Served {
                    id,
                    reason: ending.map(|(r, _)| r).unwrap_or(StreamEnd::Cancelled),
                    note: "the stream connection is gone".to_owned(),
                    frames,
                    backpressured,
                });
            }
        }
        if let Some((reason, note)) = &ending {
            // Say why, then go. What the reader has not taken is dropped in
            // favour of the reason: it was never delivered, and the reader
            // resumes it from the cursor of the last frame it did take. A
            // reader that is not draining at all cannot be told even this:
            // the attempt is bounded by the drain below, and then the
            // connection ends, which is the only thing such a reader sees.
            out.discard_undelivered();
            out.push(&end_frame(id, *reason, note));
            let drained = out.drain_until(Instant::now() + END_GRACE)?;
            let _ = drained;
            let (reason, note) = ending.take().expect("checked above");
            return Ok(Served {
                id,
                reason,
                note,
                frames,
                backpressured,
            });
        }
        if out.full() {
            // The reader has not taken what it already has. Stop reading the
            // source: the cursor stays where it is, nothing is discarded, and
            // the reader resumes here if it drains.
            backpressured += 1;
            // Wait a tick rather than turning again at once. A stalled reader
            // bounds this stream's memory either way, but without this the
            // loop would spin a core for the whole deadline, which is a
            // resource one reader must not be able to take. The wait is not
            // latency: `poll` arms POLLOUT whenever the outbox has bytes, so
            // the turn resumes the moment the reader drains.
            more = false;
            continue;
        }
        let progress = match &mut feed {
            Feed::Events(e) => e.next(id, open.buffer),
            Feed::Logs(l) => l.next(id),
        };
        match progress {
            Progress::Frames(batch) => {
                more = !batch.is_empty();
                if batch.is_empty() {
                    continue;
                }
                for f in &batch {
                    out.push(f);
                    frames += 1;
                }
            }
            // The source has nothing more. What the reader has not taken yet is
            // delivered before the stream says so: ending drops queued frames,
            // and `closed` would then claim output the reader never got. The
            // stream's deadline still bounds the wait.
            Progress::Gap(_) | Progress::Done(_) if !out.is_empty() => more = false,
            Progress::Gap(g) => {
                out.push(&g);
                frames += 1;
                ending = Some((StreamEnd::Closed, "gap".to_owned()));
            }
            Progress::Done(note) => ending = Some((StreamEnd::Closed, note)),
            Progress::Failed(r) => ending = Some((StreamEnd::Failed, r.reason)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Peer {
    Open,
    Cancelled,
    Gone,
}

/// The bounded, never-blocking write side of one stream connection.
struct Outbox {
    socket: UnixStream,
    buf: Vec<u8>,
    bound: usize,
    cancelled: bool,
}

impl Outbox {
    fn new(socket: UnixStream, bound: u64) -> Outbox {
        // The socket's own send buffer is part of what a reader that is not
        // reading holds, so it is bounded with the outbox and not left at the
        // host default. The kernel doubles the value and has a floor of its
        // own; both are far below the charge this stream reserved.
        let want = bound.min(i32::MAX as u64) as libc::c_int;
        // SAFETY: a valid option value for a socket this struct owns.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&want as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        Outbox {
            socket,
            buf: Vec::new(),
            // A frame is always queued whole, so the bound is checked before
            // a frame is added and never inside one. It is the operator's
            // number, not the frame bound.
            bound: bound.clamp(1024, MAX_FRAME_BYTES as u64) as usize,
            cancelled: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn full(&self) -> bool {
        self.buf.len() >= self.bound
    }

    /// Drop whole frames that are still queued. The partial frame at the head
    /// is kept: the bytes of it that are already on the wire cannot be taken
    /// back, so cutting it would hand the reader half a frame.
    fn discard_undelivered(&mut self) {
        if let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
            self.buf.truncate(end + 1);
        }
    }

    /// Queue one frame whole. A frame is never cut in half: the bound is
    /// checked before the frame is added, never inside it.
    fn push(&mut self, v: &Value) {
        if let Ok(mut line) = serde_json::to_string(v) {
            line.push('\n');
            self.buf.extend_from_slice(line.as_bytes());
        }
    }

    /// Wait up to `wait` for room to write or for the reader's end, write what
    /// fits, and say what the reader's end is doing.
    fn poll(&mut self, wait: Duration) -> io::Result<Peer> {
        let mut pfd = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLIN
                | libc::POLLRDHUP
                | if self.buf.is_empty() {
                    0
                } else {
                    libc::POLLOUT
                },
            revents: 0,
        };
        // SAFETY: one valid pollfd for a descriptor this struct owns.
        let n = unsafe { libc::poll(&mut pfd, 1, wait.as_millis().min(i32::MAX as u128) as i32) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
            return Ok(Peer::Open);
        }
        if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(Peer::Gone);
        }
        if pfd.revents & (libc::POLLIN | libc::POLLRDHUP | libc::POLLHUP) != 0 {
            let mut scratch = [0u8; 256];
            match self.socket.read(&mut scratch) {
                // EOF: the reader half-closed, which is the cancel.
                Ok(0) => self.cancelled = true,
                // Any byte on an open stream is a cancel too: the protocol
                // says a stream connection carries no further requests.
                Ok(_) => self.cancelled = true,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Ok(Peer::Gone),
            }
        }
        self.write_some()?;
        Ok(if self.cancelled {
            Peer::Cancelled
        } else {
            Peer::Open
        })
    }

    fn write_some(&mut self) -> io::Result<()> {
        while !self.buf.is_empty() {
            match self.socket.write(&self.buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    self.buf.drain(..n);
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // A reader that is gone cannot be written to. Nothing is
                // retried: the stream ends and its capacity is released.
                Err(_) => {
                    self.buf.clear();
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn drain_until(&mut self, until: Instant) -> io::Result<bool> {
        while !self.buf.is_empty() && Instant::now() < until {
            self.write_some()?;
            if self.buf.is_empty() {
                break;
            }
            let mut pfd = libc::pollfd {
                fd: self.socket.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one valid pollfd for a descriptor this struct owns.
            unsafe { libc::poll(&mut pfd, 1, 10) };
        }
        Ok(self.buf.is_empty())
    }
}

// ---- the authorized in-process seam ------------------------------------------

/// The caller as the gate admitted it. It is built only from the gate's own
/// [`AdmittedAuthority`], so no request field reaches it; it is not proof on
/// its own, and every read through it is checked against the journal's record
/// of who owns the incarnation ([`LogSource::owns`]).
#[derive(Debug, Clone)]
pub struct VerifiedCaller {
    principal: String,
}

impl VerifiedCaller {
    pub fn of(a: &AdmittedAuthority) -> VerifiedCaller {
        VerifiedCaller {
            principal: a.principal.clone(),
        }
    }

    pub fn principal(&self) -> &str {
        &self.principal
    }
}

/// The authorized redacted-log seam of `log_pipeline::ScopedStreams`: the
/// journal says which principal an incarnation belongs to, and the pipeline
/// serves only the public stream's own bytes.
pub struct LogSource {
    journal: Arc<Journal>,
    pipeline: Arc<Pipeline>,
}

impl LogSource {
    pub fn new(journal: Arc<Journal>, pipeline: Arc<Pipeline>) -> LogSource {
        LogSource { journal, pipeline }
    }

    /// The incarnation's owner, as the journal recorded it. A caller that is
    /// not the owner is denied, and an incarnation the journal does not know is
    /// denied the same way: a refusal tells a stranger nothing.
    fn owns(&self, caller: &VerifiedCaller, inc: &IncarnationId) -> Result<(), Refusal> {
        match self.journal.incarnation(inc) {
            Some(v) if v.principal == caller.principal => Ok(()),
            _ => Err(Refusal::new(
                "incarnation",
                "scope-denied: the incarnation does not belong to this principal",
                None,
            )),
        }
    }

    pub fn pipeline(&self) -> &Arc<Pipeline> {
        &self.pipeline
    }
}

impl ScopedStreams for LogSource {
    type VerifiedCaller = VerifiedCaller;
    type LogStream = crate::backend::LogStream;
    type Error = Refusal;

    /// A bounded authorized read of one incarnation's redacted stream. It
    /// fills the stream with at most `intent.max_bytes` of public bytes and
    /// then closes it, so the caller is never blocked by a producer and never
    /// holds an unbounded buffer. A loss is the explicit `LogGap` item.
    fn open_public_logs(
        &self,
        caller: &VerifiedCaller,
        intent: &StreamIntent<PublicLogCursor>,
    ) -> Result<Self::LogStream, Refusal> {
        let inc = match &intent.resume_from {
            Some(c) => c.incarnation.clone(),
            None => {
                return Err(Refusal::new(
                    "resume_from",
                    "an in-process log read names the incarnation it resumes",
                    None,
                ))
            }
        };
        self.owns(caller, &inc)?;
        let cursor = intent.resume_from.clone().expect("checked above");
        let max = intent.max_bytes.get();
        let mut feed = LogFeed::new(
            Arc::clone(&self.pipeline),
            &inc,
            Some(cursor.position),
            Some(cursor.redaction_version.clone()),
            max,
        );
        let (tx, rx) = crate::backend::stream::<LogChunk>(MAX_STREAM_BUFFER, None);
        let mut sent = 0u64;
        while sent < max {
            match feed.next(0) {
                Progress::Frames(batch) if batch.is_empty() => break,
                Progress::Frames(batch) => {
                    for f in batch {
                        let chunk: LogChunk = serde_json::from_value(f["item"].clone())
                            .map_err(|e| Refusal::new("item", &e.to_string(), None))?;
                        sent += chunk.text.len() as u64;
                        if tx.offer(
                            chunk,
                            StreamItem::Gap {
                                snapshot_revision: 0,
                                earliest_cursor: Cursor(0),
                            },
                        ) != crate::backend::Offer::Sent
                        {
                            return Ok(rx);
                        }
                    }
                }
                Progress::Gap(g) => {
                    tx.end_with_gap(StreamItem::LogGap {
                        kind: g["log_gap"]["kind"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_owned(),
                        at: serde_json::from_value(g["log_gap"]["at"].clone()).unwrap_or(
                            LogCursor {
                                segment: 0,
                                offset: 0,
                            },
                        ),
                        bytes_lost: g["log_gap"]["bytes_lost"].as_u64().unwrap_or(0),
                        earliest: serde_json::from_value(g["log_gap"]["earliest"].clone())
                            .unwrap_or(LogCursor {
                                segment: 0,
                                offset: 0,
                            }),
                    });
                    return Ok(rx);
                }
                Progress::Done(_) => break,
                Progress::Failed(r) => return Err(r),
            }
        }
        drop(tx);
        Ok(rx)
    }
}

/// The byte bound one log read takes off the public stream in a turn. It never
/// exceeds what the outbox may hold, so one turn cannot put more in front of a
/// reader than that reader's charge covers.
pub fn log_batch_bytes(buffer: usize, outbox_bytes: u64) -> u64 {
    NonZeroU64::new((buffer as u64).saturating_mul(4096).min(outbox_bytes))
        .map(NonZeroU64::get)
        .unwrap_or(4096)
}

// ---- unit tests --------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        Credentials, DeploymentId, Generation, ImageRef, Limits, Mutation, NetworkSpec, RequestId,
        ServiceId, ServiceSpec, SessionId,
    };
    use crate::journal::{Begin, Options, Outcome, SystemClock};
    use crate::log_pipeline::detect::{Fingerprints, Redactor};
    use crate::log_pipeline::{Monitoring, Settings};
    use crate::quota::admission::{DomainConfig, DOMAIN};
    use std::collections::BTreeMap;

    const NODE: &str = "grant-root";
    const BOOT: &str = "boot-wire-streams";
    const CG: &str = "/fastenv-test";
    const SECRET: &str = "sk-live-unit-test-9a7b";

    fn tmp() -> tempfile::TempDir {
        let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
        tempfile::Builder::new()
            .prefix("fastenv-wire-streams-")
            .tempdir_in(base)
            .unwrap()
    }

    fn uuid(n: u64) -> String {
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    fn scope_of(svc: &str) -> Scope {
        Scope {
            deployment_id: DeploymentId::parse("shop").unwrap(),
            service_id: ServiceId::parse(svc).unwrap(),
        }
    }

    fn ledger(dir: &std::path::Path) -> Arc<Ledger> {
        let capacity = Resources {
            memory_bytes: 8 << 30,
            cpu_millis: 8_000,
            pids: 4_096,
            containers: 32,
            pulls: 4,
            expanded_bytes: 1 << 34,
            writable_bytes: 1 << 34,
            log_bytes: 1 << 24,
            records: 1 << 16,
            streams: 64,
            connections: 256,
            network_buffer_bytes: 1 << 24,
        };
        let reserve = Resources {
            memory_bytes: 1 << 30,
            cpu_millis: 1_000,
            pids: 256,
            containers: 1,
            pulls: 1,
            expanded_bytes: 1 << 30,
            writable_bytes: 1 << 30,
            log_bytes: 1 << 20,
            records: 4_096,
            streams: 4,
            connections: 16,
            network_buffer_bytes: 1 << 20,
        };
        let config = DomainConfig {
            capacity,
            control_plane: reserve,
            headroom: reserve,
        };
        let l = Ledger::open(&dir.join("admission"), config).expect("the ledger");
        l.add_grant(DOMAIN, NODE, config.work_budget().expect("a work budget"))
            .expect("the grant");
        Arc::new(l)
    }

    fn spec() -> ServiceSpec {
        ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: format!("sha256:{}", "e".repeat(64)),
            },
            command: vec!["/bin/true".into()],
            env: BTreeMap::new(),
            network: NetworkSpec::default(),
            limits: Limits::default(),
            tier: "grant".into(),
            profile: "native-worker".into(),
            credentials: Credentials {
                mode: "none".into(),
            },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        }
    }

    fn envelope(request: u64, gen: Option<u64>, body: Mutation) -> crate::backend::Envelope {
        crate::backend::Envelope {
            protocol: 1,
            session: SessionId::parse(&uuid(1)).unwrap(),
            request: RequestId::parse(&uuid(request)).unwrap(),
            scope: scope_of("render"),
            expected_generation: gen.and_then(Generation::new),
            incarnation: None,
            body,
        }
    }

    fn ticket(b: Begin) -> crate::journal::Ticket {
        match b {
            Begin::Fresh(t) => t,
            other => panic!("expected a fresh operation, got {other:?}"),
        }
    }

    /// A journal holding one prepared incarnation of `principal`.
    fn journal_with_incarnation(
        dir: &std::path::Path,
        principal: &str,
    ) -> (Arc<Journal>, IncarnationId) {
        let (j, _) = Journal::open(&dir.join("journal"), Options::new(BOOT, CG)).expect("journal");
        let j = Arc::new(j);
        j.open_session(principal, &SessionId::parse(&uuid(1)).unwrap())
            .expect("a session");
        let t = ticket(
            j.begin(
                principal,
                &envelope(10, None, Mutation::Create { spec: spec() }),
            )
            .expect("create"),
        );
        let g = j.allocate_generation(&t, &spec()).expect("a generation");
        j.complete(&t, Outcome::Succeeded(json!({"generation": g})), None)
            .expect("the create result");
        let t = ticket(
            j.begin(principal, &envelope(11, Some(1), Mutation::Prepare))
                .expect("prepare"),
        );
        let inc = j.allocate_incarnation(&t).expect("an incarnation");
        j.complete(&t, Outcome::Succeeded(json!({"incarnation": inc})), None)
            .expect("the prepare result");
        (j, inc)
    }

    fn pipeline(dir: &std::path::Path, ledger: Arc<Ledger>) -> Arc<Pipeline> {
        let mut s = Settings::new(NODE);
        s.max_segment_bytes = 4096;
        s.max_raw_bytes = 65536;
        s.max_public_bytes = 65536;
        s.overlap_bytes = 32;
        let mut f = Fingerprints::new([7u8; 32]);
        f.register("lease-unit", SECRET.as_bytes())
            .expect("a lease");
        let (p, _) = Pipeline::open(
            &dir.join("logs"),
            ledger,
            Arc::new(SystemClock),
            Redactor::new(f),
            s,
        )
        .expect("the pipeline");
        Arc::new(p)
    }

    fn admitted(principal: &str) -> AdmittedAuthority {
        AdmittedAuthority {
            token_id: "t1".into(),
            principal: principal.to_owned(),
            incarnation: None,
            job: "job-1".into(),
            svc_gen: "gen-1".into(),
            host_uid: 1000,
            images: Default::default(),
            expires_ms: u64::MAX,
        }
    }

    #[test]
    fn a_stream_open_is_parsed_by_field_and_both_bounds_are_the_servers() {
        // An event stream names its scope; a log stream names its incarnation.
        let ev = StreamOpen::parse(&json!({
            "protocol": 1, "query": "events",
            "scope": {"deployment_id": "shop", "service_id": "render"},
            "after": 7, "stream": {"buffer": 4, "deadline_ms": 1000}
        }))
        .expect("an event open");
        assert_eq!(ev.kind, StreamKind::Events);
        assert_eq!(ev.after, Cursor(7));
        assert_eq!(ev.buffer, 4);
        assert_eq!(ev.deadline, Duration::from_millis(1000));

        // Both bounds are clamped to the server's, never refused: the reply
        // says what the reader got.
        let big = StreamOpen::parse(&json!({
            "protocol": 1, "query": "logs", "incarnation": uuid(2),
            "stream": {"buffer": 1_000_000, "deadline_ms": 86_400_000}
        }))
        .expect("a log open");
        assert_eq!(big.buffer, MAX_STREAM_BUFFER);
        assert_eq!(big.deadline, MAX_STREAM_DEADLINE);

        // Everything else is refused by name.
        for (req, field) in [
            (json!({"query": "events"}), "scope"),
            (json!({"query": "logs"}), "incarnation"),
            (json!({"query": "snapshot"}), "query"),
            (
                json!({"query": "logs", "incarnation": uuid(2), "raw": true}),
                "raw",
            ),
            (
                json!({"query": "events", "scope": {"deployment_id": "shop", "service_id": "render"},
                       "stream": {"buffer": 1, "follow": true}}),
                "follow",
            ),
        ] {
            let r = StreamOpen::parse(&req).expect_err("refused");
            assert_eq!(r.field, field, "{req}");
        }
    }

    #[test]
    fn a_stream_takes_a_bounded_slot_and_a_charge_and_gives_both_back() {
        let d = tmp();
        let l = ledger(d.path());
        let streams = Streams::new(
            Arc::clone(&l),
            NODE,
            Bounds {
                max_per_principal: 2,
                ..Bounds::default()
            },
        );
        let a = streams.take("p1").expect("the first slot");
        let b = streams.take("p1").expect("the second slot");
        let r = streams.take("p1").expect_err("the third is over the bound");
        assert!(r.reason.contains(STREAM_LIMIT), "{r:?}");
        // The bound is per principal, and each open stream is charged.
        let other = streams.take("p2").expect("another principal has its own");
        assert_eq!(streams.open_for("p1"), 2);
        assert_eq!(
            l.usage(NODE).map(|u| u.streams),
            Some(3),
            "every open stream is charged to the grant"
        );
        drop(a);
        assert_eq!(streams.open_for("p1"), 1);
        assert_eq!(l.usage(NODE).map(|u| u.streams), Some(2));
        streams.take("p1").expect("the released slot is reusable");
        drop(b);
        drop(other);
    }

    /// A reader that has not taken every frame when the source runs out still gets
    /// all of them before the stream says `closed`.
    #[test]
    fn a_slow_reader_gets_every_frame_before_the_stream_says_closed() {
        use std::io::BufRead;
        let d = tmp();
        let l = ledger(d.path());
        let p = pipeline(d.path(), Arc::clone(&l));
        let inc = IncarnationId::parse(&uuid(7)).unwrap();
        p.open_capture(&inc, Monitoring::Declared)
            .expect("a capture");
        let printed: String = (0..2000).map(|i| format!("line {i:05}\n")).collect();
        p.append(&inc, printed.as_bytes()).expect("capture");
        p.close_capture(&inc).expect("close");

        let bounds = Bounds {
            outbox_bytes: 64 * 1024,
            ..Bounds::default()
        };
        let streams = Streams::new(l, NODE, bounds.clone());
        let slot = streams.take("owner").expect("a slot");
        let open = StreamOpen::parse(&json!({
            "protocol": 1, "query": "logs", "incarnation": uuid(7),
            "stream": {"buffer": 8, "deadline_ms": 20_000}
        }))
        .expect("a log open");
        let feed = LogFeed::new(Arc::clone(&p), &inc, None, None, 512);
        let (ours, theirs) = UnixStream::pair().expect("a socket pair");
        let server = std::thread::spawn(move || {
            serve(
                ours,
                slot,
                &open,
                None,
                Some(feed),
                Box::new(|| Ok(())),
                bounds,
                #[cfg(debug_assertions)]
                Defeat::None,
            )
        });
        // Longer than the source takes to run out, so frames are still queued then.
        std::thread::sleep(Duration::from_millis(500));
        let mut text = String::new();
        let mut end = Value::Null;
        for line in std::io::BufReader::new(theirs).lines() {
            let v: Value = serde_json::from_str(&line.expect("a line")).expect("a whole frame");
            text.push_str(v["item"]["text"].as_str().unwrap_or(""));
            if v.get("end").is_some() {
                end = v["end"]["reason"].clone();
                break;
            }
        }
        server.join().expect("the stream thread").expect("served");
        assert_eq!(end, json!("closed"));
        assert_eq!(text, printed);
    }

    /// The in-process authorized seam (`log_pipeline::ScopedStreams`): a
    /// verified caller reads the redacted bytes of its own incarnation, and
    /// nobody else's.
    #[test]
    fn the_authorized_log_seam_serves_the_redacted_stream_to_its_owner_only() {
        let d = tmp();
        let l = ledger(d.path());
        let (journal, inc) = journal_with_incarnation(d.path(), "owner");
        let p = pipeline(d.path(), Arc::clone(&l));
        p.open_capture(&inc, Monitoring::Declared)
            .expect("a capture");
        let line = format!("hello {SECRET}\nplain line\n");
        p.append(&inc, line.as_bytes()).expect("capture the output");
        p.close_capture(&inc).expect("close the capture");
        p.publish(&inc).expect("publish");

        let source = LogSource::new(Arc::clone(&journal), Arc::clone(&p));
        let intent = StreamIntent {
            resume_from: p.public_start(&inc),
            max_bytes: NonZeroU64::new(4096).unwrap(),
        };
        let mine = VerifiedCaller::of(&admitted("owner"));
        let s = source
            .open_public_logs(&mine, &intent)
            .expect("the owner reads its own stream");
        let mut text = String::new();
        loop {
            match s.next(Duration::from_millis(50)) {
                crate::backend::Next::Item(StreamItem::Item(c)) => text.push_str(&c.text),
                crate::backend::Next::Item(_) => {}
                crate::backend::Next::Idle => {}
                crate::backend::Next::End(_) => break,
            }
        }
        assert!(text.contains("plain line"), "{text:?}");
        assert!(
            !text.contains(SECRET),
            "the public stream carries no credential: {text:?}"
        );

        // Another principal is denied, and so is an incarnation the journal
        // does not know at all: a refusal tells a stranger nothing.
        let theirs = VerifiedCaller::of(&admitted("stranger"));
        let r = source
            .open_public_logs(&theirs, &intent)
            .expect_err("another principal reads nothing");
        assert!(r.reason.contains("scope-denied"), "{r:?}");
        let unknown = StreamIntent {
            resume_from: Some(crate::log_pipeline::PublicLogCursor {
                incarnation: IncarnationId::parse(&uuid(0xbeef)).unwrap(),
                position: LogCursor {
                    segment: 0,
                    offset: 0,
                },
                redaction_version: p.redaction_version().to_owned(),
            }),
            max_bytes: NonZeroU64::new(4096).unwrap(),
        };
        let r = source
            .open_public_logs(&mine, &unknown)
            .expect_err("an unknown incarnation reads nothing");
        assert!(r.reason.contains("scope-denied"), "{r:?}");
    }
}
