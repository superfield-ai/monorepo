//! Path-scoped CI (`path-scoped-ci`): reading the pinned manifest, the diff,
//! and the recorded selection, around the pure rules in
//! `forge_core::ci_queue`.
//!
//! The manifest is "pinned" in the sense that matters here: the per-group
//! commands come from `.forgectl.yaml` at the trunk ref, never from the
//! candidate branch, and group paths and dependencies come from the plan.
//! A candidate that edits its own copy of either cannot change what is
//! selected for it.

use forge_core::ci_queue::{
    group_scopes, select_ci_commands, verify_ci_selection, CiGroupCommand, CiSelection, GroupScope,
};
use forge_core::Database;

/// The `ci.groups` entries of `.forgectl.yaml` as committed on `trunk`.
/// Falls back to the project file on disk when trunk does not hold one (a
/// fresh repository that has not committed it yet).
pub(crate) fn pinned_group_commands(db: &Database, trunk: &str) -> Vec<CiGroupCommand> {
    let root = db.config().project_root.clone();
    let dir = root.as_ref().and_then(|p| p.to_str());
    let shown = forge_git::run_in("git", &["show", &format!("{trunk}:.forgectl.yaml")], dir);
    if shown.exit_ok {
        if let Ok(project) = forge_core::config::ProjectConfig::parse(&shown.stdout) {
            return project.ci.groups;
        }
    }
    root.and_then(|r| forge_core::config::ProjectConfig::load(&r).ok().flatten())
        .map(|p| p.ci.groups)
        .unwrap_or_default()
}

/// The `ci.profiles` entries of `.forgectl.yaml` as committed on `trunk`,
/// with the same fallback as [`pinned_group_commands`] and for the same
/// reason: a candidate must not lighten its own gate (`ci-docs-only-profile`).
pub(crate) fn pinned_profiles(
    db: &Database,
    trunk: &str,
) -> Vec<forge_core::ci_profile::CiProfile> {
    let root = db.config().project_root.clone();
    let dir = root.as_ref().and_then(|p| p.to_str());
    let shown = forge_git::run_in("git", &["show", &format!("{trunk}:.forgectl.yaml")], dir);
    if shown.exit_ok {
        if let Ok(project) = forge_core::config::ProjectConfig::parse(&shown.stdout) {
            return project.ci.profiles;
        }
    }
    root.and_then(|r| forge_core::config::ProjectConfig::load(&r).ok().flatten())
        .map(|p| p.ci.profiles)
        .unwrap_or_default()
}

/// The CI profile recorded for `feature_id`'s current branch head, read from
/// the result record the last run wrote: `Some(name)` for a light profile,
/// `None` when the full command ran or no result is recorded.
pub fn recorded_ci_profile(db: &Database, feature_id: &str) -> Option<String> {
    recorded_ci_result(db, feature_id)?.profile
}

/// The backend and job uid/gid recorded for `feature_id`'s current branch
/// head (`flowd-ci-sandbox-without-docker`), as `show-feature` prints it:
/// `sandbox=docker uid=1003 gid=1003`, or `sandbox=unrecorded` when no
/// result names one.
pub fn recorded_ci_sandbox_label(db: &Database, feature_id: &str) -> String {
    match recorded_ci_result(db, feature_id).and_then(|r| r.sandbox) {
        Some(s) => format!("sandbox={} uid={} gid={}", s.backend, s.uid, s.gid),
        None => "sandbox=unrecorded".to_string(),
    }
}

fn recorded_ci_result(
    db: &Database,
    feature_id: &str,
) -> Option<forge_core::plan::results::StepResultFile> {
    let f = db.features.get(feature_id)?;
    let sha = f.branch_sha.clone()?;
    let store = db.config().store_path.clone()?;
    let key = forge_core::plan::results::ResultKey {
        sha,
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
    };
    forge_core::plan::results::read_step_result(&store, &key, "ci")
}

/// Files the branch changes relative to trunk (`trunk...sha`, the merge-base
/// diff), run in `dir` when given.
pub(crate) fn changed_paths(
    dir: Option<&str>,
    trunk: &str,
    sha: &str,
) -> Result<Vec<String>, String> {
    let out = forge_git::run_in(
        "git",
        &["diff", "--name-only", &format!("{trunk}...{sha}")],
        dir,
    );
    if !out.exit_ok {
        return Err(format!(
            "git diff {trunk}...{sha} failed: {}",
            out.stderr.trim()
        ));
    }
    Ok(out
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

pub(crate) fn pinned_scopes(db: &Database, commands: &[CiGroupCommand]) -> Vec<GroupScope> {
    group_scopes(db.groups.values(), commands)
}

/// What the pinned manifest selects for this diff.
pub fn expected_selection(
    db: &Database,
    commands: &[CiGroupCommand],
    default_command: &str,
    changed: &[String],
) -> Vec<CiSelection> {
    select_ci_commands(&pinned_scopes(db, commands), default_command, changed)
}

/// One line per selected command, for the run's message and log.
pub(crate) fn describe(selection: &[CiSelection]) -> String {
    selection
        .iter()
        .map(|s| format!("{} ({})", s.command, s.reason))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The gate: when the pinned manifest has per-group commands, the feature's
/// recorded CI result must carry a selection that equals what the pinned
/// manifest selects for the branch's diff. `Ok` when scoping is not in use.
pub fn verify_recorded_selection(db: &Database, feature_id: &str) -> Result<(), String> {
    let Some(f) = db.features.get(feature_id) else {
        return Ok(());
    };
    let trunk = db.effective_default_branch().to_string();
    let commands = pinned_group_commands(db, &trunk);
    if commands.is_empty() {
        return Ok(());
    }
    let (Some(sha), Some(store)) = (f.branch_sha.clone(), db.config().store_path.clone()) else {
        return Ok(());
    };
    let key = forge_core::plan::results::ResultKey {
        sha: sha.clone(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
    };
    let Some(record) = forge_core::plan::results::read_step_result(&store, &key, "ci") else {
        return Err("no recorded CI result to check the selection of".to_string());
    };
    let dir = forge_git::git_worktree_for_branch(&f.branch_name).or_else(|| {
        db.config()
            .project_root
            .as_ref()
            .and_then(|p| p.to_str().map(String::from))
    });
    let changed = changed_paths(dir.as_deref(), &trunk, &sha)?;
    let default = db.effective_ci_command().to_string();
    verify_ci_selection(
        &pinned_scopes(db, &commands),
        &default,
        &changed,
        &record.selection,
    )
}
