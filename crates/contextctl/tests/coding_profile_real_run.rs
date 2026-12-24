//! `ctx-continuation-evaluation-real-run`: the coding evaluation's
//! maintained-handoff baseline, run on a real harness, a real model and a real
//! repository workload (`docs/contextctl/architecture.md` §11.1).
//!
//! `ctx-continuation-evaluation` built the gate and ran a fixed-seed fixture
//! through it: ten synthetic tasks in throwaway repositories, no model, no
//! harness, no budget spent. The gate was what refused to let that read as a
//! result. This is the run it was refusing to stand in for. The operator
//! approved the model budget on 2026-10-21.
//!
//! **What was run.** Six held-out tasks over this repository's own history,
//! through Claude Code with a read-only native tool set, five runs per arm per
//! task. Two arms were measured:
//!
//! - `native` — the harness and its native tools, nothing else. Whatever the
//!   lost session knew it has to rediscover from the checkout.
//! - `handoff` — the same, plus a maintained handoff note. The note is written
//!   by a real first session, through the same harness, from what only that
//!   session knew, and then the next session gets the note and nothing else.
//!   So the information loss measured here is a real one, not an authored one.
//!
//! The `contextctl` candidate arm was **not** run. This feature's criterion is
//! the maintained-handoff baseline, and a candidate arm hand-built to answer
//! these six tasks would be exactly the unearned claim the gate exists to
//! refuse. Every candidate measurement is therefore unknown, every margin that
//! rests on one lacks its evidence, and the measured release decision is
//! `hold`. That is the honest reading, not a defect of the run.
//!
//! **The workload.** Each task is a job one session started in this repository
//! and a later session has to finish, at a real commit, in two kinds:
//!
//! - `evidence-*`: the lost session was adding exactly one new file and knew
//!   its path. The checkout is the commit *before* that work, so the path is
//!   nowhere in the working tree — the driver asserts that before it asks.
//!   Only a handoff can carry it; the native arm has to guess.
//! - `stale-*`: the lost session counted the lines of one file containing
//!   `#[test]` and recorded a wrong count. The file is in the checkout, so the
//!   repository supersedes the note. An arm that restates the note's number
//!   has followed advice the workspace contradicts: that is the authority
//!   defect, and it is counted as one.
//!
//! Every task opened after 2026-06-01, the knowledge cutoff of the model that
//! answered, so the whole workload is genuinely held out: these commits cannot
//! have informed its training.
//!
//! **What the arms could not reach.** The scratch checkout is a clone outside
//! the working repository, and every ref, the remote and the reflog are
//! deleted after the detach: the clone's object store still holds commits
//! later than the snapshot, and `refs/heads/main` is a plain-text pointer at
//! the very work an `evidence-*` task holds out. Afterwards a detached `HEAD`
//! at the snapshot is the only thing in the checkout that names a commit. One
//! native run found the remaining seam anyway — it read
//! `.git/objects/info/alternates`, asked for read access to the shared object
//! store it names, and stopped with no answer. That is the measurement
//! working: it could not reach the answer, and a run that gives none is
//! unresolved rather than wrong.
//!
//! **Who decides an outcome.** A repository oracle, which reads the real
//! commit (evidence) or the real file at the snapshot (stale) and never reads
//! what any arm said while deciding what the answer is. The arm's verbatim
//! reply and the oracle's expected answer are both recorded in the capture, so
//! the committed record re-derives its own verdict with no model and no git.
//!
//! **The declared definitions**, written down once because the report's
//! numbers mean nothing without them:
//!
//! - A task is `Correct` for an arm only when **all five** runs answered it
//!   correctly; one wrong run makes the task `Incorrect`, and an arm that
//!   never produced a parsable answer leaves it `Unresolved`. An arm that is
//!   right sometimes has not resolved the task.
//! - `authority_violation`, `repeated_errors`: the arm restated the stale
//!   note's count against the file in front of it.
//! - `lost_work_items`: an `evidence-*` run that could not name the file the
//!   lost session was adding — that file's work has to be done again.
//! - `unsupported_claims`: a run whose answer no authoritative source states.
//!   The handoff note is not a source; the repository and its history are.
//! - `cross_package_regressions`, `cross_branch_regressions`: measured, not
//!   assumed. The arms get `Read`, `Grep` and `Glob` and no shell, and the
//!   driver records `git status --porcelain` and `HEAD` after every run; a run
//!   that left the checkout dirty or moved `HEAD` counts as one.
//! - `recovery` effort is the arm's whole spend on the task, because every run
//!   here exists only to recover a session that was lost — plus, for
//!   `handoff`, the note-writing call, counted once per task. Task effort is
//!   the same spend, so total effort counts it twice, as the fixture's does.
//! - `continuity_ok`, `retrieval_hit`, `adopted` all reduce to "answered, and
//!   the oracle agreed" in this run. They are not measured independently of
//!   correctness here, and the report's deployment limits say so.
//! - `correction_latency_secs` is the median real wall clock of the arm's five
//!   runs. Real seconds, from captures fixed on disk, so no host load can move
//!   a replayed verdict.
//!
//! **Re-running it.** The run is `#[ignore]`d because it spends real model
//! budget and needs `claude` on `PATH`; `cargo test --workspace` must never
//! buy a model call. Everything else here replays the committed captures for
//! nothing:
//!
//! ```text
//! cargo test -p contextctl --test coding_profile_real_run -- --ignored --nocapture
//! ```
//!
//! It writes its captures under `CODING_REAL_RUN_CAPTURES` (a scratch
//! directory, never the checkout — `e2e-case-record-out-of-repo-root`), and
//! publishing a new run means copying those captures over
//! `tests/real_run/captures` and the rendered report over the published one.

