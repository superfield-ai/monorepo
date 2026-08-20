use clap::{Parser, Subcommand};
use forge_core::{Database, FlowBranch, FlowExpect, FlowStep, RegisteredFlow};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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
        /// The forge binary to supervise
        #[arg(long, default_value = "forgectl")]
        vendor: String,
        /// Stop after N forge ticks instead of running until interrupted
        #[arg(long, default_value = "0")]
        max_ticks: u32,
        /// Print the command that would be supervised, then exit
        #[arg(long)]
        dry_run: bool,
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

fn execute_command(db: &mut Database, db_path: &Path, command: Commands) -> bool {
    match command {
        Commands::Skill { command } => execute_skill(db, command),
        Commands::Flow { command } => execute_flow(db, command),
        Commands::Supervisor { command } => execute_supervisor(db_path, command),
        Commands::Run { max_restarts, initial_backoff, tick_timeout, vendor, max_ticks, dry_run } => {
            let config = forge_supervisor::SupervisorConfig {
                max_restarts,
                initial_backoff_secs: initial_backoff,
                tick_timeout_secs: tick_timeout,
                vendor_binary: vendor,
                vendor_args: vec![
                    "auto-loop".to_string(),
                    "--max".to_string(),
                    max_ticks.to_string(),
                ],
                ..Default::default()
            };
            run_supervised(config, db_path, dry_run);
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

// --- Supervisor process tracking ---
//
// The supervisor runs in the foreground, so `status` and `stop` in another
// terminal need somewhere to look. We record the supervisor's own PID and its
// current vendor child's PID beside the DB file. The child PID is rewritten on
// every restart, so `stop` can take down both rather than orphaning the forge.

/// Path of the PID file for a given DB, e.g. `.forgectl.db.supervisor.pid`.
fn pid_file_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".supervisor.pid");
    PathBuf::from(name)
}

/// PIDs recorded for a running supervisor.
struct SupervisorPids {
    supervisor: u32,
    vendor: Option<u32>,
}

fn write_pid_file(path: &Path, pids: &SupervisorPids) {
    let contents = match pids.vendor {
        Some(vendor) => format!("{}\n{}\n", pids.supervisor, vendor),
        None => format!("{}\n", pids.supervisor),
    };
    if let Err(e) = std::fs::write(path, contents) {
        eprintln!("Warning: could not write {}: {}", path.display(), e);
    }
}

fn read_pid_file(path: &Path) -> Option<SupervisorPids> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut lines = contents.lines();
    let supervisor = lines.next()?.trim().parse().ok()?;
    let vendor = lines.next().and_then(|l| l.trim().parse().ok());
    Some(SupervisorPids { supervisor, vendor })
}

/// Whether a PID is alive, via `kill -0` (no signal sent).
///
/// Shelling out avoids a `libc` dependency, consistent with how `forge-git` and
/// `forge-ci` already invoke external tools.
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Send SIGTERM to a PID. Returns whether the signal was delivered.
fn terminate(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Supervise the forge auto-loop, pointing it at the same DB file workctl uses.
fn run_supervised(mut config: forge_supervisor::SupervisorConfig, db_path: &Path, dry_run: bool) {
    config.vendor_args.push("--db".to_string());
    config.vendor_args.push(db_path.display().to_string());

    let command_line = format!("{} {}", config.vendor_binary, config.vendor_args.join(" "));
    println!("=== workctl supervised run ===");
    println!("Command:        {}", command_line);
    println!("Max restarts:   {}", config.max_restarts);
    println!("Initial backoff: {}s (cap {}s)", config.initial_backoff_secs, config.max_backoff_secs);
    if config.tick_timeout_secs == 0 {
        println!("Tick timeout:   disabled");
    } else {
        println!("Tick timeout:   {}s", config.tick_timeout_secs);
    }
    println!();

    if dry_run {
        println!("(dry run — not spawning)");
        return;
    }

    let pid_path = pid_file_path(db_path);
    let own_pid = std::process::id();
    write_pid_file(&pid_path, &SupervisorPids { supervisor: own_pid, vendor: None });

    let mut supervisor = forge_supervisor::Supervisor::new(config);
    let result = supervisor.run(|event| match event {
        forge_supervisor::SupervisorEvent::Started { attempt, pid } => {
            write_pid_file(&pid_path, &SupervisorPids { supervisor: own_pid, vendor: Some(pid) });
            if attempt == 0 {
                println!("[supervisor] starting forge (pid {})", pid);
            } else {
                println!("[supervisor] starting forge (restart {}, pid {})", attempt, pid);
            }
        }
        forge_supervisor::SupervisorEvent::Exited { outcome, ran_for } => {
            let secs = ran_for.as_secs_f64();
            match outcome {
                forge_supervisor::RunOutcome::Success =>
                    println!("[supervisor] forge exited cleanly after {:.1}s", secs),
                forge_supervisor::RunOutcome::Failed { code } => {
                    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string());
                    println!("[supervisor] forge exited with {} after {:.1}s", code, secs);
                }
                forge_supervisor::RunOutcome::TimedOut =>
                    println!("[supervisor] forge exceeded tick timeout after {:.1}s — killed", secs),
            }
        }
        forge_supervisor::SupervisorEvent::Restarting { attempt, backoff } => {
            println!("[supervisor] restart {} in {}s", attempt, backoff.as_secs());
        }
        forge_supervisor::SupervisorEvent::GaveUp { restarts } => {
            println!("[supervisor] giving up after {} restarts", restarts);
        }
    });

    let _ = std::fs::remove_file(&pid_path);

    match result {
        Ok(forge_supervisor::SupervisorOutcome::Completed) =>
            println!("\nForge run complete."),
        Ok(forge_supervisor::SupervisorOutcome::RestartsExhausted { restarts }) =>
            println!("\nForge failed {} times in a row; supervisor stopped.", restarts + 1),
        Err(e) => println!("\nSupervisor error: {}", e),
    }
}

