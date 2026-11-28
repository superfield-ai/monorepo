//! The repair record of a bound save: what a save that was cut off after its
//! plan commit still owes the node-local sidecars
//! (`forgectl-plan-save-sidecars-recoverable`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::plan::paths;
use crate::plan::sidecar::{
    derived_path, derived_rule, publish, read_json, DerivedFeature, DerivedState, Unparseable,
};

/// What `repair.json` holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RepairRecord {
    /// The derived entry each bound feature was to get.
    features: BTreeMap<String, DerivedFeature>,
    /// For a bound feature left waiting on its checklist, the merge commit its
    /// plan file was to record: the proof that the plan commit landed.
    #[serde(default)]
    pending: BTreeMap<String, String>,
}

/// Where a bound save leaves the derived entries it is about to hold back
/// until its plan commit has landed.
pub fn repair_path(store: &Path) -> PathBuf {
    paths::sidecar_dir(store).join("repair.json")
}

/// Record, before the plan commit, the derived entries of the bound features,
/// so that a sidecar write that fails after the commit is repaired by the next
/// command that loads the store (`forgectl-plan-save-sidecars-recoverable`).
pub fn record_repair(
    store: &Path,
    db: &Database,
    bound: &[BTreeSet<(String, String)>],
) -> Result<(), String> {
    let mut record = RepairRecord::default();
    for (kind, id) in bound.iter().flatten() {
        if kind != "features" {
            continue;
        }
        if let Some(feature) = db.features.get(id) {
            let entry = DerivedFeature::from_feature(feature);
            if let Some(sha) = &feature.pending_merge {
                record.pending.insert(id.clone(), sha.clone());
                record.features.insert(id.clone(), entry);
            } else if entry != DerivedFeature::default() {
                record.features.insert(id.clone(), entry);
            }
        }
    }
    let path = repair_path(store);
    if record.features.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&record)
        .map_err(|e| format!("could not render {}: {e}", path.display()))?;
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    std::fs::write(&temporary, text)
        .and_then(|_| std::fs::rename(&temporary, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            format!("could not write {}: {e}", path.display())
        })
}

/// Drop the repair record: the save it belonged to either landed whole or
/// never committed.
pub fn discard_repair(store: &Path) {
    let _ = std::fs::remove_file(repair_path(store));
}

/// Finish what a save that was cut off after its plan commit left undone.
///
/// A repair record names the derived entries (the cached merge commit above
/// all) a bound save meant to write once its commit landed. One still on disk
/// means that write did not finish. An entry is restored only where the plan
/// shows that the commit landed: a feature now archived, where the cache has no
/// merge commit, or a feature waiting on its checklist at the recorded commit,
/// whose entry holds the CI exit and the replaced commits. The restored entry is written
/// under the store's write lock and the record removed. Where the lock or the
/// write is not available, the entries are still applied in memory and the
/// record is kept for the next command.
pub(super) fn restore_interrupted_save(
    store: &Path,
    db: &Database,
    derived: &mut DerivedState,
    on_disk: &mut DerivedState,
) {
    let path = repair_path(store);
    if !path.exists() {
        return;
    }
    let guard = crate::plan::lock::hold(store).ok();
    let Ok(record) = read_json::<RepairRecord>(&path) else {
        return;
    };
    let mut repaired = derived.clone();
    for (id, entry) in record.features {
        let Some(feature) = db.features.get(&id) else {
            continue;
        };
        let cached = repaired
            .features
            .get(&id)
            .is_some_and(|have| have.merge_commit.is_some());
        let completed = feature.archived_at.is_some() && !cached && entry.merge_commit.is_some();
        let waiting = feature.pending_merge.is_some()
            && feature.pending_merge.as_ref() == record.pending.get(&id);
        if completed || waiting {
            repaired.features.insert(id, entry);
        }
    }
    let changed = repaired != *derived;
    *derived = repaired.clone();
    if guard.is_none() {
        return;
    }
    if !changed
        || publish(
            &derived_path(store),
            &*on_disk,
            &repaired,
            derived_rule,
            Unparseable::Overwrite,
        )
        .is_ok()
    {
        if changed {
            *on_disk = repaired;
        }
        let _ = std::fs::remove_file(&path);
    }
}
