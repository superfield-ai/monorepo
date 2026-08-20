use clap::{Parser, Subcommand};
use forge_core::{Database, Feature, FeatureStatus, FeatureKind, GateVerdict, Phase, Release, ParallelGroup, phase_status_label};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// --- CLI ---

#[derive(Parser)]
#[command(name = "forgectl")]
#[command(about = "Local forge for engineering project coordination")]
struct Cli {
    #[arg(long, default_value = ".forgectl.db", global = true)]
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
    SetBranch { id: String, sha: String },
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
    /// Set acceptance criteria (repeat --criterion for values containing commas)
    SetCriteria {
        id: String,
        #[arg(long = "criterion")]
        criteria: Vec<String>,
    },
    /// Set the test plan (repeat --step for values containing commas)
    SetTestPlan {
        id: String,
        #[arg(long = "step")]
        steps: Vec<String>,
    },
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
    /// Run CI command on feature branch
    RunCi { id: String },
    /// Run compliance checks and record verdict
    SyncCompliance { id: String },
    /// Run review checks and record verdict
    SyncReview { id: String },
    /// Full sync: branch + compliance + review
    SyncAll { id: String },
    /// Sync all non-terminal features
    SyncAllFeatures,

    // --- Worktree lifecycle ---
    /// Create worktree + branch from main if not exists
    EnsureWorktree { id: String },
    /// Show worktree path for a feature
    FindWorktree { id: String },
    /// Remove worktrees for merged/wontfix features
    CleanupWorktrees,
    /// Show dirty/detached status for all feature worktrees
    WorktreeStatus,

    // --- Tier 2: Selection ---
    /// Pick the best feature to develop next
    SelectNext,
    /// Pick primary + speculative features
    SelectBatch { #[arg(long, default_value = "2")] max_speculative: usize },
    /// Show where a feature sits in the execution queue
    PlanPosition { id: String },
    /// Dashboard: counts by status, phase completion, release readiness
    StatusSummary,

    // --- Tier 3: Mutation workflows ---
    /// Merge a ready feature's branch into main
    MergeFeature { id: String },
    /// Validate a feature (check deps, phase assignment, criteria)
    ValidateFeature { id: String },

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

    // --- Priority management ---
    /// Move feature to earliest phase where deps are satisfied
    Bump { id: String },
    /// Mark feature for immediate parallel execution (bypasses phase ordering)
    BumpNow { id: String },
    /// Clear bumped_now flag
    ClearBumpNow { id: String },

    // --- Adhoc work ---
    /// Create adhoc feature (no phase, minimal metadata, for exploration)
    AdhocStart { id: String, branch: String },
    /// List all adhoc features
    AdhocStatus,
    /// Integrate adhoc feature into a phase after exploration
    AdhocIntegrate { id: String, phase: String },

    // --- Configuration ---
    /// Set the CI command (shell command run on feature branch)
    SetCiCommand { command: String },
    /// Show the current CI command
    ShowCiCommand,
    /// Set the compliance command (shell command for compliance gate)
    SetComplianceCommand { command: String },
    /// Show the current compliance command
    ShowComplianceCommand,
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
            if db.features.contains_key(&id) {
                println!("Feature {} already exists", id);
                return false;
            }
            let feature = Feature {
                id: id.clone(), problem, branch_name, status, acceptance_criteria,
                test_plan, agent_handoff, dependencies: Vec::new(), parallel_safe: false,
                parallel_group: None, kind, risk, expected_touchpoints: touchpoints,
                test_surfaces, branch_sha: None, draft: true, mergeable: false,
                branch_behind: false, adhoc: false, bumped_now: false,
                ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
                compliance_verdict: GateVerdict::None, compliance_head_sha: None,
                review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None, ci_output: None,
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

        Commands::SetBranch { id, sha } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.branch_sha = Some(sha);
                f.draft = false;
                println!("Linked branch to {}", id);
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
                f.compliance_head_sha = f.branch_sha.clone();
                println!("Compliance for {}: {}", id, verdict);
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetReview { id, verdict } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.review_verdict = verdict;
                f.review_head_sha = f.branch_sha.clone();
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

        // Criteria gate merges, so they must be settable after creation — not
        // only via add-feature. Repeated flags rather than a comma-delimited
        // list, since criteria routinely contain commas.
        Commands::SetCriteria { id, criteria } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.acceptance_criteria = criteria;
                println!("Updated acceptance criteria for {} ({} item(s))", id, f.acceptance_criteria.len());
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::SetTestPlan { id, steps } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.test_plan = steps;
                println!("Updated test plan for {} ({} step(s))", id, f.test_plan.len());
                true
            }
            None => { println!("Feature {} not found", id); false }
        },

