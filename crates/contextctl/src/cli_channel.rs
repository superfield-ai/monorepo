//! The JSON/JSONL command line over the channel library
//! (`ctx-channel-deliveries`). Every command prints one JSON document, or JSONL
//! for a stream; a failure is a single JSON object on stderr naming the typed
//! error code and the process exits non-zero. Shell access to this binary does
//! not widen anything: the caller's audiences are stated on the command line
//! only for the developer profile, and a deployment that serves the namespace
//! through the authenticated service does not run this against its store.

use clap::{Args, Subcommand};
use contextctl::changes::{snapshot_cursor, watch_changes, ChangeKind, Scope};
use contextctl::channel::{
    define_channel, describe, list_deliveries, read_channel, read_evidence, replay, ChannelError,
    FreshnessPolicy, NoOperations, ReadMode, ReadOutcome, ReadRequest,
};
use contextctl::retrieval::{Caller, Capabilities, ReadContext, ReadLimits};
use contextctl::schema::{ChannelEnvelope, Identifier, NamespaceId};
use contextctl::store::NamespaceStore;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(clap::Parser)]
pub struct ChannelCommand {
    /// The context root: the directory holding each namespace's store.
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[arg(long, global = true, default_value = "default")]
    namespace: String,
    #[command(flatten)]
    who: Who,
    #[command(subcommand)]
    action: Action,
}

#[derive(Args)]
struct Who {
    /// The resolved principal this command acts as.
    #[arg(long, global = true, default_value = "operator")]
    principal: String,
    /// An audience the principal belongs to (repeatable).
    #[arg(long = "audience", global = true)]
    audiences: Vec<String>,
}

#[derive(Subcommand)]
enum Action {
    /// Publish a channel revision from a JSON ChannelEnvelope file.
    Define {
        #[arg(long)]
        file: PathBuf,
        /// The revision this definition is based on, or `none` for a new channel.
        #[arg(long)]
        expected_head: Option<String>,
    },
    /// Read a channel; prints the delivery receipt.
    Read {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        revision: Option<String>,
        #[arg(long, default_value = "read")]
        purpose: String,
        #[arg(long, default_value = "bytes/4")]
        tokenizer: String,
        #[arg(long, default_value_t = 16384)]
        budget: usize,
        /// A JSON ReadContext file (repository, product tier, environment...).
        #[arg(long)]
        context: Option<PathBuf>,
        #[arg(long)]
        acknowledged: Option<u64>,
        /// Deliver a stale result with its freshness stated, instead of an error.
        #[arg(long)]
        allow_stale: bool,
        #[arg(long)]
        now: Option<u64>,
    },
    /// Replay a retained delivery's bytes (to stdout) after current access checks.
    Replay {
        #[arg(long)]
        delivery: String,
    },
    /// List the deliveries of a channel this principal may see, one page.
    Deliveries {
        #[arg(long)]
        channel: String,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 20)]
        page_size: usize,
    },
    /// Read exact evidence: one revision of one record, or a byte range of it.
    Evidence {
        #[arg(long)]
        record: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        from: Option<usize>,
        #[arg(long)]
        to: Option<usize>,
        #[arg(long, default_value_t = 65536)]
        max_bytes: usize,
    },
    /// Stream change notifications as JSONL, ending with the next cursor. Without
    /// a cursor, prints a snapshot cursor to start from.
    Watch {
        #[arg(long, default_value = "default")]
        scope: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// What this build can do: the baseline selectors and provider status.
    Capabilities {
        #[arg(long = "provider")]
        providers: Vec<String>,
    },
}

fn fail(error: ChannelError) -> String {
    json!({ "error": { "code": error.code(), "message": error.to_string() } }).to_string()
}

