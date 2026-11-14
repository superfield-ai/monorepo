//! The exec span of the version 0 seam: run `crate::exec` and emit its span.
//!
//! Behind the `redesign-pending` feature with `crate::exec` (crates/fastenv/docs/architecture.md, "The
//! redesign-pending feature"). The span itself is `super::record_exec`, in the default build.

use std::path::Path;

use anyhow::Result;

use super::{now_nanos, record_exec, Telemetry};
use crate::exec::{self, ExecOptions, Outcome};

/// Run an exec and emit its span. `opts.trace` supplies the trace. Without it
/// this is `exec::run_exec_outcome`.
pub fn exec_traced(
    tel: &Telemetry,
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
) -> Result<Outcome> {
    let Some(job) = opts.trace.as_ref() else {
        return exec::run_exec_outcome(fork_id, command, root, opts);
    };
    let start = now_nanos();
    let result = exec::run_exec_outcome(fork_id, command, root, opts);
    let secrets: Vec<String> = opts
        .secret_leases
        .iter()
        .map(|l| l.secret_value.clone())
        .collect();
    let (exit_code, error, usage) = match &result {
        Ok(o) => (
            o.exit_code,
            o.stopped.as_ref().map(|r| r.to_string()),
            o.usage.as_ref(),
        ),
        Err(e) => (1, Some(format!("{e:#}")), None),
    };
    record_exec(tel, job, start, exit_code, error, usage, &secrets);
    result
}
