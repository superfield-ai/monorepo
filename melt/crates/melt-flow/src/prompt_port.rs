//! The product worker's [`PromptPort`]: a `prompt` step becomes a model call through `melt-inference`.
//!
//! A step is a single call or a one-item batch, as the host's [`RequestBuilder`] says. A single call answers
//! `Finished`, `Refused` or `Failed` at once. A batch is submitted and answers `Pending`, and its handle is the
//! [`BatchRecord`] as JSON. The driver logs that handle as `StepPending`. When the task wakes, the driver reissues the
//! step under its original attempt key with the handle, and the port adopts the batch (`InferenceClient::adopt_batch`),
//! polls it, and either answers `Pending` again with the same handle or fetches the results. It never submits a second
//! batch for a step whose handle is on the log.
//!
//! # What the attempt key does not cover
//!
//! * A single call has no idempotency key at the provider, so a crash between the reply and the log append pays for
//!   the call again (design open question 1, out of scope for this port).
//! * A crash between a batch's submission and the `StepPending` append leaves a reissue with no handle. The port
//!   cannot find a batch by its key, so it submits again. The cost is bounded to that window.

use std::collections::HashMap;
use std::sync::Mutex;

use forge_flow::{PortCall, PortReply, PromptPort};
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;
use melt_inference::{
    BatchHandle, BatchRecord, Completion, InferenceClient, InferenceError, InferenceRequest,
    ItemError,
};
use tokio::runtime::Runtime;

/// How one prompt step reaches the model.
pub enum StepRequest {
    /// One call, answered in this task.
    Call(InferenceRequest),
    /// A one-item batch. The task parks until the provider ends it.
    Batch(InferenceRequest),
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

    fn batch(&self, call: &PortCall<'_>, request: InferenceRequest) -> PortReply {
        let handle = if self.adopt { call.handle } else { None };
        match handle {
            None => self.submit(call, request),
            Some(logged) => self.resume(logged),
        }
    }

    fn submit(&self, call: &PortCall<'_>, request: InferenceRequest) -> PortReply {
        let item = vec![(item_id(call), request)];
        match self.runtime.block_on(self.client.submit_batch(item)) {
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

    fn resume(&self, logged: &str) -> PortReply {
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
                Ok(results) => match results.items.into_iter().next() {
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
            Ok(StepRequest::Batch(request)) => self.batch(call, request),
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
