//! The hosted plan adapter: the HTTP side of `forge_core::hosted_plan`, for a hosted forge such as Platform.
//! Hero Pass candidate (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! It is shaped after [`crate::platform_executor`], the flowd adapter ctl already owns. One route answers one
//! call:
//!
//! - `POST /plan/calls` takes a [`HostedPlanRequest`]. `200` carries the reply. `400` means the body is not a
//!   request. `404` means no such ticket. `410` means the ticket is closed. `422` names the bad field. `501` names
//!   what ctl has not built, by its stable code. Every answer but `200` changed nothing.
//!
//! **Nothing here runs.** No program declares it, it holds no listener, and [`Unbuilt`] refuses every call. A
//! real program would listen on loopback only ([`crate::platform_executor::require_loopback`]), because the
//! hosted service sends no credential.

use forge_core::hosted_plan::{
    check, HostedPlanError, HostedPlanReply, HostedPlanRequest, HostedPlanUnsupported,
    HOSTED_PLAN_SCHEMA,
};
use serde_json::{json, Value};

// Plan: ctl-hosted-plan-adapter (forge plan §4.4 "Choice, from canon", §5 ctl)
// Intent: Platform reaches a project's plan over HTTP and links no ctl crate.
// Approach: `answer` is the whole routing table as a pure function, so the listener of `platform_executor` can
//           serve it once a `PlanService` opens a real store. The service takes the store's lock and its
//           compare-and-swap. This adapter holds no policy.
// Status: `answer` is implemented and untested. The only `PlanService` refuses. There is no listener and no
//         binary, so no hosted call reaches a plan store.
/// Opens a project's plan and serves one checked call.
pub trait PlanService {
    fn serve(&self, request: &HostedPlanRequest) -> Result<HostedPlanReply, HostedPlanError>;
}

/// The service this build has. It refuses every call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unbuilt;

impl PlanService for Unbuilt {
    fn serve(&self, _request: &HostedPlanRequest) -> Result<HostedPlanReply, HostedPlanError> {
        Err(HostedPlanUnsupported::NoWayIn.into())
    }
}

/// The one route.
pub const CALLS_PATH: &str = "/plan/calls";

/// Answer one HTTP request: the status and the JSON body.
pub fn answer(service: &dyn PlanService, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
    if path != CALLS_PATH {
        return (404, json!({ "error": "not_found" }));
    }
    if method != "POST" {
        return (405, json!({ "error": "method_not_allowed" }));
    }
    let request: HostedPlanRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(e) => {
            return (
                400,
                json!({ "error": "body_not_a_plan_call", "detail": e.to_string() }),
            )
        }
    };
    match check(&request).and_then(|()| service.serve(&request)) {
        Ok(reply) => (
            200,
            json!({ "schema": HOSTED_PLAN_SCHEMA, "call_id": request.call_id, "reply": reply }),
        ),
        Err(e) => {
            let (status, code) = match &e {
                HostedPlanError::Invalid(_) => (422, "invalid_call"),
                HostedPlanError::UnknownTicket(_) => (404, "unknown_ticket"),
                HostedPlanError::ClosedTicket(_) => (410, "closed_ticket"),
                HostedPlanError::Unsupported(u) => (501, u.code()),
            };
            (
                status,
                json!({ "call_id": request.call_id, "error": code, "detail": e.to_string() }),
            )
        }
    }
}
