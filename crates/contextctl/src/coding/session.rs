//! What a harness does with the profile: capture session events, checkpoint,
//! retain what portable recovery needs, resume, and ask for delivered advice.
//! Everything goes through the library's public contract; nothing here reaches
//! into the store's files.

use super::evidence::{retain, PROFILE_KEY, PROFILE_VALUE};
use super::scope::{capture_dirty, resolve_scope, WorkspaceScope};
use super::CodingConfig;
use crate::capture::*;
use crate::channel::*;
use crate::compaction::*;
use crate::continuation::*;
use crate::retrieval::{Caller, ReadContext, ReadLimits};
use crate::schema::{
    ChannelEnvelope, ChannelId, Identifier, NamespaceId, ProducerId, RevisionId, SchemaVersion,
    StreamId,
};
use crate::store::NamespaceStore;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};

pub const ADVICE_CHANNEL: &str = "coding-advice";

pub fn open_store(cfg: &CodingConfig) -> Result<NamespaceStore, String> {
    let ns = NamespaceId::new(cfg.namespace.clone()).map_err(|e| e.to_string())?;
    NamespaceStore::open(Path::new(&cfg.store_dir), &ns).map_err(|e| e.to_string())
}

pub fn open_stream<'a>(
    store: &'a NamespaceStore,
    cfg: &CodingConfig,
) -> Result<CaptureStream<'a>, String> {
    CaptureStream::open(
        store,
        StreamId::new(cfg.stream.clone()).map_err(|e| e.to_string())?,
        AdapterDeclaration {
            class: CaptureClass::Durable,
            payload_limit_bytes: 1 << 20,
            truncation: Truncation::Refuse,
            max_admission: 100_000,
        },
    )
    .map_err(|e| format!("{e:?}"))
}

/// Capture one session event. Returns its capture position.
pub fn record_event(
    stream: &mut CaptureStream<'_>,
    cfg: &CodingConfig,
    text: &str,
) -> Result<u64, String> {
    let sequence = stream.coverage().accepted + 1;
    let input = EventInput {
        id: EventId {
            producer: ProducerId::new(cfg.producer.clone()).map_err(|e| e.to_string())?,
            incarnation: 1,
            sequence,
        },
        source_time: sequence,
        payload: text.as_bytes().to_vec(),
    };
    match stream.capture(input).map_err(|e| format!("{e:?}"))? {
        Outcome::Accepted(p) => Ok(p.capture_pos),
        other => Err(format!("capture was not accepted: {other:?}")),
    }
}

/// A deterministic reducer: joins what it is given and keeps every anchor.
/// There is no model-backed reducer in this profile yet.
pub struct JoinReducer;

impl Reducer for JoinReducer {
    fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            name: "coding-join".into(),
            version: "1".into(),
        }
    }
    fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
        let mut text = Vec::new();
        let mut anchors = Vec::new();
        for p in &input.parts {
            match p {
                ReducePart::Narrative(lines) => {
                    for l in *lines {
                        text.push(l.text.clone());
                        anchors.push(l.anchor.clone());
                    }
                }
                ReducePart::Summary(n) => {
                    text.push(n.text.clone());
                    anchors.extend(n.anchors.iter().cloned());
                }
            }
        }
        Ok(ReduceOutput {
            text: text.join(" | "),
            anchors,
            cost_units: 1,
            ..ReduceOutput::default()
        })
    }
}

fn zero() -> u64 {
    0
}

/// Checkpoint the stream through everything accepted so far. A stream with no
/// new events keeps its checkpoint.
pub fn checkpoint(
    store: &NamespaceStore,
    stream: &CaptureStream<'_>,
    cfg: &CodingConfig,
) -> Result<Checkpoint, String> {
    checkpoint_through(store, stream, cfg, stream.coverage().accepted)
}

