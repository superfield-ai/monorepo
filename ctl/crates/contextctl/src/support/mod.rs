//! The customer-support profile (`docs/contextctl/architecture.md` §11.3).
//!
//! Configuration over the same primitives as every other profile, adding what
//! is specific to support:
//! - [`applicability`]: resolve the applicable policy decision for a case
//!   from authoritative inputs before any generated explanation, and hand off
//!   or report unavailable when that cannot be done completely.
//! - [`consumer`]: freshness checks before consequential steps, action
//!   authorization left with the support system, and delivery kept apart
//!   from adoption.
//! - [`challenge`]: the correction lifecycle from originating cases to a
//!   verified outcome, with recurrence reopening it. flowd hosts its durable
//!   operations.
//!
//! The support system owns cases, actions and adoption reports. Contextctl
//! supplies versioned policy and evidence; it cannot revoke delivered text
//! or certify that a model followed it.

pub mod applicability;
pub mod challenge;
pub mod consumer;
