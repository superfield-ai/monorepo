//! Per-check evidence carry-forward, shadow mode only
//! (`ci-per-check-evidence-carry-forward`; the monorepo's
//! `docs/technical/agentic-development/07-ast-and-ci-selection.md`, "Carry
//! evidence forward when trunk advances", and `docs/engineering-strategy.md`
//! section 4, "Per-check evidence carry-forward").
//!
//! A feature is green on candidate `C`. Trunk advances and the branch merges
//! it, so the new candidate is `C'`. This module decides, one check at a time,
//! whether `C`'s result for a check would still hold on `C'`: the check passed
//! on `C`, and the fingerprint of its inputs is the same on both. Every check
//! result carries that fingerprint. It hashes four things, each computed by
//! forgectl outside the candidate (`forge_workflow::evidence_reuse`):
//!
//! - the dependency closure: the files of the check's package and of every
//!   package it reaches, as trunk's selector (`ci/affected-packages.py
//!   --closure`) draws the graph;
//! - the read inputs: the files the closure's sources embed with
//!   `include_str!`, `include_bytes!` or `include!`;
//! - the global inputs: every file no package or lane owns and no docs glob
//!   covers (the lock file, the workspace manifest, `ci/`, `scripts/`,
//!   `.forgectl.yaml`), plus trunk-pinned barrier paths;
//! - the environment: the forgectl build, the CI workflow digest, the image,
//!   the command and the sandbox backend.
//!
//! What this build does with the decision is record it. The mode is
//! trunk-pinned (`ci.evidence_reuse.mode`): `off`, `shadow` or `enforce`.
//! `shadow` runs the full required set anyway, records which checks the rule
//! would have reused, and records a *miss* for every one of them that failed
//! on `C'`. A miss disables reuse for its input class, the check's package.
//! `enforce` is accepted and recorded as requested, but acts as `shadow`:
//! nothing here can let a reused result gate a merge
//! ([`ENFORCE_NOT_ACTIVATED`]). Turning it on is an owner decision after a
//! same-candidate shadow sample of at least two weeks with zero misses, and a
//! later feature.
//!
//! Fail closed throughout: an unknown fingerprint reruns its check, and any
//! failed precondition reruns the full set.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::plan::results::StepResultFile;
use crate::types::CheckOutcome;

/// The file the record sits in, beside the CI result it is about:
/// `ci/<sha>/<workflow>-<hash>/_evidence-reuse.yaml`. The underscore keeps it
/// apart from any step name.
pub const RECORD_FILE: &str = "_evidence-reuse.yaml";

/// The note every record carries while `enforce` is requested.
pub const ENFORCE_NOT_ACTIVATED: &str = "enforce is requested but not activated in this build: \
     reuse gates nothing until the owner approves it after a same-candidate shadow sample of at \
     least two weeks with zero misses";

/// The shortest sample, in seconds, the owner's activation review asks for.
pub const SAMPLE_SECONDS: u64 = 14 * 24 * 3600;

/// `ci.evidence_reuse.mode`, read from trunk only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReuseMode {
    #[default]
    Off,
    Shadow,
    Enforce,
}

impl ReuseMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ReuseMode::Off => "off",
            ReuseMode::Shadow => "shadow",
            ReuseMode::Enforce => "enforce",
        }
    }

    /// Whether this mode records fingerprints and decisions. `enforce` does,
    /// as `shadow`.
    pub fn records(self) -> bool {
        self != ReuseMode::Off
    }
}

/// `ci.evidence_reuse` in `.forgectl.yaml`. forgectl reads it from trunk's
/// commit only, so a branch cannot turn reuse on for itself or edit the
/// lists that govern its own admission.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EvidenceReuseSection {
    #[serde(default)]
    pub mode: ReuseMode,
    /// Checks that rerun every time: a package name, a `package/binary`
    /// check id, or a prefix ending in `*`. For a check with uncontrolled
    /// time, external state or a shared mutable resource.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_reusable: Vec<String>,
    /// More global inputs, as `crate::ownership::glob_covers` globs, beyond
    /// the files no package owns. A change to one refuses all reuse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub barriers: Vec<String>,
    /// The oldest green, in hours, whose checks may carry. `None` is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_hours: Option<u64>,
}

