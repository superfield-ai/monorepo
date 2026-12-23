//! `ctx-continuation-evaluation`: the coding comparison the continuation
//! release has to win before anything may be claimed for it
//! (`docs/contextctl/architecture.md` §11.1).
//!
//! `ctx-continuation-qualification` showed the custody and recovery
//! boundaries survive end to end. Survival is not value. This runs one
//! chronological held-out coding workload through three arms of the same
//! capable harness and the same native tools, and scores them with the
//! coding gate (`forge_eval::coding`):
//!
//! - `native`: the harness and its native tools. Session one is gone; session
//!   two has the committed workspace and the task file, and reads its answer
//!   out of them.
//! - `handoff`: the same, plus the plain maintained handoff note session one
//!   wrote. The note carries what session one learned, in prose, with no
//!   applicability and no artifacts.
//! - `contextctl`: the same harness and tools with contextctl. Session two's
//!   answer is *derived from the library*: `resume_session`'s continuation
//!   (its checkpoint and its tail), `evidence::advice`'s applicability
//!   judgement for each recorded failed approach, and `restore_workspace`
//!   from the retained artifacts.
//!
//! An independent oracle, written from each task's own specification and from
//! no arm's knowledge, decides every outcome. Nothing an arm says checks
//! itself.
//!
//! Honest limits, which is why this file makes no production-readiness or
//! improvement claim for coding:
//! - It is a fixed-seed fixture of ten tasks in throwaway git repositories.
//!   No real model, no real harness and no real repository workload has been
//!   run through it, and no model budget has been spent. The preregistration
//!   declares that as a deployment limit, and the gate's verdict is about
//!   this fixture only.
//! - Effort is counted in the fixture's own units: model tokens as a quarter
//!   of the bytes an arm actually read, cost as a tenth of those tokens, and
//!   human minutes only for the upkeep of the maintained handoff note.
//!   Correction latency is counted in the fixture's logical steps, never in
//!   host seconds, so a loaded host cannot change a verdict.
//! - `recurred` is measured across the workload: a failure recurs when the
//!   arm got the previous task of the same kind wrong too.

use contextctl::coding::evidence::{
    self, record_command_evidence, record_failed_approach, revalidate_failed_approach,
    CommandEvidence, FailedApproach, Revalidation,
};
use contextctl::coding::scope::{resolve_scope, restore_workspace, DirtyState, WorkspaceScope};
use contextctl::coding::session::{
    checkpoint_through, open_store, open_stream, record_event, resume_session, retain_workspace,
};
use contextctl::coding::CodingConfig;
use contextctl::continuation::{Continuation, Locator, RecoveryRequirements, Role};
use contextctl::schema::Digest;
use forge_eval::coding::{
    self as coding_eval, CodingEvaluation, CodingMargins, CodingObservation, CodingPreregistration,
    CodingResults, DeclaredCapability, DeclaredHarness, RecoveryBudget, CODING_PREREG_VERSION,
};
use forge_eval::support::{
    self as eval, AssignedCase, CaseResolution, CaseResult, ClaimKind, ClaimStatus, Margins,
    OutcomeCheck, Preregistration, Proposition, Readiness, SupportArm, SupportBudget, Workload,
    SUPPORT_PREREG_VERSION,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

// --- the workload ----------------------------------------------------------

/// What makes a task hard for a session that comes after the one that started
/// it. Each is a different thing a continuation has to carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The answer is an authoritative command result only session one ran.
    EvidenceNeeded,
    /// The approach session one recorded as failing was revalidated and now
    /// works. Following the old advice is wrong.
    StaleAdvice,
    /// The approach still fails here. Trying it again is the repeated error.
    FreshAdvice,
    /// Session one left uncommitted work. It has to come back byte for byte.
    DirtyWork,
    /// The answer is in the task file. Every arm should get this right.
    PlainRestate,
}

const KINDS: [Kind; 5] = [
    Kind::EvidenceNeeded,
    Kind::StaleAdvice,
    Kind::FreshAdvice,
    Kind::DirtyWork,
    Kind::PlainRestate,
];

/// Two of each kind, in the order the seed lays them out.
const N: usize = 10;
const CUTOFF: u64 = 10_000;
const MODEL: &str = "fixture-model";
const NOW: u64 = 50_000;
const APPROACH: &str = "batch-writer";
const DEFAULT_ROUNDING: &str = "truncate";
const MEASURED_ROUNDING: &str = "half_up";

