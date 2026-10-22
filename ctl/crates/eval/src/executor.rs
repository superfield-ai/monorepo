//! The `ArmExecutor` trait and the executors that ship with it.
//!
//! The runner knows only the trait. This crate ships the fake executor for
//! tests and the two real-workload arms: the forgectl arm driven through
//! workctl, and the external fixture arm — a real harness over a real
//! repository checkout outside the working repository.
//!
//! Neither real arm runs a model or touches the network, because nothing in
//! this crate does. Driving the harness and spending the model budget is the
//! operator-run step; it writes one [`crate::capture::Capture`] per finished
//! run, and the arm here reads that capture, checks it is the run it was
//! asked for, and hands the observation to the runner. `ctx-continuation-evaluation`
//! shipped these as skeletons that reported themselves unavailable, so no
//! real workload could be run at all; `ctx-continuation-evaluation-real-run`
//! made them read real runs.

use crate::capture::CaptureSet;
use crate::manifest::{Arm, ArmKind, Task};
use crate::record::{Attempt, Outcome, RunObservation};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecError {
    /// The run happened and failed. The runner records it as a failed run.
    RunFailed(String),
    /// The executor cannot run at all. The runner stops and records nothing.
    Unavailable(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::RunFailed(m) => write!(f, "run failed: {m}"),
            ExecError::Unavailable(m) => write!(f, "executor unavailable: {m}"),
        }
    }
}

/// Runs one task on one arm, once.
pub trait ArmExecutor {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError>;
}

// --- Fake executor ---

type RunKey = (String, String, u32);

/// Deterministic recorded runs for tests. Scripted observations win; any other
/// key gets a run derived from an FNV-1a hash of its key, so the same key
/// always yields the same observation. Spends nothing.
#[derive(Default)]
pub struct FakeExecutor {
    scripted: BTreeMap<RunKey, Result<RunObservation, ExecError>>,
    calls: AtomicUsize,
}

impl FakeExecutor {
    pub fn new() -> Self {
        FakeExecutor::default()
    }

    /// Script the result of one key.
    pub fn script(
        mut self,
        arm: &str,
        task: &str,
        run: u32,
        result: Result<RunObservation, ExecError>,
    ) -> Self {
        self.scripted.insert((arm.into(), task.into(), run), result);
        self
    }

    /// How many times `execute` has been called.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The generated observation for a key. Some measurements are left
    /// unknown on purpose so reports exercise the unknown path.
    pub fn generated(arm: &str, task: &str, run: u32) -> RunObservation {
        let h = fnv1a(&format!("{arm}/{task}/{run}"));
        let outcome = match h % 10 {
            0 => Outcome::Failed,
            1 => Outcome::Parked,
            _ => Outcome::Merged,
        };
        let n_attempts = 1 + (h >> 8) % 3;
        let attempts: Vec<Attempt> = (0..n_attempts)
            .map(|i| Attempt {
                work_fingerprint: Some(format!("fp{}", (h >> (16 + i)) % 2)),
                progressed: Some(!(h >> (20 + i)).is_multiple_of(3)),
                secs: Some(30 + (h >> (24 + i)) % 90),
            })
            .collect();
        let started = 1_000 + (h >> 4) % 100;
        let mut o = RunObservation::unmeasured(outcome);
        o.coordination_calls = Some(5 + (h >> 12) % 40);
        o.tokens = if h.is_multiple_of(7) {
            None
        } else {
            Some(10_000 + (h >> 6) % 90_000)
        };
        o.cost_micro_usd = o.tokens.map(|t| t * 3);
        o.attempts = Some(attempts);
        o.started_at_secs = Some(started);
        o.merged_at_secs = if outcome == Outcome::Merged {
            Some(started + 120 + (h >> 10) % 600)
        } else {
            None
        };
        o.parked_causes = Some(if outcome == Outcome::Parked {
            vec![["busy", "spin", "vendor-exhausted"][(h >> 14) as usize % 3].to_string()]
        } else {
            Vec::new()
        });
        o.correct = if outcome == Outcome::Merged && !h.is_multiple_of(5) {
            Some(!h.is_multiple_of(3))
        } else {
            None
        };
        o
    }
}

impl ArmExecutor for FakeExecutor {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.scripted.get(&(arm.id.clone(), task.id.clone(), run)) {
            Some(r) => r.clone(),
            None => Ok(FakeExecutor::generated(&arm.id, &task.id, run)),
        }
    }
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

// --- The real-workload arms ---

