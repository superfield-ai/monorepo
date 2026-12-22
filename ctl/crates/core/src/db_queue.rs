//! Speculative merge queue methods on [`Database`].

use crate::Database;

impl Database {
    /// Return 1-based position in the speculative merge queue if queued.
    pub fn queue_position(&self, feature_id: &str) -> Option<usize> {
        self.merge_queue
            .iter()
            .position(|e| e.feature_id == feature_id)
            .map(|p| p + 1)
    }

    /// Return reference to queue entry for `feature_id`.
    pub fn queue_entry(&self, feature_id: &str) -> Option<&crate::types::QueueEntry> {
        self.merge_queue.iter().find(|e| e.feature_id == feature_id)
    }

    /// Return mutable reference to queue entry for `feature_id`.
    pub fn queue_entry_mut(&mut self, feature_id: &str) -> Option<&mut crate::types::QueueEntry> {
        self.merge_queue
            .iter_mut()
            .find(|e| e.feature_id == feature_id)
    }

    /// Enqueue a branch head idempotently by (feature, sha) and return its 1-based position.
    pub fn queue_add(
        &mut self,
        feature_id: &str,
        branch: &str,
        branch_sha: &str,
        now: u64,
    ) -> usize {
        self.composition_conflicts.remove(feature_id);
        if let Some(pos) = self
            .merge_queue
            .iter()
            .position(|e| e.feature_id == feature_id && e.branch_sha == branch_sha)
        {
            return pos + 1;
        }
        if let Some(pos) = self
            .merge_queue
            .iter()
            .position(|e| e.feature_id == feature_id)
        {
            let entry = &mut self.merge_queue[pos];
            entry.branch = branch.to_string();
            entry.branch_sha = branch_sha.to_string();
            entry.enqueued_at = now;
            entry.speculative_tree = None;
            entry.speculative_commit = None;
            entry.speculative_entries.clear();
            entry.expected_trunk_parent = None;
            return pos + 1;
        }
        // `local.json` keeps the bytes it always had: only a shared plan numbers its line.
        let seq = if self.records_shared {
            self.merge_queue.iter().map(|e| e.seq).max().unwrap_or(0) + 1
        } else {
            0
        };
        self.merge_queue.push(crate::types::QueueEntry {
            feature_id: feature_id.to_string(),
            branch: branch.to_string(),
            branch_sha: branch_sha.to_string(),
            enqueued_at: now,
            seq,
            entered_by: None,
            speculative_tree: None,
            speculative_commit: None,
            speculative_entries: Vec::new(),
            expected_trunk_parent: None,
        });
        self.merge_queue.len()
    }

    /// Remove a feature from the speculative merge queue.
    pub fn queue_remove(&mut self, feature_id: &str) -> Option<crate::types::QueueEntry> {
        if let Some(pos) = self
            .merge_queue
            .iter()
            .position(|e| e.feature_id == feature_id)
        {
            Some(self.merge_queue.remove(pos))
        } else {
            None
        }
    }
}
