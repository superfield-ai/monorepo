//! Flake audits: a suspected flaky test, audited on evidence, skipped only
//! while the audit is open, and every admission the skip let through logged
//! for a recheck (`ci-flake-audit-and-recheck-log`).
//!
//! The mechanism is chapter 8 of the agentic development proposal, "Audit
//! suspected flakes, skip provisionally, and keep a recheck log"
//! (`docs/technical/agentic-development/08-failures-and-recovery.md` in the
//! monorepo). An audit is one durable record in the plan store,
//! `flake-audits/<id>.yaml`, linked to the plan feature that owns the test's
//! repair. It holds the test identity, the grading receipts, the state, the
//! expiry and the recheck log, and it is the only authority for the skip.
//! Nothing about it is written into the code tree.
//!
//! This module is the pure half: the state machine, the grade, the
//! recheck-log predicate and the gate. Nothing here reads a clock, a file or
//! git; every caller passes `now` and the evidence. The CLI half is
//! `forgectl flake-audit` (`src/cmd/flake_audit.rs`), the CI half is the
//! monorepo's `ci/flake-audits.py` and `ci/flake-grade.py`.
//!
//! The life of an audit:
//!
//! ```text
//! open ──grade: flaky──▶ skipped ──repair merges / non-flaky regrade──▶ rechecking ──all logged commits rechecked──▶ closed
//!   │                      │                                              (no log: closed at once)
//!   └─grade: deterministic │ unresolved ──▶ closed (the test was never skipped, so nothing to recheck)
//!   any open state ──retire──▶ closed, the log closed without reruns
//! ```

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::package_selection::PackageSelection;
use crate::types::Feature;

/// The store directory audits live in, one file per audit.
pub const STORE_KIND: &str = "flake-audits";

/// The environment variable `forgectl run-ci` hands the CI command: the open
/// audits as one line of JSON (see [`ci_env_value`]).
pub const CI_ENV: &str = "FORGECTL_FLAKE_AUDITS";

/// How long an audit runs before the gate fails, when `open` is given no
/// `--expires`. Chapter 8 sets no number; two weeks is long enough for a
/// repair feature to be picked and short enough that a skip cannot drift.
pub const DEFAULT_EXPIRY_DAYS: u64 = 14;

const DAY: u64 = 86_400;

/// One run of the test: a pass, a failure, or an infrastructure outcome
/// (no result line, a lost process, a build failure), which counts as
/// neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    Infra,
}

impl Outcome {
    pub fn parse(text: &str) -> Result<Outcome, String> {
        match text {
            "pass" => Ok(Outcome::Pass),
            "fail" => Ok(Outcome::Fail),
            "infra" => Ok(Outcome::Infra),
            other => Err(format!(
                "'{other}' is not an outcome: say pass, fail or infra"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Infra => "infra",
        }
    }
}

/// The grade a grading run reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The same test both passed and failed on unchanged trunk code. The only
    /// grade that puts the skip in force.
    Flaky,
    /// Every run failed, or the candidate made a test flaky that is stable
    /// on trunk: a failure returned to the worker. Never a skip.
    Deterministic,
    /// Every run passed, or there was too little evidence: the cause is
    /// unknown and the original failure stays on the audit. Never a skip.
    Unresolved,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Flaky => "flaky",
            Verdict::Deterministic => "deterministic",
            Verdict::Unresolved => "unresolved",
        }
    }
}

/// Where an audit is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Opened on a mixed outcome. The test stays required and the candidate
    /// that tripped it waits for the grade.
    Grading,
    /// Graded flaky on trunk code: the skip is in force and admissions that
    /// would have run the test are logged.
    Skipped,
    /// The skip lifted with the test still in force: every logged commit is
    /// to be rerun.
    Rechecking,
    Closed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Grading => "grading",
            State::Skipped => "skipped",
            State::Rechecking => "rechecking",
            State::Closed => "closed",
        }
    }
}

