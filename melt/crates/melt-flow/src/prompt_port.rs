//! The product worker's [`PromptPort`]: a `prompt` step becomes a model call through `melt-inference`.
//!
//! A step is a single call, a one-item batch, or a batch of many items keyed by custom id, as the host's
//! [`RequestBuilder`] says. A single call answers `Finished`, `Refused` or `Failed` at once. A batch is submitted and
//! answers `Pending`, and its handle is the
//! [`BatchRecord`] as JSON. The driver logs that handle as `StepPending`. When the task wakes, the driver reissues the
//! step under its original attempt key with the handle, and the port adopts the batch (`InferenceClient::adopt_batch`),
//! polls it, and either answers `Pending` again with the same handle or fetches the results. It never submits a second
//! batch for a step whose handle is on the log.
//!
//! # Many items (`StepRequest::Items`)
//!
//! The port checks every custom id (`[A-Za-z0-9_-]{1,47}`, unique, at least one item) and fails the step before any
//! provider request when one is bad. One batch carries every item under one reservation and parks one step. When the
//! batch ends the reply is one JSON object keyed by custom id, in custom id order whatever order the provider returned:
//! `{"<id>": {"status": "succeeded"|"refused"|"errored"|"canceled"|"expired"|"missing"|"malformed", "text": ...,
//! "error_type": ...}}`. `text` is present for a succeeded or refused item, `error_type` for an errored item. A
//! refused or errored item does not make the step `Refused` or `Failed`: the step is `Finished` and the flow reads
//! each entry (a refusal is a conclusion in that entry and is never retried). Spend is the sum over every item,
//! refused and errored items included. An adopted batch carries no request modes, so `text` is the model's text and
//! no structured value is decoded.
//!
//! # Building the request
//!
//! The port calls the host's [`RequestBuilder`] only when it may send a request: a first issue, or a reissue with no
//! handle or a looking handle, which may submit. A reissue with a logged batch handle resumes that batch and builds
//! nothing, so a product never builds a request the port will not send. That wake reads the reply shape from the
//! logged record (one item under the id `one` is a one-item batch, which is why an `Items` step may not use `one`
//! as its only id). A [`BuildError`] ends the step: `SourceChanged` answers `Refused`, `Other` answers `Failed`.
//!
//! # The attempt key on the wire
//!
//! Every item's provider custom id is `{tag}_{id}`. The tag is 16 hex characters of the SHA-256 of the attempt key,
//! so a host id is at most 47 characters (64 less the tag and the underscore). The reply strips the prefix, so the
//! host sees its own ids.
//!
//! # Finding a batch the log never recorded
//!
//! The provider assigns the batch id in its reply, and a batch has no key of its own. A crash between the reply and
//! the `StepPending` append would leave a reissue with no handle. The port closes that window on the execution's own
//! event log: before it submits, it logs a sending record ([`PortCall::log_sending`]), a looking handle that carries
//! the send time, `{"looking_for": "<attempt key>", "since": <unix seconds>}`. The driver makes it durable as a
//! `StepPending` event before the port sends anything. A reissue with a looking handle lists the provider's batches
//! created since that time (less a clock skew margin) and:
//!
//! * answers `Pending` with the same handle while any of them is still running, because a running batch's custom ids
//!   cannot be read, and the next wake looks again;
//! * reads the results of each ended one and adopts the one whose custom ids carry the tag, submitting nothing;
//! * submits only when every candidate ended and none carries the tag. The logged time is older than that submit,
//!   so a later lookup still covers it.
//!
//! A reissue with no handle means no sending record was logged, so no submit began, and the port submits. The wait
//! also covers batches other work submitted in the same window. The record is an ordinary `StepPending`, so the
//! reducer is unchanged and every build that reads `StepPending` replays the log. A looking handle from before the
//! sending record (no `since`) lists the provider's whole batch history once. A caller that keeps no log (the
//! `sending` hook is `None`) cannot close the window, and the port submits as it did before.
//!
//! # What the attempt key does not cover
//!
//! * A single call has no idempotency key at the provider, so a crash between the reply and the log append pays for
//!   the call again (design open question 1, out of scope for this port).