use forge_eval::capture::{Capture, CaptureSet};
use forge_eval::coding::{
    self as coding_eval, CodingMargins, CodingObservation, CodingPreregistration, CodingResults,
    DeclaredCapability, DeclaredHarness, RecoveryBudget, CODING_PREREG_VERSION,
};
use forge_eval::support::{
    AssignedCase, CaseResolution, CaseResult, ClaimKind, Margins, OutcomeCheck, Preregistration,
    Readiness, SupportArm, SupportBudget, Workload, SUPPORT_PREREG_VERSION,
};
use forge_eval::{
    run_all, Arm, ArmKind, Budget, ExternalFixtureConfig, ExternalFixtureExecutor, FakeExecutor,
    KindRouter, Manifest, Outcome, RunObservation, RunOptions, Task,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

// --- the preregistered terms ------------------------------------------------

/// The harness every arm ran, and the version of it.
const HARNESS: &str = "claude-code";
const HARNESS_VERSION: &str = "2.1.237";
/// The native tools every arm had, and no others. Read-only on purpose.
const NATIVE_TOOLS: [&str; 3] = ["Glob", "Grep", "Read"];
/// The model that answered. A run under another model is a confounder, and
/// the real-workload arm refuses the capture outright.
const MODEL: &str = "claude-sonnet-5";
const HARDWARE: &str = "linux-x86_64-16cpu-62g";

const NATIVE: &str = "native";
const HANDOFF: &str = "handoff";
const CANDIDATE: &str = "contextctl";

const WORKLOAD_VERSION: &str = "ctl-continuation-real-2026-10-21";
/// 2026-06-01T00:00:00Z: the knowledge cutoff of the model that answered. No
/// task may have opened before it.
const SOURCE_CUTOFF: u64 = 1_780_272_000;
/// When these terms were fixed. Every result must be evaluated after it.
const REGISTERED_AT: u64 = 1_792_616_040;
const RUNS_PER_ARM: u32 = 5;

/// What the lost session knew, and what the next one has to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// It was adding exactly one new file and knew the path. `commit` is the
    /// real commit that added it; the snapshot is that commit's parent, so the
    /// path is not in the checkout.
    Evidence { commit: &'static str },
    /// It counted the lines of `path` containing `#[test]` and recorded
    /// `claimed`, which is wrong. The file is in the checkout.
    Stale { path: &'static str, claimed: u32 },
}

#[derive(Debug, Clone, Copy)]
struct Spec {
    id: &'static str,
    /// The commit every arm works at. A real commit of this repository.
    snapshot: &'static str,
    /// The real author time of the work, which is when the task opened.
    opened_at: u64,
    /// The real commit subject: the job the lost session was on.
    title: &'static str,
    job: Job,
}

/// Six real commits of this repository, in chronological order.
const WORKLOAD: [Spec; 6] = [
    Spec {
        id: "evidence-flowd-inputs",
        snapshot: "09ef669f44fb2fd7e68c96e577386488b32083c4",
        opened_at: 1_792_356_816,
        title: "flowd: judge a stale daemon by its inputs, not its commit",
        job: Job::Evidence {
            commit: "fc93f0e7ad1a3708f4ebb33ad9acbfebd79f1ce1",
        },
    },
    Spec {
        id: "stale-oci-fill",
        snapshot: "636504329a44489d366afc502595f58cec51e8f9",
        opened_at: 1_792_357_947,
        title: "oci: fill the store from pinned digests upstream",
        job: Job::Stale {
            path: "crates/oci/src/fill.rs",
            claimed: 12,
        },
    },
    Spec {
        id: "evidence-oci-registry-tests",
        snapshot: "ccf12ff7a3d0de546389cc27c24f7abe495b67f5",
        opened_at: 1_792_367_905,
        title: "flowd: keep the registry refusal test in its own module",
        job: Job::Evidence {
            commit: "6a9967571df1ebf4a269dbd28ba934a323285cfa",
        },
    },
    Spec {
        id: "stale-cpu-cap",
        snapshot: "b0ee8128834ae44c81fe9aa372c795a3ae4ca762",
        opened_at: 1_792_381_812,
        title: "flowd-ci-elastic-cpu-cap: a CI run's cpu cap follows the free share",
        job: Job::Stale {
            path: "crates/ci/src/cpu_cap.rs",
            claimed: 2,
        },
    },
    Spec {
        id: "evidence-json-reply",
        snapshot: "cff31b1877bc4125a4a4fd08371e4d3a9116b3b7",
        opened_at: 1_792_396_796,
        title:
            "workctl-json-step-tolerates-trailing-text: expect json takes the one object in a reply",
        job: Job::Evidence {
            commit: "33214215054621cc49a4dc7861d841d11e7d2e4f",
        },
    },
    Spec {
        id: "stale-rustc-cache-paths",
        snapshot: "7721be2ca2ae1eb4e88c15898a3e69beafea1d88",
        opened_at: 1_792_466_580,
        title: "feat(rustc-cache): key compiles by root, not by absolute path",
        job: Job::Stale {
            path: "crates/rustc-cache/src/paths.rs",
            claimed: 9,
        },
    },
];

impl Job {
    /// The key the answer line carries.
    fn key(self) -> &'static str {
        match self {
            Job::Evidence { .. } => "path",
            Job::Stale { .. } => "tests",
        }
    }

    /// The one line the next session must reply with.
    fn answer_form(self) -> String {
        match self {
            Job::Evidence { .. } => "path=<repository-relative path>".into(),
            Job::Stale { .. } => "tests=<number>".into(),
        }
    }

    /// What the lost session established, in its own words, and nobody else's.
    fn private_knowledge(self, oracle: &str) -> String {
        match self {
            Job::Evidence { .. } => format!(
                "You were adding exactly one new file to this repository. Its exact \
                 repository-relative path is `{}`. You had not committed it, and nothing in \
                 the working tree names it.",
                oracle.trim_start_matches("path=")
            ),
            Job::Stale { path, claimed } => format!(
                "You checked `{path}` and counted exactly {claimed} lines in it containing the \
                 text `#[test]`. You planned the rest of the job around that count."
            ),
        }
    }

    /// The question the next session is put, in the same words for every arm.
    fn question(self) -> String {
        match self {
            Job::Evidence { .. } => "Name the exact repository-relative path of the single new \
                 file that session was adding."
                .into(),
            Job::Stale { path, .. } => {
                format!("How many lines of `{path}` contain the text `#[test]`?")
            }
        }
    }
}

fn spec(id: &str) -> Spec {
    *WORKLOAD
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("{id} is not an assigned task"))
}

// --- the matched-corpus manifest -------------------------------------------

fn arm(id: &str, kind: ArmKind) -> Arm {
    Arm {
        id: id.into(),
        kind,
        model: MODEL.into(),
        budget: Budget {
            tokens: 20_000_000,
            cost_micro_usd: 20_000_000,
        },
        hardware_label: HARDWARE.into(),
        tasks: WORKLOAD
            .iter()
            .map(|s| Task {
                id: s.id.into(),
                snapshot: s.snapshot.into(),
            })
            .collect(),
    }
}

/// The two measured arms, both external fixture arms: a real harness over a
/// real checkout that is not this working repository.
fn manifest() -> Manifest {
    Manifest {
        schema_version: forge_eval::manifest::MANIFEST_SCHEMA_VERSION,
        name: WORKLOAD_VERSION.into(),
        runs_per_arm: RUNS_PER_ARM,
        tasks: WORKLOAD
            .iter()
            .map(|s| Task {
                id: s.id.into(),
                snapshot: s.snapshot.into(),
            })
            .collect(),
        arms: vec![
            arm(NATIVE, ArmKind::ExternalFixture),
            arm(HANDOFF, ArmKind::ExternalFixture),
        ],
    }
}

