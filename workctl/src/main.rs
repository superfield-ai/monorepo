use clap::{Parser, Subcommand};
use forge_core::{Database, FlowBranch, FlowExpect, FlowStep, RegisteredFlow};
use std::collections::HashMap;
use std::path::PathBuf;

// --- CLI ---

#[derive(Parser)]
#[command(name = "workctl")]
#[command(about = "Harness for driving inference agents against a forge plan")]
struct Cli {
    #[arg(long, default_value = ".forgectl.db", global = true)]
    db: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage reusable skills injected into agent prompts
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
    /// Register and drive YAML-defined agent flows
    Flow {
        #[command(subcommand)]
        command: FlowCommands,
    },
    /// Inspect and control the supervised auto-loop
    Supervisor {
        #[command(subcommand)]
        command: SupervisorCommands,
    },
    /// Start the supervised auto-loop over the forge
    Run {
        #[arg(long, default_value = "5")]
        max_restarts: u32,
        #[arg(long, default_value = "2")]
        initial_backoff: u64,
        #[arg(long, default_value = "600")]
        tick_timeout: u64,
    },
}

#[derive(Subcommand)]
enum SkillCommands {
    /// Register a new skill from a markdown file
    Register {
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
    },
    /// Update fields of an existing skill
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
    },
    List,
    Show { id: String },
    Delete { id: String },
}

#[derive(Subcommand)]
enum FlowCommands {
    /// Register a flow from a YAML definition
    Register {
        id: String,
        #[arg(long)]
        file: PathBuf,
    },
    List,
    Show { id: String },
    /// Print the current prompt for an execution, with skills injected
    Prompt { id: String },
    /// Begin a new execution of a registered flow
    Start { id: String },
    /// Feed an agent response to an execution and advance
    Advance {
        id: String,
        #[arg(long)]
        response: String,
    },
}

#[derive(Subcommand)]
enum SupervisorCommands {
    Status,
    Stop,
}

// --- Command execution ---

fn execute_command(db: &mut Database, command: Commands) -> bool {
    match command {
        Commands::Skill { command } => execute_skill(db, command),
        Commands::Flow { command } => execute_flow(db, command),
        Commands::Supervisor { command } => execute_supervisor(command),
        Commands::Run { max_restarts, initial_backoff, tick_timeout } => {
            let config = forge_supervisor::SupervisorConfig {
                max_restarts,
                initial_backoff_secs: initial_backoff,
                tick_timeout_secs: tick_timeout,
                ..Default::default()
            };
            println!("=== workctl supervised run ===");
            println!("Vendor binary: {}", config.vendor_binary);
            println!("Args: {}", config.vendor_args.join(" "));
            println!("Max restarts: {}", config.max_restarts);
            println!("Initial backoff: {}s", config.initial_backoff_secs);
            println!("Tick timeout: {}s", config.tick_timeout_secs);
            println!();
            println!("[stub] Supervisor not yet implemented.");
            println!("This would spawn and monitor the vendor binary with:");
            println!("  - exponential backoff restart on crash");
            println!("  - resource quota enforcement");
            println!("  - clean shutdown on SIGINT/SIGTERM");
            println!("  - vendor binary swap support");
            false
        }
    }
}

fn execute_skill(db: &mut Database, command: SkillCommands) -> bool {
    match command {
        SkillCommands::Register { id, name, description, file, tags } => {
            let body = match std::fs::read_to_string(&file) {
                Ok(content) => content,
                Err(e) => { println!("Error reading {}: {}", file.display(), e); return false; }
            };
            match db.skill_register(&id, &name, &description, &body, tags) {
                Ok(msg) => { println!("{}", msg); true }
                Err(e) => { println!("Error: {}", e); false }
            }
        }

        SkillCommands::Update { id, name, description, file, tags } => {
            let body = if let Some(ref f) = file {
                match std::fs::read_to_string(f) {
                    Ok(content) => Some(content),
                    Err(e) => { println!("Error reading {}: {}", f.display(), e); return false; }
                }
            } else { None };
            let tags_opt = if tags.is_empty() { None } else { Some(tags) };
            match db.skill_update(&id, name.as_deref(), description.as_deref(), body.as_deref(), tags_opt) {
                Ok(msg) => { println!("{}", msg); true }
                Err(e) => { println!("Error: {}", e); false }
            }
        }

        SkillCommands::List => {
            if db.skills.is_empty() {
                println!("No skills registered.");
            } else {
                for skill in db.skill_list() {
                    let tags = skill.tags.join(", ");
                    println!("{} [{}] {} (tags: {})", skill.id, skill.name, skill.description, tags);
                }
            }
            false
        }

        SkillCommands::Show { id } => match db.skill_get(&id) {
            Some(skill) => {
                println!("Skill: {} ({})", skill.id, skill.name);
                println!("Description: {}", skill.description);
                println!("Tags: {}", skill.tags.join(", "));
                println!("\n---\n{}\n---", skill.body);
                false
            }
            None => { println!("Skill not found: {}", id); false }
        },

        SkillCommands::Delete { id } => match db.skill_delete(&id) {
            Ok(msg) => { println!("{}", msg); true }
            Err(e) => { println!("Error: {}", e); false }
        },
    }
}

