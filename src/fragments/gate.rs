// --- Gate authority: flowd, not $FORGECTL_CAPS ---
//
// `flowd-gate-authority`: every gate-family command (`set-ci`, `set-review`,
// `merge-feature`, `set-default-branch`, `import`) sends a `gate` request to
// flowd over its unix socket instead of checking `$FORGECTL_CAPS` locally
// (`docs/technical/daemon.md` §4, §7). This module is the client side of
// that: it builds the request, sends it, and turns the answer into the exit
// code and message the caller (`run`/`run_shell`) owes.
//
// `merge-feature` is the one command this module does *not* fully resolve
// on its own: flowd's own sequence for it (§7.1) needs the feature's head
// sha, branch, and the caller's expected trunk tip — none of which exist
// until the plan store is loaded — so [`gate_precheck`] deliberately leaves
// it alone and `cmd::completion`'s `MergeFeature` arm calls [`send_gate`]
// itself, once it has that data in hand. Every other gate-family command
// needs nothing beyond its own CLI arguments, so `gate_precheck` resolves
// them at the same early point `check_capability` used to run at — before
// the plan store is even loaded, preserving the "a refused command must not
// touch the store" property `run`'s own comment already documents.

/// Why a gate request did not succeed, already carrying the exit code the
/// caller owes (`docs/technical/daemon.md` §4's client-side mapping).
pub struct GateFailure {
    message: String,
    exit_code: i32,
}

impl GateFailure {
    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    fn from_bound_error(err: forge_core::bound::BoundError) -> GateFailure {
        use forge_core::bound::BoundError;
        match err {
            BoundError::Refused(r) => GateFailure {
                message: match &r.fix {
                    Some(fix) => format!("{}\n{}", r.reason, fix),
                    None => r.reason,
                },
                exit_code: forge_core::exit::EXIT_CAPABILITY,
            },
            BoundError::Flowd {
                error_kind,
                message,
            } => GateFailure {
                message: format!("flowd error ({error_kind}): {message}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            // §4: "Socket unreachable ... is a refusal by the client, before
            // any request: exit EXIT_REFUSED (6)." No fallback to the old
            // local check, ever — the message `bound::gate` already built is
            // §4's exact fixed shape.
            BoundError::Unreachable(message) => GateFailure {
                message,
                exit_code: forge_core::exit::EXIT_REFUSED,
            },
            BoundError::Protocol(message) => GateFailure {
                message: format!("flowd protocol error: {message}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
        }
    }
}

/// This node's stable name for the repository, for flowd's `project`
/// matching (`policy.yaml`'s `project` field, `secret_grants.project`'s
/// existing precedent). Derived from the plan store's own path
/// (`<name>.plan`) rather than the invoking worktree's directory name,
/// because the store path is the one name in `Config` that the
/// git-common-dir walk (`forge_core::config::plan_store_path`) already makes
/// stable across every linked worktree of the same repository — the
/// worktree directory itself is not: `forgectl ensure-worktree` gives each
/// feature its own, differently-named checkout, and a policy entry keyed on
/// whichever one happened to run the command would not mean what an
/// operator wrote it to mean.
pub fn gate_project_name(config: &forge_core::config::Config) -> String {
    config
        .store_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The gate family's command name, spelled the way the wire protocol and
/// `policy.yaml`'s `commands:` list both spell it.
fn gate_command_name(command: &Commands) -> &'static str {
    match command {
        Commands::SetCi { .. } => "set-ci",
        Commands::SetReview { .. } => "set-review",
        Commands::MergeFeature { .. } => "merge-feature",
        Commands::SetDefaultBranch { .. } => "set-default-branch",
        Commands::Import { .. } => "import",
        other => unreachable!(
            "gate_command_name called for a non-gate command: {:?}",
            command_name(other)
        ),
    }
}

/// The feature id a gate command's request names — empty for the two
/// commands with no single feature to name (`set-default-branch`, `import`),
/// which only a wildcard `policy.yaml` `features:` entry can then match
/// (`crates/flowd/src/policy.rs`'s `feature_matches`).
fn gate_feature_id(command: &Commands) -> String {
    match command {
        Commands::SetCi { id, .. } => id.clone(),
        Commands::SetReview { id, .. } => id.clone(),
        Commands::MergeFeature { id, .. } => id.clone(),
        Commands::SetDefaultBranch { .. } => String::new(),
        Commands::Import { .. } => String::new(),
        other => unreachable!(
            "gate_feature_id called for a non-gate command: {:?}",
            command_name(other)
        ),
    }
}

/// Send one `gate` request to flowd and translate the answer.
///
/// `repo` is the caller's own repository — `merge-feature`'s only use for
/// it (flowd fetches the feature branch from this path, §7.1); the other
/// four commands' `args` don't need it, but the wire shape carries it
/// uniformly rather than making it `Option` for four fifths of the family.
///
/// `Ok` carries flowd's own `output` string — empty/echo for the four
/// policy-plus-audit commands, the pushed trunk sha's line for
/// `merge-feature`.
pub fn send_gate(
    config: &forge_core::config::Config,
    command: &str,
    feature_id: &str,
    args: serde_json::Value,
) -> Result<String, GateFailure> {
    let repo = config
        .project_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    let project = gate_project_name(config);
    let caller_command = format!("forgectl {}", command);
    forge_core::bound::gate(
        forge_core::bound::GateArgs {
            command,
            project: &project,
            feature_id,
            repo: &repo,
            args,
        },
        &config.flowd_socket.value,
        &caller_command,
    )
    .map(|outcome| outcome.output)
    .map_err(GateFailure::from_bound_error)
}

/// Resolve the flowd gate check for `command`, for the four gate-family
/// commands that carry everything their request needs in their own CLI
/// arguments — `set-ci`, `set-review`, `set-default-branch`, `import`.
/// `Ok(())` also covers every non-gate command (nothing to do) and
/// `merge-feature` (deliberately left to `cmd::completion`'s own arm — see
/// this module's doc comment).
///
/// Called at the same early point `check_capability` used to run at, before
/// the plan store is loaded: a refused command must not touch the store,
/// and none of these four needs one to build its request.
pub fn gate_precheck(
    command: &Commands,
    config: &forge_core::config::Config,
) -> Result<(), GateFailure> {
    if required_capability(command) != Some(Capability::Gate) {
        return Ok(());
    }
    // `Commands::Pr { command: PrCommands::Merge { .. } }` is `pr merge`'s
    // hidden gh-compatible alias for `merge-feature` (`cmd/pr.rs` dispatches
    // it straight into the same `Commands::MergeFeature` arm), so it needs
    // the plan-store data `merge-feature` itself needs and is deferred the
    // same way, for the same reason.
    if matches!(command, Commands::MergeFeature { .. })
        || matches!(
            command,
            Commands::Pr {
                command: crate::PrCommands::Merge { .. }
            }
        )
    {
        return Ok(());
    }
    let cmd_name = gate_command_name(command);
    let feature_id = gate_feature_id(command);
    send_gate(config, cmd_name, &feature_id, serde_json::json!({})).map(|_| ())
}
