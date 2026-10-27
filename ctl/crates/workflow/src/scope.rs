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

pub(crate) fn recorded_ci_result(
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

/// The sha whose green verdict a docs-only trunk merge may carry
/// (`ci-green-survives-docs-only-trunk-merge`): the code sha already carried,
/// or else the head of a green, decided run. `None` when there is no green
/// to carry.
pub(crate) fn carry_base(f: &forge_core::Feature) -> Option<String> {
    if let Some(code) = &f.ci_code_sha {
        return Some(code.clone());
    }
    if f.ci_checks_green && !f.ci_interrupted {
        return f.ci_head_sha.clone();
    }
    None
}

/// The profile to run on `head` when the green at `green` still covers its
/// code: every first-parent commit from `head` back to `green` is a clean
/// merge of `trunk`, and every path that differs between the two is a docs
/// path ([`forge_core::ci_profile::carried_green_profile`]). `Err` names why
/// a full run is needed. Runs git in `dir` when given.
pub(crate) fn docs_only_trunk_merge(
    dir: Option<&str>,
    trunk: &str,
    green: &str,
    head: &str,
    profiles: &[forge_core::ci_profile::CiProfile],
) -> Result<forge_core::ci_profile::CiProfile, String> {
    let git = |args: &[&str]| forge_git::run_in("git", args, dir);
    let delta = git(&["diff", "--name-only", green, head]);
    if !delta.exit_ok {
        return Err(format!(
            "git diff {green} {head} failed: {}",
            delta.stderr.trim()
        ));
    }
    let changed: Vec<String> = delta
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    // The path rule first: it is one git call, and it settles most branches.
    forge_core::ci_profile::no_code_profile(&changed, profiles)?;
    let listed = git(&[
        "rev-list",
        "--first-parent",
        "--parents",
        &format!("{green}..{head}"),
    ]);
    if !listed.exit_ok {
        return Err(format!(
            "git rev-list {green}..{head} failed: {}",
            listed.stderr.trim()
        ));
    }
    let mut span = Vec::new();
    for line in listed.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut words = line.split_whitespace().map(str::to_string);
        let sha = words.next().unwrap_or_default();
        let parents: Vec<String> = words.collect();
        let (merges_trunk, clean) = if parents.len() == 2 {
            let on_trunk = git(&["merge-base", "--is-ancestor", &parents[1], trunk]).exit_ok;
            let merged = git(&["merge-tree", "--write-tree", &parents[0], &parents[1]]);
            let tree = git(&["rev-parse", &format!("{sha}^{{tree}}")]);
            let clean = merged.exit_ok
                && tree.exit_ok
                && merged.stdout.lines().next().map(str::trim) == Some(tree.stdout.trim());
            (on_trunk, clean)
        } else {
            (false, false)
        };
        span.push(forge_core::ci_profile::SpanCommit {
            sha,
            parents,
            merges_trunk,
            clean,
        });
    }
    forge_core::ci_profile::carried_green_profile(green, &span, &changed, profiles).cloned()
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

/// Verification for symbol-level selection (`ci-merge-runs-select-by-symbol-graph`).
///
/// In shadow mode, every merge run records the symbol selection beside the
/// package selection. Merges continue to be gated by the package selection
/// until the owner approves a shadow report showing zero misses on failing
/// tests. In enforce mode (when activated), symbol selection gates the merge,
/// falling back to the package-graph set for any unplaced change, macro, build.rs,
/// cfg, include_str!, generic/trait signature change, public API change, or analyzer error.
pub fn verify_recorded_symbol_selection(db: &Database, feature_id: &str) -> Result<(), String> {
    let Some(result) = recorded_ci_result(db, feature_id) else {
        return Ok(());
    };
    let Some(pkg_sel) = result.package_selection.as_ref() else {
        return Ok(());
    };
    let Some(sym_sel) = pkg_sel.symbol_selection.as_ref() else {
        return Ok(());
    };

    if sym_sel.mode == "enforce" {
        if sym_sel.fallback && sym_sel.fallback_reason.is_none() {
            return Err("symbol selection fell back without recording a reason".to_string());
        }
    } else if sym_sel.mode == "shadow" {
        if let Some(diff) = &sym_sel.shadow_diff {
            if !diff.misses.is_empty() {
                return Err(format!(
                    "shadow report shows symbol selection missed failing test(s): {}",
                    diff.misses.join(", ")
                ));
            }
        }
    }

    Ok(())
}
