//! The commit journal (`architecture.md` §4): bounded, hash-linked JSONL
//! records in `events/commits/<segment>.jsonl`, and the one reader that
//! decides, byte by byte, what counts as committed.
//!
//! A line is `{"record":<canonical record>,"len":<record bytes>,"digest":
//! "<sha256 of the record bytes>"}` followed by `\n`. A record is complete
//! when the whole line is there, parses, and its length and digest agree.
//! Only an *incomplete trailing* line is a crash's uncommitted tail; a
//! complete line whose digest, chain or referenced objects are wrong is a
//! recovery failure, never silently dropped.

use super::{StoreError, StoreResult};
use crate::schema::canonical_json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// A committed object: where it lives under the namespace and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRef {
    pub path: String,
    pub digest: String,
    pub len: u64,
}

/// One head transition: `key` moves from `from` (what the writer expected)
/// to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadTransition {
    pub key: String,
    pub from: Option<String>,
    pub to: String,
}

/// A scoped idempotency key: a service-issued epoch and the caller's key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IdempotencyKey {
    pub epoch: u64,
    pub key: String,
}

/// Accepted work the commit records for a dispatcher to perform later; it
/// pins the epoch its commit was keyed under until it is completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxIntent {
    pub intent_id: String,
    pub payload: Value,
    #[serde(default)]
    pub epoch: Option<u64>,
}

/// The body of a commit record, exactly as it is digested and chained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRecord {
    pub commit_seq: u64,
    pub transaction_id: String,
    pub principal: String,
    #[serde(default)]
    pub idempotency: Option<IdempotencyKey>,
    pub request_digest: String,
    #[serde(default)]
    pub objects: Vec<ObjectRef>,
    #[serde(default)]
    pub artifacts: Vec<ObjectRef>,
    #[serde(default)]
    pub heads: Vec<HeadTransition>,
    #[serde(default)]
    pub events: Vec<Value>,
    #[serde(default)]
    pub outbox: Vec<OutboxIntent>,
    #[serde(default)]
    pub completed_intents: Vec<String>,
    #[serde(default)]
    pub purge_markers: Vec<String>,
    #[serde(default)]
    pub retired_epochs: Vec<u64>,
    pub result: Value,
    /// The previous record's digest; `None` only for the first commit of a
    /// namespace.
    pub prev: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    record: Value,
    len: u64,
    digest: String,
}

/// Render a record as the bytes appended to the journal, digest included.
pub fn encode(record: &CommitRecord) -> StoreResult<(Vec<u8>, String)> {
    let body = canonical_json(record).map_err(StoreError::Schema)?;
    let digest = crate::sha256_hex(body.as_bytes());
    let line = Line {
        record: serde_json::from_str(&body).map_err(|e| StoreError::Corrupt(e.to_string()))?,
        len: body.len() as u64,
        digest: digest.clone(),
    };
    let mut bytes = serde_json::to_vec(&line).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    bytes.push(b'\n');
    Ok((bytes, digest))
}

/// What one segment held, and what recovery did to it.
#[derive(Debug, Default)]
pub struct SegmentScan {
    pub records: Vec<(CommitRecord, String)>,
    /// Bytes an incomplete trailing line occupied; the caller truncates.
    pub trailing_garbage: Option<u64>,
}

/// Decode a segment: every complete record in order, and the length of an
/// incomplete tail if the file ends mid-line. `prev_digest` is the chain
/// head the first record must continue.
pub fn scan_segment(
    path: &Path,
    bytes: &[u8],
    mut prev_digest: Option<String>,
    mut expected_seq: u64,
) -> StoreResult<(SegmentScan, Option<String>, u64)> {
    let mut scan = SegmentScan::default();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            // No terminator: the one shape a crash leaves behind.
            scan.trailing_garbage = Some(rest.len() as u64);
            break;
        };
        let line = &rest[..nl];
        let parsed: Line = serde_json::from_slice(line).map_err(|e| {
            StoreError::Corrupt(format!(
                "{}: record at byte {offset} is not a complete journal line: {e}",
                path.display()
            ))
        })?;
        let body = canonical_json(&parsed.record).map_err(StoreError::Schema)?;
        if parsed.len != body.len() as u64 {
            return Err(StoreError::Corrupt(format!(
                "{}: record at byte {offset} declares {} bytes but holds {}",
                path.display(),
                parsed.len,
                body.len()
            )));
        }
        let digest = crate::sha256_hex(body.as_bytes());
        if digest != parsed.digest {
            return Err(StoreError::Corrupt(format!(
                "{}: record at byte {offset} fails its digest",
                path.display()
            )));
        }
        let record: CommitRecord = serde_json::from_value(parsed.record).map_err(|e| {
            StoreError::Corrupt(format!(
                "{}: record at byte {offset} is not a commit record: {e}",
                path.display()
            ))
        })?;
        if record.prev != prev_digest {
            return Err(StoreError::Corrupt(format!(
                "{}: commit {} does not chain to the previous record",
                path.display(),
                record.commit_seq
            )));
        }
        if record.commit_seq != expected_seq {
            return Err(StoreError::Corrupt(format!(
                "{}: commit sequence {} where {} was expected",
                path.display(),
                record.commit_seq,
                expected_seq
            )));
        }
        prev_digest = Some(digest.clone());
        expected_seq += 1;
        scan.records.push((record, digest));
        offset += nl + 1;
    }
    Ok((scan, prev_digest, expected_seq))
}

/// Segment file names sort by their number: `seg-000000000001.jsonl`.
pub fn segment_name(index: u64) -> String {
    format!("seg-{index:012}.jsonl")
}

pub fn segment_index(name: &str) -> Option<u64> {
    name.strip_prefix("seg-")?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

/// The segments under `dir`, by index.
pub fn list_segments(dir: &Path) -> StoreResult<BTreeMap<u64, PathBuf>> {
    let mut out = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(out);
    };
    for entry in entries {
        let entry = entry.map_err(StoreError::Io)?;
        if let Some(index) = entry.file_name().to_str().and_then(segment_index) {
            out.insert(index, entry.path());
        }
    }
    Ok(out)
}

/// Append `bytes` to `path` and synchronise the file. The caller has
/// already synchronised every object the record names.
pub fn append_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Cut an incomplete tail off a segment, under the exclusive lock.
pub fn truncate_tail(path: &Path, garbage: u64) -> std::io::Result<()> {
    let len = std::fs::metadata(path)?.len();
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(len.saturating_sub(garbage))?;
    file.sync_all()
}