/// One run of a grading or recheck receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// The tree the run used: `candidate` or `trunk` in a grading receipt,
    /// the logged commit's sha in a recheck receipt.
    pub tree: String,
    #[serde(default)]
    pub sha: String,
    /// `alone` (the one test, `--exact`) or `suite` (its whole test binary).
    pub mode: String,
    #[serde(default)]
    pub iteration: u32,
    pub outcome: Outcome,
    #[serde(default)]
    pub duration_ms: u64,
    /// libtest has no shuffle seed on stable; the field is kept so a runner
    /// that has one records it.
    #[serde(default)]
    pub seed: Option<String>,
    /// The resource conditions when the run started (load average, free
    /// memory), as the runner read them.
    #[serde(default)]
    pub resources: BTreeMap<String, String>,
}

/// What `ci/flake-grade.py` writes: every run of the test on one fixed tree
/// per role, with the environment it ran in. Unknown keys are ignored, so the
/// runner can grow without a forgectl release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub test: String,
    #[serde(default)]
    pub package: String,
    /// The repeat count the runner used: a tunable default, recorded.
    #[serde(default)]
    pub repeats: u32,
    /// Role to commit sha.
    #[serde(default)]
    pub trees: BTreeMap<String, String>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    pub runs: Vec<Run>,
}

impl Receipt {
    pub fn from_json(text: &str) -> Result<Receipt, String> {
        serde_json::from_str(text).map_err(|e| format!("the receipt is not a grading receipt: {e}"))
    }

    /// The pass and fail outcomes of one tree, infrastructure outcomes
    /// dropped: they count as neither.
    pub fn outcomes_of(&self, tree: &str) -> Tally {
        Tally::of(
            self.runs
                .iter()
                .filter(|r| r.tree == tree)
                .map(|r| r.outcome),
        )
    }
}

/// Passes, failures and infrastructure outcomes of a set of runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Tally {
    pub pass: u32,
    pub fail: u32,
    pub infra: u32,
}

impl Tally {
    pub fn of(outcomes: impl IntoIterator<Item = Outcome>) -> Tally {
        let mut t = Tally::default();
        for o in outcomes {
            match o {
                Outcome::Pass => t.pass += 1,
                Outcome::Fail => t.fail += 1,
                Outcome::Infra => t.infra += 1,
            }
        }
        t
    }

    pub fn mixed(&self) -> bool {
        self.pass > 0 && self.fail > 0
    }

    pub fn decided(&self) -> u32 {
        self.pass + self.fail
    }

    pub fn describe(&self) -> String {
        format!(
            "{} pass, {} fail, {} infra",
            self.pass, self.fail, self.infra
        )
    }
}

/// A grade and the receipt it rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grade {
    pub at: u64,
    pub verdict: Verdict,
    pub reason: String,
    pub candidate: Tally,
    pub trunk: Tally,
    pub receipt: Receipt,
}

/// Grade a receipt (chapter 8, step 3). Pure: the receipt holds every
/// outcome.
///
/// - Trunk both passed and failed with no code change: `flaky`.
/// - Trunk stable and passing, the candidate mixed: the candidate made a
///   stable test flaky. That is a candidate regression, returned to the
///   worker, so `deterministic`, and the candidate cannot skip it.
/// - Every decided run failed (on trunk, or on the candidate with trunk
///   passing): `deterministic`.
/// - Every decided run passed, or a tree has no decided run: `unresolved`.
pub fn grade(receipt: &Receipt) -> (Verdict, String) {
    let candidate = receipt.outcomes_of("candidate");
    let trunk = receipt.outcomes_of("trunk");
    if trunk.decided() == 0 {
        return (
            Verdict::Unresolved,
            format!(
                "no decided run on trunk ({}), so nothing shows the test flaky on unchanged code",
                trunk.describe()
            ),
        );
    }
    if trunk.mixed() {
        return (
            Verdict::Flaky,
            format!(
                "trunk both passed and failed with no code change ({})",
                trunk.describe()
            ),
        );
    }
    if trunk.pass == 0 {
        return (
            Verdict::Deterministic,
            format!(
                "every decided run on trunk failed ({}): a trunk regression, not a flake",
                trunk.describe()
            ),
        );
    }
    // Trunk is stable and passing from here on.
    if candidate.mixed() {
        return (
            Verdict::Deterministic,
            format!(
                "flaky on the candidate ({}) and stable on trunk ({}): a candidate regression, \
                 returned to the worker; a candidate cannot skip a test it made flaky",
                candidate.describe(),
                trunk.describe()
            ),
        );
    }
    if candidate.fail > 0 {
        return (
            Verdict::Deterministic,
            format!(
                "every decided run on the candidate failed ({}) and trunk passed ({})",
                candidate.describe(),
                trunk.describe()
            ),
        );
    }
    (
        Verdict::Unresolved,
        format!(
            "every decided run passed (candidate {}, trunk {}): the cause is unknown and the \
             original failure stays on the audit",
            candidate.describe(),
            trunk.describe()
        ),
    )
}

