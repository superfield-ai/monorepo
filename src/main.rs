use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

// --- Enums ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum FeatureStatus {
    Proposed,
    Specced,
    InProgress,
    Coded,
    Qa,
    Wontfix,
    Merged,
}

impl FeatureStatus {
    fn is_done(self) -> bool {
        matches!(self, FeatureStatus::Merged | FeatureStatus::Wontfix)
    }

    fn ordinal(self) -> u8 {
        match self {
            FeatureStatus::Proposed => 0,
            FeatureStatus::Specced => 1,
            FeatureStatus::InProgress => 2,
            FeatureStatus::Coded => 3,
            FeatureStatus::Qa => 4,
            FeatureStatus::Wontfix => 5,
            FeatureStatus::Merged => 6,
        }
    }
}

impl std::fmt::Display for FeatureStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            FeatureStatus::Proposed => "proposed",
            FeatureStatus::Specced => "specced",
            FeatureStatus::Wontfix => "wontfix",
            FeatureStatus::InProgress => "in-progress",
            FeatureStatus::Coded => "coded",
            FeatureStatus::Qa => "qa",
            FeatureStatus::Merged => "merged",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for FeatureStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proposed" => Ok(FeatureStatus::Proposed),
            "specced" => Ok(FeatureStatus::Specced),
            "wontfix" => Ok(FeatureStatus::Wontfix),
            "in-progress" => Ok(FeatureStatus::InProgress),
            "coded" => Ok(FeatureStatus::Coded),
            "qa" => Ok(FeatureStatus::Qa),
            "merged" => Ok(FeatureStatus::Merged),
            _ => Err(format!("unknown status: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum GateVerdict {
    Pass,
    Advisory,
    Fail,
    Blocker,
    None,
}

impl GateVerdict {
    fn is_acceptable(self) -> bool {
        matches!(self, GateVerdict::Pass | GateVerdict::Advisory)
    }
}

impl std::fmt::Display for GateVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            GateVerdict::Pass => "pass",
            GateVerdict::Advisory => "advisory",
            GateVerdict::Fail => "fail",
            GateVerdict::Blocker => "blocker",
            GateVerdict::None => "none",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for GateVerdict {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pass" => Ok(GateVerdict::Pass),
            "advisory" => Ok(GateVerdict::Advisory),
            "fail" => Ok(GateVerdict::Fail),
            "blocker" => Ok(GateVerdict::Blocker),
            "none" => Ok(GateVerdict::None),
            _ => Err(format!("unknown verdict: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum FeatureKind {
    Feature,
    DevScout,
    Chore,
}

impl std::fmt::Display for FeatureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            FeatureKind::Feature => "feature",
            FeatureKind::DevScout => "dev-scout",
            FeatureKind::Chore => "chore",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for FeatureKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "feature" => Ok(FeatureKind::Feature),
            "dev-scout" => Ok(FeatureKind::DevScout),
            "chore" => Ok(FeatureKind::Chore),
            _ => Err(format!("unknown kind: {}", s)),
        }
    }
}

