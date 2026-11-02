//! Superfield CLI — operator and agent commands.
//!
//! **Deprecated (owner decision, 2 November 2026).** This crate takes no new features and will be
//! removed. See "Settled by the owner, 2 November 2026: the `sf-*` appliance crates are deprecated" in
//! `docs/engineering-strategy.md` section 3.
//!
//! This crate exposes the core CLI commands for both operators (humans managing
//! the shared store) and agents (automated sessions recording Sharp episodes).
//! The store commands talk to the shared Postgres instance through the `sf-db`
//! pool and the `sf-auth` crate. Episode commands write git refs through the
//! `sharp` library and need no database.
//!
//! # Command groups
//!
//! - **[`operator`]** — session management (`session issue`).  Operator
//!   commands set up the workspace entities that agents operate against.
//! - **[`agent`]** — agent-episode lifecycle (`episode start`, `episode touch`,
//!   `episode finish`, `episode drift`, `episode list`).  Agent commands record
//!   an agent task as a Sharp episode under `refs/sharp/episodes/` in a git
//!   repository (`crates/sharp/docs/git-backed-design.md` §9).
//! - **[`deploy_ops`]** — deploy-operator commands (`deploy-env`, `rollback-env`,
//!   `doctor`).  These are backed by [`sf_deploy`] without requiring any
//!   TypeScript/Node runtime, GCP SDK, or GitHub client.
//! - **[`page`]** — knowledge-base page commands (`page <name>`).  Projects
//!   over the Nexum graph to render named pages as markdown.  Includes the
//!   no-spawn daemon guard (issue #492).
//! - **[`garden`]** — seed document ingestion commands (`garden <file...>`).
//!   Reads markdown files and ingests them into the Nexum knowledge graph as
//!   versioned documents with 384-dim embeddings (issue #490).
//!
//! # Architecture
//!
//! See `docs/architecture.md` §CLI — Command Surface and the agent-warning:
//! "the CLI wraps sf-db, sf-auth, and Sharp".
//!
//! The binary entrypoint (`crates/superfield/src/main.rs`) dispatches the parsed
//! [`Cmd`] through [`connect_and_run`], which runs episode commands without a
//! database and builds the shared `PgPool` once for every other command.

pub mod agent;
pub mod daemon;
pub mod deploy_ops;
pub mod error;
pub mod garden;
pub mod operator;
pub mod page;
pub mod project;

use sf_db::DbConfig;
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

/// Top-level CLI error.
#[derive(Debug, Error)]
pub enum CliError {
    /// A database configuration error (e.g. missing `DATABASE_URL`).
    #[error("config error: {0}")]
    Config(#[from] sf_db::config::ConfigError),

    /// A database pool error.
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),

