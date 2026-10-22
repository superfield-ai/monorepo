use clap::{Parser, Subcommand, ValueEnum};
use forge_core::exit::CommandOutcome;
use forge_core::{
    Budget, Database, Feature, FeatureStatus, FeedbackOutcome, FlowStep, PromptDelivery,
    FlowTrigger, SpinCheckConfig, StartOptions, VendorOutput, VersionOrigin, VersionStatus,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

// The confinement mechanism itself now lives in `forge-sandbox`, shared with
// `forge-ci` (`ci-runs-unconfined`). Imported by name rather than qualified
// everywhere below, so every existing call site and test in this file that
// already read as `docker_argv(...)`, `effective_network(...)`, etc. keeps
// compiling unchanged.
use forge_sandbox::{docker_argv, effective_network, owner_of, owner_of_path, sandbox_summary};
// The default-value constants are asserted against by name only in this
// file's own tests (the production code reads them indirectly, through
// `docker_argv`/`sandbox_summary`), so this import is test-only: brought in
// unconditionally, it is unused in the non-test build and trips `-D
// warnings` there.
#[cfg(test)]
use forge_sandbox::{
    DEFAULT_SANDBOX_CPUS, DEFAULT_SANDBOX_MEMORY, DEFAULT_SANDBOX_PIDS, SANDBOX_UNLIMITED,
};

mod flow_engine;
use flow_engine::RunConfig;

mod eval_cmd;
mod execution_store;
mod merge_gate;
use merge_gate::MergeHold;
mod trunk_merge;
use trunk_merge::{find_worktree, merge_trunk_before_sync, TrunkConflicts};
use execution_store::{
    classify_with_liveness, ExecutionRecord, ExecutionStore, RecoveryState, RuntimeIdentity, StopReason,
};
#[cfg(test)]
use execution_store::Liveness;
mod parking_store;
use parking_store::{ParkReason, ParkedRecord, ParkingStore, ResumeTrigger};
mod status;
mod vendor_policy;
use parking_store::RetryPolicy;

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
    /// Read-only view of every known worker attempt: feature, step, elapsed,
    /// remaining budget, parked reason and recovery condition, claim state.
    /// Each source is labelled when stale or unreachable; never fails for
    /// want of one.
    Status {
        /// Print the report as JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Release parked features so the loop tries them again
    ///
    /// A park is durable and shared (`<plan>.parking-store.json`), so a
    /// restart does not clear one; until this existed an operator released
    /// features by editing that JSON. Names features, a `--reason`, or both.
    /// A running `workctl run` admits what this releases on its next cycle.
    Unpark {
        /// Release every feature parked for this reason, e.g.
        /// `vendor-exhausted` after an outage parked a whole wave
        #[arg(long, value_parser = ParkReason::parse)]
        reason: Option<ParkReason>,
        /// Feature ids to release
        #[arg(value_name = "FEATURE")]
        features: Vec<String>,
    },
    /// Matched-corpus evaluation tooling: plan, run, report, capture.
    /// Needs no plan store and never spends model budget.
    Eval {
        #[command(subcommand)]
        command: eval_cmd::EvalCommands,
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
    /// Supervise workctl's own agent loop continuously: WAIT on no ready
    /// work instead of exiting, retry a transient infra failure with capped
    /// backoff, isolate a stuck or refused feature from the rest, and run
    /// until an explicit `--limit`/`--max-idle` bound or SIGTERM.
    ///
    /// Never shells out to `forgectl auto-loop` — that was this command's
    /// old design (`forge-supervisor` supervising a forge child process);
    /// `workctl-continuous-loop` replaced it with workctl driving its own
    /// `run_batch` in-process. See `docs/architecture.md`'s "The continuous
    /// loop: `workctl run`" section.
    Run {
        /// Agent vendor to drive, same meaning as `loop --vendor`.
        #[arg(long)]
        vendor: String,
        #[arg(long)]
        flow: String,
        #[arg(long, default_value = "forgectl")]
        forge: String,
        /// Merge features once the forge certifies every gate has passed.
        /// Needs the operator to have granted the `gate` capability on their
        /// own environment (`FORGECTL_CAPS=...,gate` or `=all`) — workctl
        /// never grants this to itself. Off by default.
        #[arg(long)]
        merge: bool,
        /// Let `--merge` take this feature although its explicit checklist has
        /// open items. Names one feature; repeat the flag for each one the
        /// operator accepts. An unfinished agent report still holds the merge.
        #[arg(long = "override-checklist", value_name = "FEATURE")]
        override_checklist: Vec<String>,
        #[arg(long)]
        no_worktree: bool,
        /// Refused: an unattended run never starts an agent unconfined.
        /// Use `workctl sandbox set --image <image>`, or `work --no-sandbox`
        /// for a supervised session.
        #[arg(long)]
        no_sandbox: bool,
        /// Consecutive no-progress attempts (including per-unit timeouts)
        /// before a feature is marked needs-operator and the loop moves on.
        #[arg(long, default_value = "2")]
        max_stalls: u32,
        #[arg(long, default_value = "25")]
        max_steps: u32,
        /// Per-agent-call timeout in seconds.
        #[arg(long, default_value = "300")]
        timeout: u64,
        #[arg(long)]
        verbose: bool,
        /// Seconds to wait, once idle, before rechecking for ready work.
        #[arg(long, default_value = "30")]
        idle_timeout: u64,
        /// Wall-clock budget, in seconds, for one unit of work — exceeding
        /// it marks that feature stalled and the loop moves on.
        #[arg(long, default_value = "300")]
        work_timeout: u64,
        /// Bounded one-shot mode: stop after this many units of work.
        /// Omit to run continuously.
        #[arg(long)]
        limit: Option<u32>,
        /// Bounded one-shot mode: stop after this many consecutive idle
        /// cycles (no ready work). Omit to wait indefinitely.
        #[arg(long)]
        max_idle: Option<u32>,
        /// Backoff before the first retry of a transient infra failure.
        #[arg(long, default_value = "5")]
        backoff_initial: u64,
        /// Backoff cap — the schedule doubles from `--backoff-initial` up to
        /// this value.
        #[arg(long, default_value = "80")]
        backoff_cap: u64,
        /// Retries of a transient failure before it becomes a permanent,
        /// needs-operator refusal.
        #[arg(long, default_value = "5")]
        backoff_max_attempts: u32,
        /// Seconds a durable execution record may go without a checkpoint
        /// before it is treated as stalled — both live (a per-unit timeout
        /// marks it immediately) and when a restarted supervisor reconciles
        /// persisted state at startup (`RecoveryState::Resumable` vs.
        /// `Live`).
        #[arg(long, default_value = "300")]
        stall_timeout: u64,
        /// Seconds an abandoned attempt with real progress on file is kept
        /// out of this loop's own selection after its claim is released.
        #[arg(long, default_value = "60")]
        cooldown: u64,
        /// Print the resolved configuration, then exit without dispatching
        /// anything.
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
    /// Start a flow from an observable represented by its Actions-shaped `on:`.
    Trigger {
        id: String,
        #[arg(long)]
        event: TriggerEvent,
        /// The branch whose SHA moved (`push`) or feature branch (`pull_request`).
        #[arg(long)]
        branch: Option<String>,
        /// Required for `push`: the observed new branch SHA.
        #[arg(long)]
        sha: Option<String>,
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
        /// Pin each prompt step's context before it runs and capture what it
        /// delivered and said, in this namespace store. Off unless given.
        #[arg(long)]
        context_store: Option<String>,
        /// Capture this session log file after each prompt step, in the
        /// `--context-store` namespace. Repeatable. Needs `--context-store`.
        #[arg(long = "context-log", requires = "context_store")]
        context_log: Vec<std::path::PathBuf>,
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

#[derive(Clone, Copy, ValueEnum)]
enum TriggerEvent {
    Push,
    PullRequest,
    WorkflowDispatch,
}

impl TriggerEvent {
    fn trigger(self) -> FlowTrigger {
        match self {
            Self::Push => FlowTrigger::Push,
            Self::PullRequest => FlowTrigger::PullRequest,
            Self::WorkflowDispatch => FlowTrigger::WorkflowDispatch,
        }
    }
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
        /// The agent CLI this vendor runs, when it is not the id: `claude`
        /// for a vendor registered as `claude-sd`. Chooses the login profile.
        #[arg(long)]
        harness: Option<String>,
        /// The `credentials:` entry this vendor logs in with, when it is not
        /// the harness's own entry (`claude-sd` for `credentials.claude-sd`).
        #[arg(long)]
        login: Option<String>,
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
    /// Read and clear the provider-scoped circuit breaker every run on this
    /// plan shares (`<plan>.vendor-breaker.json`)
    Breaker {
        #[command(subcommand)]
        command: BreakerCommands,
    },
}

/// `ctl-vendor-breaker-operator-controls`: the breaker decides which vendors
/// a run may call, and until this existed an operator could only read it, or
/// close it, by hand-editing the sidecar JSON under a live loop.
#[derive(Subcommand)]
enum BreakerCommands {
    /// Show every vendor's breaker, or one vendor's
    Show {
        /// Vendor id; omit for all of them
        id: Option<String>,
    },
    /// Close a vendor's breaker and clear its recorded spend, so the next
    /// run calls it again. A running `workctl run` honours this on its next
    /// recheck — no restart.
    Reset {
        id: String,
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
        /// Grant the agent's confined container the underlying privilege a
        /// nested container engine needs to run containers of its own.
        /// Relaxes `--cap-drop=ALL`, `no-new-privileges` and the non-root
        /// `--user` default for this container only — never mounts or
        /// proxies the host's docker socket. The agent's own image is
        /// responsible for including or self-bootstrapping whichever
        /// container tool it wants and running that tool's own daemon
        /// itself.
        #[arg(long)]
        nested_containers: bool,
        /// A host the agent may reach through workctl's egress proxy on top
        /// of its vendor login's own hosts, repeatable — a package registry
        /// a build fetches from (e.g. --egress-host index.crates.io
        /// --egress-host static.crates.io). Any host not named stays refused
        #[arg(long = "egress-host")]
        egress_hosts: Vec<String>,
        /// Mount the host's cargo registry ($CARGO_HOME/registry, else
        /// ~/.cargo/registry) read-only under a private CARGO_HOME, so a
        /// build fetches nothing the host already has
        #[arg(long)]
        cargo_registry: bool,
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
        Commands::Vendor { command } => execute_vendor(db, db_path, command),
        Commands::Unpark { reason, features } => execute_unpark(db_path, reason, &features),
        Commands::Supervisor { command } => execute_supervisor(db_path, command),
        Commands::Status { json } => {
            let flowd_socket = db.config().flowd_socket.value.clone();
            status::run(db_path, &flowd_socket, Ok(&*db), json)
        }
        Commands::Sandbox { command } => execute_sandbox(db, command),
        Commands::Eval { command } => eval_cmd::execute_eval(db_path, &command),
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
        } => {
            let caller = caller_identity(db);
            run_work(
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
            &caller,
        )
        },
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
        } => {
            let caller = caller_identity(db);
            run_loop(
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
            &caller,
        )
        },
        Commands::Run {
            vendor,
            flow,
            forge,
            merge,
            override_checklist,
            no_worktree,
            no_sandbox,
            max_stalls,
            max_steps,
            timeout,
            verbose,
            idle_timeout,
            work_timeout,
            limit,
            max_idle,
            backoff_initial,
            backoff_cap,
            backoff_max_attempts,
            stall_timeout,
            cooldown,
            dry_run,
        } => {
            if let Err(e) = refuse_unattended_unconfined(db, db_path, no_sandbox) {
                eprintln!("Error: {}", e);
                return CommandOutcome::refused();
            }
            let cfg = ContinuousConfig {
                vendor,
                flow,
                forge,
                merge,
                override_checklist,
                worktree: !no_worktree,
                allow_unsandboxed: no_sandbox,
                max_steps,
                timeout,
                verbose,
                max_stalls,
                idle_timeout: Duration::from_secs(idle_timeout),
                work_timeout: Duration::from_secs(work_timeout),
                limit,
                max_idle,
                backoff: BackoffPolicy {
                    initial_secs: backoff_initial,
                    cap_secs: backoff_cap,
                    max_attempts: backoff_max_attempts,
                },
                stall_timeout: Duration::from_secs(stall_timeout),
                cooldown: Duration::from_secs(cooldown),
                park_probe: DEFAULT_PARK_PROBE,
            };
            if dry_run {
                println!("=== workctl run (continuous), dry run ===");
                println!("vendor: {}   flow: {}   forge: {}", cfg.vendor, cfg.flow, cfg.forge);
                println!(
                    "merge: {}   worktree: {}   sandboxed: {}",
                    cfg.merge, cfg.worktree, !cfg.allow_unsandboxed
                );
                println!(
                    "idle-timeout: {}s   work-timeout: {}s   max-stalls: {}",
                    cfg.idle_timeout.as_secs(),
                    cfg.work_timeout.as_secs(),
                    cfg.max_stalls
                );
                println!(
                    "limit: {}   max-idle: {}",
                    cfg.limit.map(|n| n.to_string()).unwrap_or_else(|| "none (continuous)".to_string()),
                    cfg.max_idle.map(|n| n.to_string()).unwrap_or_else(|| "none (waits indefinitely)".to_string()),
                );
                println!(
                    "backoff: {}s, doubling, capped at {}s, {} attempt(s) before needs-operator",
                    cfg.backoff.initial_secs, cfg.backoff.cap_secs, cfg.backoff.max_attempts
                );
                println!(
                    "stall-timeout: {}s   cooldown: {}s",
                    cfg.stall_timeout.as_secs(),
                    cfg.cooldown.as_secs()
                );
                return CommandOutcome::ok();
            }
            let shutdown = install_sigterm_handler();
            let caller = caller_identity(db);
            run_continuous(db, db_path, cfg, &caller, shutdown, print_continuous_event)
        }
    }
}

/// `workctl unpark`: drop durable parking records by reason, by feature id,
/// or both, and say what came back. Named selectors only — a bare `unpark`
/// prints what is parked and refuses, because "release everything" is not a
/// thing an operator means by accident in the middle of a recovery.
fn execute_unpark(db_path: &Path, reason: Option<ParkReason>, features: &[String]) -> CommandOutcome {
    let parking = ParkingStore::at(db_path);
    // Read first, so a store that cannot be read is an engineering error
    // naming the file rather than a half-applied release.
    let parked = match parking.all() {
        Ok(parked) => parked,
        Err(e) => {
            eprintln!("Engineering error: {}", e);
            eprintln!(
                "Nothing was released. Fix or remove {} and run this again.",
                parking.data_path().display()
            );
            return CommandOutcome::failed();
        }
    };
    if reason.is_none() && features.is_empty() {
        if parked.is_empty() {
            println!("Nothing is parked ({}).", parking.data_path().display());
        } else {
            println!("Parked features ({}):", parking.data_path().display());
            for r in &parked {
                println!(
                    "  {:<24} {:<16} {}",
                    r.feature_id,
                    r.reason.as_str(),
                    status::recovery_condition(r, now_secs())
                );
            }
        }
        println!("\nName what to release:  workctl unpark <feature>...  |  workctl unpark --reason <reason>");
        return CommandOutcome::refused();
    }

    let mut released: Vec<ParkedRecord> = Vec::new();
    let mut store_error = None;
    if let Some(reason) = reason {
        match parking.release_reason(reason) {
            Ok(records) => released.extend(records),
            Err(e) => store_error = Some(e),
        }
    }
    let mut not_parked: Vec<&str> = Vec::new();
    for id in features {
        if released.iter().any(|r| &r.feature_id == id) {
            continue;
        }
        match parked.iter().find(|r| &r.feature_id == id) {
            Some(record) => match parking.release(id) {
                Ok(true) => released.push(record.clone()),
                Ok(false) => not_parked.push(id),
                Err(e) => store_error = Some(e),
            },
            None => not_parked.push(id),
        }
    }
    if let Some(e) = store_error {
        eprintln!("Error: {}", e);
        return CommandOutcome::failed();
    }
    for r in &released {
        println!(
            "released {} (parked {} at {}{})",
            r.feature_id,
            r.reason.as_str(),
            r.first_parked_at,
            r.evidence.as_deref().map(|e| format!(": {}", first_line(e, 100))).unwrap_or_default()
        );
    }
    for id in &not_parked {
        println!("not parked: {}", id);
    }
    if released.is_empty() {
        println!("Nothing released. `workctl unpark` with no arguments lists what is parked.");
        return CommandOutcome::refused();
    }
    println!(
        "\n{} feature(s) released. A running `workctl run` admits them on its next cycle.",
        released.len()
    );
    CommandOutcome::ok()
}

/// `workctl vendor breaker show|reset`. Reads and writes the breaker sidecar
/// only; the plan store is consulted for one thing, whether the vendor id an
/// operator typed is a vendor at all.
fn execute_breaker(db: &Database, db_path: &Path, command: BreakerCommands) -> CommandOutcome {
    let store = vendor_policy::BreakerStore::at(db_path);
    let now = now_secs();
    match command {
        BreakerCommands::Show { id } => {
            let breaker = match store.load() {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Engineering error: {}", e);
                    return CommandOutcome::failed();
                }
            };
            let views = match &id {
                None => vendor_policy::breaker_views(&breaker, now),
                Some(id) => match breaker.states.get(id) {
                    Some(_) => vendor_policy::breaker_views(&breaker, now)
                        .into_iter()
                        .filter(|v| &v.vendor_id == id)
                        .collect(),
                    // Nothing recorded for a registered vendor is an answer:
                    // closed, never failed. An id that is not a vendor at all
                    // is not, so that one refuses by name.
                    None if db.vendor_get(id).is_some() => vec![vendor_policy::closed_view(id)],
                    None => {
                        println!("vendor not found: {}. Run `workctl vendor list`.", id);
                        return CommandOutcome::refused();
                    }
                },
            };
            print!("{}", vendor_policy::render_breakers(&views, now, store.data_path()));
            CommandOutcome::ok()
        }
        BreakerCommands::Reset { id } => match store.reset(&id) {
            Ok(Some(was)) => {
                println!(
                    "reset {}: was {} (failures {}, opens {}, spent ${:.4}, last failure {})",
                    id,
                    if was.open_until > now {
                        format!("open for another {}s", was.open_until.saturating_sub(now))
                    } else {
                        "closed".to_string()
                    },
                    was.consecutive_failures,
                    was.consecutive_opens,
                    was.spent_usd,
                    was.last_failure.as_deref().unwrap_or("none"),
                );
                println!("A running `workctl run` calls {} again on its next recheck.", id);
                CommandOutcome::ok()
            }
            Ok(None) if db.vendor_get(&id).is_some() => {
                println!("{}'s breaker is already closed with nothing recorded; nothing to reset.", id);
                CommandOutcome::ok()
            }
            Ok(None) => {
                println!("vendor not found: {}. Run `workctl vendor list`.", id);
                CommandOutcome::refused()
            }
            Err(e) => {
                eprintln!("Engineering error: {}", e);
                eprintln!(
                    "Nothing was reset. Fix or remove {} and run this again.",
                    store.data_path().display()
                );
                CommandOutcome::failed()
            }
        },
    }
}

fn execute_vendor(db: &mut Database, db_path: &Path, command: VendorCommands) -> CommandOutcome {
    match command {
        VendorCommands::Breaker { command } => execute_breaker(db, db_path, command),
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
            harness,
            login,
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
                        if let Err(e) =
                            db.vendor_set_usage_fields(&id, usage_tokens_field, usage_cost_field)
                        {
                            println!("Warning: failed to set usage fields for {}: {}", id, e);
                        }
                    }
                    if harness.is_some() || login.is_some() {
                        if let Err(e) = db.vendor_set_login(&id, harness, login) {
                            println!("Warning: failed to set login for {}: {}", id, e);
                        }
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
                        if let Err(e) =
                            db.vendor_set_usage_fields(&target, None, preset.usage_cost_field())
                        {
                            println!("Warning: failed to set usage fields for {}: {}", target, e);
                        }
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
        context: None,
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
            let steps: Vec<FlowStep> = parsed.steps;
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
            match forge_flow::parse_flow_yaml_named(&yaml, &file.display().to_string()) {
                Ok(flow) => {
                    let triggers = flow.triggers.clone();
                    let steps = flow.steps;
                    db.register_flow(&id, &flow.name, flow.vendor, &yaml, steps);
                    db.flow_set_triggers(&id, triggers).expect("registered flow exists");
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
                    // `workctl-flow-show-dry-run`: grants live solely in
                    // flowd's own config now (`/etc/flowd/config.yaml`,
                    // `docs/technical/daemon.md` §5.1), unreadable by this
                    // process's uid — so a real audit asks flowd itself,
                    // per step, with `dry_run: true` (daemon.md §4's one
                    // non-acting request), and prints flowd's own verdict
                    // verbatim rather than a locally guessed one.
                    let flowd_socket = db.config().flowd_socket.value.clone();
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
                        let verdict =
                            forge_ci::exec::RunExecutor.dry_run_step(step, None, &flowd_socket, "");
                        for line in forge_ci::exec::describe_lines(&step.id, &verdict) {
                            println!("{}", line);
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
            match db.flow_start_for_trigger_with_options(
                &id,
                FlowTrigger::WorkflowDispatch,
                start.into_options(),
            ) {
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

        FlowCommands::Trigger { id, event, branch, sha } => {
            let valid = match event {
                TriggerEvent::Push => branch.as_deref().is_some_and(|b| !b.is_empty()) && sha.as_deref().is_some_and(|s| !s.is_empty()),
                TriggerEvent::PullRequest => branch.as_deref().is_some_and(|b| b.starts_with("feature/")),
                TriggerEvent::WorkflowDispatch => true,
            };
            if !valid {
                println!("Error: push requires --branch and --sha; pull_request requires a feature/ --branch");
                return CommandOutcome::refused();
            }
            match db.flow_start_for_observed_trigger(&id, event.trigger(), sha.as_deref()) {
                Ok(exec_id) => { println!("=== Execution: {} ===", exec_id); CommandOutcome::changed() }
                Err(e) => { println!("Error: {}", e); CommandOutcome::refused() }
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
            context_store,
            context_log,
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
                context: context_store.map(|store_dir| ContextSettings { store_dir, session_logs: context_log }),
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
    /// Each vendor the run can reach under its own resolved wrapper, or None
    /// when explicitly unconfined.
    sandbox: Option<vendor_policy::VendorSandboxes>,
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
    /// The context namespace each prompt step is pinned and captured in. `None`
    /// is off, which is the default (`flow auto --context-store` sets it).
    context: Option<ContextSettings>,
    /// Set by a feature-bound run that stopped because an `expect: json` reply
    /// held no JSON object even after the follow-up. The round is still
    /// unclean, but the work it committed is real, so the caller can sync it.
    unanswered_verdict: Option<&'a std::cell::Cell<bool>>,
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
            context: None,
            unanswered_verdict: None,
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
    if let Err(e) = vendor_policy::resolve_policy(db, vendor_id) {
        println!("{}", e);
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
        context: opts.context.clone(),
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
        context: opts.context.clone(),
    };

    // The flow's own `vendor:` field decides the vendor for this execution's
    // steps, as it does everywhere else; the sandboxes cover that vendor.
    let flow_id = db.flow_executions.get(exec_id).map(|e| e.flow_id.clone()).unwrap_or_default();
    let spec = vendor_policy::effective_spec(db, &flow_id, vendor_id);
    let invoke_opts = forge_agent::InvokeOptions {
        timeout: Duration::from_secs(opts.timeout),
        cwd: opts.cwd.clone(),
        sandbox: None,
    };
    let redact_names = db.sandbox.env.clone();
    let resolved = match vendor_policy::resolve_policy(db, &spec) {
        Ok(r) => r.with_sandboxes(opts.sandbox.clone()),
        Err(e) => {
            println!("{}", e);
            return CommandOutcome::refused();
        }
    };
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
        let ctx = PromptContext::new(db, db_path, feature);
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

        // The policy walk: ordered vendors, classified failures, the shared
        // breaker, and the invocation record persisted before each call.
        // Vendor errors, timeouts and the sandbox import are all inside it.
        let visit = db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.executed.len() as u32 + 1)
            .unwrap_or(steps);
        let step = db
            .flow_executions
            .get(exec_id)
            .and_then(|e| db.flow_get(&e.flow_id))
            .and_then(|f| f.steps.iter().find(|s| s.id == step_name));
        let required = step.map(vendor_policy::required_capabilities).unwrap_or_default();
        let expect_json = step.is_some_and(|s| matches!(s.expect, forge_core::FlowExpect::Json));
        let request = forge_agent::policy::FailoverRequest {
            exec_id: exec_id.to_string(),
            step_id: step_name.clone(),
            step_number: visit,
            prompt,
            required_capabilities: required,
        };
        let call = vendor_policy::invoke_step(db_path, &resolved, &invoke_opts, &request);
        let call = vendor_policy::json_verdict_reask(&resolved, &invoke_opts, expect_json, call);
        let (reply, duration) = match call {
            vendor_policy::StepCall::Reply { reply, duration, recovered, vendor_id: by, .. } => {
                if recovered {
                    println!("reply recovered from the invocation record ({}), not re-asked", by);
                }
                (reply, duration)
            }
            vendor_policy::StepCall::Exhausted { message, .. } => {
                eprintln!("{}", message);
                eprintln!("Execution {} left at step {}; resume with:", exec_id, step_name);
                eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return CommandOutcome::failed().and_changed();
            }
            vendor_policy::StepCall::Engineering { message } => {
                eprintln!("Vendor error: {}", message);
                eprintln!(
                    "Execution {} left at step {}; fix the vendor and resume with:",
                    exec_id, step_name
                );
                eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return CommandOutcome::failed().and_changed();
            }
        };

        // Redact before printing or persisting: the execution log keeps replies
        // verbatim, so an echoed credential would be stored in plaintext.
        let reply = redact_secrets(&reply, &redact_names);
        if verbose {
            println!("--- reply ({:.1}s) ---\n{}", duration.as_secs_f64(), reply);
        } else {
            println!("reply ({:.1}s): {}", duration.as_secs_f64(), first_line(&reply, 100));
        }

        match db.flow_advance(exec_id, &reply) {
            Ok(Some(next)) => println!("-> {}", next),
            Ok(None) => println!("-> done"),
            Err(e) => {
                println!("Could not advance: {}", e);
                println!("The vendor's reply may not match what the step expects (e.g. non-JSON");
                println!("for an `expect: json` step). Inspect it with --verbose.");
                if expect_json && forge_flow::json_reply::holds_no_json_object(&reply) {
                    if let Some(flag) = opts.unanswered_verdict {
                        flag.set(true);
                    }
                }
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
