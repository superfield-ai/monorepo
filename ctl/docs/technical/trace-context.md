# Trace context through a run

Status: implemented by `docker-api-job-carries-trace-context` (2026-10-20).
Read with `ci-docker-proxy.md` ("The server and flowd's wiring, as built",
the job's argv additions) and `daemon.md` §4 (the `run_step` wire shape).

## What this is, and what it is not

A ctl run can be *part of* someone else's trace. The monorepo starts a unit
of work, asks workctl to run CI for it, and wants the run, the CI container
and the merge to show up in one trace in its own OTLP store.

This is the carrier for that, and only the carrier:

- ctl links **no OpenTelemetry crate**, emits **no span**, and speaks to
  **no collector**. `cargo tree --workspace | grep -i opentelemetry` is
  empty and `Cargo.lock` gained nothing for this feature; the only mentions
  of OTLP in the tree are prose like this page. That is a property of the
  design, not an omission.
- The sink is the monorepo's own OTLP receiver (its `anomaly` crate). Span
  emission from workctl and flowd is a later feature.
- All ctl does is take a W3C `traceparent` in, hand it to the job
  unmodified, and record the trace id in the run record so a reader can look
  the run up.

The same row is going into the fastenv backend's job contract (the
monorepo's `crates/fastenv/docs/redesign-architecture.md` §4), so both
backends carry trace context the same way.

## In: the caller's `traceparent`

`TRACEPARENT` in the environment of the process that asks for the run.
`crates/ci/src/exec.rs` reads it once with
`forge_core::trace_context::from_env` and hands it to `bound::run_step` as
`RunStepArgs.traceparent`, which puts it on the wire as
`RunStepRequest.traceparent` (`#[serde(default)]`, left out of the frame when
absent — an older client simply sends no such field, and an older flowd
ignores one it gets).

It is a *parameter* rather than an environment read inside `run_step` because
of `clippy.toml`'s `tests-never-mutate-process-env`: a test that had to set
`TRACEPARENT` to exercise the wire field would be mutating the environment of
a process whose threads are already running, which this workspace refuses by
lint. Only the outermost caller touches the environment.

flowd's `docker_api` lane is where it is acted on
(`crates/flowd/src/docker_api/wiring.rs`: `trace_context_args` decides, and
`job_args` — the one function that builds every argv addition the lane makes
once the job's proxy exists — puts the result beside `DOCKER_HOST`, `TMPDIR`
and `FORGE_DOCKER_API_CHILD`):

| The run was given | The job's argv gets | flowd says |
| --- | --- | --- |
| a valid `traceparent` | `-e TRACEPARENT=<value>`, byte-for-byte | nothing |
| nothing, or an empty value | nothing | nothing |
| a value that is not a `traceparent` | nothing | a warning naming the value and why |

A bad trace header is a lost trace, never a lost CI result: the value is
dropped and the job runs. The warning exists because a silently dropped
header is indistinguishable from one that was never sent.

What "valid" means is `forge_core::trace_context::parse`, which checks a
`traceparent` exactly as far as a *carrier* must: lowercase hex of the
spec's widths (2/32/16/2), no all-zero trace or parent id, `ff` refused as
the reserved version, exactly four fields for version `00`, and a version
above `00` passed through with its extra fields intact because the spec
requires a forwarder not to drop a future version it cannot read. The
accepted value is kept verbatim rather than re-serialized from its parts,
for that same reason.

## Out: the trace id in the run record

`StepResultFile.trace_id` (`crates/core/src/plan/results.rs`) holds the 32
hex digits of the trace id, and nothing else about the trace. A reader
holding one result file can therefore query the monorepo's trace store for
the run that produced it, with no ctl-side span of its own.

It is `Option<String>` with `#[serde(default, skip_serializing_if = ...)]`,
so a run with no trace context writes no `trace_id` key at all and every
result recorded before this field existed reads and re-writes
byte-identically — the same rule `receipt`, `profile`, `sandbox` and
`prefetch` already follow in that file.

`write_step_result`'s idempotency check does not look at it: a re-run that
reaches the same conclusion under the same key does not rewrite the file, so
the trace id in a result is the one from the run that first established that
conclusion. Adding it to that check would turn every traced re-run into a new
plan-store commit carrying no new fact.

Who records it:

- the worker's own run record (`crates/ci/src/worker.rs`, `ran_record`) and
  workctl's local run record (`crates/workflow/src/lib.rs`), both from the
  recording process's own `TRACEPARENT` — the same value that process handed
  flowd;
- nobody else. A ledger line adopted from a run this node did not watch
  (`crates/workflow/src/ledger_adopt.rs`) records no trace id, for the same
  reason it records no receipt: this node does not know.

## Tests that bind

- `crates/flowd/src/docker_api/wiring_tests.rs`,
  `the_jobs_argv_carries_a_valid_traceparent_and_nothing_else` — the three
  rows of the table above, including that an unusable value contributes no
  argument and a warning naming it. It asserts `job_args`, the block
  `DockerApiRun::start` pushes whole, rather than `trace_context_args` alone —
  `start` needs a docker daemon and is skipped in the `docker_api` lane, so an
  argument no pure function names is one no recorded run checks. The defeat
  run for this feature: stop extending `job_args` with the trace argument and
  this fails by name.
- `crates/core/src/plan/results.rs`,
  `a_trace_id_round_trips_and_a_record_written_without_one_still_reads` — the
  trace id survives write/read, an untraced record writes no key, and a file
  in the pre-this-change shape still reads.
- `crates/core/src/trace_context.rs` — what `parse` accepts and every way it
  refuses.
- `crates/core/src/bound_tests.rs`,
  `a_run_carries_the_callers_traceparent_to_flowd_and_an_old_frame_still_parses`
  — the value reaches flowd verbatim, an untraced run sends no field, and a
  frame recorded before the field existed still parses.
