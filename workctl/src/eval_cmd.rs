//! `workctl eval`: the command surface of the matched-corpus evaluation
//! tooling in `crates/eval` (`matched-corpus-evaluation`).
//!
//! - `plan` validates a manifest and prints what would run, and how much of it
//!   a results file already holds.
//! - `run` executes every unfinished (arm, task, run) through the executor
//!   for the arm's kind. Only the fake executor can finish a run in this
//!   build. The forgectl arm and the external fixture arm are gated
//!   skeletons, and the external arm also needs `--allow-external-fixture`
//!   and a `--fixture-path` clear of the working repository.
//! - `run --coding-config` drives the `coding` arms through a real harness
//!   (`eval_coding.rs`): native, plain handoff and contextctl, one command.
//! - `report` turns a results file into `report.md` plus a `raw.jsonl` copy.
//! - `qualify` judges a coding results file and a validation-matrix file
//!   against a coding preregistration and writes the release decision.
//! - `capture` turns what workctl already records (the execution store and the
//!   parking store) into one raw record line. Read-only: it never writes to
//!   either store.
//!
//! Nothing here uses the network or a model client, and no plan store is
//! opened, so `eval` works with any `--db`. Running a real evaluation is an
//! operator-run step outside this build.

use crate::eval_coding::{CodingArmConfig, CodingArmExecutor};
use crate::execution_store::{read_records, ExecutionRecord};
use crate::parking_store::ParkedRecord;
use clap::Subcommand;
use forge_core::exit::CommandOutcome;
use forge_eval::coding::CodingPreregistration;
use forge_eval::{
    report, run_all, ExternalFixtureConfig, ExternalFixtureExecutor, FakeExecutor, KindRouter,
    Manifest, Outcome, RawRecord, RunObservation, RunOptions,
};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum EvalCommands {
    /// Validate a corpus manifest and print the plan of runs
    Plan {
        #[arg(long)]
        manifest: PathBuf,
        /// A results file: also report how many runs it already holds
        #[arg(long)]
        results: Option<PathBuf>,
    },
    /// Run every unfinished task, arm and run index; resumable
    Run {
        #[arg(long)]
        manifest: PathBuf,
        /// The append-only JSONL results file
        #[arg(long)]
        results: PathBuf,
        /// Stop after this many runs, as a kill would
        #[arg(long)]
        stop_after: Option<usize>,
        /// Explicit opt-in for an external fixture (GitHub style) arm
        #[arg(long)]
        allow_external_fixture: bool,
        /// Scratch checkout for the external fixture arm; never the working repository
        #[arg(long)]
        fixture_path: Option<PathBuf>,
        /// The coding arm configuration (harness, check, preregistration)
        #[arg(long)]
        coding_config: Option<PathBuf>,
    },
    /// Judge coding results and the validation matrix; write qualification.md
    Qualify {
        /// The coding preregistration
        #[arg(long)]
        preregistration: PathBuf,
        #[arg(long)]
        results: PathBuf,
        /// JSONL of validation-matrix case results; absent means none ran
        #[arg(long)]
        matrix: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Write report.md and a raw.jsonl copy from a results file
    Report {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        results: PathBuf,
        /// Output directory
        #[arg(long)]
        out: PathBuf,
    },
    /// Print one raw record line from workctl's own stores (read-only)
    Capture {
        #[arg(long)]
        feature: String,
        #[arg(long)]
        arm: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        run: u32,
        #[arg(long, value_parser = ["merged", "failed", "parked"])]
        outcome: String,
        /// Tokens the vendor reported (its usage_tokens_field)
        #[arg(long)]
        tokens: Option<u64>,
        /// Micro-USD the vendor reported (its usage_cost_field)
        #[arg(long)]
        cost_micro_usd: Option<u64>,
        /// Epoch seconds the change merged
        #[arg(long)]
        merged_at: Option<u64>,
        #[arg(long)]
        correct: Option<bool>,
    },
}

fn eval_fail(msg: impl std::fmt::Display) -> CommandOutcome {
    eprintln!("Error: {msg}");
    CommandOutcome::failed()
}

fn eval_refuse(msg: impl std::fmt::Display) -> CommandOutcome {
    eprintln!("Refused: {msg}");
    CommandOutcome::refused()
}

fn load_manifest(path: &Path) -> Result<Manifest, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Manifest::load(&text)
}