/// Checkpoint the stream through `prefix`, which must be accepted already. A
/// caller that hands a step a continuation checkpoints through the position it
/// handed, so a step that never captured its reply hands the same events again.
pub fn checkpoint_through(
    store: &NamespaceStore,
    stream: &CaptureStream<'_>,
    cfg: &CodingConfig,
    prefix: u64,
) -> Result<Checkpoint, String> {
    if prefix == 0 {
        return Err("nothing has been captured".into());
    }
    if prefix > stream.coverage().accepted {
        return Err(format!(
            "checkpoint position {prefix} is past the {} accepted events",
            stream.coverage().accepted
        ));
    }
    let prior = load_checkpoint(store, &cfg.stream).map_err(|e| format!("{e:?}"))?;
    if let Some(p) = &prior {
        if p.prefix == prefix {
            return Ok(p.clone());
        }
    }
    let input = freeze(
        stream,
        prefix,
        &cfg.policy_digest,
        &cfg.selector_digest,
        &|_| None,
    )
    .map_err(|e| format!("{e:?}"))?;
    let config = Config {
        limits: Limits {
            max_fan_in: 8,
            max_input_tokens: 4_000,
            max_output_tokens: 4_000,
            max_calls: 10_000,
            max_elapsed_ms: 60_000,
            max_cost_units: 100_000,
            max_required_tokens: 100_000,
        },
        drift: DriftPolicy {
            every: 0,
            max_calls: 0,
        },
        clock: &zero,
        split_required: false,
    };
    let generation = prior.as_ref().map_or(1, |p| p.generation + 1);
    let cp = compact(
        &input,
        &JoinReducer,
        &config,
        &mut ReuseCache::new(),
        generation,
    )
    .map_err(|e| format!("{e:?}"))?;
    let expected = prior
        .as_ref()
        .map(|p| p.digest().chars().take(32).collect::<String>());
    advance_checkpoint(store, &cp, expected.as_deref(), &cfg.producer)
        .map_err(|e| format!("{e:?}"))?;
    Ok(cp)
}