/// Why a real-workload arm refused to be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The explicit opt-in flag was not given.
    NoOptIn,
    /// The capture directory cannot be used.
    CapturesUnreadable { path: PathBuf, reason: String },
    /// A capture records a run inside the working repository.
    WorkingRepository {
        captured: PathBuf,
        repository: PathBuf,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NoOptIn => write!(
                f,
                "the external fixture arm needs the explicit opt-in flag (--allow-external-fixture)"
            ),
            Refusal::CapturesUnreadable { path, reason } => {
                write!(
                    f,
                    "capture directory {} cannot be used: {reason}",
                    path.display()
                )
            }
            Refusal::WorkingRepository {
                captured,
                repository,
            } => write!(
                f,
                "the captured repository {} overlaps the working repository {}: refused",
                captured.display(),
                repository.display()
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalFixtureConfig {
    /// The explicit opt-in. `false` always refuses.
    pub opt_in: bool,
    /// The directory the operator-run harness step wrote its captures to.
    pub capture_root: PathBuf,
    /// The repository the tool is being run from. No captured run may have
    /// worked inside it.
    pub working_repository: PathBuf,
}

/// The external fixture arm (GitHub style): a real harness over a real
/// repository checkout that is not the working repository.
///
/// It is built only with the opt-in and a readable capture directory, and
/// every run it reads must name a repository clear of the working one. That
/// check used to sit on the scratch path a caller passed in, which said
/// nothing about where the run actually went; it is now on the repository the
/// capture records, which is the thing that could have been the working
/// repository.
pub struct ExternalFixtureExecutor {
    captures: CaptureSet,
    working_repository: PathBuf,
}

impl ExternalFixtureExecutor {
    pub fn new(config: &ExternalFixtureConfig) -> Result<Self, Refusal> {
        if !config.opt_in {
            return Err(Refusal::NoOptIn);
        }
        let captures = CaptureSet::open(&config.capture_root).map_err(|reason| {
            Refusal::CapturesUnreadable {
                path: config.capture_root.clone(),
                reason,
            }
        })?;
        // A repository path that cannot be resolved is compared as given.
        let working_repository = canonical(&config.working_repository)
            .unwrap_or_else(|_| config.working_repository.clone());
        Ok(ExternalFixtureExecutor {
            captures,
            working_repository,
        })
    }

    pub fn captures(&self) -> &CaptureSet {
        &self.captures
    }
}

fn canonical(p: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(p).map_err(|e| e.to_string())
}

impl ArmExecutor for ExternalFixtureExecutor {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        let capture = self.captures.read(arm, task, run)?;
        let captured = PathBuf::from(&capture.repository);
        let resolved = canonical(&captured).unwrap_or_else(|_| captured.clone());
        if resolved.starts_with(&self.working_repository)
            || self.working_repository.starts_with(&resolved)
        {
            return Err(ExecError::Unavailable(
                Refusal::WorkingRepository {
                    captured: resolved,
                    repository: self.working_repository.clone(),
                }
                .to_string(),
            ));
        }
        Ok(capture.observation)
    }
}

/// The forgectl arm, driven through workctl. Its runs are captured where
/// workctl records them (`workctl eval capture` turns the execution and
/// parking stores into one record) and read back here.
pub struct ForgectlArmExecutor {
    captures: CaptureSet,
}

impl ForgectlArmExecutor {
    pub fn open(capture_root: &Path) -> Result<Self, Refusal> {
        let captures =
            CaptureSet::open(capture_root).map_err(|reason| Refusal::CapturesUnreadable {
                path: capture_root.to_path_buf(),
                reason,
            })?;
        Ok(ForgectlArmExecutor { captures })
    }

    pub fn captures(&self) -> &CaptureSet {
        &self.captures
    }
}

impl ArmExecutor for ForgectlArmExecutor {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        Ok(self.captures.read(arm, task, run)?.observation)
    }
}

/// Routes each arm to the executor for its kind. A real executor exists only
/// if it was built, which needs a capture directory (and, for the external
/// arm, the opt-in), so a router without one refuses that kind by name rather
/// than reporting a run nobody recorded.
pub struct KindRouter {
    pub fake: FakeExecutor,
    pub external: Option<ExternalFixtureExecutor>,
    pub forgectl: Option<ForgectlArmExecutor>,
}

impl ArmExecutor for KindRouter {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        match arm.kind {
            ArmKind::Fake => self.fake.execute(arm, task, run),
            ArmKind::Forgectl => match &self.forgectl {
                Some(e) => e.execute(arm, task, run),
                None => Err(ExecError::Unavailable(
                    "the forgectl arm needs the capture directory of its runs (--capture-root)"
                        .into(),
                )),
            },
            ArmKind::ExternalFixture => match &self.external {
                Some(e) => e.execute(arm, task, run),
                None => Err(ExecError::Unavailable(Refusal::NoOptIn.to_string())),
            },
        }
    }
}
