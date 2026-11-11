// SCOUT(forgectl-gate-authority-not-caller-chosen) DOC: decision pending: if set-ci, set-default-branch, import and
// adopt-merged leave the gate family, reword this header to name only the commands that still send a gate request.
// --- Gate authority: flowd ---
//
// `flowd-gate-authority`: every gate-family command (`set-ci`,
// `merge-feature`, `set-default-branch`, `import`) sends a `gate` request to
// flowd over its unix socket, and nothing local decides it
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
// them early, before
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

    pub fn from_client_error(err: forge_flowd_client::ClientError) -> GateFailure {
        use forge_flowd_client::ClientError;
        use forge_flowd_protocol::ProtocolError;
        match err {
            ClientError::Protocol(ProtocolError::Unauthenticated(msg)) => GateFailure {
                message: format!("flowd authentication failed: {msg}"),
                exit_code: forge_core::exit::EXIT_CAPABILITY,
            },
            ClientError::Protocol(ProtocolError::PolicyDenied(reason)) => GateFailure {
                message: format!("flowd policy denial: {reason}"),
                exit_code: forge_core::exit::EXIT_CAPABILITY,
            },
            ClientError::Protocol(ProtocolError::InvalidRequest(msg)) => GateFailure {
                message: format!("invalid request: {msg}"),
                exit_code: forge_core::exit::EXIT_USAGE,
            },
            ClientError::Protocol(ProtocolError::UnsupportedProtocol(msg)) => GateFailure {
                message: format!("unsupported protocol: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Protocol(ProtocolError::ResourceExhausted(msg)) => GateFailure {
                message: format!("resource exhausted: {msg}"),
                exit_code: forge_core::exit::EXIT_REFUSED,
            },
            ClientError::Protocol(ProtocolError::StalePrecondition(msg)) => GateFailure {
                message: format!("stale precondition: {msg}"),
                exit_code: forge_core::exit::EXIT_REFUSED,
            },
            ClientError::Protocol(ProtocolError::WrongIdentity { expected, got }) => GateFailure {
                message: format!("server identity mismatch: expected {expected}, got {got}"),
                exit_code: forge_core::exit::EXIT_REFUSED,
            },
            ClientError::Protocol(ProtocolError::Unavailable(msg)) => GateFailure {
                message: format!(
                    "flowd is not running: {msg}\n  Check: {}\n  {}",
                    forge_core::flowd_unit::status_command(),
                    forge_core::bound::DEV_DAEMON_HINT
                ),
                exit_code: forge_core::exit::EXIT_REFUSED,
            },
            ClientError::Protocol(ProtocolError::Cancelling(msg)) => GateFailure {
                message: format!("cancelling: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Protocol(ProtocolError::Cancelled(msg)) => GateFailure {
                message: format!("cancelled: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Protocol(ProtocolError::ResultExpired(msg)) => GateFailure {
                message: format!("result expired: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Protocol(ProtocolError::ExecutionFailed(msg)) => GateFailure {
                message: format!("execution failure: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Protocol(ProtocolError::UnknownOutcome(msg)) => GateFailure {
                message: format!("unknown outcome: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Tls(msg) => GateFailure {
                message: format!("TLS error: {msg}"),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Timeout => GateFailure {
                message: "flowd operation timed out".to_string(),
                exit_code: forge_core::exit::EXIT_FAILED,
            },
            ClientError::Transport(msg) => {
                let msg_lower = msg.to_lowercase();
                if msg_lower.contains("connection refused")
                    || msg_lower.contains("broken pipe")
                    || msg_lower.contains("connection reset")
                {
                    GateFailure {
                        message: format!(
                    "flowd is not running: {msg}\n  Check: {}\n  {}",
                    forge_core::flowd_unit::status_command(),
                    forge_core::bound::DEV_DAEMON_HINT
                ),
                        exit_code: forge_core::exit::EXIT_REFUSED,
                    }
                } else {
                    GateFailure {
                        message: format!("transport error: {msg}"),
                        exit_code: forge_core::exit::EXIT_FAILED,
                    }
                }
            }
            other => GateFailure {
                message: format!("{other}"),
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
        Commands::MergeFeature { .. } => "merge-feature",
        Commands::ReleaseTag { .. } => "release-tag",
        // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: drop adopt-merged (and set-ci,
        // set-default-branch, import) from the gate-family classifier if their round trip is removed; keep in sync
        // with is_gate_command in capabilities.rs and the gate_commands() test in tests/gate_authority.rs.
        Commands::AdoptMerged { .. } => "adopt-merged",
        Commands::SetDefaultBranch { .. } => "set-default-branch",
        Commands::Import { .. } => "import",
        other => unreachable!(
            "gate_command_name called for a non-gate command: {:?}",
            command_name(other)
        ),
    }
}

// SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: trim the SetCi, AdoptMerged,
// SetDefaultBranch and Import arms (and this doc comment's mention of the two id-less commands) in step with
// gate_command_name above, or the unreachable! fallthrough is the only thing left to catch them.
/// The feature id a gate command's request names — empty for the two
/// commands with no single feature to name (`set-default-branch`, `import`),
/// which only a wildcard `policy.yaml` `features:` entry can then match
/// (`crates/flowd/src/policy.rs`'s `feature_matches`).
fn gate_feature_id(command: &Commands) -> String {
    match command {
        Commands::SetCi { id, .. } => id.clone(),
        Commands::MergeFeature { id, .. } => id.clone(),
        Commands::ReleaseTag { group, .. } => group.clone(),
        Commands::AdoptMerged { id, .. } => id.clone(),
        Commands::SetDefaultBranch { .. } => String::new(),
        Commands::Import { .. } => String::new(),
        other => unreachable!(
            "gate_feature_id called for a non-gate command: {:?}",
            command_name(other)
        ),
    }
}

/// Whether this node's configuration names a flowd at all (a socket or an
/// endpoint set by some layer above the built-in default). A node that names
/// none has no protected executor.
pub fn node_names_a_flowd(config: &forge_core::config::Config) -> bool {
    config.flowd_socket.is_set() || config.flowd_endpoint.is_set()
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
    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: this lazy spawn starts flowd for every
    // planner command that reaches send_gate (adopt-merged today); under planner only the plan-only commands must not
    // reach here, or the strategy and AGENTS.md must say adopt-merged starts flowd.
    // `forgectl-merge-feature-spawns-flowd-like-run-ci`: a flowd that exited
    // for being idle is started here the same way `run-ci` and `ci-exec`
    // start it, on the first refused connect, so a loop that waited on CI does not
    // fail at its last step. A refusal after a spawn attempt names the spawn.
    send_gate_with_spawn(
        config,
        command,
        feature_id,
        args,
        forge_ci::lazy_spawn::ensure_flowd_reachable,
    )
}

/// [`send_gate`] with the lazy-spawn step given, so a test can stand in for
/// the real `flowd` binary launch.
pub fn send_gate_with_spawn(
    config: &forge_core::config::Config,
    command: &str,
    feature_id: &str,
    args: serde_json::Value,
    ensure_reachable: impl FnOnce(&std::path::Path) -> forge_ci::lazy_spawn::SpawnOutcome,
) -> Result<String, GateFailure> {
    if !config.is_flowd_v1() {
        return send_gate_v2(config, command, feature_id, args);
    }
    // Opt-in v1 retirement: with nothing configured the v1 path is
    // unchanged. `flowd.v1_downgrade: refuse` requires an unexpired
    // `flowd.v1_migration_expires_at`, and an expiry that has passed
    // refuses on its own. Refusal happens before the socket is opened.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    authorize_v1_gate(config, now)?;
    let socket = &config.flowd_socket.value;
    let attempt = || send_gate_v1(config, command, feature_id, args.clone());
    // The first connect is the only one when flowd answers. Only a refused
    // connect starts flowd, so a reachable socket sees exactly one client.
    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: the refused-connect branch below is
    // where flowd gets spawned (CTL-N-6); drop the spawn for plan-only commands if the owner removes their round trip.
    match attempt() {
        Err(forge_core::bound::BoundError::Unreachable(first)) => {
            let spawned = ensure_reachable(socket);
            let retry = match spawned {
                forge_ci::lazy_spawn::SpawnOutcome::Spawned
                | forge_ci::lazy_spawn::SpawnOutcome::AlreadyReachable => attempt(),
                _ => Err(forge_core::bound::BoundError::Unreachable(first)),
            };
            retry.map_err(|err| {
                let mut failure = GateFailure::from_bound_error(err);
                failure.message =
                    forge_ci::lazy_spawn::with_spawn_note(failure.message, &spawned, socket);
                failure
            })
        }
        other => other.map_err(GateFailure::from_bound_error),
    }
}

fn send_gate_v1(
    config: &forge_core::config::Config,
    command: &str,
    feature_id: &str,
    args: serde_json::Value,
) -> Result<String, forge_core::bound::BoundError> {
    let repo = if let Some(r) = args.get("repo").and_then(|v| v.as_str()) {
        PathBuf::from(r)
    } else {
        config.project_root.clone().unwrap_or_else(|| PathBuf::from("."))
    };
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
}

/// The v1 gate path's opt-in migration check, with the clock passed in.
///
/// Does nothing unless `flowd.v1_downgrade: refuse` is set or a
/// `flowd.v1_migration_expires_at` is configured (then only an expired one
/// refuses). The refusal text names the keys.
pub fn authorize_v1_gate(
    config: &forge_core::config::Config,
    now: u64,
) -> Result<(), GateFailure> {
    let expiry = config.flowd_v1_migration_expires_at.value;
    if !config.flowd_v1_refuse.value && expiry.is_none() {
        return Ok(());
    }
    let migration = expiry.map(|expires_at| forge_flowd_client::V1Migration { expires_at });
    forge_flowd_client::FallbackPolicy::authorize_v1(None, migration, now).map_err(|e| {
        GateFailure {
            message: format!(
                "{e}\n  The v1 unix-socket gate path is retired on this node: set \
                 flowd.v1_migration_expires_at to a future unix time (global config), remove \
                 flowd.v1_downgrade: refuse, or set flowd.endpoint to use v2"
            ),
            exit_code: forge_core::exit::EXIT_REFUSED,
        }
    })
}

pub fn send_gate_v2(
    config: &forge_core::config::Config,
    command: &str,
    feature_id: &str,
    args: serde_json::Value,
) -> Result<String, GateFailure> {
    use forge_flowd_client::{FlowdClient, GrpcFlowdClient};
    use forge_flowd_protocol::GateAction;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| GateFailure {
            message: format!("failed to initialize tokio runtime: {e}"),
            exit_code: forge_core::exit::EXIT_FAILED,
        })?;

    rt.block_on(async {
        let client_config = forge_ci::v2_attempt::client_config(config);

        let client = GrpcFlowdClient::connect(&client_config)
            .await
            .map_err(GateFailure::from_client_error)?;

        let action = match command {
            "set-ci" => GateAction::SetCi {
                feature_id: feature_id.to_string(),
                config: args.clone(),
            },
            "merge-feature" => GateAction::MergeFeature {
                feature_id: feature_id.to_string(),
                args: args.clone(),
            },
            "set-default-branch" => {
                let branch = args
                    .get("branch")
                    .and_then(|v| v.as_str())
                    .unwrap_or("main")
                    .to_string();
                GateAction::SetDefaultBranch { branch }
            }
            "import" => GateAction::Import { data: args.clone() },
            "release-tag" => GateAction::ReleaseTag {
                feature_id: feature_id.to_string(),
                args: args.clone(),
            },
            "adopt-merged" => GateAction::AdoptMerged {
                feature_id: feature_id.to_string(),
                args: args.clone(),
            },
            other => {
                return Err(GateFailure {
                    message: format!("unknown gate command: {other}"),
                    exit_code: forge_core::exit::EXIT_FAILED,
                });
            }
        };

        let session_id = "default-session";
        let canonical_args = forge_flowd_protocol::jcs::canonicalize(&args)
            .unwrap_or_else(|_| serde_json::to_string(&args).unwrap_or_default());
        let idempotency_key = format!(
            "gate:{command}:{feature_id}:{}",
            forge_flowd_protocol::jcs::digest(&canonical_args)
        );

        let val = client
            .perform_gate_with_recovery(session_id, action, idempotency_key)
            .await
            .map_err(GateFailure::from_client_error)?;

        let output = if let Some(out_str) = val.get("output").and_then(|v| v.as_str()) {
            out_str.to_string()
        } else if let Some(status) = val.get("status").and_then(|v| v.as_str()) {
            if status == "success" || status == "recovered" {
                String::new()
            } else {
                status.to_string()
            }
        } else {
            String::new()
        };

        Ok(output)
    })
}

// SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if set-ci, set-default-branch, import and
// adopt-merged leave the gate family, reword this doc comment to name only the commands gate_precheck still sends, and
// drop `Commands::AdoptMerged { .. }` from the early-return matches! below (it is listed only because it is gate-family today).
/// Resolve the flowd gate check for `command`, for the four gate-family
/// commands that carry everything their request needs in their own CLI
/// arguments — `set-ci`, `set-default-branch`, `import`.
/// `Ok(())` also covers every non-gate command (nothing to do) and
/// `merge-feature` (deliberately left to `cmd::completion`'s own arm — see
/// this module's doc comment).
///
/// Called early, before
/// the plan store is loaded: a refused command must not touch the store,
/// and none of these four needs one to build its request.
pub fn gate_precheck(
    command: &Commands,
    config: &forge_core::config::Config,
) -> Result<(), GateFailure> {
    if !is_gate_command(command) {
        return Ok(());
    }
    // `Commands::Pr { command: PrCommands::Merge { .. } }` is `pr merge`'s
    // hidden gh-compatible alias for `merge-feature` (`cmd/pr.rs` dispatches
    // it straight into the same `Commands::MergeFeature` arm), so it needs
    // the plan-store data `merge-feature` itself needs and is deferred the
    // same way, for the same reason.
    if matches!(
        command,
        Commands::MergeFeature { .. } | Commands::ReleaseTag { .. } | Commands::AdoptMerged { .. }
    ) || matches!(
            command,
            Commands::Pr {
                command: crate::PrCommands::Merge { .. }
            }
        )
    {
        return Ok(());
    }
    // `set-default-branch` on a node that names no flowd has no protected
    // executor to ask, so it needs no flowd client (`consumer-first-gate`).
    if matches!(command, Commands::SetDefaultBranch { .. }) && !node_names_a_flowd(config) {
        return Ok(());
    }
    let cmd_name = gate_command_name(command);
    let feature_id = gate_feature_id(command);
    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: set-ci, set-default-branch and import
    // reach flowd here only to get `done` back before this process writes the plan; remove the round trip for them,
    // or bind the socket to a root-owned config.
    send_gate(config, cmd_name, &feature_id, serde_json::json!({})).map(|_| ())
}
