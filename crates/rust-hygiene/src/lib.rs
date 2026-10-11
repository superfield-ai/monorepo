//! What each dependency costs a Rust build, ranked by bytes
//! (`rust-efficient-build-defaults`). Three findings, all from facts cargo
//! already holds:
//!
//! - **Duplicates**: a crate present in more than one version, built once per
//!   version.
//! - **Default features**: an optional dependency of a dependency that is only
//!   there because the dependency's default features switch it on. The bytes
//!   are what would leave the build if that edge went (the crate and
//!   everything only it brought).
//! - **Possibly unused**: a declared dependency whose name no source file of
//!   the package mentions (a heuristic: macros and renames can hide a use, so
//!   it says "possibly").
//!
//! Bytes come from a real `cargo build --message-format=json`: each artifact
//! cargo reports for a package, summed by allocated size.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Options {
    pub manifest: PathBuf,
    pub target_dir: Option<PathBuf>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Finding {
    /// `duplicate`, `default-features` or `possibly-unused`.
    pub kind: &'static str,
    pub subject: String,
    pub detail: String,
    /// Bytes in `target/` that would not exist without it.
    pub bytes: u64,
    /// Crates that would leave the build.
    pub crates: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Report {
    pub packages: usize,
    pub total_artifact_bytes: u64,
    pub findings: Vec<Finding>,
}

#[derive(Debug, serde::Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
    resolve: Resolve,
}

#[derive(Debug, serde::Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    manifest_path: String,
    dependencies: Vec<Dependency>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, serde::Deserialize)]
struct Dependency {
    name: String,
    rename: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    optional: bool,
    uses_default_features: bool,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Debug, serde::Deserialize)]
struct Node {
    id: String,
    #[serde(default)]
    dependencies: Vec<String>,
}

fn run_json(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = cmd.output().map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("")
        ));
    }
    Ok(out.stdout)
}

fn allocated(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|m| m.blocks() * 512)
        .unwrap_or(0)
}

/// `package_id -> bytes of the artifacts cargo built for it`.
fn artifact_bytes(
    manifest: &Path,
    target_dir: &Option<PathBuf>,
) -> Result<HashMap<String, u64>, String> {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "build",
        "--workspace",
        "--message-format=json",
        "--manifest-path",
    ])
    .arg(manifest);
    if let Some(t) = target_dir {
        cmd.arg("--target-dir").arg(t);
    }
    let stdout = run_json(&mut cmd)?;
    let mut by_pkg: HashMap<String, BTreeSet<PathBuf>> = HashMap::new();
    for line in String::from_utf8_lossy(&stdout).lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(id) = v["package_id"].as_str() else {
            continue;
        };
        let set = by_pkg.entry(id.to_string()).or_default();
        for f in v["filenames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str())
        {
            set.insert(PathBuf::from(f));
        }
    }
    Ok(by_pkg
        .into_iter()
        .map(|(id, files)| (id, files.iter().map(|f| allocated(f)).sum()))
        .collect())
}

fn reachable(
    roots: &[String],
    edges: &HashMap<String, Vec<String>>,
    skip: Option<(&str, &str)>,
) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = roots.to_vec();
    while let Some(n) = stack.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        for d in edges.get(&n).into_iter().flatten() {
            if skip.is_some_and(|(from, to)| from == n && to == d) {
                continue;
            }
            stack.push(d.clone());
        }
    }
    seen
}

fn reachable_without(
    roots: &[String],
    edges: &HashMap<String, Vec<String>>,
    skip: &[(&str, &str)],
) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = roots.to_vec();
    while let Some(n) = stack.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        for d in edges.get(&n).into_iter().flatten() {
            if skip.iter().any(|(f, t)| *f == n && *t == d.as_str()) {
                continue;
            }
            stack.push(d.clone());
        }
    }
    seen
}

fn short(id: &str, pkgs: &HashMap<&str, &Package>) -> String {
    pkgs.get(id)
        .map(|p| format!("{} {}", p.name, p.version))
        .unwrap_or_else(|| id.to_string())
}

