//! The workctl step adapter's library half (`docs/contextctl/architecture.md`
//! §8, §11.1, §13 item 4).
//!
//! workctl calls these functions around a flow step. They pin the workspace
//! and the delivered advice before the step, capture what the step observed,
//! hand the session off to the next step or vendor through a checkpoint and a
//! tail, and adopt a refreshed pin only at an explicit boundary.
//!
//! Boundaries: this module owns no task sequencing, no agent invocation and no
//! workspace restore. Those stay with workctl and the coding profile's runner.
//! It adds no authority store: every fact it records is an event, a checkpoint
//! or a retained artifact of the namespace store.

use crate::capture::{CaptureClass, CaptureStream, EventId, EventInput, Outcome};
use crate::coding::scope::{resolve_scope, WorkspaceScope};
use crate::compaction::load_checkpoint;
use crate::continuation::{Accounting, PublicReceipt};
use crate::schema::Identifier;
use crate::schema::{Digest, ProducerId};
use crate::store::NamespaceStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::coding::session::{deliver_advice, resume_session, retain_workspace};
use crate::coding::CodingConfig;

/// Largest committed source a handoff retains inline (see
/// [`crate::coding::session::retain_workspace`]).
pub const MAX_SOURCE_BYTES: usize = 64 << 20;

/// The context a step was given: the workspace it ran against and the exact
/// advice revisions that were delivered. Two pins are equal only when the step
/// received the same bytes of context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedContext {
    pub step_id: String,
    pub repository: String,
    pub commit: String,
    pub dirty_digest: Option<String>,
    pub state_digest: String,
    pub delivery_id: String,
    pub channel_revision: String,
    pub snapshot_position: u64,
    pub content_digest: String,
    pub manifest_digest: Option<String>,
    pub freshness: String,
    pub revisions: Vec<(String, String)>,
    pub omitted: Vec<String>,
}

/// A pin plus the retained artifact that holds its exact bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    pub context: PinnedContext,
    pub receipt: String,
}

/// Resolve the workspace and the advice channel, pin both for `step_id`, and
/// retain the receipt so a later reader can check what was delivered.
pub fn pin_step(
    store: &NamespaceStore,
    cfg: &CodingConfig,
    step_id: &str,
    now: u64,
) -> Result<Pinned, String> {
    let scope = resolve_scope(std::path::Path::new(&cfg.root))?;
    let delivered = deliver_advice(store, cfg, &scope, now)?;
    let context = PinnedContext {
        step_id: step_id.into(),
        repository: scope.repository.clone(),
        commit: scope.commit.clone(),
        dirty_digest: scope.dirty_digest.clone(),
        state_digest: scope.state_digest(),
        delivery_id: delivered.delivery_id,
        channel_revision: delivered.channel_revision,
        snapshot_position: delivered.snapshot_position,
        content_digest: delivered.content_digest,
        manifest_digest: delivered.manifest_digest,
        freshness: delivered.freshness,
        revisions: delivered.revisions,
        omitted: delivered.omitted,
    };
    let bytes = serde_json::to_vec(&context).map_err(|e| e.to_string())?;
    let receipt = crate::coding::evidence::retain(store, &bytes, &cfg.producer)?;
    Ok(Pinned { context, receipt })
}

/// Check that a receipt's retained bytes are exactly the pin the caller holds.
pub fn verify_receipt(store: &NamespaceStore, pinned: &Pinned) -> Result<(), String> {
    let digest = Digest::new(pinned.receipt.clone()).map_err(|e| e.to_string())?;
    let bytes = store
        .read_artifact(&digest)
        .map_err(|e| format!("{e:?}"))?
        .ok_or_else(|| format!("receipt {} is not retained", pinned.receipt))?;
    let retained: PinnedContext = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if retained != pinned.context {
        return Err(format!(
            "receipt {} does not match the pin the step holds",
            pinned.receipt
        ));
    }
    Ok(())
}

/// Capture one observation a step made, under the vendor that made it.
///
/// Each vendor is its own producer, so its producer sequence starts from its
/// own history. A vendor switch therefore never shows up as a sequence gap.
pub fn capture_observation(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    step_id: &str,
    text: &str,
) -> Result<u64, String> {
    let producer = ProducerId::new(vendor.to_string()).map_err(|e| e.to_string())?;
    let accepted = stream.coverage().accepted;
    let sequence = stream
        .read_events(1, accepted)
        .iter()
        .filter(|e| e.id.producer == producer)
        .map(|e| e.id.sequence)
        .max()
        .unwrap_or(0)
        + 1;
    let payload = serde_json::json!({ "step": step_id, "observation": text }).to_string();
    let input = EventInput {
        id: EventId {
            producer,
            incarnation: 1,
            sequence,
        },
        source_time: sequence,
        payload: payload.into_bytes(),
    };
    match stream.capture(input).map_err(|e| format!("{e:?}"))? {
        Outcome::Accepted(p) => Ok(p.capture_pos),
        other => Err(format!("observation was not accepted: {other:?}")),
    }
}