pub fn run(cmd: ChannelCommand) -> Result<(), String> {
    let caller = Caller {
        principal: cmd.who.principal.clone(),
        audiences: cmd.who.audiences.iter().cloned().collect::<BTreeSet<_>>(),
    };
    if let Action::Capabilities { providers } = &cmd.action {
        let names: Vec<&str> = providers.iter().map(String::as_str).collect();
        println!(
            "{}",
            json!({ "capabilities": describe(&Capabilities::default(), &names) })
        );
        return Ok(());
    }
    let root = cmd
        .root
        .clone()
        .ok_or_else(|| fail(ChannelError::Invalid("--root is required".into())))?;
    let namespace = NamespaceId::new(cmd.namespace.clone())
        .map_err(|e| fail(ChannelError::Invalid(e.to_string())))?;
    let store = NamespaceStore::open(&root, &namespace).map_err(|e| fail(e.into()))?;
    match cmd.action {
        Action::Define {
            file,
            expected_head,
        } => {
            let text = std::fs::read_to_string(&file)
                .map_err(|e| fail(ChannelError::Invalid(format!("{}: {e}", file.display()))))?;
            let def: ChannelEnvelope = serde_json::from_str(&text)
                .map_err(|e| fail(ChannelError::Invalid(e.to_string())))?;
            let expected = expected_head
                .as_deref()
                .map(|h| if h == "none" { None } else { Some(h) });
            let commit = define_channel(&store, &def, expected, &caller.principal).map_err(fail)?;
            println!(
                "{}",
                json!({ "channel": def.channel_id.as_str(), "revision": def.channel_revision.as_str(), "commit": commit })
            );
        }
        Action::Read {
            channel,
            revision,
            purpose,
            tokenizer,
            budget,
            context,
            acknowledged,
            allow_stale,
            now,
        } => {
            let context: ReadContext = match context {
                Some(p) => {
                    let t = std::fs::read_to_string(&p).map_err(|e| {
                        fail(ChannelError::Invalid(format!("{}: {e}", p.display())))
                    })?;
                    serde_json::from_str(&t)
                        .map_err(|e| fail(ChannelError::Invalid(e.to_string())))?
                }
                None => ReadContext::default(),
            };
            let now = now.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });
            let request = ReadRequest {
                channel_id: channel,
                pinned_channel_revision: revision,
                caller,
                purpose,
                tokenizer,
                context: ReadContext {
                    at: if context.at == 0 { now } else { context.at },
                    ..context
                },
                budget_bytes: budget,
                freshness: if allow_stale {
                    FreshnessPolicy::AllowStale
                } else {
                    FreshnessPolicy::RequireCurrent
                },
                acknowledged,
                mode: ReadMode::Sync,
                limits: ReadLimits::default(),
                now,
            };
            match read_channel(&store, &Capabilities::default(), &NoOperations, &request)
                .map_err(fail)?
            {
                ReadOutcome::Delivered(r) => println!("{}", receipt_json(&r)),
                ReadOutcome::Operation { operation_id } => {
                    println!("{}", json!({ "operation_id": operation_id }))
                }
            }
        }
        Action::Replay { delivery } => {
            let (receipt, bytes) = replay(&store, &delivery, &caller, &|_| true).map_err(fail)?;
            eprintln!(
                "{}",
                json!({ "delivery_id": receipt.delivery_id.as_str(), "content_digest": receipt.content_digest.as_str() })
            );
            print!("{}", String::from_utf8_lossy(&bytes));
        }
        Action::Deliveries {
            channel,
            cursor,
            page_size,
        } => {
            let page = list_deliveries(&store, &caller, &channel, cursor.as_deref(), page_size)
                .map_err(fail)?;
            println!(
                "{}",
                json!({
                    "deliveries": page.items.iter().map(|d| json!({
                        "delivery_id": d.delivery_id.as_str(),
                        "channel_revision": d.channel_revision.as_str(),
                        "snapshot_position": d.snapshot_position,
                    })).collect::<Vec<_>>(),
                    "next_cursor": page.next_cursor,
                })
            );
        }
        Action::Evidence {
            record,
            revision,
            from,
            to,
            max_bytes,
        } => {
            let range = match (from, to) {
                (None, None) => None,
                (f, t) => Some((f.unwrap_or(0), t.unwrap_or(usize::MAX))),
            };
            let range = match range {
                Some((f, t)) if t == usize::MAX => {
                    // Open end: to the end of the payload.
                    let whole =
                        read_evidence(&store, &caller, &record, &revision, None, usize::MAX)
                            .map_err(fail)?;
                    Some((f, whole.total))
                }
                other => other,
            };
            let e = read_evidence(&store, &caller, &record, &revision, range, max_bytes)
                .map_err(fail)?;
            println!(
                "{}",
                json!({
                    "record": e.record_id, "revision": e.revision_id, "content_digest": e.content_digest,
                    "from": e.from, "to": e.to, "total": e.total,
                    "text": String::from_utf8_lossy(&e.bytes),
                })
            );
        }
        Action::Watch {
            scope,
            kind,
            cursor,
            limit,
        } => {
            let scope = Scope { name: scope, kind };
            match cursor {
                None => {
                    let (_, c) = snapshot_cursor(&store, &caller, &scope).map_err(fail)?;
                    println!("{}", json!({ "snapshot": true, "next_cursor": c }));
                }
                Some(c) => {
                    let batch = watch_changes(&store, &caller, &scope, &c, limit).map_err(fail)?;
                    for e in &batch.events {
                        println!(
                            "{}",
                            json!({
                                "event_id": e.event_id,
                                "change": match e.kind { ChangeKind::Created => "created", ChangeKind::Moved => "moved" },
                                "record": e.record, "revision": e.revision, "adopted": e.adopted,
                            })
                        );
                    }
                    println!("{}", json!({ "next_cursor": batch.next_cursor }));
                }
            }
        }
        Action::Capabilities { .. } => unreachable!("handled above"),
    }
    Ok(())
}

fn receipt_json(r: &contextctl::channel::Receipt) -> Value {
    let d = &r.delivery;
    json!({
        "delivery_id": d.delivery_id.as_str(),
        "channel_id": d.channel_id.as_str(),
        "channel_revision": d.channel_revision.as_str(),
        "projection_revision": d.projection_revision.as_str(),
        "variant_ref": r.variant_ref,
        "audience": d.variant.audience,
        "purpose": d.variant.purpose,
        "tokenizer": d.variant.tokenizer,
        "applicability": d.variant.applicability,
        "snapshot_position": d.snapshot_position,
        "rendered_digest": d.content_digest.as_str(),
        "manifest_digest": d.manifest_digest.as_ref().map(|m| m.as_str()),
        "freshness": r.freshness.name(),
        "signals": {
            "validity": r.signals.validity,
            "capture_ack": r.signals.capture_ack,
            "compression_frontier": r.signals.compression_frontier,
            "observation_age_secs": r.signals.observation_age_secs,
            "index_coverage": r.signals.index_coverage,
            "operation_state": r.signals.operation_state,
            "delivery": r.signals.delivery,
            "adoption": r.signals.adoption,
        },
    })
}
