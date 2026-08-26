use clap::{Parser, Subcommand};
use forge_core::exit::CommandOutcome;
use forge_core::{
    Budget, Database, Feature, FeatureStatus, FeedbackOutcome, FlowStep, PromptDelivery,
    SpinCheckConfig, StartOptions, VendorOutput, VersionOrigin, VersionStatus,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod flow_engine;
use flow_engine::RunConfig;

// --- CLI ---

#[derive(Parser)]
#[command(name = "workctl")]
#[command(about = "Harness for driving inference agents against a forge plan")]
#[command(version = forge_core::version_static(env!("CARGO_PKG_VERSION")))]
struct Cli {
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

/// Resolve the configuration layers for this invocation, and with them the
/// plan store: `--db` is the flag layer of the `plan_path` key, `$FORGECTL_DB`
/// its environment layer, and `.forgectl.yaml` can name the store outright.
///
/// `--db` still names the store, and still names the same store `forgectl` uses;
/// the store is now a directory — the plan checkout, a sibling of the code
/// repo's root named `<stem>.plan`. An explicit `--db` always wins.
///
/// The resolution itself lives in `forge_core::config`, the one both binaries
/// share, so `workctl` and `forgectl` cannot disagree about which ledger they are
/// editing — they hand each other this path across six subprocess boundaries,
/// so a second opinion here would be a second, silent plan. That shared
/// function moved down a level when `plan_path` became a configuration key: a
/// `workctl` still calling `plan::resolve_plan_path` derived the sibling store
/// while `forgectl`, in the same directory, used the one the project file names.
/// Underneath, when no layer names a store, it is still the same
/// git-common-dir walk: `workctl` run inside one of `forgectl ensure-worktree`'s
/// linked worktrees resolves the main checkout's store rather than an empty
/// database its next save would fork.
///
/// Resolved once here and handed to `Database::load_with_config`, rather than
/// letting `Database::load` resolve a second time from the process: the second
/// resolution has no flags to work from, so a `workctl --db /srv/x.plan` run
/// from outside any working tree would find the store and then answer the
/// *built-in* trunk for the project that store belongs to.
///
/// A configuration this binary cannot read exits 2, as it does in `forgectl`: the
/// same bad input, the same code, and before the store has been touched.
fn resolve_config(explicit: Option<PathBuf>) -> forge_core::config::Config {
    let flags = forge_core::config::Overrides {
        trunk: None,
        plan_path: explicit,
    };
    match forge_core::config::resolve_from_process(&flags) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Register and drive YAML-defined agent flows
    ///
    /// There is no separate "skill" concept — a skill is just a flow,
    /// referenced by convention via `@skill:<id>` from another flow's step.
    Flow {
        #[command(subcommand)]
        command: FlowCommands,
    },
    /// Register and invoke headless agent CLIs
    Vendor {
        #[command(subcommand)]
        command: VendorCommands,
    },
    /// Configure how agents are confined while they work
    Sandbox {
        #[command(subcommand)]
        command: SandboxCommands,
    },
    /// Inspect and control the supervised auto-loop
    Supervisor {
        #[command(subcommand)]
        command: SupervisorCommands,
    },
    /// Ask the forge what to work on, then drive an agent through a flow on it
    Work {
        #[arg(long)]
        vendor: String,
        /// Flow to run against the selected feature
        #[arg(long)]
        flow: String,
        /// Work this feature instead of asking the forge to select one
        #[arg(long)]
        feature: Option<String>,
        /// After the agent finishes, have the forge observe git/CI reality
        #[arg(long)]
        sync: bool,
        /// Forge binary used for --sync and --worktree
        #[arg(long, default_value = "forgectl")]
        forge: String,
        /// Run the agent in the current directory instead of the feature's worktree.
        /// The forge looks for the feature's branch, so work done elsewhere is
        /// invisible to it — only use this if that branch is already checked out.
        #[arg(long)]
        no_worktree: bool,
        /// Run the agent with no confinement. It may write anywhere you can.
        #[arg(long)]
        no_sandbox: bool,
        #[arg(long, default_value = "25")]
        max_steps: u32,
        #[arg(long, default_value = "300")]
        timeout: u64,
        #[arg(long)]
        verbose: bool,
        /// Show the selection and the resolved prompt without running the agent
        #[arg(long)]
        dry_run: bool,
    },
    /// Work the plan autonomously: select, run an agent, sync, repeat
    Loop {
        #[arg(long)]
        vendor: String,
        #[arg(long)]
        flow: String,
        #[arg(long, default_value = "forgectl")]
        forge: String,
        /// Merge features once the forge certifies every gate has passed.
        /// Off by default because merging rewrites main.
        #[arg(long)]
        merge: bool,
        /// Stop after N iterations (0 runs until the forge is idle)
        #[arg(long, default_value = "10")]
        max_iterations: u32,
        /// Run agents in the current directory instead of per-feature worktrees
        #[arg(long)]
        no_worktree: bool,
        /// Run agents with no confinement. They may write anywhere you can.
        #[arg(long)]
        no_sandbox: bool,
        /// Give up on a feature after this many iterations with no observable progress
        #[arg(long, default_value = "2")]
        max_stalls: u32,
        /// Work this many features concurrently, from the forge's speculative
        /// batch. An upper bound, not a promise: forgectl fills a speculative
        /// slot only from a feature whose expected_touchpoints miss the rest of
        /// the wave, and refuses one that declares nothing, so a round can come
        /// back narrower than asked. `forgectl select-batch` prints the SKIP reason
        /// for each; this loop does not.
        #[arg(long, default_value = "1")]
        parallel: usize,
        #[arg(long, default_value = "25")]
        max_steps: u32,
        #[arg(long, default_value = "300")]
        timeout: u64,
        #[arg(long)]
        verbose: bool,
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
enum FlowCommands {
    /// Register a flow from a YAML definition
    Register {
        id: String,
        #[arg(long)]
        file: PathBuf,
    },
    List,
    Show {
        id: String,
    },
    /// Print the current prompt for an execution, with @skill: references
    /// resolved if --vendor is given (resolving means running the referenced
    /// flow, so it's skipped, not just left unresolved, without a vendor)
    Prompt {
        id: String,
        #[arg(long)]
        vendor: Option<String>,
    },
    /// Begin a new execution of a registered flow
    Start {
        id: String,
        #[arg(long)]
        vendor: Option<String>,
        #[command(flatten)]
        start: StartArgs,
    },
    /// Feed an agent response to an execution and advance
    Advance {
        id: String,
        #[arg(long)]
        response: String,
        #[arg(long)]
        vendor: Option<String>,
    },
    /// Run a flow end to end, sending each prompt to a vendor automatically
    Auto {
        /// Flow to start, or an existing execution id to resume
        id: String,
        #[arg(long)]
        vendor: String,
        /// Stop after this many steps, as a runaway guard
        #[arg(long, default_value = "25")]
        max_steps: u32,
        /// Seconds before a vendor invocation is killed (0 waits forever)
        #[arg(long, default_value = "300")]
        timeout: u64,
        /// Print each prompt and reply in full
        #[arg(long)]
        verbose: bool,
        #[command(flatten)]
        start: StartArgs,
    },
    /// Record a human verdict on whether a flow execution succeeded
    Feedback {
        /// Execution id
        id: String,
        #[arg(long)]
        outcome: OutcomeArg,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long)]
        by: Option<String>,
    },
    /// List a flow's versions (status, origin, note)
    Versions {
        id: String,
    },
    /// Promote a pending draft version to live
    Approve {
        id: String,
        #[arg(long)]
        version: u32,
    },
    /// Reactivate a previously-live version
    Rollback {
        id: String,
        #[arg(long)]
        version: u32,
    },
}

/// Governance and rewrite-target settings shared by `flow start` and
/// `flow auto`, which both may begin a new execution.
#[derive(clap::Args)]
struct StartArgs {
    /// Refuse once this many tokens have been spent (shared across everything
    /// this execution nest-runs via @skill:)
    #[arg(long)]
    budget_tokens: Option<u64>,
    /// Refuse once this many dollars have been spent
    #[arg(long)]
    budget_usd: Option<f64>,
    /// Vendor consulted periodically to judge whether the run is still making
    /// progress. A soft, model-judged signal — not a structural cycle check.
    #[arg(long)]
    spin_check_vendor: Option<String>,
    #[arg(long, default_value = "5")]
    spin_check_every: u32,
    /// Target flow this execution's output should be applied to as a new
    /// version once it completes — this is what turns "run a flow" into
    /// "run a flow as a rewrite of another flow"
    #[arg(long)]
    apply_to: Option<String>,
    #[arg(long, default_value = "revised_yaml")]
    apply_var: String,
    /// Land the applied version as Pending instead of auto-applying it Live
    #[arg(long)]
    draft: bool,
}

impl StartArgs {
    /// The same defaults `flag`-parsed args get when no `--budget-*`/
    /// `--spin-check-*`/`--apply-to` flag is passed. Useful for constructing
    /// this struct outside clap parsing (tests, other call sites).
    #[cfg(test)]
    fn none() -> Self {
        Self {
            budget_tokens: None,
            budget_usd: None,
            spin_check_vendor: None,
            spin_check_every: 5,
            apply_to: None,
            apply_var: "revised_yaml".to_string(),
            draft: false,
        }
    }

    fn into_options(self) -> StartOptions {
        let budget = if self.budget_tokens.is_some() || self.budget_usd.is_some() {
            Some(Budget {
                max_tokens: self.budget_tokens,
                max_usd: self.budget_usd,
            })
        } else {
            None
        };
        let spin_check = self.spin_check_vendor.map(|vendor_id| SpinCheckConfig {
            vendor_id,
            every_n_steps: self.spin_check_every,
        });
        StartOptions {
            budget,
            spin_check,
            apply_to: self.apply_to,
            apply_var: Some(self.apply_var),
            apply_draft: self.draft,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum OutcomeArg {
    Ok,
    Bad,
}

impl From<OutcomeArg> for FeedbackOutcome {
    fn from(o: OutcomeArg) -> Self {
        match o {
            OutcomeArg::Ok => FeedbackOutcome::Success,
            OutcomeArg::Bad => FeedbackOutcome::Failure,
        }
    }
}

#[derive(Subcommand)]
enum VendorCommands {
    /// Register a headless agent CLI
    Register {
        id: String,
        #[arg(long)]
        binary: String,
        /// Argument list; use {prompt} where the prompt should go.
        /// Hyphen-led values are expected here, so pass as --args=--bare,-p,{prompt}
        #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
        args: Vec<String>,
        /// How the vendor receives the prompt
        #[arg(long, default_value = "arg")]
        prompt_via: PromptVia,
        /// How to read the reply from stdout
        #[arg(long, default_value = "text")]
        output: OutputMode,
        /// Top-level JSON field holding the reply (with --output json)
        #[arg(long, default_value = "result")]
        json_field: String,
        /// Top-level JSON boolean meaning the run failed (with --output json)
        #[arg(long)]
        error_field: Option<String>,
        /// Top-level JSON field reporting tokens spent (with --output json) —
        /// feeds a flow's --budget-tokens
        #[arg(long)]
        usage_tokens_field: Option<String>,
        /// Top-level JSON field reporting cost in USD (with --output json) —
        /// feeds a flow's --budget-usd
        #[arg(long)]
        usage_cost_field: Option<String>,
    },
    /// Register a vendor from a built-in preset
    Preset {
        /// Preset to install; omit to list what's available
        id: Option<String>,
        /// Register under a different id than the preset's
        #[arg(long)]
        as_id: Option<String>,
    },
    List,
    Show {
        id: String,
    },
    Delete {
        id: String,
    },
    /// Send a one-off prompt to a vendor — useful for checking a registration
    Invoke {
        id: String,
        #[arg(long)]
        prompt: String,
        /// Seconds before the vendor is killed (0 waits forever)
        #[arg(long, default_value = "300")]
        timeout: u64,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PromptVia {
    Arg,
    Stdin,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OutputMode {
    Text,
    Json,
}

#[derive(Subcommand)]
enum SandboxCommands {
    /// Set the container image agents run in
    Set {
        /// Image containing the agent CLI
        #[arg(long)]
        image: String,
        /// Extra `docker run` flag, repeatable (e.g. --arg=--shm-size=1g).
        /// A flag named here replaces the default this command would set
        #[arg(long = "arg", allow_hyphen_values = true)]
        docker_args: Vec<String>,
        /// Environment variable NAME to forward from the host, repeatable.
        /// Names only — the value is read from your environment at run time and
        /// never stored (e.g. --env ANTHROPIC_API_KEY)
        #[arg(long = "env")]
        env: Vec<String>,
        /// Docker network mode. Defaults to `none`: an agent holding forwarded
        /// credentials gets egress only when asked for it (e.g. --network bridge)
        #[arg(long)]
        network: Option<String>,
        /// `docker run --cpus` value, or `unlimited`
        #[arg(long)]
        cpus: Option<String>,
        /// `docker run --memory` value, or `unlimited`
        #[arg(long)]
        memory: Option<String>,
        /// `docker run --pids-limit` value, or `unlimited`
        #[arg(long)]
        pids: Option<String>,
    },
    /// Show the policy, and the command it expands to for a directory
    Show {
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Remove the policy. Agents then refuse to run without --no-sandbox
    Clear,
}

#[derive(Subcommand)]
enum SupervisorCommands {
    Status,
    Stop,
}

// --- Command execution ---

fn execute_command(db: &mut Database, db_path: &Path, command: Commands) -> CommandOutcome {
    match command {
        Commands::Flow { command } => execute_flow(db, db_path, command),
        Commands::Vendor { command } => execute_vendor(db, command),
        Commands::Supervisor { command } => execute_supervisor(db_path, command),
        Commands::Sandbox { command } => execute_sandbox(db, command),
        Commands::Work {
            vendor,
            flow,
            feature,
            sync,
            forge,
            no_worktree,
            no_sandbox,
            max_steps,
            timeout,
            verbose,
            dry_run,
        } => run_work(
            db,
            db_path,
            WorkArgs {
                vendor,
                flow,
                feature,
                sync,
                forge,
                worktree: !no_worktree,
                allow_unsandboxed: no_sandbox,
                max_steps,
                timeout,
                verbose,
                dry_run,
            },
            &caller_identity(),
        ),
        Commands::Loop {
            vendor,
            flow,
            forge,
            merge,
            max_iterations,
            no_worktree,
            no_sandbox,
            max_stalls,
            parallel,
            max_steps,
            timeout,
            verbose,
        } => run_loop(
            db,
            db_path,
            LoopArgs {
                vendor,
                flow,
                forge,
                merge,
                max_iterations,
                worktree: !no_worktree,
                allow_unsandboxed: no_sandbox,
                max_stalls,
                parallel: parallel.max(1),
                max_steps,
                timeout,
                verbose,
            },
            &caller_identity(),
        ),
        Commands::Run {
            max_restarts,
            initial_backoff,
            tick_timeout,
            vendor,
            max_ticks,
            dry_run,
        } => {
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
            run_supervised(config, db_path, dry_run)
        }
    }
}

fn execute_vendor(db: &mut Database, command: VendorCommands) -> CommandOutcome {
    match command {
        VendorCommands::Register {
            id,
            binary,
            args,
            prompt_via,
            output,
            json_field,
            error_field,
            usage_tokens_field,
            usage_cost_field,
        } => {
            let delivery = match prompt_via {
                PromptVia::Arg => PromptDelivery::Arg,
                PromptVia::Stdin => PromptDelivery::Stdin,
            };
            let out = match output {
                OutputMode::Text => VendorOutput::Text,
                OutputMode::Json => VendorOutput::JsonField(json_field),
            };
            match db.vendor_register(&id, &binary, args, delivery, out, error_field) {
                Ok(msg) => {
                    println!("{}", msg);
                    if usage_tokens_field.is_some() || usage_cost_field.is_some() {
                        // Registration always succeeds for an id vendor_register just
                        // accepted, so this can't fail on "vendor not found".
                        db.vendor_set_usage_fields(&id, usage_tokens_field, usage_cost_field)
                            .unwrap();
                    }
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        VendorCommands::Preset { id, as_id } => {
            let Some(id) = id else {
                println!("Available presets:\n");
                for p in forge_agent::presets::PRESETS {
                    println!(
                        "  {:<10} [{}] {} {}",
                        p.id,
                        p.confidence.label(),
                        p.binary,
                        p.args.join(" ")
                    );
                    println!("             {}\n", p.note);
                }
                println!("Install one with: workctl vendor preset <id>");
                return CommandOutcome::ok();
            };
            let Some(preset) = forge_agent::presets::find(&id) else {
                println!(
                    "Unknown preset: {}. Run `workctl vendor preset` to list them.",
                    id
                );
                return CommandOutcome::refused();
            };
            let target = as_id.unwrap_or_else(|| preset.id.to_string());
            match db.vendor_register(
                &target,
                preset.binary,
                preset.args(),
                preset.prompt_delivery,
                preset.output(),
                preset.error_field(),
            ) {
                Ok(msg) => {
                    println!("{}", msg);
                    if preset.usage_cost_field().is_some() {
                        // Same as above: registration for `target` just
                        // succeeded, so this can't fail on "vendor not found".
                        db.vendor_set_usage_fields(&target, None, preset.usage_cost_field())
                            .unwrap();
                    }
                    println!("  {} {}", preset.binary, preset.args.join(" "));
                    println!("  {}", preset.note);
                    if preset.confidence != forge_agent::presets::Confidence::Verified {
                        println!(
                            "\n  NOTE: this preset is {}. Check the flags against your",
                            preset.confidence.label()
                        );
                        println!("  installed CLI, then re-register if they differ:");
                        println!("    workctl vendor delete {} && workctl vendor register {} --binary ...", target, target);
                    }
                    println!(
                        "\n  Verify with: workctl vendor invoke {} --prompt 'say hello'",
                        target
                    );
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        VendorCommands::List => {
            if db.vendors.is_empty() {
                println!("No vendors registered. Try: workctl vendor preset");
            } else {
                for v in db.vendor_list() {
                    println!("{}: {} {}", v.id, v.binary, v.args.join(" "));
                }
            }
            CommandOutcome::ok()
        }

        VendorCommands::Show { id } => {
            match db.vendor_get(&id) {
                Some(v) => {
                    println!("Vendor: {}", v.id);
                    println!("Binary: {}", v.binary);
                    println!("Args:   {}", v.args.join(" "));
                    println!(
                        "Prompt: {}",
                        match v.prompt_delivery {
                            PromptDelivery::Arg => "substituted into args at {prompt}",
                            PromptDelivery::Stdin => "written to stdin",
                        }
                    );
                    println!(
                        "Output: {}",
                        match &v.output {
                            VendorOutput::Text => "plain text on stdout".to_string(),
                            VendorOutput::JsonField(f) => format!("JSON field {:?} on stdout", f),
                        }
                    );
                }
                None => {
                    println!("Vendor not found: {}", id);
                    return CommandOutcome::refused();
                }
            }
            CommandOutcome::ok()
        }

        VendorCommands::Delete { id } => match db.vendor_delete(&id) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        VendorCommands::Invoke {
            id,
            prompt,
            timeout,
        } => {
            let Some(vendor) = db.vendor_get(&id) else {
                println!("Vendor not found: {}", id);
                return CommandOutcome::refused();
            };
            let redact_names = db.sandbox.env.clone();
            println!("Invoking {} ...", vendor.binary);
            match forge_agent::invoke(
                vendor,
                &prompt,
                &forge_agent::InvokeOptions::with_timeout(Duration::from_secs(timeout)),
            ) {
                Ok(run) if run.timed_out => {
                    println!("Timed out after {}s — vendor killed.", timeout);
                }
                Ok(run) => {
                    println!("--- reply ({:.1}s) ---", run.duration.as_secs_f64());
                    println!("{}", redact_secrets(&run.reply, &redact_names));
                    if !run.stderr.trim().is_empty() {
                        println!("--- stderr ---\n{}", run.stderr.trim());
                    }
                }
                Err(e) => println!("Error: {}", e),
            }
            CommandOutcome::failed()
        }
    }
}

/// A prompt preview's `@skill:<id>` references are only resolved when a
/// vendor is given — resolving means actually *running* the referenced flow
/// now (not a static text splice), so without a vendor the tokens are shown
/// unresolved rather than silently spending nothing and lying about it.
fn preview_config(vendor: &str) -> RunConfig {
    RunConfig {
        vendor_id: vendor.to_string(),
        sandbox: None,
        timeout: 300,
        verbose: false,
        max_steps: 25,
        cwd: None,
        target: None,
    }
}

fn resolve_for_display(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    prompt: String,
    vendor: Option<&str>,
) -> String {
    match vendor {
        Some(v) => match flow_engine::resolve_flow_references(
            db,
            db_path,
            &prompt,
            exec_id,
            &preview_config(v),
        ) {
            Ok(resolved) => resolved,
            Err(e) => {
                println!("(could not resolve @skill: references: {})", e);
                prompt
            }
        },
        None => {
            if db.referenced_flow_ids(&prompt).is_empty() {
                prompt
            } else {
                println!("(unresolved @skill: references below — pass --vendor to run them)");
                prompt
            }
        }
    }
}

/// Bind `{{target.*}}` placeholders for a rewrite run, mirroring how
/// `PromptContext::new` binds `{{feature.*}}` for `workctl work`.
fn build_target_context(db: &Database, target_id: &str) -> flow_engine::TargetContext {
    let raw_yaml = db
        .flow_get(target_id)
        .map(|f| f.raw_yaml.clone())
        .unwrap_or_default();
    let feedback = db.flow_feedback_for(target_id);
    let feedback_text = if feedback.is_empty() {
        "(none)".to_string()
    } else {
        feedback
            .iter()
            .map(|(exec_id, exec)| {
                let fb = exec
                    .feedback
                    .as_ref()
                    .expect("flow_feedback_for only returns executions with feedback");
                format!(
                    "- execution {} — outcome: {} — {}{}",
                    exec_id,
                    fb.outcome,
                    fb.note,
                    fb.recorded_by
                        .as_deref()
                        .map(|by| format!(" (by {})", by))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    flow_engine::TargetContext {
        id: target_id.to_string(),
        raw_yaml,
        feedback: feedback_text,
    }
}

/// If this execution names a target flow to apply its output to (see
/// `StartArgs::apply_to`) and has finished cleanly, validate the designated
/// output variable as flow YAML and write it back as a new version —
/// `Live` by default, `Pending` if the execution was started with `--draft`.
/// A parse failure aborts with nothing written, same contract `flow register`
/// already has. Never applies a halted (budget-exhausted/judged-stalled)
/// execution's output — that's half-finished, not a real answer.
fn apply_rewrite_if_configured(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    origin: VersionOrigin,
) -> CommandOutcome {
    let Some(exec) = db.flow_executions.get(exec_id) else {
        return CommandOutcome::ok();
    };
    let Some(target) = exec.apply_to.clone() else {
        return CommandOutcome::ok();
    };
    if !exec.state.done {
        return CommandOutcome::ok();
    }
    if let Some(reason) = &exec.halted {
        // Exit 0: the halt is the run's own verdict and the caller hears about
        // it from the engine. Not applying a half-finished answer is this
        // function working, not failing.
        println!(
            "Execution {} halted ({:?}); not applying to {} — nothing written.",
            exec_id, reason, target
        );
        return CommandOutcome::ok();
    }
    let var_name = exec
        .apply_var
        .clone()
        .unwrap_or_else(|| "revised_yaml".to_string());
    let draft = exec.apply_draft;
    let Some(raw) = exec.state.variables.get(&var_name).cloned() else {
        // Non-zero: `--apply-to` names a write the caller asked for, and it
        // did not happen. The run itself finished, which is why this is the
        // command failing rather than the flow refusing.
        eprintln!(
            "Execution {} finished but variable '{}' was never set; not applying to {}.",
            exec_id, var_name, target
        );
        return CommandOutcome::failed();
    };
    match forge_flow::parse_flow_yaml(&raw) {
        Ok(parsed) => {
            let steps: Vec<FlowStep> = parsed.steps.into_iter().map(FlowStep::from).collect();
            let status = if draft {
                VersionStatus::Pending
            } else {
                VersionStatus::Live
            };
            match db.flow_apply_version(
                &target,
                &parsed.name,
                &raw,
                steps,
                forge_core::NewVersionMeta {
                    status,
                    origin,
                    note: None,
                },
            ) {
                Ok(v) => {
                    if draft {
                        println!(
                            "Applied to flow {} as version {} (pending — approve with:",
                            target, v
                        );
                        println!("  workctl flow approve {} --version {}", target, v);
                    } else {
                        println!("Applied to flow {} as version {} (live).", target, v);
                    }
                    // The new version exists only in memory until this lands,
                    // and the lines just printed say otherwise. Handed back as
                    // dirty rather than reported here and dropped: the caller
                    // saves once more before it exits, and only if *that*
                    // fails is the version really not on disk — claiming it
                    // outright at this point was a line that the retry a
                    // moment later routinely made false.
                    if let Err(e) = db.save(db_path) {
                        eprintln!("Failed to save flow {}: {}", target, e);
                        return CommandOutcome::changed();
                    }
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("Error applying to {}: {}", target, e);
                    CommandOutcome::failed()
                }
            }
        }
        Err(e) => {
            eprintln!(
                "Execution {} output for '{}' is not valid flow YAML, nothing applied: {}",
                exec_id, var_name, e
            );
            CommandOutcome::failed()
        }
    }
}

fn execute_flow(db: &mut Database, db_path: &Path, command: FlowCommands) -> CommandOutcome {
    match command {
        FlowCommands::Register { id, file } => {
            let yaml = match std::fs::read_to_string(&file) {
                Ok(content) => content,
                Err(e) => {
                    println!("Error reading {}: {}", file.display(), e);
                    return CommandOutcome::failed();
                }
            };
            match forge_flow::parse_flow_yaml(&yaml) {
                Ok(flow) => {
                    let steps = flow.steps.into_iter().map(FlowStep::from).collect();
                    db.register_flow(&id, &flow.name, flow.vendor, &yaml, steps);
                    println!("Registered flow: {}", id);
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        FlowCommands::List => {
            if db.flows.is_empty() {
                println!("No flows registered.");
            } else {
                for (id, flow) in &db.flows {
                    println!(
                        "{}: {} ({} steps, v{})",
                        id,
                        flow.name,
                        flow.steps.len(),
                        flow.live_version
                    );
                }
            }
            CommandOutcome::ok()
        }

        FlowCommands::Show { id } => {
            match db.flow_get(&id) {
                Some(flow) => {
                    println!(
                        "Flow: {} ({}) — live v{}",
                        flow.id, flow.name, flow.live_version
                    );
                    if let Some(v) = &flow.vendor {
                        println!("Default vendor (when nest-run): {}", v);
                    }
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
                // Refused, the same as `vendor show`: an id the plan does not
                // contain is the one case where an inspection did not answer,
                // because there was nothing to look at.
                None => {
                    println!("Flow not found: {}", id);
                    return CommandOutcome::refused();
                }
            }
            CommandOutcome::ok()
        }

        FlowCommands::Prompt { id, vendor } => {
            match db.flow_current_prompt(&id) {
                Ok(p) => {
                    let resolved = resolve_for_display(db, db_path, &id, p, vendor.as_deref());
                    println!("{}", resolved);
                }
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::failed();
                }
            }
            CommandOutcome::ok()
        }

        FlowCommands::Start { id, vendor, start } => {
            match db.flow_start_with_options(&id, start.into_options()) {
                Ok(exec_id) => {
                    let prompt = db.flow_current_prompt(&exec_id).unwrap_or_default();
                    let prompt =
                        resolve_for_display(db, db_path, &exec_id, prompt, vendor.as_deref());
                    let step = db
                        .flow_executions
                        .get(&exec_id)
                        .map(|e| e.state.current_step.as_str())
                        .unwrap_or("unknown");
                    println!("=== Execution: {} ===", exec_id);
                    println!("=== Step: {} ===", step);
                    println!("{}", prompt);
                    println!("\n(Agent: reply with the response to advance)");
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        FlowCommands::Advance {
            id,
            response,
            vendor,
        } => match db.flow_advance(&id, &response) {
            Ok(Some(next)) => {
                let prompt = db.flow_current_prompt(&id).unwrap_or_default();
                let prompt = resolve_for_display(db, db_path, &id, prompt, vendor.as_deref());
                println!("=== Next step: {} ===", next);
                println!("{}", prompt);
                println!("\n(Agent: reply with the response to advance)");
                CommandOutcome::changed()
            }
            Ok(None) => {
                println!("Flow complete. Variables:");
                let empty = HashMap::new();
                let vars = db
                    .flow_executions
                    .get(&id)
                    .map(|e| &e.state.variables)
                    .unwrap_or(&empty);
                for (k, v) in vars {
                    println!("  {}={}", k, v);
                }
                let applied = apply_rewrite_if_configured(db, db_path, &id, VersionOrigin::Human);
                CommandOutcome::changed().then(applied)
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        FlowCommands::Auto {
            id,
            vendor,
            max_steps,
            timeout,
            verbose,
            start,
        } => run_flow_auto(
            db,
            db_path,
            &id,
            &AutoOptions {
                max_steps,
                timeout,
                verbose,
                start: Some(start.into_options()),
                ..AutoOptions::new(&vendor)
            },
        ),

        FlowCommands::Feedback {
            id,
            outcome,
            note,
            by,
        } => match db.flow_record_feedback(&id, outcome.into(), &note, by.as_deref()) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        FlowCommands::Versions { id } => {
            match db.flow_versions_list(&id) {
                Some(versions) => {
                    for v in versions {
                        println!(
                            "v{} [{:?}] {:?}{}",
                            v.version,
                            v.status,
                            v.origin,
                            v.note
                                .as_deref()
                                .map(|n| format!(" — {}", n))
                                .unwrap_or_default()
                        );
                    }
                }
                None => {
                    println!("Flow not found: {}", id);
                    return CommandOutcome::refused();
                }
            }
            CommandOutcome::ok()
        }

        FlowCommands::Approve { id, version } => match db.flow_promote(&id, version) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },

        FlowCommands::Rollback { id, version } => match db.flow_rollback(&id, version) {
            Ok(msg) => {
                println!("{}", msg);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("Error: {}", e);
                CommandOutcome::refused()
            }
        },
    }
}

/// Drive a flow to completion, sending each prompt to a vendor and feeding the
/// reply straight back in.
///
/// The DB is saved after every step, so an interrupted run leaves a resumable
/// execution rather than losing progress.
/// Settings for one automatic flow run.
struct AutoOptions<'a> {
    vendor_id: &'a str,
    /// Resolved sandbox wrapper, or None when explicitly unconfined.
    sandbox: Option<Vec<String>>,
    max_steps: u32,
    timeout: u64,
    verbose: bool,
    /// Feature whose context is bound into prompts, if any.
    feature: Option<&'a Feature>,
    /// Directory the agent runs in — the feature's worktree, when there is one.
    cwd: Option<PathBuf>,
    /// Governance/rewrite-target settings applied when a *new* execution is
    /// started (ignored when resuming one, since those are already set).
    /// `None` for feature-bound runs (`work`/`loop`) — those flags are only
    /// exposed on the plain `flow start`/`flow auto` CLI paths.
    start: Option<StartOptions>,
}

impl<'a> AutoOptions<'a> {
    fn new(vendor_id: &'a str) -> Self {
        Self {
            vendor_id,
            sandbox: None,
            max_steps: 25,
            timeout: 300,
            verbose: false,
            feature: None,
            cwd: None,
            start: None,
        }
    }
}

fn print_completion(db: &Database, exec_id: &str) {
    let Some(exec) = db.flow_executions.get(exec_id) else {
        return;
    };
    if let Some(reason) = &exec.halted {
        println!("\nExecution {} halted: {:?}", exec_id, reason);
        return;
    }
    if !exec.state.done {
        return;
    }
    // The execution's own recorded transcript, not the caller's --max-steps
    // limit — those are unrelated numbers, and printing the limit as if it
    // were the step count is misleading (a flow that finishes in 1 step
    // would otherwise report "complete after 25 steps").
    println!(
        "\nFlow complete after {} step(s). Variables:",
        exec.state.executed.len()
    );
    if exec.state.variables.is_empty() {
        println!("  (none)");
    }
    for (k, v) in &exec.state.variables {
        println!("  {}={}", k, first_line(v, 200));
    }
}

fn run_flow_auto(
    db: &mut Database,
    db_path: &Path,
    id: &str,
    opts: &AutoOptions,
) -> CommandOutcome {
    let vendor_id = opts.vendor_id;
    if db.vendor_get(vendor_id).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            vendor_id
        );
        return CommandOutcome::refused();
    }

    // `id` is either an existing execution to resume or a flow to start.
    let exec_id = if db.flow_executions.contains_key(id) {
        println!("Resuming execution {}", id);
        id.to_string()
    } else {
        let start_opts = opts.start.clone().unwrap_or_default();
        match db.flow_start_with_options(id, start_opts) {
            Ok(exec_id) => {
                println!("Started execution {}", exec_id);
                exec_id
            }
            Err(e) => {
                println!("Error: {}", e);
                return CommandOutcome::refused();
            }
        }
    };

    if let Some(feature) = opts.feature {
        return run_flow_auto_with_feature(db, db_path, &exec_id, opts, feature);
    }

    let target = db
        .flow_executions
        .get(&exec_id)
        .and_then(|e| e.apply_to.clone())
        .map(|target_id| build_target_context(db, &target_id));
    let cfg = RunConfig {
        vendor_id: vendor_id.to_string(),
        sandbox: opts.sandbox.clone(),
        timeout: opts.timeout,
        verbose: opts.verbose,
        max_steps: opts.max_steps,
        cwd: opts.cwd.clone(),
        target,
    };
    match flow_engine::run_flow_to_completion(db, db_path, &exec_id, &exec_id, &cfg) {
        Ok(()) => {
            print_completion(db, &exec_id);
            let applied = apply_rewrite_if_configured(
                db,
                db_path,
                &exec_id,
                VersionOrigin::Rewrite {
                    vendor_id: vendor_id.to_string(),
                },
            );
            CommandOutcome::changed().then(applied)
        }
        // A reply the step can't use (bad JSON, etc.) is reported but not
        // treated as a run that made it anywhere — matches the pre-refactor
        // contract of `run_flow_auto`, which is what this dispatches to now.
        // What has changed is that it no longer exits 0: the flow did not get
        // where it was sent, and a harness driving `workctl flow auto` had no
        // way to tell that from a completed run.
        Err(flow_engine::RunError::CouldNotAdvance(msg)) => {
            eprintln!("{}", msg);
            CommandOutcome::failed()
        }
        Err(flow_engine::RunError::Other(msg)) => {
            eprintln!("{}", msg);
            CommandOutcome::failed().and_changed()
        }
        // The engine already tried to save and could not, so this must not be
        // reported as dirty: asking for one more save here would print a
        // second failure for the same lost write. The code it carries is the
        // store's own verdict on whether retrying is the fix.
        Err(e @ flow_engine::RunError::NotSaved { .. }) => {
            eprintln!("{}", e);
            CommandOutcome::with_code(e.exit_code())
        }
    }
}

/// The feature-bound path used by `workctl work`/`loop`: binds `{{feature.*}}`
/// placeholders into every prompt (see `interpolate_feature`) on top of the
/// ordinary `@skill:` resolution. Governance flags (budget/spin-check/apply-to)
/// aren't exposed here — those are `flow start`/`flow auto`-only for now.
fn run_flow_auto_with_feature(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    opts: &AutoOptions,
    feature: &Feature,
) -> CommandOutcome {
    let vendor_id = opts.vendor_id;
    let max_steps = opts.max_steps;
    let verbose = opts.verbose;
    let cfg = RunConfig {
        vendor_id: vendor_id.to_string(),
        sandbox: opts.sandbox.clone(),
        timeout: opts.timeout,
        verbose,
        max_steps,
        cwd: opts.cwd.clone(),
        target: None,
    };

    let invoke_opts = forge_agent::InvokeOptions {
        timeout: Duration::from_secs(opts.timeout),
        cwd: opts.cwd.clone(),
        sandbox: opts.sandbox.clone(),
    };
    let redact_names = db.sandbox.env.clone();
    let mut steps = 0;

    loop {
        if db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.done)
            .unwrap_or(true)
        {
            break;
        }
        if steps >= max_steps {
            println!(
                "\nStopped at the --max-steps limit of {}. Resume with:",
                max_steps
            );
            println!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
            break;
        }
        steps += 1;

        let step_name = db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.current_step.clone())
            .unwrap_or_default();

        // Every exit from this loop that is not "the flow finished" carries a
        // failure. This is the path `workctl work` takes, and the non-feature
        // path through `flow_engine` has always reported these same four
        // events as `RunError::Other` — so until now the two implementations
        // of one loop disagreed about whether a vendor that would not even
        // start was a successful run, and the one the harness drives was the
        // one saying yes. `and_changed` because the execution's own record
        // still has to reach the disk: work already done must not be thrown
        // away by the report that the rest of it did not happen.
        let prompt = match db.flow_current_prompt(exec_id) {
            Ok(p) => match flow_engine::resolve_flow_references(db, db_path, &p, exec_id, &cfg) {
                Ok(resolved) => resolved,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    return CommandOutcome::failed().and_changed();
                }
            },
            Err(e) => {
                eprintln!("Error: {}", e);
                return CommandOutcome::failed().and_changed();
            }
        };
        // Bind the forge's decision into the prompt before the agent sees it.
        // The context is rebuilt per step, so a repair step sees the blockers
        // and CI output as they stand now, not as they were when the run began.
        let ctx = PromptContext::new(db, feature);
        let prompt = match interpolate_feature(&prompt, Some(&ctx)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error: {}", e);
                return CommandOutcome::failed().and_changed();
            }
        };

        println!("\n=== step {}: {} ===", steps, step_name);
        if verbose {
            println!("--- prompt ---\n{}\n", prompt);
        }

        // Cloned because `invoke` borrows the vendor while `db` is mutated below.
        let vendor = db
            .vendor_get(vendor_id)
            .expect("vendor presence checked above")
            .clone();
        let run = forge_agent::invoke(&vendor, &prompt, &invoke_opts);
        // Before the reply is even looked at: a vendor that errored or timed
        // out may still have committed, and those objects live only in the
        // container's scratch store until they are fetched out of it.
        let imported = import_after_sandboxed_run(&invoke_opts);
        let run = match run {
            Ok(run) => run,
            Err(e) => {
                eprintln!("Vendor error: {}", e);
                eprintln!(
                    "Execution {} left at step {}; fix the vendor and resume with:",
                    exec_id, step_name
                );
                eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return CommandOutcome::failed().and_changed();
            }
        };
        if run.timed_out {
            eprintln!("Vendor timed out after {}s and was killed.", opts.timeout);
            eprintln!(
                "Resume with: workctl flow auto {} --vendor {}",
                exec_id, vendor_id
            );
            return CommandOutcome::failed().and_changed();
        }
        // As in `flow_engine`: the agent's commits live in a scratch directory
        // the next sandboxed run rebuilds, so an import that refused means the
        // work is not in the worktree and is about to be destroyed.
        if let Err(e) = imported {
            eprintln!("The sandbox's work did not come back: {}", e);
            eprintln!("Nothing after this step would have seen it, so the run stops here.");
            return CommandOutcome::failed().and_changed();
        }

        // Redact before printing or persisting: the execution log keeps replies
        // verbatim, so an echoed credential would be stored in plaintext.
        let reply = redact_secrets(&run.reply, &redact_names);
        if verbose {
            println!(
                "--- reply ({:.1}s) ---\n{}",
                run.duration.as_secs_f64(),
                reply
            );
        } else {
            println!(
                "reply ({:.1}s): {}",
                run.duration.as_secs_f64(),
                first_line(&reply, 100)
            );
        }

        match db.flow_advance(exec_id, &reply) {
            Ok(Some(next)) => println!("-> {}", next),
            Ok(None) => println!("-> done"),
            Err(e) => {
                println!("Could not advance: {}", e);
                println!("The vendor's reply may not match what the step expects (e.g. non-JSON");
                println!("for an `expect: json` step). Inspect it with --verbose.");
                // The spend this step cost is recorded whether or not it
                // advanced, so the save still matters — and if it did not
                // land, the store's own code outranks the advance failure,
                // because retrying is the fix for one and not the other.
                if let Err(e) = db.save(db_path) {
                    eprintln!("Failed to save: {}", e);
                    return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
                }
                return CommandOutcome::failed();
            }
        }

        // Persist after each step so an interrupted run stays resumable — and
        // stop when it is not, rather than paying for another step whose
        // record will not survive either.
        if let Err(e) = db.save(db_path) {
            eprintln!("Failed to save: {}", e);
            return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
        }
    }

    print_completion(db, exec_id);
    CommandOutcome::changed()
}

// --- Work: the forge/harness bridge ---

struct WorkArgs {
    vendor: String,
    flow: String,
    feature: Option<String>,
    sync: bool,
    forge: String,
    worktree: bool,
    allow_unsandboxed: bool,
    max_steps: u32,
    timeout: u64,
    verbose: bool,
    dry_run: bool,
}

// --- Sandboxing ---
//
// Docker is the only mechanism, deliberately. This project already runs CI
// commands in containers, so it is the established convention, and one
// mechanism that is actually exercised beats several that are not.

/// Where the repository's real object database appears inside the container.
///
/// Deliberately not the repository's own object path: the container's view of
/// the git directory is a copy that owns that path already, so the read-only
/// view of the real objects has to land somewhere else or the two mounts would
/// fight over one mountpoint.
const BASE_OBJECTS_MOUNT: &str = "/forge/base-objects";

/// Where the container is told to look for hooks. Nothing is installed there,
/// and the directory git would otherwise look in is on a read-only mount, so
/// nothing can be.
const NO_HOOKS_PATH: &str = "/forge/no-hooks";

/// Directory under the shared git directory holding one scratch tree per
/// worktree. Not mounted into any container, so nothing an agent runs can
/// reach a sibling's scratch — or its own bookkeeping.
const SCRATCH_DIR: &str = "forge-sandbox";

/// Network mode for a sandboxed container when none was chosen.
///
/// Deny by default. The agent is an untrusted process holding whatever
/// credentials were forwarded to it, so an open network is an exfiltration
/// path on its own; `workctl sandbox set --network bridge` is the opt-in.
const DEFAULT_SANDBOX_NETWORK: &str = "none";

/// Enough CPU for a cargo or npm build, and few enough that the host stays
/// usable while an agent runs.
const DEFAULT_SANDBOX_CPUS: &str = "2";

/// This repository's own `cargo test --workspace` fits well inside this. A
/// process that does not is one the host would rather kill than swap for.
const DEFAULT_SANDBOX_MEMORY: &str = "4g";

/// Generous for a parallel build, and nowhere near what a fork bomb needs.
const DEFAULT_SANDBOX_PIDS: &str = "512";

/// File inside a scratch tree recording why the last import against it failed.
///
/// Under `scratch` rather than `shadow`, so it sits outside every mount and
/// the container can neither read nor forge it.
const FAILED_IMPORT_MARKER: &str = "import-failed";

/// How much new object data one import will pull into the real database.
///
/// Generous — a kernel-sized commit is a few hundred megabytes — and the point
/// is that it is finite: without it a hostile agent can make the host index an
/// arbitrarily large pack before anything gets to refuse the branch move.
const MAX_IMPORT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Branch names an import will never move, whatever the worktree says it is on.
///
/// Criterion 3 says trunk is specifically protected, and until this list
/// existed that rested entirely on `ensure-worktree` naming its branches
/// `feature/<id>`: point a run at a hand-made worktree that has trunk checked
/// out — possible whenever the main checkout is detached — and the import
/// would happily fast-forward trunk to whatever the agent committed. Cheaper
/// to refuse by name than to argue from a naming convention.
const PROTECTED_BRANCHES: &[&str] = &["main", "master", "trunk"];

/// A limit set to this emits no flag at all. Having an explicit spelling for
/// "no limit" is what lets an empty value safely mean "use the default", so an
/// upgraded install gets limits rather than keeping its unlimited container.
const SANDBOX_UNLIMITED: &str = "unlimited";

/// Layouts this process has prepared, keyed by canonical worktree path.
///
/// The import deliberately does *not* re-derive the layout from
/// `<worktree>/.git`. That file lives inside the writable worktree mount, so
/// re-reading it afterwards would let the agent choose which repository the
/// import writes into — and a retarget that merely breaks the lookup would
/// make the import silently do nothing. What this process prepared is the one
/// answer nothing inside the container can influence.
static PREPARED_ISOLATIONS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, GitIsolation>>,
> = std::sync::OnceLock::new();

fn remember_isolation(iso: &GitIsolation) {
    if let Ok(mut map) = PREPARED_ISOLATIONS.get_or_init(Default::default).lock() {
        map.insert(iso.worktree.clone(), iso.clone());
    }
}

fn prepared_isolation(workdir: &Path) -> Option<GitIsolation> {
    let key = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf())
        .display()
        .to_string();
    PREPARED_ISOLATIONS.get()?.lock().ok()?.get(&key).cloned()
}

/// Staging ref the import fetches into, before anything decides to move a
/// branch. Under `refs/forge-import/` rather than `refs/heads/`, so a failed
/// or refused import leaves something an operator can inspect and delete
/// without it looking like a branch anyone should merge.
fn import_ref(name: &str) -> String {
    format!("refs/forge-import/{}", name)
}

/// The git directories a sandboxed run works against.
///
/// The container never sees the repository's real shared git directory. It
/// sees a *shadow*: a small directory this process writes from scratch before
/// every run and mounts at the shared directory's own path, so git inside the
/// container resolves exactly as it always did while every write lands in a
/// copy that is thrown away afterwards. Reads still see the whole history,
/// because the real object database is mounted read-only at a path of its own
/// and named as an alternate.
///
/// What the agent commits comes back through [`import_sandbox_work`], which
/// fetches it as a pack git verifies on the way in and then moves exactly one
/// branch. That is the whole of the agent's write access to shared git state.
#[derive(Clone)]
struct GitIsolation {
    /// The feature worktree. Mounted read-write: editing it is the job.
    worktree: String,
    /// The repository's real shared git directory. Its *path* is what the
    /// shadow takes over inside the container; the directory itself is never
    /// mounted at any permission.
    common: String,
    /// This worktree's name under `<common>/worktrees`.
    name: String,
    /// Host directory holding the shadow and the run's bookkeeping.
    scratch: PathBuf,
}

impl GitIsolation {
    /// Work out the layout for a worktree without creating anything.
    ///
    /// Kept separate from [`GitIsolation::materialise`] so `sandbox show` can
    /// print the command a directory would run without writing to disk.
    fn plan(workdir: &Path) -> Result<GitIsolation, String> {
        let worktree = workdir
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {}", workdir.display(), e))?
            .display()
            .to_string();
        let common = git_path_of(&worktree, "--git-common-dir")?;
        let private = git_path_of(&worktree, "--git-dir")?;

        // A main checkout keeps its HEAD, index, lock files and merge state
        // directly in the shared git directory. There is no way to hand it a
        // read-only shadow and still let it commit, so rather than quietly
        // mounting the real directory again, say what to do instead.
        if private == common {
            return Err(format!(
                "{} is the repository's main checkout, not a linked worktree.\n\
                 A sandbox gives the container a copy of the git directory, and a main \
                 checkout writes its HEAD, index and lock files into that directory itself \
                 — so an isolated run there could not commit.\n\
                 Run the agent in a worktree instead; `workctl work` creates one.",
                worktree
            ));
        }
        let private = PathBuf::from(&private);
        let name = private
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("cannot name the worktree git dir {}", private.display()))?
            .to_string();
        if private.parent() != Some(&Path::new(&common).join("worktrees")) {
            return Err(format!(
                "{} does not sit under {}/worktrees; this is not a layout the sandbox \
                 knows how to isolate",
                private.display(),
                common
            ));
        }

        // reftable keeps refs in a format this shadow does not reproduce, and
        // a shadow that silently has no refs would look like an agent that
        // committed nothing. Refuse instead of guessing.
        let refstorage = config_value(&read_git_config(&common)?, "extensions.refstorage");
        if let Some(fmt) = refstorage.filter(|f| f != "files") {
            return Err(format!(
                "this repository stores refs as {:?}; the sandbox's shadow git directory \
                 only reproduces the `files` format",
                fmt
            ));
        }

        let scratch = Path::new(&common).join(SCRATCH_DIR).join(&name);
        Ok(GitIsolation {
            worktree,
            common,
            name,
            scratch,
        })
    }

    /// The shadow git directory: what the container sees at `<common>`.
    fn shadow(&self) -> PathBuf {
        self.scratch.join("common")
    }

    /// The `-v` values for one run.
    ///
    /// The three writable directories are nested *inside* the read-only shadow
    /// and mounted over themselves, which is what makes the result readable
    /// afterwards as an ordinary repository: refs the agent writes and objects
    /// it creates end up in the same directory the import later fetches from.
    fn volume_specs(&self) -> Vec<String> {
        let shadow = self.shadow();
        let show = |p: PathBuf| p.display().to_string();
        vec![
            // The agent's own working tree — the one place it is meant to write.
            format!("{w}:{w}", w = self.worktree),
            // …except for the one file in it that says which git directory
            // this is. Every host-side git command trusts that file, so it is
            // pinned read-only rather than checked afterwards.
            format!("{w}/.git:{w}/.git:ro", w = self.worktree),
            // The shadow, standing in for the shared git directory at its own
            // path. Read-only, so the curated config and the empty hooks
            // directory cannot be replaced — including by the host-side
            // `upload-pack` that reads them again at import time.
            format!("{}:{}:ro", show(shadow.clone()), self.common),
            // The three places git has to write to commit. All scratch.
            format!("{}:{}/objects", show(shadow.join("objects")), self.common),
            format!("{}:{}/refs", show(shadow.join("refs")), self.common),
            format!("{}:{}/logs", show(shadow.join("logs")), self.common),
            // This worktree's own HEAD and index — a copy, so the real ones
            // keep whatever the host last wrote, and the other worktrees'
            // metadata is not even enumerable from inside.
            format!(
                "{}:{}/worktrees/{}",
                show(shadow.join("worktrees").join(&self.name)),
                self.common,
                self.name
            ),
            // The real object database, read-only and at a path of its own, so
            // reading history costs no copying and no write can reach it.
            format!("{}/objects:{}:ro", self.common, BASE_OBJECTS_MOUNT),
        ]
    }

    /// Build the shadow git directory and record what the import will need.
    ///
    /// Rebuilt from nothing on every run: whatever the last agent left behind
    /// is not state this one should inherit, and a stale index would name
    /// objects that only ever existed in the previous scratch store.
    fn materialise(&self) -> Result<(), String> {
        let shadow = self.shadow();
        if self.scratch.exists() {
            // The previous run's import may have refused, in which case this
            // tree is what its message told the operator to go and look at.
            // Say so before it goes, rather than deleting it silently and
            // leaving that message pointing at nothing.
            if let Some(why) = failed_import_note(&self.scratch) {
                println!(
                    "sandbox: discarding the scratch tree from a failed import of {} — {}",
                    self.name, why
                );
            }
            std::fs::remove_dir_all(&self.scratch)
                .map_err(|e| format!("cannot clear {}: {}", self.scratch.display(), e))?;
        }
        self.prune_orphaned_scratch();
        for dir in [
            shadow.join("objects").join("info"),
            shadow.join("refs"),
            shadow.join("logs"),
            shadow.join("hooks"),
            shadow.join("info"),
            shadow.join("worktrees").join(&self.name),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;
        }
        // The scratch tree carries the agent's objects and, briefly, whatever
        // it wrote into its copy of the git directory. Nobody else on the host
        // has business reading it.
        restrict_to_owner(&self.scratch)?;
        // …which means the container, which runs as the *worktree's* owner,
        // has to be that same user. When it is not, every mount below is a
        // directory the container cannot traverse, and the only symptom is
        // `git commit` failing inside the sandbox for no stated reason.
        owners_must_agree(owner_of_path(&self.scratch)?, owner_of(&self.worktree)?)?;

        write_file(
            &shadow.join("config"),
            &curated_git_config(&read_git_config(&self.common)?),
        )?;
        // A symref line or a raw sha either way; copying keeps a detached main
        // checkout from being described as attached.
        let head = std::fs::read(Path::new(&self.common).join("HEAD"))
            .unwrap_or_else(|_| b"ref: refs/heads/main\n".to_vec());
        std::fs::write(shadow.join("HEAD"), head)
            .map_err(|e| format!("cannot write the shadow HEAD: {}", e))?;
        // Every ref as one snapshot file on the read-only mount. The agent can
        // shadow an entry with a loose ref in its scratch `refs/`, which is how
        // it commits; it cannot change what this file says trunk is.
        write_file(&shadow.join("packed-refs"), &refs_snapshot(&self.worktree)?)?;
        write_file(
            &shadow.join("objects").join("info").join("alternates"),
            &format!("{}\n", BASE_OBJECTS_MOUNT),
        )?;
        // Everything else at the top of a git directory that changes what the
        // history *means*. `shallow` is the one that bit: without it the
        // container's git believes the history is complete, walks straight
        // past the graft boundary into objects the read-only alternate does
        // not hold, and answers `git log` with "could not read <sha>" — while
        // `git commit` keeps working, so the agent reasons about a truncated
        // history and nothing says so.
        let shallow = Path::new(&self.common).join("shallow");
        if shallow.is_file() {
            std::fs::copy(&shallow, shadow.join("shallow"))
                .map_err(|e| format!("cannot copy {}: {}", shallow.display(), e))?;
        }
        for name in ["exclude", "attributes", "grafts"] {
            let from = Path::new(&self.common).join("info").join(name);
            if from.is_file() {
                std::fs::copy(&from, shadow.join("info").join(name))
                    .map_err(|e| format!("cannot copy {}: {}", from.display(), e))?;
            }
        }
        self.copy_worktree_metadata(&shadow)?;

        // Bookkeeping, written under `scratch` rather than `shadow` so it sits
        // outside every mount: the container can neither read what the import
        // will check nor rewrite it.
        let branch = current_branch(&self.worktree)?;
        let pre = git_rev(&self.worktree, "HEAD")?;
        write_file(&self.scratch.join("branch"), &branch)?;
        write_file(&self.scratch.join("pre"), &pre)?;
        // The file that says which git directory this worktree belongs to is
        // mounted read-only, but it lives inside the writable worktree, so its
        // bytes are still worth checking before anything host-side trusts it.
        let gitfile = Path::new(&self.worktree).join(".git");
        if gitfile.is_file() {
            std::fs::copy(&gitfile, self.scratch.join("gitfile"))
                .map_err(|e| format!("cannot snapshot {}: {}", gitfile.display(), e))?;
        }
        remember_isolation(self);
        Ok(())
    }

    /// Delete the scratch trees of worktrees that no longer exist.
    ///
    /// `git worktree remove` knows nothing about `<gitdir>/forge-sandbox`, so
    /// without this every worktree the forge ever created leaves its shadow
    /// and its object store behind for good. Best-effort: a scratch tree that
    /// will not delete is not a reason to refuse the run that is about to
    /// start.
    fn prune_orphaned_scratch(&self) {
        let live = Path::new(&self.common).join("worktrees");
        let Some(parent) = self.scratch.parent() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == std::ffi::OsStr::new(&self.name) || live.join(&name).is_dir() {
                continue;
            }
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }

    /// Copy this worktree's private git metadata into the shadow.
    ///
    /// `config.worktree` is deliberately left behind: the copy is writable, and
    /// a repository with `extensions.worktreeConfig` on would honour a
    /// `core.hooksPath` planted there. The curated config does not enable that
    /// extension, and not carrying the file across means enabling it later
    /// cannot reopen the hole either.
    fn copy_worktree_metadata(&self, shadow: &Path) -> Result<(), String> {
        let src = Path::new(&self.common).join("worktrees").join(&self.name);
        let dst = shadow.join("worktrees").join(&self.name);
        copy_tree(&src, &dst, &["config.worktree"])?;
        std::fs::create_dir_all(dst.join("logs"))
            .map_err(|e| format!("cannot create {}: {}", dst.join("logs").display(), e))?;
        Ok(())
    }

    /// Re-author everything the host is about to read out of the shadow.
    ///
    /// The container is gone by now, but `git fetch <shadow>` runs
    /// `upload-pack` *inside* it, which reads its config and could run a
    /// `uploadpack.packObjectsHook` from it. The read-only mount already
    /// prevents an agent from planting one; writing these again costs three
    /// syscalls and means the import does not depend on that being true.
    ///
    /// Every write here goes through [`replace_file_safely`], because
    /// `objects/` is on the one mount the agent *can* write and this function
    /// is the host, running as the invoking user, writing into it. A plain
    /// `fs::write` follows a symlink: an agent that replaced
    /// `objects/info/alternates` with a link to the repository's `config`, or
    /// to anything else the host user can write, would have had the host
    /// truncate that file and write this path into it.
    fn sanitize_for_import(&self) -> Result<(), String> {
        let shadow = self.shadow();
        replace_file_safely(
            &shadow,
            Path::new("config"),
            &curated_git_config(&read_git_config(&self.common)?),
        )?;
        let hooks = shadow.join("hooks");
        // `remove_dir_all` refuses to follow a symlink, so a link planted here
        // is removed rather than followed — and the `create_dir_all` after it
        // then makes a real directory in its place.
        if let Ok(meta) = hooks.symlink_metadata() {
            let removed = if meta.is_dir() {
                std::fs::remove_dir_all(&hooks)
            } else {
                std::fs::remove_file(&hooks)
            };
            removed.map_err(|e| format!("cannot clear {}: {}", hooks.display(), e))?;
        }
        std::fs::create_dir_all(&hooks)
            .map_err(|e| format!("cannot reset {}: {}", hooks.display(), e))?;
        // The alternate pointed at the container's view of the object
        // database. On the host that path does not exist, and leaving an
        // agent-authored value here would let it name any directory it liked.
        replace_file_safely(
            &shadow,
            Path::new("objects/info/alternates"),
            &format!("{}/objects\n", self.common),
        )
    }
}

/// Write `relative` under `root`, refusing rather than following a symlink
/// anywhere along the way.
///
/// The host runs this against a directory tree a confined agent had write
/// access to, so every path component is hostile input. `fs::write` opens with
/// `O_CREAT|O_TRUNC` and follows links, which turns "re-author one file in the
/// scratch tree" into "truncate and overwrite any file the invoking user can
/// write" the moment the agent replaces that file with a link. Two things stop
/// that: every directory on the way down has to be a real directory, checked
/// with `symlink_metadata` rather than `metadata`; and the file itself is
/// unlinked and then created with `create_new`, which opens `O_CREAT|O_EXCL`
/// and therefore fails on a symlink instead of resolving it.
fn replace_file_safely(root: &Path, relative: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    let mut at = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    let Some((name, directories)) = components.split_last() else {
        return Err(format!("{} names no file", relative.display()));
    };
    for component in directories {
        at.push(component);
        let meta = at
            .symlink_metadata()
            .map_err(|e| format!("cannot inspect {}: {}", at.display(), e))?;
        if !meta.is_dir() {
            return Err(format!(
                "{} is not a directory — the sandbox's scratch tree has been tampered with, so nothing will be written through it",
                at.display()
            ));
        }
    }
    at.push(name);
    match std::fs::remove_file(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot replace {}: {}", at.display(), e)),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&at)
        .map_err(|e| format!("cannot write {}: {}", at.display(), e))?;
    file.write_all(contents.as_bytes())
        .map_err(|e| format!("cannot write {}: {}", at.display(), e))
}

/// Build the `docker run` argv that confines one agent invocation.
///
/// Plans the git isolation without building it, so `sandbox show` can print
/// the command for any directory without writing anything. The run path calls
/// [`docker_wrapper_prepared`] instead.
///
/// The result ends with `{cmd}`, which `forge_agent` replaces with the vendor
/// command and its arguments.
fn docker_wrapper(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    docker_argv(config, &GitIsolation::plan(workdir)?)
}

/// The same argv, with the shadow git directory it mounts actually built.
fn docker_wrapper_prepared(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    let iso = GitIsolation::plan(workdir)?;
    let argv = docker_argv(config, &iso)?;
    iso.materialise()?;
    Ok(argv)
}

/// True when the operator already named one of these flags themselves.
///
/// Every default this function guards is a default, not a policy: an operator
/// who writes `--arg=--network=host` gets `--network=host` and no argument
/// about it. Matching on the flag name rather than letting docker take the
/// last occurrence is deliberate — a repeated `--network` is not behaviour to
/// rest a deny-by-default on.
fn flag_supplied(docker_args: &[String], names: &[&str]) -> bool {
    docker_args.iter().any(|a| {
        names
            .iter()
            .any(|n| a == n || a.starts_with(&format!("{}=", n)))
    })
}

/// The value an operator gave one of these flags, in either spelling docker
/// accepts.
///
/// Both forms have to be understood, and the two-argument one is the reason:
/// reading only `--flag=value` made `--arg=--network --arg=none` look like a
/// network nobody could name, which skipped the credential refusal below and
/// printed a placeholder where the run banner should have said `none`. A flag
/// the harness cannot read the value of is a flag it cannot reason about.
fn flag_value(docker_args: &[String], names: &[&str]) -> Option<String> {
    for (at, arg) in docker_args.iter().enumerate() {
        for name in names {
            if let Some(value) = arg.strip_prefix(&format!("{}=", name)) {
                return Some(value.to_string());
            }
            if arg == name {
                return docker_args.get(at + 1).cloned();
            }
        }
    }
    None
}

/// A configured limit, the default when it is empty, or nothing at all when it
/// is the literal `unlimited`.
fn limit_value<'a>(configured: &'a str, default: &'a str) -> Option<&'a str> {
    let value = if configured.is_empty() {
        default
    } else {
        configured
    };
    (value != SANDBOX_UNLIMITED).then_some(value)
}

/// The network mode a config resolves to, which is what `sandbox show` and the
/// per-run banner report, what the credential coupling below is checked
/// against, and what [`docker_argv`] emits. One answer, so the line the
/// operator reads and the flag the container gets cannot drift apart.
fn effective_network(config: &forge_core::SandboxConfig) -> String {
    if let Some(explicit) = flag_value(&config.docker_args, &["--network", "--net"]) {
        return explicit;
    }
    if config.network.is_empty() {
        DEFAULT_SANDBOX_NETWORK.to_string()
    } else {
        config.network.clone()
    }
}

/// One line naming what the container is actually allowed to do.
fn sandbox_summary(config: &forge_core::SandboxConfig) -> String {
    let show = |v: Option<&str>| v.unwrap_or(SANDBOX_UNLIMITED).to_string();
    format!(
        "network {}, cpus {}, memory {}, pids {}",
        effective_network(config),
        show(limit_value(&config.cpus, DEFAULT_SANDBOX_CPUS)),
        show(limit_value(&config.memory, DEFAULT_SANDBOX_MEMORY)),
        show(limit_value(&config.pids, DEFAULT_SANDBOX_PIDS)),
    )
}

fn docker_argv(
    config: &forge_core::SandboxConfig,
    iso: &GitIsolation,
) -> Result<Vec<String>, String> {
    if config.image.is_empty() {
        return Err("no sandbox image configured".to_string());
    }

    let mut argv: Vec<String> = vec![
        "docker".into(),
        "run".into(),
        "--rm".into(),
        // The prompt may arrive on stdin, so keep it open.
        "-i".into(),
    ];
    for spec in iso.volume_specs() {
        argv.push("-v".into());
        argv.push(spec);
    }
    argv.push("-w".into());
    argv.push(iso.worktree.clone());

    // Deny egress unless it was asked for. Docker's default is a bridge with
    // full outbound access, and the agent is holding forwarded credentials.
    // Read through `effective_network` rather than re-deriving the default, so
    // the flag the container gets and the line the operator was shown are the
    // same answer.
    if !flag_supplied(&config.docker_args, &["--network", "--net"]) {
        argv.push(format!("--network={}", effective_network(config)));
    }
    // A container with no limits can take the host down without ever escaping
    // it: all the CPU, all the memory, or all the process ids.
    if !flag_supplied(&config.docker_args, &["--cpus"]) {
        if let Some(cpus) = limit_value(&config.cpus, DEFAULT_SANDBOX_CPUS) {
            argv.push(format!("--cpus={}", cpus));
        }
    }
    // Whichever of the two set the memory ceiling, it needs a swap ceiling
    // beside it: docker's default lets a container swap to twice its limit, so
    // a limit on its own is a suggestion the container swaps past and takes
    // the host's disk with it. An operator tightening memory with
    // `--arg=--memory=64m` was getting exactly that.
    let memory = match flag_value(&config.docker_args, &["--memory", "-m"]) {
        Some(theirs) => Some(theirs),
        None if flag_supplied(&config.docker_args, &["--memory", "-m"]) => None,
        None => {
            let ours = limit_value(&config.memory, DEFAULT_SANDBOX_MEMORY).map(str::to_string);
            if let Some(memory) = &ours {
                argv.push(format!("--memory={}", memory));
            }
            ours
        }
    };
    if let Some(memory) = memory {
        if !flag_supplied(&config.docker_args, &["--memory-swap"]) {
            argv.push(format!("--memory-swap={}", memory));
        }
    }
    if !flag_supplied(&config.docker_args, &["--pids-limit"]) {
        if let Some(pids) = limit_value(&config.pids, DEFAULT_SANDBOX_PIDS) {
            argv.push(format!("--pids-limit={}", pids));
        }
    }
    // The container runs as an unprivileged host uid and compiles code. It has
    // no use for a capability, and no use for gaining one.
    //
    // `--cap-add` is deliberately not in this list, unlike the flags above
    // where the operator's value genuinely replaces the harness's:
    // `--cap-drop=ALL --cap-add=SYS_PTRACE` is docker's own idiom for "one
    // capability", so treating an added capability as a request for docker's
    // default set of fourteen would answer a narrower question with a wider
    // answer.
    if !flag_supplied(&config.docker_args, &["--cap-drop", "--privileged"]) {
        argv.push("--cap-drop=ALL".into());
    }
    // Same reasoning: a `--security-opt` naming a seccomp profile is itself a
    // hardening choice and composes with this one, so only an explicit
    // `no-new-privileges` of the operator's own suppresses it.
    if !config
        .docker_args
        .iter()
        .any(|a| a.contains("no-new-privileges"))
    {
        argv.push("--security-opt=no-new-privileges".into());
    }

    // Run as whoever owns the worktree. A container defaulting to root writes
    // root-owned files into the bind-mounted worktree, and the host user can
    // then no longer stage them: `git merge-tree` fails with "insufficient
    // permission", which the forge reads as branch-not-mergeable. The agent's
    // work is fine; the repository has simply become half-unusable.
    if !flag_supplied(&config.docker_args, &["--user", "-u"]) {
        match owner_of(&iso.worktree) {
            Ok((uid, gid)) => {
                argv.push("--user".into());
                argv.push(format!("{}:{}", uid, gid));
            }
            Err(e) => eprintln!(
                "Warning: could not determine the owner of {}: {}",
                iso.worktree, e
            ),
        }
    }

    // An arbitrary uid has no passwd entry, so HOME would land somewhere
    // unwritable. Point it at a scratch directory rather than the worktree,
    // which the agent commits from — config droppings there would be committed.
    if !config
        .docker_args
        .iter()
        .any(|a| a.starts_with("HOME=") || a == "HOME")
        && !config.env.iter().any(|e| e == "HOME")
    {
        argv.push("-e".into());
        argv.push("HOME=/tmp".into());
    }
    // `-e NAME` with no value forwards the host's value at run time, so
    // credentials stay in the caller's environment rather than the database.
    for name in &config.env {
        argv.push("-e".into());
        argv.push(name.clone());
    }
    argv.extend(config.docker_args.iter().cloned());
    argv.push(config.image.clone());
    argv.push(forge_agent::CMD_PLACEHOLDER.to_string());
    Ok(argv)
}

/// Bring whatever the agent committed inside the sandbox back into the real
/// repository, verifying it on the way in.
///
/// Runs after every sandboxed invocation rather than only at the end of a
/// flow, so a later step's prompt, the forge's sync and CI all see a branch
/// that exists. When nothing changed it costs one `rev-parse`.
///
/// Only ever moves the one branch the worktree was on, only ever forwards it,
/// and only after git has checked every incoming object. Anything else the
/// agent left in its scratch git directory — a tag, an invented branch, a
/// rewritten history — is reported and discarded, never merged.
/// Reports whether the work made it back. An import that refused leaves the
/// agent's commits in a scratch directory the next sandboxed run on this
/// worktree rebuilds over the top of — so a caller that carries on treats a
/// worktree without the work as a worktree with it, syncs it, finds nothing
/// changed, and exits 0 having lost the whole step.
fn import_sandbox_work(workdir: &Path) -> Result<(), String> {
    // Nothing prepared for this directory means nothing was isolated: an
    // unconfined run, or a step that never entered a container.
    let Some(iso) = prepared_isolation(workdir) else {
        return Ok(());
    };
    let (lines, imported) = import_and_report(&iso);
    for line in lines {
        println!("{}", line);
    }
    imported
}

/// Run the import and hand back exactly what it wants said, so a test can
/// assert on the account rather than on stdout.
///
/// The reporting is not decoration here: an import that refuses, or that finds
/// work on a branch it will not move, is the only warning anybody gets before
/// the next run rebuilds the scratch tree over the top of it.
fn import_and_report(iso: &GitIsolation) -> (Vec<String>, Result<(), String>) {
    match import_from_scratch(iso) {
        Ok(lines) => {
            let _ = std::fs::remove_file(iso.scratch.join(FAILED_IMPORT_MARKER));
            (lines, Ok(()))
        }
        Err(e) => {
            let _ = write_file(&iso.scratch.join(FAILED_IMPORT_MARKER), &e);
            (
                vec![
                    format!("sandbox import: {}", e),
                    format!(
                        "  The agent's work is still in {}, and stays there until the next \
                         sandboxed run on this worktree rebuilds that directory.",
                        iso.shadow().display()
                    ),
                ],
                Err(e),
            )
        }
    }
}

/// The import, keyed off the options one invocation ran with.
///
/// A run with no sandbox, or one with no working directory, has nothing
/// isolated to bring back.
pub(crate) fn import_after_sandboxed_run(opts: &forge_agent::InvokeOptions) -> Result<(), String> {
    if opts.sandbox.is_none() {
        return Ok(());
    }
    match opts.cwd.as_deref() {
        Some(cwd) => import_sandbox_work(cwd),
        None => Ok(()),
    }
}

fn import_from_scratch(iso: &GitIsolation) -> Result<Vec<String>, String> {
    // First, because every step below runs git in the worktree, and the file
    // that says which git directory that is lives inside the writable mount.
    restore_gitfile(iso)?;

    let branch = read_trimmed(&iso.scratch.join("branch"))?;
    let pre = read_trimmed(&iso.scratch.join("pre"))?;
    // Re-author the shadow before anything reads out of it, including the
    // reachability checks the stray-work report makes.
    iso.sanitize_for_import()?;
    let shadow = iso.shadow().display().to_string();

    if branch.is_empty() {
        // The worktree's HEAD was already detached when the sandbox was
        // prepared, so there is no branch for an import to move. Whatever the
        // agent committed is still findable, and saying where beats returning
        // quietly and letting the next run delete it.
        let mut lines = vec![format!(
            "sandbox import: {} was on a detached HEAD, so there is no branch to import onto.",
            iso.worktree
        )];
        lines.extend(stray_work_report(iso, &shadow, std::slice::from_ref(&pre)));
        return Ok(lines);
    }

    let head = git_rev_in_gitdir(&shadow, &format!("refs/heads/{}", branch)).unwrap_or_default();
    if head.is_empty() || head == pre {
        // The branch is where the host left it. That is the ordinary "this
        // step changed nothing" case — and it is also what an agent that
        // committed on a branch of its own invention looks like, which is why
        // the stray-work scan runs here rather than only on failure.
        return Ok(stray_work_report(iso, &shadow, &[pre]));
    }

    // Criterion 3, enforced rather than assumed. `ensure-worktree` only ever
    // makes `feature/<id>` branches, but a hand-made worktree sitting on trunk
    // is a layout git allows whenever the main checkout is detached.
    if PROTECTED_BRANCHES.contains(&branch.as_str()) {
        return Err(format!(
            "{} is checked out on {}, which an import will not move. Move the work onto a \
             branch of its own; it is in {}",
            iso.worktree, branch, shadow
        ));
    }
    import_within_budget(&iso.shadow().join("objects"), MAX_IMPORT_BYTES)?;

    let staging = import_ref(&iso.name);
    // `fetch.fsckObjects` is the verification: `index-pack --strict` checks
    // every incoming object's hash and structure before it is written into the
    // real database. It refuses git's fsck *error* class — a tree with a
    // `.git` entry, a bad mode, a duplicate name — and lets the *warning*
    // class through, which is git's own transfer policy and not something this
    // flag can widen.
    git_ok(
        &iso.worktree,
        &[
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "gc.auto=0",
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--quiet",
            &shadow,
            &format!("+refs/heads/{}:{}", branch, staging),
        ],
    )?;
    let imported = git_rev(&iso.worktree, &staging)?;

    // Fast-forward only. A rewritten or unrelated history is a thing to look
    // at, not a thing to apply: the staging ref is left in place so it can be.
    if !pre.is_empty()
        && git_ok(
            &iso.worktree,
            &["merge-base", "--is-ancestor", &pre, &imported],
        )
        .is_err()
    {
        return Err(format!(
            "the sandbox's {} ({}) does not descend from {}; refusing to move the branch. \
             Its objects are in this repository now, held by {} — inspect it, then \
             `git update-ref -d {}` to let them be collected",
            branch, imported, pre, staging, staging
        ));
    }
    // Compare-and-swap: if anything on the host moved the branch while the
    // agent ran, this fails rather than overwriting that.
    git_ok(
        &iso.worktree,
        &[
            "update-ref",
            "-m",
            "forge: import sandboxed work",
            &format!("refs/heads/{}", branch),
            &imported,
            &pre,
        ],
    )?;
    // The host's index still describes the pre-run commit, and it is a
    // different file from the copy the container staged into. Without this the
    // worktree reads as wholly modified.
    let _ = git_ok(&iso.worktree, &["reset", "--mixed", "--quiet"]);
    let _ = git_ok(&iso.worktree, &["update-ref", "-d", &staging]);
    // A flow runs the agent once per step and imports after each one, so this
    // is not the last time through: the branch is where it now is, and a
    // compare-and-swap against the value it had before step one would fail
    // every time after the first.
    write_file(&iso.scratch.join("pre"), &imported)?;
    let mut lines = vec![format!(
        "sandbox import: {} -> {}",
        branch,
        &imported[..7.min(imported.len())]
    )];
    lines.extend(stray_work_report(iso, &shadow, &[pre, imported]));
    Ok(lines)
}

/// Say where the agent left work that no branch move is going to carry.
///
/// Only `refs/heads/<the branch the worktree was on>` is ever imported. An
/// agent that ran `git checkout -b something-else` and committed there, or
/// that ended on a detached HEAD, has done real work that this process is
/// about to delete when the next run rebuilds the scratch tree. Reporting it
/// is the difference between "we only import one branch" and "we silently
/// throw the rest away".
///
/// `carried` names the commits already accounted for — the branch as the host
/// last saw it and, when an import just happened, the commit it landed. A
/// stray head that is an ancestor of one of those is the agent's own history,
/// not something lost.
fn stray_work_report(iso: &GitIsolation, shadow: &str, carried: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    for (location, sha) in stray_heads(iso, shadow) {
        if carried.iter().any(|c| {
            c == &sha || git_in_gitdir(shadow, &["merge-base", "--is-ancestor", &sha, c]).is_ok()
        }) {
            continue;
        }
        lines.push(format!(
            "sandbox import: the agent also committed {} on {}, which is not the branch this \
             worktree is on — that work is not being imported.",
            &sha[..7.min(sha.len())],
            location
        ));
        lines.push(format!(
            "  Recover it before the next run rebuilds the scratch tree:  git -C {} fetch {} {}",
            iso.worktree, shadow, sha
        ));
    }
    lines
}

/// Every commit the agent left somewhere other than the branch it was given.
///
/// Read from the scratch tree's *loose* refs and from the copy of this
/// worktree's own `HEAD` — the two places a container's git writes. Not from
/// `rev-parse` against the shadow: the shadow's `packed-refs` is a snapshot of
/// every ref in the repository, mounted read-only, so a lookup there answers
/// for refs the agent never touched and can never fail to resolve. That is
/// what made the previous version of this report unreachable code.
fn stray_heads(iso: &GitIsolation, shadow: &str) -> Vec<(String, String)> {
    fn walk(dir: &Path, prefix: &str, into: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let at = format!("{}/{}", prefix, name);
            if entry.path().is_dir() {
                walk(&entry.path(), &at, into);
            } else if let Ok(text) = std::fs::read_to_string(entry.path()) {
                let value = text.trim().to_string();
                if !value.is_empty() && !value.starts_with("ref:") {
                    into.push((at, value));
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(&iso.shadow().join("refs"), "refs", &mut found);
    // A detached HEAD leaves no ref at all, only a sha in the worktree's own
    // HEAD — the copy in the scratch tree, never the shadow's top-level one,
    // which is the *main checkout's* HEAD and says nothing about this run.
    let private = iso.shadow().join("worktrees").join(&iso.name).join("HEAD");
    if let Ok(text) = std::fs::read_to_string(&private) {
        let value = text.trim().to_string();
        if !value.is_empty() && !value.starts_with("ref:") {
            found.push(("a detached HEAD".to_string(), value));
        }
    }
    let branch = read_trimmed(&iso.scratch.join("branch")).unwrap_or_default();
    found.retain(|(at, sha)| {
        at != &format!("refs/heads/{}", branch)
            && git_rev_in_gitdir(shadow, &format!("{}^{{commit}}", sha)).is_ok()
    });
    found.sort();
    found.dedup();
    found
}

/// Put `<worktree>/.git` back if the agent pointed it somewhere else.
///
/// It is an ordinary file inside the writable worktree mount, and every
/// host-side git command in this module trusts what it says.
fn restore_gitfile(iso: &GitIsolation) -> Result<(), String> {
    let snapshot = iso.scratch.join("gitfile");
    if !snapshot.is_file() {
        return Ok(());
    }
    let live = Path::new(&iso.worktree).join(".git");
    let want = std::fs::read(&snapshot).map_err(|e| format!("cannot read the snapshot: {}", e))?;
    if std::fs::read(&live).ok().as_deref() == Some(want.as_slice()) {
        return Ok(());
    }
    // The worktree is the one mount the agent can write, so this file may be
    // anything by now — a symlink to a file the invoking user can write
    // included. Restoring it with `fs::write` would follow that link, so an
    // entry that is no longer a plain file is reported rather than written
    // through.
    match live.symlink_metadata() {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{} is no longer a plain file; refusing to write through it",
                live.display()
            ))
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("cannot inspect {}: {}", live.display(), e))
        }
        Err(_) => {}
    }
    let _ = std::fs::remove_file(&live);
    std::fs::write(&live, &want)
        .map_err(|e| format!("cannot restore {}: {}", live.display(), e))?;
    println!(
        "sandbox import: {} had been retargeted and was restored.",
        live.display()
    );
    Ok(())
}

/// Owner (uid, gid) of a path.
///
/// Read from the filesystem rather than a `getuid` call, which would mean a
/// `libc` dependency; the worktree was created by the host user, so its owner is
/// the identity the container should assume.
fn owner_of(path: &str) -> Result<(u32, u32), String> {
    owner_of_path(Path::new(path))
}

fn owner_of_path(path: &Path) -> Result<(u32, u32), String> {
    use std::os::unix::fs::MetadataExt;
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {}", path.display(), e))?;
    Ok((meta.uid(), meta.gid()))
}

/// Refuse a run whose container could not read its own scratch tree.
///
/// The scratch tree is `0700` and owned by whoever ran `workctl`; the
/// container is deliberately run as the owner of the *worktree*, so that the
/// objects it writes are not owned by somebody the host user cannot then add
/// objects alongside. When those two are different users, every scratch mount
/// is a directory the container cannot traverse and the only symptom is `git`
/// failing inside the sandbox with a permission error about a path the
/// operator has never heard of. Saying it here is worth a refusal.
fn owners_must_agree(scratch: (u32, u32), worktree: (u32, u32)) -> Result<(), String> {
    if scratch.0 == worktree.0 {
        return Ok(());
    }
    Err(format!(
        "this worktree is owned by uid {} but workctl is running as uid {}.\n\
         The container runs as the worktree's owner, and the sandbox's scratch tree is \
         readable only by the user that created it, so the two have to be the same user.\n\
         Run workctl as uid {}, or override the container's identity with \
         `workctl sandbox set … --arg=--user={}:{}`.",
        worktree.0, scratch.0, worktree.0, scratch.0, scratch.1
    ))
}

/// Why the last import against this scratch tree failed, if it did.
///
/// Written by [`import_sandbox_work`] and read by
/// [`GitIsolation::materialise`], which is the thing that deletes the tree the
/// failure message pointed the operator at.
fn failed_import_note(scratch: &Path) -> Option<String> {
    std::fs::read_to_string(scratch.join(FAILED_IMPORT_MARKER))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Bytes under a directory, following nothing.
fn tree_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Refuse to index a pack larger than the host is willing to spend on one
/// import.
///
/// `git fetch` writes every incoming object into the real database before
/// anything gets to decide whether the branch may move, and the cost of that
/// is bounded only by the disk. An agent that commits a very large blob and
/// then makes its history non-fast-forward gets the disk spent anyway. The
/// ceiling is on the *scratch* object store, which holds only what this run
/// created — everything older is read through the alternate — so it is a
/// measure of what the agent produced and nothing else.
fn import_within_budget(objects: &Path, limit: u64) -> Result<(), String> {
    let size = tree_size(objects);
    if size <= limit {
        return Ok(());
    }
    Err(format!(
        "the sandbox produced {} MB of new objects, over the {} MB an import will index. \
         Nothing was fetched. They are still in {}",
        size / (1024 * 1024),
        limit / (1024 * 1024),
        objects.display()
    ))
}

/// One of git's own directory answers for a working directory.
fn git_path_of(workdir: &str, flag: &str) -> Result<String, String> {
    let dir = git_ok(workdir, &["rev-parse", "--path-format=absolute", flag])?;
    if dir.is_empty() {
        return Err(format!("no git directory found for {}", workdir));
    }
    Ok(dir)
}

/// Run git in a directory, failing with whatever it said.
fn git_ok(dir: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("could not run git: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve a revision in a working directory.
fn git_rev(dir: &str, rev: &str) -> Result<String, String> {
    git_ok(dir, &["rev-parse", "--verify", rev])
}

/// Run git against a bare-style git directory — the scratch shadow, which has
/// no working tree of its own. Named twice on purpose: `--git-dir` is what git
/// acts on, and the working directory is what the child process starts in.
fn git_in_gitdir(gitdir: &str, args: &[&str]) -> Result<String, String> {
    let mut full = vec!["--git-dir", gitdir];
    full.extend_from_slice(args);
    git_ok(gitdir, &full)
}

/// Resolve a revision in a bare-style git directory.
fn git_rev_in_gitdir(gitdir: &str, rev: &str) -> Result<String, String> {
    git_in_gitdir(gitdir, &["rev-parse", "--verify", rev])
}

/// The branch a worktree is on, or an empty string when its HEAD is detached.
///
/// `symbolic-ref --quiet` exits non-zero on a detached HEAD with nothing on
/// stderr, which is exactly the "no branch" answer this wants.
fn current_branch(worktree: &str) -> Result<String, String> {
    Ok(git_ok(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default())
}

/// Every ref in the repository, as a `packed-refs` file.
///
/// No trailing header line, so git makes no assumption about peeled tags being
/// present and reads the objects instead — which it can, through the read-only
/// alternate.
fn refs_snapshot(worktree: &str) -> Result<String, String> {
    let refs = git_ok(
        worktree,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    )?;
    Ok(if refs.is_empty() {
        String::new()
    } else {
        format!("{}\n", refs)
    })
}

/// A repository's own config file, read once.
///
/// One `git config --list` rather than a `--get` per key, and a `Result`
/// rather than an `Option`, both for the same reason: the previous version
/// spawned eight processes per run and turned *any* failure to run one —
/// including a fork that lost a race for resources under load — into "the key
/// is not set". That is silent and it is the wrong direction: an unreadable
/// `core.repositoryformatversion` becomes a shadow that describes a sha256
/// repository as sha1, which its own git then cannot read at all. Seen as an
/// intermittent test failure; it would have been an intermittent broken
/// sandbox.
fn read_git_config(common: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let file = Path::new(common).join("config");
    if !file.is_file() {
        return Ok(std::collections::BTreeMap::new());
    }
    // The working directory is named explicitly, as it is for every other git
    // call in this module. A child inherits the *process's* cwd otherwise, and
    // a process whose cwd has been deleted underneath it gets
    // "fatal: Unable to read current working directory" out of git — which
    // this function would then have to decide what to make of.
    let out = std::process::Command::new("git")
        .args(["config", "--list", "-z", "--file"])
        .arg(&file)
        .current_dir(common)
        .output()
        .map_err(|e| format!("could not read {}: {}", file.display(), e))?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() && !stderr.is_empty() {
        return Err(format!("could not read {}: {}", file.display(), stderr));
    }
    // `-z` records are `key\nvalue\0`; a record with no newline is a key set
    // with no value, which git reads as true.
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(|record| match record.split_once('\n') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (record.to_string(), "true".to_string()),
        })
        .collect())
}

/// One value from a config already read, if it is set to anything.
fn config_value(config: &std::collections::BTreeMap<String, String>, key: &str) -> Option<String> {
    config.get(key).filter(|v| !v.is_empty()).cloned()
}

/// The config the container's git reads.
///
/// Written from a template with a *whitelist* of values carried over from the
/// real config, never a copy with the dangerous keys removed: the failure mode
/// of a blacklist is the git key nobody thought to add to it. So no remotes
/// (`git push` fails with "does not appear to be a git repository"), no
/// credential helper, no `url.*` rewrites, no `core.sshCommand`, no aliases,
/// no `include.path`, and specifically no `extensions.worktreeConfig` — the
/// per-worktree copy is writable, and that extension is what would make a
/// `core.hooksPath` planted there take effect.
fn curated_git_config(config: &std::collections::BTreeMap<String, String>) -> String {
    let mut out = String::from("[core]\n");
    let version =
        config_value(config, "core.repositoryformatversion").unwrap_or_else(|| "0".to_string());
    out.push_str(&format!("\trepositoryformatversion = {}\n", version));
    // Facts about the filesystem the repository sits on, written by `git init`
    // and wrong to guess at: a container told the wrong answer stages every
    // file as modified, or loses a mode bit on every commit it makes.
    for key in ["filemode", "symlinks", "ignorecase", "precomposeunicode"] {
        if let Some(value) = config_value(config, &format!("core.{}", key)) {
            out.push_str(&format!("\t{} = {}\n", key, value));
        }
    }
    out.push_str("\tbare = false\n\tlogallrefupdates = true\n");
    // Two independent reasons no hook runs: this path holds nothing, and the
    // directory git would otherwise use is empty and read-only.
    out.push_str(&format!("\thooksPath = {}\n", NO_HOOKS_PATH));
    // A repack inside the container would rewrite the scratch object store
    // while the import is trying to read it, and buys nothing.
    out.push_str("[gc]\n\tauto = 0\n");
    if let Some(format) = config_value(config, "extensions.objectformat") {
        out.push_str(&format!("[extensions]\n\tobjectformat = {}\n", format));
    }
    // Authorship is part of the record a forge keeps, and the shadow is the
    // only config the container has: without these the commit is attributed to
    // whatever identity the *image* happens to bake in, and an image with none
    // gives the agent a "Please tell me who you are" it cannot act on, because
    // `git config --local` writes into the read-only shadow. Neither value is
    // a secret, unlike everything else this deliberately leaves behind.
    let user: Vec<String> = ["name", "email"]
        .iter()
        .filter_map(|key| {
            config_value(config, &format!("user.{}", key)).map(|v| format!("\t{} = {}\n", key, v))
        })
        .collect();
    if !user.is_empty() {
        out.push_str("[user]\n");
        out.push_str(&user.concat());
    }
    out
}

/// Copy a directory tree, skipping named entries and lock files.
fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("cannot create {}: {}", dst.display(), e))?;
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("cannot read {}: {}", src.display(), e))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // A `.lock` is a half-finished write belonging to a process that is
        // not this one; copying it would make git think the copy is locked.
        if skip.contains(&name) || name.ends_with(".lock") {
            continue;
        }
        let from = entry.path();
        let to = dst.join(name);
        if from.is_dir() {
            copy_tree(&from, &to, skip)?;
        } else {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("cannot copy {}: {}", from.display(), e))?;
        }
    }
    Ok(())
}

fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|e| format!("cannot write {}: {}", path.display(), e))
}

fn read_trimmed(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))
}

fn restrict_to_owner(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot restrict {}: {}", path.display(), e))
}

/// Values shorter than this are not redacted: replacing a one- or two-character
/// value would mangle ordinary text far more often than it would hide a secret.
const MIN_REDACTABLE_SECRET: usize = 8;

/// Replace forwarded credential values with a placeholder.
///
/// Flow executions persist agent replies verbatim, so an agent that echoes a
/// credential — deliberately, in a stack trace, or by dumping its environment —
/// writes it into the database in plaintext. The values are known here, so they
/// can be removed before anything is stored.
fn redact_secrets(text: &str, env_names: &[String]) -> String {
    let mut out = text.to_string();
    for name in env_names {
        let Some(value) = std::env::var_os(name.as_str()) else {
            continue;
        };
        let Some(value) = value.to_str() else {
            continue;
        };
        if value.len() < MIN_REDACTABLE_SECRET {
            continue;
        }
        if out.contains(value) {
            out = out.replace(value, &format!("[redacted:{}]", name));
        }
    }
    out
}

/// Warn about forwarded variables that are unset on the host.
///
/// `docker run -e NAME` for an unset variable silently passes nothing, and the
/// agent then fails inside the container with an authentication error that says
/// nothing about the real cause.
fn report_unset_env(names: &[String]) {
    let missing: Vec<&String> = names
        .iter()
        .filter(|n| std::env::var_os(n.as_str()).is_none())
        .collect();
    if !missing.is_empty() {
        println!(
            "  Warning: unset in this environment, so nothing will be forwarded: {}",
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Decide the sandbox for a run, refusing to proceed unconfined by default.
///
/// Agents are given a shell and told to edit a repository. Running one with no
/// confinement is a deliberate choice, not something to fall into because a
/// config was missing.
fn sandbox_for(
    db: &Database,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
) -> Result<Option<Vec<String>>, String> {
    if !db.sandbox.is_configured() {
        if allow_unsandboxed {
            return Ok(None);
        }
        return Err(
            "no sandbox configured, and agents are not run unconfined by default.\n\
             Set one up:  workctl sandbox set --image <image-with-the-agent-cli>\n\
             Override:    pass --no-sandbox (the agent may write anywhere you can)"
                .to_string(),
        );
    }
    let Some(workdir) = workdir else {
        return Err(
            "a sandbox needs a working directory; --no-worktree cannot be sandboxed".to_string(),
        );
    };
    report_unset_env(&db.sandbox.env);
    report_credential_exposure(&db.sandbox);
    docker_wrapper_prepared(&db.sandbox, workdir).map(Some)
}

/// Say what the combination of forwarded credentials and a network mode means.
///
/// Neither half is wrong on its own — an agent calling a model API needs both.
/// Together they are an exfiltration path, and the point of printing it every
/// time is that it stops being something an operator configured once and
/// forgot.
///
/// The other direction matters just as much, and only shows up on an upgrade:
/// a configuration written before the network had a default keeps its
/// forwarded names and now gets no network, so the agent fails to authenticate
/// for a reason nothing in its error message mentions.
fn report_credential_exposure(config: &forge_core::SandboxConfig) {
    for line in credential_exposure_note(config) {
        println!("{}", line);
    }
}

/// The lines [`report_credential_exposure`] prints, so what it says can be
/// asserted on rather than eyeballed.
fn credential_exposure_note(config: &forge_core::SandboxConfig) -> Vec<String> {
    if config.env.is_empty() {
        return Vec::new();
    }
    let network = effective_network(config);
    let names = config.env.join(", ");
    if network == "none" {
        return vec![
            format!(
                "  Note: {} are forwarded into a container with no network, so nothing the \
                 agent does with them can leave it.",
                names
            ),
            "  If the agent needs to call an API: workctl sandbox set --network bridge …"
                .to_string(),
        ];
    }
    vec![format!(
        "  Note: {} reach a container with network {} — the agent can read them and can \
         reach the network.",
        names, network
    )]
}

// --- Parallel batch execution ---

/// One feature being driven through a flow as part of a batch.
struct BatchItem {
    feature: Feature,
    exec_id: String,
    cwd: Option<PathBuf>,
    sandbox: Option<Vec<String>>,
    steps: u32,
    /// Set when the flow finished, errored, or hit the step budget.
    finished: bool,
}

/// What one round of `run_batch` did: which features it drove, and what the
/// process owes its caller for the ones it could not.
///
/// `run_batch` used to return only the ids, and `run_loop` discarded even
/// those — so a round in which every agent errored, every save was refused and
/// the vendor was missing entirely reported exactly what a clean round did.
struct BatchReport {
    /// The features this round actually started a flow for.
    worked: Vec<String>,
    /// Whether the round did what it was asked, and what to exit with if not.
    outcome: CommandOutcome,
}

impl BatchReport {
    /// A round that dispatched nobody, for the reason `outcome` carries.
    fn nothing(outcome: CommandOutcome) -> Self {
        BatchReport {
            worked: Vec::new(),
            outcome,
        }
    }
}

/// Drive several features through a flow at once.
///
/// Only the slow part runs concurrently. Prompt building, flow advancement, and
/// saving stay serial — they all touch one `Database`, and the DB is a single
/// file rewritten wholesale, so concurrent writers would clobber each other.
/// Worktree creation is serial too: `git worktree add` mutates shared repo
/// state and is not safe to run concurrently against one repository.
///
/// Features advance in lockstep, one step per round. A fast feature waits for
/// the slowest in each round, which costs some wall clock but keeps the whole
/// thing free of shared mutable state during the agent calls.
fn run_batch(
    db: &mut Database,
    db_path: &Path,
    args: &LoopArgs,
    feature_ids: &[String],
) -> BatchReport {
    let vendor = match db.vendor_get(&args.vendor) {
        Some(v) => v.clone(),
        None => {
            // Refused, and said so in the status: a round that dispatched
            // nobody because the vendor does not exist used to be
            // indistinguishable from a round in which every agent worked.
            println!("Vendor not found: {}", args.vendor);
            return BatchReport::nothing(CommandOutcome::refused());
        }
    };
    // Everything this round could not do. Each one is printed where it
    // happens and the batch carries on — that part is deliberate, one bad
    // feature must not strand the others — but the round as a whole is not a
    // success, and `run_loop` reads that from here.
    let mut failures = 0usize;

    // Serial setup: worktrees and flow executions.
    let mut items: Vec<BatchItem> = Vec::new();
    for id in feature_ids {
        let Some(feature) = db.features.get(id).cloned() else {
            // Unreachable from `run_loop`, which only ever passes ids the
            // forge just selected — which is exactly why it must not be
            // swallowed if it ever happens.
            eprintln!("[batch] skipping {}: not in the plan", id);
            failures += 1;
            continue;
        };
        let cwd = if args.worktree {
            match ensure_worktree(&args.forge, db_path, id) {
                Ok(path) => Some(path),
                Err(e) => {
                    eprintln!("[batch] skipping {}: {}", id, e);
                    failures += 1;
                    continue;
                }
            }
        } else {
            None
        };
        // Resolved per feature: each agent is confined to its own worktree.
        let sandbox = match sandbox_for(db, cwd.as_ref(), args.allow_unsandboxed) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[batch] skipping {}: {}", id, e);
                failures += 1;
                continue;
            }
        };
        match db.flow_start(&args.flow) {
            Ok(exec_id) => items.push(BatchItem {
                feature,
                exec_id,
                cwd,
                sandbox,
                steps: 0,
                finished: false,
            }),
            Err(e) => {
                eprintln!("[batch] skipping {}: {}", id, e);
                failures += 1;
            }
        }
    }
    if items.is_empty() {
        return BatchReport::nothing(outcome_for(failures));
    }
    let redact_names = db.sandbox.env.clone();
    if let Err(e) = db.save(db_path) {
        // Stop, exactly as `run_work` does with the same event. The comment on
        // the claim loop in `run_loop` says unclaimed features are features a
        // second `workctl loop --parallel` picks up underneath this one, and
        // that is true here too — dispatching agents anyway is running the
        // race the claim exists to close, and doing it in the path where two
        // processes racing for the same features actually matters.
        eprintln!(
            "Failed to save: {} — this round's claims are in memory only, so another \
             loop may pick the same features up",
            e
        );
        return BatchReport::nothing(CommandOutcome::with_code(
            db.last_save_outcome().failure_exit_code(),
        ));
    }

    println!(
        "[batch] {} feature(s) in flight: {}",
        items.len(),
        items
            .iter()
            .map(|i| i.feature.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    loop {
        // Build this round's prompts serially.
        let mut round: Vec<(usize, String)> = Vec::new();
        for (idx, item) in items.iter_mut().enumerate() {
            if item.finished {
                continue;
            }
            if db
                .flow_executions
                .get(&item.exec_id)
                .map(|e| e.state.done)
                .unwrap_or(true)
            {
                item.finished = true;
                continue;
            }
            if item.steps >= args.max_steps {
                println!("[batch] {} hit the step budget", item.feature.id);
                item.finished = true;
                continue;
            }
            let prompt = match db.flow_current_prompt(&item.exec_id) {
                Ok(p) => {
                    let cfg = RunConfig {
                        vendor_id: args.vendor.clone(),
                        sandbox: item.sandbox.clone(),
                        timeout: args.timeout,
                        verbose: args.verbose,
                        max_steps: args.max_steps,
                        cwd: item.cwd.clone(),
                        target: None,
                    };
                    match flow_engine::resolve_flow_references(db, db_path, &p, &item.exec_id, &cfg)
                    {
                        Ok(resolved) => resolved,
                        Err(e) => {
                            eprintln!("[batch] {}: {}", item.feature.id, e);
                            item.finished = true;
                            failures += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
                    failures += 1;
                    continue;
                }
            };
            let ctx = PromptContext::new(db, &item.feature);
            match interpolate_feature(&prompt, Some(&ctx)) {
                Ok(p) => {
                    if args.verbose {
                        println!("[batch] --- prompt for {} ---\n{}\n", item.feature.id, p);
                    }
                    item.steps += 1;
                    round.push((idx, p));
                }
                Err(e) => {
                    eprintln!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
                    failures += 1;
                }
            }
        }
        if round.is_empty() {
            break;
        }

        // The only concurrent part: the agent calls themselves.
        let replies: Vec<(usize, Result<forge_agent::AgentRun, String>)> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = round
                    .iter()
                    .map(|(idx, prompt)| {
                        let vendor = &vendor;
                        let opts = forge_agent::InvokeOptions {
                            timeout: Duration::from_secs(args.timeout),
                            cwd: items[*idx].cwd.clone(),
                            sandbox: items[*idx].sandbox.clone(),
                        };
                        let idx = *idx;
                        let prompt = prompt.clone();
                        scope.spawn(move || (idx, forge_agent::invoke(vendor, &prompt, &opts)))
                    })
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });

        // Apply replies serially.
        for (idx, result) in replies {
            let id = items[idx].feature.id.clone();
            let exec_id = items[idx].exec_id.clone();
            // Serial on purpose, unlike the agent calls above: the import
            // writes packs and moves refs in one shared repository, and this
            // loop is where the batch already does its shared-state work.
            let mut import_failed = None;
            if items[idx].sandbox.is_some() {
                if let Some(cwd) = items[idx].cwd.clone() {
                    if let Err(e) = import_sandbox_work(&cwd) {
                        import_failed = Some(e);
                    }
                }
            }
            if let Some(e) = import_failed {
                // This feature is done for this run: its work never left the
                // container, so advancing the flow would prompt the next step
                // against a worktree that does not contain it.
                eprintln!("[batch] {} sandbox work did not come back: {}", id, e);
                items[idx].finished = true;
                failures += 1;
                continue;
            }
            let run = match result {
                Ok(run) if run.timed_out => {
                    eprintln!("[batch] {} timed out after {}s", id, args.timeout);
                    items[idx].finished = true;
                    failures += 1;
                    continue;
                }
                Ok(run) => run,
                Err(e) => {
                    eprintln!("[batch] {} vendor error: {}", id, e);
                    items[idx].finished = true;
                    failures += 1;
                    continue;
                }
            };
            let reply = redact_secrets(&run.reply, &redact_names);
            if args.verbose {
                println!(
                    "[batch] --- reply from {} ({:.1}s) ---\n{}",
                    id,
                    run.duration.as_secs_f64(),
                    reply
                );
            } else {
                println!(
                    "[batch] {} ({:.1}s): {}",
                    id,
                    run.duration.as_secs_f64(),
                    first_line(&reply, 80)
                );
            }
            match db.flow_advance(&exec_id, &reply) {
                Ok(Some(next)) => println!("[batch] {} -> {}", id, next),
                Ok(None) => {
                    println!("[batch] {} -> done", id);
                    items[idx].finished = true;
                }
                Err(e) => {
                    eprintln!("[batch] {} could not advance: {}", id, e);
                    items[idx].finished = true;
                    failures += 1;
                }
            }
        }
        // Persist after each round, and stop when it did not land: the manual
        // twin's comment applies unchanged here — an interrupted run stays
        // resumable only if the round it just paid for is on disk, and the
        // next round would be bought on top of a transcript nobody can resume.
        if let Err(e) = db.save(db_path) {
            eprintln!(
                "Failed to save: {} — this round's steps are in memory only, so the run \
                 stops rather than paying for another",
                e
            );
            return BatchReport {
                worked: items.into_iter().map(|i| i.feature.id).collect(),
                outcome: CommandOutcome::with_code(db.last_save_outcome().failure_exit_code()),
            };
        }
    }

    BatchReport {
        worked: items.into_iter().map(|i| i.feature.id).collect(),
        outcome: outcome_for(failures),
    }
}

/// Whether a round that hit `failures` per-feature problems did its job.
fn outcome_for(failures: usize) -> CommandOutcome {
    if failures == 0 {
        CommandOutcome::ok()
    } else {
        CommandOutcome::failed()
    }
}

/// Merge a feature if the forge says every gate passed, reporting either way.
///
/// The harness never decides readiness — it asks, and `forgectl merge-feature`
/// re-checks for itself, so neither a harness bug nor an agent's claims can
/// produce a merge the forge would refuse.
/// Returns false if the merge was attempted and did not happen, so the caller
/// can stop retrying: a feature the forge calls ready stays ready, and a merge
/// that keeps failing would otherwise be attempted every iteration. "Did not
/// happen" now includes a forge that refused, which used to come back as
/// success and put the id straight back in the queue for the next iteration.
fn merge_if_ready(db: &mut Database, db_path: &Path, forge: &str, id: &str) -> bool {
    let blockers = db.check_merge_ready(id);
    if !blockers.is_empty() {
        println!("[loop] {} not merge-ready: {}", id, blockers.join(", "));
        return true;
    }
    println!("[loop] {} is merge-ready", id);
    match merge_feature(forge, db_path, id) {
        Ok(msg) => {
            println!("[loop] {}", msg.trim());
            match Database::load(db_path) {
                Ok(fresh) => *db = fresh,
                Err(e) => eprintln!("Warning: could not reload after merge: {}", e),
            }
            true
        }
        Err(e) => {
            // stderr, because this line is the loop giving up on a feature and
            // the surrounding `[loop]` chatter is not.
            eprintln!("[loop] {} was not merged: {}", id, e);
            false
        }
    }
}

/// Ask the forge to merge a feature, and to clean up its now-dead worktree.
///
/// The forge owns merging: it re-checks readiness itself, so a harness bug
/// cannot talk it into merging something that is not ready.
///
/// **Two checks, not one.** The status is the contract — `merge-feature` exits
/// [`EXIT_REFUSED`] when it will not merge and [`EXIT_FAILED`] when the merge
/// itself broke. The announcement on stdout is checked as well, and that is
/// belt and braces on purpose: `--forge` names *a* binary, not this build, so
/// an older `forgectl` on `PATH` — one that still reports a refusal as exit 0
/// — must not be able to talk this loop into recording a merge that never
/// happened. That is exactly the shape this whole check is here to stop, and
/// it is not hypothetical: the previous version of this function trusted the
/// status alone, so `"slugify: NOT ready — checks-not-green"` came back as
/// `Ok` and the loop reloaded the plan as though a merge had landed.
fn merge_feature(forge: &str, db_path: &Path, feature_id: &str) -> Result<String, String> {
    let out = std::process::Command::new(forge)
        .args(["merge-feature", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        return Err(format!(
            "exit {}: {}",
            out.status.code().unwrap_or(-1),
            why_it_failed(&out.stderr, &stdout)
        ));
    }
    if !announces_a_merge(&stdout, feature_id) {
        return Err(format!(
            "{} exited 0 without reporting a merge of {}. Its output was: {}",
            forge,
            feature_id,
            stdout.trim()
        ));
    }
    // The branch is gone; its worktree would otherwise linger, and a stale
    // worktree makes the next ensure-worktree for that id ambiguous. Reported
    // and not returned: the merge has happened, and nothing about a worktree
    // that failed to go away can un-happen it — but the consequence this
    // comment names is one the next run meets, so somebody has to be told.
    if let Err(e) = cleanup_worktrees(forge, db_path) {
        eprintln!(
            "{} merged, but its worktree was not cleaned up: {}. The next \
             ensure-worktree for it may find two.",
            feature_id, e
        );
    }
    Ok(stdout)
}

/// Ask the forge to remove the worktrees of features that are done.
fn cleanup_worktrees(forge: &str, db_path: &Path) -> Result<(), String> {
    let out = std::process::Command::new(forge)
        .args(["cleanup-worktrees", "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    if out.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    Err(format!(
        "exit {}: {}",
        out.status.code().unwrap_or(-1),
        why_it_failed(&out.stderr, &stdout)
    ))
}

/// What the forge said about a subprocess that did not succeed.
///
/// stderr is where a refusal now goes, but "stderr is not empty" is useless as
/// a test for "the forge explained itself": `print_version_banner` writes one
/// line there on every single invocation. Reading that stream raw is how
/// `ensure-worktree failed: forgectl 0.1.0 (45477b3) · by superfield.co`
/// became the harness's account of a dirty trunk. The banner is dropped, and
/// only if nothing is left does this fall back to stdout — which is where an
/// older forge named by `--forge` put its reasons.
fn why_it_failed(stderr: &[u8], stdout: &str) -> String {
    let said: String = String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| !forge_core::is_version_banner(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if said.is_empty() {
        return stdout.trim().to_string();
    }
    said
}

/// Whether `merge-feature`'s output actually claims the merge happened.
///
/// It prints `Merged <id> (<branch>) into <trunk>. Branch deleted.` and prints
/// that line only after `git merge` returned successfully. Matching the line
/// rather than the whole blob keeps a refusal that merely *mentions* the word
/// from passing: `"<id>: NOT ready — ..."` does not start with `Merged`.
fn announces_a_merge(stdout: &str, feature_id: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.starts_with("Merged ") && line.contains(feature_id))
}

/// Ask the forge to create the feature's worktree if needed, and report its path.
///
/// Shelling out keeps `workctl` free of `forge-git`: worktree layout is the
/// forge's business, and the harness only needs the resulting directory.
fn ensure_worktree(forge: &str, db_path: &Path, feature_id: &str) -> Result<PathBuf, String> {
    let ensure = std::process::Command::new(forge)
        .args(["ensure-worktree", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    if !ensure.status.success() {
        return Err(format!(
            "forge ensure-worktree failed: {}",
            why_it_failed(&ensure.stderr, &String::from_utf8_lossy(&ensure.stdout))
        ));
    }

    let find = std::process::Command::new(forge)
        .args(["find-worktree", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    let out = String::from_utf8_lossy(&find.stdout);
    // `find-worktree` prints "<id>: <path>" or "<id>: no worktree found".
    let path = out
        .split_once(':')
        .map(|(_, p)| p.trim())
        .filter(|p| !p.is_empty() && *p != "no worktree found")
        .ok_or_else(|| {
            format!(
                "no worktree for {} after ensure ({})",
                feature_id,
                out.trim()
            )
        })?;

    let path = PathBuf::from(path);
    if !path.is_dir() {
        return Err(format!(
            "forge reported worktree {} but it is not a directory",
            path.display()
        ));
    }
    Ok(path)
}

/// Current unix time for the selectors' claim-lease checks. workctl has no
/// long-lived dispatch loop of its own comparable to forgectl's `run()` — each
/// selection point just asks for the current time on the spot.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Caller identity for claims, from `$FORGECTL_AGENT` — same env var and same
/// "unidentified" fallback forgectl's CLI uses, so a claim recorded by either
/// binary reads the same way.
///
/// Called once, at the command dispatcher, and the answer is threaded into
/// `run_work`/`run_loop` as an argument — the shape forgectl's own
/// `execute_command` already uses for its `agent` parameter. It used to be
/// called from inside those two functions instead, which made the ambient
/// environment an undeclared input to every test that drives them: with
/// `FORGECTL_AGENT` exported, `loop_claims_every_feature_it_dispatches_work_to`
/// and `work_claims_the_feature_it_selects_and_persists_it` both read back the
/// exported name where they asserted "unidentified" and failed. Since
/// `cargo test --workspace` is this repo's configured CI command, that turned
/// the merge gate red for anyone whose session had an agent identity — which
/// is precisely the setup the forgectl plugin tells operators to adopt.
///
/// Having the tests set `FORGECTL_AGENT` themselves was the alternative and it
/// loses twice: `std::env::set_var` is process-global, so it races the other
/// tests in the same binary running in parallel, and it would leave the
/// identity still arriving through a channel no caller declares.
fn caller_identity() -> String {
    std::env::var("FORGECTL_AGENT").unwrap_or_else(|_| "unidentified".to_string())
}

/// Record `caller` as holding `feature_id`, refreshing the lease, and advance
/// status to in-progress only if the feature hasn't started yet — mirrors
/// forgectl's own `claim_feature` exactly. Duplicated rather than shared:
/// forgectl's version is a private CLI-layer helper, not something
/// `forge-core` exposes, and workctl already duplicates `caller_identity`/
/// `now_secs` above for the same reason. `select_next`/`select_batch` only
/// *respect* other callers' claims here (see their call sites); without this,
/// nothing ever stamps one, so two concurrent `workctl` processes would still
/// both be handed — and both start agent work on — the same feature.
fn claim_feature(db: &mut Database, feature_id: &str, caller: &str, now: u64) {
    if let Some(f) = db.get_feature_mut(feature_id) {
        f.claimed_by = Some(caller.to_string());
        f.claimed_at = Some(now);
        if matches!(f.status, FeatureStatus::Proposed | FeatureStatus::Specced) {
            f.status = FeatureStatus::InProgress;
        }
    }
}

/// Ask the forge what to work on, run an agent through a flow against it, then
/// let the forge observe what actually happened.
///
/// Deliberately does **not** write feature status from the agent's reply. The
/// forge derives state from git and CI — deterministic checks — so a model
/// claiming "done" cannot move a feature. `--sync` shells out to the forge to
/// re-observe reality instead.
fn run_work(db: &mut Database, db_path: &Path, args: WorkArgs, caller: &str) -> CommandOutcome {
    if db.vendor_get(&args.vendor).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            args.vendor
        );
        return CommandOutcome::refused();
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return CommandOutcome::refused();
    }

    // Selection: explicit feature, else ask the forge.
    let feature_id = match args.feature {
        Some(id) => {
            if !db.features.contains_key(&id) {
                println!("Feature not found: {}", id);
                return CommandOutcome::refused();
            }
            id
        }
        None => match db.select_next(Some(caller), now_secs()) {
            Some(id) => id,
            None => {
                println!("The forge has nothing ready to work on.");
                println!("Try `forgectl idle-work` to see what would unblock it.");
                return CommandOutcome::ok();
            }
        },
    };

    let feature = db.features[&feature_id].clone();
    println!("=== work: {} ===", feature.id);
    println!("problem: {}", feature.problem);
    println!(
        "status:  {}  risk: {}  branch: {}",
        feature.status, feature.risk, feature.branch_name
    );
    if let Some(pos) = db.group_position(&feature.id) {
        println!("plan:    {}", pos);
    }
    println!("flow:    {}   vendor: {}", args.flow, args.vendor);

    if args.dry_run {
        // @skill: references are left unresolved here rather than actually run —
        // resolving means spawning a vendor for real, which a dry run must not do.
        // A dry run previews only — no agent runs, so claiming it would be a lie.
        println!("\n--- resolved first prompt (dry run; @skill: references not run) ---");
        match db.flow_get(&args.flow).and_then(|f| f.steps.first()) {
            Some(step) => {
                let ctx = PromptContext::new(db, &feature);
                match interpolate_feature(&step.prompt, Some(&ctx)) {
                    Ok(p) => println!("{}", p),
                    Err(e) => {
                        println!("Error: {}", e);
                        return CommandOutcome::failed();
                    }
                }
            }
            None => println!("(flow has no steps)"),
        }
        return CommandOutcome::ok();
    }

    // Claim and persist immediately, before the agent runs: a second
    // `workctl work` invocation racing to pick the same feature must see this
    // claim, and it only can if it's on disk before that other process's own
    // selection reads the file. This is the same window `select-next --claim`
    // closes for forgectl's own CLI, just from the harness side.
    claim_feature(db, &feature_id, caller, now_secs());
    if let Err(e) = db.save(db_path) {
        // Discarding this used to make the comment above a wish: the claim
        // closes the window only if it is on disk, so a save that failed left
        // two processes free to pick the same feature while this one carried
        // on as though it had reserved it.
        eprintln!("Could not claim {}: {}", feature_id, e);
        return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
    }
    // Re-read: claiming may have advanced status to in-progress, and the
    // agent's prompt context (`{{feature.status}}`) should see that, not the
    // stale snapshot taken before the claim.
    let feature = db.features[&feature_id].clone();

    // Feature work belongs in the feature's own checkout, not wherever the
    // harness was invoked. Without this, parallel features would trample one
    // working tree.
    let worktree = if args.worktree {
        match ensure_worktree(&args.forge, db_path, &feature.id) {
            Ok(path) => {
                println!("worktree: {}", path.display());
                Some(path)
            }
            Err(e) => {
                println!("Could not prepare a worktree for {}: {}", feature.id, e);
                return CommandOutcome::failed();
            }
        }
    } else {
        None
    };

    let sandbox = match sandbox_for(db, worktree.as_ref(), args.allow_unsandboxed) {
        Ok(s) => {
            if let Some(ref w) = s {
                println!(
                    "sandbox: {} ({})",
                    w.first().cloned().unwrap_or_default(),
                    sandbox_summary(&db.sandbox)
                );
            } else {
                println!("sandbox: NONE (--no-sandbox)");
            }
            s
        }
        Err(e) => {
            println!("Error: {}", e);
            return CommandOutcome::failed();
        }
    };

    let completed = run_flow_auto(
        db,
        db_path,
        &args.flow,
        &AutoOptions {
            sandbox,
            max_steps: args.max_steps,
            timeout: args.timeout,
            verbose: args.verbose,
            feature: Some(&feature),
            cwd: worktree.clone(),
            ..AutoOptions::new(&args.vendor)
        },
    );

    if args.sync {
        let synced = forge_sync(db, db_path, &args.forge, &feature.id);
        // The forge owns the file now; saving our copy would undo its work, so
        // this returns clean whatever happened — but it still carries both
        // verdicts, because a run that broke and then synced cleanly is not a
        // run that worked.
        return CommandOutcome::with_code(completed.then(synced).exit_code());
    }

    completed
}

/// Ask the forge to re-derive a feature's state from git and CI, then reload.
///
/// Shelling out keeps `workctl` free of `forge-git`/`forge-ci`: the harness asks
/// the forge to observe reality rather than asserting anything itself. The
/// reload matters — the forge rewrites the DB file, so a later save of our
/// in-memory copy would undo it.
/// Re-derive one feature's state from git and CI, by asking the forge.
///
/// Reports whether the refresh actually happened. The answer used to go
/// nowhere — a `sync-all` that exited non-zero was printed and the function
/// returned `()` — which mattered most in the loop, where the very next thing
/// it does is decide whether to merge, on a picture of the world it has just
/// failed to refresh.
fn forge_sync(db: &mut Database, db_path: &Path, forge: &str, feature_id: &str) -> CommandOutcome {
    println!("\n=== forge sync: {} ===", feature_id);
    let status = std::process::Command::new(forge)
        .args(["sync-all", feature_id, "--db"])
        .arg(db_path)
        .status();
    match status {
        Ok(s) if s.success() => match Database::load(db_path) {
            Ok(fresh) => {
                *db = fresh;
                if let Some(f) = db.features.get(feature_id) {
                    println!("now: status={} ci_green={}", f.status, f.ci_checks_green);
                }
                CommandOutcome::ok()
            }
            Err(e) => {
                // The forge wrote the store and this process cannot read what
                // it wrote, so every decision after this one is made against a
                // snapshot the forge has already superseded.
                eprintln!("Could not reload after sync: {}", e);
                CommandOutcome::failed()
            }
        },
        Ok(s) => {
            eprintln!(
                "Forge sync of {} exited with {}",
                feature_id,
                s.code().unwrap_or(-1)
            );
            CommandOutcome::failed()
        }
        Err(e) => {
            eprintln!("Could not run {}: {}", forge, e);
            CommandOutcome::failed()
        }
    }
}

// --- The autonomous loop ---

struct LoopArgs {
    vendor: String,
    flow: String,
    forge: String,
    /// Merge features the forge certifies as ready. Off by default: merging
    /// rewrites main, and that should be an explicit choice.
    merge: bool,
    max_iterations: u32,
    worktree: bool,
    max_steps: u32,
    timeout: u64,
    verbose: bool,
    /// Consecutive no-progress iterations on one feature before giving up on it.
    max_stalls: u32,
    /// How many features to work at once.
    parallel: usize,
    /// Run agents unconfined. Deliberate opt-out, never a fallback.
    allow_unsandboxed: bool,
}

/// A feature's observable state, used to tell progress from spinning.
///
/// Deliberately built from what the *forge* records — branch SHA and gate
/// verdicts — not from anything the agent said about itself.
#[derive(PartialEq, Eq)]
struct Progress {
    status: String,
    branch_sha: Option<String>,
    ci_green: bool,
    review: String,
}

fn progress_of(db: &Database, id: &str) -> Option<Progress> {
    let f = db.features.get(id)?;
    Some(Progress {
        status: f.status.to_string(),
        branch_sha: f.branch_sha.clone(),
        ci_green: f.ci_checks_green,
        review: f.review_verdict.to_string(),
    })
}

/// Repeatedly ask the forge for work and drive an agent through it.
///
/// Stops when the forge has nothing ready, the iteration budget is spent, or a
/// feature stalls: selected again and again with nothing the forge can observe
/// having changed. Without that last check the loop would happily burn tokens
/// re-attempting an impossible feature forever.
fn run_loop(db: &mut Database, db_path: &Path, args: LoopArgs, caller: &str) -> CommandOutcome {
    let args_ref = &args;
    if db.vendor_get(&args.vendor).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            args.vendor
        );
        return CommandOutcome::refused();
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return CommandOutcome::refused();
    }

    let mut stalls: HashMap<String, u32> = HashMap::new();
    let mut skip: HashSet<String> = HashSet::new();
    // Everything that went wrong along the way, folded. The loop keeps going
    // past most of it on purpose — one broken feature is not a reason to stop
    // working the rest — but the exit status has to carry it out.
    let mut trouble = CommandOutcome::ok();
    let mut reported_ready: HashSet<String> = HashSet::new();
    let mut iteration = 0;

    loop {
        if args.max_iterations > 0 && iteration >= args.max_iterations {
            println!(
                "\n=== stopped: reached --max-iterations {} ===",
                args.max_iterations
            );
            break;
        }
        iteration += 1;

        // Ask the forge what to do, skipping anything already given up on.
        //
        // select_next picks the primary; select_batch tops up with speculative
        // work. Both are needed: select_batch only considers features assigned
        // to a phase, so on its own it never picks up unphased work.
        // A feature the forge already considers ready has nothing left for an
        // agent to do. Selection does not know that — `select_next` scores by
        // phase and risk, not by merge readiness — so without this check a
        // finished feature stays selectable and the loop pays an agent to
        // redo work that is already done.
        let done_here = |db: &Database, id: &String| -> bool {
            !skip.contains(id) && db.check_merge_ready(id).is_empty()
        };

        let now = now_secs();
        let mut batch: Vec<String> = Vec::new();
        let mut finished: Vec<String> = Vec::new();
        if let Some(primary) = db
            .select_next(Some(caller), now)
            .filter(|id| !skip.contains(id))
        {
            if done_here(db, &primary) {
                finished.push(primary);
            } else {
                batch.push(primary);
            }
        }
        if args.parallel > 1 {
            // `select_batch` is `select_batch_with_skips(..).picks`: the
            // touchpoint refusals it recorded are dropped on the way out, so a
            // round that comes back short here says nothing about why. That is
            // a real gap in this loop's reporting, not a claim that the
            // narrowing does not happen — `forgectl select-batch` and `forgectl tick`
            // print a `SKIP <id>: <reason>` line off the same selection.
            for id in db.select_batch(Some(caller), now, args.parallel - 1) {
                if batch.len() >= args.parallel {
                    break;
                }
                if skip.contains(&id) || batch.contains(&id) || finished.contains(&id) {
                    continue;
                }
                if done_here(db, &id) {
                    finished.push(id);
                } else {
                    batch.push(id);
                }
            }
        }

        // Claim everything about to receive agent work this round, and persist
        // right away. Unlike select-batch's speculative candidates in
        // forgectl's own CLI (deliberately left open for whoever selects
        // them), every id in `batch` here is about to actually be dispatched
        // by *this* process via `run_batch` below — leaving them unclaimed
        // would let a second `workctl loop --parallel` process pick up the
        // same features mid-run.
        if !batch.is_empty() {
            for id in &batch {
                claim_feature(db, id, caller, now);
            }
            if let Err(e) = db.save(db_path) {
                // As in `run_work`: unclaimed features are features a second
                // `workctl loop --parallel` will pick up underneath this one.
                eprintln!("Could not claim this round's batch: {}", e);
                return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
            }
        }

        // Report them once rather than every iteration: with --merge they are
        // about to be merged anyway, and without it the user needs to know why
        // the loop is idle while features still look outstanding.
        for id in &finished {
            if !reported_ready.contains(id) {
                println!("[loop] {} is already ready; no agent work needed", id);
                reported_ready.insert(id.clone());
            }
        }

        // Merge anything that became ready without needing this round's work.
        if args.merge && !finished.is_empty() {
            for id in &finished {
                if !merge_if_ready(db, db_path, &args.forge, id) {
                    println!("[loop] giving up on {}: it is ready but will not merge", id);
                    skip.insert(id.clone());
                }
            }
            continue;
        }

        if batch.is_empty() {
            if !finished.is_empty() {
                println!(
                    "\n=== idle: {} feature(s) ready to merge, but --merge is off ===",
                    finished.len()
                );
                println!("Merge them with: forgectl merge-feature <id>");
            } else if skip.is_empty() {
                println!("\n=== idle: the forge has nothing ready ===");
            } else {
                println!(
                    "\n=== idle: nothing ready except {} stalled feature(s) ===",
                    skip.len()
                );
            }
            break;
        }

        println!(
            "\n########## iteration {} : {} ##########",
            iteration,
            batch.join(", ")
        );
        let before: Vec<Option<Progress>> = batch.iter().map(|id| progress_of(db, id)).collect();

        // The round's own verdict, folded into the loop's. Discarding it left
        // `loop --max-iterations 1` reporting success after a round in which
        // every agent failed to spawn — the only thing that could ever make
        // this command non-zero was a feature stalling `--max-stalls` times.
        let round = run_batch(db, db_path, args_ref, &batch);
        trouble = trouble.then(round.outcome);
        // A save this round could not make is not something the next round
        // recovers from: it is the same store, and the next round would buy
        // more work on top of a claim and a transcript that are not on disk.
        if matches!(
            round.outcome.exit_code(),
            forge_core::plan::EXIT_SAVE_REFUSED | forge_core::plan::EXIT_SAVE_FAILED
        ) {
            return trouble;
        }

        // Re-observe reality for everything worked this round. A feature whose
        // refresh failed is not merged on this pass: `check_merge_ready` would
        // be answering from the state this loop already knows is stale, and a
        // "ready" derived from it is the harness certifying its own guess.
        let mut stale: HashSet<String> = HashSet::new();
        // A feature the round could not even start is exactly as unrefreshed
        // as one whose sync failed: nothing observed it, so nothing may be
        // merged on the strength of what the loop already believed.
        for id in batch.iter().filter(|id| !round.worked.contains(id)) {
            stale.insert(id.clone());
        }
        for id in &round.worked {
            let synced = forge_sync(db, db_path, &args.forge, id);
            if !synced.succeeded() {
                eprintln!(
                    "[loop] {}: not merging on a state that would not refresh",
                    id
                );
                stale.insert(id.clone());
                // And it counts against the run. A loop asked to drive a
                // feature to a merge that then refuses to merge it, because it
                // could not tell what state the feature is in, has not done
                // what it was asked however quietly it stopped.
                trouble = trouble.then(synced);
            }
        }

        // Merge only what the forge certifies — the harness never second-guesses
        // that verdict, and never merges on the agent's say-so.
        if args.merge {
            for id in batch.iter().filter(|id| !stale.contains(*id)) {
                if !merge_if_ready(db, db_path, &args.forge, id) {
                    println!("[loop] giving up on {}: it is ready but will not merge", id);
                    skip.insert(id.clone());
                }
            }
        }

        // Did anything the forge can see actually change, per feature?
        for (id, before) in batch.iter().zip(before) {
            if before == progress_of(db, id) {
                let count = stalls.entry(id.clone()).or_insert(0);
                *count += 1;
                println!(
                    "[loop] no observable progress on {} ({}/{})",
                    id, count, args.max_stalls
                );
                if *count >= args.max_stalls {
                    println!(
                        "[loop] giving up on {} after {} stalled attempts",
                        id, count
                    );
                    skip.insert(id.clone());
                }
            } else {
                stalls.remove(id);
                println!("[loop] {} advanced", id);
            }
        }
    }

    if !skip.is_empty() {
        println!(
            "\nStalled features (skipped): {}",
            skip.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        println!("Inspect with: forgectl check-merge-ready <id>");
        // Non-zero, because the loop was asked to drive these to a merge and
        // stopped trying. A feature merely waiting on a gate is not in here:
        // `skip` only collects the ones whose agent run failed, whose merge
        // failed, or that hit --max-stalls without moving.
        return trouble.then(CommandOutcome::failed());
    }
    trouble
}

// --- Feature context interpolation ---
//
// This is the bridge between the two halves: the forge decides *what* to work
// on, and these placeholders carry that decision into the agent's prompt.

/// What a prompt can be filled in from: the feature, plus the forge's current
/// verdict on it.
///
/// The verdict is what turns a retry into a repair. Without it the loop
/// re-prompts a stalled feature with byte-identical text, and the agent never
/// learns that its last attempt failed or why.
pub struct PromptContext<'a> {
    pub feature: &'a Feature,
    /// Why the feature cannot merge right now; empty means it can.
    pub blockers: Vec<&'static str>,
}

impl<'a> PromptContext<'a> {
    fn new(db: &Database, feature: &'a Feature) -> Self {
        Self {
            blockers: db.check_merge_ready(&feature.id),
            feature,
        }
    }
}

/// Substitute `{{feature.*}}` placeholders in a prompt.
///
/// Returns an error naming any placeholder it cannot resolve. Leaving a literal
/// `{{feature.problem}}` in a prompt sent to an agent would silently produce
/// nonsense work, so an unknown or unbound placeholder must fail loudly.
fn interpolate_feature(prompt: &str, ctx: Option<&PromptContext>) -> Result<String, String> {
    if !prompt.contains("{{") {
        return Ok(prompt.to_string());
    }
    let Some(ctx) = ctx else {
        return Err("prompt uses {{feature.*}} but no feature is bound — \
                    pass --feature <id> or --select"
            .to_string());
    };

    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // Unclosed brace: emit the rest verbatim.
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let key = after[..end].trim();
        out.push_str(&resolve_feature_key(key, ctx)?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_feature_key(key: &str, ctx: &PromptContext) -> Result<String, String> {
    let f = ctx.feature;
    let value = match key {
        "feature.id" => f.id.clone(),
        "feature.problem" => f.problem.clone(),
        "feature.branch" => f.branch_name.clone(),
        "feature.status" => f.status.to_string(),
        "feature.kind" => f.kind.to_string(),
        "feature.risk" => f.risk.to_string(),
        "feature.handoff" => f.agent_handoff.clone(),
        "feature.criteria" => bullet_list(&f.acceptance_criteria),
        "feature.test_plan" => bullet_list(&f.test_plan),
        "feature.touchpoints" => bullet_list(&f.expected_touchpoints),
        "feature.test_surfaces" => bullet_list(&f.test_surfaces),
        "feature.dependencies" => bullet_list(&f.dependencies),

        // The forge's verdict. These are what let a retry differ from the first
        // attempt: what is still wrong, and what the tests actually said.
        "feature.blockers" => {
            if ctx.blockers.is_empty() {
                "(none — this feature is ready to merge)".to_string()
            } else {
                ctx.blockers
                    .iter()
                    .map(|b| format!("- {}", b))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "feature.ci_status" => if f.ci_checks_green {
            "passing"
        } else {
            "failing"
        }
        .to_string(),
        "feature.ci_output" => f
            .ci_output
            .clone()
            .unwrap_or_else(|| "(CI has not run yet)".to_string()),

        other => {
            return Err(format!(
                "unknown placeholder {{{{{}}}}}. Known: feature.id, .problem, .branch, .status, \
             .kind, .risk, .handoff, .criteria, .test_plan, .touchpoints, .test_surfaces, \
             .dependencies, .blockers, .ci_status, .ci_output",
                other
            ))
        }
    };
    Ok(value)
}

fn bullet_list(items: &[String]) -> String {
    if items.is_empty() {
        return "(none)".to_string();
    }
    items
        .iter()
        .map(|i| format!("- {}", i))
        .collect::<Vec<_>>()
        .join("\n")
}

/// First line of `s`, truncated, for single-line progress output.
fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    let has_more = s.lines().count() > 1;
    if line.chars().count() > max {
        let kept: String = line.chars().take(max).collect();
        format!("{}…", kept)
    } else if has_more {
        format!("{} …", line)
    } else {
        line.to_string()
    }
}

// --- Supervisor process tracking ---
//
// The supervisor runs in the foreground, so `status` and `stop` in another
// terminal need somewhere to look. We record the supervisor's own PID and its
// current vendor child's PID beside the plan store. The child PID is rewritten
// on every restart, so `stop` can take down both rather than orphaning the
// forge.

/// Path of the PID file for a given store, e.g. `.forgectl.plan.supervisor.pid`.
///
/// The store is a directory now, so this is a sibling of it rather than of a
/// file. Because `--db` still names the store, appending still lands the PID
/// file beside `ctl.plan` exactly where it used to land beside the old
/// single-file store — no change here, and none in the supervisor.
fn pid_file_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".supervisor.pid");
    PathBuf::from(name)
}

/// PIDs recorded for a running supervisor, each with the start time it had
/// when recorded — the identity check that keeps a stale record from
/// signaling whatever unrelated process the OS has since handed that PID to.
struct SupervisorPids {
    supervisor: u32,
    supervisor_started: Option<String>,
    vendor: Option<u32>,
    vendor_started: Option<String>,
}

/// Each line is `pid:started`, `started` empty when unavailable. A bare `pid`
/// with no colon (the pre-identity-check format) still parses: `splitn`
/// yields it whole as the first field either way.
fn write_pid_file(path: &Path, pids: &SupervisorPids) {
    let mut contents = format!(
        "{}:{}
",
        pids.supervisor,
        pids.supervisor_started.as_deref().unwrap_or("")
    );
    if let Some(vendor) = pids.vendor {
        contents.push_str(&format!(
            "{}:{}
",
            vendor,
            pids.vendor_started.as_deref().unwrap_or("")
        ));
    }
    if let Err(e) = std::fs::write(path, contents) {
        eprintln!("Warning: could not write {}: {}", path.display(), e);
    }
}

fn read_pid_file(path: &Path) -> Option<SupervisorPids> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut lines = contents.lines();

    let mut sup_parts = lines.next()?.trim().splitn(2, ':');
    let supervisor = sup_parts.next()?.parse().ok()?;
    let supervisor_started = sup_parts
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (vendor, vendor_started) = match lines.next() {
        Some(line) => {
            let mut parts = line.trim().splitn(2, ':');
            match parts.next().and_then(|p| p.parse().ok()) {
                Some(pid) => (
                    Some(pid),
                    parts.next().filter(|s| !s.is_empty()).map(str::to_string),
                ),
                None => (None, None),
            }
        }
        None => (None, None),
    };

    Some(SupervisorPids {
        supervisor,
        supervisor_started,
        vendor,
        vendor_started,
    })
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

/// A live PID's start time, as `ps` reports it — an opaque identity token,
/// not parsed into a real timestamp. Used only for exact-match comparison
/// against what was recorded when the PID was first tracked.
fn process_start_time(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Whether `pid` is both alive and still the process we recorded — not just
/// some unrelated process the OS has since handed the same PID to. A PID
/// space wraps around on a long-running host; `process_alive` alone cannot
/// tell "the process we tracked" from "a different process that happens to
/// have this number now".
///
/// `expected_started: None` means no start time was ever recorded (`ps` was
/// unavailable, or this is a pre-identity-check PID file) — identity can't be
/// verified in that case, so this falls back to the plain aliveness check
/// rather than refusing to ever signal a legitimately-tracked process.
fn process_matches(pid: u32, expected_started: Option<&str>) -> bool {
    if !process_alive(pid) {
        return false;
    }
    match expected_started {
        None => true,
        Some(expected) => process_start_time(pid).as_deref() == Some(expected),
    }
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

/// Signal `pid`'s whole process group rather than just `pid` — `forge-supervisor`
/// spawns the vendor into its own new group precisely so this can reap
/// anything it shelled out to (a CI command, say) instead of orphaning it.
/// `-<pid>` is POSIX for "the process group led by pid".
fn terminate_group(pid: u32) -> bool {
    // `--` is load-bearing: confirmed by hand that procps-ng's `kill` exits 0
    // and signals nothing for `kill -TERM -<pid>` without it — the pid's
    // leading `-` gets eaten by its own argument parser instead of being read
    // as "negative pid means process group". `kill -TERM -- -<pid>` works.
    std::process::Command::new("kill")
        .args(["-TERM", "--", &format!("-{}", pid)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Supervise the forge auto-loop, pointing it at the same DB file workctl uses.
fn run_supervised(
    mut config: forge_supervisor::SupervisorConfig,
    db_path: &Path,
    dry_run: bool,
) -> CommandOutcome {
    config.vendor_args.push("--db".to_string());
    config.vendor_args.push(db_path.display().to_string());

    let command_line = format!("{} {}", config.vendor_binary, config.vendor_args.join(" "));
    println!("=== workctl supervised run ===");
    println!("Command:        {}", command_line);
    println!("Max restarts:   {}", config.max_restarts);
    println!(
        "Initial backoff: {}s (cap {}s)",
        config.initial_backoff_secs, config.max_backoff_secs
    );
    if config.tick_timeout_secs == 0 {
        println!("Tick timeout:   disabled");
    } else {
        println!("Tick timeout:   {}s", config.tick_timeout_secs);
    }
    println!();

    if dry_run {
        println!("(dry run — not spawning)");
        return CommandOutcome::ok();
    }

    let pid_path = pid_file_path(db_path);
    let own_pid = std::process::id();
    let own_started = process_start_time(own_pid);
    write_pid_file(
        &pid_path,
        &SupervisorPids {
            supervisor: own_pid,
            supervisor_started: own_started.clone(),
            vendor: None,
            vendor_started: None,
        },
    );

    let mut supervisor = forge_supervisor::Supervisor::new(config);
    let result = supervisor.run(|event| match event {
        forge_supervisor::SupervisorEvent::Started { attempt, pid } => {
            write_pid_file(
                &pid_path,
                &SupervisorPids {
                    supervisor: own_pid,
                    supervisor_started: own_started.clone(),
                    vendor: Some(pid),
                    vendor_started: process_start_time(pid),
                },
            );
            if attempt == 0 {
                println!("[supervisor] starting forge (pid {})", pid);
            } else {
                println!(
                    "[supervisor] starting forge (restart {}, pid {})",
                    attempt, pid
                );
            }
        }
        forge_supervisor::SupervisorEvent::Exited { outcome, ran_for } => {
            let secs = ran_for.as_secs_f64();
            match outcome {
                forge_supervisor::RunOutcome::Success => {
                    println!("[supervisor] forge exited cleanly after {:.1}s", secs)
                }
                forge_supervisor::RunOutcome::Refused { code } => println!(
                    "[supervisor] forge refused with {} after {:.1}s — not a crash, so not restarted",
                    code, secs
                ),
                forge_supervisor::RunOutcome::Failed { code } => {
                    let code = code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_string());
                    println!("[supervisor] forge exited with {} after {:.1}s", code, secs);
                }
                forge_supervisor::RunOutcome::TimedOut => println!(
                    "[supervisor] forge exceeded tick timeout after {:.1}s — killed",
                    secs
                ),
                forge_supervisor::RunOutcome::MemoryLimitExceeded { rss_bytes } => println!(
                    "[supervisor] forge exceeded its memory limit ({:.0} MB) after {:.1}s — killed",
                    rss_bytes as f64 / (1024.0 * 1024.0),
                    secs
                ),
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

    // A supervisor that ran out of restarts and one that finished the work are
    // the two answers this command exists to give, and until now both of them
    // were exit 0 — so whatever runs `workctl run` learned nothing from it.
    match result {
        Ok(forge_supervisor::SupervisorOutcome::Completed) => {
            println!("\nForge run complete.");
            CommandOutcome::ok()
        }
        // A refusal is the vendor working correctly, so it is neither a
        // completed run nor a crash: the code it chose is handed straight
        // back, and nothing here dresses it up as an incident.
        Ok(forge_supervisor::SupervisorOutcome::Refused { code }) => {
            eprintln!("\nForge refused; nothing to restart until that changes.");
            CommandOutcome::with_code(code)
        }
        Ok(forge_supervisor::SupervisorOutcome::RestartsExhausted { restarts }) => {
            eprintln!(
                "\nForge failed {} times in a row; supervisor stopped.",
                restarts + 1
            );
            CommandOutcome::failed()
        }
        Err(e) => {
            eprintln!("\nSupervisor error: {}", e);
            CommandOutcome::failed()
        }
    }
}

fn execute_sandbox(db: &mut Database, command: SandboxCommands) -> CommandOutcome {
    match command {
        SandboxCommands::Set {
            image,
            docker_args,
            env,
            network,
            cpus,
            memory,
            pids,
        } => {
            // Storing a secret in the database would persist it in plaintext and
            // leak it to anyone who can read the file. Names only.
            if let Some(bad) = env.iter().find(|e| e.contains('=')) {
                println!("Error: --env takes a NAME, not NAME=value (got {:?}).", bad);
                println!(
                    "The host's value is forwarded at run time, so the secret is never stored."
                );
                println!("To set a literal value anyway: --arg=-e --arg={}", bad);
                return CommandOutcome::refused();
            }
            let candidate = forge_core::SandboxConfig {
                image,
                docker_args,
                env,
                network: network.unwrap_or_default(),
                cpus: cpus.unwrap_or_default(),
                memory: memory.unwrap_or_default(),
                pids: pids.unwrap_or_default(),
            };
            // A credential in a container that cannot reach anything is a
            // credential the agent can read for nothing. Refusing the pair
            // makes the operator say which of the two they actually meant,
            // rather than quietly forwarding a secret that never works.
            if !candidate.env.is_empty() && effective_network(&candidate) == "none" {
                println!(
                    "Error: --env {} with no network. The credential would reach the agent \
                     and reach nothing else.",
                    candidate.env.join(", ")
                );
                println!("Either drop the --env, or say --network bridge and accept that the");
                println!("agent can then reach the whole network with that credential.");
                return CommandOutcome::refused();
            }
            db.sandbox = candidate;
            println!("Sandbox image: {}", db.sandbox.image);
            println!("Confinement:   {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags:   {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            println!("\nThe image must contain the agent CLI. See docker/agent.Dockerfile");
            println!("for a reference image; you are expected to supply your own.");
            CommandOutcome::changed()
        }

        SandboxCommands::Show { workdir } => {
            if !db.sandbox.is_configured() {
                println!("No sandbox configured. Agents refuse to run without --no-sandbox.");
                println!("Set one up: workctl sandbox set --image <image-with-the-agent-cli>");
                return CommandOutcome::ok();
            }
            println!("Image:       {}", db.sandbox.image);
            println!("Confinement: {}", sandbox_summary(&db.sandbox));
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags: {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
                report_credential_exposure(&db.sandbox);
            }
            println!(
                "Git:         the shared git directory is never mounted; the container gets a \
                 copy, and what it commits is fetched back as a verified pack."
            );
            if let Some(dir) = workdir {
                match docker_wrapper(&db.sandbox, &dir) {
                    Ok(argv) => println!("\nFor {}:\n  {}", dir.display(), argv.join(" ")),
                    Err(e) => println!("\nCannot expand for {}: {}", dir.display(), e),
                }
            }
            CommandOutcome::ok()
        }

        SandboxCommands::Clear => {
            db.sandbox = forge_core::SandboxConfig::default();
            println!("Sandbox cleared. Agents now refuse to run without --no-sandbox.");
            CommandOutcome::changed()
        }
    }
}

fn execute_supervisor(db_path: &Path, command: SupervisorCommands) -> CommandOutcome {
    let pid_path = pid_file_path(db_path);
    let pids = read_pid_file(&pid_path);

    match command {
        SupervisorCommands::Status => {
            match pids {
                None => println!("No supervisor running (no {}).", pid_path.display()),
                Some(pids)
                    if !process_matches(pids.supervisor, pids.supervisor_started.as_deref()) =>
                {
                    if process_alive(pids.supervisor) {
                        println!(
                            "No supervisor running: pid {} is alive but is not the process that \
                             was recorded (a stale record, reused after that supervisor exited) \
                             — removing.",
                            pids.supervisor
                        );
                    } else {
                        println!("No supervisor running.");
                        println!(
                            "Stale PID file at {} (pid {} is gone) — removing.",
                            pid_path.display(),
                            pids.supervisor
                        );
                    }
                    let _ = std::fs::remove_file(&pid_path);
                }
                Some(pids) => {
                    println!("Supervisor running (pid {}).", pids.supervisor);
                    match pids.vendor {
                        Some(vendor) if process_matches(vendor, pids.vendor_started.as_deref()) => {
                            println!("Forge running (pid {}).", vendor)
                        }
                        Some(vendor) => println!(
                            "Forge not running (pid {} exited, or was reused by another process; \
                             supervisor may be backing off).",
                            vendor
                        ),
                        None => println!("Forge not started yet."),
                    }
                }
            }
            CommandOutcome::ok()
        }

        SupervisorCommands::Stop => {
            let Some(pids) = pids else {
                println!("No supervisor running (no {}).", pid_path.display());
                return CommandOutcome::ok();
            };
            if !process_matches(pids.supervisor, pids.supervisor_started.as_deref()) {
                if process_alive(pids.supervisor) {
                    println!(
                        "Not stopping: pid {} is alive but is not the supervisor that was \
                         recorded — refusing to signal an unrelated process. Removing the stale \
                         PID file.",
                        pids.supervisor
                    );
                } else {
                    println!("No supervisor running; removing stale PID file.");
                }
                let _ = std::fs::remove_file(&pid_path);
                return CommandOutcome::ok();
            }
            // Stop the forge first so killing the supervisor cannot orphan it.
            // Its whole process group, not just its own pid: forge-supervisor
            // spawns it into a new group specifically so a CI command it
            // shelled out to gets reaped too, rather than left running.
            if let Some(vendor) = pids.vendor {
                if process_matches(vendor, pids.vendor_started.as_deref())
                    && terminate_group(vendor)
                {
                    println!(
                        "Sent SIGTERM to forge (pid {}) and its process group.",
                        vendor
                    );
                } else if process_alive(vendor) {
                    println!(
                        "Not signaling forge pid {}: alive but not the process that was \
                         recorded.",
                        vendor
                    );
                }
            }
            if terminate(pids.supervisor) {
                println!("Sent SIGTERM to supervisor (pid {}).", pids.supervisor);
            } else {
                println!("Failed to signal supervisor (pid {}).", pids.supervisor);
            }
            CommandOutcome::failed()
        }
    }
}

fn main() {
    // Stderr, for the same reason forgectl does it: callers parse stdout.
    forge_core::print_version_banner("workctl", env!("CARGO_PKG_VERSION"));
    let cli = Cli::parse();
    let config = resolve_config(cli.db);
    let db_path = forge_core::config::plan_store_path(&config);
    // A missing store already loads as an empty database, so any error here
    // means the store exists and cannot be read. Continuing would hand back an
    // empty database that the next mutating command would save straight over
    // the top of the user's real one.
    let mut db = match Database::load_with_config(&db_path, config) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!(
                "Refusing to continue: proceeding would overwrite {} with an empty database.",
                db_path.display()
            );
            std::process::exit(1);
        }
    };

    let outcome = execute_command(&mut db, &db_path, cli.command);
    if outcome.is_dirty() {
        // The same arm, and the same fix, as `forgectl`'s own dispatch: the
        // command has reported what it did, and this is the only place that
        // can say whether any of it outlived the process. Printing and falling
        // off the end left the mutation in the memory of a process one
        // statement from exiting, and told every caller that checks status —
        // the plugin's commands, the supervisor, the shell scripts around
        // both binaries — that it had landed. `forge-core` owns the two codes
        // so `workctl` and `forgectl` cannot come to mean different things by
        // them.
        if let Err(e) = db.save(&db_path) {
            eprintln!("Failed to save: {}", e);
            std::process::exit(db.last_save_outcome().failure_exit_code());
        }
    }
    // After the save, never instead of it: work that landed is worth keeping
    // even when the command as a whole did not do what it was asked. Only once
    // it is on disk does the process admit the failure — and until now it
    // never did, so a `flow auto` that broke, a `loop` that gave up on every
    // feature and a supervisor that exhausted its restarts all exited 0.
    if !outcome.succeeded() {
        std::process::exit(outcome.exit_code());
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;

    /// The caller identity every test in this module drives `run_work` and
    /// `run_loop` with. Passed explicitly so the claims those functions stamp
    /// are the ones the test asked for rather than whatever `$FORGECTL_AGENT`
    /// happens to hold in the shell running the suite; it is deliberately not
    /// "unidentified", so a regression that reintroduced the environment read
    /// would show up as a mismatch rather than passing by coincidence on an
    /// unset variable.
    const TEST_CALLER: &str = "test-caller";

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

    /// A throwaway plan store for one test, plus the scratch directory that
    /// holds it.
    ///
    /// The store is a directory now, and a bootstrapped one is three paths
    /// rather than one file: the checkout `P`, the bare repo `P.git` beside
    /// it, and the `P.supervisor.pid` the supervisor writes. Putting all three
    /// inside one scratch directory is what lets a single `remove_dir_all`
    /// clean up after a test that bootstrapped a real git repository, and
    /// doing it from `Drop` is what makes it run even when an assertion
    /// panics first — which the hand-written cleanup line at the end of each
    /// of these tests never did.
    struct TempStore {
        dir: PathBuf,
    }

    impl TempStore {
        /// `name` must be unique across this test binary: every test in it
        /// shares one system temp directory and they run in parallel.
        fn new(name: &str) -> TempStore {
            let dir = std::env::temp_dir().join(format!("workctl-{}-{}", name, std::process::id()));
            // Cleared on the way in as well as on the way out: a run killed
            // mid-test would otherwise leave a half-built store, and the next
            // run of the same test would load somebody else's plan.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempStore { dir }
        }

        /// The store itself — what `--db` names, and what the first mutating
        /// save bootstraps into a plan repo.
        fn path(&self) -> PathBuf {
            self.dir.join("plan")
        }

        /// The scratch directory, for the fixtures a test needs alongside its
        /// store, such as a flow's YAML file.
        fn dir(&self) -> &Path {
            &self.dir
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Commits on the plan repo's own branch. The number an agent loop must
    /// never move.
    fn plan_commits(store: &Path) -> usize {
        forge_core::plan::git::output(
            &forge_core::plan::bare_dir(store),
            &["rev-list", "--count", forge_core::plan::PLAN_BRANCH],
        )
        .unwrap()
        .parse()
        .unwrap()
    }

    /// `git status --porcelain` inside the plan checkout: empty means nothing
    /// was even written into the tree, let alone staged.
    fn plan_status(store: &Path) -> String {
        forge_core::plan::git::output(store, &["status", "--porcelain"]).unwrap()
    }

    /// Five steps in a straight line, each handing off to the next by
    /// `default`. Long enough to watch the sidecar being rewritten between
    /// agent turns rather than only at the end of the run.
    const FIVE_STEP_FLOW_YAML: &str = r#"
name: five-step
steps:
  - id: s1
    prompt: "one"
    expect: text
    output: o1
    default: s2
  - id: s2
    prompt: "two"
    expect: text
    output: o2
    default: s3
  - id: s3
    prompt: "three"
    expect: text
    output: o3
    default: s4
  - id: s4
    prompt: "four"
    expect: text
    output: o4
    default: s5
  - id: s5
    prompt: "five"
    expect: text
    output: o5
"#;

    /// Two run steps, sequenced with `default:`. Nothing in it is a prompt, so
    /// nothing in it needs a vendor.
    const RUN_STEP_FLOW_YAML: &str = "\
name: gates
steps:
  - id: first
    run: echo one > one
    default: second
  - id: second
    run:
      - echo two > two
      - test -f one
";

    /// One prompt step, and nothing else. The control for the test below.
    const PROMPT_STEP_FLOW_YAML: &str = "\
name: ask
steps:
  - id: ask
    prompt: what broke?
    expect: text
";

    fn register_yaml(db: &mut Database, id: &str, yaml: &str) {
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow(id, &flow.name, None, yaml, steps);
    }

    /// Criterion 2's other half: workctl executes both kinds of step.
    ///
    /// The run half is proved by a flow of nothing but `run:` steps running to
    /// completion against a database with **no vendor registered at all** — the
    /// engine resolves a vendor only on the prompt path, so a run step that
    /// went down it would come back "vendor not found" instead of finishing.
    /// The prompt half is the control in the same test, on the same empty
    /// vendor table: it *does* come back "vendor not found", which is what
    /// stops the first half from meaning "this engine never needs a vendor".
    #[test]
    fn workctl_executes_run_steps_with_no_vendor_and_still_needs_one_for_prompts() {
        let store = TempStore::new("run-steps");
        let db_path = store.path();
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();

        let mut db = Database::new();
        register_yaml(&mut db, "gates", RUN_STEP_FLOW_YAML);
        register_yaml(&mut db, "ask", PROMPT_STEP_FLOW_YAML);
        assert!(
            db.vendors.is_empty(),
            "the whole test rests on there being no vendor to find"
        );

        let cfg = RunConfig {
            max_steps: 10,
            cwd: Some(work.clone()),
            ..RunConfig::default()
        };

        let exec_id = db.flow_start("gates").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg)
            .expect("a flow of run steps must not need a vendor");

        // The commands ran, in the directory the config pointed them at, and in
        // order: `test -f one` in the second step only passes if the first step
        // really wrote the file.
        assert!(work.join("one").exists(), "the first step's command ran");
        assert!(work.join("two").exists(), "the second step's command ran");

        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.done, "the execution finished");
        assert_eq!(exec.state.executed.len(), 2, "both steps were recorded");
        assert_eq!(exec.state.executed[0].step_id, "first");
        assert_eq!(exec.state.executed[1].step_id, "second");
        for done in &exec.state.executed {
            assert_eq!(
                done.conclusion,
                forge_core::StepConclusion::Success,
                "step {} concluded {:?}",
                done.step_id,
                done.conclusion
            );
        }

        // The control: a prompt step on the same engine and the same empty
        // vendor table is refused for want of a vendor.
        let ask_id = db.flow_start("ask").unwrap();
        let err = flow_engine::run_flow_to_completion(&mut db, &db_path, &ask_id, &ask_id, &cfg)
            .expect_err("a prompt step has nothing to run it");
        assert!(
            err.to_string().contains("vendor not found"),
            "a prompt step must still go to a vendor: {}",
            err
        );
    }

    fn register_five_step_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(FIVE_STEP_FLOW_YAML).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow("five-step", &flow.name, None, FIVE_STEP_FLOW_YAML, steps);
    }

    fn register_test_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(TEST_FLOW_YAML).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow("test-flow", &flow.name, None, TEST_FLOW_YAML, steps);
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
        let store = TempStore::new("flow-integration");
        let db_path = store.path();

        let yaml_path = store.dir().join("test-flow.yaml");
        std::fs::write(&yaml_path, TEST_FLOW_YAML).unwrap();

        // Register the flow and persist, as a first process would.
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Register {
                    id: "test-flow".to_string(),
                    file: yaml_path,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A second invocation loads that DB from disk and starts the flow.
        let mut db = Database::load(&db_path).unwrap();
        assert!(db.flow_get("test-flow").is_some());
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Start {
                    id: "test-flow".to_string(),
                    vendor: None,
                    start: StartArgs::none(),
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A third invocation advances the execution to completion.
        let mut db = Database::load(&db_path).unwrap();
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Advance {
                    id: exec_id.clone(),
                    response: r#"{"novel": true}"#.to_string(),
                    vendor: None,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(
            db.flow_executions[&exec_id].state.current_step,
            "deep-research"
        );

        let _ = std::fs::remove_file(&db_path);
    }

    // --- Vendors and automatic flow execution ---

    /// A stand-in agent CLI: echoes a canned reply, ignoring the prompt.
    ///
    /// Registered with stdin delivery because it does not interpolate the
    /// prompt at all — `echo` simply ignores what arrives on stdin.
    fn echo_vendor(db: &mut Database, id: &str, reply: &str) {
        db.vendor_register(
            id,
            "echo",
            vec![reply.to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
    }

    #[test]
    fn vendor_register_requires_a_prompt_placeholder_for_arg_delivery() {
        let mut db = Database::new();
        let err = db
            .vendor_register(
                "bad",
                "echo",
                vec!["--flag".into()],
                PromptDelivery::Arg,
                VendorOutput::Text,
                None,
            )
            .unwrap_err();
        assert!(err.contains("{prompt}"), "got: {}", err);

        // Stdin delivery has no such requirement.
        assert!(db
            .vendor_register(
                "ok",
                "cat",
                vec![],
                PromptDelivery::Stdin,
                VendorOutput::Text,
                None
            )
            .is_ok());
    }

    #[test]
    fn vendor_register_rejects_duplicates_and_delete_round_trips() {
        let mut db = Database::new();
        echo_vendor(&mut db, "v", "hi");
        assert!(db
            .vendor_register(
                "v",
                "echo",
                vec!["{prompt}".into()],
                PromptDelivery::Arg,
                VendorOutput::Text,
                None
            )
            .is_err());
        assert!(db.vendor_delete("v").is_ok());
        assert!(db.vendor_get("v").is_none());
        assert!(db.vendor_delete("v").is_err());
    }

    #[test]
    fn every_preset_registers_cleanly() {
        for preset in forge_agent::presets::PRESETS {
            let mut db = Database::new();
            let result = db.vendor_register(
                preset.id,
                preset.binary,
                preset.args(),
                preset.prompt_delivery,
                preset.output(),
                preset.error_field(),
            );
            assert!(
                result.is_ok(),
                "preset {} failed to register: {:?}",
                preset.id,
                result
            );
        }
    }

    /// `--usage-tokens-field`/`--usage-cost-field` are what let `vendor
    /// register` actually feed a flow's budget (see flow_engine's
    /// Database::flow_check_budget/flow_record_spend) — before this, only
    /// `Database::vendor_set_usage_fields` reached them, and no CLI command
    /// called it, so a configured budget was enforced but never actually
    /// tripped for any vendor registered through the CLI.
    #[test]
    fn vendor_register_cli_wires_usage_fields() {
        let mut db = Database::new();
        let dirty = execute_vendor(
            &mut db,
            VendorCommands::Register {
                id: "v".to_string(),
                binary: "echo".to_string(),
                args: vec!["hi".into()],
                prompt_via: PromptVia::Stdin,
                output: OutputMode::Json,
                json_field: "result".to_string(),
                error_field: None,
                usage_tokens_field: Some("tokens".to_string()),
                usage_cost_field: Some("cost_usd".to_string()),
            },
        )
        .is_dirty();
        assert!(dirty);
        let v = db.vendor_get("v").unwrap();
        assert_eq!(v.usage_tokens_field, Some("tokens".to_string()));
        assert_eq!(v.usage_cost_field, Some("cost_usd".to_string()));
    }

    #[test]
    fn vendor_preset_install_wires_claudes_cost_field() {
        let mut db = Database::new();
        let _ = execute_vendor(
            &mut db,
            VendorCommands::Preset {
                id: Some("claude".to_string()),
                as_id: None,
            },
        );
        let v = db.vendor_get("claude").unwrap();
        assert_eq!(v.usage_cost_field, Some("total_cost_usd".to_string()),
            "the claude preset's -p --output-format json envelope exposes a top-level total_cost_usd");
    }

    #[test]
    fn vendors_survive_a_save_load_cycle() {
        let store = TempStore::new("vendor-persist-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.vendor_register(
            "claude",
            "claude",
            vec!["-p".into(), "{prompt}".into()],
            PromptDelivery::Arg,
            VendorOutput::JsonField("result".into()),
            Some("is_error".into()),
        )
        .unwrap();
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        let v = loaded.vendor_get("claude").unwrap();
        assert_eq!(v.binary, "claude");
        assert_eq!(v.prompt_delivery, PromptDelivery::Arg);
        assert_eq!(v.output, VendorOutput::JsonField("result".into()));
    }

    #[test]
    fn flow_auto_rejects_an_unknown_vendor() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let dirty = run_flow_auto(
            &mut db,
            Path::new("unused.plan"),
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 10,
                ..AutoOptions::new("nope")
            },
        )
        .is_dirty();
        assert!(!dirty);
        assert!(
            db.flow_executions.is_empty(),
            "should not start an execution it cannot drive"
        );
    }

    /// The payoff: a flow runs to completion with no human in the loop.
    #[test]
    fn flow_auto_drives_a_flow_to_completion() {
        let store = TempStore::new("flow-auto-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        // The first step expects JSON; a reply of {"novel": true} routes to
        // deep-research, whose text reply then ends the flow.
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "flow should have completed");
        assert_eq!(exec.state.executed.len(), 2, "classify then deep-research");
        assert_eq!(exec.state.executed[0].step_id, "classify");
        assert_eq!(exec.state.executed[1].step_id, "deep-research");

        // Saved after each step, so the finished run is on disk.
        let loaded = Database::load(&db_path).unwrap();
        assert!(loaded.flow_executions.values().next().unwrap().state.done);
    }

    /// A vendor that answers `ok`, and — before it does — records how large
    /// `local.json` is at that instant. One line per agent turn, written by
    /// the agent itself, so the test can see the sidecar between steps rather
    /// than only after the run.
    fn witness_vendor(db: &mut Database, id: &str, local: &Path, witness: &Path) {
        let script = format!(
            "cat >/dev/null; wc -c < {} >> {}; echo ok",
            local.display(),
            witness.display()
        );
        db.vendor_register(
            id,
            "sh",
            vec!["-c".to_string(), script],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
    }

    /// The property that lets an agent loop run for hours against a
    /// git-backed plan: runtime state is a sidecar in the bare repo's git
    /// directory, so each of the engine's save-after-every-turn calls
    /// rewrites `local.json` and none of them stages or commits anything.
    /// If this goes red, `workctl loop` starts producing a commit per agent
    /// step — and every one of them over files a human may be mid-edit.
    #[test]
    fn a_flow_executing_five_steps_writes_local_json_and_commits_nothing() {
        let store = TempStore::new("flow-local-json-test");
        let db_path = store.path();
        let local = forge_core::plan::sidecar::local_path(&db_path);
        let witness = store.dir().join("witness.txt");

        let mut db = Database::new();
        register_five_step_flow(&mut db);
        witness_vendor(&mut db, "fake", &local, &witness);
        // Bootstrap the store and commit the plan itself first, so "commits
        // nothing" has a number to be measured against — and so `local.json`
        // exists for the first agent turn to weigh.
        db.save(&db_path).unwrap();
        let before = plan_commits(&db_path);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "five-step",
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "the flow should have run to the end");
        assert_eq!(exec.state.executed.len(), 5, "five agent turns");

        // Five observations by the agent plus the test's own reading at the
        // end, each strictly larger than the one before it: the sidecar was
        // rewritten between every step, not once when the run finished.
        let sizes: Vec<u64> = std::fs::read_to_string(&witness)
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(sizes.len(), 5, "one observation per agent turn");
        let mut growth = sizes.clone();
        growth.push(std::fs::metadata(&local).unwrap().len());
        assert!(
            growth.windows(2).all(|w| w[0] < w[1]),
            "local.json must be rewritten on every step, sizes were {:?}",
            growth
        );

        // ...and the plan repo never noticed any of it.
        assert_eq!(
            plan_commits(&db_path),
            before,
            "an agent step must never produce a commit"
        );
        assert_eq!(
            plan_status(&db_path),
            "",
            "an agent step must not even write into the checkout"
        );

        // Durable all the same, which is the reason the engine saves at all.
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(
            loaded
                .flow_executions
                .values()
                .next()
                .unwrap()
                .state
                .executed
                .len(),
            5
        );
    }

    #[test]
    fn flow_auto_stops_at_the_max_steps_guard() {
        let store = TempStore::new("flow-auto-guard-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        // One step only: the flow needs two, so it must stop unfinished.
        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 1,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        let exec = db.flow_executions.values().next().unwrap();
        assert!(!exec.state.done, "should have stopped before completing");
        assert_eq!(exec.state.executed.len(), 1);
    }

    /// An interrupted run must be resumable by passing the execution id back in.
    #[test]
    fn flow_auto_resumes_an_existing_execution() {
        let store = TempStore::new("flow-auto-resume-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 1,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert!(!db.flow_executions[&exec_id].state.done);

        // Resume by execution id rather than flow id — no second execution.
        let _ = run_flow_auto(
            &mut db,
            &db_path,
            &exec_id,
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "resuming must not start a new execution"
        );
        assert!(db.flow_executions[&exec_id].state.done);
    }

    /// A reply that does not fit the step must fail loudly, not be swallowed.
    #[test]
    fn flow_auto_reports_a_reply_the_step_cannot_use() {
        let store = TempStore::new("flow-auto-badreply-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        // First step expects JSON; this vendor returns prose.
        echo_vendor(&mut db, "fake", "I am not JSON");

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(!dirty, "a reply the step cannot parse is a failure");
        let exec = db.flow_executions.values().next().unwrap();
        assert!(!exec.state.done);
        assert!(
            exec.state.executed.is_empty(),
            "the bad step must not be recorded as executed"
        );
    }

    // --- Skills are just flows: @skill: nesting, budget, and rewriting ---

    fn single_step_flow(
        db: &mut Database,
        id: &str,
        prompt: &str,
        output: &str,
        vendor: Option<&str>,
    ) {
        let vendor_line = vendor
            .map(|v| format!("vendor: {}\n", v))
            .unwrap_or_default();
        let yaml = format!(
            "name: {id}\n{vendor_line}steps:\n  - id: only\n    prompt: \"{prompt}\"\n    expect: text\n    output: {output}\n",
            id = id, vendor_line = vendor_line, prompt = prompt, output = output,
        );
        let flow = forge_flow::parse_flow_yaml(&yaml).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow(id, &flow.name, flow.vendor, &yaml, steps);
    }

    fn test_run_config(vendor: &str) -> RunConfig {
        RunConfig {
            vendor_id: vendor.to_string(),
            sandbox: None,
            timeout: 30,
            verbose: false,
            max_steps: 10,
            cwd: None,
            target: None,
        }
    }

    #[test]
    fn nested_skill_reference_runs_the_referenced_flow_and_splices_its_output() {
        let store = TempStore::new("nested-skill-test");
        let db_path = store.path();

        let mut db = Database::new();
        // "inner" is referenced as @skill:inner from "outer"'s only step.
        single_step_flow(&mut db, "inner", "give me a fact", "fact", None);
        single_step_flow(&mut db, "outer", "Use this: @skill:inner", "report", None);
        echo_vendor(&mut db, "fake", "the sky is blue");

        let exec_id = db.flow_start("outer").unwrap();
        flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .unwrap();

        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(
            db.flow_executions.len(),
            2,
            "the nested flow gets its own execution"
        );
        let inner_exec = db
            .flow_executions
            .iter()
            .find(|(id, _)| *id != &exec_id)
            .unwrap()
            .1;
        assert_eq!(inner_exec.flow_id, "inner");
        assert!(inner_exec.state.done);
    }

    /// The explicit proof of the "no cycle limit" decision: an execution's own
    /// steps can branch back to an earlier step indefinitely — nothing about
    /// the step graph itself is refused for looping — and it terminates via
    /// the budget, not a structural cap on iterations.
    #[test]
    fn branch_loop_within_one_execution_runs_until_budget_exhausted() {
        let store = TempStore::new("branch-loop-budget-test");
        let db_path = store.path();

        let mut db = Database::new();
        let yaml = "name: loop\nsteps:\n  - id: iterate\n    prompt: \"go\"\n    expect: json\n    branches:\n      - condition: \".again == true\"\n        goto: iterate\n    output: last\n";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow("loop", &flow.name, None, yaml, steps);
        // Always routes back to "iterate" and reports 5 tokens spent per call.
        db.vendor_register(
            "fake",
            "echo",
            vec![r#"{"again": true, "tokens": 5}"#.to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.vendor_set_usage_fields("fake", Some("tokens".to_string()), None)
            .unwrap();

        let exec_id = db
            .flow_start_with_options(
                "loop",
                StartOptions {
                    budget: Some(Budget {
                        max_tokens: Some(12),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        let result = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        );
        assert!(
            result.is_ok(),
            "a budget halt is not an Err: {:?}",
            result.err()
        );
        let exec = &db.flow_executions[&exec_id];
        assert!(
            matches!(exec.halted, Some(forge_core::HaltReason::BudgetExhausted)),
            "expected BudgetExhausted, got {:?}",
            exec.halted
        );
        assert!(
            exec.state.executed.len() > 1,
            "must have actually iterated before halting, not stopped on step one"
        );
        assert!(exec.spend.tokens >= 12);
    }

    /// `@skill:` nesting has no product-level cycle/depth limit either, but
    /// unlike a within-execution branch loop, a flow whose *entire* prompt is
    /// a self-reference can never complete a vendor call at any depth before
    /// resolving deeper — so budget (which only accrues from completed vendor
    /// calls) cannot be what stops it. The purely technical depth
    /// safety-valve (MAX_RESOLVE_DEPTH) is what prevents a stack overflow in
    /// that specific degenerate shape; this is a documented limitation, not a
    /// silent hang.
    #[test]
    fn skill_self_reference_with_no_preceding_vendor_call_is_bounded_by_the_depth_safety_valve() {
        let store = TempStore::new("skill-self-ref-depth-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "loopy", "@skill:loopy", "out", None);
        echo_vendor(&mut db, "fake", "ok");

        let exec_id = db.flow_start("loopy").unwrap();
        let result = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        );
        let err = result.unwrap_err();
        assert!(matches!(err, flow_engine::RunError::Other(_)));
        assert!(err.to_string().contains("nesting exceeded"), "got: {}", err);
    }

    /// A plain `str::replace("@skill:review", output)` would also corrupt
    /// `@skill:review-v2` (which contains `@skill:review` as a substring) —
    /// this proves detection and substitution both operate on whole tokens.
    #[test]
    fn nested_skill_reference_does_not_corrupt_a_longer_sibling_id() {
        let store = TempStore::new("skill-prefix-collision-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "review", "give a fact", "out", Some("v-review"));
        single_step_flow(
            &mut db,
            "review-v2",
            "give a newer fact",
            "out",
            Some("v-review-v2"),
        );
        echo_vendor(&mut db, "v-review", "REVIEW-OUTPUT");
        echo_vendor(&mut db, "v-review-v2", "REVIEWV2-OUTPUT");
        single_step_flow(&mut db, "root", "unused", "x", None);
        let root_exec = db.flow_start("root").unwrap();

        let resolved = flow_engine::resolve_flow_references(
            &mut db,
            &db_path,
            "use @skill:review-v2 here",
            &root_exec,
            &test_run_config("v-review-v2"),
        )
        .unwrap();
        assert_eq!(resolved, "use REVIEWV2-OUTPUT here", "got: {}", resolved);

        let resolved = flow_engine::resolve_flow_references(
            &mut db,
            &db_path,
            "both: @skill:review and @skill:review-v2",
            &root_exec,
            &test_run_config("v-review"),
        )
        .unwrap();
        assert_eq!(
            resolved, "both: REVIEW-OUTPUT and REVIEWV2-OUTPUT",
            "got: {}",
            resolved
        );
    }

    /// A spin-check consulted right after the step that finishes a flow would
    /// be judging a now-static, completed transcript — a plausible "not
    /// progressing" verdict on a run that actually succeeded. It must not run
    /// on that step at all.
    #[test]
    fn spin_check_does_not_run_after_the_completing_step() {
        let store = TempStore::new("spin-check-completion-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "f", "do it", "out", None);
        echo_vendor(&mut db, "fake", "done");
        // Would report "not progressing" if ever consulted — proving it isn't.
        echo_vendor(
            &mut db,
            "judge",
            r#"{"progressing": false, "reason": "looks finished, therefore stuck"}"#,
        );

        let exec_id = db
            .flow_start_with_options(
                "f",
                StartOptions {
                    spin_check: Some(SpinCheckConfig {
                        vendor_id: "judge".to_string(),
                        every_n_steps: 1,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .unwrap();

        let exec = &db.flow_executions[&exec_id];
        assert!(
            exec.state.done,
            "the single step should have completed the flow"
        );
        assert!(exec.halted.is_none(),
            "a spin-check after the completing step must not retroactively halt a successful run: {:?}", exec.halted);
    }

    /// Mirrors the "unknown {{feature.*}} placeholder is a hard error" rule
    /// (`resolve_feature_key`) — an unrecognized `{{target.*}}` key must abort
    /// before the agent is spawned and before anything is applied, not ship
    /// the literal placeholder text as a prompt.
    #[test]
    fn interpolate_target_rejects_an_unknown_placeholder() {
        let store = TempStore::new("target-placeholder-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        echo_vendor(&mut db, "fake", "irrelevant");
        single_step_flow(
            &mut db,
            "meta",
            "Rewrite based on {{target.bogus}}",
            "revised_yaml",
            None,
        );

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.versions.len(),
            1,
            "an unknown {{target.*}} placeholder must abort before anything is applied"
        );
    }

    #[test]
    fn apply_to_writes_a_live_version_by_default() {
        let store = TempStore::new("apply-live-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        let revised_yaml =
            "name: target\nsteps:\n  - id: only\n    prompt: \"revised\"\n    expect: text\n";
        echo_vendor(&mut db, "fake", revised_yaml);
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.live_version, 2,
            "the rewrite must land as a new live version"
        );
        assert!(target.raw_yaml.contains("revised"));
    }

    #[test]
    fn apply_to_with_draft_lands_pending_not_live() {
        let store = TempStore::new("apply-draft-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        let revised_yaml =
            "name: target\nsteps:\n  - id: only\n    prompt: \"revised\"\n    expect: text\n";
        echo_vendor(&mut db, "fake", revised_yaml);
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    apply_draft: true,
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(target.live_version, 1, "a draft must not become live");
        assert_eq!(target.versions.len(), 2);
        assert_eq!(
            target.versions[1].status,
            forge_core::VersionStatus::Pending
        );
    }

    #[test]
    fn apply_to_rejects_and_writes_nothing_on_invalid_yaml_output() {
        let store = TempStore::new("apply-invalid-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        echo_vendor(&mut db, "fake", "not valid flow yaml at all: [[[");
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let outcome = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.live_version, 1,
            "nothing should be written on a parse failure"
        );
        assert_eq!(target.versions.len(), 1);
        // And nothing written is the whole of what `--apply-to` was asked for,
        // so the status says so rather than reporting a rewrite that is not
        // there.
        assert!(
            !outcome.succeeded(),
            "an apply that did not happen is not a successful run"
        );
        assert!(
            outcome.is_dirty(),
            "the execution's own record still has to reach the disk"
        );
    }

    #[test]
    fn flow_feedback_cli_records_outcome_and_note() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Feedback {
                    id: exec_id.clone(),
                    outcome: OutcomeArg::Bad,
                    note: "did not work".to_string(),
                    by: Some("lucas".to_string()),
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        let fb = db.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Failure);
        assert_eq!(fb.note, "did not work");
    }

    #[test]
    fn flow_approve_and_rollback_cli() {
        let mut db = Database::new();
        single_step_flow(&mut db, "f", "v1", "x", None);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![],
            forge_core::NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Approve {
                    id: "f".to_string(),
                    version: 2,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.flow_get("f").unwrap().live_version, 2);

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Rollback {
                    id: "f".to_string(),
                    version: 1,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.flow_get("f").unwrap().live_version, 1);
    }

    #[test]
    fn flow_auto_surfaces_a_vendor_that_fails() {
        let store = TempStore::new("flow-auto-vendorfail-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "sh",
            vec!["-c".into(), "exit 7".into()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                ..AutoOptions::new("broken")
            },
        );
        let exec = db.flow_executions.values().next().unwrap();
        assert!(
            !exec.state.done,
            "a failing vendor must not complete the flow"
        );
        assert!(exec.state.executed.is_empty());
    }

    // --- The forge/harness bridge ---

    fn work_feature() -> Feature {
        Feature {
            archived_at: None,
            id: "auth".to_string(),
            problem: "users cannot log in".to_string(),
            branch_name: "feature/auth".to_string(),
            status: forge_core::FeatureStatus::Specced,
            acceptance_criteria: vec!["login works".into(), "logout works".into()],
            test_plan: vec!["integration test".into()],
            agent_handoff: "start with the session store".to_string(),
            dependencies: vec!["scout".into()],
            parallel_safe: false,
            parallel_group: None,
            kind: forge_core::FeatureKind::Feature,
            risk: 7,
            expected_touchpoints: vec!["src/auth.rs".into()],
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: forge_core::GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    #[test]
    fn interpolation_binds_the_forge_decision_into_the_prompt() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature(
            "Work on {{feature.id}} (risk {{feature.risk}}) on branch {{feature.branch}}.\n\
             Problem: {{feature.problem}}\nHandoff: {{feature.handoff}}",
            Some(&ctx),
        )
        .unwrap();
        assert!(out.contains("Work on auth (risk 7) on branch feature/auth."));
        assert!(out.contains("Problem: users cannot log in"));
        assert!(out.contains("Handoff: start with the session store"));
        assert!(
            !out.contains("{{"),
            "no placeholder should survive: {}",
            out
        );
    }

    /// The point of the feedback loop: a retry prompt can say what is still
    /// wrong and what the tests actually printed, so the agent repairs its work
    /// instead of repeating it.
    #[test]
    fn interpolation_exposes_the_forge_verdict() {
        let mut f = work_feature();
        f.ci_checks_green = false;
        f.ci_output = Some("FAILED test_login: expected 200, got 500".to_string());
        let ctx = PromptContext {
            feature: &f,
            blockers: vec!["checks-not-green", "branch-behind"],
        };

        let out = interpolate_feature(
            "CI is {{feature.ci_status}}.\nStill blocking:\n{{feature.blockers}}\n\nOutput:\n{{feature.ci_output}}",
            Some(&ctx),
        ).unwrap();

        assert!(out.contains("CI is failing"));
        assert!(out.contains("- checks-not-green"));
        assert!(out.contains("- branch-behind"));
        assert!(
            out.contains("expected 200, got 500"),
            "the agent must see what failed: {}",
            out
        );
    }

    #[test]
    fn interpolation_says_so_when_nothing_is_blocking() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.blockers}}", Some(&ctx)).unwrap();
        assert!(out.contains("ready to merge"), "got: {}", out);
    }

    /// Before CI has run there is nothing to report, and the prompt should say
    /// that rather than render an empty gap the agent has to interpret.
    #[test]
    fn interpolation_reports_absent_ci_output_explicitly() {
        let mut f = work_feature();
        f.ci_output = None;
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.ci_output}}", Some(&ctx)).unwrap();
        assert_eq!(out, "(CI has not run yet)");
    }

    #[test]
    fn interpolation_renders_list_fields_as_bullets() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.criteria}}", Some(&ctx)).unwrap();
        assert_eq!(out, "- login works\n- logout works");
        // Empty lists say so rather than vanishing.
        assert_eq!(
            interpolate_feature("{{feature.test_surfaces}}", Some(&ctx)).unwrap(),
            "(none)"
        );
    }

    /// A prompt with no placeholders needs no feature bound.
    #[test]
    fn interpolation_passes_plain_prompts_through() {
        assert_eq!(
            interpolate_feature("just a prompt", None).unwrap(),
            "just a prompt"
        );
    }

    /// Sending a literal `{{feature.problem}}` to an agent would produce
    /// nonsense work, so unresolved placeholders must fail loudly.
    #[test]
    fn interpolation_fails_on_unbound_or_unknown_placeholders() {
        let err = interpolate_feature("do {{feature.id}}", None).unwrap_err();
        assert!(err.contains("no feature is bound"), "got: {}", err);

        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let err = interpolate_feature("{{feature.nonsense}}", Some(&ctx)).unwrap_err();
        assert!(err.contains("unknown placeholder"), "got: {}", err);
        assert!(
            err.contains(".problem"),
            "should list valid keys, got: {}",
            err
        );
    }

    #[test]
    fn interpolation_leaves_an_unclosed_brace_alone() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.id}} then {{unclosed", Some(&ctx)).unwrap();
        assert_eq!(out, "auth then {{unclosed");
    }

    #[test]
    fn work_rejects_unknown_vendor_flow_and_feature() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");

        let base = || WorkArgs {
            vendor: "v".into(),
            flow: "test-flow".into(),
            feature: None,
            sync: false,
            forge: "forgectl".into(),
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 5,
            timeout: 10,
            verbose: false,
            dry_run: false,
        };
        let p = Path::new("unused.plan");

        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                vendor: "nope".into(),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                flow: "nope".into(),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                feature: Some("nope".into()),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(
            db.flow_executions.is_empty(),
            "nothing should start on a bad reference"
        );
    }

    #[test]
    fn work_reports_when_the_forge_has_nothing_ready() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        // No features at all, so select_next finds nothing.
        let dirty = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(db.flow_executions.is_empty());
    }

    /// End to end through the bridge: the forge's feature reaches the agent's
    /// prompt, and the flow runs to completion on it.
    #[test]
    fn work_carries_a_feature_through_a_flow() {
        let store = TempStore::new("work-bridge-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.add_feature(work_feature());

        // A flow whose prompt is entirely feature context; the vendor echoes
        // back what it was given, so the reply proves interpolation happened.
        let yaml = "\
name: workflow
steps:
  - id: implement
    prompt: \"Feature {{feature.id}}: {{feature.problem}}\"
    expect: text
    output: report
";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow("workflow", &flow.name, None, yaml, steps);
        // `cat` echoes stdin, so the reply is exactly the resolved prompt.
        db.vendor_register(
            "echoer",
            "cat",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "echoer".into(),
                flow: "workflow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done);
        let report = &exec.state.variables["report"];
        assert!(
            report.contains("Feature auth: users cannot log in"),
            "the agent should have received resolved feature context, got: {}",
            report
        );
    }

    /// The forge decides what to work on when no feature is named.
    #[test]
    fn work_selects_from_the_forge_when_no_feature_is_named() {
        let store = TempStore::new("work-select-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear(); // make it selectable
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let selected = db.select_next(None, 0);
        assert_eq!(
            selected,
            Some("auth".to_string()),
            "precondition: forge picks auth"
        );

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.flow_executions.values().next().unwrap().state.done);
    }

    /// The bug this guards: `select_next`/`select_batch` were made to
    /// *respect* claims, but nothing in `workctl` ever stamped one, so a
    /// second `workctl work` racing on the same feature would still be
    /// handed it. A claim that isn't saved before the caller reads it back
    /// off disk offers no protection at all, so this also checks the file.
    #[test]
    fn work_claims_the_feature_it_selects_and_persists_it() {
        let store = TempStore::new("work-claim-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(
            db.features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "the selected feature must be claimed, not just filtered on"
        );

        let on_disk = Database::load(&db_path).unwrap();
        assert_eq!(
            on_disk.features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "the claim must be on disk, not only in this process's memory, or a \
             concurrent workctl reading the file would never see it"
        );
    }

    /// A dry run only previews a prompt — no agent runs — so it must not
    /// claim the feature; claiming would misrepresent it as being worked.
    #[test]
    fn work_dry_run_does_not_claim_the_feature() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        db.vendor_register(
            "boom",
            "false",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let _ = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "boom".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: true,
            },
            TEST_CALLER,
        );
        assert!(db.features["auth"].claimed_by.is_none());
    }

    #[test]
    fn work_dry_run_shows_the_prompt_without_running_an_agent() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        // A vendor that would fail loudly if it were actually spawned.
        db.vendor_register(
            "boom",
            "false",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let dirty = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "boom".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: true,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(
            db.flow_executions.is_empty(),
            "dry run must not start an execution"
        );
    }

    // --- The autonomous loop ---

    fn loop_args(vendor: &str, flow: &str) -> LoopArgs {
        LoopArgs {
            vendor: vendor.into(),
            flow: flow.into(),
            // A forge that does nothing, so --sync inside the loop is inert and
            // these tests never shell out to a real binary.
            forge: "true".into(),
            merge: false,
            max_iterations: 3,
            worktree: false,
            max_steps: 5,
            timeout: 30,
            verbose: false,
            max_stalls: 2,
            parallel: 1,
            // These tests cover scheduling and agent behaviour, not confinement.
            allow_unsandboxed: true,
        }
    }

    #[test]
    fn loop_rejects_an_unknown_vendor_or_flow() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        let p = Path::new("unused.plan");

        let _ = run_loop(
            &mut db,
            p,
            LoopArgs {
                vendor: "nope".into(),
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        let _ = run_loop(
            &mut db,
            p,
            LoopArgs {
                flow: "nope".into(),
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert!(
            db.flow_executions.is_empty(),
            "nothing should run on a bad reference"
        );
    }

    #[test]
    fn loop_exits_immediately_when_the_forge_is_idle() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        // No features at all, so there is nothing to select.
        let _ = run_loop(
            &mut db,
            Path::new("unused.plan"),
            loop_args("v", "test-flow"),
            TEST_CALLER,
        );
        assert!(db.flow_executions.is_empty());
    }

    /// The important safety property: a feature the agent cannot move must not
    /// be retried forever. `--forge true` means no sync ever changes anything,
    /// so every iteration is a stall by construction.
    #[test]
    fn loop_gives_up_on_a_feature_that_never_progresses() {
        let store = TempStore::new("loop-stall-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // Budget of 10 iterations, but it should stop after 2 stalls.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 10,
                max_stalls: 2,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );

        // Two attempts, then the feature is skipped and the loop goes idle.
        assert_eq!(
            db.flow_executions.len(),
            2,
            "should have stopped after max_stalls attempts, not run all 10"
        );
    }

    /// Regression: an earlier version selected only via `select_batch`, whose
    /// primary pass walks groups — so a feature with no group was never picked
    /// and the loop went idle with work outstanding.
    #[test]
    fn loop_selects_features_that_belong_to_no_phase() {
        let store = TempStore::new("loop-unphased-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        assert!(
            db.groups.is_empty(),
            "precondition: the feature is in no group"
        );
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "the unphased feature should have been worked"
        );
    }

    /// `select_next`/`select_batch` inside the loop respect claims, but that
    /// only stops a second concurrent `workctl loop` if something actually
    /// stamps one here. Without it, two `workctl loop --parallel` processes
    /// could still both dispatch agent work at the same feature.
    #[test]
    fn loop_claims_every_feature_it_dispatches_work_to() {
        let store = TempStore::new("loop-claim-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut a = work_feature();
        a.id = "a".into();
        a.branch_name = "feature/a".into();
        a.dependencies.clear();
        a.parallel_safe = true;
        // Distinct files. `work_feature` gives every clone the same
        // `src/auth.rs`, and `select_batch` refuses a *speculative* slot to a
        // candidate declaring a path a pick already in the wave declared —
        // which would leave `b` never dispatched, so this test would pass on a
        // loop that claims nothing.
        a.expected_touchpoints = vec!["src/a.rs".into()];
        let mut b = work_feature();
        b.id = "b".into();
        b.branch_name = "feature/b".into();
        b.dependencies.clear();
        b.parallel_safe = true;
        b.expected_touchpoints = vec!["src/b.rs".into()];
        db.add_feature(a);
        db.add_feature(b);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                parallel: 2,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );

        for id in ["a", "b"] {
            assert_eq!(
                db.features[id].claimed_by.as_deref(),
                Some(TEST_CALLER),
                "{} was dispatched agent work but never claimed",
                id
            );
        }
        let on_disk = Database::load(&db_path).unwrap();
        for id in ["a", "b"] {
            assert_eq!(
                on_disk.features[id].claimed_by.as_deref(),
                Some(TEST_CALLER),
                "{}'s claim must be on disk for a concurrent workctl to see it",
                id
            );
        }
    }

    /// Several features are driven in one round, and the agent calls really do
    /// overlap: none of the three vendors can finish until all three have
    /// started, so a round that ran them one after another cannot finish at
    /// all.
    ///
    /// This used to time the round instead — three vendors sleeping 0.4s each,
    /// and an assertion that the whole thing took under a second, on the
    /// reasoning that 1.2s of sequential sleeping could not fit. It is the same
    /// mistake the plan store's race tests made: what the assertion measures is
    /// how much of the next second this process gets, so under a saturated
    /// `cargo test --workspace` it went red because the machine was busy rather
    /// than because the agents stopped overlapping. The barrier below says the
    /// same thing without a clock — the three vendors have to be alive at the
    /// same moment or none of them gets past it.
    #[test]
    fn batch_runs_agents_concurrently() {
        let store = TempStore::new("batch-parallel-test");
        let db_path = store.path();
        let arrivals = store.dir().join("arrivals");
        std::fs::create_dir_all(&arrivals).unwrap();

        let mut db = Database::new();
        for id in ["a", "b", "c"] {
            let mut f = work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{}", id);
            f.dependencies.clear();
            db.add_feature(f);
        }
        // A single-step flow, so one round covers every feature.
        let yaml = "name: one\nsteps:\n  - id: only\n    prompt: \"go\"\n    expect: text\n    output: r\n";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps.into_iter().map(FlowStep::from).collect();
        db.register_flow("one", &flow.name, None, yaml, steps);
        // Announce this agent, then refuse to finish until the other two have
        // announced themselves. The wait is bounded only so that a broken run
        // fails rather than hanging: at the bound the vendor exits non-zero,
        // its step does not complete, and the assertion below says so. Two
        // minutes of it, matching the plan store's `RENDEZVOUS_TIMEOUT`,
        // because a bound that gates the assertion is a clock by another name
        // unless it is far past anything a working run can need — ten seconds
        // is not, on a runner busy enough to leave three freshly spawned
        // shells unscheduled, and this test exists because the last clock in
        // it went red for load rather than for a defect.
        let barrier = format!(
            "set -e; : > {dir}/$$; \
             for _ in $(seq 1 12000); do \
                 [ \"$(ls {dir} | wc -l)\" -ge 3 ] && exec echo done; \
                 sleep 0.01; \
             done; \
             exit 1",
            dir = arrivals.display()
        );
        db.vendor_register(
            "slow",
            "sh",
            vec!["-c".into(), barrier],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let args = LoopArgs {
            parallel: 3,
            worktree: false,
            ..loop_args("slow", "one")
        };
        let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];

        let worked = run_batch(&mut db, &db_path, &args, &ids);

        assert_eq!(worked.worked.len(), 3, "all three should have run");
        assert!(
            worked.outcome.succeeded(),
            "and a round in which everything worked reports success"
        );
        assert_eq!(db.flow_executions.len(), 3);
        assert!(
            db.flow_executions.values().all(|e| e.state.done),
            "each flow should finish, and none of them can unless all three \
             agents were running at the same moment"
        );
    }

    #[test]
    fn batch_reports_a_vendor_that_is_not_registered() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        let args = LoopArgs {
            worktree: false,
            ..loop_args("missing", "test-flow")
        };
        let worked = run_batch(
            &mut db,
            Path::new("unused.plan"),
            &args,
            &["auth".to_string()],
        );
        assert!(worked.worked.is_empty());
        assert!(db.flow_executions.is_empty());
        // A round that dispatched nobody because the vendor does not exist is
        // not a round in which every agent worked.
        assert_eq!(worked.outcome.exit_code(), REFUSED);
    }

    /// A feature that cannot be prepared must not stop the rest of the batch.
    #[test]
    fn batch_skips_a_bad_feature_and_carries_on() {
        let store = TempStore::new("batch-skip-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let args = LoopArgs {
            parallel: 2,
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        // "ghost" does not exist; "auth" does.
        let worked = run_batch(
            &mut db,
            &db_path,
            &args,
            &["ghost".to_string(), "auth".to_string()],
        );
        assert_eq!(worked.worked, vec!["auth".to_string()]);
        // The rest of the batch still ran, and the skip is still a failure the
        // caller hears about.
        assert!(!worked.outcome.succeeded());
    }

    /// Selection scores by phase and risk, not by merge readiness, so a
    /// finished feature stays selectable. Without the guard the loop pays an
    /// agent to redo work that is already done — 66s of wasted model time in
    /// the run that surfaced this.
    #[test]
    fn loop_does_not_rework_a_feature_that_is_already_ready() {
        let store = TempStore::new("loop-norework-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        // Everything the merge gate wants, so check_merge_ready is empty.
        f.draft = false;
        f.branch_behind = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.branch_sha = Some("abc123".to_string());
        f.ci_head_sha = Some("abc123".to_string());
        f.review_verdict = forge_core::GateVerdict::Pass;
        f.review_head_sha = Some("abc123".to_string());
        db.add_feature(f);
        assert!(
            db.check_merge_ready("auth").is_empty(),
            "precondition: {:?}",
            db.check_merge_ready("auth")
        );

        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // --merge is off, so it cannot be taken off the queue by merging.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 5,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert!(
            db.flow_executions.is_empty(),
            "no agent should have been run against an already-ready feature"
        );
    }

    /// An unfinished feature must still be worked — the guard skips only what
    /// the forge already considers done.
    #[test]
    fn loop_still_works_a_feature_with_blockers() {
        let store = TempStore::new("loop-blocked-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        assert!(
            !db.check_merge_ready("auth").is_empty(),
            "precondition: it has blockers"
        );

        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "an unfinished feature should be worked"
        );
    }

    #[test]
    fn loop_respects_the_iteration_budget() {
        let store = TempStore::new("loop-budget-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // A stall budget above the iteration budget, so iterations bind first.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                max_stalls: 99,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(db.flow_executions.len(), 1);
    }

    /// Progress is judged from what the forge records, never from the agent.
    #[test]
    fn progress_tracks_forge_observable_state_only() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        let before = progress_of(&db, "auth").unwrap();

        // A CI result the forge observed is progress.
        db.features.get_mut("auth").unwrap().ci_checks_green = true;
        assert!(before != progress_of(&db, "auth").unwrap());

        // A field the forge does not gate on is not.
        let mid = progress_of(&db, "auth").unwrap();
        db.features.get_mut("auth").unwrap().problem = "reworded by a human".to_string();
        assert!(mid == progress_of(&db, "auth").unwrap());

        assert!(progress_of(&db, "no-such-feature").is_none());
    }

    #[test]
    fn ensure_worktree_reports_a_forge_that_cannot_run() {
        let err =
            ensure_worktree("forge-no-such-binary-xyz", Path::new("x.plan"), "feat").unwrap_err();
        assert!(err.contains("could not run"), "got: {}", err);
    }

    #[test]
    fn ensure_worktree_reports_when_no_worktree_appears() {
        // `true` exits 0 but prints nothing, so no path can be parsed.
        let err = ensure_worktree("true", Path::new("x.plan"), "feat").unwrap_err();
        assert!(err.contains("no worktree"), "got: {}", err);
    }

    // --- Sandbox enforcement ---

    fn docker_sandbox(image: &str) -> forge_core::SandboxConfig {
        forge_core::SandboxConfig {
            image: image.into(),
            ..forge_core::SandboxConfig::default()
        }
    }

    /// The core guarantee: with no image configured, an agent does not run.
    #[test]
    fn agents_refuse_to_run_unconfined_by_default() {
        let db = Database::new();
        assert!(!db.sandbox.is_configured());
        let err = sandbox_for(&db, Some(&PathBuf::from("/tmp")), false).unwrap_err();
        assert!(err.contains("no sandbox configured"), "got: {}", err);
        assert!(
            err.contains("--no-sandbox"),
            "the escape hatch must be discoverable: {}",
            err
        );
    }

    #[test]
    fn unconfined_runs_require_an_explicit_opt_out() {
        let db = Database::new();
        assert_eq!(
            sandbox_for(&db, Some(&PathBuf::from("/tmp")), true).unwrap(),
            None
        );
    }

    /// A sandbox confines a directory, so there must be one to confine.
    #[test]
    fn a_configured_sandbox_needs_a_working_directory() {
        let mut db = Database::new();
        db.sandbox = docker_sandbox("agent:1");
        let err = sandbox_for(&db, None, false).unwrap_err();
        assert!(
            err.contains("--no-worktree cannot be sandboxed"),
            "got: {}",
            err
        );
    }

    /// Build a git repo with a worktree, and return (repo, worktree).
    fn repo_with_worktree(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        run(&repo, "echo x > f.txt && git add -A && git commit -qm init");
        run(&repo, "git worktree add -q ../wt -b feature/x main");
        (repo.clone(), root.join("wt"))
    }

    /// Volume specs as (source, destination, options).
    fn mounts_of(argv: &[String]) -> Vec<(String, String, String)> {
        argv.windows(2)
            .filter(|w| w[0] == "-v")
            .map(|w| {
                let parts: Vec<&str> = w[1].split(':').collect();
                (
                    parts[0].to_string(),
                    parts.get(1).copied().unwrap_or_default().to_string(),
                    parts.get(2).copied().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    /// Criterion 1, at the level `cargo test` can check: nothing in the argv
    /// gives the container write access to the repository's shared git
    /// directory. Everything writable is inside the per-run scratch tree.
    #[test]
    fn the_shared_git_directory_is_never_mounted_writable() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-wrapper-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let common = repo
            .canonicalize()
            .unwrap()
            .join(".git")
            .display()
            .to_string();
        let scratch = format!("{}/{}/", common, SCRATCH_DIR);

        for (src, dst, opts) in mounts_of(&argv) {
            let writable = opts != "ro";
            let real_git = src == common
                || (src.starts_with(&format!("{}/", common)) && !src.starts_with(&scratch));
            assert!(
                !(writable && real_git),
                "{} is mounted writable at {} ({:?})",
                src,
                dst,
                opts
            );
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3: the container still gets a usable git directory at the
    /// shared directory's own path, but it is the scratch shadow, and the real
    /// object database only ever appears read-only and under another name.
    #[test]
    fn the_container_gets_a_shadow_git_dir_and_read_only_objects() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-shadow-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let common = repo
            .canonicalize()
            .unwrap()
            .join(".git")
            .display()
            .to_string();
        let mounts = mounts_of(&argv);

        let wt_real = wt.canonicalize().unwrap().display().to_string();
        assert!(
            mounts
                .iter()
                .any(|(s, d, o)| *s == wt_real && *d == wt_real && o.is_empty()),
            "the worktree must still be writable: {:?}",
            mounts
        );
        let shadow = mounts
            .iter()
            .find(|(_, d, _)| *d == common)
            .unwrap_or_else(|| panic!("nothing mounted at {}: {:?}", common, mounts));
        assert_eq!(shadow.2, "ro", "the shadow git dir must be read-only");
        assert!(
            shadow.0.contains(SCRATCH_DIR),
            "the shadow must come from the scratch tree, got {}",
            shadow.0
        );
        // Objects, refs, logs and this worktree's own metadata are the four
        // places git writes when it commits; each is scratch, nested over the
        // read-only shadow.
        for sub in ["objects", "refs", "logs", "worktrees/wt"] {
            let dst = format!("{}/{}", common, sub);
            let m = mounts
                .iter()
                .find(|(_, d, _)| *d == dst)
                .unwrap_or_else(|| panic!("nothing mounted at {}: {:?}", dst, mounts));
            assert!(m.2.is_empty(), "{} must be writable, got {:?}", dst, m.2);
            assert!(
                m.0.contains(SCRATCH_DIR),
                "{} must come from the scratch tree, got {}",
                dst,
                m.0
            );
        }
        // Nothing is mounted at the config or hooks paths, so they can only be
        // the read-only files the shadow was built with.
        for sub in ["config", "hooks", "packed-refs", "worktrees"] {
            let dst = format!("{}/{}", common, sub);
            assert!(
                !mounts.iter().any(|(_, d, _)| *d == dst),
                "{} must stay part of the read-only shadow: {:?}",
                dst,
                mounts
            );
        }
        // History still reads, through a read-only view at a path of its own.
        assert!(
            mounts
                .iter()
                .any(|(s, d, o)| *s == format!("{}/objects", common)
                    && d == BASE_OBJECTS_MOUNT
                    && o == "ro"),
            "the real object database must be readable: {:?}",
            mounts
        );
        assert_eq!(argv[0], "docker");
        assert_eq!(argv.last().unwrap(), forge_agent::CMD_PLACEHOLDER);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The main checkout keeps HEAD, the index and lock files in the shared git
    /// directory itself, so there is no way to hand it a read-only shadow and
    /// still let it commit. Refusing beats quietly mounting the real thing.
    #[test]
    fn the_main_checkout_cannot_be_isolated_and_says_so() {
        let (repo, _wt) = repo_with_worktree("workctl-sandbox-mainrepo-test");
        let err = docker_wrapper(&docker_sandbox("agent:1"), &repo).unwrap_err();
        assert!(
            err.contains("not a linked worktree") && err.contains("workctl work"),
            "got: {}",
            err
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 4: no opt-in, no network. Docker's own default is a bridge
    /// with full egress, and the agent holds whatever credentials were
    /// forwarded to it.
    #[test]
    fn the_network_defaults_to_none() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-network-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        assert!(
            argv.contains(&"--network=none".to_string()),
            "no network default: {:?}",
            argv
        );

        let opted_in = forge_core::SandboxConfig {
            image: "agent:1".into(),
            network: "bridge".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&opted_in, &wt).unwrap();
        assert!(argv.contains(&"--network=bridge".to_string()), "{:?}", argv);
        assert!(!argv.contains(&"--network=none".to_string()), "{:?}", argv);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// An operator who names the flag themselves gets exactly that and no
    /// argument about it — but they have to name it.
    #[test]
    fn an_explicit_network_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-netflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network=host".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter().filter(|a| a.starts_with("--network")).count(),
            1,
            "the caller's --network must stand alone: {:?}",
            argv
        );
        assert!(argv.contains(&"--network=host".to_string()));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 5: a container with no limits can take the host down without
    /// ever escaping it.
    #[test]
    fn cpu_memory_and_pid_limits_are_applied_by_default() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limits-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        for expected in [
            format!("--cpus={}", DEFAULT_SANDBOX_CPUS),
            format!("--memory={}", DEFAULT_SANDBOX_MEMORY),
            // Without this the memory limit is a suggestion the container
            // swaps past.
            format!("--memory-swap={}", DEFAULT_SANDBOX_MEMORY),
            format!("--pids-limit={}", DEFAULT_SANDBOX_PIDS),
            "--cap-drop=ALL".to_string(),
            "--security-opt=no-new-privileges".to_string(),
        ] {
            assert!(argv.contains(&expected), "missing {}: {:?}", expected, argv);
        }
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let cpus_at = argv.iter().position(|a| a.starts_with("--cpus=")).unwrap();
        assert!(
            cpus_at < image_at,
            "flags must precede the image: {:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn configured_limits_replace_the_defaults() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limitcfg-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            cpus: "1".into(),
            memory: "512m".into(),
            pids: "64".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        for expected in [
            "--cpus=1",
            "--memory=512m",
            "--memory-swap=512m",
            "--pids-limit=64",
        ] {
            assert!(
                argv.contains(&expected.to_string()),
                "missing {}: {:?}",
                expected,
                argv
            );
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `unlimited` is the discoverable way to say "no limit", which is what
    /// lets an empty value mean "use the default" — so an install that predates
    /// this gets limits rather than keeping its unlimited container.
    #[test]
    fn unlimited_is_the_explicit_way_to_drop_a_limit() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-unlimited-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            memory: SANDBOX_UNLIMITED.into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            !argv.iter().any(|a| a.starts_with("--memory")),
            "an unlimited memory setting must emit no flag: {:?}",
            argv
        );
        // The other two are untouched by it.
        assert!(argv.iter().any(|a| a.starts_with("--cpus=")), "{:?}", argv);
        assert!(
            argv.iter().any(|a| a.starts_with("--pids-limit=")),
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn an_explicit_limit_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limitflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--memory".into(), "1g".into(), "--pids-limit=8".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            !argv.iter().any(|a| a.starts_with("--memory=")),
            "the caller's --memory must stand alone: {:?}",
            argv
        );
        assert_eq!(
            argv.iter()
                .filter(|a| a.starts_with("--pids-limit"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The shadow config is written from a template with a whitelist, so a
    /// remote, a credential helper or a hooks path in the real config does not
    /// reach the container — and neither does a key nobody thought of.
    #[test]
    fn the_shadow_config_carries_no_remote_and_no_hooks_path() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-config-test");
        let common = repo.canonicalize().unwrap().join(".git");
        std::fs::write(
            common.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\
             \thooksPath = /evil/hooks\n\tsshCommand = /evil/ssh\n\
             [remote \"origin\"]\n\turl = https://example.invalid/x.git\n\
             [credential]\n\thelper = store\n\
             [extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();

        for banned in [
            "/evil/hooks",
            "/evil/ssh",
            "remote",
            "example.invalid",
            "credential",
            "worktreeConfig",
        ] {
            assert!(
                !shadow.contains(banned),
                "{:?} reached the container:\n{}",
                banned,
                shadow
            );
        }
        assert!(shadow.contains("repositoryformatversion = 0"), "{}", shadow);
        assert!(shadow.contains("filemode = true"), "{}", shadow);
        assert!(
            shadow.contains(&format!("hooksPath = {}", NO_HOOKS_PATH)),
            "{}",
            shadow
        );
        // Hooks exists and is empty, so even a git that ignores hooksPath finds
        // nothing to run.
        let hooks = iso.shadow().join("hooks");
        assert!(hooks.is_dir());
        assert_eq!(std::fs::read_dir(&hooks).unwrap().count(), 0);
        // The per-worktree copy never carries the file that would make
        // `extensions.worktreeConfig` dangerous.
        assert!(!iso
            .shadow()
            .join("worktrees")
            .join(&iso.name)
            .join("config.worktree")
            .exists());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Trunk is visible to the container as a value it can read, in a file it
    /// cannot write, and the objects it names are reachable read-only.
    #[test]
    fn the_shadow_shows_trunk_without_offering_it() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-refs-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        let packed = std::fs::read_to_string(iso.shadow().join("packed-refs")).unwrap();
        assert!(
            packed.contains("refs/heads/main") && packed.contains("refs/heads/feature/x"),
            "the snapshot should carry every ref:\n{}",
            packed
        );
        // Loose refs start empty: whatever the agent writes there is its own.
        assert_eq!(
            std::fs::read_dir(iso.shadow().join("refs"))
                .unwrap()
                .count(),
            0
        );
        // And the objects are borrowed, not copied.
        let alternates =
            std::fs::read_to_string(iso.shadow().join("objects").join("info").join("alternates"))
                .unwrap();
        assert_eq!(alternates.trim(), BASE_OBJECTS_MOUNT);
        assert_eq!(
            std::fs::read_dir(iso.shadow().join("objects"))
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name() != "info")
                .count(),
            0,
            "the scratch object store starts empty"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 2, without docker: a commit made in the scratch store is
    /// fetched back, verified, and moves exactly the branch the worktree was
    /// on. This is the only path by which anything an agent does reaches the
    /// real repository.
    #[test]
    fn a_commit_made_in_the_scratch_store_is_imported() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-import-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();
        let main_before = git_rev(&iso.worktree, "refs/heads/main").unwrap();

        commit_in_shadow(&iso, "sandboxed.txt", "hello");
        let in_shadow =
            git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/feature/x").unwrap();
        assert_ne!(in_shadow, before, "the scratch commit must exist");
        // It is not in the real repository yet: the scratch store is the only
        // place those objects live. `cat-file -e`, not `rev-parse`, because
        // rev-parse hands a full hex sha straight back without ever asking the
        // object database whether it holds it.
        assert!(git_ok(&iso.worktree, &["cat-file", "-e", &in_shadow]).is_err());

        import_sandbox_work(Path::new(&iso.worktree)).expect("the import must report success");

        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            in_shadow,
            "the branch should have been moved to the imported commit"
        );
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/main").unwrap(),
            main_before,
            "no other ref may move"
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "HEAD:sandboxed.txt"]).unwrap(),
            "hello"
        );
        // The staging ref is not left behind on success.
        assert!(git_rev(&iso.worktree, &import_ref(&iso.name)).is_err());
        git_ok(
            &repo.display().to_string(),
            &["fsck", "--strict", "--no-progress"],
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A flow runs the agent once per step against the *same* prepared
    /// sandbox, and imports after each one. The second import has to succeed
    /// too — the first one moved the branch, so a compare-and-swap still
    /// holding the pre-run value would refuse everything after step one.
    #[test]
    fn every_step_of_a_flow_imports_not_just_the_first() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-steps-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = iso.shadow().display().to_string();

        commit_in_shadow(&iso, "step-one.txt", "one");
        import_sandbox_work(Path::new(&iso.worktree)).expect("step one must import");
        let after_one = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        commit_in_shadow(&iso, "step-two.txt", "two");
        let second = git_rev_in_gitdir(&shadow, "refs/heads/feature/x").unwrap();
        assert_ne!(second, after_one, "the second step must have committed");
        import_sandbox_work(Path::new(&iso.worktree)).expect("step two must import");

        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            second,
            "the second step's commit never reached the repository"
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "HEAD:step-one.txt"]).unwrap(),
            "one",
            "the first step's work should still be there"
        );
        // And nothing was left staged behind either import.
        assert!(git_rev(&iso.worktree, &import_ref(&iso.name)).is_err());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Anything that is not a fast-forward of the branch as the host last saw
    /// it is a thing to look at, not a thing to apply.
    #[test]
    fn a_rewritten_history_is_refused_and_kept_for_inspection() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-rewrite-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        // An orphan commit: valid objects, no ancestry with the branch.
        let shadow = iso.shadow().display().to_string();
        act_as_the_container(&iso);
        let blob = shadow_git(&iso, &["hash-object", "-w", "--stdin"], Some("x\n"));
        let tree = shadow_git(
            &iso,
            &["mktree"],
            Some(&format!("100644 blob {}\tf.txt\n", blob)),
        );
        let orphan = shadow_git(&iso, &["commit-tree", &tree, "-m", "rewritten"], None);
        shadow_git(&iso, &["update-ref", "refs/heads/feature/x", &orphan], None);
        assert_ne!(
            git_rev_in_gitdir(&shadow, "refs/heads/feature/x").unwrap(),
            before
        );

        let imported = import_sandbox_work(Path::new(&iso.worktree));

        // And the refusal is the run's answer, not a note in the log: the
        // worktree does not contain the agent's work, so a caller that carries
        // on syncs a branch that never moved and calls the step a success.
        let why = imported.expect_err("a refused import must be reported as one");
        assert!(why.contains("does not descend from"), "got: {}", why);
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            before,
            "a non-fast-forward must not move the branch"
        );
        assert_eq!(
            git_rev(&iso.worktree, &import_ref(&iso.name)).unwrap(),
            orphan,
            "the refused work must stay inspectable"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `<worktree>/.git` says which git directory this worktree belongs to,
    /// and every host-side git command trusts it. It sits inside the writable
    /// worktree mount, so it is pinned read-only rather than checked after the
    /// fact — a retarget the host only notices afterwards has already decided
    /// where the host's next `git -C <worktree>` went.
    #[test]
    fn the_worktrees_gitfile_is_pinned_read_only() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-gitfile-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let gitfile = format!("{}/.git", wt.canonicalize().unwrap().display());
        assert!(
            mounts_of(&argv)
                .iter()
                .any(|(s, d, o)| *s == gitfile && *d == gitfile && o == "ro"),
            "the gitfile must be read-only: {:?}",
            mounts_of(&argv)
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// And if it changed anyway — from outside the container, or because the
    /// mount was overridden — the import puts it back before it runs a single
    /// git command through it.
    #[test]
    fn a_changed_gitfile_is_restored_before_the_import_trusts_it() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-gitfile2-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let gitfile = Path::new(&iso.worktree).join(".git");
        let original = std::fs::read_to_string(&gitfile).unwrap();

        // Pointed at the main checkout's git directory, which is what would
        // make a host-side `git -C <worktree>` move the wrong ref.
        std::fs::write(&gitfile, format!("gitdir: {}\n", iso.common)).unwrap();
        import_sandbox_work(Path::new(&iso.worktree)).expect("the import must report success");

        assert_eq!(std::fs::read_to_string(&gitfile).unwrap(), original);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A step that changed nothing must not move anything either — the import
    /// runs after every invocation, so its no-op has to be a real no-op.
    #[test]
    fn an_import_with_nothing_new_leaves_the_repository_alone() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-noop-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_ok(
            &iso.worktree,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        )
        .unwrap();

        import_sandbox_work(Path::new(&iso.worktree)).expect("a no-op import still succeeds");

        assert_eq!(
            git_ok(
                &iso.worktree,
                &["for-each-ref", "--format=%(objectname) %(refname)"]
            )
            .unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Run a shell script somewhere, failing the test with what it said.
    fn sh_in(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The scratch object store is the one directory a confined agent can
    /// write that the *host* then writes into as well. `fs::write` follows a
    /// symlink, so replacing one file in it with a link to anything the
    /// invoking user can write turned the import's own sanitising step into an
    /// arbitrary overwrite of that file.
    #[test]
    fn a_symlink_in_the_scratch_store_cannot_redirect_a_host_write() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-symlink-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        // Exactly what an agent can do from inside the container: the file is
        // on the read-write objects mount.
        let alternates = iso.shadow().join("objects").join("info").join("alternates");
        let target = Path::new(&iso.common).join("config");
        let before = std::fs::read_to_string(&target).unwrap();
        std::fs::remove_file(&alternates).unwrap();
        std::os::unix::fs::symlink(&target, &alternates).unwrap();

        iso.sanitize_for_import().unwrap();

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            before,
            "the host wrote through the agent's symlink into the repository's own config"
        );
        assert!(
            !alternates
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is still there, so the next write would follow it"
        );
        assert_eq!(
            std::fs::read_to_string(&alternates).unwrap().trim(),
            format!("{}/objects", iso.common)
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The same, one level up: a *directory* on the way to the file is enough,
    /// and there is no honest reason for one to be a link, so the import
    /// refuses rather than repairing it.
    #[test]
    fn a_symlinked_directory_in_the_scratch_store_refuses_the_import() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-symlinkdir-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        let info = iso.shadow().join("objects").join("info");
        let elsewhere = iso.scratch.join("attacker-owned");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::remove_dir_all(&info).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &info).unwrap();

        let err = iso.sanitize_for_import().unwrap_err();
        assert!(err.contains("is not a directory"), "got: {}", err);
        assert!(
            !elsewhere.join("alternates").exists(),
            "the write followed the link anyway"
        );
        // And the import as a whole stops there rather than carrying on.
        let report = import_and_report(&iso).0.join("\n");
        assert!(report.contains("is not a directory"), "got: {}", report);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// docker takes `--network none` as two arguments as readily as
    /// `--network=none`, and reading only the second spelling made the harness
    /// unable to name the mode it was about to run with — which skipped the
    /// credential refusal and printed a placeholder in the banner.
    #[test]
    fn a_network_given_as_two_arguments_is_still_read() {
        let two = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network".into(), "none".into()],
            ..forge_core::SandboxConfig::default()
        };
        assert_eq!(effective_network(&two), "none");
        assert!(
            sandbox_summary(&two).starts_with("network none,"),
            "got: {}",
            sandbox_summary(&two)
        );

        let one = forge_core::SandboxConfig {
            docker_args: vec!["--net=host".into()],
            ..two.clone()
        };
        assert_eq!(effective_network(&one), "host");
        assert_eq!(
            effective_network(&forge_core::SandboxConfig::default()),
            "none"
        );
    }

    /// …and the refusal that makes an operator choose between a credential and
    /// a network has to see that value too.
    #[test]
    fn a_credential_with_a_two_argument_no_network_is_refused_as_well() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            SandboxCommands::Set {
                image: "agent:1".into(),
                docker_args: vec!["--network".into(), "none".into()],
                env: vec!["ANTHROPIC_API_KEY".into()],
                network: None,
                cpus: None,
                memory: None,
                pids: None,
            },
        )
        .is_dirty();
        assert!(
            !dirty,
            "the pair must be refused however the flag is spelled"
        );
        assert!(!db.sandbox.is_configured());

        // And the note never claims a network the container will not have.
        let stranded = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network".into(), "none".into()],
            env: vec!["ANTHROPIC_API_KEY".into()],
            ..forge_core::SandboxConfig::default()
        };
        let note = credential_exposure_note(&stranded).join("\n");
        assert!(note.contains("no network"), "got: {}", note);
        assert!(!note.contains("(set with --arg)"), "got: {}", note);
    }

    /// `--cap-drop=ALL --cap-add=SYS_PTRACE` is docker's own idiom for "one
    /// capability". Reading the `--cap-add` as a request for docker's default
    /// set of fourteen answers a narrower question with a wider answer.
    #[test]
    fn adding_one_capability_does_not_restore_dockers_default_set() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-capadd-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--cap-add=SYS_PTRACE".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            argv.contains(&"--cap-drop=ALL".to_string()),
            "one added capability dropped the whole default: {:?}",
            argv
        );
        assert!(
            argv.contains(&"--cap-add=SYS_PTRACE".to_string()),
            "{:?}",
            argv
        );

        // An operator who names --cap-drop themselves still gets theirs alone.
        let theirs = forge_core::SandboxConfig {
            docker_args: vec!["--cap-drop=NET_RAW".into()],
            ..config
        };
        let argv = docker_wrapper(&theirs, &wt).unwrap();
        assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A seccomp profile is itself a hardening choice and composes with
    /// `no-new-privileges`; only naming that option suppresses it.
    #[test]
    fn another_security_option_does_not_drop_no_new_privileges() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-secopt-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--security-opt".into(), "seccomp=/etc/profile.json".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "a seccomp profile silently dropped it: {:?}",
            argv
        );

        let theirs = forge_core::SandboxConfig {
            docker_args: vec!["--security-opt=no-new-privileges:false".into()],
            ..config
        };
        let argv = docker_wrapper(&theirs, &wt).unwrap();
        assert_eq!(
            argv.iter()
                .filter(|a| a.contains("no-new-privileges"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A memory ceiling with no swap ceiling is a suggestion the container
    /// swaps past — whichever of the two set the ceiling.
    #[test]
    fn an_operators_memory_limit_still_gets_a_swap_ceiling() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-swap-test");
        for args in [
            vec!["--memory=64m".to_string()],
            vec!["--memory".to_string(), "64m".to_string()],
            vec!["-m".to_string(), "64m".to_string()],
        ] {
            let config = forge_core::SandboxConfig {
                image: "agent:1".into(),
                docker_args: args.clone(),
                ..forge_core::SandboxConfig::default()
            };
            let argv = docker_wrapper(&config, &wt).unwrap();
            assert!(
                argv.contains(&"--memory-swap=64m".to_string()),
                "{:?} left the limit swappable: {:?}",
                args,
                argv
            );
            assert!(
                !argv.contains(&format!("--memory={}", DEFAULT_SANDBOX_MEMORY)),
                "the operator's limit was overridden: {:?}",
                argv
            );
        }
        // And an operator who names the swap ceiling keeps theirs.
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--memory=64m".into(), "--memory-swap=128m".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter()
                .filter(|a| a.starts_with("--memory-swap"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Only one branch is ever imported, so an agent that wandered off onto a
    /// branch of its own has done work that the next run's rebuild will
    /// delete. Saying where it is, is the difference between "we import one
    /// branch" and "we throw the rest away without mentioning it".
    #[test]
    fn work_left_on_another_branch_is_reported_rather_than_dropped() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-stray-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        // A legitimate commit, and then one somewhere else entirely.
        commit_in_shadow(&iso, "on-branch.txt", "kept");
        shadow_git(&iso, &["checkout", "-q", "-b", "invented"], None);
        commit_in_shadow(&iso, "off-branch.txt", "wandered");
        let stray =
            git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/invented").unwrap();

        let report = import_and_report(&iso).0.join("\n");

        assert!(
            report.contains("sandbox import: feature/x -> "),
            "the legitimate commit should still have landed:\n{}",
            report
        );
        assert!(
            report.contains(&stray[..7]) && report.contains("refs/heads/invented"),
            "the work on the invented branch was dropped silently:\n{}",
            report
        );
        assert!(
            report.contains("git -C"),
            "the report has to say how to get it back:\n{}",
            report
        );
        assert_ne!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            before
        );
        assert!(
            git_rev(&iso.worktree, "refs/heads/invented").is_err(),
            "only the worktree's own branch may be created"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The same, for a worktree whose HEAD was already detached when the
    /// sandbox was prepared: there is no branch to import onto, which used to
    /// mean the whole run returned quietly.
    #[test]
    fn work_from_a_detached_worktree_is_reported_rather_than_dropped() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-detached-test");
        sh_in(&wt, "git checkout -q --detach");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        assert_eq!(read_trimmed(&iso.scratch.join("branch")).unwrap(), "");

        commit_in_shadow(&iso, "detached.txt", "work");
        let stray = git_rev_in_gitdir(
            &iso.shadow()
                .join("worktrees")
                .join(&iso.name)
                .display()
                .to_string(),
            "HEAD",
        )
        .unwrap();

        let report = import_and_report(&iso).0.join("\n");
        assert!(report.contains("detached HEAD"), "got:\n{}", report);
        assert!(
            report.contains(&stray[..7]),
            "the commit the agent actually made must be named, got:\n{}",
            report
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3 says trunk is specifically protected. Until this refusal it
    /// rested on `ensure-worktree` only ever naming branches `feature/<id>` —
    /// but a worktree can hold trunk whenever the main checkout is detached.
    #[test]
    fn an_import_refuses_to_move_trunk_even_from_its_own_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-trunk-test");
        // Free trunk from the main checkout, then let the worktree take it.
        sh_in(&repo, "git checkout -q --detach");
        sh_in(&wt, "git checkout -q main");

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/main").unwrap();
        commit_in_shadow(&iso, "trunk-grab.txt", "no");

        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("which an import will not move"),
            "got:\n{}",
            report
        );
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/main").unwrap(),
            before,
            "trunk moved under an agent"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The fetch writes every incoming object into the real database before
    /// anything decides whether the branch may move, so its cost has to be
    /// bounded by something other than the disk.
    #[test]
    fn an_oversized_import_is_refused_before_anything_is_fetched() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-budget-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        commit_in_shadow(&iso, "big.txt", "not really, but the ceiling is one byte");

        let objects = iso.shadow().join("objects");
        assert!(import_within_budget(&objects, MAX_IMPORT_BYTES).is_ok());
        let err = import_within_budget(&objects, 1).unwrap_err();
        assert!(err.contains("Nothing was fetched"), "got: {}", err);
        assert!(
            err.contains(&objects.display().to_string()),
            "the refusal has to say where the work still is: {}",
            err
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A refused import tells the operator to go and look at the scratch tree.
    /// The next run deletes that tree, so it has to say so on the way past.
    #[test]
    fn a_refused_import_is_announced_before_its_scratch_tree_is_rebuilt() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-failmark-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        assert!(failed_import_note(&iso.scratch).is_none());

        // Any refusal will do; a symlinked `info/` is the cheapest to provoke.
        let info = iso.shadow().join("objects").join("info");
        std::fs::remove_dir_all(&info).unwrap();
        std::os::unix::fs::symlink(iso.scratch.join("elsewhere"), &info).unwrap();
        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("until the next sandboxed run"),
            "got:\n{}",
            report
        );
        let note = failed_import_note(&iso.scratch).expect("the failure must be recorded");
        assert!(note.contains("is not a directory"), "got: {}", note);

        iso.materialise().unwrap();
        assert!(
            failed_import_note(&iso.scratch).is_none(),
            "a rebuilt scratch tree carries no stale failure"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `git worktree remove` knows nothing about the scratch trees, so without
    /// this every worktree the forge ever made leaves one behind for good.
    #[test]
    fn scratch_trees_of_removed_worktrees_are_pruned() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-prune-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        let orphan = iso.scratch.parent().unwrap().join("wt-long-gone");
        std::fs::create_dir_all(orphan.join("common")).unwrap();

        iso.materialise().unwrap();

        assert!(!orphan.exists(), "an orphaned scratch tree was kept");
        assert!(iso.shadow().is_dir(), "this run's own tree must survive");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The container runs as the worktree's owner and the scratch tree is
    /// readable only by the user that made it. When those differ, every mount
    /// is unreadable from inside and the only symptom is `git commit` failing
    /// for a reason nothing states.
    #[test]
    fn a_worktree_owned_by_another_user_is_refused_with_both_uids() {
        assert!(owners_must_agree((1000, 1000), (1000, 2000)).is_ok());
        let err = owners_must_agree((1000, 1000), (1001, 1001)).unwrap_err();
        assert!(
            err.contains("uid 1001") && err.contains("uid 1000"),
            "got: {}",
            err
        );
        assert!(
            err.contains("--arg=--user="),
            "the override must be named: {}",
            err
        );
    }

    /// Without `shallow` the container's git believes the history is complete,
    /// walks past the graft boundary into objects the read-only alternate does
    /// not hold, and answers `git log` with "could not read <sha>" — while
    /// `git commit` keeps working, so nothing says the history is truncated.
    #[test]
    fn the_shadow_carries_a_shallow_clones_boundary() {
        let root = std::env::temp_dir().join(format!(
            "workctl-sandbox-shallow-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        sh_in(
            &origin,
            "git init -qb main && git config user.email t@t.t && git config user.name t && \
             for i in 1 2 3 4; do echo $i > f.txt; git add -A; git commit -qm c$i; done",
        );
        let clone = root.join("clone");
        sh_in(
            &root,
            &format!(
                "git clone -q --depth 2 file://{} clone && cd clone && \
                 git config user.email t@t.t && git config user.name t && \
                 git worktree add -q ../wt -b feature/x",
                origin.display()
            ),
        );
        let common = clone.join(".git");
        assert!(
            common.join("shallow").is_file(),
            "the fixture is not shallow"
        );

        let iso = GitIsolation::plan(&root.join("wt")).unwrap();
        iso.materialise().unwrap();

        assert_eq!(
            std::fs::read(iso.shadow().join("shallow")).unwrap(),
            std::fs::read(common.join("shallow")).unwrap(),
            "the graft boundary did not reach the container"
        );
        // And the history the container can walk stops where the real one
        // does, instead of erroring on an object nothing holds. (The alternate
        // has to be pointed at the host's own path first; inside the container
        // it is a bind mount that does not exist out here.)
        act_as_the_container(&iso);
        let log = git_ok(
            &iso.worktree,
            &[
                "--git-dir",
                &iso.shadow()
                    .join("worktrees")
                    .join(&iso.name)
                    .display()
                    .to_string(),
                "log",
                "--format=%s",
            ],
        )
        .expect("the shadow must be able to walk its own history");
        assert_eq!(log.lines().count(), 2, "got:\n{}", log);

        // And the import still works over a shallow boundary, which is the
        // half a copied `shallow` file could plausibly have broken instead.
        commit_in_shadow(&iso, "shallow-work.txt", "yes");
        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("sandbox import: feature/x -> "),
            "got:\n{}",
            report
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "feature/x:shallow-work.txt"]).unwrap(),
            "yes"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Authorship is part of the record a forge keeps, and the shadow is the
    /// only config the container has: without these the commit is attributed
    /// to whatever the image baked in, and `git config --local` cannot fix it
    /// from inside because the shadow is read-only.
    #[test]
    fn the_shadow_config_carries_the_repositorys_own_identity() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-identity-test");
        let common = repo.canonicalize().unwrap().join(".git");
        sh_in(
            &repo,
            "git config user.name 'Repo Owner' && git config user.email owner@example.com",
        );

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();
        assert!(shadow.contains("name = Repo Owner"), "{}", shadow);
        assert!(shadow.contains("email = owner@example.com"), "{}", shadow);

        // A commit made through the shadow is attributed to that identity
        // rather than to whatever the image happens to have set.
        std::fs::write(Path::new(&iso.worktree).join("who.txt"), "x").unwrap();
        let gitdir = iso.shadow().join("worktrees").join(&iso.name);
        let gitdir = gitdir.display().to_string();
        act_as_the_container(&iso);
        git_ok(&iso.worktree, &["--git-dir", &gitdir, "add", "-A"]).unwrap();
        git_ok(
            &iso.worktree,
            &["--git-dir", &gitdir, "commit", "-q", "-m", "identity"],
        )
        .unwrap();
        let author = git_ok(
            &iso.worktree,
            &["--git-dir", &gitdir, "log", "-1", "--format=%an <%ae>"],
        )
        .unwrap();
        assert_eq!(author, "Repo Owner <owner@example.com>");
        assert!(common.join("config").is_file());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A sha256 repository described to the container as sha1 gives it a git
    /// that cannot read the alternate at all.
    #[test]
    fn a_sha256_repository_is_described_to_the_container_as_one() {
        let root = std::env::temp_dir().join(format!(
            "workctl-sandbox-sha256-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh_in(
            &repo,
            "git init -qb main --object-format=sha256 && git config user.email t@t.t && \
             git config user.name t && echo x > f.txt && git add -A && git commit -qm init && \
             git worktree add -q ../wt -b feature/x main",
        );

        let iso = GitIsolation::plan(&root.join("wt")).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();
        assert!(shadow.contains("objectformat = sha256"), "{}", shadow);
        // Proof the container's git agrees: a sha1 description here would make
        // this fail rather than print a 64-character object name.
        let head = git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/main")
            .expect("the shadow must resolve its own refs");
        assert_eq!(head.len(), 64, "got: {}", head);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A config the harness cannot read is an error, never an absent key.
    ///
    /// The version this replaces asked `git config --get` once per key and
    /// swallowed every failure as `None`, so a `git` that could not run — a
    /// fork losing a race for resources under load, a working directory
    /// another thread had just deleted — produced a shadow describing a sha256
    /// repository as a sha1 one, whose git then cannot read the alternate at
    /// all. It showed up as an intermittent test failure; it would have been
    /// an intermittent broken sandbox.
    #[test]
    fn an_unreadable_config_stops_the_run_instead_of_reading_as_unset() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-badconfig-test");
        let common = repo.canonicalize().unwrap().join(".git");

        let good = read_git_config(&common.display().to_string()).unwrap();
        assert_eq!(
            config_value(&good, "core.repositoryformatversion").as_deref(),
            Some("0")
        );
        assert!(config_value(&good, "core.no-such-key").is_none());

        std::fs::write(common.join("config"), "this is not a config file\n").unwrap();
        let err = read_git_config(&common.display().to_string()).unwrap_err();
        assert!(err.contains("could not read"), "got: {}", err);

        // And the failure reaches the caller rather than producing a shadow
        // that quietly describes the repository wrongly.
        let iso = GitIsolation::plan(&wt);
        assert!(iso.is_err(), "an unreadable config must not be isolated");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// reftable keeps refs in a format the shadow does not reproduce, and a
    /// shadow with no refs at all looks exactly like an agent that committed
    /// nothing. Refusing beats guessing.
    #[test]
    fn a_reftable_repository_is_refused_rather_than_silently_emptied() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-reftable-test");
        let common = repo.canonicalize().unwrap().join(".git");
        sh_in(
            &repo,
            &format!(
                "git config --file {}/config extensions.refstorage reftable",
                common.display()
            ),
        );
        let err = match GitIsolation::plan(&wt) {
            Err(e) => e,
            Ok(_) => panic!("a reftable repository must not be isolated silently"),
        };
        assert!(err.contains("reftable"), "got: {}", err);
        assert!(err.contains("`files` format"), "got: {}", err);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Point the shadow's alternate at the object database as the *host* sees
    /// it. Inside the container that same directory is bind-mounted at
    /// `BASE_OBJECTS_MOUNT`, which does not exist out here, and git refuses an
    /// alternate it cannot resolve. This is the one thing a test standing in
    /// for the container has to fix up; `sanitize_for_import` does it for real.
    fn act_as_the_container(iso: &GitIsolation) {
        std::fs::write(
            iso.shadow().join("objects").join("info").join("alternates"),
            format!("{}/objects\n", iso.common),
        )
        .unwrap();
    }

    /// Run git against the scratch git directory the way the container's git
    /// would: objects into the scratch store, refs into the scratch refs.
    fn shadow_git(iso: &GitIsolation, args: &[&str], stdin: Option<&str>) -> String {
        use std::io::Write;
        let mut cmd = std::process::Command::new("git");
        cmd.arg("--git-dir")
            .arg(iso.shadow().join("worktrees").join(&iso.name))
            .args(args)
            .current_dir(&iso.worktree)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(text) = stdin {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Commit a file the way a confined agent would: the objects and the
    /// branch ref land in the scratch store and nowhere else.
    fn commit_in_shadow(iso: &GitIsolation, name: &str, body: &str) {
        act_as_the_container(iso);
        std::fs::write(Path::new(&iso.worktree).join(name), body).unwrap();
        // The per-worktree git dir, not the shadow's top level: that is what
        // `<worktree>/.git` points at, so it is what the container's git uses,
        // and it is the one that resolves HEAD to the feature branch.
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(iso.shadow().join("worktrees").join(&iso.name))
                .arg("--work-tree")
                .arg(&iso.worktree)
                .args(args)
                .current_dir(&iso.worktree)
                .env("GIT_AUTHOR_NAME", "agent")
                .env("GIT_AUTHOR_EMAIL", "agent@forge.local")
                .env("GIT_COMMITTER_NAME", "agent")
                .env("GIT_COMMITTER_EMAIL", "agent@forge.local")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "sandboxed work"]);
    }

    /// A container defaulting to root writes root-owned objects into the shared
    /// git directory, after which the host user cannot add objects at all —
    /// `git merge-tree` fails and the forge reports branch-not-mergeable even
    /// though the agent's work was fine.
    #[test]
    fn the_container_runs_as_the_owner_of_the_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-user-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();

        let at = argv
            .iter()
            .position(|a| a == "--user")
            .unwrap_or_else(|| panic!("no --user flag: {:?}", argv));
        let (uid, gid) = owner_of(&wt.canonicalize().unwrap().display().to_string()).unwrap();
        assert_eq!(argv[at + 1], format!("{}:{}", uid, gid));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// An arbitrary uid has no passwd entry, so HOME must be pointed somewhere
    /// writable — and not at the worktree, which the agent commits from.
    #[test]
    fn a_writable_home_is_provided_outside_the_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-home-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let at = argv
            .iter()
            .position(|a| a == "HOME=/tmp")
            .unwrap_or_else(|| panic!("no HOME set: {:?}", argv));
        assert_eq!(argv[at - 1], "-e");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn an_explicit_user_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-userflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--user".into(), "0:0".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter().filter(|a| *a == "--user").count(),
            1,
            "the caller's --user must stand alone: {:?}",
            argv
        );
        assert!(argv.contains(&"0:0".to_string()));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn extra_docker_flags_land_before_the_image() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-flags-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--shm-size".into(), "1g".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let flag_at = argv.iter().position(|a| a == "--shm-size").unwrap();
        assert!(
            flag_at < image_at,
            "flags must precede the image: {:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn wrapper_needs_an_image() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-noimage-test");
        let err = docker_wrapper(&forge_core::SandboxConfig::default(), &wt).unwrap_err();
        assert!(err.contains("no sandbox image"), "got: {}", err);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn wrapper_reports_a_missing_working_directory() {
        assert!(docker_wrapper(&docker_sandbox("agent:1"), Path::new("/no/such/dir/xyz")).is_err());
    }

    /// Credentials reach the agent as forwarded names, so `docker run -e NAME`
    /// picks up the host's value and the secret is never stored.
    #[test]
    fn forwarded_env_names_appear_as_bare_e_flags() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-env-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            env: vec!["ANTHROPIC_API_KEY".into(), "OPENAI_API_KEY".into()],
            network: "bridge".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();

        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
            let at = argv
                .iter()
                .position(|a| a == name)
                .unwrap_or_else(|| panic!("{} not forwarded: {:?}", name, argv));
            assert_eq!(argv[at - 1], "-e", "{} must follow a -e flag", name);
            // A bare name, never NAME=value: no secret in the command line.
            assert!(
                !argv[at].contains('='),
                "a value leaked into the argv: {}",
                argv[at]
            );
        }
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let env_at = argv.iter().position(|a| a == "ANTHROPIC_API_KEY").unwrap();
        assert!(
            env_at < image_at,
            "env flags must precede the image: {:?}",
            argv
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Flow executions persist replies verbatim, so an echoed credential would
    /// otherwise be written to the database in plaintext.
    #[test]
    fn an_echoed_credential_is_redacted_before_it_is_stored() {
        // SAFETY: single-threaded within this test; the value is not a real secret.
        unsafe { std::env::set_var("WORKCTL_TEST_SECRET", "sk-not-a-real-secret-1234") };
        let names = vec!["WORKCTL_TEST_SECRET".to_string()];

        let reply = "auth ok using sk-not-a-real-secret-1234 for the call";
        let out = redact_secrets(reply, &names);
        assert!(
            !out.contains("sk-not-a-real-secret-1234"),
            "secret survived: {}",
            out
        );
        assert!(
            out.contains("[redacted:WORKCTL_TEST_SECRET]"),
            "got: {}",
            out
        );

        unsafe { std::env::remove_var("WORKCTL_TEST_SECRET") };
    }

    #[test]
    fn redaction_leaves_ordinary_text_alone() {
        assert_eq!(
            redact_secrets("nothing to hide", &["NOT_SET_ANYWHERE".into()]),
            "nothing to hide"
        );
        assert_eq!(redact_secrets("plain", &[]), "plain");
    }

    /// A very short value would match ordinary text constantly, mangling replies
    /// far more often than it would hide anything.
    #[test]
    fn redaction_skips_values_too_short_to_be_secrets() {
        unsafe { std::env::set_var("WORKCTL_TEST_SHORT", "ab") };
        let out = redact_secrets("a table about absolutes", &["WORKCTL_TEST_SHORT".into()]);
        assert_eq!(out, "a table about absolutes");
        unsafe { std::env::remove_var("WORKCTL_TEST_SHORT") };
    }

    /// Only the image is required; the confinement knobs all have defaults.
    fn set_sandbox(image: &str, env: Vec<String>, network: Option<&str>) -> SandboxCommands {
        SandboxCommands::Set {
            image: image.into(),
            docker_args: Vec::new(),
            env,
            network: network.map(str::to_string),
            cpus: None,
            memory: None,
            pids: None,
        }
    }

    /// A value passed to --env would be written to the database in plaintext.
    #[test]
    fn set_refuses_an_env_value_and_points_at_the_alternative() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            set_sandbox(
                "agent:1",
                vec!["ANTHROPIC_API_KEY=sk-secret".into()],
                Some("bridge"),
            ),
        )
        .is_dirty();
        assert!(!dirty, "a secret must not be stored");
        assert!(!db.sandbox.is_configured());
    }

    /// Forwarding a credential into a container that cannot reach anything is
    /// a secret the agent can read for nothing. The pair has to be deliberate.
    #[test]
    fn set_refuses_a_credential_with_no_network() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            set_sandbox("agent:1", vec!["ANTHROPIC_API_KEY".into()], None),
        )
        .is_dirty();
        assert!(!dirty, "the pair must be refused");
        assert!(!db.sandbox.is_configured());

        assert!(execute_sandbox(
            &mut db,
            set_sandbox("agent:1", vec!["ANTHROPIC_API_KEY".into()], Some("bridge"))
        )
        .is_dirty());
        assert_eq!(db.sandbox.network, "bridge");
    }

    #[test]
    fn set_then_clear_round_trips() {
        let mut db = Database::new();
        assert!(execute_sandbox(&mut db, set_sandbox("agent:1", Vec::new(), None)).is_dirty());
        assert!(db.sandbox.is_configured());
        // Nothing chosen means the safe defaults, not "whatever docker does".
        assert_eq!(
            sandbox_summary(&db.sandbox),
            "network none, cpus 2, memory 4g, pids 512"
        );
        assert!(execute_sandbox(&mut db, SandboxCommands::Clear).is_dirty());
        assert!(!db.sandbox.is_configured());
    }

    #[test]
    fn sandbox_survives_a_save_load_cycle() {
        let store = TempStore::new("sandbox-persist-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.sandbox = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--shm-size".into(), "2g".into()],
            env: vec!["ANTHROPIC_API_KEY".into()],
            network: "bridge".into(),
            cpus: "1".into(),
            memory: "512m".into(),
            pids: "64".into(),
        };
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.sandbox.image, "agent:1");
        assert_eq!(loaded.sandbox.docker_args, vec!["--shm-size", "2g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);
        // A confinement setting that did not survive the round trip would be
        // silently replaced by the default on the next run.
        assert_eq!(
            sandbox_summary(&loaded.sandbox),
            "network bridge, cpus 1, memory 512m, pids 64"
        );
    }

    /// Both halves of the credential/network coupling are worth saying out
    /// loud, and the second only shows up on an upgrade: a configuration
    /// written before the network had a default keeps its forwarded names and
    /// now gets none, so the agent fails to authenticate for a reason its own
    /// error message will not mention.
    #[test]
    fn a_forwarded_credential_is_reported_against_the_network_it_gets() {
        let bare = forge_core::SandboxConfig {
            image: "agent:1".into(),
            ..forge_core::SandboxConfig::default()
        };
        assert!(credential_exposure_note(&bare).is_empty());

        let stranded = forge_core::SandboxConfig {
            env: vec!["ANTHROPIC_API_KEY".into()],
            ..bare.clone()
        };
        let note = credential_exposure_note(&stranded).join("\n");
        assert!(note.contains("no network"), "got: {}", note);
        assert!(note.contains("--network bridge"), "got: {}", note);

        let exposed = forge_core::SandboxConfig {
            network: "bridge".into(),
            ..stranded
        };
        let note = credential_exposure_note(&exposed).join("\n");
        assert!(note.contains("ANTHROPIC_API_KEY"), "got: {}", note);
        assert!(note.contains("reach the network"), "got: {}", note);
    }

    /// An install that predates these fields comes back deny-by-default rather
    /// than keeping the open, unlimited container it used to have.
    #[test]
    fn a_config_written_before_these_fields_existed_fails_closed() {
        let older: forge_core::SandboxConfig =
            serde_json::from_str(r#"{"image":"agent:1","docker_args":[],"env":[]}"#).unwrap();
        assert_eq!(
            sandbox_summary(&older),
            "network none, cpus 2, memory 4g, pids 512"
        );
    }

    #[test]
    fn first_line_summarizes_multiline_replies() {
        assert_eq!(first_line("one line", 100), "one line");
        assert_eq!(first_line("first\nsecond", 100), "first …");
        assert_eq!(
            first_line(&"x".repeat(200), 10),
            format!("{}…", "x".repeat(10))
        );
    }

    // --- Supervisor process tracking ---

    #[test]
    fn pid_file_sits_beside_the_db() {
        let path = pid_file_path(Path::new("/tmp/foo/.forgectl.plan"));
        assert_eq!(
            path,
            PathBuf::from("/tmp/foo/.forgectl.plan.supervisor.pid")
        );
    }

    #[test]
    fn pid_file_roundtrips_with_and_without_a_vendor() {
        let dir = std::env::temp_dir().join(format!("workctl-pidfile-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.pid");

        write_pid_file(
            &path,
            &SupervisorPids {
                supervisor: 111,
                supervisor_started: Some("Thu Jan  1 00:00:00 1970".to_string()),
                vendor: None,
                vendor_started: None,
            },
        );
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(
            read.supervisor_started.as_deref(),
            Some("Thu Jan  1 00:00:00 1970")
        );
        assert_eq!(read.vendor, None);
        assert_eq!(read.vendor_started, None);

        write_pid_file(
            &path,
            &SupervisorPids {
                supervisor: 111,
                supervisor_started: None,
                vendor: Some(222),
                vendor_started: Some("Fri Jan  2 00:00:00 1970".to_string()),
            },
        );
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(read.supervisor_started, None);
        assert_eq!(read.vendor, Some(222));
        assert_eq!(
            read.vendor_started.as_deref(),
            Some("Fri Jan  2 00:00:00 1970")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_pid_file_rejects_missing_and_malformed() {
        let dir =
            std::env::temp_dir().join(format!("workctl-pidfile-bad-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
    fn process_start_time_is_stable_for_the_same_process() {
        let pid = std::process::id();
        let a = process_start_time(pid);
        let b = process_start_time(pid);
        assert!(
            a.is_some(),
            "ps should report a start time for this process"
        );
        assert_eq!(
            a, b,
            "the same live process must report the same start time twice"
        );
    }

    #[test]
    fn process_matches_requires_the_recorded_start_time_to_agree() {
        let pid = std::process::id();
        let real_started = process_start_time(pid);

        // The recorded identity actually matches: this is the process we
        // tracked, not just some process with the same PID.
        assert!(process_matches(pid, real_started.as_deref()));

        // A wrong recorded start time means the PID has been reused since —
        // must refuse to treat it as a match, alive or not.
        assert!(!process_matches(pid, Some("Mon Jan  1 00:00:00 1900")));

        // No recorded start time at all (pre-identity-check PID file, or `ps`
        // was unavailable when it was written) falls back to alive-only,
        // since there is nothing to verify against.
        assert!(process_matches(pid, None));
    }

    #[test]
    fn process_matches_is_false_for_a_dead_pid_regardless_of_started() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_matches(pid, None));
        assert!(!process_matches(pid, Some("whatever")));
    }

    /// The scenario this whole feature exists for: a PID file says "process
    /// 111 with this start time", but 111 is alive as an unrelated process
    /// now (started at a different time) — stop must refuse to signal it.
    #[test]
    fn stop_refuses_to_signal_a_pid_whose_identity_does_not_match() {
        let store = TempStore::new("reused-pid-test");
        let db_path = store.path();
        let pid_path = pid_file_path(&db_path);

        // Record THIS test process's PID, but with a start time that cannot
        // possibly be correct — simulating the PID having been reused by an
        // unrelated (and, here, very much alive) process since it was
        // recorded.
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: std::process::id(),
                supervisor_started: Some("Mon Jan  1 00:00:00 1900".to_string()),
                vendor: None,
                vendor_started: None,
            },
        );

        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop).is_dirty();
        assert!(!dirty);
        assert!(
            !pid_path.exists(),
            "the stale/mismatched record should be removed"
        );
        // The strongest assertion here is what did NOT happen: this test
        // process is still running to make it, which it would not be if
        // `terminate` had actually been sent to std::process::id().
    }

    #[test]
    fn status_removes_a_stale_pid_file() {
        let store = TempStore::new("stale-pid-test");
        let db_path = store.path();
        let pid_path = pid_file_path(&db_path);

        // Record a PID that has certainly exited.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: dead_pid,
                supervisor_started: None,
                vendor: None,
                vendor_started: None,
            },
        );
        assert!(pid_path.exists());

        let _ = execute_supervisor(&db_path, SupervisorCommands::Status);
        assert!(!pid_path.exists(), "stale PID file should be cleaned up");
    }

    #[test]
    fn stop_reports_when_nothing_is_running() {
        let store = TempStore::new("stop-nothing-test");
        let db_path = store.path();
        // No PID file at all — must not panic, and must not create one.
        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop).is_dirty();
        assert!(!dirty);
        assert!(!pid_file_path(&db_path).exists());
    }

    // --- store resolution ---

    // This test moves the process's current directory, so it takes a lock
    // rather than trusting that it is the only one that ever will.
    static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// What `main` does with `--db`, in one call: resolve the layers, then ask
    /// them for the store.
    fn resolve_db_path(explicit: Option<PathBuf>) -> PathBuf {
        forge_core::config::plan_store_path(&resolve_config(explicit))
    }

    /// workctl and forgectl hand each other `--db` across six subprocess
    /// boundaries, and `forgectl ensure-worktree` runs agents inside linked
    /// worktrees that hold no store of their own. So a worktree has to
    /// resolve to the main checkout's store: resolving the old cwd-relative
    /// default there found nothing, loaded an empty database, and let the
    /// next save fork a second, disconnected plan.
    #[test]
    fn a_linked_worktree_resolves_to_the_main_checkouts_store() {
        let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());

        let sh = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .expect("failed to run shell");
            assert!(
                out.status.success(),
                "`{}` failed: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let in_dir = |dir: &Path, f: &dyn Fn() -> PathBuf| {
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            let out = f();
            std::env::set_current_dir(previous).unwrap();
            out
        };

        let scratch = TempStore::new("worktree-resolve-test");
        let repo = scratch.dir().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && echo one > tracked.txt && git add -A && git commit -qm init \
             && git worktree add -q ../wt -b feature/w main",
        );
        let wt = scratch.dir().join("wt");

        let from_main = in_dir(&repo, &|| resolve_db_path(None));
        let from_wt = in_dir(&wt, &|| resolve_db_path(None));

        let expected = std::fs::canonicalize(scratch.dir())
            .unwrap()
            .join("repo.plan");
        assert_eq!(from_main, expected);
        assert_eq!(
            from_wt, expected,
            "a worktree must share the main checkout's store, not fork its own"
        );

        // And an explicit --db still wins, because every caller that already
        // passes one has to keep working exactly as it did.
        let explicit = PathBuf::from("/tmp/explicit.plan");
        assert_eq!(
            in_dir(&wt, &|| resolve_db_path(Some(explicit.clone()))),
            explicit
        );
    }

    /// `plan_path` is a configuration key, and both binaries have to read it.
    /// While `workctl` still called `plan::resolve_plan_path` directly, a repo
    /// whose `.forgectl.yaml` named a store had two ledgers: `forgectl` edited the
    /// named one and `workctl`, in the same directory, bootstrapped the
    /// derived sibling.
    #[test]
    fn the_project_files_plan_path_names_the_store_for_workctl_too() {
        let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let sh = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .expect("failed to run shell");
            assert!(
                out.status.success(),
                "`{}` failed: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let in_dir = |dir: &Path, f: &dyn Fn() -> PathBuf| {
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            let out = f();
            std::env::set_current_dir(previous).unwrap();
            out
        };

        let scratch = TempStore::new("config-plan-path-test");
        let repo = scratch.dir().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t              && echo one > tracked.txt && git add -A && git commit -qm init",
        );
        std::fs::write(
            repo.join(forge_core::config::PROJECT_CONFIG_NAME),
            "plan_path: '../named.plan'\n",
        )
        .unwrap();

        let resolved = in_dir(&repo, &|| resolve_db_path(None));
        assert_eq!(
            resolved,
            repo.join("../named.plan"),
            "the store the project file names, not the derived sibling"
        );

        // `--db` is the flag layer of the same key, so it still wins.
        let explicit = PathBuf::from("/tmp/explicit.plan");
        assert_eq!(
            in_dir(&repo, &|| resolve_db_path(Some(explicit.clone()))),
            explicit
        );
    }

    // --- Outcomes that used to be discarded ---

    /// A store path occupied by something that is not a plan store.
    ///
    /// Every save into it fails, and re-running will not help, so it is
    /// `SaveOutcome::Failed` and exit 5 — the same fixture
    /// `tests/save_exit_codes.rs` uses on the `forgectl` side, for the same
    /// reason: it is the one way to make a save fail that does not depend on
    /// timing.
    fn unsaveable(store: &TempStore) -> PathBuf {
        let path = store.path();
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("someone-elses-file.txt"), "not a plan\n").unwrap();
        path
    }

    /// The plan store's code for a save that re-running cannot fix. A literal
    /// on purpose, as in `tests/save_exit_codes.rs`: 5 is the part callers
    /// depend on.
    const SAVE_FAILED: i32 = 5;

    /// The command started, checked, and correctly refused. A literal for the
    /// same reason.
    const REFUSED: i32 = 6;

    /// A budget halt the store would not accept is not a halt anybody can act
    /// on: the marker exists only in memory, and the next `flow auto` resumes
    /// an execution that never learned it was stopped.
    #[test]
    fn a_budget_halt_that_cannot_be_written_down_is_reported() {
        let store = TempStore::new("flow-budget-halt-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        let exec_id = db
            .flow_start_with_options(
                "test-flow",
                StartOptions {
                    // Spent before the first step, so the budget check is the
                    // first thing in the loop that touches the store.
                    budget: Some(Budget {
                        max_tokens: Some(0),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("an unsaved halt must not read as a clean stop");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("spend past its budget"),
            "the report must say what the lost write costs: {}",
            err
        );
    }

    /// A step that ran, was paid for, and whose record did not land ends the
    /// run rather than buying the next one.
    #[test]
    fn a_step_whose_result_cannot_be_saved_stops_the_run() {
        let store = TempStore::new("flow-advance-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        let exec_id = db.flow_start("test-flow").unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("an advance nobody can resume from must not read as progress");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("pay for it twice"),
            "the report must say what re-running would cost: {}",
            err
        );
    }

    /// When the advance fails *and* the save fails, the save is the one the
    /// caller hears about: "could not advance" claims the record is on disk.
    #[test]
    fn a_failed_advance_that_also_could_not_save_reports_the_lost_write() {
        let store = TempStore::new("flow-badreply-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        // The first step expects JSON; this vendor returns prose.
        echo_vendor(&mut db, "fake", "I am not JSON");
        let exec_id = db.flow_start("test-flow").unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("a reply the step cannot use is still an error");
        assert!(
            matches!(err, flow_engine::RunError::NotSaved { .. }),
            "the lost write outranks the unusable reply: {:?}",
            err
        );
        assert_eq!(err.exit_code(), SAVE_FAILED);
    }

    /// A claim that never reached the disk closes no race, so `run_work` stops
    /// rather than running an agent on a feature it only thinks it holds.
    #[test]
    fn work_stops_when_its_claim_could_not_be_saved() {
        let store = TempStore::new("work-claim-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        db.add_feature(ready_to_work_feature());

        let outcome = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 1,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        );
        assert_eq!(
            outcome.exit_code(),
            SAVE_FAILED,
            "an unsaved claim must not read as a claim"
        );
        assert!(
            !outcome.is_dirty(),
            "the save already failed; asking for it again would print the same loss twice"
        );
    }

    /// A feature with no dependencies, so `run_work` gets past selection.
    fn ready_to_work_feature() -> Feature {
        Feature {
            dependencies: Vec::new(),
            ..work_feature()
        }
    }

    // --- The forge's merge verdict, as workctl reads it ---

    /// Write an executable stand-in for the forge binary.
    ///
    /// `body` is a shell script; it is handed the same argv the real forge
    /// gets, so it can answer `merge-feature` one way and `cleanup-worktrees`
    /// another.
    fn fake_forge(store: &TempStore, name: &str, body: &str) -> PathBuf {
        let path = store.dir().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Then wait until it will actually run. Writing a program and
        // immediately executing it races with every other test in this binary:
        // the tests run in parallel, and a `fork` in any of them during the
        // window where this file was open for writing leaves the child holding
        // that descriptor, which is `ETXTBSY` to the exec here. The file is
        // finished and correct; the only question is when the unrelated child
        // exits, so this asks rather than assuming.
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("probe").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the fake forge must be runnable: {}", e),
            }
        }
        panic!("the fake forge at {} never became runnable", path.display());
    }

    /// The defect this whole feature is named for, from the harness side: a
    /// forge that refuses and exits 0 must not be read as a forge that merged.
    ///
    /// This is what an older `forgectl` on `PATH` does, and `--forge` names a
    /// binary rather than a build, so it is reachable today.
    #[test]
    fn a_refusal_that_exits_zero_is_not_a_merge() {
        let store = TempStore::new("merge-refusal-exit-zero");
        let forge = fake_forge(
            &store,
            "old-forge",
            "echo \"auth: NOT ready — checks-not-green\"; exit 0",
        );

        let err = merge_feature(forge.to_str().unwrap(), &store.path(), "auth")
            .expect_err("a refusal must not come back as Ok");
        assert!(
            err.contains("without reporting a merge"),
            "the harness must say why it did not believe it: {}",
            err
        );
    }

    /// A forge that refuses with a non-zero status — what this build does —
    /// reports the reason it printed rather than an empty string.
    #[test]
    fn a_refusal_that_exits_non_zero_carries_its_reason() {
        let store = TempStore::new("merge-refusal-exit-six");
        let forge = fake_forge(
            &store,
            "forge",
            "echo \"auth: NOT ready — checks-not-green\" >&2; exit 6",
        );

        let err = merge_feature(forge.to_str().unwrap(), &store.path(), "auth")
            .expect_err("exit 6 is a refusal");
        assert!(err.contains("exit 6"), "got: {}", err);
        assert!(err.contains("checks-not-green"), "got: {}", err);
    }

    /// And a forge that actually merged is still believed.
    #[test]
    fn a_reported_merge_is_a_merge() {
        let store = TempStore::new("merge-reported");
        let forge = fake_forge(
            &store,
            "forge",
            "case \"$1\" in merge-feature) echo \"Merged auth (feature/auth) into main. \
             Branch deleted.\";; esac",
        );

        let said = merge_feature(forge.to_str().unwrap(), &store.path(), "auth")
            .expect("a reported merge must be accepted");
        assert!(said.contains("Merged auth"), "got: {}", said);
    }

    /// The loop gives up on a feature the forge would not merge, instead of
    /// re-offering it every iteration on the strength of a zero exit.
    #[test]
    fn the_loop_stops_retrying_a_feature_the_forge_refused() {
        let store = TempStore::new("merge-loop-gives-up");
        let forge = fake_forge(
            &store,
            "old-forge",
            "echo \"auth: NOT ready — checks-not-green\"; exit 0",
        );

        let mut db = Database::new();
        // Every gate green, so the harness itself has no objection and the
        // question is entirely what it does with the forge's answer.
        db.add_feature(Feature {
            dependencies: Vec::new(),
            draft: false,
            mergeable: true,
            branch_behind: false,
            branch_sha: Some("a".repeat(40)),
            ci_checks_green: true,
            ci_tests_collected: 1,
            ci_tests_executed: 1,
            ci_head_sha: Some("a".repeat(40)),
            review_verdict: forge_core::GateVerdict::Pass,
            review_head_sha: Some("a".repeat(40)),
            ..work_feature()
        });

        assert!(
            db.check_merge_ready("auth").is_empty(),
            "the fixture must reach the forge call: {:?}",
            db.check_merge_ready("auth")
        );

        let keep_going = merge_if_ready(&mut db, &store.path(), forge.to_str().unwrap(), "auth");
        assert!(
            !keep_going,
            "a merge the forge refused must take the feature out of the retry set"
        );
    }

    /// Every forge invocation writes a version banner to stderr, so "stderr is
    /// not empty" says nothing about whether the forge explained itself. Read
    /// raw, that banner *became* the explanation: `forge ensure-worktree
    /// failed: forgectl 0.1.0 (…) · by superfield.co`.
    #[test]
    fn the_forges_version_banner_is_never_the_reason_something_failed() {
        let banner = forge_core::version_line("forgectl", "0.1.0");

        let real = why_it_failed(
            format!(
                "{}\nRefusing to ensure-worktree: main has 1 uncommitted path(s).\n",
                banner
            )
            .as_bytes(),
            "",
        );
        assert_eq!(
            real,
            "Refusing to ensure-worktree: main has 1 uncommitted path(s)."
        );

        // With nothing but the banner on stderr, the fallback to stdout is
        // reachable at last — which is the whole point of having it: an older
        // forge named by `--forge` printed its reasons there.
        let older = why_it_failed(
            format!("{}\n", banner).as_bytes(),
            "auth: NOT ready — checks-not-green\n",
        );
        assert_eq!(older, "auth: NOT ready — checks-not-green");
    }

    /// End to end through the subprocess boundary: a forge that refuses on
    /// stderr behind its banner must be reported by what it said.
    #[test]
    fn a_refused_ensure_worktree_is_reported_by_its_reason() {
        let store = TempStore::new("ensure-worktree-refusal");
        let banner = forge_core::version_line("forgectl", "0.1.0");
        let forge = fake_forge(
            &store,
            "forge",
            &format!(
                "echo \"{}\" >&2\ncase \"$1\" in ensure-worktree) \
                 echo 'Refusing to ensure-worktree: main has 1 uncommitted path(s).' >&2; \
                 exit 6;; esac",
                banner
            ),
        );

        let err = ensure_worktree(forge.to_str().unwrap(), &store.path(), "auth")
            .expect_err("a refusing forge must not yield a worktree");
        assert!(
            err.contains("uncommitted path(s)"),
            "the operator needs the refusal, not the build id: {}",
            err
        );
        assert!(
            !err.contains("superfield.co"),
            "and must not be handed the banner instead: {}",
            err
        );
    }

    /// The merge happened, so it is still a merge — but a worktree that would
    /// not go away makes the next `ensure-worktree` for that id ambiguous, and
    /// discarding the forge's answer meant nobody ever heard about it.
    #[test]
    fn a_cleanup_that_failed_is_reported_without_unmaking_the_merge() {
        let store = TempStore::new("merge-cleanup-failed");
        let forge = fake_forge(
            &store,
            "forge",
            "case \"$1\" in \
               merge-feature) echo \"Merged auth (feature/auth) into main. Branch deleted.\";; \
               cleanup-worktrees) echo 'thaw failed' >&2; exit 1;; \
             esac",
        );

        let said = merge_feature(forge.to_str().unwrap(), &store.path(), "auth")
            .expect("a cleanup failure must not undo a merge that happened");
        assert!(said.contains("Merged auth"), "got: {}", said);

        // And the failure itself is a value, not just a line of output.
        let why = cleanup_worktrees(forge.to_str().unwrap(), &store.path())
            .expect_err("a non-zero cleanup is a failed cleanup");
        assert!(why.contains("thaw failed"), "got: {}", why);
    }

    /// The `--parallel` twin of the claim `run_work` already stops for. Two
    /// processes racing for the same features is exactly what this path is
    /// for, so dispatching agents on a claim that is not on disk is running
    /// the race the claim exists to close.
    #[test]
    fn a_batch_whose_claims_cannot_be_saved_dispatches_nobody() {
        let store = TempStore::new("batch-claim-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(work_feature());

        let args = LoopArgs {
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()]);

        assert_eq!(
            report.outcome.exit_code(),
            SAVE_FAILED,
            "an unsaved claim must not read as a claim"
        );
        assert!(
            report.worked.is_empty(),
            "and no agent may have been dispatched under it"
        );
    }

    /// `workctl work` and `workctl flow auto` are two implementations of one
    /// loop, and they must not disagree about whether a vendor that would not
    /// start is a successful run. The feature-bound one — the path the harness
    /// actually drives — was the one saying yes.
    #[test]
    fn work_reports_a_vendor_that_will_not_start() {
        let store = TempStore::new("work-vendor-error");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "/nonexistent-vendor-xyz",
            Vec::new(),
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.add_feature(ready_to_work_feature());

        let outcome = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "broken".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "true".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 1,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        );

        assert!(
            !outcome.succeeded(),
            "a run in which no agent ever ran is not a run that worked"
        );
        assert!(
            outcome.is_dirty(),
            "and the claim it did make still has to reach the disk"
        );
    }

    /// The fourth save the flow engine stopped discarding, and the only one
    /// with no test: a spin-check that judged the run stuck, halted it, and
    /// could not write the halt down. An unrecorded halt is picked straight
    /// back up by the next `flow auto`, which resumes an execution already
    /// judged stuck — the same event as the budget halt, one judge along.
    #[test]
    fn a_spin_check_halt_that_cannot_be_written_down_is_reported() {
        let store = TempStore::new("spin-check-halt-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        echo_vendor(
            &mut db,
            "judge",
            r#"{"progressing": false, "reason": "going in circles"}"#,
        );

        let exec_id = db
            .flow_start_with_options(
                "test-flow",
                StartOptions {
                    spin_check: Some(SpinCheckConfig {
                        vendor_id: "judge".to_string(),
                        every_n_steps: 1,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        // One step in the transcript and the flow still running, which is the
        // only state a spin-check is consulted in.
        db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert!(!db.flow_executions[&exec_id].state.done);

        let err =
            flow_engine::maybe_spin_check(&mut db, &db_path, &exec_id, &test_run_config("fake"))
                .expect_err("a halt nobody recorded must not read as a run still going");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("already judged stuck"),
            "the report must say what resuming would do: {}",
            err
        );
    }

    /// The loop's own status has to carry the round's. `run_batch` returned
    /// ids nobody read, so the only thing that could ever make `workctl loop`
    /// non-zero was a feature stalling `--max-stalls` times — and a run that
    /// stops before then, `--max-iterations 1` most obviously, reported
    /// success no matter how much of it failed.
    #[test]
    fn a_loop_whose_round_failed_does_not_report_success() {
        let store = TempStore::new("loop-round-failed");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "/nonexistent-vendor-xyz",
            Vec::new(),
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.add_feature(ready_to_work_feature());

        let outcome = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("broken", "test-flow")
            },
            TEST_CALLER,
        );

        assert!(
            !outcome.succeeded(),
            "one iteration in which the agent never started is not a successful loop"
        );
    }

    /// `flow show`/`flow versions` obey the rule `vendor show` already does:
    /// an id the plan does not hold is not an answer.
    #[test]
    fn a_flow_inspection_of_an_unknown_id_is_refused() {
        let store = TempStore::new("flow-unknown-id");
        let db_path = store.path();
        let mut db = Database::new();

        for command in [
            FlowCommands::Show { id: "nope".into() },
            FlowCommands::Versions { id: "nope".into() },
        ] {
            let outcome = execute_flow(&mut db, &db_path, command);
            assert_eq!(
                outcome.exit_code(),
                REFUSED,
                "a typo must read as a typo, as it does for `vendor show`"
            );
        }
    }
}
