// `workctl flow` subcommands, split out of harness.rs to keep it under
// ctl's 2000-line navigation ceiling (ctl/tests/source_layout.rs).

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
        /// Debugging only: let a `run:` step with no `container:` run on the
        /// host. Hidden from --help. Without it such a step is refused.
        #[arg(long = "debug-no-sandbox", hide = true)]
        no_sandbox: bool,
    },
    /// Run one flow file against an event log, with no registered flow and no
    /// plan store write. Running it again with the same --log resumes.
    Run {
        /// The flow file
        file: PathBuf,
        /// Run the file once and exit with its conclusion (the only mode)
        #[arg(long, required = true)]
        once: bool,
        /// The event log: created if absent, replayed if present
        #[arg(long)]
        log: PathBuf,
        #[arg(long)]
        vendor: String,
        /// Seconds before a vendor invocation is killed (0 waits forever)
        #[arg(long, default_value = "300")]
        timeout: u64,
        /// Print each prompt in full
        #[arg(long)]
        verbose: bool,
        /// Debugging only: let a `run:` step with no `container:` run on the
        /// host. Hidden from --help. Without it such a step is refused.
        #[arg(long = "debug-no-sandbox", hide = true)]
        no_sandbox: bool,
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