/// SHA-256 of `lines`, each ended by a newline, as lowercase hex.
pub fn digest_lines<I, S>(lines: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for line in lines {
        ctx.update(line.as_ref().as_bytes());
        ctx.update(b"\n");
    }
    crate::node::hex(ctx.finish().as_ref())
}

/// The fingerprints of one candidate's checks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InputFingerprints {
    /// Why nothing could be fingerprinted. Every check is unknown then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// The git blob id of trunk's `ci/affected-packages.py`, which drew the
    /// closures.
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub global_inputs: String,
    #[serde(default)]
    pub environment: String,
    /// One entry per package a check of this candidate belongs to.
    #[serde(default)]
    pub packages: BTreeMap<String, PackageInputs>,
}

/// The inputs of one package's checks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackageInputs {
    /// Hash over the closure's package names and every file they own.
    #[serde(default)]
    pub dependency_closure: String,
    #[serde(default)]
    pub closure_size: usize,
    /// Hash over every embedded file. `None` when [`Self::unknown`] says why
    /// they cannot be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_inputs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
}

impl InputFingerprints {
    /// The candidate-wide part, which a precondition compares whole.
    pub fn unknown_everywhere(why: impl Into<String>) -> Self {
        InputFingerprints {
            unknown: Some(why.into()),
            ..Default::default()
        }
    }

    /// The fingerprint of a check of `package`: its closure, read inputs,
    /// the global inputs and the environment, as one hash. `Err` says why it
    /// is unknown.
    pub fn check(&self, package: &str) -> Result<String, String> {
        if let Some(why) = &self.unknown {
            return Err(why.clone());
        }
        let Some(p) = self.packages.get(package) else {
            return Err(format!(
                "package {package} has no place in trunk's package graph"
            ));
        };
        if let Some(why) = &p.unknown {
            return Err(why.clone());
        }
        let Some(reads) = &p.read_inputs else {
            return Err(format!("the read inputs of {package} are unknown"));
        };
        Ok(digest_lines([
            self.global_inputs.as_str(),
            self.environment.as_str(),
            p.dependency_closure.as_str(),
            reads.as_str(),
        ]))
    }
}

/// One file in a candidate's tree: its path and git object id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub oid: String,
}

/// What trunk's selector said about the package graph (`--closure`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct Closures {
    pub packages: BTreeMap<String, ClosureEntry>,
    #[serde(default)]
    pub lanes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct ClosureEntry {
    pub dir: String,
    pub closure: Vec<String>,
}

/// A line of a candidate's Rust source that can read a file at build or run
/// time, as [`scan_read_line`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadHit {
    /// `include_str!("<literal>")` and its siblings: the literal, relative to
    /// the file.
    Embeds { file: String, target: String },
    /// A read this module cannot place: a non-literal `include*!`
    /// argument, a parent path (`"../"`), a walk up from
    /// `CARGO_MANIFEST_DIR`, or `git rev-parse --show-toplevel`.
    Unplaceable {
        file: String,
        line: u32,
        why: String,
    },
}

/// The `git grep -E` pattern that finds every line [`scan_read_line`] reads.
pub const READ_PATTERN: &str =
    r"include(_str|_bytes)?!|\.\./|show-toplevel|CARGO_MANIFEST_DIR.*(parent|ancestors)\(";

