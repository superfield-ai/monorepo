//! `gate-hash-from-trunk-config`: the CI workflow hash `merge-feature` checks
//! a caller's hash against, read from the `.forgectl.yaml` at trunk rather
//! than from the request.

use std::path::Path;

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
    let listed = crate::merge::git(repo, &["ls-tree", trunk_sha, "--", ".forgectl.yaml"], None)?;
    if listed.is_empty() {
        let hash = forge_core::config::ci_cost_workflow_hash_of(None)?;
        return Ok((hash, format!("trunk {trunk_sha} has no .forgectl.yaml")));
    }
    let text = crate::merge::git(
        repo,
        &["show", &format!("{trunk_sha}:.forgectl.yaml")],
        None,
    )?;
    let hash = forge_core::config::ci_cost_workflow_hash_of(Some(&text))?;
    Ok((hash, format!(".forgectl.yaml at trunk {trunk_sha}")))
}
