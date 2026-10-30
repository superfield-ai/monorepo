//! A feature that runs on its dependency's branch while the dependency waits
//! for CI (`workctl run`).
//!
//! The pick path starts such a feature in a worktree that already holds the
//! dependency's committed work (`Stance::Start`). This module owns what keeps
//! that safe afterwards:
//!
//! - a sidecar record of the dependency head the feature was built on, so a
//!   later head, or a failed CI run, is seen as the dependency having moved;
//! - the catch-up: when the dependency's head changes the feature is rebased
//!   onto the new head, and when the dependency merges the feature is checked
//!   against trunk, before the feature syncs or merges;
//! - the merge refusal: a feature never merges while any dependency is open.
//!
//! The record is `workctl`'s own, a sibling of the plan store like the other
//! sidecars, so `forgectl` and `Feature` stay out of it.

use crate::execution_store::{acquire_lock, read_records, write_records};
use crate::trunk_merge::{git, merge_trunk_into_branch, tracked_clean, unmerged_paths, TrunkMerge};
use crate::Database;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a stacked feature was built on, and whether that has since gone stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRecord {
    /// The one dependency whose branch the feature stands on.
    pub dep: String,
    /// That dependency's head when the feature last took it in.
    pub base_sha: String,
    /// Why the base can no longer be built on, until a catch-up clears it.
    #[serde(default)]
    pub stale: Option<String>,
}