/// Every read on one source line.
pub fn scan_read_line(file: &str, line: u32, text: &str) -> Vec<ReadHit> {
    let mut hits = Vec::new();
    let mut rest = String::new();
    let mut tail = text;
    loop {
        let found = ["include_str!", "include_bytes!", "include!"]
            .iter()
            .filter_map(|m| tail.find(m).map(|at| (at, m.len())))
            .min();
        let Some((at, len)) = found else {
            rest.push_str(tail);
            break;
        };
        rest.push_str(&tail[..at]);
        let after = &tail[at + len..];
        match literal_argument(after) {
            Some((target, used)) => {
                hits.push(ReadHit::Embeds {
                    file: file.to_string(),
                    target,
                });
                tail = &after[used..];
            }
            None => {
                hits.push(ReadHit::Unplaceable {
                    file: file.to_string(),
                    line,
                    why: "an include macro whose argument is not one plain string literal"
                        .to_string(),
                });
                tail = after;
            }
        }
    }
    let up_from_manifest = rest.contains("CARGO_MANIFEST_DIR")
        && (rest.contains("parent(") || rest.contains("ancestors("));
    if rest.contains("\"../") || rest.contains("/../") {
        hits.push(ReadHit::Unplaceable {
            file: file.to_string(),
            line,
            why: "a parent path in a string".to_string(),
        });
    } else if up_from_manifest {
        hits.push(ReadHit::Unplaceable {
            file: file.to_string(),
            line,
            why: "a walk up from CARGO_MANIFEST_DIR".to_string(),
        });
    } else if rest.contains("show-toplevel") {
        hits.push(ReadHit::Unplaceable {
            file: file.to_string(),
            line,
            why: "a read relative to the repository's top level".to_string(),
        });
    }
    hits
}

/// `( "literal" )` at the start of `text`: the literal and the bytes used.
fn literal_argument(text: &str) -> Option<(String, usize)> {
    let open = text.len() - text.trim_start().len();
    let text_open = &text[open..];
    let after_paren = text_open.strip_prefix('(')?;
    let ws = after_paren.len() - after_paren.trim_start().len();
    let body = after_paren.trim_start().strip_prefix('"')?;
    let end = body.find('"')?;
    let literal = &body[..end];
    if literal.contains('\\') || literal.contains('{') {
        return None;
    }
    let after_lit = &body[end + 1..];
    let ws2 = after_lit.len() - after_lit.trim_start().len();
    after_lit.trim_start().strip_prefix(')')?;
    let used = open + 1 + ws + 1 + end + 1 + ws2 + 1;
    Some((literal.to_string(), used))
}

/// `base_dir/relative`, normalized. `None` when it climbs above the root.
fn resolve(base_dir: &str, relative: &str) -> Option<String> {
    if relative.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base_dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// The deepest package directory holding `path`, as the selector's `owner`.
fn owner<'a>(dirs: &'a BTreeMap<String, String>, path: &str) -> Option<&'a str> {
    let mut best: Option<(&str, usize)> = None;
    for (name, dir) in dirs {
        if dir.is_empty() {
            continue;
        }
        if (path == dir || path.starts_with(&format!("{dir}/")))
            && best.is_none_or(|(_, len)| dir.len() > len)
        {
            best = Some((name.as_str(), dir.len()));
        }
    }
    best.map(|(n, _)| n)
}

/// Everything [`fingerprint_tree`] reads besides the tree.
pub struct FingerprintInputs<'a> {
    pub selector: &'a str,
    pub closures: &'a Closures,
    /// The `when_only` globs of trunk's `docs` profile.
    pub docs: &'a [String],
    pub barriers: &'a [String],
    pub reads: &'a [ReadHit],
    pub environment: &'a [String],
    /// The packages whose checks need a fingerprint.
    pub wanted: &'a BTreeSet<String>,
}