/// Retain what portable recovery of this workspace needs: the committed source
/// as an archive and the uncommitted work as a record. The result names each
/// artifact by digest.
pub fn retain_workspace(
    store: &NamespaceStore,
    cfg: &CodingConfig,
    scope: &WorkspaceScope,
    max_source_bytes: usize,
) -> Result<RecoveryRequirements, String> {
    let root = Path::new(&cfg.root);
    let archive = Command::new("git")
        .current_dir(root)
        .args(["archive", "--format=tar", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git archive: {e}"))?;
    if !archive.status.success() {
        return Err("git archive failed".into());
    }
    if archive.stdout.len() > max_source_bytes {
        return Err(format!(
            "the committed source is {} bytes, over the {max_source_bytes} limit: \
             retain it at an immutable address instead",
            archive.stdout.len()
        ));
    }
    let mut artifacts = vec![ArtifactRequirement {
        role: Role::Source,
        digest: retain(store, &archive.stdout, &cfg.producer)?,
        locator: Locator::Retained,
    }];
    if let Some(dirty) = capture_dirty(root)? {
        let digest = retain(store, &dirty.to_bytes(), &cfg.producer)?;
        if Some(&digest) != scope.dirty_digest.as_ref() {
            return Err("the workspace changed while it was being retained".into());
        }
        artifacts.push(ArtifactRequirement {
            role: Role::Patch,
            digest,
            locator: Locator::Retained,
        });
    }
    Ok(RecoveryRequirements {
        workspace: Some(scope.as_ref()),
        artifacts,
    })
}

/// The workspace on disk, as the runner reports it.
pub struct GitWorkspace(pub std::path::PathBuf);

impl WorkspaceProbe for GitWorkspace {
    fn state(&self) -> WorkspaceState {
        match resolve_scope(&self.0) {
            Ok(s) => WorkspaceState::Present {
                commit: s.commit,
                dirty_digest: s.dirty_digest,
            },
            Err(_) => WorkspaceState::Missing,
        }
    }
}

/// The coding profile has no policy objects of its own: every required policy
/// is reported as it was composed.
pub struct ComposedPolicies;

impl PolicyProbe for ComposedPolicies {
    fn state(&self, _: &str, _: &str) -> PolicyState {
        PolicyState::Missing
    }
}

/// Resume the session at `boundary`.
pub fn resume_session(
    store: &NamespaceStore,
    stream: &CaptureStream<'_>,
    cfg: &CodingConfig,
    boundary: u64,
    requirements: &RecoveryRequirements,
) -> Continuation {
    let probe = GitWorkspace(cfg.root.clone().into());
    let env = Environment {
        store,
        stream,
        workspace: Some(&probe),
        immutable: None,
        policies: &ComposedPolicies,
        can_read_event: &|_| true,
        can_read_artifact: &|_| true,
    };
    let caller = Caller {
        principal: cfg.producer.clone(),
        audiences: BTreeSet::new(),
    };
    let producers: BTreeSet<String> = cfg.authoritative_producers.iter().cloned().collect();
    resume(
        &env,
        &ResumeRequest {
            caller: &caller,
            boundary,
            profile: cfg.recovery_profile,
            requirements,
            policy_digest: &cfg.policy_digest,
            selector_digest: &cfg.selector_digest,
            required_policies: &[],
            limits: ResumeLimits {
                max_tail_events: cfg.max_tail_events,
            },
            authoritative_producers: &producers,
        },
    )
}

/// Make sure the advice channel exists.
pub fn ensure_advice_channel(store: &NamespaceStore, principal: &str) -> Result<(), String> {
    let def = ChannelEnvelope {
        schema_version: SchemaVersion::default(),
        channel_id: ChannelId::new(ADVICE_CHANNEL).map_err(|e| e.to_string())?,
        channel_revision: RevisionId::new("c1").map_err(|e| e.to_string())?,
        selector: Some(format!("meta:{PROFILE_KEY}={PROFILE_VALUE}")),
        template: None,
        required_content: vec![],
        delivery_policy: "on-demand".into(),
        publications: vec![],
    };
    match define_channel(store, &def, Some(None), principal) {
        Ok(_) | Err(ChannelError::Conflict(_)) => Ok(()),
        Err(e) => Err(format!("{e:?}")),
    }
}

/// What was delivered: the receipt and the exact revisions it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredAdvice {
    pub delivery_id: String,
    pub channel_revision: String,
    pub snapshot_position: u64,
    pub content_digest: String,
    pub manifest_digest: Option<String>,
    pub freshness: String,
    pub revisions: Vec<(String, String)>,
    pub omitted: Vec<String>,
}

/// Read the advice channel for this workspace. Records whose scope does not
/// match are omitted by the read; the adapter reports the ones that need
/// revalidation separately.
pub fn deliver_advice(
    store: &NamespaceStore,
    cfg: &CodingConfig,
    scope: &WorkspaceScope,
    now: u64,
) -> Result<DeliveredAdvice, String> {
    ensure_advice_channel(store, &cfg.producer)?;
    let caps = crate::retrieval::Capabilities::default();
    let request = ReadRequest {
        channel_id: ADVICE_CHANNEL.into(),
        pinned_channel_revision: None,
        caller: Caller {
            principal: cfg.producer.clone(),
            audiences: BTreeSet::new(),
        },
        purpose: "coding-session".into(),
        tokenizer: "bytes/4".into(),
        context: ReadContext {
            repository: Some(scope.repository.clone()),
            dependency_versions: scope.dependencies.clone(),
            at: now,
            ..ReadContext::default()
        },
        budget_bytes: 64 * 1024,
        freshness: FreshnessPolicy::AllowStale,
        acknowledged: None,
        mode: ReadMode::Sync,
        limits: ReadLimits::default(),
        now,
    };
    let outcome =
        read_channel(store, &caps, &NoOperations, &request).map_err(|e| format!("{e:?}"))?;
    let ReadOutcome::Delivered(receipt) = outcome else {
        return Err("the read did not deliver".into());
    };
    let d = &receipt.delivery;
    let mut revisions = Vec::new();
    let mut omitted = Vec::new();
    if let Some(m) = &d.manifest_digest {
        if let Ok(Some(bytes)) = store.read_artifact(m) {
            if let Ok(manifest) = serde_json::from_slice::<crate::channel::DeliveryManifest>(&bytes)
            {
                revisions = manifest
                    .items
                    .iter()
                    .map(|i| (i.record_id.clone(), i.revision_id.clone()))
                    .collect();
                omitted = manifest
                    .omissions
                    .iter()
                    .map(|o| o.record_id.clone())
                    .collect();
            }
        }
    }
    Ok(DeliveredAdvice {
        delivery_id: d.delivery_id.as_str().to_string(),
        channel_revision: d.channel_revision.as_str().to_string(),
        snapshot_position: d.snapshot_position,
        content_digest: d.content_digest.as_str().to_string(),
        manifest_digest: d.manifest_digest.as_ref().map(|m| m.as_str().to_string()),
        freshness: receipt.freshness.name().to_string(),
        revisions,
        omitted,
    })
}