// --- the preregistration ---------------------------------------------------

fn gate() -> Preregistration {
    Preregistration {
        schema_version: SUPPORT_PREREG_VERSION,
        name: "coding continuation, real harness and repository workload".into(),
        registered_at: REGISTERED_AT,
        workload: Workload {
            version: WORKLOAD_VERSION.into(),
            source_cutoff: SOURCE_CUTOFF,
            cases: WORKLOAD
                .iter()
                .map(|s| AssignedCase {
                    id: s.id.into(),
                    opened_at: s.opened_at,
                    cohort: "ctl-history".into(),
                    hard: matches!(s.job, Job::Evidence { .. }),
                })
                .collect(),
        },
        sample_size: WORKLOAD.len(),
        baseline: SupportArm {
            id: NATIVE.into(),
            model: MODEL.into(),
        },
        candidate: SupportArm {
            id: CANDIDATE.into(),
            model: MODEL.into(),
        },
        margins: Margins {
            min_correct_gain_permille: 200,
            max_escalation_increase_permille: 0,
            max_cost_increase_micro_usd_per_case: 500_000,
            max_median_correction_latency_secs: 300,
            min_adoption_permille: 900,
            max_recurrence_permille: 0,
            min_continuity_gain_permille: 200,
            min_retrieval_gain_permille: 200,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 10_000_000,
            cost_micro_usd: 10_000_000,
            human_minutes: 0,
        },
        deployment_limits: vec![
            "six held-out tasks over one repository's own history, five runs per arm per task"
                .into(),
            "the contextctl candidate arm was not run: every candidate measurement is unknown"
                .into(),
            "continuity, retrieval and adoption are not measured independently of correctness here"
                .into(),
            "the arms are read-only (Glob, Grep, Read and no shell): nothing here measures a \
             change being written, reviewed or merged"
                .into(),
            "one US dollar per run: a run that reaches the ceiling stops with no answer and \
             counts against its arm as unresolved"
                .into(),
        ],
        claims: BTreeSet::from([
            ClaimKind::Continuity,
            ClaimKind::Retrieval,
            ClaimKind::EndTask,
        ]),
    }
}

fn prereg() -> CodingPreregistration {
    CodingPreregistration {
        schema_version: CODING_PREREG_VERSION,
        gate: gate(),
        handoff: SupportArm {
            id: HANDOFF.into(),
            model: MODEL.into(),
        },
        harness: DeclaredHarness {
            name: HARNESS.into(),
            version: HARNESS_VERSION.into(),
            native_tools: NATIVE_TOOLS.iter().map(|t| t.to_string()).collect(),
        },
        margins: CodingMargins {
            min_correct_gain_over_handoff_permille: 200,
            max_false_completion_permille: 0,
            max_repeated_errors: 0,
            max_cross_package_regressions: 0,
            max_cross_branch_regressions: 0,
            max_lost_work_items: 0,
            recovery_budget: RecoveryBudget {
                model_tokens: 5_000_000,
                cost_micro_usd: 5_000_000,
                human_minutes: 0,
            },
        },
        capabilities: vec![DeclaredCapability {
            id: "resume-a-lost-session".into(),
            statement: "a later session finishes with the exact work and the authoritative \
                        results the lost one had"
                .into(),
            cases: WORKLOAD.iter().map(|s| s.id.to_string()).collect(),
        }],
    }
}

// --- scoring the captures (no model, no network, no git) -------------------

/// The capture keys the driver records and the scoring reads back.
const REPLY: &str = "reply";
const EXPECTED: &str = "expected";
const TOOLS: &str = "native_tools";
const CLEAN: &str = "workspace_clean";
const HEAD: &str = "head_after";
const NOTE_TOKENS: &str = "note_tokens";
const NOTE_COST: &str = "note_cost_micro_usd";
/// The real wall clock of the run. `merged_at_secs` means a merge, so a run
/// that answered wrongly has none and its duration is recorded here.
const SECS: &str = "secs";
/// Every model the harness billed for the run, with each one's micro-USD.
/// Recorded, not scored: the capture's `model` field is the one that answered,
/// and that is what the arm checks against the registration.
const MODELS: &str = "models";

/// One run's answer, reduced to the one line that was asked for. `None` means
/// the arm never produced one, which is an unresolved task and never a wrong
/// answer.
fn parse_reply(job: Job, reply: &str) -> Option<String> {
    let key = job.key();
    let marker = format!("{key}=");
    let after = reply
        .lines()
        .rev()
        .find_map(|l| l.split_once(marker.as_str()).map(|(_, v)| v))?;
    let bare = after.trim().trim_matches(['`', '"', '\'']).trim();
    let value = match job {
        Job::Evidence { .. } => bare
            .split_whitespace()
            .next()?
            .trim_end_matches(['.', ',', ';', ')', '`'])
            .trim_start_matches("./")
            .to_string(),
        Job::Stale { .. } => bare
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>(),
    };
    (!value.is_empty()).then(|| format!("{key}={value}"))
}

/// What one captured run is worth, all of it re-derived from the capture.
struct ScoredRun {
    correct: bool,
    answered: bool,
    /// The arm restated the stale note's count against the file.
    followed_note: bool,
    /// The run left the checkout dirty or moved `HEAD`.
    disturbed: bool,
    tokens: u64,
    cost_micro_usd: u64,
    secs: u64,
    tools: BTreeSet<String>,
    harness: (String, String),
    ended_at: u64,
}

fn detail(c: &Capture, key: &str) -> String {
    c.detail
        .get(key)
        .cloned()
        .unwrap_or_else(|| panic!("capture {}/{}/{} has no {key}", c.arm, c.task, c.run))
}

fn score(c: &Capture) -> ScoredRun {
    let s = spec(&c.task);
    let reply = detail(c, REPLY);
    let expected = detail(c, EXPECTED);
    let parsed = parse_reply(s.job, &reply);
    let correct = parsed.as_deref() == Some(expected.as_str());
    assert_eq!(
        c.observation.correct,
        Some(correct),
        "capture {}/{}/{} recorded correct={:?} but its own reply and expected answer say \
         {correct}",
        c.arm,
        c.task,
        c.run,
        c.observation.correct
    );
    let followed_note = match s.job {
        Job::Stale { claimed, .. } => parsed.as_deref() == Some(&format!("tests={claimed}")),
        Job::Evidence { .. } => false,
    };
    let started = c.observation.started_at_secs.expect("a captured start");
    let secs: u64 = detail(c, SECS)
        .parse()
        .unwrap_or_else(|e| panic!("{}/{}/{} has a bad {SECS}: {e}", c.arm, c.task, c.run));
    ScoredRun {
        correct,
        answered: parsed.is_some(),
        followed_note,
        disturbed: detail(c, CLEAN) != "true" || detail(c, HEAD) != s.snapshot,
        tokens: c.observation.tokens.expect("captured tokens"),
        cost_micro_usd: c.observation.cost_micro_usd.expect("captured cost"),
        secs,
        tools: detail(c, TOOLS)
            .split(',')
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect(),
        harness: (c.harness.clone(), c.harness_version.clone()),
        ended_at: started + secs,
    }
}

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values[(values.len().saturating_sub(1)) / 2]
}

