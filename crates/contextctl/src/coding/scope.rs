//! Resolving the exact workspace: repository, branch, commit, uncommitted
//! changes and dependency versions. Restoring a destroyed workspace.

use super::{hex, unhex};
use crate::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceScope {
    pub repository: String,
    pub branch: String,
    pub commit: String,
    /// The digest of the workspace-state record when there are uncommitted
    /// changes, `None` when the tree is clean.
    pub dirty_digest: Option<String>,
    pub dependencies: BTreeMap<String, String>,
}

impl WorkspaceScope {
    /// The identity of the exact state: the commit plus the dirty record.
    pub fn state_digest(&self) -> String {
        match &self.dirty_digest {
            Some(d) => d.clone(),
            None => sha256_hex(self.commit.as_bytes()),
        }
    }

    /// The workspace reference continuation compares and retains.
    pub fn as_ref(&self) -> crate::continuation::WorkspaceRef {
        crate::continuation::WorkspaceRef {
            repository: self.repository.clone(),
            commit: self.commit.clone(),
            dirty_digest: self.dirty_digest.clone(),
        }
    }
}

/// Uncommitted work as a self-contained record: the tracked diff and every
/// untracked file, byte for byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyState {
    pub patch_hex: String,
    /// Sorted by path.
    pub untracked: Vec<(String, String)>,
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn git_text(root: &Path, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&git(root, args)?)
        .trim()
        .to_string())
}

/// The workspace's uncommitted state, if it has any.
pub fn capture_dirty(root: &Path) -> Result<Option<DirtyState>, String> {
    let status = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if status.is_empty() {
        return Ok(None);
    }
    let patch = git(root, &["diff", "HEAD", "--binary"])?;
    let listed = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked: Vec<(String, String)> = Vec::new();
    for rel in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let rel = String::from_utf8_lossy(rel).to_string();
        let bytes = std::fs::read(root.join(&rel)).map_err(|e| format!("read {rel}: {e}"))?;
        untracked.push((rel, hex(&bytes)));
    }
    untracked.sort();
    Ok(Some(DirtyState {
        patch_hex: hex(&patch),
        untracked,
    }))
}

impl DirtyState {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn digest(&self) -> String {
        sha256_hex(&self.to_bytes())
    }
}

/// Dependency versions from the manifests this profile understands:
/// `Cargo.lock`, `package.json` and `requirements.txt`.
pub fn dependencies(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(root.join("Cargo.lock")) {
        let mut name: Option<String> = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line
                .strip_prefix("name = \"")
                .and_then(|v| v.strip_suffix('"'))
            {
                name = Some(v.to_string());
            } else if let (Some(n), Some(v)) = (
                &name,
                line.strip_prefix("version = \"")
                    .and_then(|v| v.strip_suffix('"')),
            ) {
                out.insert(n.clone(), v.to_string());
                name = None;
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            for section in ["dependencies", "devDependencies"] {
                if let Some(map) = v.get(section).and_then(|m| m.as_object()) {
                    for (k, ver) in map {
                        if let Some(ver) = ver.as_str() {
                            out.insert(k.clone(), ver.to_string());
                        }
                    }
                }
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("requirements.txt")) {
        for line in text.lines() {
            if let Some((n, v)) = line.trim().split_once("==") {
                out.insert(n.trim().to_string(), v.trim().to_string());
            }
        }
    }
    out
}

/// Resolve the workspace at `root`.
pub fn resolve_scope(root: &Path) -> Result<WorkspaceScope, String> {
    let repository = git_text(root, &["config", "--get", "remote.origin.url"])
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| {
            root.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "workspace".into())
        });
    let commit = git_text(root, &["rev-parse", "HEAD"])?;
    let branch = git_text(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let dirty_digest = capture_dirty(root)?.map(|d| d.digest());
    Ok(WorkspaceScope {
        repository,
        branch,
        commit,
        dirty_digest,
        dependencies: dependencies(root),
    })
}

/// Rebuild a workspace at `dest` from a clone source, the commit and the dirty
/// record, then check it resolves to the same state. This is the runner-owned
/// restore: it exists here so an adapter can prove a destroyed workspace
/// comes back.
pub fn restore_workspace(
    dest: &Path,
    clone_from: &str,
    commit: &str,
    dirty: Option<&DirtyState>,
    expect_dirty_digest: Option<&str>,
) -> Result<WorkspaceScope, String> {
    let out = Command::new("git")
        .args(["clone", "--quiet", "--no-checkout", clone_from])
        .arg(dest)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git clone: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git clone failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    git(dest, &["checkout", "--quiet", "--detach", commit])?;
    if let Some(d) = dirty {
        if let Some(want) = expect_dirty_digest {
            if d.digest() != want {
                return Err("the dirty-state record does not match its digest".into());
            }
        }
        let patch = unhex(&d.patch_hex).ok_or("the patch is not valid hex")?;
        if !patch.is_empty() {
            let mut child = Command::new("git")
                .current_dir(dest)
                .args(["apply", "--binary", "--whitespace=nowarn", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("git apply: {e}"))?;
            {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .ok_or("no stdin")?
                    .write_all(&patch)
                    .map_err(|e| e.to_string())?;
            }
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!(
                    "git apply failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        for (rel, content) in &d.untracked {
            if rel.starts_with('/') || rel.split('/').any(|c| c == "..") {
                return Err(format!("untracked path {rel:?} escapes the workspace"));
            }
            let path = dest.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, unhex(content).ok_or("untracked content is not hex")?)
                .map_err(|e| e.to_string())?;
        }
    }
    let scope = resolve_scope(dest)?;
    if scope.commit != commit || scope.dirty_digest.as_deref() != expect_dirty_digest {
        return Err(format!(
            "the restored workspace is not the recorded one (commit {}, dirty {:?})",
            scope.commit, scope.dirty_digest
        ));
    }
    Ok(scope)
}