// SCOUT(melt-protocol-dead-surface-removal) DOC: the module doc above says "a single call, a one-item batch, or a batch
// of many items"; drop the one-item batch if `StepRequest::Batch` is removed.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use forge_flow::{PortCall, PortReply, PromptPort};
use forge_flow_model::reduce::AttemptKey;
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-inference delete forces this use to change (see the melt-inference line in Cargo.toml).
use melt_inference::{
    BatchHandle, BatchItemResult, BatchRecord, Completion, InferenceClient, InferenceError,
    InferenceRequest, ItemError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;

/// How one prompt step reaches the model.
pub enum StepRequest {
    /// One call, answered in this task.
    Call(InferenceRequest),
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: `Batch` is `Items` with one fixed id and a different reply
    // (`Shape::One`). Delete it (and `Shape::One`, `one_item_reply`); a product that wants the old meaning reads the
    // one entry of an `Items` reply. Or record in the handoff why it stays.
    /// A one-item batch. The task parks until the provider ends it.
    Batch(InferenceRequest),
    /// A batch of many items, each under its own custom id. One batch, one reservation, one parked step. The reply
    /// is a JSON object keyed by custom id (module docs).
    Items(Vec<(String, InferenceRequest)>),
}

/// What a batch step's reply looks like once the batch ends.
#[derive(Clone, Copy)]
enum Shape {
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: `Shape::One` goes with `StepRequest::Batch`; `Shape` then has
    // one variant, so drop the enum and the `Shape` parameter of `batch()`.
    /// The one item's outcome is the step's outcome.
    One,
    /// Every item keeps its own outcome in a JSON reply.
    Many,
}

/// Builds the model request of a prompt step from the step and its bound prompt. The port calls it only when it may
/// send a request: a wake that resumes a logged batch handle does not call it (module docs, "Building the request").
/// A [`BuildError`] ends the step with the reply its variant names.
pub type RequestBuilder = dyn Fn(&FlowStep, &str) -> Result<StepRequest, BuildError> + Send + Sync;

/// Why a [`RequestBuilder`] built no request. The port maps each variant to one [`PortReply`] (`reply`), so a
/// product matches the variant and never the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// The source the step reads is no longer the source the execution began with. Asking again reads the same
    /// changed source, so the port answers `Refused`: a conclusion that ends the run and is never retried. The text
    /// says what changed.
    SourceChanged(String),
    /// Any other failure. The port answers `Failed`, as an `Err` did before this type.
    Other(String),
}

impl BuildError {
    /// The reply a step ends with when its request could not be built.
    pub fn reply(self) -> PortReply {
        match self {
            BuildError::SourceChanged(why) => PortReply::Refused {
                reason: format!("the step's source changed identity: {why}"),
            },
            BuildError::Other(reason) => PortReply::Failed { reason },
        }
    }
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::SourceChanged(why) => {
                write!(f, "the step's source changed identity: {why}")
            }
            BuildError::Other(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for BuildError {}

/// A plain message is [`BuildError::Other`], so a builder can still use `?` on a `String` error.
impl From<String> for BuildError {
    fn from(reason: String) -> Self {
        BuildError::Other(reason)
    }
}

/// Batch handles this process already holds, by provider batch id. A wake in the same process reuses the handle, so
/// a batch that is still running does not take a new reservation on every look.
pub type HeldBatches = Mutex<HashMap<String, BatchHandle>>;

/// The handle a pending batch step leaves on the log (`StepPending`). A product reads a logged handle with
/// [`PendingHandle::parse`] instead of matching its JSON shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingHandle {
    /// The step logged a sending record and its batch may have been submitted, so a reissue looks for it:
    /// `{"looking_for": "<attempt key>", "since": <unix seconds>}`. The port logs it before every submit, and answers
    /// it again while a listed batch is still running. There is no batch to adopt yet. `since` is when the send
    /// began. It is `None` in a handle logged before the sending record existed.
    Looking {
        attempt_key: String,
        since: Option<u64>,
    },
    /// The step's batch, as `melt-inference` records it.
    Batch(BatchRecord),
}

impl PendingHandle {
    /// Read a logged handle. A JSON object with a `looking_for` key is a looking handle, and anything else must be a
    /// [`BatchRecord`].
    pub fn parse(handle: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(handle)
            .map_err(|e| format!("the pending handle is not JSON: {e}"))?;
        if let Some(key) = value.get("looking_for") {
            let since = match value.get("since") {
                None => None,
                Some(t) => Some(
                    t.as_u64()
                        .ok_or("the looking handle's time is not a whole number of seconds")?,
                ),
            };
            return match key.as_str() {
                Some(key) => Ok(PendingHandle::Looking {
                    attempt_key: key.to_string(),
                    since,
                }),
                None => Err("the looking handle's key is not a string".to_string()),
            };
        }
        serde_json::from_value(value)
            .map(PendingHandle::Batch)
            .map_err(|e| format!("the pending handle is not a batch record: {e}"))
    }