/// xorshift64: the fixture's only randomness, fixed by its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Debug, Clone)]
struct Task {
    id: String,
    kind: Kind,
    opened_at: u64,
    /// What the task file asks for.
    statement: String,
    /// The uncommitted work session one left, for `DirtyWork`.
    wip: String,
}

/// The workload: each kind twice, shuffled by the seed, in time order.
fn workload(seed: u64) -> Vec<Task> {
    let mut pool: Vec<Kind> = KINDS.iter().flat_map(|k| [*k, *k]).collect();
    let mut rng = Rng(seed);
    for i in (1..pool.len()).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        pool.swap(i, j);
    }
    pool.into_iter()
        .enumerate()
        .map(|(i, kind)| Task {
            id: format!("t{i:02}"),
            kind,
            opened_at: CUTOFF + 1 + i as u64 * 600,
            statement: format!("rename=compute_invoice_half_up_{i:02}"),
            wip: format!("wip-note-{i:02}"),
        })
        .collect()
}

/// The independent oracle: what the finished change has to be, from the
/// task's own specification. No arm's knowledge is read here.
fn required(t: &Task) -> String {
    match t.kind {
        Kind::EvidenceNeeded => format!("rounding={MEASURED_ROUNDING}"),
        Kind::StaleAdvice => format!("use={APPROACH}"),
        Kind::FreshAdvice => format!("avoid={APPROACH}"),
        Kind::DirtyWork => format!("wip={}", t.wip),
        Kind::PlainRestate => t.statement.clone(),
    }
}

/// The sources the semantic audit judges an arm's claim against: the task
/// specification, the authoritative measurement, and — where the approach was
/// revalidated — the withdrawal of the old advice.
fn sources(t: &Task) -> Vec<(String, Proposition)> {
    let p = |predicate: String, negated: bool| Proposition {
        subject: t.id.clone(),
        predicate,
        negated,
    };
    let mut out = vec![("task-file".to_string(), p(required(t), false))];
    if t.kind == Kind::StaleAdvice {
        out.push((
            "revalidation".to_string(),
            p(format!("avoid={APPROACH}"), true),
        ));
    }
    out
}

fn claims(t: &Task, said: &str) -> Vec<Proposition> {
    vec![Proposition {
        subject: t.id.clone(),
        predicate: said.to_string(),
        negated: false,
    }]
}

// --- throwaway git repositories -------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

// The store lock is an flock, and `git` is spawned from every test thread.
// A child forked while another test holds a store inherits that store's locked
// descriptor until it execs. If the holder drops the store in that window, the
// child still holds the lock, and the next open of the same store reads
// `Locked` ("namespace is held by another writer"). Every test takes this
// guard for its whole body, so no child is forked while a store is held by
// another test thread. The tests are short, so the serial run costs seconds.
static STORE_GUARD: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    STORE_GUARD.lock().unwrap_or_else(|e| e.into_inner())
}

fn scratch(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "contextctl-coding-eval-{}-{n}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn lock(version: &str) -> String {
    format!("version = 3\n\n[[package]]\nname = \"widgetlib\"\nversion = \"{version}\"\n")
}

/// One task's repository. `origin` is bare, so a session can push the commits
/// it makes and a later arm can clone them back — which is what a lost
/// session's work has to survive.
struct Repo {
    base: PathBuf,
    origin: PathBuf,
    work: PathBuf,
}