/// What the capture stream does and does not hold, stated as limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureLimits {
    pub accepted: u64,
    pub class: CaptureClass,
    /// One line per limit. Empty only for an exact durable stream.
    pub limits: Vec<String>,
}

pub fn capture_limits(stream: &CaptureStream<'_>) -> CaptureLimits {
    let coverage = stream.coverage();
    let mut limits = Vec::new();
    if coverage.adapter.class != CaptureClass::Durable {
        limits.push(format!(
            "capture class is {:?}: losses are not exact",
            coverage.adapter.class
        ));
    }
    for gap in &coverage.gaps {
        limits.push(format!(
            "producer {} missed sequences {}..{} in incarnation {}",
            gap.producer.as_str(),
            gap.after + 1,
            gap.before - 1,
            gap.incarnation
        ));
    }
    for id in &coverage.truncated {
        limits.push(format!(
            "event {} of {} was stored truncated",
            id.sequence,
            id.producer.as_str()
        ));
    }
    for id in &coverage.lost {
        limits.push(format!(
            "event {} of {} was accepted but its payload is lost",
            id.sequence,
            id.producer.as_str()
        ));
    }
    CaptureLimits {
        accepted: coverage.accepted,
        class: coverage.adapter.class,
        limits,
    }
}

/// A handoff that composed exactly and may be resumed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    /// The checkpoint's prefix: events at or before it are summarised.
    pub prefix: u64,
    pub boundary: u64,
    /// Capture positions after the prefix, delivered verbatim as the tail.
    pub tail_positions: Vec<u64>,
    pub accounting: Accounting,
    pub receipt: PublicReceipt,
}

/// Compose the continuation at `boundary` from the stream's latest checkpoint
/// and the captured tail after it. The caller checkpoints when it chooses; a
/// handoff never advances the checkpoint itself, so a tail stays visible.
///
/// Refuses, rather than returning a partial handoff, when there is no
/// checkpoint, a required artifact or the workspace is unavailable, or when
/// accounting is not exact. A refusal is never reported as a complete handoff.
pub fn hand_off(
    store: &NamespaceStore,
    stream: &CaptureStream<'_>,
    cfg: &CodingConfig,
    scope: &WorkspaceScope,
    boundary: u64,
) -> Result<Handoff, String> {
    let cp = load_checkpoint(store, &cfg.stream)
        .map_err(|e| format!("{e:?}"))?
        .ok_or_else(|| "no checkpoint exists, so the handoff is refused".to_string())?;
    let requirements = retain_workspace(store, cfg, scope, MAX_SOURCE_BYTES)?;
    let cont = resume_session(store, stream, cfg, boundary, &requirements);
    if !cont.is_available() {
        return Err(format!(
            "required context is unavailable, so the handoff is refused: {:?}",
            cont.unavailable
        ));
    }
    if !cont.accounting.is_exact(boundary) {
        return Err(format!(
            "accounting through {boundary} is not exact, so the handoff is refused"
        ));
    }
    Ok(Handoff {
        prefix: cp.prefix,
        boundary,
        tail_positions: cont.tail.iter().map(|t| t.capture_pos).collect(),
        receipt: cont.public_receipt(),
        accounting: cont.accounting.clone(),
    })
}

/// Where a refreshed pin is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// Before the next step starts. A refreshed pin may be adopted here.
    StepStart,
    /// Inside a running step. Its context never changes under it.
    MidStep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptError {
    /// A refreshed pin was offered inside a step that holds a different one.
    RefusedMidStep,
}

/// Choose which pin the next step holds.
///
/// At `StepStart` the refreshed pin wins. Mid-step, only an identical pin is
/// accepted, so the running step never sees new context.
pub fn adopt(
    current: &PinnedContext,
    refreshed: &PinnedContext,
    at: Boundary,
) -> Result<PinnedContext, AdoptError> {
    match at {
        Boundary::StepStart => Ok(refreshed.clone()),
        Boundary::MidStep if current == refreshed => Ok(current.clone()),
        Boundary::MidStep => Err(AdoptError::RefusedMidStep),
    }
}

/// Count observations per vendor, for the handoff's accounting.
pub fn observations_by_vendor(stream: &CaptureStream<'_>) -> BTreeMap<String, usize> {
    let accepted = stream.coverage().accepted;
    let mut out = BTreeMap::new();
    for e in stream.read_events(1, accepted) {
        *out.entry(e.id.producer.as_str().to_string()).or_insert(0) += 1;
    }
    out
}
