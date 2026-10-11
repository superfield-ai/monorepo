//! Capture streams (`ctx-capture-streams`, architecture §8.1): the durable,
//! exactly accounted record of what a task's sessions produced.
//!
//! An event is named by its producer, the producer's session incarnation
//! and the producer's own sequence number — evidence of *source* order. On
//! acceptance it receives two positions that are assigned separately: a
//! monotonic **capture position** within its stream (accepted-store order)
//! and the **namespace commit position** of the store commit that made it
//! durable. A delayed event is accepted at the next capture position whatever
//! its source time says, so it can never hide behind a compaction prefix.
//! Offering an event identity again with the same bytes is idempotent and
//! answers the original positions; with different bytes it is a conflict.
//!
//! The adapter that feeds a stream declares what it guarantees — `durable`,
//! `bounded_loss` or `best_effort` — plus its payload limit, what it does to
//! an oversized payload and how many events one admission accepts. Nothing
//! is lost silently: an oversized payload is refused or stored truncated and
//! marked, admission beyond the declared capacity is answered as
//! back-pressured, a producer-sequence gap is recorded as a known gap, and an
//! event accepted but not yet acknowledged when the process died is either
//! recovered on the next open (and listed as recovered) or listed as lost.
//!
//! On disk a stream is `captures/<stream>/segments/<n>.jsonl` under the
//! namespace root: one `accept` line per event (identity, capture position,
//! payload digest, size, flags) written before the store commit, and one
//! `committed` line (capture position, commit position) written after it.
//! Payload bytes live in the store's content-addressed artifacts, staged in
//! the same commit. Acknowledgement happens only after the `committed` line.

use crate::digest::sha256_hex;
use crate::schema::{ProducerId, StreamId};
use crate::store::{CommitRequest, IdempotencyKey, NamespaceStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Events per segment file before a new one is started.
pub const SEGMENT_EVENTS: u64 = 1_000;

fn idempotency_key(epoch: u64, stream: &StreamId, capture_pos: u64) -> IdempotencyKey {
    IdempotencyKey {
        epoch,
        key: format!("capture/{stream}/{capture_pos}"),
    }
}

/// The digest the capture records for a payload (hex SHA-256), for callers
/// that need to compare a delivery's `source_digest` with what they offered.
pub fn source_digest(payload: &[u8]) -> String {
    sha256_hex(payload)
}

/// Producer identity, session incarnation and producer sequence: the event's
/// name, and evidence of source ordering.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EventId {
    pub producer: ProducerId,
    pub incarnation: u64,
    pub sequence: u64,
}

/// What an adapter promises about the events it feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureClass {
    Durable,
    BoundedLoss,
    BestEffort,
}

/// What happens to a payload over the declared limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Truncation {
    /// The event is refused; nothing is stored.
    Refuse,
    /// The first `payload_limit_bytes` are stored and the event is marked
    /// truncated, with the digest of the full bytes kept as evidence.
    TruncateMarked,
}

/// The adapter declaration a stream is opened with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDeclaration {
    pub class: CaptureClass,
    pub payload_limit_bytes: usize,
    pub truncation: Truncation,
    /// Events one admission ([`CaptureStream::capture_batch`]) accepts; the
    /// rest are answered `Backpressured`, never dropped.
    pub max_admission: usize,
}

/// One offered event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventInput {
    pub id: EventId,
    /// The producer's clock; evidence only, never an ordering input.
    pub source_time: u64,
    pub payload: Vec<u8>,
}

/// The two positions an accepted event holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Positions {
    pub capture_pos: u64,
    pub commit_seq: u64,
}

/// One accepted event as a reader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    pub id: EventId,
    pub positions: Positions,
    pub payload_digest: String,
    pub payload: Option<Vec<u8>>,
}

