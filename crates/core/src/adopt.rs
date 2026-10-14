//! `adopt-merged`: record a feature whose work merged outside forgectl.
//!
//! A feature merged through a GitHub PR, or whose edits landed in another
//! repository, has no local branch for `merge-feature` to merge, so it had no
//! path to done. Adoption is that path, and it keeps status derived: it
//! records the trunk commit as the feature's `merge_commit` — the same fact
//! `merge-feature` records — and lets [`crate::recompute_status`] read
//! `Merged` back from it. It never assigns a status itself.
//!
//! Whether the commit is on trunk is a git question the caller answers
//! (`git merge-base --is-ancestor <sha> <trunk>`) and passes in, so this
//! module stays free of git and every refusal is testable on its own.

use crate::{recompute_status, release_claim, Database, FeatureStatus};

/// The prefix of the advisory CI line adoption leaves in `ci_output`.
pub const ADOPTED_CI_PREFIX: &str = "adopted: external CI exit ";

/// Why an adoption was refused. Every variant leaves the plan untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptRefusal {
    UnknownFeature,
    Wontfix,
    AlreadyDone { merge_commit: Option<String> },
    NotOnTrunk,
}

impl AdoptRefusal {
    /// The named reason, the first word of every refusal message.
    pub fn reason(&self) -> &'static str {
        match self {
            AdoptRefusal::UnknownFeature => "unknown-feature",
            AdoptRefusal::Wontfix => "wontfix",
            AdoptRefusal::AlreadyDone { .. } => "already-done",
            AdoptRefusal::NotOnTrunk => "not-on-trunk",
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

/// Adopt `sha` as the merge commit of `id`. `on_trunk` is the caller's
/// answer to `git merge-base --is-ancestor <sha> <trunk>`. A nonzero
/// `ci_exit` is advisory evidence only and never blocks a sha on trunk.
pub fn adopt_merged(
    db: &mut Database,
    id: &str,
    sha: &str,
    on_trunk: bool,
    ci_exit: Option<i32>,
    now: u64,
) -> Result<Adopted, AdoptRefusal> {
    let f = db.features.get(id).ok_or(AdoptRefusal::UnknownFeature)?;
    if f.status == FeatureStatus::Wontfix {
        return Err(AdoptRefusal::Wontfix);
    }
    if f.merge_commit.as_deref() == Some(sha) && f.status == FeatureStatus::Merged {
        return Ok(Adopted::Unchanged);
    }
    if f.status.is_done() {
        return Err(AdoptRefusal::AlreadyDone {
            merge_commit: f.merge_commit.clone(),
        });
    }
    if !on_trunk {
        return Err(AdoptRefusal::NotOnTrunk);
    }
    let f = db.features.get_mut(id).expect("checked above");
    f.merge_commit = Some(sha.to_string());
    if let Some(code) = ci_exit {
        f.ci_head_sha = Some(sha.to_string());
        f.ci_output = Some(format!("{ADOPTED_CI_PREFIX}{code} (advisory) at {sha}"));
    }
    release_claim(f);
    recompute_status(f, now);
    Ok(Adopted::Recorded)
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

    fn snapshot(db: &Database) -> String {
        let sorted: std::collections::BTreeMap<_, _> = db.features.iter().collect();
        serde_json::to_string(&sorted).unwrap()
    }

    #[test]
    fn adopting_a_sha_on_trunk_derives_merged_and_stores_the_evidence() {
        let mut db = plan();
        assert!(!feature_deps_closed(&db.features, "dependent"));
        let r = adopt_merged(&mut db, "ext", SHA, true, Some(1), 0);
        assert_eq!(r, Ok(Adopted::Recorded));
        let f = &db.features["ext"];
        assert_eq!(f.status, FeatureStatus::Merged);
        assert_eq!(f.merge_commit.as_deref(), Some(SHA));
        assert_eq!(f.ci_head_sha.as_deref(), Some(SHA));
        let out = f.ci_output.as_deref().unwrap();
        assert!(out.starts_with("adopted: external CI exit 1"), "{out}");
        assert!(feature_deps_closed(&db.features, "dependent"));
        // Idempotent for the same sha.
        let before = snapshot(&db);
        assert_eq!(
            adopt_merged(&mut db, "ext", SHA, true, Some(1), 0),
            Ok(Adopted::Unchanged)
        );
        assert_eq!(before, snapshot(&db));
    }

    #[test]
    fn unreachable_unknown_wontfix_and_done_refuse_leaving_the_plan_unchanged() {
        let mut db = plan();
        let before = snapshot(&db);
        assert_eq!(
            adopt_merged(&mut db, "ext", SHA, false, None, 0),
            Err(AdoptRefusal::NotOnTrunk)
        );
        assert_eq!(
            adopt_merged(&mut db, "ghost", SHA, true, None, 0),
            Err(AdoptRefusal::UnknownFeature)
        );
        assert_eq!(
            adopt_merged(&mut db, "dropped", SHA, true, None, 0),
            Err(AdoptRefusal::Wontfix)
        );
        assert_eq!(before, snapshot(&db));

        adopt_merged(&mut db, "ext", SHA, true, None, 0).unwrap();
        let before = snapshot(&db);
        let other = "0000000000000000000000000000000000000000";
        assert_eq!(
            adopt_merged(&mut db, "ext", other, true, None, 0),
            Err(AdoptRefusal::AlreadyDone {
                merge_commit: Some(SHA.to_string())
            })
        );
        assert_eq!(before, snapshot(&db));
    }
}
