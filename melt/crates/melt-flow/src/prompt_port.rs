//! The product worker's [`PromptPort`]: a `prompt` step becomes a model call through `melt-inference`.
//!
//! A step is a single call or a batch of many items keyed by custom id, as the host's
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
//! "stop_reason": ..., "error_type": ...}}`. `text` is present for a succeeded or refused item, `error_type` for an
//! errored item. `stop_reason` is present for a succeeded or refused item whose provider gave one: `end_turn`,
//! `max_tokens`, `stop_sequence`, `tool_use`, `refused`, or the provider's own word for `StopReason::Other`. No entry
//! holds the provider's error message. A
//! refused or errored item does not make the step `Refused` or `Failed`: the step is `Finished` and the flow reads
//! each entry (a refusal is a conclusion in that entry and is never retried). Spend is the sum over every item,
//! refused and errored items included. An adopted batch carries no request modes, so `text` is the model's text and
//! no structured value is decoded.
//!
//! # A refused submission
//!
//! When submitting a batch ends the step `Failed` (the provider refused it, or a request failed the check), the
//! reason is a [`BatchRefused`]: it starts with [`BatchRefused::CODE`] and holds the step id, the error's kind and
//! the HTTP status when there is one. [`BatchRefused::parse`] reads it back. It holds no provider message. A response
//! that does not decode is not a refusal, because the batch may exist. A submission that aborts is not one either.
//!
//! # Building the request
//!
//! The port calls the host's [`RequestBuilder`] only when it may send a request: a first issue, or a reissue with no
//! handle or a looking handle, which may submit. A reissue with a logged batch handle resumes that batch and builds
//! nothing, so a product never builds a request the port will not send. A [`BuildError`] ends the step: `SourceChanged` answers `Refused`, `Other` answers `Failed`.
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
//! event log: before it sends, it logs a sending record ([`PortCall::log_sending`]), a looking handle that carries
//! the send time, `{"looking_for": "<attempt key>", "since": <unix seconds>}`. The driver makes it durable as a
//! `StepPending` event before the port sends anything.
//!
//! The record says a request may have gone out, so the port logs it only when it can send: it first checks the items,
//! reserves their cost and loads the key (`InferenceClient::prepare_batch`), then logs the record, then sends with
//! that same key. A step that fails any of those first steps logs no record. When the record cannot be logged,
//! nothing is sent and the reservation is released.
//!
//! A reissue with a looking handle lists the provider's batches created since that time (less a clock skew margin)
//! and:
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
//! # A request that was never sent
//!
//! A product may settle money on the claim that a step sent nothing, so the port makes it only where the execution's
//! log proves it. It answers `Aborted` with a [`RequestNotSent`], whose text starts with [`RequestNotSent::CODE`],
//! only when all of these hold:
//!
//! * the key was refused or could not be loaded;
//! * the step is a batch ([`StepRequest::Items`]);
//! * the attempt key names the step's first attempt (the number is 1, and rises with every retry and revisit);
//! * the issue carries no logged handle;
//! * the caller keeps a log (the `sending` hook is `Some`).
//!
//! A batch sends nothing before its sending record is on the log, so a first attempt with no record has never sent.
//! Nothing is recorded for the step, so a later run issues it again. A caller matches the text with
//! [`RequestNotSent::matches`]. [`crate::host::FlowHandler`] ends the task as a retry with that same text. The claim
//! covers the named step only. Other steps of the execution may have sent.
//!
//! Every other refused key answers `Aborted` with the client's own error, which says nothing about earlier sends:
//!
//! * a single call, which logs no record, so an earlier issue may have sent (a timeout records nothing);
//! * a later attempt of a step, whose earlier attempt may have sent;
//! * a reissue with a logged handle;
//! * a caller with no log.
//!
//! The proof rests on two things the port cannot check. The request builder keeps a batch step a batch step on every
//! issue: an issue it made a single call may have sent with no record. And every earlier issue wrote to this same
//! log, from a build that logs the sending record before it sends: executions begun before 13 November 2026 are
//! drained first (`docs/decisions.md`).
//!
//! # What the attempt key does not cover
//!
//! * A single call has no idempotency key at the provider and logs no sending record. When its reply never reaches
//!   the log (a timeout, or a crash before the append), the next issue sends and may pay again (design open question
//!   1, out of scope for this port).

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
    InferenceRequest, ItemError, StopReason,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;

