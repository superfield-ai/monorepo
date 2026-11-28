//! Speculative merge queue (`forgectl-speculative-merge-queue`).
//!
//! A speculative queue tests the tree that will land: trunk tip plus the queue
//! entries ahead in order plus the branch. When the entries ahead land and the
//! speculative run is green, `merge-feature` fast-forwards trunk to the tested tree
//! with no rerun.

use forge_core::{Database, FeatureStatus};

/// Output of a speculative composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeComposition {
    pub tree_sha: String,
    pub commit_sha: String,
    pub expected_trunk_parent: String,
    pub entries_included: Vec<String>,
}

/// A conflict encountered while composing a speculative candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionConflict {
    pub conflicting_feature: String,
    pub conflicting_paths: Vec<String>,
}

/// Parse conflicting file paths from `git merge-tree --write-tree` output.
pub fn parse_conflicting_paths(output: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in output.lines() {
        if let Some(idx) = line.find("Merge conflict in ") {
            let path = line[idx + "Merge conflict in ".len()..].trim();
            if !path.is_empty() && !paths.contains(&path.to_string()) {
                paths.push(path.to_string());
            }
        } else if let Some(idx) = line.find("CONFLICT (") {
            if let Some(in_idx) = line[idx..].find(" in ") {
                let path = line[idx + in_idx + 4..].trim();
                if !path.is_empty() && !paths.contains(&path.to_string()) {
                    paths.push(path.to_string());
                }
            }
        }
    }
    paths
}

/// Compose the speculative tree for `feature_id` from the queue.
///
/// Starts at trunk tip, merges every entry ahead in queue order, then merges `feature_id`.
/// If any merge conflicts, returns `Err(CompositionConflict)` naming the conflicting feature
/// and paths.
pub fn compose_speculative_tree(
    db: &Database,
    feature_id: &str,
    dir: Option<&str>,
) -> Result<SpeculativeComposition, CompositionConflict> {
    let pos = match db.queue_position(feature_id) {
        Some(p) => p,
        None => {
            return Err(CompositionConflict {
                conflicting_feature: feature_id.to_string(),
                conflicting_paths: vec!["not-in-queue".to_string()],
            });
        }
    };

    let trunk = db.effective_default_branch().to_string();
    let trunk_head = {
        let r = forge_git::run_in("git", &["rev-parse", &format!("{}^{{commit}}", trunk)], dir);
        if r.exit_ok && !r.stdout.trim().is_empty() {
            r.stdout.trim().to_string()
        } else {
            return Err(CompositionConflict {
                conflicting_feature: feature_id.to_string(),
                conflicting_paths: vec!["no-trunk-head".to_string()],
            });
        }
    };

    let ahead_entries: Vec<(String, String)> = db.merge_queue[..pos - 1]
        .iter()
        .map(|e| (e.feature_id.clone(), e.branch_sha.clone()))
        .collect();

    let feature_entry = &db.merge_queue[pos - 1];
    let feature_sha = feature_entry.branch_sha.clone();

    let mut current_commit = trunk_head;
    let mut entries_included = Vec::new();

    // 1. Merge each entry ahead in order onto current_commit
    for (ahead_id, ahead_sha) in ahead_entries {
        let r = forge_git::run_in(
            "git",
            &["merge-tree", "--write-tree", &current_commit, &ahead_sha],
            dir,
        );
        if !r.exit_ok {
            let mut paths = parse_conflicting_paths(&r.stdout);
            if paths.is_empty() {
                paths = parse_conflicting_paths(&r.stderr);
            }
            if paths.is_empty() {
                paths.push("composition-conflict".to_string());
            }
            return Err(CompositionConflict {
                conflicting_feature: ahead_id,
                conflicting_paths: paths,
            });
        }

        let tree = match r.stdout.lines().next().map(str::trim) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => {
                return Err(CompositionConflict {
                    conflicting_feature: ahead_id,
                    conflicting_paths: vec!["invalid-merge-tree".to_string()],
                });
            }
        };

        let commit_msg = format!("speculative merge: {}", ahead_id);
        let commit_res = forge_git::run_in(
            "git",
            &[
                "commit-tree",
                &tree,
                "-p",
                &current_commit,
                "-p",
                &ahead_sha,
                "-m",
                &commit_msg,
            ],
            dir,
        );
        if !commit_res.exit_ok {
            return Err(CompositionConflict {
                conflicting_feature: ahead_id,
                conflicting_paths: vec![format!(
                    "commit-tree failed: {}",
                    commit_res.stderr.trim()
                )],
            });
        }
        current_commit = commit_res.stdout.trim().to_string();
        entries_included.push(ahead_id);
    }

    let expected_trunk_parent = current_commit.clone();

    // 2. Merge feature_id's branch onto current_commit
    let r = forge_git::run_in(
        "git",
        &["merge-tree", "--write-tree", &current_commit, &feature_sha],
        dir,
    );
    if !r.exit_ok {
        let mut paths = parse_conflicting_paths(&r.stdout);
        if paths.is_empty() {
            paths = parse_conflicting_paths(&r.stderr);
        }
        if paths.is_empty() {
            paths.push("composition-conflict".to_string());
        }
        return Err(CompositionConflict {
            conflicting_feature: feature_id.to_string(),
            conflicting_paths: paths,
        });
    }

    let tree_sha = match r.stdout.lines().next().map(str::trim) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => {
            return Err(CompositionConflict {
                conflicting_feature: feature_id.to_string(),
                conflicting_paths: vec!["invalid-merge-tree".to_string()],
            });
        }
    };

    let commit_msg = format!("speculative merge: {}", feature_id);
    let commit_res = forge_git::run_in(
        "git",
        &[
            "commit-tree",
            &tree_sha,
            "-p",
            &current_commit,
            "-p",
            &feature_sha,
            "-m",
            &commit_msg,
        ],
        dir,
    );
    if !commit_res.exit_ok {
        return Err(CompositionConflict {
            conflicting_feature: feature_id.to_string(),
            conflicting_paths: vec![format!("commit-tree failed: {}", commit_res.stderr.trim())],
        });
    }
    let commit_sha = commit_res.stdout.trim().to_string();

    Ok(SpeculativeComposition {
        tree_sha,
        commit_sha,
        expected_trunk_parent,
        entries_included,
    })
}