        Commands::ListFeatures => {
            for (id, feature) in &db.features {
                let deps = if feature.dependencies.is_empty() { String::new() }
                    else { format!(" deps=[{}]", feature.dependencies.join(",")) };
                let branch = feature.branch_sha.as_ref().map_or(String::new(), |s| format!(" branch={}", &s[..8]));
                let ci = if feature.ci_checks_green { " CI✓" } else { "" };
                println!("{} [{}] {}{}{}{}", id, feature.status, feature.problem, branch, ci, deps);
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
                match f.branch_sha {
                    Some(ref sha) => println!("  Branch: {} (sha={}, draft={}, mergeable={})", f.branch_name, &sha[..8], f.draft, f.mergeable),
                    None => println!("  Branch: {} (not linked)", f.branch_name),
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

        Commands::SyncBranch { id } => match forge_workflow::sync_branch(db, &id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::RunCi { id } => match forge_workflow::run_ci(db, &id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncCompliance { id } => match forge_workflow::sync_compliance(db, &id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncReview { id } => match forge_workflow::sync_review(db, &id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::SyncAll { id } => {
            for msg in forge_workflow::sync_all_feature(db, &id) { println!("{}", msg); }
            true
        }

        Commands::SyncAllFeatures => {
            let ids: Vec<String> = db.features.keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned().collect();
            for id in &ids {
                for msg in forge_workflow::sync_all_feature(db, id) { println!("{}", msg); }
            }
            true
        }

        // --- Worktree lifecycle ---

        Commands::EnsureWorktree { id } => {
            let f = match db.features.get(&id) {
                Some(f) => f.clone(),
                None => { println!("Feature {} not found", id); return false; }
            };
            let wt_path = format!("../wt-{}", id);
            let existing = forge_git::git_worktree_list();
            if existing.iter().any(|(_, b)| b == &f.branch_name) {
                println!("{}: worktree already exists for branch '{}'", id, f.branch_name);
                return false;
            }
            if forge_git::git_branch_exists(&f.branch_name) {
                if !forge_git::git_worktree_create(&wt_path, &f.branch_name, "main") {
                    println!("{}: failed to create worktree", id);
                    return false;
                }
            } else {
                if !forge_git::git_worktree_create(&wt_path, &f.branch_name, "main") {
                    println!("{}: failed to create worktree + branch", id);
                    return false;
                }
            }
            println!("{}: worktree created at {}", id, wt_path);
            true
        }

        Commands::FindWorktree { id } => {
            let f = match db.features.get(&id) {
                Some(f) => f,
                None => { println!("Feature {} not found", id); return false; }
            };
            let worktrees = forge_git::git_worktree_list();
            match worktrees.iter().find(|(_, b)| b == &f.branch_name) {
                Some((path, _)) => println!("{}: {}", id, path),
                None => println!("{}: no worktree found", id),
            }
            false
        }

        Commands::CleanupWorktrees => {
            let worktrees = forge_git::git_worktree_list();
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db.features.iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                match feature_id {
                    Some(fid) => {
                        if db.features[&fid].status.is_done()
                            && forge_git::git_worktree_remove(path)
                        {
                            println!("Removed worktree for {} ({})", fid, path);
                            cleaned += 1;
                        }
                    }
                    None => {
                        println!("Orphan worktree: {} (branch '{}')", path, branch);
                    }
                }
            }
            forge_git::git_worktree_prune();
            println!("Cleaned {} worktrees", cleaned);
            false
        }

        Commands::WorktreeStatus => {
            let worktrees = forge_git::git_worktree_list();
            if worktrees.is_empty() {
                println!("No feature worktrees.");
                return false;
            }
            for (path, branch) in &worktrees {
                let feature_id = db.features.iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.as_str())
                    .unwrap_or("?");
                let clean = forge_git::run("git", &["-C", path, "status", "--porcelain"]).stdout.is_empty();
                let head = forge_git::run("git", &["-C", path, "rev-parse", "--short", "HEAD"]).stdout.trim().to_string();
                let detached = forge_git::run("git", &["-C", path, "symbolic-ref", "HEAD"]).stdout.is_empty();
                let status = if detached { "DETACHED" } else if clean { "clean" } else { "dirty" };
                println!("  {} [{}] branch={} head={} {}", path, feature_id, branch, head, status);
            }
            false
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

        Commands::SelectBatch { max_speculative } => {
            let batch = db.select_batch(max_speculative);
            if batch.is_empty() {
                println!("No features ready to develop.");
            } else {
                for (i, id) in batch.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!("  {} {} [{}] {} (risk={})", label, id, f.status, f.problem, f.risk);
                }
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
                println!("Run `forgectl sync-all {}` to refresh state.", id);
                return false;
            }
            let branch = match db.features.get(&id) {
                Some(f) => f.branch_name.clone(),
                None => { println!("Feature {} not found", id); return false; }
            };
            let current = forge_git::git_current_branch().unwrap_or_default();
            if current != "main" {
                let r = forge_git::run("git", &["checkout", "main"]);
                if !r.exit_ok { println!("Failed to checkout main: {}", r.stderr); return false; }
            }
            let r = forge_git::run("git", &["merge", &branch, "--no-ff", "-m", &format!("merge: {}", id)]);
            if !r.exit_ok {
                println!("Merge failed: {}", r.stderr);
                if current != "main" { let _ = forge_git::run("git", &["checkout", &current]); }
                return false;
            }
            if let Some(f) = db.features.get_mut(&id) {
                f.status = FeatureStatus::Merged;
            }
            let _ = forge_git::run("git", &["branch", "-d", &branch]);
            println!("Merged {} ({}) into main. Branch deleted.", id, branch);
            true
        }

        Commands::ValidateFeature { id } => {
            let issues = db.validate_feature(&id);
            if issues.is_empty() {
                println!("{}: validated OK", id);
            } else {
                for i in &issues { println!("  {}: {}", id, i); }
            }
            false
        }

        // --- Priority management ---

        Commands::Bump { id } => match db.bump_to_soonest(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::BumpNow { id } => match db.bump_now(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::ClearBumpNow { id } => {
            db.clear_bump_now(&id);
            println!("{}: bump_now cleared", id);
            true
        }

        // --- Adhoc work ---

        Commands::AdhocStart { id, branch } => match db.adhoc_start(&id, &branch) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        Commands::AdhocStatus => {
            let adhoc: Vec<&Feature> = db.features.values().filter(|f| f.adhoc).collect();
            if adhoc.is_empty() {
                println!("No adhoc features.");
            } else {
                for f in &adhoc {
                    println!("{} [{}] {} branch={}", f.id, f.status, f.problem, f.branch_name);
                }
            }
            false
        }

        Commands::AdhocIntegrate { id, phase } => match db.adhoc_integrate(&id, &phase) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },

        // --- Tier 4: Auto loop ---

        Commands::Tick => {
            // Phase 1: Cleanup — remove worktrees for merged features
            let worktrees = forge_git::git_worktree_list();
            let mut cleaned = 0;
            for (path, branch) in &worktrees {
                let feature_id = db.features.iter()
                    .find(|(_, f)| &f.branch_name == branch)
                    .map(|(id, _)| id.clone());
                if let Some(fid) = feature_id {
                    if db.features[&fid].status.is_done()
                        && forge_git::git_worktree_remove(path)
                    {
                        cleaned += 1;
                    }
                }
            }
            if cleaned > 0 {
                forge_git::git_worktree_prune();
                println!("Cleaned {} stale worktrees.", cleaned);
            }

            // Phase 2: Sync all non-terminal features
            let ids: Vec<String> = db.features.keys()
                .filter(|id| !db.features[*id].status.is_done())
                .cloned().collect();

            if !ids.is_empty() {
                println!("Syncing {} features...", ids.len());
                for id in &ids {
                    for msg in forge_workflow::sync_all_feature(db, id) { println!("  {}", msg); }
                }
            }

            // Phase 3: Select — primary + speculative
            let batch = db.select_batch(2);
            if batch.is_empty() {
                // Phase 6: Idle — suggest what to unblock
                println!("\nNo features ready to develop.");
                let open: Vec<(&String, &Feature)> = db.features.iter()
                    .filter(|(_, f)| !f.status.is_done())
                    .collect();
                if open.is_empty() {
                    println!("All features done.");
                } else {
                    let mut blocked_features: Vec<(&String, Vec<&String>)> = Vec::new();
                    for (id, f) in &open {
                        let missing: Vec<&String> = f.dependencies.iter()
                            .filter(|dep| db.features.get(*dep).is_none_or(|d| !d.status.is_done()))
                            .collect();
                        if !missing.is_empty() {
                            blocked_features.push((id, missing));
                        }
                    }
                    if !blocked_features.is_empty() {
                        println!("Blocked features:");
                        for (id, deps) in &blocked_features {
                            let names: Vec<&str> = deps.iter().map(|d| d.as_str()).collect();
                            println!("  {} waiting on: {}", id, names.join(", "));
                        }
                    }
                }
            } else {
                // Phase 4: Dispatch — report what to work on
                for (i, id) in batch.iter().enumerate() {
                    let f = &db.features[id];
                    let label = if i == 0 { "PRIMARY" } else { "SPEC" };
                    println!("\n  {} {} [{}] {} (risk={})", label, id, f.status, f.problem, f.risk);
                    if let Some(pos) = db.phase_position(id) { println!("    {}", pos); }
                    let reasons = db.check_merge_ready(id);
                    if !reasons.is_empty() {
                        println!("    merge-blocked: {}", reasons.join(", "));
                    } else {
                        println!("    READY TO MERGE");
                    }
                    db.record_select(id);
                }
                // Phase 5: Compact — agent handles commit/push
                println!("\nAgent: commit, push, then run `forgectl sync-all <id>`.");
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
                    !f.status.is_done() && !f.ci_checks_green && f.branch_sha.is_some()
                })
                .cloned().collect();
            if stalled.is_empty() { println!("No stalled features."); return false; }
            for id in &stalled {
                match forge_workflow::run_ci(db, id) {
                    Ok(msg) => println!("  {}", msg),
                    Err(e) => println!("  {} error: {}", id, e),
                }
            }
            true
        }

        Commands::Remediate { id } => {
            let reasons = db.check_merge_ready(&id);
            if reasons.is_empty() {
                println!("{}: already ready", id);
                db.clear_remediation(&id);
                return false;
            }
            let max_attempts = 3;
            let attempts = db.remediation_attempts(&id);
            if attempts >= max_attempts {
                println!("{}: max remediation attempts ({}) reached, needs human intervention", id, max_attempts);
                return false;
            }
            println!("{}: remediation attempt {}/{}", id, attempts + 1, max_attempts);
            for reason in &reasons {
                match *reason {
                    "checks-not-green" => {
                        println!("  re-running CI...");
                        if let Ok(msg) = forge_workflow::run_ci(db, &id) { println!("    {}", msg); }
                    }
                    "compliance-stale" | "compliance-fail" => {
                        println!("  re-running compliance...");
                        if let Ok(msg) = forge_workflow::sync_compliance(db, &id) { println!("    {}", msg); }
                    }
                    "review-stale" | "review-fail" => {
                        println!("  re-running review...");
                        if let Ok(msg) = forge_workflow::sync_review(db, &id) { println!("    {}", msg); }
                    }
                    "branch-not-mergeable" | "branch-behind" => {
                        println!("  attempting rebase...");
                        let f = match db.features.get(&id) { Some(f) => f, None => continue };
                        let branch = f.branch_name.clone();
                        let r = forge_git::run("git", &["checkout", &branch]);
                        if r.exit_ok {
                            let r2 = forge_git::run("git", &["rebase", "main"]);
                            if !r2.exit_ok { let _ = forge_git::run("git", &["rebase", "--abort"]); }
                            let _ = forge_git::run("git", &["checkout", "main"]);
                        }
                    }
                    _ => println!("  no auto-remediation for: {}", reason),
                }
            }
            db.record_remediation(&id);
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
            let issues = db.audit_features_pure();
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

        Commands::SetCiCommand { command } => {
            db.ci_command = command;
            println!("CI command updated.");
            true
        }
        Commands::ShowCiCommand => {
            if db.ci_command.is_empty() {
                println!("No CI command configured.");
            } else {
                println!("{}", db.ci_command);
            }
            false
        }
        Commands::SetComplianceCommand { command } => {
            db.compliance_command = command;
            println!("Compliance command updated.");
            true
        }
        Commands::ShowComplianceCommand => {
            if db.compliance_command.is_empty() {
                println!("No compliance command configured.");
            } else {
                println!("{}", db.compliance_command);
            }
            false
        }
    }
}

// --- Shell ---

fn run_shell(db: &mut Database, db_path: &Path) {
    println!("forgectl shell. Type 'help' for commands, 'exit' to quit.");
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
                    println!("  set-branch <id> --sha <sha>");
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
                    println!("  ensure-worktree <id> / find-worktree <id> / cleanup-worktrees / worktree-status");
                    println!("  select-next / select-batch [--max-spec N] / plan-position <id> / status-summary");
                    println!("  merge-feature <id> / validate-feature <id>");
                    println!("  bump <id> / bump-now <id> / clear-bump-now <id>");
                    println!("  adhoc-start <id> --branch <branch> / adhoc-status / adhoc-integrate <id> --phase <phase>");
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
                    std::iter::once("forgectl".to_string())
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

// --- Entry point ---

/// Parse argv and run one command (or the interactive shell).
///
/// Both the `forgectl` binary and its `fctl` alias are thin wrappers around
/// this, so the CLI has a single implementation and its tests build once.
pub fn run() {
    let cli = Cli::parse();
    // A missing file already loads as an empty database, so any error here means
    // the file exists and cannot be read. Continuing would hand back an empty
    // database that the next mutating command would save straight over the top
    // of the user's real one.
    let mut db = match Database::load(&cli.db) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!("Refusing to continue: proceeding would overwrite {} with an empty database.",
                cli.db.display());
            std::process::exit(1);
        }
    };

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
            branch_sha: None, draft: true, mergeable: false, branch_behind: false,
            adhoc: false, bumped_now: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None, ci_output: None,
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

    /// Criteria gate merges, so there must be a way to set them after the
    /// feature exists. Repeated flags keep commas inside a criterion intact.
    #[test]
    fn cmd_set_criteria_updates_a_blocking_gate() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(&mut db, Commands::SetCriteria {
            id: "a".to_string(),
            criteria: vec![
                "returns Hello, <name>!".to_string(),
                "handles an empty name".to_string(),
            ],
        });
        assert!(dirty);
        assert_eq!(db.features["a"].acceptance_criteria.len(), 2);
        assert_eq!(db.features["a"].acceptance_criteria[0], "returns Hello, <name>!",
            "a comma inside a criterion must survive");
    }

    #[test]
    fn cmd_set_criteria_reports_a_missing_feature() {
        let mut db = Database::new();
        let dirty = execute_command(&mut db, Commands::SetCriteria {
            id: "nope".to_string(), criteria: vec!["x".to_string()],
        });
        assert!(!dirty);
    }

    #[test]
    fn cmd_set_test_plan_updates_the_feature() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let dirty = execute_command(&mut db, Commands::SetTestPlan {
            id: "a".to_string(), steps: vec!["unit, then integration".to_string()],
        });
        assert!(dirty);
        assert_eq!(db.features["a"].test_plan, vec!["unit, then integration"]);
    }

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
    fn cmd_set_branch_resets_draft() {
        let mut db = Database::new(); db.add_feature(make_feature("a"));
        execute_command(&mut db, Commands::SetBranch {
            id: "a".to_string(), sha: "abc123".to_string(),
        });
        assert!(!db.features["a"].draft);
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

    #[test]
    fn cmd_set_ci_command() {
        let mut db = Database::new();
        assert!(db.ci_command.is_empty());
        execute_command(&mut db, Commands::SetCiCommand { command: "docker run --rm -v .:/w -w /w myimage ci.sh".to_string() });
        assert_eq!(db.ci_command, "docker run --rm -v .:/w -w /w myimage ci.sh");
    }

    #[test]
    fn cmd_set_compliance_command() {
        let mut db = Database::new();
        assert!(db.compliance_command.is_empty());
        execute_command(&mut db, Commands::SetComplianceCommand { command: "make lint".to_string() });
        assert_eq!(db.compliance_command, "make lint");
    }

    #[test]
    fn cmd_add_feature_rejects_duplicate() {
        let mut db = Database::new();
        execute_command(&mut db, Commands::AddFeature {
            id: "a".to_string(), problem: "p".to_string(), branch_name: "b".to_string(),
            status: FeatureStatus::Proposed, acceptance_criteria: vec!["c".to_string()],
            test_plan: vec!["t".to_string()], agent_handoff: String::new(),
            kind: FeatureKind::Feature, risk: 5, touchpoints: Vec::new(), test_surfaces: Vec::new(),
        });
        let dirty = execute_command(&mut db, Commands::AddFeature {
            id: "a".to_string(), problem: "p2".to_string(), branch_name: "b2".to_string(),
            status: FeatureStatus::Proposed, acceptance_criteria: vec!["c".to_string()],
            test_plan: vec!["t".to_string()], agent_handoff: String::new(),
            kind: FeatureKind::Feature, risk: 5, touchpoints: Vec::new(), test_surfaces: Vec::new(),
        });
        assert!(!dirty);
    }

    #[test]
    fn cmd_validate_feature_catches_missing_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.dependencies = vec!["missing".to_string()];
        db.add_feature(a);
        let dirty = execute_command(&mut db, Commands::ValidateFeature { id: "a".to_string() });
        assert!(!dirty);
    }

    #[test]
    fn cmd_bump_to_soonest() {
        let mut db = Database::new();
        db.add_phase_simple("phase1", "P1");
        db.add_phase_simple("phase2", "P2");
        db.add_phase_simple("phase3", "P3");
        let mut f = make_feature("feat1");
        f.parallel_safe = true;
        f.risk = 3;
        db.add_feature(f);
        db.assign_feature("feat1", "phase3").unwrap();
        let result = db.bump_to_soonest("feat1");
        assert!(result.is_ok());
        assert!(result.unwrap().contains("phase1"));
    }

    #[test]
    fn cmd_bump_now() {
        let mut db = Database::new();
        let f = make_feature("feat1");
        db.add_feature(f);
        let result = db.bump_now("feat1");
        assert!(result.is_ok());
        assert!(db.features["feat1"].bumped_now);
    }

    #[test]
    fn cmd_select_batch_picks_bumped_now() {
        let mut db = Database::new();
        db.add_phase_simple("phase1", "P1");
        let mut f = make_feature("feat1");
        f.parallel_safe = true;
        db.add_feature(f);
        db.assign_feature("feat1", "phase1").unwrap();
        db.bump_now("feat1").unwrap();
        let batch = db.select_batch(2);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0], "feat1");
    }

    #[test]
    fn cmd_adhoc_start_and_integrate() {
        let mut db = Database::new();
        let result = db.adhoc_start("adhoc1", "feature/adhoc-test");
        assert!(result.is_ok());
        assert!(db.features["adhoc1"].adhoc);
        assert_eq!(db.features["adhoc1"].branch_name, "feature/adhoc-test");
        db.add_phase_simple("phase1", "P1");
        let result = db.adhoc_integrate("adhoc1", "phase1");
        assert!(result.is_ok());
        assert!(!db.features["adhoc1"].adhoc);
        assert!(db.phases["phase1"].feature_ids.contains(&"adhoc1".to_string()));
    }

    #[test]
    fn cmd_adhoc_integrate_rejects_non_adhoc() {
        let mut db = Database::new();
        let f = make_feature("feat1");
        db.add_feature(f);
        db.add_phase_simple("phase1", "P1");
        let result = db.adhoc_integrate("feat1", "phase1");
        assert!(result.is_err());
    }

    #[test]
    fn cmd_adhoc_start_rejects_duplicate() {
        let mut db = Database::new();
        db.adhoc_start("feat1", "feature/test").unwrap();
        let result = db.adhoc_start("feat1", "feature/test");
        assert!(result.is_err());
    }

}
