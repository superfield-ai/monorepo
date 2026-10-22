//! `Database`'s milestone-barrier surface. The model and the evaluation
//! live in [`crate::barrier`]; this file is the mutation and query API the
//! CLI calls, split out of `db.rs` for size.

use super::Database;
use crate::barrier::{Barrier, Gated};
use crate::types::GroupChild;

impl Database {
    /// Groups and barriers together, which is what every selector is handed.
    /// See [`crate::barrier::Gates`].
    pub fn gated(&self) -> Gated<'_> {
        Gated {
            groups: &self.groups,
            barriers: &self.barriers,
        }
    }

    /// Everything in the plan that still points at feature `id`, for
    /// `remove_feature`'s refusal message. Here beside the barrier surface
    /// because barriers are one of the holders and `db.rs` is at its size
    /// ceiling.
    pub(super) fn references_to(&self, id: &str) -> Vec<String> {
        let mut holders = Vec::new();
        for (other_id, feature) in &self.features {
            if other_id != id && feature.dependencies.iter().any(|dep| dep == id) {
                holders.push(format!("feature '{}' depends on it", other_id));
            }
        }
        let as_child = GroupChild::Feature(id.to_string());
        for (group_id, group) in &self.groups {
            if group.children.contains(&as_child) {
                holders.push(format!("group '{}' lists it as a child", group_id));
            }
            if group.scout_feature_id.as_deref() == Some(id) {
                holders.push(format!("group '{}' has it as its scout feature", group_id));
            }
            for parallel in &group.parallel_groups {
                if parallel.feature_ids.iter().any(|fid| fid == id) {
                    holders.push(format!(
                        "group '{}' lists it in parallel group '{}'",
                        group_id, parallel.name
                    ));
                }
            }
        }
        for (barrier_id, barrier) in &self.barriers {
            if barrier.prerequisites.contains(id) {
                holders.push(format!(
                    "barrier '{}' lists it as a prerequisite",
                    barrier_id
                ));
            }
        }
        holders.sort();
        holders
    }

    // --- Milestone barriers (see `crate::barrier`) ---

    /// Create a barrier over a frozen prerequisite set. Every prerequisite
    /// must be a feature in the plan; the set is stored as given and never
    /// re-derived from any group afterwards.
    pub fn add_barrier(&mut self, barrier: Barrier) -> Result<String, String> {
        if self.barriers.contains_key(&barrier.id) {
            return Err(format!("barrier {} already exists", barrier.id));
        }
        if self.features.contains_key(&barrier.id) || self.groups.contains_key(&barrier.id) {
            return Err(format!(
                "barrier id {} is already a feature or group id; pick a distinct id",
                barrier.id
            ));
        }
        let missing: Vec<&String> = barrier
            .prerequisites
            .iter()
            .filter(|id| !self.features.contains_key(*id))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "barrier {}: prerequisite feature(s) not found: {}",
                barrier.id,
                missing
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let msg = format!(
            "Added barrier {} ({}) over {} prerequisite(s)",
            barrier.id,
            barrier.name,
            barrier.prerequisites.len()
        );
        self.barriers.insert(barrier.id.clone(), barrier);
        Ok(msg)
    }

    /// Whether a barrier is complete. An unknown id is not complete.
    pub fn barrier_complete(&self, barrier_id: &str) -> bool {
        self.barriers
            .get(barrier_id)
            .is_some_and(|b| b.is_complete(&self.features))
    }

    /// The barriers `feature_id` lists that are still open, sorted.
    pub fn open_barriers(&self, feature_id: &str) -> Vec<String> {
        crate::barrier::open_barriers(&self.features, &self.gated(), feature_id)
    }

    /// Whether making `feature_id` wait on `barrier_id` would close a cycle
    /// through the barrier's prerequisites. Separate from [`has_cycle`]
    /// (feature dependencies) and from the group cycle checks.
    pub fn has_barrier_cycle(&self, feature_id: &str, barrier_id: &str) -> bool {
        crate::barrier::has_barrier_cycle(&self.features, &self.barriers, feature_id, barrier_id)
    }

    /// Make `feature_id` wait on `barrier_id`. Refused for an unknown
    /// feature or barrier, and for a reference that would close a cycle.
    pub fn set_feature_barrier(
        &mut self,
        feature_id: &str,
        barrier_id: &str,
    ) -> Result<String, String> {
        if !self.features.contains_key(feature_id) {
            return Err(format!("feature {} not found", feature_id));
        }
        if !self.barriers.contains_key(barrier_id) {
            return Err(format!("barrier {} not found", barrier_id));
        }
        if self.has_barrier_cycle(feature_id, barrier_id) {
            return Err(format!(
                "{} -> barrier {} would create a cycle: the barrier waits, directly or \
             through its prerequisites' own dependencies and barriers, on {} itself",
                feature_id, barrier_id, feature_id
            ));
        }
        let f = self.features.get_mut(feature_id).expect("checked above");
        if f.barriers.iter().any(|b| b == barrier_id) {
            return Ok(format!(
                "{} already waits on barrier {}",
                feature_id, barrier_id
            ));
        }
        f.barriers.push(barrier_id.to_string());
        f.barriers.sort();
        Ok(format!(
            "{} now waits on barrier {}",
            feature_id, barrier_id
        ))
    }

    /// Stop `feature_id` waiting on `barrier_id`. `Ok(false)` when it was
    /// not waiting on it.
    pub fn remove_feature_barrier(
        &mut self,
        feature_id: &str,
        barrier_id: &str,
    ) -> Result<bool, String> {
        let f = self
            .features
            .get_mut(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let before = f.barriers.len();
        f.barriers.retain(|b| b != barrier_id);
        Ok(f.barriers.len() != before)
    }
}
