//! The harness readers of [`Source`](crate::request::Source): a committed revision read through `git`,
//! and a working tree hashed into a snapshot digest. Behind the `harness` feature (`source.rs`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::digest::{sha256_hex, sha256_parts};
use crate::manifest::Provenance;
use crate::policy::{check_on_disk, PathDenied};
use crate::request::Source;
use crate::source::{ContentSource, ReadOutcome};

struct TreeEntry {
    mode: String,
    blob: String,
}

enum Kind {
    Commit {
        repo: PathBuf,
        tree: BTreeMap<String, TreeEntry>,
    },
    WorkingTree {
        root: PathBuf,
    },
}

pub struct Opened {
    pub provenance: Provenance,
    pub source_digest: String,
    pub mutable: bool,
    kind: Kind,
}

/// Open a source. `roots` are normalized relative paths (source roots and
/// instruction roots) that bound the working-tree snapshot digest.
pub fn open(source: &Source, roots: &[String]) -> Result<Opened, String> {
    match source {
        Source::Revision { repo, commit } => open_commit(repo, commit),
        Source::WorkingTree { root } => open_working_tree(root, roots),
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn open_commit(repo: &Path, commit: &str) -> Result<Opened, String> {
    let sha = String::from_utf8_lossy(&git(
        repo,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )?)
    .trim()
    .to_string();
    let listing = git(repo, &["ls-tree", "-r", "-z", "--full-tree", &sha])?;
    let mut tree = BTreeMap::new();
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        let (meta, path) = text
            .split_once('\t')
            .ok_or_else(|| format!("unparsable ls-tree record: {text}"))?;
        let mut fields = meta.split(' ');
        let mode = fields.next().unwrap_or_default().to_string();
        let _kind = fields.next();
        let blob = fields.next().unwrap_or_default().to_string();
        tree.insert(path.to_string(), TreeEntry { mode, blob });
    }
    Ok(Opened {
        provenance: Provenance::Commit { sha: sha.clone() },
        source_digest: sha,
        mutable: false,
        kind: Kind::Commit {
            repo: repo.to_path_buf(),
            tree,
        },
    })
}

fn open_working_tree(root: &Path, roots: &[String]) -> Result<Opened, String> {
    let root =
        std::fs::canonicalize(root).map_err(|e| format!("working tree {}: {e}", root.display()))?;
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for rel in roots {
        let start = if rel.is_empty() || rel == "." {
            root.clone()
        } else {
            root.join(rel)
        };
        collect_regular_files(&root, &start, &mut files)?;
    }
    let parts: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, digest)| (path.as_str(), digest.as_bytes()))
        .collect();
    let snapshot_digest = sha256_parts(&parts);
    Ok(Opened {
        provenance: Provenance::WorkingTree {
            snapshot_digest: snapshot_digest.clone(),
        },
        source_digest: snapshot_digest,
        mutable: true,
        kind: Kind::WorkingTree { root },
    })
}

fn collect_regular_files(
    root: &Path,
    path: &Path,
    files: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_file() {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let rel = path
            .strip_prefix(root)
            .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?;
        files.insert(rel.to_string_lossy().replace('\\', "/"), sha256_hex(&bytes));
        return Ok(());
    }
    if meta.is_dir() {
        if path.file_name().is_some_and(|n| n == ".git") {
            return Ok(());
        }
        let mut children: Vec<PathBuf> = std::fs::read_dir(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        children.sort();
        for child in children {
            collect_regular_files(root, &child, files)?;
        }
    }
    Ok(())
}

impl ContentSource for Opened {
    fn provenance(&self) -> Provenance {
        self.provenance.clone()
    }
    fn source_digest(&self) -> String {
        self.source_digest.clone()
    }
    fn mutable(&self) -> bool {
        self.mutable
    }
    /// Read a normalized relative path. Symlinks and escapes are denied for
    /// both kinds; a committed symlink entry (mode 120000) is denied as well.
    fn read(&self, normalized: &str) -> Result<ReadOutcome, String> {
        match &self.kind {
            Kind::Commit { repo, tree } => match tree.get(normalized) {
                None => Ok(ReadOutcome::Missing),
                Some(entry) if entry.mode == "120000" => {
                    Ok(ReadOutcome::Denied(PathDenied::Symlink {
                        component: normalized.to_string(),
                    }))
                }
                Some(entry) if entry.mode == "160000" => Ok(ReadOutcome::NotRegularFile),
                Some(entry) => Ok(ReadOutcome::Content(git(
                    repo,
                    &["cat-file", "blob", &entry.blob],
                )?)),
            },
            Kind::WorkingTree { root } => {
                if let Err(denied) = check_on_disk(root, normalized) {
                    return Ok(ReadOutcome::Denied(denied));
                }
                let full = root.join(normalized);
                match std::fs::symlink_metadata(&full) {
                    Err(_) => Ok(ReadOutcome::Missing),
                    Ok(meta) if !meta.is_file() => Ok(ReadOutcome::NotRegularFile),
                    Ok(_) => std::fs::read(&full)
                        .map(ReadOutcome::Content)
                        .map_err(|e| format!("{}: {e}", full.display())),
                }
            }
        }
    }
}
