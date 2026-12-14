//! `force-close`: close a feature without a gated merge
//! (`forgectl-force-close-unattested`, owner decision of 12 December 2026).
//!
//! It is plan cleanup and nothing else. It runs no CI and reads no CI result,
//! checks no criterion, review note or compliance note, and changes no CI
//! field. What it leaves is a [`ForceClose`] fact on the feature, which every
//! reader shows as unattested, so a force-closed feature is never counted as a
//! gated merge.
//!
//! `--merged` keeps one factual check, shared with `adopt-merged`: the commit
//! is on trunk and contains the feature's local branch tip when there is one.
//! Both are git questions the caller answers ([`Landed`]), so this module
//! stays free of git and every refusal is testable on its own. The commit is
//! recorded as `merge_commit` and [`crate::recompute_status`] reads Merged
//! back from it. Open checklist items stay open and do not hold the feature
//! at `MergedPendingCriteria`: the force-close fact is why they do not.
//!
//! `--wontfix` sets Wontfix. `reopen` takes such a feature back and stamps the
//! fact `reopened_at`, keeping it in the record's history.

use crate::{recompute_status, release_claim, Database, FeatureStatus, ForceClose, ForceCloseKind};

/// A feature's local branch, as the caller resolved it. `sha_contains_tip`
/// is the caller's answer to `git merge-base --is-ancestor <tip> <sha>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchTip {
    pub branch: String,
    pub tip: String,
    pub sha_contains_tip: bool,
}

/// Why a commit does not count as the feature's work on trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotLanded {
    NotOnTrunk,
    BranchNotContained {
        branch: String,
        tip: String,
        sha: String,
    },
}

/// The one check `adopt-merged` and `force-close --merged` share: `sha` is
/// reachable from trunk, and it contains the feature's local branch tip when
/// one exists. A sha on trunk that does not contain the tip is a failed
/// merge, not a merged feature.
pub fn check_landed(
    sha: &str,
    on_trunk: bool,
    branch: Option<&BranchTip>,
) -> Result<(), NotLanded> {
    if !on_trunk {
        return Err(NotLanded::NotOnTrunk);
    }
    if let Some(b) = branch.filter(|b| !b.sha_contains_tip) {
        return Err(NotLanded::BranchNotContained {
            branch: b.branch.clone(),
            tip: b.tip.clone(),
            sha: sha.to_string(),
        });
    }
    Ok(())
}

/// The commit a `--merged` close records, and what the caller found about it.
#[derive(Debug, Clone, Copy)]
pub struct Landed<'a> {
    pub sha: &'a str,
    pub on_trunk: bool,
    pub branch: Option<&'a BranchTip>,
}

/// One force-close request. `landed` is required for `--merged` and ignored
/// for `--wontfix`.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub kind: ForceCloseKind,
    pub by: &'a str,
    pub reason: &'a str,
    pub landed: Option<Landed<'a>>,
}

/// Why a force-close was refused. Every variant leaves the plan untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    UnknownFeature,
    BlankReason,
    AlreadyDone { status: FeatureStatus },
    NoCommit,
    NotLanded(NotLanded),
}

impl Refusal {
    /// The named reason, the first word of every refusal message.
    pub fn reason(&self) -> &'static str {
        match self {
            Refusal::UnknownFeature => "unknown-feature",
            Refusal::BlankReason => "blank-reason",
            Refusal::AlreadyDone { .. } => "already-done",
            Refusal::NoCommit => "no-commit",
            Refusal::NotLanded(NotLanded::NotOnTrunk) => "not-on-trunk",
            Refusal::NotLanded(NotLanded::BranchNotContained { .. }) => "branch-not-contained",
        }
    }
}

/// Every refusal [`force_close`] would give, without changing anything, so
/// the caller can refuse before it asks flowd. `Ok` carries the commit a
/// `--merged` close records.
pub fn check(db: &Database, id: &str, req: &Request) -> Result<Option<String>, Refusal> {
    if req.reason.trim().is_empty() {
        return Err(Refusal::BlankReason);
    }
    let f = db.features.get(id).ok_or(Refusal::UnknownFeature)?;
    if f.status.is_done() {
        return Err(Refusal::AlreadyDone { status: f.status });
    }
    match req.kind {
        ForceCloseKind::Wontfix => Ok(None),
        ForceCloseKind::Merged => {
            let landed = req.landed.ok_or(Refusal::NoCommit)?;
            check_landed(landed.sha, landed.on_trunk, landed.branch).map_err(Refusal::NotLanded)?;
            Ok(Some(landed.sha.to_string()))
        }
    }
}