/// The fingerprints of every wanted package of one candidate tree.
pub fn fingerprint_tree(tree: &[TreeEntry], inputs: &FingerprintInputs) -> InputFingerprints {
    let dirs: BTreeMap<String, String> = inputs
        .closures
        .packages
        .iter()
        .map(|(n, e)| (n.clone(), e.dir.clone()))
        .collect();
    let oids: BTreeMap<&str, &str> = tree
        .iter()
        .map(|e| (e.path.as_str(), e.oid.as_str()))
        .collect();
    let mut owned: BTreeMap<&str, Vec<&TreeEntry>> = BTreeMap::new();
    let mut global: Vec<String> = Vec::new();
    for entry in tree {
        let barrier = entry.path.ends_with("Cargo.lock")
            || inputs
                .barriers
                .iter()
                .any(|g| crate::ownership::glob_covers(g, &entry.path));
        match owner(&dirs, &entry.path) {
            Some(o) if !barrier => owned.entry(o).or_default().push(entry),
            _ => {
                let lane = inputs.closures.lanes.iter().any(|l| {
                    let l = l.trim_end_matches('/');
                    entry.path.starts_with(&format!("{l}/"))
                });
                let code = entry.path.starts_with("ci/") || entry.path.starts_with("scripts/");
                let document = !code
                    && inputs
                        .docs
                        .iter()
                        .any(|g| crate::ownership::glob_covers(g, &entry.path));
                if barrier || !(lane || document) {
                    global.push(format!("{}\0{}", entry.path, entry.oid));
                }
            }
        }
    }
    global.sort();
    let owner_hash: BTreeMap<&str, String> = owned
        .iter()
        .map(|(o, files)| {
            let mut lines: Vec<String> = files
                .iter()
                .map(|e| format!("{}\0{}", e.path, e.oid))
                .collect();
            lines.sort();
            (*o, digest_lines(lines))
        })
        .collect();
    let mut packages = BTreeMap::new();
    for name in inputs.wanted {
        let Some(entry) = inputs.closures.packages.get(name) else {
            packages.insert(
                name.clone(),
                PackageInputs {
                    unknown: Some(format!(
                        "package {name} has no place in trunk's package graph"
                    )),
                    ..Default::default()
                },
            );
            continue;
        };
        let members: BTreeSet<&str> = entry.closure.iter().map(String::as_str).collect();
        let closure = digest_lines(members.iter().map(|m| {
            format!(
                "{m}\0{}",
                owner_hash.get(m).map(String::as_str).unwrap_or("")
            )
        }));
        let mut unknown = None;
        let mut embedded: BTreeSet<String> = BTreeSet::new();
        for hit in inputs.reads {
            let file = match hit {
                ReadHit::Embeds { file, .. } | ReadHit::Unplaceable { file, .. } => file,
            };
            if !owner(&dirs, file).is_some_and(|o| members.contains(o)) {
                continue;
            }
            match hit {
                ReadHit::Embeds { file, target } => {
                    let base = file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                    match resolve(base, target).and_then(|p| oids.get(p.as_str()).map(|o| (p, o))) {
                        Some((p, oid)) => {
                            embedded.insert(format!("{p}\0{oid}"));
                        }
                        None => {
                            unknown.get_or_insert(format!(
                                "{file} embeds {target}, which is not a file of the tree"
                            ));
                        }
                    }
                }
                ReadHit::Unplaceable { file, line, why } => {
                    unknown.get_or_insert(format!(
                        "{file}:{line} reads an input the fingerprint cannot place ({why})"
                    ));
                }
            }
        }
        packages.insert(
            name.clone(),
            PackageInputs {
                dependency_closure: closure,
                closure_size: members.len(),
                read_inputs: unknown.is_none().then(|| digest_lines(&embedded)),
                unknown,
            },
        );
    }
    InputFingerprints {
        unknown: None,
        selector: inputs.selector.to_string(),
        global_inputs: digest_lines(&global),
        environment: digest_lines(inputs.environment),
        packages,
    }
}

/// What the rule decides for one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    /// Link the green result on `C` to `C'`'s admission record.
    Reuse,
    /// Run this check on `C'`.
    Rerun,
    /// A precondition failed: the full set runs on `C'`.
    Unknown,
}

