//! The package-scoped merge run, as the gate checks it
//! (`ci-selection-verified-and-shown-by-forgectl`).
//!
//! A scoped run records which packages it tested under the `selection` key of
//! its test report. The recorder is the branch's own `scripts/ci-gates.sh`, so
//! the record is a claim. This module recomputes the answer from trunk: it
//! reads `ci/affected-packages.py`, `ci/select-packages.sh` (for the package
//! list) and `.forgectl.yaml` from trunk's commit with `git show`, never from
//! the branch, feeds them the branch's diff, package graph, `package.json`
//! files and document readers at the branch head, and refuses a green run
//! whose recorded set omits a package trunk's selector chose. This is the same
//! rule [`crate::scope`] follows for the per-group commands.
//!
//! Any doubt means the full run is required. A scoped record is refused when
//! the recomputation cannot run (no checkout at the recorded sha, no cargo or
//! python3, trunk's selector failing). A record that says `all` is accepted
//! without a recomputation, since it claims the most a run can. A run with no
//! `selection` key predates the selector and reads as a full run.

use crate::scope::{changed_paths, recorded_ci_result};
use forge_core::package_selection::{verify_package_selection, ExpectedPackages, PackageSelection};
use forge_core::Database;
use std::path::{Path, PathBuf};

/// Paths that no package owns and every package depends on. The same rule
/// `ci/select-packages.sh` applies after the selector answers.
fn touches_the_gate(path: &str) -> bool {
    path.starts_with("ci/")
        || path.starts_with("scripts/")
        || path == ".forgectl.yaml"
        || path == "Cargo.lock"
        || path == "Cargo.toml"
}

/// The `include_str!` readers pattern `ci/select-packages.sh` greps for.
const READERS_PATTERN: &str = r#"include_(str|bytes)!\("[^"]*(docs/[^"]*|\.md)"\)"#;

/// The package selection recorded on `feature_id`'s current CI result.
pub fn recorded_package_selection(db: &Database, feature_id: &str) -> Option<PackageSelection> {
    recorded_ci_result(db, feature_id)?.package_selection
}

/// The lines `show-feature` and `check-merge-ready` print for the recorded
/// package selection of the feature's current head, or nothing when no CI
/// result is recorded at all.
pub fn package_selection_lines(db: &Database, feature_id: &str) -> Vec<String> {
    match recorded_ci_result(db, feature_id) {
        Some(r) => PackageSelection::lines(r.package_selection.as_ref()),
        None => Vec::new(),
    }
}

/// The checks with a failed test on the feature's current CI result, in the
/// report's order; empty when no result or no per-check record is there
/// (`ci-infrastructure-failure-classes-and-per-check-outcomes`).
pub fn failing_checks(db: &Database, feature_id: &str) -> Vec<forge_core::CheckOutcome> {
    match recorded_ci_result(db, feature_id) {
        Some(r) => r.per_check.into_iter().filter(|c| c.failed > 0).collect(),
        None => Vec::new(),
    }
}

/// One line per attempt of the feature's current CI result, when an
/// infrastructure failure made `run_ci` run it twice; empty otherwise.
pub fn ci_attempt_lines(db: &Database, feature_id: &str) -> Vec<String> {
    let Some(r) = recorded_ci_result(db, feature_id) else {
        return Vec::new();
    };
    r.attempts
        .iter()
        .map(|a| {
            let conclusion = match a.conclusion {
                forge_core::StepConclusion::Success => "success",
                forge_core::StepConclusion::Interrupted => "interrupted",
                _ => "failure",
            };
            format!(
                "attempt {}: {}{} run={}",
                a.attempt,
                conclusion,
                a.infrastructure_class
                    .as_deref()
                    .map(|c| format!(" infrastructure={c}"))
                    .unwrap_or_default(),
                a.run_id.as_deref().unwrap_or("none")
            )
        })
        .collect()
}

pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn new() -> Result<Scratch, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "forgectl-pkg-select-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn show(dir: &str, trunk: &str, path: &str) -> Result<String, String> {
    let out = forge_git::run_in("git", &["show", &format!("{trunk}:{path}")], Some(dir));
    if out.exit_ok {
        Ok(out.stdout)
    } else {
        Err(format!("trunk ({trunk}) holds no {path}"))
    }
}

pub(crate) fn put(dir: &Path, name: &str, text: &str) -> Result<String, String> {
    let p = dir.join(name);
    std::fs::write(&p, text).map_err(|e| format!("could not write {}: {e}", p.display()))?;
    Ok(p.display().to_string())
}