/// Optional-dependency names a feature (transitively) switches on.
fn enabled_by(
    pkg: &Package,
    feature: &str,
    out: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) {
    if !seen.insert(feature.to_string()) {
        return;
    }
    for item in pkg.features.get(feature).into_iter().flatten() {
        if let Some(dep) = item.strip_prefix("dep:") {
            out.insert(dep.to_string());
        } else if let Some((dep, _)) = item.split_once('/') {
            out.insert(dep.trim_end_matches('?').to_string());
        } else if pkg.features.contains_key(item) {
            enabled_by(pkg, item, out, seen);
        } else {
            // A bare name is an optional dependency's implicit feature.
            out.insert(item.clone());
        }
    }
}

fn mentions(dir: &Path, needle: &str) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(p);
                }
            } else if name.ends_with(".rs") {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    let b = text.as_bytes();
                    let n = needle.as_bytes();
                    let mut i = 0;
                    while let Some(pos) = text[i..].find(needle) {
                        let s = i + pos;
                        let before =
                            s == 0 || !(b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_');
                        let after = s + n.len() >= b.len()
                            || !(b[s + n.len()].is_ascii_alphanumeric() || b[s + n.len()] == b'_');
                        if before && after {
                            return true;
                        }
                        i = s + n.len();
                    }
                }
            }
        }
    }
    false
}

