use clap::{Parser, Subcommand};
use forge_core::{
    Budget, Database, Feature, FeatureStatus, FeedbackOutcome, FlowBranch, FlowExpect, FlowStep,
    PromptDelivery, SpinCheckConfig, StartOptions, VendorOutput, VersionOrigin, VersionStatus,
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
/// `--db` still names the store, and still names the same store `fctl` uses;
/// the store is now a directory — the plan checkout, a sibling of the code
/// repo's root named `<stem>.plan`. An explicit `--db` always wins.
///
/// The resolution itself lives in `forge_core::config`, the one both binaries
/// share, so `workctl` and `fctl` cannot disagree about which ledger they are
/// editing — they hand each other this path across six subprocess boundaries,
/// so a second opinion here would be a second, silent plan. That shared
/// function moved down a level when `plan_path` became a configuration key: a
/// `workctl` still calling `plan::resolve_plan_path` derived the sibling store
/// while `fctl`, in the same directory, used the one the project file names.
/// Underneath, when no layer names a store, it is still the same
/// git-common-dir walk: `workctl` run inside one of `fctl ensure-worktree`'s
/// linked worktrees resolves the main checkout's store rather than an empty
/// database its next save would fork.
///
/// Resolved once here and handed to `Database::load_with_config`, rather than
/// letting `Database::load` resolve a second time from the process: the second
/// resolution has no flags to work from, so a `workctl --db /srv/x.plan` run
/// from outside any working tree would find the store and then answer the
/// *built-in* trunk for the project that store belongs to.
///
/// A configuration this binary cannot read exits 2, as it does in `fctl`: the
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
        /// Work this many features concurrently, from the forge's speculative batch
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
        /// Extra `docker run` flag, repeatable (e.g. --arg=--network=none)
        #[arg(long = "arg", allow_hyphen_values = true)]
        docker_args: Vec<String>,
        /// Environment variable NAME to forward from the host, repeatable.
        /// Names only — the value is read from your environment at run time and
        /// never stored (e.g. --env ANTHROPIC_API_KEY)
        #[arg(long = "env")]
        env: Vec<String>,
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

fn execute_command(db: &mut Database, db_path: &Path, command: Commands) -> bool {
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
            run_supervised(config, db_path, dry_run);
            false
        }
    }
}

fn execute_vendor(db: &mut Database, command: VendorCommands) -> bool {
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
                    true
                }
                Err(e) => {
                    println!("Error: {}", e);
                    false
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
                return false;
            };
            let Some(preset) = forge_agent::presets::find(&id) else {
                println!(
                    "Unknown preset: {}. Run `workctl vendor preset` to list them.",
                    id
                );
                return false;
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
                    true
                }
                Err(e) => {
                    println!("Error: {}", e);
                    false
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
            false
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
                None => println!("Vendor not found: {}", id),
            }
            false
        }

        VendorCommands::Delete { id } => match db.vendor_delete(&id) {
            Ok(msg) => {
                println!("{}", msg);
                true
            }
            Err(e) => {
                println!("Error: {}", e);
                false
            }
        },

        VendorCommands::Invoke {
            id,
            prompt,
            timeout,
        } => {
            let Some(vendor) = db.vendor_get(&id) else {
                println!("Vendor not found: {}", id);
                return false;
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
            false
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
) {
    let Some(exec) = db.flow_executions.get(exec_id) else {
        return;
    };
    let Some(target) = exec.apply_to.clone() else {
        return;
    };
    if !exec.state.done {
        return;
    }
    if let Some(reason) = &exec.halted {
        println!(
            "Execution {} halted ({:?}); not applying to {} — nothing written.",
            exec_id, reason, target
        );
        return;
    }
    let var_name = exec
        .apply_var
        .clone()
        .unwrap_or_else(|| "revised_yaml".to_string());
    let draft = exec.apply_draft;
    let Some(raw) = exec.state.variables.get(&var_name).cloned() else {
        println!(
            "Execution {} finished but variable '{}' was never set; not applying to {}.",
            exec_id, var_name, target
        );
        return;
    };
    match forge_flow::parse_flow_yaml(&raw) {
        Ok(parsed) => {
            let steps: Vec<FlowStep> = parsed.steps.into_iter().map(convert_step).collect();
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
                    let _ = db.save(db_path);
                }
                Err(e) => println!("Error applying to {}: {}", target, e),
            }
        }
        Err(e) => println!(
            "Execution {} output for '{}' is not valid flow YAML, nothing applied: {}",
            exec_id, var_name, e
        ),
    }
}