/// Crash injection point for testing failure and recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrashPoint {
    #[default]
    None,
    BeforePromotion,
    AfterPromotion,
}

std::thread_local! {
    static IN_RECOMPOSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CRASH_POINT: std::cell::Cell<CrashPoint> = const { std::cell::Cell::new(CrashPoint::None) };
    static DISABLE_CAS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Set simulated crash point for the current thread.
pub fn set_crash_point(point: CrashPoint) {
    CRASH_POINT.set(point);
}

/// Enable or disable CAS validation for the current thread.
pub fn set_disable_cas(disabled: bool) {
    DISABLE_CAS.set(disabled);
}

/// Whether the speculative queue is currently recomposing and rerunning entries.
pub fn is_in_recompose() -> bool {
    IN_RECOMPOSE.get()
}

/// Eject an entry from the queue, recording conflicting paths if any, and
/// recompose and rerun every entry behind it automatically.
pub fn eject_entry_and_recompose(
    db: &mut Database,
    ejected_id: &str,
    conflict_paths: Option<Vec<String>>,
    dir: Option<&str>,
) -> Vec<String> {
    if IN_RECOMPOSE.get() {
        return Vec::new();
    }
    IN_RECOMPOSE.set(true);
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            IN_RECOMPOSE.set(false);
        }
    }
    let _guard = ResetGuard;

    if let Some(paths) = conflict_paths {
        db.composition_conflicts
            .insert(ejected_id.to_string(), paths);
    }
    let ejected_pos = db.queue_position(ejected_id);
    db.queue_remove(ejected_id);

    let start_idx = match ejected_pos {
        Some(pos) => pos - 1,
        None => return Vec::new(),
    };

    let mut recomposed = Vec::new();
    let mut i = start_idx;
    while i < db.merge_queue.len() {
        let entry_id = db.merge_queue[i].feature_id.clone();
        match compose_speculative_tree(db, &entry_id, dir) {
            Ok(comp) => {
                if let Some(entry) = db.queue_entry_mut(&entry_id) {
                    entry.speculative_tree = Some(comp.tree_sha.clone());
                    entry.speculative_commit = Some(comp.commit_sha.clone());
                    entry.speculative_entries = comp.entries_included.clone();
                    entry.expected_trunk_parent = Some(comp.expected_trunk_parent.clone());
                }
                recomposed.push(entry_id.clone());
                // Rerun CI on the recomposed candidate
                let ci_res = crate::run_ci_with(db, &entry_id, crate::CiOptions::default());
                let is_green = db
                    .features
                    .get(&entry_id)
                    .map(|f| f.ci_checks_green)
                    .unwrap_or(false);
                if ci_res.is_ok() && !is_green {
                    // red run ejects entry
                    db.queue_remove(&entry_id);
                    // Do not increment i; next entry shifted into index i
                } else {
                    i += 1;
                }
            }
            Err(conflict) => {
                // Composition conflict: eject and record conflicting paths
                db.composition_conflicts.insert(
                    conflict.conflicting_feature.clone(),
                    conflict.conflicting_paths,
                );
                db.queue_remove(&conflict.conflicting_feature);
                // Do not increment i; next entry shifted into index i
            }
        }
    }
    recomposed
}

