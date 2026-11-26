//! The repair record of a bound save: what a save that was cut off after its
//! plan commit still owes the node-local sidecars
//! (`forgectl-plan-save-sidecars-recoverable`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::db::Database;
use crate::plan::paths;
use crate::plan::sidecar::{
    derived_path, derived_rule, publish, read_json, DerivedFeature, DerivedState, Unparseable,
};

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
    let mut features = BTreeMap::new();
    for (kind, id) in bound.iter().flatten() {
        if kind != "features" {
            continue;
        }
        if let Some(feature) = db.features.get(id) {
            let entry = DerivedFeature::from_feature(feature);
            if entry != DerivedFeature::default() {
                features.insert(id.clone(), entry);
            }
        }
    }
    let path = repair_path(store);
    if features.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let text = serde_json::to_string_pretty(&DerivedState { features })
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
/// means that write did not finish. An entry is restored only for a feature
/// the plan now holds as archived, which is what the landed commit did, and
/// only where the cache has no merge commit. The restored entry is written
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
    let Ok(record) = read_json::<DerivedState>(&path) else {
        return;
    };
    let mut repaired = derived.clone();
    for (id, entry) in record.features {
        let landed = db
            .features
            .get(&id)
            .is_some_and(|feature| feature.archived_at.is_some());
        let cached = repaired
            .features
            .get(&id)
            .is_some_and(|have| have.merge_commit.is_some());
        if landed && !cached && entry.merge_commit.is_some() {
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
