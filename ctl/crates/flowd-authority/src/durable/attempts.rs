//! Durable execution-attempt records (flowd-v2-execution-attempts-provenance).
//!
//! One execution attempt owns one reserved slot and one isolated shared
//! workspace for its whole lifetime (§7.1). The attempt record is the
//! authority-owned execution context — file-per-object under
//! `<storage_dir>/attempts/<execution_id>.json`, written with the same
//! atomic write path as every other record, swept by the same startup
//! `*.tmp.*` sweep, and reloaded at daemon startup so a crashed daemon
//! re-reserves the slot instead of forgetting it.

use super::{write_atomic, DurableError, DurableStore};
use forge_flowd_protocol::{AttemptRecord, OperationId};
use std::path::PathBuf;

impl DurableStore {
    /// Durably write (or update) one attempt record.
    pub fn save_attempt(&self, record: &AttemptRecord) -> Result<(), DurableError> {
        let dir = self.storage_dir.join("attempts");
        std::fs::create_dir_all(&dir).map_err(DurableError::Io)?;
        let path = dir.join(format!("{}.json", record.execution_id));
        let data = serde_json::to_vec_pretty(record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&path, &data).map_err(DurableError::Io)
    }

    /// The path of one attempt's event log, `<storage_dir>/attempts/<execution_id>.events.jsonl`
    /// (`flowd-gate-lane-on-the-flow-driver`). The log is one JSON record per line, the format
    /// of `forge_flow::FileLog`. The record next to it is a projection of it. The attempts
    /// directory is created. The `.events.jsonl` extension keeps [`DurableStore::list_attempts`]
    /// from reading it as a record.
    pub fn attempt_log_path(&self, execution_id: &OperationId) -> Result<PathBuf, DurableError> {
        let dir = self.storage_dir.join("attempts");
        std::fs::create_dir_all(&dir).map_err(DurableError::Io)?;
        Ok(dir.join(format!("{}.events.jsonl", execution_id)))
    }

    /// Load one attempt record, if it exists.
    pub fn load_attempt(
        &self,
        execution_id: &OperationId,
    ) -> Result<Option<AttemptRecord>, DurableError> {
        let path = self
            .storage_dir
            .join("attempts")
            .join(format!("{}.json", execution_id));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DurableError::Io(e)),
        };
        let record = serde_json::from_slice(&bytes)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        Ok(Some(record))
    }

    /// All attempt records on this node — used at daemon startup to rebuild
    /// per-project slot reservations and to mark interrupted attempts
    /// `Reconciling`.
    pub fn list_attempts(&self) -> Result<Vec<AttemptRecord>, DurableError> {
        let dir = self.storage_dir.join("attempts");
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        for entry in std::fs::read_dir(&dir).map_err(DurableError::Io)? {
            let entry = entry.map_err(DurableError::Io)?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Ok(record) = serde_json::from_slice(&bytes) {
                        out.push(record);
                    }
                }
            }
        }
        Ok(out)
    }
}