/// One required check of `C'` and what the rule decided for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDecision {
    /// `package/test binary`.
    pub check: String,
    pub package: String,
    pub decision: Decision,
    pub reason: String,
    /// The matching fingerprint, for a reuse link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// What the check did on `C'`: `passed`, `failed` or `not-run`.
    pub outcome: String,
}

/// A check the rule would have reused that failed on `C'`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReuseMiss {
    pub check: String,
    /// The input class the miss disables: the check's package.
    pub package: String,
    pub fingerprint: String,
}

/// The admission record of one candidate, as shadow mode keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReuseRecord {
    /// The mode that acted: `shadow`. Nothing else is reachable.
    pub mode: String,
    /// The mode trunk asked for.
    pub requested: ReuseMode,
    /// Always false: no record gates a merge in this build.
    pub gates: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The candidate `C'`.
    pub sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub recorded_at: u64,
    /// Whether this run tested a composed tree of the speculative merge queue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
    pub fingerprints: InputFingerprints,
    /// The green `C` the checks would carry from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run: Option<String>,
    /// The failed precondition, `<code>: <detail>`. Every check is
    /// [`Decision::Unknown`] then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precondition: Option<String>,
    /// The full set ran on `C'` and reached a verdict, so each decision was
    /// checked against it.
    #[serde(default)]
    pub compared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckDecision>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub misses: Vec<ReuseMiss>,
}

/// The candidate `C'` as its own run recorded it.
pub struct Candidate<'a> {
    pub sha: &'a str,
    pub run_id: Option<&'a str>,
    pub fingerprints: InputFingerprints,
    /// The `ci.profiles` entry that ran, `None` for the full command.
    pub profile: Option<&'a str>,
    pub queued: bool,
    pub per_check: &'a [CheckOutcome],
    /// Green or red, not lost and not after an infrastructure rerun.
    pub decided: bool,
    pub recorded_at: u64,
}

/// The green `C`: its sha, its result and its own record.
pub struct Source<'a> {
    pub sha: &'a str,
    pub result: Option<&'a StepResultFile>,
    pub record: Option<&'a ReuseRecord>,
}

/// The trunk-pinned rules and what earlier records say.
pub struct Policy<'a> {
    pub requested: ReuseMode,
    pub section: &'a EvidenceReuseSection,
    /// Package to the miss that disabled it ([`disabled_classes`]).
    pub disabled: &'a BTreeMap<String, String>,
    /// Checks under an open flake audit (`ci-flake-audit-and-recheck-log`).
    pub audited: &'a BTreeSet<String>,
}

fn check_id(c: &CheckOutcome) -> String {
    format!("{}/{}", c.package, c.test_binary)
}

fn outcome(c: &CheckOutcome) -> &'static str {
    if c.failed > 0 {
        "failed"
    } else if c.passed > 0 {
        "passed"
    } else {
        "not-run"
    }
}

fn non_reusable(patterns: &[String], package: &str, check: &str) -> bool {
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => check.starts_with(prefix),
        None => p == package || p == check,
    })
}