/// The evidence an audit was opened on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opening {
    /// The feature whose candidate tripped the test, when it was one; it
    /// waits for the grade.
    #[serde(default)]
    pub candidate: Option<String>,
    #[serde(default)]
    pub candidate_sha: String,
    /// The outcomes the candidate saw.
    pub outcomes: Vec<Outcome>,
    #[serde(default)]
    pub trunk_sha: String,
    /// The test's outcome on trunk's last admission.
    pub trunk_outcome: Outcome,
}

/// One admission the skip let through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggedAdmission {
    /// The admitted commit on trunk.
    pub commit: String,
    /// The admission record: the merged feature, and the CI run its verdict
    /// came from.
    pub feature: String,
    #[serde(default)]
    pub ci_run: Option<String>,
    pub at: u64,
    /// Why the admission's package selection reached the test.
    pub selection: String,
}

/// What a recheck found on one logged commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecheckFinding {
    /// Every decided run passed.
    Clean,
    /// Mixed outcomes before the repair: the known flake.
    KnownFlake,
    /// Every decided run failed: an escaped regression.
    Escaped,
    /// No decided run: the commit is still owed a recheck.
    Unknown,
}

impl RecheckFinding {
    pub fn of(tally: &Tally) -> RecheckFinding {
        if tally.decided() == 0 {
            RecheckFinding::Unknown
        } else if tally.mixed() {
            RecheckFinding::KnownFlake
        } else if tally.pass == 0 {
            RecheckFinding::Escaped
        } else {
            RecheckFinding::Clean
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RecheckFinding::Clean => "clean",
            RecheckFinding::KnownFlake => "known flake",
            RecheckFinding::Escaped => "escaped regression",
            RecheckFinding::Unknown => "no decided run",
        }
    }
}

/// A recheck of one logged commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recheck {
    pub commit: String,
    pub at: u64,
    pub finding: RecheckFinding,
    pub tally: Tally,
}

/// Why the skip lifted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lift {
    pub at: u64,
    /// `repair` or `grade:<verdict>`.
    pub by: String,
}

/// How an audit closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Closure {
    /// Graded deterministic before any skip: returned to the worker.
    Deterministic,
    /// Graded unresolved before any skip.
    Unresolved,
    /// The skip lifted and every logged commit rechecked clean or as the
    /// known flake (or nothing was logged).
    Clean,
    /// A logged commit failed deterministically: the recovery path is open.
    Escaped,
    /// The test was retired: the log closed without reruns.
    Retired,
}

impl Closure {
    pub fn as_str(self) -> &'static str {
        match self {
            Closure::Deterministic => "deterministic",
            Closure::Unresolved => "unresolved",
            Closure::Clean => "clean",
            Closure::Escaped => "escaped",
            Closure::Retired => "retired",
        }
    }
}

/// The record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlakeAudit {
    pub id: String,
    /// `<test executable's crate name>::<libtest name>`, the name
    /// `ci/skips.tsv` uses.
    pub test: String,
    /// The cargo package that holds the test: what an admission's package
    /// selection is matched against.
    pub package: String,
    /// The plan feature that owns the repair.
    pub repair_feature: String,
    pub opened_at: u64,
    /// `YYYY-MM-DD`, UTC. The gate fails the day after.
    pub expires: String,
    pub opening: Opening,
    pub state: State,
    #[serde(default)]
    pub grades: Vec<Grade>,
    #[serde(default)]
    pub skip_since: Option<u64>,
    #[serde(default)]
    pub recheck_log: Vec<LoggedAdmission>,
    #[serde(default)]
    pub lifted: Option<Lift>,
    #[serde(default)]
    pub rechecks: Vec<Recheck>,
    #[serde(default)]
    pub closed: Option<Closure>,
    #[serde(default)]
    pub closed_at: Option<u64>,
    #[serde(default)]
    pub closed_note: String,
    /// The recovery feature an escaped regression opened.
    #[serde(default)]
    pub recovery_feature: Option<String>,
}