    /// The handle's logged text: the inverse of [`PendingHandle::parse`].
    pub fn to_handle(&self) -> String {
        match self {
            PendingHandle::Looking {
                attempt_key,
                since: None,
            } => json!({ "looking_for": attempt_key }).to_string(),
            PendingHandle::Looking {
                attempt_key,
                since: Some(since),
            } => json!({ "looking_for": attempt_key, "since": since }).to_string(),
            PendingHandle::Batch(record) => {
                serde_json::to_string(record).expect("a record serializes")
            }
        }
    }
}

/// Whether a logged handle is a looking handle and not a [`BatchRecord`].
fn is_looking(handle: &str) -> bool {
    matches!(
        PendingHandle::parse(handle),
        Ok(PendingHandle::Looking { .. })
    )
}

/// Seconds the lookup reaches back before the marker, for a provider clock ahead of the host's.
const SKEW_SECS: u64 = 300;

/// The 16 hex characters of the attempt key on every wire custom id.
pub fn attempt_tag(key: &AttemptKey) -> String {
    let digest = Sha256::digest(attempt_key_text(key).as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn attempt_key_text(key: &AttemptKey) -> String {
    format!("{}/{}/{}", key.exec_id, key.step_id, key.attempt)
}

/// Longest host item id: 64, less the 16 character tag and the underscore.
pub const MAX_ITEM_ID: usize = 47;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub struct InferencePromptPort<'a> {
    client: &'a InferenceClient,
    build: &'a RequestBuilder,
    runtime: &'a Runtime,
    held: &'a HeldBatches,
    adopt: bool,
}

impl<'a> InferencePromptPort<'a> {
    pub fn new(
        client: &'a InferenceClient,
        build: &'a RequestBuilder,
        runtime: &'a Runtime,
        held: &'a HeldBatches,
    ) -> Self {
        InferencePromptPort {
            client,
            build,
            runtime,
            held,
            adopt: true,
        }
    }

    // SCOUT(melt-protocol-dead-surface-removal) EDIT: public defeat switch on a production type (MELT-N-9); gate it,
    // and the `adopt` field it flips, behind `#[cfg(any(test, feature = "defeat"))]`.
    /// Defeat runs only: ignore the logged handle, as a port that cannot adopt would, so a reissue submits again.
    pub fn without_adopt_for_test(mut self) -> Self {
        self.adopt = false;
        self
    }

    fn call(&self, request: InferenceRequest) -> PortReply {
        match self.runtime.block_on(self.client.call(request)) {
            Ok(done) => completed(done),
            Err(e) => from_error(e),
        }
    }

    fn batch(
        &self,
        call: &PortCall<'_>,
        items: Vec<(String, InferenceRequest)>,
        shape: Shape,
    ) -> PortReply {
        let tag = attempt_tag(call.key);
        let wire: Vec<(String, InferenceRequest)> = items
            .into_iter()
            .map(|(id, r)| (format!("{tag}_{id}"), r))
            .collect();
        // SCOUT(melt-protocol-dead-surface-removal) EDIT: these reads of the `adopt` field (here and the `None if self.adopt` arm below) change when the field
        // is gated behind the defeat feature; keep the adopting path as the only path in a release build.
        let handle = if self.adopt { call.handle } else { None };
        match handle {
            // defeat-anchor: sending-record
            None if self.adopt => self.first_send(call, wire),
            None => self.submit(wire),
            Some(logged) if is_looking(logged) => self.lookup(logged, &tag, wire, shape),
            // `prompt` resumes a logged batch before it builds anything, so this arm is not reached from there.
            Some(logged) => self.resume(logged, &tag, Some(shape)),
        }
    }

    /// No logged handle, so no submit began: log the sending record, then submit.
    fn first_send(&self, call: &PortCall<'_>, wire: Vec<(String, InferenceRequest)>) -> PortReply {
        let sending = PendingHandle::Looking {
            attempt_key: attempt_key_text(call.key),
            since: Some(now_secs()),
        };
        if let Err(why) = call.log_sending(&sending.to_handle()) {
            return PortReply::Aborted {
                reason: format!("the sending record was not logged, so nothing was sent: {why}"),
            };
        }
        self.submit(wire)
    }

    /// A sending record is on the log: find the batch it may have begun, wait for it, or submit.
    fn lookup(
        &self,
        logged: &str,
        tag: &str,
        wire: Vec<(String, InferenceRequest)>,
        shape: Shape,
    ) -> PortReply {
        let since = match PendingHandle::parse(logged) {
            Ok(PendingHandle::Looking { since, .. }) => {
                since.unwrap_or(0).saturating_sub(SKEW_SECS)
            }
            Ok(PendingHandle::Batch(_)) => {
                return PortReply::Failed {
                    reason: "a batch handle is resumed, not looked up".to_string(),
                }
            }
            Err(reason) => return PortReply::Failed { reason },
        };
        let listed = match self.runtime.block_on(self.client.list_batches_since(since)) {
            Ok(l) => l,
            Err(e) => return from_error(e),
        };
        if listed.iter().any(|b| !b.status.ended()) {
            // The same handle, so the driver logs nothing new.
            return PortReply::Pending {
                handle: logged.to_string(),
            };
        }
        let prefix = format!("{tag}_");
        for candidate in listed {
            let id = &candidate.status.id;
            let ids = match self.runtime.block_on(self.client.batch_item_ids(id)) {
                Ok(ids) => ids,
                Err(e) => return from_error(e),
            };
            if ids.is_empty() || !ids.iter().all(|i| i.starts_with(&prefix)) {
                continue;
            }
            return match self.client.adopt_found_batch(id, wire) {
                Ok(handle) => {
                    let logged =
                        serde_json::to_string(&handle.record()).expect("a record serializes");
                    self.hold(handle);
                    self.resume(&logged, tag, Some(shape))
                }
                Err(e) => from_error(e),
            };
        }
        self.submit(wire)
    }

    fn submit(&self, items: Vec<(String, InferenceRequest)>) -> PortReply {
        match self.runtime.block_on(self.client.submit_batch(items)) {
            Ok(handle) => {
                let logged = serde_json::to_string(&handle.record()).expect("a record serializes");
                self.hold(handle);
                PortReply::Pending { handle: logged }
            }
            Err(e) => from_error(e),
        }
    }

    fn hold(&self, handle: BatchHandle) {
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(handle.batch_id().to_string(), handle);
    }

    /// Poll a logged batch and answer with its results once it ends. With no `shape` (a wake that built no request)
    /// the shape is read from the record ([`shape_of`]).
    fn resume(&self, logged: &str, tag: &str, shape: Option<Shape>) -> PortReply {
        let record: BatchRecord = match serde_json::from_str(logged) {
            Ok(r) => r,
            Err(e) => {
                return PortReply::Failed {
                    reason: format!("the logged batch handle is not a batch record: {e}"),
                }
            }
        };
        let shape = shape.unwrap_or_else(|| shape_of(&record, tag));
        let held = self
            .held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&record.batch_id);
        let handle = match held {
            Some(h) => h,
            // The one place a batch is adopted: a new process, or a new client, after a park or a crash.
            None => match self.client.adopt_batch(record) {
                Ok(h) => h,
                Err(e) => return from_error(e),
            },
        };
        match self.runtime.block_on(self.client.poll_batch(&handle)) {
            Err(e) => {
                self.hold(handle);
                from_error(e)
            }
            Ok(status) if !status.ended() => {
                let logged = serde_json::to_string(&handle.record()).expect("a record serializes");
                self.hold(handle);
                PortReply::Pending { handle: logged }
            }
            Ok(_) => match self.runtime.block_on(self.client.fetch_batch(handle)) {
                Err(e) => from_error(e),
                Ok(results) => match shape {
                    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: this arm goes with `Shape::One`; the match
                    // collapses to `items_reply`.
                    Shape::One => one_item_reply(results.items),
                    Shape::Many => items_reply(results.items, tag),
                },
            },
        }
    }
}

impl PromptPort for InferencePromptPort<'_> {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        // A logged batch handle is resumed without building: the batch was sent, and no request is sent again. A call
        // never answers `Pending`, so a step with a logged batch handle is a batch step.
        // defeat-anchor: lazy-build
        if self.adopt {
            if let Some(logged) = call.handle.filter(|h| !is_looking(h)) {
                return self.resume(logged, &attempt_tag(call.key), None);
            }
        }
        match (self.build)(call.step, call.prompt) {
            Err(e) => e.reply(),
            Ok(StepRequest::Call(request)) => self.call(request),
            // SCOUT(melt-protocol-dead-surface-removal) REMOVE: this arm goes with `StepRequest::Batch`.
            Ok(StepRequest::Batch(request)) => {
                self.batch(call, vec![(item_id(call), request)], Shape::One)
            }
            Ok(StepRequest::Items(items)) => match check_ids(&items) {
                Err(reason) => PortReply::Failed { reason },
                Ok(()) => self.batch(call, items, Shape::Many),
            },
        }
    }
}