/// The first failed precondition, as `<code>: <detail>`.
fn precondition(
    source: Option<&Source>,
    c: &Candidate,
    span: &Result<(), String>,
    policy: &Policy,
) -> Option<String> {
    let Some(source) = source else {
        return Some("no-source: no earlier green of this feature to carry".to_string());
    };
    if source.sha == c.sha {
        return Some("same-commit: the green is this same commit".to_string());
    }
    if let Some(why) = &c.fingerprints.unknown {
        return Some(format!("candidate-unknown: {why}"));
    }
    if c.queued {
        return Some(
            "unsupported-profile: the run tested a composed tree of the merge queue".to_string(),
        );
    }
    if let Err(why) = span {
        return Some(format!("span: {why}"));
    }
    let Some(result) = source.result else {
        return Some(format!(
            "source-missing: no CI result is recorded for the green at {}",
            source.sha
        ));
    };
    if result.conclusion != crate::StepConclusion::Success {
        return Some(format!(
            "source-not-green: the run at {} is not green",
            source.sha
        ));
    }
    if result.infrastructure_class.is_some()
        || result
            .attempts
            .iter()
            .any(|a| a.infrastructure_class.is_some())
    {
        return Some(format!(
            "source-infrastructure: the run at {} carries an infrastructure classification",
            source.sha
        ));
    }
    if result.per_check.is_empty() {
        return Some(format!(
            "source-no-per-check: the run at {} carries no per-check outcome",
            source.sha
        ));
    }
    if result.speculative_tree.is_some() {
        return Some(format!(
            "unsupported-profile: the run at {} tested a composed tree of the merge queue",
            source.sha
        ));
    }
    let source_profile = result.profile.as_deref();
    if source_profile != c.profile || c.profile == Some(crate::ci_profile::NO_CODE_PROFILE) {
        return Some(format!(
            "unsupported-profile: the green ran {} and this run {}",
            source_profile.unwrap_or("the full command"),
            c.profile.unwrap_or("the full command")
        ));
    }
    let Some(record) = source.record else {
        return Some(format!(
            "source-no-fingerprints: the run at {} predates fingerprint recording",
            source.sha
        ));
    };
    let old = &record.fingerprints;
    if let Some(why) = &old.unknown {
        return Some(format!("source-unknown: {why}"));
    }
    if old.selector != c.fingerprints.selector {
        return Some("selector-changed: trunk's package selector changed".to_string());
    }
    if old.global_inputs != c.fingerprints.global_inputs {
        return Some("global-changed: a global input changed".to_string());
    }
    if old.environment != c.fingerprints.environment {
        return Some("environment-changed: the execution environment changed".to_string());
    }
    if let Some(hours) = policy.section.max_age_hours {
        if c.recorded_at.saturating_sub(result.recorded_at) > hours * 3600 {
            return Some(format!(
                "too-old: the green at {} is older than {hours} hours",
                source.sha
            ));
        }
    }
    None
}