/// The libtest name of a test id: everything after the crate segment. The
/// name `cargo test -- --skip <name> --exact` takes.
pub fn libtest_name(test: &str) -> &str {
    test.split_once("::").map(|(_, rest)| rest).unwrap_or(test)
}

/// `YYYY-MM-DD` of a Unix timestamp, UTC.
pub fn date_of(timestamp: u64) -> String {
    let (y, m, d) = crate::plan::schema::utc_year_month_day(timestamp);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Is `text` a `YYYY-MM-DD` date?
pub fn valid_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
        && (1..=12).contains(&text[5..7].parse::<u32>().unwrap_or(0))
        && (1..=31).contains(&text[8..10].parse::<u32>().unwrap_or(0))
}

/// What `open` needs.
pub struct OpenRequest {
    pub id: String,
    pub test: String,
    pub package: String,
    pub repair_feature: String,
    pub opening: Opening,
    pub expires: Option<String>,
}

/// Open an audit (chapter 8, step 1). Refused unless the candidate saw both
/// a pass and a failure, and unless the test passed on trunk's last
/// admission: a test already red on trunk is a trunk regression, not an
/// audit. The repair feature must be in the plan and not done.
pub fn open(
    request: OpenRequest,
    features: &HashMap<String, Feature>,
    existing: &HashMap<String, FlakeAudit>,
    now: u64,
) -> Result<FlakeAudit, String> {
    crate::plan::schema::validate_entity_id("flake audit", &request.id)?;
    if existing.contains_key(&request.id) {
        return Err(format!("flake audit {} already exists", request.id));
    }
    if !request.test.contains("::") {
        return Err(format!(
            "'{}' is not a test id: name it <test executable's crate name>::<libtest name>, the \
             way ci/skips.tsv does",
            request.test
        ));
    }
    if let Some(other) = existing
        .values()
        .find(|a| a.test == request.test && a.state != State::Closed)
    {
        return Err(format!(
            "{} already has an open flake audit, {}; one audit per test",
            request.test, other.id
        ));
    }
    match features.get(&request.repair_feature) {
        None => {
            return Err(format!(
                "repair feature {} is not in the plan: an audit is owned by the feature that \
                 repairs the test, so add that feature first",
                request.repair_feature
            ))
        }
        Some(f) if f.status.is_done() => {
            return Err(format!(
                "repair feature {} is {}: an audit needs an open feature to own the repair",
                request.repair_feature, f.status
            ))
        }
        Some(_) => {}
    }
    let seen = Tally::of(request.opening.outcomes.iter().copied());
    if !seen.mixed() {
        return Err(format!(
            "no mixed outcome ({}): a flake audit opens only on a test that both passed and \
             failed; a test that only fails is a failure, returned to its worker",
            seen.describe()
        ));
    }
    match request.opening.trunk_outcome {
        Outcome::Pass => {}
        Outcome::Fail => {
            return Err(format!(
                "{} was already red on trunk's last admission{}: that is a trunk regression, \
                 not a flake audit",
                request.test,
                sha_suffix(&request.opening.trunk_sha)
            ))
        }
        Outcome::Infra => {
            return Err(format!(
                "trunk's last admission has no decided outcome for {}: an audit opens only on a \
                 test that passed there",
                request.test
            ))
        }
    }
    let expires = match request.expires {
        Some(date) if valid_date(&date) => date,
        Some(date) => return Err(format!("'{date}' is not a YYYY-MM-DD date")),
        None => date_of(now + DEFAULT_EXPIRY_DAYS * DAY),
    };
    Ok(FlakeAudit {
        id: request.id,
        test: request.test,
        package: request.package,
        repair_feature: request.repair_feature,
        opened_at: now,
        expires,
        opening: request.opening,
        state: State::Grading,
        grades: Vec::new(),
        skip_since: None,
        recheck_log: Vec::new(),
        lifted: None,
        rechecks: Vec::new(),
        closed: None,
        closed_at: None,
        closed_note: String::new(),
        recovery_feature: None,
    })
}

