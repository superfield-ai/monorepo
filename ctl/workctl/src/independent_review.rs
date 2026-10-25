//! The independent reviewer's side of the loop in workctl
//! (`workctl-independent-reviewer-readonly-verdict`).
//!
//! A flow that declares `worktree: read-only` is a review: its prompt steps run
//! in a sandbox whose worktree mount is read-only, under a vendor of their own,
//! in a session that never saw the author's transcript. This module finds those
//! flows, keeps what such a step replied beside the sha it was given, and hands
//! the reply to `forgectl set-review --verdict-file`, whose merge gate decides
//! what it means. Nothing here decides pass or fail: the reply is stored as it
//! came, so a reply that cannot be read is reported as unknown, never pass.
//!
//! The record is kept in a sidecar beside the plan store,
//! `<store>.independent-reviews/<root-exec>.json`, one file per `workctl work`
//! round. It is workctl's own and written by the host after the container is
//! gone, so nothing in a sandbox can write it.

use forge_core::Database;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// What one read-only review step left behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRecord {
    /// The execution of the flow `workctl work` started: the key.
    pub root_exec: String,
    /// The read-only flow and step that replied.
    pub flow: String,
    pub step: String,
    /// The head the reviewer's read-only checkout was at.
    pub sha: String,
    /// The reviewer's reply: the JSON object when the reply held one, else the
    /// reply verbatim so the merge gate can call it malformed.
    pub verdict: String,
    /// Write attempts the sandbox audit found. Empty is a clean review.
    #[serde(default)]
    pub write_attempts: Vec<String>,
    pub recorded_at: u64,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `<store>.independent-reviews`, beside the plan store like the other sidecars.
pub fn root(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".independent-reviews");
    PathBuf::from(name)
}

fn record_path(db_path: &Path, root_exec: &str) -> PathBuf {
    let safe: String = root_exec
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    root(db_path).join(format!("{safe}.json"))
}

/// Whether the registered flow declares `worktree: read-only`.
///
/// Read from the flow's registered source, which the plan store holds and no
/// sandbox can reach. A flow with no source, or one that does not parse, is not
/// a read-only flow: it could not have been registered by the parser that
/// reads `worktree:`.
pub fn flow_is_read_only(db: &Database, flow_id: &str) -> bool {
    let Some(flow) = db.flow_get(flow_id) else {
        return false;
    };
    if flow.raw_yaml.trim().is_empty() {
        return false;
    }
    forge_flow::parse_flow_yaml_named(&flow.raw_yaml, flow_id)
        .map(|parsed| parsed.worktree == forge_flow::WorktreeAccess::ReadOnly)
        .unwrap_or(false)
}

/// The `@skill:<id>` flows a flow's prompts name.
fn skill_ids(text: &str) -> Vec<String> {
    const PREFIX: &str = "@skill:";
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(PREFIX) {
        let after = &rest[pos + PREFIX.len()..];
        let end = after
            .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        if end > 0 {
            ids.push(after[..end].to_string());
        }
        rest = &after[end..];
    }
    ids
}

/// Every read-only flow a run of `root_flow` can reach: the flow itself, and
/// each flow its prompts nest with `@skill:`, however deep. In first-seen order.
pub fn read_only_flows(db: &Database, root_flow: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut queue = vec![root_flow.to_string()];
    while let Some(id) = queue.pop() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        if let Some(flow) = db.flow_get(&id) {
            for step in &flow.steps {
                queue.extend(skill_ids(&step.prompt));
            }
        }
    }
    seen.retain(|id| flow_is_read_only(db, id));
    seen
}

/// The sandboxes of a run, as one read-only flow's steps see them: each
/// vendor's *read-only* wrapper under the vendor's own name. A vendor with no
/// read-only wrapper is absent, so the step is refused by name, never run under
/// the author's writable one.
pub fn read_only_view(
    sandboxes: Option<&crate::vendor_policy::VendorSandboxes>,
) -> crate::vendor_policy::VendorSandboxes {
    let mut view = crate::vendor_policy::VendorSandboxes::new();
    for (key, argv) in sandboxes.into_iter().flatten() {
        if let Some(vendor) = key.strip_suffix(crate::vendor_policy::READ_ONLY_SANDBOX_SUFFIX) {
            view.insert(vendor.to_string(), argv.clone());
        }
    }
    view
}

/// The head of the worktree a review is about to be given.
pub fn head_of(cwd: &Path) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("cannot run git in {}: {e}", cwd.display()))?;
    if !out.status.success() {
        return Err(format!(
            "cannot read HEAD in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What to store of a reply: the JSON object it held, else the reply itself.
fn verdict_text(reply: &str) -> String {
    match forge_flow::json_reply::parse_json_reply(reply) {
        Ok(parsed) => serde_json::to_string(&parsed.value).unwrap_or_else(|_| reply.to_string()),
        Err(_) => reply.to_string(),
    }
}

/// Keep one review step's reply beside the sha it was given. The newest record
/// of a round replaces the older one, because only the last review of a round
/// can describe the head the round ends on.
#[allow(clippy::too_many_arguments)]
pub fn record(
    db_path: &Path,
    root_exec: &str,
    flow: &str,
    step: &str,
    sha: &str,
    reply: &str,
    write_attempts: Vec<String>,
) -> Result<ReviewRecord, String> {
    let record = ReviewRecord {
        root_exec: root_exec.to_string(),
        flow: flow.to_string(),
        step: step.to_string(),
        sha: sha.to_string(),
        verdict: verdict_text(reply),
        write_attempts,
        recorded_at: now_secs(),
    };
    let path = record_path(db_path, root_exec);
    let dir = path.parent().ok_or("the review record has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let body = serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, body).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("could not publish {}: {e}", path.display()))?;
    Ok(record)
}

/// The record a round left, if its flow ran a read-only review.
pub fn load(db_path: &Path, root_exec: &str) -> Option<ReviewRecord> {
    let text = std::fs::read_to_string(record_path(db_path, root_exec)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The ledger verdict word for a stored reply: what `set-review` is told.
/// Unknown is `none`, which the ledger reads as "nobody has reviewed".
pub fn ledger_verdict(verdict: &str) -> &'static str {
    match forge_core::independent_review::judge(verdict) {
        forge_core::independent_review::Judgement::Pass => "pass",
        forge_core::independent_review::Judgement::Fail(_) => "fail",
        forge_core::independent_review::Judgement::Malformed(_) => "none",
    }
}

/// Hand the round's review to the forge: `forgectl set-review <id> <verdict>
/// --verdict-file <file> --sha <sha>`. `Ok(None)` when the round ran no
/// read-only review. A forge that refuses is an error, and the record stays in
/// its sidecar either way.
pub fn publish(
    db_path: &Path,
    forge: &str,
    feature_id: &str,
    root_exec: &str,
) -> Result<Option<ReviewRecord>, String> {
    let Some(record) = load(db_path, root_exec) else {
        return Ok(None);
    };
    let file = record_path(db_path, root_exec).with_extension("verdict.json");
    std::fs::write(&file, &record.verdict)
        .map_err(|e| format!("could not write {}: {e}", file.display()))?;
    let out = std::process::Command::new(forge)
        .args([
            "set-review",
            feature_id,
            ledger_verdict(&record.verdict),
            "--verdict-file",
        ])
        .arg(&file)
        .args(["--sha", &record.sha, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {forge}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{forge} set-review refused the independent review of {feature_id}: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    include!("tests/independent_review.rs");
}