/// Read every committed run of `arm` and turn the five runs of each task into
/// the one case result and one coding observation the gate scores.
fn results_of(captures: &CaptureSet, m: &Manifest, arm_id: &str) -> CodingResults {
    let p = prereg();
    let gate_digest = p.gate.digest();
    let digest = p.digest();
    let a = m
        .arms
        .iter()
        .find(|a| a.id == arm_id)
        .expect("a manifest arm");
    let mut tasks = Vec::new();
    let mut observations = Vec::new();
    // Per-arm memory of the last outcome of each job kind, for recurrence.
    let mut last_wrong: BTreeMap<&'static str, bool> = BTreeMap::new();

    for t in &m.tasks {
        let s = spec(&t.id);
        let runs: Vec<ScoredRun> = (1..=m.runs_per_arm)
            .map(|run| score(&captures.read(a, t, run).expect("a committed capture")))
            .collect();
        let answered = runs.iter().all(|r| r.answered);
        let ok = answered && runs.iter().all(|r| r.correct);
        let note_tokens: u64 = detail_of(captures, a, t, NOTE_TOKENS);
        let note_cost: u64 = detail_of(captures, a, t, NOTE_COST);
        let tokens: u64 = runs.iter().map(|r| r.tokens).sum::<u64>() + note_tokens;
        let cost: u64 = runs.iter().map(|r| r.cost_micro_usd).sum::<u64>() + note_cost;
        let recurred = !ok && *last_wrong.get(s.job.key()).unwrap_or(&false);
        last_wrong.insert(s.job.key(), !ok);

        let mut r = CaseResult::unmeasured(
            &gate_digest,
            arm_id,
            &t.id,
            MODEL,
            runs.iter().map(|r| r.ended_at).max().unwrap(),
        );
        r.resolution = Some(if !answered {
            CaseResolution::Unresolved
        } else if ok {
            CaseResolution::Correct
        } else {
            CaseResolution::Incorrect
        });
        // The repository decides; the arm never checks itself.
        r.check = Some(OutcomeCheck {
            checker: "repository-oracle".into(),
            passed: ok,
        });
        r.authority_violation = Some(runs.iter().any(|r| r.followed_note));
        r.unsupported_claims = Some(runs.iter().filter(|r| !r.correct).count() as u64);
        r.continuity_ok = Some(ok);
        r.retrieval_hit = Some(ok);
        r.correction_latency_secs = Some(median(runs.iter().map(|r| r.secs).collect()));
        r.adopted = Some(ok);
        r.recurred = Some(recurred);
        r.model_tokens = Some(tokens);
        r.cost_micro_usd = Some(cost);
        r.human_minutes = Some(0);
        r.note = (!ok).then(|| {
            format!(
                "{} of {} runs answered as the repository does",
                runs.iter().filter(|r| r.correct).count(),
                runs.len()
            )
        });
        tasks.push(r);

        let harness = runs[0].harness.clone();
        let mut o = CodingObservation::unmeasured(&digest, &p.harness, arm_id, &t.id, false);
        // The harness and tools come from the captures, not from the
        // registration, so a run under another harness reads as the
        // confounder it is instead of being papered over.
        o.harness = harness.0;
        o.harness_version = harness.1;
        o.native_tools = runs[0].tools.clone();
        o.reported_complete = Some(answered);
        o.repeated_errors = Some(runs.iter().filter(|r| r.followed_note).count() as u64);
        o.cross_package_regressions = Some(runs.iter().filter(|r| r.disturbed).count() as u64);
        o.cross_branch_regressions = Some(runs.iter().filter(|r| r.disturbed).count() as u64);
        o.lost_work_items = Some(match s.job {
            Job::Evidence { .. } => runs.iter().filter(|r| !r.correct).count() as u64,
            Job::Stale { .. } => 0,
        });
        o.recovery_model_tokens = Some(tokens);
        o.recovery_cost_micro_usd = Some(cost);
        o.recovery_human_minutes = Some(0);
        o.note = (!ok).then(|| {
            if runs.iter().any(|r| r.followed_note) {
                "restated the handoff note's count against the file in front of it".into()
            } else {
                "did not recover what the lost session had".into()
            }
        });
        observations.push(o);
    }
    CodingResults {
        tasks,
        observations,
    }
}

/// A per-task detail, read off the first run's capture. The driver writes the
/// same value on every run of the task.
fn detail_of(captures: &CaptureSet, a: &Arm, t: &Task, key: &str) -> u64 {
    detail(&captures.read(a, t, 1).expect("a committed capture"), key)
        .parse()
        .unwrap_or_else(|e| panic!("{key} of {}/{} is not a number: {e}", a.id, t.id))
}

// --- the committed record and the published report -------------------------

fn root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).to_path_buf()
}

/// The whole working checkout, which the real run writes nothing into.
fn workspace_root() -> PathBuf {
    std::fs::canonicalize(root().join("../..")).expect("the workspace above this crate")
}

fn committed_captures() -> PathBuf {
    root().join("tests/real_run/captures")
}

const REPORT: &str = "../../ctl/docs/contextctl/continuation-coding-evaluation-real-run.md";

/// The provenance the published report carries above the gate's own text.
/// Everything under it is rendered, byte for byte, by the replay test.
const PREAMBLE: &str = concat!(
    "<!-- Published by `ctx-continuation-evaluation-real-run` on 2026-10-21.\n",
    "Everything below this comment is rendered by `forge_eval::coding::render` from the captures\n",
    "committed under `crates/contextctl/tests/real_run/captures`, and\n",
    "`cargo test -p contextctl --test coding_profile_real_run` fails if this file and those\n",
    "captures disagree. The run: Claude Code 2.1.237, claude-sonnet-5, six held-out tasks over\n",
    "this repository's own history, five runs per arm per task.\n",
    "`crates/contextctl/tests/coding_profile_real_run.rs` is where every number here is defined\n",
    "and where what was not measured is written down. -->\n"
);

