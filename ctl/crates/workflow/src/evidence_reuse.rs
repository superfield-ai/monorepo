//! Per-check evidence carry-forward, the git and store half
//! (`ci-per-check-evidence-carry-forward`). The rule itself, the record and
//! its fail-closed preconditions are [`forge_core::evidence_reuse`].
//!
//! When trunk's `.forgectl.yaml` sets `ci.evidence_reuse.mode` to `shadow`
//! (or `enforce`, which acts as `shadow` in this build), every `run-ci`
//! records an admission record beside its result: the fingerprint of each
//! check's inputs, and against the feature's earlier green, which checks the
//! rule would have reused, which it would have rerun and why, and which
//! reused check failed on this run anyway (a miss). The full required set
//! always runs, and nothing here is read by `check-merge-ready` or
//! `merge-feature` as evidence: they print the record and gate on the run.
//!
//! Everything is computed outside the candidate: the mode and the lists come
//! from trunk's commit only, and the closures from trunk's
//! `ci/affected-packages.py --closure`, run on the candidate's own package
//! graph. File contents are read from git objects at the candidate's sha.

use forge_core::evidence_reuse::{
    self as rule, Closures, EvidenceReuseSection, InputFingerprints, ReadHit, ReuseMode,
    ReuseRecord, TreeEntry,
};
use forge_core::plan::results::{ResultKey, StepResultFile};
use forge_core::Database;
use std::collections::BTreeSet;
use std::path::Path;

/// `ci.evidence_reuse` as committed on `trunk`. No fallback to the file on
/// disk: a branch cannot turn reuse on for itself.
pub(crate) fn pinned_section(db: &Database, trunk: &str) -> Option<EvidenceReuseSection> {
    let root = db.config().project_root.clone();
    let dir = root.as_ref().and_then(|p| p.to_str());
    let shown = forge_git::run_in("git", &["show", &format!("{trunk}:.forgectl.yaml")], dir);
    if !shown.exit_ok {
        return None;
    }
    forge_core::config::ProjectConfig::parse(&shown.stdout)
        .ok()?
        .ci
        .evidence_reuse
}

/// The checks under an open flake audit (`ci-flake-audit-and-recheck-log`),
/// by package: the package of every audit in the plan store that is not
/// closed. `rule::decide` matches a check by its id or its package, so a
/// check in such a package always reruns. An audit still being graded counts
/// too: its test is suspect before the grade as much as after it.
pub(crate) fn open_flake_audits(db: &Database) -> BTreeSet<String> {
    forge_core::flake_audit::open_packages(&db.flake_audits)
}

fn git_in(dir: &str, args: &[&str]) -> Result<String, String> {
    let out = forge_git::run_in("git", args, Some(dir));
    if out.exit_ok {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            out.stderr.trim()
        ))
    }
}

/// Every file of `sha`'s tree with its object id.
fn tree_at(dir: &str, sha: &str) -> Result<Vec<TreeEntry>, String> {
    let listed = git_in(dir, &["ls-tree", "-r", "-z", "--full-tree", sha])?;
    let mut out = Vec::new();
    for record in listed.split('\0').filter(|r| !r.is_empty()) {
        let (meta, path) = record
            .split_once('\t')
            .ok_or_else(|| format!("unreadable ls-tree line: {record}"))?;
        let oid = meta
            .split_whitespace()
            .nth(2)
            .ok_or_else(|| format!("unreadable ls-tree line: {record}"))?;
        out.push(TreeEntry {
            path: path.to_string(),
            oid: oid.to_string(),
        });
    }
    Ok(out)
}