/// The records of every stacked feature, keyed by feature id, in
/// `<db>.stack-store.json`.
pub struct StackStore {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl StackStore {
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".stack-store.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".stack-store.lock");
        StackStore {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    pub fn get(&self, feature_id: &str) -> Result<Option<StackRecord>, String> {
        Ok(read_records::<StackRecord>(&self.data_path)?.remove(feature_id))
    }

    pub fn all(&self) -> Result<HashMap<String, StackRecord>, String> {
        read_records(&self.data_path)
    }

    pub fn set(&self, feature_id: &str, record: StackRecord) -> Result<(), String> {
        self.with_locked(|records| {
            records.insert(feature_id.to_string(), record);
            true
        })
        .map(|_| ())
    }

    /// Set or clear the stale reason. True when that changed the record.
    pub fn set_stale(&self, feature_id: &str, reason: Option<String>) -> Result<bool, String> {
        self.with_locked(|records| match records.get_mut(feature_id) {
            Some(record) if record.stale != reason => {
                record.stale = reason;
                true
            }
            _ => false,
        })
    }

    pub fn clear(&self, feature_id: &str) -> Result<(), String> {
        self.with_locked(|records| records.remove(feature_id).is_some()).map(|_| ())
    }

    fn with_locked(&self, f: impl FnOnce(&mut HashMap<String, StackRecord>) -> bool) -> Result<bool, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records = read_records(&self.data_path)?;
        let changed = f(&mut records);
        if changed {
            write_records(&self.data_path, &records)?;
        }
        Ok(changed)
    }
}

/// What a feature's stack asks of the next unit that works on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stance {
    /// No open dependency and no record: an ordinary feature.
    Ordinary,
    /// The base cannot be built on now. Nothing starts, syncs or merges until
    /// that changes.
    Hold(String),
    /// One open dependency that can be built on, and no record yet: the
    /// worktree must be stacked on `head` first.
    Start { dep: String, head: String },
    /// The record is the dependency's head, and the dependency is sound.
    Current { dep: String },
    /// The dependency's head moved on from `from`: rebase onto `onto`.
    CatchUp { dep: String, from: String, onto: String },
    /// Every dependency merged. The base has to be in trunk, or the feature
    /// still carries a head that never landed.
    Verify { dep: String, base: String },
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn why_not_stackable(db_path: &Path, dep_id: &str, dep: &forge_core::Feature) -> String {
    let gate = forge_core::fast_gate_sha(db_path, dep_id);
    let why = if !matches!(
        dep.status,
        forge_core::FeatureStatus::Coded | forge_core::FeatureStatus::Qa | forge_core::FeatureStatus::InProgress
    ) {
        format!("is {}", dep.status)
    } else if dep.draft || dep.branch_sha.is_none() {
        "has no committed branch".to_string()
    } else if forge_core::ci_failed_at_head(dep) {
        "failed CI at its head".to_string()
    } else if gate.is_none() || gate.as_deref() != dep.branch_sha.as_deref() {
        "has no passing fast gate at its head".to_string()
    } else {
        "cannot be built on".to_string()
    };
    format!("{dep_id} {why}")
}

/// Read-only: what a unit working on `feature_id` has to do about its stack.
/// `record` is the feature's entry in the [`StackStore`], if any.
pub fn stance(db: &Database, db_path: &Path, feature_id: &str, record: Option<&StackRecord>) -> Stance {
    let open = forge_core::open_dependencies(&db.features, feature_id);
    match (open.as_slice(), record) {
        ([], None) => Stance::Ordinary,
        ([], Some(r)) => Stance::Verify {
            dep: r.dep.clone(),
            base: r.base_sha.clone(),
        },
        ([dep_id], record) => {
            let Some(dep) = db.features.get(*dep_id) else {
                return Stance::Hold(format!("{dep_id} is not in the plan"));
            };
            let gate = forge_core::fast_gate_sha(db_path, dep_id);
            if !forge_core::dependency_stackable(dep, gate.as_deref()) {
                return Stance::Hold(why_not_stackable(db_path, dep_id, dep));
            }
            let head = dep.branch_sha.clone().unwrap_or_default();
            match record {
                None => Stance::Start {
                    dep: dep_id.to_string(),
                    head,
                },
                Some(r) if r.dep != *dep_id => Stance::Hold(format!(
                    "the feature was stacked on {}, which is not its open dependency {dep_id}",
                    r.dep
                )),
                Some(r) if r.base_sha == head => Stance::Current { dep: dep_id.to_string() },
                Some(r) => Stance::CatchUp {
                    dep: dep_id.to_string(),
                    from: r.base_sha.clone(),
                    onto: head,
                },
            }
        }
        (many, _) => Stance::Hold(format!("it depends on {} unmerged features: {}", many.len(), many.join(", "))),
    }
}

/// The reason `feature_id` may not merge yet: a dependency is still open.
/// Holds whatever the record says; a stack never lands before its base.
pub fn merge_block(db: &Database, feature_id: &str) -> Option<String> {
    let open = forge_core::open_dependencies(&db.features, feature_id);
    (!open.is_empty()).then(|| format!("waiting for {} to merge", open.join(", ")))
}

/// Whether a pick of `feature_id` has stack work to do, or an agent round to
/// run. A stacked feature that is current and already merge-ready only waits
/// for its dependency, and a worker would find nothing to do.
pub fn wants_a_unit(db: &Database, db_path: &Path, feature_id: &str, record: Option<&StackRecord>) -> bool {
    match stance(db, db_path, feature_id, record) {
        Stance::Start { .. } | Stance::CatchUp { .. } | Stance::Verify { .. } => true,
        Stance::Current { .. } => !db.check_merge_ready(feature_id).is_empty(),
        Stance::Ordinary | Stance::Hold(_) => false,
    }
}

/// Mark or unmark every recorded feature stale from the plan as it is now.
/// Returns the features that became stale this pass, with the reason.
///
/// This only writes the record. The rebase itself is a git change inside the
/// feature's worktree, and only the unit that holds the feature may make it.
pub fn refresh_marks(db: &Database, db_path: &Path, store: &StackStore) -> Result<Vec<(String, String)>, String> {
    let mut newly = Vec::new();
    for (id, record) in store.all()? {
        match db.features.get(&id) {
            Some(f) if !f.status.is_done() => {}
            _ => {
                store.clear(&id)?;
                continue;
            }
        }
        let reason = match stance(db, db_path, &id, Some(&record)) {
            Stance::Hold(reason) => Some(reason),
            Stance::CatchUp { dep, from, onto } => Some(format!("{dep} moved from {} to {}", short(&from), short(&onto))),
            _ => None,
        };
        if store.set_stale(&id, reason.clone())? {
            if let Some(reason) = reason {
                newly.push((id, reason));
            }
        }
    }
    Ok(newly)
}

/// What [`settle`] did to the feature's worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// Nothing to change: the stack is resolved and the record is gone.
    Cleared,
    /// The worktree now holds the dependency's work.
    Stacked { dep: String },
    /// The feature was rebased and its head moved, so CI is out of date.
    CaughtUp { onto: String },
    /// The rebase or merge conflicted in these paths and was aborted.
    Conflict(Vec<String>),
    /// Nothing changed; the worktree or git said no.
    Failed(String),
}