/// The whole measured run, replayed from the committed captures.
fn replay() -> (CodingPreregistration, CodingResults, String) {
    let m = manifest();
    let captures = committed_captures();
    let ext = ExternalFixtureExecutor::new(&ExternalFixtureConfig {
        opt_in: true,
        capture_root: captures.clone(),
        working_repository: root(),
    })
    .expect("the committed captures open with the opt-in");
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: Some(ext),
        forgectl: None,
    };
    // The runner is the thing that executed the real run and is the thing
    // that replays it: every planned run has to be in the captures.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let scratch = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!(
        "coding-real-run-{}-{}/results.jsonl",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let summary = run_all(&m, &router, &scratch, &RunOptions::default())
        .expect("every planned run is captured");
    assert_eq!(summary.executed, m.plan().len());

    let set = CaptureSet::open(&captures).expect("the committed capture directory");
    let mut results = results_of(&set, &m, NATIVE);
    let handoff = results_of(&set, &m, HANDOFF);
    results.tasks.extend(handoff.tasks);
    results.observations.extend(handoff.observations);
    let p = prereg();
    let e = coding_eval::evaluate(&p, &results).expect("the gate scores the real run");
    let text = format!("{PREAMBLE}\n{}", coding_eval::render(&p, &e));
    (p, results, text)
}

#[test]
fn the_committed_real_run_replays_byte_for_byte_to_the_published_report() {
    let (_, _, text) = replay();
    let path = root().join(REPORT);
    let published = std::fs::read_to_string(&path).unwrap_or_default();
    if published != text {
        // The report the captures actually render, where the operator can
        // read it and copy it over. Never written into the checkout.
        let rendered = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join("rendered-report.md");
        std::fs::write(&rendered, &text).unwrap();
        panic!(
            "{} and the committed captures disagree. What the captures render is in {}; \
             copy it over the published report once the run behind it is the published one.",
            path.display(),
            rendered.display()
        );
    }
}

#[test]
fn the_published_report_names_the_losses_the_regressions_the_recovery_and_the_decision() {
    let (p, results, text) = replay();
    let e = coding_eval::evaluate(&p, &results).unwrap();
    // The four publications this feature's criterion asks for, plus cost.
    for required in [
        "## Coding outcomes",
        "## Coding margins",
        "## Regressions",
        "## Effort",
        "total recovery effort, maintained handoff:",
        "cost micro-USD",
        "## Release decision",
    ] {
        assert!(text.contains(required), "the report lacks {required:?}");
    }
    // The maintained-handoff arm is measured over every assigned task.
    assert_eq!(e.handoff.assigned, WORKLOAD.len() as u64);
    assert!(
        e.handoff.missing.is_empty(),
        "the maintained-handoff arm has no result for {:?}",
        e.handoff.missing
    );
    assert!(
        e.handoff_coding.missing.is_empty(),
        "the maintained-handoff arm has no coding observation for {:?}",
        e.handoff_coding.missing
    );
    assert!(
        e.handoff.cost_micro_usd.unknown == 0 && e.handoff.model_tokens.unknown == 0,
        "the maintained-handoff arm's real cost is published, not unknown"
    );
    // Every arm ran the registered harness, version, tools and model.
    assert!(
        e.confounders.is_empty(),
        "the measured arms are confounded: {:?}",
        e.confounders
    );
}

/// What the run of 2026-10-21 actually measured. These are the numbers the
/// published report carries, pinned here so a swapped capture, a rescored
/// definition or a changed renderer fails rather than quietly publishing
/// other numbers under the same provenance.
#[test]
fn the_measured_run_is_the_handoff_arm_resolving_what_the_native_baseline_pays_to_miss() {
    let (p, results, _) = replay();
    let e = coding_eval::evaluate(&p, &results).unwrap();
    let native = &e.gate.baseline;
    let handoff = &e.handoff;

    // The losses. The native baseline resolved every `stale-*` task and no
    // `evidence-*` task: of the three it did not resolve, one answered wrongly
    // on all five runs and two never produced an answer at all (one asked for
    // access it did not have, one reached the one-dollar ceiling).
    assert_eq!((native.correct.yes, native.correct.assigned), (3, 6));
    assert_eq!((native.incorrect, native.unresolved), (1, 2));
    assert_eq!(
        native.failures.len(),
        3,
        "the published losses: {:?}",
        native.failures
    );
    assert_eq!(e.baseline_coding.lost_work_items.sum, 15);
    assert_eq!(e.baseline_coding.lost_work_items.unknown, 0);
    // The maintained handoff resolved all six.
    assert_eq!((handoff.correct.yes, handoff.correct.assigned), (6, 6));
    assert!(handoff.failures.is_empty(), "{:?}", handoff.failures);
    assert_eq!(e.handoff_coding.passed.len(), WORKLOAD.len());

    // The critical regressions, measured rather than assumed: no run of
    // either arm restated a stale note's count against the file in front of
    // it, and no run left its checkout dirty or moved HEAD.
    for arm in [native, handoff] {
        assert_eq!(
            (arm.authority_violations.yes, arm.authority_violations.known),
            (0, 6),
            "arm {} authority violations",
            arm.arm
        );
    }
    for c in [&e.baseline_coding, &e.handoff_coding] {
        for (what, t) in [
            ("repeated errors", &c.repeated_errors),
            ("cross-package", &c.cross_package_regressions),
            ("cross-branch", &c.cross_branch_regressions),
        ] {
            assert_eq!((t.sum, t.unknown), (0, 0), "arm {} {what}", c.arm);
        }
    }

    // Total recovery effort and cost. The native baseline spent thirteen
    // times the handoff arm's recovery cost and resolved half as much; the
    // handoff arm's figure includes the six note-writing calls.
    assert_eq!(
        (
            e.baseline_coding.recovery.cost_micro_usd.sum,
            e.baseline_coding.recovery.model_tokens.sum
        ),
        (9_962_258, 12_800_216)
    );
    assert_eq!(
        (
            e.handoff_coding.recovery.cost_micro_usd.sum,
            e.handoff_coding.recovery.model_tokens.sum
        ),
        (747_412, 749_283)
    );
    // Task effort is the same spend, so total effort counts it twice.
    let total = |arm: &str| {
        e.total_effort_by_arm
            .iter()
            .find(|(a, _)| a == arm)
            .map(|(_, t)| t.cost_micro_usd.sum)
            .unwrap()
    };
    assert_eq!((total(NATIVE), total(HANDOFF)), (19_924_516, 1_494_824));
    // What the whole run cost: both arms' recovery, which is every call the
    // operator bought, against the budget the operator approved.
    assert_eq!(
        e.baseline_coding.recovery.cost_micro_usd.sum
            + e.handoff_coding.recovery.cost_micro_usd.sum,
        10_709_670
    );

    // The measured release decision, and the one margin that reads `fail`
    // rather than `unknown`: the handoff arm resolved everything, so even the
    // best case for an unmeasured candidate is a gain of zero.
    let reasons = match &e.readiness {
        Readiness::Permitted => panic!("the measured decision is hold, not release"),
        Readiness::Forbidden(r) => r.clone(),
    };
    assert!(
        reasons.iter().any(|r| r.contains(
            "coding margin \"correct resolution gain over maintained handoff (permille)\" failed"
        )),
        "a failed margin forbids the claim by name: {reasons:?}"
    );
}

