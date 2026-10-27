//! The verdict-covers-trunk gate (`merge-feature-checks-merged-tree`): a green
//! CI verdict counts for a merge only when the commit it tested contains the
//! trunk tip the merge will land on. Trunk can move after the run, and a
//! verdict for an older trunk does not describe the tree that would land.
//!
//! Git is read here, not in `forge_core`, which spawns no processes.

use forge_core::Database;

/// The trunk commits a green verdict does not contain.
#[derive(Debug, PartialEq, Eq)]
pub struct TrunkGap {
    pub trunk: String,
    pub verdict: String,
    /// `<short sha> <subject>` for each trunk commit the verdict lacks, newest first.
    pub missing: Vec<String>,
}

impl TrunkGap {
    /// The refusal: names each missing trunk commit and the command that
    /// rebases the branch and reruns CI.
    pub fn refusal(&self, feature_id: &str, branch: &str) -> String {
        let short: String = self.verdict.chars().take(12).collect();
        let lines: String = self.missing.iter().map(|c| format!("\n  {c}")).collect();
        format!(
            "{feature_id}: the green CI verdict for {short} does not contain trunk {trunk}. \
             Trunk commits it lacks:{lines}\n\
             Rebase {branch} onto {trunk} (`git rebase {trunk}` in its worktree), then run \
             `forgectl sync-all {feature_id}` to rerun CI and retry merge-feature.",
            trunk = self.trunk,
        )
    }
}

/// The blocker name `check-merge-ready` prints for this condition.
pub const VERDICT_BEHIND_TRUNK: &str = "verdict-behind-trunk";

/// `Some(VERDICT_BEHIND_TRUNK)` when the green verdict does not count for the
/// current trunk tip: a gap, or a verdict git cannot compare with trunk.
pub fn verdict_blocker(db: &Database, feature_id: &str) -> Option<&'static str> {
    (!matches!(trunk_gap(db, feature_id), Ok(None))).then_some(VERDICT_BEHIND_TRUNK)
}

/// `Ok(None)` when the feature's green verdict contains the current trunk tip
/// or there is no green verdict to judge. `Err` when git cannot read the
/// verdict or trunk, which a caller must treat as not verified.
pub fn trunk_gap(db: &Database, feature_id: &str) -> Result<Option<TrunkGap>, String> {
    let Some(f) = db.features.get(feature_id) else {
        return Ok(None);
    };
    if !f.ci_checks_green {
        return Ok(None);
    }
    let Some(mut verdict) = f.ci_head_sha.clone() else {
        return Ok(None);
    };
    if let Some(entry) = db.queue_entry(feature_id) {
        if let Some(ref spec) = entry.speculative_commit {
            verdict = spec.clone();
        }
    }
    let trunk = db.effective_default_branch().to_string();
    let dir = db.config().project_root.as_ref().and_then(|p| p.to_str());
    // `verdict..trunk` lists the trunk commits the verdict does not reach. It
    // is empty exactly when the verdict contains the trunk tip, and it fails
    // outright when git does not hold the verdict commit.
    let out = forge_git::run_in(
        "git",
        &["log", "--format=%h %s", &format!("{verdict}..{trunk}")],
        dir,
    );
    if !out.exit_ok {
        return Err(format!(
            "git could not compare verdict {verdict} with trunk {trunk}: {}",
            out.stderr.trim()
        ));
    }
    let missing: Vec<String> = out
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    Ok(Some(TrunkGap {
        trunk,
        verdict,
        missing,
    }))
}
