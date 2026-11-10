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
//! The port checks every custom id (`[A-Za-z0-9_-]{1,64}`, unique, at least one item) and fails the step before any
//! provider request when one is bad. One batch carries every item under one reservation and parks one step. When the
//! batch ends the reply is one JSON object keyed by custom id, in custom id order whatever order the provider returned:
//! `{"<id>": {"status": "succeeded"|"refused"|"errored"|"canceled"|"expired"|"missing"|"malformed", "text": ...,
//! "error_type": ...}}`. `text` is present for a succeeded or refused item, `error_type` for an errored item. A
//! refused or errored item does not make the step `Refused` or `Failed`: the step is `Finished` and the flow reads each
//! entry (a refusal is a conclusion in that entry and is never retried). Spend is the sum over every item, refused and
//! errored items included. An adopted batch carries no request modes, so `text` is the model's text and no structured
//! value is decoded.
//!
//! # What the attempt key does not cover
//!
//! * A single call has no idempotency key at the provider, so a crash between the reply and the log append pays for
//!   the call again (design open question 1, out of scope for this port).
//! * A crash between a batch's submission and the `StepPending` append leaves a reissue with no handle. The port
//!   cannot find a batch by its key, so it submits again. The cost is bounded to that window, and for a many-item
//!   batch it is the whole batch. `tests/multi_batch.rs` `items_crash_before_pending_append_submits_again` pins this
//!   behaviour. Finding a batch by key is a separate feature.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use forge_flow::{PortCall, PortReply, PromptPort};
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;
use melt_inference::{
    BatchHandle, BatchItemResult, BatchRecord, Completion, InferenceClient, InferenceError,
    InferenceRequest, ItemError,
};
use serde_json::{json, Value};
use tokio::runtime::Runtime;

/// How one prompt step reaches the model.
pub enum StepRequest {
    /// One call, answered in this task.
    Call(InferenceRequest),
    /// A one-item batch. The task parks until the provider ends it.
    Batch(InferenceRequest),
    /// A batch of many items, each under its own custom id. One batch, one reservation, one parked step. The reply
    /// is a JSON object keyed by custom id (module docs).
    Items(Vec<(String, InferenceRequest)>),
}

/// What a batch step's reply looks like once the batch ends.
#[derive(Clone, Copy)]
enum Shape {
    /// The one item's outcome is the step's outcome.
    One,
    /// Every item keeps its own outcome in a JSON reply.
    Many,
}

/// Builds the model request of a prompt step from the step and its bound prompt. An `Err` fails the step.
pub type RequestBuilder = dyn Fn(&FlowStep, &str) -> Result<StepRequest, String> + Send + Sync;

/// Batch handles this process already holds, by provider batch id. A wake in the same process reuses the handle, so
/// a batch that is still running does not take a new reservation on every look.
pub type HeldBatches = Mutex<HashMap<String, BatchHandle>>;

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
        let handle = if self.adopt { call.handle } else { None };
        match handle {
            None => self.submit(items),
            Some(logged) => self.resume(logged, shape),
        }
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

    fn resume(&self, logged: &str, shape: Shape) -> PortReply {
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
                Ok(results) => match shape {
                    Shape::One => one_item_reply(results.items),
                    Shape::Many => items_reply(results.items),
                },
            },
        }
    }
}

impl PromptPort for InferencePromptPort<'_> {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        match (self.build)(call.step, call.prompt) {
            Err(reason) => PortReply::Failed { reason },
            Ok(StepRequest::Call(request)) => self.call(request),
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

/// The provider's batch item id: `[A-Za-z0-9_-]{1,64}`, built from the step and the attempt.
fn item_id(call: &PortCall<'_>) -> String {
    let mut id: String = format!("{}-{}", call.key.step_id, call.key.attempt)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    id.truncate(64);
    id
}

/// A custom id is `[A-Za-z0-9_-]{1,64}`, unique, and a batch has at least one item. Checked before any request.
fn check_ids(items: &[(String, InferenceRequest)]) -> Result<(), String> {
    if items.is_empty() {
        return Err("a batch step needs at least one item".to_string());
    }
    let mut seen = BTreeSet::new();
    for (id, _) in items {
        let ok = !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Err(format!(
                "item id {id:?} is not 1 to 64 characters of [A-Za-z0-9_-]"
            ));
        }
        if !seen.insert(id.as_str()) {
            return Err(format!("item id {id:?} repeats"));
        }
    }
    Ok(())
}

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
fn items_reply(items: Vec<BatchItemResult>) -> PortReply {
    let mut entries: BTreeMap<String, Value> = BTreeMap::new();
    let mut tokens = 0u64;
    let mut micros = 0u64;
    for item in items {
        micros = micros.saturating_add(item.cost_micros);
        let entry = match item.outcome {
            Ok(done) => {
                tokens = tokens.saturating_add(usage_tokens(&done));
                json!({"status": "succeeded", "text": done.text})
            }
            Err(ItemError::Refused(done)) => {
                tokens = tokens.saturating_add(usage_tokens(&done));
                json!({"status": "refused", "text": done.text})
            }
            Err(ItemError::Errored { error_type }) => {
                json!({"status": "errored", "error_type": error_type})
            }
            Err(ItemError::Canceled) => json!({"status": "canceled"}),
            Err(ItemError::Expired) => json!({"status": "expired"}),
            Err(ItemError::Missing) => json!({"status": "missing"}),
            Err(ItemError::Malformed) => json!({"status": "malformed"}),
        };
        entries.insert(item.custom_id, entry);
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