/// Make the feature's worktree agree with `stance`, and keep the record in
/// step. Only a unit that holds the feature may call it.
pub fn settle(forge: &str, db_path: &Path, db: &Database, feature_id: &str, stance: &Stance) -> Settled {
    let store = StackStore::at(db_path);
    let worktree = match crate::ensure_worktree(forge, db_path, feature_id) {
        Ok(path) => path,
        Err(e) => return Settled::Failed(e),
    };
    let recorded = |dep: &str, base: &str| {
        store.set(
            feature_id,
            StackRecord {
                dep: dep.to_string(),
                base_sha: base.to_string(),
                stale: None,
            },
        )
    };
    match stance {
        Stance::Start { dep, head } => {
            match merge_trunk_into_branch(&worktree, head) {
                TrunkMerge::UpToDate | TrunkMerge::Merged { .. } => {}
                TrunkMerge::Conflict { paths } => return Settled::Conflict(paths),
                TrunkMerge::Skipped(reason) => return Settled::Failed(reason),
            }
            match recorded(dep, head) {
                Ok(()) => Settled::Stacked { dep: dep.clone() },
                Err(e) => Settled::Failed(e),
            }
        }
        Stance::CatchUp { dep, from, onto } => match rebase_onto(&worktree, onto, from) {
            Ok(()) => match recorded(dep, onto) {
                Ok(()) => Settled::CaughtUp { onto: onto.clone() },
                Err(e) => Settled::Failed(e),
            },
            Err(settled) => settled,
        },
        Stance::Verify { base, .. } => {
            let trunk = db.effective_default_branch().to_string();
            match is_ancestor(&worktree, base, &trunk) {
                Ok(true) => store.clear(feature_id).map_or_else(Settled::Failed, |()| Settled::Cleared),
                Ok(false) => match rebase_onto(&worktree, &trunk, base) {
                    Ok(()) => store
                        .clear(feature_id)
                        .map_or_else(Settled::Failed, |()| Settled::CaughtUp { onto: trunk }),
                    Err(settled) => settled,
                },
                Err(e) => Settled::Failed(e),
            }
        }
        Stance::Ordinary | Stance::Current { .. } | Stance::Hold(_) => Settled::Cleared,
    }
}

/// `git merge-base --is-ancestor`: exit 0 is yes, 1 is no, anything else is
/// git failing.
fn is_ancestor(dir: &Path, older: &str, newer: &str) -> Result<bool, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", older, newer])
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git merge-base --is-ancestor {older} {newer} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Replay the commits after `from` onto `onto`. A conflict aborts the rebase,
/// so the worktree is as it was.
fn rebase_onto(dir: &Path, onto: &str, from: &str) -> Result<(), Settled> {
    match tracked_clean(dir) {
        Ok(true) => {}
        Ok(false) => return Err(Settled::Failed("the worktree has uncommitted changes, so it cannot be rebased".to_string())),
        Err(e) => return Err(Settled::Failed(e)),
    }
    match is_ancestor(dir, from, "HEAD") {
        Ok(true) => {}
        Ok(false) => {
            return Err(Settled::Failed(format!(
                "the branch no longer contains {}, the base it was stacked on",
                short(from)
            )))
        }
        Err(e) => return Err(Settled::Failed(e)),
    }
    let rebase = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rebase", "--onto", onto, from])
        .output()
        .map_err(|e| Settled::Failed(format!("could not run git rebase: {e}")))?;
    if rebase.status.success() {
        return Ok(());
    }
    let refusal = String::from_utf8_lossy(&rebase.stderr).trim().to_string();
    let paths = unmerged_paths(dir).unwrap_or_default();
    let aborted = git(dir, &["rebase", "--abort"]);
    if paths.is_empty() {
        return Err(Settled::Failed(format!("git rebase --onto {onto} refused: {refusal}")));
    }
    match aborted {
        Ok(_) => Err(Settled::Conflict(paths)),
        Err(e) => Err(Settled::Failed(format!("the rebase conflicted in {} and could not be aborted: {e}", paths.join(", ")))),
    }
}
