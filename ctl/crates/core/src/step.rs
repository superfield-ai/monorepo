//! Who may execute which kind of step, and what refusing one says.
//!
//! The engine that walks a flow is shared, but the two binaries are not
//! interchangeable: `workctl` knows about inference and `forgectl` deliberately
//! does not (`docs/architecture.md`, and AGENTS.md's "What forgectl does not
//! do"). A shared engine therefore has to be able to ask an executor "can you
//! run this kind?" and be told no — which is what [`StepExecutor::supports`]
//! is for, and why [`StepExecutor::execute`] checks it before doing anything
//! at all.
//!
//! The trait is declared here, in the one crate both binaries already depend
//! on, and implemented where the I/O is: `forge_ci::exec::RunExecutor` is the
//! only implementor outside this file's tests, and it spawns processes.
//! `workctl` does not implement it a second time for the prompt kind — it calls
//! that same executor for a run step and its vendor for a prompt one, in
//! `workctl/src/flow_engine.rs`. `forge-core` stays zero-I/O: nothing in this
//! file runs anything.

use crate::types::{FlowStep, StepKind, StepOutcome};
use std::path::Path;

/// A `StepRequest` that has never called [`StepRequest::with_flowd_socket`]:
/// a request that will only ever be refused (`supports` returns `false`), or
/// a confined `run:` step reaching `RunExecutor` with no socket configured —
/// which is itself a refusal, per `docs/technical/daemon.md` §4's "no
/// fallback to an in-process path." Never a real socket path, so a caller
/// that forgets to configure one fails loudly (`ENOENT`/refusal) rather than
/// silently reaching some other machine's flowd.
const UNCONFIGURED_FLOWD_SOCKET: &str = "/nonexistent/flowd-socket-not-configured/flowd.sock";

/// One step, and the context an executor needs to run it.
///
/// `image` is carried rather than used: `forgectl ci-exec` is specified as
/// `(sha, step, image) -> conclusion`, and the image is the handle the
/// confinement feature (`ci-runs-unconfined`) will wrap the spawn in. Today it
/// is recorded in the run log and nothing else reads it.
pub struct StepRequest<'a> {
    pub step: &'a FlowStep,
    /// Directory to run in — a worktree, normally. `None` means the caller's
    /// own working directory.
    pub dir: Option<&'a Path>,
    pub image: Option<&'a str>,
    /// Where flowd's unix socket lives, per `Config::flowd_socket`
    /// (`docs/technical/daemon.md` §4) — replaces the pre-`flowd-switch-run-executor`
    /// `capability_grants` field: grant resolution no longer happens
    /// in-process at all, so what this struct has to carry is not the
    /// operator's grants but where to ask. Defaults to a path that cannot
    /// exist (see [`UNCONFIGURED_FLOWD_SOCKET`]) — a step declaring no
    /// `capabilities:` and running unconfined never touches this field
    /// (`forge_ci::exec::RunExecutor` refuses it), and a step that
    /// does need a container is refused by the same "socket unreachable"
    /// path a real, unresponsive flowd would produce, rather than silently
    /// resolving nothing.
    pub flowd_socket: &'a Path,
    /// Where this node keeps persistent step caches (`crate::cache`); `None`
    /// is what every caller had before this field existed — a step declaring
    /// `cache:` is unaffected either way, it simply runs without one (see
    /// `crate::cache::prepare_mounts`'s "never fails" contract), the same
    /// graceful-miss rule a bad key already gets.
    pub cache_root: Option<&'a Path>,
    /// The unconfined permit. A run step with no container and no `image` is
    /// refused unless this is true. Off by default, and only workctl's hidden
    /// `--debug-no-sandbox` sets it.
    pub allow_unconfined: bool,
}

impl<'a> StepRequest<'a> {
    pub fn new(step: &'a FlowStep) -> Self {
        StepRequest {
            step,
            dir: None,
            image: None,
            flowd_socket: Path::new(UNCONFIGURED_FLOWD_SOCKET),
            cache_root: None,
            allow_unconfined: false,
        }
    }

