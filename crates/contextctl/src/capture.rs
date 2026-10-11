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
use crate::store::{CommitRequest, NamespaceStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Events per segment file before a new one is started.
pub const SEGMENT_EVENTS: u64 = 1_000;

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
    Store(StoreError),
    Io(std::io::Error),
    Corrupt(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
    last_seq: BTreeMap<(ProducerId, u64), u64>,
    gaps: Vec<SequenceGap>,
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
            last_seq: BTreeMap::new(),
            gaps: Vec::new(),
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
            gaps: self.gaps.clone(),
            truncated: self.truncated.clone(),
            recovered: self.recovered.clone(),
            lost: self.lost.clone(),
        }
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
        self.dir
            .join(format!("{:06}.jsonl", (capture_pos - 1) / SEGMENT_EVENTS + 1))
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
        #[allow(clippy::type_complexity)]
        let mut pending: BTreeMap<u64, (EventId, String, bool, u64)> = BTreeMap::new();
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
                        ..
                    } => {
                        self.note_sequence(&event);
                        if truncated {
                            self.truncated.push(event.clone());
                        }
                        pending.insert(capture_pos, (event, digest, truncated, source_time));
                        self.next_pos = self.next_pos.max(capture_pos + 1);
                    }
                    Line::Committed {
                        capture_pos,
                        commit_seq,
                    } => {
                        let Some((event, digest, _, _)) = pending.remove(&capture_pos) else {
                            return Err(CaptureError::Corrupt(format!(
                                "{}:{}: committed capture position {capture_pos} was never accepted",
                                file.display(),
                                n + 1
                            )));
                        };
                        self.last_commit_seq = self.last_commit_seq.max(commit_seq);
                        self.index.insert(
                            event,
                            Entry {
                                positions: Positions {
                                    capture_pos,
                                    commit_seq,
                                },
                                digest,
                            },
                        );
                    }
                }
            }
        }
        // Accepted, never acknowledged: the process died between the two
        // lines. The payload is in the store's artifacts if the commit went
        // through or was staged; commit it now, or say it is lost.
        for (capture_pos, (event, digest, truncated, source_time)) in pending {
            let present = crate::schema::Digest::new(digest.clone())
                .ok()
                .and_then(|d| self.store.read_artifact(&d).ok().flatten())
                .is_some();
            if !present {
                self.lost.push(event);
                continue;
            }
            let commit_seq =
                self.commit_event(&event, capture_pos, &digest, truncated, source_time, true)?;
            self.append(
                &self.segment_for(capture_pos),
                &Line::Committed {
                    capture_pos,
                    commit_seq,
                },
            )?;
            self.index.insert(
                event.clone(),
                Entry {
                    positions: Positions {
                        capture_pos,
                        commit_seq,
                    },
                    digest,
                },
            );
            self.recovered.push(event);
        }
        Ok(())
    }

    fn note_sequence(&mut self, id: &EventId) {
        let key = (id.producer.clone(), id.incarnation);
        match self.last_seq.get(&key).copied() {
            Some(last) if id.sequence > last + 1 => {
                self.gaps.push(SequenceGap {
                    producer: id.producer.clone(),
                    incarnation: id.incarnation,
                    after: last,
                    before: id.sequence,
                });
                self.last_seq.insert(key, id.sequence);
            }
            Some(last) if id.sequence > last => {
                self.last_seq.insert(key, id.sequence);
            }
            // A late event (sequence at or below the last seen) is accepted at
            // a later capture position; it closes no gap and opens none.
            Some(_) => {}
            None => {
                self.last_seq.insert(key, id.sequence);
            }
        }
    }

    fn commit_event(
        &self,
        event: &EventId,
        capture_pos: u64,
        digest: &str,
        truncated: bool,
        source_time: u64,
        recovered: bool,
    ) -> Result<u64, CaptureError> {
        let tx = self.store.begin()?;
        let ack = self.store.commit(
            tx,
            CommitRequest {
                principal: format!("capture:{}", self.stream),
                request_digest: sha256_hex(
                    format!("{}:{capture_pos}:{digest}", self.stream).as_bytes(),
                ),
                events: vec![serde_json::json!({
                    "kind": "capture",
                    "stream": self.stream.to_string(),
                    "event": event,
                    "capture_pos": capture_pos,
                    "payload_digest": digest,
                    "truncated": truncated,
                    "source_time": source_time,
                    "recovered": recovered,
                })],
                result: serde_json::json!({ "capture_pos": capture_pos }),
                ..CommitRequest::default()
            },
        )?;
        Ok(ack.commit_seq)
    }

    /// Capture one event.
    pub fn capture(&mut self, input: EventInput) -> Result<Outcome, CaptureError> {
        let offered_digest = sha256_hex(&input.payload);
        if let Some(existing) = self.index.get(&input.id) {
            return Ok(if existing.digest == offered_digest {
                Outcome::Duplicate(existing.positions)
            } else {
                Outcome::Conflict {
                    id: input.id,
                    stored_digest: existing.digest.clone(),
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
        self.note_sequence(&input.id);
        if truncated {
            self.truncated.push(input.id.clone());
        }
        // 1. Payload into the store's artifacts and the accept line, so a
        //    death from here on leaves something `open` can recover.
        let mut tx = self.store.begin()?;
        self.store.stage_artifact(&mut tx, &bytes)?;
        // The artifact becomes durable with this commit, which also assigns
        // the namespace commit position.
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
            },
        )?;
        let ack = self.store.commit(
            tx,
            CommitRequest {
                principal: format!("capture:{}", self.stream),
                request_digest: sha256_hex(
                    format!("{}:{capture_pos}:{stored_digest}", self.stream).as_bytes(),
                ),
                events: vec![serde_json::json!({
                    "kind": "capture",
                    "stream": self.stream.to_string(),
                    "event": input.id,
                    "capture_pos": capture_pos,
                    "payload_digest": stored_digest,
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
        self.last_commit_seq = ack.commit_seq;
        self.index.insert(
            input.id,
            Entry {
                positions,
                digest: stored_digest,
            },
        );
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
                "truncated": self.truncated.contains(id),
                "payload_hex": payload.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            });
            body.push_str(&line.to_string());
            body.push('\n');
            events.push(DeliveredEvent {
                event: id.clone(),
                capture_pos: entry.positions.capture_pos,
                payload_digest: entry.digest.clone(),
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
    pub payload_digest: String,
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
