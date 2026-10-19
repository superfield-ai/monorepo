//! The `ArmExecutor` trait and the executors that ship with it.
//!
//! The runner knows only the trait. Real executors (the forgectl arm driven
//! through workctl, an external fixture arm) plug in without touching the
//! runner. This crate ships the fake executor for tests and two gated
//! skeletons. The skeletons never run a model and never touch the network: a
//! real run is an operator-run step.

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

// --- Gated skeletons ---

/// Why a gated executor refused to be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The explicit opt-in flag was not given.
    NoOptIn,
    /// The fixture path cannot be inspected.
    FixtureUnreadable { path: PathBuf, reason: String },
    /// The fixture path is, contains or sits inside the working repository.
    WorkingRepository {
        fixture: PathBuf,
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
            Refusal::FixtureUnreadable { path, reason } => {
                write!(
                    f,
                    "fixture path {} cannot be used: {reason}",
                    path.display()
                )
            }
            Refusal::WorkingRepository {
                fixture,
                repository,
            } => write!(
                f,
                "fixture path {} overlaps the working repository {}: refused",
                fixture.display(),
                repository.display()
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalFixtureConfig {
    /// The explicit opt-in. `false` always refuses.
    pub opt_in: bool,
    /// A scratch checkout set aside for the external arm.
    pub fixture_path: PathBuf,
    /// The repository the tool is being run from.
    pub working_repository: PathBuf,
}

/// The external fixture arm (GitHub style). Skeleton only: it can be built
/// only with the opt-in and a fixture path clear of the working repository,
/// and `execute` reports itself unavailable because a real run is an
/// operator-run step.
pub struct ExternalFixtureExecutor {
    fixture: PathBuf,
}

impl ExternalFixtureExecutor {
    pub fn new(config: &ExternalFixtureConfig) -> Result<Self, Refusal> {
        if !config.opt_in {
            return Err(Refusal::NoOptIn);
        }
        let fixture =
            canonical(&config.fixture_path).map_err(|reason| Refusal::FixtureUnreadable {
                path: config.fixture_path.clone(),
                reason,
            })?;
        // A repository path that cannot be resolved is compared as given.
        let repo = canonical(&config.working_repository)
            .unwrap_or_else(|_| config.working_repository.clone());
        if fixture.starts_with(&repo) || repo.starts_with(&fixture) {
            return Err(Refusal::WorkingRepository {
                fixture,
                repository: repo,
            });
        }
        Ok(ExternalFixtureExecutor { fixture })
    }

    pub fn fixture(&self) -> &Path {
        &self.fixture
    }
}

fn canonical(p: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(p).map_err(|e| e.to_string())
}

impl ArmExecutor for ExternalFixtureExecutor {
    fn execute(&self, _arm: &Arm, _task: &Task, _run: u32) -> Result<RunObservation, ExecError> {
        Err(ExecError::Unavailable(
            "the external fixture arm is an operator-run step; this build ships a skeleton only"
                .into(),
        ))
    }
}

/// The forgectl arm, driven through workctl. Skeleton only.
pub struct ForgectlArmSkeleton;

impl ArmExecutor for ForgectlArmSkeleton {
    fn execute(&self, _arm: &Arm, _task: &Task, _run: u32) -> Result<RunObservation, ExecError> {
        Err(ExecError::Unavailable(
            "the forgectl arm is an operator-run step; this build ships a skeleton only".into(),
        ))
    }
}

/// Routes each arm to the executor for its kind. The external executor exists
/// only if it was built, which needs the opt-in, so a router without one
/// refuses every external arm. The coding executor is the caller's (it runs
/// a harness, which this crate never does); without one every coding arm is
/// unavailable.
pub struct KindRouter {
    pub fake: FakeExecutor,
    pub external: Option<ExternalFixtureExecutor>,
    pub coding: Option<Box<dyn ArmExecutor>>,
}

impl ArmExecutor for KindRouter {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        match arm.kind {
            ArmKind::Fake => self.fake.execute(arm, task, run),
            ArmKind::Forgectl => ForgectlArmSkeleton.execute(arm, task, run),
            ArmKind::ExternalFixture => match &self.external {
                Some(e) => e.execute(arm, task, run),
                None => Err(ExecError::Unavailable(Refusal::NoOptIn.to_string())),
            },
            ArmKind::Coding => match &self.coding {
                Some(e) => e.execute(arm, task, run),
                None => Err(ExecError::Unavailable(
                    "a coding arm needs a coding executor (workctl eval run --coding-config)"
                        .into(),
                )),
            },
        }
    }
}