/// How one prompt step reaches the model.
pub enum StepRequest {
    /// One call, answered in this task.
    Call(InferenceRequest),
    /// A batch of many items, each under its own custom id. One batch, one reservation, one parked step. The reply
    /// is a JSON object keyed by custom id (module docs).
    Items(Vec<(String, InferenceRequest)>),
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

/// A batch step that has sent no request, on this issue or an earlier one, because its model key could not be loaded.
/// The port answers it only where the log proves that (module docs, "A request that was never sent"), as the text of
/// [`PortReply::Aborted`], and the host ends the task with the same text. It speaks for the named step only. The text
/// starts with [`RequestNotSent::CODE`] and a colon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestNotSent {
    /// The step that sent nothing.
    pub step: String,
    /// Why the key was not loaded. It carries no key material.
    pub why: String,
}

impl RequestNotSent {
    /// The stable name of the error.
    pub const CODE: &'static str = "request_not_sent";

    /// Whether `message`, a port's abort reason or a flow task's retry reason, is this error.
    pub fn matches(message: &str) -> bool {
        message
            .strip_prefix(Self::CODE)
            .is_some_and(|rest| rest.starts_with(": "))
    }
}

impl std::fmt::Display for RequestNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: step {} has sent no request, because its model key could not be loaded: {}",
            Self::CODE,
            self.step,
            self.why
        )
    }
}

impl std::error::Error for RequestNotSent {}

/// A batch whose submission was refused, so the step ends `Failed` (module docs, "A refused submission"). Its text is
/// the reason of that [`PortReply::Failed`]. It starts with [`BatchRefused::CODE`] and a colon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRefused {
    /// The step whose batch was refused.
    pub step: String,
    /// [`InferenceError::kind`] of the refusal.
    pub kind: String,
    /// The HTTP status, when the provider answered with one.
    pub status: Option<u16>,
    /// The client's own description of the error. It carries no provider message.
    pub why: String,
}

impl BatchRefused {
    /// The stable name of the error.
    pub const CODE: &'static str = "batch_refused";

    /// Read a port's `Failed` reason. `None` when it is not this error.
    pub fn parse(message: &str) -> Option<Self> {
        let rest = message.strip_prefix(Self::CODE)?.strip_prefix(": step=")?;
        // The step id is a JSON string, so no character in it can be taken for a field.
        let mut step = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let name = step.next()?.ok()?;
        let rest = rest[step.byte_offset()..].strip_prefix(" kind=")?;
        let (kind, rest) = rest.split_once(" status=")?;
        let (status, why) = rest.split_once(": ")?;
        let status = match status {
            "none" => None,
            n => Some(n.parse().ok()?),
        };
        Some(BatchRefused {
            step: name,
            kind: kind.to_string(),
            status,
            why: why.to_string(),
        })
    }
}

impl std::fmt::Display for BatchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = match self.status {
            Some(n) => n.to_string(),
            None => "none".to_string(),
        };
        write!(
            f,
            "{}: step={} kind={} status={status}: {}",
            Self::CODE,
            json!(self.step),
            self.kind,
            self.why
        )
    }
}

