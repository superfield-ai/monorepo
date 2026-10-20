//! A runnable harness adapter for coding sessions. Every command reads one
//! versioned configuration file, prints JSON on stdout, and on failure prints
//! one JSON object on stderr and exits non-zero. It never runs a build or
//! edits the workspace; `restore` is the runner-side rebuild of a destroyed
//! workspace, and the one command that writes outside the store.

use clap::{Parser, Subcommand};
use contextctl::coding::discovery::{discover, read_source, DiscoveryLimits, Hit};
use contextctl::coding::evidence::*;
use contextctl::coding::scope::{resolve_scope, restore_workspace, DirtyState};
use contextctl::coding::session::*;
use contextctl::coding::CodingConfig;
use contextctl::continuation::{
    advertise, ArtifactRequirement, Facility, Locator, RecoveryRequirements, Role,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "contextctl-coding",
    about = "Coding-session adapter for the durable context system"
)]
struct Cli {
    /// The versioned coding configuration file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a new configuration for a workspace and a store directory.
    Init {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        store: PathBuf,
    },
    /// Resolve repository, branch, commit, dirty state and dependencies.
    Scope,
    /// Find files, symbols, callers, tests and configuration for a name.
    Discover { query: String },
    /// Print the original bytes behind a discovery hit (a Hit as JSON).
    Source {
        #[arg(long)]
        hit: String,
    },
    /// Capture one session event.
    Record { text: String },
    /// Capture a command result as authoritative evidence.
    Evidence {
        #[arg(long)]
        command: String,
        #[arg(long)]
        image: String,
        #[arg(long)]
        output_file: PathBuf,
        #[arg(long)]
        exit_code: i32,
        #[arg(long)]
        producer: String,
    },
    /// Record a technique that failed, with the dependencies it depended on.
    Fail {
        id: String,
        description: String,
        #[arg(long, value_delimiter = ',')]
        deps: Vec<String>,
    },
    /// Judge every recorded failed approach against the workspace now.
    Advice,
    /// Read the advice channel and print the delivered revision receipt.
    Deliver,
    /// Checkpoint the session through everything captured so far.
    Checkpoint,
    /// Retain the workspace for portable recovery; print the requirements.
    Snapshot {
        #[arg(long, default_value_t = 64 * 1024 * 1024)]
        max_source_bytes: usize,
        /// A retained result-evidence artifact this recovery must carry, by
        /// the digest `evidence` printed. Portable recovery is available only
        /// with the authoritative command results the session ran under
        /// (`Profile::PortableArtifacts`), and only this session knows which
        /// of its results those are — so they are named here rather than
        /// guessed at by the retainer. Repeatable.
        #[arg(long = "evidence")]
        evidence: Vec<String>,
    },
    /// Compose a continuation at a captured boundary.
    Resume {
        #[arg(long)]
        boundary: u64,
        #[arg(long)]
        requirements: PathBuf,
    },
    /// Rebuild a destroyed workspace from a clone source and retained state.
    Restore {
        #[arg(long)]
        requirements: PathBuf,
        #[arg(long)]
        clone_from: String,
        #[arg(long)]
        dest: PathBuf,
    },
    /// Which recovery profiles this deployment can offer.
    Profiles,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load(cli: &Cli) -> Result<CodingConfig, String> {
    let path = cli
        .config
        .as_ref()
        .ok_or("--config is required for this command")?;
    CodingConfig::load(path)
}

fn out(v: serde_json::Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
    if let Command::Init { root, store } = &cli.command {
        let path = cli.config.as_ref().ok_or("--config is required")?;
        let abs = |p: &Path| -> Result<String, String> {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            p.canonicalize()
                .map(|p| p.to_string_lossy().to_string())
                .map_err(|e| e.to_string())
        };
        let cfg = CodingConfig::new(&abs(root)?, &abs(store)?);
        cfg.save(path)?;
        return out(json!({"config": path, "version": cfg.version}));
    }
    if let Command::Profiles = cli.command {
        let present: BTreeSet<Facility> = BTreeSet::from([Facility::RunnerSnapshot]);
        let adv = advertise(&present);
        return out(json!(adv
            .iter()
            .map(|(p, s)| (format!("{p:?}"), format!("{s:?}")))
            .collect::<std::collections::BTreeMap<_, _>>()));
    }
    let cfg = load(&cli)?;
    let root = Path::new(&cfg.root);
    match cli.command {
        Command::Init { .. } | Command::Profiles => unreachable!(),
        Command::Scope => out(json!(resolve_scope(root)?)),
        Command::Discover { query } => {
            let scope = resolve_scope(root)?;
            let d = discover(
                root,
                &scope,
                &query,
                &DiscoveryLimits {
                    max_files: cfg.discovery_max_files,
                    max_file_bytes: cfg.discovery_max_file_bytes,
                    max_hits: cfg.discovery_max_hits,
                },
            );
            out(json!(d))
        }
        Command::Source { hit } => {
            let hit: Hit = serde_json::from_str(&hit).map_err(|e| e.to_string())?;
            let bytes = read_source(root, &hit).map_err(|e| format!("{e:?}"))?;
            out(json!({"path": hit.path, "text": String::from_utf8_lossy(&bytes)}))
        }
        Command::Record { text } => {
            let store = open_store(&cfg)?;
            let mut stream = open_stream(&store, &cfg)?;
            let pos = record_event(&mut stream, &cfg, &text)?;
            out(json!({"capture_pos": pos}))
        }
        Command::Evidence {
            command,
            image,
            output_file,
            exit_code,
            producer,
        } => {
            let store = open_store(&cfg)?;
            let scope = resolve_scope(root)?;
            let output = std::fs::read(&output_file).map_err(|e| e.to_string())?;
            let ev = CommandEvidence {
                command,
                image,
                workspace_digest: scope.state_digest(),
                result_digest: contextctl::sha256_hex(&output),
                exit_code,
                producer,
            };
            let producers: BTreeSet<String> = cfg.authoritative_producers.iter().cloned().collect();
            let req = record_command_evidence(&store, &ev, &scope, &producers, &cfg.producer)
                .map_err(|e| e.to_string())?;
            let mut stream = open_stream(&store, &cfg)?;
            let pos = record_event(
                &mut stream,
                &cfg,
                &format!(
                    "evidence: {} exit={} result={} evidence-digest={}",
                    ev.command, ev.exit_code, ev.result_digest, req.digest
                ),
            )?;
            out(json!({"evidence_digest": req.digest, "capture_pos": pos}))
        }
        Command::Fail {
            id,
            description,
            deps,
        } => {
            let store = open_store(&cfg)?;
            let scope = resolve_scope(root)?;
            let fa = FailedApproach {
                id,
                description,
                relevant_dependencies: deps,
                evidence: None,
            };
            let rev = record_failed_approach(&store, &fa, &scope, &cfg.producer)?;
            out(json!({"record": format!("failed-{}", fa.id), "revision": rev}))
        }
        Command::Advice => {
            let store = open_store(&cfg)?;
            let scope = resolve_scope(root)?;
            out(json!(advice(&store, &scope, now())))
        }
        Command::Deliver => {
            let store = open_store(&cfg)?;
            let scope = resolve_scope(root)?;
            let d = deliver_advice(&store, &cfg, &scope, now())?;
            out(json!({
                "delivery_id": d.delivery_id,
                "channel_revision": d.channel_revision,
                "snapshot_position": d.snapshot_position,
                "content_digest": d.content_digest,
                "manifest_digest": d.manifest_digest,
                "freshness": d.freshness,
                "revisions": d.revisions,
                "omitted": d.omitted,
            }))
        }
        Command::Checkpoint => {
            let store = open_store(&cfg)?;
            let stream = open_stream(&store, &cfg)?;
            let cp = checkpoint(&store, &stream, &cfg)?;
            out(json!({"prefix": cp.prefix, "generation": cp.generation, "digest": cp.digest()}))
        }
        Command::Snapshot {
            max_source_bytes,
            evidence,
        } => {
            let store = open_store(&cfg)?;
            let scope = resolve_scope(root)?;
            let mut reqs = retain_workspace(&store, &cfg, &scope, max_source_bytes)?;
            for digest in evidence {
                // Named, never re-derived: the digest must already be a
                // retained artifact of this namespace, and `resume` verifies
                // its bytes, its workspace and its producer before it counts.
                let d =
                    contextctl::schema::Digest::new(digest.clone()).map_err(|e| e.to_string())?;
                if store
                    .read_artifact(&d)
                    .map_err(|e| e.to_string())?
                    .is_none()
                {
                    return Err(format!("no retained artifact {digest}"));
                }
                reqs.artifacts.push(ArtifactRequirement {
                    role: Role::ResultEvidence,
                    digest,
                    locator: Locator::Retained,
                });
            }
            out(json!(reqs))
        }
        Command::Resume {
            boundary,
            requirements,
        } => {
            let reqs: RecoveryRequirements = serde_json::from_str(
                &std::fs::read_to_string(&requirements).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let store = open_store(&cfg)?;
            let stream = open_stream(&store, &cfg)?;
            let c = resume_session(&store, &stream, &cfg, boundary, &reqs);
            let r = c.public_receipt();
            let scope = resolve_scope(root).ok();
            let advice = scope.map(|s| advice(&store, &s, now())).unwrap_or_default();
            out(json!({
                "available": c.is_available(),
                "unavailable": c.unavailable.iter().map(|u| format!("{u:?}")).collect::<Vec<_>>(),
                "external_prerequisites": c.external.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>(),
                "receipt": {
                    "stream": r.stream,
                    "capture_frontier": r.capture_frontier,
                    "coverage_frontier": r.coverage_frontier,
                    "tail_events": r.tail_events,
                    "known_source_gaps": r.known_source_gaps,
                    "completeness": format!("{:?}", r.completeness),
                },
                "tail": c.tail.iter().map(|t| json!({
                    "capture_pos": t.capture_pos,
                    "text": String::from_utf8_lossy(&t.payload),
                })).collect::<Vec<_>>(),
                "advice": advice,
            }))
        }
        Command::Restore {
            requirements,
            clone_from,
            dest,
        } => {
            let reqs: RecoveryRequirements = serde_json::from_str(
                &std::fs::read_to_string(&requirements).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let ws = reqs.workspace.ok_or("the requirements name no workspace")?;
            let store = open_store(&cfg)?;
            let dirty = match &ws.dirty_digest {
                Some(d) => {
                    let digest =
                        contextctl::schema::Digest::new(d.clone()).map_err(|e| e.to_string())?;
                    let bytes = store
                        .read_artifact(&digest)
                        .map_err(|e| e.to_string())?
                        .ok_or("the dirty-state record is not retained")?;
                    Some(serde_json::from_slice::<DirtyState>(&bytes).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            let scope = restore_workspace(
                &dest,
                &clone_from,
                &ws.commit,
                dirty.as_ref(),
                ws.dirty_digest.as_deref(),
            )?;
            out(json!(scope))
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", json!({"error": e}));
            ExitCode::FAILURE
        }
    }
}