/// What capturing one event concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Accepted(Positions),
    /// Same identity, same bytes: the original positions, nothing stored.
    Duplicate(Positions),
    /// Same identity, different bytes.
    Conflict {
        id: EventId,
        stored_digest: String,
        offered_digest: String,
    },
    PayloadTooLarge {
        id: EventId,
        bytes: usize,
        limit: usize,
    },
    /// Beyond this admission's declared capacity; offer it again.
    Backpressured(EventId),
}

/// A hole in one producer incarnation's sequence: `after` was seen, then
/// `before`, with nothing between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceGap {
    pub producer: ProducerId,
    pub incarnation: u64,
    pub after: u64,
    pub before: u64,
}

/// Everything known about what the stream holds and does not hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub stream: StreamId,
    pub adapter: AdapterDeclaration,
    /// Capture positions assigned so far (the next event takes `accepted + 1`).
    pub accepted: u64,
    pub last_commit_seq: u64,
    pub gaps: Vec<SequenceGap>,
    pub truncated: Vec<EventId>,
    /// Accepted but unacknowledged when a previous process died, committed on
    /// this open.
    pub recovered: Vec<EventId>,
    /// Accepted but unacknowledged, and the payload could not be found: an
    /// explicit loss, never a silent one.
    pub lost: Vec<EventId>,
}

#[derive(Debug)]
pub enum CaptureError {
    /// An earlier capture failed part-way; reopen the stream.
    NeedsReopen,
    Store(StoreError),
    Io(std::io::Error),
    Corrupt(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::NeedsReopen => write!(
                f,
                "a previous capture failed part-way: reopen the stream so the event is recovered or listed as lost"
            ),
            CaptureError::Store(e) => write!(f, "store: {e}"),
            CaptureError::Io(e) => write!(f, "io: {e}"),
            CaptureError::Corrupt(why) => write!(f, "corrupt capture segment: {why}"),
        }
    }
}
impl std::error::Error for CaptureError {}
impl From<StoreError> for CaptureError {
    fn from(e: StoreError) -> Self {
        CaptureError::Store(e)
    }
}
impl From<std::io::Error> for CaptureError {
    fn from(e: std::io::Error) -> Self {
        CaptureError::Io(e)
    }
}

/// One line of a segment file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    Accept {
        event: EventId,
        capture_pos: u64,
        source_time: u64,
        digest: String,
        bytes: u64,
        truncated: bool,
        full_digest: Option<String>,
        /// The store epoch the commit's idempotency key was issued under, so
        /// recovery can ask the store whether this commit happened.
        epoch: u64,
    },
    Committed {
        capture_pos: u64,
        commit_seq: u64,
    },
}

#[derive(Debug, Clone)]
struct Entry {
    positions: Positions,
    digest: String,
    /// The digest of the full payload when the stored one was truncated.
    full_digest: Option<String>,
}

/// An accepted line with no acknowledgement yet, found on replay.
struct Pending {
    event: EventId,
    digest: String,
    truncated: bool,
    source_time: u64,
    full_digest: Option<String>,
    epoch: u64,
}

/// A stream opened against a namespace store.
pub struct CaptureStream<'s> {
    store: &'s NamespaceStore,
    stream: StreamId,
    adapter: AdapterDeclaration,
    dir: PathBuf,
    index: BTreeMap<EventId, Entry>,
    next_pos: u64,
    last_commit_seq: u64,
    /// Every producer sequence seen per incarnation; gaps are derived from it,
    /// so a late event that fills a hole closes it.
    seen: BTreeMap<(ProducerId, u64), BTreeSet<u64>>,
    /// Set once a store or I/O error leaves an event half-accepted: the stream
    /// must be reopened (which recovers or reports it) before it is used again.
    needs_reopen: bool,
    truncated: Vec<EventId>,
    recovered: Vec<EventId>,
    lost: Vec<EventId>,
}

