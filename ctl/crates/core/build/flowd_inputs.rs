// `flowd-stale-check-by-input-hash`: a fingerprint of everything the flowd
// binary is built from, so a client and a daemon built at different commits
// can tell whether the daemon's code actually differs. Included by
// `build.rs`, which bakes the answer in as `FORGE_FLOWD_INPUTS`, and by a
// test module in `src/lib.rs`, which drives it against scratch repositories.
// It lives outside `src/` because it spawns `git`, and `forge-core`'s
// library code spawns no process.
//
// The inputs are read from `Cargo.lock`, not guessed from paths: the package
// closure of `forge-flowd` (dev-dependencies included, which only makes the
// fingerprint stricter). A workspace member in that closure contributes the
// git tree hash of its directory at HEAD; a registry package contributes its
// name, version and checksum. A member outside the closure (forgectl,
// workctl, forge-workflow, forge-agent) contributes nothing, which is the
// whole point: a client-only change keeps the fingerprint.
//
// The lockfile and the member directories are those of the workspace that
// holds this crate, which in the monorepo is the repository root and not
// `ctl/` (`ctl-build-scripts-and-flowd-fingerprint-real-paths`). A workspace
// or a lockfile that cannot be read is an error that names it: that is a
// wrong path, and an empty fingerprint would hide it.
//
// `Ok(None)` whenever the answer could be wrong: not a git checkout, a member
// whose directory cannot be found, or uncommitted changes under any input.
// The stale check then falls back to comparing commits by ancestry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The crate whose inputs are fingerprinted.
const ROOT: &str = "forge-flowd";

struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    deps: Vec<String>,
}

fn parse_lock(text: &str) -> Vec<Package> {
    let mut out: Vec<Package> = Vec::new();
    let mut in_deps = false;
    for line in text.lines() {
        if line == "[[package]]" {
            out.push(Package {
                name: String::new(),
                version: String::new(),
                source: None,
                checksum: None,
                deps: Vec::new(),
            });
            in_deps = false;
            continue;
        }
        let Some(p) = out.last_mut() else { continue };
        if in_deps {
            if line.starts_with(']') {
                in_deps = false;
            } else if let Some(dep) = line.trim().trim_end_matches(',').strip_prefix('"') {
                let dep = dep.trim_end_matches('"');
                p.deps
                    .push(dep.split(' ').next().unwrap_or(dep).to_string());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(" = ") else {
            continue;
        };
        let value = value.trim_matches('"').to_string();
        match key {
            "name" => p.name = value,
            "version" => p.version = value,
            "source" => p.source = Some(value),
            "checksum" => p.checksum = Some(value),
            "dependencies" => in_deps = value.starts_with('['),
            _ => {}
        }
    }
    out
}

/// The root of the workspace that holds `dir`: the nearest directory at or
/// above it whose `Cargo.toml` has a `[workspace]` table.
pub fn workspace_root(dir: &Path) -> Result<PathBuf, String> {
    dir.ancestors()
        .find(|dir| {
            std::fs::read_to_string(dir.join("Cargo.toml"))
                .is_ok_and(|m| m.lines().any(|line| line.trim() == "[workspace]"))
        })
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "flowd input fingerprint: no workspace Cargo.toml at or above {}",
                dir.display()
            )
        })
}

/// The `members` entries of a workspace manifest's `[workspace]` table.
fn member_patterns(manifest: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut list: Option<String> = None;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if let Some(list) = list.as_mut() {
            list.push_str(line);
        } else if line.starts_with('[') {
            in_workspace = line == "[workspace]";
        } else if in_workspace {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "members" {
                    list = Some(value.trim().to_string());
                }
            }
        }
        if list.as_ref().is_some_and(|l| l.contains(']')) {
            break;
        }
    }
    let list = list.unwrap_or_default();
    let list = list.split(']').next().unwrap_or_default();
    // Every other piece between double quotes is an entry.
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// Every workspace member's package name and its directory, relative to
/// `root`: the root manifest and each `members` entry, where a trailing `/*`
/// stands for every directory under it.
fn workspace_dirs(root: &Path) -> BTreeMap<String, String> {
    let mut dirs = BTreeMap::new();
    let mut candidates = vec![".".to_string()];
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    for pattern in member_patterns(&manifest) {
        let Some(parent) = pattern.strip_suffix("/*") else {
            candidates.push(pattern);
            continue;
        };
        if let Ok(entries) = std::fs::read_dir(root.join(parent)) {
            for e in entries.flatten() {
                candidates.push(format!("{parent}/{}", e.file_name().to_string_lossy()));
            }
        }
    }
    for dir in candidates {
        let Ok(manifest) = std::fs::read_to_string(root.join(&dir).join("Cargo.toml")) else {
            continue;
        };
        let mut in_package = false;
        for line in manifest.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_package = line == "[package]";
            } else if in_package {
                if let Some(name) = line.strip_prefix("name = ") {
                    dirs.insert(name.trim_matches('"').to_string(), dir.clone());
                    break;
                }
            }
        }
    }
    dirs
}

fn git(repo: &Path, args: &[&str], stdin: Option<&str>) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    if let Some(input) = stdin {
        child.stdin.take()?.write_all(input.as_bytes()).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The fingerprint of `forge-flowd`'s inputs in the workspace at `root`, or
/// `Ok(None)` when it cannot be stated with certainty. A `Cargo.lock` that
/// cannot be read is an error naming it.
pub fn flowd_inputs(root: &Path) -> Result<Option<String>, String> {
    let path = root.join("Cargo.lock");
    let lock = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "flowd input fingerprint: cannot read the lockfile {}: {e}",
            path.display()
        )
    })?;
    Ok(hash_inputs(root, &lock))
}

fn hash_inputs(repo: &Path, lock: &str) -> Option<String> {
    let packages = parse_lock(lock);
    let mut closure = BTreeSet::new();
    let mut stack = vec![ROOT.to_string()];
    while let Some(name) = stack.pop() {
        if !closure.insert(name.clone()) {
            continue;
        }
        for p in packages.iter().filter(|p| p.name == name) {
            stack.extend(p.deps.iter().cloned());
        }
    }
    if !packages.iter().any(|p| p.name == ROOT) {
        return None;
    }
    let dirs = workspace_dirs(repo);
    let mut lines = Vec::new();
    let mut member_dirs = Vec::new();
    for p in packages.iter().filter(|p| closure.contains(&p.name)) {
        if p.source.is_some() {
            lines.push(format!(
                "pkg {} {} {}",
                p.name,
                p.version,
                p.checksum.as_deref().unwrap_or("-")
            ));
            continue;
        }
        let dir = dirs.get(&p.name)?;
        // The root package's directory is the whole repository, which would
        // make every change a flowd change; it is never in flowd's closure
        // today, and if it ever is, saying "unknown" is the honest answer.
        if dir == "." {
            return None;
        }
        let tree = git(repo, &["rev-parse", &format!("HEAD:{dir}")], None)?;
        lines.push(format!("ws {} {tree}", p.name));
        member_dirs.push(dir.clone());
    }
    let mut status_args = vec!["status", "--porcelain", "--", "Cargo.lock"];
    status_args.extend(member_dirs.iter().map(String::as_str));
    if !git(repo, &status_args, None)?.is_empty() {
        return None;
    }
    lines.sort();
    let material = lines.join("\n") + "\n";
    git(repo, &["hash-object", "--stdin"], Some(&material))
}