/// Every Rust line of `sha` that can read a file ([`rule::READ_PATTERN`]).
fn reads_at(dir: &str, sha: &str) -> Result<Vec<ReadHit>, String> {
    let out = forge_git::run_in(
        "git",
        &["grep", "-nIE", "-e", rule::READ_PATTERN, sha, "--", "*.rs"],
        Some(dir),
    );
    // `git grep` exits 1 with no output when nothing matches.
    if !out.exit_ok && !(out.stdout.is_empty() && out.stderr.trim().is_empty()) {
        return Err(format!("git grep at {sha} failed: {}", out.stderr.trim()));
    }
    let prefix = format!("{sha}:");
    let mut hits = Vec::new();
    for line in out.stdout.lines() {
        let rest = line.strip_prefix(prefix.as_str()).unwrap_or(line);
        let mut parts = rest.splitn(3, ':');
        let (Some(file), Some(n), Some(text)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        hits.extend(rule::scan_read_line(file, n.parse().unwrap_or(0), text));
    }
    Ok(hits)
}

/// What trunk's selector draws for the package graph of the checkout `dir`.
fn closures_in(dir: &str, trunk: &str) -> Result<(String, Closures), String> {
    let selector_path = "ci/affected-packages.py";
    let blob = git_in(dir, &["rev-parse", &format!("{trunk}:{selector_path}")])
        .map_err(|_| format!("trunk ({trunk}) holds no {selector_path}"))?;
    let selector = git_in(dir, &["show", &format!("{trunk}:{selector_path}")])?;
    let scratch = Scratch::new()?;
    let put = |name: &str, text: &str| -> Result<String, String> {
        let p = scratch.0.join(name);
        std::fs::write(&p, text).map_err(|e| format!("could not write {}: {e}", p.display()))?;
        Ok(p.display().to_string())
    };
    let selector_file = put("affected-packages.py", &selector)?;
    let meta = forge_git::run_in(
        "cargo",
        &[
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ],
        Some(dir),
    );
    if !meta.exit_ok {
        return Err(format!("cargo metadata failed: {}", meta.stderr.trim()));
    }
    let meta_file = put("meta.json", &meta.stdout)?;
    let files = git_in(dir, &["ls-files"])?;
    let nodes: Vec<&str> = files
        .lines()
        .filter(|p| {
            (*p == "package.json" || p.ends_with("/package.json"))
                && !p.split('/').any(|c| c == "node_modules")
        })
        .collect();
    let nodes_file = put("nodes", &nodes.join("\n"))?;
    let answer = forge_git::run_in(
        "python3",
        &[
            "-I",
            &selector_file,
            "--metadata",
            &meta_file,
            "--nodes",
            &nodes_file,
            "--closure",
        ],
        Some(dir),
    );
    if !answer.exit_ok {
        return Err(format!(
            "trunk's selector could not draw the closures: {}",
            answer.stderr.trim()
        ));
    }
    let closures: Closures = serde_json::from_str(&answer.stdout)
        .map_err(|e| format!("trunk's selector printed no closure record: {e}"))?;
    Ok((blob.trim().to_string(), closures))
}

/// The fingerprints of `sha`'s checks of the `wanted` packages, computed in
/// the checkout `dir` (whose HEAD must be `sha`). Unknown, with the reason,
/// on any doubt.
pub(crate) fn candidate_fingerprints(
    dir: Option<&str>,
    trunk: &str,
    sha: &str,
    section: &EvidenceReuseSection,
    docs: &[String],
    environment: &[String],
    wanted: &BTreeSet<String>,
) -> InputFingerprints {
    let Some(dir) = dir else {
        return InputFingerprints::unknown_everywhere("no checkout of the branch");
    };
    let compute = || -> Result<InputFingerprints, String> {
        let head = git_in(dir, &["rev-parse", "HEAD"])?;
        if head.trim() != sha {
            return Err(format!("the checkout at {dir} is not at {sha}"));
        }
        let (selector, closures) = closures_in(dir, trunk)?;
        let tree = tree_at(dir, sha)?;
        let reads = reads_at(dir, sha)?;
        Ok(rule::fingerprint_tree(
            &tree,
            &rule::FingerprintInputs {
                selector: &selector,
                closures: &closures,
                docs,
                barriers: &section.barriers,
                reads: &reads,
                environment,
                wanted,
            },
        ))
    };
    compute().unwrap_or_else(InputFingerprints::unknown_everywhere)
}

/// The environment lines the fingerprint hashes: the forgectl build, the CI
/// workflow digest and image, the commands, the profile and the backend.
pub(crate) fn environment_lines(
    db: &Database,
    commands: &[String],
    profile: Option<&str>,
    result: &StepResultFile,
) -> Vec<String> {
    let mut lines = vec![
        format!(
            "forgectl {} {}",
            env!("CARGO_PKG_VERSION"),
            forge_core::GIT_COMMIT
        ),
        format!("workflow {}", db.config().ci_cost_workflow_hash()),
        format!("image {}", db.effective_ci_image()),
        format!("profile {}", profile.unwrap_or("full")),
        format!(
            "sandbox {}",
            result
                .sandbox
                .as_ref()
                .map(|s| s.backend.as_str())
                .unwrap_or("unrecorded")
        ),
    ];
    lines.extend(commands.iter().map(|c| format!("command {c}")));
    lines
}

/// The `when_only` globs of trunk's `docs` profile.
fn docs_globs(db: &Database, trunk: &str) -> Vec<String> {
    crate::scope::pinned_profiles(db, trunk)
        .into_iter()
        .find(|p| p.name == forge_core::ci_profile::NO_CODE_PROFILE)
        .map(|p| p.when_only)
        .unwrap_or_default()
}

fn key_of(db: &Database, sha: &str) -> ResultKey {
    ResultKey {
        sha: sha.to_string(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
    }
}

/// One finished run, as `run_ci` hands it over.
pub(crate) struct ShadowRun<'a> {
    /// The feature's earlier green (`scope::carry_base`), read before this
    /// run's verdict replaced it.
    pub source: Option<String>,
    pub worktree: Option<&'a str>,
    pub trunk: &'a str,
    pub result: &'a StepResultFile,
    pub run_id: Option<&'a str>,
    pub queued: bool,
    /// Green or red, not lost, and not after an infrastructure rerun.
    pub decided: bool,
    pub commands: &'a [String],
}

/// Record the admission record of one run when trunk's mode asks for it.
/// `None` when the mode is off; otherwise the note `run-ci` prints.
pub(crate) fn record_shadow(db: &Database, run: ShadowRun) -> Option<String> {
    let section = pinned_section(db, run.trunk)?;
    if !section.mode.records() {
        return None;
    }
    let store = db.config().store_path.clone()?;
    let record = shadow_record(db, &store, &section, run);
    let key = key_of(db, &record.sha);
    let note =
        match forge_core::plan::results::write_beside(&store, &key, rule::RECORD_FILE, &record) {
            Ok(()) => record.lines().join("; "),
            Err(why) => format!("evidence reuse record not written: {why}"),
        };
    Some(note)
}

/// The record itself, without writing it.
pub(crate) fn shadow_record(
    db: &Database,
    store: &Path,
    section: &EvidenceReuseSection,
    run: ShadowRun,
) -> ReuseRecord {
    let result = run.result;
    let wanted: BTreeSet<String> = result.per_check.iter().map(|c| c.package.clone()).collect();
    let env = environment_lines(db, run.commands, result.profile.as_deref(), result);
    let fingerprints = if run.queued {
        InputFingerprints::unknown_everywhere("the run tested a composed tree of the merge queue")
    } else {
        candidate_fingerprints(
            run.worktree,
            run.trunk,
            &result.sha,
            section,
            &docs_globs(db, run.trunk),
            &env,
            &wanted,
        )
    };
    let source_result = run
        .source
        .as_deref()
        .and_then(|s| forge_core::plan::results::read_step_result(store, &key_of(db, s), "ci"));
    let source_record: Option<ReuseRecord> = run.source.as_deref().and_then(|s| {
        forge_core::plan::results::read_beside(store, &key_of(db, s), rule::RECORD_FILE)
    });
    let span = match run.source.as_deref() {
        Some(green) if green != result.sha => {
            crate::scope::first_parent_span(run.worktree, run.trunk, green, &result.sha)
                .and_then(|span| forge_core::ci_profile::clean_trunk_merges(green, &span))
        }
        _ => Ok(()),
    };
    let earlier: Vec<ReuseRecord> =
        forge_core::plan::results::read_all_beside(store, rule::RECORD_FILE);
    let disabled = rule::disabled_classes(&earlier);
    let audited = open_flake_audits(db);
    rule::decide(
        run.source.as_deref().map(|sha| rule::Source {
            sha,
            result: source_result.as_ref(),
            record: source_record.as_ref(),
        }),
        rule::Candidate {
            sha: &result.sha,
            run_id: run.run_id,
            fingerprints,
            profile: result.profile.as_deref(),
            queued: run.queued,
            per_check: &result.per_check,
            decided: run.decided,
            recorded_at: result.recorded_at,
        },
        span,
        &rule::Policy {
            requested: section.mode,
            section,
            disabled: &disabled,
            audited: &audited,
        },
    )
}

/// The record of `feature_id`'s current head, if one was written.
pub fn recorded_evidence_reuse(db: &Database, feature_id: &str) -> Option<ReuseRecord> {
    let sha = db.features.get(feature_id)?.branch_sha.clone()?;
    let store = db.config().store_path.clone()?;
    forge_core::plan::results::read_beside(&store, &key_of(db, &sha), rule::RECORD_FILE)
}

/// The lines `show-feature`, `check-merge-ready` and `merge-feature` print
/// for the feature's current head; empty when no record exists (the mode
/// was off, or the run predates it).
pub fn evidence_reuse_lines(db: &Database, feature_id: &str) -> Vec<String> {
    recorded_evidence_reuse(db, feature_id)
        .map(|r| r.lines())
        .unwrap_or_default()
}

/// The shadow sample over every record in the plan store, and the mode
/// trunk asks for.
pub fn evidence_reuse_report(db: &Database) -> (rule::SampleReport, ReuseMode) {
    let trunk = db.effective_default_branch().to_string();
    let mode = pinned_section(db, &trunk)
        .map(|s| s.mode)
        .unwrap_or_default();
    let records: Vec<ReuseRecord> = db
        .config()
        .store_path
        .as_ref()
        .map(|s| forge_core::plan::results::read_all_beside(s, rule::RECORD_FILE))
        .unwrap_or_default();
    (rule::sample_report(&records), mode)
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Result<Scratch, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "forgectl-evidence-reuse-{}-{}",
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
