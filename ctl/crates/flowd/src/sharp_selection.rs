//! Sharp's trace of a run's change, and what each step does with it.
//!
//! Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md).
//! Intent: a run of a candidate runs the checks the change reaches, and its record says which and why. Nothing is
//!         remembered from an earlier run.
//! Approach: a program boundary, because ctl links no Sharp crate (`scripts/product-deps.toml`). When a run of a
//!           registered workflow version names a trunk commit (`ExecutionSpec::selection_base_oid`) and the step
//!           runtime has `sharp_selection`, flowd runs `sharp ci-trace` once, in the step runtime, before the
//!           attempt's first step. The program reads the project's own clone, which every step already sees
//!           read-only, and writes the head's files into the job's own scratch. Its answer is kept in the attempt
//!           record as the JSON text it printed. A step whose flow file says `select: rust-tests` then runs with
//!           the selected tests in its environment, runs whole, or does not run and is recorded as `not_reached`.
//!           Every other step runs as before. When Sharp gives no trace, flowd writes one that runs everything and
//!           names why.
//! Status: prototype, off by default. Ran on the forge demo, no test. The receipt does not hold the trace: it
//!         still says only that the attempt passed whole. A step that did not run is `succeeded` in the attempt,
//!         and `not_reached` in its `step_runs` entry and in the trace.

use std::path::{Path, PathBuf};

use forge_flowd_protocol::SelectionState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Where the `sharp` program appears in the trace's own run.
pub const SHARP_IN_JOB: &str = "/opt/superfield/sharp";
/// Where the operator's toolchain appears in that run.
pub const TOOLCHAIN_IN_JOB: &str = "/opt/superfield/toolchain";
/// The schema `sharp ci-trace` prints.
pub const TRACE_SCHEMA: &str = "sharp.ci-trace.v1";
/// The runtime name of a step that a selection left out, in `StepRunFacts::runtime`.
pub const NOT_REACHED: &str = "not_reached";
/// The variable a selectable step reads: `all` or `selected`.
pub const ENV_SELECTION: &str = "SUPERFIELD_SELECTION";
/// The variable that holds one `cargo test` argument list a line, when the first one says `selected`.
pub const ENV_CARGO_TEST_ARGS: &str = "SUPERFIELD_CARGO_TEST_ARGS";

fn default_seconds() -> u64 {
    300
}

/// `step_runtime.sharp_selection` in flowd's config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharpSelection {
    /// The `sharp` program on this host. It is bound read-only into the trace's own run.
    pub program: PathBuf,
    /// A Rust toolchain folder on this host that holds `bin/cargo`, `bin/rust-analyzer` and the standard library's
    /// source. It is bound read-only into the trace's own run, with its `bin` first on `PATH`. Absent, the run uses
    /// what the project's image holds.
    #[serde(default)]
    pub toolchain: Option<PathBuf>,
    /// The most seconds Sharp may take before it gives up and everything runs.
    #[serde(default = "default_seconds")]
    pub seconds: u64,
}

/// What one step does in a run with a trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepDecision {
    /// Run the command as it is.
    Plain,
    /// Run the command with these settings in front.
    With(String),
    /// Do not run. The words are the trace's reason.
    NotReached(String),
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// An argument that needs no quoting in a shell, so the step can split a line at spaces.
fn plain_arg(arg: &str) -> bool {
    !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:./=-".contains(&b))
}

impl SharpSelection {
    /// The mounts of the trace's own run.
    pub(crate) fn mounts(&self) -> Vec<String> {
        let mut out = vec![
            "-v".to_string(),
            format!("{}:{SHARP_IN_JOB}:ro", self.program.display()),
        ];
        if let Some(toolchain) = &self.toolchain {
            out.push("-v".to_string());
            out.push(format!("{}:{TOOLCHAIN_IN_JOB}:ro", toolchain.display()));
        }
        out
    }

    /// The command of the trace's own run. `checks` are the attempt's steps in order, each with `rust-tests` or
    /// `command`.
    pub(crate) fn command(
        &self,
        clone: &Path,
        state: &SelectionState,
        head_oid: &str,
        checks: &[(String, String)],
    ) -> String {
        let mut command = String::new();
        if self.toolchain.is_some() {
            command.push_str(&format!("export PATH={TOOLCHAIN_IN_JOB}/bin:$PATH; "));
        }
        command.push_str(&format!(
            "{SHARP_IN_JOB} --repo {} ci-trace --base {} --head {} --time-limit-secs {}",
            quoted(&clone.display().to_string()),
            quoted(&state.base_oid),
            quoted(head_oid),
            self.seconds
        ));
        if !state.force_full.is_empty() {
            command.push_str(&format!(" --force-full {}", quoted(&state.force_full)));
        }
        for (id, kind) in checks {
            command.push_str(&format!(" --check {}", quoted(&format!("{id}={kind}"))));
        }
        command
    }
}

/// The trace in what the program printed: the last line that is a JSON object of the schema.
pub(crate) fn read_trace(stdout: &str) -> Option<Value> {
    stdout
        .lines()
        .rev()
        .filter(|line| line.trim_start().starts_with('{'))
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|v| v["schema"] == TRACE_SCHEMA)
}

