//! `gate-hash-from-trunk-config`: the CI workflow hash `merge-feature` checks
//! a caller's hash against, read from the `.forgectl.yaml` at trunk rather
//! than from the request.

use crate::config::PushConfig;
use std::path::Path;
use std::process::Command;

/// Run one read-only git command in the caller's `repo`. The repo belongs to
/// the worker's uid on a protected install, so git's ownership check needs
/// the same named `safe.directory` exception `merge.rs` gives every other
/// read of that repository (`caller_safe_directory`). Without it the ls-tree
/// fails with "dubious ownership" and the gate refuses before any verdict.
/// `push` is the credential a remote read needs, set as `merge.rs` sets it.
fn trunk_git(repo: &Path, args: &[&str], push: Option<&PushConfig>) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(["-c", &crate::merge::caller_safe_directory(repo), "-C"])
        .arg(repo)
        .args(args);
    if let Some(push) = push {
        command.env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new",
                push.key.display()
            ),
        );
    }
    let output = command
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The value `refs/heads/<trunk>` holds on the push `remote` right now, read
/// from the caller's `repo`. Returns `None` when the remote cannot be read,
/// and the caller then leaves the decision to the hash check, which refuses
/// an unreadable trunk too (`gate-hash-from-trunk-config`, criterion 2).
pub(crate) fn live_trunk_oid(repo: &str, push: &PushConfig, trunk: &str) -> Option<String> {
    let dest_ref = if trunk.starts_with("refs/") {
        trunk.to_string()
    } else {
        format!("refs/heads/{trunk}")
    };
    let listed = trunk_git(
        Path::new(repo),
        &["ls-remote", &push.remote, &dest_ref],
        Some(push),
    )
    .ok()?;
    forge_git::parse_ls_remote(&listed, &dest_ref)
}

/// The refusal `merge-feature` gives when trunk moved off `expected_trunk_sha`
/// before the gate ran, or `None` when trunk still holds it or cannot be read.
/// This runs before any hash is computed, so a trunk sha the caller's repo
/// does not hold is never read for config (`gate-hash-from-trunk-config`).
pub(crate) fn moved_trunk_reason(
    repo: &str,
    push: &PushConfig,
    trunk: &str,
    expected_trunk_sha: &str,
    head_sha: &str,
) -> Option<String> {
    let live = live_trunk_oid(repo, push, trunk)?;
    (live != expected_trunk_sha).then(|| {
        format!(
            "trunk on {}/{trunk} moved to {live} since {expected_trunk_sha}, the sha \
             {head_sha} was tested against; candidate rebuild and {} (nothing was pushed)",
            push.remote,
            forge_git::RETEST_REQUIRED_MARKER
        )
    })
}

/// The refusal for a request whose hash is not the one trunk's config computes.
/// It names both hashes, so the caller can see which config each one came from.
pub(crate) fn hash_mismatch_reason(
    requested_hash: &str,
    workflow_hash: &str,
    trunk_source: &str,
    feature_id: &str,
) -> String {
    format!(
        "merge-feature sent workflow hash {requested_hash}, but {trunk_source} computes \
         {workflow_hash}. The branch's CI config differs from trunk's, so a run recorded \
         under {requested_hash} cannot gate this merge. Commit the CI config to trunk and \
         run `forgectl sync-all {feature_id}` from the checkout that will merge."
    )
}

/// The CI workflow hash `merge-feature` must match: the one the
/// `.forgectl.yaml` at `trunk_sha` computes, read from the caller's `repo`
/// (`gate-hash-from-trunk-config`). A hash the request supplies is only an
/// expectation to compare against this. Returns the hash and its source line.
/// Refuses, by reason, when trunk cannot be read, so no hash is ever guessed.
pub(crate) fn trunk_workflow_hash(repo: &str, trunk_sha: &str) -> Result<(String, String), String> {
    if repo.is_empty() {
        return Err("the request names no repo to read trunk's config from".to_string());
    }
    if trunk_sha.is_empty() {
        return Err("the request names no expected_trunk_sha to read config at".to_string());
    }
    let repo = Path::new(repo);
    let listed = trunk_git(repo, &["ls-tree", trunk_sha, "--", ".forgectl.yaml"], None)?;
    if listed.is_empty() {
        let hash = forge_core::config::ci_cost_workflow_hash_of(None)?;
        return Ok((hash, format!("trunk {trunk_sha} has no .forgectl.yaml")));
    }
    let text = trunk_git(
        repo,
        &["show", &format!("{trunk_sha}:.forgectl.yaml")],
        None,
    )?;
    let hash = forge_core::config::ci_cost_workflow_hash_of(Some(&text))?;
    Ok((hash, format!(".forgectl.yaml at trunk {trunk_sha}")))
}