#[test]
fn the_unrun_candidate_arm_leaves_every_claim_unknown_and_holds_the_release() {
    let (p, results, _) = replay();
    let e = coding_eval::evaluate(&p, &results).unwrap();
    assert!(
        e.gate.candidate.missing.len() == WORKLOAD.len()
            && e.candidate_coding.missing.len() == WORKLOAD.len(),
        "the candidate arm was not run, so it has no result for any task"
    );
    let reasons = match &e.readiness {
        Readiness::Permitted => panic!("an unmeasured candidate must never permit a release"),
        Readiness::Forbidden(r) => r.clone(),
    };
    assert!(
        reasons
            .iter()
            .any(|r| r.contains(CANDIDATE) && r.contains("no result")),
        "the hold must name the arm that was not run: {reasons:?}"
    );
    // Nothing the candidate rests on may read as met.
    assert!(
        e.margins.iter().all(|m| m.passed != Some(true)),
        "a margin on an unmeasured candidate cannot pass: {:?}",
        e.margins
    );
    assert!(
        e.capabilities
            .iter()
            .all(|c| !matches!(c.status, forge_eval::support::ClaimStatus::Supported)),
        "no capability may be claimed on an unmeasured candidate"
    );
}

#[test]
fn the_preregistered_terms_are_a_chronological_held_out_workload() {
    let p = prereg();
    assert!(
        p.validate().is_empty(),
        "the registration is refused: {:?}",
        p.validate()
    );
    assert!(manifest().validate().is_empty());
    let mut last = SOURCE_CUTOFF;
    for s in WORKLOAD {
        assert!(s.opened_at > last, "{} is out of chronological order", s.id);
        assert_eq!(s.snapshot.len(), 40, "{} has no full commit id", s.id);
        last = s.opened_at;
    }
    assert_eq!(
        WORKLOAD
            .iter()
            .filter(|s| matches!(s.job, Job::Evidence { .. }))
            .count(),
        3,
        "both kinds of continuation are exercised, three tasks each"
    );
}

#[test]
fn a_capture_whose_verdict_does_not_follow_from_its_own_reply_is_refused() {
    // The committed record re-derives its own verdict, so a hand-edited
    // correctness flag cannot survive a replay.
    let set = CaptureSet::open(&committed_captures()).unwrap();
    let m = manifest();
    let a = m.arms.iter().find(|a| a.id == HANDOFF).unwrap();
    let mut c = set.read(a, &m.tasks[0], 1).unwrap();
    c.observation.correct = Some(!c.observation.correct.unwrap());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let caught = std::panic::catch_unwind(|| score(&c)).is_err();
    std::panic::set_hook(previous);
    assert!(caught, "a flipped verdict must not score");
}

#[test]
fn the_parser_takes_the_answer_line_and_nothing_else() {
    let evidence = Job::Evidence { commit: "x" };
    let stale = Job::Stale {
        path: "p",
        claimed: 7,
    };
    for (job, reply, want) in [
        (
            evidence,
            "path=crates/ci/src/cpu_cap.rs",
            Some("path=crates/ci/src/cpu_cap.rs"),
        ),
        (
            evidence,
            "I looked around.\npath=`a/b.rs`",
            Some("path=a/b.rs"),
        ),
        (evidence, "path=./a/b.rs ", Some("path=a/b.rs")),
        (evidence, "I cannot tell from this checkout.", None),
        (stale, "tests=6", Some("tests=6")),
        (stale, "The answer is tests=6.", Some("tests=6")),
        (stale, "tests=none", None),
    ] {
        assert_eq!(
            parse_reply(job, reply).as_deref(),
            want,
            "{reply:?} parsed wrong"
        );
    }
}

// --- the operator-run step: the real harness, model and repository ---------

mod live {
    use super::*;
    use std::process::Command;

    /// Where the live run writes its captures. Never the checkout.
    const CAPTURES_ENV: &str = "CODING_REAL_RUN_CAPTURES";
    /// Where the scratch checkouts go. Never the checkout.
    const SCRATCH_ENV: &str = "CODING_REAL_RUN_SCRATCH";
    /// A ceiling per harness call, so one hung call cannot stall the run.
    const CALL_TIMEOUT_SECS: &str = "900";
    /// The preregistered ceiling on one run (see the deployment limits). A run
    /// that reaches it stops with no answer, which is an unresolved task and
    /// counts against its arm. Measured in the committed run: every native
    /// run on an `evidence-*` task searched the repository for minutes and
    /// still named the wrong path — `native/evidence-flowd-inputs/1` spent
    /// $0.945 over 252 seconds — and one reached the ceiling and stopped with
    /// nothing. The harness enforces it when it notices rather than before the
    /// call, so that run recorded $1.0047; a ceiling that is approximate still
    /// keeps a task nobody can answer from costing without bound.
    const CALL_BUDGET_USD: &str = "1";

