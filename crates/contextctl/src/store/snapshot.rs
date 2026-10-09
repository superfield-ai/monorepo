//! Compacted snapshots (`architecture.md` §4): the state a journal prefix
//! folds to, written and synchronised before any segment it covers may be
//! retired. Logical commit sequence numbers never restart.

use super::journal::OutboxIntent;
use super::{StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A saved mutation result, replayed to an identical retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyEntry {
    pub request_digest: String,
    pub result: Value,
    pub commit_seq: u64,
}

/// One saved idempotency result as the snapshot lists it (a JSON map cannot
/// be keyed by a structured key, so the snapshot carries rows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotencyRow {
    pub epoch: u64,
    pub key: String,
    pub request_digest: String,
    pub result: Value,
    pub commit_seq: u64,
}

/// Everything the journal up to `last_commit_seq` folds to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format_version: u32,
    pub last_commit_seq: u64,
    pub last_digest: Option<String>,
    pub heads: BTreeMap<String, String>,
    pub retained_objects: BTreeMap<String, String>,
    pub retained_artifacts: BTreeMap<String, u64>,
    pub idempotency: Vec<IdempotencyRow>,
    pub current_epoch: u64,
    pub retired_epochs: BTreeSet<u64>,
    pub pending_outbox: BTreeMap<String, OutboxIntent>,
    pub read_pins: BTreeMap<String, u64>,
    pub purge_markers: BTreeSet<String>,
}

pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

pub fn snapshot_name(last_commit_seq: u64) -> String {
    format!("snap-{last_commit_seq:012}.jsonl")
}

fn snapshot_seq(name: &str) -> Option<u64> {
    name.strip_prefix("snap-")?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

/// The newest snapshot under `dir`, if any; a snapshot that fails its own
/// digest is a recovery failure.
pub fn load_latest(dir: &Path) -> StoreResult<Option<Snapshot>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(None);
    };
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries {
        let entry = entry.map_err(StoreError::Io)?;
        if let Some(seq) = entry.file_name().to_str().and_then(snapshot_seq) {
            if best.as_ref().is_none_or(|(s, _)| seq > *s) {
                best = Some((seq, entry.path()));
            }
        }
    }
    let Some((_, path)) = best else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path).map_err(StoreError::Io)?;
    let (body, digest) = text.trim_end().rsplit_once('\n').ok_or_else(|| {
        StoreError::Corrupt(format!("{}: snapshot has no digest line", path.display()))
    })?;
    if crate::sha256_hex(body.as_bytes()) != digest.trim() {
        return Err(StoreError::Corrupt(format!(
            "{}: snapshot fails its digest",
            path.display()
        )));
    }
    let snapshot: Snapshot = serde_json::from_str(body)
        .map_err(|e| StoreError::Corrupt(format!("{}: {e}", path.display())))?;
    if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
        return Err(StoreError::Corrupt(format!(
            "{}: snapshot format {} is not {}",
            path.display(),
            snapshot.format_version,
            SNAPSHOT_FORMAT_VERSION
        )));
    }
    Ok(Some(snapshot))
}

/// Write a snapshot atomically (temp file, sync, rename, directory sync):
/// the body line and a digest line.
pub fn write(dir: &Path, snapshot: &Snapshot) -> StoreResult<PathBuf> {
    std::fs::create_dir_all(dir).map_err(StoreError::Io)?;
    let body = serde_json::to_string(snapshot).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    let digest = crate::sha256_hex(body.as_bytes());
    let target = dir.join(snapshot_name(snapshot.last_commit_seq));
    let temp = dir.join(format!(".{}.tmp", snapshot_name(snapshot.last_commit_seq)));
    super::write_file_synced(&temp, format!("{body}\n{digest}\n").as_bytes())?;
    std::fs::rename(&temp, &target).map_err(StoreError::Io)?;
    super::sync_dir(dir)?;
    Ok(target)
}
