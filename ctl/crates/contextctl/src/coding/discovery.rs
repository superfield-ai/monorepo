//! File, symbol, caller, test and configuration discovery at a workspace
//! snapshot. Every hit carries a source map (path, line and the digest of the
//! file it came from) and the result carries its index coverage. Discovery is
//! navigation: it never replaces reading the code, and an empty result is an
//! unknown touchpoint, not an answer.

use super::scope::WorkspaceScope;
use crate::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitKind {
    File,
    Symbol,
    Caller,
    Test,
    Config,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub kind: HitKind,
    pub path: String,
    /// 1-based; 0 for a file-level hit.
    pub line: u32,
    pub text: String,
    /// The digest of the whole file the hit was read from.
    pub file_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexCoverage {
    pub files_listed: usize,
    pub files_scanned: usize,
    pub bytes_scanned: u64,
    /// Files that could not be searched, each with the reason.
    pub skipped: Vec<(String, String)>,
    /// The hit limit was reached: more matches may exist.
    pub hits_truncated: bool,
    /// The file limit was reached: some files were never listed.
    pub files_truncated: bool,
    pub by_extension: BTreeMap<String, usize>,
}

impl IndexCoverage {
    pub fn complete(&self) -> bool {
        self.skipped.is_empty() && !self.hits_truncated && !self.files_truncated
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    /// The workspace state the results were read at.
    pub state_digest: String,
    pub query: String,
    pub hits: Vec<Hit>,
    pub coverage: IndexCoverage,
    /// No hit: the touchpoint is unknown and stays a search problem.
    pub unknown_touchpoint: bool,
}

#[derive(Debug, Clone)]
pub struct DiscoveryLimits {
    pub max_files: usize,
    pub max_file_bytes: u64,
    pub max_hits: usize,
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `token` occurs in `line` as a whole identifier. Returns the byte
/// offset just past the first such occurrence.
fn find_token(line: &str, token: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = line[from..].find(token) {
        let start = from + i;
        let end = start + token.len();
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            return Some(end);
        }
        from = end;
    }
    None
}

const DEFINITION_WORDS: &[&str] = &[
    "fn",
    "struct",
    "enum",
    "trait",
    "type",
    "def",
    "class",
    "function",
    "interface",
    "const",
    "static",
    "impl",
    "mod",
    "func",
];

fn is_definition(line: &str, token: &str) -> bool {
    let t = line.trim_start();
    let words: Vec<&str> = t
        .split(|c: char| !is_ident(c))
        .filter(|w| !w.is_empty())
        .take(6)
        .collect();
    let Some(pos) = words.iter().position(|w| *w == token) else {
        return false;
    };
    pos > 0 && DEFINITION_WORDS.contains(&words[pos - 1])
}

fn is_test_path(path: &str) -> bool {
    path.contains("/tests/")
        || path.starts_with("tests/")
        || path.contains("_test.")
        || path.contains(".test.")
        || path.contains(".spec.")
        || path.contains("/test_")
        || path
            .rsplit('/')
            .next()
            .is_some_and(|f| f.starts_with("test_"))
}

fn is_config_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "pyproject.toml"
            | "Makefile"
            | "Dockerfile"
            | ".env.example"
    ) || name.ends_with(".yaml")
        || name.ends_with(".yml")
        || name.ends_with(".toml")
}

fn list_files(root: &Path, max: usize) -> (Vec<String>, bool) {
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .stdin(Stdio::null())
        .output();
    let mut files: Vec<String> = match out {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).to_string())
            .collect(),
        _ => Vec::new(),
    };
    files.sort();
    files.dedup();
    let truncated = files.len() > max;
    files.truncate(max);
    (files, truncated)
}

/// Search the workspace for `query` as a file name part, symbol, caller, test
/// or configuration line.
pub fn discover(
    root: &Path,
    scope: &WorkspaceScope,
    query: &str,
    limits: &DiscoveryLimits,
) -> Discovery {
    let (files, files_truncated) = list_files(root, limits.max_files);
    let mut cov = IndexCoverage {
        files_listed: files.len(),
        files_scanned: 0,
        bytes_scanned: 0,
        skipped: Vec::new(),
        hits_truncated: false,
        files_truncated,
        by_extension: BTreeMap::new(),
    };
    let mut hits: Vec<Hit> = Vec::new();
    'files: for rel in &files {
        let path = root.join(rel);
        let meta = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => continue,
            Err(e) => {
                cov.skipped.push((rel.clone(), format!("unreadable: {e}")));
                continue;
            }
        };
        if meta.len() > limits.max_file_bytes {
            cov.skipped
                .push((rel.clone(), "over the size limit".into()));
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                cov.skipped.push((rel.clone(), format!("unreadable: {e}")));
                continue;
            }
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            cov.skipped.push((rel.clone(), "not text".into()));
            continue;
        };
        cov.files_scanned += 1;
        cov.bytes_scanned += bytes.len() as u64;
        let ext = rel
            .rsplit_once('.')
            .map(|(_, e)| e.to_string())
            .unwrap_or_default();
        *cov.by_extension.entry(ext).or_default() += 1;
        let digest = sha256_hex(&bytes);
        let mut push = |hits: &mut Vec<Hit>, kind, line: u32, text: &str| -> bool {
            if hits.len() >= limits.max_hits {
                cov.hits_truncated = true;
                return false;
            }
            hits.push(Hit {
                kind,
                path: rel.clone(),
                line,
                text: text.trim().chars().take(200).collect(),
                file_digest: digest.clone(),
            });
            true
        };
        if rel.to_lowercase().contains(&query.to_lowercase())
            && !push(&mut hits, HitKind::File, 0, rel)
        {
            break 'files;
        }
        let test_file = is_test_path(rel);
        let config_file = is_config_path(rel);
        for (i, line) in text.lines().enumerate() {
            let n = i as u32 + 1;
            // Configuration embeds names inside longer keys and values, so it
            // matches on substrings. Code matches whole identifiers.
            let matched = if config_file {
                line.contains(query)
            } else {
                find_token(line, query).is_some()
            };
            if !matched {
                continue;
            }
            let kind = if is_definition(line, query) {
                HitKind::Symbol
            } else if test_file {
                HitKind::Test
            } else if config_file {
                HitKind::Config
            } else if find_token(line, query)
                .is_some_and(|end| line[end..].trim_start().starts_with('('))
            {
                HitKind::Caller
            } else {
                continue;
            };
            if !push(&mut hits, kind, n, line) {
                break 'files;
            }
        }
    }
    let unknown_touchpoint = hits.is_empty();
    Discovery {
        state_digest: scope.state_digest(),
        query: query.to_string(),
        hits,
        coverage: cov,
        unknown_touchpoint,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The file is no longer what the hit was read from.
    Changed {
        path: String,
    },
    Unreadable(String),
    Escapes(String),
}

/// The original bytes behind a hit, only while the file is still the one the
/// hit was read from. A changed file is reported, never silently substituted.
pub fn read_source(root: &Path, hit: &Hit) -> Result<Vec<u8>, SourceError> {
    if hit.path.starts_with('/') || hit.path.split('/').any(|c| c == "..") {
        return Err(SourceError::Escapes(hit.path.clone()));
    }
    let bytes =
        std::fs::read(root.join(&hit.path)).map_err(|e| SourceError::Unreadable(e.to_string()))?;
    if sha256_hex(&bytes) != hit.file_digest {
        return Err(SourceError::Changed {
            path: hit.path.clone(),
        });
    }
    Ok(bytes)
}