/// Force-close `id`. On success the feature reads Merged or Wontfix, carries
/// one more [`ForceClose`], holds no claim and has left the speculative queue.
pub fn force_close(db: &mut Database, id: &str, req: &Request, now: u64) -> Result<(), Refusal> {
    let commit = check(db, id, req)?;
    let f = db.features.get_mut(id).expect("checked above");
    match &commit {
        Some(sha) => {
            // A merge recorded while criteria were open is replaced, never
            // completed by the checklist: the close is why the open items no
            // longer hold the feature.
            if let Some(old) = f.pending_merge.take().filter(|old| old != sha) {
                if !f.superseded_merge_commits.contains(&old) {
                    f.superseded_merge_commits.push(old);
                }
            }
            f.merge_commit = Some(sha.clone());
        }
        None => f.status = FeatureStatus::Wontfix,
    }
    f.force_closes.push(ForceClose {
        kind: req.kind,
        by: req.by.to_string(),
        at: now,
        reason: req.reason.trim().to_string(),
        commit,
        reopened_at: None,
    });
    release_claim(f);
    recompute_status(f, now);
    db.queue_remove(id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{feature_deps_closed, Feature};

    const SHA: &str = "c28b560c28b560c28b560c28b560c28b560c28b5";

    fn feature(id: &str) -> Feature {
        let mut f = Feature::archived_stub(id, 0);
        f.archived_at = None;
        f.status = FeatureStatus::InProgress;
        f
    }

    fn plan() -> Database {
        let mut db = Database::new();
        let mut x = feature("x");
        x.acceptance_criteria = vec!["it works".to_string()];
        x.claimed_by = Some("someone".to_string());
        x.claimed_at = Some(1);
        db.add_feature(x);
        let mut y = feature("y");
        y.status = FeatureStatus::Proposed;
        y.dependencies = vec!["x".to_string()];
        db.add_feature(y);
        db
    }

    fn snapshot(db: &Database) -> String {
        let sorted: std::collections::BTreeMap<_, _> = db.features.iter().collect();
        serde_json::to_string(&sorted).unwrap()
    }

    fn merged<'a>(landed: Option<Landed<'a>>) -> Request<'a> {
        Request {
            kind: ForceCloseKind::Merged,
            by: "owner",
            reason: "plan cleanup",
            landed,
        }
    }

    #[test]
    fn merged_with_open_criteria_reads_merged_and_keeps_the_criteria_open() {
        let mut db = plan();
        let landed = Landed {
            sha: SHA,
            on_trunk: true,
            branch: None,
        };
        force_close(&mut db, "x", &merged(Some(landed)), 50).unwrap();
        let f = &db.features["x"];
        assert_eq!(f.status, FeatureStatus::Merged);
        assert_eq!(f.merge_commit.as_deref(), Some(SHA));
        assert!(f.pending_merge.is_none());
        assert_eq!(f.open_checklist_items().len(), 1);
        assert!(f.claimed_by.is_none());
        assert!(!f.ci_checks_green && f.ci_head_sha.is_none());
        assert_eq!(f.completion_outcome(), "force-merged");
        let line = f.unattested_line().unwrap();
        assert!(
            line.starts_with("UNATTESTED: force-closed (force-merged) by owner at "),
            "{line}"
        );
        assert!(line.ends_with(": plan cleanup"), "{line}");
        assert!(feature_deps_closed(&db.features, "y"));
    }

    #[test]
    fn wontfix_closes_and_a_reopen_keeps_the_fact_as_history() {
        let mut db = plan();
        let req = Request {
            kind: ForceCloseKind::Wontfix,
            by: "owner",
            reason: "r",
            landed: None,
        };
        force_close(&mut db, "x", &req, 50).unwrap();
        assert_eq!(db.features["x"].status, FeatureStatus::Wontfix);
        assert_eq!(db.features["x"].completion_outcome(), "force-wontfix");
        assert!(feature_deps_closed(&db.features, "y"));

        db.reopen_feature("x").unwrap();
        let f = &db.features["x"];
        assert_eq!(f.force_closes.len(), 1);
        assert!(f.force_closes[0].reopened_at.is_some());
        assert!(f.active_force_close().is_none());
        assert!(!feature_deps_closed(&db.features, "y"));
    }

    #[test]
    fn a_commit_off_trunk_or_missing_the_tip_is_refused_and_changes_nothing() {
        let mut db = plan();
        let before = snapshot(&db);
        let off = Landed {
            sha: SHA,
            on_trunk: false,
            branch: None,
        };
        assert_eq!(
            force_close(&mut db, "x", &merged(Some(off)), 50),
            Err(Refusal::NotLanded(NotLanded::NotOnTrunk))
        );
        let tip = BranchTip {
            branch: "feature/x".to_string(),
            tip: "7e57".to_string(),
            sha_contains_tip: false,
        };
        let uncontained = Landed {
            sha: SHA,
            on_trunk: true,
            branch: Some(&tip),
        };
        let r = force_close(&mut db, "x", &merged(Some(uncontained)), 50);
        assert_eq!(r.unwrap_err().reason(), "branch-not-contained");
        assert_eq!(
            force_close(&mut db, "x", &merged(None), 50),
            Err(Refusal::NoCommit)
        );
        assert_eq!(before, snapshot(&db));
    }

    #[test]
    fn blank_reason_unknown_and_done_features_are_refused() {
        let mut db = plan();
        let before = snapshot(&db);
        let blank = Request {
            kind: ForceCloseKind::Wontfix,
            by: "owner",
            reason: "  ",
            landed: None,
        };
        assert_eq!(
            force_close(&mut db, "x", &blank, 1),
            Err(Refusal::BlankReason)
        );
        let req = Request {
            reason: "r",
            ..blank
        };
        assert_eq!(
            force_close(&mut db, "ghost", &req, 1),
            Err(Refusal::UnknownFeature)
        );
        assert_eq!(before, snapshot(&db));
        force_close(&mut db, "x", &req, 1).unwrap();
        assert!(matches!(
            force_close(&mut db, "x", &req, 2),
            Err(Refusal::AlreadyDone { .. })
        ));
    }
}