/// What trunk's selector chooses for `sha`, computed in the checkout `dir`
/// (a worktree whose HEAD is `sha`). `Ok(None)` when trunk has no package
/// selector, so no package scoping is in use. `Err` is doubt.
pub(crate) fn expected_packages(
    dir: &str,
    trunk: &str,
    sha: &str,
) -> Result<Option<ExpectedPackages>, String> {
    let git = |args: &[&str]| forge_git::run_in("git", args, Some(dir));
    let selector_path = "ci/affected-packages.py";
    if !git(&["cat-file", "-e", &format!("{trunk}:{selector_path}")]).exit_ok {
        return Ok(None);
    }
    let head = git(&["rev-parse", "HEAD"]);
    if !head.exit_ok || head.stdout.trim() != sha {
        return Err(format!(
            "the checkout at {dir} is not at the recorded sha {sha}, so the selection cannot be recomputed"
        ));
    }
    let selector = show(dir, trunk, selector_path)?;
    let lister = show(dir, trunk, "ci/select-packages.sh")?;
    let manifest = show(dir, trunk, ".forgectl.yaml")?;
    let changed = changed_paths(Some(dir), trunk, sha)?;

    let scratch = Scratch::new()?;
    let selector_file = put(&scratch.0, "affected-packages.py", &selector)?;
    let lister_file = put(&scratch.0, "select-packages.sh", &lister)?;
    let manifest_file = put(&scratch.0, "forgectl.yaml", &manifest)?;
    let changed_file = put(&scratch.0, "changed", &changed.join("\n"))?;

    // The universe: trunk's own `list_ci_packages`, run in the branch checkout.
    let listed = forge_git::run_in(
        "bash",
        &[
            "-c",
            "source \"$1\" && cd \"$2\" && list_ci_packages",
            "_",
            &lister_file,
            dir,
        ],
        None,
    );
    if !listed.exit_ok {
        return Err(format!(
            "trunk's list_ci_packages failed: {}",
            listed.stderr.trim()
        ));
    }
    let universe: Vec<String> = listed
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if universe.is_empty() {
        return Err("trunk's list_ci_packages named no package".to_string());
    }

    if changed.iter().any(|p| touches_the_gate(p)) {
        return Ok(Some(ExpectedPackages {
            universe,
            all: true,
            selected: Vec::new(),
        }));
    }

    let tree = git(&["ls-tree", "-r", "--name-only", sha]);
    if !tree.exit_ok {
        return Err(format!("git ls-tree {sha} failed: {}", tree.stderr.trim()));
    }
    let nodes: Vec<&str> = tree
        .stdout
        .lines()
        .filter(|p| {
            (*p == "package.json" || p.ends_with("/package.json"))
                && !p.split('/').any(|c| c == "node_modules")
        })
        .collect();
    let nodes_file = put(&scratch.0, "nodes", &nodes.join("\n"))?;

    let grep = git(&["grep", "-lE", "-e", READERS_PATTERN, sha, "--", "*.rs"]);
    if !grep.exit_ok && !grep.stderr.trim().is_empty() {
        return Err(format!("git grep at {sha} failed: {}", grep.stderr.trim()));
    }
    let prefix = format!("{sha}:");
    let readers: Vec<&str> = grep
        .stdout
        .lines()
        .map(|l| l.strip_prefix(prefix.as_str()).unwrap_or(l))
        .filter(|p| !p.split('/').any(|c| c == "node_modules" || c == "target"))
        .collect();
    let readers_file = put(&scratch.0, "readers", &readers.join("\n"))?;

    let meta = forge_git::run_in(
        "cargo",
        &["metadata", "--format-version", "1", "--offline"],
        Some(dir),
    );
    if !meta.exit_ok {
        return Err(format!("cargo metadata failed: {}", meta.stderr.trim()));
    }
    let meta_file = put(&scratch.0, "meta.json", &meta.stdout)?;

    let mut scope = universe.clone();
    scope.push("cdp-runner".to_string());
    scope.push("superfield".to_string());
    let answer = forge_git::run_in(
        "python3",
        &[
            "-I",
            &selector_file,
            "--metadata",
            &meta_file,
            "--changed",
            &changed_file,
            "--readers",
            &readers_file,
            "--scope",
            &scope.join(","),
            "--nodes",
            &nodes_file,
            "--forgectl-yaml",
            &manifest_file,
        ],
        Some(dir),
    );
    // The gate script treats a failing selector as "every package runs".
    if !answer.exit_ok {
        return Ok(Some(ExpectedPackages {
            universe,
            all: true,
            selected: Vec::new(),
        }));
    }
    let lines: Vec<String> = answer
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.iter().any(|l| l == "ALL") {
        return Ok(Some(ExpectedPackages {
            universe,
            all: true,
            selected: Vec::new(),
        }));
    }
    Ok(Some(ExpectedPackages {
        universe,
        all: false,
        selected: lines,
    }))
}

/// The gate: the recorded package selection of the feature's current head
/// must contain every package trunk's selector chooses for the branch's diff.
/// `Ok` when no selection is recorded (a run from before the key, read as a
/// full run), when trunk has no package selector, and for a recorded full run
/// whose recomputation cannot run. `Err` names the omitted packages, or the
/// doubt that made the full run the only acceptable record.
pub fn verify_recorded_package_selection(db: &Database, feature_id: &str) -> Result<(), String> {
    let Some(f) = db.features.get(feature_id) else {
        return Ok(());
    };
    let Some(recorded) = recorded_package_selection(db, feature_id) else {
        return Ok(());
    };
    let Some(sha) = f.branch_sha.clone() else {
        return Ok(());
    };
    let trunk = db.effective_default_branch().to_string();
    let dir = forge_git::git_worktree_for_branch(&f.branch_name).or_else(|| {
        db.config()
            .project_root
            .as_ref()
            .and_then(|p| p.to_str().map(String::from))
    });
    let Some(dir) = dir else {
        return if recorded.is_all() {
            Ok(())
        } else {
            Err(doubt("no checkout of the branch"))
        };
    };
    match expected_packages(&dir, &trunk, &sha) {
        Ok(None) => Ok(()),
        Ok(Some(expected)) => verify_package_selection(&expected, &recorded),
        Err(_) if recorded.is_all() => Ok(()),
        Err(why) => Err(doubt(&why)),
    }
}

fn doubt(why: &str) -> String {
    format!(
        "the recorded package selection is scoped and trunk's selector could not be rerun ({why}), so only a run that recorded a full selection counts"
    )
}