fn sha_suffix(sha: &str) -> String {
    if sha.is_empty() {
        String::new()
    } else {
        format!(" ({})", &sha[..sha.len().min(12)])
    }
}

impl FlakeAudit {
    pub fn is_open(&self) -> bool {
        self.state != State::Closed
    }

    /// Is the provisional skip in force?
    pub fn skip_in_force(&self) -> bool {
        self.state == State::Skipped
    }

    /// Expired: an open audit on a day after its expiry.
    pub fn expired(&self, now: u64) -> bool {
        self.is_open() && date_of(now).as_str() > self.expires.as_str()
    }

    pub fn age_days(&self, now: u64) -> u64 {
        now.saturating_sub(self.opened_at) / DAY
    }

    /// Record a grade (steps 2 and 3). From `grading`: `flaky` puts the skip
    /// in force, anything else closes the audit with the test never
    /// skipped. From `skipped` (a regrade): `flaky` keeps the skip, anything
    /// else lifts it. Returns what happened, for the caller to print.
    pub fn record_grade(&mut self, receipt: Receipt, now: u64) -> Result<String, String> {
        if receipt.test != self.test {
            return Err(format!(
                "the receipt grades {}, and audit {} is about {}",
                receipt.test, self.id, self.test
            ));
        }
        if !matches!(self.state, State::Grading | State::Skipped) {
            return Err(format!(
                "audit {} is {}; only an audit being graded or skipped takes a grade",
                self.id,
                self.state.as_str()
            ));
        }
        let (verdict, reason) = grade(&receipt);
        let was_skipped = self.state == State::Skipped;
        self.grades.push(Grade {
            at: now,
            verdict,
            reason: reason.clone(),
            candidate: receipt.outcomes_of("candidate"),
            trunk: receipt.outcomes_of("trunk"),
            receipt,
        });
        let what = match (verdict, was_skipped) {
            (Verdict::Flaky, false) => {
                self.state = State::Skipped;
                self.skip_since = Some(now);
                "the provisional skip is in force: the test leaves every candidate's required set \
                 and each admission that would have run it is logged for a recheck"
                    .to_string()
            }
            (Verdict::Flaky, true) => "the skip stays in force".to_string(),
            (_, false) => {
                self.close(
                    if verdict == Verdict::Deterministic {
                        Closure::Deterministic
                    } else {
                        Closure::Unresolved
                    },
                    now,
                    "graded before any skip; the test stays required",
                );
                format!(
                    "no skip: the test stays required{}",
                    if verdict == Verdict::Deterministic {
                        ", and the failure goes back to its worker"
                    } else {
                        ""
                    }
                )
            }
            (_, true) => self.lift(now, &format!("grade:{}", verdict.as_str())),
        };
        Ok(format!("graded {}: {}. {}", verdict.as_str(), reason, what))
    }

    /// Renew an expired or expiring audit: a fresh flaky grade and a new
    /// expiry. The CLI gates this on the authority that changes assurance
    /// commitments (`replan`).
    pub fn renew(&mut self, receipt: Receipt, expires: &str, now: u64) -> Result<String, String> {
        if self.state != State::Skipped {
            return Err(format!(
                "audit {} is {}; only a skip in force is renewed",
                self.id,
                self.state.as_str()
            ));
        }
        if !valid_date(expires) || expires <= date_of(now).as_str() {
            return Err(format!("'{expires}' is not a YYYY-MM-DD date after today"));
        }
        if receipt.test != self.test {
            return Err(format!(
                "the receipt grades {}, and audit {} is about {}",
                receipt.test, self.id, self.test
            ));
        }
        let (verdict, reason) = grade(&receipt);
        if verdict != Verdict::Flaky {
            return Err(format!(
                "the fresh receipt grades {} ({reason}); a renewal needs a flaky grade. Record it \
                 with `forgectl flake-audit grade` instead, which lifts the skip",
                verdict.as_str()
            ));
        }
        self.grades.push(Grade {
            at: now,
            verdict,
            reason,
            candidate: receipt.outcomes_of("candidate"),
            trunk: receipt.outcomes_of("trunk"),
            receipt,
        });
        let old = std::mem::replace(&mut self.expires, expires.to_string());
        Ok(format!("renewed: expiry {old} -> {expires}"))
    }