    pub fn in_dir(mut self, dir: Option<&'a Path>) -> Self {
        self.dir = dir;
        self
    }

    pub fn with_image(mut self, image: Option<&'a str>) -> Self {
        self.image = image;
        self
    }

    pub fn with_flowd_socket(mut self, socket: &'a Path) -> Self {
        self.flowd_socket = socket;
        self
    }

    pub fn allow_unconfined(mut self, allow: bool) -> Self {
        self.allow_unconfined = allow;
        self
    }

    pub fn with_cache_root(mut self, cache_root: Option<&'a Path>) -> Self {
        self.cache_root = cache_root;
        self
    }
}

/// Something that can run some kinds of step.
pub trait StepExecutor {
    /// The name a refusal is spoken in — the binary, not the type, because the
    /// person reading it is holding a binary.
    fn executor_name(&self) -> &str;

    /// Whether this executor runs `kind` at all.
    fn supports(&self, kind: StepKind) -> bool;

    /// Run a step whose kind [`Self::supports`] has already answered yes for.
    /// Call [`Self::execute`] instead; this is the half implementors write.
    fn execute_supported(&self, request: &StepRequest<'_>) -> Result<StepOutcome, String>;

    /// Why this executor will not run `kind`. Overridable so an executor can
    /// say where the kind it refuses does live.
    fn refusal(&self, kind: StepKind) -> String {
        format!("{} does not execute {} steps", self.executor_name(), kind)
    }

    /// Run the step, or refuse it.
    ///
    /// The check comes first and nothing happens before it: a refusal must
    /// cost the caller no worktree, no slot and no log.
    fn execute(&self, request: &StepRequest<'_>) -> Result<StepOutcome, String> {
        let kind = request.step.kind();
        if !self.supports(kind) {
            return Err(self.refusal(kind));
        }
        self.execute_supported(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FlowExpect, StepConclusion};

    fn step(id: &str, prompt: &str, run: &[&str]) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: prompt.to_string(),
            expect: FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: run.iter().map(|c| c.to_string()).collect(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    /// An executor that runs nothing and records whether it was asked to.
    struct RunOnly {
        asked: std::cell::Cell<bool>,
    }

    impl StepExecutor for RunOnly {
        fn executor_name(&self) -> &str {
            "test-executor"
        }
        fn supports(&self, kind: StepKind) -> bool {
            kind == StepKind::Run
        }
        fn execute_supported(&self, _request: &StepRequest<'_>) -> Result<StepOutcome, String> {
            self.asked.set(true);
            Ok(StepOutcome::run(serde_json::json!({ "success": true })))
        }
    }

    #[test]
    fn a_step_with_commands_is_a_run_step_and_one_without_is_a_prompt_step() {
        assert_eq!(step("a", "", &["true"]).kind(), StepKind::Run);
        assert_eq!(step("a", "hello", &[]).kind(), StepKind::Prompt);
    }

    /// The whole point of the seam: the refusal happens before the executor is
    /// asked to do anything, and the supported kind still goes through.
    #[test]
    fn an_unsupported_kind_is_refused_before_the_executor_is_asked() {
        let exec = RunOnly {
            asked: std::cell::Cell::new(false),
        };

        let prompt = step("ask", "hello", &[]);
        let err = exec.execute(&StepRequest::new(&prompt)).unwrap_err();
        assert!(err.contains("prompt"), "{}", err);
        assert!(!exec.asked.get(), "a refused step must not reach the body");

        let run = step("test", "", &["true"]);
        let outcome = exec.execute(&StepRequest::new(&run)).unwrap();
        assert_eq!(outcome.conclusion, StepConclusion::Success);
        assert!(exec.asked.get());
    }

    #[test]
    fn a_run_outcome_that_did_not_succeed_concludes_failure() {
        let outcome = StepOutcome::run(serde_json::json!({ "success": false, "exit_code": 1 }));
        assert_eq!(outcome.conclusion, StepConclusion::Failure);
        assert!(outcome.conclusion.is_failure());
    }
}
