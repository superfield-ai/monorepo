//! External probes. A probe calls the system from outside, checks the answer, and reports one span per run.
//!
//! Built so far: the transport-agnostic core. A probe definition is validated, run through a [`Transport`], judged by its
//! checks, and reported as a client span (plus an error log on failure) with tier `probe`. The run starts a W3C trace
//! and sends it in the `traceparent` header, so the app's own spans join the probe's trace.
//! Not built yet: the HTTP transport (waits on the `melt-http` decision), the Chromium journey kind, and the container image.
//!
//! What a probe never records: request headers, request or response bodies, URL query strings, or URL credentials.
//! A probe holds real credentials, so its telemetry must not be a place they can leak.

pub mod def;
pub mod run;
pub mod streak;

pub use def::{Check, ProbeDef};
pub use run::{run, Request, Response, RunResult, Transport};
pub use streak::{Change, Streak};