impl std::error::Error for BatchRefused {}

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
    #[cfg(any(test, feature = "defeat"))]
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
            #[cfg(any(test, feature = "defeat"))]
            adopt: true,
        }
    }

    // Compiled only under cfg(test) or the `defeat` feature, so no release build exports it.
    #[cfg(any(test, feature = "defeat"))]
    /// Defeat runs only: ignore the logged handle, as a port that cannot adopt would, so a reissue submits again.
    pub fn without_adopt_for_test(mut self) -> Self {
        self.adopt = false;
        self
    }

    /// Whether the port adopts a logged handle. A release build always does.
    fn adopting(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.adopt;
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }

    fn call(&self, request: InferenceRequest) -> PortReply {
        match self.runtime.block_on(self.client.call(request)) {
            Ok(done) => completed(done),
            Err(e) => from_error(e),
        }
    }

    fn batch(&self, call: &PortCall<'_>, items: Vec<(String, InferenceRequest)>) -> PortReply {
        let tag = attempt_tag(call.key);
        let wire: Vec<(String, InferenceRequest)> = items
            .into_iter()
            .map(|(id, r)| (format!("{tag}_{id}"), r))
            .collect();
        let handle = if self.adopting() { call.handle } else { None };
        match handle {
            // defeat-anchor: sending-record
            None if self.adopting() => self.first_send(call, wire),
            None => self.submit(&call.key.step_id, wire),
            Some(logged) if is_looking(logged) => {
                self.lookup(&call.key.step_id, logged, &tag, wire)
            }
            // `prompt` resumes a logged batch before it builds anything, so this arm is not reached from there.
            Some(logged) => self.resume(logged, &tag),
        }
    }

    /// No logged handle, so no submit began: reserve and load the key, log the sending record, then send.
    fn first_send(&self, call: &PortCall<'_>, wire: Vec<(String, InferenceRequest)>) -> PortReply {
        // The key comes before the record: a batch that cannot be sent leaves none.
        // defeat-anchor: key-before-record
        let prepared = match self.runtime.block_on(self.client.prepare_batch(wire)) {
            Ok(prepared) => prepared,
            // `Credential` comes only from the key load, which is before the send.
            Err(e @ InferenceError::Credential(_)) if no_earlier_send(call) => {
                return not_sent(&call.key.step_id, &e)
            }
            Err(e) => return submit_error(&call.key.step_id, e),
        };
        let sending = PendingHandle::Looking {
            attempt_key: attempt_key_text(call.key),
            since: Some(now_secs()),
        };
        // Outside `block_on`: the log store may drive a runtime of its own.
        if let Err(why) = call.log_sending(&sending.to_handle()) {
            // Dropping `prepared` releases its reservation.
            return PortReply::Aborted {
                reason: format!("the sending record was not logged, so nothing was sent: {why}"),
            };
        }
        let sent = self.runtime.block_on(prepared.send());
        self.submitted(&call.key.step_id, sent)
    }

    /// A sending record is on the log: find the batch it may have begun, wait for it, or submit.
    fn lookup(
        &self,
        step: &str,
        logged: &str,
        tag: &str,
        wire: Vec<(String, InferenceRequest)>,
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
                    self.resume(&logged, tag)
                }
                Err(e) => from_error(e),
            };
        }
        self.submit(step, wire)
    }

    fn submit(&self, step: &str, items: Vec<(String, InferenceRequest)>) -> PortReply {
        let sent = self.runtime.block_on(self.client.submit_batch(items));
        self.submitted(step, sent)
    }

    /// A submitted batch parks the step on its handle.
    fn submitted(&self, step: &str, sent: Result<BatchHandle, InferenceError>) -> PortReply {
        match sent {
            Ok(handle) => {
                let logged = serde_json::to_string(&handle.record()).expect("a record serializes");
                self.hold(handle);
                PortReply::Pending { handle: logged }
            }
            Err(e) => submit_error(step, e),
        }
    }

    fn hold(&self, handle: BatchHandle) {
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(handle.batch_id().to_string(), handle);
    }

    /// Poll a logged batch and answer with its results once it ends.
    fn resume(&self, logged: &str, tag: &str) -> PortReply {
        let record: BatchRecord = match serde_json::from_str(logged) {
            Ok(r) => r,
            Err(e) => {
                return PortReply::Failed {
                    reason: format!("the logged batch handle is not a batch record: {e}"),
                }
            }
        };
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
                Ok(results) => items_reply(results.items, tag),
            },
        }
    }
}

