//! `adopt-merged`: record a feature whose work merged outside forgectl.
//!
//! A feature merged through a GitHub PR, or whose edits landed in another
//! repository, has no local branch for `merge-feature` to merge, so it had no
//! path to done. Adoption is that path, and it keeps status derived: it
//! records the trunk commit as the feature's `merge_commit` — the same fact
//! `merge-feature` records — and lets [`crate::recompute_status`] read
//! `Merged` back from it. It never assigns a status itself.
//!
//! A feature with an open checklist item is not complete
//! (`adopt-merged-respects-open-criteria`). Its commit is recorded as
//! `pending_merge` instead, which derives `MergedPendingCriteria` until no
//! item is open.
//!
//! Whether the commit is on trunk is a git question the caller answers
//! (`git merge-base --is-ancestor <sha> <trunk>`) and passes in, so this
//! module stays free of git and every refusal is testable on its own.
//!
//! The same goes for the feature's local branch. A sha on trunk that does not
//! contain the branch tip is a failed merge, not a merged feature, so the
//! caller passes the tip and its answer to `git merge-base --is-ancestor <tip>
//! <sha>` as a [`BranchTip`]. A feature with no local branch passes none.

use crate::{recompute_status, release_claim, AdoptedCiEvidence, Database, Feature, FeatureStatus};

/// The `show-feature` line for a feature's adopted CI evidence, if any.
pub fn evidence_line(f: &Feature) -> Option<String> {
    f.adopted_ci_evidence
        .as_ref()
        .map(|e| format!("{ADOPTED_CI_PREFIX}{} (advisory) at {}", e.exit_code, e.sha))
}

/// The prefix of the advisory CI line adoption leaves in `ci_output`.
pub const ADOPTED_CI_PREFIX: &str = "adopted: external CI exit ";

/// A feature's local branch, as the caller resolved it. `sha_contains_tip`
/// is the caller's answer to `git merge-base --is-ancestor <tip> <sha>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchTip {
    pub branch: String,
    pub tip: String,
    pub sha_contains_tip: bool,
}

/// One adoption request: the commit to record and what the caller found about
/// it. `replaces` names the merge commit an operator is correcting, and is
/// only honoured when it is the one already recorded.
#[derive(Debug, Clone, Copy)]
pub struct Adoption<'a> {
    pub sha: &'a str,
    pub on_trunk: bool,
    pub branch: Option<&'a BranchTip>,
    pub ci_exit: Option<i32>,
    pub replaces: Option<&'a str>,
}

/// Why an adoption was refused. Every variant leaves the plan untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptRefusal {
    UnknownFeature,
    Wontfix,
    /// The merge is recorded and the checklist is still open; only
    /// `--replace` changes the commit.
    AlreadyRecorded {
        merge_commit: String,
    },
    AlreadyDone {
        merge_commit: Option<String>,
    },
    NotOnTrunk,
    BranchNotContained {
        branch: String,
        tip: String,
        sha: String,
    },
    ReplaceMismatch {
        replaces: String,
        recorded: Option<String>,
    },
}

impl AdoptRefusal {
    /// The named reason, the first word of every refusal message.
    pub fn reason(&self) -> &'static str {
        match self {
            AdoptRefusal::UnknownFeature => "unknown-feature",
            AdoptRefusal::Wontfix => "wontfix",
            AdoptRefusal::AlreadyDone { .. } => "already-done",
            AdoptRefusal::AlreadyRecorded { .. } => "merge-already-recorded",
            AdoptRefusal::NotOnTrunk => "not-on-trunk",
            AdoptRefusal::BranchNotContained { .. } => "branch-not-contained",
            AdoptRefusal::ReplaceMismatch { .. } => "replace-mismatch",
        }
    }
}

/// What a successful adoption did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adopted {
    /// The feature now carries `sha` as its merge commit and reads Merged.
    Recorded,
    /// The feature already carried this same `sha`; nothing changed.
    Unchanged,
}