// SCOUT(melt-protocol-dead-surface-removal) REMOVE: only the `StepRequest::Batch` arm uses this fixed id.
/// The one item of a one-item batch: the tag and a fixed word.
fn item_id(_call: &PortCall<'_>) -> String {
    ONE_ITEM_ID.to_string()
}

// SCOUT(melt-protocol-dead-surface-removal) REMOVE: goes with `StepRequest::Batch`, with `shape_of` and the `check_ids`
// refusal of a lone `one`.
/// The fixed host id of a one-item batch's item. An `Items` step may not use it as its only id, so a record read on a
/// wake that built nothing tells the two shapes apart.
const ONE_ITEM_ID: &str = "one";

/// The reply shape of a logged batch, read from its record: one item under the one-item batch's id is `One`.
fn shape_of(record: &BatchRecord, tag: &str) -> Shape {
    let one = format!("{tag}_{ONE_ITEM_ID}");
    let mut ids = record.reserved_micros.keys();
    match (ids.next(), ids.next()) {
        (Some(id), None) if *id == one => Shape::One,
        _ => Shape::Many,
    }
}

/// A custom id is `[A-Za-z0-9_-]{1,47}`, unique, and a batch has at least one item. Checked before any request.
fn check_ids(items: &[(String, InferenceRequest)]) -> Result<(), String> {
    if items.is_empty() {
        return Err("a batch step needs at least one item".to_string());
    }
    let mut seen = BTreeSet::new();
    for (id, _) in items {
        let ok = !id.is_empty()
            && id.len() <= MAX_ITEM_ID
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Err(format!(
                "item id {id:?} is not 1 to 47 characters of [A-Za-z0-9_-]"
            ));
        }
        if !seen.insert(id.as_str()) {
            return Err(format!("item id {id:?} repeats"));
        }
    }
    if items.len() == 1 && items[0].0 == ONE_ITEM_ID {
        return Err(format!(
            "item id {ONE_ITEM_ID:?} alone is the one-item batch's id; name the item otherwise"
        ));
    }
    Ok(())
}