/// The shadow record of candidate `c` against the green `source`. `span` is
/// the clean-merge precondition from git: `Err` when a commit after the
/// green is not a clean merge of trunk.
pub fn decide(
    source: Option<Source>,
    c: Candidate,
    span: Result<(), String>,
    policy: &Policy,
) -> ReuseRecord {
    let failed = precondition(source.as_ref(), &c, &span, policy);
    let source_checks: BTreeMap<String, &CheckOutcome> = source
        .as_ref()
        .and_then(|s| s.result)
        .map(|r| r.per_check.iter().map(|o| (check_id(o), o)).collect())
        .unwrap_or_default();
    let old = source
        .as_ref()
        .and_then(|s| s.record)
        .map(|r| &r.fingerprints);
    let mut checks = Vec::new();
    for o in c.per_check {
        let id = check_id(o);
        let new_fp = c.fingerprints.check(&o.package);
        let (decision, reason, fingerprint) = if failed.is_some() {
            (Decision::Unknown, "precondition".to_string(), None)
        } else if non_reusable(&policy.section.non_reusable, &o.package, &id) {
            (
                Decision::Rerun,
                "marked non-reusable on trunk".to_string(),
                None,
            )
        } else if policy.audited.contains(&id) || policy.audited.contains(&o.package) {
            (
                Decision::Rerun,
                "under an open flake audit".to_string(),
                None,
            )
        } else if let Some(why) = policy.disabled.get(&o.package) {
            (Decision::Rerun, format!("reuse disabled: {why}"), None)
        } else {
            match (source_checks.get(&id), new_fp) {
                (None, _) => (
                    Decision::Rerun,
                    "did not run on the green".to_string(),
                    None,
                ),
                (Some(s), _) if outcome(s) != "passed" => (
                    Decision::Rerun,
                    "did not pass on the green".to_string(),
                    None,
                ),
                (_, Err(why)) => (Decision::Rerun, format!("fingerprint unknown: {why}"), None),
                (Some(_), Ok(fp)) => match old.map(|f| f.check(&o.package)) {
                    Some(Ok(was)) if was == fp => (
                        Decision::Reuse,
                        "fingerprint unchanged".to_string(),
                        Some(fp),
                    ),
                    Some(Ok(_)) => (
                        Decision::Rerun,
                        changed_part(old, &c.fingerprints, &o.package),
                        None,
                    ),
                    Some(Err(why)) => (
                        Decision::Rerun,
                        format!("fingerprint unknown on the green: {why}"),
                        None,
                    ),
                    None => (
                        Decision::Rerun,
                        "no fingerprint on the green".to_string(),
                        None,
                    ),
                },
            }
        };
        checks.push(CheckDecision {
            check: id,
            package: o.package.clone(),
            decision,
            reason,
            fingerprint,
            outcome: outcome(o).to_string(),
        });
    }
    let compared = failed.is_none() && c.decided;
    let misses = if compared {
        checks
            .iter()
            .filter(|d| d.decision == Decision::Reuse && d.outcome == "failed")
            .map(|d| ReuseMiss {
                check: d.check.clone(),
                package: d.package.clone(),
                fingerprint: d.fingerprint.clone().unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };
    ReuseRecord {
        mode: ReuseMode::Shadow.as_str().to_string(),
        requested: policy.requested,
        gates: false,
        note: (policy.requested == ReuseMode::Enforce).then(|| ENFORCE_NOT_ACTIVATED.to_string()),
        sha: c.sha.to_string(),
        run_id: c.run_id.map(str::to_string),
        recorded_at: c.recorded_at,
        queued: c.queued,
        fingerprints: c.fingerprints,
        source_sha: source.as_ref().map(|s| s.sha.to_string()),
        source_run: source
            .as_ref()
            .and_then(|s| s.record)
            .and_then(|r| r.run_id.clone()),
        precondition: failed,
        compared,
        checks,
        misses,
    }
}

fn changed_part(old: Option<&InputFingerprints>, new: &InputFingerprints, package: &str) -> String {
    let (Some(a), Some(b)) = (
        old.and_then(|o| o.packages.get(package)),
        new.packages.get(package),
    ) else {
        return "fingerprint changed".to_string();
    };
    if a.dependency_closure != b.dependency_closure {
        "fingerprint changed: dependency closure".to_string()
    } else {
        "fingerprint changed: read inputs".to_string()
    }
}

/// The input classes earlier misses disabled: package to the first miss.
pub fn disabled_classes(records: &[ReuseRecord]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for r in records {
        for m in &r.misses {
            out.entry(m.package.clone())
                .or_insert_with(|| format!("shadow miss on {} at {}", m.check, short(&r.sha)));
        }
    }
    out
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

impl ReuseRecord {
    pub fn count(&self, d: Decision) -> usize {
        self.checks.iter().filter(|c| c.decision == d).count()
    }

    /// The lines `show-feature`, `check-merge-ready` and `merge-feature`
    /// print, without indentation.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let head = match (&self.precondition, &self.source_sha) {
            (Some(why), _) => format!("full rerun ({why})"),
            (None, Some(src)) => format!(
                "would reuse {} of {} checks from the green at {}{}; {} rerun; {} miss(es){}",
                self.count(Decision::Reuse),
                self.checks.len(),
                short(src),
                self.source_run
                    .as_deref()
                    .map(|r| format!(" (run {r})"))
                    .unwrap_or_default(),
                self.count(Decision::Rerun),
                self.misses.len(),
                if self.compared {
                    ""
                } else {
                    "; not compared: the run on this candidate reached no verdict"
                }
            ),
            (None, None) => "no green to carry".to_string(),
        };
        out.push(format!(
            "evidence reuse: {} (requested {}, gates nothing): {head}",
            self.mode,
            self.requested.as_str()
        ));
        if let Some(note) = &self.note {
            out.push(format!("evidence reuse note: {note}"));
        }
        for m in &self.misses {
            out.push(format!(
                "evidence reuse miss: {} (reuse disabled for {})",
                m.check, m.package
            ));
        }
        out
    }
}

/// What the shadow sample shows, over every record in the store.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SampleReport {
    pub records: usize,
    /// Records that had a green to carry and every precondition held.
    pub comparisons: usize,
    /// Of those, the ones whose full run reached a verdict.
    pub compared: usize,
    /// Runs of the merge queue: their staleness is gone already.
    pub queued: usize,
    /// Failed preconditions by code.
    pub full_reruns: BTreeMap<String, usize>,
    pub checks_required: usize,
    pub checks_would_reuse: usize,
    /// Comparisons in which every required check would have carried.
    pub whole_run_carries: usize,
    pub misses: Vec<String>,
    pub first_at: Option<u64>,
    pub last_at: Option<u64>,
}

