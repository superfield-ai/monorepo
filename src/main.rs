use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Status {
    Proposed,
    Specced,
    Wontfix,
    InProgress,
    Coded,
    Qa,
    Merged,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Status::Proposed => "proposed",
            Status::Specced => "specced",
            Status::Wontfix => "wontfix",
            Status::InProgress => "in-progress",
            Status::Coded => "coded",
            Status::Qa => "qa",
            Status::Merged => "merged",
        };
        write!(f, "{}", s)
    }
}

impl std::str::FromStr for Status {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proposed" => Ok(Status::Proposed),
            "specced" => Ok(Status::Specced),
            "wontfix" => Ok(Status::Wontfix),
            "in-progress" => Ok(Status::InProgress),
            "coded" => Ok(Status::Coded),
            "qa" => Ok(Status::Qa),
            "merged" => Ok(Status::Merged),
            _ => Err(format!("unknown status: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Feature {
    id: String,
    problem: String,
    branch_name: String,
    status: Status,
    acceptance_criteria: Vec<String>,
    test_plan: Vec<String>,
    agent_handoff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Phase {
    id: String,
    feature_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Release {
    id: String,
    phase_ids: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Database {
    features: HashMap<String, Feature>,
    phases: HashMap<String, Phase>,
    releases: HashMap<String, Release>,
    waterfall: Vec<Vec<String>>,
}

impl Database {
    fn new() -> Self {
        Self::default()
    }

    fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        bincode::deserialize(&bytes).map_err(|e| format!("failed to decode {}: {}", path.display(), e))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(".project-status.db.tmp");
        let bytes = bincode::serialize(self).map_err(|e| format!("failed to encode: {}", e))?;
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| format!("failed to create {}: {}", tmp.display(), e))?;
            f.write_all(&bytes).map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
            f.sync_all().map_err(|e| format!("failed to sync {}: {}", tmp.display(), e))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("failed to rename {} -> {}: {}", tmp.display(), path.display(), e))
    }

    fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    fn get_feature(&self, id: &str) -> Option<&Feature> {
        self.features.get(id)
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

    fn add_to_waterfall(&mut self, step: Vec<String>) {
        self.waterfall.push(step);
    }
}

#[derive(Parser)]
#[command(name = "project-status")]
#[command(about = "In-memory engineering project status tracker")]
struct Cli {
    /// Path to the database file
    #[arg(long, default_value = ".project-status.db", global = true)]
    db: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Add a new feature
    AddFeature {
        id: String,
        problem: String,
        branch_name: String,
        #[arg(long, default_value = "proposed")]
        status: Status,
        #[arg(long, value_delimiter = ',')]
        acceptance_criteria: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        test_plan: Vec<String>,
        #[arg(long, default_value = "")]
        agent_handoff: String,
    },
    /// List all features
    ListFeatures,
    /// Show a single feature
    ShowFeature { id: String },
    /// Update a feature's status
    SetStatus { id: String, status: Status },
    /// Add a phase
    AddPhase { id: String },
    /// Add a feature to a phase
    PhaseAddFeature { phase_id: String, feature_id: String },
    /// List phases
    ListPhases,
    /// Add a release
    AddRelease { id: String },
    /// Add a phase to a release
    ReleaseAddPhase { release_id: String, phase_id: String },
    /// List releases
    ListReleases,
    /// Add a waterfall step (parallel feature ids separated by commas)
    WaterfallAdd { feature_ids: String },
    /// Show the waterfall
    ShowWaterfall,
    /// Export the database as JSON to stdout
    Export,
    /// Start an interactive shell
    Shell,
}

/// Execute a command. Returns true if the database was mutated.
fn execute_command(db: &mut Database, command: Commands) -> bool {
    match command {
        Commands::AddFeature {
            id,
            problem,
            branch_name,
            status,
            acceptance_criteria,
            test_plan,
            agent_handoff,
        } => {
            let feature = Feature {
                id: id.clone(),
                problem,
                branch_name,
                status,
                acceptance_criteria,
                test_plan,
                agent_handoff,
            };
            db.add_feature(feature);
            println!("Added feature {}", id);
            true
        }
        Commands::ListFeatures => {
            for (id, feature) in &db.features {
                println!("{} [{}] {}", id, feature.status, feature.problem);
            }
            false
        }
        Commands::ShowFeature { id } => match db.get_feature(&id) {
            Some(f) => {
                println!("Feature: {}", f.id);
                println!("  Problem: {}", f.problem);
                println!("  Branch: {}", f.branch_name);
                println!("  Status: {}", f.status);
                println!("  Acceptance Criteria:");
                for c in &f.acceptance_criteria {
                    println!("    - {}", c);
                }
                println!("  Test Plan:");
                for t in &f.test_plan {
                    println!("    - {}", t);
                }
                println!("  Agent Handoff: {}", f.agent_handoff);
                false
            }
            None => {
                println!("Feature {} not found", id);
                false
            }
        },
        Commands::SetStatus { id, status } => match db.get_feature_mut(&id) {
            Some(f) => {
                f.status = status;
                println!("Updated {} status to {}", id, f.status);
                true
            }
            None => {
                println!("Feature {} not found", id);
                false
            }
        },
        Commands::AddPhase { id } => {
            db.add_phase(Phase {
                id: id.clone(),
                feature_ids: vec![],
            });
            println!("Added phase {}", id);
            true
        }
        Commands::PhaseAddFeature {
            phase_id,
            feature_id,
        } => {
            if !db.features.contains_key(&feature_id) {
                println!("Feature {} not found", feature_id);
                return false;
            }
            match db.get_phase_mut(&phase_id) {
                Some(p) => {
                    p.feature_ids.push(feature_id.clone());
                    println!("Added {} to phase {}", feature_id, phase_id);
                    true
                }
                None => {
                    println!("Phase {} not found", phase_id);
                    false
                }
            }
        }
        Commands::ListPhases => {
            for (id, phase) in &db.phases {
                println!("{}: {}", id, phase.feature_ids.join(", "));
            }
            false
        }
        Commands::AddRelease { id } => {
            db.add_release(Release {
                id: id.clone(),
                phase_ids: vec![],
            });
            println!("Added release {}", id);
            true
        }
        Commands::ReleaseAddPhase {
            release_id,
            phase_id,
        } => {
            if !db.phases.contains_key(&phase_id) {
                println!("Phase {} not found", phase_id);
                return false;
            }
            match db.get_release_mut(&release_id) {
                Some(r) => {
                    r.phase_ids.push(phase_id.clone());
                    println!("Added {} to release {}", phase_id, release_id);
                    true
                }
                None => {
                    println!("Release {} not found", release_id);
                    false
                }
            }
        }
        Commands::ListReleases => {
            for (id, release) in &db.releases {
                println!("{}: {}", id, release.phase_ids.join(", "));
            }
            false
        }
        Commands::WaterfallAdd { feature_ids } => {
            let ids: Vec<String> = feature_ids.split(',').map(|s| s.trim().to_string()).collect();
            db.add_to_waterfall(ids.clone());
            println!("Added waterfall step: {}", ids.join(", "));
            true
        }
        Commands::ShowWaterfall => {
            for (i, step) in db.waterfall.iter().enumerate() {
                println!("Step {}: {}", i + 1, step.join(" | "));
            }
            false
        }
        Commands::Export => {
            match serde_json::to_string_pretty(&db) {
                Ok(json) => println!("{}", json),
                Err(e) => eprintln!("Failed to export: {}", e),
            }
            false
        }
        Commands::Shell => unreachable!("shell is handled by main"),
    }
}

fn run_shell(db: &mut Database, db_path: &Path) {
    println!("project-status shell. Type 'help' for commands, 'exit' to quit.");
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        if let Err(e) = std::io::Write::flush(&mut std::io::stdout()) {
            eprintln!("I/O error: {}", e);
            break;
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "exit" || trimmed == "quit" {
                    break;
                }
                if trimmed == "help" {
                    println!("Commands:");
                    println!("  add-feature <id> <problem> <branch> [--status <status>]");
                    println!("            [--acceptance-criteria a,b] [--test-plan a,b] [--agent-handoff <text>]");
                    println!("  list-features");
                    println!("  show-feature <id>");
                    println!("  set-status <id> <status>");
                    println!("  add-phase <id>");
                    println!("  phase-add-feature <phase> <feature>");
                    println!("  list-phases");
                    println!("  add-release <id>");
                    println!("  release-add-phase <release> <phase>");
                    println!("  list-releases");
                    println!("  waterfall-add <feature-ids-comma-separated>");
                    println!("  show-waterfall");
                    println!("  export");
                    println!("  exit / quit");
                    continue;
                }
                let args = match shlex::split(trimmed) {
                    Some(args) => args,
                    None => {
                        println!("Invalid quoting");
                        continue;
                    }
                };
                match Cli::try_parse_from(
                    std::iter::once("project-status".to_string())
                        .chain(["--db".to_string(), db_path.display().to_string()])
                        .chain(args),
                ) {
                    Ok(cli) => {
                        if matches!(cli.command, Commands::Shell) {
                            println!("Already in shell");
                            continue;
                        }
                        let dirty = execute_command(db, cli.command);
                        if dirty {
                            if let Err(e) = db.save(db_path) {
                                eprintln!("Failed to save: {}", e);
                            }
                        }
                    }
                    Err(e) => println!("{}", e),
                }
            }
            Err(e) => {
                eprintln!("I/O error: {}", e);
                break;
            }
        }
    }
}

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
            if let Err(e) = db.save(&cli.db) {
                eprintln!("Failed to save: {}", e);
            }
        }
    }
}