pub fn analyse(opts: &Options) -> Result<Report, String> {
    let meta_out = run_json(
        Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(&opts.manifest),
    )?;
    let meta: Metadata =
        serde_json::from_slice(&meta_out).map_err(|e| format!("cargo metadata: {e}"))?;
    let bytes = artifact_bytes(&opts.manifest, &opts.target_dir)?;
    let pkgs: HashMap<&str, &Package> = meta.packages.iter().map(|p| (p.id.as_str(), p)).collect();
    let edges: HashMap<String, Vec<String>> = meta
        .resolve
        .nodes
        .iter()
        .map(|n| (n.id.clone(), n.dependencies.clone()))
        .collect();
    let roots: Vec<String> = meta.workspace_members.clone();
    let all = reachable(&roots, &edges, None);
    let cost = |ids: &HashSet<String>| -> u64 {
        ids.iter().map(|i| bytes.get(i).copied().unwrap_or(0)).sum()
    };
    let names = |ids: &HashSet<String>| -> Vec<String> {
        let mut v: Vec<String> = ids.iter().map(|i| short(i, &pkgs)).collect();
        v.sort();
        v
    };
    let mut findings = Vec::new();

    // Duplicates.
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for id in &all {
        if let Some(p) = pkgs.get(id.as_str()) {
            by_name.entry(p.name.as_str()).or_default().push(id);
        }
    }
    for (name, ids) in by_name.iter().filter(|(_, v)| v.len() > 1) {
        // The cheapest way to remove a duplicate is the copy that costs least.
        let mut sorted = ids.clone();
        sorted.sort_by_key(|i| bytes.get(*i).copied().unwrap_or(0));
        let cheapest: HashSet<String> = std::iter::once(sorted[0].to_string()).collect();
        let versions: Vec<String> = ids
            .iter()
            .filter_map(|i| pkgs.get(*i).map(|p| p.version.clone()))
            .collect();
        findings.push(Finding {
            kind: "duplicate",
            subject: name.to_string(),
            detail: format!(
                "{} versions in the build: {}",
                ids.len(),
                versions.join(", ")
            ),
            bytes: cost(&cheapest),
            crates: names(&cheapest),
        });
    }

    // Default features and possibly-unused dependencies, per workspace member.
    for member in &meta.workspace_members {
        let Some(mp) = pkgs.get(member.as_str()) else {
            continue;
        };
        let dir = Path::new(&mp.manifest_path)
            .parent()
            .unwrap_or(Path::new("."));
        let direct: Vec<&String> = edges.get(member).into_iter().flatten().collect();
        for dep in mp
            .dependencies
            .iter()
            .filter(|d| d.kind.is_none() || d.kind.as_deref() == Some("build"))
        {
            // The resolved package this declaration points at.
            let Some(target_id) = direct
                .iter()
                .find(|id| pkgs.get(id.as_str()).is_some_and(|p| p.name == dep.name))
            else {
                continue;
            };
            // Possibly unused.
            let use_name = dep
                .rename
                .clone()
                .unwrap_or_else(|| dep.name.clone())
                .replace('-', "_");
            if !mentions(dir, &use_name) {
                let after = reachable(&roots, &edges, Some((member, target_id)));
                let gone: HashSet<String> = all.difference(&after).cloned().collect();
                findings.push(Finding {
                    kind: "possibly-unused",
                    subject: format!("{} -> {}", mp.name, dep.name),
                    detail: format!("no source file of {} mentions `{use_name}`", mp.name),
                    bytes: cost(&gone),
                    crates: names(&gone),
                });
            }
            // Default features of the dependency that pull extra crates.
            let Some(tp) = pkgs.get(target_id.as_str()) else {
                continue;
            };
            if !dep.uses_default_features || !tp.features.contains_key("default") {
                continue;
            }
            let mut optional = BTreeSet::new();
            enabled_by(tp, "default", &mut optional, &mut BTreeSet::new());
            let mut explicit = BTreeSet::new();
            for f in &dep.features {
                enabled_by(tp, f, &mut explicit, &mut BTreeSet::new());
            }
            let optional_deps: BTreeSet<&str> = tp
                .dependencies
                .iter()
                .filter(|d| d.optional)
                .map(|d| d.rename.as_deref().unwrap_or(d.name.as_str()))
                .collect();
            // Every optional dependency the defaults switch on, taken out
            // together: that is the saving of `default-features = false` here
            // (the explicit `features` list stays on).
            let mut skipped: Vec<(&str, &str)> = Vec::new();
            let mut switched: Vec<&str> = Vec::new();
            for opt in optional.difference(&explicit) {
                if !optional_deps.contains(opt.as_str()) {
                    continue; // a dependency that is always there, whatever the features
                }
                if let Some(opt_id) = edges
                    .get(target_id.as_str())
                    .into_iter()
                    .flatten()
                    .find(|id| pkgs.get(id.as_str()).is_some_and(|p| &p.name == opt))
                {
                    skipped.push((target_id.as_str(), opt_id.as_str()));
                    switched.push(opt.as_str());
                }
            }
            if skipped.is_empty() {
                continue;
            }
            let after = reachable_without(&roots, &edges, &skipped);
            let gone: HashSet<String> = all.difference(&after).cloned().collect();
            if gone.is_empty() {
                continue;
            }
            findings.push(Finding {
                kind: "default-features",
                subject: format!("{} -> {}", mp.name, dep.name),
                detail: format!(
                    "default features of {} switch on {}; `default-features = false` drops {}",
                    dep.name,
                    switched
                        .iter()
                        .map(|s| format!("`{s}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    if switched.len() == 1 { "it" } else { "them" }
                ),
                bytes: cost(&gone),
                crates: names(&gone),
            });
        }
    }
    // The same saving reported for several members (every package that
    // depends on `tonic` with default features) is one finding: the bytes only
    // leave the build when all of them change.
    let mut merged: Vec<Finding> = Vec::new();
    for f in findings {
        let key = f.kind == "default-features";
        if let Some(existing) = merged.iter_mut().find(|m| {
            key && m.kind == f.kind
                && m.detail == f.detail
                && m.crates == f.crates
                && m.bytes == f.bytes
        }) {
            let (members, dep) = existing
                .subject
                .split_once(" -> ")
                .unwrap_or((&existing.subject, ""));
            let new_member = f.subject.split(" -> ").next().unwrap_or("");
            existing.subject = format!("{members}, {new_member} -> {dep}");
            continue;
        }
        merged.push(f);
    }
    let mut findings = merged;
    findings.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.subject.cmp(&b.subject)));
    Ok(Report {
        packages: all.len(),
        total_artifact_bytes: cost(&all),
        findings,
    })
}

pub fn render_text(r: &Report) -> String {
    let mut out = format!(
        "{} packages in the build, {} bytes of artifacts.\n",
        r.packages, r.total_artifact_bytes
    );
    if r.findings.is_empty() {
        out.push_str("Nothing to report: no duplicate versions, no default features pulling extra crates, no unmentioned dependencies.\n");
        return out;
    }
    out.push_str("Ranked by the bytes that would leave target/ (a debug build). \"possibly unused\" is a guess from the source text: check before removing.\n\n");
    for f in &r.findings {
        out.push_str(&format!(
            "{:>12} B  {:<16} {}\n              {}\n              would drop: {}\n",
            f.bytes,
            f.kind,
            f.subject,
            f.detail,
            if f.crates.is_empty() {
                "nothing built".to_string()
            } else {
                f.crates.join(", ")
            }
        ));
    }
    out
}