impl PromptPort for InferencePromptPort<'_> {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        // A logged batch handle is resumed without building: the batch was sent, and no request is sent again. A call
        // never answers `Pending`, so a step with a logged batch handle is a batch step.
        // defeat-anchor: lazy-build
        if self.adopting() {
            if let Some(logged) = call.handle.filter(|h| !is_looking(h)) {
                return self.resume(logged, &attempt_tag(call.key));
            }
        }
        match (self.build)(call.step, call.prompt) {
            Err(e) => e.reply(),
            Ok(StepRequest::Call(request)) => self.call(request),
            Ok(StepRequest::Items(items)) => match check_ids(&items) {
                Err(reason) => PortReply::Failed { reason },
                Ok(()) => self.batch(call, items),
            },
        }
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
    Ok(())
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
                completion_entry("succeeded", &done)
            }
            Err(ItemError::Refused(done)) => {
                tokens = tokens.saturating_add(usage_tokens(&done));
                completion_entry("refused", &done)
            }
            Err(ItemError::Errored { error_type, .. }) => {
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

/// The entry of an item that has a completion.
fn completion_entry(status: &str, done: &Completion) -> Value {
    let mut entry = json!({"status": status, "text": done.text, "usage": usage_json(done)});
    if let Some(stop) = &done.stop_reason {
        entry["stop_reason"] = json!(stop_word(stop));
    }
    entry
}

/// The word a reply entry names a stop reason by.
fn stop_word(stop: &StopReason) -> &str {
    match stop {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::StopSequence => "stop_sequence",
        StopReason::ToolUse => "tool_use",
        StopReason::Refused => "refused",
        StopReason::Other(word) => word,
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

/// Whether the log proves that no earlier issue of a batch step with no logged handle sent a request: this is the
/// step's first attempt, so no earlier attempt exists, and the caller keeps a log, so an earlier issue of this
/// attempt that sent would have left its record there. Only [`InferencePromptPort::first_send`] may ask: the caller
/// has no logged handle, and its step is a batch.
fn no_earlier_send(call: &PortCall<'_>) -> bool {
    call.key.attempt == 1 && call.sending.is_some()
}

/// The abort of a step that has sent no request ([`RequestNotSent`]).
fn not_sent(step: &str, e: &InferenceError) -> PortReply {
    PortReply::Aborted {
        reason: RequestNotSent {
            step: step.to_string(),
            why: e.to_string(),
        }
        .to_string(),
    }
}

/// The reply to a batch submission that failed: [`from_error`]'s, with a `Failed` reason that is a [`BatchRefused`].
/// A response that does not decode keeps its own text, because the batch may exist.
fn submit_error(step: &str, e: InferenceError) -> PortReply {
    if matches!(e, InferenceError::MalformedResponse(_)) {
        return from_error(e);
    }
    let kind = e.kind().to_string();
    let status = http_status(&e);
    match from_error(e) {
        PortReply::Failed { reason } => PortReply::Failed {
            reason: BatchRefused {
                step: step.to_string(),
                kind,
                status,
                why: reason,
            }
            .to_string(),
        },
        other => other,
    }
}

fn http_status(e: &InferenceError) -> Option<u16> {
    match e {
        InferenceError::Rejected { status } => Some(*status),
        InferenceError::BatchItem { error, .. } => http_status(error),
        _ => None,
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

    #[test]
    fn the_batch_refused_parser_reads_only_its_own_text() {
        let refused = BatchRefused {
            step: "i 1: status=9".into(),
            kind: "inference.rejected".into(),
            status: Some(400),
            why: "request rejected with 400".into(),
        };
        assert_eq!(
            BatchRefused::parse(&refused.to_string()),
            Some(refused.clone())
        );
        let no_status = BatchRefused {
            status: None,
            ..refused
        };
        assert_eq!(BatchRefused::parse(&no_status.to_string()), Some(no_status));

        let not_sent = RequestNotSent {
            step: "i1".into(),
            why: "credential: refused".into(),
        }
        .to_string();
        assert_eq!(BatchRefused::parse(&not_sent), None);
        assert_eq!(BatchRefused::parse("request rejected with 400"), None);
        assert_eq!(BatchRefused::parse("batch_refused: nonsense"), None);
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
