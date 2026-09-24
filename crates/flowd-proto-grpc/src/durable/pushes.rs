//! Durable protected-ref push records (flowd-v2-peer-receipts-protected-push).
//!
//! Persists expected old and exact new OIDs + authorization decision (§7.3).
//! Stored per push operation under `<storage_dir>/pushes/<push_id>.json`.

use super::{write_atomic, DurableError, DurableStore};
use forge_flowd_protocol::{OperationId, PushRecord};

impl DurableStore {
    /// Durably write (or update) one push record.
    pub fn save_push(&self, record: &PushRecord) -> Result<(), DurableError> {
        let dir = self.storage_dir.join("pushes");
        std::fs::create_dir_all(&dir).map_err(DurableError::Io)?;
        let path = dir.join(format!("{}.json", record.push_id));
        let data = serde_json::to_vec_pretty(record)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        write_atomic(&path, &data).map_err(DurableError::Io)
    }

    /// Load one push record, if it exists.
    pub fn load_push(&self, push_id: &OperationId) -> Result<Option<PushRecord>, DurableError> {
        let path = self
            .storage_dir
            .join("pushes")
            .join(format!("{}.json", push_id));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DurableError::Io(e)),
        };
        let record = serde_json::from_slice(&bytes)
            .map_err(|e| DurableError::Serialization(e.to_string()))?;
        Ok(Some(record))
    }

    /// All push records on this node — used for recovery and audit reconciliation.
    pub fn list_pushes(&self) -> Result<Vec<PushRecord>, DurableError> {
        let dir = self.storage_dir.join("pushes");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::DurableConfig;
    use forge_flowd_protocol::PushStatus;

    #[test]
    fn push_record_persistence_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            DurableStore::create_or_open(temp.path(), "test-inst", DurableConfig::default())
                .unwrap();

        let op_id = OperationId::new();
        let record = PushRecord {
            push_id: op_id,
            session_id: "sess-1".to_string(),
            project_id: "ctl".to_string(),
            feature_id: "feat-test".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            expected_old_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            new_oid: "67a3e0b2e2d6b0a68da561a34d5cfad5f9215014".to_string(),
            decision: "authorized".to_string(),
            status: PushStatus::Pushing,
            receipt_digest: Some("sha256:abc123456789".to_string()),
            created_at: 1000,
            updated_at: 1005,
            failure_reason: None,
        };

        store.save_push(&record).unwrap();
        let loaded = store.load_push(&op_id).unwrap().expect("loaded push");
        assert_eq!(loaded, record);

        let list = store.list_pushes().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], record);
    }
}