    /// Lift the skip with the test still in force: by the repair, or by a
    /// non-flaky regrade. With a non-empty log the audit waits for the
    /// rechecks; with none it closes clean.
    fn lift(&mut self, now: u64, by: &str) -> String {
        self.lifted = Some(Lift {
            at: now,
            by: by.to_string(),
        });
        if self.recheck_log.is_empty() {
            self.close(Closure::Clean, now, "the skip lifted with nothing logged");
            "the skip lifted; no admission was logged, so nothing needs a recheck".to_string()
        } else {
            self.state = State::Rechecking;
            format!(
                "the skip lifted; {} logged commit(s) need a recheck",
                self.recheck_log.len()
            )
        }
    }

    fn close(&mut self, how: Closure, now: u64, note: &str) {
        self.state = State::Closed;
        self.closed = Some(how);
        self.closed_at = Some(now);
        self.closed_note = note.to_string();
    }

    /// The repair feature merged (step 6). A skip in force lifts; an audit
    /// still being graded closes clean, because the repair landed first.
    pub fn repair_merged(&mut self, now: u64) -> Option<String> {
        match self.state {
            State::Skipped => Some(self.lift(now, "repair")),
            State::Grading => {
                self.close(Closure::Clean, now, "the repair merged before a grade");
                Some("the repair merged before a grade; the audit is closed".to_string())
            }
            _ => None,
        }
    }

    /// Append an admission to the recheck log (step 4), when the skip is in
    /// force and the admission's package selection reached the test. Returns
    /// whether it was logged.
    pub fn log_admission(
        &mut self,
        feature: &str,
        commit: &str,
        ci_run: Option<String>,
        selection: Option<&PackageSelection>,
        now: u64,
    ) -> bool {
        if !self.skip_in_force() || feature == self.repair_feature {
            return false;
        }
        let Some(why) = admission_reaches(selection, &self.package) else {
            return false;
        };
        if self.recheck_log.iter().any(|e| e.commit == commit) {
            return false;
        }
        self.recheck_log.push(LoggedAdmission {
            commit: commit.to_string(),
            feature: feature.to_string(),
            ci_run,
            at: now,
            selection: why,
        });
        true
    }

    /// Record a recheck receipt (step 6): one finding per logged commit the
    /// receipt has runs for. Once every logged commit has a decided finding
    /// the audit closes: `escaped` if any commit failed deterministically,
    /// `clean` otherwise. Returns the escaped commits, for the caller to
    /// open the recovery path on.
    pub fn record_recheck(&mut self, receipt: &Receipt, now: u64) -> Result<Vec<String>, String> {
        if self.state != State::Rechecking {
            return Err(format!(
                "audit {} is {}; rechecks run once the skip has lifted",
                self.id,
                self.state.as_str()
            ));
        }
        if receipt.test != self.test {
            return Err(format!(
                "the receipt reruns {}, and audit {} is about {}",
                receipt.test, self.id, self.test
            ));
        }
        let mut matched = 0;
        for entry in &self.recheck_log {
            let tally = Tally::of(
                receipt
                    .runs
                    .iter()
                    .filter(|r| r.tree == entry.commit || r.sha == entry.commit)
                    .map(|r| r.outcome),
            );
            if tally.pass + tally.fail + tally.infra == 0 {
                continue;
            }
            matched += 1;
            self.rechecks.retain(|r| r.commit != entry.commit);
            self.rechecks.push(Recheck {
                commit: entry.commit.clone(),
                at: now,
                finding: RecheckFinding::of(&tally),
                tally,
            });
        }
        if matched == 0 {
            return Err(format!(
                "the receipt has no run on any logged commit of audit {}: name each tree by the \
                 logged commit's sha",
                self.id
            ));
        }
        let owed = self.recheck_owed();
        let escaped: Vec<String> = self
            .rechecks
            .iter()
            .filter(|r| r.finding == RecheckFinding::Escaped)
            .map(|r| r.commit.clone())
            .collect();
        if owed.is_empty() {
            if escaped.is_empty() {
                self.close(Closure::Clean, now, "every logged commit rechecked");
            } else {
                self.close(
                    Closure::Escaped,
                    now,
                    "a logged commit failed deterministically: an escaped regression",
                );
            }
        }
        Ok(escaped)
    }