fn execute_flow(db: &mut Database, db_path: &Path, command: FlowCommands) -> bool {
    match command {
        FlowCommands::Register { id, file } => {
            let yaml = match std::fs::read_to_string(&file) {
                Ok(content) => content,
                Err(e) => {
                    println!("Error reading {}: {}", file.display(), e);
                    return false;
                }
            };
            match forge_flow::parse_flow_yaml(&yaml) {
                Ok(flow) => {
                    let steps = flow.steps.into_iter().map(convert_step).collect();
                    db.register_flow(&id, &flow.name, flow.vendor, &yaml, steps);
                    println!("Registered flow: {}", id);
                    true
                }
                Err(e) => {
                    println!("Error: {}", e);
                    false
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
            false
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
                None => println!("Flow not found: {}", id),
            }
            false
        }

        FlowCommands::Prompt { id, vendor } => {
            match db.flow_current_prompt(&id) {
                Ok(p) => {
                    let resolved = resolve_for_display(db, db_path, &id, p, vendor.as_deref());
                    println!("{}", resolved);
                }
                Err(e) => println!("Error: {}", e),
            }
            false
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
                    true
                }
                Err(e) => {
                    println!("Error: {}", e);
                    false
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
                true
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
                apply_rewrite_if_configured(db, db_path, &id, VersionOrigin::Human);
                true
            }
            Err(e) => {
                println!("Error: {}", e);
                false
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
                true
            }
            Err(e) => {
                println!("Error: {}", e);
                false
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
                None => println!("Flow not found: {}", id),
            }
            false
        }

        FlowCommands::Approve { id, version } => match db.flow_promote(&id, version) {
            Ok(msg) => {
                println!("{}", msg);
                true
            }
            Err(e) => {
                println!("Error: {}", e);
                false
            }
        },

        FlowCommands::Rollback { id, version } => match db.flow_rollback(&id, version) {
            Ok(msg) => {
                println!("{}", msg);
                true
            }
            Err(e) => {
                println!("Error: {}", e);
                false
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

fn run_flow_auto(db: &mut Database, db_path: &Path, id: &str, opts: &AutoOptions) -> bool {
    let vendor_id = opts.vendor_id;
    if db.vendor_get(vendor_id).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            vendor_id
        );
        return false;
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
                return false;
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
            apply_rewrite_if_configured(
                db,
                db_path,
                &exec_id,
                VersionOrigin::Rewrite {
                    vendor_id: vendor_id.to_string(),
                },
            );
            true
        }
        // A reply the step can't use (bad JSON, etc.) is reported but not
        // treated as a run that made it anywhere — matches the pre-refactor
        // contract of `run_flow_auto`, which is what this dispatches to now.
        Err(flow_engine::RunError::CouldNotAdvance(msg)) => {
            println!("{}", msg);
            false
        }
        Err(flow_engine::RunError::Other(msg)) => {
            println!("{}", msg);
            true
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
) -> bool {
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

        let prompt = match db.flow_current_prompt(exec_id) {
            Ok(p) => match flow_engine::resolve_flow_references(db, db_path, &p, exec_id, &cfg) {
                Ok(resolved) => resolved,
                Err(e) => {
                    println!("Error: {}", e);
                    return true;
                }
            },
            Err(e) => {
                println!("Error: {}", e);
                return true;
            }
        };
        // Bind the forge's decision into the prompt before the agent sees it.
        // The context is rebuilt per step, so a repair step sees the blockers
        // and CI output as they stand now, not as they were when the run began.
        let ctx = PromptContext::new(db, feature);
        let prompt = match interpolate_feature(&prompt, Some(&ctx)) {
            Ok(p) => p,
            Err(e) => {
                println!("Error: {}", e);
                return false;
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
        let run = match forge_agent::invoke(&vendor, &prompt, &invoke_opts) {
            Ok(run) => run,
            Err(e) => {
                println!("Vendor error: {}", e);
                println!(
                    "Execution {} left at step {}; fix the vendor and resume with:",
                    exec_id, step_name
                );
                println!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return true;
            }
        };
        if run.timed_out {
            println!("Vendor timed out after {}s and was killed.", opts.timeout);
            println!(
                "Resume with: workctl flow auto {} --vendor {}",
                exec_id, vendor_id
            );
            return true;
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
                if let Err(e) = db.save(db_path) {
                    eprintln!("Failed to save: {}", e);
                }
                return false;
            }
        }

        // Persist after each step so an interrupted run stays resumable.
        if let Err(e) = db.save(db_path) {
            eprintln!("Failed to save: {}", e);
        }
    }

    print_completion(db, exec_id);
    true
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

/// Build the `docker run` argv that confines one agent invocation.
///
/// The result ends with `{cmd}`, which `forge_agent` replaces with the vendor
/// command and its arguments.
fn docker_wrapper(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    if config.image.is_empty() {
        return Err("no sandbox image configured".to_string());
    }
    let workdir = workdir
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {}", workdir.display(), e))?;
    let workdir = workdir.display().to_string();

    // A worktree's .git is a file pointing into the main repo, and git writes
    // refs and objects there. Mounting only the worktree would let an agent edit
    // files but never commit.
    let gitdir = git_common_dir(&workdir)?;

    let mut argv: Vec<String> = vec![
        "docker".into(),
        "run".into(),
        "--rm".into(),
        // The prompt may arrive on stdin, so keep it open.
        "-i".into(),
        "-v".into(),
        format!("{}:{}", workdir, workdir),
        "-v".into(),
        format!("{}:{}", gitdir, gitdir),
        "-w".into(),
        workdir.clone(),
    ];

    // Run as whoever owns the worktree. A container defaulting to root writes
    // root-owned objects into the *shared* git directory, and the host user can
    // then no longer add objects to it: `git merge-tree` fails with
    // "insufficient permission", which the forge reads as branch-not-mergeable.
    // The agent's work is fine; the repository has simply become half-unusable.
    if !config
        .docker_args
        .iter()
        .any(|a| a == "--user" || a == "-u" || a.starts_with("--user="))
    {
        match owner_of(&workdir) {
            Ok((uid, gid)) => {
                argv.push("--user".into());
                argv.push(format!("{}:{}", uid, gid));
            }
            Err(e) => eprintln!(
                "Warning: could not determine the owner of {}: {}",
                workdir, e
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

/// Owner (uid, gid) of a path.
///
/// Read from the filesystem rather than a `getuid` call, which would mean a
/// `libc` dependency; the worktree was created by the host user, so its owner is
/// the identity the container should assume.
fn owner_of(path: &str) -> Result<(u32, u32), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {}", path, e))?;
    Ok((meta.uid(), meta.gid()))
}

/// The shared git directory backing a worktree.
fn git_common_dir(workdir: &str) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(workdir)
        .output()
        .map_err(|e| format!("could not run git: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-parse failed in {}: {}",
            workdir,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if dir.is_empty() {
        return Err(format!("no git directory found for {}", workdir));
    }
    Ok(dir)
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
    docker_wrapper(&db.sandbox, workdir).map(Some)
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
) -> Vec<String> {
    let vendor = match db.vendor_get(&args.vendor) {
        Some(v) => v.clone(),
        None => {
            println!("Vendor not found: {}", args.vendor);
            return Vec::new();
        }
    };

    // Serial setup: worktrees and flow executions.
    let mut items: Vec<BatchItem> = Vec::new();
    for id in feature_ids {
        let Some(feature) = db.features.get(id).cloned() else {
            continue;
        };
        let cwd = if args.worktree {
            match ensure_worktree(&args.forge, db_path, id) {
                Ok(path) => Some(path),
                Err(e) => {
                    println!("[batch] skipping {}: {}", id, e);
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
                println!("[batch] skipping {}: {}", id, e);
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
            Err(e) => println!("[batch] skipping {}: {}", id, e),
        }
    }
    if items.is_empty() {
        return Vec::new();
    }
    let redact_names = db.sandbox.env.clone();
    if let Err(e) = db.save(db_path) {
        eprintln!("Failed to save: {}", e);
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
                            println!("[batch] {}: {}", item.feature.id, e);
                            item.finished = true;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    println!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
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
                    println!("[batch] {}: {}", item.feature.id, e);
                    item.finished = true;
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
            let run = match result {
                Ok(run) if run.timed_out => {
                    println!("[batch] {} timed out after {}s", id, args.timeout);
                    items[idx].finished = true;
                    continue;
                }
                Ok(run) => run,
                Err(e) => {
                    println!("[batch] {} vendor error: {}", id, e);
                    items[idx].finished = true;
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
                    println!("[batch] {} could not advance: {}", id, e);
                    items[idx].finished = true;
                }
            }
        }
        if let Err(e) = db.save(db_path) {
            eprintln!("Failed to save: {}", e);
        }
    }

    items.into_iter().map(|i| i.feature.id).collect()
}

/// Merge a feature if the forge says every gate passed, reporting either way.
///
/// The harness never decides readiness — it asks, and `forgectl merge-feature`
/// re-checks for itself, so neither a harness bug nor an agent's claims can
/// produce a merge the forge would refuse.
/// Returns false if the merge was attempted and failed, so the caller can stop
/// retrying: a feature the forge calls ready stays ready, and a merge that keeps
/// failing would otherwise be attempted every iteration.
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
            println!("[loop] merge failed for {}: {}", id, e);
            false
        }
    }
}

/// Ask the forge to merge a feature, and to clean up its now-dead worktree.
///
/// The forge owns merging: it re-checks readiness itself, so a harness bug
/// cannot talk it into merging something that is not ready.
fn merge_feature(forge: &str, db_path: &Path, feature_id: &str) -> Result<String, String> {
    let out = std::process::Command::new(forge)
        .args(["merge-feature", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    // The branch is gone; its worktree would otherwise linger, and a stale
    // worktree makes the next ensure-worktree for that id ambiguous.
    let _ = std::process::Command::new(forge)
        .args(["cleanup-worktrees", "--db"])
        .arg(db_path)
        .output();
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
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
            String::from_utf8_lossy(&ensure.stderr).trim()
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
fn run_work(db: &mut Database, db_path: &Path, args: WorkArgs) -> bool {
    if db.vendor_get(&args.vendor).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            args.vendor
        );
        return false;
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return false;
    }

    // Selection: explicit feature, else ask the forge.
    let feature_id = match args.feature {
        Some(id) => {
            if !db.features.contains_key(&id) {
                println!("Feature not found: {}", id);
                return false;
            }
            id
        }
        None => match db.select_next(Some(&caller_identity()), now_secs()) {
            Some(id) => id,
            None => {
                println!("The forge has nothing ready to work on.");
                println!("Try `forgectl idle-work` to see what would unblock it.");
                return false;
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
                        return false;
                    }
                }
            }
            None => println!("(flow has no steps)"),
        }
        return false;
    }

    // Claim and persist immediately, before the agent runs: a second
    // `workctl work` invocation racing to pick the same feature must see this
    // claim, and it only can if it's on disk before that other process's own
    // selection reads the file. This is the same window `select-next --claim`
    // closes for forgectl's own CLI, just from the harness side.
    claim_feature(db, &feature_id, &caller_identity(), now_secs());
    let _ = db.save(db_path);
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
                return false;
            }
        }
    } else {
        None
    };

    let sandbox = match sandbox_for(db, worktree.as_ref(), args.allow_unsandboxed) {
        Ok(s) => {
            if let Some(ref w) = s {
                println!("sandbox: {}", w.first().cloned().unwrap_or_default());
            } else {
                println!("sandbox: NONE (--no-sandbox)");
            }
            s
        }
        Err(e) => {
            println!("Error: {}", e);
            return false;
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
        forge_sync(db, db_path, &args.forge, &feature.id);
        // The forge owns the file now; saving our copy would undo its work.
        return false;
    }

    completed
}

/// Ask the forge to re-derive a feature's state from git and CI, then reload.
///
/// Shelling out keeps `workctl` free of `forge-git`/`forge-ci`: the harness asks
/// the forge to observe reality rather than asserting anything itself. The
/// reload matters — the forge rewrites the DB file, so a later save of our
/// in-memory copy would undo it.
fn forge_sync(db: &mut Database, db_path: &Path, forge: &str, feature_id: &str) {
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
            }
            Err(e) => eprintln!("Warning: could not reload after sync: {}", e),
        },
        Ok(s) => println!("Forge sync exited with {}", s.code().unwrap_or(-1)),
        Err(e) => println!("Could not run {}: {}", forge, e),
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
fn run_loop(db: &mut Database, db_path: &Path, args: LoopArgs) -> bool {
    let args_ref = &args;
    if db.vendor_get(&args.vendor).is_none() {
        println!(
            "Vendor not found: {}. Run `workctl vendor list`.",
            args.vendor
        );
        return false;
    }
    if db.flow_get(&args.flow).is_none() {
        println!("Flow not found: {}. Run `workctl flow list`.", args.flow);
        return false;
    }

    let mut stalls: HashMap<String, u32> = HashMap::new();
    let mut skip: HashSet<String> = HashSet::new();
    let mut reported_ready: HashSet<String> = HashSet::new();
    let mut iteration = 0;
    let caller = caller_identity();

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
            .select_next(Some(&caller), now)
            .filter(|id| !skip.contains(id))
        {
            if done_here(db, &primary) {
                finished.push(primary);
            } else {
                batch.push(primary);
            }
        }
        if args.parallel > 1 {
            for id in db.select_batch(Some(&caller), now, args.parallel - 1) {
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
                claim_feature(db, id, &caller, now);
            }
            let _ = db.save(db_path);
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

        run_batch(db, db_path, args_ref, &batch);

        // Re-observe reality for everything worked this round.
        for id in &batch {
            forge_sync(db, db_path, &args.forge, id);
        }

        // Merge only what the forge certifies — the harness never second-guesses
        // that verdict, and never merges on the agent's say-so.
        if args.merge {
            for id in &batch {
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
    }
    false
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
fn run_supervised(mut config: forge_supervisor::SupervisorConfig, db_path: &Path, dry_run: bool) {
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
        return;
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

    match result {
        Ok(forge_supervisor::SupervisorOutcome::Completed) => println!("\nForge run complete."),
        Ok(forge_supervisor::SupervisorOutcome::RestartsExhausted { restarts }) => println!(
            "\nForge failed {} times in a row; supervisor stopped.",
            restarts + 1
        ),
        Err(e) => println!("\nSupervisor error: {}", e),
    }
}

fn execute_sandbox(db: &mut Database, command: SandboxCommands) -> bool {
    match command {
        SandboxCommands::Set {
            image,
            docker_args,
            env,
        } => {
            // Storing a secret in the database would persist it in plaintext and
            // leak it to anyone who can read the file. Names only.
            if let Some(bad) = env.iter().find(|e| e.contains('=')) {
                println!("Error: --env takes a NAME, not NAME=value (got {:?}).", bad);
                println!(
                    "The host's value is forwarded at run time, so the secret is never stored."
                );
                println!("To set a literal value anyway: --arg=-e --arg={}", bad);
                return false;
            }
            db.sandbox = forge_core::SandboxConfig {
                image,
                docker_args,
                env,
            };
            println!("Sandbox image: {}", db.sandbox.image);
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags:   {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
            }
            println!("\nThe image must contain the agent CLI. See docker/agent.Dockerfile");
            println!("for a reference image; you are expected to supply your own.");
            true
        }

        SandboxCommands::Show { workdir } => {
            if !db.sandbox.is_configured() {
                println!("No sandbox configured. Agents refuse to run without --no-sandbox.");
                println!("Set one up: workctl sandbox set --image <image-with-the-agent-cli>");
                return false;
            }
            println!("Image:       {}", db.sandbox.image);
            if !db.sandbox.docker_args.is_empty() {
                println!("Extra flags: {}", db.sandbox.docker_args.join(" "));
            }
            if !db.sandbox.env.is_empty() {
                println!("Forwarded env: {}", db.sandbox.env.join(", "));
                report_unset_env(&db.sandbox.env);
            }
            if let Some(dir) = workdir {
                match docker_wrapper(&db.sandbox, &dir) {
                    Ok(argv) => println!("\nFor {}:\n  {}", dir.display(), argv.join(" ")),
                    Err(e) => println!("\nCannot expand for {}: {}", dir.display(), e),
                }
            }
            false
        }

        SandboxCommands::Clear => {
            db.sandbox = forge_core::SandboxConfig::default();
            println!("Sandbox cleared. Agents now refuse to run without --no-sandbox.");
            true
        }
    }
}

fn execute_supervisor(db_path: &Path, command: SupervisorCommands) -> bool {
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
            false
        }

        SupervisorCommands::Stop => {
            let Some(pids) = pids else {
                println!("No supervisor running (no {}).", pid_path.display());
                return false;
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
                return false;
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
        branches: step
            .branches
            .into_iter()
            .map(|b| FlowBranch {
                condition: b.condition,
                goto: b.goto,
            })
            .collect(),
        default: step.default,
        output: step.output,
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

    let dirty = execute_command(&mut db, &db_path, cli.command);
    if dirty {
        // The same arm, and the same fix, as `fctl`'s own dispatch: the
        // command has reported what it did, and this is the only place that
        // can say whether any of it outlived the process. Printing and falling
        // off the end left the mutation in the memory of a process one
        // statement from exiting, and told every caller that checks status —
        // the plugin's commands, the supervisor, the shell scripts around
        // both binaries — that it had landed. `forge-core` owns the two codes
        // so `workctl` and `fctl` cannot come to mean different things by
        // them.
        if let Err(e) = db.save(&db_path) {
            eprintln!("Failed to save: {}", e);
            std::process::exit(db.last_save_outcome().failure_exit_code());
        }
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
            let dir = std::env::temp_dir().join(format!("workctl-{}", name));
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

    fn register_five_step_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(FIVE_STEP_FLOW_YAML).unwrap();
        let steps = flow.steps.into_iter().map(convert_step).collect();
        db.register_flow("five-step", &flow.name, None, FIVE_STEP_FLOW_YAML, steps);
    }

    fn register_test_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(TEST_FLOW_YAML).unwrap();
        let steps = flow.steps.into_iter().map(convert_step).collect();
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
        );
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
        );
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
        );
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
        );
        assert!(dirty);
        let v = db.vendor_get("v").unwrap();
        assert_eq!(v.usage_tokens_field, Some("tokens".to_string()));
        assert_eq!(v.usage_cost_field, Some("cost_usd".to_string()));
    }

    #[test]
    fn vendor_preset_install_wires_claudes_cost_field() {
        let mut db = Database::new();
        execute_vendor(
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
        );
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
        );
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
        );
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
        run_flow_auto(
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

        run_flow_auto(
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
        run_flow_auto(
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
        );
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
        let steps = flow.steps.into_iter().map(convert_step).collect();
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
        let steps = flow.steps.into_iter().map(convert_step).collect();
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

        run_flow_auto(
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
        );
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

        run_flow_auto(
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

        run_flow_auto(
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
        );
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
        );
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
        );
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

        run_flow_auto(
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
            }
        ));
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                flow: "nope".into(),
                ..base()
            }
        ));
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                feature: Some("nope".into()),
                ..base()
            }
        ));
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
        );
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
        let steps = flow.steps.into_iter().map(convert_step).collect();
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
        );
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
        );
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
        );
        assert!(dirty);
        assert_eq!(
            db.features["auth"].claimed_by.as_deref(),
            Some("unidentified"),
            "the selected feature must be claimed, not just filtered on"
        );

        let on_disk = Database::load(&db_path).unwrap();
        assert_eq!(
            on_disk.features["auth"].claimed_by.as_deref(),
            Some("unidentified"),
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

        run_work(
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
        );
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

        run_loop(
            &mut db,
            p,
            LoopArgs {
                vendor: "nope".into(),
                ..loop_args("v", "test-flow")
            },
        );
        run_loop(
            &mut db,
            p,
            LoopArgs {
                flow: "nope".into(),
                ..loop_args("v", "test-flow")
            },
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
        run_loop(
            &mut db,
            Path::new("unused.plan"),
            loop_args("v", "test-flow"),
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
        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 10,
                max_stalls: 2,
                ..loop_args("v", "test-flow")
            },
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

        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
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
        let mut b = work_feature();
        b.id = "b".into();
        b.branch_name = "feature/b".into();
        b.dependencies.clear();
        b.parallel_safe = true;
        db.add_feature(a);
        db.add_feature(b);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                parallel: 2,
                ..loop_args("v", "test-flow")
            },
        );

        for id in ["a", "b"] {
            assert_eq!(
                db.features[id].claimed_by.as_deref(),
                Some("unidentified"),
                "{} was dispatched agent work but never claimed",
                id
            );
        }
        let on_disk = Database::load(&db_path).unwrap();
        for id in ["a", "b"] {
            assert_eq!(
                on_disk.features[id].claimed_by.as_deref(),
                Some("unidentified"),
                "{}'s claim must be on disk for a concurrent workctl to see it",
                id
            );
        }
    }

    /// Several features are driven in one round, and the agent calls really do
    /// overlap: three vendors that each sleep ~0.4s finish in well under the
    /// 1.2s a sequential run would need.
    #[test]
    fn batch_runs_agents_concurrently() {
        let store = TempStore::new("batch-parallel-test");
        let db_path = store.path();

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
        let steps = flow.steps.into_iter().map(convert_step).collect();
        db.register_flow("one", &flow.name, None, yaml, steps);
        db.vendor_register(
            "slow",
            "sh",
            vec!["-c".into(), "sleep 0.4; echo done".into()],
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

        let started = std::time::Instant::now();
        let worked = run_batch(&mut db, &db_path, &args, &ids);
        let elapsed = started.elapsed();

        assert_eq!(worked.len(), 3, "all three should have run");
        assert_eq!(db.flow_executions.len(), 3);
        assert!(
            db.flow_executions.values().all(|e| e.state.done),
            "each flow should finish"
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "3x0.4s agents should overlap; took {:?}",
            elapsed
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
        assert!(worked.is_empty());
        assert!(db.flow_executions.is_empty());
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
        assert_eq!(worked, vec!["auth".to_string()]);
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
        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 5,
                ..loop_args("v", "test-flow")
            },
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

        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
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
        run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                max_stalls: 99,
                ..loop_args("v", "test-flow")
            },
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
            docker_args: Vec::new(),
            env: Vec::new(),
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
        let root = std::env::temp_dir().join(name);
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

    #[test]
    fn wrapper_mounts_the_worktree_and_its_git_dir() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-wrapper-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();

        let joined = argv.join(" ");
        let wt_real = wt.canonicalize().unwrap().display().to_string();
        assert!(
            joined.contains(&format!("{}:{}", wt_real, wt_real)),
            "worktree not mounted: {}",
            joined
        );
        // The shared git dir lives in the main repo, not the worktree — without
        // it the agent could edit files but never commit.
        let gitdir = repo
            .canonicalize()
            .unwrap()
            .join(".git")
            .display()
            .to_string();
        assert!(joined.contains(&gitdir), "git dir not mounted: {}", joined);
        assert_eq!(argv[0], "docker");
        assert_eq!(argv.last().unwrap(), forge_agent::CMD_PLACEHOLDER);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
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
            env: Vec::new(),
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
            docker_args: vec!["--network".into(), "none".into()],
            env: Vec::new(),
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let flag_at = argv.iter().position(|a| a == "--network").unwrap();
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
            docker_args: Vec::new(),
            env: vec!["ANTHROPIC_API_KEY".into(), "OPENAI_API_KEY".into()],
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

    /// A value passed to --env would be written to the database in plaintext.
    #[test]
    fn set_refuses_an_env_value_and_points_at_the_alternative() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            SandboxCommands::Set {
                image: "agent:1".into(),
                docker_args: Vec::new(),
                env: vec!["ANTHROPIC_API_KEY=sk-secret".into()],
            },
        );
        assert!(!dirty, "a secret must not be stored");
        assert!(!db.sandbox.is_configured());
    }

    #[test]
    fn set_then_clear_round_trips() {
        let mut db = Database::new();
        assert!(execute_sandbox(
            &mut db,
            SandboxCommands::Set {
                image: "agent:1".into(),
                docker_args: vec!["--network".into()],
                env: Vec::new(),
            }
        ));
        assert!(db.sandbox.is_configured());
        assert!(execute_sandbox(&mut db, SandboxCommands::Clear));
        assert!(!db.sandbox.is_configured());
    }

    #[test]
    fn sandbox_survives_a_save_load_cycle() {
        let store = TempStore::new("sandbox-persist-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.sandbox = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--memory".into(), "2g".into()],
            env: vec!["ANTHROPIC_API_KEY".into()],
        };
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.sandbox.image, "agent:1");
        assert_eq!(loaded.sandbox.docker_args, vec!["--memory", "2g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);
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
        let dir = std::env::temp_dir().join("workctl-pidfile-test");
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
        let dir = std::env::temp_dir().join("workctl-pidfile-bad-test");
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

        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop);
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

        execute_supervisor(&db_path, SupervisorCommands::Status);
        assert!(!pid_path.exists(), "stale PID file should be cleaned up");
    }

    #[test]
    fn stop_reports_when_nothing_is_running() {
        let store = TempStore::new("stop-nothing-test");
        let db_path = store.path();
        // No PID file at all — must not panic, and must not create one.
        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop);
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

    /// workctl and fctl hand each other `--db` across six subprocess
    /// boundaries, and `fctl ensure-worktree` runs agents inside linked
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
    /// whose `.forgectl.yaml` named a store had two ledgers: `fctl` edited the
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
}