fn execute_flow(db: &mut Database, command: FlowCommands) -> bool {
    match command {
        FlowCommands::Register { id, file } => {
            let yaml = match std::fs::read_to_string(&file) {
                Ok(content) => content,
                Err(e) => { println!("Error reading {}: {}", file.display(), e); return false; }
            };
            match forge_flow::parse_flow_yaml(&yaml) {
                Ok(flow) => {
                    let reg = RegisteredFlow {
                        id: id.clone(),
                        name: flow.name,
                        steps: flow.steps.into_iter().map(convert_step).collect(),
                    };
                    db.register_flow(reg);
                    println!("Registered flow: {}", id);
                    true
                }
                Err(e) => { println!("Error: {}", e); false }
            }
        }

        FlowCommands::List => {
            if db.flows.is_empty() {
                println!("No flows registered.");
            } else {
                for (id, flow) in &db.flows {
                    println!("{}: {} ({} steps)", id, flow.name, flow.steps.len());
                }
            }
            false
        }

        FlowCommands::Show { id } => {
            match db.flow_get(&id) {
                Some(flow) => {
                    println!("Flow: {} ({})", flow.id, flow.name);
                    for step in &flow.steps {
                        println!("\n  Step: {}", step.id);
                        println!("    expect: {:?}", step.expect);
                        if !step.branches.is_empty() {
                            println!("    branches:");
                            for b in &step.branches {
                                println!("      {} => {}", b.condition, b.goto);
                            }
                        }
                        if let Some(ref default) = step.default {
                            println!("    default: {}", default);
                        }
                    }
                }
                None => println!("Flow not found: {}", id),
            }
            false
        }

        FlowCommands::Prompt { id } => {
            match db.flow_current_prompt(&id) {
                Ok(p) => {
                    let with_skills = db.inject_skills_from_prompt(&p).unwrap_or(p);
                    println!("{}", with_skills);
                }
                Err(e) => println!("Error: {}", e),
            }
            false
        }

        FlowCommands::Start { id } => match db.flow_start(&id) {
            Ok(exec_id) => {
                let prompt = db.flow_current_prompt(&exec_id).unwrap_or_default();
                let prompt = db.inject_skills_from_prompt(&prompt).unwrap_or(prompt);
                let step = db.flow_executions.get(&exec_id)
                    .map(|e| e.state.current_step.as_str())
                    .unwrap_or("unknown");
                println!("=== Execution: {} ===", exec_id);
                println!("=== Step: {} ===", step);
                println!("{}", prompt);
                println!("\n(Agent: reply with the response to advance)");
                true
            }
            Err(e) => { println!("Error: {}", e); false }
        },

        FlowCommands::Advance { id, response } => {
            match db.flow_advance(&id, &response) {
                Ok(Some(next)) => {
                    let prompt = db.flow_current_prompt(&id).unwrap_or_default();
                    let prompt = db.inject_skills_from_prompt(&prompt).unwrap_or(prompt);
                    println!("=== Next step: {} ===", next);
                    println!("{}", prompt);
                    println!("\n(Agent: reply with the response to advance)");
                    true
                }
                Ok(None) => {
                    println!("Flow complete. Variables:");
                    let empty = HashMap::new();
                    let vars = db.flow_executions.get(&id).map(|e| &e.state.variables).unwrap_or(&empty);
                    for (k, v) in vars {
                        println!("  {}={}", k, v);
                    }
                    true
                }
                Err(e) => { println!("Error: {}", e); false }
            }
        }
    }
}

fn execute_supervisor(command: SupervisorCommands) -> bool {
    match command {
        SupervisorCommands::Status => {
            println!("[stub] No supervisor running (process tracking not yet implemented).");
            false
        }
        SupervisorCommands::Stop => {
            println!("[stub] Nothing to stop (process tracking not yet implemented).");
            false
        }
    }
}