/// Adopt `adoption.sha` as the merge commit of `id`. A nonzero `ci_exit` is
/// advisory evidence only and never blocks a sha on trunk. A replacement
/// keeps the sha it swapped out in `superseded_merge_commits`.
pub fn adopt_merged(
    db: &mut Database,
    id: &str,
    adoption: &Adoption,
    now: u64,
) -> Result<Adopted, AdoptRefusal> {
    let sha = adoption.sha;
    let f = db.features.get(id).ok_or(AdoptRefusal::UnknownFeature)?;
    if f.status == FeatureStatus::Wontfix {
        return Err(AdoptRefusal::Wontfix);
    }
    let pending = f.status == FeatureStatus::MergedPendingCriteria;
    if f.landed_commit() == Some(sha) && (pending || f.status == FeatureStatus::Merged) {
        return Ok(Adopted::Unchanged);
    }
    let replacing = match adoption.replaces {
        Some(old) if f.landed_commit() == Some(old) => true,
        Some(old) => {
            return Err(AdoptRefusal::ReplaceMismatch {
                replaces: old.to_string(),
                recorded: f.landed_commit().map(str::to_string),
            })
        }
        None => false,
    };
    if f.status.is_done() && !replacing {
        return Err(AdoptRefusal::AlreadyDone {
            merge_commit: f.merge_commit.clone(),
        });
    }
    if pending && !replacing {
        return Err(AdoptRefusal::AlreadyRecorded {
            merge_commit: f.landed_commit().unwrap_or_default().to_string(),
        });
    }
    if !adoption.on_trunk {
        return Err(AdoptRefusal::NotOnTrunk);
    }
    if let Some(b) = adoption.branch.filter(|b| !b.sha_contains_tip) {
        return Err(AdoptRefusal::BranchNotContained {
            branch: b.branch.clone(),
            tip: b.tip.clone(),
            sha: sha.to_string(),
        });
    }
    let f = db.features.get_mut(id).expect("checked above");
    // A complete feature stays complete when its commit is corrected. Any
    // other one is held open by an open checklist item.
    let hold = f.status != FeatureStatus::Merged && !f.open_checklist_items().is_empty();
    let previous = f.landed_commit().map(str::to_string);
    f.merge_commit = (!hold).then(|| sha.to_string());
    f.pending_merge = hold.then(|| sha.to_string());
    if hold {
        f.cover_criteria();
    }
    if let Some(old) = previous.filter(|old| replacing && old != sha) {
        if !f.superseded_merge_commits.contains(&old) {
            f.superseded_merge_commits.push(old);
        }
    }
    if let Some(exit_code) = adoption.ci_exit {
        f.adopted_ci_evidence = Some(AdoptedCiEvidence {
            exit_code,
            sha: sha.to_string(),
        });
    }
    release_claim(f);
    recompute_status(f, now);
    // Its merge is recorded: a speculative queue entry must not admit it again.
    db.queue_remove(id);
    Ok(Adopted::Recorded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_deps_closed;

    const SHA: &str = "c28b560c28b560c28b560c28b560c28b560c28b5";

    fn feature(id: &str) -> Feature {
        let mut f = Feature::archived_stub(id, 0);
        f.archived_at = None;
        f.status = FeatureStatus::InProgress;
        f
    }

    fn plan() -> Database {
        let mut db = Database::new();
        db.add_feature(feature("ext"));
        let mut dependent = feature("dependent");
        dependent.status = FeatureStatus::Proposed;
        dependent.dependencies = vec!["ext".to_string()];
        db.add_feature(dependent);
        let mut dropped = feature("dropped");
        dropped.status = FeatureStatus::Wontfix;
        db.add_feature(dropped);
        db
    }

    /// An adoption with no local branch and no replacement, the common case.
    fn adopt(
        db: &mut Database,
        id: &str,
        sha: &str,
        on_trunk: bool,
        ci_exit: Option<i32>,
    ) -> Result<Adopted, AdoptRefusal> {
        adopt_merged(
            db,
            id,
            &Adoption {
                sha,
                on_trunk,
                branch: None,
                ci_exit,
                replaces: None,
            },
            0,
        )
    }

    fn snapshot(db: &Database) -> String {
        let sorted: std::collections::BTreeMap<_, _> = db.features.iter().collect();
        serde_json::to_string(&sorted).unwrap()
    }

    /// A recorded merge leaves the speculative queue, whether it completes the
    /// feature or leaves it waiting on its checklist: the queue must not admit
    /// it again.
    #[test]
    fn adoption_drops_the_features_queue_entry() {
        for criteria in [vec![], vec!["three passes on main".to_string()]] {
            let mut db = plan();
            db.features.get_mut("ext").unwrap().acceptance_criteria = criteria;
            db.queue_add("ext", "feature/ext", SHA, 1);
            assert_eq!(
                adopt(&mut db, "ext", SHA, true, None),
                Ok(Adopted::Recorded)
            );
            assert_eq!(db.queue_position("ext"), None);
        }
    }

    /// A feature dropped while it waited comes back waiting, and comes back
    /// merged when nothing is open any more, dated by its last tick.
    #[test]
    fn reopening_a_dropped_waiting_feature_restores_the_recorded_merge() {
        let mut db = plan();
        db.features.get_mut("ext").unwrap().acceptance_criteria =
            vec!["three passes on main".to_string()];
        adopt(&mut db, "ext", SHA, true, None).unwrap();

        db.features.get_mut("ext").unwrap().status = FeatureStatus::Wontfix;
        db.reopen_feature("ext").unwrap();
        let f = &db.features["ext"];
        assert_eq!(f.status, FeatureStatus::MergedPendingCriteria);
        assert_eq!(f.pending_merge.as_deref(), Some(SHA));

        let f = db.features.get_mut("ext").unwrap();
        f.status = FeatureStatus::Wontfix;
        f.complete_checklist_item("legacy-acceptance-criteria", "legacy-1", "me", 77, None)
            .unwrap();
        db.reopen_feature("ext").unwrap();
        let f = &db.features["ext"];
        assert_eq!(f.status, FeatureStatus::Merged);
        assert_eq!(f.merge_commit.as_deref(), Some(SHA));
        assert_eq!(f.archived_at, Some(77));
    }

    #[test]
    fn adopting_a_sha_on_trunk_derives_merged_and_stores_the_evidence() {
        let mut db = plan();
        assert!(!feature_deps_closed(&db.features, "dependent"));
        let r = adopt(&mut db, "ext", SHA, true, Some(1));
        assert_eq!(r, Ok(Adopted::Recorded));
        let f = &db.features["ext"];
        assert_eq!(f.status, FeatureStatus::Merged);
        assert_eq!(f.merge_commit.as_deref(), Some(SHA));
        let out = evidence_line(f).unwrap();
        assert!(f.ci_output.is_none() && f.ci_head_sha.is_none());
        assert!(out.starts_with("adopted: external CI exit 1"), "{out}");
        assert!(feature_deps_closed(&db.features, "dependent"));
        // Idempotent for the same sha.
        let before = snapshot(&db);
        assert_eq!(
            adopt(&mut db, "ext", SHA, true, Some(1)),
            Ok(Adopted::Unchanged)
        );
        assert_eq!(before, snapshot(&db));
    }

    #[test]
    fn unreachable_unknown_wontfix_and_done_refuse_leaving_the_plan_unchanged() {
        let mut db = plan();
        let before = snapshot(&db);
        assert_eq!(
            adopt(&mut db, "ext", SHA, false, None),
            Err(AdoptRefusal::NotOnTrunk)
        );
        assert_eq!(
            adopt(&mut db, "ghost", SHA, true, None),
            Err(AdoptRefusal::UnknownFeature)
        );
        assert_eq!(
            adopt(&mut db, "dropped", SHA, true, None),
            Err(AdoptRefusal::Wontfix)
        );
        assert_eq!(before, snapshot(&db));

        adopt(&mut db, "ext", SHA, true, None).unwrap();
        let before = snapshot(&db);
        let other = "0000000000000000000000000000000000000000";
        assert_eq!(
            adopt(&mut db, "ext", other, true, None),
            Err(AdoptRefusal::AlreadyDone {
                merge_commit: Some(SHA.to_string())
            })
        );
        assert_eq!(before, snapshot(&db));
    }

    const TIP: &str = "7e57a7e57a7e57a7e57a7e57a7e57a7e57a7e57a";
    const OLD: &str = "fa3eed1fa3eed1fa3eed1fa3eed1fa3eed1fa3ee";

    fn branch(sha_contains_tip: bool) -> BranchTip {
        BranchTip {
            branch: "ext".to_string(),
            tip: TIP.to_string(),
            sha_contains_tip,
        }
    }

    #[test]
    fn a_branch_tip_not_contained_in_the_sha_is_refused_and_named() {
        let mut db = plan();
        let before = snapshot(&db);
        let b = branch(false);
        let adoption = Adoption {
            sha: SHA,
            on_trunk: true,
            branch: Some(&b),
            ci_exit: None,
            replaces: None,
        };
        let r = adopt_merged(&mut db, "ext", &adoption, 0);
        assert_eq!(
            r,
            Err(AdoptRefusal::BranchNotContained {
                branch: "ext".to_string(),
                tip: TIP.to_string(),
                sha: SHA.to_string(),
            })
        );
        assert_eq!(r.unwrap_err().reason(), "branch-not-contained");
        assert_eq!(before, snapshot(&db));
    }

    #[test]
    fn a_branch_tip_contained_in_the_sha_adopts_as_before() {
        let mut db = plan();
        let b = branch(true);
        let adoption = Adoption {
            sha: SHA,
            on_trunk: true,
            branch: Some(&b),
            ci_exit: None,
            replaces: None,
        };
        assert_eq!(
            adopt_merged(&mut db, "ext", &adoption, 0),
            Ok(Adopted::Recorded)
        );
        assert_eq!(db.features["ext"].status, FeatureStatus::Merged);
    }

    #[test]
    fn a_replacement_records_the_sha_it_swapped_out() {
        let mut db = plan();
        adopt(&mut db, "ext", OLD, true, None).unwrap();
        // Without a replacement the wrong adoption still blocks, as before.
        let b = branch(true);
        let plain = Adoption {
            sha: SHA,
            on_trunk: true,
            branch: Some(&b),
            ci_exit: None,
            replaces: None,
        };
        assert!(matches!(
            adopt_merged(&mut db, "ext", &plain, 0),
            Err(AdoptRefusal::AlreadyDone { .. })
        ));
        let replacing = Adoption {
            replaces: Some(OLD),
            ..plain
        };
        assert_eq!(
            adopt_merged(&mut db, "ext", &replacing, 0),
            Ok(Adopted::Recorded)
        );
        let f = &db.features["ext"];
        assert_eq!(f.merge_commit.as_deref(), Some(SHA));
        assert_eq!(f.status, FeatureStatus::Merged);
        assert_eq!(f.superseded_merge_commits, vec![OLD.to_string()]);
    }

    #[test]
    fn a_replacement_naming_a_sha_that_is_not_recorded_is_refused() {
        let mut db = plan();
        adopt(&mut db, "ext", OLD, true, None).unwrap();
        let before = snapshot(&db);
        let other = "0000000000000000000000000000000000000000";
        let adoption = Adoption {
            sha: SHA,
            on_trunk: true,
            branch: None,
            ci_exit: None,
            replaces: Some(other),
        };
        assert_eq!(
            adopt_merged(&mut db, "ext", &adoption, 0),
            Err(AdoptRefusal::ReplaceMismatch {
                replaces: other.to_string(),
                recorded: Some(OLD.to_string()),
            })
        );
        assert_eq!(before, snapshot(&db));
    }
}