impl<'s> CaptureStream<'s> {
    /// Open (or create) `stream` under `store`'s namespace, replaying its
    /// segments and recovering anything accepted but not acknowledged.
    pub fn open(
        store: &'s NamespaceStore,
        stream: StreamId,
        adapter: AdapterDeclaration,
    ) -> Result<Self, CaptureError> {
        let dir = store
            .root()
            .join("captures")
            .join(stream.to_string())
            .join("segments");
        std::fs::create_dir_all(&dir)?;
        let mut me = CaptureStream {
            store,
            stream,
            adapter,
            dir,
            index: BTreeMap::new(),
            next_pos: 1,
            last_commit_seq: 0,
            seen: BTreeMap::new(),
            needs_reopen: false,
            truncated: Vec::new(),
            recovered: Vec::new(),
            lost: Vec::new(),
        };
        me.replay()?;
        Ok(me)
    }

    pub fn coverage(&self) -> Coverage {
        Coverage {
            stream: self.stream.clone(),
            adapter: self.adapter.clone(),
            accepted: self.next_pos - 1,
            last_commit_seq: self.last_commit_seq,
            gaps: self.gaps(),
            truncated: self.truncated.clone(),
            recovered: self.recovered.clone(),
            lost: self.lost.clone(),
        }
    }

    /// The idempotency epoch capture commits are keyed under: the store's
    /// current one, issuing the first if none exists yet.
    fn epoch(&self) -> u64 {
        match self.store.current_epoch() {
            0 => self.store.issue_epoch(),
            e => e,
        }
    }

    /// Holes in what each producer incarnation delivered, between its lowest
    /// and highest sequence seen. A late event that fills one removes it.
    pub fn gaps(&self) -> Vec<SequenceGap> {
        let mut out = Vec::new();
        for ((producer, incarnation), seqs) in &self.seen {
            let mut prev: Option<u64> = None;
            for &n in seqs {
                if let Some(p) = prev {
                    if n > p + 1 {
                        out.push(SequenceGap {
                            producer: producer.clone(),
                            incarnation: *incarnation,
                            after: p,
                            before: n,
                        });
                    }
                }
                prev = Some(n);
            }
        }
        out
    }

    /// The accepted events with capture position in `from..=to`, in capture
    /// order, each with its retained payload. An event whose payload cannot be
    /// read (withdrawn, say) is returned with `payload: None`, never skipped,
    /// so a reader accounts for it.
    pub fn read_events(&self, from: u64, to: u64) -> Vec<StoredEvent> {
        let mut out: Vec<StoredEvent> = self
            .index
            .iter()
            .filter(|(_, e)| e.positions.capture_pos >= from && e.positions.capture_pos <= to)
            .map(|(id, e)| StoredEvent {
                id: id.clone(),
                positions: e.positions,
                payload_digest: e.digest.clone(),
                payload: crate::schema::Digest::new(e.digest.clone())
                    .ok()
                    .and_then(|d| self.store.read_artifact(&d).ok().flatten()),
            })
            .collect();
        out.sort_by_key(|e| e.positions.capture_pos);
        out
    }

    /// The positions an identity holds, if it was accepted.
    pub fn positions(&self, id: &EventId) -> Option<Positions> {
        self.index.get(id).map(|e| e.positions)
    }