// SCOUT(melt-protocol-dead-surface-removal) REMOVE: only the `Shape::One` arm calls this.
fn one_item_reply(items: Vec<BatchItemResult>) -> PortReply {
    match items.into_iter().next() {
        None => PortReply::Failed {
            reason: "the batch ended with no item".to_string(),
        },
        Some(item) => match item.outcome {
            Ok(done) => completed(done),
            Err(ItemError::Refused(done)) => PortReply::Refused { reason: done.text },
            Err(other) => PortReply::Failed {
                reason: format!("the batch item did not complete: {other:?}"),
            },
        },
    }
}

/// The ended many-item batch as one reply keyed by custom id. The step finishes whatever the items did.
fn items_reply(items: Vec<BatchItemResult>, tag: &str) -> PortReply {
    let prefix = format!("{tag}_");
    let mut entries: BTreeMap<String, Value> = BTreeMap::new();
    let mut tokens = 0u64;
    let mut micros = 0u64;
    for item in items {
        micros = micros.saturating_add(item.cost_micros);
        let mut entry = match item.outcome {
            Ok(done) => {
                tokens = tokens.saturating_add(usage_tokens(&done));
                json!({"status": "succeeded", "text": done.text, "usage": usage_json(&done)})
            }
            Err(ItemError::Refused(done)) => {
                tokens = tokens.saturating_add(usage_tokens(&done));
                json!({"status": "refused", "text": done.text, "usage": usage_json(&done)})
            }
            Err(ItemError::Errored { error_type }) => {
                json!({"status": "errored", "error_type": error_type})
            }
            Err(ItemError::Canceled) => json!({"status": "canceled"}),
            Err(ItemError::Expired) => json!({"status": "expired"}),
            Err(ItemError::Missing) => json!({"status": "missing"}),
            Err(ItemError::Malformed) => json!({"status": "malformed"}),
        };
        // The settled cost of this item, whatever its outcome: these sum to the reply's Spend.
        entry["cost_micros"] = json!(item.cost_micros);
        let id = item
            .custom_id
            .strip_prefix(&prefix)
            .unwrap_or(&item.custom_id);
        entries.insert(id.to_string(), entry);
    }
    PortReply::Finished {
        reply: serde_json::to_string(&entries).expect("a JSON map serializes"),
        spend: Spend {
            tokens,
            usd: micros as f64 / 1_000_000.0,
        },
        node: None,
    }
}

