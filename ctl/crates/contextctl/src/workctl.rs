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
use std::path::Path;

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
/// A reply over the stream's payload limit is kept as a marked prefix, so the
/// step's reply is never refused after the agent has already run.
pub fn capture_observation(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    step_id: &str,
    text: &str,
) -> Result<u64, String> {
    let limit = stream.coverage().adapter.payload_limit_bytes;
    let payload = bounded_json(limit, text, |body, total| {
        envelope("observation", step_id, &[("observation", body)], total)
    });
    capture_under(stream, vendor, payload)
}

/// Capture one tool outcome a step produced, under the vendor that ran it.
///
/// `tool` names what ran (for a prompt step, the vendor call) and `outcome`
/// states what it returned. Bounded like an observation.
pub fn capture_tool_outcome(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    step_id: &str,
    tool: &str,
    outcome: &str,
) -> Result<u64, String> {
    let limit = stream.coverage().adapter.payload_limit_bytes;
    let payload = bounded_json(limit, outcome, |body, total| {
        envelope(
            "tool_outcome",
            step_id,
            &[("tool", tool), ("outcome", body)],
            total,
        )
    });
    capture_under(stream, vendor, payload)
}

/// Write one event under `vendor`, at the next sequence that vendor holds.
fn capture_under(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    payload: Vec<u8>,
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
    let input = EventInput {
        id: EventId {
            producer,
            incarnation: 1,
            sequence,
        },
        source_time: sequence,
        payload,
    };
    match stream.capture(input).map_err(|e| format!("{e:?}"))? {
        Outcome::Accepted(p) => Ok(p.capture_pos),
        other => Err(format!("event was not accepted: {other:?}")),
    }
}

/// The JSON envelope every workctl capture shares. `total` is set only when
/// the body is a prefix of a longer text.
fn envelope(kind: &str, step_id: &str, fields: &[(&str, &str)], total: Option<usize>) -> String {
    let mut value = serde_json::json!({ "kind": kind, "step": step_id });
    for (name, body) in fields {
        value[*name] = serde_json::Value::String((*body).to_string());
    }
    if let Some(total) = total {
        value["truncated_from"] = serde_json::json!(total);
    }
    value.to_string()
}

/// The whole envelope when it fits in `limit`. Otherwise the longest prefix of
/// `text` that fits, cut on a character boundary, with the full length marked.
fn bounded_json(
    limit: usize,
    text: &str,
    build: impl Fn(&str, Option<usize>) -> String,
) -> Vec<u8> {
    let whole = build(text, None);
    if whole.len() <= limit {
        return whole.into_bytes();
    }
    let overhead = build("", Some(text.len())).len();
    let mut keep = limit.saturating_sub(overhead).min(text.len());
    while !text.is_char_boundary(keep) {
        keep -= 1;
    }
    build(&text[..keep], Some(text.len())).into_bytes()
}

/// How one declared session log was captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedLog {
    pub capture_pos: u64,
    /// `captured`, `truncated`, or `unreadable`.
    pub status: &'static str,
    pub bytes_total: u64,
    /// Bytes of the log kept in the payload, from its start.
    pub bytes_kept: u64,
    /// The digest of the whole log, present whenever the file was read.
    pub source_digest: Option<String>,
    /// One line per limit this capture carries. Empty for a whole log.
    pub limits: Vec<String>,
}