/// Reconcile crashes across the speculative merge queue.
///
/// If a crash was injected after CAS ref update, the commit is on trunk; this reconciles
/// admission by marking the feature merged and deleting the branch.
/// If a crash was injected before ref update, the commit is not on trunk; it never closes
/// an unlanded feature.
pub fn reconcile_queue(db: &mut Database, dir: Option<&str>) -> Vec<String> {
    let trunk = db.effective_default_branch().to_string();
    let mut reconciled = Vec::new();
    let mut i = 0;
    while i < db.merge_queue.len() {
        let entry = db.merge_queue[i].clone();
        let landed = if let Some(ref commit) = entry.speculative_commit {
            forge_git::run_in("git", &["merge-base", "--is-ancestor", commit, &trunk], dir).exit_ok
        } else {
            false
        };

        if landed {
            let commit = entry.speculative_commit.unwrap();
            // A merge recorded with criteria open completes only through its
            // checklist: drop the stale entry and leave the feature as it is.
            if db
                .features
                .get(&entry.feature_id)
                .is_some_and(|f| f.pending_merge.is_some())
            {
                db.merge_queue.remove(i);
                continue;
            }
            if let Some(f) = db.features.get_mut(&entry.feature_id) {
                f.status = FeatureStatus::Merged;
                f.merge_commit = Some(commit);
                forge_core::release_claim(f);
            }
            db.merge_queue.remove(i);
            let _ = forge_git::git_branch_delete_freeing_worktree(&entry.branch);
            reconciled.push(entry.feature_id);
        } else {
            i += 1;
        }
    }
    reconciled
}

/// Promote a queued feature using compare-and-swap against the expected trunk parent.
pub fn promote_queued_feature(
    db: &mut Database,
    feature_id: &str,
    dir: Option<&str>,
) -> Result<String, String> {
    let entry = db
        .queue_entry(feature_id)
        .ok_or_else(|| format!("{}: not in speculative merge queue", feature_id))?
        .clone();

    if db
        .features
        .get(feature_id)
        .is_some_and(|f| f.pending_merge.is_some())
    {
        return Err(format!(
            "{}: NOT ready — merged-pending-criteria",
            feature_id
        ));
    }

    let speculative_commit = entry.speculative_commit.as_ref().ok_or_else(|| {
        format!(
            "{}: no speculative commit recorded; run CI first",
            feature_id
        )
    })?;

    let expected_parent = entry
        .expected_trunk_parent
        .as_ref()
        .ok_or_else(|| format!("{}: no expected trunk parent recorded", feature_id))?;

    let trunk = db.effective_default_branch().to_string();
    let current_trunk = {
        let r = forge_git::run_in("git", &["rev-parse", &format!("{}^{{commit}}", trunk)], dir);
        if r.exit_ok && !r.stdout.trim().is_empty() {
            r.stdout.trim().to_string()
        } else {
            return Err(format!("could not resolve HEAD of trunk '{}'", trunk));
        }
    };

    // Stale check: trunk moved by any other commit
    if &current_trunk != expected_parent {
        return Err(format!(
            "{}: NOT ready — run-stale: trunk moved under tested candidate (expected {}, current {})",
            feature_id, expected_parent, current_trunk
        ));
    }

    // Crash injection before ref move (Criterion 5)
    if CRASH_POINT.get() == CrashPoint::BeforePromotion
        || std::env::var("FORGECTL_CRASH_BEFORE_PROMOTION").is_ok()
    {
        panic!("simulated crash before promotion");
    }

    let disable_cas = DISABLE_CAS.get() || std::env::var("FORGECTL_DISABLE_CAS").is_ok();
    let ref_name = format!("refs/heads/{}", trunk);
    let update_args: Vec<&str> = if disable_cas {
        vec!["update-ref", &ref_name, speculative_commit]
    } else {
        vec!["update-ref", &ref_name, speculative_commit, expected_parent]
    };

    let res = forge_git::run_in("git", &update_args, dir);
    if !res.exit_ok {
        return Err(format!(
            "{}: CAS promotion failed: {}",
            feature_id,
            res.stderr.trim()
        ));
    }

    // Crash injection after ref move (Criterion 5)
    if CRASH_POINT.get() == CrashPoint::AfterPromotion
        || std::env::var("FORGECTL_CRASH_AFTER_PROMOTION").is_ok()
    {
        panic!("simulated crash after promotion");
    }

    // Fast-forward working tree if currently on trunk
    let current_branch = forge_git::run_in("git", &["branch", "--show-current"], dir)
        .stdout
        .trim()
        .to_string();
    if current_branch == trunk {
        let _ = forge_git::run_in("git", &["reset", "--hard", "HEAD"], dir);
    }

    // Complete admission
    if let Some(f) = db.features.get_mut(feature_id) {
        f.status = FeatureStatus::Merged;
        f.merge_commit = Some(speculative_commit.clone());
        forge_core::release_claim(f);
    }
    db.queue_remove(feature_id);
    let _ = forge_git::git_branch_delete_freeing_worktree(&entry.branch);

    Ok(speculative_commit.clone())
}