    /// Logged commits with no decided recheck yet.
    pub fn recheck_owed(&self) -> Vec<String> {
        self.recheck_log
            .iter()
            .filter(|e| {
                !self
                    .rechecks
                    .iter()
                    .any(|r| r.commit == e.commit && r.finding != RecheckFinding::Unknown)
            })
            .map(|e| e.commit.clone())
            .collect()
    }

    /// Retire the test under the authority that retires obligations: the log
    /// closes without reruns, because no obligation remains to recheck.
    pub fn retire(&mut self, reason: &str, now: u64) -> Result<String, String> {
        if !self.is_open() {
            return Err(format!("audit {} is already closed", self.id));
        }
        if reason.trim().is_empty() {
            return Err("retiring a test needs a reason".to_string());
        }
        let logged = self.recheck_log.len();
        self.close(Closure::Retired, now, reason.trim());
        Ok(format!(
            "retired: the recheck log ({logged} entr{}) closed without reruns",
            if logged == 1 { "y" } else { "ies" }
        ))
    }

    /// The banner line every CI run and every plan view prints.
    pub fn banner_line(&self, now: u64) -> String {
        format!(
            "flake audit {}: {} [{}] age {}d, owner {}, expires {}{}, recheck log {}",
            self.id,
            self.test,
            self.state.as_str(),
            self.age_days(now),
            self.repair_feature,
            self.expires,
            if self.expired(now) { " (EXPIRED)" } else { "" },
            self.recheck_log.len()
        )
    }
}

/// Did an admission's package selection reach `package`? `Some(reason)` when
/// it did. A run that recorded no selection is read as a full run, the way
/// `PackageSelection::lines` reads it, so it is logged: over-logging costs a
/// recheck, under-logging hides a regression.
pub fn admission_reaches(selection: Option<&PackageSelection>, package: &str) -> Option<String> {
    match selection {
        None => Some("no selection recorded (every package assumed)".to_string()),
        Some(s) if s.is_all() => Some(if s.reason.is_empty() {
            "every package selected".to_string()
        } else {
            format!("every package selected: {}", s.reason)
        }),
        Some(s) => s
            .selected
            .get(package)
            .map(|why| format!("selected {package}: {why}")),
    }
}

/// Why the gate refuses `feature_id`, from the audits alone.
///
/// - `flake-audit-expired`: an open audit is past its expiry. Every merge
///   stops except the audit's own repair, which is the way out.
/// - `flake-audit-repair-closed`: an open audit's repair feature is done or
///   gone while the audit is still open.
/// - `flake-audit-grading`: this feature's candidate opened an audit that has
///   no grade yet; it waits for the verdict.
pub fn gate_reasons(
    audits: &HashMap<String, FlakeAudit>,
    features: &HashMap<String, Feature>,
    feature_id: &str,
    now: u64,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    let open = || audits.values().filter(|a| a.is_open());
    if open().any(|a| a.expired(now) && a.repair_feature != feature_id) {
        reasons.push("flake-audit-expired");
    }
    if open().any(|a| {
        features
            .get(&a.repair_feature)
            .is_none_or(|f| f.status.is_done())
    }) {
        reasons.push("flake-audit-repair-closed");
    }
    if open()
        .any(|a| a.state == State::Grading && a.opening.candidate.as_deref() == Some(feature_id))
    {
        reasons.push("flake-audit-grading");
    }
    reasons
}

/// The lines `show-plan`, `show-feature` and `check-merge-ready` print: a
/// header and one banner line per open audit, and nothing when none is open.
pub fn open_audit_lines(audits: &HashMap<String, FlakeAudit>, now: u64) -> Vec<String> {
    let mut open: Vec<&FlakeAudit> = audits.values().filter(|a| a.is_open()).collect();
    if open.is_empty() {
        return Vec::new();
    }
    open.sort_by(|a, b| a.id.cmp(&b.id));
    let skipped = open.iter().filter(|a| a.skip_in_force()).count();
    let mut out = vec![format!(
        "FLAKE AUDITS: {} open, {} provisional skip(s) in force (reduced coverage)",
        open.len(),
        skipped
    )];
    out.extend(open.iter().map(|a| format!("  {}", a.banner_line(now))));
    out
}