/// Capture a session log a step declared, under the vendor that ran it.
///
/// The payload is a one-line JSON header, then the log's bytes from its start.
/// A log that does not fit is cut to the payload limit, and the header states
/// the cut and the digest of the whole file. A log that cannot be read is still
/// an event, with its error in the header, so a missing log never passes
/// silently.
pub fn capture_session_log(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    step_id: &str,
    path: &Path,
) -> Result<CapturedLog, String> {
    let label = path.display().to_string();
    let limit = stream.coverage().adapter.payload_limit_bytes;
    let (bytes, error) = match std::fs::read(path) {
        Ok(bytes) => (bytes, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    let total = bytes.len();
    let digest = error
        .is_none()
        .then(|| crate::capture::source_digest(&bytes));
    let header = |kept: usize, status: &str| {
        let mut value = serde_json::json!({
            "kind": "session_log",
            "step": step_id,
            "label": label,
            "status": status,
            "bytes_total": total,
            "bytes_kept": kept,
        });
        if let Some(digest) = &digest {
            value["source_digest"] = serde_json::json!(digest);
        }
        if let Some(err) = &error {
            value["error"] = serde_json::json!(err);
        }
        value.to_string()
    };
    let (status, kept) = match error {
        Some(_) => ("unreadable", 0),
        None => {
            // Sized against the longest status and the whole-log byte count, so
            // the header that states the cut never outgrows the reserve.
            let reserve = header(total, "truncated").len() + 1;
            let kept = total.min(limit.saturating_sub(reserve));
            (
                if kept < total {
                    "truncated"
                } else {
                    "captured"
                },
                kept,
            )
        }
    };
    let mut payload = header(kept, status).into_bytes();
    payload.push(b'\n');
    if error.is_none() {
        payload.extend_from_slice(&bytes[..kept]);
    }
    let mut limits = Vec::new();
    if let Some(err) = &error {
        limits.push(format!("session log {label} could not be read: {err}"));
    } else if kept < total {
        limits.push(format!(
            "session log {label} kept {kept} of {total} bytes; the rest is not captured"
        ));
    }
    let capture_pos = capture_under(stream, vendor, payload)?;
    Ok(CapturedLog {
        capture_pos,
        status,
        bytes_total: total as u64,
        bytes_kept: kept as u64,
        source_digest: digest,
        limits,
    })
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

/// Largest continuation text a step is handed, in bytes. Past it the tail is
/// cut at an event boundary and the cut is stated as a limit.
pub const CONTINUATION_BUDGET: usize = 64 << 10;

/// What a step is handed from the capture before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Continuation {
    /// The checkpoint's prefix the text starts after. `0` when no checkpoint
    /// existed, in which case the text carries the whole capture.
    pub prefix: u64,
    /// The capture position the text runs through.
    pub boundary: u64,
    /// The checkpoint's facts, then the tail's events in capture order, one line each.
    pub text: String,
    /// Stated limits: a cut tail or a payload that was lost.
    pub limits: Vec<String>,
    /// The verified handoff, when a checkpoint existed to compose it from.
    pub handoff: Option<Handoff>,
}

/// Compose what the next step is handed: the latest checkpoint's facts and the
/// events after it, through the stream's accepted position. Returns `None`
/// when nothing has been captured.
///
/// With a checkpoint the composition goes through [`hand_off`] and is refused
/// if it is not exact. Without one, the whole capture is handed as its events,
/// and `handoff` is `None` so no receipt claims more than that.
pub fn continuation(
    store: &NamespaceStore,
    stream: &CaptureStream<'_>,
    cfg: &CodingConfig,
    root: &Path,
    budget: usize,
) -> Result<Option<Continuation>, String> {
    let boundary = stream.coverage().accepted;
    if boundary == 0 {
        return Ok(None);
    }
    let mut text = String::new();
    let mut limits = Vec::new();
    let (prefix, handoff) =
        match load_checkpoint(store, &cfg.stream).map_err(|e| format!("{e:?}"))? {
            Some(cp) => {
                let scope = resolve_scope(root)?;
                let handoff = hand_off(store, stream, cfg, &scope, boundary)?;
                for fact in &cp.facts {
                    if !push_line(&mut text, &format!("fact: {}", fact.text), budget) {
                        limits.push(format!(
                            "facts cut at the {budget}-byte continuation budget"
                        ));
                        break;
                    }
                }
                (cp.prefix, Some(handoff))
            }
            None => (0, None),
        };
    for event in stream.read_events(prefix + 1, boundary) {
        let Some(payload) = event.payload else {
            limits.push(format!(
                "event at capture position {} of {} is lost, so it is not handed on",
                event.positions.capture_pos,
                event.id.producer.as_str()
            ));
            continue;
        };
        let line = format!(
            "[{} #{}] {}",
            event.id.producer.as_str(),
            event.positions.capture_pos,
            String::from_utf8_lossy(&payload).trim_end()
        );
        if !push_line(&mut text, &line, budget) {
            limits.push(format!(
                "tail cut before capture position {}: the {budget}-byte continuation budget is full",
                event.positions.capture_pos
            ));
            break;
        }
    }
    Ok(Some(Continuation {
        prefix,
        boundary,
        text,
        limits,
        handoff,
    }))
}

/// Append one line when it fits the budget. Returns `false` and leaves the
/// text unchanged when it does not.
fn push_line(text: &mut String, line: &str, budget: usize) -> bool {
    let needed = line.len() + usize::from(!text.is_empty());
    if text.len() + needed > budget {
        return false;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
    true
}