/// The nearest ancestor of `start` holding a `.git`, else `start` itself.
fn working_repository(start: &Path) -> PathBuf {
    let start = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(&start)
        .to_path_buf()
}

pub(crate) fn execute_eval(db_path: &Path, command: &EvalCommands) -> CommandOutcome {
    match command {
        EvalCommands::Plan { manifest, results } => {
            let m = match load_manifest(manifest) {
                Ok(m) => m,
                Err(e) => return eval_refuse(e),
            };
            let plan = m.plan();
            println!("manifest: {} (schema {})", m.name, m.schema_version);
            println!(
                "arms: {}",
                m.arms
                    .iter()
                    .map(|a| a.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!(
                "tasks: {}",
                m.tasks
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!("runs per arm per task: {}", m.runs_per_arm);
            println!("total runs: {}", plan.len());
            if let Some(results) = results {
                match forge_eval::runner::read_results(results, false) {
                    Ok(recs) => println!(
                        "finished: {}  remaining: {}",
                        recs.len(),
                        plan.len().saturating_sub(recs.len())
                    ),
                    Err(e) => return eval_fail(e),
                }
            }
            CommandOutcome::ok()
        }
        EvalCommands::Run {
            manifest,
            results,
            stop_after,
            allow_external_fixture,
            fixture_path,
            coding_config,
        } => {
            let m = match load_manifest(manifest) {
                Ok(m) => m,
                Err(e) => return eval_refuse(e),
            };
            let wants_external = m
                .arms
                .iter()
                .any(|a| a.kind == forge_eval::ArmKind::ExternalFixture);
            let external = if wants_external {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let config = ExternalFixtureConfig {
                    opt_in: *allow_external_fixture,
                    fixture_path: fixture_path.clone().unwrap_or_default(),
                    working_repository: working_repository(&cwd),
                };
                match ExternalFixtureExecutor::new(&config) {
                    Ok(e) => Some(e),
                    Err(r) => return eval_refuse(r),
                }
            } else {
                None
            };
            let coding = match coding_config {
                None => None,
                Some(path) => match coding_executor(path, &m) {
                    Ok(e) => Some(Box::new(e) as Box<dyn forge_eval::ArmExecutor>),
                    Err(e) => return eval_refuse(e),
                },
            };
            let router = KindRouter {
                fake: FakeExecutor::new(),
                external,
                coding,
            };
            match run_all(
                &m,
                &router,
                results,
                &RunOptions {
                    stop_after: *stop_after,
                },
            ) {
                Ok(s) => {
                    println!(
                        "executed {} skipped {} interrupted {}",
                        s.executed, s.skipped, s.interrupted
                    );
                    CommandOutcome::ok()
                }
                Err(e) => eval_refuse(e),
            }
        }
        EvalCommands::Report {
            manifest,
            results,
            out,
        } => {
            let m = match load_manifest(manifest) {
                Ok(m) => m,
                Err(e) => return eval_refuse(e),
            };
            let recs = match forge_eval::runner::read_results(results, false) {
                Ok(r) => r,
                Err(e) => return eval_fail(e),
            };
            match report::write_report(&m, &recs, out) {
                Ok(()) => {
                    println!(
                        "wrote {} and {}",
                        out.join("report.md").display(),
                        out.join("raw.jsonl").display()
                    );
                    CommandOutcome::ok()
                }
                Err(e) => eval_fail(e),
            }
        }
        EvalCommands::Qualify {
            preregistration,
            results,
            matrix,
            out,
        } => match qualify(preregistration, results, matrix.as_deref(), out) {
            Ok(permitted) => {
                println!(
                    "wrote {} (readiness {})",
                    out.join("qualification.md").display(),
                    if permitted { "permitted" } else { "forbidden" }
                );
                CommandOutcome::ok()
            }
            Err(e) => eval_refuse(e),
        },
        EvalCommands::Capture {
            feature,
            arm,
            task,
            run,
            outcome,
            tokens,
            cost_micro_usd,
            merged_at,
            correct,
        } => {
            let outcome = match outcome.as_str() {
                "merged" => Outcome::Merged,
                "parked" => Outcome::Parked,
                _ => Outcome::Failed,
            };
            let exec =
                match read_sidecar::<ExecutionRecord>(db_path, ".execution-store.json", feature) {
                    Ok(r) => r,
                    Err(e) => return eval_fail(e),
                };
            let parked = match read_sidecar::<ParkedRecord>(db_path, ".parking-store.json", feature)
            {
                Ok(r) => r,
                Err(e) => return eval_fail(e),
            };
            let mut o = capture_observation(outcome, exec, parked);
            o.tokens = *tokens;
            o.cost_micro_usd = *cost_micro_usd;
            o.merged_at_secs = *merged_at;
            o.correct = *correct;
            println!("{}", RawRecord::new(arm, task, *run, o).to_line());
            CommandOutcome::ok()
        }
    }
}

fn load_preregistration(path: &Path) -> Result<CodingPreregistration, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    CodingPreregistration::parse(&text)
}

/// The coding executor for `run`. The manifest being run must be the one the
/// preregistration fixed, so no run can be judged against other terms.
pub(crate) fn coding_executor(
    config: &Path,
    manifest: &Manifest,
) -> Result<CodingArmExecutor, String> {
    let cfg = CodingArmConfig::load(config)?;
    let prereg = load_preregistration(&cfg.preregistration)?;
    let issues = prereg.validate();
    if !issues.is_empty() {
        return Err(format!("preregistration refused:\n{}", issues.join("\n")));
    }
    if &prereg.manifest != manifest {
        return Err("the manifest is not the one the coding preregistration fixed".into());
    }
    Ok(CodingArmExecutor::new(cfg, &prereg))
}

/// Write `qualification.md` and return whether readiness is permitted.
pub(crate) fn qualify(
    preregistration: &Path,
    results: &Path,
    matrix: Option<&Path>,
    out: &Path,
) -> Result<bool, String> {
    let prereg = load_preregistration(preregistration)?;
    let records = forge_eval::runner::read_results(results, false).map_err(|e| e.to_string())?;
    let matrix = match matrix {
        Some(p) => forge_eval::coding::read_matrix(
            &std::fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?,
        )?,
        None => Vec::new(),
    };
    let e = forge_eval::coding::evaluate(&prereg, &records, &matrix)?;
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    std::fs::write(
        out.join("qualification.md"),
        forge_eval::coding::render(&prereg, &e),
    )
    .map_err(|e| e.to_string())?;
    Ok(e.readiness == forge_eval::support::Readiness::Permitted)
}

/// What a sidecar store says about a feature. `None` for the outer layer means
/// the store file does not exist: nothing was recorded, so the value is
/// unknown. `Some(None)` means the store exists and holds no record.
type Sidecar<T> = Option<Option<T>>;

/// Read one sidecar store without writing to it. (`ExecutionStore::all` takes
/// the lock and rewrites the file, which an evaluation read must not do.)
fn read_sidecar<T: serde::de::DeserializeOwned>(
    db_path: &Path,
    suffix: &str,
    feature: &str,
) -> Result<Sidecar<T>, String> {
    let mut p = db_path.as_os_str().to_os_string();
    p.push(suffix);
    let p = PathBuf::from(p);
    if !p.exists() {
        return Ok(None);
    }
    let mut records = read_records::<T>(&p)?;
    Ok(Some(records.remove(feature)))
}

/// Map workctl's recorded state onto a raw observation. Only what the stores
/// actually hold is filled in; the rest stays unknown. In particular the
/// execution store keeps one record per feature, not an attempt history, so
/// `attempts` (and with it duplicate work and spin) stays unknown here.
fn capture_observation(
    outcome: Outcome,
    exec: Sidecar<ExecutionRecord>,
    parked: Sidecar<ParkedRecord>,
) -> RunObservation {
    let mut o = RunObservation::unmeasured(outcome);
    o.started_at_secs = exec.flatten().map(|e| e.started_at);
    o.parked_causes = parked.map(|p| {
        p.map(|r| vec![r.reason.as_str().to_string()])
            .unwrap_or_default()
    });
    o
}