fn execute_supervisor(db_path: &Path, command: SupervisorCommands) -> bool {
    let pid_path = pid_file_path(db_path);
    let pids = read_pid_file(&pid_path);

    match command {
        SupervisorCommands::Status => {
            match pids {
                None => println!("No supervisor running (no {}).", pid_path.display()),
                Some(pids) if !process_alive(pids.supervisor) => {
                    println!("No supervisor running.");
                    println!("Stale PID file at {} (pid {} is gone) — removing.",
                        pid_path.display(), pids.supervisor);
                    let _ = std::fs::remove_file(&pid_path);
                }
                Some(pids) => {
                    println!("Supervisor running (pid {}).", pids.supervisor);
                    match pids.vendor {
                        Some(vendor) if process_alive(vendor) =>
                            println!("Forge running (pid {}).", vendor),
                        Some(vendor) =>
                            println!("Forge not running (pid {} exited; supervisor may be backing off).", vendor),
                        None => println!("Forge not started yet."),
                    }
                }
            }
            false
        }

        SupervisorCommands::Stop => {
            let Some(pids) = pids else {
                println!("No supervisor running (no {}).", pid_path.display());
                return false;
            };
            if !process_alive(pids.supervisor) {
                println!("No supervisor running; removing stale PID file.");
                let _ = std::fs::remove_file(&pid_path);
                return false;
            }
            // Stop the forge first so killing the supervisor cannot orphan it.
            if let Some(vendor) = pids.vendor {
                if process_alive(vendor) && terminate(vendor) {
                    println!("Sent SIGTERM to forge (pid {}).", vendor);
                }
            }
            if terminate(pids.supervisor) {
                println!("Sent SIGTERM to supervisor (pid {}).", pids.supervisor);
            } else {
                println!("Failed to signal supervisor (pid {}).", pids.supervisor);
            }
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

    let dirty = execute_command(&mut db, &cli.db, cli.command);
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
        let dirty = execute_command(&mut db, &db_path, Commands::Flow {
            command: FlowCommands::Register { id: "test-flow".to_string(), file: yaml_path },
        });
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A second invocation loads that DB from disk and starts the flow.
        let mut db = Database::load(&db_path).unwrap();
        assert!(db.flow_get("test-flow").is_some());
        let dirty = execute_command(&mut db, &db_path, Commands::Flow {
            command: FlowCommands::Start { id: "test-flow".to_string() },
        });
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A third invocation advances the execution to completion.
        let mut db = Database::load(&db_path).unwrap();
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        let dirty = execute_command(&mut db, &db_path, Commands::Flow {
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
        let dirty = execute_command(&mut db, Path::new("unused.db"), Commands::Skill {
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

    // --- Supervisor process tracking ---

    #[test]
    fn pid_file_sits_beside_the_db() {
        let path = pid_file_path(Path::new("/tmp/foo/.forgectl.db"));
        assert_eq!(path, PathBuf::from("/tmp/foo/.forgectl.db.supervisor.pid"));
    }

    #[test]
    fn pid_file_roundtrips_with_and_without_a_vendor() {
        let dir = std::env::temp_dir().join("workctl-pidfile-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.pid");

        write_pid_file(&path, &SupervisorPids { supervisor: 111, vendor: None });
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(read.vendor, None);

        write_pid_file(&path, &SupervisorPids { supervisor: 111, vendor: Some(222) });
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(read.vendor, Some(222));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_pid_file_rejects_missing_and_malformed() {
        let dir = std::env::temp_dir().join("workctl-pidfile-bad-test");
        std::fs::create_dir_all(&dir).unwrap();

        assert!(read_pid_file(&dir.join("absent.pid")).is_none());

        let garbage = dir.join("garbage.pid");
        std::fs::write(&garbage, "not-a-pid\n").unwrap();
        assert!(read_pid_file(&garbage).is_none());

        // A valid supervisor PID with an unparseable vendor line still reads,
        // with the vendor treated as absent.
        let partial = dir.join("partial.pid");
        std::fs::write(&partial, "42\nnonsense\n").unwrap();
        let read = read_pid_file(&partial).unwrap();
        assert_eq!(read.supervisor, 42);
        assert_eq!(read.vendor, None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn process_alive_tracks_a_real_process() {
        // This test process is certainly alive.
        assert!(process_alive(std::process::id()));

        // A short-lived child is not, once reaped.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_alive(pid));
    }

    #[test]
    fn status_removes_a_stale_pid_file() {
        let dir = std::env::temp_dir().join("workctl-stale-pid-test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("stale.db");
        let pid_path = pid_file_path(&db_path);

        // Record a PID that has certainly exited.
        let mut child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        write_pid_file(&pid_path, &SupervisorPids { supervisor: dead_pid, vendor: None });
        assert!(pid_path.exists());

        execute_supervisor(&db_path, SupervisorCommands::Status);
        assert!(!pid_path.exists(), "stale PID file should be cleaned up");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stop_reports_when_nothing_is_running() {
        let dir = std::env::temp_dir().join("workctl-stop-nothing-test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("none.db");
        // No PID file at all — must not panic, and must not create one.
        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop);
        assert!(!dirty);
        assert!(!pid_file_path(&db_path).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