// --- Data structs ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Feature {
    id: String,
    problem: String,
    branch_name: String,
    status: FeatureStatus,
    acceptance_criteria: Vec<String>,
    test_plan: Vec<String>,
    agent_handoff: String,

    // dependency graph
    dependencies: Vec<String>,
    parallel_safe: bool,
    parallel_group: Option<String>,
    kind: FeatureKind,
    risk: u8,
    expected_touchpoints: Vec<String>,
    test_surfaces: Vec<String>,

    // PR (1 feature = 1 PR — local branch in this implementation)
    pr_number: Option<u32>,
    pr_head_sha: Option<String>,
    pr_is_draft: bool,
    pr_mergeable: bool,

    // CI
    ci_checks_green: bool,
    ci_tests_collected: u32,
    ci_tests_executed: u32,

    // review/gate
    compliance_verdict: GateVerdict,
    compliance_head_sha: Option<String>,
    review_verdict: GateVerdict,
    review_head_sha: Option<String>,
    spec_quality: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParallelGroup {
    name: String,
    feature_ids: Vec<String>,
    depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Phase {
    id: String,
    name: String,
    goal: String,
    feature_ids: Vec<String>,
    release_id: Option<String>,
    depends_on: Vec<String>,
    parallelizable: bool,
    serialization_reason: Option<String>,
    parallel_groups: Vec<ParallelGroup>,
    scout_feature_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Release {
    id: String,
    phase_ids: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Database {
    features: HashMap<String, Feature>,
    phases: HashMap<String, Phase>,
    releases: HashMap<String, Release>,
}

fn phase_status_label(done: bool, blocked: bool) -> &'static str {
    if done {
        "DONE"
    } else if blocked {
        "BLOCKED"
    } else {
        "OPEN"
    }
}

// --- Shell command helpers ---

struct CmdResult {
    exit_ok: bool,
    stdout: String,
    stderr: String,
}

fn run_cmd(cmd: &str, args: &[&str]) -> CmdResult {
    let output = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run {} {}: {}", cmd, args.join(" "), e));
    match output {
        Ok(o) => CmdResult {
            exit_ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        },
        Err(e) => CmdResult {
            exit_ok: false,
            stdout: String::new(),
            stderr: e,
        },
    }
}

fn git_branch_exists(branch: &str) -> bool {
    run_cmd("git", &["rev-parse", "--verify", branch]).exit_ok
}

fn git_head_sha(branch: &str) -> Option<String> {
    let r = run_cmd("git", &["rev-parse", branch]);
    if r.exit_ok {
        Some(r.stdout.trim().to_string())
    } else {
        None
    }
}

fn git_is_ancestor(branch: &str, base: &str) -> bool {
    run_cmd("git", &["merge-base", "--is-ancestor", branch, base]).exit_ok
}

fn git_branch_ahead(branch: &str, base: &str) -> u32 {
    let r = run_cmd(
        "git",
        &["rev-list", "--count", &format!("{}..{}", base, branch)],
    );
    if r.exit_ok {
        r.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    }
}

fn git_merge_dry_run(branch: &str) -> bool {
    let r = run_cmd("git", &["merge-tree", "HEAD", branch]);
    r.exit_ok && !r.stdout.contains("CONFLICT")
}

fn git_current_branch() -> Option<String> {
    let r = run_cmd("git", &["branch", "--show-current"]);
    if r.exit_ok {
        let s = r.stdout.trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    } else {
        None
    }
}

// --- CI helpers ---

struct CiResult {
    green: bool,
    tests_collected: u32,
    tests_executed: u32,
}

fn run_ci_suite() -> CiResult {
    let check = run_cmd("cargo", &["check"]);
    let clippy = run_cmd("cargo", &["clippy", "--", "-D", "warnings"]);
    let fmt = run_cmd("cargo", &["fmt", "--", "--check"]);

    let green = check.exit_ok && clippy.exit_ok && fmt.exit_ok;

    let list_r = run_cmd("cargo", &["test", "--", "--list"]);
    let tests_collected: u32 = if list_r.exit_ok {
        list_r.stdout.lines().filter(|l| l.ends_with(':')).count() as u32
    } else {
        0
    };

    let test_r = run_cmd("cargo", &["test"]);
    let tests_executed: u32 = if test_r.exit_ok {
        test_r
            .stdout
            .lines()
            .filter(|l| l.contains("test result:"))
            .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
            .filter_map(|n| n.parse().ok())
            .next()
            .unwrap_or(0)
    } else {
        0
    };

    CiResult {
        green,
        tests_collected,
        tests_executed,
    }
}

// --- Database impl ---

impl Database {
    fn new() -> Self {
        Self::default()
    }

    fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        self.features.get_mut(id)
    }

    fn add_phase(&mut self, phase: Phase) {
        self.phases.insert(phase.id.clone(), phase);
    }

    fn get_phase_mut(&mut self, id: &str) -> Option<&mut Phase> {
        self.phases.get_mut(id)
    }

    fn add_release(&mut self, release: Release) {
        self.releases.insert(release.id.clone(), release);
    }

    fn get_release_mut(&mut self, id: &str) -> Option<&mut Release> {
        self.releases.get_mut(id)
    }

    fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let bytes =
            std::fs::read(path).map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        bincode::deserialize(&bytes)
            .map_err(|e| format!("failed to decode {}: {}", path.display(), e))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(".project-status.db.tmp");
        let bytes =
            bincode::serialize(self).map_err(|e| format!("failed to encode: {}", e))?;
        {
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("failed to create {}: {}", tmp.display(), e))?;
            f.write_all(&bytes)
                .map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
            f.sync_all()
                .map_err(|e| format!("failed to sync {}: {}", tmp.display(), e))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {}",
                tmp.display(),
                path.display(),
                e
            )
        })
    }

    fn phase_complete(&self, phase_id: &str) -> bool {
        match self.phases.get(phase_id) {
            Some(phase) => phase
                .feature_ids
                .iter()
                .all(|fid| self.features.get(fid).is_some_and(|f| f.status.is_done())),
            None => false,
        }
    }

    fn phase_blocked(&self, phase_id: &str) -> Vec<String> {
        let mut blockers = Vec::new();
        if let Some(phase) = self.phases.get(phase_id) {
            for dep_id in &phase.depends_on {
                if !self.phase_complete(dep_id) {
                    blockers.push(dep_id.clone());
                }
            }
        }
        blockers
    }

    fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies
                .iter()
                .all(|dep_id| self.features.get(dep_id).is_some_and(|d| d.status.is_done()))
        })
    }

    fn has_cycle(&self, feature_id: &str, dep: &str) -> bool {
        let mut stack = vec![dep.to_string()];
        let mut visited = HashSet::new();
        while let Some(current) = stack.pop() {
            if current == feature_id {
                return true;
            }
            if !visited.insert(current.clone()) {
                continue;
            }
            if let Some(f) = self.features.get(&current) {
                for d in &f.dependencies {
                    stack.push(d.clone());
                }
            }
        }
        false
    }

    fn status_transition_valid(from: FeatureStatus, to: FeatureStatus) -> bool {
        if to == FeatureStatus::Wontfix || to == FeatureStatus::Merged {
            return true;
        }
        to.ordinal() > from.ordinal()
    }

    fn ready_features(&self) -> Vec<String> {
        let mut ready = Vec::new();
        for (id, feature) in &self.features {
            if feature.status.is_done() {
                continue;
            }
            if !self.feature_deps_closed(id) {
                continue;
            }
            if let Some(phase_id) = self
                .phases
                .values()
                .find(|p| p.feature_ids.contains(id))
                .map(|p| p.id.clone())
            {
                if !self.phase_blocked(&phase_id).is_empty() {
                    continue;
                }
            }
            ready.push(id.clone());
        }
        ready
    }

    fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        let f = match self.features.get(feature_id) {
            Some(f) => f,
            None => return vec!["feature-not-found"],
        };
        if f.status.is_done() {
            return vec!["already-done"];
        }
        let mut reasons = Vec::new();
        if f.pr_is_draft {
            reasons.push("pr-is-draft");
        }
        if !f.ci_checks_green {
            reasons.push("checks-not-green");
        }
        if f.ci_tests_executed == 0 && f.status != FeatureStatus::Proposed {
            reasons.push("tests-did-not-execute");
        }
        if !f.compliance_verdict.is_acceptable() {
            reasons.push("compliance-fail");
        }
        if f.compliance_head_sha.as_deref() != f.pr_head_sha.as_deref() {
            reasons.push("compliance-stale");
        }
        if !f.review_verdict.is_acceptable() {
            reasons.push("review-fail");
        }
        if f.review_head_sha.as_deref() != f.pr_head_sha.as_deref() {
            reasons.push("review-stale");
        }
        if f.pr_number.is_none() {
            reasons.push("no-pr");
        }
        if !f.pr_mergeable && f.pr_number.is_some() {
            reasons.push("pr-not-mergeable");
        }
        reasons
    }

    // --- Local sync methods ---

    fn sync_branch(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        if !git_branch_exists(&branch) {
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
        }

        let sha = git_head_sha(&branch).ok_or("failed to get HEAD SHA")?;
        let merged = git_is_ancestor(&branch, "main");
        let ahead = git_branch_ahead(&branch, "main");
        let mergeable = if merged {
            true
        } else {
            git_merge_dry_run(&branch)
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.pr_head_sha = Some(sha.clone());
        f.pr_is_draft = ahead > 0 && !merged;
        f.pr_mergeable = mergeable;

        Ok(format!(
            "{}: branch='{}' sha={} merged={} ahead={} mergeable={}",
            feature_id, branch, &sha[..8], merged, ahead, mergeable
        ))
    }

    fn run_ci(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        if !git_branch_exists(&branch) {
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
        }

        let r = run_cmd("git", &["checkout", &branch]);
        if !r.exit_ok {
            return Err(format!("failed to checkout {}: {}", branch, r.stderr));
        }

        let ci = run_ci_suite();

        let r = run_cmd("git", &["checkout", "main"]);
        if !r.exit_ok {
            eprintln!("warning: failed to checkout main: {}", r.stderr);
        }

        let f = self.features.get_mut(feature_id).unwrap();
        f.ci_checks_green = ci.green;
        f.ci_tests_collected = ci.tests_collected;
        f.ci_tests_executed = ci.tests_executed;

        Ok(format!(
            "{}: green={} collected={} executed={}",
            feature_id, ci.green, ci.tests_collected, ci.tests_executed
        ))
    }

    fn sync_compliance(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.pr_head_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let check = run_cmd("cargo", &["check"]);
        let clippy = run_cmd("cargo", &["clippy", "--", "-D", "warnings"]);
        let fmt = run_cmd("cargo", &["fmt", "--", "--check"]);

        let verdict = if check.exit_ok && clippy.exit_ok && fmt.exit_ok {
            GateVerdict::Pass
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.compliance_verdict = verdict;
        f.compliance_head_sha = Some(sha.clone());

        Ok(format!("{}: compliance={} sha={}", feature_id, verdict, &sha[..8]))
    }

    fn sync_review(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.pr_head_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let f = self.features.get(feature_id).unwrap();
        let tests_ok = f.ci_tests_executed > 0 || f.status == FeatureStatus::Proposed;
        let coverage_ok = if f.ci_tests_collected > 0 {
            f.ci_tests_executed as f64 / f.ci_tests_collected as f64 >= 0.8
        } else {
            true
        };

        let verdict = if tests_ok && coverage_ok {
            GateVerdict::Pass
        } else if tests_ok {
            GateVerdict::Advisory
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.review_verdict = verdict;
        f.review_head_sha = Some(sha.clone());

        Ok(format!("{}: review={} sha={}", feature_id, verdict, &sha[..8]))
    }

    fn sync_all_feature(&mut self, feature_id: &str) -> Vec<String> {
        let mut msgs = Vec::new();
        if let Ok(m) = self.sync_branch(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_compliance(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_review(feature_id) {
            msgs.push(m);
        }
        msgs
    }

    fn select_next(&self) -> Option<String> {
        let ready = self.ready_features();
        if ready.is_empty() {
            return None;
        }

        let mut scored: Vec<(String, u8)> = ready
            .into_iter()
            .filter_map(|id| {
                let f = self.features.get(&id)?;
                let phase_order = self
                    .phases
                    .values()
                    .position(|p| p.feature_ids.contains(&id))
                    .unwrap_or(99) as u8;
                Some((id, phase_order.saturating_mul(10).saturating_add(f.risk)))
            })
            .collect();
        scored.sort_by_key(|(_, score)| *score);
        scored.into_iter().next().map(|(id, _)| id)
    }

    fn phase_position(&self, feature_id: &str) -> Option<String> {
        let _f = self.features.get(feature_id)?;
        let phase = self
            .phases
            .values()
            .find(|p| p.feature_ids.iter().any(|f| f == feature_id))?;
        let phase_order = self
            .phases
            .values()
            .position(|p| p.id == phase.id)
            .unwrap_or(0)
            + 1;
        let pos_in_phase = phase
            .feature_ids
            .iter()
            .position(|fid| fid == feature_id)
            .unwrap_or(0)
            + 1;
        let blocked = self.phase_blocked(&phase.id);
        let deps_closed = self.feature_deps_closed(feature_id);

        Some(format!(
            "phase {} '{}' (#{}/{}), pos {}/{}, deps_closed={}, blocked=[{}]",
            phase.id,
            phase.name,
            phase_order,
            self.phases.len(),
            pos_in_phase,
            phase.feature_ids.len(),
            deps_closed,
            blocked.join(", ")
        ))
    }

    fn audit_features(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (id, f) in &self.features {
            if f.status.is_done() {
                continue;
            }
            if f.acceptance_criteria.is_empty() {
                issues.push(format!("{}: missing acceptance_criteria", id));
            }
            if f.test_plan.is_empty() {
                issues.push(format!("{}: missing test_plan", id));
            }
            if f.problem.is_empty() {
                issues.push(format!("{}: missing problem", id));
            }
            if f.risk == 0 || f.risk > 10 {
                issues.push(format!("{}: risk {} out of range 1-10", id, f.risk));
            }
            if !self
                .phases
                .values()
                .any(|p| p.feature_ids.contains(id))
            {
                issues.push(format!("{}: not assigned to any phase", id));
            }
            if !git_branch_exists(&f.branch_name) {
                issues.push(format!("{}: branch '{}' does not exist", id, f.branch_name));
            }
        }
        issues
    }

    fn audit_phases(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (id, p) in &self.phases {
            if p.goal.is_empty() {
                issues.push(format!("{}: missing goal", id));
            }
            if p.feature_ids.is_empty() {
                issues.push(format!("{}: no features", id));
            }
            for dep in &p.depends_on {
                if !self.phases.contains_key(dep) {
                    issues.push(format!("{}: depends on nonexistent phase '{}'", id, dep));
                }
            }
            for fid in &p.feature_ids {
                if !self.features.contains_key(fid) {
                    issues.push(format!("{}: references missing feature '{}'", id, fid));
                }
            }
        }
        issues
    }

    fn audit_gates(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (id, f) in &self.features {
            if f.status.is_done() {
                continue;
            }
            if f.pr_head_sha.is_some() {
                if f.compliance_head_sha.as_deref() != f.pr_head_sha.as_deref() {
                    issues.push(format!(
                        "{}: compliance SHA stale (compliance={}, PR={})",
                        id,
                        f.compliance_head_sha.as_deref().unwrap_or("none"),
                        f.pr_head_sha.as_deref().unwrap_or("none")
                    ));
                }
                if f.review_head_sha.as_deref() != f.pr_head_sha.as_deref() {
                    issues.push(format!(
                        "{}: review SHA stale (review={}, PR={})",
                        id,
                        f.review_head_sha.as_deref().unwrap_or("none"),
                        f.pr_head_sha.as_deref().unwrap_or("none")
                    ));
                }
            }
        }
        issues
    }
}

// --- CLI ---

#[derive(Parser)]
#[command(name = "project-status")]
#[command(about = "In-memory engineering project status tracker")]
struct Cli {
    #[arg(long, default_value = ".project-status.db", global = true)]
    db: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    // --- Feature commands ---
    AddFeature {
        id: String,
        problem: String,
        branch_name: String,
        #[arg(long, default_value = "proposed")]
        status: FeatureStatus,
        #[arg(long, value_delimiter = ',')]
        acceptance_criteria: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        test_plan: Vec<String>,
        #[arg(long, default_value = "")]
        agent_handoff: String,
        #[arg(long, default_value = "feature")]
        kind: FeatureKind,
        #[arg(long, default_value = "5")]
        risk: u8,
        #[arg(long, value_delimiter = ',')]
        touchpoints: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        test_surfaces: Vec<String>,
    },
    SetStatus { id: String, status: FeatureStatus },
    SetPr {
        id: String,
        #[arg(long)]
        number: u32,
        #[arg(long)]
        sha: String,
    },
    SetCi {
        id: String,
        #[arg(long)]
        green: Option<bool>,
        #[arg(long)]
        collected: Option<u32>,
        #[arg(long)]
        executed: Option<u32>,
    },
    SetCompliance { id: String, verdict: GateVerdict },
    SetReview { id: String, verdict: GateVerdict },
    AddDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    RemoveDependency {
        feature: String,
        #[arg(short = 'd', long = "depends-on")]
        depends_on: String,
    },
    SetParallelSafe { id: String, #[arg(long)] safe: bool },
    SetParallelGroup { id: String, #[arg(long)] group: Option<String> },
    SetKind { id: String, kind: FeatureKind },
    SetRisk { id: String, risk: u8 },
    SetHandoff { id: String, handoff: String },
    SetSpecQuality { id: String, quality: Option<String> },
    SetTouchpoints { id: String, #[arg(value_delimiter = ',')] touchpoints: Vec<String> },
    SetTestSurfaces { id: String, #[arg(value_delimiter = ',')] surfaces: Vec<String> },
    ListFeatures,
    ShowFeature { id: String },

    // --- Phase commands ---
    AddPhase { id: String, #[arg(long)] name: String, #[arg(long)] goal: String },
    PhaseAddFeature { phase_id: String, feature_id: String },
    PhaseRemoveFeature { phase_id: String, feature_id: String },
    SetPhaseDepends { phase_id: String, #[arg(short = 'd', long = "depends-on")] depends_on: String },
    RemovePhaseDepends { phase_id: String, #[arg(short = 'd', long = "depends-on")] depends_on: String },
    SetPhaseParallel { phase_id: String, parallel: bool },
    SetSerializationReason { phase_id: String, reason: Option<String> },
    SetScoutFeature { phase_id: String, feature_id: Option<String> },
    AddParallelGroup { phase_id: String, group_name: String, #[arg(value_delimiter = ',')] feature_ids: Vec<String> },
    RemoveParallelGroup { phase_id: String, group_name: String },
    ListPhases,
    ShowPhase { id: String },

    // --- Release commands ---
    AddRelease { id: String },
    ReleaseAddPhase { release_id: String, phase_id: String },
    ReleaseRemovePhase { release_id: String, phase_id: String },
    ListReleases,

    // --- Query commands ---
    ShowReady,
    ShowWaterfall,
    CheckMergeReady { id: String },
    CheckPhaseComplete { id: String },
    CheckReleaseReady { id: String },
    Export,
    Shell,

    // --- Tier 1: Local sync ---
    /// Sync feature branch state from local git
    SyncBranch { id: String },
    /// Run local CI suite (check, clippy, fmt, test)
    RunCi { id: String },
    /// Run compliance checks and record verdict
    SyncCompliance { id: String },
    /// Run review checks and record verdict
    SyncReview { id: String },
    /// Full sync: branch + compliance + review
    SyncAll { id: String },
    /// Sync all non-terminal features
    SyncAllFeatures,

    // --- Tier 2: Selection ---
    /// Pick the best feature to develop next
    SelectNext,
    /// Show where a feature sits in the execution queue
    PlanPosition { id: String },
    /// Dashboard: counts by status, phase completion, release readiness
    StatusSummary,

    // --- Tier 3: Mutation workflows ---
    /// Merge a ready feature's branch into main
    MergeFeature { id: String },
    /// Validate and wire up a new feature
    RegisterFeature { id: String },

    // --- Tier 4: Auto loop ---
    /// One iteration of the auto loop
    Tick,
    /// Run auto loop for N iterations (default: forever)
    AutoLoop { #[arg(long, default_value = "0")] max: u32 },
    /// Re-run CI on stalled features
    RetryStalled,
    /// Auto-fix based on merge-ready reasons
    Remediate { id: String },
    /// Suggest what to unblock when nothing is ready
    IdleWork,

    // --- Tier 5: Audit ---
    /// Check all features for compliance
    AuditFeatures,
    /// Check all phases for compliance
    AuditPhases,
    /// Check all gate verdicts are fresh
    AuditGates,
}

// --- Command execution ---

fn execute_command(db: &mut Database, command: Commands) -> bool {
    match command {
        Commands::AddFeature {
            id, problem, branch_name, status, acceptance_criteria, test_plan,
            agent_handoff, kind, risk, touchpoints, test_surfaces,
        } => {
            if risk == 0 || risk > 10 {
                println!("Risk must be 1-10, got {}", risk);
                return false;
            }
            let feature = Feature {
                id: id.clone(), problem, branch_name, status, acceptance_criteria,
                test_plan, agent_handoff, dependencies: Vec::new(), parallel_safe: false,
                parallel_group: None, kind, risk, expected_touchpoints: touchpoints,
                test_surfaces, pr_number: None, pr_head_sha: None, pr_is_draft: true,
                pr_mergeable: false, ci_checks_green: false, ci_tests_collected: 0,
                ci_tests_executed: 0, compliance_verdict: GateVerdict::None,
                compliance_head_sha: None, review_verdict: GateVerdict::None,
                review_head_sha: None, spec_quality: None,
            };
            db.add_feature(feature);
            println!("Added feature {}", id);
            true
        }

        Commands::SetStatus { id, status } => match db.get_feature_mut(&id) {
            Some(f) => {
                if !Database::status_transition_valid(f.status, status) {
                    println!("Invalid transition: {} -> {} (status can only move forward)", f.status, status);
                    return false;
                }
                f.status = status;
                println!("Updated {} status to {}", id, f.status);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetPr { id, number, sha } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.pr_number = Some(number);
                f.pr_head_sha = Some(sha);
                f.pr_is_draft = false;
                println!("Linked PR #{} to {}", number, id);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetCi { id, green, collected, executed } => match db.get_feature_mut(&id) {
            Some(f) => {
                if let Some(g) = green { f.ci_checks_green = g; }
                if let Some(c) = collected { f.ci_tests_collected = c; }
                if let Some(e) = executed { f.ci_tests_executed = e; }
                println!("Updated CI for {}: green={} collected={} executed={}",
                    id, f.ci_checks_green, f.ci_tests_collected, f.ci_tests_executed);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetCompliance { id, verdict } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.compliance_verdict = verdict;
                f.compliance_head_sha = f.pr_head_sha.clone();
                println!("Compliance for {}: {}", id, verdict);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetReview { id, verdict } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.review_verdict = verdict;
                f.review_head_sha = f.pr_head_sha.clone();
                println!("Review for {}: {}", id, verdict);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::AddDependency { feature, depends_on } => {
            if !db.features.contains_key(&depends_on) {
                println!("Dependency {} not found", depends_on);
                return false;
            }
            if db.has_cycle(&feature, &depends_on) {
                println!("Adding {} -> {} would create a cycle", feature, depends_on);
                return false;
            }
            match db.get_feature_mut(&feature) {
                Some(f) => {
                    if !f.dependencies.contains(&depends_on) {
                        f.dependencies.push(depends_on.clone());
                    }
                    println!("{} now depends on {}", feature, depends_on);
                    true
                }
                None => { println!("Feature {} not found", feature); false }
            }
        }

        Commands::RemoveDependency { feature, depends_on } => match db.get_feature_mut(&feature) {
            Some(f) => {
                let len = f.dependencies.len();
                f.dependencies.retain(|d| d != &depends_on);
                if f.dependencies.len() == len {
                    println!("{} does not depend on {}", feature, depends_on);
                    false
                } else {
                    println!("Removed dependency {} from {}", depends_on, feature);
                    true
                }
            }
            None => { println!("Feature {} not found", feature); false }
        },

        Commands::SetParallelSafe { id, safe } => match db.get_feature_mut(&id) {
            Some(f) => { f.parallel_safe = safe; println!("{} parallel_safe={}", id, safe); true }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetParallelGroup { id, group } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.parallel_group = group.clone();
                println!("{} parallel_group={}", id, group.as_deref().unwrap_or("none"));
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetKind { id, kind } => match db.get_feature_mut(&id) {
            Some(f) => { f.kind = kind; println!("{} kind={}", id, f.kind); true }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetRisk { id, risk } => {
            if risk == 0 || risk > 10 { println!("Risk must be 1-10, got {}", risk); return false; }
            match db.get_feature_mut(&id) {
                Some(f) => { f.risk = risk; println!("{} risk={}", id, risk); true }
                None => { println!("Feature {} not found", id); false }
            }
        }

        Commands::SetHandoff { id, handoff } => match db.get_feature_mut(&id) {
            Some(f) => { f.agent_handoff = handoff; println!("Updated handoff for {}", id); true }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetSpecQuality { id, quality } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.spec_quality = quality.clone();
                println!("{} spec_quality={}", id, quality.as_deref().unwrap_or("none"));
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetTouchpoints { id, touchpoints } => match db.get_feature_mut(&id) {
            Some(f) => { f.expected_touchpoints = touchpoints; println!("Updated touchpoints for {}", id); true }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetTestSurfaces { id, surfaces } => match db.get_feature_mut(&id) {
            Some(f) => { f.test_surfaces = surfaces; println!("Updated test surfaces for {}", id); true }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::ListFeatures => {
            for (id, feature) in &db.features {
                let deps = if feature.dependencies.is_empty() { String::new() }
                    else { format!(" deps=[{}]", feature.dependencies.join(",")) };
                let pr = feature.pr_number.map_or(String::new(), |n| format!(" PR#{}", n));
                let ci = if feature.ci_checks_green { " CI✓" } else { "" };
                println!("{} [{}] {}{}{}{}", id, feature.status, feature.problem, pr, ci, deps);
            }
            false
        }

        Commands::ShowFeature { id } => match db.features.get(&id) {
            Some(f) => {
                println!("Feature: {} ({})", f.id, f.kind);
                println!("  Problem: {}", f.problem);
                println!("  Branch: {}", f.branch_name);
                println!("  Status: {}", f.status);
                println!("  Risk: {}/10", f.risk);
                if let Some(ref q) = f.spec_quality { println!("  Spec quality: {}", q); }
                if !f.acceptance_criteria.is_empty() {
                    println!("  Acceptance Criteria:");
                    for c in &f.acceptance_criteria { println!("    - {}", c); }
                }
                if !f.test_plan.is_empty() {
                    println!("  Test Plan:");
                    for t in &f.test_plan { println!("    - {}", t); }
                }
                println!("  Agent Handoff: {}", f.agent_handoff);
                if !f.dependencies.is_empty() { println!("  Dependencies: {}", f.dependencies.join(", ")); }
                println!("  Parallel safe: {} | Parallel group: {}", f.parallel_safe,
                    f.parallel_group.as_deref().unwrap_or("none"));
                if !f.expected_touchpoints.is_empty() { println!("  Touchpoints: {}", f.expected_touchpoints.join(", ")); }
                if !f.test_surfaces.is_empty() { println!("  Test surfaces: {}", f.test_surfaces.join(", ")); }
                match f.pr_number {
                    Some(n) => println!("  PR: #{} (sha={}, draft={}, mergeable={})", n,
                        f.pr_head_sha.as_deref().unwrap_or("?"), f.pr_is_draft, f.pr_mergeable),
                    None => println!("  PR: none"),
                }
                println!("  CI: green={} collected={} executed={}", f.ci_checks_green, f.ci_tests_collected, f.ci_tests_executed);
                println!("  Compliance: {} (sha={})", f.compliance_verdict,
                    f.compliance_head_sha.as_deref().unwrap_or("none"));
                println!("  Review: {} (sha={})", f.review_verdict,
                    f.review_head_sha.as_deref().unwrap_or("none"));
                false
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::AddPhase { id, name, goal } => {
            db.add_phase(Phase { id: id.clone(), name, goal, feature_ids: Vec::new(),
                release_id: None, depends_on: Vec::new(), parallelizable: true,
                serialization_reason: None, parallel_groups: Vec::new(), scout_feature_id: None });
            println!("Added phase {}", id);
            true
        }

        Commands::PhaseAddFeature { phase_id, feature_id } => {
            if !db.features.contains_key(&feature_id) {
                println!("Feature {} not found", feature_id); return false;
            }
            match db.get_phase_mut(&phase_id) {
                Some(p) => {
                    if !p.feature_ids.contains(&feature_id) { p.feature_ids.push(feature_id.clone()); }
                    println!("Added {} to phase {}", feature_id, phase_id); true
                }
                None => { println!("Phase {} not found", phase_id); false }
            }
        }

        Commands::PhaseRemoveFeature { phase_id, feature_id } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                let len = p.feature_ids.len();
                p.feature_ids.retain(|f| f != &feature_id);
                if p.feature_ids.len() == len {
                    println!("Phase {} does not contain feature {}", phase_id, feature_id); false
                } else { println!("Removed {} from phase {}", feature_id, phase_id); true }
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::SetPhaseDepends { phase_id, depends_on } => {
            if !db.phases.contains_key(&depends_on) {
                println!("Phase {} not found", depends_on); return false;
            }
            match db.get_phase_mut(&phase_id) {
                Some(p) => {
                    if !p.depends_on.contains(&depends_on) { p.depends_on.push(depends_on.clone()); }
                    println!("{} now depends on {}", phase_id, depends_on); true
                }
                None => { println!("Phase {} not found", phase_id); false }
            }
        }

        Commands::RemovePhaseDepends { phase_id, depends_on } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                let len = p.depends_on.len();
                p.depends_on.retain(|d| d != &depends_on);
                if p.depends_on.len() == len {
                    println!("{} does not depend on {}", phase_id, depends_on); false
                } else { println!("Removed dependency {} from phase {}", depends_on, phase_id); true }
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::SetPhaseParallel { phase_id, parallel } => match db.get_phase_mut(&phase_id) {
            Some(p) => { p.parallelizable = parallel; println!("Phase {} parallelizable={}", phase_id, parallel); true }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::SetSerializationReason { phase_id, reason } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                p.serialization_reason = reason.clone();
                println!("{} serialization_reason={}", phase_id, reason.as_deref().unwrap_or("none"));
                true
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::SetScoutFeature { phase_id, feature_id } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                p.scout_feature_id = feature_id.clone();
                println!("{} scout_feature={}", phase_id, feature_id.as_deref().unwrap_or("none"));
                true
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::AddParallelGroup { phase_id, group_name, feature_ids } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                p.parallel_groups.push(ParallelGroup { name: group_name.clone(), feature_ids, depends_on: Vec::new() });
                println!("Added group '{}' to phase {}", group_name, phase_id); true
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::RemoveParallelGroup { phase_id, group_name } => match db.get_phase_mut(&phase_id) {
            Some(p) => {
                let len = p.parallel_groups.len();
                p.parallel_groups.retain(|g| g.name != group_name);
                if p.parallel_groups.len() == len {
                    println!("Phase {} has no group '{}'", phase_id, group_name); false
                } else { println!("Removed group '{}' from phase {}", group_name, phase_id); true }
            }
            None => { println!("Phase {} not found", phase_id); false }
        },

        Commands::ListPhases => {
            for (id, phase) in &db.phases {
                let done = db.phase_complete(id);
                let blocked = !db.phase_blocked(id).is_empty();
                let status = phase_status_label(done, blocked);
                let deps = if phase.depends_on.is_empty() { String::new() }
                    else { format!(" deps=[{}]", phase.depends_on.join(",")) };
                println!("{} [{}] {} ({}){}", id, status, phase.name, phase.feature_ids.len(), deps);
            }
            false
        }

        Commands::ShowPhase { id } => match db.phases.get(&id) {
            Some(p) => {
                let done = db.phase_complete(&id);
                let blocked = db.phase_blocked(&id);
                println!("Phase: {} ({})", p.id, p.name);
                println!("  Goal: {}", p.goal);
                println!("  Status: {} | Parallelizable: {}",
                    phase_status_label(done, !blocked.is_empty()), p.parallelizable);
                if !blocked.is_empty() { println!("  Blocked by: {}", blocked.join(", ")); }
                if !p.depends_on.is_empty() { println!("  Depends on: {}", p.depends_on.join(", ")); }
                println!("  Release: {}", p.release_id.as_deref().unwrap_or("none"));
                if let Some(ref reason) = p.serialization_reason { println!("  Serialization reason: {}", reason); }
                if let Some(ref sid) = p.scout_feature_id { println!("  Scout feature: {}", sid); }
                println!("  Features ({}):", p.feature_ids.len());
                for fid in &p.feature_ids {
                    let status = db.features.get(fid).map_or("?".to_string(), |f| f.status.to_string());
                    println!("    {} [{}]", fid, status);
                }
                if !p.parallel_groups.is_empty() {
                    println!("  Parallel groups:");
                    for g in &p.parallel_groups { println!("    {}: {}", g.name, g.feature_ids.join(", ")); }
                }
                false
            }
            None => { println!("Phase {} not found", id); false }
        },

        Commands::AddRelease { id } => {
            db.add_release(Release { id: id.clone(), phase_ids: Vec::new() });
            println!("Added release {}", id); true
        }

        Commands::ReleaseAddPhase { release_id, phase_id } => {
            if !db.phases.contains_key(&phase_id) {
                println!("Phase {} not found", phase_id); return false;
            }
            match db.get_release_mut(&release_id) {
                Some(r) => {
                    if !r.phase_ids.contains(&phase_id) { r.phase_ids.push(phase_id.clone()); }
                    println!("Added {} to release {}", phase_id, release_id);
                }
                None => { println!("Release {} not found", release_id); return false; }
            }
            if let Some(p) = db.get_phase_mut(&phase_id) { p.release_id = Some(release_id); }
            true
        }

        Commands::ReleaseRemovePhase { release_id, phase_id } => {
            if let Some(r) = db.get_release_mut(&release_id) {
                let len = r.phase_ids.len();
                r.phase_ids.retain(|p| p != &phase_id);
                if r.phase_ids.len() == len {
                    println!("Release {} does not contain phase {}", release_id, phase_id); return false;
                }
            } else { println!("Release {} not found", release_id); return false; }
            if let Some(p) = db.get_phase_mut(&phase_id) {
                if p.release_id.as_deref() == Some(&release_id) { p.release_id = None; }
            }
            println!("Removed {} from release {}", phase_id, release_id);
            true
        }

        Commands::ListReleases => {
            for (id, release) in &db.releases {
                let done = release.phase_ids.iter().all(|pid| db.phase_complete(pid));
                println!("{} [{}] phases: {}", id, phase_status_label(done, false), release.phase_ids.join(", "));
            }
            false
        }

        Commands::ShowReady => {
            let ready = db.ready_features();
            if ready.is_empty() { println!("No features ready to develop."); }
            else {
                for id in &ready {
                    let f = &db.features[id];
                    println!("{} [{}] {} (risk={})", id, f.status, f.problem, f.risk);
                }
            }
            false
        }

        Commands::ShowWaterfall => {
            let mut sorted_phases: Vec<String> = Vec::new();
            let mut visited: HashSet<String> = HashSet::new();
            let mut in_stack: HashSet<String> = HashSet::new();

            fn visit(phase_id: &str, phases: &HashMap<String, Phase>,
                visited: &mut HashSet<String>, in_stack: &mut HashSet<String>,
                sorted: &mut Vec<String>) -> Result<(), String> {
                if !visited.insert(phase_id.to_string()) { return Ok(()); }
                if !in_stack.insert(phase_id.to_string()) {
                    return Err(format!("cycle detected involving phase {}", phase_id));
                }
                if let Some(phase) = phases.get(phase_id) {
                    for dep in &phase.depends_on { visit(dep, phases, visited, in_stack, sorted)?; }
                }
                in_stack.remove(phase_id);
                sorted.push(phase_id.to_string());
                Ok(())
            }

            let phase_ids: Vec<String> = db.phases.keys().cloned().collect();
            for pid in &phase_ids {
                if let Err(e) = visit(pid, &db.phases, &mut visited, &mut in_stack, &mut sorted_phases) {
                    println!("Error: {}", e); return false;
                }
            }

            for (i, pid) in sorted_phases.iter().enumerate() {
                let phase = match db.phases.get(pid) { Some(p) => p, None => continue };
                let done = db.phase_complete(pid);
                let blocked = db.phase_blocked(pid);
                let status = phase_status_label(done, !blocked.is_empty());
                println!("Phase {} {} [{}] {}", i + 1, phase.name, status, phase.goal);
                if !blocked.is_empty() { println!("  blocked by: {}", blocked.join(", ")); }
                for fid in &phase.feature_ids {
                    let f = match db.features.get(fid) {
                        Some(f) => f, None => { println!("  ? {} [missing]", fid); continue; }
                    };
                    let deps_closed = db.feature_deps_closed(fid);
                    let marker = if f.status.is_done() { "✓" } else if deps_closed && blocked.is_empty() { "→" } else { "·" };
                    println!("  {} {} [{}] {}", marker, fid, f.status, f.problem);
                }
            }
            println!();
            println!("Legend: ✓=done  →=ready  ·=waiting");
            false
        }

        Commands::CheckMergeReady { id } => {
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() { println!("{}: READY to merge", id); }
            else { println!("{}: NOT ready — {}", id, reasons.join(", ")); }
            false
        }

        Commands::CheckPhaseComplete { id } => {
            if db.phase_complete(&id) { println!("{}: COMPLETE", id); }
            else {
                let incomplete: Vec<String> = db.phases.get(&id).map(|p| {
                    p.feature_ids.iter().filter(|fid| {
                        db.features.get(fid.as_str()).is_some_and(|f| !f.status.is_done())
                    }).cloned().collect()
                }).unwrap_or_default();
                println!("{}: INCOMPLETE — open: {}", id, incomplete.join(", "));
            }
            false
        }

        Commands::CheckReleaseReady { id } => match db.releases.get(&id) {
            Some(release) => {
                let incomplete: Vec<String> = release.phase_ids.iter()
                    .filter(|pid| !db.phase_complete(pid)).cloned().collect();
                if incomplete.is_empty() { println!("{}: READY for release", id); }
                else { println!("{}: NOT ready — incomplete phases: {}", id, incomplete.join(", ")); }
                false
            }
            None => { println!("Release {} not found", id); false }
        },

        Commands::Export => {
            match serde_json::to_string_pretty(&db) {
                Ok(json) => println!("{}", json),
                Err(e) => eprintln!("Failed to export: {}", e),
            }
            false
        }

        Commands::Shell => unreachable!("shell is handled by main"),

        // --- Tier 1: Local sync ---

        Commands::SyncBranch { id } => match db.sync_branch(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::RunCi { id } => match db.run_ci(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncCompliance { id } => match db.sync_compliance(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncReview { id } => match db.sync_review(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncAll { id } => {
            for msg in db.sync_all_feature(&id) { println!("{}", msg); }
            true
        }

        Commands::SyncAllFeatures => {
            let ids: Vec<String> = db.features.keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned().collect();
            for id in &ids {
                for msg in db.sync_all_feature(id) { println!("{}", msg); }
            }
            true
        }

        // --- Tier 2: Selection ---

        Commands::SelectNext => {
            match db.select_next() {
                Some(id) => {
                    let f = &db.features[&id];
                    println!("Next: {} [{}] {} (risk={})", id, f.status, f.problem, f.risk);
                    if let Some(pos) = db.phase_position(&id) { println!("  {}", pos); }
                }
                None => println!("No features ready to develop."),
            }
            false
        }

        Commands::PlanPosition { id } => match db.phase_position(&id) {
            Some(pos) => { println!("{}: {}", id, pos); false }
            None => { println!("{}: not found or not in any phase", id); false }
        },

        Commands::StatusSummary => {
            let total = db.features.len();
            let done = db.features.values().filter(|f| f.status.is_done()).count();
            let ready = db.ready_features().len();
            let total_phases = db.phases.len();
            let complete_phases = db.phases.keys().filter(|id| db.phase_complete(id)).count();
            let total_releases = db.releases.len();
            let ready_releases = db.releases.values()
                .filter(|r| r.phase_ids.iter().all(|pid| db.phase_complete(pid)))
                .count();

            println!("Features: {}/{} done, {} ready", done, total, ready);
            println!("Phases: {}/{} complete", complete_phases, total_phases);
            println!("Releases: {}/{} ready", ready_releases, total_releases);

            let by_status = |s: FeatureStatus| -> usize {
                db.features.values().filter(|f| f.status == s).count()
            };
            println!("  proposed: {}  specced: {}  in-progress: {}  coded: {}  qa: {}",
                by_status(FeatureStatus::Proposed), by_status(FeatureStatus::Specced),
                by_status(FeatureStatus::InProgress), by_status(FeatureStatus::Coded),
                by_status(FeatureStatus::Qa));
            false
        }

        // --- Tier 3: Mutation workflows ---

        Commands::MergeFeature { id } => {
            let reasons = db.check_merge_ready(&id);
            if !reasons.is_empty() {
                println!("{}: NOT ready — {}", id, reasons.join(", "));
                println!("Run `project-status sync-all {}` to refresh state.", id);
                return false;
            }
            let branch = match db.features.get(&id) {
                Some(f) => f.branch_name.clone(),
                None => { println!("Feature {} not found", id); return false; }
            };
            let current = git_current_branch().unwrap_or_default();
            if current != "main" {
                let r = run_cmd("git", &["checkout", "main"]);
                if !r.exit_ok { println!("Failed to checkout main: {}", r.stderr); return false; }
            }
            let r = run_cmd("git", &["merge", &branch, "--no-ff", "-m", &format!("merge: {}", id)]);
            if !r.exit_ok {
                println!("Merge failed: {}", r.stderr);
                if current != "main" { let _ = run_cmd("git", &["checkout", &current]); }
                return false;
            }
            if let Some(f) = db.features.get_mut(&id) {
                f.status = FeatureStatus::Merged;
            }
            let _ = run_cmd("git", &["branch", "-d", &branch]);
            println!("Merged {} ({}) into main. Branch deleted.", id, branch);
            true
        }

        Commands::RegisterFeature { id } => {
            let issues: Vec<String> = {
                let f = match db.features.get(&id) {
                    Some(f) => f.clone(),
                    None => { println!("Feature {} not found", id); return false; }
                };
                let mut errs = Vec::new();
                if f.risk == 0 || f.risk > 10 { errs.push(format!("risk {} out of range", f.risk)); }
                for dep in &f.dependencies {
                    if !db.features.contains_key(dep) { errs.push(format!("dependency '{}' not found", dep)); }
                }
                errs
            };
            if !issues.is_empty() {
                for i in &issues { println!("  {}", i); }
                return false;
            }
            println!("Feature {} validated OK", id);
            false
        }

        // --- Tier 4: Auto loop ---

        Commands::Tick => {
            let ids: Vec<String> = db.features.keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned().collect();

            println!("Syncing {} features...", ids.len());
            for id in &ids {
                for msg in db.sync_all_feature(id) { println!("  {}", msg); }
            }

            match db.select_next() {
                Some(id) => {
                    let f = &db.features[&id];
                    println!("\nNext: {} [{}] {} (risk={})", id, f.status, f.problem, f.risk);
                }
                None => {
                    println!("\nNo features ready to develop.");
                    let stalled: Vec<&String> = db.features.keys()
                        .filter(|id| !db.features[*id].ci_checks_green && db.features[*id].pr_head_sha.is_some())
                        .collect();
                    if !stalled.is_empty() {
                        println!("Stalled (CI red):");
                        for id in &stalled { println!("  {}", id); }
                    }
                }
            }
            true
        }

        Commands::AutoLoop { max } => {
            let mut count = 0;
            loop {
                count += 1;
                if max > 0 && count > max { break; }
                println!("=== tick {} ===", count);
                execute_command(db, Commands::Tick);
                if max == 0 { std::thread::sleep(std::time::Duration::from_secs(5)); }
            }
            false
        }

        Commands::RetryStalled => {
            let stalled: Vec<String> = db.features.keys()
                .filter(|id| {
                    let f = &db.features[*id];
                    !f.status.is_done() && !f.ci_checks_green && f.pr_head_sha.is_some()
                })
                .cloned().collect();
            if stalled.is_empty() { println!("No stalled features."); return false; }
            for id in &stalled {
                match db.run_ci(id) {
                    Ok(msg) => println!("  {}", msg),
                    Err(e) => println!("  {} error: {}", id, e),
                }
            }
            true
        }

        Commands::Remediate { id } => {
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() { println!("{}: already ready", id); return false; }
            for reason in &reasons {
                match *reason {
                    "checks-not-green" => {
                        println!("  {} remediation: re-running CI...", id);
                        if let Ok(msg) = db.run_ci(&id) { println!("    {}", msg); }
                    }
                    "compliance-stale" | "compliance-fail" => {
                        println!("  {} remediation: re-running compliance...", id);
                        if let Ok(msg) = db.sync_compliance(&id) { println!("    {}", msg); }
                    }
                    "review-stale" | "review-fail" => {
                        println!("  {} remediation: re-running review...", id);
                        if let Ok(msg) = db.sync_review(&id) { println!("    {}", msg); }
                    }
                    "pr-not-mergeable" => {
                        println!("  {} remediation: attempting rebase...", id);
                        let f = match db.features.get(&id) { Some(f) => f, None => continue };
                        let branch = f.branch_name.clone();
                        let r = run_cmd("git", &["checkout", &branch]);
                        if r.exit_ok {
                            let r2 = run_cmd("git", &["rebase", "main"]);
                            if !r2.exit_ok { let _ = run_cmd("git", &["rebase", "--abort"]); }
                            let _ = run_cmd("git", &["checkout", "main"]);
                        }
                    }
                    _ => println!("  {} no auto-remediation for: {}", id, reason),
                }
            }
            true
        }

        Commands::IdleWork => {
            let ready = db.ready_features();
            if !ready.is_empty() {
                println!("Features ready to develop:");
                for id in &ready {
                    let f = &db.features[id];
                    println!("  {} [{}] {}", id, f.status, f.problem);
                }
                return false;
            }

            let open: Vec<(&String, &Feature)> = db.features.iter()
                .filter(|(_, f)| !f.status.is_done())
                .collect();
            if open.is_empty() { println!("No open features."); return false; }

            let mut blockers: Vec<(&String, Vec<&String>)> = Vec::new();
            for (id, f) in &open {
                let missing: Vec<&String> = f.dependencies.iter()
                    .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                    .collect();
                if !missing.is_empty() { blockers.push((id, missing)); }
            }

            if blockers.is_empty() {
                println!("Nothing ready but no obvious blockers. Check phase dependencies:");
                for (id, _) in &open {
                    if let Some(pos) = db.phase_position(id) { println!("  {}: {}", id, pos); }
                }
            } else {
                println!("Features blocked by open dependencies:");
                for (id, deps) in &blockers {
                    let dep_names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                    println!("  {} waiting on: {}", id, dep_names.join(", "));
                }
            }
            false
        }

        // --- Tier 5: Audit ---

        Commands::AuditFeatures => {
            let issues = db.audit_features();
            if issues.is_empty() { println!("All features OK."); }
            else { for i in &issues { println!("  {}", i); } }
            false
        }

        Commands::AuditPhases => {
            let issues = db.audit_phases();
            if issues.is_empty() { println!("All phases OK."); }
            else { for i in &issues { println!("  {}", i); } }
            false
        }

        Commands::AuditGates => {
            let issues = db.audit_gates();
            if issues.is_empty() { println!("All gates fresh."); }
            else { for i in &issues { println!("  {}", i); } }
            false
        }
    }
}

// --- Shell ---

fn run_shell(db: &mut Database, db_path: &Path) {
    println!("project-status shell. Type 'help' for commands, 'exit' to quit.");
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        if let Err(e) = std::io::Write::flush(&mut std::io::stdout()) {
            eprintln!("I/O error: {}", e); break;
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() { continue; }
                if trimmed == "exit" || trimmed == "quit" { break; }
                if trimmed == "help" {
                    println!("Commands:");
                    println!("  add-feature <id> <problem> <branch> [opts]");
                    println!("  set-status <id> <status>");
                    println!("  set-pr <id> --number N --sha <sha>");
                    println!("  set-ci <id> [--green] [--collected N] [--executed N]");
                    println!("  set-compliance <id> <verdict>");
                    println!("  set-review <id> <verdict>");
                    println!("  add-dependency <feature> --depends-on <dep>");
                    println!("  remove-dependency <feature> --depends-on <dep>");
                    println!("  set-parallel-safe <id> --safe <true|false>");
                    println!("  set-parallel-group <id> --group <name|none>");
                    println!("  set-kind <id> <kind>");
                    println!("  set-risk <id> <1-10>");
                    println!("  set-handoff <id> <text>");
                    println!("  set-spec-quality <id> <quality|none>");
                    println!("  set-touchpoints <id> <t1,t2,...>");
                    println!("  set-test-surfaces <id> <s1,s2,...>");
                    println!("  list-features / show-feature <id>");
                    println!("  add-phase <id> --name <name> --goal <goal>");
                    println!("  phase-add-feature <phase> <feature>");
                    println!("  phase-remove-feature <phase> <feature>");
                    println!("  set-phase-depends <phase> --depends-on <dep>");
                    println!("  remove-phase-depends <phase> --depends-on <dep>");
                    println!("  set-phase-parallel <phase> <true|false>");
                    println!("  set-serialization-reason <phase> <reason|none>");
                    println!("  set-scout-feature <phase> <feature|none>");
                    println!("  add-parallel-group <phase> <group-name> <ids,comma-separated>");
                    println!("  remove-parallel-group <phase> <group-name>");
                    println!("  list-phases / show-phase <id>");
                    println!("  add-release <id> / release-add-phase <release> <phase>");
                    println!("  release-remove-phase <release> <phase>");
                    println!("  list-releases");
                    println!("  show-ready / show-waterfall");
                    println!("  check-merge-ready <id>");
                    println!("  check-phase-complete <id> / check-release-ready <id>");
                    println!("  sync-branch <id> / run-ci <id> / sync-compliance <id>");
                    println!("  sync-review <id> / sync-all <id> / sync-all-features");
                    println!("  select-next / plan-position <id> / status-summary");
                    println!("  merge-feature <id> / register-feature <id>");
                    println!("  tick / auto-loop [--max N] / retry-stalled");
                    println!("  remediate <id> / idle-work");
                    println!("  audit-features / audit-phases / audit-gates");
                    println!("  export");
                    println!("  exit / quit");
                    continue;
                }
                let args = match shlex::split(trimmed) {
                    Some(args) => args,
                    None => { println!("Invalid quoting"); continue; }
                };
                match Cli::try_parse_from(
                    std::iter::once("project-status".to_string())
                        .chain(["--db".to_string(), db_path.display().to_string()])
                        .chain(args),
                ) {
                    Ok(cli) => {
                        if matches!(cli.command, Commands::Shell) { println!("Already in shell"); continue; }
                        let dirty = execute_command(db, cli.command);
                        if dirty {
                            if let Err(e) = db.save(db_path) { eprintln!("Failed to save: {}", e); }
                        }
                    }
                    Err(e) => println!("{}", e),
                }
            }
            Err(e) => { eprintln!("I/O error: {}", e); break; }
        }
    }
}

// --- Main ---

fn main() {
    let cli = Cli::parse();
    let mut db = Database::load(&cli.db).unwrap_or_else(|e| {
        eprintln!("Warning: {}", e);
        Database::new()
    });

    if matches!(cli.command, Commands::Shell) {
        run_shell(&mut db, &cli.db);
    } else {
        let dirty = execute_command(&mut db, cli.command);
        if dirty {
            if let Err(e) = db.save(&cli.db) { eprintln!("Failed to save: {}", e); }
        }
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;

    fn make_feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(), problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id), status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()], test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(), dependencies: Vec::new(), parallel_safe: false,
            parallel_group: None, kind: FeatureKind::Feature, risk: 5,
            expected_touchpoints: Vec::new(), test_surfaces: Vec::new(),
            pr_number: None, pr_head_sha: None, pr_is_draft: true, pr_mergeable: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None,
        }
    }

    fn make_phase(id: &str) -> Phase {
        Phase {
            id: id.to_string(), name: format!("Phase {}", id), goal: format!("goal {}", id),
            feature_ids: Vec::new(), release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = FeatureStatus::Qa;
        f.pr_number = Some(1);
        f.pr_head_sha = Some("abc".to_string());
        f.pr_is_draft = false;
        f.pr_mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    // --- Status lifecycle ---

    #[test]
    fn is_done_only_for_merged_and_wontfix() {
        assert!(!FeatureStatus::Proposed.is_done());
        assert!(!FeatureStatus::Specced.is_done());
        assert!(!FeatureStatus::InProgress.is_done());
        assert!(!FeatureStatus::Coded.is_done());
        assert!(!FeatureStatus::Qa.is_done());
        assert!(FeatureStatus::Merged.is_done());
        assert!(FeatureStatus::Wontfix.is_done());
    }

    #[test]
    fn status_parse_roundtrip() {
        for s in &["proposed", "specced", "wontfix", "in-progress", "coded", "qa", "merged"] {
            let parsed: FeatureStatus = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn status_parse_invalid() {
        assert!("bogus".parse::<FeatureStatus>().is_err());
    }

    #[test]
    fn valid_forward_transitions() {
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Specced));
        assert!(Database::status_transition_valid(FeatureStatus::Specced, FeatureStatus::InProgress));
        assert!(Database::status_transition_valid(FeatureStatus::InProgress, FeatureStatus::Coded));
        assert!(Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Qa));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Merged));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(FeatureStatus::Merged, FeatureStatus::Proposed));
        assert!(!Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Coded));
        assert!(!Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Specced));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Wontfix));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Wontfix));
    }

    // --- Feature dependencies ---

    #[test]
    fn feature_deps_closed_no_deps() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.feature_deps_closed("a"));
    }

    #[test]
    fn feature_deps_closed_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        let mut c = make_feature("c"); c.dependencies = vec!["b".to_string()]; db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b"); b.dependencies = vec!["nonexistent".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        assert!(!db.has_cycle("a", "b"));
    }

    #[test]
    fn cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.has_cycle("a", "a"));
    }

    #[test]
    fn cycle_indirect() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.dependencies = vec!["b".to_string()]; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["c".to_string()]; db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Phase completion ---

    #[test]
    fn phase_complete_empty() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string(), "b".to_string()]; db.add_phase(p);
        assert!(!db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Wontfix; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.phase_complete("nope"));
    }

    // --- Phase blocking ---

    #[test]
    fn phase_blocked_no_deps() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_blocked("p1").is_empty());
    }

    #[test]
    fn phase_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert_eq!(db.phase_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn phase_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert!(db.phase_blocked("p2").is_empty());
    }

    #[test]
    fn phase_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p3 = make_phase("p3"); p3.depends_on = vec!["p1".to_string(), "p2".to_string()]; db.add_phase(p3);
        assert_eq!(db.phase_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p1 = make_phase("p1"); p1.depends_on = vec!["p2".to_string()];
        p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(ready.contains(&"b".to_string()));
    }

    // --- Merge readiness ---

    #[test]
    fn merge_ready_not_found() {
        let db = Database::new();
        assert_eq!(db.check_merge_ready("nope"), vec!["feature-not-found"]);
    }

    #[test]
    fn merge_ready_clean() {
        let mut db = Database::new(); db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.status = FeatureStatus::Merged; db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_none_verdict_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::None; f.review_verdict = GateVerdict::None; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_fail_verdict_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Fail; f.review_verdict = GateVerdict::Fail; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_advisory_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Advisory; f.review_verdict = GateVerdict::Advisory;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"compliance-fail"));
        assert!(!reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.pr_mergeable = false; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"pr-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_pr_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.pr_number = None; f.pr_mergeable = false;
        f.pr_head_sha = None; f.compliance_head_sha = None; f.review_head_sha = None;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"no-pr"));
        assert!(!reasons.contains(&"pr-not-mergeable"));
    }

    #[test]
    fn merge_ready_tests_not_executed() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.ci_tests_executed = 0; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_proposed_no_tests_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.status = FeatureStatus::Proposed;
        f.ci_tests_executed = 0; db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_no_pr() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.pr_number = None; f.pr_head_sha = None;
        f.compliance_head_sha = None; f.review_head_sha = None; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"no-pr"));
    }

    // --- Persistence ---

    #[test]
    fn persistence_roundtrip() {
        let dir = std::env::temp_dir().join("project-status-test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        let mut db = Database::new();
        let mut f = make_feature("auth"); f.status = FeatureStatus::Coded;
        f.dependencies = vec!["scout".to_string()]; f.pr_number = Some(42);
        f.ci_checks_green = true; f.compliance_verdict = GateVerdict::Pass; db.add_feature(f);
        let mut p = make_phase("foundation"); p.feature_ids = vec!["auth".to_string()];
        p.depends_on = vec!["setup".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "0.1.0".to_string(), phase_ids: vec!["foundation".to_string()] });
        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.pr_number, Some(42));
        assert!(lf.ci_checks_green);
        assert_eq!(lf.compliance_verdict, GateVerdict::Pass);
        assert_eq!(loaded.phases.len(), 1);
        assert_eq!(loaded.releases.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persistence_load_missing_file() {
        let db = Database::load(Path::new("/tmp/nonexistent-project-status-test.db")).unwrap();
        assert!(db.features.is_empty());
    }

    // --- Gate verdict ---

    #[test]
    fn verdict_parse_roundtrip() {
        for s in &["pass", "advisory", "fail", "blocker", "none"] {
            let parsed: GateVerdict = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn verdict_is_acceptable() {
        assert!(GateVerdict::Pass.is_acceptable());
        assert!(GateVerdict::Advisory.is_acceptable());
        assert!(!GateVerdict::Fail.is_acceptable());
        assert!(!GateVerdict::Blocker.is_acceptable());
        assert!(!GateVerdict::None.is_acceptable());
    }

    // --- Feature kind ---

    #[test]
    fn kind_parse_roundtrip() {
        for s in &["feature", "dev-scout", "chore"] {
            let parsed: FeatureKind = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    // --- Full scenario ---

    #[test]
    fn full_scenario_waterfall_ordering() {
        let mut db = Database::new();
        let mut scout = make_feature("scout"); scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged; db.add_feature(scout);
        let mut auth = make_feature("auth"); auth.dependencies = vec!["scout".to_string()]; db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api"); api.dependencies = vec!["auth".to_string(), "db".to_string()]; db.add_feature(api);
        let mut p_foundation = make_phase("foundation"); p_foundation.feature_ids = vec!["scout".to_string()]; db.add_phase(p_foundation);
        let mut p_core = make_phase("core"); p_core.depends_on = vec!["foundation".to_string()];
        p_core.feature_ids = vec!["auth".to_string(), "db".to_string()]; db.add_phase(p_core);
        let mut p_api = make_phase("api"); p_api.depends_on = vec!["core".to_string()];
        p_api.feature_ids = vec!["api".to_string()]; db.add_phase(p_api);
        assert!(db.phase_complete("foundation"));
        assert!(db.phase_blocked("core").is_empty());
        assert_eq!(db.phase_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.phase_complete("core"));
        assert!(db.phase_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string()); b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness ---

    #[test]
    fn release_ready_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert!(incomplete.is_empty());
    }

    #[test]
    fn release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert_eq!(incomplete, vec!["p1"]);
    }

    #[test]
    fn release_add_phase_sets_phase_release_id() {
        let mut db = Database::new();
        db.add_phase(make_phase("p1"));
        db.add_release(Release { id: "r1".to_string(), phase_ids: Vec::new() });
        if let Some(r) = db.get_release_mut("r1") { r.phase_ids.push("p1".to_string()); }
        if let Some(p) = db.get_phase_mut("p1") { p.release_id = Some("r1".to_string()); }
        assert_eq!(db.phases["p1"].release_id.as_deref(), Some("r1"));
        assert!(db.releases["r1"].phase_ids.contains(&"p1".to_string()));
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        db.features.get_mut("b").unwrap().dependencies.retain(|d| d != "a");
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn parallel_safe_default_is_false() {
        assert!(!make_feature("a").parallel_safe);
    }

    // --- Command-level tests ---

    #[test]
    fn cmd_add_dependency_rejects_cycle() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.dependencies = vec!["b".to_string()]; db.add_feature(a);
        db.add_feature(make_feature("b"));
        let dirty = execute_command(&mut db, Commands::AddDependency {
            feature: "b".to_string(), depends_on: "a".to_string(),
        });
        assert!(!dirty);
        assert!(db.features["b"].dependencies.is_empty());
    }

    #[test]
    fn cmd_set_status_backward_rejected() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Qa; db.add_feature(a);
        let dirty = execute_command(&mut db, Commands::SetStatus {
            id: "a".to_string(), status: FeatureStatus::Coded,
        });
        assert!(!dirty);
        assert_eq!(db.features["a"].status, FeatureStatus::Qa);
    }

    #[test]
    fn cmd_set_pr_resets_draft() {
        let mut db = Database::new(); db.add_feature(make_feature("a"));
        execute_command(&mut db, Commands::SetPr {
            id: "a".to_string(), number: 42, sha: "abc123".to_string(),
        });
        assert!(!db.features["a"].pr_is_draft);
    }

    #[test]
    fn cmd_set_ci_partial_update() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.ci_checks_green = true; a.ci_tests_executed = 5; db.add_feature(a);
        execute_command(&mut db, Commands::SetCi {
            id: "a".to_string(), green: None, collected: Some(10), executed: None,
        });
        assert!(db.features["a"].ci_checks_green);
        assert_eq!(db.features["a"].ci_tests_collected, 10);
        assert_eq!(db.features["a"].ci_tests_executed, 5);
    }

    #[test]
    fn cmd_add_feature_invalid_risk() {
        let mut db = Database::new();
        let dirty = execute_command(&mut db, Commands::AddFeature {
            id: "a".to_string(), problem: "p".to_string(), branch_name: "b".to_string(),
            status: FeatureStatus::Proposed, acceptance_criteria: Vec::new(), test_plan: Vec::new(),
            agent_handoff: String::new(), kind: FeatureKind::Feature, risk: 0,
            touchpoints: Vec::new(), test_surfaces: Vec::new(),
        });
        assert!(!dirty);
        assert!(!db.features.contains_key("a"));
    }

    #[test]
    fn cmd_phase_remove_feature() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        let dirty = execute_command(&mut db, Commands::PhaseRemoveFeature {
            phase_id: "p1".to_string(), feature_id: "a".to_string(),
        });
        assert!(dirty);
        assert!(db.phases["p1"].feature_ids.is_empty());
    }

    #[test]
    fn cmd_release_add_phase_bidirectional() {
        let mut db = Database::new();
        db.add_phase(make_phase("p1"));
        db.add_release(Release { id: "r1".to_string(), phase_ids: Vec::new() });
        let dirty = execute_command(&mut db, Commands::ReleaseAddPhase {
            release_id: "r1".to_string(), phase_id: "p1".to_string(),
        });
        assert!(dirty);
        assert!(db.releases["r1"].phase_ids.contains(&"p1".to_string()));
        assert_eq!(db.phases["p1"].release_id.as_deref(), Some("r1"));
    }

    #[test]
    fn cmd_release_remove_phase_bidirectional() {
        let mut db = Database::new();
        let mut p = make_phase("p1"); p.release_id = Some("r1".to_string()); db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let dirty = execute_command(&mut db, Commands::ReleaseRemovePhase {
            release_id: "r1".to_string(), phase_id: "p1".to_string(),
        });
        assert!(dirty);
        assert!(!db.releases["r1"].phase_ids.contains(&"p1".to_string()));
        assert!(db.phases["p1"].release_id.is_none());
    }

    #[test]
    fn cmd_set_parallel_safe() {
        let mut db = Database::new(); db.add_feature(make_feature("a"));
        execute_command(&mut db, Commands::SetParallelSafe { id: "a".to_string(), safe: true });
        assert!(db.features["a"].parallel_safe);
    }

    #[test]
    fn cmd_set_kind() {
        let mut db = Database::new(); db.add_feature(make_feature("a"));
        execute_command(&mut db, Commands::SetKind { id: "a".to_string(), kind: FeatureKind::DevScout });
        assert_eq!(db.features["a"].kind, FeatureKind::DevScout);
    }

    #[test]
    fn cmd_set_spec_quality() {
        let mut db = Database::new(); db.add_feature(make_feature("a"));
        execute_command(&mut db, Commands::SetSpecQuality {
            id: "a".to_string(), quality: Some("complete".to_string()),
        });
        assert_eq!(db.features["a"].spec_quality.as_deref(), Some("complete"));
        execute_command(&mut db, Commands::SetSpecQuality { id: "a".to_string(), quality: None });
        assert!(db.features["a"].spec_quality.is_none());
    }

    // --- Select next (no branches needed, pure DB query) ---

    #[test]
    fn select_next_returns_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let next = db.select_next();
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.select_next().is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["b".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["a".to_string()]; db.add_phase(p2);
        let next = db.select_next().unwrap();
        assert_eq!(next, "b");
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a"); f.acceptance_criteria = Vec::new(); db.add_feature(f);
        let issues = db.audit_features();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    #[test]
    fn audit_phases_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_phase("p1"); p.goal = String::new(); db.add_phase(p);
        let issues = db.audit_phases();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    #[test]
    fn audit_gates_catches_stale_sha() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_head_sha = Some("old".to_string()); db.add_feature(f);
        let issues = db.audit_gates();
        assert!(issues.iter().any(|i| i.contains("compliance SHA stale")));
    }
}