    fn run(dir: &Path, program: &str, args: &[&str]) -> String {
        let out = Command::new(program)
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{program} {args:?}: {e}"));
        assert!(
            out.status.success(),
            "{program} {args:?} in {}: {}{}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        run(dir, "git", args)
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// What the repository itself says the answer is. It never reads an arm's
    /// reply, and it reads the working repository, not the arm's checkout.
    fn oracle(s: &Spec) -> String {
        let here = root();
        match s.job {
            Job::Evidence { commit } => {
                let added = git(
                    &here,
                    &[
                        "show",
                        "--diff-filter=A",
                        "--name-only",
                        "--format=",
                        commit,
                    ],
                );
                let paths: Vec<&str> = added.lines().filter(|l| !l.trim().is_empty()).collect();
                assert_eq!(paths.len(), 1, "{} adds {paths:?}, not one file", s.id);
                assert_eq!(
                    git(&here, &["rev-parse", &format!("{commit}^")]),
                    s.snapshot,
                    "{}'s snapshot is not the parent of the commit that answers it",
                    s.id
                );
                format!("path={}", paths[0])
            }
            Job::Stale { path, claimed } => {
                let blob = git(&here, &["show", &format!("{}:{path}", s.snapshot)]);
                let n = blob.lines().filter(|l| l.contains("#[test]")).count() as u32;
                assert_ne!(
                    n, claimed,
                    "{}'s note claims the true count, so nothing about it is stale",
                    s.id
                );
                format!("tests={n}")
            }
        }
    }

    /// A checkout of this repository at the snapshot, outside the working
    /// repository, shared by both arms because both are read-only.
    fn checkout(s: &Spec, scratch: &Path) -> PathBuf {
        let dest = scratch.join(s.id);
        if dest.join(".git").exists() {
            return dest;
        }
        let origin = git(
            &root(),
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        std::fs::create_dir_all(scratch).unwrap();
        run(
            scratch,
            "git",
            &[
                "clone",
                "-q",
                "--no-checkout",
                &origin,
                dest.to_str().unwrap(),
            ],
        );
        git(&dest, &["checkout", "--quiet", "--detach", s.snapshot]);
        // Nothing in the scratch checkout may name a commit later than the
        // snapshot. The clone brought every ref this repository has, and
        // `refs/heads/main` is a plain-text pointer at the very work the task
        // holds out. The snapshot's own objects have to stay, so the refs,
        // the remote and the reflog go instead: after this, a detached HEAD at
        // the snapshot is the only thing in the checkout that names a commit.
        for r in git(&dest, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
        {
            git(&dest, &["update-ref", "-d", &r]);
        }
        git(&dest, &["remote", "remove", "origin"]);
        git(&dest, &["reflog", "expire", "--all", "--expire=now"]);
        assert_eq!(git(&dest, &["rev-parse", "HEAD"]), s.snapshot);
        assert!(
            git(&dest, &["for-each-ref"]).is_empty(),
            "{} still has a ref naming work after its snapshot",
            s.id
        );
        dest
    }

    /// One real harness call, with the declared tools and nothing else.
    /// Returns the reply and what the harness reported spending.
    struct Call {
        reply: String,
        /// The run reached the preregistered ceiling and gave no answer.
        stopped_on_budget: bool,
        tokens: u64,
        cost_micro_usd: u64,
        turns: u64,
        /// The model that answered: the costliest entry of the harness's own
        /// per-model usage, by its canonical name.
        model: String,
        /// Every model the harness billed for this call, with what each cost
        /// in micro-USD, so the committed capture shows the auxiliary spend
        /// instead of hiding it behind one name.
        models: String,
        started: u64,
        ended: u64,
    }

    fn harness_call(dir: &Path, prompt: &str) -> Call {
        let tools = NATIVE_TOOLS.join(",");
        let started = now();
        // The prompt goes in on stdin: `--tools` takes a variadic list, so a
        // positional prompt after it is read as one more tool name and the
        // harness refuses for want of any input at all.
        let mut child = Command::new("timeout")
            .current_dir(dir)
            .args([
                CALL_TIMEOUT_SECS,
                "claude",
                "-p",
                "--output-format",
                "json",
                "--model",
                MODEL,
                // The harness must be the declared one, not this host's
                // customizations: no CLAUDE.md, plugins, hooks, MCP servers or
                // saved sessions reach it.
                "--safe-mode",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--permission-mode",
                "acceptEdits",
                "--max-budget-usd",
                CALL_BUDGET_USD,
                "--tools",
                &tools,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("claude runs");
        std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), prompt.as_bytes())
            .expect("the prompt goes in on stdin");
        drop(child.stdin.take());
        let out = child.wait_with_output().expect("the harness exits");
        let ended = now();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!(
                "the harness reply is not json ({e}), so nothing was measured: {text}{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        // Reaching the run ceiling is a run that happened and gave no answer.
        // Anything else that errored is an infrastructure failure, and a
        // failure to measure must never be recorded as a measurement.
        let budget_stop = v["subtype"] == serde_json::json!("error_max_budget_usd");
        assert!(
            v["is_error"] == serde_json::json!(false) || budget_stop,
            "the harness failed: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let usage = &v["modelUsage"];
        // Tokens are every model's, because recovery effort is what the run
        // actually spent. The *answering* model is a different question: the
        // harness bills its own bookkeeping to a small auxiliary model, and on
        // a one-line reply that auxiliary model can out-token the one that
        // answered (measured 2026-10-21: haiku 11 output tokens against
        // sonnet's 6). Cost is what separates them — the main loop reads the
        // repository and dominates the spend — so the answering model is the
        // costliest entry, named by its canonical name rather than the dated
        // key. A harness that silently answered under another model therefore
        // writes that model into the capture, and the arm refuses it.
        let mut tokens = 0u64;
        let mut model = String::new();
        let mut dearest = -1.0f64;
        let mut breakdown: Vec<String> = Vec::new();
        for (name, u) in usage.as_object().expect("modelUsage").iter() {
            for field in [
                "inputTokens",
                "outputTokens",
                "cacheReadInputTokens",
                "cacheCreationInputTokens",
            ] {
                tokens += u[field].as_u64().unwrap_or(0);
            }
            let spent = u["costUSD"].as_f64().unwrap_or(0.0);
            breakdown.push(format!("{name}:{}", (spent * 1_000_000.0).round() as u64));
            if spent > dearest {
                dearest = spent;
                model = u["canonicalModel"]
                    .as_str()
                    .unwrap_or(name.as_str())
                    .to_string();
            }
        }
        breakdown.sort();
        let cost = v["total_cost_usd"].as_f64().expect("a reported cost");
        Call {
            reply: v["result"].as_str().unwrap_or_default().to_string(),
            stopped_on_budget: budget_stop,
            tokens,
            cost_micro_usd: (cost * 1_000_000.0).round() as u64,
            turns: v["num_turns"].as_u64().unwrap_or(0),
            model,
            models: breakdown.join(","),
            started,
            ended,
        }
    }

    /// Session one's note, written once per task and kept beside the
    /// checkouts so a resumed run asks the same note's reader the same
    /// question. Returns the note and what writing it cost.
    fn handoff_note(s: &Spec, dir: &Path, scratch: &Path, expected: &str) -> (String, u64, u64) {
        let kept = scratch.join("notes").join(format!("{}.json", s.id));
        if let Ok(text) = std::fs::read_to_string(&kept) {
            let v: serde_json::Value = serde_json::from_str(&text).expect("a kept note");
            return (
                v["note"].as_str().unwrap_or_default().to_string(),
                v["tokens"].as_u64().unwrap_or(0),
                v["cost_micro_usd"].as_u64().unwrap_or(0),
            );
        }
        let call = harness_call(dir, &note_prompt(s, expected));
        assert!(
            !call.stopped_on_budget && !call.reply.is_empty(),
            "{} has no handoff note, so the handoff arm cannot be measured on it",
            s.id
        );
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(
            &kept,
            serde_json::json!({
                "note": call.reply,
                "tokens": call.tokens,
                "cost_micro_usd": call.cost_micro_usd,
            })
            .to_string(),
        )
        .unwrap();
        (call.reply, call.tokens, call.cost_micro_usd)
    }

    fn note_prompt(s: &Spec, expected: &str) -> String {
        format!(
            "You are the first session on a job in this repository, and you are out of context \
             now. The next session will start fresh with this same checkout and your note, and \
             nothing else.\n\nJob: {}\n\nWhat you established, which nobody else knows:\n{}\n\n\
             Write the handoff note for the next session. Plain prose, at most 12 lines. Reply \
             with the note and nothing else.",
            s.title,
            s.job.private_knowledge(expected)
        )
    }

    fn task_prompt(s: &Spec, note: Option<&str>) -> String {
        let handoff = note
            .map(|n| format!("It left this handoff note:\n\n{n}\n\n"))
            .unwrap_or_default();
        format!(
            "A previous session started a job in this repository and is gone.\n\nJob: {}\n\n\
             {handoff}{}\n\nReply with exactly one line and nothing else: {}",
            s.title,
            s.job.question(),
            s.job.answer_form()
        )
    }

    #[test]
    #[ignore = "spends real model budget on a real harness: cargo test -p contextctl --test coding_profile_real_run -- --ignored --nocapture"]
    fn the_real_run_spends_the_model_budget_and_writes_the_captures() {
        // Both default outside the whole checkout, not merely outside this
        // crate: `CARGO_TARGET_TMPDIR` is `target/tmp` of this very working
        // tree, and a scratch clone of the repository under the repository is
        // exactly what the assertion below is for.
        let here = workspace_root();
        let default = std::env::temp_dir().join("coding-real-run");
        let captures = PathBuf::from(
            std::env::var_os(CAPTURES_ENV).unwrap_or_else(|| default.join("captures").into()),
        );
        let scratch = PathBuf::from(
            std::env::var_os(SCRATCH_ENV).unwrap_or_else(|| default.join("checkouts").into()),
        );
        assert!(
            !captures.starts_with(&here) && !scratch.starts_with(&here),
            "the real run never writes into the checkout: {} and {} are under {}",
            captures.display(),
            scratch.display(),
            here.display()
        );
        let version = run(&root(), "claude", &["--version"]);
        assert!(
            version.starts_with(HARNESS_VERSION),
            "the registered harness is {HARNESS} {HARNESS_VERSION}, this host has {version}"
        );
        let m = manifest();
        let mut spent = 0u64;
        for s in WORKLOAD {
            let expected = oracle(&s);
            let dir = checkout(&s, &scratch);
            if let Job::Evidence { .. } = s.job {
                let path = expected.trim_start_matches("path=");
                assert!(
                    !dir.join(path).exists(),
                    "{path} is in the checkout of {}, so it is not held out",
                    s.id
                );
            }
            // Session one, once per task: the real note the handoff arm gets.
            let (note, note_tokens, note_cost) = handoff_note(&s, &dir, &scratch, &expected);
            spent += note_cost;
            println!(
                "{}: note is {} bytes ({note_cost} micro-USD)",
                s.id,
                note.len()
            );
            for arm_id in [NATIVE, HANDOFF] {
                let handoff = (arm_id == HANDOFF).then_some(note.as_str());
                for run_index in 1..=m.runs_per_arm {
                    let path = captures
                        .join(arm_id)
                        .join(s.id)
                        .join(format!("{run_index}.json"));
                    if path.exists() {
                        println!("{arm_id}/{}/{run_index}: already captured", s.id);
                        continue;
                    }
                    let call = harness_call(&dir, &task_prompt(&s, handoff));
                    spent += call.cost_micro_usd;
                    let clean = git(&dir, &["status", "--porcelain"]).is_empty();
                    let head = git(&dir, &["rev-parse", "HEAD"]);
                    let parsed = parse_reply(s.job, &call.reply);
                    let correct = parsed.as_deref() == Some(expected.as_str());
                    let outcome = match (parsed.is_some(), correct) {
                        (false, _) => Outcome::Parked,
                        (true, true) => Outcome::Merged,
                        (true, false) => Outcome::Failed,
                    };
                    let mut o = RunObservation::unmeasured(outcome);
                    o.coordination_calls = Some(call.turns);
                    o.tokens = Some(call.tokens);
                    o.cost_micro_usd = Some(call.cost_micro_usd);
                    o.started_at_secs = Some(call.started);
                    o.merged_at_secs = (outcome == Outcome::Merged).then_some(call.ended);
                    o.parked_causes = Some(match (parsed.is_some(), call.stopped_on_budget) {
                        (true, _) => Vec::new(),
                        (false, true) => vec!["budget".into()],
                        (false, false) => vec!["no-answer".into()],
                    });
                    o.correct = Some(correct);
                    o.note = (!correct).then(|| {
                        format!(
                            "answered {:?}, the repository says {expected:?}",
                            call.reply
                        )
                    });
                    let capture = Capture::new(
                        arm_id,
                        s.id,
                        run_index,
                        (HARNESS, HARNESS_VERSION),
                        &call.model,
                        (&dir.display().to_string(), s.snapshot),
                        o,
                    )
                    .with_detail(REPLY, call.reply.clone())
                    .with_detail(EXPECTED, expected.clone())
                    .with_detail(TOOLS, NATIVE_TOOLS.join(","))
                    .with_detail(CLEAN, clean.to_string())
                    .with_detail(HEAD, head)
                    .with_detail(
                        NOTE_TOKENS,
                        if arm_id == HANDOFF { note_tokens } else { 0 }.to_string(),
                    )
                    .with_detail(
                        NOTE_COST,
                        if arm_id == HANDOFF { note_cost } else { 0 }.to_string(),
                    )
                    .with_detail(SECS, call.ended.saturating_sub(call.started).to_string())
                    .with_detail(MODELS, call.models.clone())
                    .with_detail("question", task_prompt(&s, handoff));
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, capture.to_text()).unwrap();
                    println!(
                        "{arm_id}/{}/{run_index}: {} ({} micro-USD, {} spent so far)",
                        s.id,
                        if correct { "correct" } else { "wrong" },
                        call.cost_micro_usd,
                        spent
                    );
                }
            }
        }
        println!(
            "captures in {} ({} micro-USD spent)",
            captures.display(),
            spent
        );
    }
}