    /// An operator-command error.
    #[error("operator error: {0}")]
    Operator(#[from] operator::OperatorError),

    /// An agent-command error.
    #[error("agent error: {0}")]
    Agent(#[from] agent::AgentError),

    /// A deploy-operator command error.
    #[error("deploy-ops error: {0}")]
    DeployOps(#[from] deploy_ops::DeployOpsError),

    /// A page-command error (unknown page, daemon not running, etc.).
    #[error("page error: {0}")]
    Page(#[from] page::PageError),

    /// A garden-command error (file read, ingestion, embedding, etc.).
    #[error("garden error: {0}")]
    Garden(#[from] garden::GardenError),

    /// A project-graph command error (issue/feature create/list).
    #[error("project error: {0}")]
    Project(#[from] project::ProjectError),

    /// A UUID parse error.
    #[error("invalid UUID: {0}")]
    Uuid(#[from] uuid::Error),

    /// JSON parse / serialise error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// An unrecognised command or bad arguments.
    #[error("{0}")]
    Usage(String),
}

/// All commands the CLI understands.
///
/// Parse the process arguments and build a [`Cmd`] to pass to [`run`].
#[derive(Debug)]
pub enum Cmd {
    // --- Operator commands ---
    /// Issue a session token for a workspace/user/role triple.
    SessionIssue {
        workspace_id: Uuid,
        user_id: Uuid,
        role: sf_auth::Role,
    },

    // --- Agent commands ---
    /// A Sharp episode command on a git repository (`episode <verb> ...`).
    Episode(agent::EpisodeCmd),

    // --- Deploy-operator commands ---
    /// Deploy an artifact to a target environment (backed by sf-deploy).
    ///
    /// Equivalent to the TypeScript `deploy-env` command.  Args are a target
    /// config JSON and the path to the artifact.
    DeployEnv {
        config_json: String,
        artifact_path: String,
    },
    /// Roll back a target to its prior version (backed by sf-deploy).
    ///
    /// Equivalent to the TypeScript `rollback-env` command.  The arg is a
    /// serialised [`sf_deploy::DeploymentRecord`] JSON produced by a previous
    /// `deploy-env` call.
    RollbackEnv { record_json: String },
    /// Run preflight validation on a target config (backed by sf-deploy).
    ///
    /// Equivalent to the TypeScript `doctor` command's config-validation pass.
    /// Does not perform any network I/O.
    Doctor { config_json: String },

    // --- Page commands ---
    /// Print a named knowledge-base page as markdown.
    ///
    /// Exits non-zero if the daemon is not running or the name is unknown.
    /// Recognised names: `prd`, `architecture`, `plan`, `strategy`, `project`.
    Page { name: String },

    // --- Garden commands ---
    /// Ingest one or more markdown files into the Nexum knowledge graph.
    ///
    /// Each file becomes one versioned document.  Re-running with the same
    /// file creates a new version without duplicating the document row.
    Garden {
        files: Vec<String>,
        workspace_id: Uuid,
    },

    // --- Project-graph commands (issue #672) ---
    /// Create an Issue node in the project graph.
    IssueCreate {
        title: String,
        external_ref: Option<String>,
    },
    /// List Issue nodes in the project graph.
    IssueList,
    /// Create a Feature node linked to a parent Issue.
    FeatureCreate { issue_id: Uuid, title: String },
    /// List Feature nodes in the project graph.
    FeatureList,
}

/// Parse `args` (the slice after the binary name) into a [`Cmd`].
///
/// Returns a [`CliError::Usage`] with a help string if the arguments are
/// unrecognised or malformed.
pub fn parse(args: &[String]) -> Result<Cmd, CliError> {
    match args {
        // session issue <workspace-id> <user-id> <role>
        [a, b, ws, uid, role_str] if a == "session" && b == "issue" => {
            let workspace_id = ws.parse::<Uuid>()?;
            let user_id = uid.parse::<Uuid>()?;
            let role = match role_str.as_str() {
                "owner" => sf_auth::Role::Owner,
                "requestor" => sf_auth::Role::Requestor,
                "steerer" => sf_auth::Role::Steerer,
                "collaborator" => sf_auth::Role::Collaborator,
                "agent" => sf_auth::Role::Agent,
                "auditor" => sf_auth::Role::Auditor,
                "viewer" => sf_auth::Role::Viewer,
                // Legacy aliases.
                "admin" => sf_auth::Role::Owner,
                "member" => sf_auth::Role::Collaborator,
                other => {
                    return Err(CliError::Usage(format!(
                        "unknown role '{}'; expected owner|requestor|steerer|\
                         collaborator|agent|auditor|viewer",
                        other
                    )))
                }
            };
            Ok(Cmd::SessionIssue {
                workspace_id,
                user_id,
                role,
            })
        }

        // episode <start|touch|finish|drift|list> [--repo <path>] [args...]
        [a, rest @ ..] if a == "episode" => Ok(Cmd::Episode(agent::parse_episode(rest)?)),

        // deploy-env <config-json> <artifact-path>
        [a, config_json, artifact_path] if a == "deploy-env" => Ok(Cmd::DeployEnv {
            config_json: config_json.clone(),
            artifact_path: artifact_path.clone(),
        }),

        // rollback-env <record-json>
        [a, record_json] if a == "rollback-env" => Ok(Cmd::RollbackEnv {
            record_json: record_json.clone(),
        }),

        // doctor <config-json>
        [a, config_json] if a == "doctor" => Ok(Cmd::Doctor {
            config_json: config_json.clone(),
        }),

        // page <name>
        [a, name] if a == "page" => Ok(Cmd::Page { name: name.clone() }),

        // issue create <title> [external-ref]
        [a, b, title] if a == "issue" && b == "create" => Ok(Cmd::IssueCreate {
            title: title.clone(),
            external_ref: None,
        }),
        [a, b, title, ext] if a == "issue" && b == "create" => Ok(Cmd::IssueCreate {
            title: title.clone(),
            external_ref: Some(ext.clone()),
        }),

        // issue list
        [a, b] if a == "issue" && b == "list" => Ok(Cmd::IssueList),

        // feature create <issue-id> <title>
        [a, b, issue_id, title] if a == "feature" && b == "create" => Ok(Cmd::FeatureCreate {
            issue_id: issue_id.parse::<Uuid>()?,
            title: title.clone(),
        }),

        // feature list
        [a, b] if a == "feature" && b == "list" => Ok(Cmd::FeatureList),

        // garden <file...> [--workspace-id <uuid>]
        // garden requires at least one file argument.
        args if args.first().map(String::as_str) == Some("garden") && args.len() >= 2 => {
            parse_garden_cmd(args)
        }

        _ => Err(CliError::Usage(USAGE.to_string())),
    }
}

/// Parse `garden <file...> [--workspace-id <uuid>]` into a [`Cmd::Garden`].
///
/// The workspace ID is read from:
/// 1. `--workspace-id <uuid>` flag in the argument list.
/// 2. `WORKSPACE_ID` environment variable as a fallback.
///
/// Returns a [`CliError::Usage`] if no files are given or the workspace ID
/// cannot be resolved.
fn parse_garden_cmd(args: &[String]) -> Result<Cmd, CliError> {
    // args[0] == "garden"; args[1..] are files and optional flags.
    let mut files = Vec::new();
    let mut workspace_id_str: Option<String> = None;

    let mut i = 1usize; // skip "garden"
    while i < args.len() {
        if args[i] == "--workspace-id" {
            i += 1;
            if let Some(v) = args.get(i) {
                workspace_id_str = Some(v.clone());
            } else {
                return Err(CliError::Usage(
                    "--workspace-id requires a UUID argument".to_string(),
                ));
            }
        } else {
            files.push(args[i].clone());
        }
        i += 1;
    }

    if files.is_empty() {
        return Err(CliError::Usage(
            "garden: no files specified; usage: superfield garden <file1> [file2...]".to_string(),
        ));
    }

    // Resolve workspace_id: flag first, then env var.
    let ws_str = workspace_id_str
        .or_else(|| std::env::var("WORKSPACE_ID").ok())
        .ok_or_else(|| {
            CliError::Usage(
                "garden: WORKSPACE_ID must be set (env var or --workspace-id <uuid>)".to_string(),
            )
        })?;

    let workspace_id = ws_str.parse::<Uuid>()?;

    Ok(Cmd::Garden {
        files,
        workspace_id,
    })
}

/// Run a parsed [`Cmd`] against the shared pool.
///
/// Builds (or accepts) a [`PgPool`] and delegates to the appropriate operator
/// or agent handler.  All output is written to stdout as line-delimited text.
pub async fn run(pool: &PgPool, cmd: Cmd) -> Result<(), CliError> {
    match cmd {
        Cmd::SessionIssue {
            workspace_id,
            user_id,
            role,
        } => operator::session_issue(pool, workspace_id, user_id, role).await?,
        // Episode commands write git refs; the pool is not used.
        Cmd::Episode(ep) => println!("{}", agent::episode_run(&ep)?),

        // Deploy-operator commands are synchronous; the pool is not used but
        // the signature stays uniform so `run` remains the single dispatch point.
        Cmd::DeployEnv {
            config_json,
            artifact_path,
        } => deploy_ops::deploy_env(&config_json, &artifact_path)?,
        Cmd::RollbackEnv { record_json } => deploy_ops::rollback_env(&record_json)?,
        Cmd::Doctor { config_json } => deploy_ops::doctor(&config_json)?,

        // Page commands.
        Cmd::Page { name } => page::page_show(pool, &name).await?,

        // Garden commands — seed document ingestion.
        Cmd::Garden {
            files,
            workspace_id,
        } => garden::garden_ingest(pool, &files, workspace_id).await?,

        // Project-graph commands (issue #672).
        Cmd::IssueCreate {
            title,
            external_ref,
        } => project::issue_create(pool, &title, external_ref.as_deref()).await?,
        Cmd::IssueList => project::list(pool, "Issue").await?,
        Cmd::FeatureCreate { issue_id, title } => {
            project::feature_create(pool, issue_id, &title).await?
        }
        Cmd::FeatureList => project::list(pool, "Feature").await?,
    }
    Ok(())
}

/// Connect to Postgres using environment config and run `cmd`.
///
/// Convenience wrapper used by the binary entrypoint when no pool has been
/// constructed yet.
///
/// For the [`Cmd::Page`] command, the daemon guard is checked **before** any
/// database connection is attempted, so that a "daemon not running" error is
/// returned cleanly without trying to reach Postgres (which the daemon manages).
pub async fn connect_and_run(cmd: Cmd) -> Result<(), CliError> {
    // Episode commands live in a git repository and need no database.
    if let Cmd::Episode(ep) = &cmd {
        println!("{}", agent::episode_run(ep)?);
        return Ok(());
    }

    // Daemon guard for page commands: check before touching the DB.
    // The daemon manages Postgres; without it the connection would also fail,
    // but we want the error to say "daemon not running" rather than a DB error.
    if let Cmd::Page { ref name } = cmd {
        if !page::daemon_is_running() {
            return Err(CliError::Page(page::PageError::DaemonNotRunning));
        }
        // Also validate the name before attempting a DB connection.
        if !sf_db::KNOWN_PAGES.contains(&name.as_str()) {
            let known = sf_db::KNOWN_PAGES.join(", ");
            return Err(CliError::Page(page::PageError::UnknownPage(
                name.clone(),
                known,
            )));
        }
    }

    let cfg = DbConfig::from_env()?;
    let pool = sf_db::connect(&cfg).await?;
    run(&pool, cmd).await
}

/// CLI usage string printed on unrecognised commands.
pub const USAGE: &str = "\
superfield — Rust CLI over the shared store

Operator commands:
  session issue <ws-id> <uid> <role>  Issue a session token
                                      role: admin|member|viewer

Agent commands (Sharp episodes in a git repository, no database):
  episode start [--agent A] [--model M] [--harness H] [--change ID]
                [--paths PATH...] [--parent REV]
                                      Open a task and its episode ref
  episode touch <path>...             Add paths to the open task's read set
  episode finish [--status completed|failed|abandoned] [--promoted COMMIT]
                                      Close the open task
  episode drift <episode-id>          Compare declared paths with writes
  episode list                        List the repository's episodes
  Every episode command takes --repo <path>; default: discover from the
  current directory. Output is one JSON object.

Deploy-operator commands (backed by sf-deploy):
  deploy-env <config-json> <artifact-path>
                                      Deploy artifact to a target env
  rollback-env <record-json>          Roll back target to prior version
  doctor <config-json>                Validate target config (no I/O)

Page commands (require running daemon):
  page <name>                         Print a knowledge-base page as markdown
                                      name: prd | architecture | plan | strategy | project

Garden commands (seed document ingestion):
  garden <file1> [file2...] [--workspace-id <uuid>]
                                      Ingest markdown files into the knowledge graph
                                      workspace-id defaults to WORKSPACE_ID env var

Project-graph commands (Feature/Issue nodes):
  issue create <title> [external-ref] Create an Issue node; prints its id
  issue list                          List Issue nodes (id<TAB>state<TAB>title)
  feature create <issue-id> <title>   Create a Feature linked to an Issue
  feature list                        List Feature nodes (id<TAB>state<TAB>title)
";

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|&x| x.to_string()).collect()
    }

    // --- parse: operator commands ---

    #[test]
    fn parse_refuses_the_deleted_repo_commands() {
        for a in [&["repo", "init", "my-repo"][..], &["repo", "list"][..]] {
            assert!(matches!(parse(&args(a)), Err(CliError::Usage(_))), "{a:?}");
        }
    }

    #[test]
    fn parse_session_issue_owner() {
        let ws = "00000000-0000-0000-0000-000000000001";
        let uid = "00000000-0000-0000-0000-000000000002";
        let cmd = parse(&args(&["session", "issue", ws, uid, "owner"])).unwrap();
        match cmd {
            Cmd::SessionIssue {
                workspace_id,
                user_id,
                role,
            } => {
                assert_eq!(workspace_id.to_string(), ws);
                assert_eq!(user_id.to_string(), uid);
                assert_eq!(role, sf_auth::Role::Owner);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn parse_session_issue_unknown_role() {
        let ws = "00000000-0000-0000-0000-000000000001";
        let uid = "00000000-0000-0000-0000-000000000002";
        let err = parse(&args(&["session", "issue", ws, uid, "superuser"])).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
    }

    // --- parse: agent commands ---

    #[test]
    fn parse_episode_commands() {
        let cmd = parse(&args(&["episode", "start", "--agent", "claude"])).unwrap();
        match cmd {
            Cmd::Episode(ep) => {
                assert_eq!(ep.verb, "start");
                assert_eq!(ep.args, args(&["--agent", "claude"]));
                assert_eq!(ep.repo, None);
            }
            other => panic!("unexpected: {:?}", other),
        }
        let cmd = parse(&args(&["episode", "--repo", "/r", "list"])).unwrap();
        assert!(
            matches!(cmd, Cmd::Episode(ep) if ep.verb == "list" && ep.repo.as_deref() == Some(std::path::Path::new("/r")))
        );
    }

    #[test]
    fn parse_refuses_the_old_postgres_episode_commands() {
        let eid = "00000000-0000-0000-0000-000000000004";
        for a in [
            &["episode", "open", eid, "title"][..],
            &["episode", "append", eid, "tool_call", "{}"][..],
            &["episode", "finish", eid][..],
            &["episode", "list", eid][..],
            &["episode"][..],
        ] {
            match parse(&args(a)) {
                Err(CliError::Agent(agent::AgentError::Usage(_))) => {}
                other => panic!("expected a usage error for {a:?}, got {other:?}"),
            }
        }
    }

    /// `connect_and_run` runs an episode command without `DATABASE_URL`.
    #[tokio::test]
    async fn episode_commands_need_no_database() {
        let dir = tempfile::TempDir::new().unwrap();
        sharp::gitlib::init_bare(dir.path()).unwrap();
        let cmd = parse(&args(&[
            "episode",
            "--repo",
            dir.path().to_str().unwrap(),
            "list",
        ]))
        .unwrap();
        connect_and_run(cmd)
            .await
            .expect("an episode command runs with no database configured");
    }

    // --- parse: project-graph commands (issue #672) ---

    #[test]
    fn parse_issue_create() {
        let cmd = parse(&args(&["issue", "create", "My issue"])).unwrap();
        assert!(matches!(
            cmd,
            Cmd::IssueCreate { title, external_ref }
                if title == "My issue" && external_ref.is_none()
        ));
    }

    #[test]
    fn parse_issue_create_with_external_ref() {
        let cmd = parse(&args(&["issue", "create", "My issue", "493"])).unwrap();
        assert!(matches!(
            cmd,
            Cmd::IssueCreate { external_ref, .. } if external_ref.as_deref() == Some("493")
        ));
    }

    #[test]
    fn parse_issue_list() {
        let cmd = parse(&args(&["issue", "list"])).unwrap();
        assert!(matches!(cmd, Cmd::IssueList));
    }

    #[test]
    fn parse_feature_create() {
        let issue = "00000000-0000-0000-0000-000000000007";
        let cmd = parse(&args(&["feature", "create", issue, "My feature"])).unwrap();
        match cmd {
            Cmd::FeatureCreate { issue_id, title } => {
                assert_eq!(issue_id.to_string(), issue);
                assert_eq!(title, "My feature");
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn parse_feature_create_bad_uuid() {
        let err = parse(&args(&["feature", "create", "not-a-uuid", "t"])).unwrap_err();
        assert!(matches!(err, CliError::Uuid(_)));
    }

    #[test]
    fn parse_feature_list() {
        let cmd = parse(&args(&["feature", "list"])).unwrap();
        assert!(matches!(cmd, Cmd::FeatureList));
    }

    #[test]
    fn parse_unknown_command_returns_usage() {
        let err = parse(&args(&["deploy", "everything"])).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
    }

    #[test]
    fn parse_empty_returns_usage() {
        let err = parse(&[]).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
    }
}