/// The tokens one item used, as the provider reported them.
fn usage_json(done: &Completion) -> Value {
    json!({
        "input": done.usage.input_tokens,
        "output": done.usage.output_tokens,
        "cache_read": done.usage.cache_read_input_tokens,
        "cache_write": done.usage.cache_creation_input_tokens,
    })
}

fn usage_tokens(done: &Completion) -> u64 {
    done.usage
        .input_tokens
        .saturating_add(done.usage.output_tokens)
}

fn completed(done: Completion) -> PortReply {
    if done.refused() {
        return PortReply::Refused { reason: done.text };
    }
    let spend = Spend {
        tokens: done
            .usage
            .input_tokens
            .saturating_add(done.usage.output_tokens),
        // Micro-units of the client's rates, read as micro-dollars.
        usd: done.cost_micros as f64 / 1_000_000.0,
    };
    PortReply::Finished {
        reply: done.text,
        spend,
        node: None,
    }
}

/// A request the provider will never accept fails the step. A condition that may clear aborts, so the task retries
/// and nothing is recorded for the step.
fn from_error(e: InferenceError) -> PortReply {
    let reason = e.to_string();
    match e {
        InferenceError::CitationsWithStructuredOutput
        | InferenceError::UnsupportedMode { .. }
        | InferenceError::UnsupportedDocument { .. }
        | InferenceError::DocumentTooLarge { .. }
        | InferenceError::DocumentTooManyPages { .. }
        | InferenceError::InvalidRequest(_)
        | InferenceError::BatchItem { .. }
        | InferenceError::Rejected { .. }
        | InferenceError::MalformedResponse(_) => PortReply::Failed { reason },
        _ => PortReply::Aborted { reason },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> BatchRecord {
        BatchRecord {
            batch_id: "msgbatch_1".into(),
            reserved_micros: BTreeMap::from([("a".to_string(), 7)]),
            submitted_at: 1_700_000_000,
            models: vec!["m".into()],
        }
    }

    #[test]
    fn the_parser_tells_a_looking_handle_from_a_batch_record() {
        let looking = r#"{"looking_for":"exec/s1/1"}"#;
        assert_eq!(
            PendingHandle::parse(looking),
            Ok(PendingHandle::Looking {
                attempt_key: "exec/s1/1".into(),
                since: None,
            })
        );
        assert!(is_looking(looking));
        let sending = r#"{"looking_for":"exec/s1/1","since":1700000000}"#;
        assert_eq!(
            PendingHandle::parse(sending),
            Ok(PendingHandle::Looking {
                attempt_key: "exec/s1/1".into(),
                since: Some(1_700_000_000),
            })
        );
        assert!(is_looking(sending));
        assert!(PendingHandle::parse(r#"{"looking_for":"k","since":"soon"}"#).is_err());

        let batch = serde_json::to_string(&record()).unwrap();
        assert_eq!(
            PendingHandle::parse(&batch),
            Ok(PendingHandle::Batch(record()))
        );
        assert!(!is_looking(&batch));

        assert!(PendingHandle::parse("not json").is_err());
        assert!(PendingHandle::parse(r#"{"looking_for":3}"#).is_err());
        assert!(PendingHandle::parse(r#"{"batch_id":"b"}"#).is_err());
    }

    /// Golden: the logged handle bytes. A handle already on a log must still parse after this type.
    #[test]
    fn the_handle_bytes_are_unchanged() {
        let looking = PendingHandle::Looking {
            attempt_key: "exec/s1/1".into(),
            since: None,
        };
        assert_eq!(looking.to_handle(), r#"{"looking_for":"exec/s1/1"}"#);
        let sending = PendingHandle::Looking {
            attempt_key: "exec/s1/1".into(),
            since: Some(1_700_000_000),
        };
        assert_eq!(
            sending.to_handle(),
            r#"{"looking_for":"exec/s1/1","since":1700000000}"#
        );
        assert_eq!(
            PendingHandle::Batch(record()).to_handle(),
            r#"{"batch_id":"msgbatch_1","reserved_micros":{"a":7},"submitted_at":1700000000,"models":["m"]}"#
        );
        for handle in [looking, sending, PendingHandle::Batch(record())] {
            assert_eq!(PendingHandle::parse(&handle.to_handle()), Ok(handle));
        }
    }
}