/// The id of the recovery feature an escaped regression on `audit` opens.
pub fn recovery_feature_id(audit: &FlakeAudit) -> String {
    format!("{}-escaped-regression", audit.id)
}

/// The recovery path for an escaped regression (chapter 8, "Pending batch
/// failures and escaped regressions"): a plan feature that holds promotion in
/// the test's package until a recovery candidate restores the obligation. It
/// is ordinary planned work, so the selectors pick it and the gate tests it
/// like any other.
pub fn recovery_feature(audit: &FlakeAudit, escaped: &[String]) -> Feature {
    let id = recovery_feature_id(audit);
    let commits = escaped.join(", ");
    let mut f = Feature::archived_stub(&id, 0);
    f.archived_at = None;
    f.status = crate::model::FeatureStatus::Proposed;
    f.branch_name = id.clone();
    f.risk = 8;
    f.draft = true;
    f.problem = format!(
        "Escaped regression: {} failed deterministically on logged commit(s) {} after flake audit \
         {}'s skip lifted. The provisional skip let these admissions through without the test; \
         the recheck shows the test was hiding a real failure there.",
        audit.test, commits, audit.id
    );
    f.acceptance_criteria = vec![
        format!(
            "{} passes on trunk alone and in its suite, with the repair's amplified repetition",
            audit.test
        ),
        format!(
            "The cause on {} is named, and the fix or revert is a candidate with its own \
             acceptance obligations",
            commits
        ),
        "A defeat run reproduces the escaped failure on the logged commit".to_string(),
    ];
    f.checklist = crate::checklist_with_legacy_migration(Vec::new(), &f.acceptance_criteria);
    f.test_plan = vec![format!(
        "Rerun {} on each logged commit and on the recovery candidate with ci/flake-grade.py",
        audit.test
    )];
    f.agent_handoff = format!(
        "Opened by `forgectl flake-audit recheck {}`. Hold promotion in package {} until this \
         lands; other packages may proceed. The audit record (flake-audits/{}.yaml in the plan \
         store) holds the recheck receipts.",
        audit.id, audit.package, audit.id
    );
    f.expected_touchpoints = vec![audit.package.clone()];
    f
}

/// The package of every open audit: what per-check evidence reuse
/// (`ci-per-check-evidence-carry-forward`) must never carry forward.
pub fn open_packages(audits: &HashMap<String, FlakeAudit>) -> std::collections::BTreeSet<String> {
    audits
        .values()
        .filter(|a| a.is_open())
        .map(|a| a.package.clone())
        .collect()
}

/// One audit as the CI command reads it from [`CI_ENV`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiAudit {
    pub id: String,
    pub test: String,
    pub libtest: String,
    pub package: String,
    pub owner: String,
    pub state: String,
    pub opened: String,
    pub age_days: u64,
    pub expires: String,
    pub recheck_log: usize,
    /// Leave the test out of this run: the skip is in force and this run is
    /// not the audit's own repair, which must run the test.
    pub skip: bool,
}

/// The value of [`CI_ENV`] for a CI run of `feature_id`: every open audit as
/// one line of JSON. `None` when no audit is open.
pub fn ci_env_value(
    audits: &HashMap<String, FlakeAudit>,
    feature_id: &str,
    now: u64,
) -> Option<String> {
    let mut open: Vec<&FlakeAudit> = audits.values().filter(|a| a.is_open()).collect();
    if open.is_empty() {
        return None;
    }
    open.sort_by(|a, b| a.id.cmp(&b.id));
    let rows: Vec<CiAudit> = open
        .into_iter()
        .map(|a| CiAudit {
            id: a.id.clone(),
            test: a.test.clone(),
            libtest: libtest_name(&a.test).to_string(),
            package: a.package.clone(),
            owner: a.repair_feature.clone(),
            state: a.state.as_str().to_string(),
            opened: date_of(a.opened_at),
            age_days: a.age_days(now),
            expires: a.expires.clone(),
            recheck_log: a.recheck_log.len(),
            skip: a.skip_in_force() && a.repair_feature != feature_id,
        })
        .collect();
    serde_json::to_string(&rows).ok()
}

#[cfg(test)]
#[path = "flake_audit_tests.rs"]
mod tests;