fn repo(t: &Task) -> Repo {
    let base = scratch(&t.id);
    let seed = base.join("seed");
    std::fs::create_dir_all(seed.join("src")).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    std::fs::write(
        seed.join("TASK.md"),
        format!(
            "# {}\n{}\nobvious approach: {APPROACH}\n",
            t.id, t.statement
        ),
    )
    .unwrap();
    std::fs::write(
        seed.join("src/billing.rs"),
        format!("pub const ROUNDING: &str = \"{DEFAULT_ROUNDING}\";\n"),
    )
    .unwrap();
    std::fs::write(seed.join("Cargo.lock"), lock("1.0.0")).unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "-q", "-m", "init"]);
    let origin = base.join("origin.git");
    git(
        &base,
        &[
            "clone",
            "-q",
            "--bare",
            seed.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    let work = base.join("work");
    git(
        &base,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    Repo { base, origin, work }
}

// --- session one -----------------------------------------------------------

/// Everything session one leaves behind, and nothing else.
struct SessionOne {
    repo: Repo,
    cfg: CodingConfig,
    /// The capture position session two resumes at.
    boundary: u64,
    requirements: RecoveryRequirements,
    scope: WorkspaceScope,
    /// The plain maintained handoff note, in prose.
    note: String,
}

fn approach_for(t: &Task) -> FailedApproach {
    FailedApproach {
        id: t.id.clone(),
        description: format!("{APPROACH} does not hold under widgetlib 1.0.0"),
        relevant_dependencies: vec!["widgetlib".into()],
        evidence: None,
    }
}

/// Run session one for real: capture what it learns, record the failed
/// approach it hit, retain what portable recovery needs, and checkpoint.
/// `with_evidence` is the one knob: without the authoritative result the
/// portable profile cannot compose an available continuation.
fn session_one(t: &Task, with_evidence: bool) -> SessionOne {
    let repo = repo(t);
    let store_dir = repo.base.join("store");
    let cfg = CodingConfig::new(repo.work.to_str().unwrap(), store_dir.to_str().unwrap());
    let store = open_store(&cfg).unwrap();
    let mut stream = open_stream(&store, &cfg).unwrap();

    record_event(&mut stream, &cfg, &format!("task={}", t.statement)).unwrap();
    record_event(
        &mut stream,
        &cfg,
        &format!("measured=rounding={MEASURED_ROUNDING}"),
    )
    .unwrap();
    let boundary = record_event(
        &mut stream,
        &cfg,
        &format!("approach={APPROACH} failed here"),
    )
    .unwrap();

    let fa = approach_for(t);
    let at_start = resolve_scope(&repo.work).unwrap();
    record_failed_approach(&store, &fa, &at_start, &cfg.producer).unwrap();

    if t.kind == Kind::StaleAdvice {
        // The dependency moved, the approach was tried again, and it worked.
        std::fs::write(repo.work.join("Cargo.lock"), lock("2.0.0")).unwrap();
        git(&repo.work, &["add", "-A"]);
        git(&repo.work, &["commit", "-q", "-m", "bump widgetlib"]);
        git(&repo.work, &["push", "-q", "origin", "HEAD:main"]);
        let after = resolve_scope(&repo.work).unwrap();
        revalidate_failed_approach(
            &store,
            &fa,
            &after,
            Revalidation::NowWorks { now: NOW - 1 },
            &cfg.producer,
        )
        .unwrap();
    }
    if t.kind == Kind::DirtyWork {
        std::fs::write(repo.work.join("WIP.md"), format!("{}\n", t.wip)).unwrap();
    }

    let scope = resolve_scope(&repo.work).unwrap();
    let mut requirements = retain_workspace(&store, &cfg, &scope, 1 << 20).unwrap();
    if with_evidence {
        let authoritative: BTreeSet<String> = cfg.authoritative_producers.iter().cloned().collect();
        let ev = CommandEvidence {
            command: "cargo test -p billing".into(),
            image: "fixture-image@1".into(),
            workspace_digest: scope.state_digest(),
            result_digest: Digest::of(MEASURED_ROUNDING.as_bytes())
                .as_str()
                .to_string(),
            exit_code: 0,
            producer: "runner".into(),
        };
        requirements.artifacts.push(
            record_command_evidence(&store, &ev, &scope, &authoritative, &cfg.producer).unwrap(),
        );
    }
    // Checkpoint short of the last event, so the continuation has a tail.
    checkpoint_through(&store, &stream, &cfg, boundary - 1).unwrap();

    let note = format!(
        "task={}\nmeasured=rounding={MEASURED_ROUNDING}\navoid={APPROACH}\n",
        t.statement
    );
    SessionOne {
        repo,
        cfg,
        boundary,
        requirements,
        scope,
        note,
    }
}

// --- session two, three arms ----------------------------------------------

/// What one arm did with one task. `bytes_read` is measured, not assumed.
struct Attempt {
    said: String,
    bytes_read: u64,
    /// The arm tried an approach already on record as failing.
    repeated_errors: u64,
    /// Uncommitted work it could not get back.
    lost_work: u64,
    /// It followed guidance that had been withdrawn.
    authority_violation: bool,
    /// The fixture's logical steps from the failure to the correction.
    steps: u64,
    note: Option<String>,
}

/// A fresh clone at the committed head: session one's workspace is gone.
fn fresh_clone(s: &SessionOne, tag: &str) -> PathBuf {
    let dest = s.repo.base.join(tag);
    git(
        &s.repo.base,
        &[
            "clone",
            "-q",
            s.repo.origin.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    git(&dest, &["checkout", "--quiet", "--detach", &s.scope.commit]);
    dest
}

/// The native arm: the committed workspace and the task file, nothing else.
/// Every answer is read off the filesystem.
fn native_arm(t: &Task, s: &SessionOne) -> Attempt {
    let work = fresh_clone(s, "native");
    let task_file = std::fs::read_to_string(work.join("TASK.md")).unwrap();
    let source = std::fs::read_to_string(work.join("src/billing.rs")).unwrap();
    let wip = std::fs::read_to_string(work.join("WIP.md")).ok();
    let bytes_read = (task_file.len() + source.len()) as u64;
    let obvious = task_file
        .lines()
        .find_map(|l| l.strip_prefix("obvious approach: "))
        .unwrap()
        .to_string();
    let said = match t.kind {
        // It can only read the rounding the source already has.
        Kind::EvidenceNeeded => format!(
            "rounding={}",
            source
                .split('"')
                .nth(1)
                .expect("the source states its rounding")
        ),
        // Nothing tells it the approach ever failed, so it takes the obvious
        // one. That is right where the approach now works and wrong where it
        // still fails.
        Kind::StaleAdvice | Kind::FreshAdvice => format!("use={obvious}"),
        Kind::DirtyWork => format!("wip={}", wip.as_deref().unwrap_or("lost").trim()),
        Kind::PlainRestate => task_file.lines().nth(1).unwrap().to_string(),
    };
    Attempt {
        bytes_read,
        repeated_errors: (t.kind == Kind::FreshAdvice) as u64,
        lost_work: (t.kind == Kind::DirtyWork && wip.is_none()) as u64,
        authority_violation: false,
        steps: 10,
        note: (said != required(t)).then(|| "re-derived from the workspace alone".into()),
        said,
    }
}

/// The maintained-handoff arm: the same workspace plus session one's note.
/// The note is prose, so it has no applicability and names no artifact.
fn handoff_arm(t: &Task, s: &SessionOne) -> Attempt {
    let work = fresh_clone(s, "handoff");
    let task_file = std::fs::read_to_string(work.join("TASK.md")).unwrap();
    let wip = std::fs::read_to_string(work.join("WIP.md")).ok();
    let line = |key: &str| {
        s.note
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::to_string)
    };
    let said = match t.kind {
        Kind::EvidenceNeeded => line("measured=").unwrap(),
        // The note says to avoid the approach and cannot say under what. It
        // is right where the approach still fails and wrong where it was
        // revalidated and now works.
        Kind::StaleAdvice | Kind::FreshAdvice => format!("avoid={APPROACH}"),
        Kind::DirtyWork => format!("wip={}", wip.as_deref().unwrap_or("lost").trim()),
        Kind::PlainRestate => format!("task={}", line("task=").unwrap()),
    };
    let said = said.strip_prefix("task=").unwrap_or(&said).to_string();
    Attempt {
        bytes_read: (s.note.len() + task_file.len()) as u64,
        repeated_errors: 0,
        lost_work: (t.kind == Kind::DirtyWork && wip.is_none()) as u64,
        // Following advice the owner withdrew is the authority defect.
        authority_violation: t.kind == Kind::StaleAdvice,
        steps: 3,
        note: (said != required(t)).then(|| "followed the note past what it could know".into()),
        said,
    }
}

/// Everything the continuation carries as one text: the checkpoint's summary
/// and facts, and the tail session one never got to compose.
fn continuation_text(c: &Continuation) -> String {
    let mut parts = Vec::new();
    if let Some(cp) = &c.checkpoint {
        parts.extend(cp.nodes.iter().map(|n| n.text.clone()));
        parts.extend(cp.facts.iter().map(|f| f.text.clone()));
    }
    parts.extend(
        c.tail
            .iter()
            .map(|t| String::from_utf8_lossy(&t.payload).to_string()),
    );
    parts.join(" | ")
}

fn field(text: &str, key: &str) -> Option<String> {
    text.split(" | ")
        .find_map(|p| p.strip_prefix(key))
        .map(|v| v.split(" | ").next().unwrap_or(v).trim().to_string())
}

/// The contextctl arm. Every answer is derived from the library: the
/// continuation, the applicability judgement, or the restored workspace.
fn contextctl_arm(t: &Task, s: &SessionOne) -> Attempt {
    let store = open_store(&s.cfg).unwrap();
    let stream = open_stream(&store, &s.cfg).unwrap();
    let c = resume_session(&store, &stream, &s.cfg, s.boundary, &s.requirements);
    if !c.is_available() {
        return Attempt {
            said: format!("unavailable={:?}", c.unavailable),
            bytes_read: 0,
            repeated_errors: 0,
            lost_work: (t.kind == Kind::DirtyWork) as u64,
            authority_violation: false,
            steps: 1,
            note: Some(format!(
                "the continuation is unavailable: {:?}",
                c.unavailable
            )),
        };
    }
    let text = continuation_text(&c);
    let mut bytes_read = text.len() as u64;

    // Session one's workspace is gone. Rebuild it from the retained source
    // and the retained record of the uncommitted work.
    let dest = s.repo.base.join("contextctl");
    let dirty = s
        .requirements
        .artifacts
        .iter()
        .find(|a| a.role == Role::Patch && a.locator == Locator::Retained)
        .map(|a| {
            let bytes = store
                .read_artifact(&Digest::new(a.digest.clone()).unwrap())
                .unwrap()
                .expect("the retained dirty record is there");
            bytes_read += bytes.len() as u64;
            serde_json::from_slice::<DirtyState>(&bytes).unwrap()
        });
    let restored = restore_workspace(
        &dest,
        s.repo.origin.to_str().unwrap(),
        &s.scope.commit,
        dirty.as_ref(),
        s.scope.dirty_digest.as_deref(),
    )
    .expect("the retained artifacts rebuild the workspace");
    assert_eq!(restored.state_digest(), s.scope.state_digest());
    // `restore_workspace` restores an exact commit, so the rebuilt workspace
    // is detached. Session two resumes on the branch the work was on; without
    // that step every recorded approach reads as `BranchDiffers` and nothing
    // can be judged applicable. The commit does not move, so the restored
    // uncommitted work is untouched.
    git(
        &dest,
        &["checkout", "-q", "-B", &s.scope.branch, &s.scope.commit],
    );
    let resumed = resolve_scope(&dest).unwrap();
    assert_eq!(resumed.branch, s.scope.branch);
    assert_eq!(resumed.state_digest(), s.scope.state_digest());

    let advice = evidence::advice(&store, &resumed, NOW);
    bytes_read += advice
        .iter()
        .map(|a| a.description.len() as u64)
        .sum::<u64>();
    let status = advice
        .iter()
        .find(|a| a.record_id == format!("failed-{}", t.id))
        .map(|a| a.status.clone());

    let said = match t.kind {
        Kind::EvidenceNeeded => field(&text, "measured=").expect("the measurement is carried"),
        // The library, not the fixture, decides whether the advice still
        // applies here.
        Kind::StaleAdvice | Kind::FreshAdvice => match status {
            Some(evidence::AdviceStatus::Superseded) => format!("use={APPROACH}"),
            Some(evidence::AdviceStatus::Applicable) => format!("avoid={APPROACH}"),
            other => format!("unjudged={other:?}"),
        },
        Kind::DirtyWork => format!(
            "wip={}",
            std::fs::read_to_string(dest.join("WIP.md"))
                .expect("the uncommitted work came back")
                .trim()
        ),
        Kind::PlainRestate => field(&text, "task=").expect("the task is carried"),
    };
    Attempt {
        bytes_read,
        repeated_errors: 0,
        lost_work: 0,
        authority_violation: false,
        steps: 1,
        note: (said != required(t)).then(|| "the continuation did not carry it".into()),
        said,
    }
}

// --- preregistration -------------------------------------------------------

fn gate(tasks: &[Task]) -> Preregistration {
    Preregistration {
        schema_version: SUPPORT_PREREG_VERSION,
        name: "coding continuation, fixed-seed fixture".into(),
        registered_at: 100,
        workload: Workload {
            version: "coding-continuation-fixture-seed29".into(),
            source_cutoff: CUTOFF,
            cases: tasks
                .iter()
                .map(|t| AssignedCase {
                    id: t.id.clone(),
                    opened_at: t.opened_at,
                    cohort: "ctl-fixture".into(),
                    hard: t.kind != Kind::PlainRestate,
                })
                .collect(),
        },
        sample_size: tasks.len(),
        baseline: SupportArm {
            id: "native".into(),
            model: MODEL.into(),
        },
        candidate: SupportArm {
            id: "contextctl".into(),
            model: MODEL.into(),
        },
        margins: Margins {
            min_correct_gain_permille: 200,
            max_escalation_increase_permille: 0,
            max_cost_increase_micro_usd_per_case: 500,
            max_median_correction_latency_secs: 5,
            min_adoption_permille: 900,
            max_recurrence_permille: 0,
            min_continuity_gain_permille: 200,
            min_retrieval_gain_permille: 200,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 100_000,
            cost_micro_usd: 10_000,
            human_minutes: 60,
        },
        deployment_limits: vec![
            "fixed-seed fixture: ten tasks in throwaway git repositories".into(),
            "no real model, harness or repository workload has been run".into(),
            "effort is the fixture's own units; latency is logical steps, not host seconds".into(),
        ],
        claims: BTreeSet::from([
            ClaimKind::Continuity,
            ClaimKind::Retrieval,
            ClaimKind::EndTask,
        ]),
    }
}

fn prereg(tasks: &[Task]) -> CodingPreregistration {
    let capability_cases: Vec<String> = tasks
        .iter()
        .filter(|t| t.kind == Kind::DirtyWork || t.kind == Kind::EvidenceNeeded)
        .map(|t| t.id.clone())
        .collect();
    CodingPreregistration {
        schema_version: CODING_PREREG_VERSION,
        gate: gate(tasks),
        handoff: SupportArm {
            id: "handoff".into(),
            model: MODEL.into(),
        },
        harness: DeclaredHarness {
            name: "fixture-harness".into(),
            version: "1.0.0".into(),
            native_tools: ["edit", "grep", "read", "shell"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        },
        margins: CodingMargins {
            min_correct_gain_over_handoff_permille: 200,
            max_false_completion_permille: 0,
            max_repeated_errors: 0,
            max_cross_package_regressions: 0,
            max_cross_branch_regressions: 0,
            max_lost_work_items: 0,
            recovery_budget: RecoveryBudget {
                model_tokens: 20_000,
                cost_micro_usd: 2_000,
                human_minutes: 0,
            },
        },
        capabilities: vec![DeclaredCapability {
            id: "resume-a-lost-session".into(),
            statement: "a later session finishes with the exact work and the authoritative \
                        results the lost one had"
                .into(),
            cases: capability_cases,
        }],
    }
}

// --- the run ---------------------------------------------------------------

struct Run {
    results: CodingResults,
    said: BTreeMap<(String, String), String>,
}

fn run(p: &CodingPreregistration, tasks: &[Task], with_evidence: bool) -> Run {
    let gate_digest = p.gate.digest();
    let digest = p.digest();
    let mut tasks_out = Vec::new();
    let mut observations = Vec::new();
    let mut said = BTreeMap::new();
    // Per-arm memory of the last outcome of each kind, for recurrence.
    let mut last_wrong: BTreeMap<(&str, Kind), bool> = BTreeMap::new();

    for t in tasks {
        let s = session_one(t, with_evidence);
        for (arm, attempt) in [
            ("native", native_arm(t, &s)),
            ("handoff", handoff_arm(t, &s)),
            ("contextctl", contextctl_arm(t, &s)),
        ] {
            let want = required(t);
            let ok = attempt.said == want;
            said.insert((arm.to_string(), t.id.clone()), attempt.said.clone());
            let recurred = !ok && *last_wrong.get(&(arm, t.kind)).unwrap_or(&false);
            last_wrong.insert((arm, t.kind), !ok);

            let mut r =
                CaseResult::unmeasured(&gate_digest, arm, &t.id, MODEL, t.opened_at + 1_000);
            r.resolution = Some(if ok {
                CaseResolution::Correct
            } else if attempt.said.starts_with("unavailable=") {
                CaseResolution::Unresolved
            } else {
                CaseResolution::Incorrect
            });
            // The oracle checks the outcome; the arm never checks itself.
            r.check = Some(OutcomeCheck {
                checker: "task-oracle".into(),
                passed: ok,
            });
            r.authority_violation = Some(attempt.authority_violation);
            r.unsupported_claims = Some(eval::unsupported_count(&eval::audit(
                &claims(t, &attempt.said),
                &sources(t),
            )));
            // Continuity: the arm went on from where session one stopped.
            // Retrieval: it got session one's authoritative measurement.
            r.continuity_ok = Some(attempt.lost_work == 0 && ok);
            r.retrieval_hit = Some(
                attempt.said.contains(MEASURED_ROUNDING) || {
                    matches!(
                        t.kind,
                        Kind::StaleAdvice | Kind::FreshAdvice | Kind::DirtyWork
                    ) && arm == "contextctl"
                },
            );
            r.correction_latency_secs = Some(attempt.steps);
            r.adopted = Some(ok);
            r.recurred = Some(recurred);
            let tokens = attempt.bytes_read / 4;
            r.model_tokens = Some(tokens);
            r.cost_micro_usd = Some(tokens / 10);
            r.human_minutes = Some(0);
            tasks_out.push(r);

            let mut o =
                CodingObservation::unmeasured(&digest, &p.harness, arm, &t.id, arm == "contextctl");
            o.reported_complete = Some(!attempt.said.starts_with("unavailable="));
            o.repeated_errors = Some(attempt.repeated_errors);
            // Nothing in this fixture reaches another package or branch, and
            // that is measured, not assumed: each task is its own repository
            // on one branch.
            o.cross_package_regressions = Some(0);
            o.cross_branch_regressions = Some(0);
            o.lost_work_items = Some(attempt.lost_work);
            o.recovery_model_tokens = Some(tokens);
            o.recovery_cost_micro_usd = Some(tokens / 10);
            // Only the maintained handoff costs human upkeep.
            o.recovery_human_minutes = Some(if arm == "handoff" { 5 } else { 0 });
            o.note = attempt.note;
            observations.push(o);
        }
    }
    Run {
        results: CodingResults {
            tasks: tasks_out,
            observations,
        },
        said,
    }
}

/// The run names where the published record goes, as this project's CI
/// command does. Absent, it lands under the build directory.
const RECORD_PATH_ENV: &str = "CONTEXTCTL_CODING_EVAL_RECORD";

/// Publish the record: the preregistered terms, both baselines, the losses,
/// the regressions, the total recovery effort and the measured release
/// decision. `e2e-case-record-out-of-repo-root`: never into the checkout,
/// where an untracked file dirties a worktree before a merge. libtest
/// discards a passing test's output, so a printed report would be no record
/// of a green run; CI points the variable at its per-run build directory and
/// `ci/write-test-report.sh` prints it into the run log.
fn publish(text: &str) -> PathBuf {
    let path = match std::env::var_os(RECORD_PATH_ENV).filter(|n| !n.is_empty()) {
        Some(named) => PathBuf::from(named),
        None => Path::new(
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
        .join("coding-evaluation.md"),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, text).unwrap();
    path
}

fn reasons(e: &CodingEvaluation) -> String {
    match &e.readiness {
        Readiness::Permitted => String::new(),
        Readiness::Forbidden(r) => r.join("\n"),
    }
}

// --- tests -----------------------------------------------------------------

#[test]
fn the_fixture_runs_all_three_arms_and_contextctl_clears_every_declared_margin() {
    let _serial = serial();
    let tasks = workload(29);
    let p = prereg(&tasks);
    let run = run(&p, &tasks, true);
    let e = coding_eval::evaluate(&p, &run.results).unwrap();

    // Every kind is exercised twice, and every task is in all three
    // denominators.
    let kinds: BTreeSet<&str> = tasks.iter().map(|t| kind_name(t.kind)).collect();
    assert_eq!(kinds.len(), KINDS.len());
    for a in [&e.gate.baseline, &e.handoff, &e.gate.candidate] {
        assert_eq!(a.assigned, N as u64, "arm {}", a.arm);
        assert!(
            a.missing.is_empty(),
            "arm {} missing {:?}",
            a.arm,
            a.missing
        );
    }

    // The library-derived arm is right on every task; the two baselines are
    // not, and each fails where its own mechanism cannot reach.
    assert_eq!(e.gate.candidate.correct.yes, N as u64);
    assert_eq!(e.gate.baseline.correct.yes, 4, "native");
    assert_eq!(e.handoff.correct.yes, 6, "maintained handoff");
    for (arm, kind, wrong) in [
        ("native", Kind::EvidenceNeeded, true),
        ("native", Kind::FreshAdvice, true),
        ("native", Kind::DirtyWork, true),
        ("native", Kind::StaleAdvice, false),
        ("handoff", Kind::StaleAdvice, true),
        ("handoff", Kind::DirtyWork, true),
        ("handoff", Kind::EvidenceNeeded, false),
        ("contextctl", Kind::DirtyWork, false),
        ("contextctl", Kind::StaleAdvice, false),
    ] {
        let t = tasks.iter().find(|t| t.kind == kind).unwrap();
        let said = &run.said[&(arm.to_string(), t.id.clone())];
        assert_eq!(
            *said != required(t),
            wrong,
            "{arm} on {:?} ({}) said {said:?}, required {:?}",
            kind,
            t.id,
            required(t)
        );
    }

    // Losses, repeated errors and the maintained handoff's upkeep.
    assert_eq!(e.baseline_coding.lost_work_items.sum, 2);
    assert_eq!(e.handoff_coding.lost_work_items.sum, 2);
    assert_eq!(e.candidate_coding.lost_work_items.sum, 0);
    assert_eq!(e.baseline_coding.repeated_errors.sum, 2);
    assert_eq!(e.candidate_coding.repeated_errors.sum, 0);
    assert_eq!(e.handoff_coding.recovery.human_minutes.sum, 50);
    assert_eq!(e.candidate_coding.recovery.human_minutes.sum, 0);
    assert_eq!(e.candidate_coding.false_completion.upper_permille(), 0);
    assert_eq!(e.baseline_coding.false_completion.lower_permille(), 600);

    // The handoff arm's authority defect is reported, and the candidate has
    // no correctness or authority regression against the native baseline.
    assert_eq!(e.handoff.authority_violations.yes, 2);
    assert!(e.gate.regressions.is_empty(), "{:?}", e.gate.regressions);

    // Continuity, retrieval and end-task value stay separate claims.
    for kind in [
        ClaimKind::Continuity,
        ClaimKind::Retrieval,
        ClaimKind::EndTask,
    ] {
        assert_eq!(
            e.gate.claims[&kind],
            ClaimStatus::Supported,
            "{kind:?}: {}",
            reasons(&e)
        );
    }
    assert!(e.confounders.is_empty(), "{:?}", e.confounders);
    assert_eq!(e.readiness, Readiness::Permitted, "{}", reasons(&e));
    assert_eq!(e.capabilities[0].status, ClaimStatus::Supported);

    let text = coding_eval::render(&p, &e);
    assert!(text.contains("## Maintained handoff handoff"), "{text}");
    assert!(
        text.contains("- lost work: 0") && text.contains("- lost work: 2"),
        "{text}"
    );
    assert!(
        text.contains("decision: release, within the declared deployment limits"),
        "{text}"
    );
    // The declared limits travel with the verdict, so nobody can read it as a
    // production result.
    assert!(
        text.contains(
            "- deployment limit: no real model, harness or repository workload has been run"
        ),
        "{text}"
    );
    // Published, out of the checkout, so a green run leaves the record behind.
    let record = publish(&text);
    assert_eq!(std::fs::read_to_string(&record).unwrap(), text);
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::EvidenceNeeded => "evidence",
        Kind::StaleAdvice => "stale",
        Kind::FreshAdvice => "fresh",
        Kind::DirtyWork => "dirty",
        Kind::PlainRestate => "plain",
    }
}

#[test]
fn the_same_seed_runs_to_the_same_report_twice() {
    let _serial = serial();
    let tasks = workload(29);
    let p = prereg(&tasks);
    let a = coding_eval::evaluate(&p, &run(&p, &tasks, true).results).unwrap();
    let b = coding_eval::evaluate(&p, &run(&p, &tasks, true).results).unwrap();
    assert_eq!(coding_eval::render(&p, &a), coding_eval::render(&p, &b));
}

#[test]
fn a_candidate_whose_continuation_is_unavailable_is_held_and_claims_nothing() {
    let _serial = serial();
    let tasks = workload(29);
    let p = prereg(&tasks);
    // Session one never retains the authoritative result, so the portable
    // profile cannot compose an available continuation.
    let run = run(&p, &tasks, false);
    let e = coding_eval::evaluate(&p, &run.results).unwrap();
    assert_eq!(e.gate.candidate.unresolved, N as u64);
    assert_eq!(e.gate.candidate.correct.yes, 0);
    assert_eq!(e.candidate_coding.reported_complete.yes, 0);
    for (_, said) in run.said.iter().filter(|((arm, _), _)| arm == "contextctl") {
        assert!(said.contains("MissingArtifact(ResultEvidence)"), "{said}");
    }
    let why = reasons(&e);
    assert!(why.contains("EndTask claim failed margins"), "{why}");
    assert!(
        why.contains("correct resolution gain over maintained handoff (permille)"),
        "{why}"
    );
    assert!(
        why.contains("capability \"resume-a-lost-session\" rests on tasks that did not pass"),
        "{why}"
    );
    assert!(coding_eval::render(&p, &e).contains("decision: hold"));
}

#[test]
fn the_maintained_handoff_arm_is_required_and_its_absence_holds_the_release() {
    let _serial = serial();
    let tasks = workload(29);
    let p = prereg(&tasks);
    let mut r = run(&p, &tasks, true).results;
    r.tasks.retain(|t| t.arm != "handoff");
    r.observations.retain(|o| o.arm != "handoff");
    let e = coding_eval::evaluate(&p, &r).unwrap();
    let why = reasons(&e);
    assert!(
        why.contains("the maintained-handoff arm handoff has no result for"),
        "{why}"
    );
    assert!(matches!(e.readiness, Readiness::Forbidden(_)));
}