/// A trace flowd writes itself when Sharp gave none: everything runs, and `cause` says why.
pub(crate) fn everything(
    state: &SelectionState,
    head_oid: &str,
    checks: &[(String, String)],
    cause: &str,
    detail: &str,
) -> Value {
    let reason = format!("{cause}: {detail}");
    json!({
        "schema": TRACE_SCHEMA,
        "written_by": "flowd",
        "base_oid": state.base_oid,
        "head_oid": head_oid,
        "mode": "everything",
        "everything_because": [{ "cause": cause, "detail": detail }],
        "checks": checks.iter().map(|(id, kind)| json!({
            "id": id, "kind": kind, "run": "everything", "reason": reason,
        })).collect::<Vec<_>>(),
    })
}

/// What the step `step_id` does, by the trace. Any doubt runs the step whole.
pub(crate) fn decision(trace: &Value, step_id: &str) -> StepDecision {
    let all = || StepDecision::With(format!("export {ENV_SELECTION}=all; "));
    let Some(check) = trace["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["id"] == step_id))
    else {
        return StepDecision::Plain;
    };
    if check["kind"] != "rust-tests" {
        return StepDecision::Plain;
    }
    match check["run"].as_str() {
        Some("not_reached") if trace["mode"] == "selected" => StepDecision::NotReached(
            check["reason"]
                .as_str()
                .unwrap_or("no test reaches what changed")
                .to_string(),
        ),
        Some("selected") if trace["mode"] == "selected" => {
            let mut lines = Vec::new();
            for call in trace["tests"]["cargo_test_args"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let args: Vec<&str> = call
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                // A name the shell would read as more than one word is not handed over. The step runs whole.
                if args.is_empty() || !args.iter().all(|a| plain_arg(a)) {
                    return all();
                }
                lines.push(args.join(" "));
            }
            if lines.is_empty() {
                return all();
            }
            StepDecision::With(format!(
                "export {ENV_SELECTION}=selected; export {ENV_CARGO_TEST_ARGS}={}; ",
                quoted(&lines.join("\n"))
            ))
        }
        _ => all(),
    }
}

impl crate::execution::AttemptEngine {
    /// Run Sharp's trace for one attempt, in the step runtime. Returns the trace as JSON text and the wall time of
    /// the run in milliseconds. It never fails the attempt: without a trace from Sharp, the answer is a trace that
    /// runs everything and names why.
    pub(crate) fn selection_trace(
        &self,
        project: &forge_flowd_protocol::RegisteredProject,
        record: &forge_flowd_protocol::AttemptRecord,
        label: &str,
        max_output_bytes: u64,
    ) -> (String, u64) {
        let Some(state) = record.selection.as_ref() else {
            return (String::new(), 0);
        };
        let head_oid = record.manifest.source_oid.clone();
        let selectable =
            self.selectable_steps(&project.project_id, &record.manifest.workflow_version);
        let checks: Vec<(String, String)> = record
            .steps
            .iter()
            .map(|step| {
                let kind = selectable
                    .get(&step.step_id)
                    .cloned()
                    .unwrap_or_else(|| "command".to_string());
                (step.step_id.clone(), kind)
            })
            .collect();
        let fallback = |cause: &str, detail: &str| {
            everything(state, &head_oid, &checks, cause, detail).to_string()
        };
        let Some(config) = self.sharp_selection.as_ref() else {
            return (
                fallback(
                    "selection_not_configured",
                    "this flowd has no step_runtime.sharp_selection, so it cannot run Sharp",
                ),
                0,
            );
        };
        // The trunk commit must be in flowd's own clone of the registered repository. It is fetched from there and
        // from nowhere the caller names.
        if let Err(e) = self.resolve_source(project, &state.base_oid) {
            return (
                fallback(
                    "base_not_in_repository",
                    &format!("the trunk commit {} cannot be read: {e}", state.base_oid),
                ),
                0,
            );
        }
        let clone = self.clone_path(&project.project_id);
        let clone = clone.canonicalize().unwrap_or(clone);
        let mut sandbox = self.step_sandbox(project, &record.manifest);
        sandbox.docker_args.extend(config.mounts());
        let command = config.command(&clone, state, &head_oid, &checks);
        let started = std::time::Instant::now();
        let run = self.step_runner.run(
            &command,
            Path::new(&record.workspace),
            &sandbox,
            &[],
            label,
            max_output_bytes,
        );
        let millis = started.elapsed().as_millis() as u64;
        // The account of Sharp's own run is not a step's account.
        let _ = self.step_runner.take_account(label);
        let trace = match run {
            Err(e) => fallback("sharp_did_not_run", &e),
            Ok(run) => match read_trace(&run.stdout) {
                Some(mut trace) => {
                    // The oids are flowd's own, whatever the program printed.
                    trace["base_oid"] = json!(state.base_oid);
                    trace["head_oid"] = json!(head_oid);
                    trace.to_string()
                }
                None => {
                    let tail: String = run
                        .stderr
                        .chars()
                        .rev()
                        .take(600)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    fallback(
                        "sharp_gave_no_trace",
                        &format!("exit {:?}: {}", run.exit_code, tail.trim()),
                    )
                }
            },
        };
        (trace, millis)
    }
}