/// Fold every record into one report.
pub fn sample_report(records: &[ReuseRecord]) -> SampleReport {
    let mut r = SampleReport {
        records: records.len(),
        ..Default::default()
    };
    for rec in records {
        r.first_at = Some(
            r.first_at
                .map_or(rec.recorded_at, |t| t.min(rec.recorded_at)),
        );
        r.last_at = Some(
            r.last_at
                .map_or(rec.recorded_at, |t| t.max(rec.recorded_at)),
        );
        if rec.queued {
            r.queued += 1;
        }
        if let Some(why) = &rec.precondition {
            let code = why.split(':').next().unwrap_or(why).to_string();
            *r.full_reruns.entry(code).or_default() += 1;
            continue;
        }
        if rec.source_sha.is_none() {
            continue;
        }
        r.comparisons += 1;
        if rec.compared {
            r.compared += 1;
        }
        r.checks_required += rec.checks.len();
        let reuse = rec.count(Decision::Reuse);
        r.checks_would_reuse += reuse;
        if reuse == rec.checks.len() && reuse > 0 {
            r.whole_run_carries += 1;
        }
        for m in &rec.misses {
            r.misses.push(format!(
                "{} at {} ({})",
                m.check,
                short(&rec.sha),
                m.package
            ));
        }
    }
    r
}

impl SampleReport {
    pub fn days(&self) -> u64 {
        match (self.first_at, self.last_at) {
            (Some(a), Some(b)) => b.saturating_sub(a) / 86_400,
            _ => 0,
        }
    }

    /// Whether the sample meets the bar the owner's activation review asks
    /// for. Meeting it activates nothing.
    pub fn meets_the_bar(&self) -> bool {
        self.misses.is_empty()
            && self.compared > 0
            && match (self.first_at, self.last_at) {
                (Some(a), Some(b)) => b.saturating_sub(a) >= SAMPLE_SECONDS,
                _ => false,
            }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![
            format!(
                "evidence reuse sample: {} record(s) over {} day(s); {} comparison(s), {} checked against a full run; {} queue run(s)",
                self.records,
                self.days(),
                self.comparisons,
                self.compared,
                self.queued
            ),
            format!(
                "residual payoff: {} of {} required check(s) would have carried; {} run(s) would have carried whole",
                self.checks_would_reuse, self.checks_required, self.whole_run_carries
            ),
        ];
        for (code, n) in &self.full_reruns {
            out.push(format!("full rerun: {code}: {n}"));
        }
        for m in &self.misses {
            out.push(format!("miss: {m}"));
        }
        out.push(format!(
            "enforce: not activated; {} (a same-candidate sample of at least 14 days with zero misses, then owner approval)",
            if self.meets_the_bar() {
                "the sample meets the bar for the owner's review"
            } else {
                "the sample does not meet the bar yet"
            }
        ));
        out
    }
}

#[cfg(test)]
#[path = "evidence_reuse_tests.rs"]
mod tests;