    fn segment_files(&self) -> Result<Vec<PathBuf>, CaptureError> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        Ok(files)
    }

    fn segment_for(&self, capture_pos: u64) -> PathBuf {
        self.dir.join(format!(
            "{:06}.jsonl",
            (capture_pos - 1) / SEGMENT_EVENTS + 1
        ))
    }

    fn append(&self, path: &Path, line: &Line) -> Result<(), CaptureError> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let mut text = serde_json::to_string(line)
            .map_err(|e| CaptureError::Corrupt(format!("cannot encode line: {e}")))?;
        text.push('\n');
        f.write_all(text.as_bytes())?;
        f.sync_data()?;
        Ok(())
    }

    fn replay(&mut self) -> Result<(), CaptureError> {
        let mut pending: BTreeMap<u64, Pending> = BTreeMap::new();
        for file in self.segment_files()? {
            let text = std::fs::read_to_string(&file)?;
            for (n, raw) in text.lines().enumerate() {
                if raw.trim().is_empty() {
                    continue;
                }
                let line: Line = serde_json::from_str(raw).map_err(|e| {
                    CaptureError::Corrupt(format!("{}:{}: {e}", file.display(), n + 1))
                })?;
                match line {
                    Line::Accept {
                        event,
                        capture_pos,
                        digest,
                        truncated,
                        source_time,
                        full_digest,
                        epoch,
                        ..
                    } => {
                        pending.insert(
                            capture_pos,
                            Pending {
                                event,
                                digest,
                                truncated,
                                source_time,
                                full_digest,
                                epoch,
                            },
                        );
                        self.next_pos = self.next_pos.max(capture_pos + 1);
                    }
                    Line::Committed {
                        capture_pos,
                        commit_seq,
                    } => {
                        let Some(p) = pending.remove(&capture_pos) else {
                            return Err(CaptureError::Corrupt(format!(
                                "{}:{}: committed capture position {capture_pos} was never accepted",
                                file.display(),
                                n + 1
                            )));
                        };
                        self.admit(
                            p,
                            Positions {
                                capture_pos,
                                commit_seq,
                            },
                        );
                    }
                }
            }
        }
        // Accepted, never acknowledged: the process died between the two
        // lines. Ask the store whether the commit happened (its idempotency
        // result for this position); if it did, acknowledge it now. If it did
        // not, the payload was never durable: the loss is listed, not hidden.
        for (capture_pos, p) in pending {
            let key = idempotency_key(p.epoch, &self.stream, capture_pos);
            let commit_seq = if let Some(saved) = self.store.idempotency_result(&key) {
                saved.commit_seq
            } else if crate::schema::Digest::new(p.digest.clone())
                .ok()
                .and_then(|d| self.store.read_artifact(&d).ok().flatten())
                .is_some()
            {
                // The key's epoch is gone but the payload is durable: commit
                // the capture record again under the current epoch.
                self.commit_event(&p, capture_pos, self.epoch(), true)?
            } else {
                self.lost.push(p.event);
                continue;
            };
            self.append(
                &self.segment_for(capture_pos),
                &Line::Committed {
                    capture_pos,
                    commit_seq,
                },
            )?;
            let event = p.event.clone();
            self.admit(
                p,
                Positions {
                    capture_pos,
                    commit_seq,
                },
            );
            self.recovered.push(event);
        }
        Ok(())
    }

    /// Record an acknowledged event in the in-memory view.
    fn admit(&mut self, p: Pending, positions: Positions) {
        self.note_sequence(&p.event);
        if p.truncated {
            self.truncated.push(p.event.clone());
        }
        self.last_commit_seq = self.last_commit_seq.max(positions.commit_seq);
        self.index.insert(
            p.event,
            Entry {
                positions,
                digest: p.digest,
                full_digest: p.full_digest,
            },
        );
    }

    fn note_sequence(&mut self, id: &EventId) {
        self.seen
            .entry((id.producer.clone(), id.incarnation))
            .or_default()
            .insert(id.sequence);
    }

    fn commit_event(
        &self,
        p: &Pending,
        capture_pos: u64,
        epoch: u64,
        recovered: bool,
    ) -> Result<u64, CaptureError> {
        let tx = self.store.begin()?;
        let ack = self.store.commit(
            tx,
            CommitRequest {
                principal: format!("capture:{}", self.stream),
                idempotency: Some(idempotency_key(epoch, &self.stream, capture_pos)),
                request_digest: sha256_hex(
                    format!("{}:{capture_pos}:{}", self.stream, p.digest).as_bytes(),
                ),
                events: vec![serde_json::json!({
                    "kind": "capture",
                    "stream": self.stream.to_string(),
                    "event": p.event,
                    "capture_pos": capture_pos,
                    "payload_digest": p.digest,
                    "truncated": p.truncated,
                    "source_time": p.source_time,
                    "recovered": recovered,
                })],
                result: serde_json::json!({ "capture_pos": capture_pos }),
                ..CommitRequest::default()
            },
        )?;
        Ok(ack.commit_seq)
    }

    /// Capture one event. An `Err` means the event may be half-accepted: the
    /// stream refuses further use until it is reopened, and reopening
    /// acknowledges it (listed as recovered) or lists it as lost.
    pub fn capture(&mut self, input: EventInput) -> Result<Outcome, CaptureError> {
        if self.needs_reopen {
            return Err(CaptureError::NeedsReopen);
        }
        let result = self.capture_inner(input);
        if result.is_err() {
            self.needs_reopen = true;
        }
        result
    }

    fn capture_inner(&mut self, input: EventInput) -> Result<Outcome, CaptureError> {
        let offered_digest = sha256_hex(&input.payload);
        if let Some(existing) = self.index.get(&input.id) {
            // A truncated event is identified by the digest of the full bytes
            // it was offered with, so the same offer is still a duplicate.
            let same = existing.digest == offered_digest
                || existing.full_digest.as_deref() == Some(offered_digest.as_str());
            return Ok(if same {
                Outcome::Duplicate(existing.positions)
            } else {
                Outcome::Conflict {
                    id: input.id,
                    stored_digest: existing
                        .full_digest
                        .clone()
                        .unwrap_or_else(|| existing.digest.clone()),
                    offered_digest,
                }
            });
        }
        let limit = self.adapter.payload_limit_bytes;
        let (bytes, truncated, full_digest) = if input.payload.len() > limit {
            match self.adapter.truncation {
                Truncation::Refuse => {
                    return Ok(Outcome::PayloadTooLarge {
                        id: input.id,
                        bytes: input.payload.len(),
                        limit,
                    })
                }
                Truncation::TruncateMarked => (
                    input.payload[..limit].to_vec(),
                    true,
                    Some(offered_digest.clone()),
                ),
            }
        } else {
            (input.payload.clone(), false, None)
        };
        let stored_digest = sha256_hex(&bytes);
        let capture_pos = self.next_pos;
        self.next_pos += 1;
        let epoch = self.epoch();
        let pending = Pending {
            event: input.id.clone(),
            digest: stored_digest.clone(),
            truncated,
            source_time: input.source_time,
            full_digest: full_digest.clone(),
            epoch,
        };
        // 1. The accept line first, so a death from here on leaves something
        //    `open` can recover or report; then the payload and the record in
        //    one store commit, which assigns the namespace commit position.
        let segment = self.segment_for(capture_pos);
        self.append(
            &segment,
            &Line::Accept {
                event: input.id.clone(),
                capture_pos,
                source_time: input.source_time,
                digest: stored_digest.clone(),
                bytes: bytes.len() as u64,
                truncated,
                full_digest,
                epoch,
            },
        )?;
        let mut tx = self.store.begin()?;
        self.store.stage_artifact(&mut tx, &bytes)?;
        let ack = self.store.commit(
            tx,
            CommitRequest {
                principal: format!("capture:{}", self.stream),
                idempotency: Some(idempotency_key(epoch, &self.stream, capture_pos)),
                request_digest: sha256_hex(
                    format!("{}:{capture_pos}:{stored_digest}", self.stream).as_bytes(),
                ),
                events: vec![serde_json::json!({
                    "kind": "capture",
                    "stream": self.stream.to_string(),
                    "event": pending.event,
                    "capture_pos": capture_pos,
                    "payload_digest": pending.digest,
                    "truncated": truncated,
                    "source_time": input.source_time,
                    "recovered": false,
                })],
                result: serde_json::json!({ "capture_pos": capture_pos }),
                ..CommitRequest::default()
            },
        )?;
        // 2. Acknowledge: the committed line, then the answer.
        self.append(
            &segment,
            &Line::Committed {
                capture_pos,
                commit_seq: ack.commit_seq,
            },
        )?;
        let positions = Positions {
            capture_pos,
            commit_seq: ack.commit_seq,
        };
        self.admit(pending, positions);
        Ok(Outcome::Accepted(positions))
    }

    /// One admission: at most `max_admission` events are captured, in order;
    /// the rest are answered `Backpressured` and nothing about them is kept.
    pub fn capture_batch(&mut self, inputs: Vec<EventInput>) -> Result<Vec<Outcome>, CaptureError> {
        let mut out = Vec::with_capacity(inputs.len());
        for (n, input) in inputs.into_iter().enumerate() {
            if n >= self.adapter.max_admission {
                out.push(Outcome::Backpressured(input.id));
                continue;
            }
            out.push(self.capture(input)?);
        }
        Ok(out)
    }

    /// Write every accepted event with capture position in `from..=to` to
    /// `path` as JSONL, in capture order, and return what the file holds and
    /// what it does not. Deterministic: the same stream state and range give
    /// the same bytes.
    pub fn deliver_to_file(
        &self,
        from: u64,
        to: u64,
        path: &Path,
    ) -> Result<DeliveryManifest, CaptureError> {
        let mut by_pos: Vec<(&EventId, &Entry)> = self
            .index
            .iter()
            .filter(|(_, e)| e.positions.capture_pos >= from && e.positions.capture_pos <= to)
            .collect();
        by_pos.sort_by_key(|(_, e)| e.positions.capture_pos);
        let mut body = String::new();
        let mut events = Vec::new();
        let mut omitted = Vec::new();
        for (id, entry) in by_pos {
            let payload = crate::schema::Digest::new(entry.digest.clone())
                .ok()
                .and_then(|d| self.store.read_artifact(&d).ok().flatten());
            let Some(payload) = payload else {
                omitted.push(Omission {
                    event: id.clone(),
                    capture_pos: entry.positions.capture_pos,
                    reason: "payload artifact unavailable".to_string(),
                });
                continue;
            };
            let line = serde_json::json!({
                "event": id,
                "capture_pos": entry.positions.capture_pos,
                "commit_seq": entry.positions.commit_seq,
                "payload_digest": entry.digest,
                "truncated": entry.full_digest.is_some(),
                "source_digest": entry.full_digest.clone().unwrap_or_else(|| entry.digest.clone()),
                "payload_hex": payload.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            });
            body.push_str(&line.to_string());
            body.push('\n');
            events.push(DeliveredEvent {
                event: id.clone(),
                capture_pos: entry.positions.capture_pos,
                payload_digest: entry.digest.clone(),
                source_digest: entry
                    .full_digest
                    .clone()
                    .unwrap_or_else(|| entry.digest.clone()),
                truncated: entry.full_digest.is_some(),
            });
        }
        std::fs::write(path, body.as_bytes())?;
        Ok(DeliveryManifest {
            stream: self.stream.clone(),
            from,
            to,
            events,
            omitted,
            file_digest: sha256_hex(body.as_bytes()),
        })
    }
}

/// One event a delivery holds, by identity and source digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredEvent {
    pub event: EventId,
    pub capture_pos: u64,
    /// The digest of the bytes stored (and delivered).
    pub payload_digest: String,
    /// The digest of the bytes the producer offered: equal to the stored one
    /// unless the payload was truncated, when it is the evidence of what the
    /// delivery does not contain.
    pub source_digest: String,
    pub truncated: bool,
}

/// One event a delivery had to leave out, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Omission {
    pub event: EventId,
    pub capture_pos: u64,
    pub reason: String,
}

/// What an explicit-file delivery contains and omits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryManifest {
    pub stream: StreamId,
    pub from: u64,
    pub to: u64,
    pub events: Vec<DeliveredEvent>,
    pub omitted: Vec<Omission>,
    pub file_digest: String,
}