/// Translate a parsed YAML step into the persisted `forge-core` representation.
fn convert_step(step: forge_flow::FlowStep) -> FlowStep {
    FlowStep {
        id: step.id,
        prompt: step.prompt,
        expect: match step.expect {
            forge_flow::FlowExpect::Json => FlowExpect::Json,
            forge_flow::FlowExpect::Text => FlowExpect::Text,
        },
        branches: step.branches.into_iter()
            .map(|b| FlowBranch { condition: b.condition, goto: b.goto })
            .collect(),
        default: step.default,
        output: step.output,
    }
}

fn main() {
    let cli = Cli::parse();
    let mut db = Database::load(&cli.db).unwrap_or_else(|e| {
        eprintln!("Warning: {}", e);
        Database::new()
    });

    let dirty = execute_command(&mut db, cli.command);
    if dirty {
        if let Err(e) = db.save(&cli.db) { eprintln!("Failed to save: {}", e); }
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_FLOW_YAML: &str = r#"
name: test-flow
steps:
  - id: classify
    prompt: "Classify this. Reply with JSON: {\"novel\": true}"
    expect: json
    branches:
      - condition: .novel == true
        goto: deep-research
    default: quick-triage
  - id: deep-research
    prompt: "Research deeply."
    expect: text
    output: research
  - id: quick-triage
    prompt: "Quick triage."
    expect: text
    output: triage
"#;

    fn register_test_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(TEST_FLOW_YAML).unwrap();
        db.register_flow(RegisteredFlow {
            id: "test-flow".to_string(),
            name: flow.name,
            steps: flow.steps.into_iter().map(convert_step).collect(),
        });
    }

    #[test]
    fn cmd_skills_register_and_show() {
        let mut db = Database::new();
        let result = db.skill_register("test-skill", "Test", "A test skill", "# Hello", vec!["test".to_string()]);
        assert!(result.is_ok());

        let skill = db.skill_get("test-skill");
        assert!(skill.is_some());
        assert_eq!(skill.unwrap().body, "# Hello");

        let skills = db.skill_list();
        assert_eq!(skills.len(), 1);

        let matched = db.skill_match("test");
        assert_eq!(matched.len(), 1);

        db.skill_delete("test-skill").unwrap();
        assert!(db.skill_get("test-skill").is_none());
    }

    #[test]
    fn cmd_skills_inject() {
        let mut db = Database::new();
        db.skill_register("inject-test", "Inject", "Test injection", "You are a helper.", vec!["util".to_string()]).unwrap();
        let injected = db.skill_inject("Analyze this code.", "inject-test").unwrap();
        assert!(injected.contains("You are a helper."));
        assert!(injected.contains("Analyze this code."));
    }

    #[test]
    fn cmd_flow_register_and_start() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        let prompt = db.flow_current_prompt(&exec_id).unwrap();
        assert!(prompt.contains("Classify"));
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("deep-research".to_string()));
        let next = db.flow_advance(&exec_id, "research done").unwrap();
        assert_eq!(next, None);
    }

    /// End-to-end: workctl loads a DB written to disk and drives a flow through
    /// the CLI command layer, persisting execution state between invocations.
    #[test]
    fn loads_db_and_executes_flow_through_commands() {
        let dir = std::env::temp_dir().join("workctl-flow-integration");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("integration.db");
        let _ = std::fs::remove_file(&db_path);

        let yaml_path = dir.join("test-flow.yaml");
        std::fs::write(&yaml_path, TEST_FLOW_YAML).unwrap();

        // Register the flow and persist, as a first process would.
        let mut db = Database::new();
        let dirty = execute_command(&mut db, Commands::Flow {
            command: FlowCommands::Register { id: "test-flow".to_string(), file: yaml_path },
        });
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A second invocation loads that DB from disk and starts the flow.
        let mut db = Database::load(&db_path).unwrap();
        assert!(db.flow_get("test-flow").is_some());
        let dirty = execute_command(&mut db, Commands::Flow {
            command: FlowCommands::Start { id: "test-flow".to_string() },
        });
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A third invocation advances the execution to completion.
        let mut db = Database::load(&db_path).unwrap();
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        let dirty = execute_command(&mut db, Commands::Flow {
            command: FlowCommands::Advance {
                id: exec_id.clone(),
                response: r#"{"novel": true}"#.to_string(),
            },
        });
        assert!(dirty);
        assert_eq!(db.flow_executions[&exec_id].state.current_step, "deep-research");

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn skill_register_reports_missing_file() {
        let mut db = Database::new();
        let dirty = execute_command(&mut db, Commands::Skill {
            command: SkillCommands::Register {
                id: "missing".to_string(),
                name: "Missing".to_string(),
                description: "no such file".to_string(),
                file: PathBuf::from("/nonexistent/skill.md"),
                tags: Vec::new(),
            },
        });
        assert!(!dirty);
        assert!(db.skill_get("missing").is_none());
    }
}
